//! `nfua-paint-rs`: 1:1 pixel-faithful native Rust NFUA Paint on uncomposited 160 Hz X11.
//!
//! Zero-flicker MIT-SHM backbuffer (`background_pixmap = NONE`, `NorthWestGravity`,
//! `conn.sync()` barrier, coalesced `MotionNotify` stroke interpolation, 0 idle repaints),
//! 45 ms wheel burst coalescing, multi-layer composited stack + collapsible Layers panel,
//! independent pasted-image cropping, native Help/About/Unsaved modals, outer window
//! geometry persistence, crisp redrawn sidebar tool icons + tooltips, and all 16 tools.

mod canvas;
mod icons;
mod theme;
mod ui;

use std::env;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::scrollbar::{HScrollbar, VScrollbar};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME,
    XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self as shell_theme, FontSmoothing, ThemeMode};
use nfua_common_rs::xdnd::XdndTarget;
use nfua_common_rs::xkb;
use serde_json::json;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, BackPixmap, ClientMessageEvent, ConfigureWindowAux, ConnectionExt, CreateGCAux,
    CreateWindowAux, EventMask, Gravity, KeyButMask, Mapping, NotifyMode, PropMode, Window,
    WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::canvas::{
    open_image_limited, read_clipboard_image, requires_save_as, write_clipboard_png, Canvas,
    FloatingPiece, IRect,
};
use crate::theme::{
    config_path, register_pid, unregister_pid, PaintConfig, PaintPalette, ToolKind,
};
use crate::ui::{
    build_menubar_dropdown, build_recent_dropdown, build_rotate_dropdown, build_zoom_dropdown,
    render_frame, resolve_shape_endpoints, snap_zoom_preset, ActiveModal, CanvasSizeModal,
    ColorPickerModal, CropState, CropTarget, HitAction, OpenMenu, PaintScrollDrag, PendingAction,
    LassoShape, QualityModal, RenderState, ResizeModal, SelectDragMode, SelectState, ShapeDrag, TextEditState,
    Viewport, WheelCoalescer, WheelKind, MENU_TITLES,
};

const DEFAULT_WIN_W: i32 = 1280;
const DEFAULT_WIN_H: i32 = 760;
const XK_BACKSPACE: u32 = 0xff08;
const XK_DELETE_KEY: u32 = 0xffff;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_F1: u32 = 0xffbe;
const XK_F11: u32 = 0xffc8;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

struct LaunchOpts {
    open_path: Option<PathBuf>,
    save_path: Option<PathBuf>,
    shot_path: Option<PathBuf>,
    shot_demo: Option<String>,
    want_clipboard: bool,
    want_crop: bool,
    geometry_override: Option<(i32, i32)>,
}

/// Identity of an open dropdown: (menubar index, anchor x, anchor y).
type MenuKey = (Option<usize>, i32, i32);

fn menu_key(m: &OpenMenu) -> MenuKey {
    (m.menu_index, m.anchor_x, m.anchor_y)
}

/// Mouse wheel buttons (4=up, 5=down, 6=left, 7=right) never start or end a drag/stroke.
#[inline]
fn is_wheel_button(detail: u8) -> bool {
    matches!(detail, 4..=7)
}

/// Dropdown items run on mouse-up: when the release lands on the item the press armed, or on
/// any item of a dropdown the same press opened (press on a title, drag, release).
fn release_runs_menu_item(armed: Option<&str>, released_on: &str, opened_by_this_press: bool) -> bool {
    armed == Some(released_on) || opened_by_this_press
}

/// In-window modal controls (buttons, toggles, swatches, unit radios, text fields).
fn is_modal_control(act: &HitAction) -> bool {
    matches!(
        act,
        HitAction::ColorPickerApply(_)
            | HitAction::ModalClose
            | HitAction::UnsavedSave
            | HitAction::UnsavedDiscard
            | HitAction::ResizeUnit(_)
            | HitAction::ResizeField(_)
            | HitAction::ResizeToggleAspect
            | HitAction::ResizeToggleSmooth
            | HitAction::ResizeApply
            | HitAction::CanvasField(_)
            | HitAction::CanvasAnchor(..)
            | HitAction::CanvasToggleTransparent
            | HitAction::CanvasApply
            | HitAction::QualityDelta(_)
            | HitAction::QualityApply
    )
}

/// Text fields take focus on the mouse-down like any edit box; everything else is mouse-up.
fn modal_control_acts_on_press(act: &HitAction) -> bool {
    matches!(act, HitAction::ResizeField(_) | HitAction::CanvasField(_))
}

/// An armed modal control runs only when the left release lands on that same control.
fn modal_release_fires(armed: Option<&HitAction>, released_on: Option<&HitAction>) -> bool {
    armed.is_some() && armed == released_on
}

struct AppState {
    cfg_path: PathBuf,
    cfg: PaintConfig,
    pal: PaintPalette,
    scale: f32,
    canvas: Canvas,
    view: Viewport,
    active_tool: ToolKind,
    prev_tool: ToolKind,
    hover_action: Option<HitAction>,
    cursor_win: Option<(i32, i32)>,
    cursor_img: Option<(i32, i32)>,
    status_note: String,
    open_menu: Option<OpenMenu>,
    menu_hover_idx: Option<usize>,
    /// Dropdown item armed by a press (it runs on the mouse-up over the same item).
    menu_armed: Option<String>,
    /// Button of the current press + which dropdown was open when it went down
    /// (a dropdown that a press opened accepts press-drag-release on its items).
    menu_press: Option<(u8, Option<MenuKey>)>,
    /// In-window modal control armed by a left press (runs on the mouse-up over it).
    modal_armed: Option<HitAction>,
    shape_drag: Option<ShapeDrag>,
    text_edit: Option<TextEditState>,
    crop: Option<CropState>,
    select: SelectState,
    modal: Option<ActiveModal>,
    spin_editing: Option<String>,
    pan_drag: Option<(i32, i32, f32, f32)>,
    space_held: bool,
    zoom_slider_drag: bool,
    zoom_slider_rect: (i32, i32, i32, i32),
    opacity_slider_drag: bool,
    opacity_slider_rect: (i32, i32, i32, i32),
    layers_panel_open: bool,
    layers_panel_rect: (i32, i32, i32, i32),
    layers_scroll: i32,
    layers_sb: Option<VScrollbar>,
    canvas_hsb: Option<HScrollbar>,
    canvas_vsb: Option<VScrollbar>,
    sb_drag: Option<PaintScrollDrag>,
    canvas_resize_drag: Option<u8>,
    canvas_resize_preview: Option<(u32, u32)>,
    wheel: WheelCoalescer,
    is_fullscreen: bool,
    toggle_fullscreen_req: bool,
    pending_open_path: Option<PathBuf>,
    running: bool,
    title_dirty: bool,
}

/// Logical px scrolled per wheel event in scrolling content (3 events per notch on the 3x driver).
const WHEEL_SCROLL_STEP: f32 = 18.0;

impl AppState {
    fn new(opts: &LaunchOpts, scale: f32, win_w: i32, win_h: i32) -> Self {
        let cfg_path = config_path();
        let cfg = PaintConfig::load(&cfg_path);
        let th = shell_theme::current_theme();
        let dark = th.apps_mode != ThemeMode::Light;
        let accent = shell_theme::hex_to_rgb(&th.accent);
        let pal = PaintPalette::for_mode(dark, accent);

        let mut canvas = Canvas::new(cfg.new_size.0, cfg.new_size.1);
        let mut status_note = String::new();
        if let Some(ref p) = opts.open_path {
            match canvas.load_file(p) {
                Ok(()) => {}
                Err(e) => status_note = e,
            }
        } else if opts.want_clipboard {
            if let Some((w, h, rgba)) = read_clipboard_image() {
                canvas = Canvas::from_rgba(w, h, rgba);
                status_note = format!("Opened {w} × {h} px from clipboard.");
            } else {
                status_note = i18n::tr("The clipboard holds no picture.").into();
            }
        }
        if let Some(ref sp) = opts.save_path {
            canvas.path = Some(sp.clone());
        }

        let mut view = Viewport::new();
        view.update_bounds(win_w, win_h, scale, cfg.statusbar, false);
        view.fit_or_actual(canvas.w, canvas.h, scale, Some(1.0));

        let initial_tool = if opts.want_crop { ToolKind::Crop } else { cfg.tool };
        let mut st = Self {
            cfg_path,
            cfg,
            pal,
            scale,
            canvas,
            view,
            active_tool: initial_tool,
            prev_tool: ToolKind::Brush,
            hover_action: None,
            cursor_win: None,
            cursor_img: None,
            status_note,
            open_menu: None,
            menu_hover_idx: None,
            menu_armed: None,
            menu_press: None,
            modal_armed: None,
            shape_drag: None,
            text_edit: None,
            crop: None,
            select: SelectState {
                rect: None,
                free_pts: Vec::new(),
                floating: None,
                drag_mode: None,
                lasso: None,
            },
            modal: None,
            spin_editing: None,
            pan_drag: None,
            space_held: false,
            zoom_slider_drag: false,
            zoom_slider_rect: (0, 0, 0, 0),
            opacity_slider_drag: false,
            opacity_slider_rect: (0, 0, 0, 0),
            layers_panel_open: false,
            layers_panel_rect: (0, 0, 0, 0),
            layers_scroll: 0,
            layers_sb: None,
            canvas_hsb: None,
            canvas_vsb: None,
            sb_drag: None,
            canvas_resize_drag: None,
            canvas_resize_preview: None,
            wheel: WheelCoalescer::new(),
            is_fullscreen: false,
            toggle_fullscreen_req: false,
            pending_open_path: None,
            running: true,
            title_dirty: true,
        };
        if let Some(ref p) = opts.open_path {
            if st.canvas.path.is_some() {
                st.push_recent(p);
            }
        }
        if opts.want_crop {
            st.activate_crop();
        }
        st
    }

    /// Image pixel under window point `(px, py)`, or `None` when it lies outside the picture.
    fn image_pixel_at(&self, px: i32, py: i32) -> Option<(i32, i32)> {
        let (ix, iy) = self.view.win_to_img(px as f32, py as f32);
        let (cx, cy) = (ix.floor() as i32, iy.floor() as i32);
        if cx >= 0 && cy >= 0 && cx < self.canvas.w as i32 && cy < self.canvas.h as i32 {
            Some((cx, cy))
        } else {
            None
        }
    }

    fn push_recent(&mut self, path: &Path) {
        let s = path.to_string_lossy().into_owned();
        if s.is_empty() {
            return;
        }
        self.cfg.recent.retain(|x| x != &s);
        self.cfg.recent.insert(0, s);
        self.cfg.recent.truncate(12);
    }

    fn open_path_now(&mut self, p: &Path, text_eng: &mut TextEngine) {
        self.commit_pending(text_eng);
        if let Err(e) = self.canvas.load_file(p) {
            self.status_note = e;
        } else {
            self.push_recent(p);
            self.view.fit_or_actual(self.canvas.w, self.canvas.h, self.scale, Some(1.0));
            self.title_dirty = true;
        }
    }

    fn paste_from_file(&mut self, text_eng: &mut TextEngine) {
        let Some(p) = run_file_dialog(false) else {
            return;
        };
        let (dyn_img, _) = match open_image_limited(&p) {
            Ok(res) => res,
            Err(e) => {
                self.status_note = e;
                return;
            }
        };
        let rgba_im = dyn_img.to_rgba8();
        let w = rgba_im.width().max(1);
        let h = rgba_im.height().max(1);
        let rgba = rgba_im.into_raw();
        self.paste_rgba(w, h, rgba, "Paste from file", false, text_eng);
        self.status_note = format!(
            "Pasted {} ({w} × {h} px). Drag to place, C crops pasted image, Enter stamps.",
            p.file_name().and_then(|s| s.to_str()).unwrap_or("file")
        );
    }

    fn apply_scale_change(&mut self, new_scale: f32, win_w: i32, win_h: i32) {
        let old_scale = self.scale.max(0.5);
        self.scale = new_scale;
        self.layers_scroll =
            ((self.layers_scroll as f32) * (new_scale / old_scale)).round().max(0.0) as i32;
        self.hover_action = None;
        self.open_menu = None;
        self.menu_hover_idx = None;
        self.menu_armed = None;
        self.menu_press = None;
        self.modal_armed = None;
        self.sb_drag = None;
        self.zoom_slider_drag = false;
        self.opacity_slider_drag = false;
        self.pan_drag = None;
        self.canvas_resize_drag = None;
        self.canvas_resize_preview = None;
        self.view.update_bounds(
            win_w,
            win_h,
            self.scale,
            self.cfg.statusbar,
            self.layers_panel_open,
        );
        if self.view.fit_mode {
            self.view.fit_or_actual(self.canvas.w, self.canvas.h, self.scale, Some(1.0));
        } else {
            self.view.clamp_offset(self.canvas.w, self.canvas.h, self.scale);
        }
    }

    fn window_title(&self) -> String {
        let untitled = i18n::tr("Untitled");
        let name = self
            .canvas
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(untitled);
        let app_name = i18n::tr("Paint");
        if self.canvas.modified {
            format!("*{name} - {app_name}")
        } else {
            format!("{name} - {app_name}")
        }
    }

    fn has_unsaved_changes(&self) -> bool {
        self.canvas.modified || self.select.floating.is_some() || self.text_edit.is_some()
    }

    fn toggle_layers_panel(&mut self, win_w: i32, win_h: i32) {
        self.layers_panel_open = !self.layers_panel_open;
        self.view.update_bounds(win_w, win_h, self.scale, self.cfg.statusbar, self.layers_panel_open);
        if self.view.fit_mode {
            self.view.fit_or_actual(self.canvas.w, self.canvas.h, self.scale, Some(1.0));
        } else {
            self.view.clamp_offset(self.canvas.w, self.canvas.h, self.scale);
        }
    }

    fn ensure_layers_panel_open(&mut self, win_w: i32, win_h: i32) {
        if !self.layers_panel_open {
            self.toggle_layers_panel(win_w, win_h);
        }
    }

    fn commit_pending(&mut self, text_eng: &mut TextEngine) {
        if self.canvas.active_stroke.is_some() {
            self.canvas.commit_stroke();
            self.title_dirty = true;
        }
        if let Some(te) = self.text_edit.take() {
            self.canvas.commit_text(
                text_eng,
                te.x.round() as i32,
                te.y.round() as i32,
                &te.text,
                self.cfg.opts.text_size,
                self.cfg.opts.text_bold,
                self.cfg.opts.text_smooth,
                self.cfg.opts.text_opaque,
                te.color,
                self.cfg.color2,
            );
            self.title_dirty = true;
        }
        if let Some(fp) = self.select.floating.take() {
            let r = fp.bounds_rect().clamp(self.canvas.w as i32, self.canvas.h as i32);
            self.canvas.stamp_floating(&fp);
            self.select.rect = if r.is_empty() { None } else { Some(r) };
            self.title_dirty = true;
        }
        self.shape_drag = None;
    }

    fn commit_spin_edit(&mut self) {
        if let Some(buf) = self.spin_editing.take() {
            if let Ok(v) = buf.trim().parse::<i32>() {
                self.cfg.opts.set_size_for(self.active_tool, v);
            }
        }
    }

    fn set_tool(&mut self, tool: ToolKind, text_eng: &mut TextEngine) {
        if tool == self.active_tool {
            return;
        }
        self.commit_spin_edit();
        // Switching to Crop while a floating pasted image is active MUST preserve the floating image
        // so the user can crop ONLY the pasted image without cropping the whole canvas!
        let preserve_floating_for_crop = tool == ToolKind::Crop && self.select.floating.is_some();
        let keep_sel = matches!(
            tool,
            ToolKind::Crop | ToolKind::Blur | ToolKind::Pixelate | ToolKind::Select | ToolKind::Free
        );
        if preserve_floating_for_crop {
            if self.canvas.active_stroke.is_some() {
                self.canvas.commit_stroke();
            }
            self.shape_drag = None;
        } else if !(self.active_tool == ToolKind::Crop && tool == ToolKind::Select && self.select.floating.is_some()) {
            self.commit_pending(text_eng);
        }
        if !keep_sel {
            self.select.rect = None;
            self.select.free_pts.clear();
            self.select.lasso = None;
        }
        if self.active_tool != ToolKind::Picker && self.active_tool != ToolKind::Crop {
            self.prev_tool = self.active_tool;
        }
        if self.active_tool == ToolKind::Crop && tool != ToolKind::Crop {
            self.crop = None;
        }
        self.active_tool = tool;
        if tool != ToolKind::Crop {
            self.cfg.tool = tool;
        } else {
            self.activate_crop();
        }
        if tool != ToolKind::Crop {
            self.status_note.clear();
        }
    }

    fn activate_crop(&mut self) {
        if let Some(ref fp) = self.select.floating {
            let b = fp.bounds_rect();
            self.crop = Some(CropState {
                target: CropTarget::PastedImage,
                bounds: b,
                rect: b,
                drag_handle: None,
                drag_start_rect: b,
                drag_start_img: (0.0, 0.0),
                active_handle: "se".into(),
                snapped_x: None,
                snapped_y: None,
                hist: Vec::new(),
                fut: Vec::new(),
            });
            self.status_note = i18n::tr("Cropping pasted image — drag handles, Enter applies, Esc cancels.").into();
            return;
        }
        let w = self.canvas.w as i32;
        let h = self.canvas.h as i32;
        let bounds = IRect::new(0, 0, w, h);
        let rect = if let Some(r) = self.select.rect.take() {
            if !r.is_empty() { r.clamp(w, h) } else { bounds }
        } else {
            bounds
        };
        self.crop = Some(CropState {
            target: CropTarget::Canvas,
            bounds,
            rect,
            drag_handle: None,
            drag_start_rect: rect,
            drag_start_img: (0.0, 0.0),
            active_handle: "se".into(),
            snapped_x: None,
            snapped_y: None,
            hist: Vec::new(),
            fut: Vec::new(),
        });
    }

    fn set_crop_target(&mut self, target: CropTarget) {
        let Some(ref mut c) = self.crop else { return };
        if c.target == target {
            return;
        }
        match target {
            CropTarget::PastedImage => {
                if let Some(ref fp) = self.select.floating {
                    let b = fp.bounds_rect();
                    c.target = CropTarget::PastedImage;
                    c.bounds = b;
                    c.rect = b;
                    c.hist.clear();
                    c.fut.clear();
                    self.status_note = i18n::tr("Cropping pasted image — canvas stays untouched.").into();
                }
            }
            CropTarget::Canvas => {
                let b = IRect::new(0, 0, self.canvas.w as i32, self.canvas.h as i32);
                c.target = CropTarget::Canvas;
                c.bounds = b;
                c.rect = b;
                c.hist.clear();
                c.fut.clear();
                self.status_note = i18n::tr("Cropping whole canvas.").into();
            }
        }
    }

    fn apply_crop(&mut self, text_eng: &mut TextEngine) {
        let Some(c) = self.crop.take() else { return };
        match c.target {
            CropTarget::PastedImage => {
                if let Some(ref mut fp) = self.select.floating {
                    let trimmed = fp.crop_local(c.rect);
                    let nw = fp.w;
                    let nh = fp.h;
                    self.select.rect = Some(fp.bounds_rect());
                    self.active_tool = ToolKind::Select;
                    self.cfg.tool = ToolKind::Select;
                    self.status_note = if trimmed {
                        format!(
                            "{}: {nw} × {nh} {}",
                            i18n::tr("Crop pasted image"),
                            i18n::tr("px")
                        )
                    } else {
                        i18n::tr("Pasted image unchanged.").into()
                    };
                } else {
                    let back = if self.prev_tool == ToolKind::Crop { ToolKind::Brush } else { self.prev_tool };
                    self.set_tool(back, text_eng);
                }
            }
            CropTarget::Canvas => {
                self.commit_pending(text_eng);
                if self.canvas.crop(c.rect) {
                    self.view.center(self.canvas.w, self.canvas.h, self.scale);
                    self.title_dirty = true;
                }
                let back = if self.prev_tool == ToolKind::Crop { ToolKind::Brush } else { self.prev_tool };
                self.set_tool(back, text_eng);
            }
        }
    }

    fn cancel_crop(&mut self, text_eng: &mut TextEngine) {
        let was_pasted = self.crop.as_ref().is_some_and(|c| c.target == CropTarget::PastedImage);
        self.crop = None;
        if was_pasted && self.select.floating.is_some() {
            self.active_tool = ToolKind::Select;
            self.cfg.tool = ToolKind::Select;
            self.status_note = i18n::tr("Crop cancelled. Drag pasted image or Enter to place.").into();
        } else {
            let back = if self.prev_tool == ToolKind::Crop { ToolKind::Brush } else { self.prev_tool };
            self.set_tool(back, text_eng);
        }
    }

    fn auto_crop(&mut self) {
        let tol = self.cfg.opts.crop_tol;
        if let Some(ref mut c) = self.crop {
            let tb = if c.target == CropTarget::PastedImage {
                self.select.floating.as_ref().and_then(|fp| fp.trim_bounds(tol))
            } else {
                self.canvas.trim_bounds(tol)
            };
            if let Some(tb) = tb {
                c.hist.push(c.rect);
                c.fut.clear();
                c.rect = tb;
                self.status_note = i18n::tr("Auto-crop: rectangle fitted to content. Enter applies.").into();
            } else {
                self.status_note = i18n::tr("Auto-crop: no uniform border found at this tolerance.").into();
            }
            return;
        }
        if let Some(tb) = self.canvas.trim_bounds(tol) {
            if self.canvas.crop(tb) {
                self.view.center(self.canvas.w, self.canvas.h, self.scale);
                self.status_note = format!(
                    "{}: {} × {} {}",
                    i18n::tr("Auto-crop"),
                    tb.width(),
                    tb.height(),
                    i18n::tr("px")
                );
                self.title_dirty = true;
            }
        } else {
            self.status_note = i18n::tr("Auto-crop: no uniform border found at this tolerance.").into();
        }
    }

    fn do_undo(&mut self) {
        if let Some(ref mut c) = self.crop {
            if let Some(prev) = c.hist.pop() {
                c.fut.push(c.rect);
                c.rect = prev;
                return;
            }
        }
        if let Some(fp) = self.select.floating.take() {
            self.canvas.restore_snapshot(&fp.before_snapshot);
            self.select.rect = None;
            return;
        }
        if self.text_edit.is_some() {
            self.text_edit = None;
            return;
        }
        if self.shape_drag.is_some() {
            self.shape_drag = None;
            return;
        }
        let undoing_full_stack = self.canvas.active_stroke.is_none()
            && matches!(self.canvas.undo_stack.last(), Some(crate::canvas::UndoEntry::FullStack { .. }));
        if self.canvas.do_undo() {
            if undoing_full_stack {
                self.select.rect = None;
                self.select.free_pts.clear();
                self.select.lasso = None;
            }
            self.view.clamp_offset(self.canvas.w, self.canvas.h, self.scale);
            self.status_note.clear();
            self.title_dirty = true;
        }
    }

    fn do_redo(&mut self, text_eng: &mut TextEngine) {
        if let Some(ref mut c) = self.crop {
            if let Some(next) = c.fut.pop() {
                c.hist.push(c.rect);
                c.rect = next;
                return;
            }
        }
        self.commit_pending(text_eng);
        if self.canvas.do_redo() {
            self.view.clamp_offset(self.canvas.w, self.canvas.h, self.scale);
            self.title_dirty = true;
        }
    }

    fn copy_selection_or_all(&mut self, text_eng: &mut TextEngine) {
        let (w, h, rgba, what) = if let Some(ref fp) = self.select.floating {
            (fp.w, fp.h, fp.rgba.clone(), "the selection")
        } else if let Some(r) = self.select.rect {
            if !r.is_empty() {
                let mut px = self.canvas.copy_rect(r);
                if let Some(l) = self.select.active_lasso() {
                    crate::canvas::apply_mask_alpha(&mut px, &l.mask);
                }
                (r.width() as u32, r.height() as u32, px, "the selection")
            } else {
                self.commit_pending(text_eng);
                (self.canvas.w, self.canvas.h, self.canvas.rgba.clone(), "the whole picture")
            }
        } else {
            self.commit_pending(text_eng);
            (self.canvas.w, self.canvas.h, self.canvas.rgba.clone(), "the whole picture")
        };
        if let Some(im) = image::RgbaImage::from_raw(w, h, rgba) {
            let mut png = Vec::new();
            let mut cur = std::io::Cursor::new(&mut png);
            if im.write_to(&mut cur, image::ImageFormat::Png).is_ok() {
                let _ = write_clipboard_png(&png);
            }
        }
        self.status_note = format!("{} {} ({w} × {h} {})", i18n::tr("Copied"), i18n::tr(what), i18n::tr("px"));
    }

