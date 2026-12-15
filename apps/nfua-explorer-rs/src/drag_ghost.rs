//! Floating override-redirect drag ghost popup & file-drag state for NFUA File Explorer.
//!
//! Renders a crisp, compositor-off-safe 24-bit TrueColor card containing the dragged item's
//! icon + filename (single item) or accent count pill (`"3 items"`), following
//! `(root_x + 14, root_y + 14)` across windows while `XdndSource` negotiates with the
//! Taskbar (hover-to-raise) and external `XdndAware` apps.

use std::path::PathBuf;

use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::shm_surface::{self, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, ClipOrdering, ConfigureWindowAux, ConnectionExt, EventMask, MapState, PropMode,
    StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::icons::ExplorerIcons;
use crate::render::sp;
use crate::status_info;
use crate::theme_pal::ExplorerPalette;

/// Armed or active pointer drag originating from a File Explorer item row/tile.
#[derive(Debug, Clone)]
pub struct PendingFileDrag {
    /// Entry index that received `ButtonPress`.
    pub pressed_idx: usize,
    /// If `true`, collapse multi-selection to `pressed_idx` on `ButtonRelease` when drag never started.
    pub collapse_on_release: bool,
    /// If `true`, trigger slow-click inline rename on `ButtonRelease` when drag never started.
    pub rename_on_release: bool,
    /// Window-local pointer origin at `ButtonPress`.
    pub start_mx: i32,
    pub start_my: i32,
    /// Real filesystem paths carried by this drag.
    pub paths: Vec<PathBuf>,
    /// Primary item display name & icon metadata for the floating drag ghost card.
    pub primary_name: String,
    pub primary_icon: String,
    pub primary_is_image: bool,
    pub primary_path: PathBuf,
    /// Becomes `true` once pointer movement crosses the drag threshold.
    pub active: bool,
    /// Dragged out of an archive: (archive, folder inside it, members). The members are staged as
    /// real files off-thread when the drag starts, and `paths` then points at the staged copies.
    pub archive_src: Option<(PathBuf, String, Vec<String>)>,
    /// `archive_src` is currently being extracted asynchronously off the pointer-grab thread.
    pub staging: bool,
    /// `archive_src` has been staged into `paths`.
    pub staged: bool,
}

/// Visual drag-action hint pill displayed on the floating drag ghost card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragActionHint {
    None,
    Copy,
    Move,
    Pin,
    Trash,
}

impl DragActionHint {
    fn label(self) -> Option<&'static str> {
        let is_en = nfua_common_rs::i18n::active_locale() == "en";
        match self {
            Self::None => None,
            Self::Copy => Some(if is_en { "+ Copy" } else { "+ Копіювати" }),
            Self::Move => Some(if is_en { "\u{2192} Move" } else { "\u{2192} Перемістити" }),
            Self::Pin => Some(if is_en { "+ Pin" } else { "+ Закріпити" }),
            Self::Trash => Some(if is_en { "Recycle Bin" } else { "Кошик" }),
        }
    }
}

/// Override-redirect X11 popup card following the pointer during file drag-and-drop.
pub struct FileDragGhost {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    w: i32,
    h: i32,
    depth: u8,
    /// Last on-screen origin sent to the X server (skip redundant `ConfigureWindow`s).
    pos: Option<(i32, i32)>,
    /// Last action hint rendered on the ghost card.
    hint: DragActionHint,
}

/// Pointer offset of the ghost card's top-left corner.
pub const GHOST_OFFSET: i32 = 14;

/// Top-left of a `w`x`h` ghost following the pointer at `(rx, ry)`, kept fully on a
/// `scr_w`x`scr_h` screen. Flips left/above the cursor near the right/bottom edges so the
/// ghost card never clamps directly underneath the pointer and obscures the drop point.
pub fn ghost_origin(rx: i32, ry: i32, w: i32, h: i32, scr_w: i32, scr_h: i32) -> (i32, i32) {
    let mut x = rx + GHOST_OFFSET;
    let mut y = ry + GHOST_OFFSET;
    if x + w > scr_w {
        x = rx - GHOST_OFFSET - w;
    }
    if y + h > scr_h {
        y = ry - GHOST_OFFSET - h;
    }
    (
        x.clamp(0, (scr_w - w).max(0)),
        y.clamp(0, (scr_h - h).max(0)),
    )
}

