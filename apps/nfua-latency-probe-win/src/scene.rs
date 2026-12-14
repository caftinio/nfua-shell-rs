//! Camera-filmable fullscreen proof scene (rectangles only, physical pixels).
//!
//! Matches the Linux proof scene (`apps/nfua-latency-probe-rs/src/scene.rs`) in band layout and
//! visual structure, grouped directly by palette [`Color`] so Direct3D 11 can draw an entire frame
//! in one `ClearRenderTargetView` + up to 6 batched `ClearView` calls (or `CopySubresourceRegion`
//! tile blits on D3D11.0 drivers without `ClearView`).
//!
//! Bands, top to bottom (`y0 = round(H·a)`, `y1 = round(H·b)` so neighbours share edges):
//! 1. stats strip (10 %): `<elapsed>/10.0S`, `<Hz> HZ`, `MISS n  LATE n  DROP n`, `ESC TO STOP`;
//! 2. frame cells (14 %): 16 cells, active cell `tau mod 16` lit bright white + cyan accent;
//! 3. binary counter (10 %): 16 bits of `tau` (MSB first) + odd-parity accent block;
//! 4. sweep bar (36 %): crisp vertical bar `x = (tau · step) mod W`;
//! 5. tear strip (15 %): `round(16·s)` px columns inverting every frame;
//! 6. progress bar (15 %): `0% -> 100%` over the 10 s proof.

/// Physical-pixel rectangle in `D3D11_RECT` (`left, top, right, bottom`) order.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl PixelRect {
    pub const fn xywh(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { left: x, top: y, right: x + w, bottom: y + h }
    }

    pub const fn is_empty(&self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    #[cfg(test)]
    pub const fn width(&self) -> i32 {
        self.right - self.left
    }
}

/// Fixed palette for the proof scene; index 0 (`Black`) is cleared via `ClearRenderTargetView`.
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Black = 0,
    Dim = 1,
    White = 2,
    Accent = 3,
    Label = 4,
    Green = 5,
    Red = 6,
}

impl Color {
    pub const COUNT: usize = 7;

    pub const ALL: [Color; Self::COUNT] = [
        Color::Black,
        Color::Dim,
        Color::White,
        Color::Accent,
        Color::Label,
        Color::Green,
        Color::Red,
    ];

    pub const fn rgb(self) -> (u8, u8, u8) {
        match self {
            Color::Black => (0x00, 0x00, 0x00),
            Color::Dim => (0x28, 0x28, 0x28),
            Color::White => (0xff, 0xff, 0xff),
            Color::Accent => (0x38, 0xbd, 0xf8),
            Color::Label => (0xa0, 0xa6, 0xb0),
            Color::Green => (0x3d, 0xd6, 0x8c),
            Color::Red => (0xff, 0x30, 0x30),
        }
    }

    /// Float RGBA for `ClearRenderTargetView` / `ID3D11DeviceContext1::ClearView`.
    pub fn rgba_f32(self) -> [f32; 4] {
        let (r, g, b) = self.rgb();
        [f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0, 1.0]
    }

    /// Packed `DXGI_FORMAT_B8G8R8A8_UNORM` little-endian pixel (`0xAARRGGBB`).
    pub const fn bgra_u32(self) -> u32 {
        let (r, g, b) = self.rgb();
        0xff00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
    }
}

/// Band boundaries as fractions of screen height (identical to the Linux proof scene).
pub const BANDS: [f64; 7] = [0.0, 0.10, 0.24, 0.34, 0.70, 0.85, 1.0];

/// Reusable per-color rectangle batches (zero per-frame heap growth after warmup).
pub struct SceneBatch {
    pub buckets: [Vec<PixelRect>; Color::COUNT],
    w: i32,
    h: i32,
}

impl Default for SceneBatch {
    fn default() -> Self {
        Self::new()
    }
}

impl SceneBatch {
    pub fn new() -> Self {
        Self {
            buckets: std::array::from_fn(|_| Vec::with_capacity(128)),
            w: 1,
            h: 1,
        }
    }

    pub fn reset(&mut self, w: i32, h: i32) {
        for b in &mut self.buckets {
            b.clear();
        }
        self.w = w.max(1);
        self.h = h.max(1);
    }