    /// Paste an RGBA image onto the currently selected `active_layer` as a movable floating piece.
    /// Captures the undo snapshot BEFORE any canvas expansion so Undo restores both the active
    /// layer and original canvas dimensions in one atomic step.
    pub(crate) fn paste_rgba(
        &mut self,
        w: u32,
        h: u32,
        rgba: Vec<u8>,
        label: &str,
        replace_if_untouched_bg: bool,
        text_eng: &mut TextEngine,
    ) {
        self.open_menu = None;
        if replace_if_untouched_bg
            && self.canvas.untouched
            && !self.canvas.modified
            && self.canvas.layers.len() == 1
            && self.canvas.active_layer == 0
        {
            let before = self.canvas.snapshot();
            self.canvas = Canvas::from_rgba(w, h, rgba);
            let after = self.canvas.snapshot();
            self.canvas.push_undo(crate::canvas::UndoEntry::FullStack {
                name: label.into(),
                before,
                after,
            });
            self.view.fit_or_actual(w, h, self.scale, Some(1.0));
            self.status_note = format!("{}: {w} × {h} {}", i18n::tr("Paste"), i18n::tr("px"));
            self.title_dirty = true;
            return;
        }
        self.commit_pending(text_eng);
        self.set_tool(ToolKind::Select, text_eng);
        let before_snapshot = self.canvas.snapshot();
        if w > self.canvas.w || h > self.canvas.h {
            self.canvas
                .expand_canvas_no_undo(w.max(self.canvas.w), h.max(self.canvas.h), self.cfg.color2);
            self.view.clamp_offset(self.canvas.w, self.canvas.h, self.scale);
        }
        self.select.free_pts.clear();
        self.select.lasso = None;
        self.select.floating = Some(FloatingPiece {
            x: 0,
            y: 0,
            w,
            h,
            rgba,
            before_snapshot,
            label: label.into(),
            is_pasted: true,
        });
        self.select.rect = Some(IRect::new(0, 0, w as i32, h as i32));
        self.status_note = format!("{}: {w} × {h} {}", i18n::tr("Paste"), i18n::tr("px"));
        self.title_dirty = true;
    }

    fn paste_clipboard(&mut self, text_eng: &mut TextEngine) {
        let Some((w, h, rgba)) = read_clipboard_image() else {
            self.status_note = i18n::tr("The clipboard holds no picture.").into();
            return;
        };
        self.paste_rgba(w, h, rgba, "Paste", true, text_eng);
    }

    fn paste_as_new_layer(&mut self, text_eng: &mut TextEngine, win_w: i32, win_h: i32) {
        self.open_menu = None;
        if let Some(fp) = self.select.floating.take() {
            self.select.rect = None;
            let idx = self.canvas.add_layer_from_rgba("Pasted Image".into(), fp.x, fp.y, fp.w, fp.h, &fp.rgba);
            self.ensure_layers_panel_open(win_w, win_h);
            self.status_note = format!("{}: {} (#{})", i18n::tr("Move to new layer"), self.canvas.layers[idx].name, idx + 1);
            self.title_dirty = true;
            return;
        }
        let Some((w, h, rgba)) = read_clipboard_image() else {
            self.status_note = i18n::tr("The clipboard holds no picture.").into();
            return;
        };
        self.commit_pending(text_eng);
        let before = self.canvas.snapshot();
        if w > self.canvas.w || h > self.canvas.h {
            self.canvas
                .expand_canvas_no_undo(w.max(self.canvas.w), h.max(self.canvas.h), self.cfg.color2);
            self.view.clamp_offset(self.canvas.w, self.canvas.h, self.scale);
        }
        let idx = self.canvas.add_layer_from_rgba_with_before(
            before,
            "Pasted Image".into(),
            0,
            0,
            w,
            h,
            &rgba,
        );
        self.ensure_layers_panel_open(win_w, win_h);
        self.status_note = format!("Pasted {w} × {h} px onto new layer '{}' (#{}).", self.canvas.layers[idx].name, idx + 1);
        self.title_dirty = true;
    }

    /// Lift the current selection into a floating piece (`keep_original`: Ctrl+drag copies).
    /// A free-form selection lifts and clears only the pixels inside its outline.
    fn lift_selection(&mut self, keep_original: bool) {
        if let Some(r) = self.select.rect {
            let before_snapshot = self.canvas.snapshot();
            let mut piece = self.canvas.copy_active_layer_rect(r);
            let mask = self.select.active_lasso().map(|l| l.mask.clone());
            if let Some(ref m) = mask {
                crate::canvas::apply_mask_alpha(&mut piece, m);
            }
            if !keep_original {
                let clear_c = if self.canvas.active_layer > 0 { [0, 0, 0, 0] } else { [255, 255, 255, 255] };
                for py in r.y0..r.y1 {
                    for px in r.x0..r.x1 {
                        if mask.as_ref().is_some_and(|m| !crate::canvas::mask_at(m, r, px, py)) {
                            continue;
                        }
                        self.canvas.set_layer_rgba_raw(px, py, clear_c);
                    }
                }
                self.canvas.recomposite_rect(r);
            }
            self.select.floating = Some(FloatingPiece {
                x: r.x0,
                y: r.y0,
                w: r.width() as u32,
                h: r.height() as u32,
                rgba: piece,
                before_snapshot,
                label: "Move selection".into(),
                is_pasted: false,
            });
        }
    }

    fn delete_selection(&mut self) {
        if let Some(fp) = self.select.floating.take() {
            let after = self.canvas.snapshot();
            self.canvas.push_undo(crate::canvas::UndoEntry::FullStack {
                name: "Delete".into(),
                before: fp.before_snapshot,
                after,
            });
            self.select.rect = None;
            self.title_dirty = true;
            return;
        }
        if let Some(r) = self.select.rect {
            let mask = self.select.active_lasso().map(|l| l.mask.clone());
            self.select.rect = None;
            self.select.lasso = None;
            self.canvas.clear_rect_masked(r, mask.as_deref(), [255, 255, 255, 255], "Delete");
            self.title_dirty = true;
        }
    }

    fn save_to_path_direct(&mut self, path: &Path) -> bool {
        let t0 = Instant::now();
        let jq = self.cfg.jpeg_quality.clamp(1, 100) as u8;
        let wq = self.cfg.webp_quality.clamp(1, 100) as u8;
        match self.canvas.save_file_with_quality(path, jq, wq) {
            Ok(sz) => {
                self.push_recent(path);
                self.status_note = format!(
                    "{}: {}, {} ({:.0} ms)",
                    i18n::tr("Saved"),
                    path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                    crate::canvas::human_bytes(sz),
                    t0.elapsed().as_secs_f64() * 1000.0
                );
                self.title_dirty = true;
                true
            }
            Err(e) => {
                self.status_note = format!("Save failed: {e}");
                false
            }
        }
    }

    /// Run a clicked in-window modal control (called on its mouse-up, or on the press for
    /// text-field focus). Returns whether the frame needs a repaint.
    fn activate_modal_hit(&mut self, act: HitAction, text: &mut TextEngine) -> bool {
        let mut need = false;
        match act {
            HitAction::ColorPickerApply(c) => {
                if let Some(ActiveModal::ColorPicker(m)) = self.modal.take() {
                    if m.slot == 1 { self.cfg.color1 = c; } else { self.cfg.color2 = c; }
                }
                need = true;
            }
            HitAction::ModalClose => {
                self.modal = None;
                need = true;
            }
            HitAction::UnsavedSave => {
                if let Some(ActiveModal::UnsavedConfirm { action }) = self.modal.take() {
                    if self.save_current(text, false) {
                        self.execute_pending_action(action, text);
                    }
                }
                need = true;
            }
            HitAction::UnsavedDiscard => {
                if let Some(ActiveModal::UnsavedConfirm { action }) = self.modal.take() {
                    self.execute_pending_action(action, text);
                }
                need = true;
            }
            HitAction::ResizeUnit(pct) => {
                if let Some(ActiveModal::Resize(ref mut m)) = self.modal {
                    m.set_unit(pct);
                    need = true;
                }
            }
            HitAction::ResizeField(fld) => {
                if let Some(ActiveModal::Resize(ref mut m)) = self.modal {
                    m.active_field = fld;
                    need = true;
                }
            }
            HitAction::ResizeToggleAspect => {
                if let Some(ActiveModal::Resize(ref mut m)) = self.modal {
                    m.keep_aspect = !m.keep_aspect;
                    m.sync_aspect(true);
                    need = true;
                }
            }
            HitAction::ResizeToggleSmooth => {
                if let Some(ActiveModal::Resize(ref mut m)) = self.modal {
                    m.smooth = !m.smooth;
                    need = true;
                }
            }
            HitAction::ResizeApply => {
                if let Some(ActiveModal::Resize(m)) = self.modal.take() {
                    let (nw, nh) = m.target_size();
                    let (kh, kv) = m.skew_degrees();
                    self.canvas.resize_image_ex(nw, nh, m.smooth, kh, kv, self.cfg.color2);
                    self.view.center(self.canvas.w, self.canvas.h, self.scale);
                    self.title_dirty = true;
                    self.status_note = format!("{}: {} × {} {}", i18n::tr("Resize"), self.canvas.w, self.canvas.h, i18n::tr("px"));
                    need = true;
                }
            }
            HitAction::CanvasField(fld) => {
                if let Some(ActiveModal::CanvasSize(ref mut m)) = self.modal {
                    m.active_field = fld;
                    need = true;
                }
            }
            HitAction::CanvasAnchor(ax, ay) => {
                if let Some(ActiveModal::CanvasSize(ref mut m)) = self.modal {
                    m.anchor_x = ax;
                    m.anchor_y = ay;
                    need = true;
                }
            }
            HitAction::CanvasToggleTransparent => {
                if let Some(ActiveModal::CanvasSize(ref mut m)) = self.modal {
                    m.transparent = !m.transparent;
                    need = true;
                }
            }
            HitAction::CanvasApply => {
                if let Some(ActiveModal::CanvasSize(m)) = self.modal.take() {
                    let (nw, nh) = m.target_size();
                    self.canvas.resize_canvas_anchored(nw, nh, m.anchor_x, m.anchor_y, self.cfg.color2, m.transparent);
                    self.view.center(self.canvas.w, self.canvas.h, self.scale);
                    self.title_dirty = true;
                    self.status_note = format!("{}: {} × {} {}", i18n::tr("Canvas size"), self.canvas.w, self.canvas.h, i18n::tr("px"));
                    need = true;
                }
            }
            HitAction::QualityDelta(delta) => {
                if let Some(ActiveModal::Quality(ref mut m)) = self.modal {
                    m.quality = (m.quality + delta).clamp(1, 100);
                    need = true;
                }
            }
            HitAction::QualityApply => {
                if let Some(ActiveModal::Quality(m)) = self.modal.take() {
                    if m.is_webp {
                        self.cfg.webp_quality = m.quality.clamp(1, 100);
                    } else {
                        self.cfg.jpeg_quality = m.quality.clamp(1, 100);
                    }
                    if let Some(tp) = m.target_path {
                        self.save_to_path_direct(&tp);
                    } else {
                        self.status_note = format!("{} ({}): {}%", m.fmt_label, i18n::tr("Quality:").trim_end_matches(':'), m.quality);
                    }
                    need = true;
                }
            }
            _ => {}
        }
        need
    }

    fn save_current(&mut self, text_eng: &mut TextEngine, ask_dialog: bool) -> bool {
        self.commit_pending(text_eng);
        let force_save_as = save_target_needs_dialog(self.canvas.path.as_deref(), ask_dialog);
        let target = if !force_save_as { self.canvas.path.clone() } else { None };
        let path = match target {
            Some(p) => p,
            None => {
                if force_save_as {
                    if let Some(picked) = run_file_dialog(true) {
                        let ext = picked
                            .extension()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        if matches!(ext.as_str(), "jpg" | "jpeg" | "webp") {
                            let is_webp = ext == "webp";
                            self.modal = Some(ActiveModal::Quality(QualityModal {
                                fmt_label: if is_webp { "WebP".into() } else { "JPEG".into() },
                                is_webp,
                                quality: if is_webp { self.cfg.webp_quality } else { self.cfg.jpeg_quality },
                                target_path: Some(picked),
                            }));
                            return true;
                        }
                        picked
                    } else {
                        return false;
                    }
                } else {
                    auto_save_path()
                }
            }
        };
        self.save_to_path_direct(&path)
    }

    fn request_destructive(&mut self, act: PendingAction, text_eng: &mut TextEngine) {
        if self.has_unsaved_changes() {
            self.modal = Some(ActiveModal::UnsavedConfirm { action: act });
        } else {
            self.execute_pending_action(act, text_eng);
        }
    }

    fn execute_pending_action(&mut self, act: PendingAction, text_eng: &mut TextEngine) {
        match act {
            PendingAction::Exit => {
                self.running = false;
            }
            PendingAction::New => {
                self.select.floating = None;
                self.text_edit = None;
                self.crop = None;
                self.select.rect = None;
                self.canvas = Canvas::new(self.cfg.new_size.0, self.cfg.new_size.1);
                self.view.fit_or_actual(self.canvas.w, self.canvas.h, self.scale, Some(1.0));
                self.title_dirty = true;
            }
            PendingAction::NewFromClipboard => {
                if let Some((w, h, rgba)) = read_clipboard_image() {
                    self.select.floating = None;
                    self.text_edit = None;
                    self.crop = None;
                    self.select.rect = None;
                    self.canvas = Canvas::from_rgba(w, h, rgba);
                    self.view.fit_or_actual(w, h, self.scale, Some(1.0));
                    self.title_dirty = true;
                } else {
                    self.status_note = i18n::tr("The clipboard holds no picture.").into();
                }
            }
            PendingAction::Open => {
                if let Some(p) = run_file_dialog(false) {
                    self.open_path_now(&p, text_eng);
                }
            }
            PendingAction::OpenRecent(idx) => {
                if let Some(s) = self.cfg.recent.get(idx).cloned() {
                    let p = PathBuf::from(&s);
                    if p.exists() {
                        self.open_path_now(&p, text_eng);
                    } else {
                        self.status_note = format!("File not found: {s}");
                        self.cfg.recent.retain(|x| x != &s);
                    }
                }
            }
            PendingAction::OpenDropped => {
                if let Some(p) = self.pending_open_path.take() {
                    self.open_path_now(&p, text_eng);
                }
            }
        }
    }

    fn finish_and_copy(&mut self, text_eng: &mut TextEngine, close_after: bool) {
        if self.crop.is_some() {
            self.apply_crop(text_eng);
        }
        if self.save_current(text_eng, false) {
            if let Ok(png) = self.canvas.encode_png_bytes() {
                let _ = write_clipboard_png(&png);
            }
            if close_after {
                self.running = false;
            }
        }
    }

    fn run_menu_action(&mut self, id: &str, text_eng: &mut TextEngine, win_w: i32, win_h: i32) {
        self.open_menu = None;
        self.menu_hover_idx = None;
        if let Some(tool_name) = id.strip_prefix("tool:") {
            if let Some(t) = ToolKind::from_name(tool_name) {
                self.set_tool(t, text_eng);
            }
            return;
        }
        if let Some(zs) = id.strip_prefix("zoom:") {
            if let Ok(z) = zs.parse::<f32>() {
                self.view.set_zoom(z, None, self.canvas.w, self.canvas.h, self.scale);
            }
            return;
        }
        if let Some(rs) = id.strip_prefix("recent:") {
            if let Ok(idx) = rs.parse::<usize>() {
                self.request_destructive(PendingAction::OpenRecent(idx), text_eng);
            }
            return;
        }
        match id {
            "new" => self.request_destructive(PendingAction::New, text_eng),
            "new_clip" => self.request_destructive(PendingAction::NewFromClipboard, text_eng),
            "open" => self.request_destructive(PendingAction::Open, text_eng),
            "open_recent_menu" => {
                self.open_menu = Some(OpenMenu {
                    anchor_x: (120.0 * self.scale).round() as i32,
                    anchor_y: (96.0 * self.scale).round() as i32,
                    menu_index: None,
                    items: build_recent_dropdown(&self.cfg),
                });
            }
            "clear_recent" => {
                self.cfg.recent.clear();
                self.status_note = i18n::tr("Cleared recent files list.").into();
            }
            "save" => { self.save_current(text_eng, false); }
            "save_as" => { self.save_current(text_eng, true); }
            "jpeg_quality" => {
                self.modal = Some(ActiveModal::Quality(QualityModal {
                    fmt_label: "JPEG".into(),
                    is_webp: false,
                    quality: self.cfg.jpeg_quality,
                    target_path: None,
                }));
            }
            "webp_quality" => {
                self.modal = Some(ActiveModal::Quality(QualityModal {
                    fmt_label: "WebP".into(),
                    is_webp: true,
                    quality: self.cfg.webp_quality,
                    target_path: None,
                }));
            }
            "show_in_folder" => {
                if let Some(ref p) = self.canvas.path {
                    let _ = nfua_common_rs::paths::spawn_reaped(
                        nfua_common_rs::paths::applet_command("nfua-explorer")
                            .arg("--select")
                            .arg(p),
                    );
                }
            }
            "finish_close" => self.finish_and_copy(text_eng, true),
            "finish_stay" => self.finish_and_copy(text_eng, false),
            "copy_whole" => {
                self.commit_pending(text_eng);
                if let Ok(png) = self.canvas.encode_png_bytes() {
                    let _ = write_clipboard_png(&png);
                    self.status_note = format!("{}: {} × {} {}", i18n::tr("Copied"), self.canvas.w, self.canvas.h, i18n::tr("px"));
                }
            }
            "exit" => self.request_destructive(PendingAction::Exit, text_eng),
            "undo" => self.do_undo(),
            "redo" => self.do_redo(text_eng),
            "cut" => {
                if self.select.rect.is_some() || self.select.floating.is_some() {
                    self.copy_selection_or_all(text_eng);
                    self.delete_selection();
                }
            }
            "copy" => self.copy_selection_or_all(text_eng),
            "paste" => self.paste_clipboard(text_eng),
            "paste_layer" => self.paste_as_new_layer(text_eng, win_w, win_h),
            "paste_file" => self.paste_from_file(text_eng),
            "delete" => self.delete_selection(),
            "select_all" => {
                self.set_tool(ToolKind::Select, text_eng);
                self.select.rect = Some(IRect::new(0, 0, self.canvas.w as i32, self.canvas.h as i32));
            }
            "deselect" => {
                self.commit_pending(text_eng);
                self.select.rect = None;
                self.select.free_pts.clear();
                self.select.lasso = None;
            }
            "crop_sel" => {
                if self.select.floating.is_some() {
                    self.set_tool(ToolKind::Crop, text_eng);
                } else if let Some(r) = self.select.rect.take() {
                    self.commit_pending(text_eng);
                    if self.canvas.crop(r) {
                        self.view.center(self.canvas.w, self.canvas.h, self.scale);
                        self.title_dirty = true;
                    }
                } else {
                    self.set_tool(ToolKind::Crop, text_eng);
                }
            }
            "autocrop" => self.auto_crop(),
            "resize_skew" => {
                self.commit_pending(text_eng);
                self.modal = Some(ActiveModal::Resize(ResizeModal::new(self.canvas.w, self.canvas.h)));
            }
            "canvas_size" => {
                self.commit_pending(text_eng);
                self.modal = Some(ActiveModal::CanvasSize(CanvasSizeModal::new(self.canvas.w, self.canvas.h)));
            }
            "rot90" => {
                self.commit_pending(text_eng);
                self.canvas.rotate(90);
                self.view.center(self.canvas.w, self.canvas.h, self.scale);
                self.title_dirty = true;
            }
            "rot270" => {
                self.commit_pending(text_eng);
                self.canvas.rotate(270);
                self.view.center(self.canvas.w, self.canvas.h, self.scale);
                self.title_dirty = true;
            }
            "rot180" => {
                self.commit_pending(text_eng);
                self.canvas.rotate(180);
                self.title_dirty = true;
            }
            "fliph" => {
                self.commit_pending(text_eng);
                self.canvas.flip(true);
                self.title_dirty = true;
            }
            "flipv" => {
                self.commit_pending(text_eng);
                self.canvas.flip(false);
                self.title_dirty = true;
            }
            "blur_sel" => {
                if let Some(r) = self.select.rect {
                    self.commit_pending(text_eng);
                    self.canvas.apply_blur(r, self.cfg.opts.blur_size);
                    self.title_dirty = true;
                } else {
                    self.status_note = i18n::tr("Select an area first (or drag with Blur tool).").into();
                }
            }
            "pix_sel" => {
                if let Some(r) = self.select.rect {
                    self.commit_pending(text_eng);
                    self.canvas.apply_pixelate(r, self.cfg.opts.pixelate_size);
                    self.title_dirty = true;
                } else {
                    self.status_note = i18n::tr("Select an area first (or drag with Pixelate tool).").into();
                }
            }
            "invert" => {
                self.commit_pending(text_eng);
                self.canvas.invert();
                self.title_dirty = true;
            }
            "zoom_in" => self.view.zoom_step(1, None, self.canvas.w, self.canvas.h, self.scale),
            "zoom_out" => self.view.zoom_step(-1, None, self.canvas.w, self.canvas.h, self.scale),
            "zoom_fit" => self.view.fit_or_actual(self.canvas.w, self.canvas.h, self.scale, None),
            "zoom_100" => self.view.set_zoom(1.0, None, self.canvas.w, self.canvas.h, self.scale),
            "toggle_layers" => self.toggle_layers_panel(win_w, win_h),
            "toggle_grid" => self.cfg.grid = !self.cfg.grid,
            "toggle_status" => {
                self.cfg.statusbar = !self.cfg.statusbar;
                self.view.update_bounds(win_w, win_h, self.scale, self.cfg.statusbar, self.layers_panel_open);
                self.view.clamp_offset(self.canvas.w, self.canvas.h, self.scale);
            }
            "toggle_fullscreen" => {
                self.toggle_fullscreen_req = true;
            }
            "swap_colors" => std::mem::swap(&mut self.cfg.color1, &mut self.cfg.color2),
            "default_colors" => {
                self.cfg.color1 = (0, 0, 0);
                self.cfg.color2 = (255, 255, 255);
            }
            "edit_colors" => {
                let (r, g, b) = self.cfg.color1;
                self.modal = Some(ActiveModal::ColorPicker(ColorPickerModal { slot: 1, r, g, b }));
            }
            "shortcuts" => {
                self.modal = Some(ActiveModal::Shortcuts { scroll: 0 });
            }
            "about" => {
                self.modal = Some(ActiveModal::About { scroll: 0 });
            }
            _ => {}
        }
    }

    fn apply_zoom_slider_x(&mut self, wx: i32) {
        let (sx, _sy, sw, _sh) = self.zoom_slider_rect;
        if sw <= 12 {
            return;
        }
        let pad = (6.0 * self.scale).round() as i32;
        let t = ((wx - (sx + pad)) as f32 / (sw - pad * 2).max(1) as f32).clamp(0.0, 1.0);
        let lo = (0.01f32).ln();
        let hi = (64.0f32).ln();
        let mut z = (lo + t * (hi - lo)).exp();
        if z.ln().abs() < 0.06 {
            z = 1.0;
        }
        self.view.set_zoom(snap_zoom_preset(z), None, self.canvas.w, self.canvas.h, self.scale);
    }

    fn apply_opacity_slider_x(&mut self, wx: i32) {
        let (sx, _sy, sw, _sh) = self.opacity_slider_rect;
        if sw <= 4 {
            return;
        }
        let t = ((wx - sx) as f32 / sw as f32).clamp(0.0, 1.0);
        let op = (t * 255.0).round() as u8;
        let idx = self.canvas.active_layer;
        self.canvas.set_layer_opacity(idx, op);
        self.title_dirty = true;
    }