impl FileDragGhost {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            w: 0,
            h: 0,
            depth: 0,
            pos: None,
            hint: DragActionHint::None,
        }
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    /// Update the Copy / Move / Pin / Trash indicator on an already-mapped ghost card.
    /// No-op when `hint` matches the currently displayed badge.
    #[allow(clippy::too_many_arguments)]
    pub fn update_hint(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        text: &mut TextEngine,
        icons: &mut ExplorerIcons,
        pal: &ExplorerPalette,
        drag: &PendingFileDrag,
        hint: DragActionHint,
        rx: i32,
        ry: i32,
        scale: f32,
    ) {
        if self.win.is_none() || self.hint == hint {
            return;
        }
        self.show_with_hint(conn, screen_num, depth, text, icons, pal, drag, hint, rx, ry, scale);
    }

    /// Render and map the floating drag ghost at `(rx + 14, ry + 14)`, returning its X11 `Window`.
    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        text: &mut TextEngine,
        icons: &mut ExplorerIcons,
        pal: &ExplorerPalette,
        drag: &PendingFileDrag,
        rx: i32,
        ry: i32,
        scale: f32,
    ) -> Option<Window> {
        self.show_with_hint(
            conn,
            screen_num,
            depth,
            text,
            icons,
            pal,
            drag,
            DragActionHint::None,
            rx,
            ry,
            scale,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn show_with_hint(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        text: &mut TextEngine,
        icons: &mut ExplorerIcons,
        pal: &ExplorerPalette,
        drag: &PendingFileDrag,
        hint: DragActionHint,
        rx: i32,
        ry: i32,
        scale: f32,
    ) -> Option<Window> {
        self.hint = hint;
        let count = drag.paths.len().max(1);
        let pad_x = sp(8, scale).max(6);
        let gap = sp(7, scale).max(5);
        let ico_px = sp(24, scale).max(16) as u32;
        let h = sp(36, scale).max(28);

        let icon: Option<IconPixmap> = if drag.primary_is_image {
            icons
                .load_thumb(&drag.primary_path, ico_px)
                .or_else(|| icons.load(&drag.primary_icon, ico_px))
        } else {
            icons.load(&drag.primary_icon, ico_px)
        }
        .or_else(|| icons.load("folder", ico_px));

        let label_font = 11.5_f32;
        let pill_font = 11.0_f32;
        let badge_font = 10.0_f32;
        let pill_pad_x = sp(8, scale).max(6);
        let pill_h = sp(22, scale).max(18);
        let badge_pad_x = sp(6, scale).max(4);
        let badge_h = sp(20, scale).max(16);
        let badge_lbl = hint.label();
        let badge_w = badge_lbl
            .map(|lbl| text.measure_width(lbl, badge_font, scale, FontRole::UiBold) + badge_pad_x * 2)
            .unwrap_or(0);
        let badge_extra = if badge_w > 0 { gap + badge_w } else { 0 };

        let (w, pill_text, pill_w, single_label) = if count > 1 {
            let pt = status_info::format_count_for(&nfua_common_rs::i18n::active_locale(), count);
            let tw = text.measure_width(&pt, pill_font, scale, FontRole::UiBold);
            let pw = tw + pill_pad_x * 2;
            let total_w = (pad_x + ico_px as i32 + gap + pw + badge_extra + pad_x)
                .clamp(sp(96, scale), sp(340, scale));
            (total_w, pt, pw, String::new())
        } else {
            let max_label_w = sp(190, scale);
            let elided = text.elide_right(
                &drag.primary_name,
                max_label_w,
                label_font,
                scale,
                FontRole::UiRegular,
            );
            let lw = text.measure_width(&elided, label_font, scale, FontRole::UiRegular);
            let total_w = (pad_x + ico_px as i32 + gap + lw + badge_extra + pad_x + sp(2, scale))
                .clamp(sp(96, scale), sp(360, scale));
            (total_w, String::new(), 0, elided)
        };

        let scr = &conn.setup().roots[screen_num];
        let (x, y) = ghost_origin(
            rx,
            ry,
            w,
            h,
            i32::from(scr.width_in_pixels),
            i32::from(scr.height_in_pixels),
        );
        self.w = w;
        self.h = h;
        self.depth = depth;
        self.pos = Some((x, y));

        if self.win.is_none() {
            let Ok((win, gc)) = shm_surface::create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                // Repaint from the backbuffer if anything ever uncovers the card.
                EventMask::EXPOSURE,
            ) else {
                return None;
            };
            // Mark as EWMH DnD popup and make 100% click-through via empty SK::INPUT shape
            // so X11 pointer hit-testing and XdndSource::find_xdnd_target_rec always pass through.
            if let (Ok(Ok(wm_type)), Ok(Ok(dnd_type))) = (
                conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE").map(|c| c.reply()),
                conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DND").map(|c| c.reply()),
            ) {
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    win,
                    wm_type.atom,
                    AtomEnum::ATOM,
                    &[dnd_type.atom],
                );
            }
            let _ = shape::rectangles(
                conn,
                SO::SET,
                SK::INPUT,
                ClipOrdering::UNSORTED,
                win,
                0,
                0,
                &[],
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        if let Some(ref mut surf) = self.surf {
            surf.ensure_size(conn, w as u32, h as u32);
            surf.clear(pal.dialog);
            let border_t = sp(1, scale).max(1);
            surf.stroke_rect(0, 0, w, h, border_t, pal.accent);

            if let Some(ref ic) = icon {
                let ix = pad_x + ((ico_px as i32 - ic.w as i32) / 2);
                let iy = (h - ic.h as i32) / 2;
                surf.blit_icon(ix, iy, ic);
            }

            let content_x = pad_x + ico_px as i32 + gap;
            let clip_x = (w - pad_x - badge_extra).max(content_x);
            if count > 1 {
                let py = (h - pill_h) / 2;
                let clamped_pw = pill_w.min((clip_x - content_x).max(1));
                surf.fill_rect(content_x, py, clamped_pw, pill_h, pal.accent);
                let baseline = text.optical_baseline_y(py, pill_h, pill_font, scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    content_x + pill_pad_x,
                    baseline,
                    content_x + clamped_pw - sp(2, scale),
                    &pill_text,
                    pill_font,
                    scale,
                    FontRole::UiBold,
                    pal.on_accent,
                );
            } else {
                let baseline = text.optical_baseline_y(0, h, label_font, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    content_x,
                    baseline,
                    clip_x,
                    &single_label,
                    label_font,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }

            if let Some(lbl) = badge_lbl {
                let bx = (w - pad_x - badge_w).max(content_x);
                let by = (h - badge_h) / 2;
                let (bg_col, fg_col) = match hint {
                    DragActionHint::Copy | DragActionHint::Pin => (pal.accent, pal.on_accent),
                    DragActionHint::Trash => (pal.close_hover, (0xff, 0xff, 0xff)),
                    _ => (pal.button_hover, pal.text),
                };
                surf.fill_rect(bx, by, badge_w, badge_h, bg_col);
                surf.stroke_rect(bx, by, badge_w, badge_h, border_t, pal.border);
                let baseline = text.optical_baseline_y(by, badge_h, badge_font, scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    bx + badge_pad_x,
                    baseline,
                    bx + badge_w - sp(2, scale),
                    lbl,
                    badge_font,
                    scale,
                    FontRole::UiBold,
                    fg_col,
                );
            }
        }

        if let Some((win, gc)) = self.win {
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(x)
                    .y(y)
                    .width(w as u32)
                    .height(h as u32)
                    .stack_mode(StackMode::ABOVE),
            );
            let _ = conn.map_window(win);
            if let Some(ref surf) = self.surf {
                let _ = surf.present(conn, win, gc, depth);
            }
            let _ = conn.flush();
            return Some(win);
        }
        None
    }

    /// Move the floating drag ghost to `(rx + 14, ry + 14)` and keep it above all windows.
    /// Returns `false` (and sends nothing) when the ghost is hidden or already there.
    pub fn move_to(&mut self, conn: &RustConnection, screen_num: usize, rx: i32, ry: i32) -> bool {
        let Some((win, _)) = self.win else { return false };
        let scr = &conn.setup().roots[screen_num];
        let (x, y) = ghost_origin(
            rx,
            ry,
            self.w,
            self.h,
            i32::from(scr.width_in_pixels),
            i32::from(scr.height_in_pixels),
        );
        if self.pos == Some((x, y)) {
            return false;
        }
        self.pos = Some((x, y));
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .stack_mode(StackMode::ABOVE),
        );
        let _ = conn.flush();
        true
    }

    /// Answer an `Expose` on the ghost window by re-blitting its backbuffer.
    pub fn repaint(&self, conn: &RustConnection) {
        if let (Some((win, gc)), Some(surf)) = (self.win, self.surf.as_ref()) {
            let _ = surf.present(conn, win, gc, self.depth);
            let _ = conn.flush();
        }
    }

    /// Unmap, destroy, and release SHM memory for the floating drag ghost immediately.
    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
        }
        self.w = 0;
        self.h = 0;
        self.pos = None;
        self.hint = DragActionHint::None;
    }
}