    #[inline]
    pub fn push(&mut self, color: Color, r: PixelRect) {
        let clamped = PixelRect {
            left: r.left.max(0),
            top: r.top.max(0),
            right: r.right.min(self.w),
            bottom: r.bottom.min(self.h),
        };
        if !clamped.is_empty() {
            self.buckets[color as usize].push(clamped);
        }
    }

    #[cfg(test)]
    pub fn total_rects(&self) -> usize {
        self.buckets.iter().map(Vec::len).sum()
    }
}

/// Live numbers rendered in the proof scene for one VBlank.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ProofHud {
    /// Elapsed covered proof time in milliseconds (`0..=10_000`).
    pub elapsed_ms: u64,
    /// Target proof duration in milliseconds (`10_000`).
    pub target_ms: u64,
    /// Live or nominal refresh rate in tenths of a Hz (e.g. `1440` -> `144.0`).
    pub hz_tenths: u64,
    pub missed: u64,
    pub late: u64,
    pub dropped: u64,
}

impl ProofHud {
    pub fn progress(&self) -> f64 {
        if self.target_ms == 0 {
            return 0.0;
        }
        (self.elapsed_ms as f64 / self.target_ms as f64).clamp(0.0, 1.0)
    }

    pub fn elapsed_text(&self) -> String {
        let tenths = (self.elapsed_ms / 100).min(999);
        format!("{}.{}", tenths / 10, tenths % 10)
    }

    pub fn target_text(&self) -> String {
        let tenths = (self.target_ms / 100).min(999);
        format!("{}.{}", tenths / 10, tenths % 10)
    }

    pub fn hz_text(&self) -> String {
        let t = self.hz_tenths.min(99999);
        format!("{}.{}", t / 10, t % 10)
    }
}

/// Default horizontal sweep step in physical pixels per VBlank (`round(8·s)`).
pub fn default_step(scale: f64) -> i32 {
    ((8.0 * scale.max(0.5)).round() as i32).max(1)
}

/// Snapped `[y0, y1)` of band `i` (`0..6`).
pub fn band(height: i32, i: usize) -> (i32, i32) {
    let e = |f: f64| (f64::from(height) * f).round() as i32;
    (e(BANDS[i]), e(BANDS[i + 1]))
}

/// Snapped `[x0, x1)` of column `i` of `n` across `width`.
pub fn column(width: i32, i: i32, n: i32) -> (i32, i32) {
    let e = |k: i32| (f64::from(width) * f64::from(k) / f64::from(n)).round() as i32;
    (e(i), e(i + 1))
}

/// Wrapped `[x0, x1)` pieces of `[x, x + bar_w)` inside `[0, width)`.
pub fn sweep_spans(tau: u64, step: i32, width: i32) -> Vec<(i32, i32)> {
    let w = i64::from(width);
    let step = i64::from(step.max(1));
    if w <= 0 {
        return Vec::new();
    }
    let bar_w = step.min(w);
    let x = (i128::from(tau) * i128::from(step)).rem_euclid(i128::from(w)) as i64;
    if x + bar_w <= w {
        vec![(x as i32, (x + bar_w) as i32)]
    } else {
        vec![(x as i32, w as i32), (0, (x + bar_w - w) as i32)]
    }
}

/// 7-segment masks: bit 0=a, 1=b, 2=c, 3=d, 4=e, 5=f, 6=g.
pub fn seg_mask(ch: u8) -> u8 {
    match ch {
        b'0' => 0x3f,
        b'1' => 0x06,
        b'2' => 0x5b,
        b'3' => 0x4f,
        b'4' => 0x66,
        b'5' => 0x6d,
        b'6' => 0x7d,
        b'7' => 0x07,
        b'8' => 0x7f,
        b'9' => 0x6f,
        b'-' => 0x40,
        _ => 0,
    }
}

