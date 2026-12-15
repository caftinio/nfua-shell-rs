//! Server-side decorations: metrics, hit testing, palette and the title bar renderer.
//!
//! A frame is a plain window whose background pixel is the border colour, plus one title strip child
//! whose background is a pixmap rendered here. The X server repaints both by itself on exposure, so
//! moving windows over each other costs the WM no work and cannot flicker without a compositor.

use crate::config::FrameLook;
use crate::geom::{Extents, Rect, ResizeEdges};
use crate::icon::Icon;
use nfua_common_rs::glass::{self, GlassStrength, WallpaperBlurReader};
use nfua_common_rs::modern_ui::{current_palette_id, mix_rgb, ModernPaletteId, ModernTokens};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget, UiStyle};
use nfua_common_rs::xcursor::CursorKind;
use std::sync::Arc;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt as _, CreateGCAux, Window};
use x11rb::rust_connection::RustConnection;

pub type Rgb = (u8, u8, u8);

const BUTTON_W_LPX: f32 = 46.0;
const GLYPH_LPX: f32 = 10.0;
const TITLE_PAD_LPX: f32 = 8.0;
const TITLE_FONT_LPX: f32 = 12.0;
/// Corner reach along an edge and resize strip at the top of the title bar.
const CORNER_LPX: f32 = 8.0;
const TOP_GRIP_LPX: f32 = 4.0;
/// Invisible resize ring around the frame.
const RING_LPX: f32 = 6.0;
const ICON_LPX: f32 = 16.0;
/// Modern pills: cell width, inset from the bar end, gap between pills, pill height and radius.
const PILL_CELL_LPX: f32 = 42.0;
const PILL_LEAD_LPX: f32 = 4.0;
const PILL_GAP_LPX: f32 = 2.0;
const PILL_H_LPX: f32 = 22.0;
const PILL_RADIUS_LPX: f32 = 6.0;
/// Colour dots: dot diameter, cell width (the click target around each dot) and inset from the end.
const DOT_LPX: f32 = 13.0;
const DOT_CELL_LPX: f32 = 22.0;
const DOT_LEAD_LPX: f32 = 8.0;

/// Largest corner radius in logical px (`corner_radius` in the frames settings).
pub const MAX_CORNER_LPX: i32 = 24;
/// Superellipse exponent of Classic explicit rounded frame corners and Modern pills (`n = 4`).
pub const CORNER_EXPONENT: f32 = 4.0;
/// Default logical corner radius in Modern (Soft) mode (`8–10 lpx` matching Modern Soft frame
/// proportions cleanly against the 31 lpx titlebar and 12 lpx glass popups).
pub const MODERN_CORNER_RADIUS_LPX: i32 = 10;
/// Coverage threshold below which a pixel contributes 0/255 in 8-bit RGB and is cut out of XShape.
const AA_OUTER_CUT_EPS: f32 = 0.5 / 255.0;
/// Coverage threshold above which a pixel is 255/255 interior and cut out of corner pieces so live
/// titlebar/client pixels show straight through.
const AA_INNER_SOLID_EPS: f32 = 254.5 / 255.0;

/// Which end of the title bar holds the window buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ButtonSide {
    /// Minimize, maximize, close at the right end (the classic layout).
    #[default]
    Right,
    /// Close, minimize, maximize from the left end; the title follows them.
    Left,
}

impl ButtonSide {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "right" => Some(Self::Right),
            "left" => Some(Self::Left),
            _ => None,
        }
    }
}

/// How the window buttons look (`button_style` in the frames settings).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ButtonStyle {
    /// Full-height square cells, sharp glyphs (the look the frames always had).
    #[default]
    Classic,
    /// Rounded pills inset from the bar edges, smooth glyphs, a crimson close pill.
    Modern,
    /// Small colour dots: close, minimize, maximize; glyphs show while the pointer is on them.
    Dots,
}

impl ButtonStyle {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "classic" => Some(Self::Classic),
            "modern" => Some(Self::Modern),
            "dots" => Some(Self::Dots),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Modern => "modern",
            Self::Dots => "dots",
        }
    }
}

/// Where the title text sits in the room the buttons and the icon leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TitleAlign {
    #[default]
    Left,
    Center,
    Right,
}

impl TitleAlign {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "center" | "centre" => Some(Self::Center),
            "right" => Some(Self::Right),
            _ => None,
        }
    }
}

/// Title bar buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Button {
    Minimize,
    Maximize,
    Close,
}

/// What lies under the pointer on a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// Client area or nothing of ours.
    None,
    Title,
    Button(Button),
    Edge(ResizeEdges),
}

impl Hit {
    pub fn cursor(self) -> CursorKind {
        match self {
            Hit::Edge(e) => edge_cursor(e),
            _ => CursorKind::Arrow,
        }
    }
}

pub fn edge_cursor(e: ResizeEdges) -> CursorKind {
    match (e.left || e.right, e.top || e.bottom) {
        (true, true) if e.left == e.top => CursorKind::ResizeNWSE,
        (true, true) => CursorKind::ResizeNESW,
        (true, false) => CursorKind::ResizeEW,
        _ => CursorKind::ResizeNS,
    }
}

/// Decoration sizes in physical pixels for one scale factor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    pub scale: f32,
    /// Crisp one-logical-pixel border.
    pub border: i32,
    /// Title bar height, top border included.
    pub title: i32,
    pub button_w: i32,
    /// Width of the invisible resize ring around the frame.
    pub ring: i32,
    /// Title bar icon side.
    pub icon: i32,
    corner: i32,
    top_grip: i32,
    /// End of the title bar that holds the buttons.
    pub side: ButtonSide,
    /// Outer corner radius of floating frames in physical px, 0 = square.
    pub radius: i32,
    /// Exact continuous outer corner radius in physical px (`0.0..=24.0 * scale`).
    pub radius_f: f32,
    /// How the buttons look.
    pub style: ButtonStyle,
    /// Width of one button cell of that style (`button_w` for classic).
    pub cell: i32,
    /// Room between the bar end and the first cell; it belongs to the outermost button's target.
    pub lead: i32,
}

impl Metrics {
    pub fn new(scale: f32, titlebar_height: i32) -> Self {
        let px = |l: f32| (l * scale).round().max(1.0) as i32;
        Self {
            scale,
            border: px(1.0),
            title: px(titlebar_height as f32),
            button_w: px(BUTTON_W_LPX),
            ring: px(RING_LPX),
            icon: px(ICON_LPX),
            corner: px(CORNER_LPX),
            top_grip: px(TOP_GRIP_LPX),
            side: ButtonSide::Right,
            radius: 0,
            radius_f: 0.0,
            style: ButtonStyle::Classic,
            cell: px(BUTTON_W_LPX),
            lead: 0,
        }
    }

    /// The same sizes with the button style of the settings (cell width and inset follow it).
    pub fn with_style(mut self, style: ButtonStyle) -> Self {
        let px = |l: f32| (l * self.scale).round().max(1.0) as i32;
        self.style = style;
        (self.cell, self.lead) = match style {
            ButtonStyle::Classic => (self.button_w, 0),
            ButtonStyle::Modern => (px(PILL_CELL_LPX), px(PILL_LEAD_LPX)),
            ButtonStyle::Dots => (px(DOT_CELL_LPX), px(DOT_LEAD_LPX)),
        };
        self
    }

    /// Room the shown buttons take at their end of the title strip.
    pub fn buttons_span(&self, buttons: Buttons) -> i32 {
        self.lead + self.cell * buttons.count()
    }

    /// Start of cell `index` (0 = outermost) in a `strip_w` wide title strip.
    pub fn cell_x(&self, index: i32, strip_w: i32) -> i32 {
        match self.side {
            ButtonSide::Right => strip_w - self.lead - (index + 1) * self.cell,
            ButtonSide::Left => self.lead + index * self.cell,
        }
    }

    /// Index of the cell `from_end` px in from the button end (1-based distance). The inset before
    /// the first cell counts to the outermost button, so the very corner still closes.
    fn cell_index(&self, from_end: i32) -> Option<usize> {
        if from_end <= 0 {
            return None;
        }
        let first = self.lead + self.cell;
        Some(if from_end <= first { 0 } else { (1 + (from_end - first - 1) / self.cell) as usize })
    }

    /// The same sizes with the button side and corner radius (logical px, `0..=24`) of the settings.
    pub fn with_look(self, side: ButtonSide, corner_radius_lpx: i32) -> Self {
        self.with_look_f(side, corner_radius_lpx as f32)
    }

    /// The same sizes with the button side and continuous corner radius (`0.0..=24.0` lpx).
    pub fn with_look_f(mut self, side: ButtonSide, corner_radius_lpx: f32) -> Self {
        self.side = side;
        let r = if corner_radius_lpx.is_finite() {
            corner_radius_lpx.clamp(0.0, MAX_CORNER_LPX as f32)
        } else {
            0.0
        };
        self.radius_f = r * self.scale;
        self.radius = self.radius_f.round() as i32;
        self
    }

    /// Floating CSD frames have no titlebar. Only decorated frames cap against `e.top` (never `e.top/2`
    /// so full `0.0..=23.6 lpx` corners work identically on SSD and CSD).
    pub fn corner_radius_for(&self, outer: (i32, i32), e: Extents, floating: bool) -> i32 {
        self.corner_radius_for_f(outer, e, floating).round() as i32
    }

    /// Continuous-radius variant of [`Self::corner_radius_for`].
    pub fn corner_radius_for_f(&self, outer: (i32, i32), e: Extents, floating: bool) -> f32 {
        if !floating || (e != Extents::NONE && (e.left == 0 || e.bottom == 0)) {
            return 0.0;
        }
        let max_half = (outer.0.min(outer.1) / 2).max(0) as f32;
        let radius = self.radius_f.min(max_half).max(0.0);
        if e == Extents::NONE { radius } else { radius.min(e.top as f32) }
    }

    /// `logical` px in physical ones; 0 stays 0.
    pub fn px(&self, logical: i32) -> i32 {
        (logical as f32 * self.scale).round() as i32
    }

    /// Decoration widths. A fully maximized window has no border, only the title bar.
    pub fn extents(&self, decorated: bool, maximized: bool) -> Extents {
        match (decorated, maximized) {
            (false, _) => Extents::NONE,
            (true, true) => Extents { top: self.title, ..Extents::NONE },
            (true, false) => Extents { left: self.border, right: self.border, top: self.title, bottom: self.border },
        }
    }

    /// Title strip inside the frame: below the top border, between the side borders.
    pub fn title_rect(&self, outer_w: i32, e: Extents) -> (i32, i32, i32, i32) {
        let top = e.left.min(self.border);
        (e.left, top, (outer_w - e.left - e.right).max(1), (self.title - top).max(1))
    }

    /// Smallest client size: all three buttons and a bit of title stay reachable.
    pub fn min_client(&self, decorated: bool) -> (i32, i32) {
        if decorated { (self.button_w * 3 + self.title, 1) } else { (1, 1) }
    }

    /// Geometry of the resize ring window for a frame at `outer`.
    pub fn ring_rect(&self, outer: Rect) -> Rect {
        let r = self.ring;
        Rect::new(outer.x - r, outer.y - r, outer.w + 2 * r, outer.h + 2 * r)
    }

    /// Edges dragged from `(x, y)` in ring window coordinates; `outer` is the frame size.
    pub fn ring_hit(&self, x: i32, y: i32, outer: (i32, i32)) -> ResizeEdges {
        // Generous corners: the ring is thin, so its ends reach further along the edge.
        let reach = self.ring + self.corner * 2;
        let (w, h) = (outer.0 + 2 * self.ring, outer.1 + 2 * self.ring);
        let mut e = ResizeEdges::new(x < self.ring, x >= w - self.ring, y < self.ring, y >= h - self.ring);
        if e.left || e.right {
            e.top |= !e.bottom && y < reach;
            e.bottom |= !e.top && y >= h - reach;
        }
        if e.top || e.bottom {
            e.left |= !e.right && x < reach;
            e.right |= !e.left && x >= w - reach;
        }
        e
    }

    /// Hit test in frame coordinates.
    pub fn hit(&self, x: i32, y: i32, outer: (i32, i32), e: Extents, buttons: Buttons, resizable: bool) -> Hit {
        let (w, h) = outer;
        if e == Extents::NONE || x < 0 || y < 0 || x >= w || y >= h {
            return Hit::None;
        }
        let in_client = x >= e.left && x < w - e.right && y >= e.top && y < h - e.bottom;
        if in_client {
            return Hit::None;
        }
        let (tx, ty, tw, _) = self.title_rect(w, e);
        // Buttons keep their full height except for the border itself, also in the grip strip.
        let from_end = match self.side {
            ButtonSide::Right => tx + tw - x,
            ButtonSide::Left => x - tx + 1,
        };
        let inside = x >= tx && x < tx + tw && y >= ty && y < e.top;
        let button = inside.then(|| buttons.at(self.cell_index(from_end), self.side)).flatten();
        if resizable && e.left > 0 {
            let grip = if button.is_some() { e.left } else { self.top_grip };
            let mut edges = ResizeEdges::new(x < e.left, x >= w - e.right, y < grip, y >= h - e.bottom);
            if edges.left || edges.right {
                edges.top |= y < self.corner;
                edges.bottom |= y >= h - self.corner;
            }
            if edges.top || edges.bottom {
                edges.left |= x < self.corner;
                edges.right |= x >= w - self.corner;
            }
            if edges.left || edges.right || edges.top || edges.bottom {
                return Hit::Edge(edges);
            }
        }
        match button {
            Some(b) => Hit::Button(b),
            None if y < e.top => Hit::Title,
            None => Hit::None,
        }
    }
}

/// Which buttons a title bar shows; close is always there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buttons {
    pub minimize: bool,
    pub maximize: bool,
}

impl Buttons {
    /// From the end of the title bar inwards: close outermost on both sides, then maximize and
    /// minimize on the right (reads minimize, maximize, close), minimize and maximize on the left
    /// (reads close, minimize, maximize).
    pub fn list(self, side: ButtonSide) -> impl Iterator<Item = Button> {
        let inner = match side {
            ButtonSide::Right => [self.maximize.then_some(Button::Maximize), self.minimize.then_some(Button::Minimize)],
            ButtonSide::Left => [self.minimize.then_some(Button::Minimize), self.maximize.then_some(Button::Maximize)],
        };
        std::iter::once(Some(Button::Close)).chain(inner).flatten()
    }

    /// How many buttons are shown.
    pub fn count(self) -> i32 {
        1 + i32::from(self.minimize) + i32::from(self.maximize)
    }

    /// The button in cell `index` (0 = outermost), if that many are shown.
    fn at(self, index: Option<usize>, side: ButtonSide) -> Option<Button> {
        self.list(side).nth(index?)
    }
}

// -------------------------------------------------------------------------------------------------
// Rounded corners
// -------------------------------------------------------------------------------------------------

/// Horizontal half-width at height `dy` of the superellipse `|x|^n + |y|^n = rad^n`.
fn superellipse_dx(rad: f32, dy: f32, n: f32) -> f32 {
    nfua_ui::math_ui::superellipse_dx(rad, dy, n)
}

/// Pixels cut from the start of row `y` (`0..r`, counted from the curved edge) by a superellipse
/// corner of exponent `n` (`2` = the quarter circle) and radius `radius`, centred `r` px in from both
/// edges. A pixel stays when its centre is inside.
fn arc_inset_n(r: i32, radius: i32, y: i32, n: f32) -> i32 {
    if radius <= 0 {
        return r;
    }
    let dy = r as f32 - y as f32 - 0.5;
    let rad = radius as f32;
    if dy >= rad {
        return r;
    }
    (r as f32 - superellipse_dx(rad, dy, n)).round().clamp(0.0, r as f32) as i32
}

/// The bounding shape of a `w` x `h` frame with all four corners rounded by `r`: one rectangle per run
/// of rows with the same inset (top and bottom), plus the straight middle. Empty for `r == 0` (no
/// shape: the plain rectangle). Quarter-circle corners; the WM itself uses [`squircle_shape`].
pub fn rounded_shape(w: i32, h: i32, r: i32) -> Vec<Rect> {
    rounded_shape_n(w, h, r, 2.0)
}

/// [`rounded_shape`] with continuous-curvature squircle corners ([`CORNER_EXPONENT`]): what the WM
/// sends as the frame's SHAPE bounding mask. Pure arithmetic over `2r` rows (a couple of µs), sent
/// only when the size or radius changes; empty (no shape at all) for `r == 0`.
pub fn squircle_shape(w: i32, h: i32, r: i32) -> Vec<Rect> {
    rounded_shape_n(w, h, r, CORNER_EXPONENT)
}

/// The frame bounding shape for superellipse corners of exponent `n`.
pub fn rounded_shape_n(w: i32, h: i32, r: i32, n: f32) -> Vec<Rect> {
    let r = r.min(w / 2).min(h / 2);
    if r <= 0 || w <= 0 || h <= 0 {
        return Vec::new();
    }
    let mut top: Vec<Rect> = Vec::new();
    for y in 0..r {
        let inset = arc_inset_n(r, r, y, n);
        match top.last_mut() {
            Some(last) if last.x == inset => last.h += 1,
            _ => top.push(Rect::new(inset, y, w - 2 * inset, 1)),
        }
    }
    let mut out = top.clone();
    if h - 2 * r > 0 {
        out.push(Rect::new(0, r, w, h - 2 * r));
    }
    // The bottom mirrors the top.
    out.extend(top.iter().rev().map(|b| Rect::new(b.x, h - b.y - b.h, b.w, b.h)));
    out.retain(|b| b.w > 0 && b.h > 0);
    out
}

/// Which corner a corner piece sits in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    pub const ALL: [Corner; 4] = [Corner::TopLeft, Corner::TopRight, Corner::BottomLeft, Corner::BottomRight];

    /// Origin of the `r` x `r` corner square in a `w` x `h` frame.
    pub fn origin(self, w: i32, h: i32, r: i32) -> (i32, i32) {
        match self {
            Corner::TopLeft => (0, 0),
            Corner::TopRight => (w - r, 0),
            Corner::BottomLeft => (0, h - r),
            Corner::BottomRight => (w - r, h - r),
        }
    }
}

/// The border band along one rounded corner, in the coordinates of its `r` x `r` square: everything
/// between the outer edge and the inner curve (radius `r - border`, same centre). Whatever lies beyond
/// the outer curve is cut by the frame's own shape. Painted in the border colour above the title bar
/// and the client, it makes the border follow the curve around all four corners.
pub fn corner_band(corner: Corner, r: i32, border: i32) -> Vec<Rect> {
    corner_band_n(corner, r, border, 2.0)
}

/// [`corner_band`] for the WM's squircle corners ([`CORNER_EXPONENT`]): the inner curve is the
/// squircle of radius `r - border` sharing the outer one's centre.
pub fn squircle_corner_band(corner: Corner, r: i32, border: i32) -> Vec<Rect> {
    corner_band_n(corner, r, border, CORNER_EXPONENT)
}

/// The corner border band for superellipse corners of exponent `n`.
pub fn corner_band_n(corner: Corner, r: i32, border: i32, n: f32) -> Vec<Rect> {
    if r <= 0 || border <= 0 {
        return Vec::new();
    }
    let inner = r - border;
    // Top-left first: row y covers [0, end).
    let rows: Vec<(i32, i32)> = (0..r)
        .map(|y| (y, if y < border || inner <= 0 { r } else { arc_inset_n(r, inner, y, n).max(border) }))
        .collect();
    let mut bands: Vec<Rect> = Vec::new();
    for (y, end) in rows {
        match bands.last_mut() {
            Some(last) if last.w == end && last.y + last.h == y => last.h += 1,
            _ => bands.push(Rect::new(0, y, end, 1)),
        }
    }
    let flip_x = matches!(corner, Corner::TopRight | Corner::BottomRight);
    let flip_y = matches!(corner, Corner::BottomLeft | Corner::BottomRight);
    bands
        .into_iter()
        .filter(|b| b.w > 0)
        .map(|b| {
            let x = if flip_x { r - b.w } else { 0 };
            let y = if flip_y { r - b.y - b.h } else { b.y };
            Rect::new(x, y, b.w, b.h)
        })
        .collect()
}

/// Effective logical corner radius for `ui_style` and `configured_lpx` (`frames/config.json`):
/// - `UiStyle::Classic`: preserves `configured_lpx` verbatim (default `0` = crisp 90° square!).
/// - `UiStyle::Modern`: uses `configured_lpx` when non-zero, otherwise [`MODERN_CORNER_RADIUS_LPX`].
#[inline]
pub fn effective_corner_radius_lpx(ui_style: UiStyle, configured_lpx: i32) -> i32 {
    effective_corner_radius_f(ui_style, configured_lpx as f32).round() as i32
}

/// Continuous logical corner radius (`0.0..=24.0` lpx) for `ui_style`.
#[inline]
pub fn effective_corner_radius_f(ui_style: UiStyle, configured_lpx: f32) -> f32 {
    let cfg = if configured_lpx.is_finite() {
        configured_lpx.clamp(0.0, MAX_CORNER_LPX as f32)
    } else {
        0.0
    };
    match ui_style {
        UiStyle::Classic => cfg,
        UiStyle::Modern => {
            if cfg > 0.0 {
                cfg
            } else {
                MODERN_CORNER_RADIUS_LPX as f32
            }
        }
    }
}

/// Explicit-aware continuous logical corner radius (`0.0..=24.0` lpx) for `ui_style`.
///
/// When the user explicitly configured a radius (`Some(r)`), that value wins verbatim (clamped to
/// `0.0..=MAX_CORNER_LPX`), allowing `0.0` for razor-sharp 90° corners even in Modern mode.
/// When unset (`None`), `Classic` defaults to `0.0` and `Modern` defaults to [`MODERN_CORNER_RADIUS_LPX`].
#[inline]
pub fn effective_corner_radius_opt_f(ui_style: UiStyle, configured_lpx: Option<f32>) -> f32 {
    match configured_lpx {
        Some(r) if r.is_finite() => r.clamp(0.0, MAX_CORNER_LPX as f32),
        Some(_) => 0.0,
        None => match ui_style {
            UiStyle::Classic => 0.0,
            UiStyle::Modern => MODERN_CORNER_RADIUS_LPX as f32,
        },
    }
}

