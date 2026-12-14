//! Native 200% HiDPI MIT-SHM modal dialogs for NFUA File Explorer:
//! - About & Shortcuts (via `nfua_common_rs::dialogs::show_about_dialog`, strict 90° sharp 3×3 logo)
//! - Copy / Move / Archive Progress Dialog (Pause/Resume, Cancel, Speed Graph)
//! - File / Folder / Drive Properties Dialog (with modern anti-aliased storage donut gauge)
//! - R8 DaVinci Resolve Converter Dialog
//! - R10 BitLocker / LUKS Unlock Drive Dialog

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use nfua_common_rs::config;
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme;
use nfua_common_rs::{window_geom, x11};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, EventMask, InputFocus, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu;
use nfua_common_rs::icon_loader::IconLoader;

use crate::map_input::{self, FieldKey, FieldKind};
use crate::render::LineEditState;
use crate::fs_ops::{
    self, ChecksumJob, DirEntryItem, DriveInfo, FileJobHandle, ResolveJobHandle,
};
use crate::icons::ExplorerIcons;
use crate::theme_pal::{ExplorerPalette, Rgb};

pub(crate) const XK_BACKSPACE: u32 = 0xff08;
pub(crate) const XK_TAB: u32 = 0xff09;
#[allow(dead_code)]
pub(crate) const XK_ISO_LEFT_TAB: u32 = 0xfe20;
const XK_HOME: u32 = 0xff50;
const XK_END: u32 = 0xff57;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_SPACE: u32 = 0x0020;

pub(crate) fn sp(logical: i32, scale: f32) -> i32 {
    ((logical as f32) * scale).round() as i32
}

fn dyn_btn_w(text: &mut TextEngine, label: &str, min_log: i32, scale: f32) -> i32 {
    (text.measure_width(label, 12.0, scale, FontRole::UiRegular) + sp(24, scale)).max(sp(min_log, scale))
}

