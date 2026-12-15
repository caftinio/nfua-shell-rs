//! NFUA OS 5.0 (Titanium Neon C6) Disk Management main window renderer, layout engine,
//! hit-tester, column sorting, contextual pill toolbar, elevated card frames, and
//! Graphical Disk & Partition Map widget.

use std::borrow::Cow;

use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{draw_card, mix_rgb};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::actions::available;
use crate::icons::{
    draw_drive_icon, draw_padlock, draw_sort_arrow, draw_tool_glyph, DriveIconKind, ToolGlyph,
};
use crate::model::{
    format_gb, format_pct, Disk, ItemRef, Layout, Segment, Volume, BASIC_DATA, GIB, MIB,
};
use crate::ntfs_fstab;
use crate::palette::{Palette, Rgb};

pub const TOP_MENU_LABELS: &[&str] = &["File", "Action", "View", "Help"];

pub const VOL_COL_NAMES: &[&str] = &[
    "Volume",
    "Layout",
    "Type",
    "File System",
    "Status",
    "Capacity",
    "Free Space",
    "% Free",
];
pub const VOL_COL_DEFAULT_W: &[i32] = &[165, 68, 56, 136, 190, 90, 116, 108];

pub const DISK_COL_NAMES: &[&str] = &[
    "Disk",
    "Type",
    "Capacity",
    "Unallocated Space",
    "Status",
    "Device Type",
    "Partition Style",
];
pub const DISK_COL_DEFAULT_W: &[i32] = &[95, 76, 94, 158, 90, 102, 114];