/// Two straight pixels beyond the tangent for sampling the client edge.
pub fn g2_corner_patch_side(r: i32) -> i32 {
    g2_corner_patch_side_f(r as f32)
}

/// Continuous-radius variant of [`g2_corner_patch_side`].
#[inline]
pub fn g2_corner_patch_side_f(r: f32) -> i32 {
    if r > 0.0 { r.ceil() as i32 + 2 } else { 0 }
}

/// Corner patch side for either `WINDOW_N = 3.10` (`ceil(r) + 2`) or Bezier+arc `G²`
/// (`ceil(r * G2_CORNER_EXTENT) + 4`, matching `77 px` at `23.6 lpx @ 2x`).
#[inline]
pub fn corner_patch_side_for_f(r: f32, g2_enable: bool) -> i32 {
    if r <= 0.0 {
        0
    } else if g2_enable {
        (r * nfua_common_rs::glass::G2_CORNER_EXTENT).ceil() as i32 + 4
    } else {
        g2_corner_patch_side_f(r)
    }
}

pub fn clamp_g2_radius_for_patch(r: i32, max_patch: i32) -> i32 {
    r.min(max_patch - 2).max(0)
}

/// Continuous-radius clamp ensuring `g2_corner_patch_side_f(r) <= max_patch`.
#[inline]
pub fn clamp_g2_radius_for_patch_f(r: f32, max_patch: i32) -> f32 {
    if max_patch <= 2 { 0.0 } else { r.min((max_patch - 2) as f32).max(0.0) }
}

/// Clamp `r` so `corner_patch_side_for_f(r, g2_enable) <= max_patch`.
#[inline]
pub fn clamp_corner_radius_for_patch_f(r: f32, max_patch: i32, g2_enable: bool) -> f32 {
    if !g2_enable {
        return clamp_g2_radius_for_patch_f(r, max_patch);
    }
    if max_patch <= 4 {
        0.0
    } else {
        r.min(((max_patch - 4) as f32) / nfua_common_rs::glass::G2_CORNER_EXTENT).max(0.0)
    }
}

/// Signed distance near the upper-left superellipse rim. Beyond the tangent
/// the nearest edge is straight, even for samples outside the patch.
#[inline]
pub fn g2_corner_sdf(px: f32, py: f32, r: f32) -> f32 {
    nfua_ui::math_ui::g2_corner_sdf(px, py, r)
}

/// Corner SDF selecting either `WINDOW_N = 3.10` or exact Bezier+arc `G²` (`1.528665 * R`).
#[inline]
pub fn corner_sdf_for_f(px: f32, py: f32, r: f32, g2_enable: bool) -> f32 {
    if !g2_enable {
        return g2_corner_sdf(px, py, r);
    }
    if r <= 0.0 {
        return -px.min(py);
    }
    let ext = nfua_common_rs::glass::G2_CORNER_EXTENT * r;
    if px >= ext && py >= ext {
        return -px.min(py);
    }
    if px >= ext {
        return -py;
    }
    if py >= ext {
        return -px;
    }
    nfua_common_rs::glass::g2_corner_sdf_unit(px / r, py / r) * r
}

/// Map local `(lx, ly)` in a `patch × patch` corner square to canonical TopLeft `(ux, uy)` where
/// `(0, 0)` is the outer corner vertex and `(patch - 1, patch - 1)` is the inner side.
#[inline]
fn canonical_corner_xy(corner: Corner, lx: i32, ly: i32, patch: i32) -> (i32, i32) {
    let ux = if matches!(corner, Corner::TopRight | Corner::BottomRight) { patch - 1 - lx } else { lx };
    let uy = if matches!(corner, Corner::BottomLeft | Corner::BottomRight) { patch - 1 - ly } else { ly };
    (ux, uy)
}

/// Integrate the superellipse over the pixel along its shallower axis.
/// Only rim pixels need quadrature. Folding about x=y keeps mirrors identical.
#[inline]
fn outer_coverage_f(x: i32, y: i32, r: f32, distance: f32) -> f32 {
    nfua_ui::math_ui::g2_outer_coverage(x, y, r, distance)
}

#[inline]
fn outer_coverage_for_f(x: i32, y: i32, r: f32, distance: f32, g2_enable: bool) -> f32 {
    if g2_enable {
        if r <= 0.0 {
            return if x >= 0 && y >= 0 { 1.0 } else { 0.0 };
        }
        aa_coverage(distance)
    } else {
        outer_coverage_f(x, y, r, distance)
    }
}

/// Anti-aliased `(outer_cov, inner_cov)` coverages in `[0.0, 1.0]` for local pixel `(lx, ly)` of
/// a `patch × patch` G2 curvature-continuous corner of nominal radius `r` and physical `border`.
#[inline]
pub fn corner_pixel_coverage(corner: Corner, lx: i32, ly: i32, r: i32, patch: i32, border: i32) -> (f32, f32) {
    corner_pixel_coverage_f(corner, lx, ly, r as f32, patch, border)
}

/// Continuous-radius variant of [`corner_pixel_coverage`].
#[inline]
pub fn corner_pixel_coverage_f(corner: Corner, lx: i32, ly: i32, r: f32, patch: i32, border: i32) -> (f32, f32) {
    corner_pixel_coverage_for_f(corner, lx, ly, r, patch, border, false)
}

/// `g2_enable`-aware variant of [`corner_pixel_coverage_f`].
#[inline]
pub fn corner_pixel_coverage_for_f(
    corner: Corner,
    lx: i32,
    ly: i32,
    r: f32,
    patch: i32,
    border: i32,
    g2_enable: bool,
) -> (f32, f32) {
    if r <= 0.0 || patch <= 0 {
        return (1.0, 1.0);
    }
    let (ux, uy) = canonical_corner_xy(corner, lx, ly, patch);
    let sd_outer = corner_sdf_for_f(ux as f32 + 0.5, uy as f32 + 0.5, r, g2_enable);
    let outer = outer_coverage_for_f(ux, uy, r, sd_outer, g2_enable);
    let inner = if border > 0 { aa_coverage(sd_outer + border as f32) } else { outer };
    (outer, inner)
}

/// Exact outward unit normal `(nx, ny)` in local corner pixel coordinates pointing from inside the
/// corner outward toward the cut backdrop region (central-difference gradient of the distance field).
#[inline]
fn corner_outward_normal_f(corner: Corner, lx: i32, ly: i32, r: f32, patch: i32) -> (f32, f32) {
    let (ux, uy) = canonical_corner_xy(corner, lx, ly, patch);
    let (px, py, rf) = (ux as f32 + 0.5, uy as f32 + 0.5, r.max(1.0));
    let eps = 0.02f32;
    let gx = g2_corner_sdf(px + eps, py, rf) - g2_corner_sdf(px - eps, py, rf);
    let gy = g2_corner_sdf(px, py + eps, rf) - g2_corner_sdf(px, py - eps, rf);
    let len = gx.hypot(gy);
    let (dux, duy) = if len > 1e-6 {
        (gx / len, gy / len)
    } else {
        (-std::f32::consts::FRAC_1_SQRT_2, -std::f32::consts::FRAC_1_SQRT_2)
    };
    let nx = if matches!(corner, Corner::TopRight | Corner::BottomRight) { -dux } else { dux };
    let ny = if matches!(corner, Corner::BottomLeft | Corner::BottomRight) { -duy } else { duy };
    (nx, ny)
}

/// Fast 1-bit `XShape` bounding rectangles for a G2 corner frame during active drag/resize.
pub fn g2_drag_shape(w: i32, h: i32, r: i32) -> Vec<Rect> {
    g2_drag_shape_f(w, h, r as f32)
}

/// Continuous-radius variant of [`g2_drag_shape`].
pub fn g2_drag_shape_f(w: i32, h: i32, rf: f32) -> Vec<Rect> {
    g2_drag_shape_for_f(w, h, rf, false)
}

/// `g2_enable`-aware variant of [`g2_drag_shape_f`].
pub fn g2_drag_shape_for_f(w: i32, h: i32, rf: f32, g2_enable: bool) -> Vec<Rect> {
    let patch = corner_patch_side_for_f(rf, g2_enable).min(w / 2).min(h / 2);
    if rf <= 0.0 || patch <= 0 || w <= 0 || h <= 0 {
        return Vec::new();
    }
    let mut top: Vec<Rect> = Vec::new();
    for y in 0..patch {
        let mut inset = patch;
        for x in 0..patch {
            if corner_sdf_for_f(x as f32 + 0.5, y as f32 + 0.5, rf, g2_enable) <= 0.0 {
                inset = x;
                break;
            }
        }
        match top.last_mut() {
            Some(last) if last.x == inset => last.h += 1,
            _ => top.push(Rect::new(inset, y, w - 2 * inset, 1)),
        }
    }
    let mut out = top.clone();
    if h - 2 * patch > 0 {
        out.push(Rect::new(0, patch, w, h - 2 * patch));
    }
    out.extend(top.iter().rev().map(|b| Rect::new(b.x, h - b.y - b.h, b.w, b.h)));
    out.retain(|b| b.w > 0 && b.h > 0);
    out
}

/// Solid border corner band in `patch × patch` local coordinates for a G2 corner during active drag.
pub fn g2_drag_corner_band(corner: Corner, r: i32, patch: i32, border: i32) -> Vec<Rect> {
    g2_drag_corner_band_f(corner, r as f32, patch, border)
}

/// Continuous-radius variant of [`g2_drag_corner_band`].
pub fn g2_drag_corner_band_f(corner: Corner, rf: f32, patch: i32, border: i32) -> Vec<Rect> {
    g2_drag_corner_band_for_f(corner, rf, patch, border, false)
}

/// `g2_enable`-aware variant of [`g2_drag_corner_band_f`].
pub fn g2_drag_corner_band_for_f(
    corner: Corner,
    rf: f32,
    patch: i32,
    border: i32,
    g2_enable: bool,
) -> Vec<Rect> {
    if rf <= 0.0 || patch <= 0 || border <= 0 {
        return Vec::new();
    }
    let bf = border.max(1) as f32;
    let mut out: Vec<Rect> = Vec::new();
    let mut band: Vec<(i32, i32)> = Vec::new();
    let mut band_y = 0i32;
    let mut band_h = 0i32;
    let mut runs: Vec<(i32, i32)> = Vec::new();
    let flush = |out: &mut Vec<Rect>, band: &[(i32, i32)], y: i32, h: i32| {
        for &(x, w) in band {
            out.push(Rect::new(x, y, w, h));
        }
    };
    for y in 0..patch {
        runs.clear();
        let mut x = 0;
        while x < patch {
            let (ux, uy) = canonical_corner_xy(corner, x, y, patch);
            let sd = corner_sdf_for_f(ux as f32 + 0.5, uy as f32 + 0.5, rf, g2_enable);
            if !(sd <= 0.0 && sd + bf > 0.0) {
                x += 1;
                continue;
            }
            let start = x;
            while x < patch {
                let (ux2, uy2) = canonical_corner_xy(corner, x, y, patch);
                let sd2 = corner_sdf_for_f(ux2 as f32 + 0.5, uy2 as f32 + 0.5, rf, g2_enable);
                if !(sd2 <= 0.0 && sd2 + bf > 0.0) {
                    break;
                }
                x += 1;
            }
            runs.push((start, x - start));
        }
        if band_h > 0 && runs == band {
            band_h += 1;
            continue;
        }
        flush(&mut out, &band, band_y, band_h);
        band.clone_from(&runs);
        band_y = y;
        band_h = 1;
    }
    flush(&mut out, &band, band_y, band_h);
    out
}

/// Frame bounding `XShape` rectangles for Settled 8-Bit AA G2 corners.
pub fn g2_aa_outer_shape(w: i32, h: i32, r: i32) -> Vec<Rect> {
    g2_aa_outer_shape_f(w, h, r as f32)
}

/// Continuous-radius variant of [`g2_aa_outer_shape`].
pub fn g2_aa_outer_shape_f(w: i32, h: i32, rf: f32) -> Vec<Rect> {
    g2_aa_outer_shape_for_f(w, h, rf, false)
}

/// `g2_enable`-aware variant of [`g2_aa_outer_shape_f`].
pub fn g2_aa_outer_shape_for_f(w: i32, h: i32, rf: f32, g2_enable: bool) -> Vec<Rect> {
    let patch = corner_patch_side_for_f(rf, g2_enable).min(w / 2).min(h / 2);
    if rf <= 0.0 || patch <= 0 || w <= 0 || h <= 0 {
        return Vec::new();
    }
    let mut top: Vec<Rect> = Vec::new();
    for y in 0..patch {
        let mut inset = patch;
        for x in 0..patch {
            let (outer_cov, _) = corner_pixel_coverage_for_f(Corner::TopLeft, x, y, rf, patch, 1, g2_enable);
            if outer_cov >= AA_OUTER_CUT_EPS {
                inset = x;
                break;
            }
        }
        match top.last_mut() {
            Some(last) if last.x == inset => last.h += 1,
            _ => top.push(Rect::new(inset, y, w - 2 * inset, 1)),
        }
    }
    let mut out = top.clone();
    if h - 2 * patch > 0 {
        out.push(Rect::new(0, patch, w, h - 2 * patch));
    }
    out.extend(top.iter().rev().map(|b| Rect::new(b.x, h - b.y - b.h, b.w, b.h)));
    out.retain(|b| b.w > 0 && b.h > 0);
    out
}

/// Corner piece bounding `XShape` rectangles in Settled 8-Bit AA G2 mode.
pub fn g2_aa_corner_piece_shape(corner: Corner, r: i32, patch: i32, border: i32) -> Vec<Rect> {
    g2_aa_corner_piece_shape_f(corner, r as f32, patch, border)
}

/// Continuous-radius variant of [`g2_aa_corner_piece_shape`].
pub fn g2_aa_corner_piece_shape_f(corner: Corner, rf: f32, patch: i32, border: i32) -> Vec<Rect> {
    g2_aa_corner_piece_shape_for_f(corner, rf, patch, border, false)
}

/// `g2_enable`-aware variant of [`g2_aa_corner_piece_shape_f`].
pub fn g2_aa_corner_piece_shape_for_f(
    corner: Corner,
    rf: f32,
    patch: i32,
    border: i32,
    g2_enable: bool,
) -> Vec<Rect> {
    if rf <= 0.0 || patch <= 0 {
        return Vec::new();
    }
    let mut out: Vec<Rect> = Vec::new();
    let mut band: Vec<(i32, i32)> = Vec::new();
    let mut band_y = 0i32;
    let mut band_h = 0i32;
    let mut runs: Vec<(i32, i32)> = Vec::new();
    let flush = |out: &mut Vec<Rect>, band: &[(i32, i32)], y: i32, h: i32| {
        for &(x, w) in band {
            out.push(Rect::new(x, y, w, h));
        }
    };
    for y in 0..patch {
        runs.clear();
        let mut x = 0;
        while x < patch {
            let (oc, ic) = corner_pixel_coverage_for_f(corner, x, y, rf, patch, border, g2_enable);
            if !(oc >= AA_OUTER_CUT_EPS && ic < AA_INNER_SOLID_EPS) {
                x += 1;
                continue;
            }
            let start = x;
            while x < patch {
                let (oc2, ic2) = corner_pixel_coverage_for_f(corner, x, y, rf, patch, border, g2_enable);
                if !(oc2 >= AA_OUTER_CUT_EPS && ic2 < AA_INNER_SOLID_EPS) {
                    break;
                }
                x += 1;
            }
            runs.push((start, x - start));
        }
        if band_h > 0 && runs == band {
            band_h += 1;
            continue;
        }
        flush(&mut out, &band, band_y, band_h);
        band.clone_from(&runs);
        band_y = y;
        band_h = 1;
    }
    flush(&mut out, &band, band_y, band_h);
    out
}

/// Which pixels of a padded `(patch + 2) × (patch + 2)` root corner capture belong to our own
/// frame and MUST NOT be sampled as backdrop (prevents self-feedback darkening on repeated settles).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackdropExclude {
    /// Pre-map capture (frame not mapped yet): every in-bounds pixel is true backdrop.
    None,
    /// Frame is mapped with the tight 1-bit drag shape (`sd_outer <= 0.0`).
    DragShape,
    /// Frame is mapped with the settled AA outer shape (`outer_cov >= 0.5/255`).
    SettledAaShape,
}

/// Clipped root-window pixel capture of a padded box around one `patch × patch` corner square.
/// Coordinates `(rx, ry)` are expressed relative to the corner square's `(0, 0)` origin (so `-1`
/// is 1 px outside the frame and `patch` is 1 px past the corner square).
#[derive(Debug, Clone)]
pub struct CornerCapture {
    pub x0: i32,
    pub y0: i32,
    pub w: i32,
    pub h: i32,
    /// Row-major RGB24 pixels (`w * h * 3` bytes).
    pub rgb: Vec<u8>,
}

impl CornerCapture {
    /// Build a capture from raw X11 ZPixmap 32-bpp bytes (handles LSBFirst BGRA and MSBFirst ARGB).
    pub fn from_x11_zpixmap(x0: i32, y0: i32, w: i32, h: i32, data: &[u8], msb_first: bool) -> Option<Self> {
        if w <= 0 || h <= 0 {
            return None;
        }
        let pixels = (w as usize).checked_mul(h as usize)?;
        if data.len() < pixels.checked_mul(4)? {
            return None;
        }
        let mut rgb = Vec::with_capacity(pixels * 3);
        for px in data[..pixels * 4].as_chunks::<4>().0 {
            if msb_first {
                rgb.push(px[1]);
                rgb.push(px[2]);
                rgb.push(px[3]);
            } else {
                rgb.push(px[2]);
                rgb.push(px[1]);
                rgb.push(px[0]);
            }
        }
        Some(Self { x0, y0, w, h, rgb })
    }

    #[inline]
    pub fn get(&self, rx: i32, ry: i32) -> Option<Rgb> {
        if rx < self.x0 || ry < self.y0 || rx >= self.x0 + self.w || ry >= self.y0 + self.h {
            return None;
        }
        let idx = (((ry - self.y0) as usize) * (self.w as usize) + (rx - self.x0) as usize) * 3;
        Some((self.rgb[idx], self.rgb[idx + 1], self.rgb[idx + 2]))
    }
}

/// True when `(rx, ry)` (relative to the corner patch's `(0, 0)` origin) is guaranteed to lie
/// OUTSIDE our own frame given `exclude`, `rf`, and `patch`, so its root pixel is true backdrop.
#[inline]
fn is_true_backdrop_pixel_f(
    corner: Corner,
    rx: i32,
    ry: i32,
    rf: f32,
    patch: i32,
    exclude: BackdropExclude,
) -> bool {
    if exclude == BackdropExclude::None {
        return true;
    }
    let outside_x = match corner {
        Corner::TopLeft | Corner::BottomLeft => rx < 0,
        Corner::TopRight | Corner::BottomRight => rx >= patch,
    };
    let outside_y = match corner {
        Corner::TopLeft | Corner::TopRight => ry < 0,
        Corner::BottomLeft | Corner::BottomRight => ry >= patch,
    };
    if outside_x || outside_y {
        return true;
    }
    if rx < 0 || ry < 0 || rx >= patch || ry >= patch {
        return false;
    }
    let (ux, uy) = canonical_corner_xy(corner, rx, ry, patch);
    let sd_outer = g2_corner_sdf(ux as f32 + 0.5, uy as f32 + 0.5, rf);
    match exclude {
        BackdropExclude::None => true,
        BackdropExclude::DragShape => sd_outer > 0.0,
        BackdropExclude::SettledAaShape => outer_coverage_f(ux, uy, rf, sd_outer) < AA_OUTER_CUT_EPS,
    }
}

/// Extract a `patch × patch` row-major backdrop RGB slice for one G2 corner from a padded root
/// `capture`, probing 1..=3 px radially outward along the exact SDF normal whenever a rim pixel
/// lies inside our own currently-mapped frame shape. Never reads our own frame pixels back into itself.
pub fn extract_corner_backdrop(
    corner: Corner,
    r: i32,
    patch: i32,
    capture: Option<&CornerCapture>,
    exclude: BackdropExclude,
    fallback: Rgb,
) -> Vec<Rgb> {
    extract_corner_backdrop_f(corner, r as f32, patch, capture, exclude, fallback)
}

/// Continuous-radius variant of [`extract_corner_backdrop`].
pub fn extract_corner_backdrop_f(
    corner: Corner,
    rf: f32,
    patch: i32,
    capture: Option<&CornerCapture>,
    exclude: BackdropExclude,
    fallback: Rgb,
) -> Vec<Rgb> {
    let side = patch.max(0) as usize;
    let mut out = vec![fallback; side * side];
    let Some(cap) = capture else {
        return out;
    };
    if side == 0 {
        return out;
    }

    let (vx, vy) = match corner {
        Corner::TopLeft => (0, 0),
        Corner::TopRight => (patch - 1, 0),
        Corner::BottomLeft => (0, patch - 1),
        Corner::BottomRight => (patch - 1, patch - 1),
    };
    let vertex_fallback = cap
        .get(vx, vy)
        .filter(|_| is_true_backdrop_pixel_f(corner, vx, vy, rf, patch, exclude))
        .unwrap_or(fallback);

    for ly in 0..patch {
        for lx in 0..patch {
            let idx = (ly as usize) * side + (lx as usize);
            if is_true_backdrop_pixel_f(corner, lx, ly, rf, patch, exclude) {
                if let Some(c) = cap.get(lx, ly) {
                    out[idx] = c;
                    continue;
                }
            }
            let (outer_cov, _) = corner_pixel_coverage_f(corner, lx, ly, rf, patch, 1);
            if outer_cov >= 1.0 - AA_OUTER_CUT_EPS {
                out[idx] = vertex_fallback;
                continue;
            }
            let (nx, ny) = corner_outward_normal_f(corner, lx, ly, rf, patch);
            let mut found = None;
            for step in [1.0f32, 1.5, 2.0, 2.5, 3.0] {
                let px = (lx as f32 + nx * step).round() as i32;
                let py = (ly as f32 + ny * step).round() as i32;
                if is_true_backdrop_pixel_f(corner, px, py, rf, patch, exclude) {
                    if let Some(c) = cap.get(px, py) {
                        found = Some(c);
                        break;
                    }
                }
            }
            if found.is_none() {
                'search: for dist in 1..=2i32 {
                    for dy in -dist..=dist {
                        for dx in -dist..=dist {
                            let (px, py) = (lx + dx, ly + dy);
                            if is_true_backdrop_pixel_f(corner, px, py, rf, patch, exclude) {
                                if let Some(c) = cap.get(px, py) {
                                    found = Some(c);
                                    break 'search;
                                }
                            }
                        }
                    }
                }
            }
            out[idx] = found.unwrap_or(vertex_fallback);
        }
    }
    out
}