    fn crop_hit_handle(&self, wx: i32, wy: i32) -> Option<String> {
        let c = self.crop.as_ref()?;
        let (x0, y0) = self.view.img_to_win(c.rect.x0 as f32, c.rect.y0 as f32);
        let (x1, y1) = self.view.img_to_win(c.rect.x1 as f32, c.rect.y1 as f32);
        let hs = (10.0 * self.scale).min(((x1 - x0).min(y1 - y0) / 3.0).max(4.0 * self.scale));
        let es = (6.0 * self.scale).min(((x1 - x0).min(y1 - y0) / 4.0).max(3.0 * self.scale));
        let fx = wx as f32;
        let fy = wy as f32;
        let mx = (x0 + x1) * 0.5;
        let my = (y0 + y1) * 0.5;
        for (name, hx, hy) in [
            ("nw", x0, y0), ("ne", x1, y0), ("sw", x0, y1), ("se", x1, y1),
            ("n", mx, y0), ("s", mx, y1), ("w", x0, my), ("e", x1, my),
        ] {
            if (fx - hx).abs() <= hs && (fy - hy).abs() <= hs {
                return Some(name.into());
            }
        }
        if fy >= y0 - es && fy <= y1 + es {
            if (fx - x0).abs() <= es { return Some("w".into()); }
            if (fx - x1).abs() <= es { return Some("e".into()); }
        }
        if fx >= x0 - es && fx <= x1 + es {
            if (fy - y0).abs() <= es { return Some("n".into()); }
            if (fy - y1).abs() <= es { return Some("s".into()); }
        }
        if fx >= x0 && fx <= x1 && fy >= y0 && fy <= y1 && c.rect != c.bounds {
            return Some("move".into());
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_canvas_press(&mut self, wx: i32, wy: i32, button: u8, shift: bool, ctrl: bool, alt: bool, text_eng: &mut TextEngine) {
        self.commit_spin_edit();
        if button == 2 || (button == 1 && self.space_held) {
            self.pan_drag = Some((wx, wy, self.view.ox, self.view.oy));
            return;
        }
        if button != 1 && button != 3 {
            return;
        }
        let right = button == 3;
        let (ix, iy) = self.view.win_to_img(wx as f32, wy as f32);
        let cw = self.canvas.w as i32;
        let ch = self.canvas.h as i32;
        let c1 = if right { self.cfg.color2 } else { self.cfg.color1 };
        let c2 = if right { self.cfg.color1 } else { self.cfg.color2 };

        // Helpful reminder when painting onto a hidden layer
        if !self.canvas.active_layer_visible()
            && !matches!(self.active_tool, ToolKind::Picker | ToolKind::Crop | ToolKind::Select | ToolKind::Free)
        {
            self.status_note = i18n::tr("Active layer is hidden — click its eye icon in Layers to show it.").into();
        }

        match self.active_tool {
            ToolKind::Pencil | ToolKind::Brush | ToolKind::Highlighter | ToolKind::Eraser => {
                let sz = self.cfg.opts.size_for(self.active_tool);
                self.canvas.begin_stroke(self.active_tool, ix, iy, sz, c1);
                self.title_dirty = true;
            }
            ToolKind::Fill => {
                let px = ix.floor() as i32;
                let py = iy.floor() as i32;
                if self.canvas.flood_fill(px, py, c1, self.cfg.opts.fill_tol) {
                    self.title_dirty = true;
                }
            }
            ToolKind::Picker => {
                let px = ix.floor() as i32;
                let py = iy.floor() as i32;
                if px >= 0 && py >= 0 && px < cw && py < ch {
                    let col = self.canvas.get_rgb(px, py);
                    if right {
                        self.cfg.color2 = col;
                    } else {
                        self.cfg.color1 = col;
                    }
                    let back = self.prev_tool;
                    self.set_tool(back, text_eng);
                }
            }
            ToolKind::Line | ToolKind::Arrow | ToolKind::Rect | ToolKind::Ellipse | ToolKind::Blur | ToolKind::Pixelate => {
                let pt = (ix.floor() + 0.5, iy.floor() + 0.5);
                self.shape_drag = Some(ShapeDrag {
                    tool: self.active_tool,
                    start: pt,
                    cur: pt,
                    c1,
                    c2,
                    shift,
                    alt,
                });
            }
            ToolKind::Text => {
                if right {
                    return;
                }
                if let Some(ref mut te) = self.text_edit {
                    let box_w = (te.text.len().max(6) as f32) * (self.cfg.opts.text_size as f32 * 0.65) + 16.0;
                    let box_h = ((te.text.matches('\n').count() + 1) as f32) * (self.cfg.opts.text_size as f32 * 1.3) + 12.0;
                    if ix >= te.x - 4.0 && ix <= te.x + box_w && iy >= te.y - 4.0 && iy <= te.y + box_h {
                        te.dragging = Some((ix, iy, te.x, te.y));
                        return;
                    }
                    self.commit_pending(text_eng);
                    return;
                }
                self.text_edit = Some(TextEditState {
                    x: ix.floor(),
                    y: (iy - self.cfg.opts.text_size as f32 * 0.5).floor(),
                    text: String::new(),
                    caret: 0,
                    color: self.cfg.color1,
                    dragging: None,
                });
                self.status_note = i18n::tr("Type the text. Click outside or press Ctrl+Enter to place it, Esc to drop.").into();
            }
            ToolKind::Select | ToolKind::Free => {
                if right {
                    return;
                }
                let inside = if let Some(ref fp) = self.select.floating {
                    ix >= fp.x as f32 && ix < (fp.x + fp.w as i32) as f32 && iy >= fp.y as f32 && iy < (fp.y + fp.h as i32) as f32
                } else if let Some(r) = self.select.rect {
                    ix >= r.x0 as f32 && ix < r.x1 as f32 && iy >= r.y0 as f32 && iy < r.y1 as f32
                } else {
                    false
                };
                if inside {
                    if self.select.floating.is_none() {
                        self.lift_selection(ctrl);
                    }
                    if let Some(ref fp) = self.select.floating {
                        self.select.drag_mode = Some(SelectDragMode::MoveFloat {
                            sx: ix,
                            sy: iy,
                            orig_x: fp.x,
                            orig_y: fp.y,
                        });
                    }
                    return;
                }
                self.commit_pending(text_eng);
                self.select.rect = None;
                self.select.free_pts.clear();
                self.select.lasso = None;
                if self.active_tool == ToolKind::Select {
                    self.select.drag_mode = Some(SelectDragMode::NewRect { sx: ix, sy: iy });
                } else {
                    self.select.free_pts.push((ix.clamp(0.0, cw as f32), iy.clamp(0.0, ch as f32)));
                    self.select.drag_mode = Some(SelectDragMode::NewFree);
                }
            }
            ToolKind::Crop => {
                if right {
                    return;
                }
                let handle = self.crop_hit_handle(wx, wy).unwrap_or_else(|| "new".into());
                if let Some(ref mut c) = self.crop {
                    c.drag_start_rect = c.rect;
                    c.drag_start_img = (ix, iy);
                    if handle != "move" && handle != "new" {
                        c.active_handle = handle.clone();
                    }
                    c.drag_handle = Some(handle);
                }
            }
        }
    }

    fn handle_canvas_motion(&mut self, wx: i32, wy: i32, shift: bool, ctrl: bool, alt: bool) -> bool {
        if let Some(drag) = self.sb_drag {
            match drag {
                PaintScrollDrag::CanvasH(grab) => {
                    if let Some(sb) = self.canvas_hsb {
                        let sx = sb.drag_scroll(wx, grab);
                        return self.view.set_scroll_x(sx, self.canvas.w, self.canvas.h, self.scale);
                    }
                }
                PaintScrollDrag::CanvasV(grab) => {
                    if let Some(sb) = self.canvas_vsb {
                        let sy = sb.drag_scroll(wy, grab);
                        return self.view.set_scroll_y(sy, self.canvas.w, self.canvas.h, self.scale);
                    }
                }
                PaintScrollDrag::Layers(grab) => {
                    if let Some(sb) = self.layers_sb {
                        let ns = sb.drag_scroll(wy, grab);
                        if ns != self.layers_scroll {
                            self.layers_scroll = ns;
                            return true;
                        }
                    }
                }
            }
            return false;
        }
        if let Some((sx, sy, ox0, oy0)) = self.pan_drag {
            self.view.ox = ox0 + (wx - sx) as f32;
            self.view.oy = oy0 + (wy - sy) as f32;
            self.view.clamp_offset(self.canvas.w, self.canvas.h, self.scale);
            return true;
        }
        if self.zoom_slider_drag {
            self.apply_zoom_slider_x(wx);
            return true;
        }
        if self.opacity_slider_drag {
            self.apply_opacity_slider_x(wx);
            return true;
        }
        if let Some(edge_mask) = self.canvas_resize_drag {
            let (ix, iy) = self.view.win_to_img(wx as f32, wy as f32);
            let nw = if (edge_mask & 1) != 0 { (ix.round() as i32).clamp(16, 16000) as u32 } else { self.canvas.w };
            let nh = if (edge_mask & 2) != 0 { (iy.round() as i32).clamp(16, 16000) as u32 } else { self.canvas.h };
            self.canvas_resize_preview = Some((nw, nh));
            return true;
        }

        let (ix, iy) = self.view.win_to_img(wx as f32, wy as f32);
        let cw = self.canvas.w as i32;
        let ch = self.canvas.h as i32;

        if self.canvas.active_stroke.is_some() {
            self.canvas.continue_stroke(ix, iy, shift);
            return true;
        }
        if let Some(ref mut sd) = self.shape_drag {
            sd.cur = (ix.floor() + 0.5, iy.floor() + 0.5);
            sd.shift = shift;
            sd.alt = alt;
            return true;
        }
        if let Some(ref mut te) = self.text_edit {
            if let Some((sx, sy, ox, oy)) = te.dragging {
                te.x = ox + (ix - sx).round();
                te.y = oy + (iy - sy).round();
                return true;
            }
        }
        if let Some(ref mode) = self.select.drag_mode.clone() {
            match *mode {
                SelectDragMode::NewRect { sx, sy } => {
                    let ax = sx.round() as i32;
                    let ay = sy.round() as i32;
                    let mut bx = ix.round() as i32;
                    let mut by = iy.round() as i32;
                    if shift {
                        let s = (bx - ax).abs().max((by - ay).abs());
                        bx = ax + if bx >= ax { s } else { -s };
                        by = ay + if by >= ay { s } else { -s };
                    }
                    let r = IRect::new(ax.min(bx), ay.min(by), ax.max(bx), ay.max(by)).clamp(cw, ch);
                    self.select.rect = if r.is_empty() { None } else { Some(r) };
                    return true;
                }
                SelectDragMode::NewFree => {
                    let q = (ix.clamp(0.0, cw as f32), iy.clamp(0.0, ch as f32));
                    self.select.free_pts.push(q);
                    return true;
                }
                SelectDragMode::MoveFloat { sx, sy, orig_x, orig_y } => {
                    if let Some(ref mut fp) = self.select.floating {
                        fp.x = orig_x + (ix - sx).round() as i32;
                        fp.y = orig_y + (iy - sy).round() as i32;
                        self.select.rect = Some(fp.bounds_rect());
                    }
                    return true;
                }
            }
        }
        if let Some(ref mut c) = self.crop {
            if let Some(ref handle) = c.drag_handle.clone() {
                let b = c.bounds;
                let mut r = c.drag_start_rect;
                let dx = (ix - c.drag_start_img.0).round() as i32;
                let dy = (iy - c.drag_start_img.1).round() as i32;
                let snap_tol = if self.cfg.opts.crop_snap && !ctrl {
                    (8.0 * self.scale / self.view.zoom).round() as i32
                } else {
                    0
                };
                c.snapped_x = None;
                c.snapped_y = None;
                let snap_val = |v: i32, lo: i32, hi: i32, snapped: &mut Option<i32>| -> i32 {
                    if snap_tol > 0 {
                        if (v - lo).abs() <= snap_tol { *snapped = Some(lo); return lo; }
                        if (v - hi).abs() <= snap_tol { *snapped = Some(hi); return hi; }
                    }
                    v.clamp(lo, hi)
                };
                if handle == "new" {
                    if (ix - c.drag_start_img.0).abs().max((iy - c.drag_start_img.1).abs()) < 2.0 {
                        return false;
                    }
                    let ax = (c.drag_start_img.0.round() as i32).clamp(b.x0, b.x1);
                    let ay = (c.drag_start_img.1.round() as i32).clamp(b.y0, b.y1);
                    let bx = snap_val(ix.round() as i32, b.x0, b.x1, &mut c.snapped_x);
                    let by = snap_val(iy.round() as i32, b.y0, b.y1, &mut c.snapped_y);
                    r = IRect::new(
                        ax.min(bx),
                        ay.min(by),
                        ax.max(bx).max(ax.min(bx) + 1),
                        ay.max(by).max(ay.min(by) + 1),
                    )
                    .clamp_to_rect(b);
                } else if handle == "move" {
                    let rw = r.width();
                    let rh = r.height();
                    let nx0 = (r.x0 + dx).clamp(b.x0, (b.x1 - rw).max(b.x0));
                    let ny0 = (r.y0 + dy).clamp(b.y0, (b.y1 - rh).max(b.y0));
                    r = IRect::new(nx0, ny0, nx0 + rw, ny0 + rh);
                } else {
                    if handle.contains('w') { r.x0 = snap_val(r.x0 + dx, b.x0, r.x1 - 1, &mut c.snapped_x); }
                    if handle.contains('e') { r.x1 = snap_val(r.x1 + dx, r.x0 + 1, b.x1, &mut c.snapped_x); }
                    if handle.contains('n') { r.y0 = snap_val(r.y0 + dy, b.y0, r.y1 - 1, &mut c.snapped_y); }
                    if handle.contains('s') { r.y1 = snap_val(r.y1 + dy, r.y0 + 1, b.y1, &mut c.snapped_y); }
                }
                c.rect = r;
                return true;
            }
        }
        false
    }

    fn handle_release(&mut self) -> bool {
        let mut changed = false;
        if self.sb_drag.take().is_some() {
            changed = true;
        }
        if self.pan_drag.take().is_some() {
            changed = true;
        }
        if self.zoom_slider_drag {
            self.zoom_slider_drag = false;
            changed = true;
        }
        if self.opacity_slider_drag {
            self.opacity_slider_drag = false;
            changed = true;
        }
        if self.canvas_resize_drag.take().is_some() {
            if let Some((nw, nh)) = self.canvas_resize_preview.take() {
                self.canvas.resize_canvas(nw, nh, self.cfg.color2);
                self.view.clamp_offset(self.canvas.w, self.canvas.h, self.scale);
                self.title_dirty = true;
            }
            changed = true;
        }
        if self.canvas.active_stroke.is_some() {
            self.canvas.commit_stroke();
            self.title_dirty = true;
            changed = true;
        }
        if let Some(sd) = self.shape_drag.take() {
            let (a, b) = resolve_shape_endpoints(&sd);
            if ((b.0 - a.0).abs() + (b.1 - a.1).abs()) >= 1.0 {
                match sd.tool {
                    ToolKind::Blur => {
                        let r = IRect::new(
                            a.0.min(b.0).floor() as i32,
                            a.1.min(b.1).floor() as i32,
                            a.0.max(b.0).ceil() as i32,
                            a.1.max(b.1).ceil() as i32,
                        );
                        self.canvas.apply_blur(r, self.cfg.opts.blur_size);
                    }
                    ToolKind::Pixelate => {
                        let r = IRect::new(
                            a.0.min(b.0).floor() as i32,
                            a.1.min(b.1).floor() as i32,
                            a.0.max(b.0).ceil() as i32,
                            a.1.max(b.1).ceil() as i32,
                        );
                        self.canvas.apply_pixelate(r, self.cfg.opts.pixelate_size);
                    }
                    _ => {
                        self.canvas.commit_shape(
                            sd.tool,
                            a,
                            b,
                            self.cfg.opts.size_for(sd.tool),
                            sd.c1,
                            sd.c2,
                            self.cfg.opts.shape_mode_for(sd.tool),
                            self.cfg.opts.smooth_for(sd.tool),
                        );
                    }
                }
                self.title_dirty = true;
            }
            changed = true;
        }
        if let Some(ref mut te) = self.text_edit {
            if te.dragging.take().is_some() {
                changed = true;
            }
        }
        if let Some(mode) = self.select.drag_mode.take() {
            if matches!(mode, SelectDragMode::NewFree) && self.select.free_pts.len() >= 3 {
                let mut min_x = f32::INFINITY;
                let mut max_x = f32::NEG_INFINITY;
                let mut min_y = f32::INFINITY;
                let mut max_y = f32::NEG_INFINITY;
                for &(x, y) in &self.select.free_pts {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
                let r = IRect::new(min_x.floor() as i32, min_y.floor() as i32, max_x.ceil() as i32, max_y.ceil() as i32)
                    .clamp(self.canvas.w as i32, self.canvas.h as i32);
                let pts = std::mem::take(&mut self.select.free_pts);
                let mask = crate::canvas::polygon_mask(&pts, r);
                if r.is_empty() || !mask.contains(&true) {
                    self.select.rect = None;
                    self.select.lasso = None;
                } else {
                    self.select.rect = Some(r);
                    self.select.lasso = Some(LassoShape { rect: r, mask, pts });
                }
            }
            changed = true;
        }
        if let Some(ref mut c) = self.crop {
            if c.drag_handle.take().is_some() {
                c.snapped_x = None;
                c.snapped_y = None;
                if c.drag_start_rect != c.rect {
                    c.hist.push(c.drag_start_rect);
                    c.fut.clear();
                }
                changed = true;
            }
        }
        changed
    }

    /// Release active drags/strokes and close open dropdowns on real focus loss (`NotifyMode::NORMAL`),
    /// ignoring transient global-hotkey grabs (`NotifyMode::GRAB` / `UNGRAB`).
    fn handle_focus_out(&mut self, mode: NotifyMode) -> bool {
        if mode != NotifyMode::NORMAL {
            return false;
        }
        self.space_held = false;
        let menu_cleared = self.open_menu.take().is_some();
        let hover_cleared = self.menu_hover_idx.take().is_some();
        let mut need = menu_cleared || hover_cleared;
        self.menu_armed = None;
        self.menu_press = None;
        self.modal_armed = None;
        if self.handle_release() {
            need = true;
        }
        need
    }

    fn apply_shot_demo(&mut self, demo: &str, win_w: i32, win_h: i32) {
        match demo {
            "layers" => {
                // Demo: Background with warm red stroke behind a semi-transparent blue card on Layer 1
                self.canvas.commit_shape(
                    ToolKind::Rect,
                    (180.0, 220.0),
                    (780.0, 340.0),
                    4,
                    (220, 40, 40),
                    (240, 80, 60),
                    crate::theme::ShapeMode::Both,
                    false,
                );
                self.canvas.add_layer(Some("Pasted Image".into()));
                self.canvas.commit_shape(
                    ToolKind::Rect,
                    (360.0, 140.0),
                    (660.0, 440.0),
                    4,
                    (0, 120, 215),
                    (32, 148, 245),
                    crate::theme::ShapeMode::Both,
                    false,
                );
                self.canvas.set_layer_opacity(1, 210);
                self.canvas.add_layer(Some("Highlights".into()));
                self.canvas.commit_shape(
                    ToolKind::Arrow,
                    (220.0, 480.0),
                    (500.0, 290.0),
                    6,
                    (255, 200, 0),
                    (255, 255, 255),
                    crate::theme::ShapeMode::Outline,
                    true,
                );
                self.canvas.set_active_layer(1);
                self.ensure_layers_panel_open(win_w, win_h);
                self.hover_action = Some(HitAction::Tool(ToolKind::Brush));
                self.status_note = i18n::tr("Multi-layer stack active — draw behind or in front of any layer.").into();
            }
            "crop-pasted" => {
                // Demo: 1600x900 canvas with background art + 420x300 pasted image actively being cropped independently!
                self.canvas.commit_shape(
                    ToolKind::Rect,
                    (80.0, 80.0),
                    (1520.0, 820.0),
                    4,
                    (180, 185, 195),
                    (245, 247, 250),
                    crate::theme::ShapeMode::Both,
                    false,
                );
                let pw = 420u32;
                let ph = 300u32;
                let mut prgba = vec![255u8; (pw as usize) * (ph as usize) * 4];
                for y in 0..ph {
                    for x in 0..pw {
                        let i = ((y * pw + x) * 4) as usize;
                        let border = x < 45 || x >= pw - 45 || y < 40 || y >= ph - 40;
                        if border {
                            prgba[i] = 48;
                            prgba[i + 1] = 52;
                            prgba[i + 2] = 62;
                            prgba[i + 3] = 255;
                        } else {
                            prgba[i] = 25;
                            prgba[i + 1] = 155;
                            prgba[i + 2] = 240;
                            prgba[i + 3] = 255;
                        }
                    }
                }
                let snap = self.canvas.snapshot();
                self.select.floating = Some(FloatingPiece {
                    x: 420,
                    y: 220,
                    w: pw,
                    h: ph,
                    rgba: prgba,
                    before_snapshot: snap,
                    label: "Paste".into(),
                    is_pasted: true,
                });
                self.active_tool = ToolKind::Crop;
                self.activate_crop();
                if let Some(ref mut c) = self.crop {
                    c.rect = IRect::new(420 + 45, 220 + 40, 420 + pw as i32 - 45, 220 + ph as i32 - 40);
                }
                self.hover_action = Some(HitAction::Tool(ToolKind::Crop));
            }
            "about" => {
                self.modal = Some(ActiveModal::About { scroll: 0 });
            }
            "shortcuts" => {
                self.modal = Some(ActiveModal::Shortcuts { scroll: 0 });
            }
            "hover-tool" => {
                self.hover_action = Some(HitAction::Tool(ToolKind::Blur));
            }
            _ => {}
        }
    }
}

fn query_outer_window_geometry(conn: &RustConnection, win: Window, root: Window) -> Option<(i32, i32, u32, u32)> {
    let geom = conn.get_geometry(win).ok()?.reply().ok()?;
    let tr = conn.translate_coordinates(win, root, 0, 0).ok()?.reply().ok()?;
    let (mut fl, mut ft) = (0i32, 0i32);
    if let Ok(c) = conn.intern_atom(false, b"_NET_FRAME_EXTENTS") {
        if let Ok(r) = c.reply() {
            if let Ok(pc) = conn.get_property(false, win, r.atom, AtomEnum::CARDINAL, 0, 4) {
                if let Ok(pr) = pc.reply() {
                    if let Some(mut vals) = pr.value32() {
                        fl = vals.next().unwrap_or(0) as i32;
                        let _fr = vals.next().unwrap_or(0);
                        ft = vals.next().unwrap_or(0) as i32;
                    }
                }
            }
        }
    }
    Some((tr.dst_x as i32 - fl, tr.dst_y as i32 - ft, geom.width as u32, geom.height as u32))
}

#[allow(clippy::too_many_arguments)]
fn set_wm_normal_hints(
    conn: &RustConnection,
    win: Window,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    has_pos: bool,
    scale: f32,
) {
    // ICCCM WM_SIZE_HINTS: 18 x 32-bit fields
    // flags: USPosition=1, USSize=2, PPosition=4, PSize=8, PMinSize=16
    let flags: u32 = if has_pos { 1 | 2 | 4 | 8 | 16 } else { 2 | 8 | 16 };
    let mut hints = [0u32; 18];
    hints[0] = flags;
    hints[1] = x as u32;
    hints[2] = y as u32;
    hints[3] = w;
    hints[4] = h;
    hints[5] = ((320.0 * scale).round() as u32).clamp(320, w.max(320));
    hints[6] = ((240.0 * scale).round() as u32).clamp(240, h.max(240));
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    );
}

fn auto_save_path() -> PathBuf {
    let dir = env::var("NFUA_PAINT_SAVE_DIR")
        .or_else(|_| env::var("SNIP_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".into()))
                .join("Desktop")
                .join("Screenshots")
        });
    let _ = fs::create_dir_all(&dir);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut n = 0u32;
    loop {
        let name = if n == 0 { format!("Paint_{secs}.png") } else { format!("Paint_{secs}_{n}.png") };
        let p = dir.join(name);
        if !p.exists() {
            return p;
        }
        n += 1;
    }
}