fn vol_col_label(col: &'static str) -> &'static str {
    if col == "Volume" && i18n::current_locale() != "en" {
        i18n::tr("Volumes")
    } else {
        i18n::tr(col)
    }
}

fn pane_counts_summary(disks: usize, volumes: usize) -> String {
    if i18n::current_locale() == "en" {
        format!("{disks} disks \u{00b7} {volumes} volumes")
    } else {
        format!(
            "{}: {disks} \u{00b7} {}: {volumes}",
            i18n::tr("Disks"),
            i18n::tr("Volumes")
        )
    }
}

fn disk_display_name(raw: &str) -> String {
    if i18n::current_locale() == "en" {
        raw.to_string()
    } else if let Some(rest) = raw.strip_prefix("Disk ") {
        format!("{} {rest}", i18n::tr("Disk"))
    } else {
        i18n::tr_dyn(raw).into_owned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneView {
    Volumes,
    Disks,
    Graph,
    Hidden,
}

impl PaneView {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Volumes => "volumes",
            Self::Disks => "disks",
            Self::Graph => "graph",
            Self::Hidden => "hidden",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "volumes" => Some(Self::Volumes),
            "disks" => Some(Self::Disks),
            "graph" => Some(Self::Graph),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    pub fn right(self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(self) -> i32 {
        self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolId {
    Open,
    Resize,
    ChangeLetter,
    MountToggle,
    AutoMount,
    Format,
    NewVolume,
    Properties,
    WriteIso,
    Refresh,
}

#[derive(Debug, Clone)]
pub struct ToolButtonHit {
    pub id: ToolId,
    pub rect: Rect,
    pub enabled: bool,
    pub locked: bool,
    pub tooltip: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    None,
    MenuBarItem(usize),
    ToolButton(ToolId),
    Splitter,
    VolHeaderCol(usize),
    VolColResize(usize),
    VolRow(String),
    VolVScrollTrack,
    VolVScrollThumb,
    DiskHeaderCol(usize),
    DiskColResize(usize),
    DiskRow(String),
    DiskVScrollTrack,
    DiskVScrollThumb,
    MapItem(String),
    MapVScrollTrack,
    MapVScrollThumb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollPane {
    Vol,
    Disk,
    Map,
}

#[derive(Debug, Clone)]
pub struct UiState {
    pub top_view: PaneView,
    pub bottom_view: PaneView,
    pub split_ratio: f32,
    pub selected: Option<String>,
    pub focus_pane: FocusPane,
    pub window_focused: bool,
    pub embedded: bool,
    pub hover_menu: Option<usize>,
    pub active_menu: Option<usize>,
    pub hover_tool: Option<ToolId>,
    pub pressed_tool: Option<ToolId>,
    pub hover_splitter: bool,
    pub dragging_splitter: bool,
    pub hover_vol_col_sep: Option<usize>,
    pub hover_disk_col_sep: Option<usize>,
    pub hover_vol_row: Option<String>,
    pub hover_disk_row: Option<String>,
    pub hover_map_item: Option<String>,
    pub hover_scroll: Option<ScrollPane>,
    pub dragging_scroll: Option<ScrollPane>,
    pub vol_sort_col: usize,
    pub vol_sort_asc: bool,
    pub disk_sort_col: usize,
    pub disk_sort_asc: bool,
    pub vol_col_widths: Vec<i32>,
    pub disk_col_widths: Vec<i32>,
    pub vol_scroll_y: i32,
    pub disk_scroll_y: i32,
    pub map_scroll_y: i32,
    pub status_msg: String,
    pub show_focus_rect: bool,
    /// Selection last scrolled into view; a different `selected` makes every pane
    /// scroll its matching row into view on the next frame.
    pub last_revealed: Option<String>,
    /// Pane the selecting click came from: it is not scrolled, so a double-click
    /// always lands on the row the first click picked.
    pub reveal_skip_pane: Option<FocusPane>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            top_view: PaneView::Volumes,
            bottom_view: PaneView::Graph,
            split_ratio: 0.42,
            selected: None,
            focus_pane: FocusPane::Top,
            window_focused: true,
            embedded: false,
            hover_menu: None,
            active_menu: None,
            hover_tool: None,
            pressed_tool: None,
            hover_splitter: false,
            dragging_splitter: false,
            hover_vol_col_sep: None,
            hover_disk_col_sep: None,
            hover_vol_row: None,
            hover_disk_row: None,
            hover_map_item: None,
            hover_scroll: None,
            dragging_scroll: None,
            vol_sort_col: 0,
            vol_sort_asc: true,
            disk_sort_col: 0,
            disk_sort_asc: true,
            vol_col_widths: VOL_COL_DEFAULT_W.to_vec(),
            disk_col_widths: DISK_COL_DEFAULT_W.to_vec(),
            vol_scroll_y: 0,
            disk_scroll_y: 0,
            map_scroll_y: 0,
            status_msg: String::new(),
            show_focus_rect: false,
            last_revealed: None,
            reveal_skip_pane: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct FrameHits {
    pub menubar_rects: Vec<Rect>,
    pub tool_rects: Vec<ToolButtonHit>,
    pub splitter_rect: Option<Rect>,
    pub top_pane_rect: Rect,
    pub bottom_pane_rect: Rect,
    pub vol_header_rects: Vec<Rect>,
    pub vol_resize_rects: Vec<(usize, Rect)>,
    pub vol_row_rects: Vec<(String, Rect)>,
    pub vol_vscroll: Option<VScrollbar>,
    pub vol_vscroll_track: Option<Rect>,
    pub vol_vscroll_thumb: Option<Rect>,
    pub vol_max_scroll: i32,
    pub disk_header_rects: Vec<Rect>,
    pub disk_resize_rects: Vec<(usize, Rect)>,
    pub disk_row_rects: Vec<(String, Rect)>,
    pub disk_vscroll: Option<VScrollbar>,
    pub disk_vscroll_track: Option<Rect>,
    pub disk_vscroll_thumb: Option<Rect>,
    pub disk_max_scroll: i32,
    pub map_item_rects: Vec<(String, Rect, usize, usize)>,
    pub map_rows: Vec<Vec<String>>,
    pub map_vscroll: Option<VScrollbar>,
    pub map_vscroll_track: Option<Rect>,
    pub map_vscroll_thumb: Option<Rect>,
    pub map_max_scroll: i32,
}

impl FrameHits {
    pub fn hit_test(&self, x: i32, y: i32) -> HitTarget {
        for (i, r) in self.menubar_rects.iter().enumerate() {
            if r.contains(x, y) {
                return HitTarget::MenuBarItem(i);
            }
        }
        for tb in &self.tool_rects {
            if tb.rect.contains(x, y) {
                return HitTarget::ToolButton(tb.id);
            }
        }
        if let Some(sr) = self.splitter_rect {
            if sr.contains(x, y) {
                return HitTarget::Splitter;
            }
        }
        for &(col, r) in &self.vol_resize_rects {
            if r.contains(x, y) {
                return HitTarget::VolColResize(col);
            }
        }
        for (col, r) in self.vol_header_rects.iter().enumerate() {
            if r.contains(x, y) {
                return HitTarget::VolHeaderCol(col);
            }
        }
        if let Some(sb) = self.vol_vscroll {
            if sb.hit_thumb(x, y) {
                return HitTarget::VolVScrollThumb;
            }
            if sb.hit_track(x, y) {
                return HitTarget::VolVScrollTrack;
            }
        }
        for (id, r) in &self.vol_row_rects {
            if r.contains(x, y) {
                return HitTarget::VolRow(id.clone());
            }
        }
        for &(col, r) in &self.disk_resize_rects {
            if r.contains(x, y) {
                return HitTarget::DiskColResize(col);
            }
        }
        for (col, r) in self.disk_header_rects.iter().enumerate() {
            if r.contains(x, y) {
                return HitTarget::DiskHeaderCol(col);
            }
        }
        if let Some(sb) = self.disk_vscroll {
            if sb.hit_thumb(x, y) {
                return HitTarget::DiskVScrollThumb;
            }
            if sb.hit_track(x, y) {
                return HitTarget::DiskVScrollTrack;
            }
        }
        for (id, r) in &self.disk_row_rects {
            if r.contains(x, y) {
                return HitTarget::DiskRow(id.clone());
            }
        }
        if let Some(sb) = self.map_vscroll {
            if sb.hit_thumb(x, y) {
                return HitTarget::MapVScrollThumb;
            }
            if sb.hit_track(x, y) {
                return HitTarget::MapVScrollTrack;
            }
        }
        for (id, r, _, _) in &self.map_item_rects {
            if r.contains(x, y) {
                return HitTarget::MapItem(id.clone());
            }
        }
        HitTarget::None
    }

    pub fn tool_hit(&self, id: ToolId) -> Option<&ToolButtonHit> {
        self.tool_rects.iter().find(|t| t.id == id)
    }
}

pub fn px(logical: i32, scale: f32) -> i32 {
    ((logical as f32) * scale).round() as i32
}

pub(crate) fn blend_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    (
        (a.0 as f32 + (b.0 as f32 - a.0 as f32) * t).round() as u8,
        (a.1 as f32 + (b.1 as f32 - a.1 as f32) * t).round() as u8,
        (a.2 as f32 + (b.2 as f32 - a.2 as f32) * t).round() as u8,
    )
}

#[inline]
fn blend_px_buf(buf: &mut [u8], idx: usize, rgb: Rgb, alpha: f32) {
    if alpha >= 0.995 {
        buf[idx] = rgb.2;
        buf[idx + 1] = rgb.1;
        buf[idx + 2] = rgb.0;
        buf[idx + 3] = 255;
    } else if alpha > 0.005 {
        let a = (alpha * 255.0).round() as u32;
        let inv = 255 - a;
        buf[idx] = ((rgb.2 as u32 * a + buf[idx] as u32 * inv + 127) / 255) as u8;
        buf[idx + 1] = ((rgb.1 as u32 * a + buf[idx + 1] as u32 * inv + 127) / 255) as u8;
        buf[idx + 2] = ((rgb.0 as u32 * a + buf[idx + 2] as u32 * inv + 127) / 255) as u8;
        buf[idx + 3] = 255;
    }
}

/// Signed distance to a rounded rectangle centered at `(cx, cy)` with half-size `(hx, hy)` and corner radius `r`.
#[inline]
fn rounded_rect_sdf(px_f: f32, py_f: f32, cx: f32, cy: f32, hx: f32, hy: f32, rad: f32) -> f32 {
    let qx = (px_f - cx).abs() - (hx - rad);
    let qy = (py_f - cy).abs() - (hy - rad);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - rad
}

/// Fill an anti-aliased rounded rectangle.
pub(crate) fn fill_rounded_rect(surf: &mut ShmSurface, r: Rect, radius: i32, rgb: Rgb) {
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    let rad = radius.clamp(0, r.w.min(r.h) / 2);
    if rad <= 0 {
        surf.fill_rect(r.x, r.y, r.w, r.h, rgb);
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = r.x.max(0);
    let y0 = r.y.max(0);
    let x1 = r.right().min(sw);
    let y1 = r.bottom().min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    // Fast interior fill for the middle non-corner rows
    let mid_y0 = (r.y + rad).clamp(y0, y1);
    let mid_y1 = (r.bottom() - rad).clamp(y0, y1);
    if mid_y1 > mid_y0 {
        surf.fill_rect(x0, mid_y0, x1 - x0, mid_y1 - mid_y0, rgb);
    }

    let cx = r.x as f32 + r.w as f32 * 0.5;
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let hx = r.w as f32 * 0.5;
    let hy = r.h as f32 * 0.5;
    let rad_f = rad as f32;
    let buf = surf.pixels_mut();

    for py in (y0..mid_y0).chain(mid_y1..y1) {
        let py_f = py as f32 + 0.5;
        let row_off = (py * sw) as usize;
        // Fast middle span inside the corner bands
        let inner_x0 = (r.x + rad).clamp(x0, x1);
        let inner_x1 = (r.right() - rad).clamp(x0, x1);
        for px_i in inner_x0..inner_x1 {
            let idx = (row_off + px_i as usize) * 4;
            buf[idx] = rgb.2;
            buf[idx + 1] = rgb.1;
            buf[idx + 2] = rgb.0;
            buf[idx + 3] = 255;
        }
        for px_i in (x0..inner_x0).chain(inner_x1..x1) {
            let d = rounded_rect_sdf(px_i as f32 + 0.5, py_f, cx, cy, hx, hy, rad_f);
            let alpha = (0.5 - d).clamp(0.0, 1.0);
            if alpha > 0.005 {
                let idx = (row_off + px_i as usize) * 4;
                blend_px_buf(buf, idx, rgb, alpha);
            }
        }
    }
}

/// Stroke an anti-aliased rounded rectangle inset inside `r`.
pub(crate) fn stroke_rounded_rect(
    surf: &mut ShmSurface,
    r: Rect,
    radius: i32,
    thickness: i32,
    rgb: Rgb,
) {
    if r.w <= 0 || r.h <= 0 || thickness <= 0 {
        return;
    }
    let rad = radius.clamp(0, r.w.min(r.h) / 2);
    if rad <= 0 {
        surf.stroke_rect(r.x, r.y, r.w, r.h, thickness, rgb);
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = r.x.max(0);
    let y0 = r.y.max(0);
    let x1 = r.right().min(sw);
    let y1 = r.bottom().min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let cx = r.x as f32 + r.w as f32 * 0.5;
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let hx = r.w as f32 * 0.5;
    let hy = r.h as f32 * 0.5;
    let rad_f = rad as f32;
    let t_f = thickness as f32;
    let buf = surf.pixels_mut();

    let inner_top = r.y + rad.max(thickness);
    let inner_bot = r.bottom() - rad.max(thickness);
    let inner_left = r.x + thickness;
    let inner_right = r.right() - thickness;

    for py in y0..y1 {
        let py_f = py as f32 + 0.5;
        let row_off = (py * sw) as usize;
        let in_mid_y = py >= inner_top && py < inner_bot;
        for px_i in x0..x1 {
            if in_mid_y && px_i >= inner_left && px_i < inner_right {
                continue;
            }
            let d = rounded_rect_sdf(px_i as f32 + 0.5, py_f, cx, cy, hx, hy, rad_f);
            let outer_a = (0.5 - d).clamp(0.0, 1.0);
            let inner_a = (0.5 - (d + t_f)).clamp(0.0, 1.0);
            let alpha = (outer_a - inner_a).clamp(0.0, 1.0);
            if alpha > 0.005 {
                let idx = (row_off + px_i as usize) * 4;
                blend_px_buf(buf, idx, rgb, alpha);
            }
        }
    }
}

/// Fill a top accent stripe of height `bar_h` clipped cleanly to the rounded top corners of `r`.
pub(crate) fn fill_rounded_top_bar(
    surf: &mut ShmSurface,
    r: Rect,
    bar_h: i32,
    radius: i32,
    rgb: Rgb,
) {
    if r.w <= 0 || r.h <= 0 || bar_h <= 0 {
        return;
    }
    let bh = bar_h.min(r.h);
    let rad = radius.clamp(0, r.w.min(r.h) / 2);
    if rad <= 0 {
        surf.fill_rect(r.x, r.y, r.w, bh, rgb);
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = r.x.max(0);
    let y0 = r.y.max(0);
    let x1 = r.right().min(sw);
    let y1 = (r.y + bh).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let cx = r.x as f32 + r.w as f32 * 0.5;
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let hx = r.w as f32 * 0.5;
    let hy = r.h as f32 * 0.5;
    let rad_f = rad as f32;
    let buf = surf.pixels_mut();

    for py in y0..y1 {
        let py_f = py as f32 + 0.5;
        let row_off = (py * sw) as usize;
        for px_i in x0..x1 {
            let d = rounded_rect_sdf(px_i as f32 + 0.5, py_f, cx, cy, hx, hy, rad_f);
            let alpha = (0.5 - d).clamp(0.0, 1.0);
            if alpha > 0.005 {
                let idx = (row_off + px_i as usize) * 4;
                blend_px_buf(buf, idx, rgb, alpha);
            }
        }
    }
}

/// Fill an anti-aliased circle.
pub(crate) fn fill_circle(surf: &mut ShmSurface, cx: f32, cy: f32, radius: f32, rgb: Rgb) {
    if radius <= 0.0 {
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = ((cx - radius - 1.0).floor() as i32).max(0);
    let y0 = ((cy - radius - 1.0).floor() as i32).max(0);
    let x1 = ((cx + radius + 1.0).ceil() as i32).min(sw);
    let y1 = ((cy + radius + 1.0).ceil() as i32).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let dy = py as f32 + 0.5 - cy;
        let row_off = (py * sw) as usize;
        for px_i in x0..x1 {
            let dx = px_i as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let alpha = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if alpha > 0.005 {
                let idx = (row_off + px_i as usize) * 4;
                blend_px_buf(buf, idx, rgb, alpha);
            }
        }
    }
}

/// Mask out pixels in the four `rad x rad` outer corner regions of `r` with `outer_bg`
/// so scrolled rectangular row/map content respects crisp rounded inner wells.
pub(crate) fn mask_rounded_outer_corners(surf: &mut ShmSurface, r: Rect, radius: i32, outer_bg: Rgb) {
    let rad = radius.clamp(0, r.w.min(r.h) / 2);
    if rad <= 0 {
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = r.x.max(0);
    let y0 = r.y.max(0);
    let x1 = r.right().min(sw);
    let y1 = r.bottom().min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let cx = r.x as f32 + r.w as f32 * 0.5;
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let hx = r.w as f32 * 0.5;
    let hy = r.h as f32 * 0.5;
    let rad_f = rad as f32;
    let mid_y0 = (r.y + rad).clamp(y0, y1);
    let mid_y1 = (r.bottom() - rad).clamp(y0, y1);
    let inner_x0 = (r.x + rad).clamp(x0, x1);
    let inner_x1 = (r.right() - rad).clamp(x0, x1);
    let buf = surf.pixels_mut();

    for py in (y0..mid_y0).chain(mid_y1..y1) {
        let py_f = py as f32 + 0.5;
        let row_off = (py * sw) as usize;
        for px_i in (x0..inner_x0).chain(inner_x1..x1) {
            let d = rounded_rect_sdf(px_i as f32 + 0.5, py_f, cx, cy, hx, hy, rad_f);
            let out_a = (d + 0.5).clamp(0.0, 1.0);
            if out_a > 0.005 {
                let idx = (row_off + px_i as usize) * 4;
                blend_px_buf(buf, idx, outer_bg, out_a);
            }
        }
    }
}

/// Draw an elevated NFUA 5.0 pane card with a 3px accent bar, bold title, optional
/// right-side summary badge, and return the inner well rect below the card header.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_pane_card_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    title: &str,
    summary_pill: &str,
    active_focus: bool,
    scale: f32,
    pal: &Palette,
) -> Rect {
    draw_card(surf, r.x, r.y, r.w, r.h, scale, &pal.tok);
    let pad_x = px(12, scale);
    let pad_top = px(9, scale);
    let head_h = px(22, scale);
    let bar_w = px(3, scale).max(2);
    let bar_r = Rect::new(r.x + pad_x, r.y + pad_top + px(2, scale), bar_w, px(16, scale));
    let bar_col = if active_focus {
        pal.accent
    } else {
        mix_rgb(pal.accent, pal.text_dim, 0.38)
    };
    fill_rounded_rect(surf, bar_r, (bar_w / 2).max(1), bar_col);

    let title_lpx = 12.5f32;
    let tx = bar_r.right() + px(8, scale);
    let ty = text.optical_baseline_y(r.y + pad_top, head_h, title_lpx, scale, FontRole::UiBold);

    let sum_w = if !summary_pill.is_empty() {
        let sm_lm = text.layout_line(summary_pill, 10.5, scale, FontRole::UiBold);
        let sw = (sm_lm.width_phys + px(14, scale)).min((r.w / 3).max(px(40, scale)));
        draw_badge_pill(
            surf,
            text,
            r.right() - pad_x - sw,
            r.y + pad_top + head_h / 2,
            sw,
            summary_pill,
            pal.badge_neutral_bg,
            pal.badge_neutral_fg,
            10.5,
            scale,
        )
    } else {
        0
    };

    let max_tr = r.right() - pad_x - if sum_w > 0 { sum_w + px(8, scale) } else { 0 };
    let shown = elide_dots(text, title, (max_tr - tx).max(20), title_lpx, scale, FontRole::UiBold);
    surf.draw_text(text, tx, ty, max_tr, &shown, title_lpx, scale, FontRole::UiBold, pal.text);

    let top = r.y + pad_top + head_h + px(6, scale);
    let bot = r.bottom() - px(10, scale);
    Rect::new(r.x + pad_x, top, (r.w - pad_x * 2).max(12), (bot - top).max(20))
}

/// Choose distinct badge pill colors for a filesystem display string.
pub(crate) fn fs_badge_colors(fs: &str, pal: &Palette) -> (Rgb, Rgb) {
    let low = fs.to_ascii_lowercase();
    if low.starts_with("ext") {
        (pal.badge_blue_bg, pal.badge_blue_fg)
    } else if low.starts_with("ntfs") {
        (pal.badge_cyan_bg, pal.badge_cyan_fg)
    } else if low.starts_with("fat") || low == "vfat" {
        (pal.badge_amber_bg, pal.badge_amber_fg)
    } else if low.contains("exfat") {
        (pal.badge_teal_bg, pal.badge_teal_fg)
    } else if low.contains("btrfs") {
        (pal.badge_green_bg, pal.badge_green_fg)
    } else if low.contains("swap") || low.contains("luks") || low.contains("xfs") {
        (pal.badge_purple_bg, pal.badge_purple_fg)
    } else {
        (pal.badge_neutral_bg, pal.badge_neutral_fg)
    }
}

/// Choose a clean interface/media pill label and colors for a disk card.
pub(crate) fn disk_bus_pill(d: &Disk, pal: &Palette) -> (&'static str, Rgb, Rgb) {
    if d.is_rom {
        ("DVD", pal.badge_neutral_bg, pal.badge_neutral_fg)
    } else if d.tran == "nvme" {
        ("NVMe", pal.badge_cyan_bg, pal.badge_cyan_fg)
    } else if d.tran == "usb" {
        ("USB", pal.badge_amber_bg, pal.badge_amber_fg)
    } else if d.tran == "mmc" {
        ("SD", pal.badge_amber_bg, pal.badge_amber_fg)
    } else if d.rota {
        ("HDD", pal.badge_neutral_bg, pal.badge_neutral_fg)
    } else {
        ("SSD", pal.badge_green_bg, pal.badge_green_fg)
    }
}

/// Choose distinct partition accent stripe color:
/// - Amber: EFI System / Recovery
/// - Violet: Linux Swap
/// - Emerald: Basic Data / Data partitions
/// - Blue: Primary / OS / Linux Root partitions
pub(crate) fn volume_band_color(v: &Volume, pal: &Palette) -> Rgb {
    if v.is_efi() || v.part_kind() == "Recovery Partition" {
        pal.band_efi
    } else if v.swap || v.fstype == "swap" {
        pal.band_swap
    } else if v.parttype == BASIC_DATA
        || matches!(v.fstype.as_str(), "ntfs" | "ntfs3" | "exfat" | "vfat")
    {
        pal.band_data
    } else {
        pal.band_primary
    }
}

pub(crate) fn usage_bar_color(used_frac: f64, pal: &Palette) -> Rgb {
    if used_frac >= 0.92 {
        pal.usage_crit
    } else if used_frac >= 0.80 {
        pal.usage_warn
    } else {
        pal.usage_fill
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_badge_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    cy: i32,
    max_w: i32,
    label: &str,
    bg: Rgb,
    fg: Rgb,
    font_lpx: f32,
    scale: f32,
) -> i32 {
    draw_badge_pill_pad(surf, text, x, cy, max_w, label, bg, fg, font_lpx, 7, 19, scale)
}

#[allow(clippy::too_many_arguments)]
fn draw_badge_pill_pad(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    cy: i32,
    max_w: i32,
    label: &str,
    bg: Rgb,
    fg: Rgb,
    font_lpx: f32,
    pad_lpx: i32,
    h_lpx: i32,
    scale: f32,
) -> i32 {
    if label.is_empty() || max_w < px(14, scale) {
        return 0;
    }
    let one = px(1, scale).max(1);
    let pad_x = px(pad_lpx, scale);
    let h = px(h_lpx, scale);
    let shown = elide_dots(
        text,
        label,
        (max_w - pad_x * 2).max(0),
        font_lpx,
        scale,
        FontRole::UiBold,
    );
    let lm = text.layout_line(&shown, font_lpx, scale, FontRole::UiBold);
    let pw = (lm.width_phys + pad_x * 2).min(max_w);
    let r = Rect::new(x, cy - h / 2, pw, h);
    let rad = px(5, scale).min(h / 2);
    fill_rounded_rect(surf, r, rad, bg);
    stroke_rounded_rect(surf, r, rad, one, mix_rgb(bg, fg, 0.24));
    let tx = r.x + ((r.w - lm.width_phys) / 2).max(pad_x);
    let ty = text.optical_baseline_y(r.y, r.h, font_lpx, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        tx,
        ty,
        r.right() - pad_x + 1,
        &shown,
        font_lpx,
        scale,
        FontRole::UiBold,
        fg,
    );
    pw
}

fn format_compact_cap(n: u64, ultra: bool) -> String {
    if n < GIB {
        let mb = ((n as f64) / (MIB as f64)).round() as u64;
        if ultra {
            format!("{mb}M")
        } else {
            format!("{mb} MB")
        }
    } else {
        let gb = (n as f64) / (GIB as f64);
        if ultra {
            format!("{gb:.0}G")
        } else {
            format!("{gb:.1} GB")
        }
    }
}

/// Scroll offset that shows the item at content offset `top` (height `h`) inside a
/// viewport of `view_h`, moving as little as possible from `cur`.
pub fn reveal_scroll(cur: i32, top: i32, h: i32, view_h: i32, max_scroll: i32) -> i32 {
    let mut s = cur;
    if top < s || h >= view_h {
        s = top;
    } else if top + h > s + view_h {
        s = top + h - view_h;
    }
    s.clamp(0, max_scroll.max(0))
}

pub(crate) fn wants_reveal(ui: &UiState, pane_slot: FocusPane) -> bool {
    ui.selected.is_some()
        && ui.selected != ui.last_revealed
        && ui.reveal_skip_pane != Some(pane_slot)
}

pub fn sorted_volumes<'a>(lay: &'a Layout, col: usize, asc: bool) -> Vec<&'a Volume> {
    let mut vols: Vec<&'a Volume> = lay.volumes.iter().collect();
    vols.sort_by(|a, b| {
        let ord = match col {
            0 => a
                .name()
                .to_ascii_lowercase()
                .cmp(&b.name().to_ascii_lowercase()),
            1 => a.layout_str().cmp(b.layout_str()),
            2 => a.vtype_str().cmp(b.vtype_str()),
            3 => a
                .fs_name()
                .to_ascii_lowercase()
                .cmp(&b.fs_name().to_ascii_lowercase()),
            4 => a
                .status()
                .to_ascii_lowercase()
                .cmp(&b.status().to_ascii_lowercase()),
            5 => a.capacity().cmp(&b.capacity()),
            6 => {
                let fa = a.free().map(|x| x as i128).unwrap_or(-1);
                let fb = b.free().map(|x| x as i128).unwrap_or(-1);
                fa.cmp(&fb)
            }
            7 => {
                let pa = a
                    .free()
                    .filter(|_| a.capacity() > 0)
                    .map(|f| (f as f64) / (a.capacity() as f64))
                    .unwrap_or(-1.0);
                let pb = b
                    .free()
                    .filter(|_| b.capacity() > 0)
                    .map(|f| (f as f64) / (b.capacity() as f64))
                    .unwrap_or(-1.0);
                pa.partial_cmp(&pb).unwrap_or(std::cmp::Ordering::Equal)
            }
            _ => std::cmp::Ordering::Equal,
        };
        let ord = if ord == std::cmp::Ordering::Equal {
            a.name()
                .to_ascii_lowercase()
                .cmp(&b.name().to_ascii_lowercase())
        } else {
            ord
        };
        if asc {
            ord
        } else {
            ord.reverse()
        }
    });
    vols
}

/// Row of the disk that holds item `id` (the disk itself, one of its volumes, or a gap).
pub fn disk_index_of(lay: &Layout, disks: &[&Disk], id: &str) -> Option<usize> {
    let disk_id = match lay.item(id)? {
        ItemRef::Disk(d) => d.id.clone(),
        ItemRef::Volume(v) => v.disk_id.clone(),
        ItemRef::Gap(_, d) => d.id.clone(),
    };
    disks.iter().position(|d| d.id == disk_id)
}

pub fn sorted_disks<'a>(lay: &'a Layout, col: usize, asc: bool) -> Vec<&'a Disk> {
    let mut ds: Vec<&'a Disk> = lay.all_disks().collect();
    ds.sort_by(|a, b| {
        let ord = match col {
            0 => (a.is_rom, a.number).cmp(&(b.is_rom, b.number)),
            1 => a.dtype().cmp(b.dtype()),
            2 => a.size.cmp(&b.size),
            3 => a.unallocated().cmp(&b.unallocated()),
            4 => a.status().cmp(b.status()),
            5 => a.device_type().cmp(&b.device_type()),
            6 => a.style().cmp(b.style()),
            _ => std::cmp::Ordering::Equal,
        };
        if asc {
            ord
        } else {
            ord.reverse()
        }
    });
    ds
}

pub fn elide_dots(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> String {
    if max_w <= 0 || s.is_empty() {
        return String::new();
    }
    let full = text.layout_line(s, logical_px, scale, role);
    if full.width_phys <= max_w {
        return s.to_string();
    }
    let dots = "...";
    let dots_w = text.layout_line(dots, logical_px, scale, role).width_phys;
    if dots_w >= max_w {
        return dots.to_string();
    }
    let budget = max_w - dots_w;
    let mut cut = 0usize;
    for (i, g) in full.glyphs.iter().enumerate() {
        let right = g.x_phys + g.advance_phys.max(g.left_phys + g.width_phys as i32);
        if right <= budget {
            cut = i + 1;
        } else {
            break;
        }
    }
    let mut out: String = s.chars().take(cut).collect();
    while out.ends_with(' ') {
        out.pop();
    }
    out.push_str(dots);
    out
}

#[allow(clippy::too_many_arguments)]
fn draw_clipped_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y_top: i32,
    max_w: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
    right_align: bool,
) {
    if max_w <= 0 || s.is_empty() {
        return;
    }
    let shown = elide_dots(text, s, max_w, logical_px, scale, role);
    let lay = text.layout_line(&shown, logical_px, scale, role);
    let draw_x = if right_align {
        (x + max_w - lay.width_phys).max(x)
    } else {
        x
    };
    let baseline = y_top + lay.ascent_phys;
    surf.draw_text(
        text,
        draw_x,
        baseline,
        x + max_w,
        &shown,
        logical_px,
        scale,
        role,
        color,
    );
}

/// Draw diagonal 45° hatch lines clipped to `clip`.
pub fn draw_hatch(surf: &mut ShmSurface, clip: Rect, step: i32, thickness: i32, color: Rgb) {
    if clip.w <= 0 || clip.h <= 0 {
        return;
    }
    let step = step.max(4);
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = clip.x.max(0);
    let y0 = clip.y.max(0);
    let x1 = clip.right().min(sw);
    let y1 = clip.bottom().min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let buf = surf.pixels_mut();
    let t = thickness.max(1);
    for py in y0..y1 {
        let dy = py - clip.y;
        let row_off = (py * sw) as usize;
        for px_i in x0..x1 {
            let dx = px_i - clip.x;
            let m = (dx + dy).rem_euclid(step);
            if m < t {
                let idx = (row_off + px_i as usize) * 4;
                buf[idx] = color.2;
                buf[idx + 1] = color.1;
                buf[idx + 2] = color.0;
                buf[idx + 3] = 255;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_vscrollbar(
    surf: &mut ShmSurface,
    track: Rect,
    scroll_y: i32,
    content_h: i32,
    viewport_h: i32,
    scale: f32,
    pal: &Palette,
    active: bool,
) -> Option<(VScrollbar, Rect)> {
    let min_thumb = px(28, scale);
    let min_hit_w = (14.0 * scale).round() as i32;
    let sb = VScrollbar::compute(
        track.x,
        track.y,
        track.w,
        track.h,
        viewport_h,
        content_h,
        scroll_y,
        min_thumb,
        min_hit_w,
    )?;
    surf.fill_rect(track.x, track.y, track.w, track.h, pal.scroll_track);
    let inset = px(3, scale).max(2);
    let thumb = Rect::new(
        track.x + inset,
        sb.thumb_y,
        (track.w - 2 * inset).max(4),
        sb.thumb_h,
    );
    let col = if active {
        pal.scroll_thumb_hover
    } else {
        pal.scroll_thumb
    };
    fill_rounded_rect(surf, thumb, thumb.w / 2, col);
    Some((sb, thumb))
}

struct ToolbarSpec {
    id: ToolId,
    glyph: ToolGlyph,
    label: String,
    enabled: bool,
    locked: bool,
    primary: bool,
    danger: bool,
    tooltip: Option<String>,
}

fn build_toolbar_specs(lay: &Layout, selected: Option<&str>, compact: bool) -> Vec<ToolbarSpec> {
    let sel_item = selected.and_then(|id| lay.item(id));

    // 1. Open
    let (open_en, open_tip) = match &sel_item {
        Some(ItemRef::Volume(v)) if v.mounted() => (true, None),
        Some(ItemRef::Volume(_)) => (false, Some(i18n::tr("Mount this volume first to open it.").into())),
        _ => (false, Some(i18n::tr("Select a mounted volume to open it.").into())),
    };

    // 2. Resize (unified Shrink / Extend)
    let (resize_en, resize_locked, resize_tip) = match &sel_item {
        Some(item @ ItemRef::Volume(v)) => {
            let s_why = available(lay, item, "shrink");
            let e_why = available(lay, item, "extend");
            let locked = v.protected() || !v.disk_refuse.is_empty();
            if s_why.is_none() || e_why.is_none() {
                (true, false, None)
            } else {
                let tip = s_why.or(e_why).map(|s| i18n::tr_dyn(&s).into_owned());
                (false, locked, tip)
            }
        }
        Some(ItemRef::Disk(d)) if d.protected() => (
            false,
            true,
            Some(i18n::tr("Protected (Tier A): select a non-system volume to resize.").into()),
        ),
        _ => (false, false, Some(i18n::tr("Select a volume to shrink or extend.").into())),
    };

    // 3. Change Letter
    let (letter_en, letter_locked, letter_tip) = match &sel_item {
        Some(item @ ItemRef::Volume(v)) => {
            let why = available(lay, item, "paths");
            let locked = v.protected();
            (why.is_none(), locked && why.is_some(), why.map(|s| i18n::tr_dyn(&s).into_owned()))
        }
        _ => (
            false,
            false,
            Some(i18n::tr("Select a volume to change its drive letter or paths.").into()),
        ),
    };

    // 4. Mount / Unmount
    let (mount_lbl, mount_en, mount_locked, mount_tip) = match &sel_item {
        Some(item @ ItemRef::Volume(v)) => {
            if v.mounted() {
                let why = available(lay, item, "unmount");
                let locked = v.protected();
                (
                    i18n::tr("Unmount").to_string(),
                    why.is_none(),
                    locked && why.is_some(),
                    why.map(|s| i18n::tr_dyn(&s).into_owned()),
                )
            } else {
                let why = available(lay, item, "mount");
                (
                    i18n::tr("Mount").to_string(),
                    why.is_none(),
                    false,
                    why.map(|s| i18n::tr_dyn(&s).into_owned()),
                )
            }
        }
        _ => (
            i18n::tr("Mount").to_string(),
            false,
            false,
            Some(i18n::tr("Select a volume to mount or unmount it.").into()),
        ),
    };

    // 4b. Auto-mount at boot (for games & apps)
    let (auto_en, auto_locked, auto_tip) = match &sel_item {
        Some(ItemRef::Volume(v)) => {
            let st = ntfs_fstab::automount_status(v, false);
            let locked = v.protected() || v.is_efi() || v.swap;
            let tip = if st.eligible {
                Some(i18n::tr("Auto-mount at boot (for games & apps)").into())
            } else {
                Some(i18n::tr_dyn(&st.why).into_owned())
            };
            (st.eligible, locked && !st.eligible, tip)
        }
        _ => (
            false,
            false,
            Some(i18n::tr("Select a data volume to configure auto-mount at boot (for games & apps).").into()),
        ),
    };

    // 5. Format
    let (fmt_en, fmt_locked, fmt_tip) = match &sel_item {
        Some(item @ ItemRef::Volume(v)) => {
            let why = available(lay, item, "format");
            let locked = v.protected();
            (why.is_none(), locked && why.is_some(), why.map(|s| i18n::tr_dyn(&s).into_owned()))
        }
        Some(ItemRef::Disk(d)) if d.protected() => (
            false,
            true,
            Some(i18n::tr("Protected (Tier A): the running system disk cannot be formatted.").into()),
        ),
        _ => (false, false, Some(i18n::tr("Select a volume to format.").into())),
    };

    // 6. New Volume
    let (new_en, new_locked, new_tip) = match &sel_item {
        Some(item @ ItemRef::Gap(g, _)) => {
            let why = available(lay, item, "new");
            let locked = !g.disk_refuse.is_empty();
            (why.is_none(), locked && why.is_some(), why.map(|s| i18n::tr_dyn(&s).into_owned()))
        }
        _ => (
            false,
            false,
            Some(i18n::tr("Select unallocated space to create a new volume.").into()),
        ),
    };

    // 7. Properties
    let (props_en, props_tip) = match &sel_item {
        Some(ItemRef::Disk(_)) | Some(ItemRef::Volume(_)) => (true, None),
        _ => (
            false,
            Some(i18n::tr("Select a disk or volume to view its properties.").into()),
        ),
    };

    vec![
        ToolbarSpec {
            id: ToolId::Open,
            glyph: ToolGlyph::Open,
            label: i18n::tr("Open").into(),
            enabled: open_en,
            locked: false,
            primary: false,
            danger: false,
            tooltip: open_tip,
        },
        ToolbarSpec {
            id: ToolId::Resize,
            glyph: ToolGlyph::Resize,
            label: if compact && i18n::current_locale() == "uk" {
                "Розмір".into()
            } else {
                i18n::tr("Resize").into()
            },
            enabled: resize_en,
            locked: resize_locked,
            primary: false,
            danger: false,
            tooltip: resize_tip,
        },
        ToolbarSpec {
            id: ToolId::ChangeLetter,
            glyph: ToolGlyph::Letter,
            label: if compact { i18n::tr("Letter").into() } else { i18n::tr("Change Letter").into() },
            enabled: letter_en,
            locked: letter_locked,
            primary: false,
            danger: false,
            tooltip: letter_tip,
        },
        ToolbarSpec {
            id: ToolId::MountToggle,
            glyph: ToolGlyph::Mount,
            label: mount_lbl,
            enabled: mount_en,
            locked: mount_locked,
            primary: false,
            danger: false,
            tooltip: mount_tip,
        },
        ToolbarSpec {
            id: ToolId::AutoMount,
            glyph: ToolGlyph::Mount,
            label: if compact {
                if i18n::current_locale() == "uk" {
                    "Автомонт.".into()
                } else {
                    i18n::tr("Auto-Mount").into()
                }
            } else {
                i18n::tr("Auto-Mount at Boot").into()
            },
            enabled: auto_en,
            locked: auto_locked,
            primary: false,
            danger: false,
            tooltip: auto_tip,
        },
        ToolbarSpec {
            id: ToolId::Format,
            glyph: ToolGlyph::Format,
            label: i18n::tr("Format").into(),
            enabled: fmt_en,
            locked: fmt_locked,
            primary: false,
            danger: true,
            tooltip: fmt_tip,
        },
        ToolbarSpec {
            id: ToolId::NewVolume,
            glyph: ToolGlyph::NewVol,
            label: if compact { i18n::tr("New Vol").into() } else { i18n::tr("New Volume").into() },
            enabled: new_en,
            locked: new_locked,
            primary: new_en,
            danger: false,
            tooltip: new_tip,
        },
        ToolbarSpec {
            id: ToolId::Properties,
            glyph: ToolGlyph::Properties,
            label: i18n::tr("Properties").into(),
            enabled: props_en,
            locked: false,
            primary: false,
            danger: false,
            tooltip: props_tip,
        },
        ToolbarSpec {
            id: ToolId::WriteIso,
            glyph: ToolGlyph::Usb,
            label: if compact { i18n::tr("Write USB").into() } else { i18n::tr("Write ISO to USB").into() },
            enabled: true,
            locked: false,
            primary: false,
            danger: false,
            tooltip: None,
        },
    ]
}

#[allow(clippy::too_many_arguments)]
fn draw_toolbar_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    glyph: ToolGlyph,
    label: &str,
    enabled: bool,
    locked: bool,
    primary: bool,
    danger: bool,
    hovered: bool,
    pressed: bool,
    scale: f32,
    pal: &Palette,
) {
    let one = px(1, scale).max(1);
    let rad = r.h / 2;
    let font_lpx = 11.5f32;
    let active_press = enabled && pressed && hovered;

    let (bg, border, fg, on_accent) = if !enabled {
        (
            pal.pill_disabled_bg,
            if locked && hovered {
                pal.warn_border
            } else if hovered {
                pal.border
            } else {
                pal.line
            },
            pal.disabled_text,
            false,
        )
    } else if danger {
        if active_press {
            (pal.bad, pal.bad, pal.on_accent, true)
        } else if hovered {
            (
                blend_rgb(pal.bad, pal.pill_bg, 0.78),
                pal.bad,
                pal.bad,
                false,
            )
        } else {
            (
                blend_rgb(pal.bad, pal.pill_bg, 0.89),
                blend_rgb(pal.bad, pal.pill_border, 0.45),
                pal.bad,
                false,
            )
        }
    } else if primary {
        let base = if active_press {
            blend_rgb(pal.accent, (0, 0, 0), 0.14)
        } else if hovered {
            blend_rgb(pal.accent, (255, 255, 255), 0.14)
        } else {
            pal.accent
        };
        (base, base, pal.on_accent, true)
    } else if active_press {
        (pal.pressed, pal.accent, pal.text, false)
    } else if hovered {
        (pal.button_hover, pal.tb_hover_border, pal.text, false)
    } else {
        (pal.pill_bg, pal.pill_border, pal.text, false)
    };

    fill_rounded_rect(surf, r, rad, bg);
    stroke_rounded_rect(surf, r, rad, one, border);

    let ic = px(13, scale);
    let pad_l = px(8, scale);
    let gap = px(5, scale);
    let iy = r.y + (r.h - ic) / 2;
    if locked {
        draw_padlock(surf, r.x + pad_l, iy, ic);
    } else if danger && enabled && !on_accent {
        let mut danger_pal = *pal;
        danger_pal.glyph = pal.bad;
        danger_pal.glyph_blue = pal.bad;
        draw_tool_glyph(surf, r.x + pad_l, iy, ic, glyph, enabled, false, &danger_pal);
    } else {
        draw_tool_glyph(surf, r.x + pad_l, iy, ic, glyph, enabled, on_accent, pal);
    }

    let role = if primary { FontRole::UiBold } else { FontRole::UiRegular };
    let tx = r.x + pad_l + ic + gap;
    let ty = text.optical_baseline_y(r.y, r.h, font_lpx, scale, role);
    surf.draw_text(
        text,
        tx,
        ty,
        r.right() - px(4, scale),
        label,
        font_lpx,
        scale,
        role,
        fg,
    );
}

/// Render the entire modern Disk Management main window into `surf` and return hit geometry.
pub fn render_main_window(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    lay: &Layout,
    ui: &mut UiState,
    scale: f32,
    pal: &Palette,
) -> FrameHits {
    let mut hits = FrameHits::default();
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let one = px(1, scale).max(1);
    let font_lpx = 12.0f32;
    let logical_w = (w as f32 / scale).round() as i32;

    surf.clear(pal.window);

    let mut y = 0;

    // 1. Menu Bar & 2. Modern Contextual Action Toolbar (hidden when embedded in Computer Management)
    if !ui.embedded {
        let mb_h = px(24, scale);
        surf.fill_rect(0, y, w, mb_h, pal.toolbar_bg);
        let mut mx = px(6, scale);
        let pad_x = px(8, scale);
        let lm = text.layout_line(i18n::tr("File"), font_lpx, scale, FontRole::UiRegular);
        let text_top = y + (mb_h - lm.line_height_phys) / 2;

        for (i, &raw_label) in TOP_MENU_LABELS.iter().enumerate() {
            let label = i18n::tr(raw_label);
            let lw = text
                .layout_line(label, font_lpx, scale, FontRole::UiRegular)
                .width_phys;
            let item_w = lw + pad_x * 2;
            let r = Rect::new(mx, y + px(2, scale), item_w, mb_h - px(4, scale));
            if ui.active_menu == Some(i) {
                fill_rounded_rect(surf, r, px(4, scale), pal.hover_list);
            } else if ui.hover_menu == Some(i) {
                fill_rounded_rect(surf, r, px(4, scale), pal.hover);
            }
            surf.draw_text(
                text,
                mx + pad_x,
                text_top + lm.ascent_phys,
                r.right(),
                label,
                font_lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            hits.menubar_rects.push(Rect::new(mx, y, item_w, mb_h));
            mx += item_w + px(2, scale);
        }
        y += mb_h;
        surf.fill_rect(0, y - one, w, one, pal.line);

        // 2. Modern Contextual Action Toolbar
        let tb_h = px(42, scale);
        surf.fill_rect(0, y, w, tb_h, pal.toolbar_bg);
        surf.fill_rect(0, y + tb_h - one, w, one, pal.line);

        let pill_h = px(28, scale);
        let pill_y = y + (tb_h - one - pill_h) / 2;
        let ic = px(13, scale);
        let pad_l = px(10, scale);
        let pad_r = px(12, scale);
        let ic_gap = px(5, scale);
        let btn_gap = px(6, scale);
        let tb_font = 11.5f32;

        // Right-aligned Refresh pill
        let ref_lbl = i18n::tr("Refresh");
        let ref_tw = text
            .layout_line(ref_lbl, tb_font, scale, FontRole::UiRegular)
            .width_phys;
        let ref_w = pad_l + ic + ic_gap + ref_tw + pad_r;
        let ref_r = Rect::new(w - px(10, scale) - ref_w, pill_y, ref_w, pill_h);
        draw_toolbar_pill(
            surf,
            text,
            ref_r,
            ToolGlyph::Refresh,
            ref_lbl,
            true,
            false,
            false,
            false,
            ui.hover_tool == Some(ToolId::Refresh),
            ui.pressed_tool == Some(ToolId::Refresh),
            scale,
            pal,
        );
        hits.tool_rects.push(ToolButtonHit {
            id: ToolId::Refresh,
            rect: ref_r,
            enabled: true,
            locked: false,
            tooltip: None,
        });

        // Left contextual action pills — measure full translated width first so
        // long localized labels automatically switch to compact before any button is dropped.
        let left_margin = px(10, scale);
        let max_right = ref_r.x - px(10, scale);
        let avail_w = (max_right - left_margin).max(0);
        let mut compact = logical_w < 890;
        let mut specs = build_toolbar_specs(lay, ui.selected.as_deref(), compact);
        if !compact {
            let full_w = measure_toolbar_width(
                text, &specs, tb_font, scale, pad_l, ic, ic_gap, pad_r, btn_gap,
            );
            if full_w > avail_w {
                compact = true;
                specs = build_toolbar_specs(lay, ui.selected.as_deref(), true);
            }
        }
        let (use_pad_l, use_pad_r, use_btn_gap) = if compact {
            (px(8, scale), px(10, scale), px(5, scale))
        } else {
            (pad_l, pad_r, btn_gap)
        };
        let mut bx = left_margin;
        for spec in specs {
            let bw = toolbar_pill_width(text, &spec, tb_font, scale, use_pad_l, ic, ic_gap, use_pad_r);
            if bx + bw > max_right {
                break;
            }
            let r = Rect::new(bx, pill_y, bw, pill_h);
            draw_toolbar_pill(
                surf,
                text,
                r,
                spec.glyph,
                &spec.label,
                spec.enabled,
                spec.locked,
                spec.primary,
                spec.danger,
                ui.hover_tool == Some(spec.id),
                ui.pressed_tool == Some(spec.id),
                scale,
                pal,
            );
            hits.tool_rects.push(ToolButtonHit {
                id: spec.id,
                rect: r,
                enabled: spec.enabled,
                locked: spec.locked,
                tooltip: spec.tooltip,
            });
            bx += bw + use_btn_gap;
        }
        y += tb_h;
    }

    // 3. Status Bar geometry (at bottom)
    let sb_h = px(28, scale);
    let panes_top = y;
    let panes_h = (h - panes_top - sb_h).max(px(120, scale));
    let card_mx = px(12, scale);
    let card_my = px(10, scale);
    let card_w = (w - card_mx * 2).max(px(160, scale));

    // 4. Split Elevated Card Panes
    if ui.bottom_view == PaneView::Hidden {
        let top_rect = Rect::new(card_mx, panes_top + card_my, card_w, (panes_h - card_my * 2).max(px(90, scale)));
        hits.top_pane_rect = top_rect;
        render_pane(
            surf,
            text,
            lay,
            ui,
            ui.top_view,
            top_rect,
            FocusPane::Top,
            scale,
            pal,
            &mut hits,
        );
    } else {
        let split_h = px(12, scale);
        let min_pane = px(100, scale);
        let avail_h = (panes_h - card_my * 2 - split_h).max(min_pane * 2);
        let top_h = ((avail_h as f32) * ui.split_ratio)
            .round()
            .clamp(min_pane as f32, (avail_h - min_pane) as f32) as i32;
        let bot_h = (avail_h - top_h).max(min_pane);

        let top_rect = Rect::new(card_mx, panes_top + card_my, card_w, top_h);
        let split_rect = Rect::new(card_mx, top_rect.bottom(), card_w, split_h);
        let bot_rect = Rect::new(card_mx, split_rect.bottom(), card_w, bot_h);

        hits.top_pane_rect = top_rect;
        hits.splitter_rect = Some(split_rect);
        hits.bottom_pane_rect = bot_rect;

        render_pane(
            surf,
            text,
            lay,
            ui,
            ui.top_view,
            top_rect,
            FocusPane::Top,
            scale,
            pal,
            &mut hits,
        );

        // Clean NFUA 5.0 floating pill splitter grip between top and bottom cards
        let split_active = ui.hover_splitter || ui.dragging_splitter;
        let grip_w = px(44, scale);
        let grip_h = px(4, scale).max(3);
        let grip_r = Rect::new(
            split_rect.x + (split_rect.w - grip_w) / 2,
            split_rect.y + (split_rect.h - grip_h) / 2,
            grip_w,
            grip_h,
        );
        let grip_col = if split_active {
            pal.accent
        } else {
            pal.splitter_grip
        };
        fill_rounded_rect(surf, grip_r, grip_h / 2, grip_col);

        render_pane(
            surf,
            text,
            lay,
            ui,
            ui.bottom_view,
            bot_rect,
            FocusPane::Bottom,
            scale,
            pal,
            &mut hits,
        );
    }

    // 5. Modern Status Bar + Distinct Color Legend
    let sb_y = h - sb_h;
    surf.fill_rect(0, sb_y, w, sb_h, pal.toolbar_bg);
    surf.fill_rect(0, sb_y, w, one, pal.line);

    let sb_font = 11.5f32;
    let lm = text.layout_line(i18n::tr("Primary"), sb_font, scale, FontRole::UiRegular);
    let sb_text_top = sb_y + (sb_h - lm.line_height_phys) / 2;

    let hover_disabled_tip = if ui.status_msg.is_empty() && ui.active_menu.is_none() && !ui.dragging_splitter {
        ui.hover_tool
            .and_then(|tid| hits.tool_hit(tid))
            .filter(|tb| !tb.enabled)
            .and_then(|tb| tb.tooltip.as_deref())
    } else {
        None
    };

    if !ui.status_msg.is_empty() {
        let smsg = i18n::tr_dyn(&ui.status_msg);
        draw_clipped_text(
            surf,
            text,
            px(10, scale),
            sb_text_top,
            w - px(28, scale),
            &smsg,
            sb_font,
            scale,
            FontRole::UiRegular,
            pal.text,
            false,
        );
    } else if let Some(tip) = hover_disabled_tip {
        draw_clipped_text(
            surf,
            text,
            px(10, scale),
            sb_text_top,
            w - px(28, scale),
            tip,
            sb_font,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
            false,
        );
    } else {
        let mut lx = px(10, scale);
        let sw_w = px(12, scale);
        let sw_h = px(8, scale);
        let sw_y = sb_y + (sb_h - sw_h) / 2;
        let legend_items: &[(Rgb, &str)] = &[
            (pal.band_primary, i18n::tr("Primary")),
            (pal.band_data, i18n::tr("Data")),
            (pal.band_efi, i18n::tr("EFI / System")),
            (pal.band_swap, i18n::tr("Swap")),
            (pal.band_free, i18n::tr("Unallocated")),
        ];
        let summary = pane_counts_summary(lay.disks.len(), lay.volumes.len());
        let sum_w = text
            .layout_line(&summary, sb_font, scale, FontRole::UiRegular)
            .width_phys;
        let right_reserve = sum_w + px(26, scale);

        for &(col, label) in legend_items {
            let lw = text
                .layout_line(label, sb_font, scale, FontRole::UiRegular)
                .width_phys;
            if lx + sw_w + px(6, scale) + lw + px(14, scale) > w - right_reserve {
                break;
            }
            fill_rounded_rect(surf, Rect::new(lx, sw_y, sw_w, sw_h), px(2, scale), col);
            lx += sw_w + px(6, scale);
            surf.draw_text(
                text,
                lx,
                sb_text_top + lm.ascent_phys,
                w - right_reserve,
                label,
                sb_font,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            lx += lw + px(14, scale);
        }

        // Right-aligned counts summary
        surf.draw_text(
            text,
            w - px(16, scale) - sum_w,
            sb_text_top + lm.ascent_phys,
            w - px(14, scale),
            &summary,
            sb_font,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    // Bottom-right subtle resize grip dots
    let dot = px(2, scale).max(1);
    let step = px(4, scale);
    for row in 0..3 {
        for col in 0..=row {
            let gx = w - px(4, scale) - col * step;
            let gy = h - px(4, scale) - (2 - row) * step;
            surf.fill_rect(gx, gy, dot, dot, pal.splitter_grip);
        }
    }

    // 6. Floating Tooltip (for hovered disabled/locked toolbar buttons)
    if ui.active_menu.is_none() && !ui.dragging_splitter {
        if let Some(tid) = ui.hover_tool {
            if let Some(tb) = hits.tool_hit(tid) {
                if let Some(ref tip) = tb.tooltip {
                    render_floating_tooltip(surf, text, tb.rect, tip, tb.locked, scale, pal);
                }
            }
        }
    }

    ui.last_revealed = ui.selected.clone();
    ui.reveal_skip_pane = None;

    hits
}

fn render_floating_tooltip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    anchor: Rect,
    tip: &str,
    locked: bool,
    scale: f32,
    pal: &Palette,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let one = px(1, scale).max(1);
    let lpx = 11.5f32;
    let pad_x = px(10, scale);
    let pad_y = px(6, scale);
    let ic = if locked { px(13, scale) } else { 0 };
    let ic_gap = if locked { px(6, scale) } else { 0 };
    let max_box_w = (w - px(24, scale)).min(px(460, scale)).max(px(160, scale));
    let avail_text_w = (max_box_w - pad_x * 2 - ic - ic_gap).max(px(80, scale));

    let shown = elide_dots(text, tip, avail_text_w, lpx, scale, FontRole::UiRegular);
    let lm = text.layout_line(&shown, lpx, scale, FontRole::UiRegular);
    let box_w = (lm.width_phys + pad_x * 2 + ic + ic_gap).min(max_box_w);
    let box_h = lm.line_height_phys.max(ic) + pad_y * 2;

    let bx = anchor.x.clamp(px(8, scale), (w - box_w - px(8, scale)).max(px(8, scale)));
    let by = (anchor.bottom() + px(4, scale)).min((h - box_h - px(8, scale)).max(0));
    let br = Rect::new(bx, by, box_w, box_h);

    fill_rounded_rect(surf, br, px(6, scale), pal.tooltip_bg);
    stroke_rounded_rect(
        surf,
        br,
        px(6, scale),
        one,
        if locked { pal.warn_border } else { pal.tooltip_border },
    );

    let tx = if locked {
        draw_padlock(surf, br.x + pad_x, br.y + (br.h - ic) / 2, ic);
        br.x + pad_x + ic + ic_gap
    } else {
        br.x + pad_x
    };
    let ty = text.optical_baseline_y(br.y, br.h, lpx, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        tx,
        ty,
        br.right() - pad_x + 2,
        &shown,
        lpx,
        scale,
        FontRole::UiRegular,
        (0xf3, 0xf4, 0xf6),
    );
}

#[allow(clippy::too_many_arguments)]
fn render_pane(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    lay: &Layout,
    ui: &mut UiState,
    view: PaneView,
    rect: Rect,
    pane_slot: FocusPane,
    scale: f32,
    pal: &Palette,
    hits: &mut FrameHits,
) {
    match view {
        PaneView::Volumes => render_volume_list(surf, text, lay, ui, rect, pane_slot, scale, pal, hits),
        PaneView::Disks => render_disk_list(surf, text, lay, ui, rect, pane_slot, scale, pal, hits),
        PaneView::Graph => render_disk_map(surf, text, lay, ui, rect, pane_slot, scale, pal, hits),
        PaneView::Hidden => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn render_volume_list(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    lay: &Layout,
    ui: &mut UiState,
    card_rect: Rect,
    pane_slot: FocusPane,
    scale: f32,
    pal: &Palette,
    hits: &mut FrameHits,
) {
    let active_pane = ui.window_focused && ui.focus_pane == pane_slot;
    let sum_pill = if i18n::current_locale() == "en" {
        format!("{} volumes", lay.volumes.len())
    } else {
        format!("{}: {}", i18n::tr("Volumes"), lay.volumes.len())
    };
    let rect = draw_pane_card_frame(
        surf,
        text,
        card_rect,
        i18n::tr("Volumes"),
        &sum_pill,
        active_pane,
        scale,
        pal,
    );

    let rad = px(8, scale).min((rect.w.min(rect.h) / 2).max(0));
    fill_rounded_rect(surf, rect, rad, pal.list_bg);
    let one = px(1, scale).max(1);
    let hdr_h = px(26, scale);
    let row_h = px(28, scale);
    let sb_w = px(14, scale);
    let pad_x = px(8, scale);
    let font_lpx = 12.0f32;
    let hdr_lpx = 11.5f32;

    let vols = sorted_volumes(lay, ui.vol_sort_col, ui.vol_sort_asc);
    let content_h = vols.len() as i32 * row_h;
    let body_y = rect.y + hdr_h;
    let body_h = (rect.h - hdr_h).max(1);
    let needs_sb = content_h > body_h;
    let list_w = if needs_sb { (rect.w - sb_w).max(1) } else { rect.w };

    let max_scroll = (content_h - body_h).max(0);
    ui.vol_scroll_y = ui.vol_scroll_y.clamp(0, max_scroll);
    if wants_reveal(ui, pane_slot) {
        let sel = ui.selected.as_deref();
        if let Some(ri) = vols.iter().position(|v| Some(v.id.as_str()) == sel) {
            ui.vol_scroll_y =
                reveal_scroll(ui.vol_scroll_y, ri as i32 * row_h, row_h, body_h, max_scroll);
        }
    }
    hits.vol_max_scroll = max_scroll;

    // Header row
    fill_rounded_top_bar(surf, Rect::new(rect.x, rect.y, rect.w, hdr_h + rad), hdr_h, rad, pal.table_header_bg);
    surf.fill_rect(rect.x, rect.y + hdr_h - one, rect.w, one, pal.line);

    let lm_hdr = text.layout_line(vol_col_label("Volume"), hdr_lpx, scale, FontRole::UiBold);
    let hdr_text_top = rect.y + (hdr_h - one - lm_hdr.line_height_phys) / 2;
    let lm = text.layout_line(vol_col_label("Volume"), font_lpx, scale, FontRole::UiRegular);

    let mut cx = rect.x;
    for (ci, &raw_name) in VOL_COL_NAMES.iter().enumerate() {
        let name = vol_col_label(raw_name);
        let cw = px(ui.vol_col_widths.get(ci).copied().unwrap_or(80), scale);
        if cx < rect.x + list_w {
            let clip_w = (cx + cw).min(rect.x + list_w) - cx;
            let arrow_room = if ui.vol_sort_col == ci { px(14, scale) } else { 0 };
            let right_align = ci == 5 || ci == 6;
            draw_clipped_text(
                surf,
                text,
                cx + pad_x,
                hdr_text_top,
                (clip_w - pad_x * 2 - arrow_room).max(0),
                name,
                hdr_lpx,
                scale,
                FontRole::UiBold,
                pal.text_dim,
                right_align,
            );
            if ui.vol_sort_col == ci && clip_w > px(18, scale) {
                draw_sort_arrow(
                    surf,
                    cx + clip_w - px(10, scale),
                    rect.y + hdr_h / 2,
                    scale,
                    ui.vol_sort_asc,
                    pal.accent,
                );
            }
            if cx + cw <= rect.x + list_w {
                let is_sep_hov = ui.hover_vol_col_sep == Some(ci);
                let sep_col = if is_sep_hov { pal.accent } else { pal.header_line };
                let sep_w = if is_sep_hov { one * 2 } else { one };
                surf.fill_rect(
                    cx + cw - sep_w,
                    rect.y + px(4, scale),
                    sep_w,
                    (hdr_h - px(8, scale)).max(4),
                    sep_col,
                );
            }
            hits.vol_header_rects.push(Rect::new(cx, rect.y, clip_w, hdr_h));
            let rz = px(5, scale);
            hits.vol_resize_rects
                .push((ci, Rect::new(cx + cw - rz, rect.y, rz * 2, hdr_h)));
        }
        cx += cw;
    }

    // Rows
    let ic = px(16, scale);
    let row_sep_col = blend_rgb(pal.list_bg, pal.line, 0.45);
    for (ri, v) in vols.iter().enumerate() {
        let ry = body_y + ri as i32 * row_h - ui.vol_scroll_y;
        if ry + row_h <= body_y || ry >= rect.bottom() {
            continue;
        }
        let rr = Rect::new(
            rect.x,
            ry.max(body_y),
            list_w,
            (ry + row_h).min(rect.bottom()) - ry.max(body_y),
        );
        let is_sel = ui.selected.as_deref() == Some(v.id.as_str());
        let is_hov = ui.hover_vol_row.as_deref() == Some(v.id.as_str());

        let (bg, fg) = if is_sel {
            if active_pane {
                (pal.list_sel, pal.list_sel_text)
            } else {
                (pal.selected_inactive, pal.list_text)
            }
        } else if is_hov {
            (pal.hover_list, pal.list_text)
        } else if ri % 2 == 1 {
            (pal.row_alt_bg, pal.list_text)
        } else {
            (pal.list_bg, pal.list_text)
        };
        surf.fill_rect(rr.x, rr.y, rr.w, rr.h, bg);
        if is_sel {
            surf.fill_rect(rr.x, rr.y, px(3, scale).max(2), rr.h, pal.accent);
        } else if rr.bottom() < rect.bottom() {
            surf.fill_rect(rr.x, rr.bottom() - one, rr.w, one, row_sep_col);
        }
        hits.vol_row_rects.push((v.id.clone(), rr));

        if ry >= body_y && ry + row_h <= rect.bottom() + 2 {
            let text_top = ry + (row_h - lm.line_height_phys) / 2;
            let row_cy = ry + row_h / 2;
            let free = v.free();
            let fs_str = v.fs_name();
            let fs_disp = i18n::tr_dyn(&fs_str).into_owned();
            let pct_str = format_pct(free, v.capacity());
            let vals = [
                v.name(),
                i18n::tr_dyn(v.layout_str()).into_owned(),
                i18n::tr_dyn(v.vtype_str()).into_owned(),
                fs_disp,
                i18n::tr_dyn(&v.status()).into_owned(),
                format_gb(v.capacity()),
                free.map(format_gb).unwrap_or_default(),
                pct_str,
            ];
            let mut col_x = rect.x;
            for (ci, val) in vals.iter().enumerate() {
                let cw = px(ui.vol_col_widths.get(ci).copied().unwrap_or(80), scale);
                if col_x >= rect.x + list_w {
                    break;
                }
                let clip_w = (col_x + cw).min(rect.x + list_w) - col_x;
                if ci == 0 {
                    let ix = col_x + px(8, scale);
                    let iy = ry + (row_h - ic) / 2;
                    draw_drive_icon(surf, ix, iy, ic, DriveIconKind::Volume, v.protected());
                    let tx = ix + ic + px(6, scale);
                    draw_clipped_text(
                        surf,
                        text,
                        tx,
                        text_top,
                        (col_x + clip_w - tx - pad_x).max(0),
                        val,
                        font_lpx,
                        scale,
                        if is_sel { FontRole::UiBold } else { FontRole::UiRegular },
                        fg,
                        false,
                    );
                } else if ci == 3 && !val.is_empty() {
                    let (bbg, bfg) = fs_badge_colors(&fs_str, pal);
                    draw_badge_pill(
                        surf,
                        text,
                        col_x + pad_x,
                        row_cy,
                        (clip_w - pad_x * 2).max(0),
                        val,
                        bbg,
                        bfg,
                        10.5,
                        scale,
                    );
                } else if ci == 7 {
                    let cell_w = (clip_w - pad_x * 2).max(0);
                    let pct_w = px(38, scale);
                    if let Some(f) = free {
                        if v.capacity() > 0 && cell_w >= pct_w + px(28, scale) {
                            let used_frac =
                                (1.0 - (f as f64 / v.capacity() as f64)).clamp(0.0, 1.0);
                            let bar_w = (cell_w - pct_w - px(8, scale)).clamp(px(20, scale), px(52, scale));
                            let bar_h = px(6, scale);
                            let bar_r = Rect::new(col_x + pad_x, row_cy - bar_h / 2, bar_w, bar_h);
                            fill_rounded_rect(surf, bar_r, bar_h / 2, pal.usage_track);
                            let fill_w = ((bar_w as f64 * used_frac).round() as i32).clamp(0, bar_w);
                            if fill_w > 0 {
                                let fill_r = Rect::new(bar_r.x, bar_r.y, fill_w.max(bar_h / 2), bar_h);
                                fill_rounded_rect(
                                    surf,
                                    fill_r,
                                    bar_h / 2,
                                    usage_bar_color(used_frac, pal),
                                );
                            }
                            draw_clipped_text(
                                surf,
                                text,
                                bar_r.right() + px(6, scale),
                                text_top,
                                (col_x + clip_w - (bar_r.right() + px(6, scale)) - pad_x).max(0),
                                val,
                                font_lpx,
                                scale,
                                FontRole::UiRegular,
                                fg,
                                true,
                            );
                        } else {
                            draw_clipped_text(
                                surf,
                                text,
                                col_x + pad_x,
                                text_top,
                                cell_w,
                                val,
                                font_lpx,
                                scale,
                                FontRole::UiRegular,
                                fg,
                                true,
                            );
                        }
                    }
                } else {
                    let right_align = ci == 5 || ci == 6;
                    let text_col = if !is_sel && (ci == 1 || ci == 2) {
                        pal.text_dim
                    } else {
                        fg
                    };
                    draw_clipped_text(
                        surf,
                        text,
                        col_x + pad_x,
                        text_top,
                        (clip_w - pad_x * 2).max(0),
                        val,
                        font_lpx,
                        scale,
                        FontRole::UiRegular,
                        text_col,
                        right_align,
                    );
                }
                col_x += cw;
            }
        }
    }

    if needs_sb {
        let track = Rect::new(rect.right() - sb_w, body_y, sb_w, (body_h - rad / 2).max(1));
        let active = ui.dragging_scroll == Some(ScrollPane::Vol)
            || ui.hover_scroll == Some(ScrollPane::Vol);
        if let Some((sb, thumb)) =
            draw_vscrollbar(surf, track, ui.vol_scroll_y, content_h, body_h, scale, pal, active)
        {
            hits.vol_vscroll = Some(sb);
            hits.vol_vscroll_track = Some(track);
            hits.vol_vscroll_thumb = Some(thumb);
        }
    }

    mask_rounded_outer_corners(surf, rect, rad, pal.card_bg);
    stroke_rounded_rect(surf, rect, rad, one, pal.border);
}

#[allow(clippy::too_many_arguments)]
fn render_disk_list(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    lay: &Layout,
    ui: &mut UiState,
    card_rect: Rect,
    pane_slot: FocusPane,
    scale: f32,
    pal: &Palette,
    hits: &mut FrameHits,
) {
    let active_pane = ui.window_focused && ui.focus_pane == pane_slot;
    let sum_pill = if i18n::current_locale() == "en" {
        format!("{} disks", lay.all_disks().count())
    } else {
        format!("{}: {}", i18n::tr("Disks"), lay.all_disks().count())
    };
    let rect = draw_pane_card_frame(
        surf,
        text,
        card_rect,
        i18n::tr("Disks"),
        &sum_pill,
        active_pane,
        scale,
        pal,
    );

    let rad = px(8, scale).min((rect.w.min(rect.h) / 2).max(0));
    fill_rounded_rect(surf, rect, rad, pal.list_bg);
    let one = px(1, scale).max(1);
    let hdr_h = px(26, scale);
    let row_h = px(28, scale);
    let sb_w = px(14, scale);
    let pad_x = px(8, scale);
    let font_lpx = 12.0f32;
    let hdr_lpx = 11.5f32;

    let disks = sorted_disks(lay, ui.disk_sort_col, ui.disk_sort_asc);
    let content_h = disks.len() as i32 * row_h;
    let body_y = rect.y + hdr_h;
    let body_h = (rect.h - hdr_h).max(1);
    let needs_sb = content_h > body_h;
    let list_w = if needs_sb { (rect.w - sb_w).max(1) } else { rect.w };

    let max_scroll = (content_h - body_h).max(0);
    ui.disk_scroll_y = ui.disk_scroll_y.clamp(0, max_scroll);
    if wants_reveal(ui, pane_slot) {
        if let Some(ri) = ui
            .selected
            .as_deref()
            .and_then(|id| disk_index_of(lay, &disks, id))
        {
            ui.disk_scroll_y =
                reveal_scroll(ui.disk_scroll_y, ri as i32 * row_h, row_h, body_h, max_scroll);
        }
    }
    hits.disk_max_scroll = max_scroll;

    fill_rounded_top_bar(surf, Rect::new(rect.x, rect.y, rect.w, hdr_h + rad), hdr_h, rad, pal.table_header_bg);
    surf.fill_rect(rect.x, rect.y + hdr_h - one, rect.w, one, pal.line);

    let lm_hdr = text.layout_line(i18n::tr("Disk"), hdr_lpx, scale, FontRole::UiBold);
    let hdr_text_top = rect.y + (hdr_h - one - lm_hdr.line_height_phys) / 2;
    let lm = text.layout_line(i18n::tr("Disk"), font_lpx, scale, FontRole::UiRegular);

    let mut cx = rect.x;
    for (ci, &raw_name) in DISK_COL_NAMES.iter().enumerate() {
        let name = i18n::tr(raw_name);
        let cw = px(ui.disk_col_widths.get(ci).copied().unwrap_or(85), scale);
        if cx < rect.x + list_w {
            let clip_w = (cx + cw).min(rect.x + list_w) - cx;
            let arrow_room = if ui.disk_sort_col == ci { px(14, scale) } else { 0 };
            draw_clipped_text(
                surf,
                text,
                cx + pad_x,
                hdr_text_top,
                (clip_w - pad_x * 2 - arrow_room).max(0),
                name,
                hdr_lpx,
                scale,
                FontRole::UiBold,
                pal.text_dim,
                ci == 2 || ci == 3,
            );
            if ui.disk_sort_col == ci && clip_w > px(18, scale) {
                draw_sort_arrow(
                    surf,
                    cx + clip_w - px(10, scale),
                    rect.y + hdr_h / 2,
                    scale,
                    ui.disk_sort_asc,
                    pal.accent,
                );
            }
            if cx + cw <= rect.x + list_w {
                let is_sep_hov = ui.hover_disk_col_sep == Some(ci);
                let sep_col = if is_sep_hov { pal.accent } else { pal.header_line };
                let sep_w = if is_sep_hov { one * 2 } else { one };
                surf.fill_rect(
                    cx + cw - sep_w,
                    rect.y + px(4, scale),
                    sep_w,
                    (hdr_h - px(8, scale)).max(4),
                    sep_col,
                );
            }
            hits.disk_header_rects.push(Rect::new(cx, rect.y, clip_w, hdr_h));
            let rz = px(5, scale);
            hits.disk_resize_rects
                .push((ci, Rect::new(cx + cw - rz, rect.y, rz * 2, hdr_h)));
        }
        cx += cw;
    }

    let sel_disk_id: Option<String> = ui.selected.as_deref().and_then(|id| match lay.item(id)? {
        ItemRef::Disk(d) => Some(d.id.clone()),
        ItemRef::Volume(v) => Some(v.disk_id.clone()),
        ItemRef::Gap(_, d) => Some(d.id.clone()),
    });

    let ic = px(16, scale);
    let row_sep_col = blend_rgb(pal.list_bg, pal.line, 0.45);
    for (ri, d) in disks.iter().enumerate() {
        let ry = body_y + ri as i32 * row_h - ui.disk_scroll_y;
        if ry + row_h <= body_y || ry >= rect.bottom() {
            continue;
        }
        let rr = Rect::new(
            rect.x,
            ry.max(body_y),
            list_w,
            (ry + row_h).min(rect.bottom()) - ry.max(body_y),
        );
        let is_sel = sel_disk_id.as_deref() == Some(d.id.as_str());
        let is_hov = ui.hover_disk_row.as_deref() == Some(d.id.as_str());
        let (bg, fg) = if is_sel {
            if active_pane {
                (pal.list_sel, pal.list_sel_text)
            } else {
                (pal.selected_inactive, pal.list_text)
            }
        } else if is_hov {
            (pal.hover_list, pal.list_text)
        } else if ri % 2 == 1 {
            (pal.row_alt_bg, pal.list_text)
        } else {
            (pal.list_bg, pal.list_text)
        };
        surf.fill_rect(rr.x, rr.y, rr.w, rr.h, bg);
        if is_sel {
            surf.fill_rect(rr.x, rr.y, px(3, scale).max(2), rr.h, pal.accent);
        } else if rr.bottom() < rect.bottom() {
            surf.fill_rect(rr.x, rr.bottom() - one, rr.w, one, row_sep_col);
        }
        hits.disk_row_rects.push((d.id.clone(), rr));

        if ry >= body_y && ry + row_h <= rect.bottom() + 2 {
            let text_top = ry + (row_h - lm.line_height_phys) / 2;
            let row_cy = ry + row_h / 2;
            let unalloc = d.unallocated();
            let raw_status = d.status();
            let vals = [
                disk_display_name(&d.name()),
                i18n::tr_dyn(d.dtype()).into_owned(),
                if d.size > 0 { format_gb(d.size) } else { String::new() },
                if unalloc > 0 { format_gb(unalloc) } else { i18n::tr("0 MB").into() },
                i18n::tr_dyn(raw_status).into_owned(),
                i18n::tr_dyn(&d.device_type()).into_owned(),
                i18n::tr_dyn(d.style()).into_owned(),
            ];
            let mut col_x = rect.x;
            for (ci, val) in vals.iter().enumerate() {
                let cw = px(ui.disk_col_widths.get(ci).copied().unwrap_or(85), scale);
                if col_x >= rect.x + list_w {
                    break;
                }
                let clip_w = (col_x + cw).min(rect.x + list_w) - col_x;
                if ci == 0 {
                    let ix = col_x + px(8, scale);
                    let iy = ry + (row_h - ic) / 2;
                    let kind = if d.is_rom {
                        DriveIconKind::CdRom
                    } else if d.removable {
                        DriveIconKind::Removable
                    } else {
                        DriveIconKind::Disk
                    };
                    draw_drive_icon(surf, ix, iy, ic, kind, d.protected());
                    let tx = ix + ic + px(6, scale);
                    draw_clipped_text(
                        surf,
                        text,
                        tx,
                        text_top,
                        (col_x + clip_w - tx - pad_x).max(0),
                        val,
                        font_lpx,
                        scale,
                        if is_sel { FontRole::UiBold } else { FontRole::UiRegular },
                        fg,
                        false,
                    );
                } else if ci == 4 {
                    let dot_r = (3.0 * scale).max(2.5);
                    let dot_col = if raw_status == "Online" {
                        pal.good
                    } else {
                        pal.text_dim
                    };
                    fill_circle(
                        surf,
                        (col_x + pad_x) as f32 + dot_r,
                        row_cy as f32,
                        dot_r,
                        dot_col,
                    );
                    let tx = col_x + pad_x + (dot_r * 2.0).round() as i32 + px(6, scale);
                    draw_clipped_text(
                        surf,
                        text,
                        tx,
                        text_top,
                        (col_x + clip_w - tx - pad_x).max(0),
                        val,
                        font_lpx,
                        scale,
                        FontRole::UiRegular,
                        fg,
                        false,
                    );
                } else if ci == 5 {
                    let (bus_lbl, bbg, bfg) = disk_bus_pill(d, pal);
                    draw_badge_pill(
                        surf,
                        text,
                        col_x + pad_x,
                        row_cy,
                        (clip_w - pad_x * 2).max(0),
                        bus_lbl,
                        bbg,
                        bfg,
                        10.5,
                        scale,
                    );
                } else {
                    draw_clipped_text(
                        surf,
                        text,
                        col_x + pad_x,
                        text_top,
                        (clip_w - pad_x * 2).max(0),
                        val,
                        font_lpx,
                        scale,
                        FontRole::UiRegular,
                        fg,
                        ci == 2 || ci == 3,
                    );
                }
                col_x += cw;
            }
        }
    }

    if needs_sb {
        let track = Rect::new(rect.right() - sb_w, body_y, sb_w, (body_h - rad / 2).max(1));
        let active = ui.dragging_scroll == Some(ScrollPane::Disk)
            || ui.hover_scroll == Some(ScrollPane::Disk);
        if let Some((sb, thumb)) =
            draw_vscrollbar(surf, track, ui.disk_scroll_y, content_h, body_h, scale, pal, active)
        {
            hits.disk_vscroll = Some(sb);
            hits.disk_vscroll_track = Some(track);
            hits.disk_vscroll_thumb = Some(thumb);
        }
    }

    mask_rounded_outer_corners(surf, rect, rad, pal.card_bg);
    stroke_rounded_rect(surf, rect, rad, one, pal.border);
}

pub fn compute_segment_widths(sizes: &[u64], avail: i32, min_w: i32, sep: i32) -> Vec<i32> {
    if sizes.is_empty() {
        return Vec::new();
    }
    let n = sizes.len();
    let gaps = sep * (n as i32 - 1);
    let room = (avail - gaps).max(n as i32);
    // Too many segments for the full minimum: shrink the minimum to two thirds of an
    // equal share so the last third still shows which partitions are big.
    let min_w = if min_w * n as i32 >= room {
        (room * 2 / (3 * n as i32)).max(1)
    } else {
        min_w
    };
    let rest = (room - min_w * n as i32) as f64;
    let total: u128 = sizes.iter().map(|&s| (s.max(1)) as u128).sum::<u128>().max(1);
    let mut out: Vec<i32> = sizes
        .iter()
        .map(|&s| min_w + ((rest * (s.max(1) as f64)) / (total as f64)) as i32)
        .collect();
    let sum: i32 = out.iter().sum();
    if let Some(last) = out.last_mut() {
        *last += room - sum;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn render_disk_map(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    lay: &Layout,
    ui: &mut UiState,
    card_rect: Rect,
    pane_slot: FocusPane,
    scale: f32,
    pal: &Palette,
    hits: &mut FrameHits,
) {
    let active_pane = ui.window_focused && ui.focus_pane == pane_slot;
    let sum_pill = pane_counts_summary(lay.disks.len(), lay.volumes.len());
    let rect = draw_pane_card_frame(
        surf,
        text,
        card_rect,
        i18n::tr("Disk & Partition Map"),
        &sum_pill,
        active_pane,
        scale,
        pal,
    );

    let rad = px(8, scale).min((rect.w.min(rect.h) / 2).max(0));
    fill_rounded_rect(surf, rect, rad, pal.map_bg);
    let one = px(1, scale).max(1);
    let two = px(2, scale).max(2);
    let margin = px(10, scale);
    let head_w = px(188, scale);
    let row_h = px(94, scale);
    let row_gap = px(10, scale);
    let band_h = px(5, scale);
    let min_w = px(114, scale);
    let pad = px(10, scale);
    let line_h = px(16, scale);
    let sep = px(7, scale);
    let sb_w = px(14, scale);
    let font_lpx = 12.0f32;
    let hatch_step = px(8, scale).max(6);

    let all: Vec<&Disk> = lay.all_disks().collect();
    let n = all.len() as i32;
    let content_h = margin * 2 + n * row_h + (n - 1).max(0) * row_gap;
    let needs_sb = content_h > rect.h;
    let map_w = if needs_sb { (rect.w - sb_w).max(1) } else { rect.w };

    let max_scroll = (content_h - rect.h).max(0);
    ui.map_scroll_y = ui.map_scroll_y.clamp(0, max_scroll);
    if wants_reveal(ui, pane_slot) {
        if let Some(ri) = ui
            .selected
            .as_deref()
            .and_then(|id| disk_index_of(lay, &all, id))
        {
            let top = margin + ri as i32 * (row_h + row_gap);
            ui.map_scroll_y = reveal_scroll(ui.map_scroll_y, top, row_h, rect.h, max_scroll);
        }
    }
    hits.map_max_scroll = max_scroll;

    let lm = text.layout_line("Disk 0", font_lpx, scale, FontRole::UiBold);
    let ic = px(16, scale);

    // Guard pixel bands outside [rect.y .. rect.bottom()] for exact viewport clipping inside the card
    let sw_bytes = (surf.width() as usize) * 4;
    let sh_i32 = surf.height() as i32;
    let top_guard_y0 = (rect.y - row_h - row_gap).max(0) as usize;
    let top_guard_y1 = rect.y.clamp(0, sh_i32) as usize;
    let saved_top = if top_guard_y1 > top_guard_y0 {
        surf.pixels()[top_guard_y0 * sw_bytes..top_guard_y1 * sw_bytes].to_vec()
    } else {
        Vec::new()
    };
    let bot_guard_y0 = rect.bottom().clamp(0, sh_i32) as usize;
    let bot_guard_y1 = (rect.bottom() + row_h + row_gap).clamp(0, sh_i32) as usize;
    let saved_bot = if bot_guard_y1 > bot_guard_y0 {
        surf.pixels()[bot_guard_y0 * sw_bytes..bot_guard_y1 * sw_bytes].to_vec()
    } else {
        Vec::new()
    };

    let mut y = rect.y + margin - ui.map_scroll_y;
    for (ri, d) in all.iter().enumerate() {
        let mut row_ids = vec![d.id.clone()];
        let seg_sizes: Vec<u64> = d
            .segments
            .iter()
            .map(|s| match s {
                Segment::Gap(g) => g.size,
                Segment::Volume(vid) => lay.volume(vid).map(|v| v.size).unwrap_or(0),
            })
            .collect();
        for s in &d.segments {
            row_ids.push(s.id().to_string());
        }
        hits.map_rows.push(row_ids);

        let visible = y + row_h > rect.y && y < rect.bottom();
        if visible {
            let head_r = Rect::new(rect.x + margin, y, head_w, row_h);
            let clip_head = Rect::new(
                head_r.x,
                head_r.y.max(rect.y),
                head_r.w,
                head_r.bottom().min(rect.bottom()) - head_r.y.max(rect.y),
            );
            hits.map_item_rects.push((d.id.clone(), clip_head, ri, 0));

            let head_sel = ui.selected.as_deref() == Some(d.id.as_str());
            let head_hov = ui.hover_map_item.as_deref() == Some(d.id.as_str());
            let head_rad = px(8, scale);

            // Sleek rounded Disk header card
            let card_bg = if head_sel {
                blend_rgb(pal.head_bg, pal.accent, if pal.light { 0.10 } else { 0.16 })
            } else if head_hov {
                blend_rgb(pal.head_bg, pal.hover, 0.45)
            } else {
                pal.head_bg
            };
            fill_rounded_rect(surf, head_r, head_rad, card_bg);

            // Row 1: Drive icon + bold Disk N + bus pill (NVMe / SSD / USB / HDD)
            let kind = if d.is_rom {
                DriveIconKind::CdRom
            } else if d.removable {
                DriveIconKind::Removable
            } else {
                DriveIconKind::Disk
            };
            let r1_y = head_r.y + px(11, scale);
            draw_drive_icon(surf, head_r.x + pad, r1_y, ic, kind, d.protected());

            let (bus_lbl, bus_bg, bus_fg) = disk_bus_pill(d, pal);
            let bus_lm = text.layout_line(bus_lbl, 10.0, scale, FontRole::UiBold);
            let bus_w = bus_lm.width_phys + px(14, scale);
            let bus_x = head_r.right() - pad - bus_w;
            draw_badge_pill(
                surf,
                text,
                bus_x,
                r1_y + ic / 2,
                bus_w,
                bus_lbl,
                bus_bg,
                bus_fg,
                10.0,
                scale,
            );

            let tx = head_r.x + pad + ic + px(6, scale);
            let ty = r1_y + ((ic - lm.line_height_phys) / 2).max(0);
            let tw = (bus_x - tx - px(4, scale)).max(0);
            let disp_dname = disk_display_name(&d.name());
            draw_clipped_text(
                surf,
                text,
                tx,
                ty,
                tw,
                &disp_dname,
                font_lpx,
                scale,
                FontRole::UiBold,
                pal.part_text,
                false,
            );

            // Row 2: Crisp Capacity badge + Partition Style badge
            let r2_cy = r1_y + ic + px(18, scale);
            let cap_txt = if d.size > 0 {
                format_gb(d.size)
            } else {
                i18n::tr_dyn(d.dtype()).into_owned()
            };
            let cap_w = draw_badge_pill(
                surf,
                text,
                head_r.x + pad,
                r2_cy,
                head_r.w - pad * 2,
                &cap_txt,
                pal.badge_neutral_bg,
                pal.badge_neutral_fg,
                10.5,
                scale,
            );
            let st_lbl = i18n::tr_dyn(d.style());
            if !st_lbl.is_empty() && cap_w > 0 {
                let st_x = head_r.x + pad + cap_w + px(5, scale);
                let rem_w = (head_r.right() - pad - st_x).max(0);
                if rem_w >= px(30, scale) {
                    draw_badge_pill(
                        surf,
                        text,
                        st_x,
                        r2_cy,
                        rem_w,
                        &st_lbl,
                        pal.badge_neutral_bg,
                        pal.text_dim,
                        10.0,
                        scale,
                    );
                }
            }

            // Row 3: Online green status dot + System badge
            let r3_y = r2_cy + px(17, scale);
            let is_online = d.status() == "Online";
            let dot_r = (3.2 * scale).max(2.5);
            let dot_cx = (head_r.x + pad) as f32 + dot_r;
            let dot_cy = r3_y as f32 + lm.line_height_phys as f32 * 0.45;
            fill_circle(
                surf,
                dot_cx,
                dot_cy,
                dot_r,
                if is_online { pal.good } else { pal.text_dim },
            );
            let st_x = head_r.x + pad + (dot_r * 2.0).round() as i32 + px(6, scale);
            let sys_lbl = i18n::tr("System");
            let sys_w = if d.protected() {
                let sw = text.layout_line(sys_lbl, 10.0, scale, FontRole::UiBold).width_phys + px(14, scale);
                draw_badge_pill(
                    surf,
                    text,
                    head_r.right() - pad - sw,
                    r3_y + lm.line_height_phys / 2,
                    sw,
                    sys_lbl,
                    pal.badge_amber_bg,
                    pal.badge_amber_fg,
                    10.0,
                    scale,
                )
            } else {
                0
            };
            let st_max = head_r.right() - pad - if sys_w > 0 { sys_w + px(4, scale) } else { 0 };
            draw_clipped_text(
                surf,
                text,
                st_x,
                r3_y,
                (st_max - st_x).max(16),
                &i18n::tr_dyn(d.status()),
                11.0,
                scale,
                FontRole::UiRegular,
                if is_online { pal.good } else { pal.part_dim },
                false,
            );

            if head_sel {
                stroke_rounded_rect(surf, head_r, head_rad, two, pal.accent);
            } else {
                let brd = if head_hov { pal.tb_hover_border } else { pal.head_line };
                stroke_rounded_rect(surf, head_r, head_rad, one, brd);
            }

            // Paint partition tiles
            let mut sx = rect.x + margin + head_w + sep;
            let avail = (map_w - 2 * margin - head_w - sep).max(min_w);

            if d.segments.is_empty() {
                let empty_r = Rect::new(sx, y, avail, row_h);
                fill_rounded_rect(surf, empty_r, px(8, scale), pal.part_unalloc_bg);
                stroke_rounded_rect(surf, empty_r, px(8, scale), one, pal.part_line);
                draw_clipped_text(
                    surf,
                    text,
                    empty_r.x + pad,
                    empty_r.y + (empty_r.h - lm.line_height_phys) / 2,
                    empty_r.w - pad * 2,
                    if d.is_rom { i18n::tr("No Media") } else { i18n::tr("Not Initialized") },
                    font_lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.part_dim,
                    false,
                );
                let clip_e = Rect::new(
                    empty_r.x,
                    empty_r.y.max(rect.y),
                    empty_r.w,
                    empty_r.bottom().min(rect.bottom()) - empty_r.y.max(rect.y),
                );
                hits.map_item_rects.push((d.id.clone(), clip_e, ri, 0));
            } else {
                let widths = compute_segment_widths(&seg_sizes, avail, min_w, sep);
                for (ci, (seg, sw)) in d.segments.iter().zip(widths.iter().copied()).enumerate() {
                    let sr = Rect::new(sx, y, sw, row_h);
                    let clip_sr = Rect::new(
                        sr.x,
                        sr.y.max(rect.y),
                        sr.w,
                        sr.bottom().min(rect.bottom()) - sr.y.max(rect.y),
                    );
                    hits.map_item_rects
                        .push((seg.id().to_string(), clip_sr, ri, ci + 1));

                    paint_segment_box(
                        surf,
                        text,
                        lay,
                        seg,
                        sr,
                        band_h,
                        pad,
                        line_h,
                        one,
                        two,
                        hatch_step,
                        ui.selected.as_deref() == Some(seg.id()),
                        ui.hover_map_item.as_deref() == Some(seg.id()),
                        scale,
                        pal,
                    );
                    sx += sw + sep;
                }
            }
        }
        y += row_h + row_gap;
    }

    // Restore outside guard bands and mask corners so scrolling respects card inner well cleanly
    if !saved_top.is_empty() {
        surf.pixels_mut()[top_guard_y0 * sw_bytes..top_guard_y1 * sw_bytes]
            .copy_from_slice(&saved_top);
    }
    if !saved_bot.is_empty() {
        surf.pixels_mut()[bot_guard_y0 * sw_bytes..bot_guard_y1 * sw_bytes]
            .copy_from_slice(&saved_bot);
    }

    if needs_sb {
        let track = Rect::new(
            rect.right() - sb_w,
            rect.y + rad / 2,
            sb_w,
            (rect.h - rad).max(1),
        );
        let active = ui.dragging_scroll == Some(ScrollPane::Map)
            || ui.hover_scroll == Some(ScrollPane::Map);
        if let Some((sb, thumb)) =
            draw_vscrollbar(surf, track, ui.map_scroll_y, content_h, rect.h, scale, pal, active)
        {
            hits.map_vscroll = Some(sb);
            hits.map_vscroll_track = Some(track);
            hits.map_vscroll_thumb = Some(thumb);
        }
    }

    mask_rounded_outer_corners(surf, rect, rad, pal.card_bg);
    stroke_rounded_rect(surf, rect, rad, one, pal.border);
}

#[allow(clippy::too_many_arguments)]
fn paint_segment_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    lay: &Layout,
    seg: &Segment,
    r: Rect,
    band_h: i32,
    pad: i32,
    line_h: i32,
    one: i32,
    two: i32,
    hatch_step: i32,
    selected: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) {
    let rad = px(8, scale);
    let (is_gap, band_col) = match seg {
        Segment::Gap(_) => (true, pal.band_free),
        Segment::Volume(vid) => {
            let col = lay
                .volume(vid)
                .map(|v| volume_band_color(v, pal))
                .unwrap_or(pal.band_primary);
            (false, col)
        }
    };

    // Base rounded tile fill
    let base_bg = if is_gap { pal.part_unalloc_bg } else { pal.part_bg };
    let tile_bg = if selected {
        blend_rgb(base_bg, pal.accent, if pal.light { 0.10 } else { 0.16 })
    } else if hovered {
        blend_rgb(base_bg, pal.hover, 0.48)
    } else {
        base_bg
    };
    fill_rounded_rect(surf, r, rad, tile_bg);

    // Subtle diagonal hatch for Unallocated space only
    if is_gap {
        let hatch_r = Rect::new(
            r.x + two,
            r.y + band_h + one,
            (r.w - 4 * one).max(0),
            (r.h - band_h - two - one).max(0),
        );
        draw_hatch(surf, hatch_r, hatch_step, one, pal.hatch);
    }

    // Crisp color-coded top partition bar clipped smoothly to rounded top corners
    fill_rounded_top_bar(surf, r, band_h, rad, band_col);

    // Text & badges inside tile
    let tx = r.x + pad;
    let mut ty = r.y + band_h + px(7, scale);
    let tw = (r.w - 2 * pad).max(0);

    match seg {
        Segment::Gap(g) => {
            let sz = format_gb(g.size);
            draw_clipped_text(
                surf,
                text,
                tx,
                ty,
                tw,
                &sz,
                12.0,
                scale,
                FontRole::UiBold,
                pal.part_text,
                false,
            );
            ty += line_h + px(10, scale);
            let unalloc_lbl = i18n::tr("Unallocated");
            let free_lbl = i18n::tr("Free");
            let gap_lbl: Cow<'_, str> =
                if text.layout_line(unalloc_lbl, 10.5, scale, FontRole::UiBold).width_phys + px(14, scale) <= tw {
                    Cow::Borrowed(unalloc_lbl)
                } else if i18n::current_locale() == "en"
                    && text.layout_line("Unalloc.", 10.0, scale, FontRole::UiBold).width_phys + px(10, scale) <= tw
                {
                    Cow::Borrowed("Unalloc.")
                } else {
                    Cow::Borrowed(free_lbl)
                };
            draw_badge_pill_pad(
                surf,
                text,
                tx,
                ty,
                tw,
                &gap_lbl,
                pal.badge_neutral_bg,
                pal.badge_neutral_fg,
                10.0,
                5,
                18,
                scale,
            );
        }
        Segment::Volume(vid) => {
            if let Some(v) = lay.volume(vid) {
                let mut tw0 = tw;
                if v.protected() {
                    let ls = px(14, scale);
                    draw_padlock(surf, r.right() - pad - ls, ty, ls);
                    tw0 = (tw - ls - px(4, scale)).max(0);
                }
                let title: String = {
                    let mt = v.map_title();
                    if mt.is_empty() {
                        i18n::tr_dyn(v.part_kind()).into_owned()
                    } else {
                        i18n::tr_dyn(&mt).into_owned()
                    }
                };
                draw_clipped_text(
                    surf,
                    text,
                    tx,
                    ty,
                    tw0,
                    &title,
                    12.0,
                    scale,
                    FontRole::UiBold,
                    pal.part_text,
                    false,
                );

                // Row 2: Crisp capacity pill + color-coded filesystem pill
                let cap_str = format_gb(v.size);
                let fs_disp = v.fs_name();
                let b_cy = ty + line_h + px(11, scale);
                if fs_disp.is_empty() {
                    draw_badge_pill(
                        surf,
                        text,
                        tx,
                        b_cy,
                        tw,
                        &cap_str,
                        pal.badge_neutral_bg,
                        pal.badge_neutral_fg,
                        10.5,
                        scale,
                    );
                } else {
                    let cap_lm = text.layout_line(&cap_str, 10.5, scale, FontRole::UiBold);
                    let fs_lm = text.layout_line(&fs_disp, 10.5, scale, FontRole::UiBold);
                    let need_cap = cap_lm.width_phys + px(14, scale);
                    let need_fs = fs_lm.width_phys + px(14, scale);
                    let (bbg, bfg) = fs_badge_colors(&fs_disp, pal);
                    if need_cap + px(5, scale) + need_fs <= tw {
                        let cw = draw_badge_pill(
                            surf,
                            text,
                            tx,
                            b_cy,
                            need_cap,
                            &cap_str,
                            pal.badge_neutral_bg,
                            pal.badge_neutral_fg,
                            10.5,
                            scale,
                        );
                        draw_badge_pill(
                            surf,
                            text,
                            tx + cw + px(5, scale),
                            b_cy,
                            tw - cw - px(5, scale),
                            &fs_disp,
                            bbg,
                            bfg,
                            10.5,
                            scale,
                        );
                    } else {
                        // Tight tile: always show legible color-coded FS pill + best-fitting non-elided size
                        let tight_fs_lm = text.layout_line(&fs_disp, 9.5, scale, FontRole::UiBold);
                        let tight_fs_w = (tight_fs_lm.width_phys + px(8, scale)).min(tw);
                        let fw = draw_badge_pill_pad(
                            surf,
                            text,
                            tx,
                            b_cy,
                            tight_fs_w,
                            &fs_disp,
                            bbg,
                            bfg,
                            9.5,
                            4,
                            17,
                            scale,
                        );
                        let rem_w = (tw - fw - px(4, scale)).max(0);
                        let compact1 = format_compact_cap(v.size, false);
                        let compact0 = format_compact_cap(v.size, true);
                        let (cap_disp, cap_lpx) =
                            if text.layout_line(&cap_str, 10.5, scale, FontRole::UiRegular).width_phys <= rem_w {
                                (cap_str.as_str(), 10.5)
                            } else if text.layout_line(&compact1, 10.0, scale, FontRole::UiRegular).width_phys <= rem_w {
                                (compact1.as_str(), 10.0)
                            } else {
                                (compact0.as_str(), 9.5)
                            };
                        let clm = text.layout_line(cap_disp, cap_lpx, scale, FontRole::UiRegular);
                        if rem_w >= px(18, scale) {
                            draw_clipped_text(
                                surf,
                                text,
                                tx + fw + px(4, scale),
                                b_cy - clm.line_height_phys / 2,
                                rem_w,
                                cap_disp,
                                cap_lpx,
                                scale,
                                FontRole::UiRegular,
                                pal.part_text,
                                false,
                            );
                        }
                    }
                }

                // Row 3: Usage summary or status in high-contrast part_dim
                let line2 = if let Some(free) = v.free() {
                    if v.capacity() > 0 {
                        let used_pct =
                            ((1.0 - free as f64 / v.capacity() as f64) * 100.0).round() as i32;
                        if i18n::current_locale() == "en" {
                            format!("{used_pct}% used \u{00b7} {} free", format_gb(free))
                        } else {
                            format!(
                                "{}: {used_pct}% \u{00b7} {}: {}",
                                i18n::tr("Used"),
                                i18n::tr("Free"),
                                format_gb(free)
                            )
                        }
                    } else {
                        i18n::tr_dyn(&v.status()).into_owned()
                    }
                } else {
                    i18n::tr_dyn(&v.status()).into_owned()
                };
                ty = b_cy + px(13, scale);
                draw_clipped_text(
                    surf,
                    text,
                    tx,
                    ty,
                    tw,
                    &line2,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.part_dim,
                    false,
                );

                // Row 4: Full-pill usage fill bar inside each mounted partition
                if let Some(free) = v.free() {
                    if v.capacity() > 0 && tw >= px(24, scale) {
                        let used_frac =
                            (1.0 - (free as f64 / v.capacity() as f64)).clamp(0.0, 1.0);
                        let bar_h = px(6, scale).max(4);
                        let bar_y = r.bottom() - px(7, scale) - bar_h;
                        let bar_r = Rect::new(tx, bar_y, tw, bar_h);
                        fill_rounded_rect(surf, bar_r, bar_h / 2, pal.usage_track);
                        let fw = ((tw as f64 * used_frac).round() as i32).clamp(0, tw);
                        if fw > 0 {
                            fill_rounded_rect(
                                surf,
                                Rect::new(bar_r.x, bar_r.y, fw.max(bar_h), bar_h),
                                bar_h / 2,
                                usage_bar_color(used_frac, pal),
                            );
                        }
                    }
                }
            }
        }
    }

    // Crisp 2px accent border on selected partition (or 1px hover/normal border)
    if selected {
        stroke_rounded_rect(surf, r, rad, two, pal.accent);
    } else {
        let brd = if hovered { pal.tb_hover_border } else { pal.part_line };
        stroke_rounded_rect(surf, r, rad, one, brd);
    }
}

#[allow(clippy::too_many_arguments)]
fn toolbar_pill_width(
    text: &mut TextEngine,
    spec: &ToolbarSpec,
    tb_font: f32,
    scale: f32,
    pad_l: i32,
    ic: i32,
    ic_gap: i32,
    pad_r: i32,
) -> i32 {
    let role = if spec.primary {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let tw = text.layout_line(&spec.label, tb_font, scale, role).width_phys;
    pad_l + ic + ic_gap + tw + pad_r
}

#[allow(clippy::too_many_arguments)]
fn measure_toolbar_width(
    text: &mut TextEngine,
    specs: &[ToolbarSpec],
    tb_font: f32,
    scale: f32,
    pad_l: i32,
    ic: i32,
    ic_gap: i32,
    pad_r: i32,
    btn_gap: i32,
) -> i32 {
    let mut total = 0;
    for (idx, spec) in specs.iter().enumerate() {
        if idx > 0 {
            total += btn_gap;
        }
        total += toolbar_pill_width(text, spec, tb_font, scale, pad_l, ic, ic_gap, pad_r);
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static LOCALE_LOCK: Mutex<()> = Mutex::new(());

    struct LocaleRestore(&'static str);
    impl Drop for LocaleRestore {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(self.0);
        }
    }

    #[test]
    fn test_toolbar_all_buttons_fit_at_default_width_en_and_uk() {
        let _lock = LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = LocaleRestore(i18n::current_locale());
        let lay = Layout {
            disks: Vec::new(),
            roms: Vec::new(),
            volumes: Vec::new(),
            volume_map: std::collections::HashMap::new(),
            keep: Vec::new(),
            keep_notes: std::collections::HashMap::new(),
            reboot: std::collections::HashMap::new(),
            reboot_names: std::collections::HashMap::new(),
            reboot_cmd: String::new(),
            user: String::new(),
            root_prefix: String::new(),
            proc_dir: std::path::PathBuf::new(),
        };
        let mut text = TextEngine::new(None).expect("TextEngine init");
        let pal = Palette::dark_with_accent((56, 189, 248));

        for loc in ["en", "uk"] {
            let _ = i18n::set_active_locale(loc);
            for scale in [1.0f32, 2.0f32] {
                let w = (1100.0 * scale).round() as u32;
                let h = (680.0 * scale).round() as u32;
                let mut surf = ShmSurface::new_offscreen(w, h);
                let mut ui = UiState::default();
                let hits = render_main_window(&mut surf, &mut text, &lay, &mut ui, scale, &pal);

                let expected_ids = [
                    ToolId::Refresh,
                    ToolId::Open,
                    ToolId::Resize,
                    ToolId::ChangeLetter,
                    ToolId::MountToggle,
                    ToolId::AutoMount,
                    ToolId::Format,
                    ToolId::NewVolume,
                    ToolId::Properties,
                    ToolId::WriteIso,
                ];
                assert_eq!(
                    hits.tool_rects.len(),
                    expected_ids.len(),
                    "locale={loc} scale={scale}: expected all {} toolbar pills to fit at 1100 lpx, got {}",
                    expected_ids.len(),
                    hits.tool_rects.len()
                );
                for id in expected_ids {
                    assert!(
                        hits.tool_rects.iter().any(|b| b.id == id),
                        "locale={loc} scale={scale}: missing toolbar button {id:?}"
                    );
                }
                let ref_r = hits
                    .tool_rects
                    .iter()
                    .find(|b| b.id == ToolId::Refresh)
                    .unwrap()
                    .rect;
                for btn in hits.tool_rects.iter().filter(|b| b.id != ToolId::Refresh) {
                    assert!(
                        btn.rect.right() <= ref_r.x - px(10, scale),
                        "locale={loc} scale={scale}: button {:?} right={} overlaps Refresh x={}",
                        btn.id,
                        btn.rect.right(),
                        ref_r.x
                    );
                }
            }
        }
    }

    #[test]
    fn test_file_system_column_default_width_fits_uk_header() {
        let _lock = LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = LocaleRestore(i18n::current_locale());
        assert_eq!(VOL_COL_DEFAULT_W[3], 136);
        let _ = i18n::set_active_locale("uk");
        let mut text = TextEngine::new(None).expect("TextEngine init");
        let hdr = vol_col_label(VOL_COL_NAMES[3]);
        assert_eq!(hdr, "Файлова система");
        let tw_200 = text
            .layout_line(hdr, 12.0, 2.0, FontRole::UiBold)
            .width_phys;
        assert!(
            tw_200 + px(16, 2.0) <= px(VOL_COL_DEFAULT_W[3], 2.0),
            "UK File System header width ({tw_200} + 32) must fit in {}px",
            px(VOL_COL_DEFAULT_W[3], 2.0)
        );
    }
}