/// Sample the client window's actual corner interior colour from a mapped corner capture.
pub fn sample_client_corner_interior(
    corner: Corner,
    r: i32,
    patch: i32,
    border: i32,
    capture: Option<&CornerCapture>,
    fallback: Rgb,
) -> Rgb {
    sample_client_corner_interior_f(corner, r as f32, patch, border, capture, fallback)
}

/// Continuous-radius variant of [`sample_client_corner_interior`].
pub fn sample_client_corner_interior_f(
    corner: Corner,
    rf: f32,
    patch: i32,
    border: i32,
    capture: Option<&CornerCapture>,
    fallback: Rgb,
) -> Rgb {
    let Some(cap) = capture else {
        return fallback;
    };
    if border == 0 {
        let (x, y) = canonical_corner_xy(corner, patch - 1, 0, patch);
        return cap.get(x, y).unwrap_or(fallback);
    }
    let b = border;
    let diagonal = 1.0 - 0.5_f32.powf(1.0 / nfua_ui::math_ui::WINDOW_N);
    let diag = (rf * diagonal + b as f32 + 1.5).ceil() as i32;
    let probe = diag.clamp(b + 1, (patch - 1).max(0));
    let candidates = [
        (probe, probe),
        (patch - 1, b + 1),
        (b + 1, patch - 1),
        (patch - 1, patch - 1),
    ];
    for (ux, uy) in candidates {
        let lx = if matches!(corner, Corner::TopRight | Corner::BottomRight) { patch - 1 - ux } else { ux };
        let ly = if matches!(corner, Corner::BottomLeft | Corner::BottomRight) { patch - 1 - uy } else { uy };
        let (_, ic) = corner_pixel_coverage_f(corner, lx, ly, rf, patch, b);
        if ic >= AA_INNER_SOLID_EPS {
            if let Some(c) = cap.get(lx, ly) {
                return c;
            }
        }
    }
    fallback
}

/// Blend two 8-bit RGB colours linearly (`t = 0.0 -> a`, `t = 1.0 -> b`).
#[inline]
pub fn blend_rgb_aa(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let ch = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round().clamp(0.0, 255.0) as u8;
    (ch(a.0, b.0), ch(a.1, b.1), ch(a.2, b.2))
}

/// Render a `patch × patch` 8-bit anti-aliased G2 corner pixmap in X11 32-bpp ZPixmap byte order
/// (`[B, G, R, 255]` for LSB-first, `[255, R, G, B]` for MSB-first).
#[allow(clippy::too_many_arguments)]
pub fn render_aa_corner_bgra(
    corner: Corner,
    r: i32,
    patch: i32,
    border: i32,
    backdrop: &[Rgb],
    border_rgb: Rgb,
    interior_rgb: Rgb,
    msb_first: bool,
) -> Vec<u8> {
    render_aa_corner_bgra_f(corner, r as f32, patch, border, backdrop, border_rgb, interior_rgb, msb_first, None)
}

/// Evaluate T91 3-layer Gaussian shadow alpha using either `WINDOW_N = 3.10` or Bezier+arc `G²`.
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn t91_shadow_alpha_for(
    lx: f32,
    ly: f32,
    w: f32,
    h: f32,
    r: f32,
    scale: f32,
    active: bool,
    edge_fade_factor: f32,
    g2_enable: bool,
) -> f32 {
    if !g2_enable {
        return nfua_ui::math_ui::t91_shadow_alpha(lx, ly, w, h, r, scale, active, edge_fade_factor);
    }
    if edge_fade_factor <= 0.0 {
        return 0.0;
    }
    let p = nfua_ui::math_ui::T91ShadowParams::for_focus(active);
    let s = scale.max(1.0);
    let d0 = nfua_common_rs::glass::g2_rounded_rect_sdf(lx, ly, w, h, r).max(0.0);
    let d1 = nfua_common_rs::glass::g2_rounded_rect_sdf(lx, ly - p.dy1_lpx * s, w, h, r).max(0.0);
    let d2 = nfua_common_rs::glass::g2_rounded_rect_sdf(lx, ly - p.dy2_lpx * s, w, h, r).max(0.0);
    let s1 = p.sigma1_lpx * s;
    let s2 = p.sigma2_lpx * s;
    let s0 = p.sigma0_lpx * s;
    let a1 = p.amp1 * (-d1 * d1 / (2.0 * s1 * s1)).exp();
    let a2 = p.amp2 * (-d2 * d2 / (2.0 * s2 * s2)).exp();
    let a0 = p.amp0 * (-d0 * d0 / (2.0 * s0 * s0)).exp();
    let raw = 1.0 - (1.0 - a1) * (1.0 - a2) * (1.0 - a0);
    (raw * edge_fade_factor).clamp(0.0, 1.0)
}

/// Optional T91 shadow context for seamlessly blending a corner's 1-px outer AA rim onto the
/// shadowed backdrop (`(outer_rect, pads, scale, active, g2)`).
#[derive(Debug, Clone, Copy)]
pub struct CornerShadowContext {
    pub outer: Rect,
    pub pads: (i32, i32, i32, i32),
    pub scale: f32,
    pub active: bool,
    pub g2: bool,
}

/// Continuous-radius variant of [`render_aa_corner_bgra`] with optional T91 shadow rim blending.
#[allow(clippy::too_many_arguments)]
pub fn render_aa_corner_bgra_f(
    corner: Corner,
    rf: f32,
    patch: i32,
    border: i32,
    backdrop: &[Rgb],
    border_rgb: Rgb,
    interior_rgb: Rgb,
    msb_first: bool,
    shadow_ctx: Option<CornerShadowContext>,
) -> Vec<u8> {
    let g2_enable = shadow_ctx.is_some_and(|s| s.g2);
    render_aa_corner_bgra_for_f(
        corner,
        rf,
        patch,
        border,
        backdrop,
        border_rgb,
        interior_rgb,
        msb_first,
        shadow_ctx,
        g2_enable,
    )
}

/// `g2_enable`-aware variant of [`render_aa_corner_bgra_f`].
#[allow(clippy::too_many_arguments)]
pub fn render_aa_corner_bgra_for_f(
    corner: Corner,
    rf: f32,
    patch: i32,
    border: i32,
    backdrop: &[Rgb],
    border_rgb: Rgb,
    interior_rgb: Rgb,
    msb_first: bool,
    shadow_ctx: Option<CornerShadowContext>,
    g2_enable: bool,
) -> Vec<u8> {
    let side = patch.max(0) as usize;
    let mut out = vec![0u8; side * side * 4];
    if side == 0 {
        return out;
    }
    let fade_px = shadow_ctx.map_or(0, |s| nfua_ui::math_ui::t91_edge_fade_px(s.scale));
    let c_origin = shadow_ctx.map(|s| corner.origin(s.outer.w, s.outer.h, patch));
    for ly in 0..patch {
        for lx in 0..patch {
            let idx = (ly as usize) * side + (lx as usize);
            let mut bg = backdrop.get(idx).copied().unwrap_or(interior_rgb);
            let (outer_cov, inner_cov) =
                corner_pixel_coverage_for_f(corner, lx, ly, rf, patch, border, g2_enable);
            if outer_cov < 1.0 {
                if let (Some(sc), Some((ox, oy))) = (shadow_ctx, c_origin) {
                    let fx = (ox + lx) as f32 + 0.5;
                    let fy = (oy + ly) as f32 + 0.5;
                    let sx = ox + lx + sc.pads.0;
                    let sy = oy + ly + sc.pads.2;
                    let sw = sc.outer.w + sc.pads.0 + sc.pads.1;
                    let sh = sc.outer.h + sc.pads.2 + sc.pads.3;
                    let dist_outer = sx.min(sw - 1 - sx).min(sy).min(sh - 1 - sy);
                    let fade = nfua_ui::math_ui::t91_edge_fade_factor(dist_outer, fade_px);
                    let alpha = t91_shadow_alpha_for(
                        fx,
                        fy,
                        sc.outer.w as f32,
                        sc.outer.h as f32,
                        rf,
                        sc.scale,
                        sc.active,
                        fade,
                        g2_enable,
                    );
                    bg = nfua_ui::math_ui::t91_apply_shadow_rgb(bg, alpha, sx, sy);
                }
            }
            let inside = blend_rgb_aa(border_rgb, interior_rgb, inner_cov);
            let final_rgb = blend_rgb_aa(bg, inside, outer_cov);
            let o = idx * 4;
            if msb_first {
                out[o] = 255;
                out[o + 1] = final_rgb.0;
                out[o + 2] = final_rgb.1;
                out[o + 3] = final_rgb.2;
            } else {
                out[o] = final_rgb.2;
                out[o + 1] = final_rgb.1;
                out[o + 2] = final_rgb.0;
                out[o + 3] = 255;
            }
        }
    }
    out
}

/// Complete specification for a window's 4 external T91 shadow strips.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShadowSpec {
    pub outer: Rect,
    pub pads: (i32, i32, i32, i32),
    pub inset_t: i32,
    pub inset_b: i32,
    pub r_f: f32,
    pub g2: bool,
    pub active: bool,
    pub scale: f32,
}

/// Padded root-space bounding rectangle containing `outer` and all 4 shadow strips.
#[inline]
pub fn shadow_bbox(outer: Rect, pads: (i32, i32, i32, i32)) -> Rect {
    Rect::new(
        outer.x - pads.0,
        outer.y - pads.2,
        outer.w + pads.0 + pads.1,
        outer.h + pads.2 + pads.3,
    )
}

/// Disjoint 4-strip geometries `[Top, Bottom, Left, Right]` around `outer`.
///
/// Guarantees **zero overlap** between any two strips (`0` corner L-seam double-darkening) while
/// extending `Top` and `Bottom` `inset_t`/`inset_b` behind `c.frame`'s rounded corners so cut-out
/// `G²` corners sit seamlessly over the T91 shadow.
#[inline]
pub fn shadow_strip_geoms(outer: Rect, pads: (i32, i32, i32, i32), inset_t: i32, inset_b: i32) -> [Rect; 4] {
    let (pl, pr, pt, pb) = pads;
    let full_w = (outer.w + pl + pr).max(1);
    let mid_h = (outer.h - inset_t - inset_b).max(1);
    [
        Rect::new(outer.x - pl, outer.y - pt, full_w, (pt + inset_t).max(1)),
        Rect::new(outer.x - pl, outer.bottom() - inset_b, full_w, (inset_b + pb).max(1)),
        Rect::new(outer.x - pl, outer.y + inset_t, pl.max(1), mid_h),
        Rect::new(outer.right(), outer.y + inset_t, pr.max(1), mid_h),
    ]
}

/// Upload an `r × r` ZPixmap buffer as the self-repainting `background_pixmap` of corner `piece`.
pub fn apply_corner_pixmap(
    conn: &RustConnection,
    depth: u8,
    piece: Window,
    r: i32,
    pixels: &[u8],
) -> Result<(), String> {
    if r <= 0 || pixels.len() < (r as usize) * (r as usize) * 4 {
        return Ok(());
    }
    let side = r as u16;
    let run = || -> Result<(), Box<dyn std::error::Error>> {
        let pixmap = conn.generate_id()?;
        conn.create_pixmap(depth, pixmap, piece, side, side)?;
        let gc = conn.generate_id()?;
        conn.create_gc(gc, pixmap, &CreateGCAux::new().graphics_exposures(0))?;
        conn.put_image(
            x11rb::protocol::xproto::ImageFormat::Z_PIXMAP,
            pixmap,
            gc,
            side,
            side,
            0,
            0,
            0,
            depth,
            pixels,
        )?;
        conn.change_window_attributes(piece, &ChangeWindowAttributesAux::new().background_pixmap(pixmap))?;
        conn.clear_area(false, piece, 0, 0, 0, 0)?;
        conn.free_gc(gc)?;
        conn.free_pixmap(pixmap)?;
        Ok(())
    };
    run().map_err(|e| format!("corner pixmap: {e}"))
}

/// Frame colours for the current theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub title_active: Rgb,
    pub title_inactive: Rgb,
    pub text_active: Rgb,
    pub text_inactive: Rgb,
    pub border_active: Rgb,
    pub border_inactive: Rgb,
    pub hover: Rgb,
    pub pressed: Rgb,
    pub accent: Rgb,
    pub is_light: bool,
}

const CLOSE_HOVER: Rgb = (0xc4, 0x2b, 0x1c);
/// Deep frame tones of the dark Titanium Neon look.
const TITANIUM_TITLE: Rgb = (0x0d, 0x14, 0x20);
const TITANIUM_BORDER: Rgb = (0x26, 0x38, 0x52);
/// Share of the accent in the active title bar with `accent_surfaces`.
const ACCENT_TINT: f32 = 0.14;
const CLOSE_PRESSED: Rgb = (0xb9, 0x34, 0x27);
/// Modern pills: hover fill on dark and on light title bars, crimson close pill.
const PILL_HOVER_DARK: Rgb = (0x1c, 0x2a, 0x40);
const PILL_HOVER_LIGHT: Rgb = (0xdc, 0xe6, 0xf4);
const PILL_CLOSE_HOVER: Rgb = (0xe0, 0x3e, 0x4d);
const PILL_CLOSE_PRESSED: Rgb = (0xb9, 0x2b, 0x39);
/// Colour dots: close, minimize, maximize, and the muted dots of a background window.
const DOT_CLOSE: Rgb = (0xff, 0x5f, 0x57);
const DOT_MINIMIZE: Rgb = (0xfe, 0xbc, 0x2e);
const DOT_MAXIMIZE: Rgb = (0x28, 0xc8, 0x40);
const DOT_MUTED_DARK: Rgb = (0x4a, 0x55, 0x68);
const DOT_MUTED_LIGHT: Rgb = (0xc4, 0xc9, 0xd2);

/// Hover and pressed button fills for a custom active title bar colour `bg` with text `ink`.
/// Shifts away from `bg` while keeping `ink` sharply legible (>= 4.5 contrast).
fn title_hover_pressed(bg: Rgb, ink: Rgb) -> (Rgb, Rgb) {
    let light_ink = theme::relative_luminance_rgb(ink) >= 0.5;
    let bg_lum = theme::relative_luminance_rgb(bg);
    if light_ink {
        if bg_lum < 0.08 {
            (mix_rgb(bg, (0xff, 0xff, 0xff), 0.16), mix_rgb(bg, (0xff, 0xff, 0xff), 0.28))
        } else {
            (mix_rgb(bg, (0x00, 0x00, 0x00), 0.16), mix_rgb(bg, (0x00, 0x00, 0x00), 0.28))
        }
    } else if bg_lum > 0.75 {
        (mix_rgb(bg, (0x00, 0x00, 0x00), 0.12), mix_rgb(bg, (0x00, 0x00, 0x00), 0.22))
    } else {
        (mix_rgb(bg, (0xff, 0xff, 0xff), 0.16), mix_rgb(bg, (0xff, 0xff, 0xff), 0.28))
    }
}

impl Palette {
    pub const DARK: Self = Self {
        title_active: (0x00, 0x00, 0x00),
        title_inactive: (0x2a, 0x2a, 0x2a),
        text_active: (0xff, 0xff, 0xff),
        text_inactive: (0xaa, 0xaa, 0xaa),
        border_active: (0x4c, 0x4e, 0x51),
        border_inactive: (0x3a, 0x3b, 0x3d),
        hover: (0x1a, 0x1a, 0x1a),
        pressed: (0x40, 0x40, 0x40),
        accent: (0x00, 0x78, 0xd7),
        is_light: false,
    };
    pub const LIGHT: Self = Self {
        title_active: (0xff, 0xff, 0xff),
        title_inactive: (0xf3, 0xf3, 0xf3),
        text_active: (0x00, 0x00, 0x00),
        text_inactive: (0x6b, 0x6b, 0x6b),
        border_active: (0x70, 0x73, 0x78),
        border_inactive: (0xb4, 0xb6, 0xba),
        hover: (0xe5, 0xe5, 0xe5),
        pressed: (0xcc, 0xcc, 0xcc),
        accent: (0x00, 0x78, 0xd7),
        is_light: true,
    };

    /// Soft-fluent palettes (Titanium Neon and its siblings): accent-lit active border.
    pub fn modern(t: &ModernTokens) -> Self {
        Self {
            title_active: t.sidebar,
            title_inactive: t.canvas,
            text_active: t.text,
            text_inactive: t.muted,
            border_active: t.accent,
            border_inactive: t.border,
            hover: t.hover,
            pressed: t.border_strong,
            accent: t.accent,
            is_light: t.is_light,
        }
    }

    /// The modern frame look. The dark Titanium Neon palette (unless its title surface was
    /// overridden) gets its deep frame tones: `#0d1420` title bar and the subtle `#263852` border.
    /// Without `accent_surfaces` the active border is the strong neutral border; with it, the
    /// active border is the accent and the active title bar carries a faint accent tint.
    pub fn modern_frame(t: &ModernTokens, palette: ModernPaletteId, accent_surfaces: bool) -> Self {
        let mut p = Self::modern(t);
        let stock = ModernTokens::for_palette(palette, t.is_light, "#38bdf8");
        if palette == ModernPaletteId::TitaniumNeon && !t.is_light && t.sidebar == stock.sidebar {
            p.title_active = TITANIUM_TITLE;
            p.border_inactive = TITANIUM_BORDER;
        }
        if accent_surfaces {
            p.title_active = mix_rgb(p.title_active, t.accent, ACCENT_TINT);
        } else {
            p.border_active = t.border_strong;
        }
        p.text_active = theme::ensure_visible_on_bg(p.text_active, p.title_active, 4.5);
        if p.border_active == p.border_inactive {
            p.border_active = t.accent;
        }
        p
    }

    /// Apply explicit active title bar overrides (`title_follow_accent` / `title_active`) from
    /// `frames/config.json` onto a base theme palette. `title_follow_accent` uses `accent`; else
    /// an explicit `title_active` wins; else the base theme palette is preserved untouched.
    pub fn apply_title_override(mut self, look: &FrameLook, accent: Rgb) -> Self {
        let chosen = if look.title_follow_accent {
            Some(accent)
        } else {
            look.title_active
        };
        if let Some(bg) = chosen {
            self.title_active = bg;
            self.text_active = theme::ensure_visible_on_bg(theme::contrast_ink(bg), bg, 4.5);
            let (hover, pressed) = title_hover_pressed(bg, self.text_active);
            self.hover = hover;
            self.pressed = pressed;
        }
        self
    }

    /// Read `theme.json` and apply `look` (`accent_surfaces`, `title_follow_accent`, `title_active`).
    pub fn for_look(look: &FrameLook) -> Self {
        let snap = theme::current_theme();
        let accent = theme::hex_to_rgb(&snap.accent)
            .unwrap_or_else(|| theme::hex_to_rgb(theme::DEFAULT_ACCENT).unwrap_or((0x00, 0x78, 0xd7)));
        let mut base = match (theme::effective_ui_style(crate::APP), snap.apps_mode) {
            (UiStyle::Modern, _) => Self::modern_frame(
                &ModernTokens::current(ThemeTarget::Apps),
                current_palette_id(),
                look.accent_surfaces,
            ),
            (UiStyle::Classic, ThemeMode::Dark) => Self::DARK,
            (UiStyle::Classic, ThemeMode::Light) => Self::LIGHT,
        };
        base.accent = accent;
        base.apply_title_override(look, accent)
    }

    /// Read `theme.json` (and the frames' `accent_surfaces` choice for the modern look).
    pub fn current(accent_surfaces: bool) -> Self {
        Self::for_look(&FrameLook {
            accent_surfaces,
            ..FrameLook::default()
        })
    }

    pub fn border(&self, active: bool) -> Rgb {
        if active { self.border_active } else { self.border_inactive }
    }
}

/// 24-bit TrueColor pixel value.
pub fn pixel((r, g, b): Rgb) -> u32 {
    (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
}

/// Suffix appended to unresponsive window titles.
pub const NOT_RESPONDING_SUFFIX: &str = " (Not Responding)";

/// Format a window title for display, appending ` (Not Responding)` when `hung` is true
/// without double-appending if already present.
pub fn format_title(name: &str, hung: bool) -> String {
    if !hung {
        return name.to_string();
    }
    let trimmed = name.trim_end();
    if trimmed.is_empty() {
        return "(Not Responding)".to_string();
    }
    if trimmed.to_ascii_lowercase().ends_with("(not responding)") {
        return name.to_string();
    }
    format!("{name}{NOT_RESPONDING_SUFFIX}")
}

/// Slightly dim and desaturate `ink` toward `bg` so unresponsive window titles stand out visually.
pub fn dim_hung_ink(ink: Rgb, bg: Rgb) -> Rgb {
    let luma = 0.299 * f32::from(ink.0) + 0.587 * f32::from(ink.1) + 0.114 * f32::from(ink.2);
    let mix = |b: u8| (luma * 0.62 + f32::from(b) * 0.38).round().clamp(0.0, 255.0) as u8;
    (mix(bg.0), mix(bg.1), mix(bg.2))
}

/// Screen-aligned glass parameters included in [`TitleLook`] so moving a window or advancing a
/// live wallpaper frame automatically invalidates `c.painted` when glass is active, while staying
/// `None` (zero extra repaints) when glass is off or fullscreen-suspended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TitleGlassKey {
    pub screen_x: i32,
    pub screen_y: i32,
    pub blur_seq: u64,
    pub strength: u8,
    pub corner_r_milli: i32,
    pub border_px: i32,
    pub g2: bool,
    pub light: bool,
}

