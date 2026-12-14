//! In-window annotation & highlight engine for `nfua-photoviewer-rs`.
//!
//! All stroke geometry is stored in exact image-pixel coordinates `(f32, f32)` so zooming,
//! panning, fit-to-window, resizing, and 90-degree rotations keep every sketch locked 1:1
//! to the underlying picture.

use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::shm_surface::ShmSurface;
use tiny_skia::{
    BlendMode, Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, PixmapMut,
    Rect as SkiaRect, Stroke as SkiaStroke, Transform,
};

use crate::theme::Rgb;
use crate::ui::Rect;

/// High-contrast annotation color swatches.
pub const ANNOT_COLORS: [Rgb; 7] = [
    (0xe8, 0x11, 0x23), // Red #E81123
    (0xff, 0xe6, 0x00), // Yellow #FFE600
    (0x16, 0xc6, 0x0c), // Green #16C60C
    (0x00, 0xb7, 0xc3), // Cyan #00B7C3
    (0xe3, 0x00, 0x8c), // Magenta #E3008C
    (0xff, 0xff, 0xff), // White #FFFFFF
    (0x11, 0x11, 0x11), // Black #111111
];

pub const HIGHLIGHTER_ALPHA: f32 = 0.42;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnnotTool {
    Highlighter,
    Pen,
    Arrow,
    Rect,
    Eraser,
}

impl AnnotTool {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Highlighter => "highlighter",
            Self::Pen => "pen",
            Self::Arrow => "arrow",
            Self::Rect => "rect",
            Self::Eraser => "eraser",
        }
    }

    pub fn is_freehand(self) -> bool {
        matches!(self, Self::Highlighter | Self::Pen)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnnotSize {
    Small,
    Medium,
    Large,
}

impl AnnotSize {
    pub fn label(self) -> &'static str {
        match self {
            Self::Small => "S",
            Self::Medium => "M",
            Self::Large => "L",
        }
    }
}

/// Persistent tool settings remembered across slides during a viewer session.
#[derive(Debug, Clone)]
pub struct AnnotSettings {
    pub tool: AnnotTool,
    pub size: AnnotSize,
    pub highlighter_color: usize,
    pub pen_color: usize,
    pub arrow_color: usize,
    pub rect_color: usize,
}

impl Default for AnnotSettings {
    fn default() -> Self {
        Self {
            tool: AnnotTool::Highlighter,
            size: AnnotSize::Medium,
            highlighter_color: 1, // Yellow #FFE600
            pen_color: 0,         // Red #E81123
            arrow_color: 0,       // Red #E81123
            rect_color: 0,        // Red #E81123
        }
    }
}

impl AnnotSettings {
    pub fn active_color_idx(&self) -> usize {
        match self.tool {
            AnnotTool::Highlighter => self.highlighter_color,
            AnnotTool::Pen => self.pen_color,
            AnnotTool::Arrow => self.arrow_color,
            AnnotTool::Rect => self.rect_color,
            AnnotTool::Eraser => self.pen_color,
        }
    }

    pub fn active_color(&self) -> Rgb {
        ANNOT_COLORS[self.active_color_idx().min(ANNOT_COLORS.len() - 1)]
    }

    pub fn set_active_color_idx(&mut self, idx: usize) {
        let clamped = idx.min(ANNOT_COLORS.len() - 1);
        match self.tool {
            AnnotTool::Highlighter => self.highlighter_color = clamped,
            AnnotTool::Pen => self.pen_color = clamped,
            AnnotTool::Arrow => self.arrow_color = clamped,
            AnnotTool::Rect => self.rect_color = clamped,
            AnnotTool::Eraser => self.pen_color = clamped,
        }
    }

