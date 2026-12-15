//! Shared 200% HiDPI drawing primitives for Control Panel, Advanced Security (wf.msc),
//! and modal dialogs — with strict 4-sided pixel-exact rectangle clipping (`UiRect`) and
//! exact `TableGeom` layout invariants across 100%–200% scaling.

use nfua_common_rs::modern_ui::{self, mix_rgb, ModernTokens};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::icons::FirewallIcons;
use crate::theme::{px, Palette, Rgb};

/// Minimal pixel-buffer abstraction so both production `ShmSurface` and headless
/// `#[cfg(test)] MemSurface` share identical rendering & pixel-exact clipping tests.
pub trait PixelTarget {
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn pixels(&self) -> &[u8];
    fn pixels_mut(&mut self) -> &mut [u8];
    fn clear(&mut self, rgb: Rgb);
    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: Rgb);
    fn as_shm_mut(&mut self) -> Option<&mut ShmSurface> {
        None
    }
}

impl PixelTarget for ShmSurface {
    fn width(&self) -> u32 {
        ShmSurface::width(self)
    }

    fn height(&self) -> u32 {
        ShmSurface::height(self)
    }

    fn pixels(&self) -> &[u8] {
        ShmSurface::pixels(self)
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        ShmSurface::pixels_mut(self)
    }

    fn clear(&mut self, rgb: Rgb) {
        ShmSurface::clear(self, rgb);
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: Rgb) {
        ShmSurface::fill_rect(self, x, y, w, h, rgb);
    }

    fn as_shm_mut(&mut self) -> Option<&mut ShmSurface> {
        Some(self)
    }
}

#[cfg(test)]
pub struct MemSurface {
    w: u32,
    h: u32,
    buf: Vec<u8>,
}

#[cfg(test)]
impl MemSurface {
    pub fn new(w: u32, h: u32) -> Self {
        Self {
            w,
            h,
            buf: vec![0u8; (w as usize) * (h as usize) * 4],
        }
    }

    pub fn pixel_rgb(&self, x: i32, y: i32) -> Rgb {
        let off = ((y as usize) * (self.w as usize) + (x as usize)) * 4;
        (self.buf[off + 2], self.buf[off + 1], self.buf[off])
    }
}

#[cfg(test)]
impl PixelTarget for MemSurface {
    fn width(&self) -> u32 {
        self.w
    }

    fn height(&self) -> u32 {
        self.h
    }

    fn pixels(&self) -> &[u8] {
        &self.buf
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        &mut self.buf
    }