fn save_target_needs_dialog(current_path: Option<&Path>, ask_dialog: bool) -> bool {
    ask_dialog || current_path.is_some_and(requires_save_as)
}

fn run_file_dialog(save: bool) -> Option<PathBuf> {
    let mut args = vec!["--file-selection"];
    if save {
        args.push("--save");
        args.push("--confirm-overwrite");
        args.push("--filename=Untitled.png");
    }
    let out = Command::new("zenity").args(&args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(PathBuf::from(s)) }
}

/// Printable character a key press types into a text field: the active XKB group (Ukrainian),
/// AltGr levels and Caps Lock through the shared keymap. Ctrl / Alt chords type nothing.
fn typed_text_char(keys: &xkb::CoreKeymap, level3_mask: u16, keycode: u8, state: u16, chord: bool) -> Option<char> {
    if chord {
        return None;
    }
    xkb::keysym_to_char(keys.lookup_with_level3(keycode, state, level3_mask)).filter(|c| !c.is_control())
}

/// `caret` moved down to the nearest UTF-8 char boundary (and into `0..=len`).
fn snap_char_boundary(s: &str, caret: usize) -> usize {
    let mut c = caret.min(s.len());
    while c > 0 && !s.is_char_boundary(c) {
        c -= 1;
    }
    c
}

fn prev_char_boundary(s: &str, caret: usize) -> usize {
    let c = snap_char_boundary(s, caret);
    s[..c].char_indices().next_back().map(|(i, _)| i).unwrap_or(0)
}

fn next_char_boundary(s: &str, caret: usize) -> usize {
    let c = snap_char_boundary(s, caret);
    s[c..].chars().next().map(|ch| c + ch.len_utf8()).unwrap_or(c)
}

/// Backspace: removes the whole character before the caret (multi-byte safe).
fn text_backspace(s: &mut String, caret: &mut usize) {
    let c = snap_char_boundary(s, *caret);
    let p = prev_char_boundary(s, c);
    s.replace_range(p..c, "");
    *caret = p;
}

/// Delete: removes the whole character after the caret (multi-byte safe).
fn text_delete(s: &mut String, caret: &mut usize) {
    let c = snap_char_boundary(s, *caret);
    let n = next_char_boundary(s, c);
    s.replace_range(c..n, "");
    *caret = c;
}

/// Idle wait between X11 events. Paint has no timers or animations, so this only bounds
/// the SIGTERM race window; it used to be a 25 ms busy poll (40 wakeups/s while idle).
const IDLE_POLL_MS: i32 = 5_000;