/// Everything that determines the pixels of one title strip. Equal looks are never repainted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleLook {
    pub w: i32,
    pub h: i32,
    pub text: String,
    pub active: bool,
    pub hung: bool,
    pub maximized: bool,
    pub buttons: Buttons,
    pub hover: Option<Button>,
    pub pressed: Option<Button>,
    pub icon: Option<Arc<Icon>>,
    /// Button side and style, part of the look so a change repaints.
    pub side: ButtonSide,
    pub style: ButtonStyle,
    pub align: TitleAlign,
    /// Scale of the monitor the frame is on: a move to another scale repaints.
    pub scale_pct: u16,
    /// Screen-aligned frosted glass state (`None` = opaque solid titlebar).
    pub glass: Option<TitleGlassKey>,
}

/// Draws title strips into a shared MIT-SHM scratch surface.
pub struct Renderer {
    surface: ShmSurface,
    glass_scratch: ShmSurface,
    corner_probe: ShmSurface,
    blur_reader: WallpaperBlurReader,
    text: Option<TextEngine>,
    pub palette: Palette,
    /// Session (legacy) metrics; each frame is drawn with the metrics of its own monitor.
    pub metrics: Metrics,
    /// Scale of the pointer-located overlays (snap bar, layouts flyout, power zones), set by the WM
    /// to the scale of the monitor they open on, right before they open or update.
    pub ui_scale: f32,
    depth: u8,
}

impl Renderer {
    pub fn new(conn: &RustConnection, depth: u8, metrics: Metrics) -> Self {
        Self {
            surface: ShmSurface::new_double_buffered(conn),
            glass_scratch: ShmSurface::new_offscreen(1, 1),
            corner_probe: ShmSurface::new_offscreen(1, 3),
            blur_reader: WallpaperBlurReader::new(),
            text: TextEngine::new(None),
            palette: Palette::current(false),
            ui_scale: metrics.scale,
            metrics,
            depth,
        }
    }

    /// Re-read the theme and apply active title overrides from the frames settings.
    pub fn reload_theme(&mut self, look: &FrameLook) {
        self.palette = Palette::for_look(look);
    }

    /// Re-read smoothing and the font family.
    pub fn reload_fonts(&mut self) {
        if let Some(t) = TextEngine::new(None) {
            self.text = Some(t);
        }
    }

    /// New session metrics. The glyph cache is keyed by physical pixel size, so frames of other
    /// scales keep theirs; only fonts that are no longer used at all are dropped.
    pub fn set_metrics(&mut self, metrics: Metrics) {
        self.metrics = metrics;
        self.ui_scale = metrics.scale;
        if let Some(t) = self.text.as_mut() {
            t.flush_cache();
        }
    }

    /// Whether scratch SHM surface is currently allocated.
    pub fn is_shm_allocated(&self) -> bool {
        self.surface.is_allocated()
    }

    /// Unmap the shared blurred wallpaper SHM when glass is disabled.
    pub fn unmap_glass(&mut self) {
        self.blur_reader.unmap();
    }

    /// Sample the exact top-left and top-right glass titlebar base colours (including active/inactive
    /// neutral tint, WITHOUT top-row Fresnel white glaze) so `ModernSettledAa` corner pieces blend
    /// their 1-px inner AA rim seamlessly into the straight vertical glass edge below `ly == patch - 1`.
    #[allow(clippy::too_many_arguments)]
    pub fn sample_glass_top_interiors(
        &mut self,
        outer: Rect,
        border: i32,
        active: bool,
        light: bool,
        strength: GlassStrength,
    ) -> Option<[Rgb; 2]> {
        sample_glass_top_interiors_with(
            &mut self.blur_reader,
            &mut self.corner_probe,
            outer,
            border,
            active,
            light,
            strength,
        )
    }

    /// Give the scratch pixels back while nothing is being redrawn.
    pub fn idle(&mut self, conn: &RustConnection) {
        if self.surface.is_allocated() {
            let _ = self.surface.sync_if_pending(conn);
            self.surface.release(conn);
        }
        if self.glass_scratch.width() > 1 || self.glass_scratch.height() > 1 {
            self.glass_scratch.ensure_size(conn, 1, 1);
        }
    }

    /// Render `look` with `metrics` (those of the frame's monitor) and make it the self-repainting
    /// background of `title`.
    pub fn paint(&mut self, conn: &RustConnection, title: Window, look: &TitleLook, metrics: &Metrics) -> Result<(), String> {
        // Grow in steps so an interactive resize does not reallocate shared memory every motion. Never
        // shrink here: the taller overlay (Snap flyout) shares the surface, and switching between the
        // two heights would reallocate it on every hover change; only the sub-rect is presented.
        let room = (look.w as u32).div_ceil(512) * 512;
        let (w, h) = (look.w.max(1) as u32, look.h.max(1) as u32);
        if self.surface.width() < w || self.surface.height() < h {
            let _ = self.surface.sync_if_pending(conn);
            self.surface.ensure_size(conn, room.max(self.surface.width()), h.max(self.surface.height()));
        } else {
            self.surface.sync_before_draw(conn)?;
        }
        if let Some(key) = look.glass {
            self.glass_scratch.ensure_size(conn, w, h);
            if !draw_glass(
                &mut self.surface,
                &mut self.glass_scratch,
                &mut self.blur_reader,
                self.text.as_mut(),
                &self.palette,
                metrics,
                look,
                key,
            ) {
                draw(&mut self.surface, self.text.as_mut(), &self.palette, metrics, look);
            }
        } else {
            draw(&mut self.surface, self.text.as_mut(), &self.palette, metrics, look);
        }

        let run = || -> Result<u32, Box<dyn std::error::Error>> {
            let pixmap = conn.generate_id()?;
            conn.create_pixmap(self.depth, pixmap, title, look.w as u16, look.h as u16)?;
            let gc = conn.generate_id()?;
            conn.create_gc(gc, pixmap, &CreateGCAux::new().graphics_exposures(0))?;
            self.surface.present_rect(conn, pixmap, gc, self.depth, 0, 0, look.w, look.h)?;
            conn.change_window_attributes(title, &ChangeWindowAttributesAux::new().background_pixmap(pixmap))?;
            conn.clear_area(false, title, 0, 0, 0, 0)?;
            conn.free_gc(gc)?;
            conn.free_pixmap(pixmap)?;
            Ok(pixmap)
        };
        let res = run().map(|_| ()).map_err(|e| format!("title paint: {e}"));
        self.surface.swap_buffers();
        res
    }

    /// Render an arbitrary overlay (`w` x `h` physical px) into the shared scratch surface and apply
    /// it as the self-repainting background pixmap of `win`.
    pub fn paint_overlay(
        &mut self,
        conn: &RustConnection,
        win: Window,
        w: i32,
        h: i32,
        draw_fn: impl FnOnce(&mut ShmSurface, Option<&mut TextEngine>),
    ) -> Result<(), String> {
        let uw = w.max(1) as u32;
        let uh = h.max(1) as u32;
        if self.surface.width() < uw || self.surface.height() < uh {
            let _ = self.surface.sync_if_pending(conn);
            self.surface.ensure_size(conn, uw.max(self.surface.width()), uh.max(self.surface.height()));
        } else {
            self.surface.sync_before_draw(conn)?;
        }
        draw_fn(&mut self.surface, self.text.as_mut());
        let run = || -> Result<u32, Box<dyn std::error::Error>> {
            let pixmap = conn.generate_id()?;
            conn.create_pixmap(self.depth, pixmap, win, uw as u16, uh as u16)?;
            let gc = conn.generate_id()?;
            conn.create_gc(gc, pixmap, &CreateGCAux::new().graphics_exposures(0))?;
            self.surface.present_rect(conn, pixmap, gc, self.depth, 0, 0, w.max(1), h.max(1))?;
            conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().background_pixmap(pixmap))?;
            conn.clear_area(false, win, 0, 0, 0, 0)?;
            conn.free_gc(gc)?;
            conn.free_pixmap(pixmap)?;
            Ok(pixmap)
        };
        let res = run().map(|_| ()).map_err(|e| format!("overlay paint: {e}"));
        self.surface.swap_buffers();
        res
    }
}

#[inline]
const fn glass_strength_from_u8(v: u8) -> GlassStrength {
    match v {
        0 => GlassStrength::Subtle,
        2 => GlassStrength::Frosted,
        _ => GlassStrength::Balanced,
    }
}

/// Apply a calm neutral dimming overlay (~24% opacity) to unfocused glass titlebars so active vs
/// inactive windows stay immediately distinguishable while preserving the blurred backdrop gradient.
fn apply_inactive_glass_dim(bgra: &mut [u8], light: bool) {
    const DIM_ALPHA: u32 = 62; // ~24.2% neutral opacity in 0..=256 fixed point
    const INV_ALPHA: u32 = 256 - DIM_ALPHA;
    let (tr, tg, tb) = if light { (242u32, 245u32, 250u32) } else { (24u32, 28u32, 36u32) };
    let (tb_m, tg_m, tr_m) = (tb * DIM_ALPHA + 128, tg * DIM_ALPHA + 128, tr * DIM_ALPHA + 128);
    for px in bgra.as_chunks_mut::<4>().0 {
        px[0] = ((px[0] as u32 * INV_ALPHA + tb_m) >> 8) as u8;
        px[1] = ((px[1] as u32 * INV_ALPHA + tg_m) >> 8) as u8;
        px[2] = ((px[2] as u32 * INV_ALPHA + tr_m) >> 8) as u8;
        px[3] = 255;
    }
}

#[inline]
fn blend_bgra_white(px: &mut [u8], alpha_255: u32) {
    if alpha_255 == 0 {
        return;
    }
    let a = alpha_255.min(255);
    let ia = 255 - a;
    let add = 255 * a + 127;
    px[0] = ((px[0] as u32 * ia + add) / 255) as u8;
    px[1] = ((px[1] as u32 * ia + add) / 255) as u8;
    px[2] = ((px[2] as u32 * ia + add) / 255) as u8;
    px[3] = 255;
}

fn sample_glass_top_interiors_with(
    blur_reader: &mut WallpaperBlurReader,
    corner_probe: &mut ShmSurface,
    outer: Rect,
    border: i32,
    active: bool,
    light: bool,
    strength: GlassStrength,
) -> Option<[Rgb; 2]> {
    if border <= 0 || outer.w <= 2 * border {
        return None;
    }
    let lx_pos = outer.x + border;
    let rx_pos = outer.x + outer.w - border - 1;
    let y_pos = outer.y + border;
    let mut out = [(0u8, 0u8, 0u8); 2];
    for (idx, sx) in [lx_pos, rx_pos].into_iter().enumerate() {
        if !blur_reader.sample_into_surface(corner_probe, sx, y_pos, light, strength) {
            return None;
        }
        if !active {
            apply_inactive_glass_dim(corner_probe.pixels_mut(), light);
        }
        let row_idx = corner_probe.height().saturating_sub(1).min(2) as usize;
        let off = row_idx * (corner_probe.width().max(1) as usize) * 4;
        let px = &corner_probe.pixels_mut()[off..off + 4];
        out[idx] = (px[2], px[1], px[0]);
    }
    Some(out)
}

/// Subtle 1 phys px top Fresnel specular highlight along the top edge and curved G2 top corners.
fn apply_title_top_fresnel(
    bgra: &mut [u8],
    stride: usize,
    tw: i32,
    th: i32,
    key: &TitleGlassKey,
    active: bool,
) {
    if tw <= 0 || th <= 0 {
        return;
    }
    let max_alpha: u32 = if key.light {
        if active { 196 } else { 80 }
    } else if active {
        68
    } else {
        26
    };
    if key.corner_r_milli <= 0 {
        for lx in 0..tw as usize {
            let o = lx * 4;
            blend_bgra_white(&mut bgra[o..o + 4], max_alpha);
        }
        return;
    }
    let rf = key.corner_r_milli as f32 / 1000.0;
    let outer_w = tw + 2 * key.border_px;
    let patch = corner_patch_side_for_f(rf, key.g2).min(outer_w / 2);
    let corner_w = (patch - key.border_px).clamp(0, tw / 2);
    let left_end = corner_w;
    let right_start = (tw - corner_w).max(left_end);
    for lx in left_end..right_start {
        let o = (lx as usize) * 4;
        blend_bgra_white(&mut bgra[o..o + 4], max_alpha);
    }
    let max_ly = (patch - key.border_px).clamp(0, th);
    let corner_span = (max_ly as f32).max(1.0);
    for ly in 0..max_ly {
        let row_off = (ly as usize) * stride;
        let fy = key.border_px + ly;
        let top_fade = (1.0 - (ly as f32 / corner_span)).clamp(0.0, 1.0);
        if top_fade <= 0.001 {
            continue;
        }
        for lx in (0..left_end).chain(right_start..tw) {
            let fx = key.border_px + lx;
            let ux = if lx < left_end { fx } else { outer_w - 1 - fx };
            let sd_outer = corner_sdf_for_f(ux as f32 + 0.5, fy as f32 + 0.5, rf, key.g2);
            let sd_inner = sd_outer + key.border_px as f32;
            if (-1.8..=0.6).contains(&sd_inner) {
                let rim_cov = ((0.5 - sd_inner).clamp(0.0, 1.0)
                    - (0.5 - (sd_inner + 1.0)).clamp(0.0, 1.0))
                    .clamp(0.0, 1.0);
                let a = (max_alpha as f32 * rim_cov * top_fade).round() as u32;
                if a > 0 {
                    let o = row_off + (lx as usize) * 4;
                    blend_bgra_white(&mut bgra[o..o + 4], a);
                }
            }
        }
    }
}

