//! Multi-layer RGBA32 raster canvas, fast dirty-rect undo/redo & compositing,
//! smooth/crisp drawing tools, BFS flood fill with tolerance, shapes, text rendering,
//! blur/pixelate, lossless crop (canvas + independent pasted image), auto-crop trim,
//! transforms, atomic PNG/JPEG/BMP/WebP I/O, and X11 clipboard helpers.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use image::ImageDecoder;
use nfua_common_rs::i18n;
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};

use crate::theme::{ShapeMode, ToolKind};

pub const MAX_UNDO_STEPS: usize = 48;
pub const MAX_UNDO_BYTES: usize = 2 * 1024 * 1024 * 1024;
pub const MAX_IMAGE_DIM: u32 = 16_000;
pub const MAX_IMAGE_FILE_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_CLIPBOARD_BYTES: usize = 256 * 1024 * 1024;
const XCLIP_TIMEOUT: Duration = Duration::from_secs(3);
const CLIPBOARD_REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const CLIPBOARD_INCR_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const CLIPBOARD_INCR_TOTAL_TIMEOUT: Duration = Duration::from_secs(20);
const CWEBP_TIMEOUT: Duration = Duration::from_secs(15);

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32, // exclusive
    pub y1: i32, // exclusive
}

impl IRect {
    pub fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    pub fn width(self) -> i32 {
        (self.x1 - self.x0).max(0)
    }

    pub fn height(self) -> i32 {
        (self.y1 - self.y0).max(0)
    }

    pub fn is_empty(self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    pub fn clamp(self, w: i32, h: i32) -> Self {
        Self {
            x0: self.x0.clamp(0, w),
            y0: self.y0.clamp(0, h),
            x1: self.x1.clamp(0, w),
            y1: self.y1.clamp(0, h),
        }
    }

    pub fn clamp_to_rect(self, b: Self) -> Self {
        Self {
            x0: self.x0.clamp(b.x0, b.x1),
            y0: self.y0.clamp(b.y0, b.y1),
            x1: self.x1.clamp(b.x0, b.x1),
            y1: self.y1.clamp(b.y0, b.y1),
        }
    }

    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

/// A single full-canvas RGBA layer in the composited stack.
#[derive(Debug, Clone)]
pub struct Layer {
    pub id: u64,
    pub name: String,
    pub rgba: Vec<u8>, // 4 bytes per pixel: [r, g, b, a]
    pub visible: bool,
    pub opacity: u8, // 0..=255
}

/// Complete snapshot of the multi-layer stack for structural undo/redo.
#[derive(Debug, Clone)]
pub struct LayerSnapshot {
    pub w: u32,
    pub h: u32,
    pub layers: Vec<Layer>,
    pub active_layer: usize,
}

#[derive(Clone)]
pub enum UndoEntry {
    Patch {
        name: String,
        layer_idx: usize,
        rect: IRect,
        before: Vec<u8>,
        after: Vec<u8>,
    },
    FullStack {
        name: String,
        before: LayerSnapshot,
        after: LayerSnapshot,
    },
}

impl UndoEntry {
    pub fn name(&self) -> &str {
        match self {
            Self::Patch { name, .. } | Self::FullStack { name, .. } => name,
        }
    }

    pub fn approx_bytes(&self) -> usize {
        match self {
            Self::Patch { before, after, .. } => before.len().saturating_add(after.len()),
            Self::FullStack { before, after, .. } => {
                let snap_bytes = |s: &LayerSnapshot| -> usize {
                    s.layers
                        .iter()
                        .map(|l| l.rgba.len())
                        .fold(0usize, usize::saturating_add)
                };
                snap_bytes(before).saturating_add(snap_bytes(after))
            }
        }
    }
}

/// Active continuous freehand stroke (keeps untouched base copy for smooth non-compounding
/// highlighter multiply & clean single-step undo commit).
pub struct ActiveStroke {
    pub name: String,
    pub layer_idx: usize,
    pub tool: ToolKind,
    pub color: (u8, u8, u8),
    pub erase_transparent: bool,
    pub size: i32,
    pub base_rgba: Vec<u8>,
    pub dirty: IRect,
    pub start_pt: (f32, f32),
    pub last_pt: (f32, f32),
}

/// Movable floating pixel region (selection move / paste).
#[derive(Debug, Clone)]
pub struct FloatingPiece {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
    /// Full layer stack snapshot before lifting/pasting so Esc/Ctrl+Z restores cleanly.
    pub before_snapshot: LayerSnapshot,
    pub label: String,
    pub is_pasted: bool,
}

impl FloatingPiece {
    pub fn bounds_rect(&self) -> IRect {
        IRect::new(self.x, self.y, self.x + self.w as i32, self.y + self.h as i32)
    }

    /// Crop ONLY this floating piece to `img_rect` (in canvas image coordinates),
    /// without touching the underlying canvas! Returns `true` if trimmed.
    pub fn crop_local(&mut self, img_rect: IRect) -> bool {
        let b = self.bounds_rect();
        let r = img_rect.clamp_to_rect(b);
        if r.is_empty() || r == b {
            return false;
        }
        let lx0 = (r.x0 - self.x) as usize;
        let ly0 = (r.y0 - self.y) as usize;
        let nw = r.width() as usize;
        let nh = r.height() as usize;
        let sw = self.w as usize;
        let mut out = vec![0u8; nw * nh * 4];
        for row in 0..nh {
            let src_off = ((ly0 + row) * sw + lx0) * 4;
            let dst_off = row * nw * 4;
            out[dst_off..dst_off + nw * 4].copy_from_slice(&self.rgba[src_off..src_off + nw * 4]);
        }
        self.x = r.x0;
        self.y = r.y0;
        self.w = nw as u32;
        self.h = nh as u32;
        self.rgba = out;
        true
    }

    /// Auto-crop uniform borders inside this floating piece, returning canvas-space rect.
    pub fn trim_bounds(&self, tol_percent: i32) -> Option<IRect> {
        let local = trim_bounds_rgba(&self.rgba, self.w, self.h, tol_percent)?;
        Some(IRect::new(
            self.x + local.x0,
            self.y + local.y0,
            self.x + local.x1,
            self.y + local.y1,
        ))
    }
}

/// Porter-Duff Source-Over blend of straight-alpha source pixel `(sr, sg, sb, sa)`
/// over straight-alpha destination pixel `(dr, dg, db, da)`.
#[inline]
pub fn blend_over_rgba(dst: [u8; 4], src: [u8; 4]) -> [u8; 4] {
    let sa = src[3] as u32;
    if sa == 0 {
        return dst;
    }
    if sa == 255 || dst[3] == 0 {
        return src;
    }
    let da = dst[3] as u32;
    let inv_sa = 255 - sa;
    // out_a_255 = sa + da * (255 - sa) / 255
    let da_scaled = (da * inv_sa + 127) / 255;
    let out_a = (sa + da_scaled).min(255);
    if out_a == 0 {
        return [0, 0, 0, 0];
    }
    let r = (src[0] as u32 * sa + dst[0] as u32 * da_scaled + out_a / 2) / out_a;
    let g = (src[1] as u32 * sa + dst[1] as u32 * da_scaled + out_a / 2) / out_a;
    let b = (src[2] as u32 * sa + dst[2] as u32 * da_scaled + out_a / 2) / out_a;
    [r.min(255) as u8, g.min(255) as u8, b.min(255) as u8, out_a as u8]
}

/// Rasterise a closed free-form polygon (image coordinates) into a row-major mask local
/// to `rect`: a pixel is inside when its centre is inside the polygon (even-odd rule).
pub fn polygon_mask(pts: &[(f32, f32)], rect: IRect) -> Vec<bool> {
    let w = rect.width().max(0) as usize;
    let h = rect.height().max(0) as usize;
    let mut mask = vec![false; w * h];
    if pts.len() < 3 {
        return mask;
    }
    let mut xs: Vec<f32> = Vec::new();
    for row in 0..h {
        let cy = rect.y0 as f32 + row as f32 + 0.5;
        xs.clear();
        for i in 0..pts.len() {
            let (x0, y0) = pts[i];
            let (x1, y1) = pts[(i + 1) % pts.len()];
            if (y0 <= cy) != (y1 <= cy) {
                xs.push(x0 + (cy - y0) / (y1 - y0) * (x1 - x0));
            }
        }
        xs.sort_by(|a, b| a.total_cmp(b));
        for pair in xs.as_chunks::<2>().0 {
            // Pixel centres cx = x0 + col + 0.5 with pair[0] <= cx < pair[1].
            let c0 = ((pair[0] - rect.x0 as f32 - 0.5).ceil().max(0.0)) as usize;
            let c1 = ((pair[1] - rect.x0 as f32 - 0.5).ceil().max(0.0) as usize).min(w);
            for col in c0..c1 {
                mask[row * w + col] = true;
            }
        }
    }
    mask
}

/// Look up a free-form mask built for `rect` at canvas pixel `(px, py)`; outside is `false`.
#[inline]
pub fn mask_at(mask: &[bool], rect: IRect, px: i32, py: i32) -> bool {
    if px < rect.x0 || py < rect.y0 || px >= rect.x1 || py >= rect.y1 {
        return false;
    }
    let i = (py - rect.y0) as usize * rect.width() as usize + (px - rect.x0) as usize;
    mask.get(i).copied().unwrap_or(false)
}

/// Make every RGBA pixel of a `rect`-sized buffer outside the free-form `mask` fully transparent.
pub fn apply_mask_alpha(rgba: &mut [u8], mask: &[bool]) {
    for (px, &inside) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(mask) {
        if !inside {
            px.copy_from_slice(&[0, 0, 0, 0]);
        }
    }
}

/// Find tight content bounding box by trimming near-uniform outer borders of an RGBA buffer.
pub fn trim_bounds_rgba(rgba: &[u8], w: u32, h: u32, tol_percent: i32) -> Option<IRect> {
    let wi = w as i32;
    let hi = h as i32;
    if wi < 2 || hi < 2 || rgba.len() < (w as usize) * (h as usize) * 4 {
        return None;
    }
    let tol = (tol_percent.clamp(0, 100) * 255 + 50) / 100;
    let get = |x: i32, y: i32| -> [u8; 4] {
        let i = ((y as usize) * (w as usize) + (x as usize)) * 4;
        [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
    };
    let similar = |a: [u8; 4], b: [u8; 4]| -> bool {
        (a[0] as i32 - b[0] as i32).abs() <= tol
            && (a[1] as i32 - b[1] as i32).abs() <= tol
            && (a[2] as i32 - b[2] as i32).abs() <= tol
            && (a[3] as i32 - b[3] as i32).abs() <= tol
    };

    let top_c = get(0, 0);
    let mut y0 = 0;
    while y0 < hi - 1 && (0..wi).all(|x| similar(get(x, y0), top_c)) {
        y0 += 1;
    }
    let bot_c = get(0, hi - 1);
    let mut y1 = hi;
    while y1 > y0 + 1 && (0..wi).all(|x| similar(get(x, y1 - 1), bot_c)) {
        y1 -= 1;
    }
    let left_c = get(0, y0);
    let mut x0 = 0;
    while x0 < wi - 1 && (y0..y1).all(|y| similar(get(x0, y), left_c)) {
        x0 += 1;
    }
    let right_c = get(wi - 1, y0);
    let mut x1 = wi;
    while x1 > x0 + 1 && (y0..y1).all(|y| similar(get(x1 - 1, y), right_c)) {
        x1 -= 1;
    }
    if x0 == 0 && y0 == 0 && x1 == wi && y1 == hi {
        return None;
    }
    Some(IRect::new(x0, y0, x1, y1))
}

pub struct Canvas {
    pub w: u32,
    pub h: u32,
    /// Composited RGBA cache (`w * h * 4`) of all visible layers bottom-to-top.
    pub rgba: Vec<u8>,
    pub layers: Vec<Layer>,
    pub active_layer: usize,
    pub next_layer_id: u64,
    pub undo_stack: Vec<UndoEntry>,
    pub redo_stack: Vec<UndoEntry>,
    pub modified: bool,
    pub untouched: bool,
    pub path: Option<PathBuf>,
    pub file_size: Option<u64>,
    pub active_stroke: Option<ActiveStroke>,
}

/// Compute the exact integer canvas pixel bounding box `[x0, y0, x1, y1)` (half-open)
/// stamped by a single click of a square freehand tool (`Pencil`, `Eraser`, `Highlighter`)
/// at canvas float coordinates `(x, y)` with brush `size`.
pub fn square_stamp_bounds(tool: ToolKind, x: f32, y: f32, size: i32) -> Option<IRect> {
    let sz = size.max(1);
    match tool {
        ToolKind::Pencil | ToolKind::Eraser => {
            let cx = x.floor() as i32;
            let cy = y.floor() as i32;
            let half_lo = (sz - 1) / 2;
            let half_hi = sz - 1 - half_lo;
            Some(IRect::new(
                cx - half_lo,
                cy - half_lo,
                cx + half_hi + 1,
                cy + half_hi + 1,
            ))
        }
        ToolKind::Highlighter => {
            let r = (sz as f32) * 0.5;
            let axis_bounds = |pos: f32| -> (i32, i32) {
                let mut lo = (pos - r - 0.5).ceil() as i32;
                let mut hi = (pos + r - 0.5).floor() as i32 + 1;
                while ((lo - 1) as f32 + 0.5 - pos).abs() <= r {
                    lo -= 1;
                }
                while lo < hi && (lo as f32 + 0.5 - pos).abs() > r {
                    lo += 1;
                }
                while (hi as f32 + 0.5 - pos).abs() <= r {
                    hi += 1;
                }
                while hi > lo && ((hi - 1) as f32 + 0.5 - pos).abs() > r {
                    hi -= 1;
                }
                (lo, hi.max(lo + 1))
            };
            let (x0, x1) = axis_bounds(x);
            let (y0, y1) = axis_bounds(y);
            Some(IRect::new(x0, y0, x1, y1))
        }
        _ => None,
    }
}

impl Canvas {
    pub fn new(w: u32, h: u32) -> Self {
        let w = w.max(1);
        let h = h.max(1);
        let rgba = vec![255u8; (w as usize) * (h as usize) * 4];
        let bg = Layer {
            id: 1,
            name: "Background".into(),
            rgba: rgba.clone(),
            visible: true,
            opacity: 255,
        };
        Self {
            w,
            h,
            rgba,
            layers: vec![bg],
            active_layer: 0,
            next_layer_id: 2,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            modified: false,
            untouched: true,
            path: None,
            file_size: None,
            active_stroke: None,
        }
    }

    pub fn from_rgba(w: u32, h: u32, rgba: Vec<u8>) -> Self {
        let w = w.max(1);
        let h = h.max(1);
        let expected = (w as usize) * (h as usize) * 4;
        let buf = if rgba.len() == expected {
            rgba
        } else {
            vec![255u8; expected]
        };
        let bg = Layer {
            id: 1,
            name: "Background".into(),
            rgba: buf.clone(),
            visible: true,
            opacity: 255,
        };
        Self {
            w,
            h,
            rgba: buf,
            layers: vec![bg],
            active_layer: 0,
            next_layer_id: 2,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            modified: false,
            untouched: false,
            path: None,
            file_size: None,
            active_stroke: None,
        }
    }

    pub fn snapshot(&self) -> LayerSnapshot {
        LayerSnapshot {
            w: self.w,
            h: self.h,
            layers: self.layers.clone(),
            active_layer: self.active_layer,
        }
    }

    pub fn restore_snapshot(&mut self, snap: &LayerSnapshot) {
        self.w = snap.w;
        self.h = snap.h;
        self.layers = snap.layers.clone();
        self.active_layer = snap.active_layer.min(self.layers.len().saturating_sub(1));
        self.recomposite_all();
    }

    pub fn active_layer_ref(&self) -> &Layer {
        let idx = self.active_layer.min(self.layers.len().saturating_sub(1));
        &self.layers[idx]
    }

    pub fn active_layer_visible(&self) -> bool {
        self.active_layer_ref().visible
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn undo_name(&self) -> Option<&str> {
        self.undo_stack.last().map(|u| u.name())
    }

    pub fn redo_name(&self) -> Option<&str> {
        self.redo_stack.last().map(|u| u.name())
    }

    /// Recomposite `rect` from all visible layers (bottom-to-top) into `self.rgba`.
    pub fn recomposite_rect(&mut self, rect: IRect) {
        let r = rect.clamp(self.w as i32, self.h as i32);
        if r.is_empty() {
            return;
        }
        let expected = (self.w as usize) * (self.h as usize) * 4;
        if self.rgba.len() != expected {
            self.rgba.resize(expected, 0);
        }
        let stride = self.w as usize * 4;
        let rw = r.width() as usize;

        // Ultra-fast single-layer opaque path
        if self.layers.len() == 1 && self.layers[0].visible && self.layers[0].opacity == 255 {
            let src = &self.layers[0].rgba;
            for py in r.y0..r.y1 {
                let off = (py as usize) * stride + (r.x0 as usize) * 4;
                self.rgba[off..off + rw * 4].copy_from_slice(&src[off..off + rw * 4]);
            }
            return;
        }

        // Clear dirty rect to transparent first
        for py in r.y0..r.y1 {
            let off = (py as usize) * stride + (r.x0 as usize) * 4;
            self.rgba[off..off + rw * 4].fill(0);
        }

        // Alpha-over composite each visible layer bottom -> top
        for layer in &self.layers {
            if !layer.visible || layer.opacity == 0 {
                continue;
            }
            let op = layer.opacity as u32;
            for py in r.y0..r.y1 {
                let row_off = (py as usize) * stride;
                for px in r.x0..r.x1 {
                    let i = row_off + (px as usize) * 4;
                    let sa_raw = layer.rgba[i + 3] as u32;
                    if sa_raw == 0 {
                        continue;
                    }
                    let sa = if op == 255 {
                        sa_raw
                    } else {
                        (sa_raw * op + 127) / 255
                    };
                    if sa == 0 {
                        continue;
                    }
                    if sa == 255 {
                        self.rgba[i] = layer.rgba[i];
                        self.rgba[i + 1] = layer.rgba[i + 1];
                        self.rgba[i + 2] = layer.rgba[i + 2];
                        self.rgba[i + 3] = 255;
                    } else {
                        let dst = [
                            self.rgba[i],
                            self.rgba[i + 1],
                            self.rgba[i + 2],
                            self.rgba[i + 3],
                        ];
                        let src = [layer.rgba[i], layer.rgba[i + 1], layer.rgba[i + 2], sa as u8];
                        let out = blend_over_rgba(dst, src);
                        self.rgba[i..i + 4].copy_from_slice(&out);
                    }
                }
            }
        }
    }

    pub fn recomposite_all(&mut self) {
        let w = self.w as i32;
        let h = self.h as i32;
        self.recomposite_rect(IRect::new(0, 0, w, h));
    }

    // -----------------------------------------------------------------------
    // Layer Management Operations (All Undoable!)
    // -----------------------------------------------------------------------

    pub fn set_active_layer(&mut self, idx: usize) {
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        if !self.layers.is_empty() {
            self.active_layer = idx.min(self.layers.len() - 1);
        }
    }

    pub fn add_layer(&mut self, custom_name: Option<String>) -> usize {
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        let name = custom_name.unwrap_or_else(|| format!("Layer {}", id - 1));
        let insert_at = (self.active_layer + 1).min(self.layers.len());
        let layer = Layer {
            id,
            name,
            rgba: vec![0u8; (self.w as usize) * (self.h as usize) * 4],
            visible: true,
            opacity: 255,
        };
        self.layers.insert(insert_at, layer);
        self.active_layer = insert_at;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Add layer".into(),
            before,
            after,
        });
        insert_at
    }

    /// Add a new layer above active containing `piece_rgba` placed at `(x, y)`.
    pub fn add_layer_from_rgba(
        &mut self,
        name: String,
        x: i32,
        y: i32,
        pw: u32,
        ph: u32,
        piece_rgba: &[u8],
    ) -> usize {
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        self.add_layer_from_rgba_with_before(before, name, x, y, pw, ph, piece_rgba)
    }

    /// Like `add_layer_from_rgba`, but uses a caller-provided `before` snapshot so
    /// a preceding canvas expansion and layer creation undo atomically in one step.
    #[allow(clippy::too_many_arguments)]
    pub fn add_layer_from_rgba_with_before(
        &mut self,
        before: LayerSnapshot,
        name: String,
        x: i32,
        y: i32,
        pw: u32,
        ph: u32,
        piece_rgba: &[u8],
    ) -> usize {
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        let insert_at = (self.active_layer + 1).min(self.layers.len());
        let mut buf = vec![0u8; (self.w as usize) * (self.h as usize) * 4];
        let cw = self.w as i32;
        let ch = self.h as i32;
        for ry in 0..ph as i32 {
            let dy = y + ry;
            if dy < 0 || dy >= ch {
                continue;
            }
            for rx in 0..pw as i32 {
                let dx = x + rx;
                if dx < 0 || dx >= cw {
                    continue;
                }
                let si = ((ry as usize) * (pw as usize) + (rx as usize)) * 4;
                let di = ((dy as usize) * (self.w as usize) + (dx as usize)) * 4;
                if si + 4 <= piece_rgba.len() {
                    buf[di..di + 4].copy_from_slice(&piece_rgba[si..si + 4]);
                }
            }
        }
        let layer = Layer {
            id,
            name,
            rgba: buf,
            visible: true,
            opacity: 255,
        };
        self.layers.insert(insert_at, layer);
        self.active_layer = insert_at;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Paste as layer".into(),
            before,
            after,
        });
        insert_at
    }

