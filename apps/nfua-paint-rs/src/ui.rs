//! 1:1 pixel-faithful UI layout, rendering, hit-testing, dropdown menus,
//! collapsible Layers panel, native Help/About/Unsaved modals, wheel burst coalescing,
//! interactive widgets, and live canvas tool overlays matching `nfua-paint`.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::time::Instant;

use nfua_common_rs::i18n;
use nfua_common_rs::scrollbar::{HScrollbar, VScrollbar};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::contrast_ink;

use crate::canvas::{human_bytes, Canvas, FloatingPiece, IRect, Layer};
use crate::icons;
use crate::theme::{
    PaintConfig, PaintPalette, ShapeMode, ToolKind, SMALL_FONT_LOGICAL_PX, TOOLBOX_ORDER,
    UI_FONT_LOGICAL_PX,
};

pub const ZOOM_PRESETS: &[f32] = &[
    1.0 / 64.0,
    1.0 / 48.0,
    1.0 / 32.0,
    1.0 / 24.0,
    1.0 / 16.0,
    1.0 / 12.0,
    1.0 / 8.0,
    1.0 / 6.0,
    1.0 / 5.0,
    1.0 / 4.0,
    1.0 / 3.0,
    0.5,
    1.0,
    2.0,
    3.0,
    4.0,
    5.0,
    6.0,
    8.0,
    10.0,
    12.0,
    16.0,
    20.0,
    24.0,
    32.0,
    48.0,
    64.0,
];

/// Coalesce rapid system wheel bursts (e.g., 3x scroll driver injecting 3 events per physical notch)
/// into exactly ONE clean step per physical wheel notch.
pub const WHEEL_BURST_MS: u128 = 45;

pub const VIEW_MARGIN_LOGICAL: f32 = 24.0;
pub const MENUBAR_H: i32 = 22;
pub const TOOLBAR_H: i32 = 36;
pub const TOOLBOX_W: i32 = 76;
pub const LAYERS_PANEL_W: i32 = 200;
pub const COLORBAR_H: i32 = 46;
pub const STATUSBAR_H: i32 = 26;

pub const MENU_TITLES: [&str; 6] = ["File", "Edit", "Image", "View", "Tools", "Help"];

fn display_layer_name(raw: &str) -> Cow<'_, str> {
    if raw == "Background" {
        return Cow::Borrowed(i18n::tr("Background"));
    }
    if raw == "Pasted Image" {
        return Cow::Borrowed(i18n::tr("Pasted Image"));
    }
    if raw == "Highlights" {
        return Cow::Borrowed(i18n::tr("Highlights"));
    }
    if let Some(stem) = raw.strip_suffix(" copy") {
        return Cow::Owned(format!("{} ({})", display_layer_name(stem), i18n::tr("Copy")));
    }
    if let Some(rest) = raw.strip_prefix("Layer ") {
        return Cow::Owned(format!("{}{rest}", i18n::tr("Layer ")));
    }
    i18n::tr_dyn(raw)
}

fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    if max_w <= 8 || text.measure_width(s, px, scale, role) <= max_w {
        return vec![s.to_string()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if !cur.is_empty() && text.measure_width(&cand, px, scale, role) > max_w {
            out.push(cur);
            cur = word.to_string();
        } else {
            cur = cand;
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.is_empty() {
        out.push(s.to_string());
    }
    out
}

fn shortcut_key_label(k: &str) -> Cow<'static, str> {
    match k {
        "Mouse wheel"
        | "Ctrl+wheel"
        | "Shift+wheel"
        | "Wheel / Ctrl+Wheel"
        | "Space+drag / Middle"
        | "Drag handle / edge"
        | "Arrows / Shift+arrows"
        | "Up / Down arrows"
        | "Enter / Esc"
        | "Layers panel + / Trash"
        | "Merge Down / Flatten"
        | "Eye icon / Opacity"
        | "Right mouse button" => Cow::Borrowed(i18n::tr(match k {
            "Mouse wheel" => "Mouse wheel",
            "Ctrl+wheel" => "Ctrl+wheel",
            "Shift+wheel" => "Shift+wheel",
            "Wheel / Ctrl+Wheel" => "Wheel / Ctrl+Wheel",
            "Space+drag / Middle" => "Space+drag / Middle",
            "Drag handle / edge" => "Drag handle / edge",
            "Arrows / Shift+arrows" => "Arrows / Shift+arrows",
            "Up / Down arrows" => "Up / Down arrows",
            "Enter / Esc" => "Enter / Esc",
            "Layers panel + / Trash" => "Layers panel + / Trash",
            "Merge Down / Flatten" => "Merge Down / Flatten",
            "Eye icon / Opacity" => "Eye icon / Opacity",
            _ => "Right mouse button",
        })),
        _ => Cow::Owned(k.to_string()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelKind {
    Zoom,
    Size,
}

/// Coalesces multi-event wheel bursts (both by monotonic `Instant` AND X11 event timestamp)
/// so 1 physical notch produces exactly 1 step even with a 3x desktop scroll multiplier.
#[derive(Debug, Clone, Default)]
pub struct WheelCoalescer {
    last_applied: Option<Instant>,
    last_x11_time: Option<u32>,
    last_dir: i32,
    last_kind: Option<WheelKind>,
}

impl WheelCoalescer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn accept(&mut self, now: Instant, x11_time: u32, dir: i32, kind: WheelKind) -> bool {
        let dir = if dir > 0 { 1 } else if dir < 0 { -1 } else { return false };
        if self.last_kind == Some(kind) && self.last_dir == dir {
            if let Some(prev) = self.last_applied {
                if now.duration_since(prev).as_millis() < WHEEL_BURST_MS {
                    return false;
                }
            }
            if x11_time != 0 {
                if let Some(prev_xt) = self.last_x11_time {
                    if prev_xt != 0 && x11_time.wrapping_sub(prev_xt) < WHEEL_BURST_MS as u32 {
                        return false;
                    }
                }
            }
        }
        self.last_applied = Some(now);
        self.last_x11_time = if x11_time != 0 { Some(x11_time) } else { None };
        self.last_dir = dir;
        self.last_kind = Some(kind);
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CropTarget {
    Canvas,
    PastedImage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingAction {
    Exit,
    New,
    NewFromClipboard,
    Open,
    OpenRecent(usize),
    OpenDropped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitAction {
    MenuTitle(usize),
    MenuItem(String),
    Undo,
    Redo,
    RotateMenu,
    ResizeQuick,
    ToggleLayersPanel,
    Tool(ToolKind),
    OptSizePreset(i32),
    OptModePreset(ShapeMode),
    SpinSize,
    StyleCycle,
    ToggleSmooth,
    ToggleTextBold,
    ToggleTextItalic,
    ToggleTextOpaque,
    SelectCrop,
    CropPastedImage,
    FloatToLayer,
    SelectCopy,
    SelectDelete,
    SelectAll,
    ApplyEffect,
    CropTargetPasted,
    CropTargetCanvas,
    CropAspectCycle,
    CropSwap,
    CropAuto,
    CropSnapToggle,
    CropApply,
    CropCancel,
    LayerAdd,
    LayerDelete,
    LayerMoveUp,
    LayerMoveDown,
    LayerMergeDown,
    LayerDuplicate,
    LayerFlatten,
    LayerOpacitySlider,
    LayerSelect(usize),
    LayerToggleVisible(usize),
    Color1Box,
    Color2Box,
    Swatch(usize),
    EditColors,
    ZoomOut,
    ZoomIn,
    ZoomSlider,
    ZoomMenu,
    ColorPickerApply((u8, u8, u8)),
    ModalClose,
    UnsavedSave,
    UnsavedDiscard,
    ResizeUnit(bool),
    ResizeField(u8),
    ResizeToggleAspect,
    ResizeToggleSmooth,
    ResizeApply,
    CanvasField(u8),
    CanvasAnchor(u8, u8),
    CanvasToggleTransparent,
    CanvasApply,
    QualityDelta(i32),
    QualityApply,
    CanvasEdgeResize(u8), // 1=right, 2=bottom, 3=corner
}

#[derive(Debug, Clone)]
pub struct HitBox {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub action: HitAction,
}

impl HitBox {
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone)]
pub struct DropdownEntry {
    pub id: String,
    pub label: String,
    pub shortcut: String,
    pub checked: Option<bool>,
    pub enabled: bool,
    pub separator: bool,
}

impl DropdownEntry {
    pub fn act(id: &str, label: &str, shortcut: &str) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            shortcut: shortcut.into(),
            checked: None,
            enabled: true,
            separator: false,
        }
    }

    pub fn check(id: &str, label: &str, shortcut: &str, on: bool) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            shortcut: shortcut.into(),
            checked: Some(on),
            enabled: true,
            separator: false,
        }
    }

    pub fn sep() -> Self {
        Self {
            id: String::new(),
            label: String::new(),
            shortcut: String::new(),
            checked: None,
            enabled: false,
            separator: true,
        }
    }

    pub fn with_enabled(mut self, en: bool) -> Self {
        self.enabled = en;
        self
    }
}

#[derive(Debug, Clone)]
pub struct OpenMenu {
    pub anchor_x: i32,
    pub anchor_y: i32,
    pub menu_index: Option<usize>,
    pub items: Vec<DropdownEntry>,
}

/// Interactive Shape / Region rubber-band state.
#[derive(Debug, Clone)]
pub struct ShapeDrag {
    pub tool: ToolKind,
    pub start: (f32, f32),
    pub cur: (f32, f32),
    pub c1: (u8, u8, u8),
    pub c2: (u8, u8, u8),
    pub shift: bool,
    pub alt: bool,
}

/// Active live Text editing state.
#[derive(Debug, Clone)]
pub struct TextEditState {
    pub x: f32,
    pub y: f32,
    pub text: String,
    pub caret: usize,
    pub color: (u8, u8, u8),
    pub dragging: Option<(f32, f32, f32, f32)>,
}

/// Active Crop tool state (supports cropping EITHER whole canvas OR pasted floating image).
#[derive(Debug, Clone)]
pub struct CropState {
    pub target: CropTarget,
    pub bounds: IRect,
    pub rect: IRect,
    pub drag_handle: Option<String>,
    pub drag_start_rect: IRect,
    pub drag_start_img: (f32, f32),
    pub active_handle: String,
    pub snapped_x: Option<i32>,
    pub snapped_y: Option<i32>,
    pub hist: Vec<IRect>,
    pub fut: Vec<IRect>,
}

/// Active Selection state.
#[derive(Debug, Clone)]
pub struct SelectState {
    pub rect: Option<IRect>,
    pub free_pts: Vec<(f32, f32)>,
    pub floating: Option<FloatingPiece>,
    pub drag_mode: Option<SelectDragMode>,
    /// Shape of a finished free-form selection; only valid while `rect == lasso.rect`.
    pub lasso: Option<LassoShape>,
}

/// A finished free-form selection: its bounding rect, per-pixel mask and outline.
#[derive(Debug, Clone)]
pub struct LassoShape {
    pub rect: IRect,
    pub mask: Vec<bool>,
    pub pts: Vec<(f32, f32)>,
}

impl SelectState {
    /// The free-form mask of the current selection, if it is a free-form one.
    pub fn active_lasso(&self) -> Option<&LassoShape> {
        self.lasso.as_ref().filter(|l| Some(l.rect) == self.rect)
    }
}

#[derive(Debug, Clone)]
pub enum SelectDragMode {
    NewRect { sx: f32, sy: f32 },
    NewFree,
    MoveFloat { sx: f32, sy: f32, orig_x: i32, orig_y: i32 },
}

/// Inline Color Picker modal (opened by "Edit colours..." or clicking Color 1/2).
#[derive(Debug, Clone)]
pub struct ColorPickerModal {
    pub slot: u8,
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// Resize & Skew modal (`Ctrl+W`).
#[derive(Debug, Clone)]
pub struct ResizeModal {
    pub orig_w: u32,
    pub orig_h: u32,
    pub by_percent: bool,
    pub w_text: String,
    pub h_text: String,
    pub keep_aspect: bool,
    pub smooth: bool,
    pub skew_h_text: String,
    pub skew_v_text: String,
    pub active_field: u8, // 0=w, 1=h, 2=skew_h, 3=skew_v
}

impl ResizeModal {
    pub fn new(w: u32, h: u32) -> Self {
        Self {
            orig_w: w.max(1),
            orig_h: h.max(1),
            by_percent: true,
            w_text: "100".into(),
            h_text: "100".into(),
            keep_aspect: true,
            smooth: true,
            skew_h_text: "0".into(),
            skew_v_text: "0".into(),
            active_field: 0,
        }
    }

    pub fn set_unit(&mut self, by_percent: bool) {
        if self.by_percent == by_percent {
            return;
        }
        self.by_percent = by_percent;
        if by_percent {
            self.w_text = "100".into();
            self.h_text = "100".into();
        } else {
            self.w_text = self.orig_w.to_string();
            self.h_text = self.orig_h.to_string();
        }
    }

    pub fn sync_aspect(&mut self, edited_w: bool) {
        if !self.keep_aspect {
            return;
        }
        if self.by_percent {
            if edited_w {
                self.h_text = self.w_text.clone();
            } else {
                self.w_text = self.h_text.clone();
            }
        } else if edited_w {
            if let Ok(v) = self.w_text.trim().parse::<u32>() {
                let nh = (((v as f64) * (self.orig_h as f64) / (self.orig_w as f64)).round() as u32).max(1);
                self.h_text = nh.to_string();
            }
        } else if let Ok(v) = self.h_text.trim().parse::<u32>() {
            let nw = (((v as f64) * (self.orig_w as f64) / (self.orig_h as f64)).round() as u32).max(1);
            self.w_text = nw.to_string();
        }
    }

    pub fn target_size(&self) -> (u32, u32) {
        if self.by_percent {
            let pw = self.w_text.trim().parse::<f64>().unwrap_or(100.0).clamp(1.0, 10000.0);
            let ph = self.h_text.trim().parse::<f64>().unwrap_or(100.0).clamp(1.0, 10000.0);
            let nw = ((self.orig_w as f64) * pw / 100.0).round().clamp(1.0, 16000.0) as u32;
            let nh = ((self.orig_h as f64) * ph / 100.0).round().clamp(1.0, 16000.0) as u32;
            (nw, nh)
        } else {
            let nw = self.w_text.trim().parse::<u32>().unwrap_or(self.orig_w).clamp(1, 16000);
            let nh = self.h_text.trim().parse::<u32>().unwrap_or(self.orig_h).clamp(1, 16000);
            (nw, nh)
        }
    }

    pub fn skew_degrees(&self) -> (i32, i32) {
        let kh = self.skew_h_text.trim().parse::<i32>().unwrap_or(0).clamp(-89, 89);
        let kv = self.skew_v_text.trim().parse::<i32>().unwrap_or(0).clamp(-89, 89);
        (kh, kv)
    }
}

/// Canvas Size modal with 3x3 interactive AnchorGrid (`Ctrl+Shift+W`).
#[derive(Debug, Clone)]
pub struct CanvasSizeModal {
    pub orig_w: u32,
    pub orig_h: u32,
    pub w_text: String,
    pub h_text: String,
    pub anchor_x: u8, // 0=left, 1=center, 2=right
    pub anchor_y: u8, // 0=top, 1=middle, 2=bottom
    pub transparent: bool,
    pub active_field: u8, // 0=w, 1=h
}

impl CanvasSizeModal {
    pub fn new(w: u32, h: u32) -> Self {
        Self {
            orig_w: w.max(1),
            orig_h: h.max(1),
            w_text: w.to_string(),
            h_text: h.to_string(),
            anchor_x: 1,
            anchor_y: 1,
            transparent: false,
            active_field: 0,
        }
    }

    pub fn target_size(&self) -> (u32, u32) {
        let nw = self.w_text.trim().parse::<u32>().unwrap_or(self.orig_w).clamp(1, 16000);
        let nh = self.h_text.trim().parse::<u32>().unwrap_or(self.orig_h).clamp(1, 16000);
        (nw, nh)
    }
}

/// JPEG / WebP save quality modal.
#[derive(Debug, Clone)]
pub struct QualityModal {
    pub fmt_label: String,
    pub is_webp: bool,
    pub quality: i32,
    pub target_path: Option<std::path::PathBuf>,
}

/// Native X11 modal dialogs.
#[derive(Debug, Clone)]
pub enum ActiveModal {
    ColorPicker(ColorPickerModal),
    Resize(ResizeModal),
    CanvasSize(CanvasSizeModal),
    Quality(QualityModal),
    Shortcuts { scroll: i32 },
    About { scroll: i32 },
    UnsavedConfirm { action: PendingAction },
}

/// Canvas viewport state (zoom in device pixels, offset in physical pixels from viewport origin).
#[derive(Debug, Clone)]
pub struct Viewport {
    pub vx: i32,
    pub vy: i32,
    pub vw: i32,
    pub vh: i32,
    pub zoom: f32,
    pub ox: f32,
    pub oy: f32,
    pub fit_mode: bool,
}

impl Viewport {
    pub fn new() -> Self {
        Self {
            vx: 0,
            vy: 0,
            vw: 800,
            vh: 600,
            zoom: 1.0,
            ox: 0.0,
            oy: 0.0,
            fit_mode: true,
        }
    }

    pub fn update_bounds(
        &mut self,
        win_w: i32,
        win_h: i32,
        scale: f32,
        show_status: bool,
        show_layers: bool,
    ) {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        self.vx = s(TOOLBOX_W) + s(1);
        self.vy = s(MENUBAR_H + TOOLBAR_H);
        let bottom = s(1 + COLORBAR_H) + if show_status { s(STATUSBAR_H) } else { 0 };
        let right = if show_layers { s(LAYERS_PANEL_W) + s(1) } else { 0 };
        self.vw = (win_w - self.vx - right).max(16);
        self.vh = (win_h - self.vy - bottom).max(16);
    }

    pub fn fit_or_actual(&mut self, img_w: u32, img_h: u32, scale: f32, cap: Option<f32>) {
        let m = 2.0 * VIEW_MARGIN_LOGICAL * scale;
        let zx = (self.vw as f32 - m).max(8.0) / (img_w.max(1) as f32);
        let zy = (self.vh as f32 - m).max(8.0) / (img_h.max(1) as f32);
        let raw = zx.min(zy).clamp(1.0 / 64.0, 64.0);
        let mut z = ZOOM_PRESETS
            .iter()
            .copied()
            .rfind(|&p| p <= raw * 1.0001)
            .unwrap_or(ZOOM_PRESETS[0]);
        if let Some(c) = cap {
            z = z.min(c);
        }
        self.zoom = z;
        self.fit_mode = true;
        self.center(img_w, img_h, scale);
    }

    pub fn center(&mut self, img_w: u32, img_h: u32, scale: f32) {
        self.ox = ((self.vw as f32 - img_w as f32 * self.zoom) * 0.5).round();
        self.oy = ((self.vh as f32 - img_h as f32 * self.zoom) * 0.5).round();
        self.clamp_offset(img_w, img_h, scale);
    }

    pub fn clamp_offset(&mut self, img_w: u32, img_h: u32, scale: f32) {
        let m = VIEW_MARGIN_LOGICAL * scale;
        let iw = img_w as f32 * self.zoom;
        let ih = img_h as f32 * self.zoom;
        let w = self.vw as f32;
        let h = self.vh as f32;
        if iw + 2.0 * m <= w {
            self.ox = ((w - iw) * 0.5).round();
        } else {
            self.ox = self.ox.clamp(w - m - iw, m).round();
        }
        if ih + 2.0 * m <= h {
            self.oy = ((h - ih) * 0.5).round();
        } else {
            self.oy = self.oy.clamp(h - m - ih, m).round();
        }
    }

    pub fn pan_by(&mut self, dx: f32, dy: f32, img_w: u32, img_h: u32, scale: f32) -> bool {
        let old = (self.ox, self.oy);
        self.ox += dx;
        self.oy += dy;
        self.clamp_offset(img_w, img_h, scale);
        (self.ox - old.0).abs() > 0.1 || (self.oy - old.1).abs() > 0.1
    }

    pub fn set_scroll_x(&mut self, sx: i32, img_w: u32, img_h: u32, scale: f32) -> bool {
        let old = self.ox;
        let m_px = VIEW_MARGIN_LOGICAL * scale;
        self.ox = m_px - sx as f32;
        self.clamp_offset(img_w, img_h, scale);
        (self.ox - old).abs() > 0.1
    }

    pub fn set_scroll_y(&mut self, sy: i32, img_w: u32, img_h: u32, scale: f32) -> bool {
        let old = self.oy;
        let m_px = VIEW_MARGIN_LOGICAL * scale;
        self.oy = m_px - sy as f32;
        self.clamp_offset(img_w, img_h, scale);
        (self.oy - old).abs() > 0.1
    }

    pub fn scrollbars(&self, img_w: u32, img_h: u32, scale: f32) -> (Option<HScrollbar>, Option<VScrollbar>) {
        let sb_th = (17.0 * scale).round() as i32;
        let m_px = VIEW_MARGIN_LOGICAL * scale;
        let total_w = (img_w as f32 * self.zoom + 2.0 * m_px).round() as i32;
        let total_h = (img_h as f32 * self.zoom + 2.0 * m_px).round() as i32;
        let need_h = total_w > self.vw + 1;
        let need_v = total_h > self.vh + 1;
        let min_thumb = (24.0 * scale).round() as i32;
        let min_hit = (14.0 * scale).round() as i32;

        let hsb = if need_h {
            let track_y = self.vy + self.vh - sb_th;
            let track_w = (self.vw - if need_v { sb_th } else { 0 }).max(1);
            let cur_sx = (m_px - self.ox).round() as i32;
            HScrollbar::compute(self.vx, track_y, track_w, sb_th, self.vw, total_w, cur_sx, min_thumb, min_hit)
        } else {
            None
        };
        let vsb = if need_v {
            let track_x = self.vx + self.vw - sb_th;
            let track_h = (self.vh - if need_h { sb_th } else { 0 }).max(1);
            let cur_sy = (m_px - self.oy).round() as i32;
            VScrollbar::compute(track_x, self.vy, sb_th, track_h, self.vh, total_h, cur_sy, min_thumb, min_hit)
        } else {
            None
        };
        (hsb, vsb)
    }

    pub fn set_zoom(&mut self, z: f32, anchor_win: Option<(f32, f32)>, img_w: u32, img_h: u32, scale: f32) {
        let nz = z.clamp(1.0 / 64.0, 64.0);
        let (ax, ay) = anchor_win
            .map(|(x, y)| (x - self.vx as f32, y - self.vy as f32))
            .unwrap_or((self.vw as f32 * 0.5, self.vh as f32 * 0.5));
        let ix = (ax - self.ox) / self.zoom;
        let iy = (ay - self.oy) / self.zoom;
        self.zoom = nz;
        self.fit_mode = false;
        self.ox = ax - ix * nz;
        self.oy = ay - iy * nz;
        self.clamp_offset(img_w, img_h, scale);
    }

    pub fn zoom_step(&mut self, dir: i32, anchor_win: Option<(f32, f32)>, img_w: u32, img_h: u32, scale: f32) {
        let nz = if dir > 0 {
            ZOOM_PRESETS
                .iter()
                .copied()
                .find(|&p| p > self.zoom * 1.001)
                .unwrap_or(64.0)
        } else {
            ZOOM_PRESETS
                .iter()
                .rev()
                .copied()
                .find(|&p| p < self.zoom / 1.001)
                .unwrap_or(1.0 / 64.0)
        };
        self.set_zoom(nz, anchor_win, img_w, img_h, scale);
    }

    pub fn win_to_img(&self, wx: f32, wy: f32) -> (f32, f32) {
        let dx = wx - self.vx as f32;
        let dy = wy - self.vy as f32;
        ((dx - self.ox) / self.zoom, (dy - self.oy) / self.zoom)
    }

    pub fn img_to_win(&self, ix: f32, iy: f32) -> (f32, f32) {
        (
            self.vx as f32 + self.ox + ix * self.zoom,
            self.vy as f32 + self.oy + iy * self.zoom,
        )
    }

    pub fn contains_win(&self, wx: i32, wy: i32) -> bool {
        wx >= self.vx && wx < self.vx + self.vw && wy >= self.vy && wy < self.vy + self.vh
    }
}

pub fn snap_zoom_preset(z: f32) -> f32 {
    let lz = z.max(1e-6).ln();
    ZOOM_PRESETS
        .iter()
        .copied()
        .min_by(|a, b| (a.ln() - lz).abs().partial_cmp(&(b.ln() - lz).abs()).unwrap())
        .unwrap_or(1.0)
}

pub fn zoom_label(z: f32) -> String {
    if z >= 1.0 {
        format!("{:.0}%", z * 100.0)
    } else {
        let pct = z * 100.0;
        if (pct - pct.round()).abs() < 0.05 {
            format!("{:.0}%", pct.round())
        } else {
            format!("{pct:.1}%")
        }
    }
}

/// Complete transient UI render context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintScrollDrag {
    CanvasH(i32),
    CanvasV(i32),
    Layers(i32),
}

pub struct RenderState<'a> {
    pub pal: &'a PaintPalette,
    pub scale: f32,
    pub cfg: &'a PaintConfig,
    pub canvas: &'a Canvas,
    pub view: &'a Viewport,
    pub active_tool: ToolKind,
    pub hover_action: Option<&'a HitAction>,
    /// Modal control held down by a left press (drawn pressed while the pointer is on it).
    pub pressed_action: Option<&'a HitAction>,
    pub cursor_win: Option<(i32, i32)>,
    pub cursor_img: Option<(i32, i32)>,
    pub status_note: &'a str,
    pub open_menu: Option<&'a OpenMenu>,
    pub menu_hover_idx: Option<usize>,
    pub shape_drag: Option<&'a ShapeDrag>,
    pub text_edit: Option<&'a TextEditState>,
    pub crop: Option<&'a CropState>,
    pub select: &'a SelectState,
    pub modal: Option<&'a ActiveModal>,
    pub spin_editing: Option<&'a str>,
    pub canvas_resize_preview: Option<(u32, u32)>,
    pub layers_panel_open: bool,
    pub layers_scroll: i32,
    pub sb_drag: Option<PaintScrollDrag>,
}

pub struct FrameLayout {
    pub hits: Vec<HitBox>,
    pub zoom_slider_rect: (i32, i32, i32, i32),
    pub opacity_slider_rect: (i32, i32, i32, i32),
    pub layers_panel_rect: (i32, i32, i32, i32),
    pub layers_sb: Option<VScrollbar>,
    pub canvas_hsb: Option<HScrollbar>,
    pub canvas_vsb: Option<VScrollbar>,
}

/// The modal control drawn pressed: the armed one, only while the pointer is still on it.
pub(crate) fn pressed_modal_hit<'h>(
    modal_hits: &'h [HitBox],
    pressed: Option<&HitAction>,
    cursor: Option<(i32, i32)>,
) -> Option<&'h HitBox> {
    let (pressed, (cx, cy)) = (pressed?, cursor?);
    modal_hits.iter().rev().find(|h| h.contains(cx, cy)).filter(|h| &h.action == pressed)
}