    /// Stroke thickness in native image pixels, scaled sensibly for the image's resolution.
    pub fn stroke_width_for_image(&self, img_w: u32, img_h: u32) -> f32 {
        let min_dim = img_w.min(img_h).max(64) as f32;
        let res_scale = (min_dim / 900.0).clamp(0.55, 2.8);
        let base = match (self.tool, self.size) {
            (AnnotTool::Highlighter, AnnotSize::Small) => 18.0,
            (AnnotTool::Highlighter, AnnotSize::Medium) => 30.0,
            (AnnotTool::Highlighter, AnnotSize::Large) => 48.0,
            (AnnotTool::Pen, AnnotSize::Small) => 3.0,
            (AnnotTool::Pen, AnnotSize::Medium) => 6.0,
            (AnnotTool::Pen, AnnotSize::Large) => 12.0,
            (AnnotTool::Arrow | AnnotTool::Rect, AnnotSize::Small) => 3.5,
            (AnnotTool::Arrow | AnnotTool::Rect, AnnotSize::Medium) => 6.5,
            (AnnotTool::Arrow | AnnotTool::Rect, AnnotSize::Large) => 11.5,
            (AnnotTool::Eraser, AnnotSize::Small) => 12.0,
            (AnnotTool::Eraser, AnnotSize::Medium) => 20.0,
            (AnnotTool::Eraser, AnnotSize::Large) => 32.0,
        };
        (base * res_scale).max(2.0)
    }
}

#[derive(Debug, Clone)]
pub enum StrokeKind {
    Highlighter { points: Vec<(f32, f32)> },
    Pen { points: Vec<(f32, f32)> },
    Arrow { start: (f32, f32), end: (f32, f32) },
    Rect { start: (f32, f32), end: (f32, f32) },
}

#[derive(Debug, Clone)]
pub struct Stroke {
    pub kind: StrokeKind,
    pub color: Rgb,
    pub width: f32,
    pub alpha: f32,
}

impl Stroke {
    pub fn new_for_tool(tool: AnnotTool, start: (f32, f32), color: Rgb, width: f32) -> Option<Self> {
        let (kind, alpha) = match tool {
            AnnotTool::Highlighter => (StrokeKind::Highlighter { points: vec![start] }, HIGHLIGHTER_ALPHA),
            AnnotTool::Pen => (StrokeKind::Pen { points: vec![start] }, 1.0),
            AnnotTool::Arrow => (StrokeKind::Arrow { start, end: start }, 1.0),
            AnnotTool::Rect => (StrokeKind::Rect { start, end: start }, 1.0),
            AnnotTool::Eraser => return None,
        };
        Some(Self {
            kind,
            color,
            width,
            alpha,
        })
    }

    pub fn update_drag(&mut self, pt: (f32, f32)) -> bool {
        match &mut self.kind {
            StrokeKind::Highlighter { points } | StrokeKind::Pen { points } => {
                if let Some(&(lx, ly)) = points.last() {
                    let dx = pt.0 - lx;
                    let dy = pt.1 - ly;
                    if dx * dx + dy * dy < 1.5 * 1.5 {
                        return false;
                    }
                }
                points.push(pt);
                true
            }
            StrokeKind::Arrow { end, .. } | StrokeKind::Rect { end, .. } => {
                if (end.0 - pt.0).abs() < 0.25 && (end.1 - pt.1).abs() < 0.25 {
                    return false;
                }
                *end = pt;
                true
            }
        }
    }

    /// True if the stroke has meaningful geometry worth keeping.
    pub fn is_valid(&self) -> bool {
        match &self.kind {
            StrokeKind::Highlighter { points } | StrokeKind::Pen { points } => !points.is_empty(),
            StrokeKind::Arrow { start, end } => {
                let dx = end.0 - start.0;
                let dy = end.1 - start.1;
                dx * dx + dy * dy >= 4.0
            }
            StrokeKind::Rect { start, end } => {
                (end.0 - start.0).abs() >= 2.0 && (end.1 - start.1).abs() >= 2.0
            }
        }
    }

    pub fn transform_points(&mut self, mut f: impl FnMut((f32, f32)) -> (f32, f32)) {
        match &mut self.kind {
            StrokeKind::Highlighter { points } | StrokeKind::Pen { points } => {
                for p in points.iter_mut() {
                    *p = f(*p);
                }
            }
            StrokeKind::Arrow { start, end } | StrokeKind::Rect { start, end } => {
                *start = f(*start);
                *end = f(*end);
            }
        }
    }