    pub fn delete_layer(&mut self, idx: usize) -> bool {
        if self.layers.len() <= 1 || idx >= self.layers.len() {
            return false;
        }
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        self.layers.remove(idx);
        if self.active_layer >= self.layers.len() {
            self.active_layer = self.layers.len() - 1;
        } else if self.active_layer > idx {
            self.active_layer -= 1;
        }
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Delete layer".into(),
            before,
            after,
        });
        true
    }

    pub fn duplicate_layer(&mut self, idx: usize) -> Option<usize> {
        if idx >= self.layers.len() {
            return None;
        }
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        let mut dup = self.layers[idx].clone();
        dup.id = id;
        dup.name = format!("{} copy", dup.name);
        let insert_at = idx + 1;
        self.layers.insert(insert_at, dup);
        self.active_layer = insert_at;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Duplicate layer".into(),
            before,
            after,
        });
        Some(insert_at)
    }

    pub fn move_layer_up(&mut self, idx: usize) -> bool {
        if idx + 1 >= self.layers.len() {
            return false;
        }
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        self.layers.swap(idx, idx + 1);
        if self.active_layer == idx {
            self.active_layer = idx + 1;
        } else if self.active_layer == idx + 1 {
            self.active_layer = idx;
        }
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Move layer up".into(),
            before,
            after,
        });
        true
    }

    pub fn move_layer_down(&mut self, idx: usize) -> bool {
        if idx == 0 || idx >= self.layers.len() {
            return false;
        }
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        self.layers.swap(idx, idx - 1);
        if self.active_layer == idx {
            self.active_layer = idx - 1;
        } else if self.active_layer == idx - 1 {
            self.active_layer = idx;
        }
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Move layer down".into(),
            before,
            after,
        });
        true
    }

    pub fn merge_down(&mut self, idx: usize) -> bool {
        if idx == 0 || idx >= self.layers.len() {
            return false;
        }
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        let top = self.layers.remove(idx);
        let bot = &mut self.layers[idx - 1];
        if top.visible && top.opacity > 0 {
            let op = top.opacity as u32;
            for (d, s) in bot.rgba.as_chunks_mut::<4>().0.iter_mut().zip(top.rgba.as_chunks::<4>().0.iter()) {
                let sa = if op == 255 {
                    s[3]
                } else {
                    ((s[3] as u32 * op + 127) / 255) as u8
                };
                if sa == 0 {
                    continue;
                }
                let out = blend_over_rgba([d[0], d[1], d[2], d[3]], [s[0], s[1], s[2], sa]);
                d.copy_from_slice(&out);
            }
        }
        self.active_layer = idx - 1;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Merge down".into(),
            before,
            after,
        });
        true
    }

    pub fn flatten_layers(&mut self) -> bool {
        if self.layers.len() <= 1 {
            return false;
        }
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let before = self.snapshot();
        self.recomposite_all();
        let id = self.next_layer_id;
        self.next_layer_id += 1;
        self.layers = vec![Layer {
            id,
            name: "Background".into(),
            rgba: self.rgba.clone(),
            visible: true,
            opacity: 255,
        }];
        self.active_layer = 0;
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Flatten layers".into(),
            before,
            after,
        });
        true
    }

    pub fn toggle_layer_visible(&mut self, idx: usize) -> bool {
        if idx >= self.layers.len() {
            return false;
        }
        self.layers[idx].visible = !self.layers[idx].visible;
        self.modified = true;
        self.recomposite_all();
        true
    }

    pub fn set_layer_opacity(&mut self, idx: usize, opacity: u8) {
        if idx >= self.layers.len() || self.layers[idx].opacity == opacity {
            return;
        }
        self.layers[idx].opacity = opacity;
        self.modified = true;
        self.recomposite_all();
    }

    // -----------------------------------------------------------------------
    // Pixel & Rect Helpers (Active Layer vs Composited)
    // -----------------------------------------------------------------------

    /// Copy rect from the COMPOSITED image (used by selection copy).
    pub fn copy_rect(&self, rect: IRect) -> Vec<u8> {
        copy_rect_from_buf(&self.rgba, self.w, self.h, rect)
    }

    /// Copy rect from the ACTIVE layer (used by undo patches & lifting selections).
    pub fn copy_active_layer_rect(&self, rect: IRect) -> Vec<u8> {
        let idx = self.active_layer.min(self.layers.len().saturating_sub(1));
        copy_rect_from_buf(&self.layers[idx].rgba, self.w, self.h, rect)
    }

    fn write_layer_rect(&mut self, layer_idx: usize, rect: IRect, src: &[u8]) {
        if layer_idx >= self.layers.len() {
            return;
        }
        write_rect_to_buf(&mut self.layers[layer_idx].rgba, self.w, self.h, rect, src);
        self.recomposite_rect(rect);
    }

    pub fn total_undo_bytes(&self) -> usize {
        self.undo_stack
            .iter()
            .map(UndoEntry::approx_bytes)
            .fold(0usize, usize::saturating_add)
    }

    fn enforce_undo_budget(&mut self) {
        self.enforce_undo_budget_cap(MAX_UNDO_STEPS, MAX_UNDO_BYTES);
    }

    pub(crate) fn enforce_undo_budget_cap(&mut self, max_steps: usize, max_bytes: usize) {
        while !self.undo_stack.is_empty()
            && (self.undo_stack.len() > max_steps || self.total_undo_bytes() > max_bytes)
        {
            self.undo_stack.remove(0);
        }
    }

    pub fn push_undo(&mut self, entry: UndoEntry) {
        self.undo_stack.push(entry);
        self.enforce_undo_budget();
        self.redo_stack.clear();
        self.modified = true;
        self.untouched = false;
    }

    pub fn do_undo(&mut self) -> bool {
        if self.active_stroke.is_some() {
            self.cancel_stroke();
            return true;
        }
        let Some(entry) = self.undo_stack.pop() else {
            return false;
        };
        match &entry {
            UndoEntry::Patch {
                layer_idx,
                rect,
                before,
                ..
            } => {
                self.write_layer_rect(*layer_idx, *rect, before);
            }
            UndoEntry::FullStack { before, .. } => {
                self.restore_snapshot(before);
            }
        }
        self.redo_stack.push(entry);
        self.modified = true;
        true
    }

    pub fn do_redo(&mut self) -> bool {
        let Some(entry) = self.redo_stack.pop() else {
            return false;
        };
        match &entry {
            UndoEntry::Patch {
                layer_idx,
                rect,
                after,
                ..
            } => {
                self.write_layer_rect(*layer_idx, *rect, after);
            }
            UndoEntry::FullStack { after, .. } => {
                self.restore_snapshot(after);
            }
        }
        self.undo_stack.push(entry);
        self.enforce_undo_budget();
        self.modified = true;
        true
    }

    /// Read pixel from the COMPOSITED image.
    #[inline]
    pub fn get_rgba(&self, x: i32, y: i32) -> [u8; 4] {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h {
            return [255, 255, 255, 255];
        }
        let i = ((y as usize) * (self.w as usize) + (x as usize)) * 4;
        [self.rgba[i], self.rgba[i + 1], self.rgba[i + 2], self.rgba[i + 3]]
    }

    #[inline]
    pub fn get_rgb(&self, x: i32, y: i32) -> (u8, u8, u8) {
        let p = self.get_rgba(x, y);
        (p[0], p[1], p[2])
    }

    /// Read pixel from the ACTIVE layer.
    #[inline]
    pub fn get_layer_rgba(&self, x: i32, y: i32) -> [u8; 4] {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h {
            return [0, 0, 0, 0];
        }
        let layer = self.active_layer_ref();
        let i = ((y as usize) * (self.w as usize) + (x as usize)) * 4;
        [layer.rgba[i], layer.rgba[i + 1], layer.rgba[i + 2], layer.rgba[i + 3]]
    }

    /// Write pixel directly to the ACTIVE layer (caller must call `recomposite_rect`).
    #[inline]
    pub fn set_layer_rgba_raw(&mut self, x: i32, y: i32, c: [u8; 4]) {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h {
            return;
        }
        let idx = self.active_layer.min(self.layers.len().saturating_sub(1));
        let i = ((y as usize) * (self.w as usize) + (x as usize)) * 4;
        self.layers[idx].rgba[i..i + 4].copy_from_slice(&c);
    }

    /// Porter-Duff Source-Over blend onto the ACTIVE layer (caller must call `recomposite_rect`).
    #[inline]
    pub fn blend_layer_pixel_raw(&mut self, x: i32, y: i32, rgb: (u8, u8, u8), alpha: f32) {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h || alpha <= 0.001 {
            return;
        }
        let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
        if a == 0 {
            return;
        }
        let idx = self.active_layer.min(self.layers.len().saturating_sub(1));
        let i = ((y as usize) * (self.w as usize) + (x as usize)) * 4;
        let buf = &mut self.layers[idx].rgba;
        let dst = [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]];
        let out = blend_over_rgba(dst, [rgb.0, rgb.1, rgb.2, a]);
        buf[i..i + 4].copy_from_slice(&out);
    }

    // -----------------------------------------------------------------------
    // Continuous Freehand Strokes (Pencil / Brush / Highlighter / Eraser)
    // -----------------------------------------------------------------------

    pub fn begin_stroke(&mut self, tool: ToolKind, x: f32, y: f32, size: i32, color: (u8, u8, u8)) {
        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        let layer_idx = self.active_layer.min(self.layers.len().saturating_sub(1));
        // On upper transparent layers, Eraser erases to transparent so underlying layers show through;
        // on Background layer (index 0), Eraser paints white (classic Paint behavior).
        let erase_transparent = tool == ToolKind::Eraser && layer_idx > 0;
        let col = if tool == ToolKind::Eraser {
            (255, 255, 255)
        } else {
            color
        };
        let sz = size.max(1);
        let base_rgba = self.layers[layer_idx].rgba.clone();
        self.active_stroke = Some(ActiveStroke {
            name: tool.raw_label().to_string(),
            layer_idx,
            tool,
            color: col,
            erase_transparent,
            size: sz,
            base_rgba,
            dirty: IRect::new(0, 0, 0, 0),
            start_pt: (x, y),
            last_pt: (x, y),
        });
        self.stroke_segment(x, y, x, y);
    }

    pub fn continue_stroke(&mut self, mut x: f32, mut y: f32, shift: bool) {
        let Some((sx, sy, lx, ly)) = self
            .active_stroke
            .as_ref()
            .map(|s| (s.start_pt.0, s.start_pt.1, s.last_pt.0, s.last_pt.1))
        else {
            return;
        };
        if shift {
            if (x - sx).abs() >= (y - sy).abs() {
                y = sy;
            } else {
                x = sx;
            }
        }
        self.stroke_segment(lx, ly, x, y);
        if let Some(ref mut st) = self.active_stroke {
            st.last_pt = (x, y);
        }
    }

    fn stroke_segment(&mut self, x0: f32, y0: f32, x1: f32, y1: f32) {
        let Some((layer_idx, tool, color, erase_transparent, size)) = self
            .active_stroke
            .as_ref()
            .map(|s| (s.layer_idx, s.tool, s.color, s.erase_transparent, s.size))
        else {
            return;
        };
        let r = (size as f32) * 0.5;
        let pad = (r + 2.0).ceil() as i32;
        let seg_rect = IRect::new(
            (x0.min(x1).floor() as i32) - pad,
            (y0.min(y1).floor() as i32) - pad,
            (x0.max(x1).ceil() as i32) + pad + 1,
            (y0.max(y1).ceil() as i32) + pad + 1,
        )
        .clamp(self.w as i32, self.h as i32);
        if seg_rect.is_empty() {
            return;
        }
        if let Some(ref mut st) = self.active_stroke {
            st.dirty = st.dirty.union(seg_rect);
        }

        match tool {
            ToolKind::Pencil | ToolKind::Eraser => {
                let fill = if erase_transparent {
                    [0, 0, 0, 0]
                } else {
                    [color.0, color.1, color.2, 255]
                };
                let dist = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
                let steps = dist.ceil().max(1.0) as i32;
                for i in 0..=steps {
                    let t = i as f32 / steps as f32;
                    let tx = x0 + (x1 - x0) * t;
                    let ty = y0 + (y1 - y0) * t;
                    if let Some(rect) = square_stamp_bounds(tool, tx, ty, size) {
                        for py in rect.y0..rect.y1 {
                            for px in rect.x0..rect.x1 {
                                self.set_layer_rgba_raw(px, py, fill);
                            }
                        }
                    }
                }
            }
            ToolKind::Brush => {
                let dx = x1 - x0;
                let dy = y1 - y0;
                let len2 = dx * dx + dy * dy;
                for py in seg_rect.y0..seg_rect.y1 {
                    let fy = py as f32 + 0.5;
                    for px in seg_rect.x0..seg_rect.x1 {
                        let fx = px as f32 + 0.5;
                        let dist = if len2 < 1e-6 {
                            ((fx - x0).powi(2) + (fy - y0).powi(2)).sqrt()
                        } else {
                            let t = (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0);
                            let cx = x0 + t * dx;
                            let cy = y0 + t * dy;
                            ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt()
                        };
                        let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
                        if cov > 0.0 {
                            self.blend_layer_pixel_raw(px, py, color, cov);
                        }
                    }
                }
            }
            ToolKind::Highlighter => {
                let base_ptr = self.active_stroke.as_ref().map(|s| s.base_rgba.as_ptr());
                let Some(base_ptr) = base_ptr else { return };
                let dx = x1 - x0;
                let dy = y1 - y0;
                let len2 = dx * dx + dy * dy;
                let w_usize = self.w as usize;
                let lbuf = &mut self.layers[layer_idx].rgba;
                for py in seg_rect.y0..seg_rect.y1 {
                    let fy = py as f32 + 0.5;
                    for px in seg_rect.x0..seg_rect.x1 {
                        let fx = px as f32 + 0.5;
                        let dist = if len2 < 1e-6 {
                            (fx - x0).abs().max((fy - y0).abs())
                        } else {
                            let t = (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0);
                            let cx = x0 + t * dx;
                            let cy = y0 + t * dy;
                            ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt()
                        };
                        if dist <= r {
                            let idx = ((py as usize) * w_usize + (px as usize)) * 4;
                            // SAFETY: `base_rgba` has the exact same length as `lbuf`.
                            let (br, bg, bb, ba) = unsafe {
                                (
                                    *base_ptr.add(idx) as u32,
                                    *base_ptr.add(idx + 1) as u32,
                                    *base_ptr.add(idx + 2) as u32,
                                    *base_ptr.add(idx + 3),
                                )
                            };
                            if ba == 0 {
                                // Translucent highlight on transparent upper layer
                                lbuf[idx] = color.0;
                                lbuf[idx + 1] = color.1;
                                lbuf[idx + 2] = color.2;
                                lbuf[idx + 3] = 115;
                            } else {
                                lbuf[idx] = ((br * color.0 as u32 + 127) / 255) as u8;
                                lbuf[idx + 1] = ((bg * color.1 as u32 + 127) / 255) as u8;
                                lbuf[idx + 2] = ((bb * color.2 as u32 + 127) / 255) as u8;
                                lbuf[idx + 3] = ba;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        self.recomposite_rect(seg_rect);
    }

    pub fn commit_stroke(&mut self) {
        let Some(st) = self.active_stroke.take() else {
            return;
        };
        let rect = st.dirty.clamp(self.w as i32, self.h as i32);
        if rect.is_empty() || st.layer_idx >= self.layers.len() {
            return;
        }
        let before = copy_rect_from_buf(&st.base_rgba, self.w, self.h, rect);
        let after = copy_rect_from_buf(&self.layers[st.layer_idx].rgba, self.w, self.h, rect);
        self.push_undo(UndoEntry::Patch {
            name: st.name,
            layer_idx: st.layer_idx,
            rect,
            before,
            after,
        });
    }

    pub fn cancel_stroke(&mut self) {
        if let Some(st) = self.active_stroke.take() {
            if st.layer_idx < self.layers.len() {
                self.layers[st.layer_idx].rgba = st.base_rgba;
                self.recomposite_all();
            }
        }
    }

    // -----------------------------------------------------------------------
    // BFS Flood Fill with Channel Tolerance (Active Layer)
    // -----------------------------------------------------------------------

    pub fn flood_fill(&mut self, sx: i32, sy: i32, fill_rgb: (u8, u8, u8), tol_percent: i32) -> bool {
        if sx < 0 || sy < 0 || sx as u32 >= self.w || sy as u32 >= self.h {
            return false;
        }
        let orig = self.get_layer_rgba(sx, sy);
        let target = [fill_rgb.0, fill_rgb.1, fill_rgb.2, 255];
        let tol = (tol_percent.clamp(0, 100) * 255 + 50) / 100;
        if tol == 0 && orig == target {
            return false;
        }
        let w = self.w as i32;
        let h = self.h as i32;
        let mut visited = vec![0u8; (w as usize) * (h as usize)];
        let mut mask_pts: Vec<(i32, i32)> = Vec::new();
        let mut q = VecDeque::new();
        q.push_back((sx, sy));
        visited[(sy as usize) * (w as usize) + (sx as usize)] = 1;

        let mut min_x = sx;
        let mut max_x = sx;
        let mut min_y = sy;
        let mut max_y = sy;

        while let Some((x, y)) = q.pop_front() {
            let p = self.get_layer_rgba(x, y);
            let diff = (p[0] as i32 - orig[0] as i32)
                .abs()
                .max((p[1] as i32 - orig[1] as i32).abs())
                .max((p[2] as i32 - orig[2] as i32).abs())
                .max((p[3] as i32 - orig[3] as i32).abs());
            if diff > tol {
                continue;
            }
            mask_pts.push((x, y));
            if x < min_x { min_x = x; }
            if x > max_x { max_x = x; }
            if y < min_y { min_y = y; }
            if y > max_y { max_y = y; }

            for (nx, ny) in [(x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)] {
                if nx >= 0 && ny >= 0 && nx < w && ny < h {
                    let idx = (ny as usize) * (w as usize) + (nx as usize);
                    if visited[idx] == 0 {
                        visited[idx] = 1;
                        q.push_back((nx, ny));
                    }
                }
            }
        }
        if mask_pts.is_empty() {
            return false;
        }
        let rect = IRect::new(min_x, min_y, max_x + 1, max_y + 1);
        let layer_idx = self.active_layer;
        let before = self.copy_active_layer_rect(rect);
        for (x, y) in mask_pts {
            self.set_layer_rgba_raw(x, y, target);
        }
        let after = self.copy_active_layer_rect(rect);
        if before == after {
            return false;
        }
        self.recomposite_rect(rect);
        self.push_undo(UndoEntry::Patch {
            name: "Fill".into(),
            layer_idx,
            rect,
            before,
            after,
        });
        true
    }

    // -----------------------------------------------------------------------
    // Shapes (Line, Arrow, Rect, Ellipse) with Outline / Fill / Both + AA
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn commit_shape(
        &mut self,
        tool: ToolKind,
        a: (f32, f32),
        b: (f32, f32),
        width: i32,
        c1: (u8, u8, u8),
        c2: (u8, u8, u8),
        mode: ShapeMode,
        smooth: bool,
    ) {
        if ((b.0 - a.0).abs() + (b.1 - a.1).abs()) < 1.0 {
            return;
        }
        let w = width.max(1) as f32;
        let margin = (w * 3.5 + 16.0).ceil() as i32;
        let rect = IRect::new(
            a.0.min(b.0).floor() as i32 - margin,
            a.1.min(b.1).floor() as i32 - margin,
            a.0.max(b.0).ceil() as i32 + margin + 1,
            a.1.max(b.1).ceil() as i32 + margin + 1,
        )
        .clamp(self.w as i32, self.h as i32);
        if rect.is_empty() {
            return;
        }
        let layer_idx = self.active_layer;
        let before = self.copy_active_layer_rect(rect);
        self.draw_shape_raw(tool, a, b, w, c1, c2, mode, smooth);
        let after = self.copy_active_layer_rect(rect);
        self.recomposite_rect(rect);
        self.push_undo(UndoEntry::Patch {
            name: tool.label().into(),
            layer_idx,
            rect,
            before,
            after,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_shape_raw(
        &mut self,
        tool: ToolKind,
        a: (f32, f32),
        b: (f32, f32),
        width: f32,
        c1: (u8, u8, u8),
        c2: (u8, u8, u8),
        mode: ShapeMode,
        smooth: bool,
    ) {
        match tool {
            ToolKind::Line => self.draw_line_raw(a, b, width, c1, smooth),
            ToolKind::Arrow => {
                let dx = b.0 - a.0;
                let dy = b.1 - a.1;
                let len = (dx * dx + dy * dy).sqrt();
                if len < 0.5 {
                    return;
                }
                let mut head = (width * 3.2).max(8.0);
                let mut half = (width * 1.9).max(4.0);
                if head > len * 0.9 {
                    let k = len * 0.9 / head;
                    head *= k;
                    half *= k;
                }
                let ux = dx / len;
                let uy = dy / len;
                let base = (b.0 - ux * head, b.1 - uy * head);
                let stem_end = (b.0 - ux * head * 0.8, b.1 - uy * head * 0.8);
                self.draw_line_raw(a, stem_end, width, c1, smooth);
                let tri = [
                    b,
                    (base.0 - uy * half, base.1 + ux * half),
                    (base.0 + uy * half, base.1 - ux * half),
                ];
                self.fill_polygon_raw(&tri, c1, smooth);
            }
            ToolKind::Rect => {
                let x0 = a.0.min(b.0).floor() as i32;
                let y0 = a.1.min(b.1).floor() as i32;
                let x1 = a.0.max(b.0).ceil() as i32;
                let y1 = a.1.max(b.1).ceil() as i32;
                if mode == ShapeMode::Fill || mode == ShapeMode::Both {
                    let fc = if mode == ShapeMode::Fill { c1 } else { c2 };
                    for py in y0..=y1 {
                        for px in x0..=x1 {
                            self.set_layer_rgba_raw(px, py, [fc.0, fc.1, fc.2, 255]);
                        }
                    }
                }
                if mode == ShapeMode::Outline || mode == ShapeMode::Both {
                    let t = width.round().max(1.0) as i32;
                    let half_lo = (t - 1) / 2;
                    let half_hi = t - 1 - half_lo;
                    for py in (y0 - half_lo)..=(y0 + half_hi) {
                        for px in (x0 - half_lo)..=(x1 + half_hi) {
                            self.set_layer_rgba_raw(px, py, [c1.0, c1.1, c1.2, 255]);
                        }
                    }
                    for py in (y1 - half_lo)..=(y1 + half_hi) {
                        for px in (x0 - half_lo)..=(x1 + half_hi) {
                            self.set_layer_rgba_raw(px, py, [c1.0, c1.1, c1.2, 255]);
                        }
                    }
                    for py in (y0 - half_lo)..=(y1 + half_hi) {
                        for px in (x0 - half_lo)..=(x0 + half_hi) {
                            self.set_layer_rgba_raw(px, py, [c1.0, c1.1, c1.2, 255]);
                        }
                        for px in (x1 - half_lo)..=(x1 + half_hi) {
                            self.set_layer_rgba_raw(px, py, [c1.0, c1.1, c1.2, 255]);
                        }
                    }
                }
            }
            ToolKind::Ellipse => {
                let x0 = a.0.min(b.0);
                let y0 = a.1.min(b.1);
                let x1 = a.0.max(b.0);
                let y1 = a.1.max(b.1);
                let cx = (x0 + x1) * 0.5;
                let cy = (y0 + y1) * 0.5;
                let rx = ((x1 - x0) * 0.5).max(0.5);
                let ry = ((y1 - y0) * 0.5).max(0.5);
                let half_w = width * 0.5;
                let pad = (half_w + 2.0).ceil() as i32;
                let ix0 = (x0.floor() as i32 - pad).max(0);
                let iy0 = (y0.floor() as i32 - pad).max(0);
                let ix1 = (x1.ceil() as i32 + pad).min(self.w as i32 - 1);
                let iy1 = (y1.ceil() as i32 + pad).min(self.h as i32 - 1);
                for py in iy0..=iy1 {
                    let dy = py as f32 + 0.5 - cy;
                    for px in ix0..=ix1 {
                        let dx = px as f32 + 0.5 - cx;
                        let nx = dx / rx;
                        let ny = dy / ry;
                        let k0 = (nx * nx + ny * ny).sqrt();
                        let gx = dx / (rx * rx);
                        let gy = dy / (ry * ry);
                        let grad = (gx * gx + gy * gy).sqrt().max(1e-5);
                        let sd = if k0 < 1e-5 {
                            -rx.min(ry)
                        } else {
                            k0 * (k0 - 1.0) / grad
                        };
                        if mode == ShapeMode::Fill || mode == ShapeMode::Both {
                            let fc = if mode == ShapeMode::Fill { c1 } else { c2 };
                            let cov = if smooth { (0.5 - sd).clamp(0.0, 1.0) } else if sd <= 0.0 { 1.0 } else { 0.0 };
                            if cov > 0.0 {
                                self.blend_layer_pixel_raw(px, py, fc, cov);
                            }
                        }
                        if mode == ShapeMode::Outline || mode == ShapeMode::Both {
                            let edge_d = sd.abs() - half_w;
                            let cov = if smooth { (0.5 - edge_d).clamp(0.0, 1.0) } else if edge_d <= 0.0 { 1.0 } else { 0.0 };
                            if cov > 0.0 {
                                self.blend_layer_pixel_raw(px, py, c1, cov);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn draw_line_raw(&mut self, p0: (f32, f32), p1: (f32, f32), width: f32, c: (u8, u8, u8), smooth: bool) {
        let (x0, y0) = p0;
        let (x1, y1) = p1;
        let r = (width * 0.5).max(0.5);
        let pad = (r + 2.0).ceil() as i32;
        let ix0 = (x0.min(x1).floor() as i32 - pad).max(0);
        let iy0 = (y0.min(y1).floor() as i32 - pad).max(0);
        let ix1 = (x0.max(x1).ceil() as i32 + pad).min(self.w as i32 - 1);
        let iy1 = (y0.max(y1).ceil() as i32 + pad).min(self.h as i32 - 1);
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len2 = dx * dx + dy * dy;
        for py in iy0..=iy1 {
            let fy = py as f32 + 0.5;
            for px in ix0..=ix1 {
                let fx = px as f32 + 0.5;
                let dist = if len2 < 1e-6 {
                    ((fx - x0).powi(2) + (fy - y0).powi(2)).sqrt()
                } else {
                    let t = (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0);
                    let cx = x0 + t * dx;
                    let cy = y0 + t * dy;
                    ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt()
                };
                let cov = if smooth { (r + 0.5 - dist).clamp(0.0, 1.0) } else if dist <= r { 1.0 } else { 0.0 };
                if cov > 0.0 {
                    self.blend_layer_pixel_raw(px, py, c, cov);
                }
            }
        }
    }

    fn fill_polygon_raw(&mut self, pts: &[(f32, f32)], c: (u8, u8, u8), smooth: bool) {
        if pts.len() < 3 {
            return;
        }
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &(x, y) in pts {
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        let x0 = (min_x.floor() as i32).max(0);
        let x1 = (max_x.ceil() as i32).min(self.w as i32 - 1);
        let y0 = (min_y.floor() as i32).max(0);
        let y1 = (max_y.ceil() as i32).min(self.h as i32 - 1);
        let n = pts.len();
        let subs: &[f32] = if smooth { &[0.125, 0.375, 0.625, 0.875] } else { &[0.5] };
        let denom = (subs.len() * subs.len()) as f32;
        for py in y0..=y1 {
            for px in x0..=x1 {
                let mut hits = 0u32;
                for &sy in subs {
                    let fy = py as f32 + sy;
                    for &sx in subs {
                        let fx = px as f32 + sx;
                        let mut inside = false;
                        let mut j = n - 1;
                        for i in 0..n {
                            let (xi, yi) = pts[i];
                            let (xj, yj) = pts[j];
                            if ((yi > fy) != (yj > fy))
                                && (fx < (xj - xi) * (fy - yi) / (yj - yi + 1e-12) + xi)
                            {
                                inside = !inside;
                            }
                            j = i;
                        }
                        if inside {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    self.blend_layer_pixel_raw(px, py, c, hits as f32 / denom);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Text Commit (renders via `TextEngine` cleanly onto opaque OR transparent layer)
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn commit_text(
        &mut self,
        engine: &mut TextEngine,
        x: i32,
        y: i32,
        text_str: &str,
        size_px: i32,
        bold: bool,
        smooth: bool,
        opaque_bg: bool,
        fg: (u8, u8, u8),
        bg: (u8, u8, u8),
    ) {
        if text_str.trim().is_empty() {
            return;
        }
        let prev_mode = engine.mode();
        engine.set_mode(if smooth { TextMode::Smooth } else { TextMode::HardPixel });
        let role = if bold { FontRole::UiBold } else { FontRole::UiRegular };
        let px = (size_px.max(4)) as f32;
        let (asc, _desc, lh) = engine.line_metrics(px, 1.0, role);
        let lines: Vec<&str> = text_str.split('\n').collect();
        let mut max_w = 16i32;
        for ln in &lines {
            let tw = engine.measure_width(ln, px, 1.0, role);
            max_w = max_w.max(tw);
        }
        let pad = (px * 0.15).ceil().max(2.0) as i32;
        let total_w = max_w + pad * 2;
        let total_h = (lh * lines.len() as i32).max(lh) + pad;
        let rect = IRect::new(x - 2, y - 2, x + total_w + 4, y + total_h + 4).clamp(self.w as i32, self.h as i32);
        if rect.is_empty() {
            engine.set_mode(prev_mode);
            return;
        }
        let layer_idx = self.active_layer;
        let before = self.copy_active_layer_rect(rect);

        // Render white glyphs on black scratch buffer to extract exact alpha mask (works on transparent layers!)
        let pw = rect.width() as u32;
        let ph = rect.height() as u32;
        let mut mask_bgra = vec![0u8; (pw as usize) * (ph as usize) * 4];
        let mut baseline = (y - rect.y0) + asc;
        for ln in &lines {
            if !ln.is_empty() {
                engine.draw_line_bgra(
                    &mut mask_bgra,
                    pw,
                    ph,
                    x - rect.x0,
                    baseline,
                    pw as i32,
                    ln,
                    px,
                    1.0,
                    role,
                    (255, 255, 255),
                );
            }
            baseline += lh;
        }
        engine.set_mode(prev_mode);

        for row in 0..ph as i32 {
            let py = rect.y0 + row;
            for col in 0..pw as i32 {
                let px_i = rect.x0 + col;
                if opaque_bg && px_i >= x && px_i < x + total_w && py >= y && py < y + total_h {
                    self.set_layer_rgba_raw(px_i, py, [bg.0, bg.1, bg.2, 255]);
                }
                let si = ((row as usize) * (pw as usize) + (col as usize)) * 4;
                let cov = mask_bgra[si].max(mask_bgra[si + 1]).max(mask_bgra[si + 2]);
                if cov > 0 {
                    self.blend_layer_pixel_raw(px_i, py, fg, cov as f32 / 255.0);
                }
            }
        }
        let after = self.copy_active_layer_rect(rect);
        self.recomposite_rect(rect);
        self.push_undo(UndoEntry::Patch {
            name: "Text".into(),
            layer_idx,
            rect,
            before,
            after,
        });
    }

    // -----------------------------------------------------------------------
    // Blur & Pixelate Region Effects (Active Layer)
    // -----------------------------------------------------------------------

    pub fn apply_blur(&mut self, rect: IRect, radius: i32) {
        let r = rect.clamp(self.w as i32, self.h as i32);
        if r.is_empty() {
            return;
        }
        let rad = radius.clamp(1, 64);
        let layer_idx = self.active_layer;
        let before = self.copy_active_layer_rect(r);
        let rw = r.width() as usize;
        let rh = r.height() as usize;
        let mut buf = before.clone();
        let mut tmp = vec![0u8; buf.len()];
        for _ in 0..2 {
            for y in 0..rh {
                let row = y * rw;
                for x in 0..rw {
                    let x0 = (x as i32 - rad).max(0) as usize;
                    let x1 = (x as i32 + rad).min(rw as i32 - 1) as usize;
                    let mut sr = 0u32;
                    let mut sg = 0u32;
                    let mut sb = 0u32;
                    let mut sa = 0u32;
                    let cnt = (x1 - x0 + 1) as u32;
                    for sx in x0..=x1 {
                        let i = (row + sx) * 4;
                        sr += buf[i] as u32;
                        sg += buf[i + 1] as u32;
                        sb += buf[i + 2] as u32;
                        sa += buf[i + 3] as u32;
                    }
                    let o = (row + x) * 4;
                    tmp[o] = (sr / cnt) as u8;
                    tmp[o + 1] = (sg / cnt) as u8;
                    tmp[o + 2] = (sb / cnt) as u8;
                    tmp[o + 3] = (sa / cnt) as u8;
                }
            }
            for y in 0..rh {
                let y0 = (y as i32 - rad).max(0) as usize;
                let y1 = (y as i32 + rad).min(rh as i32 - 1) as usize;
                let cnt = (y1 - y0 + 1) as u32;
                for x in 0..rw {
                    let mut sr = 0u32;
                    let mut sg = 0u32;
                    let mut sb = 0u32;
                    let mut sa = 0u32;
                    for sy in y0..=y1 {
                        let i = (sy * rw + x) * 4;
                        sr += tmp[i] as u32;
                        sg += tmp[i + 1] as u32;
                        sb += tmp[i + 2] as u32;
                        sa += tmp[i + 3] as u32;
                    }
                    let o = (y * rw + x) * 4;
                    buf[o] = (sr / cnt) as u8;
                    buf[o + 1] = (sg / cnt) as u8;
                    buf[o + 2] = (sb / cnt) as u8;
                    buf[o + 3] = (sa / cnt) as u8;
                }
            }
        }
        self.write_layer_rect(layer_idx, r, &buf);
        self.push_undo(UndoEntry::Patch {
            name: "Blur".into(),
            layer_idx,
            rect: r,
            before,
            after: buf,
        });
    }

    pub fn apply_pixelate(&mut self, rect: IRect, block: i32) {
        let r = rect.clamp(self.w as i32, self.h as i32);
        if r.is_empty() {
            return;
        }
        let b = block.clamp(2, 200);
        let layer_idx = self.active_layer;
        let before = self.copy_active_layer_rect(r);
        let mut after = before.clone();
        let rw = r.width();
        let rh = r.height();
        let gx0 = (r.x0 / b) * b;
        let gy0 = (r.y0 / b) * b;
        let mut by = gy0;
        while by < r.y1 {
            let mut bx = gx0;
            while bx < r.x1 {
                let lx0 = (bx - r.x0).max(0);
                let ly0 = (by - r.y0).max(0);
                let lx1 = (bx + b - r.x0).min(rw);
                let ly1 = (by + b - r.y0).min(rh);
                if lx1 > lx0 && ly1 > ly0 {
                    let mut sr = 0u64;
                    let mut sg = 0u64;
                    let mut sb = 0u64;
                    let mut sa = 0u64;
                    let mut cnt = 0u64;
                    for py in ly0..ly1 {
                        for px in lx0..lx1 {
                            let i = ((py as usize) * (rw as usize) + (px as usize)) * 4;
                            sr += after[i] as u64;
                            sg += after[i + 1] as u64;
                            sb += after[i + 2] as u64;
                            sa += after[i + 3] as u64;
                            cnt += 1;
                        }
                    }
                    let avg = [
                        (sr / cnt) as u8,
                        (sg / cnt) as u8,
                        (sb / cnt) as u8,
                        (sa / cnt) as u8,
                    ];
                    for py in ly0..ly1 {
                        for px in lx0..lx1 {
                            let i = ((py as usize) * (rw as usize) + (px as usize)) * 4;
                            after[i..i + 4].copy_from_slice(&avg);
                        }
                    }
                }
                bx += b;
            }
            by += b;
        }
        self.write_layer_rect(layer_idx, r, &after);
        self.push_undo(UndoEntry::Patch {
            name: "Pixelate".into(),
            layer_idx,
            rect: r,
            before,
            after,
        });
    }

    // -----------------------------------------------------------------------
    // Whole-Image Operations (All Layers: Crop, Rotate, Flip, Resize, Canvas Size)
    // -----------------------------------------------------------------------

    pub fn crop(&mut self, rect: IRect) -> bool {
        let r = rect.clamp(self.w as i32, self.h as i32);
        if r.is_empty() || (r.x0 == 0 && r.y0 == 0 && r.x1 == self.w as i32 && r.y1 == self.h as i32) {
            return false;
        }
        let before = self.snapshot();
        let nw = r.width() as u32;
        let nh = r.height() as u32;
        let old_w = self.w;
        let old_h = self.h;
        for layer in &mut self.layers {
            layer.rgba = copy_rect_from_buf(&layer.rgba, old_w, old_h, r);
        }
        self.w = nw;
        self.h = nh;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Crop".into(),
            before,
            after,
        });
        true
    }

    /// Find tight content bounding box by trimming near-uniform outer borders (auto-crop).
    pub fn trim_bounds(&self, tol_percent: i32) -> Option<IRect> {
        trim_bounds_rgba(&self.rgba, self.w, self.h, tol_percent)
    }

    pub fn rotate(&mut self, deg: i32) {
        let d = deg.rem_euclid(360);
        if d == 0 {
            return;
        }
        let (w, h) = (self.w as usize, self.h as usize);
        let (nw, nh, name) = match d {
            90 => (h, w, "Rotate right"),
            270 => (h, w, "Rotate left"),
            180 => (w, h, "Rotate 180°"),
            _ => return,
        };
        let before = self.snapshot();
        for layer in &mut self.layers {
            let mut out = vec![0u8; nw * nh * 4];
            for y in 0..h {
                for x in 0..w {
                    let (nx, ny) = match d {
                        90 => (h - 1 - y, x),
                        270 => (y, w - 1 - x),
                        180 => (w - 1 - x, h - 1 - y),
                        _ => (x, y),
                    };
                    let si = (y * w + x) * 4;
                    let di = (ny * nw + nx) * 4;
                    out[di..di + 4].copy_from_slice(&layer.rgba[si..si + 4]);
                }
            }
            layer.rgba = out;
        }
        self.w = nw as u32;
        self.h = nh as u32;
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: name.into(),
            before,
            after,
        });
    }

    pub fn flip(&mut self, horizontal: bool) {
        let (w, h) = (self.w as usize, self.h as usize);
        let before = self.snapshot();
        for layer in &mut self.layers {
            let mut out = vec![0u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    let (nx, ny) = if horizontal { (w - 1 - x, y) } else { (x, h - 1 - y) };
                    let si = (y * w + x) * 4;
                    let di = (ny * w + nx) * 4;
                    out[di..di + 4].copy_from_slice(&layer.rgba[si..si + 4]);
                }
            }
            layer.rgba = out;
        }
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: if horizontal { "Flip horizontal" } else { "Flip vertical" }.into(),
            before,
            after,
        });
    }

    pub fn invert(&mut self) {
        let before = self.snapshot();
        let idx = self.active_layer.min(self.layers.len().saturating_sub(1));
        for px in self.layers[idx].rgba.as_chunks_mut::<4>().0 {
            if px[3] > 0 {
                px[0] = 255 - px[0];
                px[1] = 255 - px[1];
                px[2] = 255 - px[2];
            }
        }
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Invert colours".into(),
            before,
            after,
        });
    }

    pub fn resize_canvas(&mut self, new_w: u32, new_h: u32, fill: (u8, u8, u8)) {
        self.resize_canvas_anchored(new_w, new_h, 0, 0, fill, false);
    }

    /// Expand canvas dimensions without pushing an undo entry (used when pasting an image
    /// larger than the current canvas so the paste + expand undo together in a single step).
    pub fn expand_canvas_no_undo(&mut self, new_w: u32, new_h: u32, fill: (u8, u8, u8)) {
        let nw = new_w.max(self.w).clamp(1, 16000);
        let nh = new_h.max(self.h).clamp(1, 16000);
        if nw == self.w && nh == self.h {
            return;
        }
        self.resize_canvas_anchored_inner(nw, nh, 0, 0, fill, false);
    }

    pub fn resize_canvas_anchored(
        &mut self,
        new_w: u32,
        new_h: u32,
        ax: u8,
        ay: u8,
        fill: (u8, u8, u8),
        transparent: bool,
    ) {
        let nw = new_w.clamp(1, 16000);
        let nh = new_h.clamp(1, 16000);
        if nw == self.w && nh == self.h {
            return;
        }
        let before = self.snapshot();
        self.resize_canvas_anchored_inner(nw, nh, ax, ay, fill, transparent);
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: "Canvas size".into(),
            before,
            after,
        });
    }

    fn resize_canvas_anchored_inner(
        &mut self,
        nw: u32,
        nh: u32,
        ax: u8,
        ay: u8,
        fill: (u8, u8, u8),
        transparent: bool,
    ) {
        let old_w = self.w as i32;
        let old_h = self.h as i32;
        let nw_i = nw as i32;
        let nh_i = nh as i32;
        let dx = match ax.min(2) {
            0 => 0,
            1 => (nw_i - old_w) / 2,
            _ => nw_i - old_w,
        };
        let dy = match ay.min(2) {
            0 => 0,
            1 => (nh_i - old_h) / 2,
            _ => nh_i - old_h,
        };
        for (idx, layer) in self.layers.iter_mut().enumerate() {
            let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
            if idx == 0 && !transparent {
                for px in out.as_chunks_mut::<4>().0 {
                    px[0] = fill.0;
                    px[1] = fill.1;
                    px[2] = fill.2;
                    px[3] = 255;
                }
            }
            let src_y0 = (-dy).max(0).min(old_h);
            let src_y1 = (nh_i - dy).max(0).min(old_h);
            let src_x0 = (-dx).max(0).min(old_w);
            let src_x1 = (nw_i - dx).max(0).min(old_w);
            if src_x1 > src_x0 && src_y1 > src_y0 {
                let copy_w = (src_x1 - src_x0) as usize;
                for sy in src_y0..src_y1 {
                    let dst_y = (sy + dy) as usize;
                    let dst_x = (src_x0 + dx) as usize;
                    let si = ((sy as usize) * (old_w as usize) + (src_x0 as usize)) * 4;
                    let di = (dst_y * (nw as usize) + dst_x) * 4;
                    out[di..di + copy_w * 4].copy_from_slice(&layer.rgba[si..si + copy_w * 4]);
                }
            }
            layer.rgba = out;
        }
        self.w = nw;
        self.h = nh;
        self.recomposite_all();
    }

    #[allow(dead_code)]
    pub fn resize_image(&mut self, new_w: u32, new_h: u32) {
        self.resize_image_ex(new_w, new_h, true, 0, 0, (255, 255, 255));
    }

    pub fn resize_image_ex(
        &mut self,
        new_w: u32,
        new_h: u32,
        smooth: bool,
        skew_h_deg: i32,
        skew_v_deg: i32,
        bg: (u8, u8, u8),
    ) {
        let nw = new_w.clamp(1, 16000);
        let nh = new_h.clamp(1, 16000);
        let kh = skew_h_deg.clamp(-89, 89);
        let kv = skew_v_deg.clamp(-89, 89);
        if nw == self.w && nh == self.h && kh == 0 && kv == 0 {
            return;
        }
        let before = self.snapshot();
        let old_w = self.w;
        let old_h = self.h;
        let filter = if smooth {
            image::imageops::FilterType::CatmullRom
        } else {
            image::imageops::FilterType::Nearest
        };

        let mut final_w = nw;
        let mut final_h = nh;
        for (idx, layer) in self.layers.iter_mut().enumerate() {
            let mut buf = if nw != old_w || nh != old_h {
                if let Some(im) = image::RgbaImage::from_raw(old_w, old_h, layer.rgba.clone()) {
                    image::imageops::resize(&im, nw, nh, filter).into_raw()
                } else {
                    layer.rgba.clone()
                }
            } else {
                layer.rgba.clone()
            };
            if kh != 0 || kv != 0 {
                let fill = if idx == 0 { [bg.0, bg.1, bg.2, 255] } else { [0, 0, 0, 0] };
                let (sw, sh, skewed) = skew_rgba(&buf, nw, nh, kh, kv, smooth, fill);
                buf = skewed;
                final_w = sw;
                final_h = sh;
            }
            layer.rgba = buf;
        }
        self.w = final_w;
        self.h = final_h;
        self.recomposite_all();
        let after = self.snapshot();
        let label = if kh != 0 || kv != 0 { "Resize and skew" } else { "Resize" };
        self.push_undo(UndoEntry::FullStack {
            name: label.into(),
            before,
            after,
        });
    }

    /// Clear `rect` on the active layer (Background: `fill`, upper layers: transparent).
    /// When `mask` is given (one entry per pixel of `rect`, row-major) only the masked
    /// pixels are cleared (free-form selections).
    pub fn clear_rect_masked(&mut self, rect: IRect, mask: Option<&[bool]>, fill: [u8; 4], label: &str) {
        let r = rect.clamp(self.w as i32, self.h as i32);
        if r.is_empty() {
            return;
        }
        let layer_idx = self.active_layer;
        let actual_fill = if layer_idx > 0 { [0, 0, 0, 0] } else { fill };
        let before = self.copy_active_layer_rect(r);
        for py in r.y0..r.y1 {
            for px in r.x0..r.x1 {
                if mask.is_some_and(|m| !mask_at(m, rect, px, py)) {
                    continue;
                }
                self.set_layer_rgba_raw(px, py, actual_fill);
            }
        }
        let after = self.copy_active_layer_rect(r);
        self.recomposite_rect(r);
        self.push_undo(UndoEntry::Patch {
            name: label.into(),
            layer_idx,
            rect: r,
            before,
            after,
        });
    }

    pub fn stamp_floating(&mut self, fp: &FloatingPiece) {
        for ry in 0..fp.h as i32 {
            let dy = fp.y + ry;
            if dy < 0 || dy >= self.h as i32 {
                continue;
            }
            for rx in 0..fp.w as i32 {
                let dx = fp.x + rx;
                if dx < 0 || dx >= self.w as i32 {
                    continue;
                }
                let si = ((ry as usize) * (fp.w as usize) + (rx as usize)) * 4;
                let a = fp.rgba[si + 3];
                if a == 0 {
                    continue;
                }
                if a == 255 {
                    self.set_layer_rgba_raw(dx, dy, [fp.rgba[si], fp.rgba[si + 1], fp.rgba[si + 2], 255]);
                } else {
                    self.blend_layer_pixel_raw(
                        dx,
                        dy,
                        (fp.rgba[si], fp.rgba[si + 1], fp.rgba[si + 2]),
                        a as f32 / 255.0,
                    );
                }
            }
        }
        self.recomposite_all();
        let after = self.snapshot();
        self.push_undo(UndoEntry::FullStack {
            name: fp.label.clone(),
            before: fp.before_snapshot.clone(),
            after,
        });
    }

    // -----------------------------------------------------------------------
    // Atomic File Load / Save (PNG, JPEG, BMP, WebP, GIF, ICO)
    // -----------------------------------------------------------------------

    pub fn load_file(&mut self, path: &Path) -> Result<(), String> {
        let (dyn_img, file_sz) = open_image_limited(path)?;
        let rgba_im = dyn_img.to_rgba8();
        self.w = rgba_im.width().max(1);
        self.h = rgba_im.height().max(1);
        let raw = rgba_im.into_raw();
        self.rgba = raw.clone();
        self.layers = vec![Layer {
            id: 1,
            name: "Background".into(),
            rgba: raw,
            visible: true,
            opacity: 255,
        }];
        self.active_layer = 0;
        self.next_layer_id = 2;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.modified = false;
        self.untouched = false;
        self.path = Some(path.to_path_buf());
        self.file_size = Some(file_sz);
        self.active_stroke = None;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn save_file(&mut self, path: &Path) -> Result<u64, String> {
        self.save_file_with_quality(path, 92, 90)
    }

    pub fn save_file_with_quality(&mut self, path: &Path, jpeg_q: u8, webp_q: u8) -> Result<u64, String> {
        let raw_ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase());
        let ext = match raw_ext.as_deref() {
            None | Some("") => "png",
            Some(e @ ("png" | "jpg" | "jpeg" | "bmp" | "webp")) => e,
            Some(other) => {
                return Err(format!(
                    "Cannot overwrite .{other} directly; use Save As with .png, .jpg, .webp, or .bmp"
                ));
            }
        };

        if self.active_stroke.is_some() {
            self.commit_stroke();
        }
        // Guarantee fresh flattened composite of all visible layers
        self.recomposite_all();
        let im = image::RgbaImage::from_raw(self.w, self.h, self.rgba.clone())
            .ok_or_else(|| "invalid canvas buffer".to_string())?;
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }

        // Preserve existing regular file permissions; new files default to 0600.
        let orig_mode = fs::symlink_metadata(path)
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|m| m.permissions().mode() & 0o7777);

        let (mut tmp, mut tmp_file) = create_unique_temp(parent, "paint-save", ext)?;
        let mut tmp_guard = TempGuard::new(tmp.clone());

        if ext == "jpg" || ext == "jpeg" {
            let mut rgb = Vec::with_capacity((self.w as usize) * (self.h as usize) * 3);
            for px in self.rgba.as_chunks::<4>().0 {
                let a = px[3] as u32;
                let inv = 255 - a;
                rgb.push(((px[0] as u32 * a + 255 * inv + 127) / 255) as u8);
                rgb.push(((px[1] as u32 * a + 255 * inv + 127) / 255) as u8);
                rgb.push(((px[2] as u32 * a + 255 * inv + 127) / 255) as u8);
            }
            {
                let mut bw = BufWriter::new(&mut tmp_file);
                let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bw, jpeg_q.clamp(1, 100));
                enc.encode(&rgb, self.w, self.h, image::ExtendedColorType::Rgb8)
                    .map_err(|e| e.to_string())?;
                bw.flush().map_err(|e| e.to_string())?;
            }
            tmp_file.sync_all().map_err(|e| format!("fsync: {e}"))?;
        } else if ext == "bmp" {
            {
                let mut bw = BufWriter::new(&mut tmp_file);
                im.write_to(&mut bw, image::ImageFormat::Bmp)
                    .map_err(|e| e.to_string())?;
                bw.flush().map_err(|e| e.to_string())?;
            }
            tmp_file.sync_all().map_err(|e| format!("fsync: {e}"))?;
        } else if ext == "webp" {
            let mut encoded_via_cwebp = false;
            if webp_q < 100 {
                if let Ok((tmp_png, mut tmp_png_file)) = create_unique_temp(parent, "paint-cwebp", "png") {
                    let _png_guard = TempGuard::new(tmp_png.clone());
                    let png_ok = {
                        let mut bw = BufWriter::new(&mut tmp_png_file);
                        im.write_to(&mut bw, image::ImageFormat::Png).is_ok()
                            && bw.flush().is_ok()
                    } && tmp_png_file.sync_all().is_ok();
                    drop(tmp_png_file);
                    if png_ok {
                        drop(tmp_file);
                        if run_cwebp_timeout(&tmp_png, &tmp, webp_q.clamp(1, 100)) {
                            if let Ok(f_check) = OpenOptions::new()
                                .read(true)
                                .custom_flags(libc::O_NOFOLLOW)
                                .open(&tmp)
                            {
                                if f_check.metadata().map(|m| m.len() > 0).unwrap_or(false) {
                                    let _ = f_check.sync_all();
                                    encoded_via_cwebp = true;
                                }
                            }
                        }
                        if !encoded_via_cwebp {
                            tmp_guard = TempGuard::new(PathBuf::new());
                            tmp_guard.disarm();
                            let _ = fs::remove_file(&tmp);
                            let (ntmp, nfile) = create_unique_temp(parent, "paint-save", ext)?;
                            tmp = ntmp;
                            tmp_file = nfile;
                            tmp_guard = TempGuard::new(tmp.clone());
                        } else {
                            // Rebind unused placeholder so branches typecheck identically.
                            if let Some(mode) = orig_mode {
                                fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))
                                    .map_err(|e| format!("preserve permissions: {e}"))?;
                            }
                            fs::rename(&tmp, path).map_err(|e| e.to_string())?;
                            tmp_guard.disarm();
                            let sz = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                            self.path = Some(path.to_path_buf());
                            self.file_size = Some(sz);
                            self.modified = false;
                            return Ok(sz);
                        }
                    }
                }
            }
            {
                let mut bw = BufWriter::new(&mut tmp_file);
                im.write_to(&mut bw, image::ImageFormat::WebP)
                    .map_err(|e| e.to_string())?;
                bw.flush().map_err(|e| e.to_string())?;
            }
            tmp_file.sync_all().map_err(|e| format!("fsync: {e}"))?;
        } else {
            {
                let mut bw = BufWriter::new(&mut tmp_file);
                im.write_to(&mut bw, image::ImageFormat::Png)
                    .map_err(|e| e.to_string())?;
                bw.flush().map_err(|e| e.to_string())?;
            }
            tmp_file.sync_all().map_err(|e| format!("fsync: {e}"))?;
        }
        drop(tmp_file);
        if let Some(mode) = orig_mode {
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))
                .map_err(|e| format!("preserve permissions: {e}"))?;
        }
        fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        tmp_guard.disarm();
        let sz = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        self.path = Some(path.to_path_buf());
        self.file_size = Some(sz);
        self.modified = false;
        Ok(sz)
    }

    pub fn encode_png_bytes(&self) -> Result<Vec<u8>, String> {
        let mut buf = Vec::new();
        let im = image::RgbaImage::from_raw(self.w, self.h, self.rgba.clone())
            .ok_or_else(|| "invalid buffer".to_string())?;
        let mut cursor = std::io::Cursor::new(&mut buf);
        im.write_to(&mut cursor, image::ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        Ok(buf)
    }
}

/// Compute output dimensions for an affine shear `(deg_h, deg_v)` on a `w × h` image.
pub fn skewed_dimensions(w: u32, h: u32, deg_h: i32, deg_v: i32) -> (u32, u32) {
    if deg_h == 0 && deg_v == 0 {
        return (w, h);
    }
    let shx = (deg_h as f64).to_radians().tan();
    let shy = (deg_v as f64).to_radians().tan();
    let corners = [(0.0, 0.0), (w as f64, 0.0), (0.0, h as f64), (w as f64, h as f64)];
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        let nx = x + shx * y;
        let ny = shy * x + y;
        min_x = min_x.min(nx);
        max_x = max_x.max(nx);
        min_y = min_y.min(ny);
        max_y = max_y.max(ny);
    }
    let out_w = (max_x - min_x).ceil().clamp(1.0, 16000.0) as u32;
    let out_h = (max_y - min_y).ceil().clamp(1.0, 16000.0) as u32;
    (out_w, out_h)
}

fn skew_rgba(
    src: &[u8],
    w: u32,
    h: u32,
    deg_h: i32,
    deg_v: i32,
    smooth: bool,
    fill: [u8; 4],
) -> (u32, u32, Vec<u8>) {
    let shx = (deg_h as f64).to_radians().tan();
    let shy = (deg_v as f64).to_radians().tan();
    let det = 1.0 - shx * shy;
    if det.abs() < 1e-6 {
        return (w, h, src.to_vec());
    }
    let corners = [(0.0, 0.0), (w as f64, 0.0), (0.0, h as f64), (w as f64, h as f64)];
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        let nx = x + shx * y;
        let ny = shy * x + y;
        min_x = min_x.min(nx);
        max_x = max_x.max(nx);
        min_y = min_y.min(ny);
        max_y = max_y.max(ny);
    }
    let out_w = (max_x - min_x).ceil().clamp(1.0, 16000.0) as u32;
    let out_h = (max_y - min_y).ceil().clamp(1.0, 16000.0) as u32;
    let mut out = vec![0u8; (out_w as usize) * (out_h as usize) * 4];
    for px in out.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&fill);
    }
    let wf = w as f64;
    let hf = h as f64;
    let wi = w as i32;
    let hi = h as i32;
    let sample = |ix: i32, iy: i32| -> [u8; 4] {
        if ix < 0 || iy < 0 || ix >= wi || iy >= hi {
            return fill;
        }
        let off = ((iy as usize) * (w as usize) + (ix as usize)) * 4;
        [src[off], src[off + 1], src[off + 2], src[off + 3]]
    };

    for dy in 0..out_h {
        let ty = dy as f64 + 0.5 + min_y;
        for dx in 0..out_w {
            let tx = dx as f64 + 0.5 + min_x;
            let sx = (tx - shx * ty) / det - 0.5;
            let sy = (ty - shy * tx) / det - 0.5;
            if sx < -0.5 || sy < -0.5 || sx >= wf - 0.5 || sy >= hf - 0.5 {
                continue;
            }
            let px = if smooth {
                let x0 = sx.floor() as i32;
                let y0 = sy.floor() as i32;
                let fx = (sx - x0 as f64).clamp(0.0, 1.0);
                let fy = (sy - y0 as f64).clamp(0.0, 1.0);
                let c00 = sample(x0, y0);
                let c10 = sample(x0 + 1, y0);
                let c01 = sample(x0, y0 + 1);
                let c11 = sample(x0 + 1, y0 + 1);
                let mut res = [0u8; 4];
                for k in 0..4 {
                    let top = c00[k] as f64 * (1.0 - fx) + c10[k] as f64 * fx;
                    let bot = c01[k] as f64 * (1.0 - fx) + c11[k] as f64 * fx;
                    res[k] = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
                }
                res
            } else {
                sample(sx.round() as i32, sy.round() as i32)
            };
            let di = ((dy as usize) * (out_w as usize) + (dx as usize)) * 4;
            out[di..di + 4].copy_from_slice(&px);
        }
    }
    (out_w, out_h, out)
}

fn copy_rect_from_buf(src: &[u8], w: u32, h: u32, rect: IRect) -> Vec<u8> {
    let r = rect.clamp(w as i32, h as i32);
    if r.is_empty() {
        return Vec::new();
    }
    let rw = r.width() as usize;
    let rh = r.height() as usize;
    let mut out = vec![0u8; rw * rh * 4];
    let stride = w as usize * 4;
    for row in 0..rh {
        let src_off = ((r.y0 as usize) + row) * stride + (r.x0 as usize) * 4;
        let dst_off = row * rw * 4;
        out[dst_off..dst_off + rw * 4].copy_from_slice(&src[src_off..src_off + rw * 4]);
    }
    out
}

fn write_rect_to_buf(dst: &mut [u8], w: u32, h: u32, rect: IRect, src: &[u8]) {
    let r = rect.clamp(w as i32, h as i32);
    if r.is_empty() {
        return;
    }
    let rw = r.width() as usize;
    let rh = r.height() as usize;
    if src.len() < rw * rh * 4 {
        return;
    }
    let stride = w as usize * 4;
    for row in 0..rh {
        let dst_off = ((r.y0 as usize) + row) * stride + (r.x0 as usize) * 4;
        let src_off = row * rw * 4;
        dst[dst_off..dst_off + rw * 4].copy_from_slice(&src[src_off..src_off + rw * 4]);
    }
}

/// Decode percent-encoded `file://` URIs from `text/uri-list` or `x-special/gnome-copied-files`.
pub(crate) fn parse_clipboard_file_uris(raw: &[u8]) -> Vec<PathBuf> {
    let text = String::from_utf8_lossy(raw);
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed == "copy" || trimmed == "cut" {
            continue;
        }
        let rest = if let Some(r) = trimmed.strip_prefix("file://localhost") {
            r
        } else if let Some(r) = trimmed.strip_prefix("file://") {
            r
        } else {
            continue;
        };
        if !rest.starts_with('/') {
            continue;
        }
        let bytes = rest.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    decoded.push(((h << 4) | l) as u8);
                    i += 3;
                    continue;
                }
            }
            decoded.push(bytes[i]);
            i += 1;
        }
        if let Ok(path_str) = String::from_utf8(decoded) {
            out.push(PathBuf::from(path_str));
        }
    }
    out
}