    fn clear(&mut self, rgb: Rgb) {
        let pat = [rgb.2, rgb.1, rgb.0, 255u8];
        for px in self.buf.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&pat);
        }
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: Rgb) {
        let bw = self.w as i32;
        let bh = self.h as i32;
        let x0 = x.max(0).min(bw);
        let y0 = y.max(0).min(bh);
        let x1 = (x + w).max(0).min(bw);
        let y1 = (y + h).max(0).min(bh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let pat = [rgb.2, rgb.1, rgb.0, 255u8];
        let stride = self.w as usize;
        for py in y0..y1 {
            let row_off = (py as usize) * stride;
            for px in x0..x1 {
                let off = (row_off + px as usize) * 4;
                self.buf[off..off + 4].copy_from_slice(&pat);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UiRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl UiRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn is_empty(self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn contains(self, px_x: i32, px_y: i32) -> bool {
        self.w > 0
            && self.h > 0
            && px_x >= self.x
            && px_x < self.x + self.w
            && px_y >= self.y
            && px_y < self.y + self.h
    }

    pub fn right(self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub fn intersect(self, other: Self) -> Self {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        Self {
            x: x0,
            y: y0,
            w: (x1 - x0).max(0),
            h: (y1 - y0).max(0),
        }
    }
}

/// Exact non-overlapping pixel geometry for a scrollable table with optional outer border,
/// header row, header bottom separator, vertical scrollbar, and horizontal scrollbar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TableGeom {
    pub outer: UiRect,
    pub inner: UiRect,
    pub header: UiRect,
    pub header_sep_y: i32,
    pub body: UiRect,
    pub vscroll: UiRect,
    pub hscroll: UiRect,
    pub corner: UiRect,
    pub border_t: i32,
    pub sep_t: i32,
}

impl TableGeom {
    pub fn compute(
        outer: UiRect,
        hdr_h: i32,
        border_t: i32,
        sep_t: i32,
        vscroll_w: i32,
        hscroll_h: i32,
    ) -> Self {
        let bt = border_t.max(0);
        let st = sep_t.max(0);
        let inner = UiRect::new(
            outer.x + bt,
            outer.y + bt,
            (outer.w - 2 * bt).max(0),
            (outer.h - 2 * bt).max(0),
        );
        let hh = hdr_h.max(0).min(inner.h);
        let header = UiRect::new(inner.x, inner.y, inner.w, hh);
        let header_sep_y = header.bottom();
        let body_top = (header_sep_y + st).min(inner.bottom());
        let hsh = hscroll_h.max(0).min((inner.bottom() - body_top).max(0));
        let body_bottom = (inner.bottom() - hsh).max(body_top);
        let body_h = (body_bottom - body_top).max(0);
        let vsw = vscroll_w.max(0).min(inner.w);
        let body_w = (inner.w - vsw).max(0);
        let body = UiRect::new(inner.x, body_top, body_w, body_h);
        let vscroll = UiRect::new(inner.right() - vsw, body_top, vsw, body_h);
        let hscroll = UiRect::new(inner.x, body_bottom, body_w, hsh);
        let corner = UiRect::new(inner.right() - vsw, body_bottom, vsw, hsh);
        Self {
            outer,
            inner,
            header,
            header_sep_y,
            body,
            vscroll,
            hscroll,
            corner,
            border_t: bt,
            sep_t: st,
        }
    }
}

/// A logical rectangle in physical pixels with snapped edges: `x0 = round(lx*s)`,
/// `x1 = round((lx+lw)*s)` (never truncation), so neighbours share an edge at 125/150/175 %.
pub fn snap_rect(lx: i32, ly: i32, lw: i32, lh: i32, s: f32) -> UiRect {
    let r = |v: i32| (v as f32 * s).round() as i32;
    let (x0, y0) = (r(lx), r(ly));
    UiRect::new(x0, y0, r(lx + lw) - x0, r(ly + lh) - y0)
}

pub fn surface_rect<S: PixelTarget>(surf: &S) -> UiRect {
    UiRect::new(0, 0, surf.width() as i32, surf.height() as i32)
}

pub fn fill_rect_clipped<S: PixelTarget>(surf: &mut S, rect: UiRect, clip: UiRect, rgb: Rgb) {
    let r = rect.intersect(clip);
    if !r.is_empty() {
        surf.fill_rect(r.x, r.y, r.w, r.h, rgb);
    }
}

pub fn stroke_rect_clipped<S: PixelTarget>(
    surf: &mut S,
    rect: UiRect,
    thickness: i32,
    clip: UiRect,
    rgb: Rgb,
) {
    if rect.is_empty() {
        return;
    }
    let t = thickness.max(1);
    fill_rect_clipped(surf, UiRect::new(rect.x, rect.y, rect.w, t), clip, rgb);
    fill_rect_clipped(
        surf,
        UiRect::new(rect.x, rect.bottom() - t, rect.w, t),
        clip,
        rgb,
    );
    fill_rect_clipped(surf, UiRect::new(rect.x, rect.y, t, rect.h), clip, rgb);
    fill_rect_clipped(
        surf,
        UiRect::new(rect.right() - t, rect.y, t, rect.h),
        clip,
        rgb,
    );
}

/// Draw a single line of text strictly clipped to all 4 edges of `clip`.
/// Zero pixels can ever be written outside `clip.intersect(surface_rect(surf))`.
#[allow(clippy::too_many_arguments)]
pub fn draw_line_clipped<S: PixelTarget>(
    surf: &mut S,
    text: &mut TextEngine,
    origin_x: i32,
    baseline_y: i32,
    clip: UiRect,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
) -> i32 {
    if s.is_empty() {
        return 0;
    }
    let c = clip.intersect(surface_rect(surf));
    if c.is_empty() || origin_x >= c.right() {
        return 0;
    }
    let (ascent, descent, _lh) = text.line_metrics(logical_px, scale, role);
    let band_top = baseline_y - ascent - 8;
    let band_bot = baseline_y + descent + 8;
    if band_bot <= c.y || band_top >= c.bottom() {
        return 0;
    }
    let y0 = band_top.max(c.y);
    let y1 = band_bot.min(c.bottom());
    if y0 >= y1 {
        return 0;
    }

    let bw = surf.width() as usize;
    let row_bytes = bw * 4;
    let slice_start = (y0 as usize) * row_bytes;
    let slice_end = (y1 as usize) * row_bytes;
    let slice_h = (y1 - y0) as u32;

    // `TextEngine::draw_line_bgra` clips horizontally to `[0, clip_max_x)`.
    // When `origin_x` is left of or very close to `c.x` (e.g. horizontal scrolling or
    // negative left bearing), preserve `[save_x0 .. c.x)` on `[y0 .. y1)` and restore after.
    let save_x0 = if c.x > 0 && origin_x < c.x + 8 {
        (origin_x - 8).max(0).min(c.x)
    } else {
        c.x
    };
    let guard_w = (c.x - save_x0).max(0) as usize;
    let saved = if guard_w > 0 {
        let buf = surf.pixels();
        let mut tmp = vec![0u8; (slice_h as usize) * guard_w * 4];
        for r in 0..slice_h as usize {
            let src_off = ((y0 as usize + r) * bw + save_x0 as usize) * 4;
            let dst_off = r * guard_w * 4;
            tmp[dst_off..dst_off + guard_w * 4]
                .copy_from_slice(&buf[src_off..src_off + guard_w * 4]);
        }
        tmp
    } else {
        Vec::new()
    };

    let w = {
        let buf = surf.pixels_mut();
        text.draw_line_bgra(
            &mut buf[slice_start..slice_end],
            bw as u32,
            slice_h,
            origin_x,
            baseline_y - y0,
            c.right(),
            s,
            logical_px,
            scale,
            role,
            color,
        )
    };

    if !saved.is_empty() {
        let buf = surf.pixels_mut();
        for r in 0..slice_h as usize {
            let dst_off = ((y0 as usize + r) * bw + save_x0 as usize) * 4;
            let src_off = r * guard_w * 4;
            buf[dst_off..dst_off + guard_w * 4]
                .copy_from_slice(&saved[src_off..src_off + guard_w * 4]);
        }
    }
    w
}

/// Draw a single line of text vertically centered inside `[y, y + box_h]`, strictly clipped to `clip`.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_centered_y_clipped<S: PixelTarget>(
    surf: &mut S,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    box_h: i32,
    clip: UiRect,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
) -> i32 {
    let baseline = text.optical_baseline_y(y, box_h, logical_px, scale, role);
    draw_line_clipped(surf, text, x, baseline, clip, s, logical_px, scale, role, color)
}

/// Draw a single line of text with top edge at `y`, strictly clipped to `clip`.
/// Returns `(width_phys, line_height_phys)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_top_clipped<S: PixelTarget>(
    surf: &mut S,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    clip: UiRect,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
) -> (i32, i32) {
    let (ascent, _descent, lh) = text.line_metrics(logical_px, scale, role);
    let baseline = y + ascent;
    let w = draw_line_clipped(surf, text, x, baseline, clip, s, logical_px, scale, role, color);
    (w, lh)
}

/// Draw elided single-line text vertically centered in `[y, y + box_h]`, strictly clipped to `clip`.
/// `max_w` controls elision budget (e.g. cell width minus padding), while `clip` guarantees
/// zero pixels can ever escape the cell or viewport rectangle.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_elided_cy_clipped<S: PixelTarget>(
    surf: &mut S,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    box_h: i32,
    max_w: i32,
    clip: UiRect,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
) -> i32 {
    if max_w <= 2 || s.is_empty() || clip.is_empty() {
        return 0;
    }
    let shown = text.elide_right(s, max_w, logical_px, scale, role);
    let eff_clip = clip.intersect(UiRect::new(clip.x, clip.y, (x + max_w - clip.x).max(0), clip.h));
    if eff_clip.is_empty() {
        return 0;
    }
    draw_text_centered_y_clipped(
        surf,
        text,
        x,
        y,
        box_h,
        eff_clip,
        &shown,
        logical_px,
        scale,
        role,
        color,
    )
}

/// Word-wrap `s` into lines fitting `max_w` physical pixels.
pub fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    if max_w <= 16 {
        return vec![s.to_string()];
    }
    let mut lines = Vec::new();
    for para in s.split('\n') {
        if para.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text.measure_width(&cand, logical_px, scale, role) <= max_w || cur.is_empty() {
                cur = cand;
            } else {
                lines.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Draw word-wrapped text starting at `(x, y)` strictly clipped to `clip`.
/// Returns total physical height consumed.
#[allow(clippy::too_many_arguments)]
pub fn draw_wrapped_clipped<S: PixelTarget>(
    surf: &mut S,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    clip: UiRect,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
    underline: bool,
) -> i32 {
    let lines = wrap_lines(text, s, max_w, logical_px, scale, role);
    let (ascent, _desc, lh) = text.line_metrics(logical_px, scale, role);
    let step = (lh as f32 * 1.15).round() as i32;
    let line_clip = clip.intersect(UiRect::new(
        clip.x,
        clip.y,
        (x + max_w + 4 - clip.x).max(0),
        clip.h,
    ));
    let mut cy = y;
    for line in &lines {
        if cy + step > line_clip.y && cy < line_clip.bottom() && !line_clip.is_empty() {
            let w = draw_line_clipped(
                surf,
                text,
                x,
                cy + ascent,
                line_clip,
                line,
                logical_px,
                scale,
                role,
                color,
            );
            if underline && w > 0 {
                let uy = cy + ascent + (scale.round() as i32).max(1);
                let uh = (scale * 0.7).round().max(1.0) as i32;
                fill_rect_clipped(surf, UiRect::new(x, uy, w, uh), line_clip, color);
            }
        }
        cy += step;
    }
    (cy - y).max(step)
}

/// Measure height of word-wrapped text without drawing.
pub fn measure_wrapped_height(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> i32 {
    let lines = wrap_lines(text, s, max_w, logical_px, scale, role);
    let (_ascent, _desc, lh) = text.line_metrics(logical_px, scale, role);
    let step = (lh as f32 * 1.15).round() as i32;
    (lines.len() as i32) * step
}

/// Strip legacy applet filename tags (`(firewall.cpl)` / `(wf.msc)`) from
/// translated UI strings so visible labels stay clean across all locales.
pub fn strip_legacy_applet_tags(s: &str) -> String {
    s.replace(" (firewall.cpl)", "")
        .replace("(firewall.cpl)", "")
        .replace(" (wf.msc)", "")
        .replace("(wf.msc)", "")
}

#[inline]
fn blend_px_bgra(buf: &mut [u8], idx: usize, col: Rgb, alpha: f32) {
    if alpha <= 0.002 {
        return;
    }
    if alpha >= 0.998 {
        buf[idx] = col.2;
        buf[idx + 1] = col.1;
        buf[idx + 2] = col.0;
        buf[idx + 3] = 255;
        return;
    }
    let inv = 1.0 - alpha;
    buf[idx] = ((buf[idx] as f32) * inv + (col.2 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 1] = ((buf[idx + 1] as f32) * inv + (col.1 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 2] = ((buf[idx + 2] as f32) * inv + (col.0 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 3] = 255;
}

/// Anti-aliased filled rounded rectangle strictly clipped to `clip`.
/// Delegates to `nfua_common_rs::modern_ui::fill_rounded_rect` when unclipped on `ShmSurface`.
pub fn fill_rounded_rect_clipped<S: PixelTarget>(
    surf: &mut S,
    rect: UiRect,
    radius: i32,
    clip: UiRect,
    col: Rgb,
) {
    if rect.w <= 0 || rect.h <= 0 {
        return;
    }
    let vis = rect.intersect(clip).intersect(surface_rect(surf));
    if vis.is_empty() {
        return;
    }
    let r = radius.clamp(0, (rect.w.min(rect.h) / 2).max(0));
    if r == 0 {
        surf.fill_rect(vis.x, vis.y, vis.w, vis.h, col);
        return;
    }
    if vis == rect {
        if let Some(shm) = surf.as_shm_mut() {
            modern_ui::fill_rounded_rect(shm, rect.x, rect.y, rect.w, rect.h, r, col);
            return;
        }
    }
    let sw = surf.width() as usize;
    let rf = r as f32;
    let cx_l = rect.x as f32 + rf;
    let cx_r = rect.right() as f32 - rf;
    let cy_t = rect.y as f32 + rf;
    let cy_b = rect.bottom() as f32 - rf;
    let buf = surf.pixels_mut();
    for py in vis.y..vis.bottom() {
        let fy = py as f32 + 0.5;
        let dy = if fy < cy_t {
            cy_t - fy
        } else if fy > cy_b {
            fy - cy_b
        } else {
            0.0
        };
        let row_off = (py as usize) * sw * 4;
        if dy == 0.0 {
            for px_x in vis.x..vis.right() {
                let i = row_off + (px_x as usize) * 4;
                buf[i] = col.2;
                buf[i + 1] = col.1;
                buf[i + 2] = col.0;
                buf[i + 3] = 255;
            }
            continue;
        }
        for px_x in vis.x..vis.right() {
            let fx = px_x as f32 + 0.5;
            let dx = if fx < cx_l {
                cx_l - fx
            } else if fx > cx_r {
                fx - cx_r
            } else {
                0.0
            };
            let cov = if dx == 0.0 {
                1.0
            } else {
                let d = (dx * dx + dy * dy).sqrt();
                (rf + 0.5 - d).clamp(0.0, 1.0)
            };
            if cov > 0.002 {
                blend_px_bgra(buf, row_off + (px_x as usize) * 4, col, cov);
            }
        }
    }
}

/// Anti-aliased stroked rounded rectangle strictly clipped to `clip`.
/// Delegates to `nfua_common_rs::modern_ui::stroke_rounded_rect` when unclipped on `ShmSurface`.
pub fn stroke_rounded_rect_clipped<S: PixelTarget>(
    surf: &mut S,
    rect: UiRect,
    radius: i32,
    thickness: i32,
    clip: UiRect,
    col: Rgb,
) {
    if rect.w <= 0 || rect.h <= 0 || thickness <= 0 {
        return;
    }
    let vis = rect.intersect(clip).intersect(surface_rect(surf));
    if vis.is_empty() {
        return;
    }
    let r = radius.clamp(0, (rect.w.min(rect.h) / 2).max(0));
    if r == 0 {
        stroke_rect_clipped(surf, rect, thickness, clip, col);
        return;
    }
    if vis == rect {
        if let Some(shm) = surf.as_shm_mut() {
            modern_ui::stroke_rounded_rect(shm, rect.x, rect.y, rect.w, rect.h, r, thickness, col);
            return;
        }
    }
    let sw = surf.width() as usize;
    let t = thickness as f32;
    let rf = r as f32;
    let cx = rect.x as f32 + (rect.w as f32) * 0.5;
    let cy = rect.y as f32 + (rect.h as f32) * 0.5;
    let hx = (rect.w as f32) * 0.5 - rf;
    let hy = (rect.h as f32) * 0.5 - rf;
    let buf = surf.pixels_mut();
    for py in vis.y..vis.bottom() {
        let fy = (py as f32 + 0.5 - cy).abs();
        let qy = (fy - hy).max(0.0);
        let row_off = (py as usize) * sw * 4;
        for px_x in vis.x..vis.right() {
            let fx = (px_x as f32 + 0.5 - cx).abs();
            let qx = (fx - hx).max(0.0);
            let sd = (qx * qx + qy * qy).sqrt() + (fx - hx).max(fy - hy).min(0.0) - rf;
            let outer = (0.5 - sd).clamp(0.0, 1.0);
            let inner = (sd + t + 0.5).clamp(0.0, 1.0);
            let cov = outer.min(inner);
            if cov > 0.002 {
                blend_px_bgra(buf, row_off + (px_x as usize) * 4, col, cov);
            }
        }
    }
}

/// Draw a Code C — Titanium Neon `12 lpx` elevated card with 12% dark-mode top specular hairline,
/// strictly clipped to `clip`. Delegates to `modern_ui::draw_card` when unclipped on `ShmSurface`.
pub fn draw_card_clipped<S: PixelTarget>(
    surf: &mut S,
    rect: UiRect,
    clip: UiRect,
    scale: f32,
    tok: &ModernTokens,
) {
    let vis = rect.intersect(clip).intersect(surface_rect(surf));
    if vis.is_empty() {
        return;
    }
    if vis == rect {
        if let Some(shm) = surf.as_shm_mut() {
            modern_ui::draw_card(shm, rect.x, rect.y, rect.w, rect.h, scale, tok);
            return;
        }
    }
    draw_card_tinted_clipped(surf, rect, clip, tok.card, tok.border, scale, tok);
}

/// Draw a Code C `12 lpx` rounded card with custom fill & border colors.
#[allow(clippy::too_many_arguments)]
pub fn draw_card_tinted_clipped<S: PixelTarget>(
    surf: &mut S,
    rect: UiRect,
    clip: UiRect,
    bg: Rgb,
    border: Rgb,
    scale: f32,
    tok: &ModernTokens,
) {
    if rect.intersect(clip).is_empty() {
        return;
    }
    let r = ModernTokens::radius_px(tok.r_card, rect.w, rect.h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    fill_rounded_rect_clipped(surf, rect, r, clip, bg);
    stroke_rounded_rect_clipped(surf, rect, r, bw, clip, border);
}

/// Draw a Code C — Titanium Neon full-pill toggle switch strictly clipped to `clip`.
/// Delegates to `modern_ui::draw_toggle_switch` when unclipped in normal interactive state.
#[allow(clippy::too_many_arguments)]
pub fn draw_toggle_modern_clipped<S: PixelTarget>(
    surf: &mut S,
    rect: UiRect,
    clip: UiRect,
    on: bool,
    enabled: bool,
    hovered: bool,
    pending: bool,
    tok: &ModernTokens,
) {
    let vis = rect.intersect(clip).intersect(surface_rect(surf));
    if vis.is_empty() {
        return;
    }
    if vis == rect && enabled && !hovered && !pending && tok.r_pill > 0 {
        if let Some(shm) = surf.as_shm_mut() {
            modern_ui::draw_toggle_switch(shm, rect.x, rect.y, rect.w, rect.h, on, tok);
            return;
        }
    }
    let rounded = tok.r_pill > 0;
    let r = if rounded { rect.h / 2 } else { 0 };
    let base_track = if on { tok.accent } else { tok.border_strong };
    let track = if !enabled && !pending {
        mix_rgb(base_track, tok.card, 0.55)
    } else if pending {
        mix_rgb(base_track, tok.card, 0.35)
    } else if hovered {
        mix_rgb(base_track, tok.text, 0.14)
    } else {
        base_track
    };
    fill_rounded_rect_clipped(surf, rect, r, clip, track);
    let pad = (rect.h / 8).max(2);
    let knob = (rect.h - pad * 2).max(4);
    let kx = if on {
        rect.right() - pad - knob
    } else {
        rect.x + pad
    };
    let active_knob = if on {
        tok.accent_ink
    } else {
        modern_ui::toggle_off_knob(tok)
    };
    let knob_col = if !enabled && !pending {
        let dim = mix_rgb(active_knob, tok.card, 0.45);
        nfua_common_rs::theme::ensure_visible_on_bg(dim, track, 2.4)
    } else {
        active_knob
    };
    fill_rounded_rect_clipped(
        surf,
        UiRect::new(kx, rect.y + pad, knob, knob),
        if rounded { knob / 2 } else { 0 },
        clip,
        knob_col,
    );
}

/// Draw a Code C pill/sharp badge with optional border and crisp centered label.
#[allow(clippy::too_many_arguments)]
pub fn draw_badge_pill_clipped<S: PixelTarget>(
    surf: &mut S,
    text: &mut TextEngine,
    rect: UiRect,
    clip: UiRect,
    label: &str,
    bg: Rgb,
    border: Option<Rgb>,
    fg: Rgb,
    font_px: f32,
    bold: bool,
    scale: f32,
    rounded: bool,
) {
    let vis = rect.intersect(clip);
    if vis.is_empty() {
        return;
    }
    let r = if rounded { rect.h / 2 } else { 0 };
    let bw = px(1, scale).max(1);
    fill_rounded_rect_clipped(surf, rect, r, clip, bg);
    if let Some(bcol) = border {
        stroke_rounded_rect_clipped(surf, rect, r, bw, clip, bcol);
    }
    let role = if bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let pad = px(6, scale);
    let max_tw = (rect.w - pad * 2).max(0);
    let tw = text.measure_width(label, font_px, scale, role).min(max_tw);
    let tx = rect.x + ((rect.w - tw) / 2).max(pad);
    let inner_clip = UiRect::new(rect.x + pad / 2, rect.y, (rect.w - pad).max(0), rect.h).intersect(clip);
    draw_text_elided_cy_clipped(
        surf, text, tx, rect.y, rect.h, max_tw, inner_clip, label, font_px, scale, role, fg,
    );
}

/// Draw a Code C `10 lpx` rounded search box with magnifying glass icon, live query, focus ring,
/// and optional `×` clear button. Returns the clear button's `UiRect` when `query` is non-empty.
#[allow(clippy::too_many_arguments)]
pub fn draw_search_box_clipped<S: PixelTarget>(
    surf: &mut S,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    rect: UiRect,
    clip: UiRect,
    query: &str,
    placeholder: &str,
    focused: bool,
    hover_x: i32,
    hover_y: i32,
    scale: f32,
    pal: &Palette,
) -> Option<UiRect> {
    let vis = rect.intersect(clip);
    if vis.is_empty() {
        return None;
    }
    let r = ModernTokens::radius_px(pal.tok.r_input, rect.w, rect.h, scale);
    let bw = if focused {
        px(2, scale).max(2)
    } else {
        px(1, scale).max(1)
    };
    let bcol = if focused {
        pal.tok.accent
    } else {
        pal.field_border
    };
    fill_rounded_rect_clipped(surf, rect, r, clip, pal.field);
    stroke_rounded_rect_clipped(surf, rect, r, bw, clip, bcol);

    let ic_sz = px(14, scale).max(12);
    let pad_l = px(10, scale);
    icons.blit_clipped(
        surf,
        rect.x + pad_l,
        rect.y + (rect.h - ic_sz) / 2,
        vis,
        "search",
        ic_sz as u32,
        pal,
    );

    let clear_r = if !query.is_empty() {
        let cb_sz = px(18, scale);
        let cr = UiRect::new(
            rect.right() - px(6, scale) - cb_sz,
            rect.y + (rect.h - cb_sz) / 2,
            cb_sz,
            cb_sz,
        );
        let hov = cr.intersect(vis).contains(hover_x, hover_y);
        if hov {
            let cr_rad = if pal.corner_style.is_rounded() { cb_sz / 2 } else { 0 };
            fill_rounded_rect_clipped(surf, cr, cr_rad, vis, pal.tok.hover);
        }
        let tw = text.measure_width("\u{00d7}", 12.0, scale, FontRole::UiBold);
        draw_text_centered_y_clipped(
            surf,
            text,
            cr.x + (cr.w - tw) / 2,
            cr.y,
            cr.h,
            cr.intersect(vis),
            "\u{00d7}",
            12.0,
            scale,
            FontRole::UiBold,
            if hov { pal.tok.text } else { pal.tok.muted },
        );
        Some(cr.intersect(vis))
    } else {
        None
    };

    let tx = rect.x + pad_l + ic_sz + px(7, scale);
    let right_limit = clear_r
        .map(|cr| cr.x - px(4, scale))
        .unwrap_or(rect.right() - px(10, scale));
    let avail_w = (right_limit - tx).max(0);
    let text_clip = UiRect::new(tx, rect.y + bw, avail_w, (rect.h - 2 * bw).max(0)).intersect(vis);
    let shown = if query.is_empty() {
        if focused {
            "|".to_string()
        } else {
            placeholder.to_string()
        }
    } else if focused {
        format!("{query}|")
    } else {
        query.to_string()
    };
    let fg = if query.is_empty() && !focused {
        pal.tok.muted
    } else {
        pal.field_text
    };
    draw_text_elided_cy_clipped(
        surf,
        text,
        tx,
        rect.y,
        rect.h,
        avail_w,
        text_clip,
        &shown,
        12.0,
        scale,
        FontRole::UiRegular,
        fg,
    );

    clear_r
}

/// Draw a Code C — Titanium Neon full-pill push button strictly clipped to `clip`.
/// Primary (`is_default`) uses accent fill; secondary uses `card2` / `hover` with crisp border.
#[allow(clippy::too_many_arguments)]
pub fn draw_button_clipped<S: PixelTarget>(
    surf: &mut S,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    rect: UiRect,
    clip: UiRect,
    label: &str,
    icon: Option<&str>,
    enabled: bool,
    hovered: bool,
    is_default: bool,
    scale: f32,
    pal: &Palette,
) {
    let vis = rect.intersect(clip);
    if vis.is_empty() {
        return;
    }
    let r = ModernTokens::radius_px(pal.tok.r_pill, rect.w, rect.h, scale);
    let border_w = px(1, scale).max(1);
    let (bg, border_col, fg, role) = if !enabled {
        (
            pal.tok.card,
            pal.tok.border,
            pal.disabled_text,
            FontRole::UiRegular,
        )
    } else if is_default {
        let fill = if hovered { pal.accent_hover } else { pal.accent };
        (fill, fill, pal.tok.accent_ink, FontRole::UiBold)
    } else if hovered {
        (
            pal.tok.hover,
            pal.tok.border_strong,
            pal.tok.text,
            FontRole::UiRegular,
        )
    } else {
        (
            pal.tok.card2,
            pal.tok.border_strong,
            pal.tok.text,
            FontRole::UiRegular,
        )
    };
    fill_rounded_rect_clipped(surf, rect, r, clip, bg);
    stroke_rounded_rect_clipped(surf, rect, r, border_w, clip, border_col);

    let ic_sz = px(15, scale).max(14);
    let gap = px(6, scale);
    let tw = text.measure_width(label, 12.0, scale, role);
    let total_w = if icon.is_some() {
        ic_sz + gap + tw
    } else {
        tw
    };
    let inner_clip = UiRect::new(
        rect.x + px(8, scale),
        rect.y + border_w,
        (rect.w - px(16, scale)).max(0),
        (rect.h - 2 * border_w).max(0),
    )
    .intersect(clip);
    let mut cx = rect.x + ((rect.w - total_w) / 2).max(px(8, scale));
    if let Some(ic_name) = icon {
        let iy = rect.y + (rect.h - ic_sz) / 2;
        icons.blit_clipped(surf, cx, iy, inner_clip, ic_name, ic_sz as u32, pal);
        cx += ic_sz + gap;
    }
    draw_text_centered_y_clipped(
        surf,
        text,
        cx,
        rect.y,
        rect.h,
        inner_clip,
        label,
        12.0,
        scale,
        role,
        fg,
    );
}

/// Draw a Code C — Titanium Neon danger full-pill button (crimson subtle fill or solid danger).
#[allow(clippy::too_many_arguments)]
pub fn draw_danger_button_clipped<S: PixelTarget>(
    surf: &mut S,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    rect: UiRect,
    clip: UiRect,
    label: &str,
    icon: Option<&str>,
    enabled: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) {
    let vis = rect.intersect(clip);
    if vis.is_empty() {
        return;
    }
    let r = ModernTokens::radius_px(pal.tok.r_pill, rect.w, rect.h, scale);
    let border_w = px(1, scale).max(1);
    let (bg, border_col, fg) = if !enabled {
        (pal.tok.card, pal.tok.border, pal.disabled_text)
    } else if hovered {
        (pal.tok.danger, pal.tok.danger, (255, 255, 255))
    } else {
        (
            mix_rgb(pal.tok.card, pal.tok.danger, if pal.is_light { 0.12 } else { 0.22 }),
            mix_rgb(pal.tok.border, pal.tok.danger, 0.65),
            if pal.is_light { pal.tok.danger } else { (255, 180, 180) },
        )
    };
    fill_rounded_rect_clipped(surf, rect, r, clip, bg);
    stroke_rounded_rect_clipped(surf, rect, r, border_w, clip, border_col);

    let ic_sz = px(15, scale).max(14);
    let gap = px(6, scale);
    let tw = text.measure_width(label, 12.0, scale, FontRole::UiBold);
    let total_w = if icon.is_some() { ic_sz + gap + tw } else { tw };
    let inner_clip = UiRect::new(
        rect.x + px(8, scale),
        rect.y + border_w,
        (rect.w - px(16, scale)).max(0),
        (rect.h - 2 * border_w).max(0),
    )
    .intersect(clip);
    let mut cx = rect.x + ((rect.w - total_w) / 2).max(px(8, scale));
    if let Some(ic_name) = icon {
        let iy = rect.y + (rect.h - ic_sz) / 2;
        icons.blit_clipped(surf, cx, iy, inner_clip, ic_name, ic_sz as u32, pal);
        cx += ic_sz + gap;
    }
    draw_text_centered_y_clipped(
        surf, text, cx, rect.y, rect.h, inner_clip, label, 12.0, scale, FontRole::UiBold, fg,
    );
}

/// Draw a full-pill push button (with optional left icon like `shield_uac`, optional accent fill).
#[allow(clippy::too_many_arguments)]
pub fn draw_button<S: PixelTarget>(
    surf: &mut S,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    rect: UiRect,
    label: &str,
    icon: Option<&str>,
    enabled: bool,
    hovered: bool,
    is_default: bool,
    scale: f32,
    pal: &Palette,
) {
    let clip = surface_rect(surf);
    draw_button_clipped(
        surf, text, icons, rect, clip, label, icon, enabled, hovered, is_default, scale, pal,
    );
}

/// Compute ideal full-pill button width for `label` + optional icon.
pub fn button_width(text: &mut TextEngine, label: &str, has_icon: bool, scale: f32) -> i32 {
    let tw = text.measure_width(label, 12.0, scale, FontRole::UiBold);
    let pad = px(28, scale);
    let extra = if has_icon {
        px(15, scale) + px(6, scale)
    } else {
        0
    };
    (tw + pad + extra).max(px(82, scale))
}

/// Draw a subtle up/down chevron (`^` or `v`) centered inside `rect`, strictly clipped to `clip`.
pub fn draw_chevron_clipped<S: PixelTarget>(
    surf: &mut S,
    rect: UiRect,
    clip: UiRect,
    up: bool,
    scale: f32,
    col: Rgb,
) {
    let cx = rect.x + rect.w / 2;
    let cy = rect.y + rect.h / 2;
    let half = px(4, scale).max(3);
    let t = px(1, scale).max(1);
    for i in 0..=half {
        let dy = if up { i - half / 2 } else { half / 2 - i };
        fill_rect_clipped(surf, UiRect::new(cx - i, cy + dy, t, t), clip, col);
        fill_rect_clipped(surf, UiRect::new(cx + i, cy + dy, t, t), clip, col);
    }
}

/// Draw a small filled triangle (right `▸` or down `▾`) strictly clipped to `clip`.
pub fn draw_triangle_clipped<S: PixelTarget>(
    surf: &mut S,
    cx: i32,
    cy: i32,
    clip: UiRect,
    down: bool,
    size: i32,
    col: Rgb,
) {
    let r = (size / 2).max(2);
    if down {
        for row in 0..=r {
            let span = (r - row) * 2 + 1;
            fill_rect_clipped(
                surf,
                UiRect::new(cx - (r - row), cy - r / 2 + row, span, 1),
                clip,
                col,
            );
        }
    } else {
        for col_i in 0..=r {
            let span = (r - col_i) * 2 + 1;
            fill_rect_clipped(
                surf,
                UiRect::new(cx - r / 2 + col_i, cy - (r - col_i), 1, span),
                clip,
                col,
            );
        }
    }
}

/// Draw a small filled up (`▴`) or down (`▾`) triangle for table column sort indicators, clipped.
pub fn draw_sort_triangle_clipped<S: PixelTarget>(
    surf: &mut S,
    cx: i32,
    cy: i32,
    clip: UiRect,
    asc: bool,
    size: i32,
    col: Rgb,
) {
    let r = (size / 2).max(2);
    if asc {
        for row in 0..=r {
            let span = row * 2 + 1;
            fill_rect_clipped(
                surf,
                UiRect::new(cx - row, cy - r / 2 + row, span, 1),
                clip,
                col,
            );
        }
    } else {
        for row in 0..=r {
            let span = (r - row) * 2 + 1;
            fill_rect_clipped(
                surf,
                UiRect::new(cx - (r - row), cy - r / 2 + row, span, 1),
                clip,
                col,
            );
        }
    }
}

/// Draw a vertical scrollbar track + thumb when `content_h > view_h`, strictly clipped to `clip`.
/// Returns the visible thumb rect.
#[allow(clippy::too_many_arguments)]
pub fn draw_vscrollbar_clipped<S: PixelTarget>(
    surf: &mut S,
    track: UiRect,
    clip: UiRect,
    content_h: i32,
    view_h: i32,
    scroll_y: i32,
    hovered: bool,
    pal: &Palette,
) -> Option<UiRect> {
    if content_h <= view_h || track.h <= 8 || track.w <= 2 {
        return None;
    }
    let vis_track = track.intersect(clip);
    if vis_track.is_empty() {
        return None;
    }
    fill_rect_clipped(surf, track, clip, pal.scroll_track);
    let min_thumb = (track.w * 2).max(24).min(track.h);
    let thumb_h = ((track.h as f32 * view_h as f32 / content_h as f32).round() as i32)
        .max(min_thumb)
        .min(track.h);
    let max_scroll = (content_h - view_h).max(1);
    let frac = (scroll_y as f32 / max_scroll as f32).clamp(0.0, 1.0);
    let thumb_y = track.y + ((track.h - thumb_h) as f32 * frac).round() as i32;
    let margin = (track.w / 6).max(2);
    let thumb = UiRect::new(
        track.x + margin,
        thumb_y,
        (track.w - 2 * margin).max(4),
        thumb_h,
    );
    fill_rect_clipped(
        surf,
        thumb,
        vis_track,
        if hovered {
            pal.scroll_thumb_hover
        } else {
            pal.scroll_thumb
        },
    );
    Some(thumb.intersect(vis_track))
}

/// Compute new vertical `scroll_y` from a thumb drag delta `dy` along `track`.
#[allow(dead_code)]
pub fn vscroll_from_drag(
    track: UiRect,
    content_h: i32,
    view_h: i32,
    start_scroll: i32,
    dy: i32,
) -> i32 {
    let max_scroll = (content_h - view_h).max(0);
    if max_scroll == 0 || track.h <= 8 {
        return 0;
    }
    let min_thumb = (track.w * 2).max(24).min(track.h);
    let thumb_h = ((track.h as f32 * view_h as f32 / content_h as f32).round() as i32)
        .max(min_thumb)
        .min(track.h);
    let travel = (track.h - thumb_h).max(1);
    let delta = ((dy as f32) * (max_scroll as f32) / (travel as f32)).round() as i32;
    (start_scroll + delta).clamp(0, max_scroll)
}

/// Draw a horizontal scrollbar track + thumb when `content_w > view_w`.
pub fn draw_hscrollbar<S: PixelTarget>(
    surf: &mut S,
    track: UiRect,
    content_w: i32,
    view_w: i32,
    scroll_x: i32,
    hovered: bool,
    pal: &Palette,
) -> Option<UiRect> {
    if content_w <= view_w || track.w <= 8 || track.h <= 2 {
        return None;
    }
    let clip = surface_rect(surf);
    let vis_track = track.intersect(clip);
    if vis_track.is_empty() {
        return None;
    }
    fill_rect_clipped(surf, track, clip, pal.scroll_track);
    let min_thumb = (track.h * 2).max(24).min(track.w);
    let thumb_w = ((track.w as f32 * view_w as f32 / content_w as f32).round() as i32)
        .max(min_thumb)
        .min(track.w);
    let max_scroll = (content_w - view_w).max(1);
    let frac = (scroll_x as f32 / max_scroll as f32).clamp(0.0, 1.0);
    let thumb_x = track.x + ((track.w - thumb_w) as f32 * frac).round() as i32;
    let margin = (track.h / 6).max(2);
    let thumb = UiRect::new(
        thumb_x,
        track.y + margin,
        thumb_w,
        (track.h - 2 * margin).max(4),
    );
    fill_rect_clipped(
        surf,
        thumb,
        vis_track,
        if hovered {
            pal.scroll_thumb_hover
        } else {
            pal.scroll_thumb
        },
    );
    Some(thumb.intersect(vis_track))
}

/// Compute new horizontal `scroll_x` from a thumb drag delta `dx` along `track`.
#[allow(dead_code)]
pub fn hscroll_from_drag(
    track: UiRect,
    content_w: i32,
    view_w: i32,
    start_scroll: i32,
    dx: i32,
) -> i32 {
    let max_scroll = (content_w - view_w).max(0);
    if max_scroll == 0 || track.w <= 8 {
        return 0;
    }
    let min_thumb = (track.h * 2).max(24).min(track.w);
    let thumb_w = ((track.w as f32 * view_w as f32 / content_w as f32).round() as i32)
        .max(min_thumb)
        .min(track.w);
    let travel = (track.w - thumb_w).max(1);
    let delta = ((dx as f32) * (max_scroll as f32) / (travel as f32)).round() as i32;
    (start_scroll + delta).clamp(0, max_scroll)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::shm_surface::ShmSurface;

    #[test]
    fn test_stroke_rounded_rect_clipped_all_four_edges_card_and_pill() {
        let bg = (0x06, 0x07, 0x09);
        let border = (0x38, 0x98, 0xff);
        let px_rgb = |surf: &ShmSurface, x: usize, y: usize| -> (u8, u8, u8) {
            let idx = (y * surf.width() as usize + x) * 4;
            let buf = surf.pixels();
            (buf[idx + 2], buf[idx + 1], buf[idx])
        };

        for (label, radius) in [("card (r=12)", 12), ("full pill (r=30)", 30)] {
            // Test both unclipped fast path and clipped SDF path (via slightly smaller clip on one corner)
            let mut surf = ShmSurface::new_offscreen(200, 60);
            surf.clear(bg);
            let rect = UiRect::new(0, 0, 200, 60);
            let clip = UiRect::new(0, 0, 199, 60); // forces local SDF loop (vis != rect)
            stroke_rounded_rect_clipped(&mut surf, rect, radius, 2, clip, border);

            for (edge, x, y) in [
                ("top-center", 100usize, 0usize),
                ("bottom-center", 100, 59),
                ("left-center", 0, 30),
            ] {
                let got = px_rgb(&surf, x, y);
                assert!(
                    got.0.abs_diff(border.0) <= 2
                        && got.1.abs_diff(border.1) <= 2
                        && got.2.abs_diff(border.2) <= 2,
                    "{label} clipped {edge} ({x},{y}) expected {border:?}, got {got:?}"
                );
            }

            // Full unclipped check including right-center (199, 30)
            let mut surf2 = ShmSurface::new_offscreen(200, 60);
            surf2.clear(bg);
            stroke_rounded_rect_clipped(&mut surf2, rect, radius, 2, rect, border);
            let right_px = px_rgb(&surf2, 199, 30);
            assert!(
                right_px.0.abs_diff(border.0) <= 2
                    && right_px.1.abs_diff(border.1) <= 2
                    && right_px.2.abs_diff(border.2) <= 2,
                "{label} unclipped right-center (199,30) expected {border:?}, got {right_px:?}"
            );
        }
    }
}