/// Returns `true` when `self_win` (or its WM reparent frame) is the topmost viewable
/// `InputOutput` window under root coordinates `(rx, ry)`, ignoring `ghost_win`.
///
/// Correctly returns `false` both when the pointer is outside Explorer's bounds AND when
/// an external app (e.g. raised by hovering the NFUA Taskbar) is stacked above Explorer.
pub fn topmost_is_self(
    conn: &RustConnection,
    root: Window,
    self_win: Window,
    ghost_win: Option<Window>,
    rx: i32,
    ry: i32,
) -> bool {
    let mut toplevel = self_win;
    for _ in 0..8 {
        let Ok(Ok(tree)) = conn.query_tree(toplevel).map(|c| c.reply()) else {
            break;
        };
        if tree.parent == root || tree.parent == 0 {
            break;
        }
        toplevel = tree.parent;
    }

    let Ok(Ok(root_tree)) = conn.query_tree(root).map(|c| c.reply()) else {
        return false;
    };

    // Pipeline every attribute/geometry request first, then collect the replies: one
    // round-trip of latency instead of two per stacked window on every pointer sample.
    let cookies: Vec<_> = root_tree
        .children
        .iter()
        .rev()
        .filter(|&&child| Some(child) != ghost_win)
        .map(|&child| {
            (
                child,
                conn.get_window_attributes(child).ok(),
                conn.get_geometry(child).ok(),
            )
        })
        .collect();
    let mut stack = Vec::with_capacity(cookies.len());
    for (child, attrs, geom) in cookies {
        let attrs = attrs.and_then(|c| c.reply().ok());
        let geom = geom.and_then(|c| c.reply().ok());
        let (Some(attrs), Some(geom)) = (attrs, geom) else {
            continue;
        };
        stack.push(StackedWindow {
            id: child,
            shown: attrs.map_state == MapState::VIEWABLE && attrs.class != WindowClass::INPUT_ONLY,
            x: i32::from(geom.x),
            y: i32::from(geom.y),
            w: i32::from(geom.width),
            h: i32::from(geom.height),
        });
    }
    topmost_at(&stack, rx, ry) == Some(toplevel)
}