/// Draw the ENTIRE 1:1 NFUA Paint window into `surf` atomically (single buffer, zero flicker!).
pub fn render_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &RenderState<'_>,
) -> FrameLayout {
    let s = |v: i32| ((v as f32) * st.scale).round() as i32;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let pal = st.pal;
    let mut hits = Vec::with_capacity(128);

    let menubar_h = s(MENUBAR_H);
    let toolbar_h = s(TOOLBAR_H);
    let top_h = menubar_h + toolbar_h;
    let toolbox_w = s(TOOLBOX_W);
    let line_px = s(1).max(1);
    let colorbar_h = s(COLORBAR_H);
    let statusbar_h = if st.cfg.statusbar { s(STATUSBAR_H) } else { 0 };
    let bottom_h = line_px + colorbar_h + statusbar_h;
    let mid_h = (h - top_h - bottom_h).max(1);

    let (asc9, desc9, _lh9) = text.line_metrics(UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
    let (asc8, desc8, _lh8) = text.line_metrics(SMALL_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
    let center_y9 = |ry: i32, rh: i32| ry + (rh + asc9 - desc9) / 2;
    let center_y8 = |ry: i32, rh: i32| ry + (rh + asc8 - desc8) / 2;

    // -----------------------------------------------------------------------
    // 1. Canvas Viewport (background + composited layers + live tool overlays)
    // -----------------------------------------------------------------------
    surf.fill_rect(st.view.vx, st.view.vy, st.view.vw, st.view.vh, pal.bg);
    let (canvas_hsb, canvas_vsb) = render_canvas_viewport(surf, text, st);

    // -----------------------------------------------------------------------
    // 2. Menu Bar (y = 0..22 logical)
    // -----------------------------------------------------------------------
    surf.fill_rect(0, 0, w, menubar_h, pal.title);
    let mut mx = s(4);
    for (idx, title_key) in MENU_TITLES.iter().enumerate() {
        let title = i18n::tr(title_key);
        let tw = text.measure_width(title, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
        let pad_x = s(11);
        let bw = tw + pad_x * 2;
        let active_menu = st.open_menu.and_then(|m| m.menu_index) == Some(idx);
        let hovered = st.hover_action == Some(&HitAction::MenuTitle(idx));
        if active_menu {
            surf.fill_rect(mx, 0, bw, menubar_h, pal.press);
        } else if hovered {
            surf.fill_rect(mx, 0, bw, menubar_h, pal.hover);
        }
        surf.draw_text(
            text,
            mx + pad_x,
            center_y9(0, menubar_h),
            mx + bw,
            title,
            UI_FONT_LOGICAL_PX,
            st.scale,
            FontRole::UiRegular,
            pal.text,
        );
        hits.push(HitBox {
            x: mx,
            y: 0,
            w: bw,
            h: menubar_h,
            action: HitAction::MenuTitle(idx),
        });
        mx += bw;
    }

    // -----------------------------------------------------------------------
    // 3. Top Toolbar + Dynamic OptionsBar + Right-Side "Layers" Toggle Button
    // -----------------------------------------------------------------------
    surf.fill_rect(0, menubar_h, w, toolbar_h, pal.title);
    surf.fill_rect(0, top_h - line_px, w, line_px, pal.line);

    let tb_btn_y = menubar_h + s(2);
    let tb_sz = s(32);

    // Undo button
    let undo_en = st.canvas.can_undo()
        || st.crop.as_ref().is_some_and(|c| !c.hist.is_empty())
        || st.select.floating.is_some();
    draw_flat_icon_btn(
        surf,
        s(4),
        tb_btn_y,
        tb_sz,
        tb_sz,
        "undo",
        undo_en,
        false,
        st.hover_action == Some(&HitAction::Undo),
        pal,
        st.scale,
        false,
    );
    hits.push(HitBox { x: s(4), y: tb_btn_y, w: tb_sz, h: tb_sz, action: HitAction::Undo });

    // Redo button
    let redo_en = st.canvas.can_redo() || st.crop.as_ref().is_some_and(|c| !c.fut.is_empty());
    draw_flat_icon_btn(
        surf,
        s(37),
        tb_btn_y,
        tb_sz,
        tb_sz,
        "redo",
        redo_en,
        false,
        st.hover_action == Some(&HitAction::Redo),
        pal,
        st.scale,
        false,
    );
    hits.push(HitBox { x: s(37), y: tb_btn_y, w: tb_sz, h: tb_sz, action: HitAction::Redo });

    // Separator 1
    surf.fill_rect(s(74), menubar_h + s(5), line_px, toolbar_h - s(10), pal.border);

    // Rotate dropdown button
    let rot_w = s(42);
    draw_flat_icon_btn(
        surf,
        s(80),
        tb_btn_y,
        rot_w,
        tb_sz,
        "rotate",
        true,
        false,
        st.hover_action == Some(&HitAction::RotateMenu),
        pal,
        st.scale,
        true,
    );
    hits.push(HitBox { x: s(80), y: tb_btn_y, w: rot_w, h: tb_sz, action: HitAction::RotateMenu });

    // Resize button
    draw_flat_icon_btn(
        surf,
        s(123),
        tb_btn_y,
        tb_sz,
        tb_sz,
        "resize",
        true,
        false,
        st.hover_action == Some(&HitAction::ResizeQuick),
        pal,
        st.scale,
        false,
    );
    hits.push(HitBox { x: s(123), y: tb_btn_y, w: tb_sz, h: tb_sz, action: HitAction::ResizeQuick });

    // Separator 2
    surf.fill_rect(s(160), menubar_h + s(5), line_px, toolbar_h - s(10), pal.border);

    // Right-aligned "Layers" toggle button
    let layers_lbl = if st.canvas.layers.len() > 1 {
        format!("{} ({})", i18n::tr("Layers"), st.canvas.layers.len())
    } else {
        i18n::tr("Layers").to_string()
    };
    let l_tw = text.measure_width(&layers_lbl, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
    let l_bw = l_tw + s(32);
    let l_bh = s(28);
    let l_bx = (w - l_bw - s(6)).max(s(180));
    let l_by = menubar_h + (toolbar_h - l_bh) / 2;
    if st.layers_panel_open {
        surf.fill_rect(l_bx, l_by, l_bw, l_bh, pal.checked);
        surf.fill_rect(l_bx, l_by + l_bh - s(2), l_bw, s(2), pal.accent);
    } else if st.hover_action == Some(&HitAction::ToggleLayersPanel) {
        surf.fill_rect(l_bx, l_by, l_bw, l_bh, pal.hover);
    }
    icons::draw_action_icon(
        surf,
        "layers",
        l_bx + s(6),
        l_by + s(5),
        l_bh - s(10),
        l_bh - s(10),
        pal.text,
        pal.accent,
    );
    surf.draw_text(
        text,
        l_bx + s(26),
        center_y9(l_by, l_bh),
        l_bx + l_bw - s(4),
        &layers_lbl,
        UI_FONT_LOGICAL_PX,
        st.scale,
        FontRole::UiRegular,
        pal.text,
    );
    hits.push(HitBox {
        x: l_bx,
        y: l_by,
        w: l_bw,
        h: l_bh,
        action: HitAction::ToggleLayersPanel,
    });

    // Separator left of Layers button
    surf.fill_rect(l_bx - s(6), menubar_h + s(5), line_px, toolbar_h - s(10), pal.border);

    // Dynamic OptionsBar for active tool (stops cleanly before Layers toggle button)
    let opt_w = (l_bx - s(12) - s(172)).max(0);
    render_options_bar(surf, text, st, s(172), menubar_h + s(1), opt_w, toolbar_h - s(2), &mut hits);

    // -----------------------------------------------------------------------
    // 4. Left ToolBox (x = 0..76 logical) + 1px divider + OptionsBox
    // -----------------------------------------------------------------------
    surf.fill_rect(0, top_h, toolbox_w, mid_h, pal.title);
    surf.fill_rect(toolbox_w, top_h, line_px, mid_h, pal.line);

    let gx0 = s(5);
    let gy0 = top_h + s(6);
    let tsz = s(32);
    let tgap = s(2);
    for (i, &tool) in TOOLBOX_ORDER.iter().enumerate() {
        let col = (i % 2) as i32;
        let row = (i / 2) as i32;
        let bx = gx0 + col * (tsz + tgap);
        let by = gy0 + row * (tsz + tgap);
        let checked = st.active_tool == tool;
        let hovered = st.hover_action == Some(&HitAction::Tool(tool));
        let tile_bg = if checked {
            surf.fill_rect(bx, by, tsz, tsz, pal.checked);
            surf.fill_rect(bx, by + tsz - s(2), tsz, s(2), pal.accent);
            pal.checked
        } else if hovered {
            surf.fill_rect(bx, by, tsz, tsz, pal.hover);
            pal.hover
        } else {
            pal.title
        };
        let pad = s(5);
        icons::draw_tool_icon(
            surf,
            tool,
            bx + pad,
            by + pad,
            tsz - pad * 2,
            tsz - pad * 2,
            pal.text,
            tile_bg,
        );
        hits.push(HitBox { x: bx, y: by, w: tsz, h: tsz, action: HitAction::Tool(tool) });
    }

    // OptionsBox below the 2x8 tool grid
    let ob_x = s(5);
    let ob_y = gy0 + 8 * (tsz + tgap) + s(4);
    let ob_w = s(2 * 32 + 2);
    let ob_h = s(150);
    if ob_y + ob_h <= h - bottom_h {
        surf.fill_rect(ob_x, ob_y, ob_w, ob_h, pal.deep);
        surf.stroke_rect(ob_x, ob_y, ob_w, ob_h, line_px, pal.border);

        let mut ry = ob_y + s(4);
        let rx = ob_x + s(4);
        let rw = ob_w - s(8);
        if matches!(st.active_tool, ToolKind::Rect | ToolKind::Ellipse) {
            let cur_mode = st.cfg.opts.shape_mode_for(st.active_tool);
            let rh = s(20);
            for mode in [ShapeMode::Outline, ShapeMode::Both, ShapeMode::Fill] {
                if cur_mode == mode {
                    surf.fill_rect(rx, ry, rw, rh, pal.accent);
                }
                let bx = rx + s(10);
                let by = ry + s(3);
                let bw = rw - s(20);
                let bh = rh - s(6);
                if matches!(mode, ShapeMode::Both | ShapeMode::Fill) {
                    surf.fill_rect(bx, by, bw, bh, pal.fillbox);
                }
                if matches!(mode, ShapeMode::Outline | ShapeMode::Both) {
                    surf.stroke_rect(bx, by, bw, bh, s(2).max(1), pal.text);
                }
                hits.push(HitBox { x: rx, y: ry, w: rw, h: rh, action: HitAction::OptModePreset(mode) });
                ry += s(22);
            }
            ry += s(4);
        }

        let cur_val = st.cfg.opts.size_for(st.active_tool);
        let row_h = s(16);
        let is_label_kind = matches!(
            st.active_tool,
            ToolKind::Text | ToolKind::Fill | ToolKind::Blur | ToolKind::Pixelate
        );
        let mut lbl_buf = String::with_capacity(12);
        for &val in st.active_tool.box_presets() {
            if ry + row_h > ob_y + ob_h - s(2) {
                break;
            }
            let sel = cur_val == val;
            if sel {
                surf.fill_rect(rx, ry, rw, row_h, pal.accent);
            }
            let fg = if sel { contrast_ink(pal.accent) } else { pal.text };
            if is_label_kind {
                let unit = if st.active_tool == ToolKind::Fill { " %" } else { " px" };
                lbl_buf.clear();
                let _ = write!(lbl_buf, "{val}{unit}");
                let tw = text.measure_width(&lbl_buf, SMALL_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    rx + (rw - tw) / 2,
                    center_y8(ry, row_h),
                    rx + rw,
                    &lbl_buf,
                    SMALL_FONT_LOGICAL_PX,
                    st.scale,
                    FontRole::UiRegular,
                    fg,
                );
            } else {
                let t = ((val as f32 * 0.5).clamp(1.0, 12.0) * st.scale).round() as i32;
                let bar_y = ry + (row_h - t) / 2;
                surf.fill_rect(rx + s(6), bar_y, rw - s(12), t.max(1), fg);
            }
            hits.push(HitBox { x: rx, y: ry, w: rw, h: row_h, action: HitAction::OptSizePreset(val) });
            ry += s(18);
        }
    }

    // -----------------------------------------------------------------------
    // 4B. Collapsible Right-Side Layers Panel (when open)
    // -----------------------------------------------------------------------
    let mut opacity_slider_rect = (0, 0, 0, 0);
    let mut layers_panel_rect = (0, 0, 0, 0);
    let mut layers_sb: Option<VScrollbar> = None;
    if st.layers_panel_open {
        let lpw = s(LAYERS_PANEL_W);
        let lpx = w - lpw;
        layers_panel_rect = (lpx, top_h, lpw, mid_h);
        let (op_r, lsb) = render_layers_panel(surf, text, st, lpx, top_h, lpw, mid_h, &mut hits);
        opacity_slider_rect = op_r;
        layers_sb = lsb;
    }

    // -----------------------------------------------------------------------
    // 5. Bottom Colour Bar (1px divider + 46 logical px)
    // -----------------------------------------------------------------------
    let cb_line_y = h - bottom_h;
    let cb_y = cb_line_y + line_px;
    surf.fill_rect(0, cb_line_y, w, line_px, pal.line);
    surf.fill_rect(0, cb_y, w, colorbar_h, pal.title);

    let cbox_x = s(6);
    let cbox_y = cb_y + s(3);

    // Colour 2 (underneath)
    let c2x = cbox_x + s(18);
    let c2y = cbox_y + s(12);
    let csz = s(24);
    surf.fill_rect(c2x, c2y, csz, csz, st.cfg.color2);
    surf.stroke_rect(
        c2x,
        c2y,
        csz,
        csz,
        line_px,
        if st.hover_action == Some(&HitAction::Color2Box) { pal.swatch_hover } else { pal.swatch_edge },
    );

    // Colour 1 (on top)
    let c1x = cbox_x + s(4);
    let c1y = cbox_y + s(2);
    surf.fill_rect(c1x, c1y, csz, csz, st.cfg.color1);
    surf.stroke_rect(
        c1x,
        c1y,
        csz,
        csz,
        line_px,
        if st.hover_action == Some(&HitAction::Color1Box) { pal.swatch_hover } else { pal.swatch_edge },
    );
    hits.push(HitBox { x: c1x, y: c1y, w: csz, h: csz, action: HitAction::Color1Box });
    hits.push(HitBox { x: c2x, y: c2y, w: csz, h: csz, action: HitAction::Color2Box });

    // 28 palette swatches (2 rows x 14 columns)
    let sw_x0 = cbox_x + s(52);
    let sw_y0 = cbox_y + s(2);
    let sw = s(16);
    let sw_step = s(18);
    for (i, &col) in st.cfg.palette.iter().enumerate() {
        let row = (i / 14) as i32;
        let col_i = (i % 14) as i32;
        let sx = sw_x0 + col_i * sw_step;
        let sy = sw_y0 + row * sw_step;
        surf.fill_rect(sx, sy, sw, sw, col);
        let hov = st.hover_action == Some(&HitAction::Swatch(i));
        surf.stroke_rect(sx, sy, sw, sw, line_px, if hov { pal.swatch_hover } else { pal.swatch_edge });
        hits.push(HitBox { x: sx - s(1), y: sy - s(1), w: sw + s(2), h: sw + s(2), action: HitAction::Swatch(i) });
    }

    // "Edit colours..." button
    let ec_lbl = i18n::tr("Edit colours...");
    let ec_x = cbox_x + s(52 + 14 * 18 + 8);
    let ec_h = s(30);
    let ec_y = cb_y + (colorbar_h - ec_h) / 2;
    let ec_w = text.measure_width(ec_lbl, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular) + s(16);
    if st.hover_action == Some(&HitAction::EditColors) {
        surf.fill_rect(ec_x, ec_y, ec_w, ec_h, pal.hover);
    }
    surf.draw_text(
        text,
        ec_x + s(8),
        center_y9(ec_y, ec_h),
        ec_x + ec_w,
        ec_lbl,
        UI_FONT_LOGICAL_PX,
        st.scale,
        FontRole::UiRegular,
        pal.text,
    );
    hits.push(HitBox { x: ec_x, y: ec_y, w: ec_w, h: ec_h, action: HitAction::EditColors });

    // Active layer indicator pill on right side of colour bar when multi-layer
    if st.canvas.layers.len() > 1 {
        let al = st.canvas.active_layer_ref();
        let linfo = format!("{}: {} ({}/{})", i18n::tr("Layers"), display_layer_name(&al.name), st.canvas.active_layer + 1, st.canvas.layers.len());
        let ltw = text.measure_width(&linfo, SMALL_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
        let lx = w - ltw - s(14);
        if lx > ec_x + ec_w + s(12) {
            surf.draw_text(
                text,
                lx,
                center_y8(cb_y, colorbar_h),
                w - s(8),
                &linfo,
                SMALL_FONT_LOGICAL_PX,
                st.scale,
                FontRole::UiRegular,
                pal.dim,
            );
        }
    }

    // -----------------------------------------------------------------------
    // 6. Bottom Status Bar (26 logical px)
    // -----------------------------------------------------------------------
    let mut zoom_slider_rect = (0, 0, 0, 0);
    if st.cfg.statusbar {
        let sb_y = h - statusbar_h;
        surf.fill_rect(0, sb_y, w, statusbar_h, pal.title);
        surf.fill_rect(0, sb_y, w, line_px, pal.line);

        let zb = s(22);
        let zby = sb_y + (statusbar_h - zb) / 2;
        let plus_x = w - s(8) - zb;
        let slider_w = s(120);
        let slider_x = plus_x - s(2) - slider_w;
        let minus_x = slider_x - s(2) - zb;
        let zlbl_w = s(52);
        let zlbl_x = minus_x - zlbl_w - s(4);
        let right_edge = zlbl_x - s(4);

        let px_unit = i18n::tr("px");
        let pos_text = st.cursor_img.map(|(x, y)| format!("{x}, {y} {px_unit}")).unwrap_or_default();
        let sel_text = if let Some(c) = st.crop {
            format!("{} × {} {px_unit}", c.rect.width(), c.rect.height())
        } else if let Some(ref fp) = st.select.floating {
            format!("{} × {} {px_unit}", fp.w, fp.h)
        } else if let Some(r) = st.select.rect {
            if !r.is_empty() { format!("{} × {} {px_unit}", r.width(), r.height()) } else { String::new() }
        } else {
            String::new()
        };
        let size_text = if let Some((pw, ph)) = st.canvas_resize_preview {
            format!("{pw} × {ph} {px_unit}")
        } else {
            format!("{} × {} {px_unit}", st.canvas.w, st.canvas.h)
        };
        let file_text = st.canvas.file_size.map(human_bytes).unwrap_or_default();

        let cells: [(i32, i32, &str, &str); 4] = [
            (s(8), s(150), &pos_text, "pos"),
            (s(166), s(190), &sel_text, "sel"),
            (s(364), s(170), &size_text, "size"),
            (s(542), s(110), &file_text, "file"),
        ];
        let mut last_x = s(8);
        for (cx, cw, txt, key) in cells {
            if cx + cw > right_edge {
                break;
            }
            if !txt.is_empty() {
                icons::draw_status_icon(surf, key, (cx + s(8)) as f32, sb_y as f32 + statusbar_h as f32 * 0.5, st.scale, pal.grey);
                surf.draw_text(
                    text,
                    cx + s(22),
                    center_y9(sb_y, statusbar_h),
                    cx + cw,
                    txt,
                    UI_FONT_LOGICAL_PX,
                    st.scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
            }
            surf.fill_rect(cx + cw + s(4), sb_y + s(5), line_px, statusbar_h - s(10), pal.line);
            last_x = cx + cw + s(14);
        }

        if !st.status_note.is_empty() && right_edge - last_x > s(60) {
            surf.draw_text(
                text,
                last_x,
                center_y9(sb_y, statusbar_h),
                right_edge,
                st.status_note,
                UI_FONT_LOGICAL_PX,
                st.scale,
                FontRole::UiRegular,
                pal.dim,
            );
        }

        let ztxt = zoom_label(st.view.zoom);
        let ztw = text.measure_width(&ztxt, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
        if st.hover_action == Some(&HitAction::ZoomMenu) {
            surf.fill_rect(zlbl_x, sb_y + line_px, zlbl_w + s(4), statusbar_h - line_px, pal.hover);
        }
        surf.draw_text(
            text,
            (zlbl_x + zlbl_w - ztw).max(zlbl_x),
            center_y9(sb_y, statusbar_h),
            zlbl_x + zlbl_w + s(2),
            &ztxt,
            UI_FONT_LOGICAL_PX,
            st.scale,
            FontRole::UiRegular,
            pal.text,
        );
        hits.push(HitBox { x: zlbl_x, y: sb_y, w: zlbl_w + s(4), h: statusbar_h, action: HitAction::ZoomMenu });

        if st.hover_action == Some(&HitAction::ZoomOut) {
            surf.fill_rect(minus_x, zby, zb, zb, pal.hover);
        }
        icons::draw_action_icon(surf, "zoom_out", minus_x + s(5), zby + s(5), zb - s(10), zb - s(10), pal.dim, pal.accent);
        hits.push(HitBox { x: minus_x, y: zby, w: zb, h: zb, action: HitAction::ZoomOut });

        let sl_h = s(20);
        let sl_y = sb_y + (statusbar_h - sl_h) / 2;
        let mid_y = sl_y + sl_h / 2;
        let pad_s = s(6);
        surf.fill_rect(slider_x + pad_s, mid_y, slider_w - pad_s * 2, line_px, pal.grey);
        let lo = (0.01f32).ln();
        let hi = (64.0f32).ln();
        let x_for = |z: f32| -> i32 {
            let t = ((z.clamp(0.01, 64.0).ln() - lo) / (hi - lo)).clamp(0.0, 1.0);
            slider_x + pad_s + (t * (slider_w - pad_s * 2) as f32).round() as i32
        };
        let x100 = x_for(1.0);
        surf.fill_rect(x100, mid_y - s(3), line_px, s(7), pal.grey);
        let thumb_x = x_for(st.view.zoom);
        surf.fill_rect(thumb_x - s(3), mid_y - s(7), s(6), s(14), pal.dim);
        zoom_slider_rect = (slider_x, sl_y, slider_w, sl_h);
        hits.push(HitBox { x: slider_x, y: sb_y, w: slider_w, h: statusbar_h, action: HitAction::ZoomSlider });

        if st.hover_action == Some(&HitAction::ZoomIn) {
            surf.fill_rect(plus_x, zby, zb, zb, pal.hover);
        }
        icons::draw_action_icon(surf, "zoom_in", plus_x + s(5), zby + s(5), zb - s(10), zb - s(10), pal.dim, pal.accent);
        hits.push(HitBox { x: plus_x, y: zby, w: zb, h: zb, action: HitAction::ZoomIn });
    }

    // -----------------------------------------------------------------------
    // 7. Canvas Edge Resize Handles
    // -----------------------------------------------------------------------
    if st.crop.is_none() && st.open_menu.is_none() && st.modal.is_none() {
        let (cx1_f, cy1_f) = st.view.img_to_win(st.canvas.w as f32, st.canvas.h as f32);
        let (cx0_f, cy0_f) = st.view.img_to_win(0.0, 0.0);
        let cx1 = cx1_f.round() as i32;
        let cy1 = cy1_f.round() as i32;
        let cx0 = cx0_f.round() as i32;
        let cy0 = cy0_f.round() as i32;
        let grab = s(5).max(6);
        let h_sz = s(5);
        if cx1 <= st.view.vx + st.view.vw + grab && cy1 <= st.view.vy + st.view.vh + grab {
            hits.push(HitBox { x: cx1 - grab / 2, y: cy1 - grab / 2, w: grab + s(4), h: grab + s(4), action: HitAction::CanvasEdgeResize(3) });
            let mid_y = (cy0 + cy1) / 2;
            hits.push(HitBox { x: cx1 - grab / 2, y: mid_y - grab, w: grab + s(4), h: grab * 2, action: HitAction::CanvasEdgeResize(1) });
            let mid_x = (cx0 + cx1) / 2;
            hits.push(HitBox { x: mid_x - grab, y: cy1 - grab / 2, w: grab * 2, h: grab + s(4), action: HitAction::CanvasEdgeResize(2) });
            if matches!(st.hover_action, Some(HitAction::CanvasEdgeResize(_))) || st.canvas_resize_preview.is_some() {
                for (hx, hy) in [(cx1, mid_y), (mid_x, cy1), (cx1, cy1)] {
                    if hx >= st.view.vx && hx < st.view.vx + st.view.vw && hy >= st.view.vy && hy < st.view.vy + st.view.vh {
                        surf.fill_rect(hx - h_sz / 2, hy - h_sz / 2, h_sz, h_sz, (255, 255, 255));
                        surf.stroke_rect(hx - h_sz / 2, hy - h_sz / 2, h_sz, h_sz, 1, pal.accent);
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // 7B. Floating Hover Tooltip (for ToolBox, Toolbar, and Layers buttons)
    // -----------------------------------------------------------------------
    if st.open_menu.is_none() && st.modal.is_none() {
        if let Some(hov) = st.hover_action {
            if let Some(tip) = tooltip_for_action(hov) {
                if let Some(hb) = hits.iter().find(|h| &h.action == hov) {
                    render_tooltip(surf, text, &tip, hb, pal, st.scale);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // 8. Open Dropdown Menu (on top of chrome)
    // -----------------------------------------------------------------------
    if let Some(menu) = st.open_menu {
        render_dropdown_menu(surf, text, menu, st.menu_hover_idx, pal, st.scale, &mut hits);
    }

    // -----------------------------------------------------------------------
    // 9. Active Native X11 Modal (ColorPicker / Shortcuts / About / UnsavedConfirm)
    // -----------------------------------------------------------------------
    if let Some(modal) = st.modal {
        let modal_hits_from = hits.len();
        match modal {
            ActiveModal::ColorPicker(m) => render_color_modal(surf, text, m, pal, st.scale, &mut hits),
            ActiveModal::Resize(m) => render_resize_modal(surf, text, m, pal, st.scale, st.hover_action, &mut hits),
            ActiveModal::CanvasSize(m) => render_canvas_size_modal(surf, text, m, pal, st.scale, st.hover_action, &mut hits),
            ActiveModal::Quality(m) => render_quality_modal(surf, text, m, pal, st.scale, st.hover_action, &mut hits),
            ActiveModal::Shortcuts { scroll } => render_shortcuts_modal(surf, text, *scroll, pal, st.scale, &mut hits),
            ActiveModal::About { scroll } => render_about_modal(surf, text, *scroll, pal, st.scale, &mut hits),
            ActiveModal::UnsavedConfirm { .. } => {
                let doc_name = st
                    .canvas
                    .path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("Untitled");
                render_unsaved_modal(surf, text, doc_name, pal, st.scale, st.hover_action, &mut hits);
            }
        }
        if let Some(hb) = pressed_modal_hit(&hits[modal_hits_from..], st.pressed_action, st.cursor_win) {
            surf.blend_rect(hb.x, hb.y, hb.w, hb.h, (0, 0, 0), 48);
        }
    }

    FrameLayout {
        hits,
        zoom_slider_rect,
        opacity_slider_rect,
        layers_panel_rect,
        layers_sb,
        canvas_hsb,
        canvas_vsb,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_layers_panel(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &RenderState<'_>,
    px: i32,
    py: i32,
    pw: i32,
    ph: i32,
    hits: &mut Vec<HitBox>,
) -> ((i32, i32, i32, i32), Option<VScrollbar>) {
    let s = |v: i32| ((v as f32) * st.scale).round() as i32;
    let line_px = s(1).max(1);
    let pal = st.pal;
    let (asc9, desc9, _) = text.line_metrics(UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
    let (asc8, desc8, _) = text.line_metrics(SMALL_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
    let cy9 = |ry: i32, rh: i32| ry + (rh + asc9 - desc9) / 2;
    let cy8 = |ry: i32, rh: i32| ry + (rh + asc8 - desc8) / 2;

    surf.fill_rect(px - line_px, py, line_px, ph, pal.line);
    surf.fill_rect(px, py, pw, ph, pal.title);

    // 1. Header bar
    let hdr_h = s(28);
    surf.fill_rect(px, py, pw, hdr_h, pal.title);
    surf.fill_rect(px, py + hdr_h - line_px, pw, line_px, pal.line);
    surf.draw_text(
        text,
        px + s(10),
        cy9(py, hdr_h),
        px + pw - s(30),
        &format!("{} ({})", i18n::tr("Layers"), st.canvas.layers.len()),
        UI_FONT_LOGICAL_PX,
        st.scale,
        FontRole::UiBold,
        pal.text,
    );
    let cl_sz = s(22);
    let cl_x = px + pw - cl_sz - s(4);
    let cl_y = py + (hdr_h - cl_sz) / 2;
    if st.hover_action == Some(&HitAction::ToggleLayersPanel) {
        surf.fill_rect(cl_x, cl_y, cl_sz, cl_sz, pal.hover);
    }
    icons::draw_action_icon(surf, "cancel", cl_x + s(5), cl_y + s(5), cl_sz - s(10), cl_sz - s(10), pal.dim, pal.accent);
    hits.push(HitBox { x: cl_x, y: cl_y, w: cl_sz, h: cl_sz, action: HitAction::ToggleLayersPanel });

    // 2. Opacity slider row
    let op_y = py + hdr_h;
    let op_h = s(38);
    let active_layer = st.canvas.active_layer_ref();
    let op_pct = ((active_layer.opacity as u32 * 100 + 127) / 255) as i32;
    let pct_str = format!("{op_pct}%");
    let pct_w = text.measure_width(&pct_str, SMALL_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        px + s(10),
        op_y + s(6) + asc8,
        px + pw - s(14) - pct_w,
        i18n::tr("Opacity"),
        SMALL_FONT_LOGICAL_PX,
        st.scale,
        FontRole::UiRegular,
        pal.dim,
    );
    surf.draw_text(
        text,
        px + pw - s(10) - pct_w,
        op_y + s(6) + asc8,
        px + pw - s(6),
        &pct_str,
        SMALL_FONT_LOGICAL_PX,
        st.scale,
        FontRole::UiRegular,
        pal.text,
    );
    let sl_x = px + s(10);
    let sl_w = pw - s(20);
    let sl_y = op_y + s(24);
    let sl_h = s(12);
    let track_y = sl_y + sl_h / 2 - s(1);
    surf.fill_rect(sl_x, track_y, sl_w, s(3).max(2), pal.border);
    let fill_w = ((sl_w as f32) * (active_layer.opacity as f32 / 255.0)).round() as i32;
    surf.fill_rect(sl_x, track_y, fill_w.clamp(0, sl_w), s(3).max(2), pal.accent);
    let thumb_x = sl_x + fill_w.clamp(0, sl_w);
    surf.fill_rect(thumb_x - s(3), sl_y, s(6), sl_h, pal.text);
    hits.push(HitBox { x: sl_x - s(4), y: sl_y - s(4), w: sl_w + s(8), h: sl_h + s(8), action: HitAction::LayerOpacitySlider });
    surf.fill_rect(px, op_y + op_h - line_px, pw, line_px, pal.line);

    // 3. Layer Action Toolbar (Add, Delete, Up, Down, Merge Down)
    let act_y = op_y + op_h;
    let act_h = s(32);
    let n_layers = st.canvas.layers.len();
    let act_idx = st.canvas.active_layer;
    let btns: [(&str, bool, HitAction); 5] = [
        ("layer_add", true, HitAction::LayerAdd),
        ("layer_del", n_layers > 1, HitAction::LayerDelete),
        ("layer_up", act_idx + 1 < n_layers, HitAction::LayerMoveUp),
        ("layer_down", act_idx > 0, HitAction::LayerMoveDown),
        ("layer_merge", act_idx > 0, HitAction::LayerMergeDown),
    ];
    let bsz = s(28);
    let bgap = ((pw - s(16) - 5 * bsz) / 4).max(s(2));
    let mut bx = px + s(8);
    let by = act_y + (act_h - bsz) / 2;
    for (ic, en, act) in btns {
        if en && st.hover_action == Some(&act) {
            surf.fill_rect(bx, by, bsz, bsz, pal.hover);
        }
        let col = if en { pal.text } else { pal.dis };
        icons::draw_action_icon(surf, ic, bx + s(5), by + s(5), bsz - s(10), bsz - s(10), col, pal.accent);
        if en {
            hits.push(HitBox { x: bx, y: by, w: bsz, h: bsz, action: act });
        }
        bx += bsz + bgap;
    }
    surf.fill_rect(px, act_y + act_h - line_px, pw, line_px, pal.line);

    // 4. Footer row (Duplicate + Flatten)
    let foot_h = s(34);
    let foot_y = py + ph - foot_h;
    surf.fill_rect(px, foot_y, pw, line_px, pal.line);
    let fbw = (pw - s(22)) / 2;
    let fbh = s(24);
    let fby = foot_y + (foot_h - fbh) / 2;
    for (i, (lbl, en, act)) in [
        (i18n::tr("Duplicate"), true, HitAction::LayerDuplicate),
        (i18n::tr("Flatten"), n_layers > 1, HitAction::LayerFlatten),
    ]
    .into_iter()
    .enumerate()
    {
        let fbx = px + s(8) + (i as i32) * (fbw + s(6));
        surf.fill_rect(fbx, fby, fbw, fbh, if en && st.hover_action == Some(&act) { pal.hover } else { pal.btn });
        surf.stroke_rect(fbx, fby, fbw, fbh, line_px, pal.btn_border);
        let tw = text.measure_width(lbl, SMALL_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            fbx + (fbw - tw) / 2,
            cy8(fby, fbh),
            fbx + fbw - s(2),
            lbl,
            SMALL_FONT_LOGICAL_PX,
            st.scale,
            FontRole::UiRegular,
            if en { pal.text } else { pal.dis },
        );
        if en {
            hits.push(HitBox { x: fbx, y: fby, w: fbw, h: fbh, action: act });
        }
    }

    // 5. Scrollable Layer List (top layer at top, Background at bottom)
    let list_y = act_y + act_h;
    let list_h = (foot_y - list_y).max(0);
    surf.fill_rect(px, list_y, pw, list_h, pal.deep);
    let row_h = s(44);
    let max_scroll = ((n_layers as i32) * row_h - list_h).max(0);
    let scroll = st.layers_scroll.clamp(0, max_scroll);
    let mut y = list_y - scroll;

    for idx in (0..n_layers).rev() {
        let layer = &st.canvas.layers[idx];
        if y + row_h <= list_y {
            y += row_h;
            continue;
        }
        if y >= foot_y {
            break;
        }
        let ry0 = y.max(list_y);
        let ry1 = (y + row_h).min(foot_y);
        let rh = ry1 - ry0;
        let is_active = idx == st.canvas.active_layer;
        let is_hov = st.hover_action == Some(&HitAction::LayerSelect(idx));
        if is_active {
            surf.fill_rect(px, ry0, pw, rh, pal.checked);
            surf.fill_rect(px, ry0, s(3).max(2), rh, pal.accent);
        } else if is_hov {
            surf.fill_rect(px, ry0, pw, rh, pal.hover);
        }
        surf.fill_rect(px, ry1 - line_px, pw, line_px, pal.line);

        // Only draw row contents if row is mostly visible
        if rh >= row_h / 2 {
            // Row select hitbox FIRST so eye toggle hit takes precedence on reverse scan!
            hits.push(HitBox { x: px, y: ry0, w: pw, h: rh, action: HitAction::LayerSelect(idx) });

            // Visibility eye button
            let eye_sz = s(22);
            let eye_x = px + s(6);
            let eye_y = y + (row_h - eye_sz) / 2;
            if eye_y >= list_y && eye_y + eye_sz <= foot_y {
                if st.hover_action == Some(&HitAction::LayerToggleVisible(idx)) {
                    surf.fill_rect(eye_x, eye_y, eye_sz, eye_sz, pal.hover);
                }
                icons::draw_action_icon(
                    surf,
                    if layer.visible { "eye_on" } else { "eye_off" },
                    eye_x + s(3),
                    eye_y + s(3),
                    eye_sz - s(6),
                    eye_sz - s(6),
                    if layer.visible { pal.text } else { pal.dis },
                    pal.accent,
                );
                hits.push(HitBox {
                    x: eye_x,
                    y: eye_y,
                    w: eye_sz,
                    h: eye_sz,
                    action: HitAction::LayerToggleVisible(idx),
                });
            }

            // Live checkerboard thumbnail preview
            let th_w = s(36);
            let th_h = s(28);
            let th_x = px + s(32);
            let th_y = y + (row_h - th_h) / 2;
            if th_y >= list_y && th_y + th_h <= foot_y {
                let active_fp = if is_active { st.select.floating.as_ref() } else { None };
                draw_layer_thumbnail(surf, layer, active_fp, st.canvas.w, st.canvas.h, th_x, th_y, th_w, th_h);
                surf.stroke_rect(th_x, th_y, th_w, th_h, line_px, if is_active { pal.accent } else { pal.border });
            }

            // Layer name + opacity/visibility subtitle
            let tx = px + s(74);
            let max_tx = px + pw - s(6);
            let role = if is_active { FontRole::UiBold } else { FontRole::UiRegular };
            let name_col = if layer.visible { pal.text } else { pal.dim };
            let dname = display_layer_name(&layer.name);
            surf.draw_text(text, tx, y + s(7) + asc9, max_tx, &dname, UI_FONT_LOGICAL_PX, st.scale, role, name_col);
            let pct = ((layer.opacity as u32 * 100 + 127) / 255) as i32;
            let sub = if layer.visible {
                format!("{pct}%")
            } else {
                format!("{} · {pct}%", i18n::tr("Hidden"))
            };
            surf.draw_text(
                text,
                tx,
                y + s(24) + asc8,
                max_tx,
                &sub,
                SMALL_FONT_LOGICAL_PX,
                st.scale,
                FontRole::UiRegular,
                pal.dim,
            );
        }
        y += row_h;
    }

    let total_layers_h = (n_layers as i32) * row_h;
    let sb_w = s(6).max(4);
    let layers_sb = VScrollbar::compute(
        px + pw - sb_w - s(2).max(1),
        list_y,
        sb_w,
        list_h,
        list_h,
        total_layers_h,
        scroll,
        s(24).max(16),
        (14.0 * st.scale).round() as i32,
    );
    if let Some(sb) = layers_sb {
        let dragging = matches!(st.sb_drag, Some(PaintScrollDrag::Layers(_)));
        let hovered = st.cursor_win.is_some_and(|(mx, my)| sb.hit_track(mx, my));
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.sb_track);
        let hcol = if dragging {
            pal.accent
        } else if hovered {
            pal.border
        } else {
            pal.sb_handle
        };
        surf.fill_rect(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, hcol);
    }

    ((sl_x, sl_y, sl_w, sl_h), layers_sb)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_layer_thumbnail(
    surf: &mut ShmSurface,
    layer: &Layer,
    floating: Option<&FloatingPiece>,
    cw: u32,
    ch: u32,
    x: i32,
    y: i32,
    tw: i32,
    th: i32,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let dst = surf.pixels_mut();
    let src = &layer.rgba;
    if src.len() < (cw as usize) * (ch as usize) * 4 || tw <= 0 || th <= 0 {
        return;
    }
    let fp_valid = floating.filter(|fp| {
        fp.w > 0 && fp.h > 0 && fp.rgba.len() >= (fp.w as usize) * (fp.h as usize) * 4
    });
    for row in 0..th {
        let dy = y + row;
        if dy < 0 || dy >= bh {
            continue;
        }
        let sy = ((row as u64 * ch as u64) / th as u64).min(ch.saturating_sub(1) as u64) as usize;
        for col in 0..tw {
            let dx = x + col;
            if dx < 0 || dx >= bw {
                continue;
            }
            let sx = ((col as u64 * cw as u64) / tw as u64).min(cw.saturating_sub(1) as u64) as usize;
            let si = (sy * cw as usize + sx) * 4;
            let mut px = [src[si], src[si + 1], src[si + 2], src[si + 3]];
            if let Some(fp) = fp_valid {
                let fx = sx as i32 - fp.x;
                let fy = sy as i32 - fp.y;
                if fx >= 0 && fy >= 0 && fx < fp.w as i32 && fy < fp.h as i32 {
                    let fi = ((fy as usize) * (fp.w as usize) + (fx as usize)) * 4;
                    let fpx = [fp.rgba[fi], fp.rgba[fi + 1], fp.rgba[fi + 2], fp.rgba[fi + 3]];
                    px = crate::canvas::blend_over_rgba(px, fpx);
                }
            }
            let di = ((dy as usize) * (bw as usize) + (dx as usize)) * 4;
            let a = px[3] as u32;
            let chk = if (((col >> 2) + (row >> 2)) & 1) == 0 { 245u32 } else { 195u32 };
            if a == 255 {
                dst[di] = px[2];
                dst[di + 1] = px[1];
                dst[di + 2] = px[0];
                dst[di + 3] = 255;
            } else if a == 0 {
                dst[di] = chk as u8;
                dst[di + 1] = chk as u8;
                dst[di + 2] = chk as u8;
                dst[di + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[di] = ((px[2] as u32 * a + chk * inv + 127) / 255) as u8;
                dst[di + 1] = ((px[1] as u32 * a + chk * inv + 127) / 255) as u8;
                dst[di + 2] = ((px[0] as u32 * a + chk * inv + 127) / 255) as u8;
                dst[di + 3] = 255;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_flat_icon_btn(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    icon_name: &str,
    enabled: bool,
    checked: bool,
    hovered: bool,
    pal: &PaintPalette,
    scale: f32,
    has_dropdown: bool,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    if checked {
        surf.fill_rect(x, y, w, h, pal.checked);
        surf.fill_rect(x, y + h - s(2), w, s(2), pal.accent);
    } else if hovered && enabled {
        surf.fill_rect(x, y, w, h, pal.hover);
    }
    let col = if enabled { pal.text } else { pal.dis };
    let pad = s(6);
    let icon_sz = h - pad * 2;
    icons::draw_action_icon(surf, icon_name, x + pad, y + pad, icon_sz, icon_sz, col, pal.accent);
    if has_dropdown {
        icons::draw_dropdown_arrow(surf, (x + w - s(7)) as f32, y as f32 + h as f32 * 0.5 + scale, scale, col);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_options_bar(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &RenderState<'_>,
    ox: i32,
    oy: i32,
    ow: i32,
    oh: i32,
    hits: &mut Vec<HitBox>,
) {
    let s = |v: i32| ((v as f32) * st.scale).round() as i32;
    let line_px = s(1).max(1);
    let pal = st.pal;
    let (asc9, desc9, _) = text.line_metrics(UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
    let cy9 = oy + (oh + asc9 - desc9) / 2;
    let max_x = ox + ow;
    let mut x = ox;

    let draw_dim = |surf: &mut ShmSurface, text: &mut TextEngine, x: &mut i32, lbl: &str| {
        if *x >= max_x {
            return;
        }
        let tw = text.measure_width(lbl, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
        surf.draw_text(text, *x, cy9, max_x, lbl, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular, pal.dim);
        *x += tw + s(6);
    };

    let draw_spin = |surf: &mut ShmSurface, text: &mut TextEngine, hits: &mut Vec<HitBox>, x: &mut i32, val_txt: &str, w_log: i32, focused: bool, act: HitAction| {
        let bw = s(w_log);
        let bh = s(22);
        let by = oy + (oh - bh) / 2;
        if *x + bw > max_x {
            return;
        }
        surf.fill_rect(*x, by, bw, bh, pal.field);
        surf.stroke_rect(*x, by, bw, bh, line_px, if focused { pal.accent } else { pal.field_border });
        surf.draw_text(
            text,
            *x + s(5),
            by + (bh + asc9 - desc9) / 2,
            *x + bw - s(3),
            val_txt,
            UI_FONT_LOGICAL_PX,
            st.scale,
            FontRole::UiRegular,
            pal.text,
        );
        hits.push(HitBox { x: *x, y: by, w: bw, h: bh, action: act });
        *x += bw + s(6);
    };

    let draw_checkbox = |surf: &mut ShmSurface, text: &mut TextEngine, hits: &mut Vec<HitBox>, x: &mut i32, lbl: &str, checked: bool, act: HitAction| {
        let box_sz = s(13);
        let by = oy + (oh - box_sz) / 2;
        let tw = text.measure_width(lbl, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
        let total_w = box_sz + s(6) + tw;
        if *x + total_w > max_x {
            return;
        }
        if checked {
            surf.fill_rect(*x, by, box_sz, box_sz, pal.accent);
            icons::draw_action_icon(surf, "check", *x + s(1), by + s(1), box_sz - s(2), box_sz - s(2), contrast_ink(pal.accent), pal.accent);
        } else {
            surf.fill_rect(*x, by, box_sz, box_sz, pal.field);
            surf.stroke_rect(*x, by, box_sz, box_sz, line_px, pal.field_border);
        }
        surf.draw_text(text, *x + box_sz + s(6), cy9, max_x, lbl, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular, pal.text);
        hits.push(HitBox { x: *x, y: oy + s(4), w: total_w, h: oh - s(8), action: act });
        *x += total_w + s(12);
    };

    let draw_pill_btn = |surf: &mut ShmSurface, text: &mut TextEngine, hits: &mut Vec<HitBox>, x: &mut i32, lbl: &str, icon: Option<&str>, checked: bool, act: HitAction| {
        let tw = text.measure_width(lbl, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular);
        let bh = s(26);
        let by = oy + (oh - bh) / 2;
        let ic_extra = if icon.is_some() { s(20) } else { 0 };
        let bw = tw + s(16) + ic_extra;
        if *x + bw > max_x {
            return;
        }
        if checked {
            surf.fill_rect(*x, by, bw, bh, pal.checked);
            surf.fill_rect(*x, by + bh - s(2), bw, s(2), pal.accent);
        } else if st.hover_action == Some(&act) {
            surf.fill_rect(*x, by, bw, bh, pal.hover);
        }
        let mut tx = *x + s(8);
        if let Some(ic) = icon {
            icons::draw_action_icon(surf, ic, *x + s(5), by + s(5), bh - s(10), bh - s(10), pal.text, pal.accent);
            tx = *x + s(24);
        }
        surf.draw_text(text, tx, by + (bh + asc9 - desc9) / 2, *x + bw, lbl, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular, pal.text);
        hits.push(HitBox { x: *x, y: by, w: bw, h: bh, action: act });
        *x += bw + s(6);
    };

    match st.active_tool {
        ToolKind::Pencil
        | ToolKind::Brush
        | ToolKind::Highlighter
        | ToolKind::Eraser
        | ToolKind::Line
        | ToolKind::Arrow
        | ToolKind::Rect
        | ToolKind::Ellipse => {
            draw_dim(surf, text, &mut x, i18n::tr("Size"));
            let px_u = i18n::tr("px");
            let val_txt = if let Some(ed) = st.spin_editing {
                format!("{ed}_")
            } else {
                format!("{} {px_u}", st.cfg.opts.size_for(st.active_tool))
            };
            draw_spin(surf, text, hits, &mut x, &val_txt, 64, st.spin_editing.is_some(), HitAction::SpinSize);

            if matches!(st.active_tool, ToolKind::Rect | ToolKind::Ellipse) {
                x += s(8);
                draw_dim(surf, text, &mut x, i18n::tr("Style"));
                let mode = st.cfg.opts.shape_mode_for(st.active_tool);
                let bw = [ShapeMode::Outline, ShapeMode::Both, ShapeMode::Fill]
                    .into_iter()
                    .map(|m| text.measure_width(m.label(), UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular))
                    .max()
                    .unwrap_or(0)
                    .max(s(120))
                    + s(26);
                let bh = s(22);
                let by = oy + (oh - bh) / 2;
                if x + bw <= max_x {
                    surf.fill_rect(x, by, bw, bh, pal.field);
                    surf.stroke_rect(x, by, bw, bh, line_px, pal.field_border);
                    surf.draw_text(text, x + s(5), by + (bh + asc9 - desc9) / 2, x + bw - s(16), mode.label(), UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular, pal.text);
                    icons::draw_dropdown_arrow(surf, (x + bw - s(8)) as f32, by as f32 + bh as f32 * 0.5, st.scale, pal.text);
                    hits.push(HitBox { x, y: by, w: bw, h: bh, action: HitAction::StyleCycle });
                    x += bw + s(10);
                }
            }
            if matches!(st.active_tool, ToolKind::Line | ToolKind::Arrow | ToolKind::Rect | ToolKind::Ellipse) {
                x += s(4);
                draw_checkbox(surf, text, hits, &mut x, i18n::tr("Smooth edges"), st.cfg.opts.smooth_for(st.active_tool), HitAction::ToggleSmooth);
                let hint = if matches!(st.active_tool, ToolKind::Line | ToolKind::Arrow) {
                    i18n::tr("Shift: 45° steps")
                } else {
                    i18n::tr("Shift: square / circle, Alt: from the centre")
                };
                draw_dim(surf, text, &mut x, hint);
            } else if st.active_tool == ToolKind::Highlighter {
                x += s(8);
                draw_dim(surf, text, &mut x, i18n::tr("Marks over text without hiding it; one stroke never darkens itself."));
            } else if matches!(st.active_tool, ToolKind::Pencil | ToolKind::Brush) {
                x += s(8);
                draw_dim(surf, text, &mut x, i18n::tr("Right button: colour 2.  Shift: straight horizontal / vertical."));
            } else if st.active_tool == ToolKind::Eraser {
                x += s(8);
                let hint = if st.canvas.active_layer > 0 {
                    i18n::tr("Erases to transparent on this layer.")
                } else {
                    i18n::tr("Paints colour 2 on Background.")
                };
                draw_dim(surf, text, &mut x, hint);
            }
        }
        ToolKind::Fill => {
            draw_dim(surf, text, &mut x, i18n::tr("Tolerance"));
            let val_txt = if let Some(ed) = st.spin_editing {
                format!("{ed}_")
            } else {
                format!("{} %", st.cfg.opts.fill_tol)
            };
            draw_spin(surf, text, hits, &mut x, &val_txt, 64, st.spin_editing.is_some(), HitAction::SpinSize);
        }
        ToolKind::Picker => {
            draw_dim(surf, text, &mut x, i18n::tr("Left click: colour 1, right click: colour 2."));
        }
        ToolKind::Text => {
            draw_dim(surf, text, &mut x, i18n::tr("Size"));
            let px_u = i18n::tr("px");
            let val_txt = if let Some(ed) = st.spin_editing {
                format!("{ed}_")
            } else {
                format!("{} {px_u}", st.cfg.opts.text_size)
            };
            draw_spin(surf, text, hits, &mut x, &val_txt, 64, st.spin_editing.is_some(), HitAction::SpinSize);
            x += s(4);
            draw_checkbox(surf, text, hits, &mut x, i18n::tr("Bold"), st.cfg.opts.text_bold, HitAction::ToggleTextBold);
            draw_checkbox(surf, text, hits, &mut x, i18n::tr("Italic"), st.cfg.opts.text_italic, HitAction::ToggleTextItalic);
            draw_checkbox(surf, text, hits, &mut x, i18n::tr("Smooth"), st.cfg.opts.text_smooth, HitAction::ToggleSmooth);
            draw_checkbox(surf, text, hits, &mut x, i18n::tr("Background (colour 2)"), st.cfg.opts.text_opaque, HitAction::ToggleTextOpaque);
            draw_dim(surf, text, &mut x, i18n::tr("Ctrl+Enter or click outside places the text."));
        }
        ToolKind::Select | ToolKind::Free => {
            if let Some(ref fp) = st.select.floating {
                let crop_lbl = if fp.is_pasted { i18n::tr("Crop pasted image") } else { i18n::tr("Crop selection") };
                let layer_lbl = if fp.is_pasted { i18n::tr("Paste as layer") } else { i18n::tr("Move to new layer") };
                draw_pill_btn(surf, text, hits, &mut x, crop_lbl, Some("autocrop"), true, HitAction::CropPastedImage);
                draw_pill_btn(surf, text, hits, &mut x, layer_lbl, Some("layers"), false, HitAction::FloatToLayer);
            } else {
                draw_pill_btn(surf, text, hits, &mut x, i18n::tr("Crop to selection"), None, false, HitAction::SelectCrop);
            }
            draw_pill_btn(surf, text, hits, &mut x, i18n::tr("Copy"), None, false, HitAction::SelectCopy);
            draw_pill_btn(surf, text, hits, &mut x, i18n::tr("Delete"), None, false, HitAction::SelectDelete);
            draw_pill_btn(surf, text, hits, &mut x, i18n::tr("Select all"), None, false, HitAction::SelectAll);
            x += s(6);
            draw_dim(surf, text, &mut x, i18n::tr("Drag to move, arrows nudge, Enter places it."));
        }
        ToolKind::Blur | ToolKind::Pixelate => {
            draw_dim(
                surf,
                text,
                &mut x,
                if st.active_tool == ToolKind::Blur { i18n::tr("Blur radius") } else { i18n::tr("Block size") },
            );
            let px_u = i18n::tr("px");
            let val_txt = if let Some(ed) = st.spin_editing {
                format!("{ed}_")
            } else {
                format!("{} {px_u}", st.cfg.opts.size_for(st.active_tool))
            };
            draw_spin(surf, text, hits, &mut x, &val_txt, 64, st.spin_editing.is_some(), HitAction::SpinSize);
            x += s(6);
            draw_dim(surf, text, &mut x, i18n::tr("Drag a rectangle over what should be hidden."));
            draw_pill_btn(surf, text, hits, &mut x, i18n::tr("Apply to selection"), None, false, HitAction::ApplyEffect);
        }
        ToolKind::Crop => {
            if let Some(c) = st.crop {
                if st.select.floating.is_some() {
                    draw_pill_btn(
                        surf,
                        text,
                        hits,
                        &mut x,
                        i18n::tr("Crop pasted image"),
                        None,
                        c.target == CropTarget::PastedImage,
                        HitAction::CropTargetPasted,
                    );
                    draw_pill_btn(
                        surf,
                        text,
                        hits,
                        &mut x,
                        i18n::tr("Crop whole canvas"),
                        None,
                        c.target == CropTarget::Canvas,
                        HitAction::CropTargetCanvas,
                    );
                    x += s(4);
                } else {
                    draw_dim(surf, text, &mut x, i18n::tr("Aspect"));
                    let aspect_lbl = i18n::tr_dyn(&st.cfg.opts.crop_aspect);
                    let bw = text.measure_width(&aspect_lbl, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular).max(s(54)) + s(24);
                    let bh = s(22);
                    let by = oy + (oh - bh) / 2;
                    if x + bw <= max_x {
                        surf.fill_rect(x, by, bw, bh, pal.field);
                        surf.stroke_rect(x, by, bw, bh, line_px, pal.field_border);
                        surf.draw_text(text, x + s(5), by + (bh + asc9 - desc9) / 2, x + bw - s(14), &aspect_lbl, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular, pal.text);
                        icons::draw_dropdown_arrow(surf, (x + bw - s(7)) as f32, by as f32 + bh as f32 * 0.5, st.scale, pal.text);
                        hits.push(HitBox { x, y: by, w: bw, h: bh, action: HitAction::CropAspectCycle });
                        x += bw + s(4);
                    }
                    let sw = s(26);
                    let sy = oy + (oh - sw) / 2;
                    if x + sw <= max_x {
                        if st.hover_action == Some(&HitAction::CropSwap) {
                            surf.fill_rect(x, sy, sw, sw, pal.hover);
                        }
                        icons::draw_action_icon(surf, "swap", x + s(4), sy + s(4), sw - s(8), sw - s(8), pal.text, pal.accent);
                        hits.push(HitBox { x, y: sy, w: sw, h: sw, action: HitAction::CropSwap });
                        x += sw + s(10);
                    }
                }

                let bh = s(22);
                let by = oy + (oh - bh) / 2;
                let rel_x = c.rect.x0 - c.bounds.x0;
                let rel_y = c.rect.y0 - c.bounds.y0;
                let mut val_buf = String::with_capacity(8);
                for (lbl, v) in [("W", c.rect.width()), ("H", c.rect.height()), ("X", rel_x), ("Y", rel_y)] {
                    if x + s(74) > max_x {
                        break;
                    }
                    draw_dim(surf, text, &mut x, lbl);
                    let wbox = s(52);
                    surf.fill_rect(x, by, wbox, bh, pal.field);
                    surf.stroke_rect(x, by, wbox, bh, line_px, pal.field_border);
                    val_buf.clear();
                    let _ = write!(val_buf, "{v}");
                    surf.draw_text(text, x + s(4), by + (bh + asc9 - desc9) / 2, x + wbox - s(2), &val_buf, UI_FONT_LOGICAL_PX, st.scale, FontRole::UiRegular, pal.text);
                    x += wbox + s(6);
                }
            }
            draw_pill_btn(surf, text, hits, &mut x, i18n::tr("Auto-crop"), Some("autocrop"), false, HitAction::CropAuto);
            draw_checkbox(surf, text, hits, &mut x, i18n::tr("Edge Snap"), st.cfg.opts.crop_snap, HitAction::CropSnapToggle);
            draw_pill_btn(surf, text, hits, &mut x, i18n::tr("Apply"), Some("check"), false, HitAction::CropApply);
            draw_pill_btn(surf, text, hits, &mut x, i18n::tr("Cancel"), Some("cancel"), false, HitAction::CropCancel);
        }
    }
}

fn render_canvas_viewport(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &RenderState<'_>,
) -> (Option<HScrollbar>, Option<VScrollbar>) {
    let v = st.view;
    let cw = st.canvas.w as i32;
    let ch = st.canvas.h as i32;
    let z = v.zoom;
    let (img_x0, img_y0) = v.img_to_win(0.0, 0.0);
    let (img_x1, img_y1) = v.img_to_win(cw as f32, ch as f32);

    let dx0 = (img_x0.floor() as i32).max(v.vx);
    let dy0 = (img_y0.floor() as i32).max(v.vy);
    let dx1 = (img_x1.ceil() as i32).min(v.vx + v.vw);
    let dy1 = (img_y1.ceil() as i32).min(v.vy + v.vh);

    if dx0 < dx1 && dy0 < dy1 {
        let bw = surf.width() as usize;
        let dst = surf.pixels_mut();
        let src = &st.canvas.rgba;
        let sw = st.canvas.w as usize;

        if (z - 1.0).abs() < 1e-4 {
            let ox_i = img_x0.round() as i32;
            let oy_i = img_y0.round() as i32;
            for py in dy0..dy1 {
                let sy = py - oy_i;
                if sy < 0 || sy >= ch {
                    continue;
                }
                let srow = (sy as usize) * sw;
                let drow = (py as usize) * bw;
                for px in dx0..dx1 {
                    let sx = px - ox_i;
                    if sx < 0 || sx >= cw {
                        continue;
                    }
                    let si = (srow + sx as usize) * 4;
                    let di = (drow + px as usize) * 4;
                    let a = src[si + 3];
                    if a == 255 {
                        dst[di] = src[si + 2];
                        dst[di + 1] = src[si + 1];
                        dst[di + 2] = src[si];
                        dst[di + 3] = 255;
                    } else {
                        let chk = if (((sx >> 3) + (sy >> 3)) & 1) == 0 { 255u32 } else { 204u32 };
                        let au = a as u32;
                        let inv = 255 - au;
                        dst[di] = ((src[si + 2] as u32 * au + chk * inv + 127) / 255) as u8;
                        dst[di + 1] = ((src[si + 1] as u32 * au + chk * inv + 127) / 255) as u8;
                        dst[di + 2] = ((src[si] as u32 * au + chk * inv + 127) / 255) as u8;
                        dst[di + 3] = 255;
                    }
                }
            }
        } else {
            let inv_z = 1.0 / z;
            for py in dy0..dy1 {
                let sy = (((py as f32 + 0.5 - img_y0) * inv_z).floor() as i32).clamp(0, ch - 1);
                let srow = (sy as usize) * sw;
                let drow = (py as usize) * bw;
                for px in dx0..dx1 {
                    let sx = (((px as f32 + 0.5 - img_x0) * inv_z).floor() as i32).clamp(0, cw - 1);
                    let si = (srow + sx as usize) * 4;
                    let di = (drow + px as usize) * 4;
                    let a = src[si + 3];
                    if a == 255 {
                        dst[di] = src[si + 2];
                        dst[di + 1] = src[si + 1];
                        dst[di + 2] = src[si];
                        dst[di + 3] = 255;
                    } else {
                        let chk = if (((px >> 3) + (py >> 3)) & 1) == 0 { 255u32 } else { 204u32 };
                        let au = a as u32;
                        let inv = 255 - au;
                        dst[di] = ((src[si + 2] as u32 * au + chk * inv + 127) / 255) as u8;
                        dst[di + 1] = ((src[si + 1] as u32 * au + chk * inv + 127) / 255) as u8;
                        dst[di + 2] = ((src[si] as u32 * au + chk * inv + 127) / 255) as u8;
                        dst[di + 3] = 255;
                    }
                }
            }
        }

        if st.cfg.grid && z >= 6.0 {
            let ix0 = ((dx0 as f32 - img_x0) / z).floor().max(0.0) as i32;
            let ix1 = ((dx1 as f32 - img_x0) / z).ceil().min(cw as f32) as i32;
            let iy0 = ((dy0 as f32 - img_y0) / z).floor().max(0.0) as i32;
            let iy1 = ((dy1 as f32 - img_y0) / z).ceil().min(ch as f32) as i32;
            for ix in ix0..=ix1 {
                let x = (img_x0 + ix as f32 * z).round() as i32;
                surf.blend_rect(x, dy0, 1, dy1 - dy0, (128, 128, 128), 110);
            }
            for iy in iy0..=iy1 {
                let y = (img_y0 + iy as f32 * z).round() as i32;
                surf.blend_rect(dx0, y, dx1 - dx0, 1, (128, 128, 128), 110);
            }
        }
    }

    // Floating selection / pasted image piece (respects active layer visibility & opacity)
    let act_layer = st.canvas.active_layer_ref();
    if act_layer.visible && act_layer.opacity > 0 {
        if let Some(fp) = st.select.floating.as_ref().filter(|fp| fp.w > 0 && fp.h > 0 && fp.rgba.len() >= fp.w as usize * fp.h as usize * 4) {
            let layer_op = act_layer.opacity as u32;
            let bw = surf.width() as usize;
            let dst = surf.pixels_mut();
            let (fx0, fy0) = v.img_to_win(fp.x as f32, fp.y as f32);
            let (fx1, fy1) = v.img_to_win((fp.x + fp.w as i32) as f32, (fp.y + fp.h as i32) as f32);
            let px0 = (fx0.floor() as i32).max(v.vx);
            let py0 = (fy0.floor() as i32).max(v.vy);
            let px1 = (fx1.ceil() as i32).min(v.vx + v.vw);
            let py1 = (fy1.ceil() as i32).min(v.vy + v.vh);
            let inv_z = 1.0 / z;
            for py in py0..py1 {
                let sy = (((py as f32 + 0.5 - fy0) * inv_z).floor() as i32).clamp(0, fp.h as i32 - 1);
                for px in px0..px1 {
                    let sx = (((px as f32 + 0.5 - fx0) * inv_z).floor() as i32).clamp(0, fp.w as i32 - 1);
                    let si = ((sy as usize) * (fp.w as usize) + (sx as usize)) * 4;
                    let raw_a = fp.rgba[si + 3] as u32;
                    if raw_a == 0 {
                        continue;
                    }
                    let a = if layer_op == 255 {
                        raw_a
                    } else {
                        (raw_a * layer_op + 127) / 255
                    };
                    if a == 255 {
                        let di = ((py as usize) * bw + (px as usize)) * 4;
                        dst[di] = fp.rgba[si + 2];
                        dst[di + 1] = fp.rgba[si + 1];
                        dst[di + 2] = fp.rgba[si];
                        dst[di + 3] = 255;
                    } else if a > 0 {
                        let di = ((py as usize) * bw + (px as usize)) * 4;
                        let inv = 255 - a;
                        dst[di] = ((fp.rgba[si + 2] as u32 * a + dst[di] as u32 * inv + 127) / 255) as u8;
                        dst[di + 1] = ((fp.rgba[si + 1] as u32 * a + dst[di + 1] as u32 * inv + 127) / 255) as u8;
                        dst[di + 2] = ((fp.rgba[si] as u32 * a + dst[di + 2] as u32 * inv + 127) / 255) as u8;
                        dst[di + 3] = 255;
                    }
                }
            }
        }
    }

    // Selection marching-ants rectangle (hide while crop handles are drawn over it)
    if st.crop.is_none() {
        if let (Some(l), None) = (st.select.active_lasso(), st.select.floating.as_ref()) {
            let wpts: Vec<(f32, f32)> = l.pts.iter().map(|&(ix, iy)| v.img_to_win(ix, iy)).collect();
            draw_lasso_outline(surf, &wpts, true);
        } else if let Some(r) = st.select.rect {
            if !r.is_empty() {
                let (x0, y0) = v.img_to_win(r.x0 as f32, r.y0 as f32);
                let (x1, y1) = v.img_to_win(r.x1 as f32, r.y1 as f32);
                draw_marching_ants_rect(surf, x0.round() as i32, y0.round() as i32, x1.round() as i32, y1.round() as i32);
            }
        } else if st.select.free_pts.len() > 1 {
            let wpts: Vec<(f32, f32)> = st.select.free_pts.iter().map(|&(ix, iy)| v.img_to_win(ix, iy)).collect();
            draw_lasso_outline(surf, &wpts, false);
        }
    }

    // Live rubber-band shape / blur / pixelate preview
    if let Some(sd) = st.shape_drag {
        let (a, b) = resolve_shape_endpoints(sd);
        let (wa0, wa1) = v.img_to_win(a.0, a.1);
        let (wb0, wb1) = v.img_to_win(b.0, b.1);
        let lw = (st.cfg.opts.size_for(sd.tool) as f32 * z).max(1.0);
        match sd.tool {
            ToolKind::Line => icons::draw_aa_line(surf, wa0, wa1, wb0, wb1, lw, sd.c1, 1.0),
            ToolKind::Arrow => {
                let dx = wb0 - wa0;
                let dy = wb1 - wa1;
                let len = (dx * dx + dy * dy).sqrt();
                if len >= 1.0 {
                    let mut head = (lw * 3.2).max(8.0 * z);
                    let mut half = (lw * 1.9).max(4.0 * z);
                    if head > len * 0.9 {
                        let k = len * 0.9 / head;
                        head *= k;
                        half *= k;
                    }
                    let (ux, uy) = (dx / len, dy / len);
                    let base = (wb0 - ux * head, wb1 - uy * head);
                    let stem = (wb0 - ux * head * 0.8, wb1 - uy * head * 0.8);
                    icons::draw_aa_line(surf, wa0, wa1, stem.0, stem.1, lw, sd.c1, 1.0);
                    icons::draw_aa_polygon(
                        surf,
                        &[(wb0, wb1), (base.0 - uy * half, base.1 + ux * half), (base.0 + uy * half, base.1 - ux * half)],
                        sd.c1,
                        1.0,
                    );
                }
            }
            ToolKind::Rect => {
                let rx0 = wa0.min(wb0).round() as i32;
                let ry0 = wa1.min(wb1).round() as i32;
                let rx1 = wa0.max(wb0).round() as i32;
                let ry1 = wa1.max(wb1).round() as i32;
                let mode = st.cfg.opts.shape_mode_for(ToolKind::Rect);
                if matches!(mode, ShapeMode::Fill | ShapeMode::Both) {
                    surf.fill_rect(rx0, ry0, rx1 - rx0, ry1 - ry0, if mode == ShapeMode::Fill { sd.c1 } else { sd.c2 });
                }
                if matches!(mode, ShapeMode::Outline | ShapeMode::Both) {
                    surf.stroke_rect(rx0, ry0, (rx1 - rx0).max(1), (ry1 - ry0).max(1), lw.round().max(1.0) as i32, sd.c1);
                }
            }
            ToolKind::Ellipse => {
                let cx = (wa0 + wb0) * 0.5;
                let cy = (wa1 + wb1) * 0.5;
                let rx = ((wb0 - wa0).abs() * 0.5).max(1.0);
                let ry = ((wb1 - wa1).abs() * 0.5).max(1.0);
                let mode = st.cfg.opts.shape_mode_for(ToolKind::Ellipse);
                if matches!(mode, ShapeMode::Fill | ShapeMode::Both) {
                    icons::draw_aa_ellipse_fill(surf, cx, cy, rx, ry, if mode == ShapeMode::Fill { sd.c1 } else { sd.c2 }, 1.0);
                }
                if matches!(mode, ShapeMode::Outline | ShapeMode::Both) {
                    icons::draw_aa_ellipse_stroke(surf, cx, cy, rx, ry, lw, sd.c1);
                }
            }
            ToolKind::Blur | ToolKind::Pixelate => {
                let rx0 = wa0.min(wb0).round() as i32;
                let ry0 = wa1.min(wb1).round() as i32;
                let rx1 = wa0.max(wb0).round() as i32;
                let ry1 = wa1.max(wb1).round() as i32;
                surf.blend_rect(rx0, ry0, rx1 - rx0, ry1 - ry0, (0, 120, 215), 50);
                draw_marching_ants_rect(surf, rx0, ry0, rx1, ry1);
            }
            _ => {}
        }
        let pw = (b.0 - a.0).abs().round() as i32 + 1;
        let ph = (b.1 - a.1).abs().round() as i32 + 1;
        let pill_txt = format!("{pw} × {ph} {}", i18n::tr("px"));
        draw_size_pill(surf, text, v, wa0.min(wb0) as i32, wa1.max(wb1) as i32, (wb0 - wa0).abs() as i32, &pill_txt, st.scale);
    }

    // Live Text box + caret preview
    if let Some(te) = st.text_edit {
        let (tx, ty) = v.img_to_win(te.x, te.y);
        let role = if st.cfg.opts.text_bold { FontRole::UiBold } else { FontRole::UiRegular };
        let px = (st.cfg.opts.text_size as f32 * z).max(6.0);
        let (asc, _desc, lh) = text.line_metrics(px, 1.0, role);
        let lines: Vec<&str> = te.text.split('\n').collect();
        let mut max_w = (px * 1.5).round() as i32;
        for ln in &lines {
            let tw = text.measure_width(ln, px, 1.0, role);
            max_w = max_w.max(tw + 6);
        }
        let total_h = (lh * lines.len() as i32).max(lh);
        let bx = tx.round() as i32;
        let by = ty.round() as i32;
        if st.cfg.opts.text_opaque {
            surf.fill_rect(bx, by, max_w, total_h, st.cfg.color2);
        }
        let mut bl = by + asc;
        for ln in &lines {
            if !ln.is_empty() {
                surf.draw_text(text, bx, bl, bx + max_w + 16, ln, px, 1.0, role, te.color);
            }
            bl += lh;
        }
        draw_marching_ants_rect(surf, bx - 3, by - 3, bx + max_w + 3, by + total_h + 3);
        let before = &te.text[..te.caret.min(te.text.len())];
        let row = before.matches('\n').count() as i32;
        let col_str = before.rsplit('\n').next().unwrap_or("");
        let cx = bx + text.measure_width(col_str, px, 1.0, role);
        let cy = by + row * lh;
        let cw = (st.scale.round() as i32).max(1);
        surf.fill_rect(cx, cy, cw, lh.max(4), te.color);
        surf.fill_rect(cx + cw, cy, 1, lh.max(4), contrast_ink(te.color));
    }

    // Live Crop Overlay (whole canvas OR independent pasted image!)
    if let Some(c) = st.crop {
        let (bx0_f, by0_f) = v.img_to_win(c.bounds.x0 as f32, c.bounds.y0 as f32);
        let (bx1_f, by1_f) = v.img_to_win(c.bounds.x1 as f32, c.bounds.y1 as f32);
        let irx0 = bx0_f.round() as i32;
        let iry0 = by0_f.round() as i32;
        let irx1 = bx1_f.round() as i32;
        let iry1 = by1_f.round() as i32;
        let (rx0_f, ry0_f) = v.img_to_win(c.rect.x0 as f32, c.rect.y0 as f32);
        let (rx1_f, ry1_f) = v.img_to_win(c.rect.x1 as f32, c.rect.y1 as f32);
        let rx0 = rx0_f.round() as i32;
        let ry0 = ry0_f.round() as i32;
        let rx1 = rx1_f.round() as i32;
        let ry1 = ry1_f.round() as i32;

        // Darken ONLY the trimmed-away portion inside `c.bounds` (pasted image OR whole canvas)!
        surf.blend_rect(irx0, iry0, irx1 - irx0, (ry0 - iry0).max(0), (0, 0, 0), 150);
        surf.blend_rect(irx0, ry1, irx1 - irx0, (iry1 - ry1).max(0), (0, 0, 0), 150);
        surf.blend_rect(irx0, ry0, (rx0 - irx0).max(0), (ry1 - ry0).max(0), (0, 0, 0), 150);
        surf.blend_rect(rx1, ry0, (irx1 - rx1).max(0), (ry1 - ry0).max(0), (0, 0, 0), 150);

        // When cropping pasted image, outline its full bounds subtly so the user sees what is being trimmed
        if c.target == CropTarget::PastedImage {
            draw_marching_ants_rect(surf, irx0, iry0, irx1, iry1);
        }

        if c.drag_handle.is_some() && rx1 - rx0 > 6 && ry1 - ry0 > 6 {
            for k in 1..=2 {
                let gx = rx0 + (rx1 - rx0) * k / 3;
                let gy = ry0 + (ry1 - ry0) * k / 3;
                surf.blend_rect(gx, ry0, 1, ry1 - ry0, (255, 255, 255), 150);
                surf.blend_rect(rx0, gy, rx1 - rx0, 1, (255, 255, 255), 150);
            }
        }

        if let Some(sx) = c.snapped_x {
            let (gx, _) = v.img_to_win(sx as f32, 0.0);
            surf.fill_rect(gx.round() as i32, iry0, 1, iry1 - iry0, st.pal.snap);
        }
        if let Some(sy) = c.snapped_y {
            let (_, gy) = v.img_to_win(0.0, sy as f32);
            surf.fill_rect(irx0, gy.round() as i32, irx1 - irx0, 1, st.pal.snap);
        }

        // Frame: dark outer + white/accent inner
        let frame_col = if c.target == CropTarget::PastedImage { st.pal.snap } else { (255, 255, 255) };
        surf.stroke_rect(rx0 - 1, ry0 - 1, rx1 - rx0 + 2, ry1 - ry0 + 2, 1, (0, 0, 0));
        surf.stroke_rect(rx0, ry0, (rx1 - rx0).max(1), (ry1 - ry0).max(1), 1, frame_col);

        // 8 L-bracket / edge handles
        let t = (3.0 * st.scale).round().max(3.0) as i32;
        let arm = ((18.0 * st.scale).min(((rx1 - rx0).min(ry1 - ry0) as f32) / 3.0).max(5.0 * st.scale)) as i32;
        let bar = |surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, name: &str| {
            let col = if c.drag_handle.as_deref() == Some(name) {
                st.pal.accent_hi
            } else if c.active_handle == name {
                (0xa8, 0xd8, 0xff)
            } else {
                frame_col
            };
            surf.fill_rect(x - 1, y - 1, w + 2, h + 2, (0, 0, 0));
            surf.fill_rect(x, y, w, h, col);
        };
        for name in ["nw", "ne", "sw", "se"] {
            let west = name.contains('w');
            let north = name.contains('n');
            let ax0 = if west { rx0 - t } else { rx1 - arm };
            let ay0 = if north { ry0 - t } else { ry1 };
            bar(surf, ax0, ay0, arm + t, t, name);
            let vx0 = if west { rx0 - t } else { rx1 };
            let vy0 = if north { ry0 - t } else { ry1 - arm };
            bar(surf, vx0, vy0, t, arm + t, name);
        }
        let mx = (rx0 + rx1) / 2;
        let my = (ry0 + ry1) / 2;
        if rx1 - rx0 > 3 * arm {
            bar(surf, mx - arm / 2, ry0 - t, arm, t, "n");
            bar(surf, mx - arm / 2, ry1, arm, t, "s");
        }
        if ry1 - ry0 > 3 * arm {
            bar(surf, rx0 - t, my - arm / 2, t, arm, "w");
            bar(surf, rx1, my - arm / 2, t, arm, "e");
        }
        let pill_txt = if c.target == CropTarget::PastedImage {
            format!("{} × {} {} ({})", c.rect.width(), c.rect.height(), i18n::tr("px"), i18n::tr("Pasted Image").to_lowercase())
        } else {
            format!("{} × {} {}", c.rect.width(), c.rect.height(), i18n::tr("px"))
        };
        draw_size_pill(surf, text, v, rx0, ry1, rx1 - rx0, &pill_txt, st.scale);
    }

    // Live Canvas Resize drag outline preview
    if let Some((pw, ph)) = st.canvas_resize_preview {
        let (rx0, ry0) = v.img_to_win(0.0, 0.0);
        let (rx1, ry1) = v.img_to_win(pw as f32, ph as f32);
        draw_marching_ants_rect(surf, rx0.round() as i32, ry0.round() as i32, rx1.round() as i32, ry1.round() as i32);
        let pill_txt = format!("{pw} × {ph} {}", i18n::tr("px"));
        draw_size_pill(surf, text, v, rx0 as i32, ry1 as i32, (rx1 - rx0) as i32, &pill_txt, st.scale);
    }

    // Brush / Eraser cursor ring under pointer
    if st.canvas.active_stroke.is_none()
        && st.open_menu.is_none()
        && st.modal.is_none()
        && matches!(
            st.active_tool,
            ToolKind::Pencil | ToolKind::Brush | ToolKind::Highlighter | ToolKind::Eraser
        )
    {
        if let Some((wx, wy)) = st.cursor_win {
            if v.contains_win(wx, wy) && st.cursor_img.is_some() {
                let tool_sz = st.cfg.opts.size_for(st.active_tool);
                let dia = tool_sz as f32 * z;
                if dia >= 6.0 {
                    if st.active_tool == ToolKind::Brush {
                        let r = dia * 0.5;
                        icons::draw_aa_ellipse_stroke(surf, wx as f32, wy as f32, r, r, 2.5, (0, 0, 0));
                        icons::draw_aa_ellipse_stroke(surf, wx as f32, wy as f32, r, r, 1.0, (255, 255, 255));
                    } else if let Some((rx0, ry0, rw, rh)) = snapped_cursor_box(v, st.active_tool, tool_sz, wx, wy) {
                        surf.stroke_rect(rx0 - 1, ry0 - 1, rw + 2, rh + 2, 1, (0, 0, 0));
                        surf.stroke_rect(rx0, ry0, rw, rh, 1, (255, 255, 255));
                    }
                }
            }
        }
    }

    // Explorer-style interactive scrollbars when zoomed picture exceeds viewport
    let (hsb, vsb) = v.scrollbars(st.canvas.w, st.canvas.h, st.scale);
    let pad = (st.scale as i32).max(1);
    if let Some(sb) = hsb {
        let dragging = matches!(st.sb_drag, Some(PaintScrollDrag::CanvasH(_)));
        let hovered = st.cursor_win.is_some_and(|(mx, my)| sb.hit_track(mx, my));
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, st.pal.sb_track);
        let hcol = if dragging {
            st.pal.accent
        } else if hovered {
            st.pal.border
        } else {
            st.pal.sb_handle
        };
        surf.fill_rect(sb.thumb_x, sb.track_y + pad, sb.thumb_w, (sb.track_h - pad * 2).max(2), hcol);
    }
    if let Some(sb) = vsb {
        let dragging = matches!(st.sb_drag, Some(PaintScrollDrag::CanvasV(_)));
        let hovered = st.cursor_win.is_some_and(|(mx, my)| sb.hit_track(mx, my));
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, st.pal.sb_track);
        let hcol = if dragging {
            st.pal.accent
        } else if hovered {
            st.pal.border
        } else {
            st.pal.sb_handle
        };
        surf.fill_rect(sb.track_x + pad, sb.thumb_y, (sb.track_w - pad * 2).max(2), sb.thumb_h, hcol);
    }
    if let (Some(h), Some(vb)) = (hsb, vsb) {
        // Fill bottom-right corner square cleanly
        surf.fill_rect(vb.track_x, h.track_y, vb.track_w, h.track_h, st.pal.sb_track);
    }
    (hsb, vsb)
}

/// Compute the pixel-snapped screen rectangle `(rx, ry, rw, rh)` for square cursor
/// previews (`Pencil`, `Eraser`, `Highlighter`) over canvas window point `(wx, wy)`.
pub fn snapped_cursor_box(
    v: &Viewport,
    tool: ToolKind,
    size: i32,
    wx: i32,
    wy: i32,
) -> Option<(i32, i32, i32, i32)> {
    let dia = size.max(1) as f32 * v.zoom;
    if dia < 6.0 {
        return None;
    }
    let (ix, iy) = v.win_to_img(wx as f32, wy as f32);
    let bounds = crate::canvas::square_stamp_bounds(tool, ix, iy, size)?;
    let (fx0, fy0) = v.img_to_win(bounds.x0 as f32, bounds.y0 as f32);
    let (fx1, fy1) = v.img_to_win(bounds.x1 as f32, bounds.y1 as f32);
    let rx0 = fx0.round() as i32;
    let ry0 = fy0.round() as i32;
    let rx1 = fx1.round() as i32;
    let ry1 = fy1.round() as i32;
    Some((rx0, ry0, (rx1 - rx0).max(2), (ry1 - ry0).max(2)))
}

pub fn resolve_shape_endpoints(sd: &ShapeDrag) -> ((f32, f32), (f32, f32)) {
    let mut a = sd.start;
    let mut b = sd.cur;
    if sd.shift {
        b = if matches!(sd.tool, ToolKind::Line | ToolKind::Arrow) {
            crate::canvas::constrain_45(a, b)
        } else {
            crate::canvas::constrain_square(a, b)
        };
    }
    if sd.alt && matches!(sd.tool, ToolKind::Rect | ToolKind::Ellipse) {
        a = (2.0 * a.0 - b.0, 2.0 * a.1 - b.1);
    }
    (a, b)
}

/// Free-form selection outline: white dashes over a solid black line, so it stays
/// visible on both light and dark pixels (like the rectangle's marching ants).
fn draw_lasso_outline(surf: &mut ShmSurface, wpts: &[(f32, f32)], closed: bool) {
    icons::draw_aa_dashed_polyline(surf, wpts, closed, 1.5, f32::MAX / 4.0, 0.0, (0, 0, 0));
    icons::draw_aa_dashed_polyline(surf, wpts, closed, 1.5, 4.0, 4.0, (255, 255, 255));
}

fn draw_marching_ants_rect(surf: &mut ShmSurface, x0: i32, y0: i32, x1: i32, y1: i32) {
    let (lx, rx) = (x0.min(x1), x0.max(x1));
    let (ty, by) = (y0.min(y1), y0.max(y1));
    if rx <= lx || by <= ty {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let put = |buf: &mut [u8], x: i32, y: i32, idx: i32| {
        if x < 0 || y < 0 || x >= bw || y >= bh {
            return;
        }
        let col = if ((idx / 4) & 1) == 0 { 255u8 } else { 0u8 };
        let o = ((y as usize) * (bw as usize) + (x as usize)) * 4;
        buf[o] = col;
        buf[o + 1] = col;
        buf[o + 2] = col;
        buf[o + 3] = 255;
    };
    for x in lx..=rx {
        put(buf, x, ty, x - lx);
        put(buf, x, by, x - lx);
    }
    for y in ty..=by {
        put(buf, lx, y, y - ty);
        put(buf, rx, y, y - ty);
    }
}

/// Left edge of the selection-size pill: centred under the rectangle, kept inside the view.
/// When the pill is wider than the view (minimum window size at 200 % with the Layers panel
/// open) it pins to the left edge instead of panicking in `clamp(min, max)` with min > max.
pub(crate) fn size_pill_x(v: &Viewport, rx0: i32, rw: i32, pw: i32, pad: i32) -> i32 {
    let lo = v.vx + pad;
    let hi = (v.vx + v.vw - pw - pad).max(lo);
    (rx0 + (rw - pw) / 2).clamp(lo, hi)
}

#[allow(clippy::too_many_arguments)]
fn draw_size_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    v: &Viewport,
    rx0: i32,
    ry1: i32,
    rw: i32,
    txt: &str,
    scale: f32,
) {
    let s = |n: i32| ((n as f32) * scale).round() as i32;
    let tw = text.measure_width(txt, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let pw = tw + s(16);
    let ph = s(20);
    let px = size_pill_x(v, rx0, rw, pw, s(2));
    let mut py = ry1 + s(8);
    if py + ph > v.vy + v.vh - s(2) {
        py = (ry1 - ph - s(8)).max(v.vy + s(2));
    }
    surf.blend_rect(px, py, pw, ph, (20, 20, 20), 215);
    let (asc, desc, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        px + (pw - tw) / 2,
        py + (ph + asc - desc) / 2,
        px + pw,
        txt,
        UI_FONT_LOGICAL_PX,
        scale,
        FontRole::UiRegular,
        (255, 255, 255),
    );
}

fn tooltip_for_action(act: &HitAction) -> Option<String> {
    match act {
        HitAction::Tool(t) => Some(format!("{} ({})", t.label(), t.shortcut_letter())),
        HitAction::Undo => Some(i18n::tr("Undo (Ctrl+Z)").into()),
        HitAction::Redo => Some(i18n::tr("Redo (Ctrl+Y)").into()),
        HitAction::RotateMenu => Some(i18n::tr("Rotate or flip").into()),
        HitAction::ResizeQuick => Some(i18n::tr("Resize / Auto-crop").into()),
        HitAction::ToggleLayersPanel => Some(i18n::tr("Layers panel (Ctrl+L)").into()),
        HitAction::LayerAdd => Some(i18n::tr("Add new layer").into()),
        HitAction::LayerDelete => Some(i18n::tr("Delete active layer").into()),
        HitAction::LayerMoveUp => Some(i18n::tr("Move layer up (in front)").into()),
        HitAction::LayerMoveDown => Some(i18n::tr("Move layer down (behind)").into()),
        HitAction::LayerMergeDown => Some(i18n::tr("Merge active layer down").into()),
        HitAction::LayerDuplicate => Some(i18n::tr("Duplicate active layer").into()),
        HitAction::LayerFlatten => Some(i18n::tr("Flatten all visible layers").into()),
        HitAction::LayerToggleVisible(_) => Some(i18n::tr("Toggle layer visibility").into()),
        HitAction::CropPastedImage => Some(i18n::tr("Crop only the pasted image (canvas untouched)").into()),
        HitAction::FloatToLayer => Some(i18n::tr("Keep pasted image on its own layer").into()),
        HitAction::ZoomIn => Some(i18n::tr("Zoom in (Ctrl++)").into()),
        HitAction::ZoomOut => Some(i18n::tr("Zoom out (Ctrl+-)").into()),
        _ => None,
    }
}

fn render_tooltip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    tip: &str,
    hb: &HitBox,
    pal: &PaintPalette,
    scale: f32,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let line_px = s(1).max(1);
    let tw = text.measure_width(tip, SMALL_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let pad_x = s(8);
    let pw = tw + pad_x * 2;
    let ph = s(22);
    let win_w = surf.width() as i32;
    let win_h = surf.height() as i32;

    // For left sidebar tool buttons, place cleanly to the right of the toolbox so it never covers adjacent icons!
    let (mut tx, mut ty) = if hb.x < s(TOOLBOX_W) {
        (s(TOOLBOX_W) + s(6), hb.y + (hb.h - ph) / 2)
    } else {
        (hb.x, hb.y + hb.h + s(4))
    };
    if tx + pw > win_w - s(4) {
        tx = (win_w - pw - s(4)).max(s(4));
    }
    if ty + ph > win_h - s(4) {
        ty = (hb.y - ph - s(4)).max(s(4));
    }
    surf.fill_rect(tx, ty, pw, ph, pal.menu_bg);
    surf.stroke_rect(tx, ty, pw, ph, line_px, pal.menu_border);
    let (asc8, desc8, _) = text.line_metrics(SMALL_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        tx + pad_x,
        ty + (ph + asc8 - desc8) / 2,
        tx + pw - s(2),
        tip,
        SMALL_FONT_LOGICAL_PX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
}

fn render_dropdown_menu(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    menu: &OpenMenu,
    hover_idx: Option<usize>,
    pal: &PaintPalette,
    scale: f32,
    hits: &mut Vec<HitBox>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let line_px = s(1).max(1);
    let row_h = s(24);
    let sep_h = s(9);
    let pad_y = s(4);
    let mut max_lbl = s(90);
    let mut max_sc = 0i32;
    let mut total_h = pad_y * 2;

    for it in &menu.items {
        if it.separator {
            total_h += sep_h;
        } else {
            let lw = text.measure_width(&it.label, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            max_lbl = max_lbl.max(lw);
            if !it.shortcut.is_empty() {
                let sw = text.measure_width(&it.shortcut, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                max_sc = max_sc.max(sw);
            }
            total_h += row_h;
        }
    }
    let sc_x_off = s(30) + max_lbl + s(28);
    let total_w = if max_sc > 0 { sc_x_off + max_sc + s(20) } else { s(30) + max_lbl + s(24) };

    let win_w = surf.width() as i32;
    let win_h = surf.height() as i32;
    let mx = menu.anchor_x.clamp(0, (win_w - total_w).max(0));
    let my = if menu.anchor_y + total_h > win_h {
        (menu.anchor_y - total_h).max(0)
    } else {
        menu.anchor_y.max(0)
    };

    surf.fill_rect(mx, my, total_w, total_h, pal.menu_bg);
    surf.stroke_rect(mx, my, total_w, total_h, line_px, pal.menu_border);

    let (asc9, desc9, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let mut y = my + pad_y;
    for (idx, it) in menu.items.iter().enumerate() {
        if it.separator {
            surf.fill_rect(mx + s(28), y + sep_h / 2, total_w - s(30), line_px, pal.menu_sep);
            y += sep_h;
            continue;
        }
        let hov = hover_idx == Some(idx);
        if hov {
            surf.fill_rect(mx + s(2), y, total_w - s(4), row_h, pal.menu_sel);
        }
        let col = if it.enabled { pal.text } else { pal.dis };
        if it.checked == Some(true) {
            icons::draw_action_icon(surf, "check", mx + s(8), y + s(4), row_h - s(8), row_h - s(8), col, pal.accent);
        }
        let by = y + (row_h + asc9 - desc9) / 2;
        surf.draw_text(text, mx + s(30), by, mx + total_w - s(8), &it.label, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, col);
        if !it.shortcut.is_empty() {
            surf.draw_text(text, mx + sc_x_off, by, mx + total_w - s(8), &it.shortcut, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, col);
        }
        if it.enabled {
            hits.push(HitBox { x: mx, y, w: total_w, h: row_h, action: HitAction::MenuItem(it.id.clone()) });
        }
        y += row_h;
    }
}

fn render_color_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    modal: &ColorPickerModal,
    pal: &PaintPalette,
    scale: f32,
    hits: &mut Vec<HitBox>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let line_px = s(1).max(1);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.blend_rect(0, 0, w, h, (0, 0, 0), 110);

    let mw = s(360);
    let mh = s(220);
    let mx = (w - mw) / 2;
    let my = (h - mh) / 2;

    surf.fill_rect(mx, my, mw, mh, pal.dialog);
    surf.stroke_rect(mx, my, mw, mh, line_px, pal.accent);

    let (asc9, desc9, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        mx + s(16),
        my + s(18) + asc9,
        mx + mw - s(16),
        &format!("{} {}  (#{:02X}{:02X}{:02X})", i18n::tr("Colour"), modal.slot, modal.r, modal.g, modal.b),
        UI_FONT_LOGICAL_PX,
        scale,
        FontRole::UiBold,
        pal.text,
    );

    let gx0 = mx + s(16);
    let gy0 = my + s(46);
    let sw = s(26);
    let gap = s(4);
    let presets: [(u8, u8, u8); 36] = [
        (0, 0, 0), (64, 64, 64), (128, 128, 128), (192, 192, 192), (235, 235, 235), (255, 255, 255),
        (136, 0, 21), (220, 38, 38), (239, 68, 68), (249, 115, 22), (250, 204, 21), (254, 240, 138),
        (22, 101, 52), (34, 197, 94), (74, 222, 128), (13, 148, 136), (20, 184, 166), (45, 212, 191),
        (0, 120, 215), (56, 189, 248), (14, 165, 233), (37, 99, 235), (99, 102, 241), (129, 140, 248),
        (107, 33, 168), (147, 51, 234), (192, 132, 252), (190, 24, 93), (236, 72, 153), (244, 114, 182),
        (120, 53, 15), (180, 83, 9), (217, 119, 6), (255, 215, 0), (163, 230, 53), (103, 232, 249),
    ];
    for (i, &c) in presets.iter().enumerate() {
        let col = (i % 9) as i32;
        let row = (i / 9) as i32;
        let sx = gx0 + col * (sw + gap);
        let sy = gy0 + row * (sw + gap);
        surf.fill_rect(sx, sy, sw, sw, c);
        surf.stroke_rect(sx, sy, sw, sw, line_px, pal.swatch_edge);
        hits.push(HitBox { x: sx, y: sy, w: sw, h: sw, action: HitAction::ColorPickerApply(c) });
    }

    let close_lbl = i18n::tr("Close");
    let tw = text.measure_width(close_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let cbw = (tw + s(24)).max(s(76));
    let cbx = mx + mw - s(16) - cbw;
    let cby = my + mh - s(38);
    let cbh = s(26);
    surf.fill_rect(cbx, cby, cbw, cbh, pal.btn);
    surf.stroke_rect(cbx, cby, cbw, cbh, line_px, pal.btn_border);
    surf.draw_text(text, cbx + (cbw - tw) / 2, cby + (cbh + asc9 - desc9) / 2, cbx + cbw, close_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
    hits.push(HitBox { x: cbx, y: cby, w: cbw, h: cbh, action: HitAction::ModalClose });
}

const SHORTCUT_GROUPS: [(&str, &[(&str, &str)]); 5] = [
    (
        "Crop & Pasted Image",
        &[
            ("C", "Crop tool (crops pasted image if floating, else canvas)"),
            ("Drag handle / edge", "Resize; Shift proportions, Ctrl disables snapping"),
            ("Arrows / Shift+arrows", "Nudge crop rectangle 1 px / 10 px"),
            ("Tab / Shift+Tab", "Cycle active crop handle"),
            ("Enter / Esc", "Apply crop (lossless pixels) / Cancel crop"),
            ("Ctrl+Z / Ctrl+Y", "Undo / redo crop rectangle adjustments"),
            ("Ctrl+Shift+X", "Crop directly to current selection"),
            ("Ctrl+Shift+T", "Auto-crop uniform outer borders"),
        ],
    ),
    (
        "View & Navigation",
        &[
            ("Mouse wheel", "Zoom 1 clean step around pointer (rests on 100% & fit)"),
            ("Ctrl+wheel", "Scroll canvas vertically (1 step per notch)"),
            ("Shift+wheel", "Adjust tool size (or scroll sideways when no size)"),
            ("Space+drag / Middle", "Pan canvas smoothly"),
            ("Ctrl+0 / Ctrl+1", "Fit to window / Actual size (100%)"),
            ("Ctrl++ / Ctrl+-", "Zoom in / Zoom out one preset step"),
            ("Ctrl+G", "Toggle pixel grid (visible at 600%+)"),
        ],
    ),
    (
        "Layers",
        &[
            ("Ctrl+L", "Toggle collapsible right-side Layers panel"),
            ("Ctrl+Shift+V", "Paste clipboard image directly as a new layer"),
            ("Layers panel + / Trash", "Add transparent layer / Delete active layer"),
            ("Up / Down arrows", "Reorder layer behind or in front of other layers"),
            ("Merge Down / Flatten", "Combine with layer below or flatten visible stack"),
            ("Eye icon / Opacity", "Toggle visibility / Adjust layer opacity (0..100%)"),
        ],
    ),
    (
        "Tools & Colours",
        &[
            ("S / F", "Rectangle selection / Free-form lasso selection"),
            ("P / B / H / E", "Pencil / Brush / Highlighter / Eraser"),
            ("L / A / R / O", "Line / Arrow / Rectangle / Ellipse"),
            ("T / G / I", "Text / Flood fill / Colour picker"),
            ("U / M", "Blur / Pixelate rectangular region"),
            ("X / D", "Swap colours 1 & 2 / Reset black and white"),
            ("Right mouse button", "Draw with colour 2"),
        ],
    ),
    (
        "File & Edit",
        &[
            ("Ctrl+N / Ctrl+Alt+N", "New canvas / New from clipboard"),
            ("Ctrl+O / Ctrl+S", "Open image / Save (Ctrl+Shift+S: Save as)"),
            ("Ctrl+Enter", "Apply edits, save, copy to clipboard, and close"),
            ("Ctrl+Z / Ctrl+Y", "Undo / Redo (also Ctrl+Shift+Z)"),
            ("Ctrl+C / Ctrl+X / Ctrl+V", "Copy / Cut / Paste as movable piece"),
            ("Ctrl+A / Ctrl+D / Del", "Select all / Deselect / Clear selection"),
            ("F1 / Ctrl+Q", "Keyboard shortcuts / Exit Paint"),
        ],
    ),
];

fn render_shortcuts_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scroll: i32,
    pal: &PaintPalette,
    scale: f32,
    hits: &mut Vec<HitBox>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let line_px = s(1).max(1);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.blend_rect(0, 0, w, h, (0, 0, 0), 125);

    let mw = s(980).min(w - s(40)).max(s(520));
    let mh = s(640).min(h - s(40)).max(s(360));
    let mx = (w - mw) / 2;
    let my = (h - mh) / 2;

    surf.fill_rect(mx, my, mw, mh, pal.dialog);
    surf.stroke_rect(mx, my, mw, mh, line_px, pal.accent);

    let (asc_b, desc_b, _) = text.line_metrics(UI_FONT_LOGICAL_PX + 2.0, scale, FontRole::UiBold);
    let (asc9, desc9, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let (asc8, _desc8, _) = text.line_metrics(SMALL_FONT_LOGICAL_PX, scale, FontRole::UiRegular);

    // Header
    let hdr_h = s(40);
    surf.fill_rect(mx + line_px, my + line_px, mw - line_px * 2, hdr_h, pal.title);
    surf.fill_rect(mx + line_px, my + hdr_h, mw - line_px * 2, line_px, pal.line);
    surf.draw_text(
        text,
        mx + s(18),
        my + (hdr_h + asc_b - desc_b) / 2,
        mx + mw - s(48),
        i18n::tr("Paint Keyboard Shortcuts"),
        UI_FONT_LOGICAL_PX + 2.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    let cx = mx + mw - s(32);
    let cy = my + (hdr_h - s(24)) / 2;
    icons::draw_action_icon(surf, "cancel", cx + s(5), cy + s(5), s(14), s(14), pal.dim, pal.accent);
    hits.push(HitBox { x: cx, y: cy, w: s(24), h: s(24), action: HitAction::ModalClose });

    // Footer
    let foot_h = s(48);
    let foot_y = my + mh - foot_h;
    surf.fill_rect(mx + line_px, foot_y, mw - line_px * 2, line_px, pal.line);
    let ok_lbl = i18n::tr("OK");
    let ok_tw = text.measure_width(ok_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiBold);
    let ok_w = (ok_tw + s(28)).max(s(84));
    let ok_h = s(28);
    let ok_x = mx + mw - ok_w - s(18);
    let ok_y = foot_y + (foot_h - ok_h) / 2;
    surf.fill_rect(ok_x, ok_y, ok_w, ok_h, pal.accent);
    surf.draw_text(
        text,
        ok_x + (ok_w - ok_tw) / 2,
        ok_y + (ok_h + asc9 - desc9) / 2,
        ok_x + ok_w,
        ok_lbl,
        UI_FONT_LOGICAL_PX,
        scale,
        FontRole::UiBold,
        contrast_ink(pal.accent),
    );
    hits.push(HitBox { x: ok_x, y: ok_y, w: ok_w, h: ok_h, action: HitAction::ModalClose });

    // Body (2 columns)
    let body_top = my + hdr_h + s(12);
    let body_bot = foot_y - s(8);
    let col_gap = s(24);
    let col_w = (mw - s(36) - col_gap) / 2;
    let col_x = [mx + s(18), mx + s(18) + col_w + col_gap];
    let mut col_y = [body_top - scroll.max(0), body_top - scroll.max(0)];

    for (gi, (heading, rows)) in SHORTCUT_GROUPS.iter().enumerate() {
        let ci = if gi <= 2 { 0 } else { 1 };
        let x0 = col_x[ci];
        let y = &mut col_y[ci];

        if *y + s(20) >= body_top && *y + s(18) <= body_bot {
            surf.draw_text(
                text,
                x0,
                *y + asc9,
                x0 + col_w,
                i18n::tr(heading),
                UI_FONT_LOGICAL_PX,
                scale,
                FontRole::UiBold,
                pal.accent_hi,
            );
        }
        *y += s(22);

        let max_kw = rows
            .iter()
            .map(|(k, _)| {
                let kl = shortcut_key_label(k);
                text.measure_width(&kl, SMALL_FONT_LOGICAL_PX, scale, FontRole::UiBold)
            })
            .max()
            .unwrap_or(0);
        let key_col_w = (max_kw + s(14)).max(s(148)).min(col_w / 2);
        let desc_max_w = (col_w - key_col_w).max(s(80));
        for (k, desc) in *rows {
            let kl = shortcut_key_label(k);
            let lines = wrap_lines(text, i18n::tr(desc), desc_max_w, SMALL_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            let row_step = s(17) * (lines.len() as i32).max(1) + s(2);
            if *y >= body_top && *y + s(16) <= body_bot {
                surf.draw_text(
                    text,
                    x0,
                    *y + asc8,
                    x0 + key_col_w - s(6),
                    &kl,
                    SMALL_FONT_LOGICAL_PX,
                    scale,
                    FontRole::UiBold,
                    pal.snap,
                );
                for (li, ln) in lines.iter().enumerate() {
                    let ly = *y + (li as i32) * s(16);
                    if ly + s(16) <= body_bot {
                        surf.draw_text(
                            text,
                            x0 + key_col_w,
                            ly + asc8,
                            x0 + col_w,
                            ln,
                            SMALL_FONT_LOGICAL_PX,
                            scale,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    }
                }
            }
            *y += row_step;
        }
        *y += s(12);
    }
}

const ABOUT_FEATURES: [&str; 5] = [
    "Exact, lossless cropping with aspect presets, snapping, edge nudging, and independent pasted-image cropping",
    "Multi-layer composited stack with visibility toggles, opacity slider, reordering, merge down, and flatten",
    "Freehand pencil, smooth brush, non-stacking highlighter, eraser, flood fill, picker, text, and shapes",
    "Blur and pixelate region tools, rotate/flip, resize, canvas edge drag-resize, and 600%+ pixel grid",
    "One-key screenshot finish (Ctrl+Enter): apply pending edits, save, copy to clipboard, and close",
];

const ABOUT_SHORTCUTS: [(&str, &str); 10] = [
    ("Ctrl+N / Ctrl+O / Ctrl+S", "New / Open / Save (Ctrl+Shift+S: Save as)"),
    ("Ctrl+Enter", "Save, copy to clipboard, and close"),
    ("Ctrl+Z / Ctrl+Y", "Undo / Redo (also Ctrl+Shift+Z)"),
    ("Ctrl+V / Ctrl+Shift+V", "Paste floating image / Paste directly as new layer"),
    ("C", "Crop (crops pasted image if floating, else whole canvas)"),
    ("Ctrl+L", "Toggle collapsible right-side Layers panel"),
    ("Wheel / Ctrl+Wheel", "Zoom 1 clean step / Scroll vertically"),
    ("P / B / H / E / G / T", "Pencil / Brush / Highlighter / Eraser / Fill / Text"),
    ("L / A / R / O / U / M", "Line / Arrow / Rect / Ellipse / Blur / Pixelate"),
    ("F1 / Ctrl+Q", "All keyboard shortcuts / Exit Paint"),
];

fn render_about_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scroll: i32,
    pal: &PaintPalette,
    scale: f32,
    hits: &mut Vec<HitBox>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let line_px = s(1).max(1);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.blend_rect(0, 0, w, h, (0, 0, 0), 125);

    let mw = s(720).min(w - s(40)).max(s(460));
    let mh = s(640).min(h - s(40)).max(s(380));
    let mx = (w - mw) / 2;
    let my = (h - mh) / 2;

    surf.fill_rect(mx, my, mw, mh, pal.dialog);
    surf.stroke_rect(mx, my, mw, mh, line_px, pal.accent);

    let (asc_t, desc_t, _) = text.line_metrics(UI_FONT_LOGICAL_PX + 5.0, scale, FontRole::UiBold);
    let (asc9, desc9, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let (asc8, desc8, _) = text.line_metrics(SMALL_FONT_LOGICAL_PX, scale, FontRole::UiRegular);

    // Header band with strict 90-degree sharp NFUA 3x3 logo!
    let pad = s(20);
    let logo_sz = s(42);
    let lx = mx + pad;
    let ly = my + s(18);
    icons::draw_nfua_logo_3x3(surf, lx, ly, logo_sz, pal.accent);

    let app_title = i18n::tr("Paint");
    let tx = lx + logo_sz + s(14);
    surf.draw_text(
        text,
        tx,
        ly + asc_t,
        mx + mw - pad,
        app_title,
        UI_FONT_LOGICAL_PX + 5.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    let title_w = text.measure_width(app_title, UI_FONT_LOGICAL_PX + 5.0, scale, FontRole::UiBold);
    let ver = "NFUA OS · 0.2.0";
    let ver_w = text.measure_width(ver, SMALL_FONT_LOGICAL_PX, scale, FontRole::UiRegular) + s(12);
    let ver_h = s(18);
    let ver_x = tx + title_w + s(10);
    let ver_y = ly + s(3);
    surf.fill_rect(ver_x, ver_y, ver_w, ver_h, pal.field);
    surf.stroke_rect(ver_x, ver_y, ver_w, ver_h, line_px, pal.border);
    surf.draw_text(
        text,
        ver_x + s(6),
        ver_y + (ver_h + asc8 - desc8) / 2,
        ver_x + ver_w,
        ver,
        SMALL_FONT_LOGICAL_PX,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );
    surf.draw_text(
        text,
        tx,
        ly + s(26) + asc8,
        mx + mw - pad,
        i18n::tr("A crisp native picture editor with lossless cropping, layers, and screenshot markup."),
        SMALL_FONT_LOGICAL_PX,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );
    let _ = desc_t;

    let body_top = ly + logo_sz + s(14);
    let foot_h = s(50);
    let foot_y = my + mh - foot_h;
    surf.fill_rect(mx + pad, body_top - s(6), mw - pad * 2, line_px, pal.line);

    let mut y = body_top + s(4) - scroll.max(0);
    let content_x = mx + pad;
    let content_max = mx + mw - pad;

    // Features bullets
    for feat in ABOUT_FEATURES {
        let flines = wrap_lines(
            text,
            i18n::tr(feat),
            (content_max - (content_x + s(14))).max(s(120)),
            SMALL_FONT_LOGICAL_PX,
            scale,
            FontRole::UiRegular,
        );
        if y >= body_top && y + s(16) <= foot_y - s(6) {
            surf.fill_rect(content_x + s(2), y + s(5), s(4), s(4), pal.accent);
        }
        for ln in &flines {
            if y >= body_top && y + s(16) <= foot_y - s(6) {
                surf.draw_text(
                    text,
                    content_x + s(14),
                    y + asc8,
                    content_max,
                    ln,
                    SMALL_FONT_LOGICAL_PX,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            y += s(17);
        }
        y += s(3);
    }

    y += s(6);
    if y >= body_top && y + s(4) <= foot_y - s(6) {
        surf.fill_rect(content_x, y, mw - pad * 2, line_px, pal.line);
    }
    y += s(10);
    if y >= body_top && y + s(20) <= foot_y - s(6) {
        surf.draw_text(
            text,
            content_x,
            y + asc9,
            content_max,
            i18n::tr("Keyboard Shortcuts"),
            UI_FONT_LOGICAL_PX,
            scale,
            FontRole::UiBold,
            pal.text,
        );
    }
    y += s(24);

    let key_badge_col = ABOUT_SHORTCUTS
        .iter()
        .map(|(k, _)| {
            let kl = shortcut_key_label(k);
            text.measure_width(&kl, SMALL_FONT_LOGICAL_PX, scale, FontRole::UiBold) + s(12)
        })
        .max()
        .unwrap_or(s(150))
        .clamp(s(140), s(230));
    for (keys, desc) in ABOUT_SHORTCUTS {
        let kl = shortcut_key_label(keys);
        let dl = i18n::tr(desc);
        let desc_x = content_x + key_badge_col + s(12);
        let dlines = wrap_lines(
            text,
            dl,
            (content_max - desc_x).max(s(120)),
            SMALL_FONT_LOGICAL_PX,
            scale,
            FontRole::UiRegular,
        );
        let row_h = (s(20) * (dlines.len() as i32)).max(s(22));
        if y >= body_top && y + s(20) <= foot_y - s(6) {
            let kw = (text.measure_width(&kl, SMALL_FONT_LOGICAL_PX, scale, FontRole::UiBold) + s(12)).min(key_badge_col);
            let kh = s(19);
            surf.fill_rect(content_x, y, kw, kh, pal.field);
            surf.stroke_rect(content_x, y, kw, kh, line_px, pal.border);
            surf.draw_text(
                text,
                content_x + s(6),
                y + (kh + asc8 - desc8) / 2,
                content_x + kw - s(2),
                &kl,
                SMALL_FONT_LOGICAL_PX,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            for (li, ln) in dlines.iter().enumerate() {
                let ly = y + (li as i32) * s(17);
                if ly + s(16) <= foot_y - s(6) {
                    surf.draw_text(
                        text,
                        desc_x,
                        ly + (kh + asc8 - desc8) / 2,
                        content_max,
                        ln,
                        SMALL_FONT_LOGICAL_PX,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                }
            }
        }
        y += row_h + s(2);
    }

    // Footer with F1 hint + OK button
    let ok_lbl = i18n::tr("OK");
    let ok_tw = text.measure_width(ok_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiBold);
    let ok_w = (ok_tw + s(28)).max(s(84));
    let ok_h = s(28);
    let ok_x = mx + mw - ok_w - pad;
    let ok_y = foot_y + (foot_h - ok_h) / 2;
    surf.fill_rect(mx + line_px, foot_y, mw - line_px * 2, line_px, pal.line);
    surf.draw_text(
        text,
        mx + pad,
        foot_y + (foot_h + asc8 - desc8) / 2,
        ok_x - s(10),
        i18n::tr("Press F1 anytime for the full tool, crop, and layer shortcut reference."),
        SMALL_FONT_LOGICAL_PX,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );
    surf.fill_rect(ok_x, ok_y, ok_w, ok_h, pal.accent);
    surf.draw_text(
        text,
        ok_x + (ok_w - ok_tw) / 2,
        ok_y + (ok_h + asc9 - desc9) / 2,
        ok_x + ok_w,
        ok_lbl,
        UI_FONT_LOGICAL_PX,
        scale,
        FontRole::UiBold,
        contrast_ink(pal.accent),
    );
    hits.push(HitBox { x: ok_x, y: ok_y, w: ok_w, h: ok_h, action: HitAction::ModalClose });
}

fn render_unsaved_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    doc_name: &str,
    pal: &PaintPalette,
    scale: f32,
    hover: Option<&HitAction>,
    hits: &mut Vec<HitBox>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let line_px = s(1).max(1);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.blend_rect(0, 0, w, h, (0, 0, 0), 125);

    let save_lbl = i18n::tr("Save");
    let discard_lbl = i18n::tr("Don't Save");
    let cancel_lbl = i18n::tr("Cancel");
    let stw = text.measure_width(save_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiBold);
    let dtw = text.measure_width(discard_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let ctw = text.measure_width(cancel_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let save_w = (stw + s(24)).max(s(84));
    let discard_w = (dtw + s(24)).max(s(98));
    let cancel_w = (ctw + s(24)).max(s(84));
    let gap = s(8);
    let doc_disp = if doc_name == "Untitled" { i18n::tr("Untitled") } else { doc_name };
    let prompt_msg = format!("{} — {doc_disp}?", i18n::tr("Save changes"));
    let sub_msg = i18n::tr("If you don't save, your recent changes will be lost.");
    let min_btn_mw = save_w + discard_w + cancel_w + gap * 2 + s(36);
    let min_txt_mw = text
        .measure_width(&prompt_msg, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular)
        .max(text.measure_width(sub_msg, SMALL_FONT_LOGICAL_PX, scale, FontRole::UiRegular))
        + s(40);
    let mw = s(430).max(min_btn_mw).max(min_txt_mw).min(w - s(32));
    let mh = s(156);
    let mx = (w - mw) / 2;
    let my = (h - mh) / 2;

    surf.fill_rect(mx, my, mw, mh, pal.dialog);
    surf.stroke_rect(mx, my, mw, mh, line_px, pal.accent);

    let (asc_b, _desc_b, _) = text.line_metrics(UI_FONT_LOGICAL_PX + 2.0, scale, FontRole::UiBold);
    let (asc9, desc9, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let (asc8, _desc8, _) = text.line_metrics(SMALL_FONT_LOGICAL_PX, scale, FontRole::UiRegular);

    surf.draw_text(
        text,
        mx + s(20),
        my + s(20) + asc_b,
        mx + mw - s(20),
        i18n::tr("Paint"),
        UI_FONT_LOGICAL_PX + 2.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    surf.draw_text(
        text,
        mx + s(20),
        my + s(50) + asc9,
        mx + mw - s(20),
        &prompt_msg,
        UI_FONT_LOGICAL_PX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    surf.draw_text(
        text,
        mx + s(20),
        my + s(74) + asc8,
        mx + mw - s(20),
        sub_msg,
        SMALL_FONT_LOGICAL_PX,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );

    let foot_h = s(48);
    let foot_y = my + mh - foot_h;
    surf.fill_rect(mx + line_px, foot_y, mw - line_px * 2, line_px, pal.line);

    let bh = s(28);
    let by = foot_y + (foot_h - bh) / 2;
    let cancel_x = mx + mw - s(18) - cancel_w;
    let discard_x = cancel_x - gap - discard_w;
    let save_x = discard_x - gap - save_w;

    // Save (primary accent)
    surf.fill_rect(save_x, by, save_w, bh, if hover == Some(&HitAction::UnsavedSave) { pal.accent_hi } else { pal.accent });
    surf.draw_text(text, save_x + (save_w - stw) / 2, by + (bh + asc9 - desc9) / 2, save_x + save_w, save_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiBold, contrast_ink(pal.accent));
    hits.push(HitBox { x: save_x, y: by, w: save_w, h: bh, action: HitAction::UnsavedSave });

    // Don't Save
    surf.fill_rect(discard_x, by, discard_w, bh, if hover == Some(&HitAction::UnsavedDiscard) { pal.hover } else { pal.btn });
    surf.stroke_rect(discard_x, by, discard_w, bh, line_px, pal.btn_border);
    surf.draw_text(text, discard_x + (discard_w - dtw) / 2, by + (bh + asc9 - desc9) / 2, discard_x + discard_w, discard_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
    hits.push(HitBox { x: discard_x, y: by, w: discard_w, h: bh, action: HitAction::UnsavedDiscard });

    // Cancel
    surf.fill_rect(cancel_x, by, cancel_w, bh, if hover == Some(&HitAction::ModalClose) { pal.hover } else { pal.btn });
    surf.stroke_rect(cancel_x, by, cancel_w, bh, line_px, pal.btn_border);
    surf.draw_text(text, cancel_x + (cancel_w - ctw) / 2, by + (bh + asc9 - desc9) / 2, cancel_x + cancel_w, cancel_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
    hits.push(HitBox { x: cancel_x, y: by, w: cancel_w, h: bh, action: HitAction::ModalClose });
}

fn draw_modal_input(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: (i32, i32, i32, i32),
    val: &str,
    focused: bool,
    pal: &PaintPalette,
    scale: f32,
) {
    let (x, y, w, h) = rect;
    let line_px = (scale.round() as i32).max(1);
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let (asc, desc, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    surf.fill_rect(x, y, w, h, pal.field);
    surf.stroke_rect(x, y, w, h, line_px, if focused { pal.accent } else { pal.field_border });
    surf.draw_text(
        text,
        x + s(6),
        y + (h + asc - desc) / 2,
        x + w - s(6),
        val,
        UI_FONT_LOGICAL_PX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    if focused {
        let tw = text.measure_width(val, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let cx = (x + s(6) + tw).min(x + w - s(4));
        surf.fill_rect(cx, y + s(4), line_px, h - s(8), pal.text);
    }
}

fn render_resize_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    m: &ResizeModal,
    pal: &PaintPalette,
    scale: f32,
    hover: Option<&HitAction>,
    hits: &mut Vec<HitBox>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let line_px = s(1).max(1);
    let ww = surf.width() as i32;
    let wh = surf.height() as i32;
    surf.blend_rect(0, 0, ww, wh, (0, 0, 0), 120);

    let by_lbl = i18n::tr("By:");
    let by_w = text.measure_width(by_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular).max(s(40));
    let unit_pct_txt = format!("(o) {}", i18n::tr("Percentage"));
    let unit_px_txt = format!("(o) {}", i18n::tr("Pixels"));
    let unit_bw = text
        .measure_width(&unit_pct_txt, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular)
        .max(text.measure_width(&unit_px_txt, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular))
        .max(s(92))
        + s(20);
    let horiz_lbl = i18n::tr("Horizontal:");
    let vert_lbl = i18n::tr("Vertical:");
    let hv_lbl_w = text
        .measure_width(horiz_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular)
        .max(text.measure_width(vert_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular))
        .max(s(88));
    let asp_lbl = format!("{} {}", if m.keep_aspect { "[x]" } else { "[ ]" }, i18n::tr("Aspect"));
    let asp_w = text.measure_width(&asp_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular).max(s(120)) + s(20);
    let sm_lbl = if m.smooth { i18n::tr("Resampling: Smooth") } else { i18n::tr("Resampling: Nearest") };
    let sm_w = text
        .measure_width(i18n::tr("Resampling: Smooth"), UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular)
        .max(text.measure_width(i18n::tr("Resampling: Nearest"), UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular))
        .max(s(170))
        + s(20);
    let sk_h_lbl = i18n::tr("Horiz:");
    let sk_v_lbl = i18n::tr("Vert:");
    let sk_lbl_w = text
        .measure_width(sk_h_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular)
        .max(text.measure_width(sk_v_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular))
        .max(s(54));
    let sk_pair_w = (sk_lbl_w + s(118)) * 2 + s(16);
    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");
    let ok_tw = text.measure_width(ok_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiBold);
    let cancel_tw = text.measure_width(cancel_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let ok_bw = (ok_tw + s(28)).max(s(84));
    let cancel_bw = (cancel_tw + s(28)).max(s(84));
    let min_mw = (by_w + s(10) + unit_bw * 2 + s(12) + s(32))
        .max(asp_w + s(10) + sm_w + s(32))
        .max(sk_pair_w + s(32))
        .max(hv_lbl_w + s(220));
    let mw = s(430).max(min_mw).min(ww - s(32));
    let mh = s(360).min(wh - s(32));
    let mx = (ww - mw) / 2;
    let my = (wh - mh) / 2;
    surf.fill_rect(mx, my, mw, mh, pal.dialog);
    surf.stroke_rect(mx, my, mw, mh, line_px, pal.border);

    let (asc9, desc9, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let (ascb, descb, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiBold);
    let title_h = s(32);
    surf.fill_rect(mx + line_px, my + line_px, mw - line_px * 2, title_h, pal.title);
    surf.fill_rect(mx + line_px, my + title_h, mw - line_px * 2, line_px, pal.line);
    surf.draw_text(
        text,
        mx + s(14),
        my + (title_h + ascb - descb) / 2,
        mx + mw - s(40),
        &format!("{}  ({} × {} {})", i18n::tr("Resize and skew"), m.orig_w, m.orig_h, i18n::tr("px")),
        UI_FONT_LOGICAL_PX,
        scale,
        FontRole::UiBold,
        pal.text,
    );

    let mut y = my + title_h + s(14);
    let pad = mx + s(16);
    let bh = s(26);

    // By: Percentage / Pixels
    surf.draw_text(text, pad, y + (bh + asc9 - desc9) / 2, pad + by_w + s(4), by_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
    for (i, (lbl, pct_flag)) in [(i18n::tr("Percentage"), true), (i18n::tr("Pixels"), false)].into_iter().enumerate() {
        let bx = pad + by_w + s(10) + (i as i32) * (unit_bw + s(10));
        let active = m.by_percent == pct_flag;
        surf.fill_rect(bx, y, unit_bw, bh, if active { pal.checked } else { pal.btn });
        surf.stroke_rect(bx, y, unit_bw, bh, line_px, if active { pal.accent } else { pal.btn_border });
        let txt = format!("{} {lbl}", if active { "(o)" } else { "( )" });
        surf.draw_text(text, bx + s(8), y + (bh + asc9 - desc9) / 2, bx + unit_bw - s(4), &txt, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
        hits.push(HitBox { x: bx, y, w: unit_bw, h: bh, action: HitAction::ResizeUnit(pct_flag) });
    }
    y += s(36);

    // Horizontal & Vertical size fields + live preview label
    let (tw, th) = m.target_size();
    let (kh, kv) = m.skew_degrees();
    let (fw, fh) = crate::canvas::skewed_dimensions(tw, th, kh, kv);
    let px_unit = i18n::tr("px");
    let suffix = if m.by_percent { "%" } else { px_unit };
    for (fld, lbl, val) in [(0u8, horiz_lbl, m.w_text.as_str()), (1u8, vert_lbl, m.h_text.as_str())] {
        surf.draw_text(text, pad, y + (bh + asc9 - desc9) / 2, pad + hv_lbl_w + s(4), lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
        let ix = pad + hv_lbl_w + s(8);
        let iw = s(96);
        draw_modal_input(surf, text, (ix, y, iw, bh), val, m.active_field == fld, pal, scale);
        hits.push(HitBox { x: ix, y, w: iw, h: bh, action: HitAction::ResizeField(fld) });
        surf.draw_text(text, ix + iw + s(6), y + (bh + asc9 - desc9) / 2, ix + iw + s(38), suffix, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.dim);
        if fld == 0 {
            let prev = format!("-> {fw} × {fh} {px_unit}");
            surf.draw_text(text, ix + iw + s(42), y + (bh + asc9 - desc9) / 2, mx + mw - s(12), &prev, UI_FONT_LOGICAL_PX, scale, FontRole::UiBold, pal.accent);
        }
        y += s(32);
    }

    // Aspect ratio & Resampling toggles
    surf.fill_rect(pad, y, asp_w, bh, if hover == Some(&HitAction::ResizeToggleAspect) { pal.hover } else { pal.btn });
    surf.stroke_rect(pad, y, asp_w, bh, line_px, pal.btn_border);
    surf.draw_text(text, pad + s(8), y + (bh + asc9 - desc9) / 2, pad + asp_w - s(4), &asp_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
    hits.push(HitBox { x: pad, y, w: asp_w, h: bh, action: HitAction::ResizeToggleAspect });

    let sm_x = pad + asp_w + s(10);
    surf.fill_rect(sm_x, y, sm_w, bh, if hover == Some(&HitAction::ResizeToggleSmooth) { pal.hover } else { pal.btn });
    surf.stroke_rect(sm_x, y, sm_w, bh, line_px, pal.btn_border);
    surf.draw_text(text, sm_x + s(8), y + (bh + asc9 - desc9) / 2, sm_x + sm_w - s(4), sm_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
    hits.push(HitBox { x: sm_x, y, w: sm_w, h: bh, action: HitAction::ResizeToggleSmooth });
    y += s(38);

    // Skew (degrees)
    surf.draw_text(text, pad, y + ascb, mx + mw - s(16), i18n::tr("Skew (degrees, -89..89)"), UI_FONT_LOGICAL_PX, scale, FontRole::UiBold, pal.text);
    y += s(24);
    for (i, (fld, lbl, val)) in [(2u8, sk_h_lbl, m.skew_h_text.as_str()), (3u8, sk_v_lbl, m.skew_v_text.as_str())].into_iter().enumerate() {
        let ox = pad + (i as i32) * (sk_lbl_w + s(124));
        surf.draw_text(text, ox, y + (bh + asc9 - desc9) / 2, ox + sk_lbl_w + s(4), lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
        let ix = ox + sk_lbl_w + s(6);
        let iw = s(84);
        draw_modal_input(surf, text, (ix, y, iw, bh), val, m.active_field == fld, pal, scale);
        hits.push(HitBox { x: ix, y, w: iw, h: bh, action: HitAction::ResizeField(fld) });
        surf.draw_text(text, ix + iw + s(5), y + (bh + asc9 - desc9) / 2, ix + iw + s(24), "°", UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.dim);
    }

    // Footer buttons
    let foot_h = s(48);
    let foot_y = my + mh - foot_h;
    surf.fill_rect(mx + line_px, foot_y, mw - line_px * 2, line_px, pal.line);
    let fby = foot_y + (foot_h - s(28)) / 2;
    let cancel_x = mx + mw - s(16) - cancel_bw;
    let ok_x = cancel_x - s(8) - ok_bw;
    surf.fill_rect(ok_x, fby, ok_bw, s(28), if hover == Some(&HitAction::ResizeApply) { pal.accent_hi } else { pal.accent });
    surf.draw_text(text, ok_x + (ok_bw - ok_tw) / 2, fby + (s(28) + asc9 - desc9) / 2, ok_x + ok_bw, ok_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiBold, contrast_ink(pal.accent));
    hits.push(HitBox { x: ok_x, y: fby, w: ok_bw, h: s(28), action: HitAction::ResizeApply });

    surf.fill_rect(cancel_x, fby, cancel_bw, s(28), if hover == Some(&HitAction::ModalClose) { pal.hover } else { pal.btn });
    surf.stroke_rect(cancel_x, fby, cancel_bw, s(28), line_px, pal.btn_border);
    surf.draw_text(text, cancel_x + (cancel_bw - cancel_tw) / 2, fby + (s(28) + asc9 - desc9) / 2, cancel_x + cancel_bw, cancel_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
    hits.push(HitBox { x: cancel_x, y: fby, w: cancel_bw, h: s(28), action: HitAction::ModalClose });
}

fn render_canvas_size_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    m: &CanvasSizeModal,
    pal: &PaintPalette,
    scale: f32,
    hover: Option<&HitAction>,
    hits: &mut Vec<HitBox>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let line_px = s(1).max(1);
    let ww = surf.width() as i32;
    let wh = surf.height() as i32;
    surf.blend_rect(0, 0, ww, wh, (0, 0, 0), 120);

    let w_lbl = i18n::tr("Width:");
    let h_lbl = i18n::tr("Height:");
    let wh_lbl_w = text
        .measure_width(w_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular)
        .max(text.measure_width(h_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular))
        .max(s(62));
    let tr_lbl = format!(
        "{} {} ({})",
        if m.transparent { "[x]" } else { "[ ]" },
        i18n::tr("Transparent"),
        i18n::tr("Background (colour 2)")
    );
    let tr_tw = text.measure_width(&tr_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");
    let ok_tw = text.measure_width(ok_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiBold);
    let cancel_tw = text.measure_width(cancel_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let ok_bw = (ok_tw + s(28)).max(s(84));
    let cancel_bw = (cancel_tw + s(28)).max(s(84));
    let min_mw = (wh_lbl_w + s(270)).max(tr_tw + s(52));
    let mw = s(400).max(min_mw).min(ww - s(32));
    let mh = s(276).min(wh - s(32));
    let mx = (ww - mw) / 2;
    let my = (wh - mh) / 2;
    surf.fill_rect(mx, my, mw, mh, pal.dialog);
    surf.stroke_rect(mx, my, mw, mh, line_px, pal.border);

    let (asc9, desc9, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let (ascb, descb, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiBold);
    let title_h = s(32);
    surf.fill_rect(mx + line_px, my + line_px, mw - line_px * 2, title_h, pal.title);
    surf.fill_rect(mx + line_px, my + title_h, mw - line_px * 2, line_px, pal.line);
    let px_unit = i18n::tr("px");
    surf.draw_text(
        text,
        mx + s(14),
        my + (title_h + ascb - descb) / 2,
        mx + mw - s(20),
        &format!("{}  ({} × {} {px_unit})", i18n::tr("Canvas size"), m.orig_w, m.orig_h),
        UI_FONT_LOGICAL_PX,
        scale,
        FontRole::UiBold,
        pal.text,
    );

    let pad = mx + s(16);
    let top_y = my + title_h + s(18);
    let bh = s(26);

    // Width & Height fields on the left
    for (fld, lbl, val, dy) in [
        (0u8, w_lbl, m.w_text.as_str(), 0),
        (1u8, h_lbl, m.h_text.as_str(), s(36)),
    ] {
        let y = top_y + dy;
        surf.draw_text(text, pad, y + (bh + asc9 - desc9) / 2, pad + wh_lbl_w + s(4), lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
        let ix = pad + wh_lbl_w + s(8);
        let iw = s(96);
        draw_modal_input(surf, text, (ix, y, iw, bh), val, m.active_field == fld, pal, scale);
        hits.push(HitBox { x: ix, y, w: iw, h: bh, action: HitAction::CanvasField(fld) });
        surf.draw_text(text, ix + iw + s(6), y + (bh + asc9 - desc9) / 2, ix + iw + s(38), px_unit, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.dim);
    }

    // 3x3 Interactive AnchorGrid on the right
    let grid_x = mx + mw - s(112);
    surf.draw_text(text, grid_x, top_y - s(2) + asc9, mx + mw - s(12), i18n::tr("Anchor:"), UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
    let gx0 = grid_x;
    let gy0 = top_y + s(20);
    let cell = s(28);
    for ay in 0..3u8 {
        for ax in 0..3u8 {
            let cx = gx0 + (ax as i32) * cell;
            let cy = gy0 + (ay as i32) * cell;
            let cw = cell - s(4);
            let sel = m.anchor_x == ax && m.anchor_y == ay;
            let hov = hover == Some(&HitAction::CanvasAnchor(ax, ay));
            let col = if sel {
                pal.accent
            } else if hov {
                pal.hover
            } else {
                pal.btn
            };
            surf.fill_rect(cx, cy, cw, cw, col);
            surf.stroke_rect(cx, cy, cw, cw, line_px, if sel { pal.accent_hi } else { pal.border });
            if sel {
                let d = s(6);
                surf.fill_rect(cx + (cw - d) / 2, cy + (cw - d) / 2, d, d, contrast_ink(pal.accent));
            }
            hits.push(HitBox { x: cx, y: cy, w: cw, h: cw, action: HitAction::CanvasAnchor(ax, ay) });
        }
    }

    // Transparent fill checkbox
    let ty = top_y + s(116);
    surf.fill_rect(pad, ty, mw - s(32), bh, if hover == Some(&HitAction::CanvasToggleTransparent) { pal.hover } else { pal.btn });
    surf.stroke_rect(pad, ty, mw - s(32), bh, line_px, pal.btn_border);
    surf.draw_text(text, pad + s(8), ty + (bh + asc9 - desc9) / 2, mx + mw - s(20), &tr_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
    hits.push(HitBox { x: pad, y: ty, w: mw - s(32), h: bh, action: HitAction::CanvasToggleTransparent });

    // Footer buttons
    let foot_h = s(48);
    let foot_y = my + mh - foot_h;
    surf.fill_rect(mx + line_px, foot_y, mw - line_px * 2, line_px, pal.line);
    let fby = foot_y + (foot_h - s(28)) / 2;
    let cancel_x = mx + mw - s(16) - cancel_bw;
    let ok_x = cancel_x - s(8) - ok_bw;
    surf.fill_rect(ok_x, fby, ok_bw, s(28), if hover == Some(&HitAction::CanvasApply) { pal.accent_hi } else { pal.accent });
    surf.draw_text(text, ok_x + (ok_bw - ok_tw) / 2, fby + (s(28) + asc9 - desc9) / 2, ok_x + ok_bw, ok_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiBold, contrast_ink(pal.accent));
    hits.push(HitBox { x: ok_x, y: fby, w: ok_bw, h: s(28), action: HitAction::CanvasApply });

    surf.fill_rect(cancel_x, fby, cancel_bw, s(28), if hover == Some(&HitAction::ModalClose) { pal.hover } else { pal.btn });
    surf.stroke_rect(cancel_x, fby, cancel_bw, s(28), line_px, pal.btn_border);
    surf.draw_text(text, cancel_x + (cancel_bw - cancel_tw) / 2, fby + (s(28) + asc9 - desc9) / 2, cancel_x + cancel_bw, cancel_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
    hits.push(HitBox { x: cancel_x, y: fby, w: cancel_bw, h: s(28), action: HitAction::ModalClose });
}

fn render_quality_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    m: &QualityModal,
    pal: &PaintPalette,
    scale: f32,
    hover: Option<&HitAction>,
    hits: &mut Vec<HitBox>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let line_px = s(1).max(1);
    let ww = surf.width() as i32;
    let wh = surf.height() as i32;
    surf.blend_rect(0, 0, ww, wh, (0, 0, 0), 120);

    let q_word = i18n::tr("Quality:").trim_end_matches(':');
    let title_str = format!("{} — {q_word}", m.fmt_label);
    let body_str = format!("{q_word} ({}) : {}%", "1-100", m.quality);
    let ok_lbl = if m.target_path.is_some() { i18n::tr("Save") } else { i18n::tr("OK") };
    let cancel_lbl = i18n::tr("Cancel");
    let okw = text.measure_width(ok_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiBold);
    let cw = text.measure_width(cancel_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let ok_bw = (okw + s(28)).max(s(84));
    let cancel_bw = (cw + s(28)).max(s(84));
    let mw = s(380).max(ok_bw + cancel_bw + s(48)).min(ww - s(32));
    let mh = s(188).min(wh - s(32));
    let mx = (ww - mw) / 2;
    let my = (wh - mh) / 2;
    surf.fill_rect(mx, my, mw, mh, pal.dialog);
    surf.stroke_rect(mx, my, mw, mh, line_px, pal.border);

    let (asc9, desc9, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let (ascb, descb, _) = text.line_metrics(UI_FONT_LOGICAL_PX, scale, FontRole::UiBold);
    let title_h = s(32);
    surf.fill_rect(mx + line_px, my + line_px, mw - line_px * 2, title_h, pal.title);
    surf.fill_rect(mx + line_px, my + title_h, mw - line_px * 2, line_px, pal.line);
    surf.draw_text(
        text,
        mx + s(14),
        my + (title_h + ascb - descb) / 2,
        mx + mw - s(20),
        &title_str,
        UI_FONT_LOGICAL_PX,
        scale,
        FontRole::UiBold,
        pal.text,
    );

    let pad = mx + s(16);
    let y1 = my + title_h + s(16);
    surf.draw_text(
        text,
        pad,
        y1 + asc9,
        mx + mw - s(16),
        &body_str,
        UI_FONT_LOGICAL_PX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    let y2 = y1 + s(32);
    let bh = s(28);
    let buttons = [("-10", -10), ("-1", -1), ("+1", 1), ("+10", 10)];
    let mut bx = pad;
    for (lbl, delta) in buttons {
        let bw = s(48);
        let act = HitAction::QualityDelta(delta);
        surf.fill_rect(bx, y2, bw, bh, if hover == Some(&act) { pal.hover } else { pal.btn });
        surf.stroke_rect(bx, y2, bw, bh, line_px, pal.btn_border);
        let lw = text.measure_width(lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        surf.draw_text(text, bx + (bw - lw) / 2, y2 + (bh + asc9 - desc9) / 2, bx + bw, lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
        hits.push(HitBox { x: bx, y: y2, w: bw, h: bh, action: act });
        bx += bw + s(6);
    }
    // Progress bar visualization of quality 1..100
    let bar_x = bx + s(6);
    let bar_w = (mx + mw - s(16) - bar_x).max(s(40));
    surf.fill_rect(bar_x, y2 + s(6), bar_w, s(16), pal.field);
    surf.stroke_rect(bar_x, y2 + s(6), bar_w, s(16), line_px, pal.field_border);
    let fill_w = ((bar_w - line_px * 2) * m.quality.clamp(1, 100) / 100).max(1);
    surf.fill_rect(bar_x + line_px, y2 + s(6) + line_px, fill_w, s(16) - line_px * 2, pal.accent);

    let foot_h = s(48);
    let foot_y = my + mh - foot_h;
    surf.fill_rect(mx + line_px, foot_y, mw - line_px * 2, line_px, pal.line);
    let fby = foot_y + (foot_h - s(28)) / 2;
    let cancel_x = mx + mw - s(16) - cancel_bw;
    let ok_x = cancel_x - s(8) - ok_bw;
    surf.fill_rect(ok_x, fby, ok_bw, s(28), if hover == Some(&HitAction::QualityApply) { pal.accent_hi } else { pal.accent });
    surf.draw_text(text, ok_x + (ok_bw - okw) / 2, fby + (s(28) + asc9 - desc9) / 2, ok_x + ok_bw, ok_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiBold, contrast_ink(pal.accent));
    hits.push(HitBox { x: ok_x, y: fby, w: ok_bw, h: s(28), action: HitAction::QualityApply });

    surf.fill_rect(cancel_x, fby, cancel_bw, s(28), if hover == Some(&HitAction::ModalClose) { pal.hover } else { pal.btn });
    surf.stroke_rect(cancel_x, fby, cancel_bw, s(28), line_px, pal.btn_border);
    surf.draw_text(text, cancel_x + (cancel_bw - cw) / 2, fby + (s(28) + asc9 - desc9) / 2, cancel_x + cancel_bw, cancel_lbl, UI_FONT_LOGICAL_PX, scale, FontRole::UiRegular, pal.text);
    hits.push(HitBox { x: cancel_x, y: fby, w: cancel_bw, h: s(28), action: HitAction::ModalClose });
}

pub fn build_recent_dropdown(cfg: &PaintConfig) -> Vec<DropdownEntry> {
    if cfg.recent.is_empty() {
        return vec![DropdownEntry::act("recent_empty", i18n::tr("(No recent files)"), "").with_enabled(false)];
    }
    let mut out: Vec<DropdownEntry> = cfg
        .recent
        .iter()
        .take(10)
        .enumerate()
        .map(|(i, p)| {
            let name = std::path::Path::new(p)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(p.as_str());
            DropdownEntry::act(&format!("recent:{i}"), &format!("{}. {name}", i + 1), "")
        })
        .collect();
    out.push(DropdownEntry::sep());
    out.push(DropdownEntry::act("clear_recent", i18n::tr("Clear recent list"), ""));
    out
}

/// Build the exact menu items matching `paint.py:_build_menus` + Layers & Help!
pub fn build_menubar_dropdown(
    index: usize,
    canvas: &Canvas,
    cfg: &PaintConfig,
    active_tool: ToolKind,
    layers_panel_open: bool,
    is_fullscreen: bool,
) -> Vec<DropdownEntry> {
    let q_word = i18n::tr("Quality:").trim_end_matches(':');
    match index {
        0 => vec![
            DropdownEntry::act("new", i18n::tr("New"), "Ctrl+N"),
            DropdownEntry::act("new_clip", i18n::tr("New from clipboard"), "Ctrl+Alt+N"),
            DropdownEntry::act("open", i18n::tr("Open..."), "Ctrl+O"),
            DropdownEntry::act("open_recent_menu", i18n::tr("Open recent  ▸"), "").with_enabled(!cfg.recent.is_empty()),
            DropdownEntry::sep(),
            DropdownEntry::act("save", i18n::tr("Save"), "Ctrl+S"),
            DropdownEntry::act("save_as", i18n::tr("Save as..."), "Ctrl+Shift+S"),
            DropdownEntry::act("jpeg_quality", &format!("{} ({}%)...", i18n::tr("JPEG save quality"), cfg.jpeg_quality), ""),
            DropdownEntry::act("webp_quality", &format!("{q_word} WebP ({}%)...", cfg.webp_quality), ""),
            DropdownEntry::sep(),
            DropdownEntry::act("show_in_folder", i18n::tr("Show in folder"), "").with_enabled(canvas.path.is_some()),
            DropdownEntry::sep(),
            DropdownEntry::act("finish_close", i18n::tr("Save, copy and close"), "Ctrl+Return"),
            DropdownEntry::act("finish_stay", i18n::tr("Save and copy"), "Ctrl+Shift+Return"),
            DropdownEntry::act("copy_whole", i18n::tr("Copy picture to clipboard"), "Ctrl+Shift+C"),
            DropdownEntry::sep(),
            DropdownEntry::act("exit", i18n::tr("Exit"), "Ctrl+Q"),
        ],
        1 => {
            let undo_lbl = match canvas.undo_name() {
                Some(n) => format!("{} {}", i18n::tr("Undo"), i18n::tr_dyn(n)),
                None => i18n::tr("Undo").into(),
            };
            let redo_lbl = match canvas.redo_name() {
                Some(n) => format!("{} {}", i18n::tr("Redo"), i18n::tr_dyn(n)),
                None => i18n::tr("Redo").into(),
            };
            vec![
                DropdownEntry::act("undo", &undo_lbl, "Ctrl+Z").with_enabled(canvas.can_undo()),
                DropdownEntry::act("redo", &redo_lbl, "Ctrl+Y").with_enabled(canvas.can_redo()),
                DropdownEntry::sep(),
                DropdownEntry::act("cut", i18n::tr("Cut"), "Ctrl+X"),
                DropdownEntry::act("copy", i18n::tr("Copy"), "Ctrl+C"),
                DropdownEntry::act("paste", i18n::tr("Paste"), "Ctrl+V"),
                DropdownEntry::act("paste_layer", i18n::tr("Paste as new layer"), "Ctrl+Shift+V"),
                DropdownEntry::act("paste_file", i18n::tr("Paste from file..."), ""),
                DropdownEntry::act("delete", i18n::tr("Delete selection"), "Del"),
                DropdownEntry::sep(),
                DropdownEntry::act("select_all", i18n::tr("Select all"), "Ctrl+A"),
                DropdownEntry::act("deselect", i18n::tr("Deselect"), "Ctrl+D"),
            ]
        }
        2 => vec![
            DropdownEntry::act("tool:crop", i18n::tr("Crop..."), "C"),
            DropdownEntry::act("crop_sel", i18n::tr("Crop to selection"), "Ctrl+Shift+X"),
            DropdownEntry::act("autocrop", i18n::tr("Auto-crop (trim borders)"), "Ctrl+Shift+T"),
            DropdownEntry::sep(),
            DropdownEntry::act("resize_skew", i18n::tr("Resize and skew..."), "Ctrl+W"),
            DropdownEntry::act("canvas_size", i18n::tr("Canvas size..."), "Ctrl+Shift+W"),
            DropdownEntry::sep(),
            DropdownEntry::act("rot90", i18n::tr("Rotate right 90°"), "Ctrl+R"),
            DropdownEntry::act("rot270", i18n::tr("Rotate left 90°"), "Ctrl+Shift+R"),
            DropdownEntry::act("rot180", i18n::tr("Rotate 180°"), ""),
            DropdownEntry::act("fliph", i18n::tr("Flip horizontal"), ""),
            DropdownEntry::act("flipv", i18n::tr("Flip vertical"), ""),
            DropdownEntry::sep(),
            DropdownEntry::act("blur_sel", i18n::tr("Blur selection"), ""),
            DropdownEntry::act("pix_sel", i18n::tr("Pixelate selection"), ""),
            DropdownEntry::act("invert", i18n::tr("Invert colours"), "Ctrl+Shift+I"),
        ],
        3 => vec![
            DropdownEntry::act("zoom_in", i18n::tr("Zoom in"), "Ctrl++"),
            DropdownEntry::act("zoom_out", i18n::tr("Zoom out"), "Ctrl+-"),
            DropdownEntry::act("zoom_fit", i18n::tr("Fit to window"), "Ctrl+0"),
            DropdownEntry::act("zoom_100", i18n::tr("Actual size (100%)"), "Ctrl+1"),
            DropdownEntry::sep(),
            DropdownEntry::check("toggle_layers", i18n::tr("Layers"), "Ctrl+L", layers_panel_open),
            DropdownEntry::check("toggle_grid", i18n::tr("Pixel grid"), "Ctrl+G", cfg.grid),
            DropdownEntry::check("toggle_status", i18n::tr("Status bar"), "", cfg.statusbar),
            DropdownEntry::check("toggle_fullscreen", i18n::tr("Full screen"), "F11", is_fullscreen),
        ],
        4 => {
            let mut out = Vec::new();
            for t in TOOLBOX_ORDER {
                out.push(DropdownEntry::check(
                    &format!("tool:{}", t.name()),
                    t.label(),
                    &t.shortcut_letter().to_string(),
                    active_tool == t,
                ));
            }
            out.push(DropdownEntry::sep());
            out.push(DropdownEntry::act("swap_colors", i18n::tr("Swap colours"), "X"));
            out.push(DropdownEntry::act("default_colors", i18n::tr("Black and white"), "D"));
            out.push(DropdownEntry::act("edit_colors", i18n::tr("Edit colours..."), ""));
            out
        }
        _ => vec![
            DropdownEntry::act("shortcuts", i18n::tr("Keyboard shortcuts"), "F1"),
            DropdownEntry::act("about", i18n::tr("About Paint"), ""),
        ],
    }
}

pub fn build_rotate_dropdown() -> Vec<DropdownEntry> {
    vec![
        DropdownEntry::act("rot90", i18n::tr("Rotate right 90°"), ""),
        DropdownEntry::act("rot270", i18n::tr("Rotate left 90°"), ""),
        DropdownEntry::act("rot180", i18n::tr("Rotate 180°"), ""),
        DropdownEntry::sep(),
        DropdownEntry::act("fliph", i18n::tr("Flip horizontal"), ""),
        DropdownEntry::act("flipv", i18n::tr("Flip vertical"), ""),
    ]
}

pub fn build_zoom_dropdown() -> Vec<DropdownEntry> {
    vec![
        DropdownEntry::act("zoom_fit", i18n::tr("Fit to window"), ""),
        DropdownEntry::sep(),
        DropdownEntry::act("zoom:0.25", "25%", ""),
        DropdownEntry::act("zoom:0.5", "50%", ""),
        DropdownEntry::act("zoom:1.0", "100%", ""),
        DropdownEntry::act("zoom:2.0", "200%", ""),
        DropdownEntry::act("zoom:4.0", "400%", ""),
        DropdownEntry::act("zoom:8.0", "800%", ""),
    ]
}