/// Poll an `x11rb` connection until the next X11 event arrives or `deadline` expires.
fn wait_x11_event_until(
    conn: &x11rb::rust_connection::RustConnection,
    deadline: Instant,
) -> Option<x11rb::protocol::Event> {
    use x11rb::connection::Connection;
    loop {
        if let Ok(Some(ev)) = conn.poll_for_event() {
            return Some(ev);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let rem_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if rc == 0 {
            return None;
        }
    }
}

/// Fetch a single X11 `CLIPBOARD` target on a dedicated connection, supporting both
/// direct properties and ICCCM `INCR` chunked transfers (for large 4K+ screenshots > 256 KB).
fn read_x11_clipboard_target(
    conn: &x11rb::rust_connection::RustConnection,
    win: x11rb::protocol::xproto::Window,
    clipboard: x11rb::protocol::xproto::Atom,
    target: x11rb::protocol::xproto::Atom,
    prop: x11rb::protocol::xproto::Atom,
    incr_atom: x11rb::protocol::xproto::Atom,
) -> Option<(x11rb::protocol::xproto::Atom, Vec<u8>)> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, Property};
    use x11rb::protocol::Event;

    let _ = conn.delete_property(win, prop);
    while conn.poll_for_event().ok().flatten().is_some() {}
    conn.convert_selection(win, clipboard, target, prop, x11rb::CURRENT_TIME).ok()?;
    conn.flush().ok()?;

    let reply_deadline = Instant::now() + CLIPBOARD_REPLY_TIMEOUT;
    let reply_prop = loop {
        let ev = wait_x11_event_until(conn, reply_deadline)?;
        if let Event::SelectionNotify(sn) = ev {
            if sn.requestor == win && sn.selection == clipboard && sn.target == target {
                if sn.property == x11rb::NONE {
                    return None;
                }
                break sn.property;
            }
        }
    };

    // Peek without deleting first so an INCR owner cannot race chunk 1 ahead of our drain.
    let rep = conn
        .get_property(false, win, reply_prop, AtomEnum::ANY, 0, u32::MAX / 4)
        .ok()?
        .reply()
        .ok()?;
    if rep.type_ == x11rb::NONE {
        let _ = conn.delete_property(win, reply_prop);
        return None;
    }
    if rep.type_ != incr_atom {
        let _ = conn.delete_property(win, reply_prop);
        let _ = conn.flush();
        if rep.value.len() > MAX_CLIPBOARD_BYTES {
            return None;
        }
        return Some((rep.type_, rep.value));
    }

    // ICCCM INCR protocol: drain the announcement PropertyNotify, then delete `reply_prop`
    // to signal the clipboard owner to start streaming chunks.
    while conn.poll_for_event().ok().flatten().is_some() {}
    conn.delete_property(win, reply_prop).ok()?;
    conn.flush().ok()?;

    let total_deadline = Instant::now() + CLIPBOARD_INCR_TOTAL_TIMEOUT;
    let mut idle_deadline = (Instant::now() + CLIPBOARD_INCR_IDLE_TIMEOUT).min(total_deadline);
    let mut out = Vec::new();

    loop {
        let ev = wait_x11_event_until(conn, idle_deadline)?;
        if let Event::PropertyNotify(pn) = ev {
            if pn.window != win || pn.atom != reply_prop || pn.state != Property::NEW_VALUE {
                continue;
            }
            let chunk = conn
                .get_property(true, win, reply_prop, AtomEnum::ANY, 0, u32::MAX / 4)
                .ok()?
                .reply()
                .ok()?;
            let _ = conn.flush();
            if chunk.type_ == x11rb::NONE {
                continue;
            }
            if chunk.value.is_empty() {
                return Some((chunk.type_, out));
            }
            if out.len().saturating_add(chunk.value.len()) > MAX_CLIPBOARD_BYTES {
                let _ = conn.delete_property(win, reply_prop);
                let _ = conn.flush();
                return None;
            }
            out.extend_from_slice(&chunk.value);
            idle_deadline = (Instant::now() + CLIPBOARD_INCR_IDLE_TIMEOUT).min(total_deadline);
        }
    }
}