fn copy_bgra_rect_to_surface(src: &[u8], w: u32, h: u32, dst: &mut ShmSurface) {
    let dw = dst.width();
    let dh = dst.height();
    let copy_w = w.min(dw) as usize;
    let copy_h = h.min(dh) as usize;
    let src_stride = (w as usize) * 4;
    let dst_stride = (dw as usize) * 4;
    let row_bytes = copy_w * 4;
    let dst_buf = dst.pixels_mut();
    for y in 0..copy_h {
        let s_off = y * src_stride;
        let d_off = y * dst_stride;
        dst_buf[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
    }
}

fn glass_ink_and_approx_bg(p: &Palette, active: bool, light: bool) -> (Rgb, Rgb) {
    if light {
        let approx = (242, 245, 250);
        let ink = if active {
            if theme::contrast_ratio_rgb(p.text_active, approx) >= 7.0 {
                p.text_active
            } else {
                (18, 22, 30)
            }
        } else {
            (88, 96, 110)
        };
        (ink, approx)
    } else {
        let approx = if active { (18, 22, 30) } else { (22, 26, 34) };
        let ink = if active {
            if theme::contrast_ratio_rgb(p.text_active, approx) >= 7.0 {
                p.text_active
            } else {
                (255, 255, 255)
            }
        } else {
            (196, 206, 220)
        };
        (ink, approx)
    }
}

/// Draw screen-aligned frosted glass titlebar pixels into `s` using `reader`. Returns `false` if
/// `wallpaper-blur.shm` is unavailable so caller falls back cleanly to solid [`draw`].
#[allow(clippy::too_many_arguments)]
pub fn draw_glass(
    s: &mut ShmSurface,
    glass_scratch: &mut ShmSurface,
    reader: &mut WallpaperBlurReader,
    text: Option<&mut TextEngine>,
    p: &Palette,
    m: &Metrics,
    look: &TitleLook,
    key: TitleGlassKey,
) -> bool {
    let w = look.w.max(1) as u32;
    let h = look.h.max(1) as u32;
    if glass_scratch.width() != w || glass_scratch.height() != h {
        return false;
    }
    let strength = glass_strength_from_u8(key.strength);
    if !reader.sample_into_surface(glass_scratch, key.screen_x, key.screen_y, key.light, strength) {
        return false;
    }
    if !look.active {
        apply_inactive_glass_dim(glass_scratch.pixels_mut(), key.light);
    }
    apply_title_top_fresnel(
        glass_scratch.pixels_mut(),
        (w as usize) * 4,
        look.w,
        look.h,
        &key,
        look.active,
    );
    copy_bgra_rect_to_surface(glass_scratch.pixels(), w, h, s);
    let (ink, approx_bg) = glass_ink_and_approx_bg(p, look.active, key.light);
    draw_title_foreground(s, text, p, m, look, approx_bg, ink, Some(key.light));
    true
}

/// Pure drawing part, independent of any X connection.
fn draw(s: &mut ShmSurface, text: Option<&mut TextEngine>, p: &Palette, m: &Metrics, look: &TitleLook) {
    let (bg, ink) = if look.active {
        (p.title_active, p.text_active)
    } else {
        (p.title_inactive, p.text_inactive)
    };
    s.fill_rect(0, 0, look.w, look.h, bg);
    draw_title_foreground(s, text, p, m, look, bg, ink, None);
}

#[allow(clippy::too_many_arguments)]
fn draw_title_foreground(
    s: &mut ShmSurface,
    text: Option<&mut TextEngine>,
    p: &Palette,
    m: &Metrics,
    look: &TitleLook,
    bg: Rgb,
    ink: Rgb,
    glass_light: Option<bool>,
) {
    // Room left between the buttons: [left, right).
    let (mut left, mut right) = (0, look.w);
    match m.style {
        ButtonStyle::Classic => draw_classic_buttons(s, p, m, look, ink, glass_light),
        ButtonStyle::Modern => draw_pill_buttons(s, p, m, look, bg, ink, glass_light),
        ButtonStyle::Dots => draw_dot_buttons(s, m, look, bg, glass_light),
    }
    match m.side {
        ButtonSide::Right => right -= m.buttons_span(look.buttons),
        ButtonSide::Left => left += m.buttons_span(look.buttons),
    }

    let pad = (TITLE_PAD_LPX * m.scale).round() as i32;
    left += pad;
    if let Some(icon) = look.icon.as_ref().filter(|i| left + i.side as i32 <= right) {
        let side = icon.side;
        // Already scaled, so this only blends.
        s.blit_bgra_scaled(&icon.bgra, side, side, left, (look.h - side as i32) / 2, side, side, true);
        left += side as i32 + pad * 3 / 4;
    }

    let Some(engine) = text else { return };
    let max_w = right - pad - left;
    if max_w <= 0 || look.text.is_empty() {
        return;
    }
    let shown = engine.elide_right(&look.text, max_w, TITLE_FONT_LPX, m.scale, FontRole::UiRegular);
    let (asc, desc, _) = engine.line_metrics(TITLE_FONT_LPX, m.scale, FontRole::UiRegular);
    let baseline = (look.h - (asc + desc.abs())) / 2 + asc;
    let title_ink = if look.hung { dim_hung_ink(ink, bg) } else { ink };
    let x = match look.align {
        TitleAlign::Left => left,
        align => {
            let tw = engine.measure_width(&shown, TITLE_FONT_LPX, m.scale, FontRole::UiRegular);
            title_x(align, left, right - pad, look.w, tw)
        }
    };
    s.draw_text(engine, x, baseline, right - pad, &shown, TITLE_FONT_LPX, m.scale, FontRole::UiRegular, title_ink);
}

fn blend_rect_rgba(s: &mut ShmSurface, rx: i32, ry: i32, rw: i32, rh: i32, col: (u8, u8, u8, u8)) {
    if rw <= 0 || rh <= 0 || col.3 == 0 {
        return;
    }
    let (sw, sh) = (s.width() as i32, s.height() as i32);
    let x0 = rx.max(0);
    let y0 = ry.max(0);
    let x1 = (rx + rw).min(sw);
    let y1 = (ry + rh).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let a = u32::from(col.3);
    let ia = 255 - a;
    let stride = sw as usize;
    let buf = s.pixels_mut();
    for y in y0..y1 {
        let row = (y as usize) * stride;
        for x in x0..x1 {
            let o = (row + (x as usize)) * 4;
            buf[o] = ((u32::from(col.2) * a + u32::from(buf[o]) * ia + 127) / 255) as u8;
            buf[o + 1] = ((u32::from(col.1) * a + u32::from(buf[o + 1]) * ia + 127) / 255) as u8;
            buf[o + 2] = ((u32::from(col.0) * a + u32::from(buf[o + 2]) * ia + 127) / 255) as u8;
            buf[o + 3] = 255;
        }
    }
}

/// The classic buttons: full-height cells, sharp glyphs.
fn draw_classic_buttons(
    s: &mut ShmSurface,
    p: &Palette,
    m: &Metrics,
    look: &TitleLook,
    ink: Rgb,
    glass_light: Option<bool>,
) {
    for (i, b) in look.buttons.list(m.side).enumerate() {
        let x = m.cell_x(i as i32, look.w);
        let (hot, down) = (look.hover == Some(b), look.pressed == Some(b));
        let glyph_ink = if let Some(light) = glass_light {
            let fill_rgba = match (b, hot, down) {
                (Button::Close, true, true) => Some((CLOSE_PRESSED.0, CLOSE_PRESSED.1, CLOSE_PRESSED.2, 235)),
                (Button::Close, true, false) => Some((CLOSE_HOVER.0, CLOSE_HOVER.1, CLOSE_HOVER.2, 215)),
                (_, true, true) => Some(glass::glass_pressed_pill_rgba(light, p.accent)),
                (_, true, false) => Some(glass::glass_hover_pill_rgba(light, p.accent)),
                _ => None,
            };
            if let Some(c) = fill_rgba {
                blend_rect_rgba(s, x, 0, m.button_w, look.h, c);
            }
            if b == Button::Close && fill_rgba.is_some() {
                (0xff, 0xff, 0xff)
            } else {
                ink
            }
        } else {
            let fill = match (b, hot, down) {
                (Button::Close, true, true) => Some(CLOSE_PRESSED),
                (Button::Close, true, false) => Some(CLOSE_HOVER),
                (_, true, true) => Some(p.pressed),
                (_, true, false) => Some(p.hover),
                _ => None,
            };
            if let Some(c) = fill {
                s.fill_rect(x, 0, m.button_w, look.h, c);
            }
            match (b, fill) {
                (Button::Close, Some(_)) => (0xff, 0xff, 0xff),
                (_, Some(f)) => {
                    if theme::contrast_ratio_rgb(p.text_active, f) >= 4.5 {
                        p.text_active
                    } else {
                        theme::contrast_ink(f)
                    }
                }
                _ => ink,
            }
        };
        draw_glyph(s, b, look.maximized, x, m, look.h, glyph_ink);
    }
}

/// True for title bars light enough to want dark-on-light accents.
fn is_light(c: Rgb) -> bool {
    0.299 * f32::from(c.0) + 0.587 * f32::from(c.1) + 0.114 * f32::from(c.2) >= 140.0
}

/// Pill rectangle `(x, y, w, h)` of cell `index` in a title strip.
pub fn pill_rect(m: &Metrics, index: i32, strip_w: i32, strip_h: i32) -> (i32, i32, i32, i32) {
    let gap = (PILL_GAP_LPX * m.scale).round() as i32;
    let x = m.cell_x(index, strip_w) + gap / 2;
    let w = m.cell - gap;
    let h = ((PILL_H_LPX * m.scale).round() as i32).min(strip_h - 2 * m.border.max(1)).max(1);
    (x, (strip_h - h) / 2, w, h)
}

/// Modern pills: rounded hover / press fills inset from the edges, smooth glyphs.
fn draw_pill_buttons(
    s: &mut ShmSurface,
    p: &Palette,
    m: &Metrics,
    look: &TitleLook,
    bg: Rgb,
    ink: Rgb,
    glass_light: Option<bool>,
) {
    let light = glass_light.unwrap_or_else(|| is_light(bg));
    let hover = if light { PILL_HOVER_LIGHT } else { PILL_HOVER_DARK };
    let pressed = mix_rgb(hover, if light { (0, 0, 0) } else { (0xff, 0xff, 0xff) }, 0.12);
    let radius = PILL_RADIUS_LPX * m.scale;
    for (i, b) in look.buttons.list(m.side).enumerate() {
        let (x, y, w, h) = pill_rect(m, i as i32, look.w, look.h);
        let (hot, down) = (look.hover == Some(b), look.pressed == Some(b));
        let (cx, cy) = (x as f32 + w as f32 / 2.0, y as f32 + h as f32 / 2.0);
        let (hw, hh) = (w as f32 / 2.0, h as f32 / 2.0);
        let (glyph_ink, under) = if let Some(gl) = glass_light {
            let fill_rgba = match (b, hot, down) {
                (Button::Close, true, true) => Some((PILL_CLOSE_PRESSED.0, PILL_CLOSE_PRESSED.1, PILL_CLOSE_PRESSED.2, 235)),
                (Button::Close, true, false) => Some((PILL_CLOSE_HOVER.0, PILL_CLOSE_HOVER.1, PILL_CLOSE_HOVER.2, 220)),
                (_, true, true) => Some(glass::glass_pressed_pill_rgba(gl, p.accent)),
                (_, true, false) => Some(glass::glass_hover_pill_rgba(gl, p.accent)),
                _ => None,
            };
            if let Some(c) = fill_rgba {
                paint_sdf_rgba(s, (x, y, w, h), c, |px, py| sdf_squircle(px - cx, py - cy, hw, hh, radius, CORNER_EXPONENT));
            }
            let gi = if b == Button::Close && fill_rgba.is_some() {
                (0xff, 0xff, 0xff)
            } else {
                ink
            };
            (gi, bg)
        } else {
            let fill = match (b, hot, down) {
                (Button::Close, true, true) => Some(PILL_CLOSE_PRESSED),
                (Button::Close, true, false) => Some(PILL_CLOSE_HOVER),
                (_, true, true) => Some(pressed),
                (_, true, false) => Some(hover),
                _ => None,
            };
            if let Some(c) = fill {
                paint_sdf(s, (x, y, w, h), c, |px, py| sdf_squircle(px - cx, py - cy, hw, hh, radius, CORNER_EXPONENT));
            }
            let gi = match (b, fill) {
                (Button::Close, Some(_)) => (0xff, 0xff, 0xff),
                (_, Some(f)) => {
                    if theme::contrast_ratio_rgb(p.text_active, f) >= 4.5 {
                        p.text_active
                    } else {
                        theme::contrast_ink(f)
                    }
                }
                _ => ink,
            };
            (gi, fill.unwrap_or(bg))
        };
        let gcx = x as f32 + w as f32 / 2.0;
        let gcy = look.h as f32 / 2.0;
        draw_smooth_glyph(s, b, look.maximized, (gcx, gcy), GLYPH_LPX * m.scale, m.scale, glyph_ink, under);
    }
}

/// Dot `(centre x, centre y, radius)` of cell `index` in a title strip.
pub fn dot_circle(m: &Metrics, index: i32, strip_w: i32, strip_h: i32) -> (f32, f32, f32) {
    let x = m.cell_x(index, strip_w) as f32 + m.cell as f32 / 2.0;
    (x, strip_h as f32 / 2.0, (DOT_LPX * m.scale).round() / 2.0)
}

/// Colour of a dot: its own colour on an active window or while the pointer is on the group, the
/// muted slate of a background window otherwise.
pub fn dot_color(b: Button, active: bool, group_hot: bool, bg: Rgb) -> Rgb {
    if !active && !group_hot {
        return if is_light(bg) { DOT_MUTED_LIGHT } else { DOT_MUTED_DARK };
    }
    match b {
        Button::Close => DOT_CLOSE,
        Button::Minimize => DOT_MINIMIZE,
        Button::Maximize => DOT_MAXIMIZE,
    }
}

/// Colour dots: crisp circles; the hovered one glows, glyphs show while the pointer is on the group.
fn draw_dot_buttons(s: &mut ShmSurface, m: &Metrics, look: &TitleLook, bg: Rgb, glass_light: Option<bool>) {
    let group_hot = look.hover.is_some() || look.pressed.is_some();
    let effective_bg = match glass_light {
        Some(true) => (240, 244, 248),
        Some(false) => (18, 22, 30),
        None => bg,
    };
    for (i, b) in look.buttons.list(m.side).enumerate() {
        let (cx, cy, r) = dot_circle(m, i as i32, look.w, look.h);
        let (hot, down) = (look.hover == Some(b), look.pressed == Some(b));
        let base = dot_color(b, look.active, group_hot, effective_bg);
        let fill = match (hot, down) {
            (_, true) => mix_rgb(base, (0, 0, 0), 0.18),
            (true, false) => mix_rgb(base, (0xff, 0xff, 0xff), 0.16),
            _ => base,
        };
        let reach = (r + 3.0 * m.scale).ceil() as i32;
        let bounds = (cx as i32 - reach, cy as i32 - reach, 2 * reach + 1, 2 * reach + 1);
        if hot && !down {
            let glow = 2.0 * m.scale;
            if glass_light.is_some() {
                paint_sdf_rgba(s, bounds, (base.0, base.1, base.2, 90), |px, py| sdf_circle(px, py, cx, cy, r + glow));
            } else {
                let halo = mix_rgb(bg, base, 0.35);
                paint_sdf(s, bounds, halo, |px, py| sdf_circle(px, py, cx, cy, r + glow));
            }
        }
        paint_sdf(s, bounds, fill, |px, py| sdf_circle(px, py, cx, cy, r));
        if group_hot {
            let glyph = mix_rgb(fill, (0x1a, 0x0a, 0x08), 0.72);
            let size = r * 1.05;
            if b == Button::Maximize {
                // A plus inside the green dot.
                let (h, t) = (size / 2.0, (0.75 * m.scale).max(1.0));
                let (a1, a2) = ((cx - h, cy), (cx + h, cy));
                let (b1, b2) = ((cx, cy - h), (cx, cy + h));
                paint_sdf(s, bounds, glyph, |x, y| dist_segment(x, y, a1, a2).min(dist_segment(x, y, b1, b2)) - t / 2.0);
            } else {
                draw_smooth_glyph(s, b, false, (cx, cy), size, m.scale * 0.75, glyph, fill);
            }
        }
    }
}

/// Signed distance from `(x, y)` (relative to the centre) to a `2hw` x `2hh` rectangle with
/// corner radius `r`: negative inside.
fn sdf_round_rect(x: f32, y: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let r = r.min(hw).min(hh).max(0.0);
    let qx = x.abs() - (hw - r);
    let qy = y.abs() - (hh - r);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - r
}

/// Signed distance from `(x, y)` (relative to the centre) to a `2hw` x `2hh` box whose corners are
/// superellipse arcs of radius `r` and exponent `n` (negative inside). `n = 2` is [`sdf_round_rect`]
/// exactly, `r <= 0` the sharp box. For `n > 2` the corner distance is first-order corrected by the
/// norm's gradient, so it is exact on the curve and straight edges and sub-pixel across the AA rim.
/// Mirrors `nfua_ui::math_ui::sdf_squircle_box`.
fn sdf_squircle(x: f32, y: f32, hw: f32, hh: f32, r: f32, n: f32) -> f32 {
    let r = r.min(hw).min(hh).max(0.0);
    if r <= 0.0 || n == 2.0 {
        return sdf_round_rect(x, y, hw, hh, r);
    }
    let qx = x.abs() - (hw - r);
    let qy = y.abs() - (hh - r);
    if qx <= 0.0 || qy <= 0.0 {
        return qx.max(qy) - r;
    }
    let norm = if n == 4.0 {
        let (a, b) = (qx * qx, qy * qy);
        (a * a + b * b).sqrt().sqrt()
    } else {
        (qx.powf(n) + qy.powf(n)).powf(1.0 / n)
    };
    let (u, v) = (qx / norm, qy / norm);
    let g = u.powf(n - 1.0).hypot(v.powf(n - 1.0)).max(1e-6);
    let w = (norm / r).min(1.0);
    (norm - r) / (1.0 + (g - 1.0) * w)
}

/// Signed distance from `(px, py)` to the circle of radius `r` around `(cx, cy)`.
fn sdf_circle(px: f32, py: f32, cx: f32, cy: f32, r: f32) -> f32 {
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - r
}

/// Pixel coverage of a shape whose signed distance at the pixel centre is `dist`: 1 inside, 0 outside,
/// linear across the one-pixel rim (crisp at every scale, never soft).
#[inline]
pub fn aa_coverage(dist: f32) -> f32 {
    (0.5 - dist).clamp(0.0, 1.0)
}

/// Distance from `(px, py)` to the segment `a`-`b`.
fn dist_segment(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 { (((px - a.0) * dx + (py - a.1) * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
    ((px - a.0 - t * dx).powi(2) + (py - a.1 - t * dy).powi(2)).sqrt()
}

fn paint_sdf_rgba(
    s: &mut ShmSurface,
    bounds: (i32, i32, i32, i32),
    rgba: (u8, u8, u8, u8),
    sdf: impl Fn(f32, f32) -> f32,
) {
    if rgba.3 == 0 {
        return;
    }
    let (sw, sh) = (s.width() as i32, s.height() as i32);
    let (x0, y0) = (bounds.0.max(0), bounds.1.max(0));
    let (x1, y1) = ((bounds.0 + bounds.2).min(sw), (bounds.1 + bounds.3).min(sh));
    let stride = sw as usize;
    let buf = s.pixels_mut();
    let max_a = f32::from(rgba.3) / 255.0;
    for y in y0..y1 {
        for x in x0..x1 {
            let cov = aa_coverage(sdf(x as f32 + 0.5, y as f32 + 0.5)) * max_a;
            if cov <= 0.002 {
                continue;
            }
            let o = (y as usize * stride + x as usize) * 4;
            let mix = |dst: u8, src: u8| (f32::from(dst) + (f32::from(src) - f32::from(dst)) * cov).round() as u8;
            buf[o] = mix(buf[o], rgba.2);
            buf[o + 1] = mix(buf[o + 1], rgba.1);
            buf[o + 2] = mix(buf[o + 2], rgba.0);
            buf[o + 3] = 255;
        }
    }
}

/// Blend `rgb` over the pixels of `bounds` by the coverage of the shape `sdf` describes (signed
/// distance at a pixel centre, negative inside): fully inside pixels get exactly `rgb`, the one-pixel
/// rim in between is blended, so curves stay smooth without going soft.
fn paint_sdf(s: &mut ShmSurface, bounds: (i32, i32, i32, i32), rgb: Rgb, sdf: impl Fn(f32, f32) -> f32) {
    paint_sdf_rgba(s, bounds, (rgb.0, rgb.1, rgb.2, 255), sdf);
}

/// Smooth glyph of `size` px centred on `c`: a dash, a rounded square (two for restore) or a cross.
/// `under` is kept for API compatibility; restore occlusion uses pure SDF clipping so glass backgrounds
/// stay 100% transparent inside the front square.
#[allow(clippy::too_many_arguments)]
fn draw_smooth_glyph(s: &mut ShmSurface, b: Button, restore: bool, c: (f32, f32), size: f32, scale: f32, ink: Rgb, _under: Rgb) {
    let t = (1.0 * scale).max(1.0);
    let half = size / 2.0;
    let reach = (half + t + 2.0).ceil() as i32;
    let bounds = (c.0 as i32 - reach, c.1 as i32 - reach, 2 * reach + 1, 2 * reach + 1);
    let r = 1.5 * scale;
    match b {
        Button::Minimize => {
            let (a, e) = ((c.0 - half, c.1), (c.0 + half, c.1));
            paint_sdf(s, bounds, ink, |x, y| dist_segment(x, y, a, e) - t / 2.0);
        }
        Button::Maximize if restore => {
            let off = 2.0 * scale;
            let side = size - off;
            let hs = side / 2.0;
            // Back square top-right occluded cleanly against front square interior, front square over it.
            let (bx, by) = (c.0 - half + off + hs, c.1 - half + hs);
            let (fx, fy) = (c.0 - half + hs, c.1 - half + off + hs);
            paint_sdf(s, bounds, ink, |x, y| {
                let back = sdf_round_rect(x - bx, y - by, hs, hs, r).abs() - t / 2.0;
                let front_mask = sdf_round_rect(x - fx, y - fy, hs, hs, r) + t / 2.0;
                back.max(-front_mask)
            });
            paint_sdf(s, bounds, ink, |x, y| sdf_round_rect(x - fx, y - fy, hs, hs, r).abs() - t / 2.0);
        }
        Button::Maximize => {
            let hs = half - t / 2.0;
            paint_sdf(s, bounds, ink, |x, y| sdf_round_rect(x - c.0, y - c.1, hs, hs, r).abs() - t / 2.0);
        }
        Button::Close => {
            let k = half * 0.92;
            let (a1, a2) = ((c.0 - k, c.1 - k), (c.0 + k, c.1 + k));
            let (b1, b2) = ((c.0 + k, c.1 - k), (c.0 - k, c.1 + k));
            paint_sdf(s, bounds, ink, |x, y| dist_segment(x, y, a1, a2).min(dist_segment(x, y, b1, b2)) - t / 2.0);
        }
    }
}

/// Start of a `text_w` wide title in the free room `[left, right)` of a `strip_w` wide title bar.
/// Centred on the whole bar when it fits there, else in the free room; never outside it.
pub fn title_x(align: TitleAlign, left: i32, right: i32, strip_w: i32, text_w: i32) -> i32 {
    let room = (right - left).max(0);
    let x = match align {
        TitleAlign::Left => left,
        TitleAlign::Right => right - text_w,
        TitleAlign::Center => {
            let on_bar = (strip_w - text_w) / 2;
            if on_bar >= left && on_bar + text_w <= right { on_bar } else { left + (room - text_w) / 2 }
        }
    };
    x.clamp(left, (right - text_w).max(left))
}

fn draw_glyph(s: &mut ShmSurface, b: Button, restore: bool, cell_x: i32, m: &Metrics, h: i32, ink: Rgb) {
    let g = (GLYPH_LPX * m.scale).round() as i32;
    let t = m.border;
    let (x, y) = (cell_x + (m.button_w - g) / 2, (h - g) / 2);
    match b {
        Button::Minimize => s.fill_rect(x, y + g / 2, g, t, ink),
        Button::Maximize if restore => {
            let off = (2.0 * m.scale).round() as i32;
            let side = g - off;
            // Front window bottom-left, the visible L of the back window top-right.
            s.stroke_rect(x, y + off, side, side, t, ink);
            s.fill_rect(x + off, y, side, t, ink);
            s.fill_rect(x + g - t, y, t, side, ink);
            s.fill_rect(x + off, y, t, off, ink);
            s.fill_rect(x + side, y + side - t, off, t, ink);
        }
        Button::Maximize => s.stroke_rect(x, y, g, g, t, ink),
        Button::Close => s.draw_x_mark(x, y, g, g, 0, t, ink),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Buttons = Buttons { minimize: true, maximize: true };

    fn m2() -> Metrics {
        Metrics::new(2.0, 31)
    }

    fn look(w: i32) -> TitleLook {
        TitleLook {
            w, h: 60, text: "Window title — Вікно".into(), active: true, hung: false, maximized: false,
            buttons: ALL, hover: None, pressed: None, icon: None,
            side: ButtonSide::Right, style: ButtonStyle::Classic, align: TitleAlign::Left, scale_pct: 200,
            glass: None,
        }
    }

    fn at(s: &ShmSurface, x: i32, y: i32) -> Rgb {
        let o = ((y as u32 * s.width() + x as u32) * 4) as usize;
        let p = s.pixels();
        (p[o + 2], p[o + 1], p[o])
    }

    #[test]
    fn title_paints_never_shrink_the_surface_the_overlay_grew() {
        let src = include_str!("frame.rs");
        let paint = src.split("pub fn paint(&mut self, conn: &RustConnection, title: Window").nth(1).unwrap();
        let paint = &paint[..paint.find("draw(&mut self.surface").unwrap()];
        assert!(paint.contains("self.surface.height() < h"), "grow only, never ping-pong with the overlay");
        assert!(!paint.contains("self.surface.height() != "));
        assert!(paint.contains("h.max(self.surface.height())"));
    }

    #[test]
    fn the_edge_magnet_reaches_the_same_logical_distance_at_every_scale() {
        let reach = |scale| Metrics::new(scale, 31).px(12);
        assert_eq!([1.0, 1.25, 1.5, 2.0, 3.0].map(reach), [12, 15, 18, 24, 36]);
        assert_eq!([1.0, 2.0].map(|s| Metrics::new(s, 31).px(0)), [0, 0], "off stays off");
        let wa = Rect::new(0, 0, 3840, 2080);
        let x = |scale, x| crate::snap::Magnet::default().pull(Rect::new(x, 300, 800, 600), &[wa], reach(scale));
        assert_eq!([x(1.0, 12), x(1.0, 13), x(1.0, -13)], [0, 13, -13]);
        assert_eq!([x(2.0, 13), x(2.0, 24), x(2.0, 25), x(2.0, -24), x(2.0, -25)], [0, 0, 25, 0, -25]);
    }

    #[test]
    fn metrics_at_200_and_100_percent() {
        let m = m2();
        assert_eq!((m.border, m.title, m.button_w), (2, 62, 92));
        assert_eq!(m.extents(true, false), Extents { left: 2, right: 2, top: 62, bottom: 2 });
        assert_eq!(m.extents(true, true), Extents { left: 0, right: 0, top: 62, bottom: 0 });
        assert_eq!(m.extents(false, false), Extents::NONE);
        assert_eq!(m.title_rect(800, m.extents(true, false)), (2, 2, 796, 60));
        assert_eq!(m.title_rect(800, m.extents(true, true)), (0, 0, 800, 62));
        let m1 = Metrics::new(1.0, 31);
        assert_eq!((m1.border, m1.title, m1.button_w), (1, 31, 46));
    }

    #[test]
    fn hit_regions() {
        let m = m2();
        let e = m.extents(true, false);
        let hit = |x, y| m.hit(x, y, (800, 600), e, ALL, true);
        let edge = |l, r, t, b| Hit::Edge(ResizeEdges::new(l, r, t, b));
        assert_eq!(hit(300, 30), Hit::Title);
        assert_eq!(hit(300, 300), Hit::None);
        assert_eq!(hit(790, 30), Hit::Button(Button::Close));
        assert_eq!(hit(798 - 92 - 1, 30), Hit::Button(Button::Maximize));
        assert_eq!(hit(798 - 2 * 92 - 1, 30), Hit::Button(Button::Minimize));
        assert_eq!(hit(798 - 3 * 92 - 1, 30), Hit::Title);
        assert_eq!(hit(0, 300), edge(true, false, false, false));
        assert_eq!(hit(799, 300), edge(false, true, false, false));
        assert_eq!(hit(400, 599), edge(false, false, false, true));
        assert_eq!(hit(400, 3), edge(false, false, true, false));
        assert_eq!(hit(0, 0), edge(true, false, true, false));
        assert_eq!(hit(799, 0), edge(false, true, true, false));
        assert_eq!(hit(0, 595), edge(true, false, false, true));
        assert_eq!(hit(790, 599), edge(false, true, false, true));
        assert_eq!(hit(780, 3), Hit::Button(Button::Close), "grip strip does not eat the buttons");
        assert_eq!(hit(800, 10), Hit::None);
        // Fixed-size windows have no resize edges, maximized ones none either.
        assert_eq!(m.hit(400, 3, (800, 600), e, ALL, false), Hit::Title);
        let max = m.extents(true, true);
        assert_eq!(m.hit(799, 0, (800, 600), max, ALL, true), Hit::Button(Button::Close));
        assert_eq!(m.hit(0, 0, (800, 600), max, ALL, true), Hit::Title);
        // Without maximize the minimize button moves next to close.
        let no_max = Buttons { minimize: true, maximize: false };
        assert_eq!(m.hit(798 - 92 - 1, 30, (800, 600), e, no_max, true), Hit::Button(Button::Minimize));
    }

    fn left(m: Metrics) -> Metrics {
        m.with_look(ButtonSide::Left, 0)
    }

    #[test]
    fn left_buttons_hit_close_minimize_maximize_from_the_left_end() {
        let m = left(m2());
        let e = m.extents(true, false);
        let hit = |x, y| m.hit(x, y, (800, 600), e, ALL, true);
        let edge = |l, r, t, b| Hit::Edge(ResizeEdges::new(l, r, t, b));
        // The title strip starts after the 2 px border; each button is 92 px wide.
        assert_eq!(hit(2 + 10, 30), Hit::Button(Button::Close));
        assert_eq!(hit(2 + 91, 30), Hit::Button(Button::Close), "last pixel of close");
        assert_eq!(hit(2 + 92, 30), Hit::Button(Button::Minimize), "first pixel of minimize");
        assert_eq!(hit(2 + 2 * 92 - 1, 30), Hit::Button(Button::Minimize));
        assert_eq!(hit(2 + 2 * 92, 30), Hit::Button(Button::Maximize));
        assert_eq!(hit(2 + 3 * 92 - 1, 30), Hit::Button(Button::Maximize));
        assert_eq!(hit(2 + 3 * 92, 30), Hit::Title, "the title follows the buttons");
        assert_eq!(hit(790, 30), Hit::Title, "nothing at the right end any more");
        assert_eq!(hit(20, 3), Hit::Button(Button::Close), "grip strip does not eat the buttons");
        // Borders and corners are the same on both sides.
        assert_eq!(hit(0, 300), edge(true, false, false, false));
        assert_eq!(hit(799, 300), edge(false, true, false, false));
        assert_eq!(hit(0, 0), edge(true, false, true, false));
        assert_eq!(hit(799, 0), edge(false, true, true, false));
        assert_eq!(hit(400, 3), edge(false, false, true, false));
        // Maximized: no borders, the buttons start at the very left pixel.
        let max = m.extents(true, true);
        assert_eq!(m.hit(0, 0, (800, 600), max, ALL, true), Hit::Button(Button::Close));
        assert_eq!(m.hit(92, 10, (800, 600), max, ALL, true), Hit::Button(Button::Minimize));
        assert_eq!(m.hit(799, 0, (800, 600), max, ALL, true), Hit::Title);
        // Without maximize only close and minimize show.
        let no_max = Buttons { minimize: true, maximize: false };
        assert_eq!(m.hit(2 + 2 * 92, 30, (800, 600), e, no_max, true), Hit::Title);
        let close_only = Buttons { minimize: false, maximize: false };
        assert_eq!(m.hit(2 + 92, 30, (800, 600), e, close_only, true), Hit::Title);
        assert_eq!((ALL.count(), no_max.count(), close_only.count()), (3, 2, 1));
    }

    #[test]
    fn every_title_pixel_hits_the_button_drawn_under_it_on_both_sides() {
        for side in [ButtonSide::Right, ButtonSide::Left] {
            let m = m2().with_look(side, 0);
            let e = m.extents(true, false);
            let (tx, ty, tw, th) = m.title_rect(800, e);
            for b in [Button::Minimize, Button::Maximize, Button::Close] {
                let mut s = ShmSurface::new_offscreen(tw as u32, th as u32);
                let p = Palette::DARK;
                draw(&mut s, None, &p, &m, &TitleLook { w: tw, h: th, hover: Some(b), side, ..look(tw) });
                for x in 0..tw {
                    let painted = at(&s, x, th - 1) == p.hover || at(&s, x, th - 1) == CLOSE_HOVER;
                    let hit = m.hit(tx + x, ty + th - 1, (800, 600), e, ALL, false);
                    assert_eq!(painted, hit == Hit::Button(b), "{side:?} {b:?} at title x {x}");
                }
            }
        }
    }

    #[test]
    fn right_buttons_stay_pixel_identical() {
        // The order the right side always had, drawn where it always was.
        assert_eq!(ALL.list(ButtonSide::Right).collect::<Vec<_>>(), [Button::Close, Button::Maximize, Button::Minimize]);
        assert_eq!(ALL.list(ButtonSide::Left).collect::<Vec<_>>(), [Button::Close, Button::Minimize, Button::Maximize]);
        assert_eq!(m2(), m2().with_look(ButtonSide::Right, 0), "the default look changes nothing");
        let (m, p) = (m2(), Palette::DARK);
        let mut s = ShmSurface::new_offscreen(800, 60);
        draw(&mut s, None, &p, &m, &TitleLook { hover: Some(Button::Close), ..look(800) });
        assert_eq!(at(&s, 800 - 92, 30), CLOSE_HOVER);
        assert_eq!(at(&s, 800 - 93, 30), p.title_active);
    }

    #[test]
    fn left_buttons_draw_close_red_at_the_left_and_move_the_icon_after_them() {
        let (m, p) = (left(m2()), Palette::DARK);
        let icon = Icon::from_argb(1, 1, &[0xff11_22cc], 32).unwrap();
        let mut s = ShmSurface::new_offscreen(800, 60);
        let l = TitleLook { hover: Some(Button::Close), icon: Some(Arc::new(icon)), side: ButtonSide::Left, ..look(800) };
        draw(&mut s, None, &p, &m, &l);
        assert_eq!((at(&s, 0, 0), at(&s, 91, 59)), (CLOSE_HOVER, CLOSE_HOVER));
        assert_eq!(at(&s, 92, 0), p.title_active, "minimize is not lit");
        assert_eq!(at(&s, 799, 0), p.title_active, "nothing at the right end");
        // Icon at 3 buttons + 16 px pad.
        let x0 = 3 * 92 + 16;
        assert_eq!((at(&s, x0, 14), at(&s, x0 + 31, 45)), ((0x11, 0x22, 0xcc), (0x11, 0x22, 0xcc)));
        assert_eq!(at(&s, x0 - 1, 30), p.title_active);
    }

    #[test]
    fn left_button_titles_never_overlap_the_buttons() {
        let Some(mut t) = TextEngine::new(None) else { return };
        let (m, p) = (left(m2()), Palette::DARK);
        let mut s = ShmSurface::new_offscreen(500, 60);
        let l = TitleLook { text: "W".repeat(400), side: ButtonSide::Left, align: TitleAlign::Center, ..look(500) };
        draw(&mut s, Some(&mut t), &p, &m, &l);
        let lit = |x0: i32, x1: i32| (x0..x1).any(|x| (0..60).any(|y| at(&s, x, y) != p.title_active));
        let buttons = 3 * 92;
        assert!(lit(buttons + 16, 500 - 16), "title text missing");
        assert!(!lit(buttons, buttons + 16), "text runs into the buttons");
        assert!(!lit(500 - 14, 500), "text runs off the end");
    }

    #[test]
    fn centred_titles_sit_on_the_bar_middle_when_they_fit() {
        assert_eq!(title_x(TitleAlign::Center, 300, 1000, 1000, 100), 450, "middle of the whole bar");
        assert_eq!(title_x(TitleAlign::Center, 300, 1000, 1000, 400), 300, "exactly fits the bar middle");
        // Too wide for the bar middle: middle of the free room, never into the buttons.
        assert_eq!(title_x(TitleAlign::Center, 300, 1000, 1000, 500), 400);
        assert_eq!(title_x(TitleAlign::Center, 300, 1000, 1000, 900), 300);
        assert_eq!(title_x(TitleAlign::Left, 300, 1000, 1000, 100), 300);
        assert_eq!(title_x(TitleAlign::Right, 300, 1000, 1000, 100), 900);
        assert_eq!(title_x(TitleAlign::Right, 300, 1000, 1000, 900), 300);
    }

    #[test]
    fn corner_radius_scales_and_squares_maximized_snapped_and_fullscreen_frames() {
        let m = m2().with_look(ButtonSide::Right, 8);
        assert_eq!(m.radius, 16, "8 logical px at 200 %");
        assert_eq!(Metrics::new(1.25, 31).with_look(ButtonSide::Right, 8).radius, 10);
        assert_eq!(m2().with_look(ButtonSide::Right, 99).radius, 48, "clamped to 24 logical px");
        assert_eq!(m2().with_look(ButtonSide::Right, -4).radius, 0);
        let e = m.extents(true, false);
        assert_eq!(m.corner_radius_for((800, 600), e, true), 16);
        assert_eq!(m.corner_radius_for((800, 600), e, false), 0, "snapped / tiled");
        assert_eq!(m.corner_radius_for((800, 600), m.extents(true, true), true), 0, "maximized");
        assert_eq!(m.corner_radius_for((800, 600), Extents::NONE, true), 16, "floating CSD");
        assert_eq!(m.corner_radius_for((20, 600), e, true), 10, "never more than half the short side");
        assert_eq!(m2().corner_radius_for((800, 600), e, true), 0, "off by default");
    }

    #[test]
    fn rounded_shape_scanlines_cover_exactly_the_rounded_rectangle() {
        assert!(rounded_shape(800, 600, 0).is_empty(), "square: no shape at all");
        let (w, h, r) = (200, 120, 16);
        let rects = rounded_shape(w, h, r);
        let inside = |x: i32, y: i32| rects.iter().any(|b| x >= b.x && x < b.x + b.w && y >= b.y && y < b.y + b.h);
        // No overlaps, everything in the frame.
        let area: i32 = rects.iter().map(|b| b.w * b.h).sum();
        let mut count = 0;
        for y in 0..h {
            for x in 0..w {
                count += i32::from(inside(x, y));
            }
        }
        assert_eq!(area, count, "the strips never overlap");
        assert!(rects.iter().all(|b| b.x >= 0 && b.y >= 0 && b.x + b.w <= w && b.y + b.h <= h));
        // The four corner pixels are cut, the edges between them are whole.
        for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1), (2, 2), (w - 3, h - 3)] {
            assert!(!inside(x, y), "corner pixel {x},{y} is cut");
        }
        for (x, y) in [(r, 0), (w - r - 1, 0), (0, r), (w - 1, h - r - 1), (r, h - 1), (w / 2, h / 2)] {
            assert!(inside(x, y), "{x},{y} stays");
        }
        // Pixel centres inside the circle stay, those outside go: checked over the whole corner.
        for y in 0..r {
            for x in 0..r {
                let (dx, dy) = (r as f32 - x as f32 - 0.5, r as f32 - y as f32 - 0.5);
                let d = (dx * dx + dy * dy).sqrt();
                if d < r as f32 - 0.75 {
                    assert!(inside(x, y), "{x},{y} lies well inside");
                } else if d > r as f32 + 0.75 {
                    assert!(!inside(x, y), "{x},{y} lies well outside");
                }
            }
        }
        // Mirror symmetric in both directions.
        for y in 0..h {
            for x in 0..w {
                assert_eq!(inside(x, y), inside(w - 1 - x, y));
                assert_eq!(inside(x, y), inside(x, h - 1 - y));
            }
        }
        // Rows with the same inset share one strip: far fewer strips than rows.
        assert!(rects.len() < 2 * r as usize + 1);
        // A radius larger than the frame allows is cut to half the short side.
        assert!(!rounded_shape(10, 10, 50).is_empty());
    }

    #[test]
    fn corner_bands_follow_the_curve_and_leave_the_client_alone() {
        let (r, b) = (16, 2);
        let shape = rounded_shape(r * 4, r * 4, r);
        for corner in Corner::ALL {
            let band = corner_band(corner, r, b);
            let on = |x: i32, y: i32| band.iter().any(|q| x >= q.x && x < q.x + q.w && y >= q.y && y < q.y + q.h);
            let (ox, oy) = corner.origin(r * 4, r * 4, r);
            let mut visible = 0;
            for y in 0..r {
                for x in 0..r {
                    let shown = shape.iter().any(|q| {
                        let (fx, fy) = (ox + x, oy + y);
                        fx >= q.x && fx < q.x + q.w && fy >= q.y && fy < q.y + q.h
                    });
                    // Distance of the pixel centre from the shared centre of both curves.
                    let cx = if ox == 0 { r as f32 - x as f32 - 0.5 } else { x as f32 + 0.5 };
                    let cy = if oy == 0 { r as f32 - y as f32 - 0.5 } else { y as f32 + 0.5 };
                    let d = (cx * cx + cy * cy).sqrt();
                    if shown && on(x, y) {
                        visible += 1;
                    }
                    // Deep inside the inner curve the client shows; on the outer rim the border does.
                    if d < (r - b) as f32 - 0.75 && cx > 0.0 && cy > 0.0 {
                        assert!(!on(x, y), "{corner:?}: {x},{y} covers the client");
                    }
                    if shown && d > (r - b) as f32 + 0.75 {
                        assert!(on(x, y), "{corner:?}: {x},{y} lacks the border");
                    }
                }
            }
            assert!(visible >= 2 * r, "{corner:?}: a visible band ({visible} px)");
        }
        // The straight edges keep the border width.
        let tl = corner_band(Corner::TopLeft, r, b);
        assert!(tl.iter().any(|q| q.y == 0 && q.w == r), "full top rows");
        assert!(corner_band(Corner::TopLeft, 0, 2).is_empty());
    }

    #[test]
    fn modern_frames_get_the_deep_titanium_tones_and_classic_stays() {
        use nfua_common_rs::modern_ui::ModernPaletteId;
        let t = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#38bdf8");
        let plain = Palette::modern_frame(&t, ModernPaletteId::TitaniumNeon, false);
        assert_eq!(plain.title_active, (0x0d, 0x14, 0x20));
        assert_eq!(plain.border_inactive, (0x26, 0x38, 0x52));
        assert_ne!(plain.border_active, t.accent, "no accent without accent surfaces");
        let lit = Palette::modern_frame(&t, ModernPaletteId::TitaniumNeon, true);
        assert_eq!(lit.border_active, t.accent);
        assert_ne!(lit.title_active, plain.title_active, "a faint accent tint");
        assert_eq!(lit.title_inactive, plain.title_inactive);
        for p in [plain, lit] {
            assert!(theme::contrast_ratio_rgb(p.text_active, p.title_active) >= 4.5, "{p:?}");
            assert_ne!(p.border(true), p.border(false));
        }
        // Other palettes keep their own title surface.
        let o = ModernTokens::for_palette(ModernPaletteId::OledObsidian, false, "#38bdf8");
        assert_eq!(Palette::modern_frame(&o, ModernPaletteId::OledObsidian, false).title_active, o.sidebar);
        // Classic is untouched.
        assert_eq!(Palette::DARK.title_active, (0, 0, 0));
        assert_eq!(Palette::LIGHT.title_active, (0xff, 0xff, 0xff));
    }

    #[test]
    fn invisible_ring_resizes_from_outside_the_frame() {
        let m = m2();
        assert_eq!((m.ring, m.icon), (12, 32));
        assert_eq!(m.ring_rect(Rect::new(400, 300, 804, 664)), Rect::new(388, 288, 828, 688));
        let hit = |x, y| m.ring_hit(x, y, (804, 664));
        assert_eq!(hit(0, 300), ResizeEdges::new(true, false, false, false));
        assert_eq!(hit(827, 300), ResizeEdges::new(false, true, false, false));
        assert_eq!(hit(400, 11), ResizeEdges::new(false, false, true, false));
        assert_eq!(hit(400, 676), ResizeEdges::new(false, false, false, true));
        assert_eq!(hit(3, 3), ResizeEdges::new(true, false, true, false));
        assert_eq!(hit(30, 3), ResizeEdges::new(true, false, true, false));
        assert_eq!(hit(827, 660), ResizeEdges::new(false, true, false, true));
        // A tiny frame never drags two opposite edges at once.
        for x in 0..m.ring * 2 + 4 {
            for y in 0..m.ring * 2 + 4 {
                let e = m.ring_hit(x, y, (4, 4));
                assert!(!(e.left && e.right) && !(e.top && e.bottom), "{x},{y}");
            }
        }
    }

    #[test]
    fn icon_sits_left_of_the_title() {
        let (m, p) = (m2(), Palette::DARK);
        let icon = Icon::from_argb(1, 1, &[0xff11_22cc], 32).unwrap();
        let mut s = ShmSurface::new_offscreen(800, 60);
        draw(&mut s, None, &p, &m, &TitleLook { icon: Some(Arc::new(icon)), ..look(800) });
        assert_eq!(at(&s, 15, 30), p.title_active);
        assert_eq!((at(&s, 16, 14), at(&s, 47, 45)), ((0x11, 0x22, 0xcc), (0x11, 0x22, 0xcc)));
        assert_eq!((at(&s, 48, 30), at(&s, 20, 13)), (p.title_active, p.title_active));
    }

    #[test]
    fn resize_cursors_match_the_edges() {
        let c = |l, r, t, b| edge_cursor(ResizeEdges::new(l, r, t, b));
        assert_eq!(c(true, false, true, false), CursorKind::ResizeNWSE);
        assert_eq!(c(false, true, false, true), CursorKind::ResizeNWSE);
        assert_eq!(c(false, true, true, false), CursorKind::ResizeNESW);
        assert_eq!(c(true, false, false, true), CursorKind::ResizeNESW);
        assert_eq!(c(true, false, false, false), CursorKind::ResizeEW);
        assert_eq!(c(false, false, true, false), CursorKind::ResizeNS);
    }

    #[test]
    fn close_button_turns_red_on_hover_only() {
        let (m, p) = (m2(), Palette::DARK);
        let mut s = ShmSurface::new_offscreen(800, 60);
        let mut l = look(800);
        draw(&mut s, None, &p, &m, &l);
        assert_eq!(at(&s, 799, 0), p.title_active);
        l.hover = Some(Button::Close);
        draw(&mut s, None, &p, &m, &l);
        assert_eq!(at(&s, 799, 0), CLOSE_HOVER);
        assert_eq!(at(&s, 800 - 93, 0), p.title_active, "neighbour untouched");
        l.pressed = Some(Button::Close);
        draw(&mut s, None, &p, &m, &l);
        assert_eq!(at(&s, 799, 0), CLOSE_PRESSED);
        l.hover = Some(Button::Minimize);
        l.pressed = None;
        draw(&mut s, None, &p, &m, &l);
        assert_eq!(at(&s, 800 - 3 * 92, 0), p.hover);
        assert_eq!(at(&s, 799, 0), p.title_active);
    }

    #[test]
    fn maximize_glyph_changes_to_restore() {
        let (m, p) = (m2(), Palette::DARK);
        let cells = |maximized| {
            let mut s = ShmSurface::new_offscreen(800, 60);
            draw(&mut s, None, &p, &m, &TitleLook { maximized, ..look(800) });
            s.pixels().to_vec()
        };
        assert_ne!(cells(false), cells(true));
    }

    #[test]
    fn title_text_is_drawn_and_never_reaches_the_buttons() {
        let Some(mut t) = TextEngine::new(None) else { return };
        let (m, p) = (m2(), Palette::DARK);
        let mut s = ShmSurface::new_offscreen(500, 60);
        let l = TitleLook { text: "W".repeat(400), ..look(500) };
        draw(&mut s, Some(&mut t), &p, &m, &l);
        let lit = |x0: i32, x1: i32| (x0..x1).any(|x| (0..60).any(|y| at(&s, x, y) != p.title_active));
        let buttons = 500 - 3 * 92;
        assert!(lit(16, buttons - 16), "title text missing");
        assert!(!lit(buttons - 16, buttons), "text runs into the buttons");
        assert!(!lit(0, 14));
    }

    #[test]
    fn palettes_keep_titles_readable_and_borders_distinct() {
        use nfua_common_rs::modern_ui::ModernPaletteId;
        let mut all = vec![Palette::DARK, Palette::LIGHT];
        for id in ModernPaletteId::ALL {
            all.push(Palette::modern(&ModernTokens::for_palette(id, false, "#38bdf8")));
            all.push(Palette::modern(&ModernTokens::for_palette(id, true, "#38bdf8")));
            for light in [false, true] {
                for accent in [false, true] {
                    let t = ModernTokens::for_palette(id, light, "#38bdf8");
                    all.push(Palette::modern_frame(&t, id, accent));
                }
            }
        }
        for p in all {
            assert!(theme::contrast_ratio_rgb(p.text_active, p.title_active) >= 4.5, "{p:?}");
            assert!(theme::contrast_ratio_rgb(p.text_inactive, p.title_inactive) >= 4.5, "{p:?}");
            assert_ne!(p.border(true), p.border(false));
            assert_ne!(p.hover, p.title_active);
        }
        assert_eq!(pixel((0x12, 0x34, 0x56)), 0x123456);
    }

    #[test]
    fn format_title_appends_not_responding_without_duplicating() {
        assert_eq!(format_title("Notes", false), "Notes");
        assert_eq!(format_title("Notes", true), "Notes (Not Responding)");
        assert_eq!(format_title("", true), "(Not Responding)");
        assert_eq!(format_title("   ", true), "(Not Responding)");
        assert_eq!(
            format_title("Notes (Not Responding)", true),
            "Notes (Not Responding)"
        );
        assert_eq!(
            format_title("Notes (Not responding)", true),
            "Notes (Not responding)"
        );
    }

    #[test]
    fn hung_title_dims_and_desaturates_text() {
        let dark_dim = dim_hung_ink(Palette::DARK.text_active, Palette::DARK.title_active);
        assert_ne!(dark_dim, Palette::DARK.text_active);
        assert!(dark_dim.0 < Palette::DARK.text_active.0);
        assert!(theme::contrast_ratio_rgb(dark_dim, Palette::DARK.title_active) >= 4.5);

        let light_dim = dim_hung_ink(Palette::LIGHT.text_active, Palette::LIGHT.title_active);
        assert_ne!(light_dim, Palette::LIGHT.text_active);
        assert!(light_dim.0 > Palette::LIGHT.text_active.0);
        assert!(theme::contrast_ratio_rgb(light_dim, Palette::LIGHT.title_active) >= 4.5);

        // Saturated ink becomes desaturated when dimmed toward a neutral background.
        let sat_dim = dim_hung_ink((255, 60, 40), (20, 20, 20));
        assert_eq!(sat_dim.0, sat_dim.1);
        assert_eq!(sat_dim.1, sat_dim.2);

        // Rendered pixels differ between normal and hung title bars.
        let Some(mut t) = TextEngine::new(None) else { return };
        let (m, p) = (m2(), Palette::DARK);
        let mut s_ok = ShmSurface::new_offscreen(600, 60);
        let mut s_hung = ShmSurface::new_offscreen(600, 60);
        let normal = TitleLook { text: format_title("Editor", false), hung: false, ..look(600) };
        let frozen = TitleLook { text: format_title("Editor", true), hung: true, ..look(600) };
        draw(&mut s_ok, Some(&mut t), &p, &m, &normal);
        draw(&mut s_hung, Some(&mut t), &p, &m, &frozen);
        assert_ne!(s_ok.pixels(), s_hung.pixels());
    }

    const STYLES: [ButtonStyle; 3] = [ButtonStyle::Classic, ButtonStyle::Modern, ButtonStyle::Dots];

    #[test]
    fn classic_style_keeps_the_old_metrics_and_pixels() {
        assert_eq!(m2(), m2().with_style(ButtonStyle::Classic), "classic is the default");
        let m = m2().with_style(ButtonStyle::Classic);
        assert_eq!((m.cell, m.lead, m.buttons_span(ALL)), (92, 0, 276));
        // Same cells as before on both sides.
        assert_eq!([m.cell_x(0, 800), m.cell_x(1, 800), m.cell_x(2, 800)], [708, 616, 524]);
        let l = m.with_look(ButtonSide::Left, 0);
        assert_eq!([l.cell_x(0, 800), l.cell_x(1, 800), l.cell_x(2, 800)], [0, 92, 184]);
        assert_eq!(m.cell_index(1), Some(0));
        assert_eq!(m.cell_index(92), Some(0));
        assert_eq!(m.cell_index(93), Some(1));
        assert_eq!(m.cell_index(0), None);
    }

    #[test]
    fn every_style_hits_each_button_where_it_is_drawn_on_both_sides() {
        for style in STYLES {
            for side in [ButtonSide::Right, ButtonSide::Left] {
                let m = m2().with_look(side, 0).with_style(style);
                let e = m.extents(true, false);
                let (tx, ty, tw, th) = m.title_rect(800, e);
                for (i, b) in ALL.list(side).enumerate() {
                    // The middle of the drawn button.
                    let mid = m.cell_x(i as i32, tw) + m.cell / 2;
                    assert_eq!(m.hit(tx + mid, ty + th / 2, (800, 600), e, ALL, true), Hit::Button(b), "{style:?} {side:?} {b:?}");
                    // Generous target: the whole cell, top to bottom of the strip.
                    for x in [m.cell_x(i as i32, tw), m.cell_x(i as i32, tw) + m.cell - 1] {
                        for y in [ty + th / 4, ty + th - 1] {
                            assert_eq!(m.hit(tx + x, y, (800, 600), e, ALL, false), Hit::Button(b), "{style:?} {side:?} {b:?} {x},{y}");
                        }
                    }
                }
                // The inset before the first cell still reaches the outermost (close) button.
                let corner = match side { ButtonSide::Right => tx + tw - 1, ButtonSide::Left => tx };
                assert_eq!(m.hit(corner, ty + th / 2, (800, 600), e, ALL, false), Hit::Button(Button::Close), "{style:?} {side:?}");
                // Right after the group: title again.
                let span = m.buttons_span(ALL);
                let past = match side { ButtonSide::Right => tx + tw - span - 1, ButtonSide::Left => tx + span };
                assert_eq!(m.hit(past, ty + th / 2, (800, 600), e, ALL, false), Hit::Title, "{style:?} {side:?}");
                // Maximized: the very corner pixel closes in every style.
                let max = m.extents(true, true);
                let edge = match side { ButtonSide::Right => 799, ButtonSide::Left => 0 };
                assert_eq!(m.hit(edge, 0, (800, 600), max, ALL, true), Hit::Button(Button::Close), "{style:?} {side:?}");
            }
        }
    }

    #[test]
    fn every_lit_pixel_of_a_hovered_button_lies_on_its_own_target() {
        for style in STYLES {
            for side in [ButtonSide::Right, ButtonSide::Left] {
                let m = m2().with_look(side, 0).with_style(style);
                let e = m.extents(true, false);
                let (tx, ty, tw, th) = m.title_rect(800, e);
                let p = Palette::DARK;
                let mut idle = ShmSurface::new_offscreen(tw as u32, th as u32);
                draw(&mut idle, None, &p, &m, &TitleLook { w: tw, h: th, side, style, ..look(tw) });
                for b in [Button::Minimize, Button::Maximize, Button::Close] {
                    let mut s = ShmSurface::new_offscreen(tw as u32, th as u32);
                    draw(&mut s, None, &p, &m, &TitleLook { w: tw, h: th, hover: Some(b), side, style, ..look(tw) });
                    let mut lit = 0;
                    for y in 0..th {
                        for x in 0..tw {
                            if at(&s, x, y) == at(&idle, x, y) || style == ButtonStyle::Dots {
                                continue;
                            }
                            lit += 1;
                            let hit = m.hit(tx + x, ty + y, (800, 600), e, ALL, false);
                            assert_eq!(hit, Hit::Button(b), "{style:?} {side:?} {b:?} lit at {x},{y}");
                        }
                    }
                    assert!(style == ButtonStyle::Dots || lit > 100, "{style:?} {side:?} {b:?}: hover shows");
                }
            }
        }
    }

    #[test]
    fn modern_pills_are_rounded_inset_and_crimson_for_close() {
        for side in [ButtonSide::Right, ButtonSide::Left] {
            let m = m2().with_look(side, 0).with_style(ButtonStyle::Modern);
            let p = Palette::DARK;
            let (w, h) = (800, 60);
            let mut s = ShmSurface::new_offscreen(w as u32, h as u32);
            draw(&mut s, None, &p, &m, &TitleLook { hover: Some(Button::Close), side, style: ButtonStyle::Modern, ..look(w) });
            let (x, y, pw, ph) = pill_rect(&m, 0, w, h);
            assert_eq!(m.radius, 0);
            assert_eq!((pw, ph), (80, 44), "38 x 22 logical px at 200 %");
            // Inset from the bar edges: the bar end and the strip top stay title colour.
            let end = match side { ButtonSide::Right => w - 1, ButtonSide::Left => 0 };
            assert_eq!(at(&s, end, h / 2), p.title_active, "{side:?}: inset from the end");
            assert_eq!(at(&s, x + pw / 2, 0), p.title_active, "{side:?}: inset from the top");
            // Crimson body, rounded corners (the corner pixel is not crimson), white cross.
            assert_eq!(at(&s, x + 4, y + ph / 2), PILL_CLOSE_HOVER, "{side:?}");
            assert_ne!(at(&s, x, y), PILL_CLOSE_HOVER, "{side:?}: rounded corner");
            assert_eq!(at(&s, x + pw / 2, y + ph / 2), (0xff, 0xff, 0xff), "{side:?}: cross centre");
            // Pressed is darker crimson; other buttons get the subtle titanium fill.
            draw(&mut s, None, &p, &m, &TitleLook { hover: Some(Button::Close), pressed: Some(Button::Close), side, style: ButtonStyle::Modern, ..look(w) });
            assert_eq!(at(&s, x + 4, y + ph / 2), PILL_CLOSE_PRESSED);
            draw(&mut s, None, &p, &m, &TitleLook { hover: Some(Button::Minimize), side, style: ButtonStyle::Modern, ..look(w) });
            let idx = ALL.list(side).position(|b| b == Button::Minimize).unwrap() as i32;
            let (mx, my, _, mh) = pill_rect(&m, idx, w, h);
            assert_eq!(at(&s, mx + 4, my + mh / 2), PILL_HOVER_DARK);
            // A light title bar gets the light pill.
            let lp = Palette::LIGHT;
            draw(&mut s, None, &lp, &m, &TitleLook { hover: Some(Button::Minimize), side, style: ButtonStyle::Modern, ..look(w) });
            assert_eq!(at(&s, mx + 4, my + mh / 2), PILL_HOVER_LIGHT);
        }
    }

    #[test]
    fn modern_restore_glyph_differs_from_maximize() {
        let m = m2().with_style(ButtonStyle::Modern);
        let cells = |maximized| {
            let mut s = ShmSurface::new_offscreen(800, 60);
            draw(&mut s, None, &Palette::DARK, &m, &TitleLook { maximized, style: ButtonStyle::Modern, ..look(800) });
            s.pixels().to_vec()
        };
        assert_ne!(cells(false), cells(true));
    }

    #[test]
    fn color_dots_are_round_colored_and_muted_when_inactive() {
        for side in [ButtonSide::Right, ButtonSide::Left] {
            let m = m2().with_look(side, 0).with_style(ButtonStyle::Dots);
            let p = Palette::DARK;
            let (w, h) = (800, 60);
            let mut s = ShmSurface::new_offscreen(w as u32, h as u32);
            let dots = TitleLook { side, style: ButtonStyle::Dots, ..look(w) };
            draw(&mut s, None, &p, &m, &dots);
            for (i, b) in ALL.list(side).enumerate() {
                let (cx, cy, r) = dot_circle(&m, i as i32, w, h);
                assert_eq!(r, 13.0, "13 logical px wide at 200 %");
                let want = match b { Button::Close => DOT_CLOSE, Button::Minimize => DOT_MINIMIZE, Button::Maximize => DOT_MAXIMIZE };
                assert_eq!(at(&s, cx as i32, cy as i32), want, "{side:?} {b:?} centre, no glyph while idle");
                assert_eq!(at(&s, (cx + r - 3.0) as i32, cy as i32), want, "{side:?} {b:?} solid to the rim");
                // Round: the bounding-box corner stays title colour.
                assert_eq!(at(&s, (cx - r) as i32, (cy - r) as i32), p.title_active, "{side:?} {b:?}");
            }
            // Close is the outermost dot on both sides.
            let (cx, _, _) = dot_circle(&m, 0, w, h);
            assert!(match side { ButtonSide::Right => cx > 700.0, ButtonSide::Left => cx < 60.0 }, "{side:?}");
            // A background window shows muted slate dots.
            draw(&mut s, None, &p, &m, &TitleLook { active: false, ..dots.clone() });
            let (cx, cy, _) = dot_circle(&m, 0, w, h);
            assert_eq!(at(&s, cx as i32, cy as i32), DOT_MUTED_DARK);
            // Hovering any dot lights the group and draws dark glyphs inside every dot.
            draw(&mut s, None, &p, &m, &TitleLook { active: false, hover: Some(Button::Minimize), ..dots.clone() });
            for (i, b) in ALL.list(side).enumerate() {
                let (cx, cy, _) = dot_circle(&m, i as i32, w, h);
                let c = at(&s, cx as i32, cy as i32);
                let lum = |c: Rgb| u32::from(c.0) + u32::from(c.1) + u32::from(c.2);
                assert!(lum(c) < lum(DOT_MAXIMIZE.min(DOT_CLOSE)), "{side:?} {b:?}: dark glyph at the centre, got {c:?}");
            }
            // The hovered dot glows: a halo outside its rim.
            let idx = ALL.list(side).position(|b| b == Button::Minimize).unwrap() as i32;
            let (cx, cy, r) = dot_circle(&m, idx, w, h);
            assert_ne!(at(&s, (cx + r + 1.0) as i32, cy as i32), p.title_active, "{side:?}: halo");
        }
        // Light title bars get light muted dots.
        assert_eq!(dot_color(Button::Close, false, false, (0xff, 0xff, 0xff)), DOT_MUTED_LIGHT);
        assert_eq!(dot_color(Button::Close, false, true, (0xff, 0xff, 0xff)), DOT_CLOSE);
    }

    #[test]
    fn titles_never_run_into_modern_or_dot_buttons() {
        let Some(mut t) = TextEngine::new(None) else { return };
        for style in [ButtonStyle::Modern, ButtonStyle::Dots] {
            for side in [ButtonSide::Right, ButtonSide::Left] {
                let m = m2().with_look(side, 0).with_style(style);
                let p = Palette::DARK;
                let mut s = ShmSurface::new_offscreen(500, 60);
                let l = TitleLook { text: "W".repeat(400), side, style, ..look(500) };
                draw(&mut s, Some(&mut t), &p, &m, &l);
                let mut idle = ShmSurface::new_offscreen(500, 60);
                draw(&mut idle, None, &p, &m, &TitleLook { text: String::new(), side, style, ..look(500) });
                let span = m.buttons_span(ALL);
                let (b0, b1) = match side { ButtonSide::Right => (500 - span, 500), ButtonSide::Left => (0, span) };
                for x in b0..b1 {
                    for y in 0..60 {
                        assert_eq!(at(&s, x, y), at(&idle, x, y), "{style:?} {side:?}: text over the buttons at {x},{y}");
                    }
                }
            }
        }
    }

    fn covered(rects: &[Rect], x: i32, y: i32) -> bool {
        rects.iter().any(|b| x >= b.x && x < b.x + b.w && y >= b.y && y < b.y + b.h)
    }

    #[test]
    fn squircle_frame_shape_is_symmetric_exact_and_square_at_zero_radius() {
        assert!(squircle_shape(800, 600, 0).is_empty(), "corner_radius 0: no shape, the plain rectangle");
        // n = 2 reproduces the quarter-circle shape bit for bit.
        for r in [4, 9, 16, 48] {
            assert_eq!(rounded_shape_n(300, 200, r, 2.0), rounded_shape(300, 200, r));
            assert_eq!(corner_band_n(Corner::TopRight, r, 2, 2.0), corner_band(Corner::TopRight, r, 2));
        }
        for (w, h, r) in [(200, 120, 16), (641, 333, 48), (90, 31, 15)] {
            let sq = squircle_shape(w, h, r);
            let circle = rounded_shape(w, h, r);
            let area: i32 = sq.iter().map(|b| b.w * b.h).sum();
            let mut count = 0;
            for y in 0..h {
                for x in 0..w {
                    let c = covered(&sq, x, y);
                    count += i32::from(c);
                    assert_eq!(c, covered(&sq, w - 1 - x, y), "{w}x{h} r{r}: x mirror at {x},{y}");
                    assert_eq!(c, covered(&sq, x, h - 1 - y), "{w}x{h} r{r}: y mirror at {x},{y}");
                    // The squircle keeps every pixel the circle keeps (it is the fuller curve).
                    if covered(&circle, x, y) {
                        assert!(c, "{w}x{h} r{r}: {x},{y} kept by the circle");
                    }
                }
            }
            assert_eq!(area, count, "strips never overlap");
            for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
                assert!(!covered(&sq, x, y), "corner {x},{y} cut");
            }
            // Pixel centres well inside the superellipse stay, those well outside go.
            let (hw, hh) = (w as f32 / 2.0, h as f32 / 2.0);
            for y in 0..h {
                for x in 0..w {
                    let d = sdf_squircle(x as f32 + 0.5 - hw, y as f32 + 0.5 - hh, hw, hh, r as f32, CORNER_EXPONENT);
                    if d < -0.75 {
                        assert!(covered(&sq, x, y), "{x},{y} inside");
                    } else if d > 0.75 {
                        assert!(!covered(&sq, x, y), "{x},{y} outside");
                    }
                }
            }
            // Runs of equal insets merge: at most one strip per corner row.
            assert!(sq.len() <= 2 * r as usize + 1);
        }
    }

    #[test]
    fn squircle_corner_bands_follow_the_curve() {
        let (r, b) = (24, 3);
        let shape = squircle_shape(r * 4, r * 4, r);
        for corner in Corner::ALL {
            let band = squircle_corner_band(corner, r, b);
            let (ox, oy) = corner.origin(r * 4, r * 4, r);
            let mut visible = 0;
            for y in 0..r {
                for x in 0..r {
                    let shown = covered(&shape, ox + x, oy + y);
                    let on = covered(&band, x, y);
                    visible += i32::from(shown && on);
                    // Offsets from the shared arc centre, in the superellipse's own norm.
                    let cx = if ox == 0 { r as f32 - x as f32 - 0.5 } else { x as f32 + 0.5 };
                    let cy = if oy == 0 { r as f32 - y as f32 - 0.5 } else { y as f32 + 0.5 };
                    if cx > 0.0 && cy > 0.0 {
                        let n4 = (cx.powi(4) + cy.powi(4)).powf(0.25);
                        if n4 < (r - b) as f32 - 0.75 {
                            assert!(!on, "{corner:?}: {x},{y} covers the client");
                        }
                        if shown && n4 > (r - b) as f32 + 0.75 {
                            assert!(on, "{corner:?}: {x},{y} lacks the border");
                        }
                    }
                }
            }
            assert!(visible >= 2 * r, "{corner:?}: {visible} px of border");
        }
        // Mirror images of each other.
        let tl = squircle_corner_band(Corner::TopLeft, r, b);
        let br = squircle_corner_band(Corner::BottomRight, r, b);
        for y in 0..r {
            for x in 0..r {
                assert_eq!(covered(&tl, x, y), covered(&br, r - 1 - x, r - 1 - y));
            }
        }
    }

    #[test]
    fn modern_pill_hover_is_antialiased_and_symmetric_at_every_scale() {
        for scale in [1.0f32, 1.5, 2.0] {
            let m = Metrics::new(scale, 31).with_style(ButtonStyle::Modern);
            let h = (31.0 * scale).round() as i32;
            let w = (400.0 * scale) as i32;
            let p = Palette::DARK;
            let mut s = ShmSurface::new_offscreen(w as u32, h as u32);
            let lk = TitleLook { h, hover: Some(Button::Minimize), style: ButtonStyle::Modern, ..look(w) };
            draw(&mut s, None, &p, &m, &lk);
            let idx = ALL.list(ButtonSide::Right).position(|b| b == Button::Minimize).unwrap() as i32;
            let (x, y, pw, ph) = pill_rect(&m, idx, w, h);
            // Corners are the title colour, the body the pill colour, the curve blended in between.
            assert_eq!(at(&s, x, y), p.title_active, "{scale}: corner pixel cut");
            assert_eq!(at(&s, x + pw / 2, y + 1), PILL_HOVER_DARK, "{scale}: top edge solid");
            let mut rim = 0;
            for yy in y..y + ph {
                for xx in x..x + pw {
                    let c = at(&s, xx, yy);
                    let mirror = at(&s, 2 * x + pw - 1 - xx, yy);
                    let close = |a: u8, b: u8| (i32::from(a) - i32::from(b)).abs() <= 1;
                    assert!(close(c.0, mirror.0) && close(c.1, mirror.1) && close(c.2, mirror.2), "{scale}: mirror at {xx},{yy}");
                    if c != p.title_active && c != PILL_HOVER_DARK && (yy < y + 3 || yy >= y + ph - 3) && (xx < x + 6 || xx >= x + pw - 6) {
                        rim += 1;
                    }
                }
            }
            assert!(rim >= 8, "{scale}: anti-aliased corner rim ({rim} blended px)");
            // Every pixel stays between the bar and the pill colour (no overshoot, no halo).
            for xx in x..x + 4 {
                let c = at(&s, xx, y);
                assert!(c.2 >= p.title_active.2 && c.2 <= PILL_HOVER_DARK.2.max(p.title_active.2), "{scale}");
            }
        }
    }

    #[test]
    fn color_dots_are_crisp_antialiased_circles_at_every_scale() {
        for scale in [1.0f32, 1.5, 2.0] {
            let m = Metrics::new(scale, 31).with_style(ButtonStyle::Dots);
            let h = (31.0 * scale).round() as i32;
            let w = (300.0 * scale) as i32;
            let bg = Palette::DARK.title_active;
            let mut s = ShmSurface::new_offscreen(w as u32, h as u32);
            draw(&mut s, None, &Palette::DARK, &m, &TitleLook { h, style: ButtonStyle::Dots, ..look(w) });
            let idx = ALL.list(ButtonSide::Right).position(|b| b == Button::Close).unwrap() as i32;
            let (cx, cy, r) = dot_circle(&m, idx, w, h);
            assert_eq!(at(&s, cx as i32, cy as i32), DOT_CLOSE, "{scale}: solid centre");
            let reach = r.ceil() as i32 + 2;
            let (mut rim, mut checked) = (0, 0);
            for y in (cy as i32 - reach).max(0)..(cy as i32 + reach).min(h) {
                for x in cx as i32 - reach..cx as i32 + reach {
                    let c = at(&s, x, y);
                    let d = sdf_circle(x as f32 + 0.5, y as f32 + 0.5, cx, cy, r);
                    if d < -0.5 {
                        assert_eq!(c, DOT_CLOSE, "{scale}: {x},{y} inside");
                    } else if d > 0.5 {
                        assert_eq!(c, bg, "{scale}: {x},{y} outside");
                    } else {
                        // The one-pixel rim: exactly the analytic coverage of the dot colour.
                        let cov = aa_coverage(d);
                        let want = mix_rgb(bg, DOT_CLOSE, cov);
                        assert!((i32::from(c.0) - i32::from(want.0)).abs() <= 1, "{scale}: rim {x},{y}");
                        if cov > 0.05 && cov < 0.95 {
                            rim += 1;
                        }
                    }
                    checked += 1;
                }
            }
            assert!(checked > 0 && rim >= 4, "{scale}: blended rim pixels {rim}");
        }
    }

    #[test]
    fn classic_buttons_and_square_frames_ignore_the_squircle_math() {
        // Classic draws no curve at all: every title pixel is the bar, a flat cell or a glyph colour.
        let m = m2();
        let p = Palette::DARK;
        let w = 600;
        let mut s = ShmSurface::new_offscreen(w as u32, 60);
        draw(&mut s, None, &p, &m, &TitleLook { hover: Some(Button::Close), ..look(w) });
        let x = m.cell_x(0, w);
        assert_eq!(at(&s, x, 0), CLOSE_HOVER, "square close cell corner");
        assert_eq!(at(&s, x + m.button_w - 1, 59), CLOSE_HOVER);
        assert_eq!(aa_coverage(-1.0), 1.0);
        assert_eq!(aa_coverage(1.0), 0.0);
        assert_eq!(m.corner_radius_for((800, 600), m.extents(true, false), true), 0);
    }

    #[test]
    fn title_active_override_sets_exact_rgb_and_keeps_readable_contrast() {
        let dir = std::env::temp_dir().join(format!("nfua-wm-title-override-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.json");
        std::fs::write(&cfg, r##"{"title_active": "#E81123", "title_follow_accent": false}"##).unwrap();

        let look = FrameLook::read_from(std::slice::from_ref(&cfg));
        assert_eq!(look.title_active, Some((0xe8, 0x11, 0x23)));
        assert!(!look.title_follow_accent);

        for base in [
            Palette::DARK,
            Palette::LIGHT,
            Palette::modern_frame(
                &ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#38bdf8"),
                ModernPaletteId::TitaniumNeon,
                false,
            ),
        ] {
            let p = base.apply_title_override(&look, (0x00, 0x78, 0xd7));
            assert_eq!(p.title_active, (0xe8, 0x11, 0x23));
            assert!(theme::contrast_ratio_rgb(p.text_active, p.title_active) >= 4.5, "{p:?}");
            assert!(theme::contrast_ratio_rgb(p.text_active, p.hover) >= 4.5, "{p:?}");
            assert_ne!(p.hover, p.title_active);
            assert_ne!(p.pressed, p.hover);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn title_follow_accent_uses_theme_accent_and_ensures_contrast_across_hues() {
        let look = FrameLook {
            title_active: Some((0x10, 0x7c, 0x10)),
            title_follow_accent: true,
            ..FrameLook::default()
        };
        for accent in [
            (0x00, 0x78, 0xd7),
            (0xe8, 0x11, 0x23),
            (0xff, 0xb9, 0x00),
            (0x14, 0xf1, 0x95),
            (0x00, 0xcc, 0x6a),
            (0x00, 0x00, 0x00),
            (0xff, 0xff, 0xff),
        ] {
            for base in [Palette::DARK, Palette::LIGHT] {
                let p = base.apply_title_override(&look, accent);
                assert_eq!(p.title_active, accent, "follow_accent wins over title_active");
                assert!(theme::contrast_ratio_rgb(p.text_active, p.title_active) >= 4.5, "{accent:?} -> {p:?}");
                assert!(theme::contrast_ratio_rgb(p.text_active, p.hover) >= 4.5, "{accent:?} -> {p:?}");
                assert_ne!(p.hover, p.title_active, "{accent:?}");
            }
        }
    }

    #[test]
    fn null_title_active_without_follow_accent_preserves_theme_defaults() {
        let dir = std::env::temp_dir().join(format!("nfua-wm-title-reset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.json");
        std::fs::write(&cfg, r#"{"title_active": null, "title_follow_accent": false}"#).unwrap();

        let look = FrameLook::read_from(&[cfg]);
        assert_eq!(look.title_active, None);
        assert!(!look.title_follow_accent);

        let accent = (0xe8, 0x11, 0x23);
        assert_eq!(Palette::DARK.apply_title_override(&look, accent), Palette::DARK);
        assert_eq!(Palette::LIGHT.apply_title_override(&look, accent), Palette::LIGHT);
        let mod_tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#38bdf8");
        let mod_pal = Palette::modern_frame(&mod_tok, ModernPaletteId::TitaniumNeon, false);
        assert_eq!(mod_pal.apply_title_override(&look, accent), mod_pal);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn modern_g2_aa_corners_produce_smooth_8bit_ramp_with_zero_join_notch() {
        // Classic stays 0 by default; Modern defaults to 10 lpx (20 px at 200%, patch = 22 px).
        assert_eq!(effective_corner_radius_lpx(UiStyle::Classic, 0), 0);
        assert_eq!(effective_corner_radius_lpx(UiStyle::Classic, 8), 8);
        assert_eq!(effective_corner_radius_lpx(UiStyle::Modern, 0), MODERN_CORNER_RADIUS_LPX);
        assert_eq!(effective_corner_radius_lpx(UiStyle::Modern, 12), 12);
        assert_eq!(g2_corner_patch_side(20), 22);

        // Verify the superellipse and the straight-edge join.
        let r20 = 20.0f32;
        let patch20 = g2_corner_patch_side(20);
        let mut prev_oc = 1.0f32;
        let mut saw_subpixel_ease = 0usize;
        for x in (0..patch20).rev() {
            let (oc, _) = corner_pixel_coverage(Corner::TopLeft, x, 0, 20, patch20, 2);
            // Strictly monotonic ease-out from 1.0 -> 0.0 along the top edge with ZERO jump!
            assert!(
                oc <= prev_oc + 1e-5,
                "non-monotonic top edge at x={x}: {oc} > {prev_oc}"
            );
            assert!(
                prev_oc - oc < 0.25,
                "abrupt notch at x={x}: drop {:.3} >= 0.25",
                prev_oc - oc
            );
            if oc > 0.01 && oc < 0.99 {
                saw_subpixel_ease += 1;
            }
            prev_oc = oc;
        }
        assert!(
            saw_subpixel_ease >= 7,
            "G2 ease-in along top edge must span >= 7 smooth subpixel steps, got {saw_subpixel_ease}"
        );
        // At x = patch20 - 1 (past R), curve meets straight edge identically!
        let sd_join = g2_corner_sdf((patch20 - 1) as f32 + 0.5, 0.5, r20);
        assert!((sd_join + 0.5).abs() < 1e-5, "exact straight-edge join sd={sd_join}");

        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let m = Metrics::new(scale, 31)
                .with_look(ButtonSide::Right, effective_corner_radius_lpx(UiStyle::Modern, 0));
            let r = m.radius;
            let patch = g2_corner_patch_side(r);
            let b = m.border;
            assert!(r >= 10, "scale {scale}: radius {r}");
            assert!(patch < m.title, "scale {scale}: G2 patch {patch} fits inside titlebar {}", m.title);

            let backdrop_col = (240u8, 60u8, 20u8);
            let border_col = (40u8, 56u8, 82u8);
            let interior_col = (13u8, 20u8, 32u8);
            let backdrop = vec![backdrop_col; (patch * patch) as usize];

            for corner in Corner::ALL {
                let bgra = render_aa_corner_bgra(
                    corner,
                    r,
                    patch,
                    b,
                    &backdrop,
                    border_col,
                    interior_col,
                    false,
                );
                let mut intermediate_outer = 0usize;
                let mut distinct_reds = std::collections::HashSet::new();
                for ly in 0..patch {
                    for lx in 0..patch {
                        let (oc, ic) = corner_pixel_coverage(corner, lx, ly, r, patch, b);
                        let o = ((ly * patch + lx) * 4) as usize;
                        let px = (bgra[o + 2], bgra[o + 1], bgra[o]);
                        if px.0 > border_col.0 && px.0 < backdrop_col.0 {
                            distinct_reds.insert(px.0);
                        }
                        if oc > 0.02 && oc < 0.98 {
                            intermediate_outer += 1;
                            assert!(
                                px.0 > border_col.0 && px.0 < backdrop_col.0,
                                "scale {scale} {corner:?} ({lx},{ly}) oc={oc:.3} px={px:?}"
                            );

                        } else if oc >= 0.999 && ic <= 0.001 {
                            assert_eq!(px, border_col, "solid border band");
                        } else if ic >= 0.999 {
                            assert_eq!(px, interior_col, "interior pixel");
                        }
                    }
                }
                assert!(
                    intermediate_outer >= 12,
                    "scale {scale} {corner:?}: expected >= 12 G2 AA outer pixels, got {intermediate_outer}"
                );
                assert!(
                    distinct_reds.len() >= 8,
                    "scale {scale} {corner:?}: expected >= 8 distinct 8-bit AA levels, got {}",
                    distinct_reds.len()
                );

                // Piece shape cuts out both exterior holes AND fully-interior pixels.
                let piece_rects = g2_aa_corner_piece_shape(corner, r, patch, b);
                let covers = |x: i32, y: i32| {
                    piece_rects.iter().any(|rc| x >= rc.x && x < rc.x + rc.w && y >= rc.y && y < rc.y + rc.h)
                };
                let (vx, vy) = match corner {
                    Corner::TopLeft => (0, 0),
                    Corner::TopRight => (patch - 1, 0),
                    Corner::BottomLeft => (0, patch - 1),
                    Corner::BottomRight => (patch - 1, patch - 1),
                };
                assert!(!covers(vx, vy), "{corner:?}: outer vertex cut");
                assert!(!covers(patch - 1 - vx, patch - 1 - vy), "{corner:?}: inner interior cut");
            }
        }
    }

    #[test]
    fn csd_pieces_cover_only_the_fractional_superellipse_rim() {
        let r = 20;
        let patch = g2_corner_patch_side(r);
        let shape = g2_aa_outer_shape(800, 600, r);
        let drag = g2_drag_shape(800, 600, r);
        for corner in Corner::ALL {
            let band = g2_aa_corner_piece_shape(corner, r, patch, 0);
            let (ox, oy) = corner.origin(800, 600, patch);
            for y in 0..patch {
                for x in 0..patch {
                    let (u, v) = canonical_corner_xy(corner, x, y, patch);
                    let inside = |a: f32, b: f32| {
                        let term = |d: f32| (1.0 - d / 20.0).max(0.0).powf(3.10);
                        term(a) + term(b) <= 1.0
                    };
                    assert_eq!(covered(&drag, ox + x, oy + y), inside(u as f32 + 0.5, v as f32 + 0.5));
                    let (oc, ic) = corner_pixel_coverage(corner, x, y, r, patch, 0);
                    assert_eq!(oc, ic);
                    assert_eq!(covered(&shape, ox + x, oy + y), oc >= AA_OUTER_CUT_EPS);
                    assert_eq!(covered(&band, x, y), (AA_OUTER_CUT_EPS..AA_INNER_SOLID_EPS).contains(&oc));
                    if !inside((u + 1) as f32, (v + 1) as f32) {
                        assert_eq!(oc, 0.0, "outside pixel {u},{v}");
                    }
                }
            }
        }
    }

    #[test]
    fn extract_corner_backdrop_excludes_own_frame_and_probes_live_outside_pixels() {
        let r = 20;
        let patch = g2_corner_patch_side(r);
        let backdrop = (20u8, 220u8, 240u8);
        let poison = (255u8, 0u8, 255u8);
        for exclude in [BackdropExclude::None, BackdropExclude::DragShape, BackdropExclude::SettledAaShape] {
            for corner in Corner::ALL {
                let w = patch + 2;
                let h = patch + 2;
                let mut rgb = vec![0u8; (w * h * 3) as usize];
                for dy in 0..h {
                    for dx in 0..w {
                        let (rx, ry) = (dx - 1, dy - 1);
                        let is_bg = is_true_backdrop_pixel_f(corner, rx, ry, r as f32, patch, exclude);
                        let col = if is_bg { backdrop } else { poison };
                        let i = ((dy * w + dx) * 3) as usize;
                        rgb[i] = col.0;
                        rgb[i + 1] = col.1;
                        rgb[i + 2] = col.2;
                    }
                }
                let cap = CornerCapture { x0: -1, y0: -1, w, h, rgb };
                let out = extract_corner_backdrop(corner, r, patch, Some(&cap), exclude, (0, 0, 0));
                for ly in 0..patch {
                    for lx in 0..patch {
                        let (oc, _) = corner_pixel_coverage(corner, lx, ly, r, patch, 2);
                        if oc > 0.0 && oc < 1.0 {
                            assert_eq!(
                                out[(ly * patch + lx) as usize],
                                backdrop,
                                "{exclude:?} {corner:?} ({lx},{ly}) must NEVER read own frame pixels"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn t91_shadow_strips_are_disjoint_seam_free_and_hit_255_on_white_edges() {
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let m = Metrics::new(scale, 31).with_look_f(ButtonSide::Right, 23.6);
            let e = m.extents(true, false);
            let r_ssd = m.corner_radius_for_f((800, 600), e, true);
            let r_csd = m.corner_radius_for_f((800, 600), Extents::NONE, true);
            assert!((r_ssd - 23.6 * scale).abs() < 0.05, "scale {scale}: SSD radius {r_ssd} == CSD {r_csd}");
            assert!((r_csd - 23.6 * scale).abs() < 0.05);

            let patch = g2_corner_patch_side_f(r_ssd);
            let outer = Rect::new(200, 150, 800, 600);
            let pads = nfua_ui::math_ui::t91_shadow_pads(scale);
            let inset_t = patch.min(outer.h / 2 - 1);
            let inset_b = patch.min(outer.h - inset_t - 1);
            let geoms = shadow_strip_geoms(outer, pads, inset_t, inset_b);
            // Strictly zero pairwise overlap across all 4 strips [T, B, L, R]!
            for i in 0..4 {
                for j in (i + 1)..4 {
                    assert!(
                        geoms[i].intersect(geoms[j]).is_none(),
                        "scale {scale}: strips {i} and {j} overlap: {:?} vs {:?}",
                        geoms[i],
                        geoms[j]
                    );
                }
            }
            // Verify outermost edge fade hits literal 0 alpha (255 on white) at all 4 outer borders
            // AND top/bottom seam with left/right is continuous (diff <= 2 LSB).
            let fade_px = nfua_ui::math_ui::t91_edge_fade_px(scale);
            let edge_top = nfua_ui::math_ui::t91_shadow_alpha(
                400.0, -pads.2 as f32 + 0.5, 800.0, 600.0, r_ssd, scale, true,
                nfua_ui::math_ui::t91_edge_fade_factor(0, fade_px),
            );
            assert_eq!(nfua_ui::math_ui::t91_apply_shadow_rgb((255, 255, 255), edge_top, 0, 0), (255, 255, 255));
            let seam_y_top = inset_t as f32 - 0.5;
            let seam_y_left = inset_t as f32 + 0.5;
            let a_top = nfua_ui::math_ui::t91_shadow_alpha(-2.5, seam_y_top, 800.0, 600.0, r_ssd, scale, true, 1.0);
            let a_left = nfua_ui::math_ui::t91_shadow_alpha(-2.5, seam_y_left, 800.0, 600.0, r_ssd, scale, true, 1.0);
            assert!((a_top - a_left).abs() < 0.03, "scale {scale}: T/L seam jump {a_top} vs {a_left}");
        }
    }

    #[test]
    fn glass_titlebar_reflects_screen_aligned_gradient_shifts_on_move_and_distinguishes_focus() {
        use nfua_common_rs::glass::{WallpaperBlurPublisher, WALLPAPER_BLUR_FLAG_LIVE};
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("nfua-wm-glass-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let shm_path = dir.join("wallpaper-blur.shm");

        // Publish a vivid cyan -> emerald -> violet horizontal gradient (1920x1080).
        let (sw, sh) = (1920u32, 1080u32);
        let mut wall = vec![0u8; (sw * sh * 4) as usize];
        for y in 0..sh {
            for x in 0..sw {
                let t = x as f32 / (sw - 1) as f32;
                let (r, g, b) = if t < 0.5 {
                    let u = t * 2.0;
                    ((10.0 * (1.0 - u) + 20.0 * u) as u8, (210.0 * (1.0 - u) + 240.0 * u) as u8, (255.0 * (1.0 - u) + 120.0 * u) as u8)
                } else {
                    let u = (t - 0.5) * 2.0;
                    ((20.0 * (1.0 - u) + 185.0 * u) as u8, (240.0 * (1.0 - u) + 50.0 * u) as u8, (120.0 * (1.0 - u) + 240.0 * u) as u8)
                };
                let o = ((y * sw + x) * 4) as usize;
                wall[o] = b;
                wall[o + 1] = g;
                wall[o + 2] = r;
                wall[o + 3] = 255;
            }
        }
        let mut pub_shm = WallpaperBlurPublisher::at_path(shm_path.clone());
        pub_shm
            .publish_full(&wall, sw, sh, GlassStrength::Balanced, WALLPAPER_BLUR_FLAG_LIVE)
            .unwrap();

        let m = m2().with_style(ButtonStyle::Modern).with_look(ButtonSide::Right, 10);
        let p = Palette::DARK;
        let tw = 800i32;
        let th = 60i32;

        let mut reader = WallpaperBlurReader::at_path(shm_path);
        let mut missing_reader = WallpaperBlurReader::at_path(dir.join("missing.shm"));

        let render_case = |rd: &mut WallpaperBlurReader, sx: i32, sy: i32, active: bool| -> (bool, ShmSurface) {
            let mut surf = ShmSurface::new_offscreen(tw as u32, th as u32);
            let mut scratch = ShmSurface::new_offscreen(tw as u32, th as u32);
            let lk = TitleLook {
                active,
                style: ButtonStyle::Modern,
                glass: Some(TitleGlassKey {
                    screen_x: sx,
                    screen_y: sy,
                    blur_seq: 1,
                    strength: GlassStrength::Balanced.as_u32() as u8,
                    corner_r_milli: 20_000,
                    border_px: 2,
                    g2: true,
                    light: false,
                }),
                ..look(tw)
            };
            let ok = draw_glass(&mut surf, &mut scratch, rd, None, &p, &m, &lk, lk.glass.unwrap());
            (ok, surf)
        };

        // Missing SHM returns false cleanly (graceful fallback).
        let (ok_missing, _) = render_case(&mut missing_reader, 100, 120, true);
        assert!(!ok_missing, "missing wallpaper-blur.shm must fall back cleanly");

        // Active window at x=80 (cyan side) -> right edge at x=880 (emerald side).
        let (ok_a, active_left) = render_case(&mut reader, 80, 120, true);
        assert!(ok_a);
        let p_left = at(&active_left, 60, th / 2);
        let p_mid_right = at(&active_left, 560, th / 2);
        assert!(
            p_left.2 as i32 - p_mid_right.2 as i32 >= 8,
            "left {p_left:?} should carry more blue than right {p_mid_right:?}"
        );
        assert!(
            p_mid_right.1 as i32 - p_left.1 as i32 >= 3 || p_left.2 != p_mid_right.2,
            "titlebar must reflect backdrop gradient: left={p_left:?} right={p_mid_right:?}"
        );

        // Top 1px Fresnel specular highlight makes row 0 brighter than row 3 below it.
        let top_px = at(&active_left, tw / 2, 0);
        let below_px = at(&active_left, tw / 2, 3);
        assert!(
            top_px.0 > below_px.0 && top_px.1 > below_px.1 && top_px.2 > below_px.2,
            "top 1px Fresnel specular highlight {top_px:?} must brighten over {below_px:?}"
        );

        // Inactive window at the exact same screen coordinates is dimmer/calmer while remaining glassy.
        let (ok_i, inactive_left) = render_case(&mut reader, 80, 120, false);
        assert!(ok_i);
        let i_left = at(&inactive_left, 60, th / 2);
        let i_mid_right = at(&inactive_left, 560, th / 2);
        assert_ne!(i_left, i_mid_right, "inactive glass titlebar must still carry backdrop gradient");
        assert!(
            p_left.2 > i_left.2,
            "focused cyan glow {p_left:?} must be stronger/more vibrant than unfocused {i_left:?}"
        );

        // Moving horizontally to x=1060 shifts into the emerald -> violet region (higher red, lower cyan).
        let (ok_m, active_moved) = render_case(&mut reader, 1060, 120, true);
        assert!(ok_m);
        let m_right = at(&active_moved, 560, th / 2);
        assert!(
            m_right.0 as i32 > p_mid_right.0 as i32 + 12,
            "moving right into violet region must increase red: old={p_mid_right:?} moved={m_right:?}"
        );

        drop(pub_shm);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glass_top_corner_patch_bottom_row_matches_straight_edge_without_fresnel_step() {
        use nfua_common_rs::glass::{WallpaperBlurPublisher, WALLPAPER_BLUR_FLAG_LIVE};
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("nfua-wm-glass-seam-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let shm_path = dir.join("wallpaper-blur.shm");

        // Rich dark backdrop so any baked top-row Fresnel white glaze creates a large LSB jump.
        let (sw, sh) = (1920u32, 1080u32);
        let mut wall = vec![0u8; (sw * sh * 4) as usize];
        for px in wall.as_chunks_mut::<4>().0 {
            px[0] = 52;
            px[1] = 28;
            px[2] = 18;
            px[3] = 255;
        }
        let mut pub_shm = WallpaperBlurPublisher::at_path(shm_path.clone());
        pub_shm
            .publish_full(&wall, sw, sh, GlassStrength::Balanced, WALLPAPER_BLUR_FLAG_LIVE)
            .unwrap();

        let m = m2().with_style(ButtonStyle::Modern).with_look_f(ButtonSide::Right, 23.6);
        let border = m.border;
        let rf = 23.6 * 2.0;
        let patch = corner_patch_side_for_f(rf, true);
        let outer = Rect::new(200, 140, 900, 620);
        let tw = outer.w - 2 * border;
        let th = patch + 20;

        let mut reader = WallpaperBlurReader::at_path(shm_path);
        let mut probe = ShmSurface::new_offscreen(1, 3);

        for (light, p) in [(false, Palette::DARK), (true, Palette::LIGHT)] {
            for active in [true, false] {
                let tops = sample_glass_top_interiors_with(
                    &mut reader,
                    &mut probe,
                    outer,
                    border,
                    active,
                    light,
                    GlassStrength::Balanced,
                )
                .expect("sample glass top interiors");

                let mut surf = ShmSurface::new_offscreen(tw as u32, th as u32);
                let mut scratch = ShmSurface::new_offscreen(tw as u32, th as u32);
                let lk = TitleLook {
                    h: th,
                    active,
                    style: ButtonStyle::Modern,
                    glass: Some(TitleGlassKey {
                        screen_x: outer.x + border,
                        screen_y: outer.y + border,
                        blur_seq: 1,
                        strength: GlassStrength::Balanced.as_u32() as u8,
                        corner_r_milli: (rf * 1000.0).round() as i32,
                        border_px: border,
                        g2: true,
                        light,
                    }),
                    ..look(tw)
                };
                assert!(draw_glass(&mut surf, &mut scratch, &mut reader, None, &p, &m, &lk, lk.glass.unwrap()));

                let backdrop = vec![(0u8, 0u8, 0u8); (patch * patch) as usize];
                let corner_bgra = render_aa_corner_bgra_for_f(
                    Corner::TopLeft,
                    rf,
                    patch,
                    border,
                    &backdrop,
                    p.border(active),
                    tops[0],
                    false,
                    None,
                    true,
                );
                let idx = (((patch - 1) * patch + border) * 4) as usize;
                let corner_px = (corner_bgra[idx + 2], corner_bgra[idx + 1], corner_bgra[idx]);
                let straight_px = at(&surf, 0, patch - border);
                let diff = (corner_px.0 as i32 - straight_px.0 as i32)
                    .abs()
                    .max((corner_px.1 as i32 - straight_px.1 as i32).abs())
                    .max((corner_px.2 as i32 - straight_px.2 as i32).abs());
                assert!(
                    diff <= 1,
                    "light={light} active={active}: bottom row corner ({corner_px:?}) vs straight edge ({straight_px:?}) jumped by {diff} LSB"
                );
            }
        }

        drop(pub_shm);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