    /// Hit-test in image-pixel coordinates for the stroke eraser.
    pub fn hit_test(&self, pt: (f32, f32), pad: f32) -> bool {
        let thresh = self.width * 0.5 + pad;
        let thresh_sq = thresh * thresh;
        match &self.kind {
            StrokeKind::Highlighter { points } | StrokeKind::Pen { points } => {
                if points.is_empty() {
                    return false;
                }
                if points.len() == 1 {
                    return dist_sq(pt, points[0]) <= thresh_sq;
                }
                for seg in points.windows(2) {
                    if point_to_segment_dist_sq(pt, seg[0], seg[1]) <= thresh_sq {
                        return true;
                    }
                }
                false
            }
            StrokeKind::Arrow { start, end } => {
                if point_to_segment_dist_sq(pt, *start, *end) <= thresh_sq {
                    return true;
                }
                if let Some((tip, left, right)) = arrow_head_triangle(*start, *end, self.width) {
                    point_in_triangle(pt, tip, left, right)
                        || point_to_segment_dist_sq(pt, tip, left) <= pad * pad
                        || point_to_segment_dist_sq(pt, tip, right) <= pad * pad
                        || point_to_segment_dist_sq(pt, left, right) <= pad * pad
                } else {
                    false
                }
            }
            StrokeKind::Rect { start, end } => {
                let x0 = start.0.min(end.0);
                let y0 = start.1.min(end.1);
                let x1 = start.0.max(end.0);
                let y1 = start.1.max(end.1);
                let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
                for i in 0..4 {
                    if point_to_segment_dist_sq(pt, corners[i], corners[(i + 1) % 4]) <= thresh_sq {
                        return true;
                    }
                }
                false
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum AnnotOp {
    Add(Stroke),
    /// Removed `(index_at_removal, stroke)` in chronological removal order.
    Erase(Vec<(usize, Stroke)>),
    Clear(Vec<Stroke>),
}

impl AnnotOp {
    fn transform_points(&mut self, mut f: impl FnMut((f32, f32)) -> (f32, f32)) {
        match self {
            Self::Add(s) => s.transform_points(f),
            Self::Erase(list) => {
                for (_, s) in list.iter_mut() {
                    s.transform_points(&mut f);
                }
            }
            Self::Clear(list) => {
                for s in list.iter_mut() {
                    s.transform_points(&mut f);
                }
            }
        }
    }
}

/// Per-slide annotation state preserved across slide navigation.
#[derive(Debug, Clone, Default)]
pub struct SlideAnnotations {
    pub strokes: Vec<Stroke>,
    pub undo_ops: Vec<AnnotOp>,
    pub redo_ops: Vec<AnnotOp>,
}

impl SlideAnnotations {
    pub fn is_dirty(&self) -> bool {
        !self.strokes.is_empty()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_ops.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_ops.is_empty()
    }

    pub fn push_stroke(&mut self, stroke: Stroke) {
        self.strokes.push(stroke.clone());
        self.undo_ops.push(AnnotOp::Add(stroke));
        self.redo_ops.clear();
    }

    pub fn push_erase_batch(&mut self, removed: Vec<(usize, Stroke)>) {
        if removed.is_empty() {
            return;
        }
        self.undo_ops.push(AnnotOp::Erase(removed));
        self.redo_ops.clear();
    }

    pub fn clear_with_undo(&mut self) -> bool {
        if self.strokes.is_empty() {
            return false;
        }
        let prev = std::mem::take(&mut self.strokes);
        self.undo_ops.push(AnnotOp::Clear(prev));
        self.redo_ops.clear();
        true
    }

    pub fn undo(&mut self) -> bool {
        let Some(op) = self.undo_ops.pop() else {
            return false;
        };
        match &op {
            AnnotOp::Add(_) => {
                self.strokes.pop();
            }
            AnnotOp::Erase(removed) => {
                for (idx, stroke) in removed.iter().rev() {
                    let pos = (*idx).min(self.strokes.len());
                    self.strokes.insert(pos, stroke.clone());
                }
            }
            AnnotOp::Clear(prev) => {
                self.strokes = prev.clone();
            }
        }
        self.redo_ops.push(op);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(op) = self.redo_ops.pop() else {
            return false;
        };
        match &op {
            AnnotOp::Add(stroke) => {
                self.strokes.push(stroke.clone());
            }
            AnnotOp::Erase(removed) => {
                for (idx, _) in removed {
                    if *idx < self.strokes.len() {
                        self.strokes.remove(*idx);
                    }
                }
            }
            AnnotOp::Clear(_) => {
                self.strokes.clear();
            }
        }
        self.undo_ops.push(op);
        true
    }

    /// Erase the top-most stroke hit at `pt`, returning `(removed_index, stroke)` if hit.
    pub fn erase_at(&mut self, pt: (f32, f32), pad: f32) -> Option<(usize, Stroke)> {
        for idx in (0..self.strokes.len()).rev() {
            if self.strokes[idx].hit_test(pt, pad) {
                let s = self.strokes.remove(idx);
                return Some((idx, s));
            }
        }
        None
    }

    /// Transform all coordinates when the image is rotated 90 degrees clockwise.
    pub fn rotate_cw(&mut self, old_w: u32, old_h: u32) {
        let _ = old_w;
        let h = old_h as f32;
        self.transform_all(|(x, y)| (h - y, x));
    }

    /// Transform all coordinates when the image is rotated 90 degrees counterclockwise.
    pub fn rotate_ccw(&mut self, old_w: u32, old_h: u32) {
        let _ = old_h;
        let w = old_w as f32;
        self.transform_all(|(x, y)| (y, w - x));
    }

    pub fn flip_h(&mut self, w: u32) {
        let wf = w as f32;
        self.transform_all(|(x, y)| (wf - x, y));
    }

    pub fn flip_v(&mut self, h: u32) {
        let hf = h as f32;
        self.transform_all(|(x, y)| (x, hf - y));
    }

    fn transform_all(&mut self, mut f: impl FnMut((f32, f32)) -> (f32, f32)) {
        for s in &mut self.strokes {
            s.transform_points(&mut f);
        }
        for op in &mut self.undo_ops {
            op.transform_points(&mut f);
        }
        for op in &mut self.redo_ops {
            op.transform_points(&mut f);
        }
    }
}

/// Canonical slide key (canonical path if accessible, else original path).
pub fn slide_key(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

// ---------------------------------------------------------------------------
// Geometry helpers
// ---------------------------------------------------------------------------

fn dist_sq(a: (f32, f32), b: (f32, f32)) -> f32 {
    let dx = a.0 - b.0;
    let dy = a.1 - b.1;
    dx * dx + dy * dy
}

fn point_to_segment_dist_sq(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let vx = b.0 - a.0;
    let vy = b.1 - a.1;
    let len_sq = vx * vx + vy * vy;
    if len_sq < 1e-6 {
        return dist_sq(p, a);
    }
    let t = (((p.0 - a.0) * vx + (p.1 - a.1) * vy) / len_sq).clamp(0.0, 1.0);
    let proj = (a.0 + t * vx, a.1 + t * vy);
    dist_sq(p, proj)
}

type Pt = (f32, f32);

fn arrow_head_triangle(start: Pt, end: Pt, width: f32) -> Option<(Pt, Pt, Pt)> {
    let dx = end.0 - start.0;
    let dy = end.1 - start.1;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1.5 {
        return None;
    }
    let ux = dx / len;
    let uy = dy / len;
    let head_len = (width * 3.8).min(len * 0.65).max((width * 2.0).min(len * 0.85));
    let head_half_w = head_len * 0.46;
    let bx = end.0 - ux * head_len;
    let by = end.1 - uy * head_len;
    let left = (bx - uy * head_half_w, by + ux * head_half_w);
    let right = (bx + uy * head_half_w, by - ux * head_half_w);
    Some((end, left, right))
}

fn point_in_triangle(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let sign = |p1: (f32, f32), p2: (f32, f32), p3: (f32, f32)| {
        (p1.0 - p3.0) * (p2.1 - p3.1) - (p2.0 - p3.0) * (p1.1 - p3.1)
    };
    let d1 = sign(p, a, b);
    let d2 = sign(p, b, c);
    let d3 = sign(p, c, a);
    let has_neg = (d1 < 0.0) || (d2 < 0.0) || (d3 < 0.0);
    let has_pos = (d1 > 0.0) || (d2 > 0.0) || (d3 > 0.0);
    !(has_neg && has_pos)
}

// ---------------------------------------------------------------------------
// tiny-skia rendering (live canvas overlay + 1:1 full-res compositing)
// ---------------------------------------------------------------------------

pub fn draw_stroke_to_pixmap(pm: &mut PixmapMut<'_>, stroke: &Stroke, transform: Transform) {
    let (r, g, b) = stroke.color;
    let a = (stroke.alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(r, g, b, a));
    paint.anti_alias = true;
    paint.blend_mode = BlendMode::SourceOver;

    match &stroke.kind {
        StrokeKind::Highlighter { points } | StrokeKind::Pen { points } => {
            if points.is_empty() {
                return;
            }
            let mut pb = PathBuilder::new();
            pb.move_to(points[0].0, points[0].1);
            if points.len() == 1 {
                pb.line_to(points[0].0 + 0.05, points[0].1);
            } else {
                for &(x, y) in &points[1..] {
                    pb.line_to(x, y);
                }
            }
            if let Some(path) = pb.finish() {
                let sk_stroke = SkiaStroke {
                    width: stroke.width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..SkiaStroke::default()
                };
                pm.stroke_path(&path, &paint, &sk_stroke, transform, None);
            }
        }
        StrokeKind::Arrow { start, end } => {
            let Some((tip, left, right)) = arrow_head_triangle(*start, *end, stroke.width) else {
                return;
            };
            let dx = end.0 - start.0;
            let dy = end.1 - start.1;
            let len = (dx * dx + dy * dy).sqrt().max(1.0);
            let ux = dx / len;
            let uy = dy / len;
            let head_len = (stroke.width * 3.8).min(len * 0.65).max((stroke.width * 2.0).min(len * 0.85));
            let shaft_end_x = end.0 - ux * (head_len * 0.72);
            let shaft_end_y = end.1 - uy * (head_len * 0.72);

            let mut pb = PathBuilder::new();
            pb.move_to(start.0, start.1);
            pb.line_to(shaft_end_x, shaft_end_y);
            if let Some(shaft_path) = pb.finish() {
                let sk_stroke = SkiaStroke {
                    width: stroke.width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..SkiaStroke::default()
                };
                pm.stroke_path(&shaft_path, &paint, &sk_stroke, transform, None);
            }

            let mut hb = PathBuilder::new();
            hb.move_to(tip.0, tip.1);
            hb.line_to(left.0, left.1);
            hb.line_to(right.0, right.1);
            hb.close();
            if let Some(head_path) = hb.finish() {
                pm.fill_path(&head_path, &paint, FillRule::Winding, transform, None);
            }
        }
        StrokeKind::Rect { start, end } => {
            let x0 = start.0.min(end.0);
            let y0 = start.1.min(end.1);
            let rw = (end.0 - start.0).abs();
            let rh = (end.1 - start.1).abs();
            if let Some(sk_rect) = SkiaRect::from_xywh(x0, y0, rw, rh) {
                let path = PathBuilder::from_rect(sk_rect);
                let sk_stroke = SkiaStroke {
                    width: stroke.width,
                    line_cap: LineCap::Square,
                    line_join: LineJoin::Miter,
                    ..SkiaStroke::default()
                };
                pm.stroke_path(&path, &paint, &sk_stroke, transform, None);
            }
        }
    }
}

/// Overlay committed + active annotations onto the live `ShmSurface` over the visible image rect.
#[allow(clippy::too_many_arguments)]
pub fn render_annotations_overlay(
    surf: &mut ShmSurface,
    canvas: Rect,
    img_w: u32,
    img_h: u32,
    ox: f32,
    oy: f32,
    zoom: f32,
    strokes: &[Stroke],
    active_stroke: Option<&Stroke>,
) {
    if strokes.is_empty() && active_stroke.is_none() {
        return;
    }
    let disp_w = (img_w as f32 * zoom).round() as i32;
    let disp_h = (img_h as f32 * zoom).round() as i32;
    let ox_i = ox.round() as i32;
    let oy_i = oy.round() as i32;
    let x0 = ox_i.max(canvas.x).max(0);
    let y0 = oy_i.max(canvas.y).max(0);
    let x1 = (ox_i + disp_w).min(canvas.x + canvas.w).min(surf.width() as i32);
    let y1 = (oy_i + disp_h).min(canvas.y + canvas.h).min(surf.height() as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let vis_w = (x1 - x0) as u32;
    let vis_h = (y1 - y0) as u32;
    let Some(mut pm) = Pixmap::new(vis_w, vis_h) else {
        return;
    };
    let transform = Transform::from_scale(zoom, zoom)
        .post_translate(ox_i as f32 - x0 as f32, oy_i as f32 - y0 as f32);

    {
        let mut pmut = pm.as_mut();
        for s in strokes {
            draw_stroke_to_pixmap(&mut pmut, s, transform);
        }
        if let Some(s) = active_stroke {
            draw_stroke_to_pixmap(&mut pmut, s, transform);
        }
    }

    // Blend premultiplied RGBA pixmap onto opaque BGRA ShmSurface
    let src = pm.data();
    let sw = surf.width() as usize;
    let dst = surf.pixels_mut();
    for ry in 0..vis_h as usize {
        let srow = ry * vis_w as usize * 4;
        let drow = (y0 as usize + ry) * sw * 4 + (x0 as usize) * 4;
        for rx in 0..vis_w as usize {
            let so = srow + rx * 4;
            let a = src[so + 3] as u32;
            if a == 0 {
                continue;
            }
            let doff = drow + rx * 4;
            if a >= 255 {
                dst[doff] = src[so + 2];
                dst[doff + 1] = src[so + 1];
                dst[doff + 2] = src[so];
                dst[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                let pr = src[so] as u32;
                let pg = src[so + 1] as u32;
                let pb = src[so + 2] as u32;
                let db = dst[doff] as u32;
                let dg = dst[doff + 1] as u32;
                let dr = dst[doff + 2] as u32;
                dst[doff] = (pb + (db * inv + 127) / 255).min(255) as u8;
                dst[doff + 1] = (pg + (dg * inv + 127) / 255).min(255) as u8;
                dst[doff + 2] = (pr + (dr * inv + 127) / 255).min(255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

/// Composite `strokes` onto a full-resolution straight RGBA8 buffer at exact 1:1 native pixels.
pub fn composite_annotations_rgba(
    w: u32,
    h: u32,
    base_rgba: &[u8],
    strokes: &[Stroke],
) -> Result<Vec<u8>, String> {
    if strokes.is_empty() {
        return Ok(base_rgba.to_vec());
    }
    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "image dimensions overflow".to_string())?;
    if base_rgba.len() != expected {
        return Err("image buffer size mismatch".into());
    }
    let mut pm = Pixmap::new(w, h).ok_or_else(|| "failed to allocate pixmap".to_string())?;
    // Convert straight RGBA -> premultiplied RGBA into tiny-skia pixmap
    let pdata = pm.data_mut();
    for (dst_px, src_px) in pdata
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(base_rgba.as_chunks::<4>().0.iter())
    {
        let a = src_px[3] as u32;
        if a == 255 {
            dst_px.copy_from_slice(src_px);
        } else if a == 0 {
            dst_px.fill(0);
        } else {
            dst_px[0] = ((src_px[0] as u32 * a + 127) / 255) as u8;
            dst_px[1] = ((src_px[1] as u32 * a + 127) / 255) as u8;
            dst_px[2] = ((src_px[2] as u32 * a + 127) / 255) as u8;
            dst_px[3] = a as u8;
        }
    }

    {
        let mut pmut = pm.as_mut();
        for s in strokes {
            draw_stroke_to_pixmap(&mut pmut, s, Transform::identity());
        }
    }

    // Un-premultiply back to straight RGBA8
    let mut out = vec![0u8; expected];
    for (dst_px, src_px) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(pm.data().as_chunks::<4>().0.iter())
    {
        let a = src_px[3] as u32;
        if a == 255 {
            dst_px.copy_from_slice(src_px);
        } else if let Some(nz) = std::num::NonZeroU32::new(a) {
            let d = nz.get();
            dst_px[0] = ((src_px[0] as u32 * 255 + d / 2) / d).min(255) as u8;
            dst_px[1] = ((src_px[1] as u32 * 255 + d / 2) / d).min(255) as u8;
            dst_px[2] = ((src_px[2] as u32 * 255 + d / 2) / d).min(255) as u8;
            dst_px[3] = a as u8;
        } else {
            dst_px.fill(0);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slide_annotations_undo_redo_clear_and_erase() {
        let mut sa = SlideAnnotations::default();
        assert!(!sa.is_dirty());
        assert!(!sa.can_undo());
        assert!(!sa.can_redo());

        let mut s1 = Stroke::new_for_tool(AnnotTool::Highlighter, (10.0, 10.0), ANNOT_COLORS[1], 20.0).unwrap();
        s1.update_drag((100.0, 10.0));
        let mut s2 = Stroke::new_for_tool(AnnotTool::Arrow, (20.0, 50.0), ANNOT_COLORS[0], 6.0).unwrap();
        s2.update_drag((120.0, 90.0));

        sa.push_stroke(s1);
        sa.push_stroke(s2);
        assert_eq!(sa.strokes.len(), 2);
        assert!(sa.is_dirty());

        // Erase top-most arrow hit
        let hit = sa.erase_at((70.0, 70.0), 8.0);
        assert!(hit.is_some());
        sa.push_erase_batch(vec![hit.unwrap()]);
        assert_eq!(sa.strokes.len(), 1);

        // Undo erase restores arrow
        assert!(sa.undo());
        assert_eq!(sa.strokes.len(), 2);

        // Clear with undo
        assert!(sa.clear_with_undo());
        assert_eq!(sa.strokes.len(), 0);
        assert!(!sa.is_dirty());
        assert!(sa.can_undo());

        // Undo clear restores both strokes
        assert!(sa.undo());
        assert_eq!(sa.strokes.len(), 2);
        assert!(sa.is_dirty());

        // Redo clear removes them again
        assert!(sa.redo());
        assert_eq!(sa.strokes.len(), 0);
    }

    #[test]
    fn test_rotate_cw_and_ccw_roundtrip() {
        let mut sa = SlideAnnotations::default();
        let mut s = Stroke::new_for_tool(AnnotTool::Rect, (10.0, 20.0), ANNOT_COLORS[2], 5.0).unwrap();
        s.update_drag((50.0, 80.0));
        sa.push_stroke(s);

        let (w, h) = (200u32, 100u32);
        sa.rotate_cw(w, h);
        // After CW rotation: new size is (100, 200); (10, 20) -> (80, 10), (50, 80) -> (20, 50)
        if let StrokeKind::Rect { start, end } = sa.strokes[0].kind {
            assert!((start.0 - 80.0).abs() < 1e-3 && (start.1 - 10.0).abs() < 1e-3);
            assert!((end.0 - 20.0).abs() < 1e-3 && (end.1 - 50.0).abs() < 1e-3);
        } else {
            panic!("expected rect");
        }

        // CCW back to (200, 100) restores exact coordinates
        sa.rotate_ccw(h, w);
        if let StrokeKind::Rect { start, end } = sa.strokes[0].kind {
            assert!((start.0 - 10.0).abs() < 1e-3 && (start.1 - 20.0).abs() < 1e-3);
            assert!((end.0 - 50.0).abs() < 1e-3 && (end.1 - 80.0).abs() < 1e-3);
        } else {
            panic!("expected rect");
        }
    }

    #[test]
    fn test_composite_highlighter_translucent_and_arrow_opaque() {
        let (w, h) = (100u32, 100u32);
        // Solid mid-blue background (40, 60, 180, 255)
        let mut base = vec![0u8; (w * h * 4) as usize];
        for px in base.as_chunks_mut::<4>().0.iter_mut() {
            px[0] = 40;
            px[1] = 60;
            px[2] = 180;
            px[3] = 255;
        }
        let mut hl = Stroke::new_for_tool(AnnotTool::Highlighter, (10.0, 25.0), ANNOT_COLORS[1], 16.0).unwrap();
        hl.update_drag((90.0, 25.0));
        let mut arr = Stroke::new_for_tool(AnnotTool::Arrow, (10.0, 75.0), ANNOT_COLORS[0], 6.0).unwrap();
        arr.update_drag((90.0, 75.0));

        let out = composite_annotations_rgba(w, h, &base, &[hl, arr]).unwrap();
        // Check yellow translucent highlight at (50, 25): blended with background, neither pure yellow nor unchanged blue
        let o_hl = (25 * w as usize + 50) * 4;
        assert!(out[o_hl] > 100 && out[o_hl] < 200, "R should be blended: {}", out[o_hl]);
        assert!(out[o_hl + 1] > 100 && out[o_hl + 1] < 200, "G should be blended: {}", out[o_hl + 1]);
        assert!(out[o_hl + 2] > 80 && out[o_hl + 2] < 130, "B should retain underlying blue: {}", out[o_hl + 2]);
        assert_eq!(out[o_hl + 3], 255);

        // Check opaque red arrow shaft at (50, 75)
        let o_arr = (75 * w as usize + 50) * 4;
        assert_eq!((out[o_arr], out[o_arr + 1], out[o_arr + 2], out[o_arr + 3]), (0xe8, 0x11, 0x23, 255));

        // Unpainted pixel at (50, 50) stays exact background
        let o_bg = (50 * w as usize + 50) * 4;
        assert_eq!((out[o_bg], out[o_bg + 1], out[o_bg + 2], out[o_bg + 3]), (40, 60, 180, 255));
    }
}