/// Native Pure-Rust X11 ICCCM clipboard image reader on `display` (`None` = `$DISPLAY`).
/// Negotiates `TARGETS` (PNG/WebP/BMP/JPEG/TIFF/GIF + copied image file URIs) and
/// handles full `INCR` incremental transfers for large 4K+ screenshots (> 256 KB).
pub(crate) fn read_clipboard_image_from_display(display: Option<&str>) -> Option<(u32, u32, Vec<u8>)> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, EventMask, WindowClass};

    let (conn, screen_num) = x11rb::connect(display).ok()?;
    let root = conn.setup().roots.get(screen_num)?.root;
    let win = conn.generate_id().ok()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        win,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .ok()?;
    conn.flush().ok()?;

    let intern = |name: &[u8]| -> Option<u32> {
        conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom)
    };
    let clipboard = intern(b"CLIPBOARD")?;
    let targets_atom = intern(b"TARGETS")?;
    let incr_atom = intern(b"INCR")?;
    let prop_atom = intern(b"NFUA_PAINT_CLIP_IN")?;

    // If no window owns CLIPBOARD, bail fast without waiting for a timeout.
    let owner = conn.get_selection_owner(clipboard).ok()?.reply().ok()?.owner;
    if owner == x11rb::NONE {
        let _ = conn.destroy_window(win);
        let _ = conn.flush();
        return None;
    }

    const IMAGE_MIME_ORDER: &[&str] = &[
        "image/png",
        "image/x-png",
        "image/webp",
        "image/bmp",
        "image/x-bmp",
        "image/jpeg",
        "image/jpg",
        "image/tiff",
        "image/gif",
    ];
    const URI_MIME_ORDER: &[&str] = &["x-special/gnome-copied-files", "text/uri-list"];

    let mut image_atoms: Vec<(&str, u32)> = Vec::with_capacity(IMAGE_MIME_ORDER.len());
    for &m in IMAGE_MIME_ORDER {
        if let Some(a) = intern(m.as_bytes()) {
            image_atoms.push((m, a));
        }
    }
    let mut uri_atoms: Vec<(&str, u32)> = Vec::with_capacity(URI_MIME_ORDER.len());
    for &m in URI_MIME_ORDER {
        if let Some(a) = intern(m.as_bytes()) {
            uri_atoms.push((m, a));
        }
    }

    // Query TARGETS first so we only request MIME types the owner actually advertises.
    let offered: Option<Vec<u32>> =
        read_x11_clipboard_target(&conn, win, clipboard, targets_atom, prop_atom, incr_atom)
            .map(|(_, raw)| {
                raw.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_ne_bytes(*c))
                    .collect()
            });

    let candidate_image_atoms: Vec<u32> = if let Some(ref avail) = offered {
        image_atoms
            .iter()
            .filter(|(_, a)| avail.contains(a))
            .map(|(_, a)| *a)
            .collect()
    } else {
        // Fallback for owners that don't answer TARGETS: probe common formats directly.
        image_atoms
            .iter()
            .filter(|(m, _)| matches!(*m, "image/png" | "image/bmp" | "image/jpeg" | "image/webp"))
            .map(|(_, a)| *a)
            .collect()
    };

    for atom in candidate_image_atoms {
        if let Some((_, bytes)) =
            read_x11_clipboard_target(&conn, win, clipboard, atom, prop_atom, incr_atom)
        {
            if !bytes.is_empty() {
                if let Ok(img) = decode_bytes_limited(&bytes, None) {
                    let rgba = img.to_rgba8();
                    let _ = conn.destroy_window(win);
                    let _ = conn.flush();
                    return Some((rgba.width(), rgba.height(), rgba.into_raw()));
                }
            }
        }
    }

    // Fallback: copied image file(s) from a file manager (`text/uri-list` / `x-special/gnome-copied-files`).
    if let Some(ref avail) = offered {
        for &(_, atom) in &uri_atoms {
            if !avail.contains(&atom) {
                continue;
            }
            if let Some((_, bytes)) =
                read_x11_clipboard_target(&conn, win, clipboard, atom, prop_atom, incr_atom)
            {
                for path in parse_clipboard_file_uris(&bytes) {
                    if path.is_file() {
                        if let Ok((dyn_img, _)) = open_image_limited(&path) {
                            let rgba = dyn_img.to_rgba8();
                            let _ = conn.destroy_window(win);
                            let _ = conn.flush();
                            return Some((rgba.width(), rgba.height(), rgba.into_raw()));
                        }
                    }
                }
            }
        }
    }

    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    None
}