/// A root child as seen by [`topmost_at`].
#[derive(Debug, Clone, Copy)]
pub struct StackedWindow {
    pub id: Window,
    /// Viewable `InputOutput` window.
    pub shown: bool,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// The first shown window containing `(rx, ry)` in a top-to-bottom stack.
pub fn topmost_at(stack: &[StackedWindow], rx: i32, ry: i32) -> Option<Window> {
    stack
        .iter()
        .find(|c| c.shown && rx >= c.x && rx < c.x + c.w && ry >= c.y && ry < c.y + c.h)
        .map(|c| c.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ghost_origin_follows_pointer_with_offset() {
        assert_eq!(ghost_origin(100, 200, 120, 36, 1920, 1080), (114, 214));
    }

    #[test]
    fn ghost_origin_stays_fully_on_screen() {
        // Bottom-right corner: card flips left & above pointer, stays fully on screen,
        // and NEVER places the pointer inside the ghost rect!
        let (x, y) = ghost_origin(1919, 1079, 120, 36, 1920, 1080);
        assert_eq!((x, y), (1919 - GHOST_OFFSET - 120, 1079 - GHOST_OFFSET - 36));
        assert!(x >= 0 && y >= 0 && x + 120 <= 1920 && y + 36 <= 1080);
        let ptr_inside = 1919 >= x && 1919 < x + 120 && 1079 >= y && 1079 < y + 36;
        assert!(!ptr_inside, "pointer must never be occluded by ghost card at corner");

        // Near right edge only: flips horizontally left while staying below cursor.
        let (rx, ry) = ghost_origin(1880, 400, 120, 36, 1920, 1080);
        assert_eq!((rx, ry), (1880 - GHOST_OFFSET - 120, 400 + GHOST_OFFSET));
        assert!(1880 < rx || 1880 >= rx + 120);

        // Near bottom edge only: flips vertically above while staying right of cursor.
        let (bx, by) = ghost_origin(500, 1060, 120, 36, 1920, 1080);
        assert_eq!((bx, by), (500 + GHOST_OFFSET, 1060 - GHOST_OFFSET - 36));
        assert!(1060 < by || 1060 >= by + 36);

        // Off-screen negative pointer (multi-head edge) clamps to 0.
        assert_eq!(ghost_origin(-500, -500, 120, 36, 1920, 1080), (0, 0));
        // Card bigger than the screen never yields a negative origin.
        assert_eq!(ghost_origin(10, 10, 4000, 4000, 1920, 1080), (0, 0));
    }

    #[test]
    fn hidden_ghost_reports_no_window() {
        let g = FileDragGhost::new();
        assert!(g.window().is_none());
        assert_eq!((g.w, g.h, g.pos), (0, 0, None));
    }

    fn sw(id: Window, shown: bool, x: i32, y: i32, w: i32, h: i32) -> StackedWindow {
        StackedWindow { id, shown, x, y, w, h }
    }

    #[test]
    fn topmost_at_picks_highest_shown_window() {
        let stack = [
            sw(3, false, 0, 0, 500, 500), // unmapped / input-only: skipped
            sw(2, true, 100, 100, 200, 200),
            sw(1, true, 0, 0, 1000, 1000),
        ];
        assert_eq!(topmost_at(&stack, 150, 150), Some(2));
        assert_eq!(topmost_at(&stack, 50, 50), Some(1));
        // Right/bottom edges are exclusive.
        assert_eq!(topmost_at(&stack, 300, 150), Some(1));
        assert_eq!(topmost_at(&stack, 1000, 10), None);
    }
}