fn push_7seg(batch: &mut SceneBatch, ch: u8, x: i32, y: i32, gw: i32, gh: i32, color: Color) {
    let m = seg_mask(ch);
    let t = (gh / 8).max(1);
    let mid = y + (gh - t) / 2;
    let segs = [
        PixelRect::xywh(x, y, gw, t),
        PixelRect::xywh(x + gw - t, y, t, mid - y + t),
        PixelRect::xywh(x + gw - t, mid, t, y + gh - mid),
        PixelRect::xywh(x, y + gh - t, gw, t),
        PixelRect::xywh(x, mid, t, y + gh - mid),
        PixelRect::xywh(x, y, t, mid - y + t),
        PixelRect::xywh(x, mid, gw, t),
    ];
    for (i, r) in segs.iter().enumerate() {
        if m & (1 << i) != 0 {
            batch.push(color, *r);
        }
    }
}

/// 5×7 bitmap glyphs for crisp uppercase labels (bit 4 = leftmost column).
pub fn label_glyph(ch: u8) -> [u8; 7] {
    match ch {
        b'A' => [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        b'C' => [0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e],
        b'D' => [0x1e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1e],
        b'E' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f],
        b'H' => [0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        b'I' => [0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f],
        b'M' => [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'O' => [0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        b'P' => [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10],
        b'R' => [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11],
        b'S' => [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e],
        b'T' => [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'Z' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1f],
        b'/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        _ => [0; 7],
    }
}

fn push_label(batch: &mut SceneBatch, text: &str, x: i32, y: i32, u: i32, color: Color) {
    for (i, ch) in text.bytes().enumerate() {
        if ch == b' ' {
            continue;
        }
        let gx = x + i as i32 * 6 * u;
        for (row, bits) in label_glyph(ch).iter().enumerate() {
            let mut col = 0;
            while col < 5 {
                if bits & (0x10 >> col) == 0 {
                    col += 1;
                    continue;
                }
                let start = col;
                while col < 5 && bits & (0x10 >> col) != 0 {
                    col += 1;
                }
                batch.push(color, PixelRect::xywh(gx + start * u, y + row as i32 * u, (col - start) * u, u));
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct StripMetrics {
    gh: i32,
    gw: i32,
    gap: i32,
    u: i32,
}

impl StripMetrics {
    fn new(gh: i32) -> Self {
        let gw = ((f64::from(gh) * 0.5).round() as i32).max(1);
        let gap = ((f64::from(gw) * 0.35).round() as i32).max(1);
        let u = ((f64::from(gh) * 0.52 / 7.0).round() as i32).max(1);
        Self { gh, gw, gap, u }
    }

    fn dot(&self) -> i32 {
        (self.gh / 8).max(1)
    }

    fn num_w(&self, s: &str) -> i32 {
        if s.is_empty() {
            return 0;
        }
        s.bytes().map(|c| if c == b'.' { self.dot() + self.gap } else { self.gw + self.gap }).sum::<i32>() - self.gap
    }

    fn label_w(&self, s: &str) -> i32 {
        if s.is_empty() {
            return 0;
        }
        s.len() as i32 * 6 * self.u - self.u
    }

    fn left_w(&self, elapsed: &str, target: &str, hz: &str) -> i32 {
        // `<elapsed> / <target>S   <hz> HZ`
        self.num_w(elapsed)
            + self.gap * 2
            + self.label_w("/")
            + self.gap * 2
            + self.num_w(target)
            + self.gap
            + self.label_w("S")
            + self.gw * 2
            + self.num_w(hz)
            + self.gap
            + self.label_w("HZ")
    }

    fn counters_w(&self, miss: &str, late: &str, drop: &str) -> i32 {
        let item = |lbl: &str, val: &str| self.label_w(lbl) + self.gw * 3 / 4 + self.num_w(val);
        item("MISS", miss) + self.gw * 3 / 2 + item("LATE", late) + self.gw * 3 / 2 + item("DROP", drop)
    }

    fn esc_w(&self) -> i32 {
        self.label_w("ESC TO STOP")
    }

    fn total_w(&self, elapsed: &str, target: &str, hz: &str, miss: &str, late: &str, drop: &str) -> i32 {
        self.left_w(elapsed, target, hz) + self.gw * 2 + self.counters_w(miss, late, drop) + self.gw * 2 + self.esc_w()
    }
}

fn counter_color(n: u64) -> Color {
    if n == 0 {
        Color::Green
    } else {
        Color::Red
    }
}

fn draw_num(batch: &mut SceneBatch, m: &StripMetrics, x: &mut i32, gy: i32, text: &str, color: Color) {
    for ch in text.bytes() {
        if ch == b'.' {
            let t = m.dot();
            batch.push(color, PixelRect::xywh(*x, gy + m.gh - t, t, t));
            *x += t + m.gap;
        } else {
            push_7seg(batch, ch, *x, gy, m.gw, m.gh, color);
            *x += m.gw + m.gap;
        }
    }
    if !text.is_empty() {
        *x -= m.gap;
    }
}

fn draw_stats_strip(batch: &mut SceneBatch, w: i32, y0: i32, y1: i32, s: f64, hud: &ProofHud) {
    let margin = (12.0 * s).round().max(4.0) as i32;
    let elapsed = hud.elapsed_text();
    let target = hud.target_text();
    let hz = hud.hz_text();
    let miss = hud.missed.min(9999).to_string();
    let late = hud.late.min(9999).to_string();
    let drop = hud.dropped.min(9999).to_string();

    let mut m = StripMetrics::new(((f64::from(y1 - y0)) * 0.58).round().max(8.0) as i32);
    while m.gh > 8 && margin * 2 + m.total_w(&elapsed, &target, &hz, &miss, &late, &drop) > w {
        m = StripMetrics::new(m.gh - 1);
    }

    let gy = y0 + (y1 - y0 - m.gh) / 2;
    let ly = gy + (m.gh - 7 * m.u) / 2;

    // Left group: `<elapsed> / <target>S   <hz> HZ`
    let mut x = margin;
    draw_num(batch, &m, &mut x, gy, &elapsed, Color::White);
    x += m.gap * 2;
    push_label(batch, "/", x, ly, m.u, Color::Label);
    x += m.label_w("/") + m.gap * 2;
    draw_num(batch, &m, &mut x, gy, &target, Color::Label);
    x += m.gap;
    push_label(batch, "S", x, ly, m.u, Color::Label);
    x += m.label_w("S") + m.gw * 2;
    draw_num(batch, &m, &mut x, gy, &hz, Color::Accent);
    x += m.gap;
    push_label(batch, "HZ", x, ly, m.u, Color::Label);
    let left_end = x + m.label_w("HZ");

    // Rightmost: `ESC TO STOP`
    let esc_w = m.esc_w();
    let esc_x = (w - margin - esc_w).max(left_end + m.gw);
    push_label(batch, "ESC TO STOP", esc_x, ly, m.u, Color::Label);

    // Center-right: `MISS <n>  LATE <n>  DROP <n>`
    let cw = m.counters_w(&miss, &late, &drop);
    let mut cx = (esc_x - m.gw * 2 - cw).max(left_end + m.gw);
    for (i, (label, val, n)) in [("MISS", &miss, hud.missed), ("LATE", &late, hud.late), ("DROP", &drop, hud.dropped)].into_iter().enumerate() {
        if i > 0 {
            cx += m.gw * 3 / 2;
        }
        push_label(batch, label, cx, ly, m.u, Color::Label);
        cx += m.label_w(label) + m.gw * 3 / 4;
        draw_num(batch, &m, &mut cx, gy, val, counter_color(n));
    }
}

/// Populate `batch` with the complete proof scene for VBlank index `tau`.
///
/// The background (`Color::Black`) is omitted from `batch`; the caller clears the render target to
/// black before drawing the non-black color buckets.
pub fn build(tau: u64, width: i32, height: i32, scale: f64, hud: &ProofHud, batch: &mut SceneBatch) {
    let (w, h, s) = (width.max(1), height.max(1), scale.max(0.5));
    batch.reset(w, h);
    let gut = (2.0 * s).round().max(1.0) as i32;

    // 1. Top stats strip (10 %).
    let (y0, y1) = band(h, 0);
    draw_stats_strip(batch, w, y0, y1, s, hud);

    // 2. Frame cells (14 %): 16 cells, active cell `tau % 16` lit bright white + cyan accent bar.
    let (y0, y1) = band(h, 1);
    let cell_h = (y1 - y0 - gut).max(1);
    let accent_h = (cell_h / 4).max(2).min(cell_h);
    for i in 0..16 {
        let (x0, x1) = column(w, i, 16);
        let cw = (x1 - x0 - gut).max(1);
        if tau % 16 == i as u64 {
            batch.push(Color::White, PixelRect::xywh(x0, y0, cw, cell_h - accent_h));
            batch.push(Color::Accent, PixelRect::xywh(x0, y0 + cell_h - accent_h, cw, accent_h));
        } else {
            batch.push(Color::Dim, PixelRect::xywh(x0, y0, cw, cell_h));
        }
    }

    // 3. Binary counter (10 %): 16 bits of `tau` (MSB first) + odd-parity accent block.
    let (y0, y1) = band(h, 2);
    let bits = (tau & 0xffff) as u16;
    for i in 0..17 {
        let (x0, x1) = column(w, i, 17);
        let color = if i == 16 {
            if bits.count_ones() % 2 == 1 {
                Color::Accent
            } else {
                Color::Dim
            }
        } else if bits & (1 << (15 - i)) != 0 {
            Color::White
        } else {
            Color::Dim
        };
        batch.push(color, PixelRect::xywh(x0, y0, x1 - x0 - gut, y1 - y0 - gut));
    }

    // 4. Sweep bar (36 %): crisp moving vertical bar.
    let (y0, y1) = band(h, 3);
    let step = default_step(s);
    for (a, b) in sweep_spans(tau, step, w) {
        batch.push(Color::White, PixelRect::xywh(a, y0, b - a, y1 - y0));
    }

    // 5. Tear strip (15 %): alternating 16·s px columns every frame.
    let (y0, y1) = band(h, 4);
    let cw = (16.0 * s).round().max(1.0) as i32;
    let mut j = 0i64;
    let mut x = 0;
    while x < w {
        let x1 = (x + cw).min(w);
        if (j + tau as i64) % 2 == 0 {
            batch.push(Color::White, PixelRect::xywh(x, y0, x1 - x, y1 - y0));
        }
        x = x1;
        j += 1;
    }

    // 6. Progress bar (15 %): 0% -> 100% over the 10 s proof.
    let (y0, y1) = band(h, 5);
    let margin = (24.0 * s).round().max(8.0) as i32;
    let b = s.round().max(1.0) as i32;
    let bar_w = (w - margin * 2).max(4);
    let bar_h = ((f64::from(y1 - y0) * 0.28).round() as i32).max(8).min((y1 - y0 - 4).max(4));
    let bx = (w - bar_w) / 2;
    let by = y0 + (y1 - y0 - bar_h) / 2;
    // Frame border.
    batch.push(Color::Label, PixelRect::xywh(bx, by, bar_w, b));
    batch.push(Color::Label, PixelRect::xywh(bx, by + bar_h - b, bar_w, b));
    batch.push(Color::Label, PixelRect::xywh(bx, by, b, bar_h));
    batch.push(Color::Label, PixelRect::xywh(bx + bar_w - b, by, b, bar_h));
    // Track + fill.
    let ix = bx + b;
    let iy = by + b;
    let iw = (bar_w - 2 * b).max(0);
    let ih = (bar_h - 2 * b).max(0);
    let fill_w = ((f64::from(iw) * hud.progress()).round() as i32).clamp(0, iw);
    if fill_w > 0 && ih > 0 {
        let fill_color = if hud.progress() >= 1.0 { Color::Green } else { Color::Accent };
        batch.push(fill_color, PixelRect::xywh(ix, iy, fill_w, ih));
    }
    if fill_w < iw && ih > 0 {
        batch.push(Color::Dim, PixelRect::xywh(ix + fill_w, iy, iw - fill_w, ih));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bands_cover_full_height_without_seams() {
        for h in [720, 768, 1080, 1440, 2160, 777] {
            let mut prev = 0;
            for i in 0..6 {
                let (a, b) = band(h, i);
                assert_eq!(a, prev, "h={h} band={i}");
                assert!(b > a);
                prev = b;
            }
            assert_eq!(prev, h);
        }
    }

    #[test]
    fn scene_rects_are_valid_in_bounds_and_non_empty_at_every_scale() {
        let mut batch = SceneBatch::new();
        let hud = ProofHud {
            elapsed_ms: 4_300,
            target_ms: 10_000,
            hz_tenths: 1440,
            missed: 0,
            late: 2,
            dropped: 0,
        };
        for &(w, h, s) in &[
            (1280, 720, 1.0),
            (1366, 768, 1.0),
            (1920, 1080, 1.0),
            (2560, 1440, 1.25),
            (2880, 1620, 1.5),
            (3840, 2160, 1.75),
            (3840, 2160, 2.0),
        ] {
            for tau in [0u64, 1, 15, 16, 255, 65_535, 100_000] {
                build(tau, w, h, s, &hud, &mut batch);
                assert!(batch.buckets[Color::Black as usize].is_empty(), "black cleared by ClearRenderTargetView");
                assert!(batch.total_rects() > 40, "scene must not be blank");
                for b in &batch.buckets {
                    for r in b {
                        assert!(!r.is_empty(), "{r:?}");
                        assert!(r.left >= 0 && r.top >= 0 && r.right <= w && r.bottom <= h, "{r:?} out of {w}x{h}");
                    }
                }
                // Green for MISS=0 and DROP=0 (two '0' glyphs -> 12 segs), Red for LATE=2 (5 segs).
                assert_eq!(batch.buckets[Color::Green as usize].len(), 12, "{w}x{h} s={s}");
                assert_eq!(batch.buckets[Color::Red as usize].len(), 5, "{w}x{h} s={s}");
            }
        }
    }

    #[test]
    fn sweep_bar_advances_every_frame_and_wraps_cleanly() {
        let step = default_step(1.0);
        let w = 1000;
        let n = (w / step) as u64;
        let mut covered = vec![0u32; w as usize];
        for tau in 0..n {
            for (a, b) in sweep_spans(tau, step, w) {
                for slot in &mut covered[a as usize..b as usize] {
                    *slot += 1;
                }
            }
        }
        assert_eq!(covered.iter().filter(|&&c| c == 1).count(), (n as usize) * (step as usize));
        assert!(covered.iter().all(|&c| c <= 1));
    }

    #[test]
    fn progress_bar_fills_from_zero_to_hundred_percent() {
        let mut batch = SceneBatch::new();
        let (y0, y1) = band(1080, 5);
        let count_in_band = |b: &SceneBatch, c: Color| {
            b.buckets[c as usize].iter().filter(|r| r.top >= y0 && r.bottom <= y1).map(PixelRect::width).sum::<i32>()
        };
        let mut hud = ProofHud { elapsed_ms: 0, target_ms: 10_000, hz_tenths: 600, missed: 0, late: 0, dropped: 0 };
        build(0, 1920, 1080, 1.0, &hud, &mut batch);
        assert_eq!(count_in_band(&batch, Color::Accent), 0);
        assert!(count_in_band(&batch, Color::Dim) > 1000);

        hud.elapsed_ms = 5_000;
        build(300, 1920, 1080, 1.0, &hud, &mut batch);
        let half = count_in_band(&batch, Color::Accent);
        let rest = count_in_band(&batch, Color::Dim);
        assert!((half - rest).abs() <= 2, "half={half} rest={rest}");

        hud.elapsed_ms = 10_000;
        build(600, 1920, 1080, 1.0, &hud, &mut batch);
        assert_eq!(count_in_band(&batch, Color::Dim), 0);
        assert!(count_in_band(&batch, Color::Green) > 1000);
    }

    #[test]
    fn every_strip_label_glyph_is_defined() {
        for ch in b"MISSLATEDROPESCTOPHZ/".iter() {
            assert_ne!(label_glyph(*ch), [0; 7], "missing 5x7 glyph for {}", *ch as char);
        }
        for ch in b"0123456789-".iter() {
            assert_ne!(seg_mask(*ch), 0, "missing 7-seg mask for {}", *ch as char);
        }
    }

    #[test]
    fn bgra_packing_matches_d3d_format() {
        assert_eq!(Color::White.bgra_u32(), 0xffff_ffff);
        assert_eq!(Color::Black.bgra_u32(), 0xff00_0000);
        assert_eq!(Color::Accent.bgra_u32(), 0xff38_bdf8);
        assert_eq!(Color::Red.bgra_u32(), 0xffff_3030);
    }
}