/// Read an image (PNG/WebP/BMP/JPEG/TIFF/GIF or copied image file) from the X11 clipboard.
/// Uses native `x11rb` ICCCM + `INCR` transfer first, falling back to `xclip` only if X11 connect fails.
pub fn read_clipboard_image() -> Option<(u32, u32, Vec<u8>)> {
    if let Some(img) = read_clipboard_image_from_display(None) {
        return Some(img);
    }
    // Only fall back to xclip if native X11 connect itself could not open the display.
    if x11rb::connect(None).is_ok() {
        return None;
    }
    read_clipboard_image_xclip()
}

fn read_clipboard_image_xclip() -> Option<(u32, u32, Vec<u8>)> {
    let mut child = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "image/png", "-o"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    set_fd_nonblock(stdout.as_raw_fd());

    let deadline = Instant::now() + XCLIP_TIMEOUT;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 65536];
    let mut eof = false;

    while Instant::now() < deadline {
        let rem_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(1, i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if rc == 0 {
            break;
        }
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    if buf.len().saturating_add(n) > MAX_CLIPBOARD_BYTES {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
        if eof {
            break;
        }
    }
    if !eof {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let status = wait_child_until(&mut child, deadline)?;
    if !status.success() || buf.is_empty() {
        return None;
    }
    let img = decode_bytes_limited(&buf, None).ok()?.to_rgba8();
    Some((img.width(), img.height(), img.into_raw()))
}

/// Write PNG bytes to the X11 clipboard via `xclip` (bounded by 3 s timeout).
pub fn write_clipboard_png(png_bytes: &[u8]) -> bool {
    let Ok(mut child) = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "image/png", "-i"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + XCLIP_TIMEOUT;
    if let Some(mut stdin) = child.stdin.take() {
        set_fd_nonblock(stdin.as_raw_fd());
        let mut off = 0usize;
        while off < png_bytes.len() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            let rem_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd: stdin.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
            if rc <= 0 {
                if rc < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            match stdin.write(&png_bytes[off..]) {
                Ok(0) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                Ok(n) => off += n,
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }
    wait_child_until(&mut child, deadline).is_some_and(|st| st.success())
}

struct TempGuard(Option<PathBuf>);
impl TempGuard {
    fn new(p: PathBuf) -> Self {
        Self(Some(p))
    }
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            if !p.as_os_str().is_empty() {
                let _ = fs::remove_file(p);
            }
        }
    }
}

fn random_u64() -> u64 {
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        let mut buf = [0u8; 8];
        if f.read_exact(&mut buf).is_ok() {
            return u64::from_ne_bytes(buf);
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    nanos ^ ((std::process::id() as u64) << 32) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn create_unique_temp(dir: &Path, prefix: &str, ext: &str) -> Result<(PathBuf, fs::File), String> {
    let pid = std::process::id();
    let clean_ext = ext.trim_start_matches('.').replace(['/', '\\'], "_");
    for _ in 0..64 {
        let name = if clean_ext.is_empty() {
            format!(".{prefix}-{pid}-{:016x}.tmp", random_u64())
        } else {
            format!(".{prefix}-{pid}-{:016x}.{clean_ext}", random_u64())
        };
        let candidate = dir.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&candidate)
        {
            Ok(f) => return Ok((candidate, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp {}: {e}", candidate.display())),
        }
    }
    Err("Failed to allocate unique temp file".to_string())
}

fn set_fd_nonblock(fd: std::os::fd::RawFd) {
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl >= 0 {
            libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
    }
}

fn wait_child_until(child: &mut std::process::Child, deadline: Instant) -> Option<std::process::ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn run_cwebp_timeout(input_png: &Path, out_webp: &Path, q: u8) -> bool {
    let Ok(mut child) = Command::new("cwebp")
        .args(["-quiet", "-q", &q.to_string()])
        .arg(input_png)
        .arg("-o")
        .arg(out_webp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    wait_child_until(&mut child, Instant::now() + CWEBP_TIMEOUT).is_some_and(|st| st.success())
}

pub fn requires_save_as(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    let low = ext.to_ascii_lowercase();
    !matches!(low.as_str(), "png" | "jpg" | "jpeg" | "bmp" | "webp")
}

pub fn paint_image_limits() -> image::Limits {
    let mut lim = image::Limits::default();
    lim.max_image_width = Some(MAX_IMAGE_DIM);
    lim.max_image_height = Some(MAX_IMAGE_DIM);
    lim.max_alloc = Some((MAX_IMAGE_DIM as u64) * (MAX_IMAGE_DIM as u64) * 4 + 64 * 1024 * 1024);
    lim
}

fn read_regular_capped(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("Could not open {}: {e}", path.display()))?;
    let meta = f
        .metadata()
        .map_err(|e| format!("Could not stat {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("Refusing non-regular file {}", path.display()));
    }
    if meta.len() > cap {
        return Err(format!(
            "File {} exceeds {} MiB limit",
            path.display(),
            cap / (1024 * 1024)
        ));
    }
    let fd = f.as_raw_fd();
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl >= 0 {
            libc::fcntl(fd, libc::F_SETFL, fl & !libc::O_NONBLOCK);
        }
    }
    let mut out = Vec::with_capacity(meta.len().min(cap) as usize);
    f.take(cap + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    if out.len() as u64 > cap {
        return Err(format!(
            "File {} exceeds {} MiB limit",
            path.display(),
            cap / (1024 * 1024)
        ));
    }
    Ok(out)
}

fn decode_with_format(
    bytes: &[u8],
    fmt: image::ImageFormat,
) -> Result<image::DynamicImage, String> {
    let lim = paint_image_limits();
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), fmt);
    reader.limits(lim.clone());
    let mut dec = reader
        .into_decoder()
        .map_err(|e| format!("Could not decode image: {e}"))?;
    dec.set_limits(lim)
        .map_err(|e| format!("Image exceeds size/dimension limit: {e}"))?;
    let (w, h) = dec.dimensions();
    if w == 0 || h == 0 || w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM {
        return Err(format!(
            "Image dimensions {w}x{h} exceed {MAX_IMAGE_DIM}x{MAX_IMAGE_DIM} limit"
        ));
    }
    image::DynamicImage::from_decoder(dec).map_err(|e| format!("Could not decode image: {e}"))
}

pub fn decode_bytes_limited(bytes: &[u8], path_hint: Option<&Path>) -> Result<image::DynamicImage, String> {
    let guessed = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.format());
    let ext_fmt = path_hint.and_then(|p| image::ImageFormat::from_path(p).ok());
    match (guessed, ext_fmt) {
        (Some(g), Some(e)) if g != e => decode_with_format(bytes, g).or_else(|_| decode_with_format(bytes, e)),
        (Some(fmt), _) | (None, Some(fmt)) => decode_with_format(bytes, fmt),
        (None, None) => Err("Unrecognized image format".to_string()),
    }
}

pub fn open_image_limited(path: &Path) -> Result<(image::DynamicImage, u64), String> {
    let bytes = read_regular_capped(path, MAX_IMAGE_FILE_BYTES)?;
    let sz = bytes.len() as u64;
    let img = decode_bytes_limited(&bytes, Some(path))
        .map_err(|e| format!("Could not open {}: {e}", path.display()))?;
    Ok((img, sz))
}

pub fn human_bytes(n: u64) -> String {
    if n < 1024 {
        format!("{n} {}", i18n::tr("Bytes").to_lowercase())
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else if n < 1024 * 1024 * 1024 {
        format!("{:.1} {}", n as f64 / (1024.0 * 1024.0), i18n::tr("MB"))
    } else {
        format!("{:.1} GB", n as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

pub fn constrain_45(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let step = std::f32::consts::FRAC_PI_4;
    let ang = (dy.atan2(dx) / step).round() * step;
    let len = (dx * dx + dy * dy).sqrt();
    (a.0 + (ang.cos() * len).round(), a.1 + (ang.sin() * len).round())
}

pub fn constrain_square(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let s = dx.abs().max(dy.abs());
    let sx = if dx < 0.0 { -s } else { s };
    let sy = if dy < 0.0 { -s } else { s };
    (a.0 + sx, a.1 + sy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wait_child_until_kills_hung_process() {
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let t0 = Instant::now();
        let res = wait_child_until(&mut child, Instant::now() + Duration::from_millis(40));
        assert!(res.is_none(), "hung process must time out and be killed");
        assert!(t0.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn test_parse_clipboard_file_uris() {
        let gnome = b"copy\nfile:///tmp/my%20pic%231.png\nfile://localhost/var/tmp/a%2Bb.webp\n";
        let got = parse_clipboard_file_uris(gnome);
        assert_eq!(
            got,
            vec![
                PathBuf::from("/tmp/my pic#1.png"),
                PathBuf::from("/var/tmp/a+b.webp"),
            ]
        );
        let uri_list = b"# comment\r\nhttps://example.com/nope.png\r\nfile:///tmp/ok.bmp\r\n";
        assert_eq!(parse_clipboard_file_uris(uri_list), vec![PathBuf::from("/tmp/ok.bmp")]);
    }

    #[test]
    fn test_x11_clipboard_incr_large_png_and_bmp_roundtrip() {
        use std::collections::HashMap;
        use std::sync::{
            atomic::{AtomicBool, Ordering as AOrd},
            Arc,
        };
        use std::thread;
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{
            Atom, AtomEnum, ConnectionExt, CreateWindowAux, EventMask, PropMode, Property,
            SelectionNotifyEvent, Window, WindowClass, SELECTION_NOTIFY_EVENT,
        };
        use x11rb::protocol::Event;

        struct XvfbGuard(std::process::Child);
        impl Drop for XvfbGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        // Pick a free hidden Xvfb display >= :100 (never touches :0..:99).
        let mut chosen_disp = None;
        let mut guard = None;
        for d in 140..180 {
            let lock = format!("/tmp/.X{d}-lock");
            if Path::new(&lock).exists() {
                continue;
            }
            let disp = format!(":{d}");
            if let Ok(child) = Command::new("Xvfb")
                .args([&disp, "-screen", "0", "64x64x24", "-nolisten", "tcp"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let g = XvfbGuard(child);
                let mut ok = false;
                for _ in 0..40 {
                    if x11rb::connect(Some(&disp)).is_ok() {
                        ok = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                if ok {
                    chosen_disp = Some(disp);
                    guard = Some(g);
                    break;
                }
            }
        }
        let Some(disp) = chosen_disp else {
            return; // Xvfb unavailable in minimal environment
        };
        let _guard = guard;

        // Build a >300 KB PNG (high-entropy 512x256 RGBA so compressed PNG exceeds 256 KB INCR threshold).
        let (lw, lh) = (512u32, 256u32);
        let mut raw_rgba = vec![0u8; (lw * lh * 4) as usize];
        let mut rng: u32 = 0x1234_5678;
        for px in raw_rgba.as_chunks_mut::<4>().0 {
            rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
            px[0] = (rng >> 24) as u8;
            px[1] = (rng >> 16) as u8;
            px[2] = (rng >> 8) as u8;
            px[3] = 255;
        }
        let mut big_png = Vec::new();
        {
            let im = image::RgbaImage::from_raw(lw, lh, raw_rgba.clone()).unwrap();
            let mut cur = std::io::Cursor::new(&mut big_png);
            im.write_to(&mut cur, image::ImageFormat::Png).unwrap();
        }
        assert!(big_png.len() > 262_144, "PNG must exceed 256 KB to exercise INCR: {}", big_png.len());

        // Helper: run an ICCCM clipboard owner on `disp` serving `(mime, payload)` with INCR above `chunk_sz`.
        let run_roundtrip = |mime: &'static str, payload: Vec<u8>, chunk_sz: usize| -> Option<(u32, u32, Vec<u8>)> {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_c = stop.clone();
            let ready = Arc::new(AtomicBool::new(false));
            let ready_c = ready.clone();
            let disp_c = disp.clone();

            let owner = thread::spawn(move || {
                let (conn, screen_num) = x11rb::connect(Some(&disp_c)).unwrap();
                let root = conn.setup().roots[screen_num].root;
                let win = conn.generate_id().unwrap();
                conn.create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    win,
                    root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new(),
                )
                .unwrap();
                let intern = |s: &[u8]| conn.intern_atom(false, s).unwrap().reply().unwrap().atom;
                let clipboard = intern(b"CLIPBOARD");
                let targets = intern(b"TARGETS");
                let incr = intern(b"INCR");
                let mime_atom = intern(mime.as_bytes());
                conn.set_selection_owner(win, clipboard, x11rb::CURRENT_TIME).unwrap();
                conn.flush().unwrap();
                ready_c.store(true, AOrd::Release);

                let mut inflight: HashMap<(Window, Atom), (Atom, usize)> = HashMap::new();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !stop_c.load(AOrd::Acquire) && Instant::now() < deadline {
                    let Some(ev) = wait_x11_event_until(&conn, Instant::now() + Duration::from_millis(20)) else {
                        continue;
                    };
                    match ev {
                        Event::SelectionRequest(req) => {
                            let prop = if req.property == x11rb::NONE { req.target } else { req.property };
                            let reply_prop = if req.target == targets {
                                let offered = [targets, mime_atom];
                                let mut bytes = Vec::with_capacity(8);
                                for a in offered {
                                    bytes.extend_from_slice(&a.to_ne_bytes());
                                }
                                conn.change_property(PropMode::REPLACE, req.requestor, prop, AtomEnum::ATOM, 32, 2, &bytes).unwrap();
                                prop
                            } else if req.target == mime_atom {
                                if payload.len() <= chunk_sz {
                                    conn.change_property(PropMode::REPLACE, req.requestor, prop, mime_atom, 8, payload.len() as u32, &payload).unwrap();
                                } else {
                                    let _ = conn.change_window_attributes(
                                        req.requestor,
                                        &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                                            .event_mask(EventMask::PROPERTY_CHANGE),
                                    );
                                    let sz = (payload.len() as u32).to_ne_bytes();
                                    conn.change_property(PropMode::REPLACE, req.requestor, prop, incr, 32, 1, &sz).unwrap();
                                    inflight.insert((req.requestor, prop), (mime_atom, 0));
                                }
                                prop
                            } else {
                                x11rb::NONE
                            };
                            let notify = SelectionNotifyEvent {
                                response_type: SELECTION_NOTIFY_EVENT,
                                sequence: 0,
                                time: req.time,
                                requestor: req.requestor,
                                selection: req.selection,
                                target: req.target,
                                property: reply_prop,
                            };
                            let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
                            let _ = conn.flush();
                        }
                        Event::PropertyNotify(pn) if pn.state == Property::DELETE => {
                            if let Some(&(m_atom, off)) = inflight.get(&(pn.window, pn.atom)) {
                                if off < payload.len() {
                                    let end = (off + chunk_sz).min(payload.len());
                                    let _ = conn.change_property(
                                        PropMode::REPLACE,
                                        pn.window,
                                        pn.atom,
                                        m_atom,
                                        8,
                                        (end - off) as u32,
                                        &payload[off..end],
                                    );
                                    inflight.insert((pn.window, pn.atom), (m_atom, end));
                                } else {
                                    let _ = conn.change_property(
                                        PropMode::REPLACE,
                                        pn.window,
                                        pn.atom,
                                        m_atom,
                                        8,
                                        0,
                                        &[],
                                    );
                                    inflight.remove(&(pn.window, pn.atom));
                                }
                                let _ = conn.flush();
                            }
                        }
                        _ => {}
                    }
                }
            });

            while !ready.load(AOrd::Acquire) {
                thread::sleep(Duration::from_millis(5));
            }
            let res = read_clipboard_image_from_display(Some(&disp));
            stop.store(true, AOrd::Release);
            let _ = owner.join();
            res
        };

        // 1. Large PNG (>256 KB) transferred in 64 KB ICCCM INCR chunks!
        let (got_w, got_h, got_rgba) = run_roundtrip("image/png", big_png, 65_536)
            .expect("INCR clipboard PNG read must succeed");
        assert_eq!((got_w, got_h), (lw, lh));
        assert_eq!(got_rgba, raw_rgba);

        // 2. Non-PNG target (`image/bmp`) negotiated via TARGETS!
        let mut bmp_bytes = Vec::new();
        {
            let mut im = image::RgbaImage::new(16, 12);
            for p in im.pixels_mut() {
                *p = image::Rgba([45, 180, 90, 255]);
            }
            let mut cur = std::io::Cursor::new(&mut bmp_bytes);
            im.write_to(&mut cur, image::ImageFormat::Bmp).unwrap();
        }
        let (bw, bh, brgba) = run_roundtrip("image/bmp", bmp_bytes, 65_536)
            .expect("TARGETS negotiation for image/bmp must succeed");
        assert_eq!((bw, bh), (16, 12));
        assert_eq!(&brgba[0..4], &[45, 180, 90, 255]);
    }
}