fn max_label_w(text: &mut TextEngine, labels: &[&str], logical_px: f32, scale: f32) -> i32 {
    labels
        .iter()
        .map(|s| text.measure_width(s, logical_px, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_text_top(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    top_y: i32,
    max_x: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) {
    let (asc, _, _) = text.line_metrics(logical_px, scale, role);
    surf.draw_text(text, x, top_y + asc, max_x, s, logical_px, scale, role, col);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    hovered: bool,
    primary: bool,
    enabled: bool,
    scale: f32,
) {
    let bg = if !enabled {
        pal.button
    } else if hovered {
        pal.button_hover
    } else {
        pal.button
    };
    let border = if !enabled {
        pal.border
    } else if primary {
        pal.accent
    } else if hovered {
        pal.button_border_hover
    } else {
        pal.button_border
    };
    let bw = if primary && enabled { sp(2, scale) } else { sp(1, scale).max(1) };
    surf.fill_rect(x, y, w, h, bg);
    surf.stroke_rect(x, y, w, h, bw, border);
    let fg = if enabled { pal.text } else { pal.disabled };
    let tw = text.measure_width(label, 12.0, scale, FontRole::UiRegular);
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let tx = x + (w - tw) / 2;
    let by = y + (h + asc - desc) / 2;
    surf.draw_text(text, tx, by, x + w - 2, label, 12.0, scale, FontRole::UiRegular, fg);
}

pub(crate) fn hit_rect(px: i32, py: i32, r: (i32, i32, i32, i32)) -> bool {
    px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3
}

pub(crate) struct ModalWin<'a> {
    pub(crate) conn: &'a RustConnection,
    pub(crate) parent: Window,
    pub(crate) win: Window,
    pub(crate) gc: u32,
    pub(crate) depth: u8,
    pub(crate) wm_delete: u32,
    pub(crate) surf: ShmSurface,
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) w: i32,
    pub(crate) h: i32,
}

impl<'a> ModalWin<'a> {
    pub(crate) fn open(
        conn: &'a RustConnection,
        screen_num: usize,
        parent: Window,
        title: &str,
        w_log: i32,
        h_log: i32,
        scale: f32,
    ) -> Result<Self, String> {
        Self::open_with_class(
            conn,
            screen_num,
            parent,
            title,
            w_log,
            h_log,
            scale,
            "nfua-explorer",
            "NfuaExplorerDialog",
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_with_class(
        conn: &'a RustConnection,
        screen_num: usize,
        parent: Window,
        title: &str,
        w_log: i32,
        h_log: i32,
        scale: f32,
        wm_instance: &str,
        wm_class: &str,
    ) -> Result<Self, String> {
        let screen = &conn.setup().roots[screen_num];
        let w = sp(w_log, scale);
        let h = sp(h_log, scale);
        let centered = (
            (screen.width_in_pixels as i32 - w) / 2,
            (screen.height_in_pixels as i32 - h) / 2,
        );
        let (px, py) = if parent != 0 {
            window_geom::query_outer_geometry(conn, screen.root, parent)
                .map(|(ox, oy, ow, oh)| (ox + (ow as i32 - w) / 2, oy + (oh as i32 - h) / 2))
                .unwrap_or(centered)
        } else {
            centered
        };
        let (x, y, cw, ch) = window_geom::clamp_to_workarea(conn, screen_num, px, py, w as u32, h as u32, w as u32, h as u32);
        let zfw = window_geom::create_zero_flicker_window(
            conn,
            screen_num,
            x,
            y,
            cw,
            ch,
            cw,
            ch,
            Some((cw, ch)),
            EventMask::EXPOSURE
                | EventMask::KEY_PRESS
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::LEAVE_WINDOW
                | EventMask::STRUCTURE_NOTIFY,
        )?;
        window_geom::set_window_title(conn, zfw.window, title);
        window_geom::set_wm_class(conn, zfw.window, wm_instance, wm_class);
        if parent != 0 {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                zfw.window,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[parent],
            );
        }
        let mut surf = ShmSurface::new(conn);
        surf.ensure_size(conn, cw, ch);
        Ok(Self {
            conn,
            parent,
            win: zfw.window,
            gc: zfw.gc,
            depth: zfw.depth,
            wm_delete: zfw.wm_delete_window,
            surf,
            x,
            y,
            w: cw as i32,
            h: ch as i32,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_placed(
        conn: &'a RustConnection,
        screen_num: usize,
        parent: Window,
        title: &str,
        x: i32,
        y: i32,
        cw: u32,
        ch: u32,
        wm_instance: &str,
        wm_class: &str,
    ) -> Result<Self, String> {
        let zfw = window_geom::create_zero_flicker_window(
            conn,
            screen_num,
            x,
            y,
            cw,
            ch,
            cw,
            ch,
            Some((cw, ch)),
            EventMask::EXPOSURE
                | EventMask::KEY_PRESS
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::LEAVE_WINDOW
                | EventMask::STRUCTURE_NOTIFY,
        )?;
        window_geom::set_window_title(conn, zfw.window, title);
        window_geom::set_wm_class(conn, zfw.window, wm_instance, wm_class);
        if let (Ok(Ok(wt)), Ok(Ok(wd))) = (
            conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE").map(|c| c.reply()),
            conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DIALOG")
                .map(|c| c.reply()),
        ) {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                zfw.window,
                wt.atom,
                AtomEnum::ATOM,
                &[wd.atom],
            );
        }
        if parent != 0 {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                zfw.window,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[parent],
            );
        }
        let mut surf = ShmSurface::new(conn);
        surf.ensure_size(conn, cw, ch);
        Ok(Self {
            conn,
            parent,
            win: zfw.window,
            gc: zfw.gc,
            depth: zfw.depth,
            wm_delete: zfw.wm_delete_window,
            surf,
            x,
            y,
            w: cw as i32,
            h: ch as i32,
        })
    }

    fn resize(&mut self, w_log: i32, h_log: i32, scale: f32) {
        let nw = sp(w_log, scale).max(1) as u32;
        let nh = sp(h_log, scale).max(1) as u32;
        if self.w == nw as i32 && self.h == nh as i32 {
            return;
        }
        window_geom::apply_normal_hints(
            self.conn,
            self.win,
            self.x,
            self.y,
            nw,
            nh,
            nw,
            nh,
            Some((nw, nh)),
        );
        let aux = ConfigureWindowAux::new().width(nw).height(nh);
        let _ = self.conn.configure_window(self.win, &aux);
        self.surf.ensure_size(self.conn, nw, nh);
        self.w = nw as i32;
        self.h = nh as i32;
    }

    pub(crate) fn show(&mut self) {
        let _ = self.surf.present(self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.map_window(self.win);
        let _ = self.surf.present(self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
    }

    pub(crate) fn present(&mut self) {
        let _ = self.surf.present(self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
    }
}

/// Only the dialog's own focus (or `None`: no window would get keys at all) goes back to the
/// parent. `PointerRoot` already follows the pointer, and any other window keeps what it has.
fn modal_focus_should_return(focus: Window, modal: Window) -> bool {
    focus == modal || focus == x11rb::NONE
}

impl Drop for ModalWin<'_> {
    fn drop(&mut self) {
        // Hand the keyboard back only when this dialog itself has it: a copy window that closes
        // by itself must not pull the focus out of the program the user is typing in.
        let restore_focus = self.parent != 0
            && self
                .conn
                .get_input_focus()
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|f| modal_focus_should_return(f.focus, self.win));
        self.surf.release(self.conn);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        if restore_focus {
            let _ = self.conn.set_input_focus(
                InputFocus::POINTER_ROOT,
                self.parent,
                x11rb::CURRENT_TIME,
            );
        }
        let _ = self.conn.flush();
        shm_surface::trim_heap();
    }
}

// ---------------------------------------------------------------------------
// 1. About & Keyboard Shortcuts (shared nfua_common_rs::dialogs)
// ---------------------------------------------------------------------------

pub fn show_about(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    repaint_parent: &mut dyn FnMut(),
) {
    let app_name = i18n::tr("File Explorer");
    let summary = i18n::tr(
        "Fast, native tabbed file manager for NFUA OS with archive, search, and media tools.",
    );
    let s0 = i18n::tr("Back / forward (also Backspace)");
    let s1 = i18n::tr("Up one folder (or double-click empty space)");
    let s2 = i18n::tr("Edit address bar");
    let s3 = i18n::tr("Focus live search box");
    let s4 = i18n::tr("Refresh folder");
    let s5 = i18n::tr("New tab / close tab (Ctrl+Tab: next tab)");
    let s6 = i18n::tr("Rename / new folder");
    let s7 = i18n::tr("Move to Recycle Bin / permanent delete");
    let s8 = i18n::tr("Copy / cut / paste (Ctrl+Shift+C: copy path)");
    let s9 = i18n::tr("Undo / redo file action");
    let s10 = i18n::tr("Properties / select all");
    let s11 = i18n::tr("Toggle hidden items / About & Shortcuts");
    let shortcuts = [
        ("Alt+Left / Alt+Right", s0),
        ("Alt+Up", s1),
        ("Ctrl+L / Alt+D", s2),
        ("Ctrl+E / Ctrl+F", s3),
        ("F5 / Ctrl+R", s4),
        ("Ctrl+T / Ctrl+W", s5),
        ("F2 / Ctrl+Shift+N", s6),
        ("Del / Shift+Del", s7),
        ("Ctrl+C / Ctrl+X / Ctrl+V", s8),
        ("Ctrl+Z / Ctrl+Y", s9),
        ("Alt+Enter / Ctrl+A", s10),
        ("Ctrl+H / F1", s11),
    ];
    let info = AboutInfo {
        app_name,
        version: env!("CARGO_PKG_VERSION"),
        summary,
        bullets: &[
            "Tabbed browsing, Fast Access pins, clickable breadcrumb bar, and My PC drive bars",
            "Background copy and move operations with pause, speed graph, and Ctrl+Z undo",
            "Create and extract ZIP, 7z, and TAR archives; R8 DaVinci Resolve converter",
            "R10 BitLocker & LUKS encrypted drive unlock and AppImage Allow & Run",
        ],
        shortcuts: &shortcuts,
        footer: "NFUA OS",
    };
    dialogs::show_about_dialog(conn, screen_num, parent, text, scale, light, &info, repaint_parent);
}

// ---------------------------------------------------------------------------
// 2. Copy / Move / Archive Progress Dialog (Modal + Standalone Top-Level)
// ---------------------------------------------------------------------------

/// The copy window's own settings (`explorer/copydialog.json`, edited in Settings).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CopyDialogPrefs {
    /// Open with the speed graph; the last choice in the window is remembered.
    more_details: bool,
    /// Plain window: progress bar only, no details view.
    classic: bool,
}

impl CopyDialogPrefs {
    fn path() -> PathBuf {
        crate::config_path().with_file_name("copydialog.json")
    }

    fn load() -> Self {
        Self::load_from(&Self::path())
    }

    fn load_from(path: &Path) -> Self {
        let map = config::read(path);
        // Missing keys mean what the Settings page shows for them
        let flag = |key: &str, default: bool| map.get(key).and_then(|v| v.as_bool()).unwrap_or(default);
        Self {
            more_details: flag("more_details", true),
            classic: flag("classic", false),
        }
    }

    fn save_more_details(on: bool) {
        if fs_ops::is_automated_session() {
            return;
        }
        let mut change = serde_json::Map::new();
        change.insert("more_details".into(), serde_json::Value::Bool(on));
        let _ = config::merge_write(&Self::path(), &change, &[], true);
    }
}

/// Blend a single pixel in `ShmSurface`'s BGRA buffer with alpha `0..=255`.
#[inline]
fn blend_px_bgra(surf: &mut ShmSurface, x: i32, y: i32, col: Rgb, alpha: u8) {
    if alpha == 0 || x < 0 || y < 0 {
        return;
    }
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if x >= w || y >= h {
        return;
    }
    let idx = ((y * w + x) * 4) as usize;
    let pix = surf.pixels_mut();
    if idx + 3 >= pix.len() {
        return;
    }
    if alpha == 255 {
        pix[idx] = col.2;
        pix[idx + 1] = col.1;
        pix[idx + 2] = col.0;
        pix[idx + 3] = 255;
        return;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    pix[idx] = ((col.2 as u32 * a + pix[idx] as u32 * inv + 127) / 255) as u8;
    pix[idx + 1] = ((col.1 as u32 * a + pix[idx + 1] as u32 * inv + 127) / 255) as u8;
    pix[idx + 2] = ((col.0 as u32 * a + pix[idx + 2] as u32 * inv + 127) / 255) as u8;
    pix[idx + 3] = 255;
}

/// Draw a crisp anti-aliased line segment between `(x0, y0)` and `(x1, y1)` with radius `half_w`.
fn draw_aa_segment(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
    col: Rgb,
) {
    let half = (thickness * 0.5).max(0.5);
    let pad = (half + 1.5).ceil() as i32;
    let min_x = x0.min(x1).floor() as i32 - pad;
    let max_x = x0.max(x1).ceil() as i32 + pad;
    let min_y = y0.min(y1).floor() as i32 - pad;
    let max_y = y0.max(y1).ceil() as i32 + pad;
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len2 = dx * dx + dy * dy;
    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            let fy = py as f32 + 0.5;
            let t = if len2 > 1e-6 {
                (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cx = x0 + dx * t;
            let cy = y0 + dy * t;
            let d = (fx - cx).hypot(fy - cy);
            let cov = (half + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.01 {
                blend_px_bgra(surf, px, py, col, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Draw a crisp anti-aliased circle outline centered at `(cx, cy)` with radius `r`.
fn draw_aa_circle_ring(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    r: f32,
    stroke: f32,
    col: Rgb,
) {
    let half = (stroke * 0.5).max(0.5);
    let bound = (r + half + 2.0).ceil() as i32;
    let x0 = cx.floor() as i32 - bound;
    let x1 = cx.ceil() as i32 + bound;
    let y0 = cy.floor() as i32 - bound;
    let y1 = cy.ceil() as i32 + bound;
    for py in y0..=y1 {
        for px in x0..=x1 {
            let d = ((px as f32 + 0.5 - cx).hypot(py as f32 + 0.5 - cy) - r).abs();
            let cov = (half + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.01 {
                blend_px_bgra(surf, px, py, col, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Draw a sleek hoverable vector icon button for Copy Progress Dialog actions
/// (`kind`: `0` = Pause bars, `1` = Resume/Play triangle, `2` = Cancel `×`).
#[allow(clippy::too_many_arguments)]
fn draw_copy_icon_btn(
    surf: &mut ShmSurface,
    pal: &ExplorerPalette,
    rect: (i32, i32, i32, i32),
    kind: u8,
    hovered: bool,
    scale: f32,
) {
    let (x, y, w, h) = rect;
    let t1 = sp(1, scale).max(1);
    let is_cancel = kind == 2;
    if hovered {
        let bg = if is_cancel { pal.close_hover } else { pal.button_hover };
        let bdr = if is_cancel { pal.close_hover } else { pal.button_border_hover };
        surf.fill_rect(x, y, w, h, bg);
        surf.stroke_rect(x, y, w, h, t1, bdr);
    } else {
        // Ultra-clean hairline outline on idle (flat minimal aesthetic)
        surf.stroke_rect(x, y, w, h, t1, pal.rule);
    }
    let fg = if hovered && is_cancel {
        (0xff, 0xff, 0xff)
    } else {
        pal.text
    };
    let cx = x as f32 + w as f32 * 0.5;
    let cy = y as f32 + h as f32 * 0.5;
    match kind {
        0 => {
            // Pause: two sleek centered vertical bars
            let bar_w = sp(2, scale).max(2);
            let bar_h = sp(11, scale).max(6);
            let gap = sp(4, scale).max(2);
            let top = y + (h - bar_h) / 2;
            let lx = x + (w - bar_w * 2 - gap) / 2;
            surf.fill_rect(lx, top, bar_w, bar_h, fg);
            surf.fill_rect(lx + bar_w + gap, top, bar_w, bar_h, fg);
        }
        1 => {
            // Resume / Play: crisp filled right-pointing triangle
            let tri_h = (11.0 * scale).max(6.0);
            let tri_w = (9.0 * scale).max(5.0);
            let x_left = cx - tri_w * 0.42;
            let x_right = x_left + tri_w;
            let y_top = cy - tri_h * 0.5;
            let y_bot = cy + tri_h * 0.5;
            let py0 = y_top.floor() as i32 - 1;
            let py1 = y_bot.ceil() as i32 + 1;
            let px0 = x_left.floor() as i32 - 1;
            let px1 = x_right.ceil() as i32 + 1;
            for py in py0..=py1 {
                let fy = py as f32 + 0.5;
                if fy < y_top - 0.5 || fy > y_bot + 0.5 {
                    continue;
                }
                let t = ((fy - cy).abs() / (tri_h * 0.5)).clamp(0.0, 1.0);
                let edge_r = x_left + tri_w * (1.0 - t);
                let cov_y = ((tri_h * 0.5 + 0.5) - (fy - cy).abs()).clamp(0.0, 1.0);
                for px in px0..=px1 {
                    let fx = px as f32 + 0.5;
                    let cov_l = (fx - x_left + 0.5).clamp(0.0, 1.0);
                    let cov_r = (edge_r - fx + 0.5).clamp(0.0, 1.0);
                    let cov = cov_y * cov_l.min(cov_r);
                    if cov > 0.01 {
                        blend_px_bgra(surf, px, py, fg, (cov * 255.0).round() as u8);
                    }
                }
            }
        }
        _ => {
            // Cancel: crisp anti-aliased diagonal X
            let r = 4.6 * scale;
            let stroke = (1.5 * scale).max(1.2);
            draw_aa_segment(surf, cx - r, cy - r, cx + r, cy + r, stroke, fg);
            draw_aa_segment(surf, cx + r, cy - r, cx - r, cy + r, stroke, fg);
        }
    }
}

/// Draw the flat circular chevron + text toggle (`More details` / `Fewer details`).
#[allow(clippy::too_many_arguments)]
fn draw_copy_details_toggle(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    rect: (i32, i32, i32, i32),
    expanded: bool,
    hovered: bool,
    scale: f32,
) {
    let (x, y, w, h) = rect;
    let t1 = sp(1, scale).max(1);
    if hovered {
        surf.fill_rect(x, y, w, h, pal.button_hover);
        surf.stroke_rect(x, y, w, h, t1, pal.rule);
    }
    let rad = 8.0 * scale;
    let ccx = x as f32 + sp(12, scale) as f32;
    let ccy = y as f32 + h as f32 * 0.5;
    let ring_col = if hovered { pal.text } else { pal.dim };
    draw_aa_circle_ring(surf, ccx, ccy, rad, (1.15 * scale).max(1.0), ring_col);

    // Drawn up or down chevron centered inside the circle
    let cw = 3.6 * scale;
    let ch = 2.0 * scale;
    let stroke = (1.35 * scale).max(1.1);
    let chev_col = pal.text;
    if expanded {
        // Up chevron (^)
        draw_aa_segment(surf, ccx - cw, ccy + ch * 0.65, ccx, ccy - ch * 1.05, stroke, chev_col);
        draw_aa_segment(surf, ccx, ccy - ch * 1.05, ccx + cw, ccy + ch * 0.65, stroke, chev_col);
    } else {
        // Down chevron (v)
        draw_aa_segment(surf, ccx - cw, ccy - ch * 0.65, ccx, ccy + ch * 1.05, stroke, chev_col);
        draw_aa_segment(surf, ccx, ccy + ch * 1.05, ccx + cw, ccy - ch * 0.65, stroke, chev_col);
    }

    let lbl = if expanded {
        i18n::tr("Fewer details")
    } else {
        i18n::tr("More details")
    };
    let (asc, desc, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let by = y + (h + asc - desc) / 2;
    let tx = x + sp(26, scale);
    surf.draw_text(
        text,
        tx,
        by,
        x + w - sp(4, scale),
        lbl,
        11.5,
        scale,
        FontRole::UiRegular,
        if hovered { pal.text } else { pal.dim },
    );
}

/// Smoothly sample a speed history deque at normalized position `u in 0.0..=1.0`
/// using cosine interpolation so curves are silky smooth even with few samples.
fn sample_speed_smooth(samples: &[f64], u: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    if samples.len() == 1 {
        return samples[0].max(0.0);
    }
    let pos = u.clamp(0.0, 1.0) * (samples.len() - 1) as f64;
    let i0 = (pos.floor() as usize).min(samples.len() - 1);
    let i1 = (i0 + 1).min(samples.len() - 1);
    let frac = pos - i0 as f64;
    let smooth = (1.0 - (frac * std::f64::consts::PI).cos()) * 0.5;
    (samples[i0] * (1.0 - smooth) + samples[i1] * smooth).max(0.0)
}

/// Format the speed caption for the Copy Progress Dialog, checking `paused` BEFORE `spd > 0`.
pub(crate) fn copy_dialog_speed_caption(paused: bool, spd: u64) -> String {
    if paused {
        i18n::tr("Speed: Paused").to_string()
    } else if spd > 0 {
        format!("{} {}/s", i18n::tr("Speed:"), fs_ops::fmt_size(spd))
    } else {
        i18n::tr("Speed: Calculating...").to_string()
    }
}

#[allow(clippy::too_many_arguments)]
fn confirm_cancel_active_transfer(
    conn: &RustConnection,
    screen_num: usize,
    dlg: &mut ModalWin<'_>,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    job: &Arc<FileJobHandle>,
    repaint_parent: &mut dyn FnMut(),
) -> bool {
    if !job.active.load(Ordering::Relaxed) || job.cancelled.load(Ordering::Relaxed) {
        return true;
    }
    let was_paused = job.paused.load(Ordering::Relaxed);
    if !was_paused {
        job.set_paused(true);
    }
    let is_en = i18n::current_locale() == "en";
    let dlg_win = dlg.win;
    let mut repaint_both = || {
        repaint_parent();
        dlg.present();
    };
    let confirmed = dialogs::show_confirm_dialog(
        conn,
        screen_num,
        dlg_win,
        text,
        scale,
        pal.light,
        &ConfirmOpts {
            title: if is_en { "Cancel operation" } else { "Скасувати операцію" },
            heading: if is_en {
                "Cancel this file operation?"
            } else {
                "Скасувати операцію з файлами?"
            },
            body: if is_en {
                "The transfer is still in progress. Stop it now?"
            } else {
                "Передачу ще не завершено. Зупинити її зараз?"
            },
            confirm_label: if is_en { "Cancel transfer" } else { "Скасувати" },
            cancel_label: if is_en { "Continue" } else { "Продовжити" },
            danger: true,
        },
        &mut repaint_both,
    );
    if confirmed {
        job.cancelled.store(true, Ordering::SeqCst);
        job.paused.store(false, Ordering::SeqCst);
        job.speed_bps.store(0, Ordering::Relaxed);
        let _ = conn.unmap_window(dlg.win);
        let _ = conn.flush();
        true
    } else {
        if !was_paused {
            job.set_paused(false);
        }
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn run_copy_progress_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    wm_instance: &str,
    wm_class: &str,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    job: &Arc<FileJobHandle>,
    repaint_parent: &mut dyn FnMut(),
) {
    const W_LOG: i32 = 436;
    const H_COMPACT: i32 = 212;
    const H_DETAILS: i32 = 304;

    let prefs = CopyDialogPrefs::load();
    let mut more_details = prefs.more_details && !prefs.classic;
    let init_verb = i18n::tr(job.kind.verb());
    let init_title = format!("{init_verb}...");
    let Ok(mut dlg) = ModalWin::open_with_class(
        conn,
        screen_num,
        parent,
        &init_title,
        W_LOG,
        if more_details { H_DETAILS } else { H_COMPACT },
        scale,
        wm_instance,
        wm_class,
    ) else {
        return;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut hover_btn = 0u8;
    let mut armed_btn = 0u8;
    let mut mapped = false;
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    let mut last_title = init_title;
    let more_w = sp(124, scale).max(
        text.measure_width(i18n::tr("More details"), 11.5, scale, FontRole::UiRegular)
            .max(text.measure_width(i18n::tr("Fewer details"), 11.5, scale, FontRole::UiRegular))
            + sp(34, scale),
    );

    let action_rects = |w: i32, h: i32| {
        let pad = sp(18, scale);
        let btn_sz = sp(30, scale);
        let btn_y = sp(40, scale);
        let r_cancel = (w - pad - btn_sz, btn_y, btn_sz, btn_sz);
        let r_pause = (r_cancel.0 - sp(14, scale) - btn_sz, btn_y, btn_sz, btn_sz);
        let r_more = (pad - sp(4, scale), h - sp(34, scale), more_w, sp(24, scale));
        (r_pause, r_cancel, r_more)
    };

    'dlg_loop: while job.active.load(Ordering::SeqCst) {
        let mut need_draw = last_draw.elapsed() >= Duration::from_millis(60);
        if job.pending_question().is_some() {
            answer_archive_question(conn, screen_num, dlg.win, text, pal, scale, job, repaint_parent);
            need_draw = true;
        }
        let mut need_parent = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if parent != 0 && e.window == parent {
                        need_parent = true;
                    } else if e.window == dlg.win {
                        need_draw = true;
                    }
                }
                Event::LeaveNotify(l) if l.event == dlg.win => {
                    if hover_btn != 0 {
                        hover_btn = 0;
                        need_draw = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete {
                        if confirm_cancel_active_transfer(
                            conn,
                            screen_num,
                            &mut dlg,
                            text,
                            pal,
                            scale,
                            job,
                            repaint_parent,
                        ) {
                            break 'dlg_loop;
                        }
                        need_draw = true;
                    }
                }
                Event::KeyPress(kp) => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        if confirm_cancel_active_transfer(
                            conn,
                            screen_num,
                            &mut dlg,
                            text,
                            pal,
                            scale,
                            job,
                            repaint_parent,
                        ) {
                            break 'dlg_loop;
                        }
                        need_draw = true;
                    } else if matches!(ks, XK_SPACE | 0x0070 | 0x0050 | 0x06da | 0x06fa) {
                        let prev = job.paused.load(Ordering::Relaxed);
                        job.set_paused(!prev);
                        need_draw = true;
                    }
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let mx = m.event_x as i32;
                    let my = m.event_y as i32;
                    let (r_pause, r_cancel, r_more) = action_rects(dlg.w, dlg.h);
                    let nh = if hit_rect(mx, my, r_pause) {
                        1
                    } else if hit_rect(mx, my, r_cancel) {
                        2
                    } else if !prefs.classic && hit_rect(mx, my, r_more) {
                        3
                    } else {
                        0
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let mx = bp.event_x as i32;
                    let my = bp.event_y as i32;
                    let (r_pause, r_cancel, r_more) = action_rects(dlg.w, dlg.h);
                    armed_btn = if hit_rect(mx, my, r_pause) {
                        1
                    } else if hit_rect(mx, my, r_cancel) {
                        2
                    } else if !prefs.classic && hit_rect(mx, my, r_more) {
                        3
                    } else {
                        0
                    };
                    need_draw = true;
                }
                Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                    let armed = std::mem::replace(&mut armed_btn, 0);
                    let mx = br.event_x as i32;
                    let my = br.event_y as i32;
                    let (r_pause, r_cancel, r_more) = action_rects(dlg.w, dlg.h);
                    let rel = if hit_rect(mx, my, r_pause) {
                        1
                    } else if hit_rect(mx, my, r_cancel) {
                        2
                    } else if !prefs.classic && hit_rect(mx, my, r_more) {
                        3
                    } else {
                        0
                    };
                    if armed != 0 && armed == rel {
                        match armed {
                            1 => {
                                let prev = job.paused.load(Ordering::Relaxed);
                                job.set_paused(!prev);
                                need_draw = true;
                            }
                            2 => {
                                if confirm_cancel_active_transfer(
                                    conn,
                                    screen_num,
                                    &mut dlg,
                                    text,
                                    pal,
                                    scale,
                                    job,
                                    repaint_parent,
                                ) {
                                    break 'dlg_loop;
                                }
                                need_draw = true;
                            }
                            3 => {
                                more_details = !more_details;
                                CopyDialogPrefs::save_more_details(more_details);
                                dlg.resize(W_LOG, if more_details { H_DETAILS } else { H_COMPACT }, scale);
                                need_draw = true;
                            }
                            _ => {}
                        }
                    } else if armed != 0 {
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
        }
        if need_draw {
            last_draw = Instant::now();
            let scanning = job.scanning.load(Ordering::Relaxed);
            let tb = job.total_bytes.load(Ordering::Relaxed);
            let db = job.done_bytes.load(Ordering::Relaxed);
            let frac = job.progress_frac();
            let pct = (frac * 100.0).round() as u32;
            let paused = job.paused.load(Ordering::Relaxed);
            let cancelling = job.cancelled.load(Ordering::Relaxed);
            let is_en = i18n::current_locale() == "en";
            let verb = i18n::tr(job.kind.verb());
            let next_title = if cancelling {
                if is_en { "Cancelling...".to_string() } else { "Скасування...".to_string() }
            } else if paused {
                if is_en {
                    format!("{pct}% complete (Paused)")
                } else {
                    format!("{verb} — {pct}% ({})", i18n::tr("Paused"))
                }
            } else if scanning && tb == 0 && db == 0 {
                format!("{verb}...")
            } else if is_en {
                format!("{pct}% complete")
            } else {
                format!("{verb} — {pct}%")
            };
            if next_title != last_title {
                window_geom::set_window_title(conn, dlg.win, &next_title);
                last_title = next_title;
            }

            let (w, h) = (dlg.w, dlg.h);
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            let pad = sp(18, scale);
            let t1 = sp(1, scale).max(1);
            let (r_pause, r_cancel, r_more) = action_rects(w, h);

            // Top caption (dimmer hierarchy above bold percentage)
            let head = text.elide_right(&job.headline(), w - pad * 2, 11.5, scale, FontRole::UiRegular);
            draw_text_top(&mut dlg.surf, text, &head, pad, sp(14, scale), w - pad, 11.5, scale, FontRole::UiRegular, pal.dim);

            // Bold percentage headline + sleek vector Pause/Play & Cancel buttons
            let pct_txt = if cancelling {
                if is_en { "Cancelling...".to_string() } else { "Скасування...".to_string() }
            } else if paused {
                if is_en {
                    format!("{pct}% complete (Paused)")
                } else {
                    format!("{pct}% ({})", i18n::tr("Paused"))
                }
            } else if scanning && tb == 0 && db == 0 {
                i18n::tr("Calculating...").to_string()
            } else if is_en {
                format!("{pct}% complete")
            } else {
                format!("{pct}%")
            };
            draw_text_top(
                &mut dlg.surf,
                text,
                &pct_txt,
                pad,
                sp(41, scale),
                r_pause.0 - sp(10, scale),
                16.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );

            draw_copy_icon_btn(&mut dlg.surf, pal, r_pause, if paused { 1 } else { 0 }, hover_btn == 1 || armed_btn == 1, scale);
            draw_copy_icon_btn(&mut dlg.surf, pal, r_cancel, 2, hover_btn == 2 || armed_btn == 2, scale);

            let bar_y = sp(84, scale);
            let bar_w = w - pad * 2;
            let bar_h = if more_details { sp(86, scale) } else { sp(14, scale) };
            let gx = pad + t1;
            let gy = bar_y + t1;
            let gw = (bar_w - t1 * 2).max(1);
            let gh = (bar_h - t1 * 2).max(1);
            dlg.surf.fill_rect(pad, bar_y, bar_w, bar_h, if more_details { pal.graph_bg } else { pal.copy_track });
            let chunk_col = if paused { pal.copy_paused } else { pal.progress_chunk };
            let fill_w = (gw as f64 * frac).round() as i32;
            let spd = job.speed_bps.load(Ordering::Relaxed);

            if !more_details {
                if scanning && tb == 0 && db == 0 {
                    // Animated indeterminate pulse while scanning remote SMB directory trees
                    let pulse_w = (gw / 4).max(sp(28, scale));
                    let phase = ((job.started.elapsed().as_millis() / 16) as i32) % (gw + pulse_w);
                    let px0 = (gx + phase - pulse_w).max(gx);
                    let px1 = (gx + phase).min(gx + gw);
                    if px1 > px0 {
                        dlg.surf.fill_rect(px0, gy, px1 - px0, gh, chunk_col);
                    }
                } else if fill_w > 0 {
                    dlg.surf.fill_rect(gx, gy, fill_w.min(gw), gh, chunk_col);
                }
            } else {
                // 1. Subtle reference gridlines inside graph box (3 horizontal + 5 vertical)
                let grid_alpha = if pal.light { 24 } else { 28 };
                for i in 1..4 {
                    let ly = gy + gh * i / 4;
                    dlg.surf.blend_rect(gx, ly, gw, t1, pal.dim, grid_alpha);
                }
                for i in 1..6 {
                    let lx = gx + gw * i / 6;
                    dlg.surf.blend_rect(lx, gy, t1, gh, pal.dim, grid_alpha);
                }

                // 2. Progress sweep background tint + frontier hairline + 3px bottom progress strip
                let prog_h = sp(3, scale).max(2);
                let prog_y = gy + gh - prog_h;
                dlg.surf.blend_rect(gx, prog_y, gw, prog_h, pal.copy_track, 160);
                if scanning && tb == 0 && db == 0 {
                    let pulse_w = (gw / 4).max(sp(28, scale));
                    let phase = ((job.started.elapsed().as_millis() / 16) as i32) % (gw + pulse_w);
                    let px0 = (gx + phase - pulse_w).max(gx);
                    let px1 = (gx + phase).min(gx + gw);
                    if px1 > px0 {
                        dlg.surf.fill_rect(px0, prog_y, px1 - px0, prog_h, chunk_col);
                    }
                } else if fill_w > 0 {
                    let fw = fill_w.min(gw);
                    dlg.surf.blend_rect(gx, gy, fw, (gh - prog_h).max(0), chunk_col, 22);
                    dlg.surf.fill_rect(gx, prog_y, fw, prog_h, chunk_col);
                    if fw < gw {
                        dlg.surf.blend_rect(gx + fw - t1, gy, t1, (gh - prog_h).max(0), chunk_col, 120);
                    }
                }

                // 3. Smooth interpolated speed area fill + crisp 2px continuous top polyline
                let samples_vec: Vec<f64> = job
                    .speed_samples
                    .lock()
                    .map(|g| g.iter().copied().collect())
                    .unwrap_or_default();
                let active_samples: Vec<f64> = if !samples_vec.is_empty() {
                    samples_vec
                } else if spd > 0 {
                    vec![spd as f64]
                } else {
                    Vec::new()
                };
                if !active_samples.is_empty() && gw > 2 {
                    let peak = active_samples.iter().copied().fold(1.0_f64, f64::max);
                    let max_s = (peak * 1.25).max(1.0);
                    let curve_top = gy + sp(22, scale);
                    let curve_bot = prog_y;
                    let curve_span = (curve_bot - curve_top).max(4) as f64;
                    let line_thick = sp(2, scale).max(2);
                    let mut prev_cy: Option<i32> = None;

                    for dx in 0..gw {
                        let u = dx as f64 / (gw - 1).max(1) as f64;
                        let s = sample_speed_smooth(&active_samples, u);
                        let s_frac = (s / max_s).clamp(0.03, 1.0);
                        let cy = (curve_bot as f64 - curve_span * s_frac).round() as i32;
                        let cy = cy.clamp(curve_top, curve_bot - 1);
                        let col_h = (curve_bot - cy).max(0);
                        if col_h > 0 {
                            dlg.surf.blend_rect(gx + dx, cy, 1, col_h, chunk_col, 68);
                        }
                        if let Some(py) = prev_cy {
                            let y_lo = py.min(cy);
                            let y_hi = py.max(cy);
                            dlg.surf.fill_rect(
                                gx + dx,
                                y_lo,
                                1,
                                (y_hi - y_lo + line_thick).min(curve_bot - y_lo).max(1),
                                chunk_col,
                            );
                        } else {
                            dlg.surf.fill_rect(
                                gx + dx,
                                cy,
                                1,
                                line_thick.min(curve_bot - cy).max(1),
                                chunk_col,
                            );
                        }
                        prev_cy = Some(cy);
                    }
                }

                // 4. Clean Speed caption at top-left of graph
                let spd_txt = copy_dialog_speed_caption(paused, spd);
                draw_text_top(
                    &mut dlg.surf,
                    text,
                    &spd_txt,
                    gx + sp(8, scale),
                    gy + sp(5, scale),
                    gx + gw - sp(8, scale),
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.graph_line,
                );
            }
            // Crisp hairline border drawn last over the graph/bar so edges stay razor-sharp
            dlg.surf.stroke_rect(pad, bar_y, bar_w, bar_h, t1, pal.copy_frame);

            let cur_name = job.current_file.lock().map(|s| s.clone()).unwrap_or_default();
            let done_f = job.done_files.load(Ordering::Relaxed);
            let tot_f = job.total_files.load(Ordering::Relaxed);
            let rem_f = tot_f.saturating_sub(done_f);

            let mut detail_y = bar_y + bar_h + sp(14, scale);
            let name_line = text.elide_right(
                &format!("{} {cur_name}", i18n::tr("Name:")),
                w - pad * 2,
                11.0,
                scale,
                FontRole::UiRegular,
            );
            draw_text_top(&mut dlg.surf, text, &name_line, pad, detail_y, w - pad, 11.0, scale, FontRole::UiRegular, pal.text);
            detail_y += sp(20, scale);

            let eta_str = if paused {
                i18n::tr("Paused").to_string()
            } else if let Some(secs) = job.eta_seconds() {
                fs_ops::fmt_eta(secs)
            } else {
                i18n::tr("Calculating...").to_string()
            };

            if more_details {
                let eta_line = if is_en {
                    format!("Time remaining: {eta_str}")
                } else {
                    format!("{}: {eta_str}", i18n::tr("Time"))
                };
                draw_text_top(&mut dlg.surf, text, &eta_line, pad, detail_y, w - pad, 11.0, scale, FontRole::UiRegular, pal.dim);
                detail_y += sp(20, scale);
                let items_line = if is_en {
                    if tb > 0 {
                        let rem_b = tb.saturating_sub(db);
                        format!(
                            "Items remaining: {rem_f} ({} left, {} / {})",
                            fs_ops::fmt_size(rem_b),
                            fs_ops::fmt_size(db),
                            fs_ops::fmt_size(tb)
                        )
                    } else {
                        format!("Items remaining: {rem_f} ({done_f}/{tot_f})")
                    }
                } else if tb > 0 {
                    format!(
                        "{} {rem_f} ({} / {})",
                        i18n::tr("Items:"),
                        fs_ops::fmt_size(db),
                        fs_ops::fmt_size(tb)
                    )
                } else {
                    format!("{} {rem_f} ({done_f}/{tot_f})", i18n::tr("Items:"))
                };
                let items_elided = text.elide_right(&items_line, w - pad * 2, 11.0, scale, FontRole::UiRegular);
                draw_text_top(&mut dlg.surf, text, &items_elided, pad, detail_y, w - pad, 11.0, scale, FontRole::UiRegular, pal.dim);
            } else {
                let summary_line = if !paused && spd > 0 {
                    format!("{}/s  \u{00b7}  {eta_str}  ({done_f}/{tot_f})", fs_ops::fmt_size(spd))
                } else {
                    format!("{eta_str}  ({done_f}/{tot_f})")
                };
                let sum_elided = text.elide_right(&summary_line, w - pad * 2, 11.0, scale, FontRole::UiRegular);
                draw_text_top(&mut dlg.surf, text, &sum_elided, pad, detail_y, w - pad, 11.0, scale, FontRole::UiRegular, pal.dim);
            }

            if !prefs.classic {
                let foot_rule_y = h - sp(42, scale);
                dlg.surf.fill_rect(pad, foot_rule_y, bar_w, t1, pal.rule);
                draw_copy_details_toggle(&mut dlg.surf, text, pal, r_more, more_details, hover_btn == 3, scale);
            }

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }
        std::thread::sleep(Duration::from_millis(12));
    }
    drop(dlg);
    repaint_parent();
}

/// Show the red zip-bomb warning an archive job is waiting on and pass the answer back. In
/// automated sessions the answer is "no" and the reason goes to the job's errors.
#[allow(clippy::too_many_arguments)]
pub fn answer_archive_question(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    job: &Arc<FileJobHandle>,
    repaint_parent: &mut dyn FnMut(),
) {
    let Some(q) = job.pending_question() else { return };
    let yes = if crate::fs_ops::is_automated_session() {
        if let Ok(mut e) = job.errors.lock() {
            e.push(q.clone());
        }
        false
    } else {
        let name = job.sources.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        crate::archive_dialogs::show_archive_budget_warning(conn, screen_num, parent, text, pal, scale, &name, &q, repaint_parent)
    };
    job.answer_question(yes);
}

#[allow(clippy::too_many_arguments)]
pub fn show_copy_progress_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    job: &Arc<FileJobHandle>,
    repaint_parent: &mut dyn FnMut(),
) {
    run_copy_progress_dialog(
        conn,
        screen_num,
        parent,
        "nfua-explorer",
        "NfuaExplorerDialog",
        text,
        pal,
        scale,
        job,
        repaint_parent,
    );
}

/// Top-level non-modal Copy Progress Dialog on an existing X11 connection.
pub fn show_standalone_copy_progress_dialog_on(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    job: &Arc<FileJobHandle>,
) {
    let mut noop = || {};
    run_copy_progress_dialog(
        conn,
        screen_num,
        0,
        "nfua-copydialog",
        "nfua-copydialog",
        text,
        pal,
        scale,
        job,
        &mut noop,
    );
}

/// Self-contained top-level non-modal Copy Progress Dialog (`WM_CLASS = ("nfua-copydialog", "nfua-copydialog")`).
/// Designed for independent `--copy-job` processes so long SMB copies never block Desktop or Explorer.
pub fn show_standalone_copy_progress_dialog(job: &Arc<FileJobHandle>) {
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return;
    };
    let scale = nfua_common_rs::monitor_scale::WindowScale::guess(&conn, screen_num, None);
    let Some(mut text) = TextEngine::new(None) else {
        return;
    };
    text.set_mode(TextMode::from(theme::font_smoothing()));
    let pal = ExplorerPalette::live();
    show_standalone_copy_progress_dialog_on(&conn, screen_num, &mut text, &pal, scale, job);
}

// ---------------------------------------------------------------------------
// 3. Properties Dialog (Drive + File/Folder/Multi) & Change Drive Letter Modal
// ---------------------------------------------------------------------------

pub enum PropertiesTarget<'a> {
    Paths(&'a [PathBuf]),
    Drive(&'a DriveInfo),
}

#[derive(Debug, Clone, Default)]
pub struct PropertiesOutcome {
    pub renamed: Option<(PathBuf, PathBuf)>,
    pub perms_changed: bool,
    pub label_changed: Option<(String, String)>,
    pub letter_changed: Option<(String, Option<String>, bool)>,
    pub unlock_requested: bool,
}

#[derive(Debug, Clone)]
pub struct DriveLetterChoice {
    pub letter: Option<String>,
    pub swap: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_tab_strip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    tabs: &[&str],
    active: usize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
) -> Vec<(i32, i32, i32, i32)> {
    let t1 = sp(1, scale).max(1);
    let accent_h = sp(2, scale).max(2);
    // Clean single horizontal hairline across the tab strip bottom (no boxed tab borders)
    surf.fill_rect(x, y + h - t1, w, t1, pal.rule);
    let mut rects = Vec::with_capacity(tabs.len());
    let mut tx = x;
    for (i, &label) in tabs.iter().enumerate() {
        let tw = text.measure_width(label, 12.0, scale, FontRole::UiRegular) + sp(22, scale);
        let is_act = i == active;
        if is_act {
            surf.fill_rect(tx, y + h - accent_h, tw, accent_h, pal.accent);
        }
        let role = if is_act { FontRole::UiBold } else { FontRole::UiRegular };
        let (asc, desc, _) = text.line_metrics(12.0, scale, role);
        let by = y + (h - accent_h + asc - desc) / 2;
        let lw = text.measure_width(label, 12.0, scale, role);
        surf.draw_text(
            text,
            tx + (tw - lw) / 2,
            by,
            tx + tw - sp(4, scale),
            label,
            12.0,
            scale,
            role,
            if is_act { pal.text } else { pal.dim },
        );
        rects.push((tx, y, tw, h));
        tx += tw;
    }
    rects
}

#[derive(Default)]
struct DrivePropsLayout {
    tab_rects: Vec<(i32, i32, i32, i32)>,
    label_rect: (i32, i32, i32, i32),
    cleanup_rect: Option<(i32, i32, i32, i32)>,
    letter_rect: Option<(i32, i32, i32, i32)>,
    mount_rect: Option<(i32, i32, i32, i32)>,
    unlock_rect: Option<(i32, i32, i32, i32)>,
    tools_check_rect: Option<(i32, i32, i32, i32)>,
    tools_opt_rect: Option<(i32, i32, i32, i32)>,
    share_btn_rect: Option<(i32, i32, i32, i32)>,
    hw_rows: Vec<(usize, (i32, i32, i32, i32))>,
    ok_rect: (i32, i32, i32, i32),
    cancel_rect: (i32, i32, i32, i32),
}

#[allow(clippy::too_many_arguments)]
fn paint_drive_properties(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    d: &DriveInfo,
    all_local: &[DriveInfo],
    ic_pix: Option<&nfua_common_rs::icon_loader::IconPixmap>,
    active_tab: usize,
    label_text: &str,
    label_focused: bool,
    hw_selected: usize,
    status_note: &str,
    hover_id: u8,
) -> DrivePropsLayout {
    let mut lay = DrivePropsLayout::default();
    let (w, h) = (surf.width() as i32, surf.height() as i32);
    let pad = sp(14, scale);
    let t1 = sp(1, scale).max(1);
    surf.fill_rect(0, 0, w, h, pal.dialog);

    let tabs = [
        i18n::tr("General"),
        i18n::tr("Tools"),
        i18n::tr("Hardware"),
        i18n::tr("Sharing"),
    ];
    let tab_y = sp(8, scale);
    let tab_h = sp(28, scale);
    let body_x = pad;
    let body_y = tab_y + tab_h;
    let body_w = w - pad * 2;
    let body_h = h - body_y - sp(48, scale);

    // Unified borderless surface with crisp horizontal tab hairline (no nested box borders)
    lay.tab_rects = draw_tab_strip(surf, text, pal, &tabs, active_tab, body_x, tab_y, body_w, tab_h, scale);
    surf.fill_rect(body_x, body_y + body_h, body_w, t1, pal.rule);

    let px = body_x + sp(4, scale);
    let pw = body_w - sp(8, scale);
    let mut y = body_y + sp(14, scale);

    match active_tab {
        0 => {
            // General tab
            if let Some(pix) = ic_pix {
                surf.blit_icon(px, y, pix);
            }
            let inp_x = px + sp(46, scale);
            let inp_w = pw - sp(46, scale);
            let inp_h = sp(24, scale);
            let inp_y = y + sp(4, scale);
            surf.fill_rect(inp_x, inp_y, inp_w, inp_h, pal.field);
            surf.stroke_rect(
                inp_x,
                inp_y,
                inp_w,
                inp_h,
                t1,
                if label_focused { pal.field_focus } else { pal.border },
            );
            let disp_lbl = text.elide_right(label_text, inp_w - sp(12, scale), 12.0, scale, FontRole::UiRegular);
            draw_text_top(surf, text, &disp_lbl, inp_x + sp(6, scale), inp_y + sp(5, scale), inp_x + inp_w - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.text);
            if label_focused {
                let lw = text.measure_width(&disp_lbl, 12.0, scale, FontRole::UiRegular);
                surf.fill_rect(inp_x + sp(7, scale) + lw, inp_y + sp(4, scale), t1, inp_h - sp(8, scale), pal.text);
            }
            lay.label_rect = (inp_x, inp_y, inp_w, inp_h);

            y += sp(42, scale);
            surf.fill_rect(px, y, pw, t1, pal.rule);
            y += sp(10, scale);

            let kind_lbl = if d.network {
                i18n::tr("Network Drive")
            } else if d.kind == "usb" {
                i18n::tr("USB Drive")
            } else if d.kind == "optical" {
                i18n::tr("CD / DVD Drive")
            } else {
                i18n::tr("Local Disk")
            };
            let mp_str = d
                .mount_point
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| i18n::tr("(not mounted)").into());
            let k_type = i18n::tr("Type:");
            let k_fs = i18n::tr("File system:");
            let k_loc = i18n::tr("Location:");
            let k_dev = i18n::tr("Device:");
            let k_status = i18n::tr("Status:");
            let k_cap = i18n::tr("Capacity:");
            let k_used = i18n::tr("Used space:");
            let k_free = i18n::tr("Free space:");
            let sw_sz = sp(11, scale);
            let lbl_max = max_label_w(
                text,
                &[k_type, k_fs, k_loc, k_dev, k_status, k_cap],
                12.0,
                scale,
            );
            let cap_lbl_max = max_label_w(text, &[k_used, k_free, k_cap], 12.0, scale) + sw_sz + sp(7, scale);
            let val_x = (px + lbl_max.max(cap_lbl_max) + sp(10, scale)).max(px + sp(114, scale));
            let mut info_rows: Vec<(&str, String)> = vec![
                (k_type, kind_lbl.into()),
                (k_fs, if d.fs_type.is_empty() { i18n::tr("Unknown").into() } else { d.fs_type.clone() }),
                (k_loc, mp_str),
            ];
            if !d.dev.is_empty() {
                info_rows.push((k_dev, d.dev.clone()));
            }
            if d.locked {
                info_rows.push((
                    k_status,
                    if d.clear_key {
                        i18n::tr("Locked (Clear key detected)").into()
                    } else {
                        i18n::tr("Locked").into()
                    },
                ));
            }
            for (k, v) in &info_rows {
                draw_text_top(surf, text, k, px, y, val_x - sp(6, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                let ve = text.elide_right(v, px + pw - val_x, 12.0, scale, FontRole::UiRegular);
                draw_text_top(surf, text, &ve, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                y += sp(21, scale);
            }

            y += sp(4, scale);
            surf.fill_rect(px, y, pw, t1, pal.rule);
            y += sp(10, scale);

            if let (Some(tot), Some(free)) = (d.total_bytes, d.free_bytes) {
                if tot > 0 {
                    let used = tot.saturating_sub(free);
                    let used_frac = (used as f64 / tot as f64).clamp(0.0, 1.0);
                    let gauge = storage_gauge_colors(pal.light, used_frac);
                    let bytes_col_x = val_x;
                    let human_col_x = px + pw - sp(72, scale);
                    let sw_r = 2.0 * scale as f64;

                    // Used space row with sleek modern rounded color swatch
                    draw_aa_rounded_swatch(
                        surf,
                        px,
                        y + sp(3, scale),
                        sw_sz,
                        sw_r,
                        gauge.used_swatch,
                        gauge.used_border,
                    );
                    draw_text_top(surf, text, k_used, px + sw_sz + sp(7, scale), y, bytes_col_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                    draw_text_top(surf, text, &fs_ops::fmt_bytes_full(used), bytes_col_x, y, human_col_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                    draw_text_top(surf, text, &fs_ops::fmt_size(used), human_col_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);

                    // Free space row with sleek modern rounded color swatch
                    draw_aa_rounded_swatch(
                        surf,
                        px,
                        y + sp(3, scale),
                        sw_sz,
                        sw_r,
                        gauge.track,
                        gauge.track_swatch_border,
                    );
                    draw_text_top(surf, text, k_free, px + sw_sz + sp(7, scale), y, bytes_col_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                    draw_text_top(surf, text, &fs_ops::fmt_bytes_full(free), bytes_col_x, y, human_col_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                    draw_text_top(surf, text, &fs_ops::fmt_size(free), human_col_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(24, scale);

                    surf.fill_rect(px, y, pw, t1, pal.rule);
                    y += sp(8, scale);

                    // Capacity row
                    draw_text_top(surf, text, k_cap, px, y, bytes_col_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                    draw_text_top(surf, text, &fs_ops::fmt_bytes_full(tot), bytes_col_x, y, human_col_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                    draw_text_top(surf, text, &fs_ops::fmt_size(tot), human_col_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);

                    // Modern silky 8-bit SDF anti-aliased storage donut / ring gauge
                    let r_out = 50.0 * scale as f64;
                    let ring_w = 12.5 * scale as f64;
                    let r_in = r_out - ring_w;
                    let r_out_i = r_out.ceil() as i32;
                    let pie_cx = px + pw / 2;
                    let pie_cy = y + r_out_i + sp(2, scale);
                    draw_modern_storage_donut(
                        surf,
                        pie_cx,
                        pie_cy,
                        r_in,
                        r_out,
                        used_frac,
                        &gauge,
                    );

                    // Centered crisp hard-pixel Arial percentage + subtle used/зайнято readout inside hole
                    let pct_val = used_frac * 100.0;
                    let pct_str = if used > 0 && pct_val < 1.0 {
                        format!("{pct_val:.1}%")
                    } else {
                        format!("{}%", pct_val.round() as u32)
                    };
                    let sub_lbl = if i18n::current_locale() == "uk" {
                        "зайнято"
                    } else {
                        "used"
                    };
                    let pct_pt = 17.0_f32;
                    let sub_pt = 10.5_f32;
                    let pct_w = text.measure_width(&pct_str, pct_pt, scale, FontRole::UiBold);
                    let (pct_asc, pct_desc, _) = text.line_metrics(pct_pt, scale, FontRole::UiBold);
                    let pct_h = pct_asc + pct_desc;
                    let sub_w = text.measure_width(sub_lbl, sub_pt, scale, FontRole::UiRegular);
                    let (sub_asc, sub_desc, _) = text.line_metrics(sub_pt, scale, FontRole::UiRegular);
                    let sub_h = sub_asc + sub_desc;
                    let stack_gap = sp(2, scale);
                    let total_h = pct_h + stack_gap + sub_h;
                    let top_y = pie_cy - total_h / 2;
                    let hole_max_x = pie_cx + (r_in as i32) - sp(2, scale);
                    surf.draw_text(
                        text,
                        pie_cx - pct_w / 2,
                        top_y + pct_asc,
                        hole_max_x,
                        &pct_str,
                        pct_pt,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    surf.draw_text(
                        text,
                        pie_cx - sub_w / 2,
                        top_y + pct_h + stack_gap + sub_asc,
                        hole_max_x,
                        sub_lbl,
                        sub_pt,
                        scale,
                        FontRole::UiRegular,
                        pal.dim,
                    );

                    y = pie_cy + r_out_i + sp(12, scale);

                    // "Drive X:" + "Disk Cleanup" button row
                    let drv_lbl = match d.letter {
                        Some(ref lt) => {
                            if i18n::current_locale() == "en" {
                                format!("Drive {lt}:")
                            } else {
                                format!("{} {lt}:", i18n::tr("Disk"))
                            }
                        }
                        None => d.display_name(),
                    };
                    let cleanup_lbl = i18n::tr("Disk Cleanup");
                    let cw = dyn_btn_w(text, cleanup_lbl, 114, scale);
                    let show_cleanup = d.mounted && d.mount_point.is_some() && !d.network;
                    let dlw = text.measure_width(&drv_lbl, 12.0, scale, FontRole::UiBold);
                    let dlx = if show_cleanup {
                        (px + (pw - cw - sp(8, scale) - dlw).max(0) / 2).max(px)
                    } else {
                        px + (pw - dlw) / 2
                    };
                    draw_text_top(surf, text, &drv_lbl, dlx, y + sp(4, scale), px + pw, 12.0, scale, FontRole::UiBold, pal.text);

                    if show_cleanup {
                        let ch = sp(25, scale);
                        let cr = (px + pw - cw, y, cw, ch);
                        draw_button(surf, text, pal, cr.0, cr.1, cr.2, cr.3, cleanup_lbl, hover_id == 10, false, true, scale);
                        lay.cleanup_rect = Some(cr);
                    }
                    y += sp(32, scale);
                }
            } else {
                let cap_str = d
                    .total_bytes
                    .map(fs_ops::fmt_size)
                    .unwrap_or_else(|| i18n::tr("Unknown").into());
                draw_text_top(surf, text, k_cap, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                draw_text_top(surf, text, &cap_str, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                y += sp(30, scale);
            }

            // Action buttons row (Change drive letter..., Mount at startup..., or Unlock Drive...)
            let mut ax = px;
            let btn_h = sp(25, scale);
            if d.locked {
                let ulbl = i18n::tr("Unlock Drive...");
                let uw = dyn_btn_w(text, ulbl, 124, scale);
                let ur = (ax, y, uw, btn_h);
                draw_button(surf, text, pal, ur.0, ur.1, ur.2, ur.3, ulbl, hover_id == 13, true, true, scale);
                lay.unlock_rect = Some(ur);
            } else {
                let can_change_letter = d.key != "/" && d.kind != "os";
                if can_change_letter {
                    let llbl = i18n::tr("Change drive letter...");
                    let lw = dyn_btn_w(text, llbl, 140, scale);
                    let lr = (ax, y, lw, btn_h);
                    draw_button(surf, text, pal, lr.0, lr.1, lr.2, lr.3, llbl, hover_id == 11, false, true, scale);
                    lay.letter_rect = Some(lr);
                    ax += lw + sp(8, scale);
                }
                if !d.network && d.kind != "os" && !d.dev.is_empty() && matches!(d.kind.as_str(), "fixed" | "usb") {
                    let mlbl = i18n::tr("Mount at startup...");
                    let mw = dyn_btn_w(text, mlbl, 130, scale).min(px + pw - ax);
                    if mw >= sp(80, scale) {
                        let mr = (ax, y, mw, btn_h);
                        draw_button(surf, text, pal, mr.0, mr.1, mr.2, mr.3, mlbl, hover_id == 12, false, true, scale);
                        lay.mount_rect = Some(mr);
                    }
                }
            }
            if !status_note.is_empty() {
                draw_text_top(surf, text, status_note, px, body_y + body_h - sp(24, scale), px + pw, 11.0, scale, FontRole::UiRegular, pal.note);
            }
        }
        1 => {
            // Tools tab (clean borderless sections separated by crisp 1px horizontal hairlines)
            let draw_section = |surf: &mut ShmSurface,
                                text: &mut TextEngine,
                                gy: i32,
                                gh: i32,
                                heading: &str,
                                desc: &str,
                                btn_lbl: &str,
                                hov: bool|
             -> (i32, i32, i32, i32) {
                draw_text_top(surf, text, heading, px, gy + sp(4, scale), px + pw, 12.0, scale, FontRole::UiBold, pal.text);
                let lines = wrap_dialog_lines(text, desc, pw, 11.5, scale, FontRole::UiRegular, 2);
                let mut dy = gy + sp(26, scale);
                for ln in &lines {
                    draw_text_top(surf, text, ln, px, dy, px + pw, 11.5, scale, FontRole::UiRegular, pal.dim);
                    dy += sp(16, scale);
                }
                let bw = dyn_btn_w(text, btn_lbl, 104, scale);
                let bh = sp(25, scale);
                let br = (px + pw - bw, gy + gh - bh - sp(6, scale), bw, bh);
                draw_button(surf, text, pal, br.0, br.1, br.2, br.3, btn_lbl, hov, false, true, scale);
                br
            };
            lay.tools_check_rect = Some(draw_section(
                surf,
                text,
                y,
                sp(102, scale),
                i18n::tr("Error checking"),
                i18n::tr("This option will check the drive for file system errors."),
                i18n::tr("Check"),
                hover_id == 20,
            ));
            y += sp(108, scale);
            surf.fill_rect(px, y, pw, t1, pal.rule);
            y += sp(12, scale);
            lay.tools_opt_rect = Some(draw_section(
                surf,
                text,
                y,
                sp(102, scale),
                i18n::tr("Optimize and defragment drive"),
                i18n::tr("Optimizing your drives helps keep SSD TRIM and performance healthy."),
                i18n::tr("Optimize"),
                hover_id == 21,
            ));
            if !status_note.is_empty() {
                draw_text_top(surf, text, status_note, px, y + sp(114, scale), px + pw, 11.5, scale, FontRole::UiRegular, pal.note);
            }
        }
        2 => {
            // Hardware tab
            draw_text_top(surf, text, i18n::tr("All disk drives:"), px, y, px + pw, 12.0, scale, FontRole::UiBold, pal.text);
            y += sp(24, scale);
            let list_h = sp(170, scale);
            surf.fill_rect(px, y, pw, list_h, pal.field);
            surf.stroke_rect(px, y, pw, list_h, t1, pal.border);
            let row_h = sp(24, scale);
            let mut ry = y + t1;
            for (i, drv) in all_local.iter().enumerate() {
                if ry + row_h > y + list_h - t1 {
                    break;
                }
                let is_sel = i == hw_selected;
                if is_sel {
                    surf.fill_rect(px + t1, ry, pw - t1 * 2, row_h, pal.selfocus);
                }
                let cap = drv.total_bytes.map(fs_ops::fmt_size).unwrap_or_else(|| "—".into());
                let line = format!("{}   [{}]   {}", drv.display_name(), drv.dev, cap);
                let el = text.elide_right(&line, pw - sp(16, scale), 12.0, scale, FontRole::UiRegular);
                draw_text_top(surf, text, &el, px + sp(8, scale), ry + sp(5, scale), px + pw - sp(8, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                lay.hw_rows.push((i, (px, ry, pw, row_h)));
                ry += row_h;
            }
            y += list_h + sp(14, scale);
            surf.fill_rect(px, y, pw, t1, pal.rule);
            y += sp(12, scale);
            let sel_drv = all_local.get(hw_selected).unwrap_or(d);
            draw_text_top(surf, text, i18n::tr("Device Properties"), px, y, px + pw, 12.0, scale, FontRole::UiBold, pal.text);
            draw_text_top(surf, text, &format!("{} {}", i18n::tr("Device:"), sel_drv.dev), px, y + sp(24, scale), px + pw, 11.5, scale, FontRole::UiRegular, pal.text);
            draw_text_top(surf, text, &format!("{} {}", i18n::tr("File system:"), sel_drv.fs_type), px, y + sp(44, scale), px + pw, 11.5, scale, FontRole::UiRegular, pal.text);
            let status_el = text.elide_right(i18n::tr("Device status: This device is working properly."), pw, 11.5, scale, FontRole::UiRegular);
            draw_text_top(surf, text, &status_el, px, y + sp(66, scale), px + pw, 11.5, scale, FontRole::UiRegular, pal.dim);
        }
        _ => {
            // Sharing tab (clean borderless section with crisp hairline)
            draw_text_top(surf, text, i18n::tr("Network File and Folder Sharing"), px, y, px + pw, 12.0, scale, FontRole::UiBold, pal.text);
            let mp = d
                .mount_point
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| i18n::tr("Not mounted").into());
            let mp_line = if i18n::current_locale() == "en" {
                format!("Mount path: {mp}")
            } else {
                format!("{} {mp}", i18n::tr("Mounted at:"))
            };
            let mp_e = text.elide_right(&mp_line, pw, 11.5, scale, FontRole::UiRegular);
            draw_text_top(surf, text, &mp_e, px, y + sp(26, scale), px + pw, 11.5, scale, FontRole::UiRegular, pal.text);
            let sh_lines = wrap_dialog_lines(
                text,
                i18n::tr("Configure Samba network shares and permissions via Folder Sharing."),
                pw,
                11.5,
                scale,
                FontRole::UiRegular,
                2,
            );
            let mut sy = y + sp(48, scale);
            for ln in &sh_lines {
                draw_text_top(surf, text, ln, px, sy, px + pw, 11.5, scale, FontRole::UiRegular, pal.dim);
                sy += sp(16, scale);
            }
            let sh_lbl = i18n::tr("Advanced Sharing...");
            let bw = dyn_btn_w(text, sh_lbl, 156, scale);
            let bh = sp(25, scale);
            let br = (px + pw - bw, sy + sp(12, scale), bw, bh);
            draw_button(surf, text, pal, br.0, br.1, br.2, br.3, sh_lbl, hover_id == 30, false, d.mount_point.is_some(), scale);
            lay.share_btn_rect = Some(br);
            surf.fill_rect(px, br.1 + bh + sp(12, scale), pw, t1, pal.rule);
            if !status_note.is_empty() {
                draw_text_top(surf, text, status_note, px, br.1 + bh + sp(22, scale), px + pw, 11.5, scale, FontRole::UiRegular, pal.note);
            }
        }
    }

    // Bottom OK / Cancel buttons
    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");
    let ok_w = dyn_btn_w(text, ok_lbl, 84, scale);
    let cancel_w = dyn_btn_w(text, cancel_lbl, 84, scale);
    let btn_h = sp(26, scale);
    let btn_y = h - sp(38, scale);
    lay.cancel_rect = (w - pad - cancel_w, btn_y, cancel_w, btn_h);
    lay.ok_rect = (lay.cancel_rect.0 - sp(8, scale) - ok_w, btn_y, ok_w, btn_h);
    draw_button(surf, text, pal, lay.ok_rect.0, lay.ok_rect.1, lay.ok_rect.2, lay.ok_rect.3, ok_lbl, hover_id == 1, true, true, scale);
    draw_button(surf, text, pal, lay.cancel_rect.0, lay.cancel_rect.1, lay.cancel_rect.2, lay.cancel_rect.3, cancel_lbl, hover_id == 2, false, true, scale);

    lay
}

/// Render a deterministic 200% HiDPI Drive Properties proof PNG using the exact dialog painter.
#[allow(clippy::too_many_arguments)]
pub fn save_drive_properties_png(
    conn: &RustConnection,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    drive: &DriveInfo,
    all_local: &[DriveInfo],
    out_path: &std::path::Path,
) -> Result<(), String> {
    let w = sp(448, scale) as u32;
    let h = sp(530, scale) as u32;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let ic_pix = icons.load(drive.icon_name(), sp(32, scale) as u32);
    paint_drive_properties(
        &mut surf,
        text,
        pal,
        scale,
        drive,
        all_local,
        ic_pix.as_ref(),
        0,
        &drive.label,
        false,
        0,
        "",
        0,
    );
    if let Some(par) = out_path.parent() {
        let _ = fs::create_dir_all(par);
    }
    let res = surf.save_png(out_path);
    surf.release(conn);
    res
}

/// Interactive "Change Drive Letter" picker modal (1:1 with Python `panels.py::ChangeLetterDialog`).
#[allow(clippy::too_many_arguments)]
pub fn show_change_drive_letter_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    drive: &DriveInfo,
    all_drives: &[DriveInfo],
    repaint_parent: &mut dyn FnMut(),
) -> Option<DriveLetterChoice> {
    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        i18n::tr("Change Drive Letter"),
        448,
        396,
        scale,
    ) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let letters_list: Vec<String> = ('A'..='Z')
        .filter(|&c| c != 'C')
        .map(|c| c.to_string())
        .collect();
    let mut selected: Option<String> = drive.letter.clone().filter(|l| l != "C");
    if selected.is_none() {
        selected = letters_list
            .iter()
            .find(|l| !all_drives.iter().any(|d| d.letter.as_deref() == Some(l.as_str())))
            .cloned();
    }
    let mut hover_idx: Option<usize> = None; // 0..25 = letters, 25 = None, 100 = OK, 101 = Cancel
    let mut need_draw = true;
    let mut mapped = false;

    loop {
        let pad = sp(18, scale);
        let grid_y = sp(56, scale);
        let cols = 5;
        let gap = sp(6, scale);
        let cell_w = (dlg.w - pad * 2 - gap * (cols - 1)) / cols;
        let cell_h = sp(32, scale);
        let none_y = grid_y + 5 * (cell_h + gap) + sp(4, scale);
        let none_rect = (pad, none_y, dlg.w - pad * 2, sp(28, scale));
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let ok_w = dyn_btn_w(text, ok_lbl, 86, scale);
        let cancel_w = dyn_btn_w(text, cancel_lbl, 86, scale);
        let btn_h = sp(26, scale);
        let btn_y = dlg.h - sp(40, scale);
        let cancel_r = (dlg.w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - ok_w, btn_y, ok_w, btn_h);

        let cell_rect = |i: usize| -> (i32, i32, i32, i32) {
            let r = (i as i32) / cols;
            let c = (i as i32) % cols;
            (pad + c * (cell_w + gap), grid_y + r * (cell_h + gap), cell_w, cell_h)
        };

        if need_draw {
            need_draw = false;
            let (w, h) = (dlg.w, dlg.h);
            let t1 = sp(1, scale).max(1);
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);

            let head = if i18n::current_locale() == "en" {
                format!("Assign a drive letter to {}:", drive.name)
            } else {
                format!("{}: {}", i18n::tr("Change Drive Letter"), drive.display_name())
            };
            draw_text_top(&mut dlg.surf, text, &head, pad, sp(16, scale), w - pad, 13.0, scale, FontRole::UiBold, pal.text);
            let sub_e = text.elide_right(
                i18n::tr("Select an available letter (or pick an in-use letter to swap):"),
                w - pad * 2,
                11.0,
                scale,
                FontRole::UiRegular,
            );
            draw_text_top(&mut dlg.surf, text, &sub_e, pad, sp(36, scale), w - pad, 11.0, scale, FontRole::UiRegular, pal.dim);

            for (i, lt) in letters_list.iter().enumerate() {
                let r = cell_rect(i);
                let is_sel = selected.as_deref() == Some(lt.as_str());
                let other = all_drives
                    .iter()
                    .find(|d| d.key != drive.key && d.letter.as_deref() == Some(lt.as_str()));
                let is_hov = hover_idx == Some(i);
                let bg = if is_sel {
                    pal.selfocus
                } else if is_hov {
                    pal.button_hover
                } else if other.is_some() {
                    pal.tabrow
                } else {
                    pal.button
                };
                let border = if is_sel { pal.accent } else { pal.button_border };
                dlg.surf.fill_rect(r.0, r.1, r.2, r.3, bg);
                dlg.surf.stroke_rect(r.0, r.1, r.2, r.3, if is_sel { sp(2, scale) } else { t1 }, border);
                let lbl = if other.is_some() {
                    if i18n::current_locale() == "en" {
                        format!("{lt}: (swap)")
                    } else {
                        format!("{lt}: ({})", i18n::tr("Swap"))
                    }
                } else {
                    format!("{lt}:")
                };
                let tw = text.measure_width(&lbl, 11.5, scale, FontRole::UiRegular);
                let (asc, desc, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
                let tx = r.0 + (r.2 - tw) / 2;
                let by = r.1 + (r.3 + asc - desc) / 2;
                dlg.surf.draw_text(
                    text,
                    tx,
                    by,
                    r.0 + r.2 - sp(2, scale),
                    &lbl,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    if other.is_some() && !is_sel { pal.dim } else { pal.text },
                );
            }

            // "None (remove drive letter)" option
            let none_sel = selected.is_none();
            dlg.surf.fill_rect(
                none_rect.0,
                none_rect.1,
                none_rect.2,
                none_rect.3,
                if none_sel {
                    pal.selfocus
                } else if hover_idx == Some(25) {
                    pal.button_hover
                } else {
                    pal.button
                },
            );
            dlg.surf.stroke_rect(
                none_rect.0,
                none_rect.1,
                none_rect.2,
                none_rect.3,
                if none_sel { sp(2, scale) } else { t1 },
                if none_sel { pal.accent } else { pal.button_border },
            );
            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("None (remove drive letter)"),
                none_rect.0 + sp(10, scale),
                none_rect.1 + sp(6, scale),
                none_rect.0 + none_rect.2 - sp(8, scale),
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );

            // Live helper note
            let is_en = i18n::current_locale() == "en";
            let note = match selected.as_deref() {
                None => i18n::tr("Removing the letter hides this drive from My PC without deleting data.").to_string(),
                Some(lt) => {
                    if let Some(other) = all_drives
                        .iter()
                        .find(|d| d.key != drive.key && d.letter.as_deref() == Some(lt))
                    {
                        if !is_en {
                            if let Some(ref cur) = drive.letter {
                                format!("{lt}: ⇄ {cur}: ({})", other.display_name())
                            } else {
                                format!("{lt}: ← {}", other.display_name())
                            }
                        } else if let Some(ref cur) = drive.letter {
                            format!("Clicking OK swaps letters: this drive gets {lt}:, and {} gets {cur}:.", other.label)
                        } else {
                            format!("Clicking OK moves {lt}: here and unassigns {}.", other.label)
                        }
                    } else if is_en {
                        format!("Clicking OK assigns {lt}: to {}.", drive.label)
                    } else {
                        format!("{lt}: → {}", drive.display_name())
                    }
                }
            };
            let note_e = text.elide_right(&note, w - pad * 2, 11.5, scale, FontRole::UiRegular);
            draw_text_top(
                &mut dlg.surf,
                text,
                &note_e,
                pad,
                none_rect.1 + none_rect.3 + sp(14, scale),
                w - pad,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.note,
            );

            draw_button(&mut dlg.surf, text, pal, ok_r.0, ok_r.1, ok_r.2, ok_r.3, ok_lbl, hover_idx == Some(100), true, true, scale);
            draw_button(&mut dlg.surf, text, pal, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3, cancel_lbl, hover_idx == Some(101), false, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let mut need_parent = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == parent {
                        need_parent = true;
                    } else if e.window == dlg.win {
                        need_draw = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::KeyPress(kp) => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if ks == XK_RETURN {
                        let swap = selected.as_deref().is_some_and(|lt| {
                            all_drives.iter().any(|d| d.key != drive.key && d.letter.as_deref() == Some(lt))
                        });
                        drop(dlg);
                        repaint_parent();
                        return Some(DriveLetterChoice { letter: selected, swap });
                    }
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let mx = m.event_x as i32;
                    let my = m.event_y as i32;
                    let mut nh = None;
                    if hit_rect(mx, my, ok_r) {
                        nh = Some(100);
                    } else if hit_rect(mx, my, cancel_r) {
                        nh = Some(101);
                    } else if hit_rect(mx, my, none_rect) {
                        nh = Some(25);
                    } else {
                        for i in 0..letters_list.len() {
                            if hit_rect(mx, my, cell_rect(i)) {
                                nh = Some(i);
                                break;
                            }
                        }
                    }
                    if nh != hover_idx {
                        hover_idx = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let mx = bp.event_x as i32;
                    let my = bp.event_y as i32;
                    if hit_rect(mx, my, cancel_r) {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if hit_rect(mx, my, ok_r) {
                        let swap = selected.as_deref().is_some_and(|lt| {
                            all_drives.iter().any(|d| d.key != drive.key && d.letter.as_deref() == Some(lt))
                        });
                        drop(dlg);
                        repaint_parent();
                        return Some(DriveLetterChoice { letter: selected, swap });
                    } else if hit_rect(mx, my, none_rect) {
                        selected = None;
                        need_draw = true;
                    } else {
                        for (i, lt) in letters_list.iter().enumerate() {
                            if hit_rect(mx, my, cell_rect(i)) {
                                selected = Some(lt.clone());
                                need_draw = true;
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
            continue;
        }
        if need_draw {
            continue;
        }
        wait_x11_event_blocking(conn, -1);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn show_properties_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    target: PropertiesTarget<'_>,
    all_local: &[DriveInfo],
    all_net: &[DriveInfo],
    repaint_parent: &mut dyn FnMut(),
) -> PropertiesOutcome {
    match target {
        PropertiesTarget::Drive(d) => show_drive_properties_modal(
            conn,
            screen_num,
            parent,
            text,
            icons,
            pal,
            scale,
            d,
            all_local,
            all_net,
            repaint_parent,
        ),
        PropertiesTarget::Paths(paths) => show_path_properties_modal(
            conn,
            screen_num,
            parent,
            text,
            icons,
            pal,
            scale,
            paths,
            repaint_parent,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn show_drive_properties_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    d: &DriveInfo,
    all_local: &[DriveInfo],
    all_net: &[DriveInfo],
    repaint_parent: &mut dyn FnMut(),
) -> PropertiesOutcome {
    let mut outcome = PropertiesOutcome::default();
    let title = if i18n::current_locale() == "en" {
        format!("{} Properties", d.name)
    } else {
        format!("{} {}", i18n::tr("Properties:"), d.display_name())
    };
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, &title, 448, 530, scale) else {
        return outcome;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let ic_pix = icons.load(d.icon_name(), sp(32, scale) as u32);
    let mut active_tab: usize = 0;
    let mut label_text = d.label.clone();
    let mut label_focused = false;
    let mut hw_selected: usize = all_local.iter().position(|x| x.key == d.key).unwrap_or(0);
    let mut status_note = String::new();
    let mut hover_id: u8 = 0;
    let mut need_draw = true;
    let mut mapped = false;
    let mut lay = DrivePropsLayout::default();

    loop {
        if need_draw {
            need_draw = false;
            lay = paint_drive_properties(
                &mut dlg.surf,
                text,
                pal,
                scale,
                d,
                all_local,
                ic_pix.as_ref(),
                active_tab,
                &label_text,
                label_focused,
                hw_selected,
                &status_note,
                hover_id,
            );
            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let mut need_parent = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == parent {
                        need_parent = true;
                    } else if e.window == dlg.win {
                        need_draw = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return outcome;
                }
                Event::KeyPress(kp) => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        if label_focused {
                            label_focused = false;
                            label_text = d.label.clone();
                            need_draw = true;
                        } else {
                            drop(dlg);
                            repaint_parent();
                            return outcome;
                        }
                    } else if ks == XK_RETURN {
                        let trimmed = label_text.trim();
                        if !trimmed.is_empty() && trimmed != d.label {
                            outcome.label_changed = Some((d.key.clone(), trimmed.to_string()));
                        }
                        drop(dlg);
                        repaint_parent();
                        return outcome;
                    } else if label_focused {
                        if ks == XK_BACKSPACE {
                            label_text.pop();
                            need_draw = true;
                        } else {
                            let typed = crate::typed_char(conn, kp.detail, u16::from(kp.state));
                            if let Some(ch) = typed.filter(|_| label_text.len() < 48) {
                                label_text.push(ch);
                                need_draw = true;
                            }
                        }
                    }
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let mx = m.event_x as i32;
                    let my = m.event_y as i32;
                    let nh = if hit_rect(mx, my, lay.ok_rect) {
                        1
                    } else if hit_rect(mx, my, lay.cancel_rect) {
                        2
                    } else if lay.cleanup_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        10
                    } else if lay.letter_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        11
                    } else if lay.mount_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        12
                    } else if lay.unlock_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        13
                    } else if lay.tools_check_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        20
                    } else if lay.tools_opt_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        21
                    } else if lay.share_btn_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        30
                    } else {
                        0
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let mx = bp.event_x as i32;
                    let my = bp.event_y as i32;
                    label_focused = active_tab == 0 && hit_rect(mx, my, lay.label_rect);
                    if hit_rect(mx, my, lay.cancel_rect) {
                        drop(dlg);
                        repaint_parent();
                        return outcome;
                    } else if hit_rect(mx, my, lay.ok_rect) {
                        let trimmed = label_text.trim();
                        if !trimmed.is_empty() && trimmed != d.label {
                            outcome.label_changed = Some((d.key.clone(), trimmed.to_string()));
                        }
                        drop(dlg);
                        repaint_parent();
                        return outcome;
                    } else if let Some(ti) = lay.tab_rects.iter().position(|&r| hit_rect(mx, my, r)) {
                        active_tab = ti;
                        status_note.clear();
                        need_draw = true;
                    } else if lay.cleanup_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        if let Some(ref mp) = d.mount_point {
                            if fs_ops::launch_disk_cleanup(mp) {
                                status_note = format!("{}: {}", i18n::tr("Disk Cleanup"), mp.display());
                            } else {
                                status_note = format!("nfua-cleanup: {}", i18n::tr("not installed"));
                            }
                            need_draw = true;
                        }
                    } else if lay.letter_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        let all: Vec<DriveInfo> = all_local.iter().chain(all_net.iter()).cloned().collect();
                        let dlg_win = dlg.win;
                        let mut repaint_both = || {
                            repaint_parent();
                            dlg.present();
                        };
                        if let Some(ch) = show_change_drive_letter_dialog(
                            conn,
                            screen_num,
                            dlg_win,
                            text,
                            pal,
                            scale,
                            d,
                            &all,
                            &mut repaint_both,
                        ) {
                            outcome.letter_changed = Some((d.key.clone(), ch.letter, ch.swap));
                            drop(dlg);
                            repaint_parent();
                            return outcome;
                        }
                        need_draw = true;
                    } else if lay.mount_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        if fs_ops::launch_disk_management(Some(&d.dev)) {
                            status_note = i18n::tr("Opened Disk Management.").into();
                        } else {
                            status_note = format!("nfua-diskmgmt: {}", i18n::tr("not installed"));
                        }
                        need_draw = true;
                    } else if lay.unlock_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        outcome.unlock_requested = true;
                        drop(dlg);
                        repaint_parent();
                        return outcome;
                    } else if lay.tools_check_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        if fs_ops::launch_disk_management(Some(&d.dev)) {
                            status_note = i18n::tr("Opened Disk Management for file system check.").into();
                        } else {
                            status_note = format!("{} {} — {}", i18n::tr("File system:"), d.fs_type, i18n::tr("OK"));
                        }
                        need_draw = true;
                    } else if lay.tools_opt_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        if fs_ops::launch_disk_management(Some(&d.dev)) {
                            status_note = i18n::tr("Opened Disk Management for drive optimization.").into();
                        } else {
                            status_note = i18n::tr("Scheduled SSD TRIM is managed by fstrim.timer.").into();
                        }
                        need_draw = true;
                    } else if lay.share_btn_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        if let Some(ref mp) = d.mount_point {
                            if fs_ops::launch_sharing(mp) {
                                status_note = i18n::tr("Opened Folder Sharing.").into();
                            } else {
                                status_note = format!("nfua-sharing: {}", i18n::tr("not installed"));
                            }
                            need_draw = true;
                        }
                    } else {
                        for &(idx, r) in &lay.hw_rows {
                            if hit_rect(mx, my, r) {
                                hw_selected = idx;
                                break;
                            }
                        }
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
            continue;
        }
        if need_draw {
            continue;
        }
        wait_x11_event_blocking(conn, -1);
    }
}

#[allow(clippy::too_many_arguments)]
fn show_path_properties_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    paths: &[PathBuf],
    repaint_parent: &mut dyn FnMut(),
) -> PropertiesOutcome {
    let mut outcome = PropertiesOutcome::default();
    let single = paths.len() == 1;
    let first_p = paths.first().cloned().unwrap_or_else(|| PathBuf::from("/"));
    let meta = fs::symlink_metadata(&first_p).ok();
    let is_dir = single && meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
    let is_link = single && meta.as_ref().map(|m| m.file_type().is_symlink()).unwrap_or(false);
    let orig_name = if single {
        first_p.file_name().and_then(|s| s.to_str()).unwrap_or("/").to_string()
    } else if i18n::current_locale() == "en" {
        format!("{} items selected", paths.len())
    } else {
        i18n::format_items_count(i18n::current_locale(), paths.len())
    };
    let icon_name = if single {
        fs_ops::icon_name_for(&first_p, &orig_name, is_dir)
    } else {
        "file".into()
    };
    let title = if single {
        if i18n::current_locale() == "en" {
            format!("{orig_name} Properties")
        } else {
            format!("{} {orig_name}", i18n::tr("Properties:"))
        }
    } else {
        i18n::tr("Multiple items Properties").into()
    };

    struct CancelOnDrop(Arc<AtomicBool>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    let stats_cancel = Arc::new(AtomicBool::new(false));
    let _stats_cancel_guard = CancelOnDrop(Arc::clone(&stats_cancel));
    let (mut logical_bytes, mut disk_bytes, mut nf, mut nd, mut stats_done, stats_rx) =
        if is_dir || !single {
            let (tx, rx) = mpsc::channel::<(u64, u64, usize, usize, bool)>();
            let ps_bg = paths.to_vec();
            let cancel_bg = Arc::clone(&stats_cancel);
            std::thread::spawn(move || {
                fs_ops::folder_stats_with_disk_stream(&ps_bg, 250_000, &cancel_bg, |t, d, f, dr, done| {
                    let _ = tx.send((t, d, f, dr, done));
                });
            });
            (0u64, 0u64, 0usize, 0usize, false, Some(rx))
        } else if let Some(ref m) = meta {
            (m.len(), fs_ops::file_size_on_disk(m), 1usize, 0usize, true, None)
        } else {
            (0u64, 0u64, 0usize, 0usize, true, None)
        };

    let orig_mode = meta.as_ref().map(|m| m.permissions().mode() & 0o777).unwrap_or(0o644);
    let can_chmod = single
        && meta
            .as_ref()
            .map(|m| m.uid() == unsafe { libc::getuid() })
            .unwrap_or(false);
    let (owner_name, group_name) = meta
        .as_ref()
        .map(|m| fs_ops::owner_group_names(m.uid(), m.gid()))
        .unwrap_or_else(|| ("—".into(), "—".into()));
    let mode_str = meta
        .as_ref()
        .map(|m| fs_ops::filemode_string(m.mode()))
        .unwrap_or_else(|| "----------".into());
    let open_apps = if single && !is_dir && !is_link {
        fs_ops::discover_open_with_apps(&first_p)
    } else {
        Vec::new()
    };
    let sys_def_lbl = i18n::tr("System Default");
    let mut opens_with_lbl = if single && !is_dir && !is_link {
        let def_lbl = crate::openwith::default_app_display_name(&first_p);
        if def_lbl != sys_def_lbl {
            def_lbl
        } else {
            open_apps
                .first()
                .map(|(n, _)| n.clone())
                .unwrap_or_else(|| sys_def_lbl.into())
        }
    } else {
        sys_def_lbl.into()
    };

    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, &title, 444, 486, scale) else {
        return outcome;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let ic_pix = icons.load(&icon_name, sp(32, scale) as u32);
    let tab_specs: Vec<(&str, &str)> = if single && is_dir {
        vec![
            ("General", i18n::tr("General")),
            ("Permissions", i18n::tr("Permissions")),
            ("Sharing", i18n::tr("Sharing")),
            ("Details", i18n::tr("Details")),
        ]
    } else if single {
        vec![
            ("General", i18n::tr("General")),
            ("Permissions", i18n::tr("Permissions")),
            ("Details", i18n::tr("Details")),
        ]
    } else {
        vec![("General", i18n::tr("General"))]
    };
    let tab_labels: Vec<&str> = tab_specs.iter().map(|&(_, l)| l).collect();

    let mut active_tab: usize = 0;
    let mut name_text = orig_name.clone();
    let mut name_focused = false;
    let mut perm_bits: u32 = orig_mode;
    let mut read_only = (orig_mode & 0o222) == 0;
    let mut hidden_attr = orig_name.starts_with('.');
    let mut sha256_str = String::new();
    let mut md5_str = String::new();
    let mut sha_job: Option<ChecksumJob> = None;
    let mut md5_job: Option<ChecksumJob> = None;
    let mut status_note = String::new();
    let mut hover_id: u8 = 0;
    let mut need_draw = true;
    let mut mapped = false;

    #[derive(Default)]
    struct PathPropsLayout {
        tab_rects: Vec<(i32, i32, i32, i32)>,
        name_rect: (i32, i32, i32, i32),
        ro_rect: (i32, i32, i32, i32),
        hid_rect: (i32, i32, i32, i32),
        openwith_rect: Option<(i32, i32, i32, i32)>,
        share_rect: Option<(i32, i32, i32, i32)>,
        sha_rect: Option<(i32, i32, i32, i32)>,
        md5_rect: Option<(i32, i32, i32, i32)>,
        perm_cells: Vec<(u32, (i32, i32, i32, i32))>,
    }
    let mut play = PathPropsLayout::default();

    loop {
        for (job, out) in [(&mut sha_job, &mut sha256_str), (&mut md5_job, &mut md5_str)] {
            if let Some(res) = job.as_ref().and_then(ChecksumJob::poll) {
                *job = None;
                *out = res.unwrap_or_else(|e| e);
                need_draw = true;
            }
        }
        // Poll async background folder stats without blocking modal responsiveness!
        if let Some(ref rx) = stats_rx {
            let mut got_tick = false;
            loop {
                match rx.try_recv() {
                    Ok((t, d, f, dr, done)) => {
                        logical_bytes = t;
                        disk_bytes = d;
                        nf = f;
                        nd = dr;
                        stats_done = done;
                        if !single {
                            name_text = if i18n::current_locale() == "en" {
                                format!("{nf} Files, {nd} Folders")
                            } else {
                                format!("{nf} {}, {nd} {}", i18n::tr("Files"), i18n::tr("Folders"))
                            };
                        }
                        got_tick = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        stats_done = true;
                        break;
                    }
                }
            }
            if got_tick {
                need_draw = true;
            }
        }

        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(14, scale);
        let t1 = sp(1, scale).max(1);
        let tab_y = sp(8, scale);
        let tab_h = sp(28, scale);
        let body_x = pad;
        let body_y = tab_y + tab_h;
        let body_w = w - pad * 2;
        let body_h = h - body_y - sp(48, scale);
        let px = body_x + sp(4, scale);
        let pw = body_w - sp(8, scale);
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let ok_w = dyn_btn_w(text, ok_lbl, 84, scale);
        let cancel_w = dyn_btn_w(text, cancel_lbl, 84, scale);
        let btn_h = sp(26, scale);
        let btn_y = h - sp(38, scale);
        let cancel_r = (w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - ok_w, btn_y, ok_w, btn_h);

        if need_draw {
            need_draw = false;
            play = PathPropsLayout::default();
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            play.tab_rects = draw_tab_strip(&mut dlg.surf, text, pal, &tab_labels, active_tab, body_x, tab_y, body_w, tab_h, scale);
            dlg.surf.fill_rect(body_x, body_y + body_h, body_w, t1, pal.rule);

            let mut y = body_y + sp(14, scale);
            let cur_tab = tab_specs.get(active_tab).map(|&(id, _)| id).unwrap_or("General");
            match cur_tab {
                "General" => {
                    if let Some(ref pix) = ic_pix {
                        dlg.surf.blit_icon(px, y, pix);
                    }
                    let inp_x = px + sp(46, scale);
                    let inp_w = pw - sp(46, scale);
                    let inp_h = sp(24, scale);
                    let inp_y = y + sp(4, scale);
                    dlg.surf.fill_rect(inp_x, inp_y, inp_w, inp_h, pal.field);
                    dlg.surf.stroke_rect(inp_x, inp_y, inp_w, inp_h, t1, if name_focused { pal.field_focus } else { pal.border });
                    let disp = text.elide_right(&name_text, inp_w - sp(12, scale), 12.0, scale, FontRole::UiRegular);
                    draw_text_top(&mut dlg.surf, text, &disp, inp_x + sp(6, scale), inp_y + sp(5, scale), inp_x + inp_w - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                    if name_focused {
                        let lw = text.measure_width(&disp, 12.0, scale, FontRole::UiRegular);
                        dlg.surf.fill_rect(inp_x + sp(7, scale) + lw, inp_y + sp(4, scale), t1, inp_h - sp(8, scale), pal.text);
                    }
                    play.name_rect = (inp_x, inp_y, inp_w, inp_h);

                    y += sp(42, scale);
                    dlg.surf.fill_rect(px, y, pw, t1, pal.rule);
                    y += sp(10, scale);

                    let k_type = i18n::tr("Type:");
                    let k_open = i18n::tr("Opens with:");
                    let k_loc = i18n::tr("Location:");
                    let k_sz = i18n::tr("Size:");
                    let k_dsz = i18n::tr("Size on disk:");
                    let k_cont = i18n::tr("Contains:");
                    let k_chg = i18n::tr("Changed:");
                    let k_mod = i18n::tr("Modified:");
                    let k_acc = i18n::tr("Accessed:");
                    let k_attr = i18n::tr("Attributes:");
                    let gen_lbl_max = max_label_w(
                        text,
                        &[k_type, k_open, k_loc, k_sz, k_dsz, k_cont, k_chg, k_mod, k_acc, k_attr],
                        12.0,
                        scale,
                    );
                    let val_x = (px + gen_lbl_max + sp(12, scale)).max(px + sp(106, scale));
                    let type_str = if single {
                        i18n::tr_dyn(&fs_ops::type_name(&orig_name, is_dir)).into_owned()
                    } else {
                        i18n::tr("Multiple Types").into()
                    };
                    draw_text_top(&mut dlg.surf, text, k_type, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &type_str, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);

                    if single && !is_dir && !is_link {
                        draw_text_top(&mut dlg.surf, text, k_open, px, y + sp(2, scale), val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                        let chg_lbl = i18n::tr("Change...");
                        let ow_bw = dyn_btn_w(text, chg_lbl, 80, scale);
                        let ow_bh = sp(22, scale);
                        let ow_r = (px + pw - ow_bw, y - sp(1, scale), ow_bw, ow_bh);
                        let ow_e = text.elide_right(&opens_with_lbl, ow_r.0 - val_x - sp(6, scale), 12.0, scale, FontRole::UiRegular);
                        draw_text_top(&mut dlg.surf, text, &ow_e, val_x, y + sp(2, scale), ow_r.0 - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                        draw_button(&mut dlg.surf, text, pal, ow_r.0, ow_r.1, ow_r.2, ow_r.3, chg_lbl, hover_id == 40, false, true, scale);
                        play.openwith_rect = Some(ow_r);
                        y += sp(24, scale);
                    }

                    let loc_str = first_p
                        .parent()
                        .map(|p| {
                            if single || i18n::current_locale() != "en" {
                                p.display().to_string()
                            } else {
                                format!("All in {}", p.display())
                            }
                        })
                        .unwrap_or_else(|| "/".into());
                    let loc_e = text.elide_right(&loc_str, px + pw - val_x, 12.0, scale, FontRole::UiRegular);
                    draw_text_top(&mut dlg.surf, text, k_loc, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &loc_e, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);

                    let suffix = if stats_done { "" } else { i18n::tr("  (calculating...)") };
                    let sz_str = format!("{} ({}){suffix}", fs_ops::fmt_size(logical_bytes), fs_ops::fmt_bytes_full(logical_bytes));
                    draw_text_top(&mut dlg.surf, text, k_sz, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &sz_str, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);

                    let dsz_str = format!("{} ({})", fs_ops::fmt_size(disk_bytes), fs_ops::fmt_bytes_full(disk_bytes));
                    draw_text_top(&mut dlg.surf, text, k_dsz, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &dsz_str, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);

                    if is_dir || !single {
                        let base_cont = if i18n::current_locale() == "en" {
                            format!("{nf} Files, {nd} Folders")
                        } else {
                            format!("{nf} {}, {nd} {}", i18n::tr("Files"), i18n::tr("Folders"))
                        };
                        let cont = if stats_done {
                            base_cont
                        } else {
                            format!("{base_cont}...")
                        };
                        draw_text_top(&mut dlg.surf, text, k_cont, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                        draw_text_top(&mut dlg.surf, text, &cont, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                        y += sp(22, scale);
                    }

                    if let Some(ref m) = meta {
                        if single {
                            y += sp(4, scale);
                            dlg.surf.fill_rect(px, y, pw, t1, pal.rule);
                            y += sp(10, scale);
                            draw_text_top(&mut dlg.surf, text, k_chg, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                            draw_text_top(&mut dlg.surf, text, &fs_ops::fmt_mtime(m.ctime()), val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                            y += sp(22, scale);
                            draw_text_top(&mut dlg.surf, text, k_mod, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                            draw_text_top(&mut dlg.surf, text, &fs_ops::fmt_mtime(m.mtime()), val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                            y += sp(22, scale);
                            draw_text_top(&mut dlg.surf, text, k_acc, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                            draw_text_top(&mut dlg.surf, text, &fs_ops::fmt_mtime(m.atime()), val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                            y += sp(24, scale);

                            dlg.surf.fill_rect(px, y, pw, t1, pal.rule);
                            y += sp(10, scale);
                            draw_text_top(&mut dlg.surf, text, k_attr, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                            let ro_lbl = i18n::tr("Read-only");
                            let ro_tw = text.measure_width(ro_lbl, 12.0, scale, FontRole::UiRegular);
                            let hid_lbl = i18n::tr("Hidden");
                            let hid_tw = text.measure_width(hid_lbl, 12.0, scale, FontRole::UiRegular);
                            draw_checkbox(&mut dlg.surf, pal, val_x, y + sp(1, scale), read_only, scale);
                            draw_text_top(&mut dlg.surf, text, ro_lbl, val_x + sp(20, scale), y, val_x + sp(24, scale) + ro_tw, 12.0, scale, FontRole::UiRegular, pal.text);
                            play.ro_rect = (val_x, y - sp(2, scale), sp(26, scale) + ro_tw, sp(20, scale));

                            let hx = val_x + sp(32, scale) + ro_tw;
                            draw_checkbox(&mut dlg.surf, pal, hx, y + sp(1, scale), hidden_attr, scale);
                            draw_text_top(&mut dlg.surf, text, hid_lbl, hx + sp(20, scale), y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                            play.hid_rect = (hx, y - sp(2, scale), sp(26, scale) + hid_tw, sp(20, scale));
                        }
                    }
                }
                "Permissions" => {
                    let k_own = i18n::tr("Owner:");
                    let k_grp = i18n::tr("Group:");
                    let k_mod = i18n::tr("Mode:");
                    let r_own = i18n::tr("Owner");
                    let r_grp = i18n::tr("Group");
                    let r_oth = i18n::tr("Others");
                    let left_max = max_label_w(text, &[k_own, k_grp, k_mod, r_own, r_grp, r_oth], 12.0, scale);
                    let val_x = (px + left_max + sp(14, scale)).max(px + sp(106, scale));
                    draw_text_top(&mut dlg.surf, text, k_own, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &owner_name, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);
                    draw_text_top(&mut dlg.surf, text, k_grp, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &group_name, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                    y += sp(22, scale);
                    draw_text_top(&mut dlg.surf, text, k_mod, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                    draw_text_top(&mut dlg.surf, text, &format!("{mode_str}  ({perm_bits:04o})"), val_x, y, px + pw, 12.0, scale, FontRole::Mono, pal.text);
                    y += sp(28, scale);
                    dlg.surf.fill_rect(px, y, pw, t1, pal.rule);
                    y += sp(14, scale);

                    // 3x3 interactive permission grid (Owner/Group/Others x Read/Write/Run-or-Open)
                    let cols = [
                        i18n::tr("Read"),
                        i18n::tr("Write"),
                        if is_dir { i18n::tr("Open") } else { i18n::tr("Run") },
                    ];
                    let col_hdr_need = cols
                        .iter()
                        .map(|c| text.measure_width(c, 12.0, scale, FontRole::UiBold) + sp(14, scale))
                        .max()
                        .unwrap_or(0);
                    let col_step = sp(80, scale)
                        .max(col_hdr_need)
                        .min(((px + pw - val_x) / 3).max(sp(74, scale)));
                    let col_x = [val_x, val_x + col_step, val_x + col_step * 2];
                    for (ci, &cl) in cols.iter().enumerate() {
                        draw_text_top(&mut dlg.surf, text, cl, col_x[ci], y, px + pw, 12.0, scale, FontRole::UiBold, pal.text);
                    }
                    y += sp(26, scale);
                    for (who, shift) in [(r_own, 6u32), (r_grp, 3u32), (r_oth, 0u32)] {
                        draw_text_top(&mut dlg.surf, text, who, px, y, col_x[0] - sp(8, scale), 12.0, scale, FontRole::UiRegular, pal.text);
                        for (ci, bit) in [4u32, 2u32, 1u32].iter().enumerate() {
                            let mask = bit << shift;
                            let checked = (perm_bits & mask) != 0;
                            draw_checkbox(&mut dlg.surf, pal, col_x[ci] + sp(4, scale), y, checked, scale);
                            play.perm_cells.push((mask, (col_x[ci], y - sp(2, scale), sp(44, scale), sp(22, scale))));
                        }
                        y += sp(28, scale);
                    }
                    if !can_chmod {
                        let own_e = text.elide_right(i18n::tr("Only the file owner can modify permissions."), pw, 11.0, scale, FontRole::UiRegular);
                        draw_text_top(&mut dlg.surf, text, &own_e, px, y + sp(8, scale), px + pw, 11.0, scale, FontRole::UiRegular, pal.note);
                    }
                }
                "Sharing" => {
                    draw_text_top(&mut dlg.surf, text, i18n::tr("Network File and Folder Sharing"), px, y, px + pw, 12.0, scale, FontRole::UiBold, pal.text);
                    let pe = text.elide_right(&first_p.display().to_string(), pw, 11.5, scale, FontRole::UiRegular);
                    draw_text_top(&mut dlg.surf, text, &pe, px, y + sp(26, scale), px + pw, 11.5, scale, FontRole::UiRegular, pal.text);
                    let sh_desc = wrap_dialog_lines(
                        text,
                        i18n::tr("Share this folder on your private network with Samba."),
                        pw,
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        2,
                    );
                    let mut sy = y + sp(48, scale);
                    for ln in &sh_desc {
                        draw_text_top(&mut dlg.surf, text, ln, px, sy, px + pw, 11.5, scale, FontRole::UiRegular, pal.dim);
                        sy += sp(16, scale);
                    }
                    let sh_lbl = i18n::tr("Advanced Sharing...");
                    let bw = dyn_btn_w(text, sh_lbl, 156, scale);
                    let bh = sp(25, scale);
                    let sr = (px + pw - bw, sy + sp(12, scale), bw, bh);
                    draw_button(&mut dlg.surf, text, pal, sr.0, sr.1, sr.2, sr.3, sh_lbl, hover_id == 41, false, true, scale);
                    dlg.surf.fill_rect(px, sr.1 + bh + sp(12, scale), pw, t1, pal.rule);
                    play.share_rect = Some(sr);
                }
                _ => {
                    // Details tab
                    let k_name = i18n::tr("Name:");
                    let k_itype = i18n::tr("Item type:");
                    let k_fpath = i18n::tr("Folder path:");
                    let k_sz = i18n::tr("Size:");
                    let k_dsz = i18n::tr("Size on disk:");
                    let k_own = i18n::tr("Owner:");
                    let k_perm = i18n::tr("Permissions:");
                    let k_link = i18n::tr("Link target:");
                    let det_max = max_label_w(
                        text,
                        &[k_name, k_itype, k_fpath, k_sz, k_dsz, k_own, k_perm, k_link],
                        12.0,
                        scale,
                    );
                    let val_x = (px + det_max + sp(12, scale)).max(px + sp(106, scale));
                    let mut drows: Vec<(&str, String)> = vec![
                        (k_name, orig_name.clone()),
                        (k_itype, i18n::tr_dyn(&fs_ops::type_name(&orig_name, is_dir)).into_owned()),
                        (k_fpath, first_p.parent().map(|p| p.display().to_string()).unwrap_or_else(|| "/".into())),
                        (k_sz, fs_ops::fmt_size(logical_bytes)),
                        (k_dsz, fs_ops::fmt_size(disk_bytes)),
                        (k_own, format!("{owner_name}:{group_name}")),
                        (k_perm, format!("{mode_str} ({perm_bits:04o})")),
                    ];
                    if is_link {
                        if let Ok(tgt) = fs::read_link(&first_p) {
                            drows.push((k_link, tgt.display().to_string()));
                        }
                    }
                    for (k, v) in &drows {
                        draw_text_top(&mut dlg.surf, text, k, px, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                        let ve = text.elide_right(v, px + pw - val_x, 12.0, scale, FontRole::UiRegular);
                        draw_text_top(&mut dlg.surf, text, &ve, val_x, y, px + pw, 12.0, scale, FontRole::UiRegular, pal.text);
                        y += sp(22, scale);
                    }
                    if single && !is_dir && first_p.is_file() {
                        y += sp(6, scale);
                        dlg.surf.fill_rect(px, y, pw, t1, pal.rule);
                        y += sp(12, scale);
                        let sha_lbl = i18n::tr("Calc SHA-256");
                        let md5_lbl = i18n::tr("Calc MD5");
                        let bw = dyn_btn_w(text, sha_lbl, 106, scale);
                        let mw = dyn_btn_w(text, md5_lbl, 92, scale);
                        let bh = sp(24, scale);
                        let sr = (px, y, bw, bh);
                        draw_button(&mut dlg.surf, text, pal, sr.0, sr.1, sr.2, sr.3, sha_lbl, hover_id == 42, false, true, scale);
                        play.sha_rect = Some(sr);
                        let mr = (px + bw + sp(8, scale), y, mw, bh);
                        draw_button(&mut dlg.surf, text, pal, mr.0, mr.1, mr.2, mr.3, md5_lbl, hover_id == 43, false, true, scale);
                        play.md5_rect = Some(mr);
                        y += sp(32, scale);
                        if !sha256_str.is_empty() {
                            let s = text.elide_right(&format!("SHA-256: {sha256_str}"), pw, 10.5, scale, FontRole::Mono);
                            draw_text_top(&mut dlg.surf, text, &s, px, y, px + pw, 10.5, scale, FontRole::Mono, pal.text);
                            y += sp(18, scale);
                        }
                        if !md5_str.is_empty() {
                            let s = text.elide_right(&format!("MD5: {md5_str}"), pw, 10.5, scale, FontRole::Mono);
                            draw_text_top(&mut dlg.surf, text, &s, px, y, px + pw, 10.5, scale, FontRole::Mono, pal.text);
                        }
                    }
                }
            }

            if !status_note.is_empty() {
                draw_text_top(&mut dlg.surf, text, &status_note, px, body_y + body_h - sp(24, scale), px + pw, 11.0, scale, FontRole::UiRegular, pal.note);
            }

            draw_button(&mut dlg.surf, text, pal, ok_r.0, ok_r.1, ok_r.2, ok_r.3, ok_lbl, hover_id == 1, true, true, scale);
            draw_button(&mut dlg.surf, text, pal, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3, cancel_lbl, hover_id == 2, false, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let commit_and_close = |outcome: &mut PropertiesOutcome,
                                name_text: &str,
                                hidden_attr: bool,
                                perm_bits: u32| {
            if single {
                let mut target_path = first_p.clone();
                // Apply chmod if permissions changed
                if can_chmod && perm_bits != orig_mode {
                    if let Ok(m) = fs::metadata(&target_path) {
                        let mut p = m.permissions();
                        p.set_mode(perm_bits);
                        if fs::set_permissions(&target_path, p).is_ok() {
                            outcome.perms_changed = true;
                        }
                    }
                }
                // Apply rename / hidden-dot toggle if changed
                let mut desired = name_text.trim().to_string();
                if hidden_attr && !desired.starts_with('.') {
                    desired.insert(0, '.');
                } else if !hidden_attr && desired.starts_with('.') && orig_name.starts_with('.') {
                    desired = desired.trim_start_matches('.').to_string();
                }
                if !desired.is_empty() && desired != orig_name && !desired.contains('/') {
                    if let Some(par) = target_path.parent() {
                        let dst = par.join(&desired);
                        if !fs_ops::fenced_out(&dst) && crate::fs_robust::rename_no_clobber(&target_path, &dst).is_ok() {
                            outcome.renamed = Some((target_path.clone(), dst.clone()));
                            target_path = dst;
                        }
                    }
                }
                let _ = target_path;
            }
        };

        let mut need_parent = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == parent {
                        need_parent = true;
                    } else if e.window == dlg.win {
                        need_draw = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return outcome;
                }
                Event::KeyPress(kp) => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        if name_focused {
                            name_focused = false;
                            name_text = orig_name.clone();
                            need_draw = true;
                        } else {
                            drop(dlg);
                            repaint_parent();
                            return outcome;
                        }
                    } else if ks == XK_RETURN {
                        commit_and_close(&mut outcome, &name_text, hidden_attr, perm_bits);
                        drop(dlg);
                        repaint_parent();
                        return outcome;
                    } else if name_focused {
                        if ks == XK_BACKSPACE {
                            name_text.pop();
                            need_draw = true;
                        } else {
                            let typed = crate::typed_char(conn, kp.detail, u16::from(kp.state));
                            if let Some(ch) = typed.filter(|&c| c != '/') {
                                name_text.push(ch);
                                need_draw = true;
                            }
                        }
                    }
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let mx = m.event_x as i32;
                    let my = m.event_y as i32;
                    let nh = if hit_rect(mx, my, ok_r) {
                        1
                    } else if hit_rect(mx, my, cancel_r) {
                        2
                    } else if play.openwith_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        40
                    } else if play.share_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        41
                    } else if play.sha_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        42
                    } else if play.md5_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        43
                    } else {
                        0
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let mx = bp.event_x as i32;
                    let my = bp.event_y as i32;
                    name_focused = single && active_tab == 0 && hit_rect(mx, my, play.name_rect);
                    if hit_rect(mx, my, cancel_r) {
                        drop(dlg);
                        repaint_parent();
                        return outcome;
                    } else if hit_rect(mx, my, ok_r) {
                        commit_and_close(&mut outcome, &name_text, hidden_attr, perm_bits);
                        drop(dlg);
                        repaint_parent();
                        return outcome;
                    } else if let Some(ti) = play.tab_rects.iter().position(|&r| hit_rect(mx, my, r)) {
                        active_tab = ti;
                        status_note.clear();
                        need_draw = true;
                    } else if single && active_tab == 0 && hit_rect(mx, my, play.ro_rect) {
                        if can_chmod {
                            read_only = !read_only;
                            if read_only {
                                perm_bits &= !0o222;
                            } else {
                                perm_bits |= 0o200;
                            }
                            status_note.clear();
                        } else {
                            status_note = i18n::tr("Only the file owner can change Read-only.").into();
                        }
                        need_draw = true;
                    } else if single && active_tab == 0 && hit_rect(mx, my, play.hid_rect) {
                        hidden_attr = !hidden_attr;
                        need_draw = true;
                    } else if play.openwith_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        if let Some(chosen) = crate::openwith::show_choose_app_dialog(
                            conn,
                            screen_num,
                            dlg.win,
                            text,
                            icons,
                            pal,
                            scale,
                            &first_p,
                            crate::openwith::ChooseAppMode::ChangeDefault,
                            repaint_parent,
                        ) {
                            opens_with_lbl = chosen.app.name;
                            status_note = format!("{}: {opens_with_lbl}", i18n::tr("Opens with:"));
                        }
                        need_draw = true;
                    } else if play.share_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        if fs_ops::launch_sharing(&first_p) {
                            status_note = i18n::tr("Opened Folder Sharing.").into();
                        } else {
                            status_note = format!("nfua-sharing: {}", i18n::tr("not installed"));
                        }
                        need_draw = true;
                    } else if play.sha_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        sha256_str = i18n::tr("Calculating...").into();
                        sha_job = Some(ChecksumJob::start(&first_p, "sha256"));
                        need_draw = true;
                    } else if play.md5_rect.is_some_and(|r| hit_rect(mx, my, r)) {
                        md5_str = i18n::tr("Calculating...").into();
                        md5_job = Some(ChecksumJob::start(&first_p, "md5"));
                        need_draw = true;
                    } else if can_chmod {
                        for &(mask, r) in &play.perm_cells {
                            if hit_rect(mx, my, r) {
                                perm_bits ^= mask;
                                read_only = (perm_bits & 0o222) == 0;
                                break;
                            }
                        }
                        need_draw = true;
                    } else {
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
            continue;
        }
        if need_draw {
            continue;
        }
        let has_active_job = sha_job.is_some()
            || md5_job.is_some()
            || (stats_rx.is_some() && !stats_done);
        wait_x11_event_blocking(conn, properties_poll_timeout_ms(has_active_job));
    }
}

#[derive(Debug, Clone, Copy)]
struct StorageGaugeColors {
    used_start: Rgb,
    used_end: Rgb,
    used_swatch: Rgb,
    used_border: Rgb,
    track: Rgb,
    track_outer_sheen: Rgb,
    track_inner_sheen: Rgb,
    track_swatch_border: Rgb,
}

fn storage_gauge_colors(light: bool, used_frac: f64) -> StorageGaugeColors {
    let (used_start, used_end, used_swatch, used_border) = if used_frac >= 0.93 {
        // Coral-red critical tier (>= 93% full)
        (
            (0xFF, 0x45, 0x57),
            (0xE8, 0x11, 0x23),
            (0xE8, 0x11, 0x23),
            if light { (0xC0, 0x10, 0x1E) } else { (0xFF, 0x6A, 0x78) },
        )
    } else if used_frac >= 0.85 {
        // Warm amber warning tier (>= 85% full)
        (
            (0xFB, 0xBF, 0x24),
            (0xF5, 0x9E, 0x0B),
            (0xF5, 0x9E, 0x0B),
            if light { (0xC7, 0x7C, 0x06) } else { (0xFD, 0xD2, 0x58) },
        )
    } else {
        // Crisp modern accent blue tier
        (
            (0x20, 0xA0, 0xF0),
            (0x00, 0x78, 0xD7),
            (0x0F, 0x8C, 0xE3),
            if light { (0x00, 0x62, 0xB3) } else { (0x4A, 0xB6, 0xF7) },
        )
    };
    let (track, track_outer_sheen, track_inner_sheen, track_swatch_border) = if light {
        (
            (0xD6, 0xDA, 0xE0),
            (0xB8, 0xBE, 0xC8),
            (0xC2, 0xC7, 0xD0),
            (0xB4, 0xBA, 0xC4),
        )
    } else {
        (
            (0x3C, 0x40, 0x48),
            (0x54, 0x5A, 0x66),
            (0x23, 0x26, 0x2B),
            (0x52, 0x58, 0x64),
        )
    };
    StorageGaugeColors {
        used_start,
        used_end,
        used_swatch,
        used_border,
        track,
        track_outer_sheen,
        track_inner_sheen,
        track_swatch_border,
    }
}

#[inline]
fn lerp_rgb(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    (
        (a.0 as f64 + (b.0 as f64 - a.0 as f64) * t).round().clamp(0.0, 255.0) as u8,
        (a.1 as f64 + (b.1 as f64 - a.1 as f64) * t).round().clamp(0.0, 255.0) as u8,
        (a.2 as f64 + (b.2 as f64 - a.2 as f64) * t).round().clamp(0.0, 255.0) as u8,
    )
}

#[inline]
fn scale_rgb_luma(c: Rgb, factor: f64) -> Rgb {
    (
        (c.0 as f64 * factor).round().clamp(0.0, 255.0) as u8,
        (c.1 as f64 * factor).round().clamp(0.0, 255.0) as u8,
        (c.2 as f64 * factor).round().clamp(0.0, 255.0) as u8,
    )
}

/// Draw a sleek anti-aliased slightly-rounded legend swatch with a delicate 1-px border.
fn draw_aa_rounded_swatch(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    radius: f64,
    fill_col: Rgb,
    border_col: Rgb,
) {
    if sz <= 0 {
        return;
    }
    let half = sz as f64 * 0.5;
    let r = radius.clamp(0.0, half);
    let cx = x as f64 + half;
    let cy = y as f64 + half;
    let bx = half - r;
    let by = half - r;
    for py in (y - 1)..=(y + sz) {
        for px in (x - 1)..=(x + sz) {
            let dx = (px as f64 + 0.5 - cx).abs() - bx;
            let dy = (py as f64 + 0.5 - cy).abs() - by;
            let sdf = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r;
            let cov = (0.5 - sdf).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            // Subtle 1-px hairline rim on the outer border (no harsh black stroke)
            let rim = (1.0 - (sdf + 0.6).abs()).clamp(0.0, 1.0) * 0.45;
            let col = lerp_rgb(fill_col, border_col, rim);
            blend_px_bgra(surf, px, py, col, (cov * 255.0).round() as u8);
        }
    }
}

/// Render a silky 8-bit SDF anti-aliased modern donut / ring storage gauge.
/// Starts at 12 o'clock clockwise with smooth rounded arc caps, subtle radial/sweep depth,
/// and a recessed track with delicate 1-px inner/outer hairline sheen.
fn draw_modern_storage_donut(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    r_in: f64,
    r_out: f64,
    used_frac: f64,
    colors: &StorageGaugeColors,
) {
    let r_mid = 0.5 * (r_in + r_out);
    let half_w = 0.5 * (r_out - r_in);
    let sweep = used_frac.clamp(0.0, 1.0) * std::f64::consts::TAU;
    let p0x = 0.0_f64;
    let p0y = -r_mid;
    let p1x = r_mid * sweep.sin();
    let p1y = -r_mid * sweep.cos();
    let cx_f = cx as f64;
    let cy_f = cy as f64;
    let bound = r_out.ceil() as i32 + 2;

    for py in (cy - bound)..=(cy + bound) {
        let dy = py as f64 + 0.5 - cy_f;
        for px in (cx - bound)..=(cx + bound) {
            let dx = px as f64 + 0.5 - cx_f;
            let r = dx.hypot(dy);
            let d_ring = (r - r_mid).abs() - half_w;
            let track_cov = (0.5 - d_ring).clamp(0.0, 1.0);
            if track_cov <= 0.0 {
                continue;
            }

            // Recessed track color with delicate 1-px inner & outer hairline sheen
            let outer_rim = (1.0 - (r - (r_out - 0.5)).abs()).clamp(0.0, 1.0) * 0.38;
            let inner_rim = (1.0 - (r - (r_in + 0.5)).abs()).clamp(0.0, 1.0) * 0.32;
            let mut track_col = lerp_rgb(colors.track, colors.track_outer_sheen, outer_rim);
            track_col = lerp_rgb(track_col, colors.track_inner_sheen, inner_rim);

            // Analytical SDF for the used-space arc with semicircular rounded caps
            let (arc_cov, arc_t) = if used_frac <= 0.0001 {
                (0.0, 0.0)
            } else if used_frac >= 0.9999 {
                let mut ang = dx.atan2(-dy);
                if ang < 0.0 {
                    ang += std::f64::consts::TAU;
                }
                (track_cov, (ang / std::f64::consts::TAU).clamp(0.0, 1.0))
            } else {
                let mut ang = dx.atan2(-dy);
                if ang < 0.0 {
                    ang += std::f64::consts::TAU;
                }
                if ang <= sweep {
                    let cov = (0.5 - ((r - r_mid).abs() - half_w)).clamp(0.0, 1.0);
                    (cov, (ang / sweep.max(1e-6)).clamp(0.0, 1.0))
                } else {
                    let d0 = (dx - p0x).hypot(dy - p0y);
                    let d1 = (dx - p1x).hypot(dy - p1y);
                    let (d_cap, t_cap) = if d0 <= d1 { (d0, 0.0) } else { (d1, 1.0) };
                    let cov = (0.5 - (d_cap - half_w)).clamp(0.0, 1.0);
                    (cov, t_cap)
                }
            };

            // Composite arc over track with zero edge fringe on shared inner/outer ring rims
            let arc_w = arc_cov;
            let track_w = (track_cov - arc_cov).max(0.0);
            let tot = arc_w + track_w;
            if tot <= 0.0 {
                continue;
            }

            let out_col = if arc_w > 0.0 {
                let u_rad = ((r - r_in) / (r_out - r_in).max(1.0)).clamp(0.0, 1.0);
                let base_arc = lerp_rgb(colors.used_start, colors.used_end, arc_t);
                // Subtle radial sheen (+5% outer rim, -4% inner rim) for crisp modern depth
                let arc_col = scale_rgb_luma(base_arc, 0.96 + 0.09 * u_rad);
                if track_w > 0.0 {
                    lerp_rgb(track_col, arc_col, arc_w / tot)
                } else {
                    arc_col
                }
            } else {
                track_col
            };
            blend_px_bgra(surf, px, py, out_col, (tot * 255.0).round() as u8);
        }
    }
}

// ---------------------------------------------------------------------------
// 4. R8 DaVinci Resolve Converter Dialog (`resolve_convert.py` 1:1)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_resolve_convert_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    sources: &[PathBuf],
    repaint_parent: &mut dyn FnMut(),
) -> bool {
    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        i18n::tr("Convert for DaVinci Resolve"),
        470,
        290,
        scale,
    ) else {
        return false;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut full_dnxhr = false;
    let mut subfolder = false;
    let mut job: Option<Arc<ResolveJobHandle>> = None;
    let mut status_msg = String::new();
    let mut hover = 0u8;
    let mut need_draw = true;
    let mut mapped = false;
    let finished_ok;

    loop {
        let mut clear_job = false;
        let mut done_ok = None;
        if let Some(ref j) = job {
            if !j.active.load(Ordering::SeqCst) {
                let err_opt = j.error.lock().ok().and_then(|e| e.clone());
                if let Some(e) = err_opt {
                    status_msg = e;
                    clear_job = true;
                    need_draw = true;
                } else {
                    done_ok = Some(!j.cancelled.load(Ordering::Relaxed));
                }
            } else {
                need_draw = true;
            }
        }
        if clear_job {
            job = None;
        }
        if let Some(ok) = done_ok {
            finished_ok = ok;
            break;
        }

        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(18, scale);
        let btn_y = h - sp(42, scale);
        let conv_lbl = i18n::tr("Convert");
        let cancel_lbl = i18n::tr("Cancel");
        let conv_w = dyn_btn_w(text, conv_lbl, 96, scale);
        let cancel_w = dyn_btn_w(text, cancel_lbl, 96, scale);
        let btn_h = sp(26, scale);
        let r_cancel = (w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let r_conv = (r_cancel.0 - sp(10, scale) - conv_w, btn_y, conv_w, btn_h);

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            let t1 = sp(1, scale).max(1);

            let title_str = if i18n::current_locale() == "en" {
                format!(
                    "Convert {} video {} for DaVinci Resolve",
                    sources.len(),
                    if sources.len() == 1 { "file" } else { "files" }
                )
            } else {
                format!("{} ({})", i18n::tr("Convert for DaVinci Resolve"), sources.len())
            };
            let title_e = text.elide_right(&title_str, w - pad * 2, 14.0, scale, FontRole::UiBold);
            draw_text_top(&mut dlg.surf, text, &title_e, pad, sp(16, scale), w - pad, 14.0, scale, FontRole::UiBold, pal.text);

            let r1_y = sp(56, scale);
            draw_radio(&mut dlg.surf, pal, pad, r1_y, !full_dnxhr, scale);
            draw_text_top(&mut dlg.surf, text, i18n::tr("Audio-Only PCM fix (Fast, lossless video copy)"), pad + sp(22, scale), r1_y - sp(1, scale), w - pad, 12.0, scale, FontRole::UiRegular, pal.text);
            draw_text_top(&mut dlg.surf, text, i18n::tr("Remuxes H.264/H.265 with PCM audio -> *_resolve_audio.mov"), pad + sp(22, scale), r1_y + sp(18, scale), w - pad, 11.0, scale, FontRole::UiRegular, pal.note);

            let r2_y = sp(106, scale);
            draw_radio(&mut dlg.surf, pal, pad, r2_y, full_dnxhr, scale);
            draw_text_top(&mut dlg.surf, text, i18n::tr("Full DNxHR SQ + PCM (Best Resolve compatibility)"), pad + sp(22, scale), r2_y - sp(1, scale), w - pad, 12.0, scale, FontRole::UiRegular, pal.text);
            draw_text_top(&mut dlg.surf, text, i18n::tr("Transcodes to 4:2:2 DNxHR SQ + PCM -> *_resolve.mov"), pad + sp(22, scale), r2_y + sp(18, scale), w - pad, 11.0, scale, FontRole::UiRegular, pal.note);

            let cb_y = sp(156, scale);
            draw_checkbox(&mut dlg.surf, pal, pad, cb_y, subfolder, scale);
            draw_text_top(&mut dlg.surf, text, i18n::tr("Save output into \"Resolve Ready\" subfolder"), pad + sp(22, scale), cb_y - sp(1, scale), w - pad, 12.0, scale, FontRole::UiRegular, pal.text);

            let pb_y = sp(194, scale);
            let pb_w = w - pad * 2;
            let pb_h = sp(14, scale);
            if let Some(ref j) = job {
                dlg.surf.fill_rect(pad, pb_y, pb_w, pb_h, pal.copy_track);
                dlg.surf.stroke_rect(pad, pb_y, pb_w, pb_h, t1, pal.copy_frame);
                let pct = j.file_pct.load(Ordering::Relaxed);
                let fw = ((pb_w - t1 * 2) as u64 * pct / 100) as i32;
                dlg.surf.fill_rect(pad + t1, pb_y + t1, fw, pb_h - t1 * 2, pal.progress_chunk);
                let st = j.status.lock().map(|s| s.clone()).unwrap_or_default();
                draw_text_top(&mut dlg.surf, text, &st, pad, pb_y + sp(20, scale), w - pad, 11.0, scale, FontRole::UiRegular, pal.dim);
            } else if !status_msg.is_empty() {
                draw_text_top(&mut dlg.surf, text, &status_msg, pad, pb_y, w - pad, 11.0, scale, FontRole::UiRegular, pal.warn);
            } else {
                draw_text_top(&mut dlg.surf, text, i18n::tr("Original video files are never overwritten."), pad, pb_y, w - pad, 11.0, scale, FontRole::UiRegular, pal.note);
            }

            draw_button(&mut dlg.surf, text, pal, r_conv.0, r_conv.1, r_conv.2, r_conv.3, conv_lbl, hover == 1, true, job.is_none(), scale);
            draw_button(&mut dlg.surf, text, pal, r_cancel.0, r_cancel.1, r_cancel.2, r_cancel.3, cancel_lbl, hover == 2, false, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let mut need_parent = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == parent {
                        need_parent = true;
                    } else if e.window == dlg.win {
                        need_draw = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    if let Some(ref j) = job {
                        j.cancelled.store(true, Ordering::SeqCst);
                    }
                    drop(dlg);
                    repaint_parent();
                    return false;
                }
                Event::KeyPress(kp) => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        if let Some(ref j) = job {
                            j.cancelled.store(true, Ordering::SeqCst);
                        }
                        drop(dlg);
                        repaint_parent();
                        return false;
                    } else if ks == XK_RETURN && job.is_none() {
                        job = Some(fs_ops::start_resolve_convert(sources.to_vec(), full_dnxhr, subfolder));
                        need_draw = true;
                    }
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let nh = if hit_rect(m.event_x as i32, m.event_y as i32, r_conv) {
                        1
                    } else if hit_rect(m.event_x as i32, m.event_y as i32, r_cancel) {
                        2
                    } else {
                        0
                    };
                    if nh != hover {
                        hover = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let mx = bp.event_x as i32;
                    let my = bp.event_y as i32;
                    if hit_rect(mx, my, r_cancel) {
                        if let Some(ref j) = job {
                            j.cancelled.store(true, Ordering::SeqCst);
                        }
                        drop(dlg);
                        repaint_parent();
                        return false;
                    } else if hit_rect(mx, my, r_conv) && job.is_none() {
                        job = Some(fs_ops::start_resolve_convert(sources.to_vec(), full_dnxhr, subfolder));
                        need_draw = true;
                    } else if job.is_none() {
                        if my >= sp(50, scale) && my < sp(95, scale) {
                            full_dnxhr = false;
                            need_draw = true;
                        } else if my >= sp(100, scale) && my < sp(145, scale) {
                            full_dnxhr = true;
                            need_draw = true;
                        } else if my >= sp(150, scale) && my < sp(182, scale) {
                            subfolder = !subfolder;
                            need_draw = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    drop(dlg);
    repaint_parent();
    finished_ok
}

// ---------------------------------------------------------------------------
// 5. R10 BitLocker / LUKS Unlock Drive Dialog (`encrypted_drives.py` 1:1)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_unlock_drive_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    drive: &DriveInfo,
    repaint_parent: &mut dyn FnMut(),
) -> Option<String> {
    let is_bitlocker = drive.enc_type == "bitlocker";
    let kind_tag = if is_bitlocker { "BitLocker" } else { "LUKS" };
    let title = format!("{} {} ({kind_tag})", i18n::tr("Unlock"), drive.label);
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, &title, 480, 320, scale) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut input = String::new();
    let mut read_only = is_bitlocker;
    let mut error_msg = String::new();
    let mut hover = 0u8;
    let mut need_draw = true;
    let mut mapped = false;

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(18, scale);
        let btn_y = h - sp(42, scale);
        let unlock_lbl = i18n::tr("Unlock");
        let cancel_lbl = i18n::tr("Cancel");
        let unlock_w = dyn_btn_w(text, unlock_lbl, 96, scale);
        let cancel_w = dyn_btn_w(text, cancel_lbl, 96, scale);
        let btn_h = sp(26, scale);
        let r_cancel = (w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let r_unlock = (r_cancel.0 - sp(10, scale) - unlock_w, btn_y, unlock_w, btn_h);

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            let t1 = sp(1, scale).max(1);

            let head = if i18n::current_locale() == "en" {
                if is_bitlocker && drive.clear_key {
                    format!("{} — BitLocker Clear Key Detected", drive.label)
                } else if is_bitlocker {
                    format!("Unlock BitLocker Drive: {}", drive.label)
                } else {
                    format!("Unlock LUKS Drive: {}", drive.label)
                }
            } else {
                format!("{} {} ({kind_tag})", i18n::tr("Unlock"), drive.label)
            };
            draw_text_top(&mut dlg.surf, text, &head, pad, sp(16, scale), w - pad, 14.0, scale, FontRole::UiBold, pal.text);

            let prompt = if is_bitlocker && drive.clear_key {
                i18n::tr("Pre-encrypted clear-key volume: click Unlock directly or enter recovery key:")
            } else if is_bitlocker {
                i18n::tr("Enter your 48-digit BitLocker recovery key (hyphens optional):")
            } else {
                i18n::tr("Enter your LUKS passphrase:")
            };
            let prompt_e = text.elide_right(prompt, w - pad * 2, 12.0, scale, FontRole::UiRegular);
            draw_text_top(&mut dlg.surf, text, &prompt_e, pad, sp(46, scale), w - pad, 12.0, scale, FontRole::UiRegular, pal.dim);

            let inp_y = sp(72, scale);
            let inp_w = w - pad * 2;
            let inp_h = sp(28, scale);
            dlg.surf.fill_rect(pad, inp_y, inp_w, inp_h, pal.field);
            dlg.surf.stroke_rect(pad, inp_y, inp_w, inp_h, t1, pal.field_focus);
            let shown = if is_bitlocker {
                input.clone()
            } else {
                "*".repeat(input.chars().count())
            };
            let display_text = if shown.is_empty() {
                if is_bitlocker { "000000-000000-..." } else { i18n::tr("Passphrase") }
            } else {
                &shown
            };
            let disp_col = if shown.is_empty() { pal.disabled } else { pal.text };
            draw_text_top(&mut dlg.surf, text, display_text, pad + sp(6, scale), inp_y + sp(7, scale), pad + inp_w - sp(6, scale), 12.0, scale, FontRole::Mono, disp_col);

            if is_bitlocker {
                let (digits, invalid) = fs_ops::count_bitlocker_digits(&input);
                let cnt = if invalid {
                    format!("{digits} / 48 (!)")
                } else {
                    format!("{digits} / 48")
                };
                let ccol = if invalid { pal.warn } else if digits == 48 { pal.progress_chunk } else { pal.note };
                draw_text_top(&mut dlg.surf, text, &cnt, pad, sp(106, scale), w - pad, 11.0, scale, FontRole::UiRegular, ccol);
            }

            let ro_y = sp(132, scale);
            draw_radio(&mut dlg.surf, pal, pad, ro_y, read_only, scale);
            let ro_e = text.elide_right(
                i18n::tr("Mount Read-Only (safest if Fast Startup was on)"),
                w - pad * 2 - sp(24, scale),
                12.0,
                scale,
                FontRole::UiRegular,
            );
            draw_text_top(&mut dlg.surf, text, &ro_e, pad + sp(22, scale), ro_y - sp(1, scale), w - pad, 12.0, scale, FontRole::UiRegular, pal.text);
            let rw_y = sp(158, scale);
            draw_radio(&mut dlg.surf, pal, pad, rw_y, !read_only, scale);
            draw_text_top(&mut dlg.surf, text, i18n::tr("Mount Read-Write"), pad + sp(22, scale), rw_y - sp(1, scale), w - pad, 12.0, scale, FontRole::UiRegular, pal.text);

            let guide = if is_bitlocker {
                i18n::tr("Unlocks via udisks2 + polkit without writing your key to disk.")
            } else {
                i18n::tr("LUKS partitions unlock and mount via udisks2.")
            };
            let guide_e = text.elide_right(guide, w - pad * 2, 11.0, scale, FontRole::UiRegular);
            draw_text_top(&mut dlg.surf, text, &guide_e, pad, sp(196, scale), w - pad, 11.0, scale, FontRole::UiRegular, pal.note);

            if !error_msg.is_empty() {
                draw_text_top(&mut dlg.surf, text, &error_msg, pad, sp(224, scale), w - pad, 11.0, scale, FontRole::UiRegular, pal.warn);
            }

            draw_button(&mut dlg.surf, text, pal, r_unlock.0, r_unlock.1, r_unlock.2, r_unlock.3, unlock_lbl, hover == 1, true, true, scale);
            draw_button(&mut dlg.surf, text, pal, r_cancel.0, r_cancel.1, r_cancel.2, r_cancel.3, cancel_lbl, hover == 2, false, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let mut try_unlock = false;
        let mut need_parent = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == parent {
                        need_parent = true;
                    } else if e.window == dlg.win {
                        need_draw = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::KeyPress(kp) => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if ks == XK_RETURN {
                        try_unlock = true;
                    } else if ks == XK_BACKSPACE {
                        input.pop();
                        error_msg.clear();
                        need_draw = true;
                    } else {
                        if let Some(ch) = crate::typed_char(conn, kp.detail, u16::from(kp.state)) {
                            input.push(ch);
                            error_msg.clear();
                            need_draw = true;
                        }
                    }
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let nh = if hit_rect(m.event_x as i32, m.event_y as i32, r_unlock) {
                        1
                    } else if hit_rect(m.event_x as i32, m.event_y as i32, r_cancel) {
                        2
                    } else {
                        0
                    };
                    if nh != hover {
                        hover = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let mx = bp.event_x as i32;
                    let my = bp.event_y as i32;
                    if hit_rect(mx, my, r_cancel) {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if hit_rect(mx, my, r_unlock) {
                        try_unlock = true;
                    } else if my >= sp(126, scale) && my < sp(152, scale) {
                        read_only = true;
                        need_draw = true;
                    } else if my >= sp(152, scale) && my < sp(180, scale) {
                        read_only = false;
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
        }
        if try_unlock {
            let pass_res: Result<String, String> = if is_bitlocker {
                if drive.clear_key && input.trim().is_empty() {
                    Ok(String::new())
                } else {
                    fs_ops::normalize_bitlocker_key(&input)
                }
            } else if input.is_empty() {
                Err(i18n::tr("Enter your LUKS passphrase:").into())
            } else {
                Ok(input.clone())
            };
            match pass_res {
                Ok(pass) => match fs_ops::unlock_encrypted_drive(&drive.dev, &pass, read_only) {
                    Ok(mp) => {
                        drop(dlg);
                        repaint_parent();
                        return Some(mp);
                    }
                    Err(e) => {
                        error_msg = e;
                        need_draw = true;
                    }
                },
                Err(e) => {
                    error_msg = e;
                    need_draw = true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(12));
    }
}

pub(crate) fn draw_radio(surf: &mut ShmSurface, pal: &ExplorerPalette, x: i32, y: i32, checked: bool, scale: f32) {
    let sz = sp(13, scale);
    let r = sz / 2;
    let cx = x + r;
    let cy = y + r;
    let ring = if checked { pal.accent } else { pal.button_border };
    for dy in -r..=r {
        for dx in -r..=r {
            let d2 = dx * dx + dy * dy;
            if d2 <= r * r {
                let col = if d2 >= (r - sp(1, scale)).pow(2) {
                    ring
                } else if checked && d2 <= (r / 2).pow(2) {
                    pal.accent
                } else {
                    pal.field
                };
                surf.fill_rect(cx + dx, cy + dy, 1, 1, col);
            }
        }
    }
}

pub(crate) fn draw_checkbox(surf: &mut ShmSurface, pal: &ExplorerPalette, x: i32, y: i32, checked: bool, scale: f32) {
    let sz = sp(13, scale);
    let t1 = sp(1, scale).max(1);
    if checked {
        surf.fill_rect(x, y, sz, sz, pal.accent);
        let t = sp(2, scale).max(1);
        for i in 0..sp(3, scale) {
            surf.fill_rect(x + sp(3, scale) + i, y + sp(6, scale) + i, t, t, pal.on_accent);
        }
        for i in 0..sp(5, scale) {
            surf.fill_rect(x + sp(5, scale) + i, y + sp(8, scale) - i, t, t, pal.on_accent);
        }
    } else {
        surf.fill_rect(x, y, sz, sz, pal.field);
        surf.stroke_rect(x, y, sz, sz, t1, pal.button_border);
    }
}

// ---------------------------------------------------------------------------
// 6. Interactive Menu Arranger Dialog (`Arrange this menu...` / `Edit this menu`)
// ---------------------------------------------------------------------------

/// Outcome of the interactive Menu Arranger modal dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuArrangerOutcome {
    pub order: Vec<String>,
    pub hidden: Vec<String>,
    pub reset_default: bool,
}

/// Build the persisted outcome for the Menu Arranger dialog.
///
/// When the user only toggled visibility without changing order (or moved rows back
/// to match `default_keys`), `order` stays empty so the default menu order and every
/// natural separator remain completely untouched.
pub(crate) fn build_arranger_outcome(
    rows: &[(String, bool)],
    default_keys: &[String],
    is_reset: bool,
) -> MenuArrangerOutcome {
    if is_reset {
        return MenuArrangerOutcome {
            order: Vec::new(),
            hidden: Vec::new(),
            reset_default: true,
        };
    }
    let current_order: Vec<String> = rows.iter().map(|(k, _)| k.clone()).collect();
    let hidden: Vec<String> = rows
        .iter()
        .filter(|(_, visible)| !*visible)
        .map(|(k, _)| k.clone())
        .collect();
    let order = if current_order == default_keys {
        Vec::new()
    } else {
        current_order
    };
    MenuArrangerOutcome {
        order,
        hidden,
        reset_default: false,
    }
}

pub(crate) fn reorder_arranger_row(
    rows: &mut Vec<(String, bool)>,
    src_idx: usize,
    drop_idx: usize,
) -> Option<usize> {
    if src_idx >= rows.len() || rows.len() <= 1 {
        return None;
    }
    let clamped_drop = drop_idx.min(rows.len());
    let target = if clamped_drop > src_idx {
        clamped_drop - 1
    } else {
        clamped_drop
    }
    .min(rows.len() - 1);
    if target == src_idx {
        return None;
    }
    let item = rows.remove(src_idx);
    rows.insert(target, item);
    Some(target)
}

fn intersect_workarea_rect(a: x11::Rect, b: x11::Rect) -> Option<x11::Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    if x1 > x0 && y1 > y0 {
        Some(x11::Rect {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        })
    } else {
        None
    }
}

/// Strictly clamp a candidate outer origin `(x, y)` and client size `(cw, ch)` with WM frame
/// margins `(frame_w, frame_h)` inside `wa` so the dialog can never clip off-screen or cover the taskbar.
pub(crate) fn clamp_arranger_outer_to_workarea(
    wa: x11::Rect,
    x: i32,
    y: i32,
    cw: u32,
    ch: u32,
    frame_w: i32,
    frame_h: i32,
) -> (i32, i32, u32, u32) {
    let wa_w = wa.width.max(1);
    let wa_h = wa.height.max(1);
    let fw = frame_w.max(0);
    let fh = frame_h.max(0);
    let max_x = wa.x + (wa_w - cw as i32 - fw).max(0);
    let max_y = wa.y + (wa_h - ch as i32 - fh).max(0);
    let clamped_x = x.clamp(wa.x, max_x);
    let clamped_y = y.clamp(wa.y, max_y);
    (clamped_x, clamped_y, cw, ch)
}

/// Compute workarea-clamped initial client geometry `(x, y, cw, ch)` for Explorer's
/// Menu Arranger dialog at `scale`, reserving scaled WM frame margins so neither titlebar
/// nor borders can ever clip off-screen or overlap the taskbar at 100% or 200% HiDPI.
pub(crate) fn compute_arranger_placement(
    wa: x11::Rect,
    parent_outer: Option<(i32, i32, u32, u32)>,
    w_log: i32,
    h_log: i32,
    scale: f32,
) -> (i32, i32, u32, u32) {
    let eff_scale = if scale.is_finite() && scale >= 0.5 {
        scale
    } else {
        1.0
    };
    let w_req = sp(w_log, eff_scale).max(1) as u32;
    let h_req = sp(h_log, eff_scale).max(1) as u32;
    let wa_w = wa.width.max(1);
    let wa_h = wa.height.max(1);
    let raw_fw = sp(16, eff_scale).max(window_geom::WM_FRAME_MARGIN_W);
    let raw_fh = sp(36, eff_scale).max(window_geom::WM_FRAME_MARGIN_H);
    let frame_w = if wa_w > raw_fw + 64 { raw_fw } else { 0 };
    let frame_h = if wa_h > raw_fh + 64 { raw_fh } else { 0 };
    let avail_w = (wa_w - frame_w).max(1) as u32;
    let avail_h = (wa_h - frame_h).max(1) as u32;
    let cw = w_req.min(avail_w).max(1);
    let ch = h_req.min(avail_h).max(1);
    let (cx, cy) = if let Some((px, py, pw, ph)) = parent_outer {
        (
            px + (pw as i32 - cw as i32 - frame_w) / 2,
            py + (ph as i32 - ch as i32 - frame_h) / 2,
        )
    } else {
        (
            wa.x + (wa_w - cw as i32 - frame_w) / 2,
            wa.y + (wa_h - ch as i32 - frame_h) / 2,
        )
    };
    clamp_arranger_outer_to_workarea(wa, cx, cy, cw, ch, frame_w, frame_h)
}

fn arranger_visible_workarea(conn: &RustConnection, screen_num: usize) -> x11::Rect {
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let root_rect = conn
        .get_geometry(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|g| g.width > 0 && g.height > 0)
        .map(|g| x11::Rect {
            x: 0,
            y: 0,
            width: i32::from(g.width),
            height: i32::from(g.height),
        })
        .unwrap_or(x11::Rect {
            x: 0,
            y: 0,
            width: i32::from(screen.width_in_pixels),
            height: i32::from(screen.height_in_pixels),
        });
    let (mon, _) = x11::primary_monitor(conn, root, root_rect);
    let wa = x11::workarea(conn, root, mon);
    intersect_workarea_rect(wa, mon).unwrap_or(mon)
}

fn poll_fd_blocking(fd: std::os::fd::RawFd, timeout_ms: i32) -> i32 {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` points to a single valid `pollfd`; negative `timeout_ms` blocks until readable.
    unsafe { libc::poll(&mut pfd, 1, timeout_ms) }
}

fn properties_poll_timeout_ms(has_active_job: bool) -> i32 {
    if has_active_job { 25 } else { -1 }
}

fn wait_x11_event_blocking(conn: &RustConnection, timeout_ms: i32) {
    let _ = conn.flush();
    let _ = poll_fd_blocking(conn.stream().as_raw_fd(), timeout_ms);
}

fn wait_x11_event(conn: &RustConnection, timeout_ms: i32) {
    let _ = poll_fd_blocking(conn.stream().as_raw_fd(), timeout_ms.max(0));
}

fn draw_rounded_pill(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    fill: Rgb,
    border: Option<Rgb>,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let rf = (h as f32) * 0.5;
    let cx_l = x as f32 + rf;
    let cx_r = (x + w) as f32 - rf;
    let cy = y as f32 + rf;
    for py in y..(y + h) {
        let dy = (py as f32 + 0.5) - cy;
        let under = (rf * rf - dy * dy).max(0.0);
        let dx = under.sqrt();
        let x0 = (cx_l - dx).ceil() as i32;
        let x1 = (cx_r + dx).floor() as i32;
        if x1 > x0 {
            surf.fill_rect(x0, py, x1 - x0, 1, fill);
        }
        let l_frac = ((x0 as f32) - (cx_l - dx)).clamp(0.0, 1.0);
        if l_frac > 0.08 && x0 > x {
            surf.blend_rect(x0 - 1, py, 1, 1, fill, (l_frac * 255.0).round() as u8);
        }
        let r_frac = ((cx_r + dx) - (x1 as f32)).clamp(0.0, 1.0);
        if r_frac > 0.08 && x1 < x + w {
            surf.blend_rect(x1, py, 1, 1, fill, (r_frac * 255.0).round() as u8);
        }
    }
    if let Some(bcol) = border {
        let r_in = (rf - 1.2).max(0.0);
        for py in y..(y + h) {
            let dy = (py as f32 + 0.5) - cy;
            for px in x..(x + w) {
                let pxf = px as f32 + 0.5;
                let dx = if pxf < cx_l {
                    cx_l - pxf
                } else if pxf > cx_r {
                    pxf - cx_r
                } else {
                    0.0
                };
                let d = (dx * dx + dy * dy).sqrt();
                if d <= rf && d >= r_in {
                    let a = ((rf - d).min(1.0) * 210.0).clamp(0.0, 255.0) as u8;
                    if a > 12 {
                        surf.blend_rect(px, py, 1, 1, bcol, a);
                    }
                }
            }
        }
    }
}

fn draw_filled_circle(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, col: Rgb) {
    let x0 = (cx - r - 1.0).floor() as i32;
    let x1 = (cx + r + 1.0).ceil() as i32;
    let y0 = (cy - r - 1.0).floor() as i32;
    let y1 = (cy + r + 1.0).ceil() as i32;
    for py in y0..=y1 {
        let dy = (py as f32 + 0.5) - cy;
        for px in x0..=x1 {
            let dx = (px as f32 + 0.5) - cx;
            let d = (dx * dx + dy * dy).sqrt();
            if d <= r - 0.5 {
                surf.fill_rect(px, py, 1, 1, col);
            } else if d < r + 0.5 {
                let cov = (r + 0.5 - d).clamp(0.0, 1.0);
                surf.blend_rect(px, py, 1, 1, col, (cov * 255.0).round() as u8);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_switch(
    surf: &mut ShmSurface,
    pal: &ExplorerPalette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    on: bool,
    scale: f32,
) {
    let track = if on {
        pal.accent
    } else if pal.light {
        (206, 206, 206)
    } else {
        (68, 68, 68)
    };
    let border = if on { None } else { Some(pal.border) };
    draw_rounded_pill(surf, x, y, w, h, track, border);
    let pad = sp(3, scale).max(2) as f32;
    let knob_r = ((h as f32) * 0.5 - pad).max(2.0);
    let cy = y as f32 + (h as f32) * 0.5;
    let cx = if on {
        (x + w) as f32 - (h as f32) * 0.5
    } else {
        x as f32 + (h as f32) * 0.5
    };
    let knob_col = if on {
        pal.on_accent
    } else if pal.light {
        (255, 255, 255)
    } else {
        (215, 215, 215)
    };
    draw_filled_circle(surf, cx, cy, knob_r, knob_col);
}

fn draw_drag_grip(surf: &mut ShmSurface, x: i32, cy: i32, col: Rgb, scale: f32) {
    let dot = sp(2, scale).max(2);
    let dx = sp(4, scale).max(dot + 1);
    let dy = sp(4, scale).max(dot + 1);
    for row in -1..=1 {
        let py = cy + row * dy - dot / 2;
        surf.fill_rect(x, py, dot, dot, col);
        surf.fill_rect(x + dx, py, dot, dot, col);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_arranger_row_content(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    rx: i32,
    ry: i32,
    inner_w: i32,
    row_h: i32,
    label: &str,
    visible: bool,
    grip_col: Rgb,
    dimmed_slot: bool,
    scale: f32,
) -> (i32, i32, i32, i32) {
    let t1 = sp(1, scale).max(1);
    let cy = ry + row_h / 2;

    // Left 6-dot (2x3) drag grip
    let grip_x = rx + sp(10, scale);
    draw_drag_grip(surf, grip_x, cy, grip_col, scale);

    // Right modern pill toggle switch
    let sw_w = sp(34, scale);
    let sw_h = sp(18, scale);
    let sw_x = rx + inner_w - sw_w - sp(10, scale);
    let sw_y = ry + (row_h - sw_h) / 2;
    draw_pill_switch(surf, pal, sw_x, sw_y, sw_w, sw_h, visible && !dimmed_slot, scale);
    let switch_hit = (sw_x - sp(6, scale), ry, sw_w + sp(16, scale), row_h);

    // Optional "Hidden" tag badge to the left of switch when hidden
    let mut text_right = sw_x - sp(10, scale);
    if !visible {
        let tag_str = i18n::tr("Hidden");
        let tag_tw = text.measure_width(tag_str, 10.0, scale, FontRole::UiRegular);
        let tag_w = tag_tw + sp(12, scale);
        let tag_h = sp(17, scale);
        let tag_x = sw_x - sp(10, scale) - tag_w;
        let tag_y = ry + (row_h - tag_h) / 2;
        if tag_x > grip_x + sp(40, scale) {
            let tag_bg = if pal.light { (232, 232, 232) } else { (50, 50, 50) };
            surf.fill_rect(tag_x, tag_y, tag_w, tag_h, tag_bg);
            surf.stroke_rect(tag_x, tag_y, tag_w, tag_h, t1, pal.border);
            let (tasc, tdesc, _) = text.line_metrics(10.0, scale, FontRole::UiRegular);
            let tby = tag_y + (tag_h + tasc - tdesc) / 2;
            surf.draw_text(
                text,
                tag_x + sp(6, scale),
                tby,
                tag_x + tag_w - sp(2, scale),
                tag_str,
                10.0,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
            text_right = tag_x - sp(8, scale);
        }
    }

    // Item label
    let tx = grip_x + sp(16, scale);
    let avail_w = (text_right - tx).max(sp(24, scale));
    let fg = if dimmed_slot || !visible {
        pal.disabled
    } else {
        pal.text
    };
    let disp_label = crate::archive_text::tr_dyn(label);
    let disp = text.elide_right(&disp_label, avail_w, 12.0, scale, FontRole::UiRegular);
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let by = ry + (row_h + asc - desc) / 2;
    surf.draw_text(text, tx, by, text_right, &disp, 12.0, scale, FontRole::UiRegular, fg);

    switch_hit
}

#[allow(clippy::too_many_arguments)]
pub fn show_menu_arranger_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    surface_title: &str,
    initial_keys: &[String],
    default_keys: &[String],
    initial_hidden: &[String],
    repaint_parent: &mut dyn FnMut(),
) -> Option<MenuArrangerOutcome> {
    let title = if i18n::current_locale() == "en" {
        format!("Arrange menu — {surface_title}")
    } else {
        format!(
            "{} — {}",
            i18n::tr("Arrange right-click menu"),
            i18n::tr_dyn(surface_title)
        )
    };
    let up_lbl = i18n::tr("Move Up");
    let down_lbl = i18n::tr("Move Down");
    let hide_lbl = i18n::tr("Hide");
    let show_lbl = if i18n::current_locale() == "en" {
        "Show"
    } else {
        i18n::tr("Enable")
    };
    let reset_lbl = i18n::tr("Reset default");
    let side_btn_w = [up_lbl, down_lbl, hide_lbl, show_lbl, reset_lbl]
        .into_iter()
        .map(|l| dyn_btn_w(text, l, 114, scale))
        .max()
        .unwrap_or_else(|| sp(114, scale));
    let extra_log_w = ((side_btn_w - sp(114, scale)) as f32 / scale.max(1.0)).ceil().max(0.0) as i32;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let wa = arranger_visible_workarea(conn, screen_num);
    let parent_outer = if parent != 0 && parent != root {
        window_geom::query_outer_geometry(conn, root, parent)
    } else {
        None
    };
    let (init_x, init_y, init_w, init_h) =
        compute_arranger_placement(wa, parent_outer, 520 + extra_log_w, 536, scale);
    let Ok(mut dlg) = ModalWin::open_placed(
        conn,
        screen_num,
        parent,
        &title,
        init_x,
        init_y,
        init_w,
        init_h,
        "nfua-explorer",
        "NfuaExplorerDialog",
    ) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut rows: Vec<(String, bool)> = initial_keys
        .iter()
        .map(|k| {
            let tr_k = i18n::tr_dyn(k);
            let hidden = initial_hidden.iter().any(|h| {
                h == k || h.as_str() == tr_k.as_ref() || i18n::tr_dyn(h).as_ref() == tr_k.as_ref()
            });
            (k.clone(), !hidden)
        })
        .collect();
    if rows.is_empty() {
        rows = default_keys.iter().map(|k| (k.clone(), true)).collect();
    }
    let mut sel: usize = 0;
    let mut scroll: usize = 0;
    let mut is_reset = false;
    let mut hover_id: u8 = 0;
    let mut pressed_btn: u8 = 0;
    let mut pressed_sw: Option<usize> = None;
    let mut hover_row: Option<usize> = None;
    let mut need_draw = true;
    let mut mapped = false;
    let mut mapped_at: Option<Instant> = None;
    let mut user_interacted = false;
    type Rect4 = (i32, i32, i32, i32);
    let mut row_rects: Vec<(usize, Rect4, Rect4)> = Vec::new();

    // Live pointer drag-and-drop reorder state
    let mut drag_src: Option<usize> = None;
    let mut drag_start_x: i32 = 0;
    let mut drag_start_y: i32 = 0;
    let mut drag_y: i32 = 0;
    let mut drag_offset_y: i32 = 0;
    let mut drag_active = false;
    let mut drag_insert_idx: usize = 0;
    let mut last_auto_scroll = Instant::now();
    let mut sb_drag_grab: Option<i32> = None;
    let mut sb_hovered = false;

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(14, scale);
        let t1 = sp(1, scale).max(1);
        let head_y = pad;
        let sub_y = head_y + sp(22, scale);
        let sub_lines = wrap_dialog_lines(
            text,
            i18n::tr("Drag rows to reorder or toggle switches to hide. Shift+right-click shows all."),
            w - pad * 2,
            10.5,
            scale,
            FontRole::UiRegular,
            2,
        );
        let list_y = sub_y + sp(16, scale) * (sub_lines.len().max(1) as i32) + sp(8, scale);
        let list_x = pad;
        let btn_col_w = side_btn_w;
        let list_w = w - pad * 3 - btn_col_w;
        let list_h = h - list_y - sp(54, scale);
        let row_h = sp(32, scale);
        let vis_rows = (list_h / row_h).max(1) as usize;
        let max_scroll = rows.len().saturating_sub(vis_rows);
        if scroll > max_scroll {
            scroll = max_scroll;
        }
        let sb_w_vis = sp(10, scale);
        let list_sb = VScrollbar::from_counts(
            list_x + list_w - sb_w_vis - t1,
            list_y + t1,
            sb_w_vis,
            (list_h - t1 * 2).max(1),
            vis_rows as i32,
            rows.len() as i32,
            scroll as i32,
            sp(20, scale),
            (14.0 * scale).round() as i32,
        );
        if !rows.is_empty() && sel >= rows.len() {
            sel = rows.len() - 1;
        }

        let side_x = list_x + list_w + pad;
        let sbtn_h = sp(28, scale);
        let up_r = (side_x, list_y, btn_col_w, sbtn_h);
        let down_r = (side_x, list_y + sbtn_h + sp(8, scale), btn_col_w, sbtn_h);
        let toggle_r = (side_x, list_y + (sbtn_h + sp(8, scale)) * 2, btn_col_w, sbtn_h);
        let reset_r = (side_x, list_y + list_h - sbtn_h, btn_col_w, sbtn_h);

        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let ok_w = dyn_btn_w(text, ok_lbl, 86, scale);
        let cancel_w = dyn_btn_w(text, cancel_lbl, 86, scale);
        let bbtn_h = sp(28, scale);
        let bbtn_y = h - pad - bbtn_h;
        let cancel_r = (w - pad - cancel_w, bbtn_y, cancel_w, bbtn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - ok_w, bbtn_y, ok_w, bbtn_h);

        let can_up = !rows.is_empty() && sel > 0;
        let can_down = !rows.is_empty() && sel + 1 < rows.len();
        let can_toggle = !rows.is_empty();
        let button_at = |mx: i32, my: i32| -> u8 {
            if hit_rect(mx, my, up_r) {
                1
            } else if hit_rect(mx, my, down_r) {
                2
            } else if hit_rect(mx, my, toggle_r) {
                3
            } else if hit_rect(mx, my, reset_r) {
                4
            } else if hit_rect(mx, my, ok_r) {
                5
            } else if hit_rect(mx, my, cancel_r) {
                6
            } else {
                0
            }
        };
        let button_enabled = |bid: u8| -> bool {
            match bid {
                1 => can_up,
                2 => can_down,
                3 => can_toggle,
                4..=6 => true,
                _ => false,
            }
        };
        let drop_slot_for_y = |my: i32, cur_scroll: usize, n_rows: usize| -> usize {
            let rel_y = my - (list_y + t1);
            let slot_vis = (rel_y + row_h / 2)
                .div_euclid(row_h)
                .clamp(0, vis_rows as i32) as usize;
            (cur_scroll + slot_vis).min(n_rows)
        };

        // Edge auto-scroll while actively dragging near top/bottom of list
        if drag_active && max_scroll > 0 && last_auto_scroll.elapsed() >= Duration::from_millis(90) {
            let edge = sp(16, scale).max(row_h / 2);
            if drag_y < list_y + edge && scroll > 0 {
                scroll -= 1;
                drag_insert_idx = drop_slot_for_y(drag_y, scroll, rows.len());
                last_auto_scroll = Instant::now();
                need_draw = true;
            } else if drag_y > list_y + list_h - edge && scroll < max_scroll {
                scroll += 1;
                drag_insert_idx = drop_slot_for_y(drag_y, scroll, rows.len());
                last_auto_scroll = Instant::now();
                need_draw = true;
            }
        }

        if need_draw {
            need_draw = false;
            row_rects.clear();
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("Arrange right-click menu"),
                pad,
                head_y,
                w - pad,
                13.5,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            for (li, sl) in sub_lines.iter().enumerate() {
                draw_text_top(
                    &mut dlg.surf,
                    text,
                    sl,
                    pad,
                    sub_y + (li as i32) * sp(16, scale),
                    w - pad,
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
            }

            // List box
            dlg.surf.fill_rect(list_x, list_y, list_w, list_h, pal.field);
            dlg.surf.stroke_rect(list_x, list_y, list_w, list_h, t1, pal.border);

            let sb_w = if max_scroll > 0 { sp(10, scale) } else { 0 };
            let inner_w = list_w - sb_w - t1 * 2;
            let rx = list_x + t1;

            for (vi, (idx, (label, visible))) in rows.iter().enumerate().skip(scroll).take(vis_rows).enumerate() {
                let ry = list_y + t1 + (vi as i32) * row_h;
                let is_drag_src = drag_active && drag_src == Some(idx);

                if is_drag_src {
                    // Dimmed recessed source slot
                    dlg.surf.fill_rect(rx, ry, inner_w, row_h, pal.dialog);
                    dlg.surf.stroke_rect(rx + sp(2, scale), ry + sp(1, scale), inner_w - sp(4, scale), row_h - sp(2, scale), t1, pal.border);
                } else if idx == sel {
                    dlg.surf.fill_rect(rx, ry, inner_w, row_h, pal.selfocus);
                } else if !drag_active && hover_row == Some(idx) {
                    dlg.surf.fill_rect(rx, ry, inner_w, row_h, pal.hover);
                }

                // Subtle bottom row separator
                if vi + 1 < vis_rows && ry + row_h < list_y + list_h - t1 {
                    dlg.surf.fill_rect(rx + sp(8, scale), ry + row_h - t1, inner_w - sp(16, scale), t1, pal.rule);
                }

                let grip_col = if is_drag_src {
                    pal.disabled
                } else if idx == sel || hover_row == Some(idx) {
                    pal.text
                } else {
                    pal.dim
                };
                let sw_hit = draw_arranger_row_content(
                    &mut dlg.surf,
                    text,
                    pal,
                    rx,
                    ry,
                    inner_w,
                    row_h,
                    label,
                    *visible,
                    grip_col,
                    is_drag_src,
                    scale,
                );
                row_rects.push((idx, (rx, ry, inner_w, row_h), sw_hit));
            }

            // Bright 2px accent horizontal insertion bar + elevated floating dragged card
            if drag_active {
                if let Some(src) = drag_src {
                    if let Some((d_label, d_vis)) = rows.get(src) {
                        if drag_insert_idx >= scroll && drag_insert_idx <= scroll + vis_rows {
                            let bar_h = sp(2, scale).max(2);
                            let raw_bar_y = list_y + t1 + ((drag_insert_idx - scroll) as i32) * row_h - bar_h / 2;
                            let bar_y = raw_bar_y.min(list_y + list_h - t1 - bar_h).max(list_y + t1);
                            let bar_x = rx + sp(4, scale);
                            let bar_w = (inner_w - sp(8, scale)).max(sp(16, scale));
                            dlg.surf.fill_rect(bar_x, bar_y, bar_w, bar_h, pal.accent);
                            let cap = sp(5, scale).max(4);
                            dlg.surf.fill_rect(bar_x - cap / 2, bar_y + bar_h / 2 - cap / 2, cap, cap, pal.accent);
                            dlg.surf.fill_rect(bar_x + bar_w - cap / 2, bar_y + bar_h / 2 - cap / 2, cap, cap, pal.accent);
                        }

                        // Elevated floating row card following pointer_y
                        let card_min_y = list_y - row_h / 3;
                        let card_max_y = (list_y + list_h - (row_h * 2) / 3).max(card_min_y);
                        let card_y = (drag_y - drag_offset_y).min(card_max_y).max(card_min_y);
                        let card_x = rx + sp(2, scale);
                        let card_w = (inner_w - sp(4, scale)).max(sp(40, scale));
                        dlg.surf.blend_rect(
                            card_x + sp(2, scale),
                            card_y + sp(3, scale),
                            card_w,
                            row_h,
                            (0, 0, 0),
                            75,
                        );
                        dlg.surf.blend_rect(
                            card_x + sp(1, scale),
                            card_y + sp(1, scale),
                            card_w,
                            row_h,
                            (0, 0, 0),
                            38,
                        );
                        let card_bg = if pal.light { (255, 255, 255) } else { (48, 48, 48) };
                        dlg.surf.fill_rect(card_x, card_y, card_w, row_h, card_bg);
                        dlg.surf.stroke_rect(card_x, card_y, card_w, row_h, t1, pal.accent);
                        let _ = draw_arranger_row_content(
                            &mut dlg.surf,
                            text,
                            pal,
                            card_x,
                            card_y,
                            card_w,
                            row_h,
                            d_label,
                            *d_vis,
                            pal.accent,
                            false,
                            scale,
                        );
                    }
                }
            }

            if let Some(sb) = list_sb {
                dlg.surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
                let hcol = if sb_drag_grab.is_some() || sb_hovered {
                    pal.scroll_handle_hover
                } else {
                    pal.scroll_handle
                };
                dlg.surf.fill_rect(
                    sb.track_x + t1,
                    sb.thumb_y,
                    (sb.track_w - t1 * 2).max(2),
                    sb.thumb_h,
                    hcol,
                );
            }

            // Side buttons
            let toggle_lbl = if rows.get(sel).is_some_and(|r| r.1) { hide_lbl } else { show_lbl };
            let btn_hov = |bid: u8| hover_id == bid && (pressed_btn == 0 || pressed_btn == bid);
            let btn_pri = |bid: u8, base: bool, en: bool| base || (pressed_btn == bid && hover_id == bid && en);
            draw_button(&mut dlg.surf, text, pal, up_r.0, up_r.1, up_r.2, up_r.3, up_lbl, btn_hov(1), btn_pri(1, false, can_up), can_up, scale);
            draw_button(&mut dlg.surf, text, pal, down_r.0, down_r.1, down_r.2, down_r.3, down_lbl, btn_hov(2), btn_pri(2, false, can_down), can_down, scale);
            draw_button(&mut dlg.surf, text, pal, toggle_r.0, toggle_r.1, toggle_r.2, toggle_r.3, toggle_lbl, btn_hov(3), btn_pri(3, false, can_toggle), can_toggle, scale);
            draw_button(&mut dlg.surf, text, pal, reset_r.0, reset_r.1, reset_r.2, reset_r.3, reset_lbl, btn_hov(4), btn_pri(4, false, true), true, scale);

            // Bottom separator + OK/Cancel
            dlg.surf.fill_rect(pad, bbtn_y - sp(10, scale), w - pad * 2, t1, pal.rule);
            draw_button(&mut dlg.surf, text, pal, ok_r.0, ok_r.1, ok_r.2, ok_r.3, ok_lbl, btn_hov(5), btn_pri(5, true, true), true, scale);
            draw_button(&mut dlg.surf, text, pal, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3, cancel_lbl, btn_hov(6), btn_pri(6, false, true), true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
                mapped_at = Some(Instant::now());
            } else {
                dlg.present();
            }
        }

        let mut moved = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::MapNotify(mn) if mn.window == dlg.win => {
                    if !user_interacted {
                        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(conn, root, dlg.win) {
                            let (fl, fr, ft, fb) = window_geom::read_frame_extents(conn, dlg.win);
                            let (fx, fy, _, _) =
                                clamp_arranger_outer_to_workarea(wa, ox, oy, ow, oh, fl + fr, ft + fb);
                            if fx != ox || fy != oy {
                                let _ = conn.configure_window(
                                    dlg.win,
                                    &ConfigureWindowAux::new().x(fx).y(fy),
                                );
                                let _ = conn.flush();
                            }
                        }
                    }
                }
                Event::ConfigureNotify(cn) if cn.window == dlg.win => {
                    if !user_interacted
                        && mapped_at.is_some_and(|t| t.elapsed() < Duration::from_millis(300))
                    {
                        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(conn, root, dlg.win) {
                            let (fl, fr, ft, fb) = window_geom::read_frame_extents(conn, dlg.win);
                            let (fx, fy, _, _) =
                                clamp_arranger_outer_to_workarea(wa, ox, oy, ow, oh, fl + fr, ft + fb);
                            if fx != ox || fy != oy {
                                let _ = conn.configure_window(
                                    dlg.win,
                                    &ConfigureWindowAux::new().x(fx).y(fy),
                                );
                                let _ = conn.flush();
                            }
                        }
                    }
                }
                Event::Expose(ex) => {
                    if ex.window == dlg.win {
                        dlg.present();
                    } else if ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if let Some(grab) = sb_drag_grab {
                        if let Some(sb) = list_sb {
                            let ns = sb.drag_scroll(my, grab) as usize;
                            if ns != scroll {
                                scroll = ns;
                                need_draw = true;
                            }
                        }
                    } else if drag_src.is_some() {
                        drag_y = my;
                        let thresh = sp(4, scale).max(4);
                        if !drag_active
                            && ((mx - drag_start_x).abs() >= thresh || (my - drag_start_y).abs() >= thresh)
                        {
                            drag_active = true;
                            last_auto_scroll = Instant::now();
                        }
                        if drag_active {
                            drag_insert_idx = drop_slot_for_y(my, scroll, rows.len());
                            need_draw = true;
                        }
                    } else {
                        let nsb = pressed_btn == 0 && list_sb.is_some_and(|sb| sb.hit_track(mx, my));
                        let nh = button_at(mx, my);
                        let nrow = if nsb || pressed_btn != 0 {
                            None
                        } else {
                            row_rects
                                .iter()
                                .find(|&&(_, rrect, _)| hit_rect(mx, my, rrect))
                                .map(|&(idx, _, _)| idx)
                        };
                        if nh != hover_id || nrow != hover_row || nsb != sb_hovered {
                            hover_id = nh;
                            hover_row = nrow;
                            sb_hovered = nsb;
                            need_draw = true;
                        }
                    }
                }
                Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                    let (mx, my) = (br.event_x as i32, br.event_y as i32);
                    if sb_drag_grab.take().is_some() {
                        need_draw = true;
                    }
                    if pressed_btn != 0 {
                        let bid = pressed_btn;
                        pressed_btn = 0;
                        hover_id = button_at(mx, my);
                        need_draw = true;
                        if hover_id == bid && button_enabled(bid) {
                            match bid {
                                1 if sel > 0 && sel < rows.len() => {
                                    rows.swap(sel - 1, sel);
                                    sel -= 1;
                                    is_reset = false;
                                    moved = true;
                                }
                                2 if sel + 1 < rows.len() => {
                                    rows.swap(sel, sel + 1);
                                    sel += 1;
                                    is_reset = false;
                                    moved = true;
                                }
                                3 if sel < rows.len() => {
                                    rows[sel].1 = !rows[sel].1;
                                    is_reset = false;
                                }
                                4 => {
                                    rows = default_keys.iter().map(|k| (k.clone(), true)).collect();
                                    sel = 0;
                                    scroll = 0;
                                    is_reset = true;
                                    drag_src = None;
                                    drag_active = false;
                                }
                                5 => {
                                    let out = build_arranger_outcome(&rows, default_keys, is_reset);
                                    drop(dlg);
                                    repaint_parent();
                                    return Some(out);
                                }
                                6 => {
                                    drop(dlg);
                                    repaint_parent();
                                    return None;
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }
                    if let Some(sw_idx) = pressed_sw.take() {
                        if row_rects
                            .iter()
                            .any(|&(idx, _, swrect)| idx == sw_idx && hit_rect(mx, my, swrect))
                            && sw_idx < rows.len()
                        {
                            rows[sw_idx].1 = !rows[sw_idx].1;
                            is_reset = false;
                        }
                        need_draw = true;
                        continue;
                    }
                    if let Some(src) = drag_src.take() {
                        if drag_active {
                            if let Some(target) = reorder_arranger_row(&mut rows, src, drag_insert_idx) {
                                sel = target;
                                is_reset = false;
                                moved = true;
                            }
                        }
                        drag_active = false;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win => {
                    user_interacted = true;
                    // 1 row per event: the 3x wheel driver sends 3 events per notch
                    if matches!(bp.detail, 4..=7) {
                        match bp.detail {
                            4 => scroll = scroll.saturating_sub(1),
                            5 => scroll = (scroll + 1).min(max_scroll),
                            _ => {}
                        }
                        if drag_active {
                            drag_insert_idx = drop_slot_for_y(drag_y, scroll, rows.len());
                        }
                        need_draw = true;
                        continue;
                    }
                    if bp.detail != 1 {
                        continue;
                    }
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if let Some(sb) = list_sb {
                        if let Some((grab, jumped)) = sb.on_press(mx, my) {
                            sb_drag_grab = Some(grab);
                            sb_hovered = true;
                            if let Some(ns) = jumped {
                                scroll = ns as usize;
                            }
                            need_draw = true;
                            continue;
                        }
                    }
                    let bid = button_at(mx, my);
                    if bid != 0 && button_enabled(bid) {
                        pressed_btn = bid;
                        hover_id = bid;
                        need_draw = true;
                    } else {
                        for &(idx, rrect, swrect) in &row_rects {
                            if hit_rect(mx, my, rrect) {
                                sel = idx;
                                if hit_rect(mx, my, swrect) {
                                    pressed_sw = Some(idx);
                                } else {
                                    drag_src = Some(idx);
                                    drag_start_x = mx;
                                    drag_start_y = my;
                                    drag_y = my;
                                    drag_offset_y = (my - rrect.1).clamp(0, row_h);
                                    drag_active = false;
                                    drag_insert_idx = idx;
                                }
                                need_draw = true;
                                break;
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    user_interacted = true;
                    let ks = pkeys.group0_keysym(kp.detail);
                    let alt = (u16::from(kp.state) & 8) != 0;
                    if ks == XK_ESCAPE {
                        if drag_active || drag_src.is_some() || pressed_btn != 0 || pressed_sw.take().is_some() {
                            drag_src = None;
                            drag_active = false;
                            pressed_btn = 0;
                            need_draw = true;
                        } else {
                            drop(dlg);
                            repaint_parent();
                            return None;
                        }
                    } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                        let out = build_arranger_outcome(&rows, default_keys, is_reset);
                        drop(dlg);
                        repaint_parent();
                        return Some(out);
                    } else if ks == XK_UP {
                        if alt && sel > 0 && sel < rows.len() {
                            rows.swap(sel - 1, sel);
                            sel -= 1;
                            is_reset = false;
                        } else {
                            sel = sel.saturating_sub(1);
                        }
                        moved = true;
                        need_draw = true;
                    } else if ks == XK_DOWN {
                        if alt && sel + 1 < rows.len() {
                            rows.swap(sel, sel + 1);
                            sel += 1;
                            is_reset = false;
                        } else if sel + 1 < rows.len() {
                            sel += 1;
                        }
                        moved = true;
                        need_draw = true;
                    } else if ks == XK_HOME && !rows.is_empty() {
                        sel = 0;
                        moved = true;
                        need_draw = true;
                    } else if ks == XK_END && !rows.is_empty() {
                        sel = rows.len() - 1;
                        moved = true;
                        need_draw = true;
                    } else if ks == 0x20 && sel < rows.len() {
                        rows[sel].1 = !rows[sel].1;
                        is_reset = false;
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        if moved {
            if sel < scroll {
                scroll = sel;
            } else if sel >= scroll + vis_rows {
                scroll = sel + 1 - vis_rows;
            }
        }
        if !need_draw {
            let auto_scroll_tick = drag_active && max_scroll > 0;
            wait_x11_event(conn, if auto_scroll_tick { 45 } else { 50 });
        }
    }
}

// ---------------------------------------------------------------------------
// 8. Text / Folder Destination Prompt Dialog (Copy to / Move to / Link / Extract / Open with)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_path_prompt_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    title: &str,
    prompt: &str,
    initial_value: &str,
    confirm_label: &str,
    repaint_parent: &mut dyn FnMut(),
) -> Option<String> {
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, title, 480, 170, scale) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut input = initial_value.to_string();
    let mut hover_id: u8 = 0;
    let mut need_draw = true;
    let mut mapped = false;

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let t1 = sp(1, scale).max(1);
        let field_y = pad + sp(32, scale);
        let field_h = sp(26, scale);
        let cancel_lbl = i18n::tr("Cancel");
        let ok_w = dyn_btn_w(text, confirm_label, 88, scale);
        let cancel_w = dyn_btn_w(text, cancel_lbl, 88, scale);
        let btn_h = sp(28, scale);
        let btn_y = h - pad - btn_h;
        let cancel_r = (w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - ok_w, btn_y, ok_w, btn_h);

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            draw_text_top(&mut dlg.surf, text, prompt, pad, pad, w - pad, 12.0, scale, FontRole::UiRegular, pal.text);

            dlg.surf.fill_rect(pad, field_y, w - pad * 2, field_h, pal.field);
            dlg.surf.stroke_rect(pad, field_y, w - pad * 2, field_h, t1, pal.field_focus);
            let disp = text.elide_right(&input, w - pad * 2 - sp(14, scale), 12.0, scale, FontRole::UiRegular);
            draw_text_top(&mut dlg.surf, text, &disp, pad + sp(6, scale), field_y + sp(5, scale), w - pad - sp(6, scale), 12.0, scale, FontRole::UiRegular, pal.text);
            let lw = text.measure_width(&disp, 12.0, scale, FontRole::UiRegular);
            dlg.surf.fill_rect(pad + sp(7, scale) + lw, field_y + sp(4, scale), t1, field_h - sp(8, scale), pal.text);

            draw_button(&mut dlg.surf, text, pal, ok_r.0, ok_r.1, ok_r.2, ok_r.3, confirm_label, hover_id == 1, true, !input.trim().is_empty(), scale);
            draw_button(&mut dlg.surf, text, pal, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3, cancel_lbl, hover_id == 2, false, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == dlg.win {
                        dlg.present();
                    } else if ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if hit_rect(mx, my, ok_r) {
                        1
                    } else if hit_rect(mx, my, cancel_r) {
                        2
                    } else {
                        0
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if hit_rect(mx, my, ok_r) && !input.trim().is_empty() {
                        let out = input.trim().to_string();
                        drop(dlg);
                        repaint_parent();
                        return Some(out);
                    } else if hit_rect(mx, my, cancel_r) {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let mods = u16::from(kp.state);
                    let ctrl = (mods & 4) != 0;
                    let alt = (mods & 8) != 0;
                    if ks == XK_ESCAPE {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if ks == XK_RETURN && !input.trim().is_empty() {
                        let out = input.trim().to_string();
                        drop(dlg);
                        repaint_parent();
                        return Some(out);
                    } else if ks == XK_BACKSPACE {
                        if ctrl {
                            input.clear();
                        } else {
                            input.pop();
                        }
                        need_draw = true;
                    } else if ctrl && ks == b'u' as u32 {
                        input.clear();
                        need_draw = true;
                    } else if !ctrl && !alt {
                        if let Some(ch) = crate::typed_char(conn, kp.detail, mods) {
                            input.push(ch);
                            need_draw = true;
                        }
                    }
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// 9. Checksums Modal (SHA-256 & MD5)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_checksums_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    path: &std::path::Path,
    repaint_parent: &mut dyn FnMut(),
) -> Option<String> {
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or_else(|| i18n::tr("File"));
    // Hashing a multi-GB file takes minutes: never on the X11 thread
    let jobs = [
        ChecksumJob::start(path, "sha256"),
        ChecksumJob::start(path, "md5"),
    ];
    let mut sums: [Option<Result<String, String>>; 2] = [None, None];
    let shown = |s: &Option<Result<String, String>>| match s {
        None => i18n::tr("Calculating...").to_string(),
        Some(Ok(h)) => h.clone(),
        Some(Err(e)) => format!("{}: {e}", i18n::tr("Error")),
    };
    let chk_title = format!("SHA-256 / MD5 — {fname}");
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, &chk_title, 560, 210, scale) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut hover_id: u8 = 0;
    let mut need_draw = true;
    let mut mapped = false;

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let t1 = sp(1, scale).max(1);
        let copy_lbl = i18n::tr("Copy SHA-256");
        let close_lbl = i18n::tr("Close");
        let copy_w = dyn_btn_w(text, copy_lbl, 104, scale);
        let close_w = dyn_btn_w(text, close_lbl, 84, scale);
        let btn_h = sp(28, scale);
        let btn_y = h - pad - btn_h;
        let close_r = (w - pad - close_w, btn_y, close_w, btn_h);
        let copy_r = (close_r.0 - sp(8, scale) - copy_w, btn_y, copy_w, btn_h);

        for (sum, job) in sums.iter_mut().zip(&jobs) {
            if let Some(res) = job.poll() {
                *sum = Some(res);
                need_draw = true;
            }
        }

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            let mut y = pad;
            draw_text_top(&mut dlg.surf, text, fname, pad, y, w - pad, 13.0, scale, FontRole::UiBold, pal.text);
            y += sp(26, scale);
            draw_text_top(&mut dlg.surf, text, "SHA-256:", pad, y, w - pad, 11.5, scale, FontRole::UiBold, pal.dim);
            y += sp(18, scale);
            dlg.surf.fill_rect(pad, y, w - pad * 2, sp(24, scale), pal.field);
            dlg.surf.stroke_rect(pad, y, w - pad * 2, sp(24, scale), t1, pal.border);
            draw_text_top(&mut dlg.surf, text, &shown(&sums[0]), pad + sp(6, scale), y + sp(5, scale), w - pad - sp(6, scale), 10.5, scale, FontRole::Mono, pal.text);
            y += sp(32, scale);
            draw_text_top(&mut dlg.surf, text, "MD5:", pad, y, w - pad, 11.5, scale, FontRole::UiBold, pal.dim);
            y += sp(18, scale);
            dlg.surf.fill_rect(pad, y, w - pad * 2, sp(24, scale), pal.field);
            dlg.surf.stroke_rect(pad, y, w - pad * 2, sp(24, scale), t1, pal.border);
            draw_text_top(&mut dlg.surf, text, &shown(&sums[1]), pad + sp(6, scale), y + sp(5, scale), w - pad - sp(6, scale), 10.5, scale, FontRole::Mono, pal.text);

            draw_button(&mut dlg.surf, text, pal, copy_r.0, copy_r.1, copy_r.2, copy_r.3, copy_lbl, hover_id == 1, false, matches!(sums[0], Some(Ok(_))), scale);
            draw_button(&mut dlg.surf, text, pal, close_r.0, close_r.1, close_r.2, close_r.3, close_lbl, hover_id == 2, true, true, scale);
            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == dlg.win {
                        dlg.present();
                    } else if ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if hit_rect(mx, my, copy_r) {
                        1
                    } else if hit_rect(mx, my, close_r) {
                        2
                    } else {
                        0
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if hit_rect(mx, my, copy_r) {
                        if let Some(Ok(sha)) = sums[0].take_if(|s| s.is_ok()) {
                            drop(dlg);
                            repaint_parent();
                            return Some(sha);
                        }
                    } else if hit_rect(mx, my, close_r) {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE || ks == XK_RETURN {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    }
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// 10. Archive Entry Properties Modal
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_archive_entry_properties_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    archive_path: &std::path::Path,
    inner_dir: &str,
    entries: &[DirEntryItem],
    repaint_parent: &mut dyn FnMut(),
) {
    if entries.is_empty() {
        return;
    }
    let title = if entries.len() == 1 {
        if i18n::current_locale() == "en" {
            format!("{} Properties", entries[0].name)
        } else {
            format!("{} {}", i18n::tr("Properties:"), entries[0].name)
        }
    } else {
        i18n::tr("Multiple items Properties").into()
    };
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, &title, 440, 250, scale) else {
        return;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut hover_ok = false;
    let mut need_draw = true;
    let mut mapped = false;

    let mut rows: Vec<(String, String)> = Vec::new();
    let loc_s = if inner_dir.is_empty() {
        archive_path.display().to_string()
    } else {
        format!("{}/{inner_dir}", archive_path.display())
    };
    if entries.len() == 1 {
        let e = &entries[0];
        rows.push((i18n::tr("Name:").into(), e.name.clone()));
        rows.push((i18n::tr("Type:").into(), i18n::tr_dyn(&e.kind_label).into_owned()));
        rows.push((i18n::tr("Archive:").into(), loc_s));
        if !e.is_dir {
            rows.push((i18n::tr("Size:").into(), format!("{} ({})", fs_ops::fmt_size(e.size), fs_ops::fmt_bytes_full(e.size))));
        }
        if e.mtime > 0 {
            rows.push((i18n::tr("Modified:").into(), fs_ops::fmt_mtime(e.mtime)));
        }
    } else {
        let total: u64 = entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
        rows.push((i18n::tr("Items:").into(), i18n::format_items_count(i18n::current_locale(), entries.len())));
        rows.push((i18n::tr("Archive:").into(), loc_s));
        rows.push((i18n::tr("Total size:").into(), format!("{} ({})", fs_ops::fmt_size(total), fs_ops::fmt_bytes_full(total))));
    }

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let ok_lbl = i18n::tr("OK");
        let btn_w = dyn_btn_w(text, ok_lbl, 84, scale);
        let btn_h = sp(28, scale);
        let ok_r = (w - pad - btn_w, h - pad - btn_h, btn_w, btn_h);

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            let mut y = pad;
            let k_max = rows
                .iter()
                .map(|(k, _)| text.measure_width(k, 12.0, scale, FontRole::UiRegular))
                .max()
                .unwrap_or(0);
            let val_x = (pad + k_max + sp(12, scale)).max(pad + sp(96, scale));
            for (k, v) in &rows {
                draw_text_top(&mut dlg.surf, text, k, pad, y, val_x - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.dim);
                let ve = text.elide_right(v, w - pad - val_x, 12.0, scale, FontRole::UiRegular);
                draw_text_top(&mut dlg.surf, text, &ve, val_x, y, w - pad, 12.0, scale, FontRole::UiRegular, pal.text);
                y += sp(26, scale);
            }
            draw_button(&mut dlg.surf, text, pal, ok_r.0, ok_r.1, ok_r.2, ok_r.3, ok_lbl, hover_ok, true, true, scale);
            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == dlg.win {
                        dlg.present();
                    } else if ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let h2 = hit_rect(m.event_x as i32, m.event_y as i32, ok_r);
                    if h2 != hover_ok {
                        hover_ok = h2;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    if hit_rect(bp.event_x as i32, bp.event_y as i32, ok_r) {
                        drop(dlg);
                        repaint_parent();
                        return;
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE || ks == XK_RETURN {
                        drop(dlg);
                        repaint_parent();
                        return;
                    }
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// 11. Map Network Drive, Credentials & Disconnect Network Drives Dialogs
// ---------------------------------------------------------------------------

/// Result of the `Map Network Drive` modal dialog.
#[derive(Debug, Clone)]
pub struct MapDriveRequest {
    pub letter: String,
    pub target: String,
    pub reconnect: bool,
    pub use_creds: bool,
    pub creds: crate::netmap::Credentials,
}

fn draw_down_chevron(surf: &mut ShmSurface, cx: i32, cy: i32, half: i32, thick: i32, col: Rgb) {
    let t = thick.max(1);
    for i in 0..=half {
        surf.fill_rect(cx - half + i, cy - half / 2 + i, t, t, col);
        surf.fill_rect(cx + half - i, cy - half / 2 + i, t, t, col);
    }
}

fn elide_left_tail(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> String {
    if text.measure_width(s, logical_px, scale, role) <= max_w {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut start = 0usize;
    while start < chars.len() {
        let slice: String = chars[start..].iter().collect();
        if text.measure_width(&slice, logical_px, scale, role) <= max_w {
            return slice;
        }
        start += 1;
    }
    String::new()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_flat_input(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    r: (i32, i32, i32, i32),
    value: &str,
    placeholder: &str,
    focused: bool,
    masked: bool,
    right_inset: i32,
    scale: f32,
) {
    let (x, y, w, h) = r;
    let t1 = sp(1, scale).max(1);
    surf.fill_rect(x, y, w, h, pal.field);
    surf.stroke_rect(
        x,
        y,
        w,
        h,
        t1,
        if focused { pal.field_focus } else { pal.border },
    );

    let pad_x = sp(8, scale);
    let inner_w = (w - pad_x * 2 - right_inset).max(sp(16, scale));
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let by = y + (h + asc - desc) / 2;

    if value.is_empty() {
        let ph = text.elide_right(placeholder, inner_w, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x + pad_x,
            by,
            x + pad_x + inner_w,
            &ph,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.disabled,
        );
        if focused {
            surf.fill_rect(x + pad_x, y + sp(5, scale), t1, h - sp(10, scale), pal.text);
        }
    } else {
        let shown_owned = if masked {
            "\u{2022}".repeat(value.chars().count())
        } else {
            value.to_string()
        };
        let vis = elide_left_tail(
            text,
            &shown_owned,
            inner_w - sp(3, scale),
            12.0,
            scale,
            FontRole::UiRegular,
        );
        surf.draw_text(
            text,
            x + pad_x,
            by,
            x + pad_x + inner_w,
            &vis,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        if focused {
            let tw = text.measure_width(&vis, 12.0, scale, FontRole::UiRegular);
            let cx = (x + pad_x + tw + sp(1, scale)).min(x + pad_x + inner_w);
            surf.fill_rect(cx, y + sp(5, scale), t1, h - sp(10, scale), pal.text);
        }
    }
}

/// Edit `buf` for one key press; `typed` is the character of the active layout
/// (`crate::typed_char`), so Ukrainian text works like English.
pub(crate) fn edit_text_key(
    buf: &mut String,
    typed: Option<char>,
    ks: u32,
    ctrl: bool,
    alt: bool,
) -> bool {
    if ks == XK_BACKSPACE {
        if ctrl {
            buf.clear();
        } else {
            buf.pop();
        }
        return true;
    }
    if ctrl && ks == b'u' as u32 {
        buf.clear();
        return true;
    }
    if !ctrl && !alt {
        if let Some(ch) = typed {
            buf.push(ch);
            return true;
        }
    }
    false
}

fn split_domain_user(raw_user: &str, raw_domain: &str) -> (String, String) {
    let u = raw_user.trim();
    let d = raw_domain.trim();
    if d.is_empty() {
        if let Some((dom, usr)) = u.split_once('\\') {
            return (usr.trim().to_string(), dom.trim().to_string());
        }
    }
    (u.to_string(), d.to_string())
}

fn map_field_kind(field: u8) -> FieldKind {
    match field {
        0 => FieldKind::Path,
        3 => FieldKind::Secret,
        _ => FieldKind::Text,
    }
}

/// Carry out a field key / menu result against the shared X11 `CLIPBOARD` (owned by the
/// Explorer main window, exactly like the address bar). Returns true when the text changed.
fn apply_map_field_outcome(
    conn: &RustConnection,
    owner: Window,
    clipboard: &mut ClipboardManager,
    ed: &mut LineEditState,
    field: u8,
    outcome: FieldKey,
) -> bool {
    match outcome {
        FieldKey::Edited => true,
        FieldKey::Moved | FieldKey::Ignored => false,
        FieldKey::Copy(t) => {
            clipboard.set_text(conn, owner, t);
            false
        }
        FieldKey::Cut(t) => {
            clipboard.set_text(conn, owner, t);
            true
        }
        FieldKey::Paste => clipboard
            .read_text(conn, owner, false, Duration::from_millis(250))
            .is_some_and(|raw| map_input::paste_into(ed, &raw, map_field_kind(field))),
    }
}

/// 200% HiDPI polished `Map Network Drive` modal dialog (matching `panels.py` `MapDriveDialog` 1:1).
/// Every text field supports caret / selection editing, the X11 clipboard and a right-click
/// Cut / Copy / Paste / Select All menu. `prefill` seeds the folder field (`Map as drive...`).
#[allow(clippy::too_many_arguments)]
pub fn show_map_network_drive_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    free_letters: &[String],
    history: &[String],
    prefill: Option<&str>,
    clipboard: &mut ClipboardManager,
    menu_icons: &mut IconLoader,
    repaint_parent: &mut dyn FnMut(),
) -> Option<MapDriveRequest> {
    const DLG_W: i32 = 560;
    const DLG_H_COMPACT: i32 = 314;
    const DLG_H_CREDS: i32 = 468;

    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        i18n::tr("Map Network Drive"),
        DLG_W,
        DLG_H_COMPACT,
        scale,
    ) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut sel_letter_idx: usize = 0;
    // Text fields: 0 = folder, 1 = username, 2 = domain, 3 = password
    let mut fields: [LineEditState; 4] = Default::default();
    if let Some(p) = prefill.map(map_input::clean_pasted_path).filter(|p| !p.is_empty()) {
        fields[0] = LineEditState::from_selected(p);
    }
    let mut reconnect = true;
    let mut use_creds = false;
    let mut remember = false;
    let mut note = if free_letters.is_empty() {
        i18n::tr("Every drive letter is in use.").to_string()
    } else {
        String::new()
    };

    // Focus: 0 = folder, 1 = username, 2 = domain, 3 = password
    let mut focus_field: u8 = 0;
    let mut letter_drop_open = false;
    let mut letter_drop_scroll: usize = 0;
    let mut hist_drop_open = false;
    let mut hover_btn: u8 = 0; // 1 = Browse, 2 = Finish, 3 = Cancel, 4 = Drive combo, 5 = Hist arrow
    let mut hover_drop_row: Option<usize> = None;
    let mut need_draw = true;
    let mut mapped = false;
    // Mouse selection: field being drag-selected, and the last left click for double-click
    let mut drag_field: Option<u8> = None;
    let mut last_click: Option<(u8, Instant)> = None;

    let lbl_drive = i18n::tr("Drive:");
    let lbl_folder = i18n::tr("Folder:");
    let lbl_browse = i18n::tr("Browse...");
    let lbl_user = i18n::tr("Username:");
    let lbl_dom = i18n::tr("Domain:");
    let lbl_pass = i18n::tr("Password:");
    let lbl_finish = i18n::tr("Finish");
    let lbl_cancel = i18n::tr("Cancel");

    loop {
        let target_h = if use_creds { DLG_H_CREDS } else { DLG_H_COMPACT };
        dlg.resize(DLG_W, target_h, scale);

        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(20, scale);
        let t1 = sp(1, scale).max(1);
        let lbl_w = (max_label_w(text, &[lbl_drive, lbl_folder], 12.0, scale) + sp(12, scale))
            .max(sp(68, scale));
        let field_x = pad + lbl_w;
        let field_h = sp(28, scale);

        let drive_y = sp(72, scale);
        let drive_r = (field_x, drive_y, sp(92, scale), field_h);

        let folder_y = sp(110, scale);
        let browse_w = dyn_btn_w(text, lbl_browse, 88, scale);
        let gap = sp(8, scale);
        let folder_w = w - pad - browse_w - gap - field_x;
        let folder_r = (field_x, folder_y, folder_w, field_h);
        let hist_btn_w = if history.is_empty() { 0 } else { sp(24, scale) };
        let hist_btn_r = (
            folder_r.0 + folder_r.2 - hist_btn_w,
            folder_r.1,
            hist_btn_w,
            field_h,
        );
        let browse_r = (folder_r.0 + folder_r.2 + gap, folder_y, browse_w, field_h);

        let cb1_y = sp(168, scale);
        let cb1_r = (pad, cb1_y - sp(4, scale), w - pad * 2, sp(24, scale));
        let cb2_y = sp(196, scale);
        let cb2_r = (pad, cb2_y - sp(4, scale), w - pad * 2, sp(24, scale));

        let cred_sep_y = sp(228, scale);
        let cred_lbl_w = (max_label_w(text, &[lbl_user, lbl_dom, lbl_pass], 12.0, scale)
            + sp(12, scale))
        .max(sp(82, scale));
        let cred_x = pad + cred_lbl_w;
        let cred_w = w - pad - cred_x;
        let user_r = (cred_x, sp(244, scale), cred_w, field_h);
        let dom_r = (cred_x, sp(282, scale), cred_w, field_h);
        let pass_r = (cred_x, sp(320, scale), cred_w, field_h);
        let rem_y = sp(360, scale);
        let rem_r = (cred_x, rem_y - sp(4, scale), cred_w, sp(24, scale));

        let note_y = if use_creds { sp(392, scale) } else { sp(228, scale) };

        let finish_w = dyn_btn_w(text, lbl_finish, 90, scale);
        let cancel_w = dyn_btn_w(text, lbl_cancel, 90, scale);
        let btn_h = sp(28, scale);
        let btn_y = h - pad - btn_h;
        let cancel_r = (w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let finish_r = (cancel_r.0 - gap - finish_w, btn_y, finish_w, btn_h);

        // Dropdown overlay geometries (drawn on top when open)
        let drop_row_h = sp(24, scale);
        let letter_vis_rows = free_letters.len().min(8);
        let letter_drop_r = (
            drive_r.0,
            drive_r.1 + drive_r.3,
            drive_r.2,
            drop_row_h * (letter_vis_rows as i32) + t1 * 2,
        );
        let hist_vis_rows = history.len().min(6);
        let hist_drop_r = (
            folder_r.0,
            folder_r.1 + folder_r.3,
            folder_r.2,
            drop_row_h * (hist_vis_rows as i32) + t1 * 2,
        );

        let can_finish = !free_letters.is_empty() && !fields[0].text.trim().is_empty();
        let field_rect = |f: u8| match f {
            1 => user_r,
            2 => dom_r,
            3 => pass_r,
            _ => folder_r,
        };
        let field_inset = |f: u8| if f == 0 { hist_btn_w } else { 0 };
        let creds_shown = use_creds;
        let field_at = move |mx: i32, my: i32| -> Option<u8> {
            if hit_rect(mx, my, (folder_r.0, folder_r.1, folder_r.2 - hist_btn_w, folder_r.3)) {
                Some(0)
            } else if creds_shown {
                [1u8, 2, 3].into_iter().find(|&f| hit_rect(mx, my, field_rect(f)))
            } else {
                None
            }
        };

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);

            // Title + subtitle
            let m_head_e = text.elide_right(
                i18n::tr("Map a drive letter to a network share or folder"),
                w - pad * 2,
                13.5,
                scale,
                FontRole::UiBold,
            );
            draw_text_top(
                &mut dlg.surf,
                text,
                &m_head_e,
                pad,
                sp(16, scale),
                w - pad,
                13.5,
                scale,
                FontRole::UiBold,
                pal.link,
            );
            let m_sub_e = text.elide_right(
                i18n::tr("Choose a drive letter and enter a network share or local folder path:"),
                w - pad * 2,
                11.5,
                scale,
                FontRole::UiRegular,
            );
            draw_text_top(
                &mut dlg.surf,
                text,
                &m_sub_e,
                pad,
                sp(42, scale),
                w - pad,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );

            // Drive: dropdown
            draw_text_top(
                &mut dlg.surf,
                text,
                lbl_drive,
                pad,
                drive_y + sp(6, scale),
                field_x - sp(4, scale),
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let drive_bg = if hover_btn == 4 || letter_drop_open {
                pal.button_hover
            } else {
                pal.field
            };
            let drive_border = if letter_drop_open {
                pal.field_focus
            } else if hover_btn == 4 {
                pal.button_border_hover
            } else {
                pal.border
            };
            dlg.surf
                .fill_rect(drive_r.0, drive_r.1, drive_r.2, drive_r.3, drive_bg);
            dlg.surf
                .stroke_rect(drive_r.0, drive_r.1, drive_r.2, drive_r.3, t1, drive_border);
            let cur_letter = free_letters
                .get(sel_letter_idx)
                .map(|l| format!("{l}:"))
                .unwrap_or_else(|| i18n::tr("None").into());
            let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let d_by = drive_r.1 + (drive_r.3 + asc - desc) / 2;
            dlg.surf.draw_text(
                text,
                drive_r.0 + sp(10, scale),
                d_by,
                drive_r.0 + drive_r.2 - sp(22, scale),
                &cur_letter,
                12.0,
                scale,
                FontRole::UiBold,
                if free_letters.is_empty() {
                    pal.disabled
                } else {
                    pal.text
                },
            );
            draw_down_chevron(
                &mut dlg.surf,
                drive_r.0 + drive_r.2 - sp(14, scale),
                drive_r.1 + drive_r.3 / 2,
                sp(4, scale),
                t1,
                pal.dim,
            );

            // Folder: input + history chevron + Browse...
            draw_text_top(
                &mut dlg.surf,
                text,
                lbl_folder,
                pad,
                folder_y + sp(6, scale),
                field_x - sp(4, scale),
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            map_input::draw_edit_field(
                &mut dlg.surf,
                text,
                pal,
                folder_r,
                &fields[0],
                r"\\server\share, smb://server/share, /path/to/folder",
                focus_field == 0 && !letter_drop_open && !hist_drop_open,
                false,
                hist_btn_w,
                scale,
            );
            if hist_btn_w > 0 {
                if hover_btn == 5 || hist_drop_open {
                    dlg.surf.fill_rect(
                        hist_btn_r.0,
                        hist_btn_r.1 + t1,
                        hist_btn_r.2 - t1,
                        hist_btn_r.3 - t1 * 2,
                        pal.hover,
                    );
                }
                draw_down_chevron(
                    &mut dlg.surf,
                    hist_btn_r.0 + hist_btn_r.2 / 2,
                    hist_btn_r.1 + hist_btn_r.3 / 2,
                    sp(3, scale),
                    t1,
                    pal.dim,
                );
            }
            draw_button(
                &mut dlg.surf,
                text,
                pal,
                browse_r.0,
                browse_r.1,
                browse_r.2,
                browse_r.3,
                lbl_browse,
                hover_btn == 1,
                false,
                true,
                scale,
            );

            // Example hint
            let ex_hint = if i18n::current_locale() == "en" {
                r"Example: \\server\share, smb://server/share, or /path/to/folder"
            } else {
                r"\\server\share, smb://server/share, /path/to/folder"
            };
            draw_text_top(
                &mut dlg.surf,
                text,
                ex_hint,
                field_x,
                sp(143, scale),
                w - pad,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );

            // Checkboxes
            draw_checkbox(&mut dlg.surf, pal, pad, cb1_y, reconnect, scale);
            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("Reconnect at sign-in"),
                pad + sp(22, scale),
                cb1_y - sp(1, scale),
                w - pad,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            draw_checkbox(&mut dlg.surf, pal, pad, cb2_y, use_creds, scale);
            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("Connect using different credentials"),
                pad + sp(22, scale),
                cb2_y - sp(1, scale),
                w - pad,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );

            // Optional credentials fields (clean flat section, single subtle divider, zero nested box)
            if use_creds {
                dlg.surf
                    .fill_rect(pad, cred_sep_y, w - pad * 2, t1, pal.border);

                draw_text_top(
                    &mut dlg.surf,
                    text,
                    lbl_user,
                    pad,
                    user_r.1 + sp(6, scale),
                    cred_x - sp(4, scale),
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                let user_ph = if i18n::current_locale() == "en" {
                    r"User name or DOMAIN\user"
                } else {
                    r"DOMAIN\user"
                };
                map_input::draw_edit_field(
                    &mut dlg.surf,
                    text,
                    pal,
                    user_r,
                    &fields[1],
                    user_ph,
                    focus_field == 1,
                    false,
                    0,
                    scale,
                );

                draw_text_top(
                    &mut dlg.surf,
                    text,
                    lbl_dom,
                    pad,
                    dom_r.1 + sp(6, scale),
                    cred_x - sp(4, scale),
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                map_input::draw_edit_field(
                    &mut dlg.surf,
                    text,
                    pal,
                    dom_r,
                    &fields[2],
                    i18n::tr("Optional (e.g. WORKGROUP)"),
                    focus_field == 2,
                    false,
                    0,
                    scale,
                );

                draw_text_top(
                    &mut dlg.surf,
                    text,
                    lbl_pass,
                    pad,
                    pass_r.1 + sp(6, scale),
                    cred_x - sp(4, scale),
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                map_input::draw_edit_field(
                    &mut dlg.surf,
                    text,
                    pal,
                    pass_r,
                    &fields[3],
                    i18n::tr("Password"),
                    focus_field == 3,
                    true,
                    0,
                    scale,
                );

                draw_checkbox(&mut dlg.surf, pal, cred_x, rem_y, remember, scale);
                draw_text_top(
                    &mut dlg.surf,
                    text,
                    i18n::tr("Remember my credentials"),
                    cred_x + sp(22, scale),
                    rem_y - sp(1, scale),
                    w - pad,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }

            // Validation note
            if !note.is_empty() {
                let ne = text.elide_right(&note, w - pad * 2, 11.5, scale, FontRole::UiRegular);
                draw_text_top(
                    &mut dlg.surf,
                    text,
                    &ne,
                    pad,
                    note_y,
                    w - pad,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.warn,
                );
            }

            // Footer buttons
            draw_button(
                &mut dlg.surf,
                text,
                pal,
                finish_r.0,
                finish_r.1,
                finish_r.2,
                finish_r.3,
                lbl_finish,
                hover_btn == 2,
                true,
                can_finish,
                scale,
            );
            draw_button(
                &mut dlg.surf,
                text,
                pal,
                cancel_r.0,
                cancel_r.1,
                cancel_r.2,
                cancel_r.3,
                lbl_cancel,
                hover_btn == 3,
                false,
                true,
                scale,
            );

            // Overlay dropdowns (painted last so they layer cleanly on top)
            if letter_drop_open && !free_letters.is_empty() {
                dlg.surf.fill_rect(
                    letter_drop_r.0,
                    letter_drop_r.1,
                    letter_drop_r.2,
                    letter_drop_r.3,
                    pal.field,
                );
                dlg.surf.stroke_rect(
                    letter_drop_r.0,
                    letter_drop_r.1,
                    letter_drop_r.2,
                    letter_drop_r.3,
                    t1,
                    pal.field_focus,
                );
                for row in 0..letter_vis_rows {
                    let idx = letter_drop_scroll + row;
                    let Some(lt) = free_letters.get(idx) else {
                        break;
                    };
                    let ry = letter_drop_r.1 + t1 + (row as i32) * drop_row_h;
                    let is_sel = idx == sel_letter_idx;
                    let is_hov = hover_drop_row == Some(row);
                    if is_sel {
                        dlg.surf.fill_rect(
                            letter_drop_r.0 + t1,
                            ry,
                            letter_drop_r.2 - t1 * 2,
                            drop_row_h,
                            pal.selfocus,
                        );
                    } else if is_hov {
                        dlg.surf.fill_rect(
                            letter_drop_r.0 + t1,
                            ry,
                            letter_drop_r.2 - t1 * 2,
                            drop_row_h,
                            pal.hover,
                        );
                    }
                    let lbl = format!("{lt}:");
                    let rby = ry + (drop_row_h + asc - desc) / 2;
                    dlg.surf.draw_text(
                        text,
                        letter_drop_r.0 + sp(10, scale),
                        rby,
                        letter_drop_r.0 + letter_drop_r.2 - sp(6, scale),
                        &lbl,
                        12.0,
                        scale,
                        if is_sel {
                            FontRole::UiBold
                        } else {
                            FontRole::UiRegular
                        },
                        pal.text,
                    );
                }
            } else if hist_drop_open && !history.is_empty() {
                dlg.surf.fill_rect(
                    hist_drop_r.0,
                    hist_drop_r.1,
                    hist_drop_r.2,
                    hist_drop_r.3,
                    pal.field,
                );
                dlg.surf.stroke_rect(
                    hist_drop_r.0,
                    hist_drop_r.1,
                    hist_drop_r.2,
                    hist_drop_r.3,
                    t1,
                    pal.field_focus,
                );
                for (row, item) in history.iter().take(hist_vis_rows).enumerate() {
                    let ry = hist_drop_r.1 + t1 + (row as i32) * drop_row_h;
                    if hover_drop_row == Some(row) {
                        dlg.surf.fill_rect(
                            hist_drop_r.0 + t1,
                            ry,
                            hist_drop_r.2 - t1 * 2,
                            drop_row_h,
                            pal.hover,
                        );
                    }
                    let el = text.elide_right(
                        item,
                        hist_drop_r.2 - sp(16, scale),
                        11.5,
                        scale,
                        FontRole::UiRegular,
                    );
                    let rby = ry + (drop_row_h + asc - desc) / 2;
                    dlg.surf.draw_text(
                        text,
                        hist_drop_r.0 + sp(8, scale),
                        rby,
                        hist_drop_r.0 + hist_drop_r.2 - sp(8, scale),
                        &el,
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                }
            }

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let try_submit = |sel_idx: usize,
                          folder_s: &str,
                          reconnect_b: bool,
                          use_creds_b: bool,
                          user_s: &str,
                          dom_s: &str,
                          pass_s: &str,
                          rem_b: bool|
         -> Result<MapDriveRequest, String> {
            let Some(lt) = free_letters.get(sel_idx) else {
                return Err(i18n::tr("Every drive letter is in use.").into());
            };
            let trimmed = folder_s.trim();
            if crate::netmap::parse_target(trimmed).is_none() {
                return Err(if i18n::current_locale() == "en" {
                    r"This folder can't be found. Enter \\server\share, smb://server/share, or an existing folder."
                        .into()
                } else {
                    format!(
                        "{}: \\\\server\\share, smb://server/share, /path/to/folder",
                        i18n::tr("Error")
                    )
                });
            }
            let (u, d) = split_domain_user(user_s, dom_s);
            Ok(MapDriveRequest {
                letter: lt.clone(),
                target: trimmed.to_string(),
                reconnect: reconnect_b,
                use_creds: use_creds_b,
                creds: crate::netmap::Credentials {
                    user: u,
                    domain: d,
                    password: pass_s.to_string(),
                    remember: rem_b,
                },
            })
        };

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == dlg.win {
                        dlg.present();
                    } else if ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm)
                    if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete =>
                {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::SelectionRequest(req) => {
                    clipboard.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(ev) => {
                    clipboard.handle_selection_clear(&ev);
                }
                Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                    drag_field = None;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if letter_drop_open {
                        let nr = if hit_rect(mx, my, letter_drop_r) {
                            let row = ((my - letter_drop_r.1 - t1) / drop_row_h.max(1)) as usize;
                            (row < letter_vis_rows).then_some(row)
                        } else {
                            None
                        };
                        if nr != hover_drop_row {
                            hover_drop_row = nr;
                            need_draw = true;
                        }
                        continue;
                    }
                    if hist_drop_open {
                        let nr = if hit_rect(mx, my, hist_drop_r) {
                            let row = ((my - hist_drop_r.1 - t1) / drop_row_h.max(1)) as usize;
                            (row < hist_vis_rows).then_some(row)
                        } else {
                            None
                        };
                        if nr != hover_drop_row {
                            hover_drop_row = nr;
                            need_draw = true;
                        }
                        continue;
                    }
                    if let Some(f) = drag_field {
                        if (u16::from(m.state) & 0x100) != 0 {
                            let ed = &mut fields[f as usize];
                            let ci = map_input::field_hit_index(
                                text, field_rect(f), ed, f == 3, field_inset(f), scale, mx,
                            );
                            if ci != ed.cursor {
                                ed.cursor = ci;
                                need_draw = true;
                            }
                        } else {
                            drag_field = None;
                        }
                    }
                    let nh = if hit_rect(mx, my, browse_r) {
                        1
                    } else if hit_rect(mx, my, finish_r) {
                        2
                    } else if hit_rect(mx, my, cancel_r) {
                        3
                    } else if hit_rect(mx, my, drive_r) {
                        4
                    } else if hist_btn_w > 0 && hit_rect(mx, my, hist_btn_r) {
                        5
                    } else {
                        0
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if bp.detail == 4 || bp.detail == 5 {
                        if letter_drop_open && free_letters.len() > letter_vis_rows {
                            let max_s = free_letters.len().saturating_sub(letter_vis_rows);
                            if bp.detail == 4 {
                                letter_drop_scroll = letter_drop_scroll.saturating_sub(1);
                            } else {
                                letter_drop_scroll = (letter_drop_scroll + 1).min(max_s);
                            }
                            need_draw = true;
                        }
                        continue;
                    }
                    if bp.detail == 3 && !letter_drop_open && !hist_drop_open {
                        if let Some(f) = field_at(mx, my) {
                            focus_field = f;
                            drag_field = None;
                            need_draw = true;
                            let kind = map_field_kind(f);
                            let items = map_input::field_menu_items(&fields[f as usize], kind);
                            let picked = {
                                let mut on_expose = || {
                                    dlg.present();
                                    repaint_parent();
                                };
                                context_menu::show_context_menu_with_expose(
                                    conn,
                                    screen_num,
                                    text,
                                    menu_icons,
                                    &items,
                                    i32::from(bp.root_x),
                                    i32::from(bp.root_y),
                                    scale,
                                    None,
                                    Some(pal.light),
                                    Some(&mut on_expose),
                                )
                            };
                            if let Some(id) = picked {
                                let ed = &mut fields[f as usize];
                                let outcome = map_input::field_menu_action(ed, kind, &id);
                                if apply_map_field_outcome(conn, parent, clipboard, ed, f, outcome) {
                                    note.clear();
                                }
                            }
                        }
                        continue;
                    }
                    if bp.detail != 1 {
                        continue;
                    }

                    // Active dropdown clicks take priority
                    if letter_drop_open {
                        if hit_rect(mx, my, letter_drop_r) {
                            let row = ((my - letter_drop_r.1 - t1) / drop_row_h.max(1)) as usize;
                            let idx = letter_drop_scroll + row;
                            if idx < free_letters.len() {
                                sel_letter_idx = idx;
                            }
                        }
                        letter_drop_open = false;
                        hover_drop_row = None;
                        need_draw = true;
                        continue;
                    }
                    if hist_drop_open {
                        if hit_rect(mx, my, hist_drop_r) {
                            let row = ((my - hist_drop_r.1 - t1) / drop_row_h.max(1)) as usize;
                            if let Some(val) = history.get(row) {
                                fields[0].set_text_end(val.clone());
                                note.clear();
                                focus_field = 0;
                            }
                        }
                        hist_drop_open = false;
                        hover_drop_row = None;
                        need_draw = true;
                        continue;
                    }

                    if hit_rect(mx, my, drive_r) && !free_letters.is_empty() {
                        letter_drop_open = true;
                        hist_drop_open = false;
                        hover_drop_row = None;
                        if sel_letter_idx < letter_drop_scroll {
                            letter_drop_scroll = sel_letter_idx;
                        } else if sel_letter_idx >= letter_drop_scroll + letter_vis_rows {
                            letter_drop_scroll =
                                sel_letter_idx.saturating_sub(letter_vis_rows.saturating_sub(1));
                        }
                        need_draw = true;
                    } else if hist_btn_w > 0 && hit_rect(mx, my, hist_btn_r) {
                        hist_drop_open = true;
                        letter_drop_open = false;
                        hover_drop_row = None;
                        need_draw = true;
                    } else if let Some(f) = field_at(mx, my) {
                        let shift = (u16::from(bp.state) & 1) != 0;
                        let now = Instant::now();
                        let double = last_click.is_some_and(|(lf, t)| {
                            lf == f && now.duration_since(t) < Duration::from_millis(450)
                        });
                        focus_field = f;
                        let ed = &mut fields[f as usize];
                        if double {
                            ed.select_all();
                            last_click = None;
                            drag_field = None;
                        } else {
                            let ci = map_input::field_hit_index(
                                text, field_rect(f), ed, f == 3, field_inset(f), scale, mx,
                            );
                            ed.cursor = ci;
                            if !shift {
                                ed.sel_anchor = ci;
                            }
                            last_click = Some((f, now));
                            drag_field = Some(f);
                        }
                        need_draw = true;
                    } else if hit_rect(mx, my, browse_r) {
                        let typed = fields[0].text.trim().to_string();
                        let start = PathBuf::from(&typed);
                        if let Some(picked) =
                            fs_ops::pick_folder_dialog(start.is_dir().then_some(start.as_path()))
                        {
                            fields[0].set_text_end(picked.to_string_lossy().into_owned());
                            note.clear();
                            focus_field = 0;
                        }
                        repaint_parent();
                        need_draw = true;
                    } else if hit_rect(mx, my, cb1_r) {
                        reconnect = !reconnect;
                        need_draw = true;
                    } else if hit_rect(mx, my, cb2_r) {
                        use_creds = !use_creds;
                        if !use_creds && focus_field > 0 {
                            focus_field = 0;
                        } else if use_creds && focus_field == 0 {
                            focus_field = 1;
                        }
                        need_draw = true;
                    } else if use_creds && hit_rect(mx, my, user_r) {
                        focus_field = 1;
                        need_draw = true;
                    } else if use_creds && hit_rect(mx, my, dom_r) {
                        focus_field = 2;
                        need_draw = true;
                    } else if use_creds && hit_rect(mx, my, pass_r) {
                        focus_field = 3;
                        need_draw = true;
                    } else if use_creds && hit_rect(mx, my, rem_r) {
                        remember = !remember;
                        need_draw = true;
                    } else if hit_rect(mx, my, finish_r) && can_finish {
                        match try_submit(
                            sel_letter_idx,
                            &fields[0].text,
                            reconnect,
                            use_creds,
                            &fields[1].text,
                            &fields[2].text,
                            &fields[3].text,
                            remember,
                        ) {
                            Ok(req) => {
                                drop(dlg);
                                repaint_parent();
                                return Some(req);
                            }
                            Err(msg) => {
                                note = msg;
                                need_draw = true;
                            }
                        }
                    } else if hit_rect(mx, my, cancel_r) {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let mods = u16::from(kp.state);
                    let ctrl = (mods & 4) != 0;
                    let shift = (mods & 1) != 0;
                    let alt = (mods & 8) != 0;

                    if ks == XK_ESCAPE {
                        if letter_drop_open || hist_drop_open {
                            letter_drop_open = false;
                            hist_drop_open = false;
                            hover_drop_row = None;
                            need_draw = true;
                        } else {
                            drop(dlg);
                            repaint_parent();
                            return None;
                        }
                    } else if letter_drop_open {
                        if ks == XK_UP && sel_letter_idx > 0 {
                            sel_letter_idx -= 1;
                            if sel_letter_idx < letter_drop_scroll {
                                letter_drop_scroll = sel_letter_idx;
                            }
                            need_draw = true;
                        } else if ks == XK_DOWN && sel_letter_idx + 1 < free_letters.len() {
                            sel_letter_idx += 1;
                            if sel_letter_idx >= letter_drop_scroll + letter_vis_rows {
                                letter_drop_scroll = sel_letter_idx + 1 - letter_vis_rows;
                            }
                            need_draw = true;
                        } else if ks == XK_RETURN {
                            letter_drop_open = false;
                            need_draw = true;
                        }
                    } else if ks == XK_TAB || ks == XK_ISO_LEFT_TAB {
                        let max_f = if use_creds { 4u8 } else { 1u8 };
                        if shift || ks == XK_ISO_LEFT_TAB {
                            focus_field = (focus_field + max_f - 1) % max_f;
                        } else {
                            focus_field = (focus_field + 1) % max_f;
                        }
                        need_draw = true;
                    } else if ks == XK_RETURN {
                        if can_finish {
                            match try_submit(
                                sel_letter_idx,
                                &fields[0].text,
                                reconnect,
                                use_creds,
                                &fields[1].text,
                                &fields[2].text,
                                &fields[3].text,
                                remember,
                            ) {
                                Ok(req) => {
                                    drop(dlg);
                                    repaint_parent();
                                    return Some(req);
                                }
                                Err(msg) => {
                                    note = msg;
                                    need_draw = true;
                                }
                            }
                        }
                    } else {
                        let f = if use_creds { focus_field.min(3) } else { 0 };
                        let typed = crate::typed_char(conn, kp.detail, u16::from(kp.state));
                        let outcome = map_input::field_key(
                            &mut fields[f as usize], map_field_kind(f), ks, typed, ctrl, shift, alt,
                        );
                        if apply_map_field_outcome(conn, parent, clipboard, &mut fields[f as usize], f, outcome) {
                            note.clear();
                        }
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 200% HiDPI polished `Network credentials` modal dialog (when an SMB share requires auth).
#[allow(clippy::too_many_arguments)]
pub fn show_credentials_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    where_label: &str,
    error_message: &str,
    repaint_parent: &mut dyn FnMut(),
) -> Option<crate::netmap::Credentials> {
    let h_log = if error_message.is_empty() { 294 } else { 324 };
    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        i18n::tr("Network credentials"),
        440,
        h_log,
        scale,
    ) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut username = String::new();
    let mut domain = String::new();
    let mut password = String::new();
    let mut remember = false;
    let mut focus_field: u8 = 0; // 0 = user, 1 = domain, 2 = pass
    let mut hover_btn: u8 = 0;
    let mut need_draw = true;
    let mut mapped = false;

    let lbl_user = i18n::tr("Username:");
    let lbl_dom = i18n::tr("Domain:");
    let lbl_pass = i18n::tr("Password:");
    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(20, scale);
        let lbl_w = (max_label_w(text, &[lbl_user, lbl_dom, lbl_pass], 12.0, scale)
            + sp(12, scale))
        .max(sp(80, scale));
        let fx = pad + lbl_w;
        let fw = w - pad - fx;
        let fh = sp(28, scale);

        let base_y = if error_message.is_empty() {
            sp(76, scale)
        } else {
            sp(106, scale)
        };
        let user_r = (fx, base_y, fw, fh);
        let dom_r = (fx, base_y + sp(38, scale), fw, fh);
        let pass_r = (fx, base_y + sp(76, scale), fw, fh);
        let rem_y = base_y + sp(116, scale);
        let rem_r = (fx, rem_y - sp(4, scale), fw, sp(24, scale));

        let ok_w = dyn_btn_w(text, ok_lbl, 88, scale);
        let cancel_w = dyn_btn_w(text, cancel_lbl, 88, scale);
        let btn_h = sp(28, scale);
        let btn_y = h - pad - btn_h;
        let cancel_r = (w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - ok_w, btn_y, ok_w, btn_h);

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);

            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("Enter network credentials"),
                pad,
                sp(16, scale),
                w - pad,
                13.5,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let sub = if i18n::current_locale() == "en" {
                format!("Connect to: {where_label}")
            } else {
                format!("{}: {where_label}", i18n::tr("Connect"))
            };
            let sub_e = text.elide_right(&sub, w - pad * 2, 11.5, scale, FontRole::UiRegular);
            draw_text_top(
                &mut dlg.surf,
                text,
                &sub_e,
                pad,
                sp(44, scale),
                w - pad,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
            if !error_message.is_empty() {
                let err_e =
                    text.elide_right(error_message, w - pad * 2, 11.5, scale, FontRole::UiRegular);
                draw_text_top(
                    &mut dlg.surf,
                    text,
                    &err_e,
                    pad,
                    sp(72, scale),
                    w - pad,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.warn,
                );
            }

            draw_text_top(
                &mut dlg.surf,
                text,
                lbl_user,
                pad,
                user_r.1 + sp(6, scale),
                fx - sp(4, scale),
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let user_ph = if i18n::current_locale() == "en" {
                r"User name or DOMAIN\user"
            } else {
                r"DOMAIN\user"
            };
            draw_flat_input(
                &mut dlg.surf,
                text,
                pal,
                user_r,
                &username,
                user_ph,
                focus_field == 0,
                false,
                0,
                scale,
            );

            draw_text_top(
                &mut dlg.surf,
                text,
                lbl_dom,
                pad,
                dom_r.1 + sp(6, scale),
                fx - sp(4, scale),
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            draw_flat_input(
                &mut dlg.surf,
                text,
                pal,
                dom_r,
                &domain,
                i18n::tr("Optional"),
                focus_field == 1,
                false,
                0,
                scale,
            );

            draw_text_top(
                &mut dlg.surf,
                text,
                lbl_pass,
                pad,
                pass_r.1 + sp(6, scale),
                fx - sp(4, scale),
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            draw_flat_input(
                &mut dlg.surf,
                text,
                pal,
                pass_r,
                &password,
                i18n::tr("Password"),
                focus_field == 2,
                true,
                0,
                scale,
            );

            draw_checkbox(&mut dlg.surf, pal, fx, rem_y, remember, scale);
            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("Remember my credentials"),
                fx + sp(22, scale),
                rem_y - sp(1, scale),
                w - pad,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );

            draw_button(
                &mut dlg.surf,
                text,
                pal,
                ok_r.0,
                ok_r.1,
                ok_r.2,
                ok_r.3,
                ok_lbl,
                hover_btn == 1,
                true,
                true,
                scale,
            );
            draw_button(
                &mut dlg.surf,
                text,
                pal,
                cancel_r.0,
                cancel_r.1,
                cancel_r.2,
                cancel_r.3,
                cancel_lbl,
                hover_btn == 2,
                false,
                true,
                scale,
            );

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == dlg.win {
                        dlg.present();
                    } else if ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm)
                    if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete =>
                {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if hit_rect(mx, my, ok_r) {
                        1
                    } else if hit_rect(mx, my, cancel_r) {
                        2
                    } else {
                        0
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if hit_rect(mx, my, user_r) {
                        focus_field = 0;
                        need_draw = true;
                    } else if hit_rect(mx, my, dom_r) {
                        focus_field = 1;
                        need_draw = true;
                    } else if hit_rect(mx, my, pass_r) {
                        focus_field = 2;
                        need_draw = true;
                    } else if hit_rect(mx, my, rem_r) {
                        remember = !remember;
                        need_draw = true;
                    } else if hit_rect(mx, my, ok_r) {
                        let (u, d) = split_domain_user(&username, &domain);
                        drop(dlg);
                        repaint_parent();
                        return Some(crate::netmap::Credentials {
                            user: u,
                            domain: d,
                            password,
                            remember,
                        });
                    } else if hit_rect(mx, my, cancel_r) {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let mods = u16::from(kp.state);
                    let ctrl = (mods & 4) != 0;
                    let shift = (mods & 1) != 0;
                    let alt = (mods & 8) != 0;
                    if ks == XK_ESCAPE {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if ks == XK_RETURN {
                        let (u, d) = split_domain_user(&username, &domain);
                        drop(dlg);
                        repaint_parent();
                        return Some(crate::netmap::Credentials {
                            user: u,
                            domain: d,
                            password,
                            remember,
                        });
                    } else if ks == XK_TAB || ks == XK_ISO_LEFT_TAB {
                        if shift || ks == XK_ISO_LEFT_TAB {
                            focus_field = (focus_field + 2) % 3;
                        } else {
                            focus_field = (focus_field + 1) % 3;
                        }
                        need_draw = true;
                    } else {
                        let buf = match focus_field {
                            1 => &mut domain,
                            2 => &mut password,
                            _ => &mut username,
                        };
                        if edit_text_key(buf, crate::typed_char(conn, kp.detail, u16::from(kp.state)), ks, ctrl, alt) {
                            need_draw = true;
                        }
                    }
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 200% HiDPI polished `Disconnect Network Drives` modal dialog.
/// `items`: `(key, letter_disp, target_disp)` e.g. `("map:/path", "Z:", "/path")`.
#[allow(clippy::too_many_arguments)]
pub fn show_disconnect_drives_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    items: &[(String, String, String)],
    repaint_parent: &mut dyn FnMut(),
) -> Option<Vec<String>> {
    if items.is_empty() {
        return None;
    }
    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        i18n::tr("Disconnect Network Drives"),
        480,
        320,
        scale,
    ) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut selected: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    selected.insert(0);
    let mut anchor: usize = 0;
    let mut scroll: usize = 0;
    let mut sb_drag_grab: Option<i32> = None;
    let mut sb_hovered = false;
    let mut hover_row: Option<usize> = None;
    let mut hover_btn: u8 = 0;
    let mut last_click: Option<(usize, Instant)> = None;
    let mut need_draw = true;
    let mut mapped = false;

    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(20, scale);
        let t1 = sp(1, scale).max(1);
        let list_x = pad;
        let list_y = sp(72, scale);
        let list_w = w - pad * 2;
        let ok_w = dyn_btn_w(text, ok_lbl, 88, scale);
        let cancel_w = dyn_btn_w(text, cancel_lbl, 88, scale);
        let btn_h = sp(28, scale);
        let btn_y = h - pad - btn_h;
        let list_h = (btn_y - sp(16, scale) - list_y).max(sp(80, scale));
        let list_r = (list_x, list_y, list_w, list_h);
        let row_h = sp(30, scale);
        let vis_rows = ((list_h - t1 * 2) / row_h.max(1)).max(1) as usize;
        let sb_w_vis = sp(10, scale);
        let list_sb = VScrollbar::from_counts(
            list_r.0 + list_r.2 - sb_w_vis - t1,
            list_r.1 + t1,
            sb_w_vis,
            (list_r.3 - t1 * 2).max(1),
            vis_rows as i32,
            items.len() as i32,
            scroll as i32,
            sp(20, scale),
            (14.0 * scale).round() as i32,
        );
        let cancel_r = (w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - ok_w, btn_y, ok_w, btn_h);

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);

            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("Disconnect Network Drives"),
                pad,
                sp(16, scale),
                w - pad,
                13.5,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let disc_sub = text.elide_right(
                i18n::tr("Select the network drive(s) you want to disconnect, and then click OK."),
                w - pad * 2,
                11.5,
                scale,
                FontRole::UiRegular,
            );
            draw_text_top(
                &mut dlg.surf,
                text,
                &disc_sub,
                pad,
                sp(44, scale),
                w - pad,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );

            // Clean flat list container
            dlg.surf
                .fill_rect(list_r.0, list_r.1, list_r.2, list_r.3, pal.bg);
            dlg.surf
                .stroke_rect(list_r.0, list_r.1, list_r.2, list_r.3, t1, pal.border);

            let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let letter_col_w = sp(44, scale);
            for r_i in 0..vis_rows {
                let idx = scroll + r_i;
                let Some((_, lt, target)) = items.get(idx) else {
                    break;
                };
                let ry = list_r.1 + t1 + (r_i as i32) * row_h;
                let is_sel = selected.contains(&idx);
                let is_hov = hover_row == Some(idx);
                if is_sel {
                    dlg.surf.fill_rect(
                        list_r.0 + t1,
                        ry,
                        list_r.2 - t1 * 2,
                        row_h,
                        pal.selfocus,
                    );
                } else if is_hov {
                    dlg.surf.fill_rect(
                        list_r.0 + t1,
                        ry,
                        list_r.2 - t1 * 2,
                        row_h,
                        pal.hover,
                    );
                }
                let by = ry + (row_h + asc - desc) / 2;
                dlg.surf.draw_text(
                    text,
                    list_r.0 + sp(10, scale),
                    by,
                    list_r.0 + sp(10, scale) + letter_col_w,
                    lt,
                    12.0,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                let tx = list_r.0 + sp(10, scale) + letter_col_w;
                let tw_max = list_r.0 + list_r.2 - tx - sp(10, scale);
                let te = text.elide_right(target, tw_max, 12.0, scale, FontRole::UiRegular);
                dlg.surf.draw_text(
                    text,
                    tx,
                    by,
                    tx + tw_max,
                    &te,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }

            if let Some(sb) = list_sb {
                dlg.surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
                let hcol = if sb_drag_grab.is_some() || sb_hovered {
                    pal.scroll_handle_hover
                } else {
                    pal.scroll_handle
                };
                dlg.surf.fill_rect(
                    sb.track_x + t1,
                    sb.thumb_y,
                    (sb.track_w - t1 * 2).max(2),
                    sb.thumb_h,
                    hcol,
                );
            }

            draw_button(
                &mut dlg.surf,
                text,
                pal,
                ok_r.0,
                ok_r.1,
                ok_r.2,
                ok_r.3,
                ok_lbl,
                hover_btn == 1,
                true,
                !selected.is_empty(),
                scale,
            );
            draw_button(
                &mut dlg.surf,
                text,
                pal,
                cancel_r.0,
                cancel_r.1,
                cancel_r.2,
                cancel_r.3,
                cancel_lbl,
                hover_btn == 2,
                false,
                true,
                scale,
            );

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let finish_selected = |sel: &std::collections::BTreeSet<usize>| -> Vec<String> {
            sel.iter()
                .filter_map(|&i| items.get(i).map(|(k, _, _)| k.clone()))
                .collect()
        };

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == dlg.win {
                        dlg.present();
                    } else if ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm)
                    if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete =>
                {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if let Some(grab) = sb_drag_grab {
                        if let Some(sb) = list_sb {
                            let ns = sb.drag_scroll(my, grab) as usize;
                            if ns != scroll {
                                scroll = ns;
                                need_draw = true;
                            }
                        }
                        continue;
                    }
                    let nsb = list_sb.is_some_and(|sb| sb.hit_track(mx, my));
                    let nr = if !nsb && hit_rect(mx, my, list_r) {
                        let r_i = ((my - list_r.1 - t1) / row_h.max(1)) as usize;
                        let idx = scroll + r_i;
                        (idx < items.len()).then_some(idx)
                    } else {
                        None
                    };
                    let nb = if hit_rect(mx, my, ok_r) {
                        1
                    } else if hit_rect(mx, my, cancel_r) {
                        2
                    } else {
                        0
                    };
                    if nr != hover_row || nb != hover_btn || nsb != sb_hovered {
                        hover_row = nr;
                        hover_btn = nb;
                        sb_hovered = nsb;
                        need_draw = true;
                    }
                }
                Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                    if sb_drag_grab.take().is_some() {
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if bp.detail == 4 || bp.detail == 5 {
                        if items.len() > vis_rows {
                            let max_s = items.len().saturating_sub(vis_rows);
                            if bp.detail == 4 {
                                scroll = scroll.saturating_sub(1);
                            } else {
                                scroll = (scroll + 1).min(max_s);
                            }
                            need_draw = true;
                        }
                        continue;
                    }
                    if bp.detail != 1 {
                        continue;
                    }
                    if let Some(sb) = list_sb {
                        if let Some((grab, jumped)) = sb.on_press(mx, my) {
                            sb_drag_grab = Some(grab);
                            sb_hovered = true;
                            if let Some(ns) = jumped {
                                scroll = ns as usize;
                            }
                            need_draw = true;
                            continue;
                        }
                    }
                    let mods = u16::from(bp.state);
                    let ctrl = (mods & 4) != 0;
                    let shift = (mods & 1) != 0;

                    if hit_rect(mx, my, list_r) {
                        let r_i = ((my - list_r.1 - t1) / row_h.max(1)) as usize;
                        let idx = scroll + r_i;
                        if idx < items.len() {
                            let now = Instant::now();
                            let is_dbl = last_click
                                .map(|(pi, ts)| {
                                    pi == idx && now.duration_since(ts) < Duration::from_millis(400)
                                })
                                .unwrap_or(false);
                            last_click = Some((idx, now));
                            if ctrl {
                                if !selected.remove(&idx) {
                                    selected.insert(idx);
                                }
                                anchor = idx;
                            } else if shift {
                                selected.clear();
                                let lo = anchor.min(idx);
                                let hi = anchor.max(idx);
                                for j in lo..=hi {
                                    selected.insert(j);
                                }
                            } else {
                                selected.clear();
                                selected.insert(idx);
                                anchor = idx;
                            }
                            if is_dbl && !selected.is_empty() {
                                let out = finish_selected(&selected);
                                drop(dlg);
                                repaint_parent();
                                return Some(out);
                            }
                            need_draw = true;
                        }
                    } else if hit_rect(mx, my, ok_r) && !selected.is_empty() {
                        let out = finish_selected(&selected);
                        drop(dlg);
                        repaint_parent();
                        return Some(out);
                    } else if hit_rect(mx, my, cancel_r) {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if ks == XK_RETURN && !selected.is_empty() {
                        let out = finish_selected(&selected);
                        drop(dlg);
                        repaint_parent();
                        return Some(out);
                    } else if ks == XK_UP && anchor > 0 {
                        anchor -= 1;
                        selected.clear();
                        selected.insert(anchor);
                        if anchor < scroll {
                            scroll = anchor;
                        }
                        need_draw = true;
                    } else if ks == XK_DOWN && anchor + 1 < items.len() {
                        anchor += 1;
                        selected.clear();
                        selected.insert(anchor);
                        if anchor >= scroll + vis_rows {
                            scroll = anchor + 1 - vis_rows;
                        }
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}


// ---------------------------------------------------------------------------
// Replace or Skip Conflict Resolution Modal
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_conflict_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    src: &Path,
    dest: &Path,
    remaining_conflicts: usize,
    repaint_parent: &mut dyn FnMut(),
) -> Option<(fs_ops::ConflictAction, bool)> {
    show_conflict_dialog_ext(conn, screen_num, parent, text, pal, scale, src, dest, None, remaining_conflicts, repaint_parent)
}

/// As [`show_conflict_dialog`]; `existing` describes an item that is not a file on the disk
/// (a member of an archive), as `"Existing: ..."`.
#[allow(clippy::too_many_arguments)]
pub fn show_conflict_dialog_ext(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    src: &Path,
    dest: &Path,
    existing: Option<String>,
    remaining_conflicts: usize,
    repaint_parent: &mut dyn FnMut(),
) -> Option<(fs_ops::ConflictAction, bool)> {
    let fname = src
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_else(|| i18n::tr("File"));
    let src_meta = fs::symlink_metadata(src).ok();
    let dst_meta = fs::symlink_metadata(dest).ok();
    let folder_lbl = i18n::tr("Folder");
    let src_prefix = i18n::tr("Source");
    let dst_prefix = i18n::tr("Existing: (unknown)")
        .split(':')
        .next()
        .unwrap_or("Existing");
    let src_info = src_meta
        .as_ref()
        .map(|m| {
            format!(
                "{src_prefix}: {}  ({})",
                if m.is_dir() { folder_lbl.into() } else { fs_ops::fmt_size(m.len()) },
                fs_ops::fmt_mtime(m.mtime())
            )
        })
        .unwrap_or_else(|| i18n::tr("Source: (unknown)").into());
    let dst_info = dst_meta
        .as_ref()
        .map(|m| {
            format!(
                "{dst_prefix}: {}  ({})",
                if m.is_dir() { folder_lbl.into() } else { fs_ops::fmt_size(m.len()) },
                fs_ops::fmt_mtime(m.mtime())
            )
        })
        .unwrap_or_else(|| i18n::tr("Existing: (unknown)").into());
    let dst_info = existing.unwrap_or(dst_info);

    let rep_lbl = i18n::tr("Replace");
    let skip_lbl = i18n::tr("Skip");
    let keep_lbl = i18n::tr("Keep both");
    let can_lbl = i18n::tr("Cancel");
    let bw_rep = dyn_btn_w(text, rep_lbl, 96, scale);
    let bw_skip = dyn_btn_w(text, skip_lbl, 86, scale);
    let bw_keep = dyn_btn_w(text, keep_lbl, 96, scale);
    let bw_can = dyn_btn_w(text, can_lbl, 82, scale);
    let needed_log_w = ((sp(32, scale) + bw_rep + bw_skip + bw_keep + bw_can + sp(24, scale)) as f32
        / scale.max(1.0))
    .ceil() as i32;

    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        i18n::tr("Replace or Skip Files"),
        needed_log_w.max(470),
        244,
        scale,
    ) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut apply_all = false;
    let mut hover_id: u8 = 0;
    let mut armed_id: u8 = 0;
    // Default keyboard focus starts on safe non-destructive Skip (2), never Replace (1).
    let mut focused_id: u8 = 2;
    let mut need_draw = true;
    let mut mapped = false;

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let t1 = sp(1, scale).max(1);
        let btn_h = sp(28, scale);
        let btn_y = h - pad - btn_h;
        let gap = sp(8, scale);
        let r_can = (w - pad - bw_can, btn_y, bw_can, btn_h);
        let r_keep = (r_can.0 - gap - bw_keep, btn_y, bw_keep, btn_h);
        let r_skip = (r_keep.0 - gap - bw_skip, btn_y, bw_skip, btn_h);
        let r_rep = (r_skip.0 - gap - bw_rep, btn_y, bw_rep, btn_h);
        let chk_y = btn_y - sp(34, scale);
        let chk_r = (pad, chk_y, w - pad * 2, sp(22, scale));

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            let mut y = pad;
            let raw_head = if i18n::current_locale() == "en" {
                format!("The destination already has an item named \"{fname}\"")
            } else {
                format!("{}: \"{fname}\"", i18n::tr("Replace or Skip Files"))
            };
            let head = text.elide_right(
                &raw_head,
                w - pad * 2,
                13.0,
                scale,
                FontRole::UiBold,
            );
            draw_text_top(&mut dlg.surf, text, &head, pad, y, w - pad, 13.0, scale, FontRole::UiBold, pal.text);
            y += sp(28, scale);
            let dst_dir = dest
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            let loc_e = text.elide_right(&format!("{}: {dst_dir}", i18n::tr("In folder")), w - pad * 2, 11.5, scale, FontRole::UiRegular);
            draw_text_top(&mut dlg.surf, text, &loc_e, pad, y, w - pad, 11.5, scale, FontRole::UiRegular, pal.dim);
            y += sp(24, scale);
            dlg.surf.fill_rect(pad, y, w - pad * 2, t1, pal.rule);
            y += sp(12, scale);
            draw_text_top(&mut dlg.surf, text, &src_info, pad, y, w - pad, 12.0, scale, FontRole::UiRegular, pal.text);
            y += sp(22, scale);
            draw_text_top(&mut dlg.surf, text, &dst_info, pad, y, w - pad, 12.0, scale, FontRole::UiRegular, pal.dim);

            if remaining_conflicts > 1 {
                draw_checkbox(&mut dlg.surf, pal, chk_r.0, chk_r.1 + sp(2, scale), apply_all, scale);
                let lbl = if i18n::current_locale() == "en" {
                    format!("Do this for all remaining conflicts ({remaining_conflicts})")
                } else {
                    format!("Застосувати до всіх конфліктів ({remaining_conflicts})")
                };
                draw_text_top(
                    &mut dlg.surf,
                    text,
                    &lbl,
                    chk_r.0 + sp(22, scale),
                    chk_r.1 + sp(1, scale),
                    w - pad,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }

            draw_button(&mut dlg.surf, text, pal, r_rep.0, r_rep.1, r_rep.2, r_rep.3, rep_lbl, hover_id == 1 || armed_id == 1, focused_id == 1, true, scale);
            draw_button(&mut dlg.surf, text, pal, r_skip.0, r_skip.1, r_skip.2, r_skip.3, skip_lbl, hover_id == 2 || armed_id == 2, focused_id == 2, true, scale);
            draw_button(&mut dlg.surf, text, pal, r_keep.0, r_keep.1, r_keep.2, r_keep.3, keep_lbl, hover_id == 3 || armed_id == 3, focused_id == 3, true, scale);
            draw_button(&mut dlg.surf, text, pal, r_can.0, r_can.1, r_can.2, r_can.3, can_lbl, hover_id == 4 || armed_id == 4, focused_id == 4, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let mut need_parent = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == dlg.win {
                        dlg.present();
                    } else {
                        need_parent = true;
                    }
                }
                Event::LeaveNotify(l) if l.event == dlg.win => {
                    if hover_id != 0 {
                        hover_id = 0;
                        need_draw = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if hit_rect(mx, my, r_rep) {
                        1
                    } else if hit_rect(mx, my, r_skip) {
                        2
                    } else if hit_rect(mx, my, r_keep) {
                        3
                    } else if hit_rect(mx, my, r_can) {
                        4
                    } else {
                        0
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    armed_id = if remaining_conflicts > 1 && hit_rect(mx, my, chk_r) {
                        5
                    } else if hit_rect(mx, my, r_rep) {
                        1
                    } else if hit_rect(mx, my, r_skip) {
                        2
                    } else if hit_rect(mx, my, r_keep) {
                        3
                    } else if hit_rect(mx, my, r_can) {
                        4
                    } else {
                        0
                    };
                    if (1..=4).contains(&armed_id) {
                        focused_id = armed_id;
                    }
                    need_draw = true;
                }
                Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                    let armed = std::mem::replace(&mut armed_id, 0);
                    let (mx, my) = (br.event_x as i32, br.event_y as i32);
                    let rel = if remaining_conflicts > 1 && hit_rect(mx, my, chk_r) {
                        5
                    } else if hit_rect(mx, my, r_rep) {
                        1
                    } else if hit_rect(mx, my, r_skip) {
                        2
                    } else if hit_rect(mx, my, r_keep) {
                        3
                    } else if hit_rect(mx, my, r_can) {
                        4
                    } else {
                        0
                    };
                    if armed != 0 && armed == rel {
                        match armed {
                            5 => {
                                apply_all = !apply_all;
                                need_draw = true;
                            }
                            1 => {
                                drop(dlg);
                                repaint_parent();
                                return Some((fs_ops::ConflictAction::Replace, apply_all));
                            }
                            2 => {
                                drop(dlg);
                                repaint_parent();
                                return Some((fs_ops::ConflictAction::Skip, apply_all));
                            }
                            3 => {
                                drop(dlg);
                                repaint_parent();
                                return Some((fs_ops::ConflictAction::KeepBoth, apply_all));
                            }
                            4 => {
                                drop(dlg);
                                repaint_parent();
                                return None;
                            }
                            _ => {}
                        }
                    } else if armed != 0 {
                        need_draw = true;
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let shift = (u16::from(kp.state) & 1) != 0;
                    if ks == XK_ESCAPE {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if ks == XK_ISO_LEFT_TAB || (ks == XK_TAB && shift) || ks == XK_LEFT {
                        focused_id = if focused_id <= 1 { 4 } else { focused_id - 1 };
                        need_draw = true;
                    } else if ks == XK_TAB || ks == XK_RIGHT {
                        focused_id = if focused_id >= 4 { 1 } else { focused_id + 1 };
                        need_draw = true;
                    } else if ks == XK_SPACE && remaining_conflicts > 1 {
                        apply_all = !apply_all;
                        need_draw = true;
                    } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                        drop(dlg);
                        repaint_parent();
                        return match focused_id {
                            1 => Some((fs_ops::ConflictAction::Replace, apply_all)),
                            2 => Some((fs_ops::ConflictAction::Skip, apply_all)),
                            3 => Some((fs_ops::ConflictAction::KeepBoth, apply_all)),
                            _ => None,
                        };
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// Extract All... Modal (Destination Folder + "Show extracted files" checkbox)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_extract_all_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    archive_name: &str,
    default_dest: &Path,
    repaint_parent: &mut dyn FnMut(),
) -> Option<(PathBuf, bool)> {
    let ex_title = if i18n::current_locale() == "en" {
        format!("Extract Compressed Folder — {archive_name}")
    } else {
        format!("{} — {archive_name}", i18n::tr("Extract All"))
    };
    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        &ex_title,
        480,
        196,
        scale,
    ) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut dest_text = default_dest.display().to_string();
    let mut open_when_done = true;
    let mut hover_id: u8 = 0;
    let mut need_draw = true;
    let mut mapped = false;

    let ext_lbl = i18n::tr("Extract");
    let can_lbl = i18n::tr("Cancel");

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let t1 = sp(1, scale).max(1);
        let inp_y = pad + sp(30, scale);
        let inp_h = sp(26, scale);
        let inp_r = (pad, inp_y, w - pad * 2, inp_h);
        let chk_y = inp_y + inp_h + sp(14, scale);
        let chk_r = (pad, chk_y, w - pad * 2, sp(22, scale));
        let ok_w = dyn_btn_w(text, ext_lbl, 92, scale);
        let can_w = dyn_btn_w(text, can_lbl, 92, scale);
        let btn_h = sp(28, scale);
        let btn_y = h - pad - btn_h;
        let r_can = (w - pad - can_w, btn_y, can_w, btn_h);
        let r_ok = (r_can.0 - sp(8, scale) - ok_w, btn_y, ok_w, btn_h);

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("Files will be extracted to this folder:"),
                pad,
                pad,
                w - pad,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            dlg.surf.fill_rect(inp_r.0, inp_r.1, inp_r.2, inp_r.3, pal.field);
            dlg.surf.stroke_rect(inp_r.0, inp_r.1, inp_r.2, inp_r.3, t1, pal.field_focus);
            let disp = text.elide_right(&dest_text, inp_r.2 - sp(14, scale), 12.0, scale, FontRole::UiRegular);
            draw_text_top(
                &mut dlg.surf,
                text,
                &disp,
                inp_r.0 + sp(6, scale),
                inp_r.1 + sp(6, scale),
                inp_r.0 + inp_r.2 - sp(4, scale),
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let lw = text.measure_width(&disp, 12.0, scale, FontRole::UiRegular);
            dlg.surf.fill_rect(inp_r.0 + sp(7, scale) + lw, inp_r.1 + sp(4, scale), t1, inp_r.3 - sp(8, scale), pal.text);

            draw_checkbox(&mut dlg.surf, pal, chk_r.0, chk_r.1 + sp(2, scale), open_when_done, scale);
            draw_text_top(
                &mut dlg.surf,
                text,
                i18n::tr("Show extracted files when complete"),
                chk_r.0 + sp(22, scale),
                chk_r.1 + sp(1, scale),
                w - pad,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );

            draw_button(&mut dlg.surf, text, pal, r_ok.0, r_ok.1, r_ok.2, r_ok.3, ext_lbl, hover_id == 1, true, !dest_text.trim().is_empty(), scale);
            draw_button(&mut dlg.surf, text, pal, r_can.0, r_can.1, r_can.2, r_can.3, can_lbl, hover_id == 2, false, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let mut need_parent = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == dlg.win {
                        dlg.present();
                    } else {
                        need_parent = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return None;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if hit_rect(mx, my, r_ok) {
                        1
                    } else if hit_rect(mx, my, r_can) {
                        2
                    } else {
                        0
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if hit_rect(mx, my, chk_r) {
                        open_when_done = !open_when_done;
                        need_draw = true;
                    } else if hit_rect(mx, my, r_ok) && !dest_text.trim().is_empty() {
                        let out = PathBuf::from(dest_text.trim());
                        drop(dlg);
                        repaint_parent();
                        return Some((out, open_when_done));
                    } else if hit_rect(mx, my, r_can) {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let mods = u16::from(kp.state);
                    let ctrl = (mods & 4) != 0;
                    if ks == XK_ESCAPE {
                        drop(dlg);
                        repaint_parent();
                        return None;
                    } else if ks == XK_RETURN && !dest_text.trim().is_empty() {
                        let out = PathBuf::from(dest_text.trim());
                        drop(dlg);
                        repaint_parent();
                        return Some((out, open_when_done));
                    } else if ks == XK_BACKSPACE {
                        dest_text.pop();
                        need_draw = true;
                    } else if !ctrl {
                        if let Some(ch) = crate::typed_char(conn, kp.detail, mods) {
                            dest_text.push(ch);
                            need_draw = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// File Operation Error Notice Modal
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_error_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    title: &str,
    heading: &str,
    errors: &[String],
    repaint_parent: &mut dyn FnMut(),
) {
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, title, 460, 236, scale) else {
        return;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut hover_ok = false;
    let mut need_draw = true;
    let mut mapped = false;

    let ok_lbl = i18n::tr("OK");
    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let btn_w = dyn_btn_w(text, ok_lbl, 86, scale);
        let btn_h = sp(28, scale);
        let ok_r = (w - pad - btn_w, h - pad - btn_h, btn_w, btn_h);

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            let mut y = pad;
            let he = text.elide_right(heading, w - pad * 2, 13.0, scale, FontRole::UiBold);
            draw_text_top(&mut dlg.surf, text, &he, pad, y, w - pad, 13.0, scale, FontRole::UiBold, pal.text);
            y += sp(28, scale);
            for line in errors.iter().take(6) {
                let le = text.elide_right(line, w - pad * 2, 11.5, scale, FontRole::UiRegular);
                draw_text_top(&mut dlg.surf, text, &le, pad, y, w - pad, 11.5, scale, FontRole::UiRegular, pal.dim);
                y += sp(20, scale);
            }
            if errors.len() > 6 {
                let more = if i18n::current_locale() == "en" {
                    format!("...and {} more error(s)", errors.len() - 6)
                } else {
                    format!("+{} ({})", errors.len() - 6, i18n::tr("Error"))
                };
                draw_text_top(&mut dlg.surf, text, &more, pad, y, w - pad, 11.0, scale, FontRole::UiRegular, pal.note);
            }
            draw_button(&mut dlg.surf, text, pal, ok_r.0, ok_r.1, ok_r.2, ok_r.3, ok_lbl, hover_ok, true, true, scale);
            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let mut need_parent = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == dlg.win {
                        dlg.present();
                    } else {
                        need_parent = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let h2 = hit_rect(m.event_x as i32, m.event_y as i32, ok_r);
                    if h2 != hover_ok {
                        hover_ok = h2;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    if hit_rect(bp.event_x as i32, bp.event_y as i32, ok_r) {
                        drop(dlg);
                        repaint_parent();
                        return;
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE || ks == XK_RETURN {
                        drop(dlg);
                        repaint_parent();
                        return;
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Choice returned by [`show_exe_installer_dialog`] for `.exe` / `.msi` files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExeInstallerChoice {
    SearchAppInstaller,
    OpenWith,
    Cancel,
}

fn wrap_dialog_lines(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    max_lines: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    for para in s.split('\n') {
        if out.len() >= max_lines {
            break;
        }
        if para.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if !cur.is_empty() && text.measure_width(&cand, logical_px, scale, role) > max_w {
                out.push(cur);
                if out.len() >= max_lines {
                    cur = String::new();
                    break;
                }
                cur = word.to_string();
            } else {
                cur = cand;
            }
        }
        if !cur.is_empty() && out.len() < max_lines {
            out.push(cur);
        }
    }
    out
}

/// Native helper dialog shown when the user opens a `.exe` or `.msi` installer file.
#[allow(clippy::too_many_arguments)]
pub fn show_exe_installer_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    filename: &str,
    ext: &str,
    search_query: &str,
    repaint_parent: &mut dyn FnMut(),
) -> ExeInstallerChoice {
    if fs_ops::is_automated_session() || nfua_common_rs::paths::in_automation() {
        return ExeInstallerChoice::Cancel;
    }
    let lbl_search = i18n::tr("Search in App Installer");
    let lbl_open_with = i18n::tr("Open with...");
    let lbl_cancel = i18n::tr("Cancel");
    let btn_pad_x = sp(22, scale);
    let w_cancel = (text.measure_width(lbl_cancel, 12.0, scale, FontRole::UiRegular) + btn_pad_x)
        .max(sp(82, scale));
    let w_open = (text.measure_width(lbl_open_with, 12.0, scale, FontRole::UiRegular) + btn_pad_x)
        .max(sp(102, scale));
    let w_search = (text.measure_width(lbl_search, 12.0, scale, FontRole::UiRegular) + btn_pad_x)
        .max(sp(168, scale));
    let req_log_w = ((sp(36, scale) + w_cancel + w_open + w_search + sp(16, scale)) as f32
        / scale.max(1.0))
    .ceil() as i32;

    let Ok(mut dlg) = ModalWin::open(
        conn,
        screen_num,
        parent,
        i18n::tr("Executable file"),
        req_log_w.max(520),
        236,
        scale,
    ) else {
        return ExeInstallerChoice::Cancel;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut hover_idx: Option<usize> = None;
    let mut focus_idx: usize = 0; // 0 = Search in App Installer, 1 = Open with..., 2 = Cancel
    let mut need_draw = true;
    let mut mapped = false;

    let ext_dot = if ext.is_empty() {
        ".exe".to_string()
    } else {
        format!(".{}", ext.to_ascii_lowercase())
    };
    let is_en = i18n::current_locale() == "en";
    let heading = if is_en {
        format!("{filename} is a PC installer ({ext_dot})")
    } else {
        format!("{filename} ({ext_dot}) — {}", i18n::tr("Executable file"))
    };
    let body = if is_en {
        format!(
            "{filename} is a PC executable ({ext_dot}) rather than a native Linux app.\n\n\
             Check App Installer for a native Linux version first, or run it via Steam Proton or WinBoat."
        )
    } else {
        format!(
            "{} ({ext_dot})\n\n{}: {lbl_search} / {lbl_open_with}",
            i18n::tr("Executable file"),
            i18n::tr("App Installer")
        )
    };
    let hint = if search_query.trim().is_empty() {
        None
    } else {
        Some(format!("{}: {}", i18n::tr("App Installer"), search_query.trim()))
    };

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(18, scale);
        let gap = sp(8, scale);
        let btn_h = sp(28, scale);
        let btn_y = h - pad - btn_h;

        let r_cancel = (w - pad - w_cancel, btn_y, w_cancel, btn_h);
        let r_open = (r_cancel.0 - gap - w_open, btn_y, w_open, btn_h);
        let r_search = (r_open.0 - gap - w_search, btn_y, w_search, btn_h);
        let btns = [r_search, r_open, r_cancel];

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            let mut y = pad;
            let he = text.elide_right(&heading, w - pad * 2, 13.0, scale, FontRole::UiBold);
            draw_text_top(&mut dlg.surf, text, &he, pad, y, w - pad, 13.0, scale, FontRole::UiBold, pal.text);
            y += sp(28, scale);

            let lines = wrap_dialog_lines(text, &body, w - pad * 2, 11.5, scale, FontRole::UiRegular, 6);
            for line in lines {
                if line.is_empty() {
                    y += sp(8, scale);
                } else {
                    draw_text_top(&mut dlg.surf, text, &line, pad, y, w - pad, 11.5, scale, FontRole::UiRegular, pal.dim);
                    y += sp(19, scale);
                }
            }

            if let Some(ref hs) = hint {
                y += sp(4, scale);
                let he2 = text.elide_right(hs, w - pad * 2, 11.0, scale, FontRole::UiRegular);
                draw_text_top(&mut dlg.surf, text, &he2, pad, y, w - pad, 11.0, scale, FontRole::UiRegular, pal.note);
            }

            let rule_h = sp(1, scale).max(1);
            dlg.surf.fill_rect(pad, btn_y - sp(12, scale), w - pad * 2, rule_h, pal.border);

            draw_button(
                &mut dlg.surf,
                text,
                pal,
                r_search.0,
                r_search.1,
                r_search.2,
                r_search.3,
                lbl_search,
                hover_idx == Some(0),
                focus_idx == 0,
                true,
                scale,
            );
            draw_button(
                &mut dlg.surf,
                text,
                pal,
                r_open.0,
                r_open.1,
                r_open.2,
                r_open.3,
                lbl_open_with,
                hover_idx == Some(1),
                focus_idx == 1,
                true,
                scale,
            );
            draw_button(
                &mut dlg.surf,
                text,
                pal,
                r_cancel.0,
                r_cancel.1,
                r_cancel.2,
                r_cancel.3,
                lbl_cancel,
                hover_idx == Some(2),
                focus_idx == 2,
                true,
                scale,
            );

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let choice_for = |idx: usize| match idx {
            0 => ExeInstallerChoice::SearchAppInstaller,
            1 => ExeInstallerChoice::OpenWith,
            _ => ExeInstallerChoice::Cancel,
        };

        let mut need_parent = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == dlg.win {
                        dlg.present();
                    } else {
                        need_parent = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    drop(dlg);
                    repaint_parent();
                    return ExeInstallerChoice::Cancel;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = btns.iter().position(|&r| hit_rect(mx, my, r));
                    if nh != hover_idx {
                        hover_idx = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if let Some(idx) = btns.iter().position(|&r| hit_rect(mx, my, r)) {
                        drop(dlg);
                        repaint_parent();
                        return choice_for(idx);
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        drop(dlg);
                        repaint_parent();
                        return ExeInstallerChoice::Cancel;
                    } else if ks == XK_RETURN {
                        drop(dlg);
                        repaint_parent();
                        return choice_for(focus_idx);
                    } else if ks == XK_TAB || ks == XK_RIGHT {
                        focus_idx = (focus_idx + 1) % 3;
                        need_draw = true;
                    } else if ks == XK_LEFT {
                        focus_idx = (focus_idx + 2) % 3;
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_window_follows_its_settings_file() {
        let p = std::env::temp_dir().join(format!("nfua-copydialog-{}.json", std::process::id()));
        let _ = fs::remove_file(&p);
        let defaults = CopyDialogPrefs { more_details: true, classic: false };
        assert_eq!(CopyDialogPrefs::load_from(&p), defaults);
        fs::write(&p, r#"{"more_details": false, "classic": true, "parallel": false}"#).unwrap();
        assert_eq!(
            CopyDialogPrefs::load_from(&p),
            CopyDialogPrefs { more_details: false, classic: true }
        );
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn closing_dialog_never_steals_focus_from_another_window() {
        assert!(modal_focus_should_return(0x40, 0x40));
        assert!(modal_focus_should_return(0, 0x40));
        assert!(!modal_focus_should_return(1, 0x40), "PointerRoot stays");
        assert!(!modal_focus_should_return(0x99, 0x40), "another window keeps the focus");
    }

    #[test]
    fn text_fields_accept_ukrainian() {
        let mut buf = String::from("/tmp/");
        for ch in "Звіт її".chars() {
            assert!(edit_text_key(&mut buf, Some(ch), 0, false, false));
        }
        assert_eq!(buf, "/tmp/Звіт її");
        assert!(!edit_text_key(&mut buf, Some('x'), 0, true, false), "Ctrl+key types nothing");
        assert!(edit_text_key(&mut buf, None, XK_BACKSPACE, false, false));
        assert_eq!(buf, "/tmp/Звіт ї");
    }

    #[test]
    fn copy_progress_smooth_curve_and_vector_controls_render() {
        assert_eq!(sample_speed_smooth(&[], 0.5), 0.0);
        assert_eq!(sample_speed_smooth(&[100.0], 0.5), 100.0);
        // Cosine interpolation between 100 and 200 hits endpoints and exact midpoint 150
        assert!((sample_speed_smooth(&[100.0, 200.0], 0.0) - 100.0).abs() < 1e-6);
        assert!((sample_speed_smooth(&[100.0, 200.0], 0.5) - 150.0).abs() < 1e-6);
        assert!((sample_speed_smooth(&[100.0, 200.0], 1.0) - 200.0).abs() < 1e-6);

        let pal = ExplorerPalette::for_mode(false, "#0078d7");
        let mut surf = ShmSurface::new_offscreen(240, 120);
        surf.clear(pal.dialog);
        let mut text = TextEngine::new(None).unwrap();
        draw_copy_icon_btn(&mut surf, &pal, (10, 10, 60, 60), 0, false, 2.0);
        draw_copy_icon_btn(&mut surf, &pal, (80, 10, 60, 60), 1, true, 2.0);
        draw_copy_icon_btn(&mut surf, &pal, (150, 10, 60, 60), 2, true, 2.0);
        draw_copy_details_toggle(&mut surf, &mut text, &pal, (10, 76, 200, 40), true, false, 2.0);
        draw_copy_details_toggle(&mut surf, &mut text, &pal, (10, 76, 200, 40), false, true, 2.0);
        // Verify vector glyphs painted non-background pixels inside Cancel hover button
        let idx = ((40 * 240 + 180) * 4) as usize;
        let pix = surf.pixels();
        assert_ne!((pix[idx + 2], pix[idx + 1], pix[idx]), pal.dialog);
    }

    #[test]
    fn explorer_arranger_placement_clamps_to_workarea_at_100_and_200_scale() {
        // 100% scale on 1920x1080 with 40px bottom taskbar
        let wa_100 = x11::Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let (x1, y1, w1, h1) = compute_arranger_placement(wa_100, None, 520, 536, 1.0);
        assert_eq!((w1, h1), (520, 536));
        assert!(x1 >= wa_100.x && y1 >= wa_100.y);
        assert!(x1 + w1 as i32 + 16 <= wa_100.x + wa_100.width);
        assert!(y1 + h1 as i32 + 36 <= wa_100.y + wa_100.height);

        // 200% HiDPI on 4K 3840x2160 with 80px bottom taskbar, centered over parent
        let wa_200 = x11::Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2080,
        };
        let parent_200 = Some((400, 200, 2000, 1400));
        let (x2, y2, w2, h2) = compute_arranger_placement(wa_200, parent_200, 520, 536, 2.0);
        assert_eq!((w2, h2), (1040, 1072));
        assert!(x2 >= wa_200.x && y2 >= wa_200.y);
        assert!(x2 + w2 as i32 + 32 <= wa_200.x + wa_200.width);
        assert!(y2 + h2 as i32 + 72 <= wa_200.y + wa_200.height);

        // Parent near top-left / negative coordinates must still clamp strictly inside workarea
        let parent_offscreen = Some((-500, -300, 400, 400));
        let (xo, yo, wo, ho) = compute_arranger_placement(wa_200, parent_offscreen, 520, 536, 2.0);
        assert_eq!((xo, yo), (0, 0));
        assert!(xo + wo as i32 + 32 <= wa_200.width);
        assert!(yo + ho as i32 + 72 <= wa_200.height);

        // Tight viewport at 200% (900x800 < 1040x1072): shrinks cleanly & never clips taskbar
        let wa_tight = x11::Rect {
            x: 0,
            y: 0,
            width: 900,
            height: 800,
        };
        let (xt, yt, wt, ht) = compute_arranger_placement(wa_tight, None, 520, 536, 2.0);
        assert!(xt >= 0 && yt >= 0);
        assert!(xt + wt as i32 + 32 <= wa_tight.width);
        assert!(yt + ht as i32 + 72 <= wa_tight.height);

        // Left-docked taskbar workarea at 200%
        let wa_left = x11::Rect {
            x: 80,
            y: 0,
            width: 3760,
            height: 2160,
        };
        let (xl, yl, wl, hl) = compute_arranger_placement(wa_left, Some((0, 0, 100, 100)), 520, 536, 2.0);
        assert!(xl >= wa_left.x);
        assert!(yl >= wa_left.y);
        assert!(xl + wl as i32 + 32 <= wa_left.x + wa_left.width);
        assert!(yl + hl as i32 + 72 <= wa_left.y + wa_left.height);

        // Post-map WM drift clamp snaps negative / off-right coordinates back inside workarea
        let (cx, cy, _, _) = clamp_arranger_outer_to_workarea(wa_200, -64, -40, 1040, 1072, 32, 72);
        assert_eq!((cx, cy), (0, 0));
        let (rx, ry, _, _) = clamp_arranger_outer_to_workarea(wa_100, 5000, 5000, 520, 536, 16, 36);
        assert_eq!(rx, 1920 - 520 - 16);
        assert_eq!(ry, 1040 - 536 - 36);
    }

    #[test]
    fn explorer_arranger_reorder_and_outcome_keep_default_order_empty_when_only_hiding() {
        let defaults = vec!["Open".to_string(), "Cut".to_string(), "Copy".to_string(), "Delete".to_string()];
        let mut rows: Vec<(String, bool)> = defaults.iter().map(|k| (k.clone(), k != "Cut")).collect();

        // Hiding only: order stays empty so default order + separators remain untouched
        let hide_only = build_arranger_outcome(&rows, &defaults, false);
        assert!(hide_only.order.is_empty());
        assert_eq!(hide_only.hidden, vec!["Cut".to_string()]);
        assert!(!hide_only.reset_default);

        // Dragging row 3 ("Delete") to top (slot 0)
        assert_eq!(reorder_arranger_row(&mut rows, 3, 0), Some(0));
        let moved = build_arranger_outcome(&rows, &defaults, false);
        assert_eq!(moved.order, vec!["Delete", "Open", "Cut", "Copy"]);
        assert_eq!(moved.hidden, vec!["Cut".to_string()]);

        // Reset default clears order & hidden
        let reset = build_arranger_outcome(&rows, &defaults, true);
        assert!(reset.reset_default);
        assert!(reset.order.is_empty());
        assert!(reset.hidden.is_empty());
    }

    #[test]
    fn modern_storage_donut_tiers_and_aa_ring() {
        // Blue (< 85%), amber (>= 85%), coral-red (>= 93%)
        let blue = storage_gauge_colors(false, 0.17);
        assert_eq!(blue.used_start, (0x20, 0xA0, 0xF0));
        assert_eq!(blue.used_end, (0x00, 0x78, 0xD7));

        let amber = storage_gauge_colors(false, 0.85);
        assert_eq!(amber.used_swatch, (0xF5, 0x9E, 0x0B));

        let red = storage_gauge_colors(true, 0.93);
        assert_eq!(red.used_swatch, (0xE8, 0x11, 0x23));

        // Track adapts cleanly between dark and light themes
        assert!(storage_gauge_colors(false, 0.5).track.0 < 0x60);
        assert!(storage_gauge_colors(true, 0.5).track.0 > 0xC0);

        // Render donut onto an offscreen surface and verify AA edges, clear hole, and zero #000000 border
        let mut surf = ShmSurface::new_offscreen(240, 240);
        let bg = (0x2B, 0x2B, 0x2B);
        surf.fill_rect(0, 0, 240, 240, bg);
        draw_modern_storage_donut(&mut surf, 120, 120, 75.0, 100.0, 0.35, &blue);
        let pix = surf.pixels();
        // Center hole must remain untouched dialog background
        let c_idx = ((120 * 240 + 120) * 4) as usize;
        assert_eq!((pix[c_idx + 2], pix[c_idx + 1], pix[c_idx]), bg);
        // Must have vibrant blue used-arc pixels, recessed track pixels, and intermediate AA edge pixels
        let mut blue_px = 0usize;
        let mut pure_black_px = 0usize;
        for chunk in pix.as_chunks::<4>().0 {
            let (b, g, r) = (chunk[0], chunk[1], chunk[2]);
            if b > 180 && r < 60 {
                blue_px += 1;
            }
            if r == 0 && g == 0 && b == 0 {
                pure_black_px += 1;
            }
        }
        assert!(blue_px > 500, "expected vibrant blue arc pixels, got {blue_px}");
        assert_eq!(pure_black_px, 0, "modern donut must not draw harsh #000000 outlines");
    }

    #[test]
    fn properties_dialog_uses_blocking_poll_when_idle() {
        assert_eq!(properties_poll_timeout_ms(false), -1, "idle properties dialog must block with timeout=-1");
        assert!(properties_poll_timeout_ms(true) > 0, "active async job must use bounded poll timeout");

        // Verify poll_fd_blocking wakes immediately on readable fd with timeout=-1 and times out cleanly when empty.
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (rfd, wfd) = (fds[0], fds[1]);
        assert_eq!(poll_fd_blocking(rfd, 5), 0, "empty pipe must time out with 0");
        let b = [1u8];
        assert_eq!(unsafe { libc::write(wfd, b.as_ptr().cast(), 1) }, 1);
        assert_eq!(poll_fd_blocking(rfd, -1), 1, "timeout=-1 must wake immediately when fd is readable");
        unsafe {
            libc::close(rfd);
            libc::close(wfd);
        }
    }
}