fn run_paint(opts: LaunchOpts) -> i32 {
    let mut locale_sig = i18n::reload_active_locale();
    let mut locale_watch = FileWatcher::new(&[i18n::locale_file()]).ok();
    let t0 = Instant::now();
    shm_surface::configure_glibc_allocator();
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as usize as libc::sighandler_t);
    }

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-paint-rs: X11 error: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;
    let cfg_peek = PaintConfig::load(&config_path());
    let pos_scale = detect_scale_strict(Some(&conn), screen_num);
    let saved_centre = cfg_peek.geometry.map(|[gx, gy, gw, gh]| {
        (
            ((gx + gw / 2) as f32 * pos_scale).round() as i32,
            ((gy + gh / 2) as f32 * pos_scale).round() as i32,
        )
    });
    let mut scale = WindowScale::guess(&conn, screen_num, saved_centre);
    let mut pkeys = PhysicalKeys::from_connection(&conn);
    // XKB-aware connection: the active layout group arrives in key states, and keymap
    // changes (layout switch / setxkbmap) arrive as XKB notify events.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut text_keys = xkb::CoreKeymap::from_connection(&conn);
    let mut level3 = xkb::level3_mask(&conn, &text_keys);

    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("nfua-paint-rs: TextEngine init failed");
            return 1;
        }
    };
    text.set_mode(match shell_theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });

    // Restore saved outer window (x, y, w, h) unless --geometry override is passed
    let (init_x, init_y, log_w, log_h, has_saved_pos) = if let Some((gw, gh)) = opts.geometry_override {
        (40, 40, gw, gh, false)
    } else if let Some([gx, gy, gw, gh]) = cfg_peek.geometry {
        let lw = gw.clamp(640, 3840);
        let lh = gh.clamp(420, 2160);
        let px_w = ((lw as f32) * scale).round().min(scr_w as f32) as i32;
        let px_h = ((lh as f32) * scale).round().min(scr_h as f32) as i32;
        let px_x = ((gx as f32) * scale).round() as i32;
        let px_y = ((gy as f32) * scale).round() as i32;
        (
            px_x.clamp(0, (scr_w - px_w).max(0)),
            px_y.clamp(0, (scr_h - px_h).max(0)),
            lw,
            lh,
            true,
        )
    } else {
        (40, 40, DEFAULT_WIN_W, DEFAULT_WIN_H, false)
    };
    let mut pw = ((log_w as f32) * scale).round().min(scr_w as f32) as u32;
    let mut ph = ((log_h as f32) * scale).round().min(scr_h as f32) as u32;
    pw = pw.max(640);
    ph = ph.max(420);

    let (win, gc) = match (conn.generate_id(), conn.generate_id()) {
        (Ok(w), Ok(g)) => (w, g),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("nfua-paint-rs: X11 id allocation failed: {e}");
            return 1;
        }
    };
    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .event_mask(
            EventMask::EXPOSURE
                | EventMask::STRUCTURE_NOTIFY
                | EventMask::KEY_PRESS
                | EventMask::KEY_RELEASE
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::LEAVE_WINDOW
                | EventMask::FOCUS_CHANGE,
        );
    let _ = conn.create_window(
        screen.root_depth,
        win,
        root,
        init_x as i16,
        init_y as i16,
        pw as u16,
        ph as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &aux,
    );
    let _ = conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0));
    let mut win_scale = WindowScale::attach(&conn, root, win, scale);
    nfua_common_rs::window_geom::set_wm_class(&conn, win, "nfua-paint", "nfua-paint");
    nfua_common_rs::window_icon::set_window_icon(&conn, win, "nfua-paint");
    set_wm_normal_hints(&conn, win, init_x, init_y, pw, ph, has_saved_pos, scale);

    let wm_protocols = conn.intern_atom(false, b"WM_PROTOCOLS").ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
    let wm_delete = conn.intern_atom(false, b"WM_DELETE_WINDOW").ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
    let net_wm_name = conn.intern_atom(false, b"_NET_WM_NAME").ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
    let utf8_string = conn.intern_atom(false, b"UTF8_STRING").ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
    let net_wm_state = conn.intern_atom(false, b"_NET_WM_STATE").ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
    let net_wm_state_fullscreen = conn.intern_atom(false, b"_NET_WM_STATE_FULLSCREEN").ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
    if let (Some(wp), Some(wd)) = (wm_protocols, wm_delete) {
        let _ = conn.change_property32(PropMode::REPLACE, win, wp, AtomEnum::ATOM, &[wd]);
    }
    let mut xdnd = XdndTarget::new(&conn).ok();
    if let Some(ref xd) = xdnd {
        let _ = xd.advertise(&conn, win);
    }

    let mut app = AppState::new(&opts, scale, pw as i32, ph as i32);
    if let Some(ref demo) = opts.shot_demo {
        app.apply_shot_demo(demo, pw as i32, ph as i32);
    }
    let init_title = app.window_title();
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        init_title.as_bytes(),
    );
    if let (Some(nwn), Some(u8a)) = (net_wm_name, utf8_string) {
        let _ = conn.change_property8(PropMode::REPLACE, win, nwn, u8a, init_title.as_bytes());
    }

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, pw, ph);

    let do_render = |surf: &mut ShmSurface, text: &mut TextEngine, app: &AppState| {
        render_frame(
            surf,
            text,
            &RenderState {
                pal: &app.pal,
                scale: app.scale,
                cfg: &app.cfg,
                canvas: &app.canvas,
                view: &app.view,
                active_tool: app.active_tool,
                hover_action: app.hover_action.as_ref(),
                pressed_action: app.modal_armed.as_ref(),
                cursor_win: app.cursor_win,
                cursor_img: app.cursor_img,
                status_note: &app.status_note,
                open_menu: app.open_menu.as_ref(),
                menu_hover_idx: app.menu_hover_idx,
                shape_drag: app.shape_drag.as_ref(),
                text_edit: app.text_edit.as_ref(),
                crop: app.crop.as_ref(),
                select: &app.select,
                modal: app.modal.as_ref(),
                spin_editing: app.spin_editing.as_deref(),
                canvas_resize_preview: app.canvas_resize_preview,
                layers_panel_open: app.layers_panel_open,
                layers_scroll: app.layers_scroll,
                sb_drag: app.sb_drag,
            },
        )
    };

    let mut layout = do_render(&mut surf, &mut text, &app);
    app.zoom_slider_rect = layout.zoom_slider_rect;
    app.opacity_slider_rect = layout.opacity_slider_rect;
    app.layers_panel_rect = layout.layers_panel_rect;
    app.layers_sb = layout.layers_sb;
    app.canvas_hsb = layout.canvas_hsb;
    app.canvas_vsb = layout.canvas_vsb;

    let _ = conn.map_window(win);
    if has_saved_pos {
        let _ = conn.configure_window(win, &ConfigureWindowAux::new().x(init_x).y(init_y));
    }
    let _ = surf.present(&conn, win, gc, screen.root_depth);
    let _ = conn.flush();
    let open_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;

    if let Ok(ready_path) = env::var("NFUA_PAINT_READY_FILE") {
        if !ready_path.is_empty() {
            let _ = fs::write(&ready_path, format!("{open_ms:.2}\n"));
        }
    }

    if let Some(ref sp) = opts.shot_path {
        let _ = surf.save_png(sp);
        println!(
            "{}",
            json!({
                "open_ms": open_ms,
                "canvas": [app.canvas.w, app.canvas.h],
                "window": [pw, ph],
                "scale": scale,
                "shot": sp,
            })
        );
        surf.release(&conn);
        return 0;
    }

    register_pid();
    let mut last_outer_geom: Option<[i32; 4]> = query_outer_window_geometry(&conn, win, root).map(|(ox, oy, gw, gh)| {
        [
            (ox as f32 / scale).round() as i32,
            (oy as f32 / scale).round() as i32,
            (gw as f32 / scale).round() as i32,
            (gh as f32 / scale).round() as i32,
        ]
    });
    let xfd = conn.stream().as_raw_fd();
    let mut last_present = Instant::now();
    let frame_min = Duration::from_micros(6_000);
    // An event x11rb already read into its buffer (while waiting for a reply) never wakes
    // poll() on the socket, so it is pulled out before sleeping and handled first next turn.
    let mut carried_event: Option<Event> = None;

    while app.running && !STOP.load(Ordering::SeqCst) {
        let mut need = false;
        let prev_cursor_win = app.cursor_win;
        let mut pending_hover: Option<(i32, i32)> = None;
        let mut pending_drag_motion: Option<(i32, i32, bool, bool, bool)> = None;

        loop {
            let ev = match carried_event.take() {
                Some(ev) => ev,
                None => match conn.poll_for_event() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(e) => {
                        // X server gone: leave the loop instead of spinning on a dead socket.
                        eprintln!("nfua-paint-rs: X11 connection lost: {e}");
                        app.running = false;
                        break;
                    }
                },
            };
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                scale = ch.new;
                app.apply_scale_change(scale, pw as i32, ph as i32);
                set_wm_normal_hints(&conn, win, init_x, init_y, pw, ph, false, scale);
                need = true;
            }
            match ev {
                Event::MappingNotify(m) if m.request != Mapping::POINTER => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    text_keys = xkb::CoreKeymap::from_connection(&conn);
                    level3 = xkb::level3_mask(&conn, &text_keys);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    text_keys = xkb::CoreKeymap::from_connection(&conn);
                    level3 = xkb::level3_mask(&conn, &text_keys);
                }
                Event::Expose(ex) => {
                    if ex.count == 0 {
                        need = true;
                    }
                }
                Event::ConfigureNotify(cn) => {
                    let nw = (cn.width as u32).max(320);
                    let nh = (cn.height as u32).max(240);
                    if let Some((ox, oy, gw, gh)) = query_outer_window_geometry(&conn, win, root) {
                        last_outer_geom = Some([
                            (ox as f32 / scale).round() as i32,
                            (oy as f32 / scale).round() as i32,
                            (gw as f32 / scale).round() as i32,
                            (gh as f32 / scale).round() as i32,
                        ]);
                    }
                    if nw != pw || nh != ph {
                        pw = nw;
                        ph = nh;
                        surf.ensure_size(&conn, pw, ph);
                        app.view.update_bounds(pw as i32, ph as i32, app.scale, app.cfg.statusbar, app.layers_panel_open);
                        if app.view.fit_mode {
                            app.view.fit_or_actual(app.canvas.w, app.canvas.h, app.scale, Some(1.0));
                        } else {
                            app.view.clamp_offset(app.canvas.w, app.canvas.h, app.scale);
                        }
                        need = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    let is_del = wm_delete.is_some_and(|wd| cm.data.as_data32()[0] == wd)
                        && wm_protocols.is_some_and(|wp| cm.type_ == wp);
                    if is_del {
                        app.request_destructive(PendingAction::Exit, &mut text);
                        need = true;
                    } else if let Some(ref mut xd) = xdnd {
                        let _ = xd.handle_client_message(&conn, win, &cm);
                    }
                }
                Event::SelectionNotify(sn) => {
                    if let Some(ref mut xd) = xdnd {
                        if let Some(paths) = xd.handle_selection_notify(&conn, win, &sn) {
                            if let Some(first) = paths.into_iter().find(|p| p.is_file()) {
                                app.pending_open_path = Some(first);
                                app.request_destructive(PendingAction::OpenDropped, &mut text);
                                need = true;
                            }
                        }
                    }
                }
                Event::FocusOut(fo) if fo.mode == NotifyMode::NORMAL => {
                    if app.handle_focus_out(fo.mode) {
                        need = true;
                    }
                }
                Event::LeaveNotify(_) => {
                    if app.cursor_img.is_some() || app.hover_action.is_some() {
                        app.cursor_win = None;
                        app.cursor_img = None;
                        app.hover_action = None;
                        need = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    let shift = bp.state.contains(KeyButMask::SHIFT);
                    let ctrl = bp.state.contains(KeyButMask::CONTROL);
                    let alt = bp.state.contains(KeyButMask::MOD1);

                    // Mouse wheel (4=up, 5=down, 6=left, 7=right) with strict 45ms + X11-time coalescing!
                    if matches!(bp.detail, 4..=7) {
                        let now = Instant::now();
                        let dir = if bp.detail == 4 || bp.detail == 6 { 1 } else { -1 };
                        let horiz = bp.detail == 6 || bp.detail == 7;

                        // Content scrolls on every event (small step); only discrete steps
                        // (zoom, brush size) are coalesced.
                        let scroll_step = (WHEEL_SCROLL_STEP * app.scale).round() as i32;
                        if let Some(ref mut modal) = app.modal {
                            match modal {
                                ActiveModal::Shortcuts { scroll } | ActiveModal::About { scroll } => {
                                    *scroll = (*scroll - dir * scroll_step).max(0);
                                    need = true;
                                }
                                _ => {}
                            }
                            continue;
                        }

                        // Scroll over Layers panel
                        let (lpx, lpy, lpw, lph) = app.layers_panel_rect;
                        if app.layers_panel_open && px >= lpx && px < lpx + lpw && py >= lpy && py < lpy + lph {
                            let max_s = app.layers_sb.map(|sb| sb.max_scroll).unwrap_or(0);
                            let ns = (app.layers_scroll - dir * scroll_step).clamp(0, max_s);
                            if ns != app.layers_scroll {
                                app.layers_scroll = ns;
                                need = true;
                            }
                            continue;
                        }

                        let over_spin = layout.hits.iter().rev().any(|h| h.action == HitAction::SpinSize && h.contains(px, py));
                        if !horiz && (over_spin || (shift && app.active_tool.has_size())) {
                            if app.wheel.accept(now, bp.time, dir, WheelKind::Size) {
                                let cur = app.cfg.opts.size_for(app.active_tool);
                                let step = ((cur as f32 * 0.15).round() as i32).max(1);
                                app.cfg.opts.set_size_for(app.active_tool, cur + dir * step);
                                app.status_note = format!(
                                    "{} {}: {} {}",
                                    app.active_tool.label(),
                                    i18n::tr("Size").to_lowercase(),
                                    app.cfg.opts.size_for(app.active_tool),
                                    i18n::tr("px")
                                );
                                need = true;
                            }
                        } else if app.view.contains_win(px, py) {
                            if horiz || shift {
                                // 3 events per notch x 40 px = smooth horizontal pan without lost notches
                                app.view.pan_by(dir as f32 * 40.0 * app.scale, 0.0, app.canvas.w, app.canvas.h, app.scale);
                                need = true;
                            } else if ctrl {
                                // 3 events per notch x 40 px = the same 120 px per notch, without lost notches
                                app.view.pan_by(0.0, dir as f32 * 40.0 * app.scale, app.canvas.w, app.canvas.h, app.scale);
                                need = true;
                            } else if app.wheel.accept(now, bp.time, dir, WheelKind::Zoom) {
                                app.view.zoom_step(dir, Some((px as f32, py as f32)), app.canvas.w, app.canvas.h, app.scale);
                                need = true;
                            }
                        }
                        continue;
                    }

                    app.menu_armed = None;
                    app.menu_press = Some((bp.detail, app.open_menu.as_ref().map(menu_key)));

                    // Search hits in reverse order (topmost overlays first)
                    let mut matched: Option<(HitAction, i32, i32, i32, i32)> = None;
                    for hb in layout.hits.iter().rev() {
                        if hb.contains(px, py) {
                            matched = Some((hb.action.clone(), hb.x, hb.y, hb.w, hb.h));
                            break;
                        }
                    }

                    // Modal click handling: buttons, toggles and swatches arm on the left press
                    // and run on the mouse-up over the same control (dragging off cancels);
                    // text fields take focus on the press.
                    if app.modal.is_some() {
                        app.modal_armed = None;
                        match matched {
                            Some((act, ..)) if is_modal_control(&act) => {
                                if bp.detail == 1 {
                                    if modal_control_acts_on_press(&act) {
                                        need |= app.activate_modal_hit(act, &mut text);
                                    } else {
                                        app.modal_armed = Some(act);
                                        need = true;
                                    }
                                }
                            }
                            _ => {
                                if !matches!(
                                    app.modal,
                                    Some(
                                        ActiveModal::UnsavedConfirm { .. }
                                            | ActiveModal::Resize(_)
                                            | ActiveModal::CanvasSize(_)
                                            | ActiveModal::Quality(_)
                                    )
                                ) {
                                    app.modal = None;
                                    need = true;
                                }
                            }
                        }
                        continue;
                    }

                    // Open dropdown menu handling
                    if app.open_menu.is_some() {
                        if let Some((HitAction::MenuItem(id), ..)) = matched {
                            // Mouse-down only arms the item; it runs on ButtonRelease.
                            app.menu_armed = Some(id);
                            need = true;
                            continue;
                        }
                        if let Some((HitAction::MenuTitle(idx), hx, hy, _hw, hh)) = matched {
                            let same = app.open_menu.as_ref().and_then(|m| m.menu_index) == Some(idx);
                            if same {
                                app.open_menu = None;
                            } else {
                                app.open_menu = Some(OpenMenu {
                                    anchor_x: hx,
                                    anchor_y: hy + hh,
                                    menu_index: Some(idx),
                                    items: build_menubar_dropdown(idx, &app.canvas, &app.cfg, app.active_tool, app.layers_panel_open, app.is_fullscreen),
                                });
                            }
                            app.menu_hover_idx = None;
                            need = true;
                            continue;
                        }
                        app.open_menu = None;
                        app.menu_hover_idx = None;
                        need = true;
                        continue;
                    }

                    // Interactive scrollbars (Layers panel + Canvas H/V) take priority over canvas drawing
                    if bp.detail == 1 {
                        if app.layers_panel_open {
                            if let Some(sb) = app.layers_sb {
                                if let Some((grab, jumped)) = sb.on_press(px, py) {
                                    app.sb_drag = Some(PaintScrollDrag::Layers(grab));
                                    if let Some(ns) = jumped {
                                        app.layers_scroll = ns;
                                    }
                                    need = true;
                                    continue;
                                }
                            }
                        }
                        if let Some(sb) = app.canvas_vsb {
                            if let Some((grab, jumped)) = sb.on_press(px, py) {
                                app.sb_drag = Some(PaintScrollDrag::CanvasV(grab));
                                if let Some(sy) = jumped {
                                    app.view.set_scroll_y(sy, app.canvas.w, app.canvas.h, app.scale);
                                }
                                need = true;
                                continue;
                            }
                        }
                        if let Some(sb) = app.canvas_hsb {
                            if let Some((grab, jumped)) = sb.on_press(px, py) {
                                app.sb_drag = Some(PaintScrollDrag::CanvasH(grab));
                                if let Some(sx) = jumped {
                                    app.view.set_scroll_x(sx, app.canvas.w, app.canvas.h, app.scale);
                                }
                                need = true;
                                continue;
                            }
                        }
                    }

                    if let Some((act, hx, hy, _hw, hh)) = matched {
                        if act != HitAction::SpinSize {
                            app.commit_spin_edit();
                        }
                        match act {
                            HitAction::MenuTitle(idx) => {
                                app.open_menu = Some(OpenMenu {
                                    anchor_x: hx,
                                    anchor_y: hy + hh,
                                    menu_index: Some(idx),
                                    items: build_menubar_dropdown(idx, &app.canvas, &app.cfg, app.active_tool, app.layers_panel_open, app.is_fullscreen),
                                });
                                app.menu_hover_idx = None;
                            }
                            HitAction::MenuItem(id) => app.run_menu_action(&id, &mut text, pw as i32, ph as i32),
                            HitAction::Undo => app.do_undo(),
                            HitAction::Redo => app.do_redo(&mut text),
                            HitAction::RotateMenu => {
                                app.open_menu = Some(OpenMenu {
                                    anchor_x: hx,
                                    anchor_y: hy + hh,
                                    menu_index: None,
                                    items: build_rotate_dropdown(),
                                });
                            }
                            HitAction::ResizeQuick => {
                                app.open_menu = Some(OpenMenu {
                                    anchor_x: hx,
                                    anchor_y: hy + hh,
                                    menu_index: None,
                                    items: vec![
                                        ui::DropdownEntry::act("resize_skew", i18n::tr("Resize and skew..."), "Ctrl+W"),
                                        ui::DropdownEntry::act("canvas_size", i18n::tr("Canvas size..."), "Ctrl+Shift+W"),
                                        ui::DropdownEntry::sep(),
                                        ui::DropdownEntry::act("autocrop", i18n::tr("Auto-crop (trim borders)"), "Ctrl+Shift+T"),
                                    ],
                                });
                            }
                            HitAction::ToggleLayersPanel => app.toggle_layers_panel(pw as i32, ph as i32),
                            HitAction::Tool(t) => app.set_tool(t, &mut text),
                            HitAction::OptSizePreset(v) => app.cfg.opts.set_size_for(app.active_tool, v),
                            HitAction::OptModePreset(m) => app.cfg.opts.set_shape_mode_for(app.active_tool, m),
                            HitAction::SpinSize => {
                                app.spin_editing = Some(app.cfg.opts.size_for(app.active_tool).to_string());
                            }
                            HitAction::StyleCycle => {
                                let next = app.cfg.opts.shape_mode_for(app.active_tool).next();
                                app.cfg.opts.set_shape_mode_for(app.active_tool, next);
                            }
                            HitAction::ToggleSmooth => {
                                let cur = app.cfg.opts.smooth_for(app.active_tool);
                                app.cfg.opts.set_smooth_for(app.active_tool, !cur);
                            }
                            HitAction::ToggleTextBold => app.cfg.opts.text_bold = !app.cfg.opts.text_bold,
                            HitAction::ToggleTextItalic => app.cfg.opts.text_italic = !app.cfg.opts.text_italic,
                            HitAction::ToggleTextOpaque => app.cfg.opts.text_opaque = !app.cfg.opts.text_opaque,
                            HitAction::SelectCrop => app.run_menu_action("crop_sel", &mut text, pw as i32, ph as i32),
                            HitAction::CropPastedImage => app.set_tool(ToolKind::Crop, &mut text),
                            HitAction::FloatToLayer => app.paste_as_new_layer(&mut text, pw as i32, ph as i32),
                            HitAction::SelectCopy => app.copy_selection_or_all(&mut text),
                            HitAction::SelectDelete => app.delete_selection(),
                            HitAction::SelectAll => app.run_menu_action("select_all", &mut text, pw as i32, ph as i32),
                            HitAction::ApplyEffect => {
                                let cmd = if app.active_tool == ToolKind::Blur { "blur_sel" } else { "pix_sel" };
                                app.run_menu_action(cmd, &mut text, pw as i32, ph as i32);
                            }
                            HitAction::CropTargetPasted => app.set_crop_target(CropTarget::PastedImage),
                            HitAction::CropTargetCanvas => app.set_crop_target(CropTarget::Canvas),
                            HitAction::CropAspectCycle => {
                                let aspects = ["Free", "Original", "1:1", "4:3", "3:2", "16:9", "9:16"];
                                let pos = aspects.iter().position(|&a| a == app.cfg.opts.crop_aspect).unwrap_or(0);
                                app.cfg.opts.crop_aspect = aspects[(pos + 1) % aspects.len()].into();
                            }
                            HitAction::CropSwap => {
                                if let Some(ref mut c) = app.crop {
                                    let b = c.bounds;
                                    let cx = (c.rect.x0 + c.rect.x1) / 2;
                                    let cy = (c.rect.y0 + c.rect.y1) / 2;
                                    let nw = c.rect.height().min(b.width()).max(1);
                                    let nh = c.rect.width().min(b.height()).max(1);
                                    let nx0 = (cx - nw / 2).clamp(b.x0, (b.x1 - nw).max(b.x0));
                                    let ny0 = (cy - nh / 2).clamp(b.y0, (b.y1 - nh).max(b.y0));
                                    c.hist.push(c.rect);
                                    c.rect = IRect::new(nx0, ny0, nx0 + nw, ny0 + nh);
                                }
                            }
                            HitAction::CropAuto => app.auto_crop(),
                            HitAction::CropSnapToggle => app.cfg.opts.crop_snap = !app.cfg.opts.crop_snap,
                            HitAction::CropApply => app.apply_crop(&mut text),
                            HitAction::CropCancel => app.cancel_crop(&mut text),
                            HitAction::LayerAdd => {
                                app.commit_pending(&mut text);
                                let idx = app.canvas.add_layer(None);
                                app.ensure_layers_panel_open(pw as i32, ph as i32);
                                app.status_note = format!("Added '{}'.", app.canvas.layers[idx].name);
                                app.title_dirty = true;
                            }
                            HitAction::LayerDelete => {
                                app.commit_pending(&mut text);
                                let idx = app.canvas.active_layer;
                                if app.canvas.delete_layer(idx) {
                                    app.status_note = i18n::tr("Deleted layer.").into();
                                    app.title_dirty = true;
                                }
                            }
                            HitAction::LayerMoveUp => {
                                app.commit_pending(&mut text);
                                let idx = app.canvas.active_layer;
                                if app.canvas.move_layer_up(idx) {
                                    app.status_note = i18n::tr("Moved layer up (in front).").into();
                                    app.title_dirty = true;
                                }
                            }
                            HitAction::LayerMoveDown => {
                                app.commit_pending(&mut text);
                                let idx = app.canvas.active_layer;
                                if app.canvas.move_layer_down(idx) {
                                    app.status_note = i18n::tr("Moved layer down (behind).").into();
                                    app.title_dirty = true;
                                }
                            }
                            HitAction::LayerMergeDown => {
                                app.commit_pending(&mut text);
                                let idx = app.canvas.active_layer;
                                if app.canvas.merge_down(idx) {
                                    app.status_note = i18n::tr("Merged layer down.").into();
                                    app.title_dirty = true;
                                }
                            }
                            HitAction::LayerDuplicate => {
                                app.commit_pending(&mut text);
                                let idx = app.canvas.active_layer;
                                if let Some(ni) = app.canvas.duplicate_layer(idx) {
                                    app.status_note = format!("{}: {}", i18n::tr("Duplicate layer"), app.canvas.layers[ni].name);
                                    app.title_dirty = true;
                                }
                            }
                            HitAction::LayerFlatten => {
                                app.commit_pending(&mut text);
                                if app.canvas.flatten_layers() {
                                    app.status_note = i18n::tr("Flattened all visible layers.").into();
                                    app.title_dirty = true;
                                }
                            }
                            HitAction::LayerOpacitySlider => {
                                app.opacity_slider_drag = true;
                                app.apply_opacity_slider_x(px);
                            }
                            HitAction::LayerSelect(idx) => {
                                app.commit_pending(&mut text);
                                app.canvas.set_active_layer(idx);
                                app.status_note = format!("Active layer: {}.", app.canvas.active_layer_ref().name);
                            }
                            HitAction::LayerToggleVisible(idx) => {
                                if app.canvas.toggle_layer_visible(idx) {
                                    app.title_dirty = true;
                                }
                            }
                            HitAction::Color1Box => {
                                let (r, g, b) = app.cfg.color1;
                                app.modal = Some(ActiveModal::ColorPicker(ColorPickerModal { slot: 1, r, g, b }));
                            }
                            HitAction::Color2Box => {
                                let (r, g, b) = app.cfg.color2;
                                app.modal = Some(ActiveModal::ColorPicker(ColorPickerModal { slot: 2, r, g, b }));
                            }
                            HitAction::Swatch(i) => {
                                if let Some(&col) = app.cfg.palette.get(i) {
                                    if bp.detail == 3 { app.cfg.color2 = col; } else { app.cfg.color1 = col; }
                                }
                            }
                            HitAction::EditColors => {
                                let (r, g, b) = app.cfg.color1;
                                app.modal = Some(ActiveModal::ColorPicker(ColorPickerModal { slot: 1, r, g, b }));
                            }
                            HitAction::ZoomOut => app.view.zoom_step(-1, None, app.canvas.w, app.canvas.h, app.scale),
                            HitAction::ZoomIn => app.view.zoom_step(1, None, app.canvas.w, app.canvas.h, app.scale),
                            HitAction::ZoomSlider => {
                                app.zoom_slider_drag = true;
                                app.apply_zoom_slider_x(px);
                            }
                            HitAction::ZoomMenu => {
                                app.open_menu = Some(OpenMenu {
                                    anchor_x: hx - (80.0 * app.scale) as i32,
                                    anchor_y: hy,
                                    menu_index: None,
                                    items: build_zoom_dropdown(),
                                });
                            }
                            HitAction::CanvasEdgeResize(mask) => {
                                app.canvas_resize_drag = Some(mask);
                                app.canvas_resize_preview = Some((app.canvas.w, app.canvas.h));
                            }
                            HitAction::ColorPickerApply(_)
                            | HitAction::ModalClose
                            | HitAction::UnsavedSave
                            | HitAction::UnsavedDiscard
                            | HitAction::ResizeUnit(_)
                            | HitAction::ResizeField(_)
                            | HitAction::ResizeToggleAspect
                            | HitAction::ResizeToggleSmooth
                            | HitAction::ResizeApply
                            | HitAction::CanvasField(_)
                            | HitAction::CanvasAnchor(_, _)
                            | HitAction::CanvasToggleTransparent
                            | HitAction::CanvasApply
                            | HitAction::QualityDelta(_)
                            | HitAction::QualityApply => {}
                        }
                        need = true;
                    } else if app.view.contains_win(px, py) {
                        app.handle_canvas_press(px, py, bp.detail, shift, ctrl, alt, &mut text);
                        need = true;
                    }
                }
                Event::MotionNotify(mn) => {
                    let (px, py) = (mn.event_x as i32, mn.event_y as i32);
                    let shift = mn.state.contains(KeyButMask::SHIFT);
                    let ctrl = mn.state.contains(KeyButMask::CONTROL);
                    let alt = mn.state.contains(KeyButMask::MOD1);
                    app.cursor_win = Some((px, py));

                    if app.canvas.active_stroke.is_some() {
                        let (ix, iy) = app.view.win_to_img(px as f32, py as f32);
                        app.canvas.continue_stroke(ix, iy, shift);
                        app.cursor_img = app.image_pixel_at(px, py);
                        need = true;
                    } else if app.sb_drag.is_some()
                        || app.pan_drag.is_some()
                        || app.zoom_slider_drag
                        || app.opacity_slider_drag
                        || app.canvas_resize_drag.is_some()
                        || app.shape_drag.is_some()
                        || app.select.drag_mode.is_some()
                        || app.crop.as_ref().is_some_and(|c| c.drag_handle.is_some())
                        || app.text_edit.as_ref().is_some_and(|t| t.dragging.is_some())
                    {
                        pending_drag_motion = Some((px, py, shift, ctrl, alt));
                        // Keep the status-bar position live while dragging shapes, selections, crop handles...
                        let cimg = app.image_pixel_at(px, py);
                        if cimg != app.cursor_img {
                            app.cursor_img = cimg;
                            need = true;
                        }
                    } else {
                        pending_hover = Some((px, py));
                    }
                }
                Event::ButtonRelease(br) => {
                    if is_wheel_button(br.detail) {
                        continue;
                    }
                    if br.detail == 1 {
                        if let Some(armed_ctl) = app.modal_armed.take() {
                            let (px, py) = (br.event_x as i32, br.event_y as i32);
                            let released_on = layout.hits.iter().rev().find(|h| h.contains(px, py)).map(|h| &h.action);
                            if modal_release_fires(Some(&armed_ctl), released_on) {
                                app.activate_modal_hit(armed_ctl, &mut text);
                            }
                            need = true;
                        }
                    }
                    let armed = app.menu_armed.take();
                    if let Some((button, menu_before)) = app.menu_press.take() {
                        let (px, py) = (br.event_x as i32, br.event_y as i32);
                        let open_now = app.open_menu.as_ref().map(menu_key);
                        let released_on = layout.hits.iter().rev().find(|h| h.contains(px, py)).map(|h| h.action.clone());
                        if let (true, Some(_), Some(HitAction::MenuItem(id))) = (button == br.detail, open_now, released_on) {
                            if release_runs_menu_item(armed.as_deref(), &id, open_now != menu_before) {
                                app.run_menu_action(&id, &mut text, pw as i32, ph as i32);
                                need = true;
                            }
                        }
                    }
                    if let Some((px, py, shift, ctrl, alt)) = pending_drag_motion.take() {
                        if app.handle_canvas_motion(px, py, shift, ctrl, alt) {
                            need = true;
                        }
                    }
                    if app.handle_release() {
                        need = true;
                    }
                }
                Event::KeyRelease(kr) => {
                    let ks = pkeys.group0_keysym(kr.detail);
                    if ks == XK_SPACE {
                        app.space_held = false;
                    }
                }
                Event::KeyPress(kp) => {
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let alt = kp.state.contains(KeyButMask::MOD1);
                    let ks0 = pkeys.group0_keysym(kp.detail);
                    // Printable character in the active layout (Ukrainian, AltGr, Caps Lock).
                    let typed_char = typed_text_char(&text_keys, level3, kp.detail, u16::from(kp.state), ctrl || alt);

                    // 0. Active Modal keyboard handling
                    if let Some(ref mut modal) = app.modal {
                        if ks0 == XK_ESCAPE {
                            app.modal = None;
                            need = true;
                            continue;
                        }
                        if ks0 == XK_RETURN || ks0 == XK_KP_ENTER {
                            let taken = app.modal.take();
                            match taken {
                                Some(ActiveModal::UnsavedConfirm { action }) => {
                                    if app.save_current(&mut text, false) {
                                        app.execute_pending_action(action, &mut text);
                                    }
                                }
                                Some(ActiveModal::Resize(m)) => {
                                    let (nw, nh) = m.target_size();
                                    let (kh, kv) = m.skew_degrees();
                                    app.canvas.resize_image_ex(nw, nh, m.smooth, kh, kv, app.cfg.color2);
                                    app.view.center(app.canvas.w, app.canvas.h, app.scale);
                                    app.title_dirty = true;
                                    app.status_note = format!("Resized to {} × {} px.", app.canvas.w, app.canvas.h);
                                }
                                Some(ActiveModal::CanvasSize(m)) => {
                                    let (nw, nh) = m.target_size();
                                    app.canvas.resize_canvas_anchored(nw, nh, m.anchor_x, m.anchor_y, app.cfg.color2, m.transparent);
                                    app.view.center(app.canvas.w, app.canvas.h, app.scale);
                                    app.title_dirty = true;
                                    app.status_note = format!("Canvas size set to {} × {} px.", app.canvas.w, app.canvas.h);
                                }
                                Some(ActiveModal::Quality(m)) => {
                                    if m.is_webp {
                                        app.cfg.webp_quality = m.quality.clamp(1, 100);
                                    } else {
                                        app.cfg.jpeg_quality = m.quality.clamp(1, 100);
                                    }
                                    if let Some(tp) = m.target_path {
                                        app.save_to_path_direct(&tp);
                                    } else {
                                        app.status_note = format!("{}: {} {}%", m.fmt_label, i18n::tr("Quality:").trim_end_matches(':'), m.quality);
                                    }
                                }
                                _ => {}
                            }
                            need = true;
                            continue;
                        }
                        match modal {
                            ActiveModal::Shortcuts { scroll } | ActiveModal::About { scroll } => {
                                let step = (32.0 * app.scale).round() as i32;
                                if ks0 == XK_DOWN || ks0 == XK_PAGE_DOWN {
                                    *scroll += if ks0 == XK_PAGE_DOWN { step * 4 } else { step };
                                    need = true;
                                } else if ks0 == XK_UP || ks0 == XK_PAGE_UP {
                                    *scroll = (*scroll - if ks0 == XK_PAGE_UP { step * 4 } else { step }).max(0);
                                    need = true;
                                }
                            }
                            ActiveModal::UnsavedConfirm { action } => {
                                if ks0 == 0x64 || ks0 == 0x44 {
                                    let act = *action;
                                    app.modal = None;
                                    app.execute_pending_action(act, &mut text);
                                    need = true;
                                }
                            }
                            ActiveModal::Resize(ref mut m) => {
                                if ks0 == XK_TAB {
                                    m.active_field = (m.active_field + 1) % 4;
                                    need = true;
                                } else {
                                    let fld = m.active_field;
                                    let buf = match fld {
                                        0 => &mut m.w_text,
                                        1 => &mut m.h_text,
                                        2 => &mut m.skew_h_text,
                                        _ => &mut m.skew_v_text,
                                    };
                                    let mut edited = false;
                                    if ks0 == XK_BACKSPACE {
                                        buf.pop();
                                        edited = true;
                                    } else if let Some(ch) = typed_char {
                                        let ok = ch.is_ascii_digit() || (fld >= 2 && ch == '-' && buf.is_empty());
                                        if ok && buf.len() < 6 {
                                            buf.push(ch);
                                            edited = true;
                                        }
                                    }
                                    if edited {
                                        if fld == 0 {
                                            m.sync_aspect(true);
                                        } else if fld == 1 {
                                            m.sync_aspect(false);
                                        }
                                        need = true;
                                    }
                                }
                            }
                            ActiveModal::CanvasSize(ref mut m) => {
                                if ks0 == XK_TAB {
                                    m.active_field = (m.active_field + 1) % 2;
                                    need = true;
                                } else {
                                    let buf = if m.active_field == 0 { &mut m.w_text } else { &mut m.h_text };
                                    if ks0 == XK_BACKSPACE {
                                        buf.pop();
                                        need = true;
                                    } else if let Some(ch) = typed_char {
                                        if ch.is_ascii_digit() && buf.len() < 6 {
                                            buf.push(ch);
                                            need = true;
                                        }
                                    }
                                }
                            }
                            ActiveModal::Quality(ref mut m) => {
                                if ks0 == XK_LEFT {
                                    m.quality = (m.quality - 1).clamp(1, 100);
                                    need = true;
                                } else if ks0 == XK_RIGHT {
                                    m.quality = (m.quality + 1).clamp(1, 100);
                                    need = true;
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // 1. SpinBox editing mode
                    if let Some(ref mut buf) = app.spin_editing {
                        if ks0 == XK_ESCAPE {
                            app.spin_editing = None;
                            need = true;
                            continue;
                        } else if ks0 == XK_RETURN || ks0 == XK_KP_ENTER {
                            app.commit_spin_edit();
                            need = true;
                            continue;
                        } else if ks0 == XK_BACKSPACE {
                            buf.pop();
                            need = true;
                            continue;
                        } else if let Some(ch) = typed_char {
                            if ch.is_ascii_digit() && buf.len() < 4 {
                                buf.push(ch);
                                need = true;
                                continue;
                            }
                        }
                    }

                    // 2. Live Text Tool typing mode
                    if app.text_edit.is_some() {
                        if ks0 == XK_ESCAPE {
                            app.text_edit = None;
                            app.status_note.clear();
                            need = true;
                            continue;
                        } else if (ks0 == XK_RETURN || ks0 == XK_KP_ENTER) && ctrl {
                            app.commit_pending(&mut text);
                            app.status_note.clear();
                            need = true;
                            continue;
                        } else if let Some(ref mut te) = app.text_edit {
                            if ks0 == XK_RETURN || ks0 == XK_KP_ENTER {
                                te.text.insert(te.caret, '\n');
                                te.caret += 1;
                                need = true;
                                continue;
                            } else if ks0 == XK_BACKSPACE {
                                text_backspace(&mut te.text, &mut te.caret);
                                need = true;
                                continue;
                            } else if ks0 == XK_DELETE_KEY {
                                text_delete(&mut te.text, &mut te.caret);
                                need = true;
                                continue;
                            } else if ks0 == XK_LEFT {
                                te.caret = prev_char_boundary(&te.text, te.caret);
                                need = true;
                                continue;
                            } else if ks0 == XK_RIGHT {
                                te.caret = next_char_boundary(&te.text, te.caret);
                                need = true;
                                continue;
                            } else if ks0 == XK_HOME {
                                let start = te.text[..te.caret].rfind('\n').map(|i| i + 1).unwrap_or(0);
                                te.caret = start;
                                need = true;
                                continue;
                            } else if ks0 == XK_END {
                                let end = te.text[te.caret..].find('\n').map(|i| te.caret + i).unwrap_or(te.text.len());
                                te.caret = end;
                                need = true;
                                continue;
                            } else if !ctrl && !alt {
                                if let Some(ch) = typed_char {
                                    te.caret = snap_char_boundary(&te.text, te.caret);
                                    te.text.insert(te.caret, ch);
                                    te.caret += ch.len_utf8();
                                    need = true;
                                    continue;
                                }
                            }
                        }
                    }

                    // 3. Crop tool keyboard controls
                    if app.crop.is_some() && !ctrl {
                        if ks0 == XK_RETURN || ks0 == XK_KP_ENTER {
                            app.apply_crop(&mut text);
                            need = true;
                            continue;
                        } else if ks0 == XK_ESCAPE {
                            app.cancel_crop(&mut text);
                            need = true;
                            continue;
                        } else if ks0 == XK_TAB {
                            if let Some(ref mut c) = app.crop {
                                let order = ["nw", "n", "ne", "e", "se", "s", "sw", "w"];
                                let i = order.iter().position(|&h| h == c.active_handle).unwrap_or(4);
                                c.active_handle = order[(i + if shift { 7 } else { 1 }) % 8].into();
                            }
                            need = true;
                            continue;
                        } else if matches!(ks0, XK_LEFT | XK_RIGHT | XK_UP | XK_DOWN) {
                            let step = if shift { 10 } else { 1 };
                            let (ddx, ddy) = match ks0 {
                                XK_LEFT => (-step, 0),
                                XK_RIGHT => (step, 0),
                                XK_UP => (0, -step),
                                _ => (0, step),
                            };
                            if let Some(ref mut c) = app.crop {
                                let b = c.bounds;
                                let rw = c.rect.width();
                                let rh = c.rect.height();
                                let nx0 = (c.rect.x0 + ddx).clamp(b.x0, (b.x1 - rw).max(b.x0));
                                let ny0 = (c.rect.y0 + ddy).clamp(b.y0, (b.y1 - rh).max(b.y0));
                                c.rect = IRect::new(nx0, ny0, nx0 + rw, ny0 + rh);
                            }
                            need = true;
                            continue;
                        }
                    }

                    // 4. Open menu Escape
                    if ks0 == XK_ESCAPE {
                        if app.open_menu.take().is_some() {
                            need = true;
                            continue;
                        }
                        if app.shape_drag.take().is_some() {
                            need = true;
                            continue;
                        }
                        if app.select.floating.is_some() || app.select.rect.is_some() {
                            app.commit_pending(&mut text);
                            app.select.rect = None;
                            need = true;
                            continue;
                        }
                    }

                    // 5. Global Ctrl / Single-key shortcuts
                    if ks0 == XK_F1 {
                        app.modal = Some(ActiveModal::Shortcuts { scroll: 0 });
                        need = true;
                    } else if ks0 == XK_SPACE && !ctrl {
                        app.space_held = true;
                    } else if ks0 == XK_DELETE_KEY {
                        app.delete_selection();
                        need = true;
                    } else if (ks0 == XK_RETURN || ks0 == XK_KP_ENTER) && ctrl {
                        app.finish_and_copy(&mut text, !shift);
                        need = true;
                    } else if ks0 == XK_RETURN || ks0 == XK_KP_ENTER {
                        if app.select.floating.is_some() {
                            app.commit_pending(&mut text);
                            need = true;
                        }
                    } else if matches!(ks0, XK_LEFT | XK_RIGHT | XK_UP | XK_DOWN) && !ctrl && app.select.floating.is_some() {
                        let step = if shift { 10 } else { 1 };
                        if let Some(ref mut fp) = app.select.floating {
                            match ks0 {
                                XK_LEFT => fp.x -= step,
                                XK_RIGHT => fp.x += step,
                                XK_UP => fp.y -= step,
                                _ => fp.y += step,
                            }
                            app.select.rect = Some(fp.bounds_rect());
                            need = true;
                        }
                    } else if ctrl {
                        match ks0 {
                            0x7a | 0x5a => {
                                if shift { app.do_redo(&mut text); } else { app.do_undo(); }
                                need = true;
                            }
                            0x79 | 0x59 => { app.do_redo(&mut text); need = true; }
                            0x73 | 0x53 => { app.save_current(&mut text, shift); need = true; }
                            0x6f | 0x4f => { app.run_menu_action("open", &mut text, pw as i32, ph as i32); need = true; }
                            0x6e | 0x4e => {
                                app.run_menu_action(if alt { "new_clip" } else { "new" }, &mut text, pw as i32, ph as i32);
                                need = true;
                            }
                            0x71 | 0x51 => { app.request_destructive(PendingAction::Exit, &mut text); need = true; }
                            0x63 | 0x43 => {
                                if shift {
                                    app.run_menu_action("copy_whole", &mut text, pw as i32, ph as i32);
                                } else {
                                    app.copy_selection_or_all(&mut text);
                                }
                                need = true;
                            }
                            0x78 | 0x58 => {
                                app.run_menu_action(if shift { "crop_sel" } else { "cut" }, &mut text, pw as i32, ph as i32);
                                need = true;
                            }
                            0x76 | 0x56 => {
                                if shift {
                                    app.paste_as_new_layer(&mut text, pw as i32, ph as i32);
                                } else {
                                    app.paste_clipboard(&mut text);
                                }
                                need = true;
                            }
                            0x61 | 0x41 => { app.run_menu_action("select_all", &mut text, pw as i32, ph as i32); need = true; }
                            0x64 | 0x44 => { app.run_menu_action("deselect", &mut text, pw as i32, ph as i32); need = true; }
                            0x74 | 0x54 if shift => { app.auto_crop(); need = true; }
                            0x77 | 0x57 => {
                                app.run_menu_action(if shift { "canvas_size" } else { "resize_skew" }, &mut text, pw as i32, ph as i32);
                                need = true;
                            }
                            0x72 | 0x52 => {
                                app.run_menu_action(if shift { "rot270" } else { "rot90" }, &mut text, pw as i32, ph as i32);
                                need = true;
                            }
                            0x6c | 0x4c => {
                                app.toggle_layers_panel(pw as i32, ph as i32);
                                need = true;
                            }
                            0x69 | 0x49 if shift => { app.run_menu_action("invert", &mut text, pw as i32, ph as i32); need = true; }
                            0x67 | 0x47 => { app.cfg.grid = !app.cfg.grid; need = true; }
                            0x30 => { app.view.fit_or_actual(app.canvas.w, app.canvas.h, app.scale, None); need = true; }
                            0x31 => { app.view.set_zoom(1.0, None, app.canvas.w, app.canvas.h, app.scale); need = true; }
                            0x2b | 0x3d => { app.view.zoom_step(1, None, app.canvas.w, app.canvas.h, app.scale); need = true; }
                            0x2d => { app.view.zoom_step(-1, None, app.canvas.w, app.canvas.h, app.scale); need = true; }
                            _ => {}
                        }
                    } else if !alt {
                        match ks0 {
                            0x73 => { app.set_tool(ToolKind::Select, &mut text); need = true; }
                            0x66 => { app.set_tool(ToolKind::Free, &mut text); need = true; }
                            0x63 => { app.set_tool(ToolKind::Crop, &mut text); need = true; }
                            0x70 => { app.set_tool(ToolKind::Pencil, &mut text); need = true; }
                            0x62 => { app.set_tool(ToolKind::Brush, &mut text); need = true; }
                            0x68 => { app.set_tool(ToolKind::Highlighter, &mut text); need = true; }
                            0x65 => { app.set_tool(ToolKind::Eraser, &mut text); need = true; }
                            0x67 => { app.set_tool(ToolKind::Fill, &mut text); need = true; }
                            0x74 => { app.set_tool(ToolKind::Text, &mut text); need = true; }
                            0x69 => { app.set_tool(ToolKind::Picker, &mut text); need = true; }
                            0x6c => { app.set_tool(ToolKind::Line, &mut text); need = true; }
                            0x61 => { app.set_tool(ToolKind::Arrow, &mut text); need = true; }
                            0x72 => { app.set_tool(ToolKind::Rect, &mut text); need = true; }
                            0x6f => { app.set_tool(ToolKind::Ellipse, &mut text); need = true; }
                            0x75 => { app.set_tool(ToolKind::Blur, &mut text); need = true; }
                            0x6d => { app.set_tool(ToolKind::Pixelate, &mut text); need = true; }
                            0x78 => { std::mem::swap(&mut app.cfg.color1, &mut app.cfg.color2); need = true; }
                            0x64 => { app.cfg.color1 = (0, 0, 0); app.cfg.color2 = (255, 255, 255); need = true; }
                            XK_F11 => {
                                app.toggle_fullscreen_req = true;
                                need = true;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }

        if app.toggle_fullscreen_req {
            app.toggle_fullscreen_req = false;
            app.is_fullscreen = !app.is_fullscreen;
            if let (Some(st_atom), Some(fs_atom)) = (net_wm_state, net_wm_state_fullscreen) {
                let ev = ClientMessageEvent::new(
                    32,
                    win,
                    st_atom,
                    [2, fs_atom, 0, 1, 0], // _NET_WM_STATE_TOGGLE = 2
                );
                let _ = conn.send_event(
                    false,
                    root,
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                    ev,
                );
                let _ = conn.flush();
            }
            need = true;
        }

        if let Some((px, py, shift, ctrl, alt)) = pending_drag_motion {
            if app.handle_canvas_motion(px, py, shift, ctrl, alt) {
                need = true;
            }
        }

        if let Some((px, py)) = pending_hover {
            let mut new_hover: Option<HitAction> = None;
            for hb in layout.hits.iter().rev() {
                if hb.contains(px, py) {
                    new_hover = Some(hb.action.clone());
                    break;
                }
            }
            if new_hover != app.hover_action {
                if let (Some(HitAction::MenuTitle(idx)), Some(ref om)) = (&new_hover, &app.open_menu) {
                    if om.menu_index.is_some() && om.menu_index != Some(*idx) && *idx < MENU_TITLES.len() {
                        if let Some(hb) = layout.hits.iter().find(|h| h.action == HitAction::MenuTitle(*idx)) {
                            app.open_menu = Some(OpenMenu {
                                anchor_x: hb.x,
                                anchor_y: hb.y + hb.h,
                                menu_index: Some(*idx),
                                items: build_menubar_dropdown(*idx, &app.canvas, &app.cfg, app.active_tool, app.layers_panel_open, app.is_fullscreen),
                            });
                            app.menu_hover_idx = None;
                        }
                    }
                }
                app.hover_action = new_hover.clone();
                need = true;
            }
            if let Some(ref om) = app.open_menu {
                let mut m_idx = None;
                if let Some(HitAction::MenuItem(ref id)) = new_hover {
                    m_idx = om.items.iter().position(|it| !it.separator && it.id == *id);
                }
                if m_idx != app.menu_hover_idx {
                    app.menu_hover_idx = m_idx;
                    need = true;
                }
            }
            let new_cimg = if app.view.contains_win(px, py) && app.open_menu.is_none() && app.modal.is_none() {
                app.image_pixel_at(px, py)
            } else {
                None
            };
            if new_cimg != app.cursor_img {
                app.cursor_img = new_cimg;
                if app.active_tool == ToolKind::Picker {
                    if let Some((cx, cy)) = new_cimg {
                        let (r, g, b) = app.canvas.get_rgb(cx, cy);
                        app.status_note = format!("{}: #{r:02X}{g:02X}{b:02X}  (R {r}, G {g}, B {b})", i18n::tr("Colour"));
                    }
                }
                need = true;
            } else if new_cimg.is_some() && prev_cursor_win != Some((px, py)) {
                let sz = app.cfg.opts.size_for(app.active_tool);
                if app.active_tool == ToolKind::Brush && sz as f32 * app.view.zoom >= 6.0 {
                    need = true;
                } else if app.active_tool == ToolKind::Highlighter {
                    let cur_box = crate::ui::snapped_cursor_box(&app.view, ToolKind::Highlighter, sz, px, py);
                    let old_box = prev_cursor_win.and_then(|(ox, oy)| {
                        crate::ui::snapped_cursor_box(&app.view, ToolKind::Highlighter, sz, ox, oy)
                    });
                    if cur_box != old_box {
                        need = true;
                    }
                }
            }
        }

        if let Some(ref mut w) = locale_watch {
            if !w.drain_changes().is_empty() {
                let next_loc = i18n::reload_active_locale();
                if next_loc != locale_sig {
                    locale_sig = next_loc;
                    app.title_dirty = true;
                    if let Some(ref mut om) = app.open_menu {
                        if let Some(idx) = om.menu_index {
                            om.items = build_menubar_dropdown(
                                idx,
                                &app.canvas,
                                &app.cfg,
                                app.active_tool,
                                app.layers_panel_open,
                                app.is_fullscreen,
                            );
                        }
                    }
                    need = true;
                }
            }
        }

        if app.title_dirty {
            app.title_dirty = false;
            let title = app.window_title();
            let _ = conn.change_property8(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                title.as_bytes(),
            );
            if let (Some(nwn), Some(u8a)) = (net_wm_name, utf8_string) {
                let _ = conn.change_property8(PropMode::REPLACE, win, nwn, u8a, title.as_bytes());
            }
        }

        if need && app.running {
            let since = last_present.elapsed();
            if since < frame_min && app.canvas.active_stroke.is_some() {
                std::thread::sleep(frame_min - since);
            }
            layout = do_render(&mut surf, &mut text, &app);
            app.zoom_slider_rect = layout.zoom_slider_rect;
            app.opacity_slider_rect = layout.opacity_slider_rect;
            app.layers_panel_rect = layout.layers_panel_rect;
            app.layers_sb = layout.layers_sb;
            app.canvas_hsb = layout.canvas_hsb;
            app.canvas_vsb = layout.canvas_vsb;
            let _ = surf.present(&conn, win, gc, screen.root_depth);
            let _ = conn.flush();
            last_present = Instant::now();
        }

        if !app.running || STOP.load(Ordering::SeqCst) {
            break;
        }
        match conn.poll_for_event() {
            Ok(Some(ev)) => {
                carried_event = Some(ev);
                continue;
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("nfua-paint-rs: X11 connection lost: {e}");
                break;
            }
        }
        let mut pfds = Vec::with_capacity(2);
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        if let Some(ref w) = locale_watch {
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // Nothing runs on a timer: sleep until X11 input or locale file change arrives.
        let r = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, IDLE_POLL_MS) };
        if r > 0 && pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 && pfds[0].revents & libc::POLLIN == 0 {
            eprintln!("nfua-paint-rs: X11 connection closed");
            break;
        }
    }

    // Save final outer window geometry (x, y, w, h) in logical px across close/reopen
    if let Some((ox, oy, gw, gh)) = query_outer_window_geometry(&conn, win, root) {
        last_outer_geom = Some([
            (ox as f32 / scale).round() as i32,
            (oy as f32 / scale).round() as i32,
            (gw as f32 / scale).round() as i32,
            (gh as f32 / scale).round() as i32,
        ]);
    }
    if let Some(geom) = last_outer_geom {
        app.cfg.geometry = Some(geom);
    }
    unregister_pid();
    let _ = app.cfg.save(&app.cfg_path);
    surf.release(&conn);
    0
}

fn parse_geometry(s: &str) -> Option<(i32, i32)> {
    let (w, h) = s.split_once('x').or_else(|| s.split_once('X'))?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-paint-rs 0.2.0");
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Usage: nfua-paint-rs [IMAGE] [--clipboard] [--crop] [--standalone] [--shot PNG] [--shot-demo NAME] [--geometry WxH] [--status|--keys [--json]|--get KEY|--set KEY=VAL|--quit]"
        );
        return;
    }
    if let Some(code) = theme::try_cli_hooks(&args) {
        std::process::exit(code);
    }

    let mut opts = LaunchOpts {
        open_path: None,
        save_path: None,
        shot_path: None,
        shot_demo: None,
        want_clipboard: false,
        want_crop: false,
        geometry_override: None,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--shot" => {
                if let Some(p) = args.get(i + 1) {
                    opts.shot_path = Some(PathBuf::from(p));
                    i += 1;
                }
            }
            "--shot-demo" => {
                if let Some(d) = args.get(i + 1) {
                    opts.shot_demo = Some(d.clone());
                    i += 1;
                }
            }
            "--save-path" => {
                if let Some(p) = args.get(i + 1) {
                    opts.save_path = Some(PathBuf::from(p));
                    i += 1;
                }
            }
            "--geometry" => {
                if let Some(g) = args.get(i + 1) {
                    opts.geometry_override = parse_geometry(g);
                    i += 1;
                }
            }
            "--clipboard" | "--paste" => opts.want_clipboard = true,
            "--crop" => opts.want_crop = true,
            "--standalone" => {}
            s if !s.starts_with('-') => {
                let p = s.strip_prefix("file://").unwrap_or(s);
                if opts.open_path.is_none() {
                    opts.open_path = Some(PathBuf::from(p));
                }
            }
            _ => {}
        }
        i += 1;
    }

    std::process::exit(run_paint(opts));
}

#[cfg(test)]
mod tests {
    #[test]
    fn dropdown_items_run_on_release_only() {
        use super::release_runs_menu_item as runs;
        assert!(runs(Some("save_as"), "save_as", false), "press + release on the same item");
        assert!(!runs(Some("save_as"), "save", false), "pressed one item, released on another");
        assert!(!runs(None, "save_as", false), "release without a press on an item");
        assert!(runs(None, "save_as", true), "press on the title, drag, release on the item");
    }

    #[test]
    fn modal_buttons_run_on_release_over_the_same_control() {
        use super::{is_modal_control, modal_control_acts_on_press, modal_release_fires as fires};
        use crate::ui::HitAction as A;
        // Press -> release inside the same button fires.
        assert!(fires(Some(&A::ResizeApply), Some(&A::ResizeApply)));
        assert!(fires(Some(&A::UnsavedSave), Some(&A::UnsavedSave)));
        // Press -> drag off -> release outside (or on another control) cancels.
        assert!(!fires(Some(&A::UnsavedSave), None));
        assert!(!fires(Some(&A::UnsavedSave), Some(&A::UnsavedDiscard)));
        assert!(!fires(Some(&A::CanvasAnchor(0, 0)), Some(&A::CanvasAnchor(1, 1))));
        // A release without an armed control (e.g. the click that opened the modal) is inert.
        assert!(!fires(None, Some(&A::QualityApply)));
        // Text fields focus on press; buttons, toggles and swatches wait for the mouse-up.
        assert!(modal_control_acts_on_press(&A::ResizeField(1)));
        assert!(modal_control_acts_on_press(&A::CanvasField(0)));
        for a in [A::ModalClose, A::UnsavedSave, A::UnsavedDiscard, A::ResizeApply, A::ResizeToggleAspect,
                  A::CanvasApply, A::CanvasToggleTransparent, A::QualityApply, A::QualityDelta(5),
                  A::ColorPickerApply((1, 2, 3)), A::ResizeUnit(true)] {
            assert!(is_modal_control(&a), "{a:?} is a modal control");
            assert!(!modal_control_acts_on_press(&a), "{a:?} must run on mouse-up");
        }
        assert!(!is_modal_control(&A::Undo), "base-window hits are not modal controls");
    }

    #[test]
    fn pressed_modal_hit_only_while_pointer_on_armed_control() {
        use crate::ui::{pressed_modal_hit, HitAction as A, HitBox};
        let hits = vec![
            HitBox { x: 0, y: 0, w: 50, h: 20, action: A::UnsavedSave },
            HitBox { x: 60, y: 0, w: 50, h: 20, action: A::ModalClose },
        ];
        let save = A::UnsavedSave;
        assert_eq!(pressed_modal_hit(&hits, Some(&save), Some((10, 10))).map(|h| h.x), Some(0));
        assert!(pressed_modal_hit(&hits, Some(&save), Some((70, 10))).is_none(), "dragged onto another button");
        assert!(pressed_modal_hit(&hits, Some(&save), Some((200, 10))).is_none(), "dragged off");
        assert!(pressed_modal_hit(&hits, None, Some((10, 10))).is_none(), "nothing armed");
    }

    use super::*;
    use crate::theme::ShapeMode;

    #[test]
    fn test_brush_pencil_eraser_highlighter_and_undo_redo() {
        let mut c = Canvas::new(120, 120);
        c.begin_stroke(ToolKind::Brush, 10.0, 20.0, 10, (255, 0, 0));
        c.continue_stroke(80.0, 20.0, false);
        c.commit_stroke();
        assert_eq!(c.get_rgb(45, 20), (255, 0, 0));
        assert_eq!(c.undo_stack.len(), 1);

        // Eraser clears to white on Background layer
        c.begin_stroke(ToolKind::Eraser, 45.0, 20.0, 10, (0, 0, 0));
        c.commit_stroke();
        assert_eq!(c.get_rgb(45, 20), (255, 255, 255));

        // Highlighter multiply does not darken itself on overlap
        c.begin_stroke(ToolKind::Highlighter, 10.0, 60.0, 12, (255, 255, 0));
        c.continue_stroke(60.0, 60.0, false);
        c.continue_stroke(10.0, 60.0, false);
        c.commit_stroke();
        assert_eq!(c.get_rgb(35, 60), (255, 255, 0));

        assert!(c.do_undo());
        assert_eq!(c.get_rgb(35, 60), (255, 255, 255));
        assert!(c.do_redo());
        assert_eq!(c.get_rgb(35, 60), (255, 255, 0));
    }

    #[test]
    fn test_shapes_flood_fill_crop_autocrop_and_png_roundtrip() {
        let mut c = Canvas::new(200, 150);
        c.commit_shape(
            ToolKind::Rect,
            (20.0, 20.0),
            (100.0, 90.0),
            3,
            (0, 0, 255),
            (255, 255, 255),
            ShapeMode::Outline,
            false,
        );
        assert_eq!(c.get_rgb(20, 20), (0, 0, 255));
        assert!(c.flood_fill(50, 50, (0, 200, 0), 10));
        assert_eq!(c.get_rgb(50, 50), (0, 200, 0));
        assert_eq!(c.get_rgb(5, 5), (255, 255, 255));

        c.commit_shape(
            ToolKind::Arrow,
            (110.0, 20.0),
            (180.0, 80.0),
            4,
            (200, 0, 0),
            (255, 255, 255),
            ShapeMode::Outline,
            true,
        );
        c.commit_shape(
            ToolKind::Ellipse,
            (120.0, 90.0),
            (170.0, 130.0),
            2,
            (0, 0, 0),
            (255, 200, 0),
            ShapeMode::Both,
            true,
        );
        assert_eq!(c.get_rgb(145, 110), (255, 200, 0));

        let tb = c.trim_bounds(5).expect("trim bounds");
        assert!(tb.x0 >= 15 && tb.y0 >= 15);
        assert!(c.crop(tb));
        assert!(c.w < 200 && c.h < 150);

        c.apply_blur(IRect::new(2, 2, 20, 20), 2);
        c.apply_pixelate(IRect::new(22, 2, 42, 22), 4);
        let (rw, rh) = (c.w, c.h);
        c.rotate(90);
        assert_eq!((c.w, c.h), (rh, rw));
        c.flip(true);
        c.invert();

        let tmp = env::temp_dir().join(format!("nfua-rust-lab-paint-unit-{}.png", std::process::id()));
        let sz = c.save_file(&tmp).unwrap();
        assert!(sz > 100);
        let mut c2 = Canvas::new(1, 1);
        c2.load_file(&tmp).unwrap();
        assert_eq!((c2.w, c2.h), (c.w, c.h));
        assert_eq!(c2.get_rgb(10, 10), c.get_rgb(10, 10));
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn test_config_roundtrip_and_cli_parsing() {
        let tmp = env::temp_dir().join(format!("nfua-rust-lab-paint-cfg-{}.json", std::process::id()));
        let mut cfg = PaintConfig {
            color1: (0x12, 0x34, 0x56),
            grid: true,
            geometry: Some([120, 80, 1400, 860]),
            ..Default::default()
        };
        cfg.opts.brush_size = 18;
        cfg.save(&tmp).unwrap();
        let loaded = PaintConfig::load(&tmp);
        assert_eq!(loaded.color1, (0x12, 0x34, 0x56));
        assert_eq!(loaded.opts.brush_size, 18);
        assert!(loaded.grid);
        assert_eq!(loaded.geometry, Some([120, 80, 1400, 860]));
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn test_wheel_burst_coalescing_3x_into_exactly_one_step() {
        let mut wc = WheelCoalescer::new();
        let mut view = Viewport::new();
        view.update_bounds(2560, 1520, 2.0, true, false);
        view.set_zoom(1.0, None, 1600, 900, 2.0);
        assert!((view.zoom - 1.0).abs() < 1e-4);

        // Simulate 3 rapid Button4 events arriving within 5 ms (3x scroll multiplier burst!)
        let t0 = Instant::now();
        let mut applied = 0usize;
        for i in 0..3u64 {
            let t = t0 + Duration::from_millis(i * 2);
            if wc.accept(t, 10_000 + (i as u32) * 2, 1, WheelKind::Zoom) {
                view.zoom_step(1, None, 1600, 900, 2.0);
                applied += 1;
            }
        }
        assert_eq!(applied, 1, "3 rapid wheel events within 5ms MUST coalesce to exactly 1 zoom step");
        assert!((view.zoom - 2.0).abs() < 1e-4, "expected 100% -> 200% single preset step, got {}", view.zoom);

        // Next physical notch 60 ms later MUST apply cleanly as 1 step (200% -> 300%)
        let t1 = t0 + Duration::from_millis(60);
        let mut applied2 = 0usize;
        for i in 0..3u64 {
            let t = t1 + Duration::from_millis(i * 2);
            if wc.accept(t, 10_060 + (i as u32) * 2, 1, WheelKind::Zoom) {
                view.zoom_step(1, None, 1600, 900, 2.0);
                applied2 += 1;
            }
        }
        assert_eq!(applied2, 1);
        assert!((view.zoom - 3.0).abs() < 1e-4);

        // Reversing direction immediately responds without delay (300% -> 200%)
        assert!(wc.accept(t1 + Duration::from_millis(10), 10_070, -1, WheelKind::Zoom));
        view.zoom_step(-1, None, 1600, 900, 2.0);
        assert!((view.zoom - 2.0).abs() < 1e-4);
    }

    #[test]
    fn test_multilayer_stack_behind_in_front_visibility_reorder_opacity_and_merge() {
        let mut c = Canvas::new(200, 200);
        assert_eq!(c.layers.len(), 1);
        assert_eq!(c.active_layer, 0);

        // Layer 0 (Background): paint solid RED rectangle (20..120, 20..120)
        c.commit_shape(
            ToolKind::Rect,
            (20.0, 20.0),
            (120.0, 120.0),
            2,
            (255, 0, 0),
            (255, 0, 0),
            ShapeMode::Fill,
            false,
        );
        assert_eq!(c.get_rgb(50, 50), (255, 0, 0));

        // Add Layer 1 above Background: paint solid BLUE rectangle (60..160, 60..160)
        let l1 = c.add_layer(Some("Blue Overlay".into()));
        assert_eq!(l1, 1);
        assert_eq!(c.layers.len(), 2);
        c.commit_shape(
            ToolKind::Rect,
            (60.0, 60.0),
            (160.0, 160.0),
            2,
            (0, 0, 255),
            (0, 0, 255),
            ShapeMode::Fill,
            false,
        );
        // Non-overlapping Layer 0 stays red, overlapping region shows Layer 1 blue, outside stays white!
        assert_eq!(c.get_rgb(35, 35), (255, 0, 0));
        assert_eq!(c.get_rgb(90, 90), (0, 0, 255));
        assert_eq!(c.get_rgb(140, 140), (0, 0, 255));
        assert_eq!(c.get_rgb(5, 5), (255, 255, 255));

        // Paint GREEN on Layer 0 (BEHIND Layer 1!): green appears outside Layer 1, stays behind blue inside overlap!
        c.set_active_layer(0);
        c.commit_shape(
            ToolKind::Rect,
            (40.0, 80.0),
            (100.0, 100.0),
            2,
            (0, 220, 0),
            (0, 220, 0),
            ShapeMode::Fill,
            false,
        );
        assert_eq!(c.get_rgb(50, 90), (0, 220, 0), "green painted on layer 0 visible outside layer 1");
        assert_eq!(c.get_rgb(80, 90), (0, 0, 255), "layer 1 stays in front of layer 0 green stroke");

        // Toggle Layer 1 visibility OFF -> Layer 0 green & red show cleanly!
        c.toggle_layer_visible(1);
        assert_eq!(c.get_rgb(80, 90), (0, 220, 0));
        assert_eq!(c.get_rgb(140, 140), (255, 255, 255));
        c.toggle_layer_visible(1);
        assert_eq!(c.get_rgb(80, 90), (0, 0, 255));

        // Set Layer 1 opacity to ~50% (128) over Red (255, 0, 0) at (90, 70) -> purple blend!
        c.set_layer_opacity(1, 128);
        let blended = c.get_rgb(90, 70);
        assert!(blended.0 > 100 && blended.0 < 150 && blended.2 > 100 && blended.2 < 150, "got {blended:?}");
        c.set_layer_opacity(1, 255);

        // Move Layer 0 UP (now in front of Blue Overlay!) -> Red/Green now covers Blue!
        assert!(c.move_layer_up(0));
        assert_eq!(c.get_rgb(80, 90), (0, 220, 0));
        // Move it back down
        assert!(c.move_layer_down(1));
        assert_eq!(c.get_rgb(80, 90), (0, 0, 255));

        // Merge Layer 1 down onto Layer 0 -> 1 layer remains with exact composited pixels!
        assert!(c.merge_down(1));
        assert_eq!(c.layers.len(), 1);
        assert_eq!(c.get_rgb(80, 90), (0, 0, 255));
        assert_eq!(c.get_rgb(50, 90), (0, 220, 0));

        // Undo merge restores both layers cleanly!
        assert!(c.do_undo());
        assert_eq!(c.layers.len(), 2);
    }

    #[test]
    fn test_crop_pasted_image_independently_keeps_canvas_size() {
        let mut c = Canvas::new(1600, 900);
        // Simulate a 200x200 pasted image with a red border and a green 100x100 center placed at (300, 200)
        let pw = 200u32;
        let ph = 200u32;
        let mut rgba = vec![0u8; (pw as usize) * (ph as usize) * 4];
        for y in 0..ph {
            for x in 0..pw {
                let i = ((y * pw + x) * 4) as usize;
                let center = (50..150).contains(&x) && (50..150).contains(&y);
                rgba[i] = if center { 0 } else { 220 };
                rgba[i + 1] = if center { 200 } else { 30 };
                rgba[i + 2] = 0;
                rgba[i + 3] = 255;
            }
        }
        let mut fp = FloatingPiece {
            x: 300,
            y: 200,
            w: pw,
            h: ph,
            rgba,
            before_snapshot: c.snapshot(),
            label: "Paste".into(),
            is_pasted: true,
        };

        // Crop pasted image to its 100x100 green center (350..450, 250..350)
        assert!(fp.crop_local(IRect::new(350, 250, 450, 350)));
        assert_eq!((fp.x, fp.y, fp.w, fp.h), (350, 250, 100, 100));
        // Canvas stays 1600x900!
        assert_eq!((c.w, c.h), (1600, 900));
        // Every remaining pixel in trimmed pasted image is green!
        assert_eq!(&fp.rgba[0..4], &[0, 200, 0, 255]);
        assert_eq!(&fp.rgba[fp.rgba.len() - 4..], &[0, 200, 0, 255]);

        // Stamp onto canvas and verify canvas size unchanged + green placed at (350, 250) + white at (310, 210)
        c.stamp_floating(&fp);
        assert_eq!((c.w, c.h), (1600, 900));
        assert_eq!(c.get_rgb(380, 280), (0, 200, 0));
        assert_eq!(c.get_rgb(310, 210), (255, 255, 255));
    }

    #[test]
    fn test_resize_skew_and_anchored_canvas_size() {
        let fill_solid = |c: &mut Canvas, px: [u8; 4]| {
            for p in c.layers[0].rgba.as_chunks_mut::<4>().0 {
                p.copy_from_slice(&px);
            }
            c.recomposite_all();
        };
        let mut c = Canvas::new(40, 20);
        fill_solid(&mut c, [255, 0, 0, 255]);
        c.resize_image_ex(80, 40, false, 0, 0, (255, 255, 255));
        assert_eq!((c.w, c.h), (80, 40));
        assert_eq!(c.get_rgb(40, 20), (255, 0, 0));

        // Skew 30 deg horizontal expands width
        c.resize_image_ex(80, 40, true, 30, 0, (255, 255, 255));
        assert!(c.w > 80);
        assert_eq!(c.h, 40);

        // Anchor bottom-right (2, 2) with larger canvas puts old pixels at bottom-right
        let mut c2 = Canvas::new(10, 10);
        fill_solid(&mut c2, [10, 20, 200, 255]);
        c2.resize_canvas_anchored(30, 30, 2, 2, (255, 255, 255), false);
        assert_eq!((c2.w, c2.h), (30, 30));
        assert_eq!(c2.get_rgb(0, 0), (255, 255, 255));
        assert_eq!(c2.get_rgb(25, 25), (10, 20, 200));

        // Transparent fill on anchor center (1, 1)
        let mut c3 = Canvas::new(10, 10);
        fill_solid(&mut c3, [0, 200, 0, 255]);
        c3.resize_canvas_anchored(20, 20, 1, 1, (255, 255, 255), true);
        assert_eq!(c3.layers[0].rgba[3], 0); // top-left corner transparent
        assert_eq!(c3.get_rgb(10, 10), (0, 200, 0));
    }

    #[test]
    fn test_jpeg_quality_save_respects_quality() {
        let mut c = Canvas::new(128, 128);
        for y in 0..128 {
            for x in 0..128 {
                let off = (y * 128 + x) * 4;
                c.layers[0].rgba[off] = ((x * 7 + y * 3) % 256) as u8;
                c.layers[0].rgba[off + 1] = (((x * 11) ^ (y * 5)) % 256) as u8;
                c.layers[0].rgba[off + 2] = ((x * 13 + y * 17) % 256) as u8;
                c.layers[0].rgba[off + 3] = 255;
            }
        }
        c.recomposite_all();
        let dir = env::temp_dir().join(format!("nfua-paint-q-ut-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let lo = dir.join("low.jpg");
        let hi = dir.join("high.jpg");
        let sz_lo = c.save_file_with_quality(&lo, 20, 90).unwrap();
        let sz_hi = c.save_file_with_quality(&hi, 98, 90).unwrap();
        assert!(sz_hi > sz_lo, "high quality ({sz_hi}) should exceed low quality ({sz_lo})");
        let _ = fs::remove_dir_all(&dir);
    }

    fn test_app(w: u32, h: u32) -> AppState {
        let opts = LaunchOpts {
            open_path: None,
            save_path: None,
            shot_path: None,
            shot_demo: None,
            want_clipboard: false,
            want_crop: false,
            geometry_override: None,
        };
        let mut st = AppState::new(&opts, 1.0, 1280, 760);
        st.canvas = Canvas::new(w, h);
        st.view.fit_or_actual(w, h, 1.0, Some(1.0));
        st
    }

    fn fill_background(c: &mut Canvas, px: [u8; 4]) {
        for p in c.layers[0].rgba.as_chunks_mut::<4>().0 {
            p.copy_from_slice(&px);
        }
        c.recomposite_all();
    }

    /// Drive a free-form selection drag through the real press/motion/release handlers' state.
    fn lasso(st: &mut AppState, pts: &[(f32, f32)]) {
        st.active_tool = ToolKind::Free;
        st.select.free_pts = vec![pts[0]];
        st.select.drag_mode = Some(SelectDragMode::NewFree);
        for &(ix, iy) in &pts[1..] {
            let (wx, wy) = st.view.img_to_win(ix, iy);
            st.handle_canvas_motion(wx.round() as i32, wy.round() as i32, false, false, false);
        }
        st.handle_release();
    }

    #[test]
    fn test_polygon_mask_uses_pixel_centres_even_odd() {
        // Right triangle (0,0)-(10,0)-(0,10): pixel (x,y) is inside when x+y+1 < 10.
        let r = IRect::new(0, 0, 10, 10);
        let m = crate::canvas::polygon_mask(&[(0.0, 0.0), (10.0, 0.0), (0.0, 10.0)], r);
        assert_eq!(m.len(), 100);
        for y in 0..10 {
            for x in 0..10 {
                assert_eq!(m[y * 10 + x], x + y + 1 < 10, "pixel ({x},{y})");
            }
        }
        // A rect offset from the origin maps local indices correctly.
        let r2 = IRect::new(5, 5, 9, 9);
        let sq = crate::canvas::polygon_mask(&[(6.0, 6.0), (8.0, 6.0), (8.0, 8.0), (6.0, 8.0)], r2);
        assert!(crate::canvas::mask_at(&sq, r2, 6, 6) && crate::canvas::mask_at(&sq, r2, 7, 7));
        assert!(!crate::canvas::mask_at(&sq, r2, 5, 5) && !crate::canvas::mask_at(&sq, r2, 8, 8));
        assert!(!crate::canvas::mask_at(&sq, r2, 100, 100));
        // Degenerate input never panics and selects nothing.
        assert!(!crate::canvas::polygon_mask(&[(1.0, 1.0), (3.0, 3.0)], r).contains(&true));
    }

    #[test]
    fn test_free_form_selection_delete_and_move_respect_the_outline() {
        let mut st = test_app(200, 200);
        fill_background(&mut st.canvas, [200, 0, 0, 255]);
        // Triangle with its right angle at the top-left; (170,170) is inside the bbox only.
        lasso(&mut st, &[(10.0, 10.0), (100.0, 10.0), (190.0, 10.0), (100.0, 100.0), (10.0, 190.0), (10.0, 10.0)]);
        let r = st.select.rect.expect("free-form selection must leave a selection");
        assert_eq!((r.x0, r.y0, r.x1, r.y1), (10, 10, 190, 190));
        assert!(st.select.active_lasso().is_some(), "the free-form outline must be kept");

        // Delete clears only the inside of the outline.
        st.delete_selection();
        assert_eq!(st.canvas.get_rgb(30, 30), (255, 255, 255));
        assert_eq!(st.canvas.get_rgb(170, 170), (200, 0, 0), "outside the outline must survive Delete");
        assert_eq!(st.canvas.get_rgb(5, 5), (200, 0, 0));
        st.do_undo();
        assert_eq!(st.canvas.get_rgb(30, 30), (200, 0, 0), "Undo restores the deleted pixels");

        // Lifting (start of a drag-move) takes only the inside; the bbox corner stays on the canvas.
        lasso(&mut st, &[(10.0, 10.0), (190.0, 10.0), (10.0, 190.0), (10.0, 10.0)]);
        st.lift_selection(false);
        let fp = st.select.floating.as_ref().expect("lift creates a floating piece");
        let at = |x: i32, y: i32| ((y - fp.y) as usize * fp.w as usize + (x - fp.x) as usize) * 4;
        assert_eq!(fp.rgba[at(30, 30) + 3], 255);
        assert_eq!(fp.rgba[at(170, 170) + 3], 0, "pixels outside the outline are not lifted");
        assert_eq!(st.canvas.get_rgb(30, 30), (255, 255, 255));
        assert_eq!(st.canvas.get_rgb(170, 170), (200, 0, 0), "outside the outline is not cleared");
    }

    #[test]
    fn test_rect_selection_still_clears_whole_rect_and_stale_lasso_is_ignored() {
        let mut st = test_app(100, 100);
        fill_background(&mut st.canvas, [0, 0, 200, 255]);
        lasso(&mut st, &[(10.0, 10.0), (90.0, 10.0), (10.0, 90.0), (10.0, 10.0)]);
        // A different (rectangular) selection must not reuse the old free-form mask.
        st.select.rect = Some(IRect::new(20, 20, 80, 80));
        assert!(st.select.active_lasso().is_none());
        st.delete_selection();
        assert_eq!(st.canvas.get_rgb(75, 75), (255, 255, 255));
        assert_eq!(st.canvas.get_rgb(85, 85), (0, 0, 200));
    }

    #[test]
    fn test_image_pixel_at_maps_window_points_and_rejects_outside() {
        let st = test_app(300, 200);
        let (wx, wy) = st.view.img_to_win(120.5, 80.5);
        assert_eq!(st.image_pixel_at(wx as i32, wy as i32), Some((120, 80)));
        let (ox, oy) = st.view.img_to_win(-5.0, 10.0);
        assert_eq!(st.image_pixel_at(ox as i32, oy as i32), None);
        let (ex, ey) = st.view.img_to_win(300.5, 10.0);
        assert_eq!(st.image_pixel_at(ex as i32, ey as i32), None);
    }

    #[test]
    fn test_text_toolbar_hint_names_no_font_family() {
        // Fonts are chosen by role, so the hint is only about placing the text (it used to
        // start with a hard-coded font family name).
        let src = include_str!("ui.rs");
        assert!(
            src.contains("draw_dim(surf, text, &mut x, i18n::tr(\"Ctrl+Enter or click outside places the text.\"));"),
            "the Text toolbar hint must not name a font family; fonts are chosen by role"
        );
    }

    fn test_locale_guard(lang: &str) -> std::sync::MutexGuard<'static, ()> {
        static LOCALE_MTX: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCALE_MTX.lock().unwrap_or_else(|e| e.into_inner());
        let _ = nfua_common_rs::i18n::set_active_locale(lang);
        guard
    }

    #[test]
    fn test_i18n_uk_paint_labels() {
        let _lg = test_locale_guard("uk");
        assert_eq!(ToolKind::Brush.label(), "Пензель");
        assert_eq!(ToolKind::Fill.label(), "Заливка кольором");
        assert_eq!(ShapeMode::Both.label(), "Контур + заповнення (колір 2)");
        assert_eq!(i18n::tr(MENU_TITLES[0]), "Файл");
        let canvas = Canvas::new(100, 100);
        let cfg = PaintConfig::default();
        let file_menu = build_menubar_dropdown(0, &canvas, &cfg, ToolKind::Brush, false, false);
        assert_eq!(file_menu[0].label, "Створити");
        let _ = i18n::set_active_locale("en");
    }

    // ---- Wave 2 Diamond pass ----

    /// us,ua keymap: keycode 10 = a/A | ф/Ф, keycode 11 = s/S | і/І, keycode 12 = 1/!.
    fn us_ua_keymap() -> xkb::CoreKeymap {
        xkb::CoreKeymap::from_parts(
            10,
            4,
            vec![
                0x0061, 0x0041, 0x06c6, 0x06e6, //
                0x0073, 0x0053, 0x06a6, 0x06b6, //
                0x0031, 0x0021, 0x0031, 0x0022, //
            ],
        )
    }

    #[test]
    fn test_text_fields_type_ukrainian_through_the_shared_keymap() {
        let km = us_ua_keymap();
        let l3 = xkb::DEFAULT_LEVEL3_MASK;
        const G2: u16 = 1 << 13;
        assert_eq!(typed_text_char(&km, l3, 10, 0, false), Some('a'));
        assert_eq!(typed_text_char(&km, l3, 10, xkb::STATE_SHIFT, false), Some('A'));
        assert_eq!(typed_text_char(&km, l3, 10, G2, false), Some('ф'));
        assert_eq!(typed_text_char(&km, l3, 10, G2 | xkb::STATE_SHIFT, false), Some('Ф'));
        assert_eq!(typed_text_char(&km, l3, 11, G2 | xkb::STATE_LOCK, false), Some('І'));
        // Digits still type in both groups (numeric dialog fields keep working)
        assert_eq!(typed_text_char(&km, l3, 12, G2, false), Some('1'));
        // Ctrl / Alt chords, unknown keycodes and an empty keymap type nothing
        assert_eq!(typed_text_char(&km, l3, 10, G2, true), None);
        assert_eq!(typed_text_char(&km, l3, 99, 0, false), None);
        assert_eq!(typed_text_char(&xkb::CoreKeymap::default(), l3, 10, 0, false), None);
    }

    #[test]
    fn test_text_caret_editing_is_utf8_safe() {
        let mut t = String::from("aїб");
        let mut caret = t.len();
        caret = prev_char_boundary(&t, caret);
        assert_eq!(&t[caret..], "б");
        caret = prev_char_boundary(&t, caret);
        assert_eq!(&t[caret..], "їб");
        assert_eq!(next_char_boundary(&t, caret), 3);
        caret = t.len();
        text_backspace(&mut t, &mut caret);
        assert_eq!((t.as_str(), caret), ("aї", 3));
        caret = 1;
        text_delete(&mut t, &mut caret);
        assert_eq!((t.as_str(), caret), ("a", 1));
        // A caret inside a character (never produced, but must not panic) snaps down
        let mut u = String::from("ж");
        let mut mid = 1;
        text_backspace(&mut u, &mut mid);
        assert_eq!((u.as_str(), mid), ("ж", 0));
        let mut mid = 1;
        text_delete(&mut u, &mut mid);
        assert_eq!((u.as_str(), mid), ("", 0));
        let mut e = String::new();
        let mut c0 = 0;
        text_backspace(&mut e, &mut c0);
        text_delete(&mut e, &mut c0);
        assert_eq!((e.as_str(), c0), ("", 0));
        assert_eq!(prev_char_boundary("", 5), 0);
        assert_eq!(next_char_boundary("ab", 99), 2);
    }

    #[test]
    fn test_size_pill_never_panics_when_wider_than_the_view() {
        let mut v = Viewport::new();
        // Minimum 640 px window at 200 % with the Layers panel open: an 84 px wide view.
        v.vx = 154;
        v.vw = 84;
        assert_eq!(crate::ui::size_pill_x(&v, 200, 40, 180, 4), v.vx + 4);
        v.vw = 2000;
        assert_eq!(crate::ui::size_pill_x(&v, 1000, 200, 100, 4), 1050);
        assert_eq!(crate::ui::size_pill_x(&v, 10_000, 200, 100, 4), v.vx + v.vw - 100 - 4);
    }

    #[test]
    fn test_idle_loop_sleeps_instead_of_polling_every_25_ms() {
        const { assert!(IDLE_POLL_MS >= 1000) };
        let src = include_str!("lib.rs");
        assert!(!src.contains(concat!("libc::poll(&mut pfd, 1, ", "25)")));
    }

    fn tmp_cfg(name: &str, body: &[u8]) -> PathBuf {
        let dir = env::temp_dir().join(format!("nfua-paint-cfg-test-{}-{name}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("config.json");
        fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn test_corrupt_truncated_and_hostile_configs_load_safely() {
        let defaults = PaintConfig::default();
        for (name, body) in [
            ("empty", &b""[..]),
            ("truncated", &b"{\"jpeg_quality\": 8"[..]),
            ("array", &b"[1,2,3]"[..]),
            ("binary", &b"\xff\xfe\x00\x01garbage"[..]),
            ("wrongtypes", &b"{\"geometry\":\"x\",\"palette\":5,\"opts\":[],\"new_size\":{}}"[..]),
        ] {
            let p = tmp_cfg(name, body);
            let c = PaintConfig::load(&p);
            assert_eq!(c.jpeg_quality, defaults.jpeg_quality, "{name}");
            assert_eq!(c.new_size, defaults.new_size, "{name}");
            assert_eq!(c.geometry, None, "{name}");
            let _ = fs::remove_dir_all(p.parent().unwrap());
        }
        // Out-of-range numbers saturate and clamp instead of wrapping (2^32 + 50 used to
        // wrap to 50, 2^32 to 0).
        let p = tmp_cfg(
            "huge",
            br#"{"jpeg_quality": 4294967346, "webp_quality": -4294967296,
                "new_size": [4294967296, 0],
                "geometry": [9999999999, -9999999999, 4294967297, 5],
                "opts": {"text": {"size": 4294967300}, "pixelate": {"size": 1}}}"#,
        );
        let c = PaintConfig::load(&p);
        assert_eq!(c.jpeg_quality, 100);
        assert_eq!(c.webp_quality, 1);
        assert_eq!(c.new_size, (16000, 1));
        assert_eq!(c.geometry, Some([i32::MAX, i32::MIN, i32::MAX, 5]));
        assert_eq!(c.opts.text_size, 1000);
        assert_eq!(c.opts.pixelate_size, 2);
        let _ = fs::remove_dir_all(p.parent().unwrap());
        let c = PaintConfig::load(Path::new("/nonexistent/nfua-paint/config.json"));
        assert_eq!(c.jpeg_quality, defaults.jpeg_quality);
    }

    #[test]
    fn test_cli_set_ranges_match_the_load_clamps() {
        let src = include_str!("theme.rs");
        for (key, lo, hi) in [("text", 4, 1000), ("blur", 1, 200), ("pixelate", 2, 200)] {
            assert!(src.contains(&format!("\"opts.{key}.size\" => parse_int(v, {lo}, {hi})")), "--set {key}");
            assert!(src.contains(&format!("key: \"opts.{key}.size\", values: \"{lo}..{hi}\"")), "--keys {key}");
            assert!(
                src.contains(&format!("get_i(\"{key}\", \"size\") {{ cfg.opts.{key}_size = v.clamp({lo}, {hi}); }}")),
                "load clamp {key}"
            );
        }
        assert_eq!(crate::theme::sat_i32(i64::MAX), i32::MAX);
        assert_eq!(crate::theme::sat_i32(-5), -5);
    }

    #[test]
    fn test_snapped_cursor_box_aligns_identically_with_stamped_pixels_across_zooms() {
        use crate::canvas::square_stamp_bounds;
        use crate::ui::snapped_cursor_box;

        for &zoom in &[1.0_f32, 2.0, 4.0, 8.0, 16.0] {
            let mut st = test_app(64, 64);
            st.view.zoom = zoom;
            st.view.ox = 40.0;
            st.view.oy = 30.0;
            let z = zoom as i32;

            for &(tool, size) in &[
                (ToolKind::Pencil, 1),
                (ToolKind::Pencil, 2),
                (ToolKind::Pencil, 3),
                (ToolKind::Eraser, 1),
                (ToolKind::Eraser, 4),
                (ToolKind::Eraser, 16),
            ] {
                if (size as f32 * zoom) < 6.0 {
                    assert!(
                        snapped_cursor_box(&st.view, tool, size, st.view.vx + 40, st.view.vy + 30).is_none(),
                        "{tool:?} size={size} zoom={zoom} should hide box below 6px"
                    );
                    continue;
                }
                let target_cx = 12;
                let target_cy = 15;
                let (wx0_f, wy0_f) = st.view.img_to_win(target_cx as f32, target_cy as f32);
                let wx0 = wx0_f.round() as i32;
                let wy0 = wy0_f.round() as i32;

                let expected_bounds = square_stamp_bounds(tool, target_cx as f32 + 0.5, target_cy as f32 + 0.5, size)
                    .expect("square stamp bounds");
                let (ex0_f, ey0_f) = st.view.img_to_win(expected_bounds.x0 as f32, expected_bounds.y0 as f32);
                let (ex1_f, ey1_f) = st.view.img_to_win(expected_bounds.x1 as f32, expected_bounds.y1 as f32);
                let expected_screen = (
                    ex0_f.round() as i32,
                    ey0_f.round() as i32,
                    (ex1_f - ex0_f).round() as i32,
                    (ey1_f - ey0_f).round() as i32,
                );

                // Every sub-pixel pointer position inside canvas pixel (target_cx, target_cy)
                // must snap to the exact same screen rect and match what clicking paints/erases.
                for dy in 0..z {
                    for dx in 0..z {
                        let wx = wx0 + dx;
                        let wy = wy0 + dy;
                        let got = snapped_cursor_box(&st.view, tool, size, wx, wy)
                            .expect("cursor box must appear when dia >= 6");
                        assert_eq!(
                            got, expected_screen,
                            "{tool:?} size={size} zoom={zoom} subpixel=({dx},{dy}) straddled pixel boundary"
                        );

                        // Verify actual canvas stroke stamps the exact same integer pixel rect.
                        let mut c = Canvas::new(64, 64);
                        if tool == ToolKind::Eraser {
                            fill_background(&mut c, [20, 40, 60, 255]);
                        }
                        let (ix, iy) = st.view.win_to_img(wx as f32, wy as f32);
                        c.begin_stroke(tool, ix, iy, size, (220, 10, 10));
                        c.commit_stroke();
                        let expected_rgb = if tool == ToolKind::Eraser { (255, 255, 255) } else { (220, 10, 10) };
                        let untouched_rgb = if tool == ToolKind::Eraser { (20, 40, 60) } else { (255, 255, 255) };
                        for py in (expected_bounds.y0 - 1)..=(expected_bounds.y1) {
                            for px in (expected_bounds.x0 - 1)..=(expected_bounds.x1) {
                                let inside = px >= expected_bounds.x0
                                    && px < expected_bounds.x1
                                    && py >= expected_bounds.y0
                                    && py < expected_bounds.y1;
                                assert_eq!(
                                    c.get_rgb(px, py),
                                    if inside { expected_rgb } else { untouched_rgb },
                                    "{tool:?} size={size} zoom={zoom} canvas pixel ({px},{py}) mismatch"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_highlighter_snapped_cursor_box_matches_stamped_pixels() {
        use crate::ui::snapped_cursor_box;

        let mut st = test_app(64, 64);
        st.view.zoom = 8.0;
        st.view.ox = 20.0;
        st.view.oy = 20.0;
        let size = 6;
        let (wx0_f, wy0_f) = st.view.img_to_win(20.0, 22.0);
        for (dx, dy) in [(0, 0), (3, 4), (7, 7)] {
            let wx = wx0_f.round() as i32 + dx;
            let wy = wy0_f.round() as i32 + dy;
            let (rx, ry, rw, rh) = snapped_cursor_box(&st.view, ToolKind::Highlighter, size, wx, wy).unwrap();
            assert_eq!((rx - st.view.vx - 20) % 8, 0, "left edge must snap to 8x grid");
            assert_eq!((ry - st.view.vy - 20) % 8, 0, "top edge must snap to 8x grid");
            assert_eq!(rw % 8, 0, "width must be a multiple of 8x zoom");
            assert_eq!(rh % 8, 0, "height must be a multiple of 8x zoom");

            let (ix, iy) = st.view.win_to_img(wx as f32, wy as f32);
            let mut c = Canvas::new(64, 64);
            c.begin_stroke(ToolKind::Highlighter, ix, iy, size, (255, 255, 0));
            c.commit_stroke();
            let px0 = (rx - st.view.vx - 20) / 8;
            let py0 = (ry - st.view.vy - 20) / 8;
            let px1 = px0 + rw / 8;
            let py1 = py0 + rh / 8;
            for py in (py0 - 1)..=(py1) {
                for px in (px0 - 1)..=(px1) {
                    let inside = px >= px0 && px < px1 && py >= py0 && py < py1;
                    assert_eq!(
                        c.get_rgb(px, py),
                        if inside { (255, 255, 0) } else { (255, 255, 255) },
                        "highlighter ({px},{py}) at subpixel ({dx},{dy})"
                    );
                }
            }
        }
    }

    #[test]
    fn test_rendered_pixel_highlight_box_is_grid_snapped_at_8x_and_16x() {
        use crate::ui::{render_frame, RenderState};
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;

        let mut text = TextEngine::new(None).expect("text engine");
        for &zoom in &[8.0_f32, 16.0] {
            let mut st = test_app(32, 32);
            st.active_tool = ToolKind::Pencil;
            st.cfg.opts.pencil_size = 1;
            st.cfg.grid = false;
            st.layers_panel_open = false;
            st.view.update_bounds(900, 700, st.scale, st.cfg.statusbar, st.layers_panel_open);
            st.view.zoom = zoom;
            st.view.center(st.canvas.w, st.canvas.h, st.scale);
            // Make canvas solid mid-gray so both white (255,255,255) and black (0,0,0) borders are distinct.
            fill_background(&mut st.canvas, [100, 120, 140, 255]);

            let (cx0_f, cy0_f) = st.view.img_to_win(10.0, 12.0);
            let (cx1_f, cy1_f) = st.view.img_to_win(11.0, 13.0);
            let sx0 = cx0_f.round() as i32;
            let sy0 = cy0_f.round() as i32;
            let sx1 = cx1_f.round() as i32;
            let sy1 = cy1_f.round() as i32;

            // Hover off-center near the top-left corner of pixel (10, 12): previously this
            // caused the white/black square to straddle pixels (9,11)..(10,12).
            let hover_x = sx0 + 1;
            let hover_y = sy0 + 2;
            st.cursor_win = Some((hover_x, hover_y));
            st.cursor_img = st.image_pixel_at(hover_x, hover_y);
            assert_eq!(st.cursor_img, Some((10, 12)));

            let mut surf = ShmSurface::new_offscreen(900, 700);
            render_frame(
                &mut surf,
                &mut text,
                &RenderState {
                    pal: &st.pal,
                    scale: st.scale,
                    cfg: &st.cfg,
                    canvas: &st.canvas,
                    view: &st.view,
                    active_tool: st.active_tool,
                    hover_action: None,
                    pressed_action: None,
                    cursor_win: st.cursor_win,
                    cursor_img: st.cursor_img,
                    status_note: &st.status_note,
                    open_menu: None,
                    menu_hover_idx: None,
                    shape_drag: None,
                    text_edit: None,
                    crop: None,
                    select: &st.select,
                    modal: None,
                    spin_editing: None,
                    canvas_resize_preview: None,
                    layers_panel_open: st.layers_panel_open,
                    layers_scroll: st.layers_scroll,
                    sb_drag: None,
                },
            );

            let px_rgb = |x: i32, y: i32| -> (u8, u8, u8) {
                let off = (y as usize * surf.width() as usize + x as usize) * 4;
                let p = surf.pixels();
                (p[off + 2], p[off + 1], p[off])
            };

            // Inner white border sits exactly on [sx0, sx1) x [sy0, sy1) edges;
            // outer black border sits 1px outside on [sx0 - 1, sx1] x [sy0 - 1, sy1];
            // interior remains solid canvas color (100, 120, 140).
            assert_eq!(px_rgb(sx0, sy0), (255, 255, 255), "top-left white border at zoom {zoom}");
            assert_eq!(px_rgb(sx1 - 1, sy1 - 1), (255, 255, 255), "bottom-right white border at zoom {zoom}");
            assert_eq!(px_rgb(sx0 - 1, sy0 - 1), (0, 0, 0), "top-left black outer border at zoom {zoom}");
            assert_eq!(px_rgb(sx1, sy1), (0, 0, 0), "bottom-right black outer border at zoom {zoom}");
            assert_eq!(px_rgb(sx0 + 2, sy0 + 2), (100, 120, 140), "interior untouched at zoom {zoom}");
            assert_eq!(px_rgb(sx0 - 2, sy0 + 2), (100, 120, 140), "neighbor pixel untouched at zoom {zoom}");
        }
    }

    #[test]
    fn test_save_preserves_permissions_rejects_gif_ico_and_uses_no_predictable_temps() {
        use std::os::unix::fs::PermissionsExt;

        let dir = env::temp_dir().join(format!("nfua-paint-sec-save-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut c = Canvas::new(16, 16);

        // 1. Existing file with strict 0640 permissions preserves 0640 on save, leaves no temp files.
        let png_path = dir.join("secret.png");
        fs::write(&png_path, b"placeholder").unwrap();
        fs::set_permissions(&png_path, fs::Permissions::from_mode(0o640)).unwrap();
        c.save_file_with_quality(&png_path, 92, 90).unwrap();
        let mode = fs::metadata(&png_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "existing file mode must be preserved across save");

        // 2. WebP save leaves neither art.tmp.png nor any stray temp file behind.
        let webp_path = dir.join("art.webp");
        c.save_file_with_quality(&webp_path, 92, 85).unwrap();
        assert!(!dir.join("art.tmp.png").exists());
        let left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|x| x.file_name().to_string_lossy().into_owned()))
            .collect();
        assert_eq!(left.len(), 2, "only target files should remain, found {left:?}");

        // 3. Rejects .gif and .ico without overwriting original content.
        for ext in ["gif", "ico"] {
            let p = dir.join(format!("anim.{ext}"));
            let orig = format!("ORIGINAL_{ext}_DATA").into_bytes();
            fs::write(&p, &orig).unwrap();
            assert!(requires_save_as(&p));
            assert!(save_target_needs_dialog(Some(&p), false), "Ctrl+S on .{ext} must request Save As");
            let err = c.save_file_with_quality(&p, 92, 90).unwrap_err();
            assert!(err.contains(ext), "error should name extension {ext}: {err}");
            assert_eq!(fs::read(&p).unwrap(), orig, "original .{ext} must remain untouched");
        }
        assert!(!requires_save_as(Path::new("/tmp/a.png")));
        assert!(!save_target_needs_dialog(Some(Path::new("/tmp/a.png")), false));
        assert!(save_target_needs_dialog(Some(Path::new("/tmp/a.png")), true));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_open_image_limited_rejects_fifo_and_oversized_dimensions() {
        let dir = env::temp_dir().join(format!("nfua-paint-sec-open-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Non-blocking FIFO check: must return Err immediately without hanging.
        let fifo = dir.join("hang.png");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let t0 = Instant::now();
        let err = open_image_limited(&fifo).unwrap_err();
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert!(err.contains("non-regular"), "got {err}");

        // Oversized BMP header claiming 16001 x 16001 pixels -> rejected before allocating.
        let mut bmp = vec![0u8; 54];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&(54u32).to_le_bytes());
        bmp[10..14].copy_from_slice(&(54u32).to_le_bytes());
        bmp[14..18].copy_from_slice(&(40u32).to_le_bytes());
        bmp[18..22].copy_from_slice(&(16001i32).to_le_bytes());
        bmp[22..26].copy_from_slice(&(16001i32).to_le_bytes());
        bmp[26..28].copy_from_slice(&(1u16).to_le_bytes());
        bmp[28..30].copy_from_slice(&(24u16).to_le_bytes());
        let big_bmp = dir.join("bomb.bmp");
        fs::write(&big_bmp, &bmp).unwrap();
        let derr = open_image_limited(&big_bmp).unwrap_err();
        assert!(derr.contains("limit") || derr.contains("dimension") || derr.contains("exceed"), "got {derr}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_undo_byte_budget_accounting_and_eviction() {
        use crate::canvas::{UndoEntry, MAX_UNDO_BYTES};

        let mut c = Canvas::new(4, 4);
        assert_eq!(c.total_undo_bytes(), 0);
        for i in 0..4u8 {
            c.push_undo(UndoEntry::Patch {
                name: format!("p{i}"),
                layer_idx: 0,
                rect: IRect::new(0, 0, 2, 2),
                before: vec![i; 64],
                after: vec![i + 1; 64],
            });
        }
        assert_eq!(c.undo_stack.len(), 4);
        assert_eq!(c.total_undo_bytes(), 512);
        assert_eq!(MAX_UNDO_BYTES, 2 * 1024 * 1024 * 1024);

        // Enforce a 300-byte budget: oldest entries (p0, p1) are evicted leaving p2, p3 (256 bytes).
        c.enforce_undo_budget_cap(48, 300);
        assert_eq!(c.undo_stack.len(), 2);
        assert_eq!(c.undo_stack[0].name(), "p2");
        assert_eq!(c.undo_stack[1].name(), "p3");
        assert!(c.total_undo_bytes() <= 300);
    }

    #[test]
    fn test_wheel_button_release_guard() {
        assert!(!is_wheel_button(1));
        assert!(!is_wheel_button(2));
        assert!(!is_wheel_button(3));
        for btn in 4..=7 {
            assert!(is_wheel_button(btn), "wheel button {btn} must be ignored on ButtonRelease");
        }
        assert!(!is_wheel_button(8));
    }

    #[test]
    fn test_crop_new_handle_requires_2px_drag_and_zero_drag_shapes_do_not_commit() {
        let mut st = test_app(64, 64);
        st.view.update_bounds(600, 500, st.scale, st.cfg.statusbar, false);
        st.view.zoom = 1.0;
        st.view.center(st.canvas.w, st.canvas.h, st.scale);

        // 1. Crop "new" handle: sub-2px motion must NOT overwrite existing crop rect.
        let initial_crop = IRect::new(10, 10, 50, 50);
        st.crop = Some(CropState {
            target: CropTarget::Canvas,
            bounds: IRect::new(0, 0, 64, 64),
            rect: initial_crop,
            drag_handle: Some("new".into()),
            drag_start_img: (20.0, 20.0),
            drag_start_rect: initial_crop,
            active_handle: "new".into(),
            hist: Vec::new(),
            fut: Vec::new(),
            snapped_x: None,
            snapped_y: None,
        });
        let (wx_small, wy_small) = st.view.img_to_win(21.0, 21.0);
        assert!(!st.handle_canvas_motion(wx_small.round() as i32, wy_small.round() as i32, false, false, false));
        assert_eq!(st.crop.as_ref().unwrap().rect, initial_crop);

        // Dragging >= 2px updates c.rect as expected.
        let (wx_big, wy_big) = st.view.img_to_win(36.0, 40.0);
        assert!(st.handle_canvas_motion(wx_big.round() as i32, wy_big.round() as i32, false, false, false));
        assert_eq!(st.crop.as_ref().unwrap().rect, IRect::new(20, 20, 36, 40));
        st.crop = None;

        // 2. Blur / Pixelate / Rect zero-drag clicks must NOT push undo or dirty canvas/title.
        for tool in [ToolKind::Blur, ToolKind::Pixelate, ToolKind::Rect] {
            st.canvas.undo_stack.clear();
            st.canvas.modified = false;
            st.title_dirty = false;
            st.shape_drag = Some(ShapeDrag {
                tool,
                start: (20.0, 20.0),
                cur: (20.2, 20.2),
                c1: (0, 0, 0),
                c2: (255, 255, 255),
                shift: false,
                alt: false,
            });
            assert!(st.handle_release());
            assert!(st.canvas.undo_stack.is_empty(), "{tool:?} zero-drag must not push undo");
            assert!(!st.canvas.modified, "{tool:?} zero-drag must not mark canvas modified");
            assert!(!st.title_dirty, "{tool:?} zero-drag must not mark title dirty");
        }

        // Real drag DOES commit and push undo.
        st.shape_drag = Some(ShapeDrag {
            tool: ToolKind::Blur,
            start: (10.0, 10.0),
            cur: (24.0, 24.0),
            c1: (0, 0, 0),
            c2: (255, 255, 255),
            shift: false,
            alt: false,
        });
        assert!(st.handle_release());
        assert_eq!(st.canvas.undo_stack.len(), 1);
        assert!(st.canvas.modified);
        assert!(st.title_dirty);
    }

    #[test]
    fn test_focus_out_ignores_transient_grab_and_releases_all_drags_on_normal() {
        let mut st = test_app(64, 64);
        st.space_held = true;
        st.open_menu = Some(OpenMenu {
            anchor_x: 0,
            anchor_y: 24,
            menu_index: Some(0),
            items: build_menubar_dropdown(0, &st.canvas, &st.cfg, st.active_tool, false, false),
        });
        st.menu_hover_idx = Some(1);
        st.pan_drag = Some((10, 10, 0.0, 0.0));
        st.zoom_slider_drag = true;
        st.opacity_slider_drag = true;
        st.select.drag_mode = Some(SelectDragMode::NewRect { sx: 1.0, sy: 1.0 });
        st.crop = Some(CropState {
            target: CropTarget::Canvas,
            bounds: IRect::new(0, 0, 64, 64),
            rect: IRect::new(0, 0, 64, 64),
            drag_handle: Some("move".into()),
            drag_start_img: (5.0, 5.0),
            drag_start_rect: IRect::new(0, 0, 64, 64),
            active_handle: "move".into(),
            hist: Vec::new(),
            fut: Vec::new(),
            snapped_x: None,
            snapped_y: None,
        });
        st.canvas.begin_stroke(ToolKind::Pencil, 5.0, 5.0, 1, (255, 0, 0));

        // Transient global-hotkey GRAB must leave everything untouched.
        assert!(!st.handle_focus_out(NotifyMode::GRAB));
        assert!(st.space_held);
        assert!(st.open_menu.is_some());
        assert_eq!(st.menu_hover_idx, Some(1));
        assert!(st.pan_drag.is_some());
        assert!(st.zoom_slider_drag);
        assert!(st.opacity_slider_drag);
        assert!(st.select.drag_mode.is_some());
        assert!(st.crop.as_ref().unwrap().drag_handle.is_some());
        assert!(st.canvas.active_stroke.is_some());

        // Real FocusOut (NotifyMode::NORMAL) clears menu and releases every drag/stroke cleanly.
        assert!(st.handle_focus_out(NotifyMode::NORMAL));
        assert!(!st.space_held);
        assert!(st.open_menu.is_none());
        assert!(st.menu_hover_idx.is_none());
        assert!(st.pan_drag.is_none());
        assert!(!st.zoom_slider_drag);
        assert!(!st.opacity_slider_drag);
        assert!(st.select.drag_mode.is_none());
        assert!(st.crop.as_ref().unwrap().drag_handle.is_none());
        assert!(st.canvas.active_stroke.is_none());
    }

    #[test]
    fn test_scale_change_preserves_canvas_and_clears_transient_drags() {
        use nfua_common_rs::monitor_scale::WindowScaleValue;
        let mut st = test_app(128, 96);
        st.active_tool = ToolKind::Brush;
        st.canvas.begin_stroke(ToolKind::Pencil, 10.0, 12.0, 2, (200, 30, 40));
        let before_px = st.canvas.get_rgba(10, 12);
        st.hover_action = Some(HitAction::Tool(ToolKind::Brush));
        st.zoom_slider_drag = true;
        st.pan_drag = Some((1, 2, 0.0, 0.0));

        let mut ws = WindowScale::detached(9, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws.apply(WindowScaleValue { pct, gen: 1, monitor: 1 }).expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            let w = (1280.0 * ch.new).round() as i32;
            let h = (820.0 * ch.new).round() as i32;
            st.apply_scale_change(ch.new, w, h);
            assert!((st.scale - ch.new).abs() < 1e-4);
            assert!(st.hover_action.is_none());
            assert!(!st.zoom_slider_drag);
            assert!(st.pan_drag.is_none());
            assert_eq!(st.active_tool, ToolKind::Brush);
            assert_eq!(st.canvas.get_rgba(10, 12), before_px);
        }
        let src = include_str!("lib.rs");
        let code = src.split("\n#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, root, win, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
    }

    #[test]
    fn test_paste_onto_layer1_preserves_bg_thumbnail_opacity_alpha_and_undo() {
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;

        let mut text = TextEngine::new(None).expect("text engine");
        let mut st = test_app(64, 64);
        // Paint Background solid red so it's distinct from the pasted 2nd image.
        for px in st.canvas.layers[0].rgba.as_chunks_mut::<4>().0 {
            *px = [220, 30, 30, 255];
        }
        st.canvas.untouched = false;
        st.canvas.recomposite_all();

        // Click '+' to add Layer 1 and select Layer 1.
        let l1 = st.canvas.add_layer(None);
        assert_eq!(l1, 1);
        st.canvas.set_active_layer(l1);
        assert_eq!(st.canvas.active_layer, 1);
        assert!(st.canvas.layers[1].rgba.iter().all(|&b| b == 0));

        // Build a 32x32 2nd image with opaque blue, semi-transparent green, and transparent pixels.
        let pw = 32u32;
        let ph = 32u32;
        let mut img2 = vec![0u8; (pw * ph * 4) as usize];
        for y in 0..ph {
            for x in 0..pw {
                let i = ((y * pw + x) * 4) as usize;
                img2[i..i + 4].copy_from_slice(&[20, 80, 240, 255]);
            }
        }
        // Pixel (1, 0): semi-transparent green; pixel (2, 0): fully transparent.
        img2[4..8].copy_from_slice(&[0, 200, 0, 128]);
        img2[8..12].copy_from_slice(&[0, 0, 0, 0]);

        // Paste onto Layer 1!
        st.paste_rgba(pw, ph, img2, "Paste", true, &mut text);
        assert_eq!(st.canvas.active_layer, 1);
        assert!(st.select.floating.is_some(), "paste must create floating piece on Layer 1");

        // Thumbnail for Layer 1 MUST immediately show the pasted blue pixels even before commit!
        let mut thumb_surf = ShmSurface::new_offscreen(64, 64);
        ui::draw_layer_thumbnail(
            &mut thumb_surf,
            &st.canvas.layers[1],
            st.select.floating.as_ref(),
            st.canvas.w,
            st.canvas.h,
            0,
            0,
            32,
            32,
        );
        // Top-left of 32x32 thumbnail maps into (0..32, 0..32) of 64x64 canvas -> BGR = (240, 80, 20).
        let th_px = &thumb_surf.pixels()[0..4];
        assert_eq!(th_px, &[240, 80, 20, 255], "Layer 1 thumbnail must update immediately on paste");

        // Move floating piece to (16, 16) and commit onto Layer 1.
        if let Some(ref mut fp) = st.select.floating {
            fp.x = 16;
            fp.y = 16;
        }
        st.commit_pending(&mut text);
        assert!(st.select.floating.is_none());
        assert_eq!(st.canvas.active_layer, 1);

        // Verify Layer 1 received the 2nd image with full alpha fidelity.
        let l1_at = |c: &Canvas, x: u32, y: u32| -> [u8; 4] {
            let i = ((y * c.w + x) * 4) as usize;
            let b = &c.layers[1].rgba;
            [b[i], b[i + 1], b[i + 2], b[i + 3]]
        };
        assert_eq!(l1_at(&st.canvas, 16, 16), [20, 80, 240, 255]);
        assert_eq!(l1_at(&st.canvas, 17, 16), [0, 200, 0, 128]);
        assert_eq!(l1_at(&st.canvas, 18, 16), [0, 0, 0, 0]);
        assert_eq!(l1_at(&st.canvas, 0, 0), [0, 0, 0, 0]);

        // Verify Background remained 100% intact red everywhere!
        for px in st.canvas.layers[0].rgba.as_chunks::<4>().0 {
            assert_eq!(*px, [220, 30, 30, 255]);
        }

        // Verify composited output and Layer 1 opacity slider!
        assert_eq!(st.canvas.get_rgba(16, 16), [20, 80, 240, 255]);
        assert_eq!(st.canvas.get_rgba(0, 0), [220, 30, 30, 255]);
        st.canvas.set_layer_opacity(1, 128);
        let blended = st.canvas.get_rgba(16, 16);
        assert!(blended[0] > 90 && blended[0] < 140, "expected ~50% red bleed: {blended:?}");
        assert!(blended[2] > 110 && blended[2] < 160, "expected ~50% blue: {blended:?}");

        // Undo restores empty Layer 1 while keeping Background intact!
        st.do_undo();
        assert_eq!(st.canvas.layers.len(), 2);
        assert!(st.canvas.layers[1].rgba.iter().all(|&b| b == 0), "Undo must restore empty Layer 1");
        assert_eq!(&st.canvas.layers[0].rgba[0..4], &[220, 30, 30, 255]);

        // Redo brings pasted Layer 1 back!
        st.do_redo(&mut text);
        assert_eq!(l1_at(&st.canvas, 16, 16), [20, 80, 240, 255]);
    }

    #[test]
    fn test_paste_oversized_image_onto_layer1_single_step_undo() {
        use nfua_common_rs::text::TextEngine;

        let mut text = TextEngine::new(None).expect("text engine");
        let mut st = test_app(32, 32);
        for px in st.canvas.layers[0].rgba.as_chunks_mut::<4>().0 {
            *px = [200, 40, 40, 255];
        }
        st.canvas.untouched = false;
        st.canvas.recomposite_all();

        let l1 = st.canvas.add_layer(None);
        assert_eq!(l1, 1);

        // Paste a larger 96x64 image onto Layer 1.
        let mut big = vec![0u8; 96 * 64 * 4];
        for px in big.as_chunks_mut::<4>().0 {
            *px = [30, 160, 250, 255];
        }
        st.paste_rgba(96, 64, big, "Paste", true, &mut text);
        assert_eq!((st.canvas.w, st.canvas.h), (96, 64));
        st.commit_pending(&mut text);
        assert_eq!(st.canvas.get_rgba(90, 60), [30, 160, 250, 255]);
        assert_eq!(&st.canvas.layers[0].rgba[0..4], &[200, 40, 40, 255]);

        // A SINGLE Undo must restore BOTH empty Layer 1 AND original 32x32 canvas size!
        st.do_undo();
        assert_eq!((st.canvas.w, st.canvas.h), (32, 32));
        assert_eq!(st.canvas.layers.len(), 2);
        assert!(st.canvas.layers[1].rgba.iter().all(|&b| b == 0));
        assert!(st.select.rect.is_none(), "undoing committed FullStack paste must clear stale select.rect");
    }

    #[test]
    fn test_undo_committed_paste_clears_stale_select_rect() {
        use nfua_common_rs::text::TextEngine;

        let mut text = TextEngine::new(None).expect("text engine");
        let mut st = test_app(64, 64);
        st.canvas.untouched = false;
        let patch = vec![255u8; 20 * 20 * 4];
        st.paste_rgba(20, 20, patch, "Paste", false, &mut text);
        st.commit_pending(&mut text);
        assert_eq!(st.select.rect, Some(IRect::new(0, 0, 20, 20)));

        // Undoing the committed FullStack paste clears the stale selection marquee.
        st.do_undo();
        assert!(st.select.rect.is_none());
        assert!(st.select.lasso.is_none());
        assert!(st.select.free_pts.is_empty());

        // Undoing a regular Patch operation keeps an active user selection rect intact.
        st.select.rect = Some(IRect::new(4, 4, 24, 24));
        st.canvas.commit_shape(
            ToolKind::Rect,
            (6.0, 6.0),
            (18.0, 18.0),
            2,
            (255, 0, 0),
            (255, 255, 255),
            ShapeMode::Outline,
            false,
        );
        st.do_undo();
        assert_eq!(st.select.rect, Some(IRect::new(4, 4, 24, 24)));
    }
}
