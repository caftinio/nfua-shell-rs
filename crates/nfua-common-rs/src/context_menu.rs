//! Shared native X11 override-redirect right-click Context Menu widget for NFUA OS Rust apps.
//!
//! Features:
//! - `< 1 ms` open on MIT-SHM 24-bit TrueColor popup window; drops SHM + calls `trim_heap()` on close.
//! - Dark / Light theme + accent matching `~/.config/nfua/shell/theme.json`, 200% HiDPI FreeType text.
//! - Real PNG/SVG icons via `IconLoader`, separators, check/radio marks, shortcuts, and nested `▸` submenus.
//! - Keyboard navigation (`Up`/`Down`/`Right`/`Left`/`Enter`/`Esc`) + hover + click-outside dismiss.
//! - Compile-time leak-proof RAII `KeyboardGrabGuard` + `PointerGrabGuard` (NEVER leaks X11 grabs!).

use std::fs;
use std::io::BufWriter;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt, EventMask, StackMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::glass::{self, GlassConfig};
use crate::icon_loader::{blit_rgba_to_bgra, IconLoader};
use crate::modern_ui::{self, ModernTokens};
use crate::monitor_scale;
use crate::shm_surface::{
    self, create_popup_window, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_UP,
};
use crate::text::{FontRole, TextEngine};
use crate::theme::{self, ThemeMode, ThemeTarget};
use crate::window_geom;
use crate::x11::{KeyboardGrabGuard, PointerGrabGuard};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuMark {
    None,
    Check,
    Radio,
}

#[derive(Debug, Clone)]
pub enum MenuItem {
    Action {
        id: String,
        label: String,
        shortcut: Option<String>,
        icon: Option<String>,
        mark: MenuMark,
        enabled: bool,
        danger: bool,
    },
    Separator,
    Submenu {
        label: String,
        icon: Option<String>,
        items: Vec<MenuItem>,
    },
}

impl MenuItem {
    pub fn action(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self::Action {
            id: id.into(),
            label: label.into(),
            shortcut: None,
            icon: None,
            mark: MenuMark::None,
            enabled: true,
            danger: false,
        }
    }

    pub fn with_shortcut(mut self, sc: impl Into<String>) -> Self {
        if let Self::Action { shortcut, .. } = &mut self {
            *shortcut = Some(sc.into());
        }
        self
    }

    pub fn with_icon(mut self, ic: impl Into<String>) -> Self {
        match &mut self {
            Self::Action { icon, .. } | Self::Submenu { icon, .. } => *icon = Some(ic.into()),
            _ => {}
        }
        self
    }

    pub fn with_mark(mut self, m: MenuMark) -> Self {
        if let Self::Action { mark, .. } = &mut self {
            *mark = m;
        }
        self
    }

    pub fn with_danger(mut self) -> Self {
        if let Self::Action { danger, .. } = &mut self {
            *danger = true;
        }
        self
    }

    pub fn with_enabled(mut self, en: bool) -> Self {
        if let Self::Action { enabled, .. } = &mut self {
            *enabled = en;
        }
        self
    }

    pub fn submenu(label: impl Into<String>, items: Vec<MenuItem>) -> Self {
        Self::Submenu {
            label: label.into(),
            icon: None,
            items,
        }
    }

    pub fn is_selectable(&self) -> bool {
        match self {
            Self::Action { enabled, .. } => *enabled,
            Self::Submenu { .. } => true,
            Self::Separator => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MenuGeometry {
    pub width: u32,
    pub height: u32,
    pub row_rects: Vec<(i32, i32)>, // (y, h) per item
}

pub fn measure_menu(items: &[MenuItem], text: &mut TextEngine, scale: f32) -> MenuGeometry {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pad_y = s(5);
    let row_h = s(26);
    let sep_h = s(9);
    let min_w = s(220);
    let max_w = s(520);

    let mut widest = min_w;
    let mut y = pad_y;
    let mut row_rects = Vec::with_capacity(items.len());
    for it in items {
        match it {
            MenuItem::Separator => {
                row_rects.push((y, sep_h));
                y += sep_h;
            }
            MenuItem::Action {
                label, shortcut, ..
            } => {
                let lw = text.measure_width(label, 12.5, scale, FontRole::UiRegular);
                let sw = shortcut
                    .as_deref()
                    .map(|sc| text.measure_width(sc, 11.0, scale, FontRole::UiRegular) + s(24))
                    .unwrap_or(0);
                widest = widest.max((s(42) + lw + sw + s(22)).min(max_w));
                row_rects.push((y, row_h));
                y += row_h;
            }
            MenuItem::Submenu { label, .. } => {
                let lw = text.measure_width(label, 12.5, scale, FontRole::UiRegular);
                widest = widest.max((s(42) + lw + s(34)).min(max_w));
                row_rects.push((y, row_h));
                y += row_h;
            }
        }
    }
    MenuGeometry {
        width: widest.max(1) as u32,
        height: (y + pad_y).max(1) as u32,
        row_rects,
    }
}

fn draw_checkmark(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: (u8, u8, u8)) {
    let s = |v: f32| (v * scale).round() as i32;
    let t = s(1.15).max(1);
    let leg1 = s(3.0).max(2);
    let leg2 = s(6.5).max(4);
    let vx = cx;
    let vy = cy + s(2.5);
    for i in 0..=leg1 {
        surf.fill_rect(vx - i, vy - i, t, t, col);
    }
    for i in 0..=leg2 {
        surf.fill_rect(vx + i, vy - i, t, t, col);
    }
}

fn draw_right_tri(surf: &mut ShmSurface, rx: i32, cy: i32, scale: f32, col: (u8, u8, u8)) {
    let half = (3.5 * scale).round() as i32;
    for d in 0..=half {
        let h = (half - d) * 2 + 1;
        surf.fill_rect(rx + d, cy - (half - d), 1, h.max(1), col);
    }
}

/// Render a menu into an existing `ShmSurface` (used both by live popup and deterministic screenshots).
pub fn render_menu_into(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    geom: &MenuGeometry,
    hovered: Option<usize>,
    scale: f32,
) {
    render_menu_into_themed(surf, text, icons, items, geom, hovered, scale, None);
}

/// Pre-rendered uncomposited glass card backdrop for a popup menu (including optional outer
/// Gaussian shadow pad). Cached once before `map_window` so hover repaints are `<0.05 ms`.
#[derive(Debug, Clone)]
pub struct MenuGlassBackdrop {
    pub width: u32,
    pub height: u32,
    pub card_ox: i32,
    pub card_oy: i32,
    pub bgra: Vec<u8>,
}

/// Build a cached [`MenuGlassBackdrop`] from a pre-captured root backdrop.
#[allow(clippy::too_many_arguments)]
pub fn build_menu_glass_backdrop(
    cap: &glass::BackdropCapture,
    card_ox: i32,
    card_oy: i32,
    geom: &MenuGeometry,
    scale: f32,
    light_override: Option<bool>,
    glass_cfg: GlassConfig,
) -> Option<MenuGlassBackdrop> {
    if !glass_cfg.glass_enabled || cap.width == 0 || cap.height == 0 {
        return None;
    }
    let th = theme::current_theme();
    let light = light_override.unwrap_or(th.shell_mode == ThemeMode::Light);
    let modern = theme::ui_style().is_modern();
    let corner_r = glass::popup_corner_radius(modern, geom.width as i32, geom.height as i32, scale);
    let mut tmp = ShmSurface::new_offscreen(cap.width, cap.height);
    if !glass::render_glass_backdrop_into(
        &mut tmp,
        &cap.bgra,
        cap.width,
        cap.height,
        card_ox,
        card_oy,
        geom.width as i32,
        geom.height as i32,
        corner_r,
        scale,
        light,
        glass_cfg.glass_strength,
    ) {
        return None;
    }
    Some(MenuGlassBackdrop {
        width: cap.width,
        height: cap.height,
        card_ox,
        card_oy,
        bgra: tmp.pixels().to_vec(),
    })
}

/// Render a menu with explicit Light/Dark override (`Some(true)` = Light, `Some(false)` = Dark).
#[allow(clippy::too_many_arguments)]
pub fn render_menu_into_themed(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    geom: &MenuGeometry,
    hovered: Option<usize>,
    scale: f32,
    light_override: Option<bool>,
) {
    render_menu_into_glass(surf, text, icons, items, geom, hovered, scale, light_override, None);
}

/// Render a menu into `surf`, optionally compositing over a pre-rendered [`MenuGlassBackdrop`].
#[allow(clippy::too_many_arguments)]
pub fn render_menu_into_glass(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    geom: &MenuGeometry,
    hovered: Option<usize>,
    scale: f32,
    light_override: Option<bool>,
    glass_bg: Option<&MenuGlassBackdrop>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let th = theme::current_theme();
    let light = light_override.unwrap_or(th.shell_mode == ThemeMode::Light);
    let modern = theme::ui_style().is_modern();
    let tok = ModernTokens::from_mode_accent(light, &th.accent);

    let (ox, oy, pw, ph, use_glass) = match glass_bg {
        Some(gb) if gb.width == surf.width() && gb.height == surf.height() => {
            let need = (gb.width as usize) * (gb.height as usize) * 4;
            if gb.bgra.len() >= need {
                surf.pixels_mut()[..need].copy_from_slice(&gb.bgra[..need]);
                (gb.card_ox, gb.card_oy, geom.width as i32, geom.height as i32, true)
            } else {
                (0, 0, surf.width() as i32, surf.height() as i32, false)
            }
        }
        _ => (0, 0, surf.width() as i32, surf.height() as i32, false),
    };

    let bg = if modern {
        tok.card
    } else if light {
        (242, 242, 242)
    } else {
        (43, 43, 43)
    };
    let border = if modern {
        tok.border_strong
    } else if light {
        (204, 204, 204)
    } else {
        (83, 83, 83)
    };
    let sep = if modern {
        tok.border
    } else if light {
        (215, 215, 215)
    } else {
        (68, 68, 68)
    };
    let hover_bg = if modern {
        tok.accent_soft
    } else if light {
        (204, 232, 255)
    } else {
        (65, 65, 65)
    };
    let fg = if use_glass {
        if light { (14, 16, 20) } else { (255, 255, 255) }
    } else if modern {
        tok.text
    } else if light {
        (0, 0, 0)
    } else {
        (255, 255, 255)
    };
    let dim = if use_glass {
        if light { (72, 78, 90) } else { (194, 202, 216) }
    } else if modern {
        tok.muted
    } else if light {
        (110, 110, 110)
    } else {
        (152, 152, 152)
    };
    let danger_col = if use_glass {
        if light { (196, 36, 44) } else { (255, 110, 110) }
    } else if modern {
        tok.danger
    } else {
        (232, 72, 72)
    };

    if !use_glass {
        surf.clear(bg);
        if modern {
            let r = ModernTokens::radius_px(tok.r_window, pw, ph, scale);
            modern_ui::fill_rounded_rect(surf, 0, 0, pw, ph, r, bg);
            modern_ui::stroke_rounded_rect(surf, 0, 0, pw, ph, r, s(1).max(1), border);
        } else {
            surf.stroke_rect(0, 0, pw, ph, s(1).max(1), border);
        }
    }
    let _ = ThemeTarget::Shell;

    let ico_sz = s(16);
    let sw_u = surf.width();
    let sh_u = surf.height();

    for (idx, (it, &(ry0, rh))) in items.iter().zip(geom.row_rects.iter()).enumerate() {
        let ry = oy + ry0;
        match it {
            MenuItem::Separator => {
                let inset = if modern || use_glass { s(10) } else { s(2) };
                if use_glass {
                    let scol = if light { (20, 26, 36, 34) } else { (255, 255, 255, 42) };
                    glass::blend_rect_rgba(surf, ox + inset, ry + rh / 2, pw - inset * 2, s(1).max(1), scol);
                } else {
                    surf.fill_rect(ox + inset, ry + rh / 2, pw - inset * 2, s(1).max(1), sep);
                }
            }
            MenuItem::Action {
                label,
                shortcut,
                icon,
                mark,
                enabled,
                danger,
                ..
            } => {
                let is_hov = hovered == Some(idx) && *enabled;
                if is_hov {
                    if use_glass {
                        let hx = ox + if modern { s(5) } else { s(3) };
                        let hw = (pw - if modern { s(10) } else { s(6) }).max(1);
                        let hh = (rh - s(2)).max(1);
                        let hcol = glass::glass_hover_pill_rgba(light, tok.accent);
                        let hr = if modern {
                            ModernTokens::radius_px(8, hw, hh, scale)
                        } else {
                            0
                        };
                        glass::blend_rounded_rect_rgba(surf, hx, ry + s(1), hw, hh, hr, hcol);
                    } else if modern {
                        let hx = ox + s(5);
                        let hw = (pw - s(10)).max(1);
                        let hr = ModernTokens::radius_px(8, hw, rh - s(2), scale);
                        modern_ui::fill_rounded_rect(surf, hx, ry + s(1), hw, rh - s(2), hr, hover_bg);
                    } else {
                        surf.fill_rect(ox + s(2), ry + s(1), pw - s(4), rh - s(2), hover_bg);
                    }
                }
                let col = if !*enabled {
                    dim
                } else if *danger {
                    danger_col
                } else {
                    fg
                };

                match mark {
                    MenuMark::Check => {
                        draw_checkmark(surf, ox + s(14), ry + rh / 2, scale, col);
                    }
                    MenuMark::Radio => {
                        let r = s(3).max(2);
                        surf.fill_rect(ox + s(14) - r / 2, ry + rh / 2 - r / 2, r + 1, r + 1, col);
                    }
                    MenuMark::None => {
                        if let Some(ic) = icon.as_deref() {
                            if let Some(pix) = icons.load(ic, ico_sz as u32) {
                                blit_rgba_to_bgra(
                                    surf.pixels_mut(),
                                    sw_u,
                                    sh_u,
                                    ox + s(10),
                                    ry + (rh - ico_sz) / 2,
                                    pix,
                                );
                            }
                        }
                    }
                }

                let (a, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
                let sc_w = shortcut
                    .as_deref()
                    .map(|sc| text.measure_width(sc, 11.0, scale, FontRole::UiRegular))
                    .unwrap_or(0);
                let max_x = if sc_w > 0 {
                    ox + pw - s(14) - sc_w - s(16)
                } else {
                    ox + pw - s(14)
                };
                let el = text.elide_right(label, (max_x - (ox + s(32))).max(24), 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    ox + s(32),
                    ry + (rh - lh) / 2 + a,
                    max_x,
                    &el,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    col,
                );

                if let Some(sc) = shortcut.as_deref() {
                    let (sa, _, slh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        ox + pw - s(14) - sc_w,
                        ry + (rh - slh) / 2 + sa,
                        ox + pw - s(8),
                        sc,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        dim,
                    );
                }
            }
            MenuItem::Submenu { label, icon, .. } => {
                let is_hov = hovered == Some(idx);
                if is_hov {
                    if use_glass {
                        let hx = ox + if modern { s(5) } else { s(3) };
                        let hw = (pw - if modern { s(10) } else { s(6) }).max(1);
                        let hh = (rh - s(2)).max(1);
                        let hcol = glass::glass_hover_pill_rgba(light, tok.accent);
                        let hr = if modern {
                            ModernTokens::radius_px(8, hw, hh, scale)
                        } else {
                            0
                        };
                        glass::blend_rounded_rect_rgba(surf, hx, ry + s(1), hw, hh, hr, hcol);
                    } else if modern {
                        let hx = ox + s(5);
                        let hw = (pw - s(10)).max(1);
                        let hr = ModernTokens::radius_px(8, hw, rh - s(2), scale);
                        modern_ui::fill_rounded_rect(surf, hx, ry + s(1), hw, rh - s(2), hr, hover_bg);
                    } else {
                        surf.fill_rect(ox + s(2), ry + s(1), pw - s(4), rh - s(2), hover_bg);
                    }
                }
                if let Some(ic) = icon.as_deref() {
                    if let Some(pix) = icons.load(ic, ico_sz as u32) {
                        blit_rgba_to_bgra(
                            surf.pixels_mut(),
                            sw_u,
                            sh_u,
                            ox + s(10),
                            ry + (rh - ico_sz) / 2,
                            pix,
                        );
                    }
                }
                let (a, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
                let el = text.elide_right(label, (pw - s(60)).max(24), 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    ox + s(32),
                    ry + (rh - lh) / 2 + a,
                    ox + pw - s(24),
                    &el,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    fg,
                );
                draw_right_tri(surf, ox + pw - s(14), ry + rh / 2, scale, fg);
            }
        }
    }
}

/// Save a rendered menu snapshot directly to a PNG file (for deterministic showcase & tests).
#[allow(clippy::too_many_arguments)]
pub fn save_menu_png_themed(
    conn: &RustConnection,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    hovered: Option<usize>,
    scale: f32,
    light_override: Option<bool>,
    path: &Path,
) -> Result<(), String> {
    let geom = measure_menu(items, text, scale);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, geom.width, geom.height);
    render_menu_into_themed(&mut surf, text, icons, items, &geom, hovered, scale, light_override);
    let file = fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(BufWriter::new(file), geom.width, geom.height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let src = surf.pixels();
    let mut rgba = vec![0u8; (geom.width as usize) * (geom.height as usize) * 4];
    for (s, d) in src.as_chunks::<4>().0.iter().zip(rgba.as_chunks_mut::<4>().0.iter_mut()) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
    }
    let res = writer.write_image_data(&rgba).map_err(|e| e.to_string());
    surf.release(conn);
    res
}

pub fn save_menu_png(
    conn: &RustConnection,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    hovered: Option<usize>,
    scale: f32,
    path: &Path,
) -> Result<(), String> {
    save_menu_png_themed(conn, text, icons, items, hovered, scale, None, path)
}

struct PopupMenuGuard<'a> {
    conn: &'a RustConnection,
    win: Window,
    gc: u32,
    surf: ShmSurface,
    glass_bg: Option<MenuGlassBackdrop>,
}

impl Drop for PopupMenuGuard<'_> {
    fn drop(&mut self) {
        let _ = self.conn.unmap_window(self.win);
        self.surf.release(self.conn);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.sync();
    }
}

/// `true` when `ev` is the release of `button` (the trailing half of a click).
pub fn is_release_of(ev: &Event, button: u8) -> bool {
    matches!(ev, Event::ButtonRelease(r) if r.detail == button)
}

/// What the pointer is over inside an open menu (main popup or submenu), for [`MenuClickState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuHit {
    /// Outside both the main popup and the open submenu.
    Outside,
    /// An enabled `Action` row: the only kind of row a click can activate.
    Action,
    /// A `Submenu` row (opens on press / hover, never activates).
    Submenu,
    /// A separator, a disabled row, or padding inside a popup.
    Inert,
}

/// What the modal menu loop must do after a pointer button event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuClickStep {
    /// Keep the menu open.
    Stay,
    /// Activate the row under the pointer (only ever returned for [`MenuHit::Action`]).
    Activate,
    /// Close the menu without a choice.
    Dismiss,
}

/// Button1..Button5 bits of an X event `state` (a mouse button is held down).
const BUTTONS_HELD_MASK: u16 = 0x1f00;

/// A release this soon after the menu opened, with no press on a row, is the release of the
/// click that opened the menu (menubar title / right-click): it never activates or closes it.
/// Long enough to cover a normal right-click's press-to-release time even when the menu maps
/// under the pointer (a menu opened upward from a bottom taskbar).
pub const MENU_OPEN_RELEASE_GUARD: Duration = Duration::from_millis(160);

/// Logical px the held pointer must travel from where the menu opened before a press-drag
/// counts as a deliberate drag onto a row (hand jitter during a click never does).
pub const MENU_DRAG_THRESHOLD: i32 = 10;

/// Strict Mouse-Down → Mouse-Up activation for popup menus:
/// * a press (`on_press`) on an enabled `Action` row arms that button; the row activates ONLY on
///   the release (`on_release`) of that same button while the pointer is still over an enabled row
///   (dragging off and releasing cancels with no action);
/// * the release of the click that opened the menu (even if held and dragged onto a row such as
///   `Open`) NEVER activates a row or closes the menu — an item always requires its own fresh
///   Mouse-Down → Mouse-Up click after the menu opens;
/// * a press outside the menu dismisses at once.
#[derive(Debug, Clone, Default)]
pub struct MenuClickState {
    armed_button: Option<u8>,
}

impl MenuClickState {
    pub fn new() -> Self {
        Self::default()
    }

    /// A menu that opened with the pointer at root (`rx`, `ry`), on a display at `scale`.
    pub fn opened_at(_rx: i32, _ry: i32, _scale: f32) -> Self {
        Self::default()
    }

    /// The button armed by a press on a row, if any.
    pub fn armed_button(&self) -> Option<u8> {
        self.armed_button
    }

    /// Pointer motion while the menu is open (hover never arms an unpressed item).
    pub fn on_motion(&mut self, _hit: MenuHit, _buttons_held: bool, _pos: (i32, i32), _since_open: Duration) {}

    pub fn on_press(&mut self, button: u8, hit: MenuHit) -> MenuClickStep {
        match hit {
            MenuHit::Outside => {
                self.armed_button = None;
                MenuClickStep::Dismiss
            }
            MenuHit::Action => {
                self.armed_button = Some(button);
                MenuClickStep::Stay
            }
            MenuHit::Submenu | MenuHit::Inert => {
                self.armed_button = None;
                MenuClickStep::Stay
            }
        }
    }

    /// `since_open` = time since the menu was mapped.
    pub fn on_release(&mut self, button: u8, hit: MenuHit, _since_open: Duration) -> MenuClickStep {
        let Some(armed) = self.armed_button else {
            // Unarmed release (trailing half of the click that opened the menu, even after dragging):
            // NEVER activates an item or closes the menu!
            return MenuClickStep::Stay;
        };
        if armed != button {
            return MenuClickStep::Stay;
        }
        self.armed_button = None;
        match hit {
            MenuHit::Action => MenuClickStep::Activate,
            MenuHit::Outside => MenuClickStep::Dismiss,
            MenuHit::Submenu | MenuHit::Inert => MenuClickStep::Stay,
        }
    }
}

fn menu_row_at(y: i32, g: &MenuGeometry) -> Option<usize> {
    g.row_rects.iter().position(|&(ry, rh)| y >= ry && y < ry + rh)
}

/// The open submenu as seen by [`classify_menu_point`]: (items, geometry, x, y).
type SubView<'s> = Option<(&'s [MenuItem], &'s MenuGeometry, i32, i32)>;

/// Classify root point (`rx`, `ry`) against the main popup at (`mx`, `my`) and the open
/// submenu. Returns the hit kind, the action id (for [`MenuHit::Action`]) and the main-menu
/// row index (when the point is on a main-menu row).
fn classify_menu_point(
    items: &[MenuItem],
    geom: &MenuGeometry,
    mx: i32,
    my: i32,
    sub: SubView<'_>,
    rx: i32,
    ry: i32,
) -> (MenuHit, Option<String>, Option<usize>) {
    if let Some((sitems, sgeom, sx, sy)) = sub {
        if rx >= sx && rx < sx + sgeom.width as i32 && ry >= sy && ry < sy + sgeom.height as i32 {
            return match menu_row_at(ry - sy, sgeom).map(|i| &sitems[i]) {
                Some(MenuItem::Action { id, enabled: true, .. }) => (MenuHit::Action, Some(id.clone()), None),
                _ => (MenuHit::Inert, None, None),
            };
        }
    }
    if rx >= mx && rx < mx + geom.width as i32 && ry >= my && ry < my + geom.height as i32 {
        return match menu_row_at(ry - my, geom) {
            Some(i) => match &items[i] {
                MenuItem::Action { id, enabled: true, .. } => (MenuHit::Action, Some(id.clone()), Some(i)),
                MenuItem::Submenu { .. } => (MenuHit::Submenu, None, Some(i)),
                _ => (MenuHit::Inert, None, Some(i)),
            },
            None => (MenuHit::Inert, None, None),
        };
    }
    (MenuHit::Outside, None, None)
}

fn defer_if_non_menu(
    ev: &Event,
    popup_win: Window,
    sub_win: Option<Window>,
    allow_expose: bool,
    deferred: &mut Vec<Event>,
) {
    const MAX_DEFERRED: usize = 256;
    if deferred.len() >= MAX_DEFERRED {
        return;
    }
    let is_menu = |w: Window| w == popup_win || sub_win == Some(w);
    let keep = match ev {
        Event::Expose(e) => allow_expose && !is_menu(e.window),
        Event::ClientMessage(e) => !is_menu(e.window),
        Event::PropertyNotify(e) => !is_menu(e.window),
        Event::ConfigureNotify(e) => !is_menu(e.event) && !is_menu(e.window),
        Event::MapNotify(e) => !is_menu(e.event) && !is_menu(e.window),
        Event::UnmapNotify(e) => !is_menu(e.event) && !is_menu(e.window),
        Event::DestroyNotify(e) => !is_menu(e.event) && !is_menu(e.window),
        Event::SelectionRequest(_) | Event::SelectionClear(_) => true,
        _ => false,
    };
    if keep {
        deferred.push(ev.clone());
    }
}

fn replay_deferred_events(conn: &RustConnection, deferred: Vec<Event>) {
    if deferred.is_empty() {
        return;
    }
    for ev in deferred {
        match ev {
            Event::Expose(e) => {
                let _ = conn.send_event(false, e.window, EventMask::EXPOSURE, e);
            }
            Event::ClientMessage(e) => {
                let _ = conn.send_event(false, e.window, EventMask::NO_EVENT, e);
            }
            Event::PropertyNotify(e) => {
                let _ = conn.send_event(false, e.window, EventMask::PROPERTY_CHANGE, e);
            }
            Event::ConfigureNotify(e) => {
                let _ = conn.send_event(false, e.event, EventMask::STRUCTURE_NOTIFY, e);
            }
            Event::MapNotify(e) => {
                let _ = conn.send_event(false, e.event, EventMask::STRUCTURE_NOTIFY, e);
            }
            Event::UnmapNotify(e) => {
                let _ = conn.send_event(false, e.event, EventMask::STRUCTURE_NOTIFY, e);
            }
            Event::DestroyNotify(e) => {
                let _ = conn.send_event(false, e.event, EventMask::STRUCTURE_NOTIFY, e);
            }
            Event::SelectionRequest(e) => {
                let _ = conn.send_event(false, e.owner, EventMask::NO_EVENT, e);
            }
            Event::SelectionClear(e) => {
                let _ = conn.send_event(false, e.owner, EventMask::NO_EVENT, e);
            }
            _ => {}
        }
    }
    let _ = conn.flush();
}

/// Drain events until the `ButtonRelease` of `button` arrives (or `timeout` passes), while the
/// caller still holds its pointer grab. Returns `true` if the release was swallowed.
/// Call right before ungrabbing / unmapping a popup that closed on a `ButtonPress`.
pub fn swallow_button_release(conn: &RustConnection, button: u8, timeout: Duration) -> bool {
    swallow_button_release_collecting(conn, button, timeout, None, None)
}

fn swallow_button_release_collecting(
    conn: &RustConnection,
    button: u8,
    timeout: Duration,
    mut deferred: Option<(Window, &mut Vec<Event>)>,
    sub_win: Option<Window>,
) -> bool {
    let deadline = Instant::now() + timeout;
    let fd = conn.stream().as_raw_fd();
    loop {
        if crate::lockwatch::has_live_lock_marker() {
            return false;
        }
        match conn.poll_for_event() {
            Ok(Some(ev)) => {
                if is_release_of(&ev, button) {
                    return true;
                }
                if let Some((popup_win, ref mut q)) = deferred {
                    defer_if_non_menu(&ev, popup_win, sub_win, true, q);
                }
            }
            Ok(None) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return false;
                }
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                unsafe {
                    libc::poll(&mut pfd, 1, (left.as_millis() as i32).clamp(1, 50));
                }
            }
            Err(_) => return false,
        }
    }
}

/// Show a modal X11 override-redirect context menu at root `(root_x, root_y)` with RAII grab
/// guards (unconditionally ungrabbed on Esc, click-outside, selection, timeout, or Drop!).
/// Returns `Some(action_id)` if an item was chosen, `None` if dismissed.
#[allow(clippy::too_many_arguments)]
pub fn show_context_menu(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
) -> Option<String> {
    show_context_menu_with_expose(conn, screen_num, text, icons, items, root_x, root_y, scale, max_wait, None, None)
}

#[allow(clippy::too_many_arguments)]
pub fn show_context_menu_themed(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
    light_override: Option<bool>,
) -> Option<String> {
    show_context_menu_with_expose(
        conn,
        screen_num,
        text,
        icons,
        items,
        root_x,
        root_y,
        scale,
        max_wait,
        light_override,
        None,
    )
}

/// Outcome of a top-level menubar dropdown (supports seamless horizontal flyover across headers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuOutcome {
    Picked(String),
    SwitchMenu(usize),
    Closed,
}

/// Host callback event delivered while a modal popup menu is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupHostEvent {
    /// Host window received Expose, a child submenu closed, or the popup closed; re-present surface.
    Expose,
    /// Periodic timer tick (100 ms by default, or the interval given to
    /// [`show_popup_with_tick_interval`]) while the popup is open so live host UI keeps updating.
    Tick,
}

/// Callback invoked by popup menu loops on host expose or periodic tick.
pub type PopupHostCallback<'a> = &'a mut dyn FnMut(PopupHostEvent, &mut TextEngine, &mut IconLoader);

type SubPopupState<'a> = (PopupMenuGuard<'a>, usize, Vec<MenuItem>, MenuGeometry, i32, i32, Option<usize>);

/// Modal X11 override-redirect context menu with explicit Light/Dark override AND an optional
/// `on_host_expose` callback so uncomposited X11 host windows immediately re-present their
/// backing surface whenever a submenu is closed/switched (zero ghost/stacked submenus!).
#[allow(clippy::too_many_arguments)]
pub fn show_context_menu_with_expose(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
    light_override: Option<bool>,
    on_host_expose: Option<&mut dyn FnMut()>,
) -> Option<String> {
    match show_menubar_menu_with_expose(
        conn,
        screen_num,
        text,
        icons,
        items,
        root_x,
        root_y,
        scale,
        max_wait,
        light_override,
        on_host_expose,
        &[],
        usize::MAX,
    ) {
        MenuOutcome::Picked(id) => Some(id),
        _ => None,
    }
}

/// Modal X11 override-redirect context menu that periodically invokes `on_host_event` with
/// `PopupHostEvent::Tick` (~100 ms via `poll(2)`) so live host UI (e.g. Task Manager graphs)
/// keeps updating smoothly while the menu stays open, plus `PopupHostEvent::Expose` on expose/close.
#[allow(clippy::too_many_arguments)]
pub fn show_popup_with_tick(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
    light_override: Option<bool>,
    on_host_event: Option<PopupHostCallback<'_>>,
) -> Option<String> {
    match show_menubar_menu_with_tick(
        conn,
        screen_num,
        text,
        icons,
        items,
        root_x,
        root_y,
        scale,
        max_wait,
        light_override,
        on_host_event,
        &[],
        usize::MAX,
    ) {
        MenuOutcome::Picked(id) => Some(id),
        _ => None,
    }
}

/// Default period of `PopupHostEvent::Tick` callbacks.
pub const POPUP_TICK_DEFAULT: Duration = Duration::from_millis(100);
/// Longest single `ppoll(2)` wait of the popup loop (bounds `max_wait` checks).
const POPUP_MAX_POLL: Duration = Duration::from_millis(100);
/// Shortest tick period (1 kHz): a garbage refresh rate never makes a popup spin faster.
pub const POPUP_MIN_TICK: Duration = Duration::from_millis(1);

/// When the modal popup loop delivers `PopupHostEvent::Tick` and how long it may sleep in `ppoll(2)`.
#[derive(Debug, Clone, Copy)]
pub struct PopupTicker {
    interval: Option<Duration>,
    /// Scheduled time of the last tick (advanced by whole intervals, so ticks do not drift).
    last: Instant,
}

impl PopupTicker {
    /// `interval`: tick period (clamped to [`POPUP_MIN_TICK`] ..= 1 s), `None` for no ticks at all.
    pub fn new(interval: Option<Duration>, now: Instant) -> Self {
        let interval = interval.map(|d| d.clamp(POPUP_MIN_TICK, Duration::from_secs(1)));
        Self { interval, last: now }
    }

    pub fn interval(&self) -> Option<Duration> {
        self.interval
    }

    /// `ppoll(2)` timeout at `now` (nanosecond exact): until the next tick (at most 100 ms), never
    /// past `deadline`. Zero means a tick (or the deadline) is already due.
    pub fn wait(&self, now: Instant, deadline: Option<Instant>) -> Duration {
        let mut wait = POPUP_MAX_POLL;
        if let Some(iv) = self.interval {
            wait = wait.min(iv.saturating_sub(now.saturating_duration_since(self.last)));
        }
        if let Some(d) = deadline {
            wait = wait.min(d.saturating_duration_since(now));
        }
        wait
    }

    /// Calls `on_tick` once when a tick is due at `now`. Returns whether it fired. The next tick
    /// is scheduled one interval after this one was due (not after `now`), so late wake-ups do
    /// not stretch the rate; after a stall of over two intervals it restarts from `now`.
    pub fn fire_if_due(&mut self, now: Instant, on_tick: impl FnOnce()) -> bool {
        match self.interval {
            Some(iv) if now.saturating_duration_since(self.last) >= iv => {
                self.last = if now.saturating_duration_since(self.last) > iv.saturating_mul(2) {
                    now
                } else {
                    self.last + iv
                };
                on_tick();
                true
            }
            _ => false,
        }
    }
}

/// Sleeps in `ppoll(2)` on `fd` until it is readable or the ticker's timeout passes, then fires
/// a due tick. Returns whether `fd` became readable.
pub fn poll_fd_then_tick(fd: i32, ticker: &mut PopupTicker, deadline: Option<Instant>, on_tick: impl FnOnce()) -> bool {
    let wait = ticker.wait(Instant::now(), deadline);
    let mut readable = false;
    if !wait.is_zero() {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let n = crate::display_hz::ppoll_ns(std::slice::from_mut(&mut pfd), Some(wait)).unwrap_or(0);
        readable = n > 0 && (pfd.revents & libc::POLLIN) != 0;
    }
    ticker.fire_if_due(Instant::now(), on_tick);
    readable
}

/// Modal X11 context menu like [`show_popup_with_tick`], but `on_host_event` gets
/// `PopupHostEvent::Tick` every `tick` (e.g. a live wallpaper's 16-33 ms frame interval) so the
/// host keeps animating behind the open menu at its own frame rate; `None` = no ticks.
#[allow(clippy::too_many_arguments)]
pub fn show_popup_with_tick_interval(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
    light_override: Option<bool>,
    tick: Option<Duration>,
    on_host_event: Option<PopupHostCallback<'_>>,
) -> Option<String> {
    match menubar_menu_loop(
        conn,
        screen_num,
        text,
        icons,
        items,
        root_x,
        root_y,
        scale,
        max_wait,
        light_override,
        on_host_event,
        &[],
        usize::MAX,
        tick,
    ) {
        MenuOutcome::Picked(id) => Some(id),
        _ => None,
    }
}

/// Modal menubar dropdown that also returns `MenuOutcome::SwitchMenu(idx)` immediately when
/// the mouse flies over another top-level menubar rect in `menubar_rects` (`(root_x, root_y, w, h)`).
#[allow(clippy::too_many_arguments)]
pub fn show_menubar_menu_with_expose(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
    light_override: Option<bool>,
    mut on_host_expose: Option<&mut dyn FnMut()>,
    menubar_rects: &[(i32, i32, i32, i32)],
    current_menu_idx: usize,
) -> MenuOutcome {
    let mut adapter = |ev: PopupHostEvent, _t: &mut TextEngine, _i: &mut IconLoader| {
        if ev == PopupHostEvent::Expose {
            if let Some(cb) = on_host_expose.as_deref_mut() {
                cb();
            }
        }
    };
    show_menubar_menu_with_tick(
        conn,
        screen_num,
        text,
        icons,
        items,
        root_x,
        root_y,
        scale,
        max_wait,
        light_override,
        Some(&mut adapter),
        menubar_rects,
        current_menu_idx,
    )
}

/// Modal menubar dropdown with `poll(2)`-driven periodic `PopupHostEvent::Tick` callbacks (~100 ms)
/// so live host UI keeps updating while menus or submenus are open, while keeping mouse/keyboard
/// interaction responsive at full refresh rate.
#[allow(clippy::too_many_arguments)]
pub fn show_menubar_menu_with_tick(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
    light_override: Option<bool>,
    on_host_event: Option<PopupHostCallback<'_>>,
    menubar_rects: &[(i32, i32, i32, i32)],
    current_menu_idx: usize,
) -> MenuOutcome {
    menubar_menu_loop(
        conn,
        screen_num,
        text,
        icons,
        items,
        root_x,
        root_y,
        scale,
        max_wait,
        light_override,
        on_host_event,
        menubar_rects,
        current_menu_idx,
        Some(POPUP_TICK_DEFAULT),
    )
}

#[allow(clippy::too_many_arguments)]
fn menubar_menu_loop<'a>(
    conn: &'a RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    scale: f32,
    max_wait: Option<Duration>,
    light_override: Option<bool>,
    mut on_host_event: Option<PopupHostCallback<'_>>,
    menubar_rects: &[(i32, i32, i32, i32)],
    current_menu_idx: usize,
    tick: Option<Duration>,
) -> MenuOutcome {
    if items.is_empty() || crate::lockwatch::is_session_locked() {
        return MenuOutcome::Closed;
    }
    let screen = &conn.setup().roots[screen_num];
    let depth = screen.root_depth;
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;
    let pkeys = PhysicalKeys::from_connection(conn);

    // Per-monitor DPI: honor `_NFUA_MONITOR_SCALES` at the anchor monitor when published.
    let scale = monitor_scale::resolve_surface_scale(conn, screen_num, (root_x, root_y), scale);
    let geom = measure_menu(items, text, scale);
    let mx = root_x.min(scr_w - geom.width as i32 - 4).max(2);
    let my = root_y.min(scr_h - geom.height as i32 - 4).max(2);

    let glass_cfg = glass::current_config();
    let glass_allowed = glass::should_refresh_glass(
        glass_cfg.glass_enabled,
        glass::is_fullscreen_active(conn, screen.root),
    );
    let modern_style = theme::ui_style().is_modern();
    let shadow_pad = glass::shadow_pad_px(scale, modern_style, glass_allowed);
    let (wx, wy, win_w, win_h, glass_bg) = if glass_allowed {
        let pr = glass::compute_padded_window_rect(
            mx,
            my,
            geom.width,
            geom.height,
            scr_w,
            scr_h,
            shadow_pad,
        );
        if let Some(cap) = glass::capture_backdrop_before_map(conn, screen_num, pr.win_x, pr.win_y, pr.win_w, pr.win_h) {
            if let Some(gb) = build_menu_glass_backdrop(&cap, pr.card_ox, pr.card_oy, &geom, scale, light_override, glass_cfg) {
                (pr.win_x, pr.win_y, pr.win_w, pr.win_h, Some(gb))
            } else {
                (mx, my, geom.width, geom.height, None)
            }
        } else {
            (mx, my, geom.width, geom.height, None)
        }
    } else {
        (mx, my, geom.width, geom.height, None)
    };

    let Ok((win, gc)) = create_popup_window(
        conn,
        screen_num,
        wx as i16,
        wy as i16,
        win_w as u16,
        win_h as u16,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    ) else {
        return MenuOutcome::Closed;
    };
    let _ = conn.change_window_attributes(win, &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().save_under(1));
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, win_w, win_h);
    let mut popup = PopupMenuGuard {
        conn,
        win,
        gc,
        surf,
        glass_bg,
    };

    let mut hovered: Option<usize> = None;
    render_menu_into_glass(
        &mut popup.surf,
        text,
        icons,
        items,
        &geom,
        hovered,
        scale,
        light_override,
        popup.glass_bg.as_ref(),
    );
    let shape_r = if popup.glass_bg.is_none() && theme::ui_style().is_modern() {
        let tok = ModernTokens::current(ThemeTarget::Shell);
        ModernTokens::radius_px(tok.r_window, geom.width as i32, geom.height as i32, scale)
    } else {
        0
    };
    window_geom::apply_rounded_window_shape(conn, popup.win, win_w, win_h, shape_r);
    let _ = conn.configure_window(
        popup.win,
        &ConfigureWindowAux::new()
            .x(wx)
            .y(wy)
            .width(win_w)
            .height(win_h)
            .stack_mode(StackMode::ABOVE),
    );
    let _ = conn.map_window(popup.win);
    let _ = popup.surf.present(conn, popup.win, popup.gc, depth);
    let _ = conn.sync();

    // Compile-time leak-proof RAII keyboard + pointer grab guards with brief retry
    // to survive right-click release / parent grab handoff races so Esc never goes dead.
    let mut _kbd_grab = None;
    let mut _ptr_grab = None;
    for attempt in 0..15 {
        if crate::lockwatch::has_live_lock_marker() {
            drop(_ptr_grab);
            drop(_kbd_grab);
            drop(popup);
            if let Some(cb) = on_host_event.as_deref_mut() {
                cb(PopupHostEvent::Expose, text, icons);
            }
            shm_surface::trim_heap();
            return MenuOutcome::Closed;
        }
        if _kbd_grab.is_none() {
            _kbd_grab = KeyboardGrabGuard::acquire(conn, popup.win, true).ok().flatten();
        }
        if _ptr_grab.is_none() {
            _ptr_grab = PointerGrabGuard::acquire(
                conn,
                popup.win,
                true,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
            )
            .ok()
            .flatten();
        }
        if _kbd_grab.is_some() && _ptr_grab.is_some() {
            break;
        }
        if attempt < 14 {
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    if _ptr_grab.is_none() {
        drop(_kbd_grab);
        drop(popup);
        if let Some(cb) = on_host_event.as_deref_mut() {
            cb(PopupHostEvent::Expose, text, icons);
        }
        shm_surface::trim_heap();
        return MenuOutcome::Closed;
    }

    let mut deferred_events: Vec<Event> = Vec::new();

    // Strictly at most ONE active child submenu window at any moment:
    // (guard, parent_idx, items, geom, x, y, hovered_idx)
    let mut sub_popup: Option<SubPopupState<'_>> = None;
    let started = Instant::now();
    let mut result: Option<String> = None;
    let mut switch_to: Option<usize> = None;

    let hit_row = |y: i32, g: &MenuGeometry| -> Option<usize> {
        g.row_rects
            .iter()
            .enumerate()
            .find(|(_, &(ry, rh))| y >= ry && y < ry + rh)
            .map(|(i, _)| i)
    };

    let close_sub = |sub: &mut Option<SubPopupState<'a>>,
                     text: &mut TextEngine,
                     icons: &mut IconLoader,
                     host_cb: &mut Option<PopupHostCallback<'_>>| {
        if sub.take().is_some() {
            // PopupMenuGuard::drop already unmapped, destroyed, and conn.sync()'d the old submenu!
            // Immediately repaint the uncomposited host window so zero ghost submenu pixels remain!
            if let Some(cb) = host_cb.as_deref_mut() {
                cb(PopupHostEvent::Expose, text, icons);
            }
        }
    };

    let open_sub = |parent_idx: usize,
                    sub_items: &[MenuItem],
                    init_hov: Option<usize>,
                    sub: &mut Option<SubPopupState<'a>>,
                    text: &mut TextEngine,
                    icons: &mut IconLoader,
                    host_cb: &mut Option<PopupHostCallback<'_>>| {
        if let Some((_, pidx, _, _, _, _, _)) = sub.as_ref() {
            if *pidx == parent_idx {
                return;
            }
        }
        // Unconditionally destroy any previous submenu and restore host pixels FIRST!
        close_sub(sub, text, icons, host_cb);
        if sub_items.is_empty() {
            return;
        }
        let sg = measure_menu(sub_items, text, scale);
        let sx = if mx + geom.width as i32 + sg.width as i32 <= scr_w {
            mx + geom.width as i32 - 2
        } else {
            (mx - sg.width as i32 + 2).max(2)
        };
        let sy = (my + geom.row_rects[parent_idx].0)
            .min(scr_h - sg.height as i32 - 4)
            .max(2);
        let (swx, swy, sww, swh, sub_glass_bg) = if glass_allowed {
            let pr = glass::compute_padded_window_rect(
                sx,
                sy,
                sg.width,
                sg.height,
                scr_w,
                scr_h,
                shadow_pad,
            );
            if let Some(cap) = glass::capture_backdrop_before_map(conn, screen_num, pr.win_x, pr.win_y, pr.win_w, pr.win_h) {
                if let Some(gb) = build_menu_glass_backdrop(&cap, pr.card_ox, pr.card_oy, &sg, scale, light_override, glass_cfg) {
                    (pr.win_x, pr.win_y, pr.win_w, pr.win_h, Some(gb))
                } else {
                    (sx, sy, sg.width, sg.height, None)
                }
            } else {
                (sx, sy, sg.width, sg.height, None)
            }
        } else {
            (sx, sy, sg.width, sg.height, None)
        };
        if let Ok((swin, sgc)) = create_popup_window(
            conn,
            screen_num,
            swx as i16,
            swy as i16,
            sww as u16,
            swh as u16,
            EventMask::EXPOSURE,
        ) {
            let _ = conn.change_window_attributes(
                swin,
                &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().save_under(1),
            );
            let _ = conn.configure_window(
                swin,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            );
            let mut ssurf = ShmSurface::new(conn);
            ssurf.ensure_size(conn, sww, swh);
            let mut sp = PopupMenuGuard {
                conn,
                win: swin,
                gc: sgc,
                surf: ssurf,
                glass_bg: sub_glass_bg,
            };
            render_menu_into_glass(
                &mut sp.surf,
                text,
                icons,
                sub_items,
                &sg,
                init_hov,
                scale,
                light_override,
                sp.glass_bg.as_ref(),
            );
            let sub_shape_r = if sp.glass_bg.is_none() && theme::ui_style().is_modern() {
                let tok = ModernTokens::current(ThemeTarget::Shell);
                ModernTokens::radius_px(tok.r_window, sg.width as i32, sg.height as i32, scale)
            } else {
                0
            };
            window_geom::apply_rounded_window_shape(conn, sp.win, sww, swh, sub_shape_r);
            let _ = conn.map_window(sp.win);
            let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
            let _ = conn.sync();
            *sub = Some((sp, parent_idx, sub_items.to_vec(), sg, sx, sy, init_hov));
        }
    };

    let mut ticker = PopupTicker::new(tick, Instant::now());
    let deadline = max_wait.map(|limit| started + limit);
    let x11_fd = conn.stream().as_raw_fd();
    // Only an outside press that dismisses the menu leaves a release to swallow: items
    // activate on ButtonRelease (mouse-up), so that release is already consumed.
    let mut pending_release: Option<u8> = None;
    // Where the pointer really is as the menu opens (the requested position may be offset or
    // clamped): a held press-drag measures its travel from here, so hand jitter during the
    // opening right-click never counts as dragging onto the row under the pointer.
    let (open_rx, open_ry) = conn
        .query_pointer(screen.root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map_or((root_x, root_y), |p| (i32::from(p.root_x), i32::from(p.root_y)));
    let mut click = MenuClickState::opened_at(open_rx, open_ry, scale);
    let mut last_lock_check = Instant::now();

    'modal: loop {
        if crate::lockwatch::has_live_lock_marker()
            || (last_lock_check.elapsed() >= Duration::from_millis(80) && {
                last_lock_check = Instant::now();
                crate::lockwatch::is_session_locked()
            })
        {
            result = None;
            switch_to = None;
            pending_release = None;
            break 'modal;
        }
        if let Some(limit) = max_wait {
            if started.elapsed() >= limit {
                break;
            }
        }
        let mut need_repaint = false;
        let mut need_sub_repaint = false;
        let mut need_host_expose = false;
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                // The display is gone: end without a choice instead of spinning.
                Err(_) => break 'modal,
            };
            match ev {
                Event::Expose(e) => {
                    if e.window == popup.win {
                        need_repaint = true;
                    } else if sub_popup.as_ref().is_some_and(|(sp, ..)| e.window == sp.win) {
                        need_sub_repaint = true;
                    } else if e.count == 0 {
                        if on_host_event.is_some() {
                            need_host_expose = true;
                        } else {
                            defer_if_non_menu(
                                &Event::Expose(e),
                                popup.win,
                                sub_popup.as_ref().map(|(sp, ..)| sp.win),
                                true,
                                &mut deferred_events,
                            );
                        }
                    }
                }
                Event::MotionNotify(e) => {
                    let rx = e.root_x as i32;
                    let ry = e.root_y as i32;
                    // Press-drag-release: remember that a held button dragged onto a row.
                    let buttons_held = u16::from(e.state) & BUTTONS_HELD_MASK != 0;
                    if buttons_held {
                        let sv = sub_popup.as_ref().map(|(_, _, si, sg, sx, sy, _)| (si.as_slice(), sg, *sx, *sy));
                        let hit = classify_menu_point(items, &geom, mx, my, sv, rx, ry).0;
                        click.on_motion(hit, true, (rx, ry), started.elapsed());
                    }
                    // Seamless menubar flyover (File <-> Options <-> View): immediately switch!
                    if !menubar_rects.is_empty() {
                        if let Some((midx, _)) = menubar_rects.iter().enumerate().find(|(i, &(bx, by, bw, bh))| {
                            *i != current_menu_idx && rx >= bx && rx < bx + bw && ry >= by && ry < by + bh
                        }) {
                            switch_to = Some(midx);
                            break 'modal;
                        }
                    }
                    let mut in_sub = false;
                    if let Some((ref mut sp, pidx, ref sitems, ref sgeom, sx, sy, ref mut shov)) = sub_popup {
                        if rx >= sx && rx < sx + sgeom.width as i32 && ry >= sy && ry < sy + sgeom.height as i32 {
                            in_sub = true;
                            if hovered != Some(pidx) {
                                hovered = Some(pidx);
                                need_repaint = true;
                            }
                            let nh = hit_row(ry - sy, sgeom).filter(|&i| sitems[i].is_selectable());
                            if nh != *shov {
                                *shov = nh;
                                render_menu_into_glass(
                                    &mut sp.surf,
                                    text,
                                    icons,
                                    sitems,
                                    sgeom,
                                    *shov,
                                    scale,
                                    light_override,
                                    sp.glass_bg.as_ref(),
                                );
                                let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                                let _ = conn.flush();
                            }
                        }
                    }
                    if !in_sub && rx >= mx && rx < mx + geom.width as i32 && ry >= my && ry < my + geom.height as i32 {
                        let nh = hit_row(ry - my, &geom).filter(|&i| items[i].is_selectable());
                        if nh != hovered {
                            hovered = nh;
                            need_repaint = true;
                            match hovered.and_then(|i| match &items[i] {
                                MenuItem::Submenu { items: sub_items, .. } => Some((i, sub_items.as_slice())),
                                _ => None,
                            }) {
                                Some((i, sub_items)) => {
                                    open_sub(i, sub_items, None, &mut sub_popup, text, icons, &mut on_host_event);
                                }
                                None => {
                                    close_sub(&mut sub_popup, text, icons, &mut on_host_event);
                                }
                            }
                        } else if let Some((ref mut sp, _, ref sitems, ref sgeom, _, _, ref mut shov)) = sub_popup {
                            if shov.is_some() {
                                *shov = None;
                                render_menu_into_glass(
                                    &mut sp.surf,
                                    text,
                                    icons,
                                    sitems,
                                    sgeom,
                                    None,
                                    scale,
                                    light_override,
                                    sp.glass_bg.as_ref(),
                                );
                                let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                                let _ = conn.flush();
                            }
                        }
                    }
                }
                Event::ButtonPress(e) => {
                    let rx = e.root_x as i32;
                    let ry = e.root_y as i32;
                    let sv = sub_popup.as_ref().map(|(_, _, si, sg, sx, sy, _)| (si.as_slice(), sg, *sx, *sy));
                    let (hit, _, row) = classify_menu_point(items, &geom, mx, my, sv, rx, ry);
                    if click.on_press(e.detail, hit) == MenuClickStep::Dismiss {
                        // Click outside dismisses immediately; its release must stay ours.
                        result = None;
                        pending_release = Some(e.detail);
                        break 'modal;
                    }
                    // An item press only arms it (activation happens on ButtonRelease);
                    // a submenu row opens its submenu right away.
                    if let Some(i) = row {
                        if hovered != Some(i) {
                            hovered = Some(i);
                            need_repaint = true;
                        }
                        if let MenuItem::Submenu { items: sub_items, .. } = &items[i] {
                            open_sub(i, sub_items, None, &mut sub_popup, text, icons, &mut on_host_event);
                        }
                    }
                }
                Event::ButtonRelease(e) => {
                    let rx = e.root_x as i32;
                    let ry = e.root_y as i32;
                    let sv = sub_popup.as_ref().map(|(_, _, si, sg, sx, sy, _)| (si.as_slice(), sg, *sx, *sy));
                    let (hit, id, _) = classify_menu_point(items, &geom, mx, my, sv, rx, ry);
                    match click.on_release(e.detail, hit, started.elapsed()) {
                        MenuClickStep::Activate => {
                            // The release already happened: nothing left to swallow.
                            result = id;
                            pending_release = None;
                            break 'modal;
                        }
                        MenuClickStep::Dismiss => {
                            result = None;
                            pending_release = None;
                            break 'modal;
                        }
                        MenuClickStep::Stay => {}
                    }
                }
                Event::KeyPress(e) => {
                    let ks = pkeys.group0_keysym(e.detail);
                    if ks == XK_ESCAPE {
                        if sub_popup.is_some() {
                            close_sub(&mut sub_popup, text, icons, &mut on_host_event);
                            need_repaint = true;
                        } else {
                            result = None;
                            break 'modal;
                        }
                    } else if ks == XK_LEFT {
                        close_sub(&mut sub_popup, text, icons, &mut on_host_event);
                        need_repaint = true;
                    } else if ks == XK_DOWN {
                        if let Some((ref mut sp, _, ref sitems, ref sgeom, _, _, ref mut shov)) = sub_popup {
                            let start = shov.map(|i| (i + 1) % sitems.len()).unwrap_or(0);
                            for step in 0..sitems.len() {
                                let idx = (start + step) % sitems.len();
                                if sitems[idx].is_selectable() {
                                    *shov = Some(idx);
                                    render_menu_into_glass(
                                    &mut sp.surf,
                                    text,
                                    icons,
                                    sitems,
                                    sgeom,
                                    *shov,
                                    scale,
                                    light_override,
                                    sp.glass_bg.as_ref(),
                                );
                                    let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                                    let _ = conn.flush();
                                    break;
                                }
                            }
                        } else {
                            let start = hovered.map(|i| (i + 1) % items.len()).unwrap_or(0);
                            for step in 0..items.len() {
                                let idx = (start + step) % items.len();
                                if items[idx].is_selectable() {
                                    hovered = Some(idx);
                                    need_repaint = true;
                                    break;
                                }
                            }
                        }
                    } else if ks == XK_UP {
                        if let Some((ref mut sp, _, ref sitems, ref sgeom, _, _, ref mut shov)) = sub_popup {
                            let start = shov.map(|i| (i + sitems.len() - 1) % sitems.len()).unwrap_or(sitems.len() - 1);
                            for step in 0..sitems.len() {
                                let idx = (start + sitems.len() - step) % sitems.len();
                                if sitems[idx].is_selectable() {
                                    *shov = Some(idx);
                                    render_menu_into_glass(
                                    &mut sp.surf,
                                    text,
                                    icons,
                                    sitems,
                                    sgeom,
                                    *shov,
                                    scale,
                                    light_override,
                                    sp.glass_bg.as_ref(),
                                );
                                    let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                                    let _ = conn.flush();
                                    break;
                                }
                            }
                        } else {
                            let start = hovered.map(|i| (i + items.len() - 1) % items.len()).unwrap_or(items.len() - 1);
                            for step in 0..items.len() {
                                let idx = (start + items.len() - step) % items.len();
                                if items[idx].is_selectable() {
                                    hovered = Some(idx);
                                    need_repaint = true;
                                    break;
                                }
                            }
                        }
                    } else if ks == XK_RIGHT {
                        if let Some(i) = hovered {
                            if let MenuItem::Submenu { items: sub_items, .. } = &items[i] {
                                let sh0 = sub_items.iter().position(|it| it.is_selectable());
                                open_sub(i, sub_items, sh0, &mut sub_popup, text, icons, &mut on_host_event);
                            }
                        }
                    } else if ks == XK_RETURN {
                        if let Some((_, _, ref sitems, _, _, _, Some(si))) = sub_popup {
                            if let MenuItem::Action { id, enabled: true, .. } = &sitems[si] {
                                result = Some(id.clone());
                                break 'modal;
                            }
                        } else if let Some(i) = hovered {
                            if let MenuItem::Action { id, enabled: true, .. } = &items[i] {
                                result = Some(id.clone());
                                break 'modal;
                            } else if let MenuItem::Submenu { items: sub_items, .. } = &items[i] {
                                let sh0 = sub_items.iter().position(|it| it.is_selectable());
                                open_sub(i, sub_items, sh0, &mut sub_popup, text, icons, &mut on_host_event);
                            }
                        }
                    }
                }
                Event::DestroyNotify(e) if e.window == popup.win => {
                    result = None;
                    break 'modal;
                }
                Event::UnmapNotify(e) if e.window == popup.win => {
                    result = None;
                    break 'modal;
                }
                other => {
                    let sub_win = sub_popup.as_ref().map(|(sp, ..)| sp.win);
                    defer_if_non_menu(
                        &other,
                        popup.win,
                        sub_win,
                        on_host_event.is_none(),
                        &mut deferred_events,
                    );
                }
            }
        }
        if need_host_expose {
            if let Some(cb) = on_host_event.as_deref_mut() {
                cb(PopupHostEvent::Expose, text, icons);
            }
            need_repaint = true;
            if sub_popup.is_some() {
                need_sub_repaint = true;
            }
        }
        if need_repaint {
            render_menu_into_glass(
                &mut popup.surf,
                text,
                icons,
                items,
                &geom,
                hovered,
                scale,
                light_override,
                popup.glass_bg.as_ref(),
            );
            let _ = popup.surf.present(conn, popup.win, popup.gc, depth);
            let _ = conn.flush();
        }
        if need_sub_repaint {
            if let Some((ref mut sp, _, ref sitems, ref sgeom, _, _, shov)) = sub_popup {
                render_menu_into_glass(
                    &mut sp.surf,
                    text,
                    icons,
                    sitems,
                    sgeom,
                    shov,
                    scale,
                    light_override,
                    sp.glass_bg.as_ref(),
                );
                let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                let _ = conn.flush();
            }
        }
        // A tick that came due while events were handled fires now; then sleep until the next
        // event or tick (a tick due on wake-up fires right after `poll` times out).
        ticker.fire_if_due(Instant::now(), || {
            if let Some(cb) = on_host_event.as_deref_mut() {
                cb(PopupHostEvent::Tick, text, icons);
            }
        });
        poll_fd_then_tick(x11_fd, &mut ticker, deadline, || {
            if let Some(cb) = on_host_event.as_deref_mut() {
                cb(PopupHostEvent::Tick, text, icons);
            }
        });
    }

    // Click-through guard: if the menu closed on a ButtonPress (outside click),
    // eat its trailing ButtonRelease while the pointer grab is still ours, so it never reaches
    // (and activates) the control under the pointer in the parent window.
    let sub_win = sub_popup.as_ref().map(|(sp, ..)| sp.win);
    if let (Some(button), true) = (pending_release, _ptr_grab.is_some()) {
        swallow_button_release_collecting(
            conn,
            button,
            Duration::from_millis(400),
            Some((popup.win, &mut deferred_events)),
            sub_win,
        );
    }
    drop(_ptr_grab);
    drop(_kbd_grab);

    // Explicitly tear down submenu + main popup BEFORE returning and immediately restore host window!
    drop(sub_popup);
    drop(popup);
    replay_deferred_events(conn, deferred_events);
    if let Some(cb) = on_host_event {
        cb(PopupHostEvent::Expose, text, icons);
    }
    shm_surface::trim_heap();
    if let Some(idx) = switch_to {
        MenuOutcome::SwitchMenu(idx)
    } else if let Some(id) = result {
        MenuOutcome::Picked(id)
    } else {
        MenuOutcome::Closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trailing_release_detection() {
        use x11rb::protocol::xproto::{ButtonPressEvent, ButtonReleaseEvent};
        let rel1 = Event::ButtonRelease(ButtonReleaseEvent { detail: 1, ..Default::default() });
        let rel3 = Event::ButtonRelease(ButtonReleaseEvent { detail: 3, ..Default::default() });
        let press1 = Event::ButtonPress(ButtonPressEvent { detail: 1, ..Default::default() });
        assert!(is_release_of(&rel1, 1));
        assert!(!is_release_of(&rel3, 1), "other button's release is not the trailing one");
        assert!(!is_release_of(&press1, 1), "a press is never the trailing release");
        assert!(is_release_of(&rel3, 3));
    }

    const LATE: Duration = Duration::from_millis(500);
    const EARLY: Duration = Duration::from_millis(30);

    #[test]
    fn test_press_on_action_arms_without_activating() {
        let mut c = MenuClickState::new();
        assert_eq!(c.on_press(1, MenuHit::Action), MenuClickStep::Stay);
        assert_eq!(c.armed_button(), Some(1));
    }

    #[test]
    fn test_release_on_action_activates() {
        let mut c = MenuClickState::new();
        c.on_press(1, MenuHit::Action);
        assert_eq!(c.on_release(1, MenuHit::Action, LATE), MenuClickStep::Activate);
        assert_eq!(c.armed_button(), None);
    }

    #[test]
    fn test_press_on_action_drag_off_release_does_not_activate() {
        let mut c = MenuClickState::new();
        c.on_press(1, MenuHit::Action);
        c.on_motion(MenuHit::Inert, true, (0, 40), LATE);
        assert_eq!(c.on_release(1, MenuHit::Inert, LATE), MenuClickStep::Stay, "separator / disabled: stay open");
        c.on_press(1, MenuHit::Action);
        assert_eq!(c.on_release(1, MenuHit::Outside, LATE), MenuClickStep::Dismiss, "released outside: close, no pick");
        c.on_press(1, MenuHit::Action);
        assert_eq!(c.on_release(1, MenuHit::Submenu, LATE), MenuClickStep::Stay);
    }

    #[test]
    fn test_press_outside_dismisses() {
        let mut c = MenuClickState::new();
        assert_eq!(c.on_press(1, MenuHit::Outside), MenuClickStep::Dismiss);
        assert_eq!(c.on_press(3, MenuHit::Outside), MenuClickStep::Dismiss);
    }

    #[test]
    fn test_press_on_inert_or_submenu_stays_unarmed() {
        let mut c = MenuClickState::new();
        assert_eq!(c.on_press(1, MenuHit::Inert), MenuClickStep::Stay);
        assert_eq!(c.armed_button(), None);
        assert_eq!(c.on_press(1, MenuHit::Submenu), MenuClickStep::Stay);
        assert_eq!(c.armed_button(), None);
        assert_eq!(c.on_release(1, MenuHit::Submenu, LATE), MenuClickStep::Stay);
    }

    #[test]
    fn test_opening_click_release_keeps_menu_open() {
        // Menubar title / right-click: the opening press's release arrives unarmed.
        let mut c = MenuClickState::new();
        assert_eq!(c.on_release(1, MenuHit::Outside, EARLY), MenuClickStep::Stay);
        assert_eq!(c.on_release(3, MenuHit::Outside, LATE), MenuClickStep::Stay, "held without dragging: stay");
        // Right-click menu opens under the pointer: a release on the first row without a drag stays.
        assert_eq!(c.on_release(3, MenuHit::Action, EARLY), MenuClickStep::Stay);
        assert_eq!(c.on_release(3, MenuHit::Action, LATE), MenuClickStep::Stay);
        // Plain motion without a held button is hover, not a drag.
        c.on_motion(MenuHit::Action, false, (400, 400), LATE);
        assert_eq!(c.on_release(1, MenuHit::Action, LATE), MenuClickStep::Stay);
    }

    #[test]
    fn test_opening_drag_release_never_activates_without_fresh_press() {
        // Right-clicking and dragging onto a row (e.g. `Open`) then releasing MUST NOT activate!
        let mut c = MenuClickState::opened_at(100, 100, 1.0);
        c.on_motion(MenuHit::Action, true, (100, 140), LATE);
        assert_eq!(c.on_release(3, MenuHit::Action, LATE), MenuClickStep::Stay);
        assert_eq!(c.on_release(1, MenuHit::Action, LATE), MenuClickStep::Stay);
        // Dragging onto a row then outside while still holding the opening click also keeps menu open.
        c.on_motion(MenuHit::Action, true, (100, 140), LATE);
        assert_eq!(c.on_release(1, MenuHit::Outside, LATE), MenuClickStep::Stay);
        // Only a fresh Mouse-Down -> Mouse-Up on a row activates!
        assert_eq!(c.on_press(1, MenuHit::Action), MenuClickStep::Stay);
        assert_eq!(c.on_release(1, MenuHit::Action, LATE), MenuClickStep::Activate);
    }

    /// Right-click on a bottom taskbar: the menu opens upward with its last row
    /// (`Taskbar settings`) right under the pointer at root (1200, 2150).
    const TASKBAR_CLICK: (i32, i32) = (1200, 2150);
    const fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    #[test]
    fn test_taskbar_right_click_jitter_release_never_activates() {
        let (x, y) = TASKBAR_CLICK;
        for jitter in [(1, 0), (0, -1), (2, 1), (-3, 3), (3, -2)] {
            let mut c = MenuClickState::opened_at(x, y, 1.0);
            c.on_motion(MenuHit::Action, true, (x + jitter.0, y + jitter.1), ms(50));
            let step = c.on_release(3, MenuHit::Action, ms(80));
            assert_eq!(step, MenuClickStep::Stay, "jitter {jitter:?}: the opening right-click's release");
            // The menu stays open; a clean left click on the row then picks it.
            assert_eq!(c.on_press(1, MenuHit::Action), MenuClickStep::Stay);
            assert_eq!(c.on_release(1, MenuHit::Action, ms(600)), MenuClickStep::Activate);
        }
    }

    #[test]
    fn test_right_click_held_long_with_jitter_still_never_activates() {
        // A slow right-click (held past the guard) that only jitters is still not a drag.
        let (x, y) = TASKBAR_CLICK;
        for scale in [1.0, 1.5, 2.0] {
            let mut c = MenuClickState::opened_at(x, y, scale);
            for (t, d) in [(40, 1), (120, 3), (200, -4), (300, 9)] {
                c.on_motion(MenuHit::Action, true, (x + d, y - d.abs()), ms(t));
            }
            assert_eq!(c.on_release(3, MenuHit::Action, ms(350)), MenuClickStep::Stay, "scale {scale}");
            assert_eq!(c.on_release(3, MenuHit::Outside, ms(400)), MenuClickStep::Stay, "scale {scale}");
        }
        // The threshold scales: 12 px is a drag at 1x but jitter at 2x (20 px threshold).
        let mut hi = MenuClickState::opened_at(x, y, 2.0);
        hi.on_motion(MenuHit::Action, true, (x, y - 12), ms(300));
        assert_eq!(hi.on_release(3, MenuHit::Action, ms(350)), MenuClickStep::Stay);
    }

    #[test]
    fn test_deliberate_opening_drag_onto_row_still_requires_fresh_click() {
        let (x, y) = TASKBAR_CLICK;
        let mut c = MenuClickState::opened_at(x, y, 1.0);
        c.on_motion(MenuHit::Action, true, (x + 1, y), ms(50));
        c.on_motion(MenuHit::Action, true, (x + 2, y - 40), ms(260));
        assert_eq!(c.on_release(3, MenuHit::Action, ms(300)), MenuClickStep::Stay);
        // A genuine press-then-release on the row activates it.
        assert_eq!(c.on_press(1, MenuHit::Action), MenuClickStep::Stay);
        assert_eq!(c.on_release(1, MenuHit::Action, ms(400)), MenuClickStep::Activate);
    }

    #[test]
    fn test_other_button_release_does_not_fire_armed_item() {
        let mut c = MenuClickState::new();
        c.on_press(1, MenuHit::Action);
        assert_eq!(c.on_release(3, MenuHit::Action, LATE), MenuClickStep::Stay);
        assert_eq!(c.on_release(1, MenuHit::Action, LATE), MenuClickStep::Activate);
    }

    #[test]
    fn test_classify_menu_point() {
        let items = vec![
            MenuItem::action("save_as", "Save As..."),
            MenuItem::Separator,
            MenuItem::submenu("More", vec![MenuItem::action("inner", "Inner")]),
            MenuItem::action("off", "Off").with_enabled(false),
        ];
        let row = |y: i32, h: i32| (y, h);
        let geom = MenuGeometry { width: 100, height: 80, row_rects: vec![row(2, 20), row(22, 6), row(28, 20), row(48, 20)] };
        let sub_items = vec![MenuItem::action("inner", "Inner")];
        let sgeom = MenuGeometry { width: 50, height: 24, row_rects: vec![row(2, 20)] };
        let (mx, my) = (10, 10);
        let c = |rx, ry, sub: SubView<'_>| classify_menu_point(&items, &geom, mx, my, sub, rx, ry);
        assert_eq!(c(20, 15, None), (MenuHit::Action, Some("save_as".into()), Some(0)));
        assert_eq!(c(20, 34, None), (MenuHit::Inert, None, Some(1)));
        assert_eq!(c(20, 40, None), (MenuHit::Submenu, None, Some(2)));
        assert_eq!(c(20, 60, None), (MenuHit::Inert, None, Some(3)));
        assert_eq!(c(5, 5, None).0, MenuHit::Outside);
        let sv: SubView<'_> = Some((sub_items.as_slice(), &sgeom, 108, 38));
        assert_eq!(c(120, 45, sv), (MenuHit::Action, Some("inner".into()), None));
        assert_eq!(c(120, 61, sv), (MenuHit::Inert, None, None));
    }

    fn pipe() -> (i32, i32) {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    #[test]
    fn test_tick_fires_on_poll_timeout() {
        let (r, w) = pipe();
        let mut ticker = PopupTicker::new(Some(Duration::from_millis(16)), Instant::now());
        let mut ticks = 0;
        let t0 = Instant::now();
        while ticks < 3 && t0.elapsed() < Duration::from_secs(2) {
            // Nothing is ever written: every wake-up is a poll timeout.
            assert!(!poll_fd_then_tick(r, &mut ticker, None, || ticks += 1));
        }
        assert_eq!(ticks, 3);
        assert!(t0.elapsed() >= Duration::from_millis(45), "ticks keep their 16 ms pace");
        unsafe {
            libc::close(r);
            libc::close(w);
        }
    }

    #[test]
    fn test_readable_fd_wakes_without_early_tick() {
        let (r, w) = pipe();
        assert_eq!(unsafe { libc::write(w, b"x".as_ptr().cast(), 1) }, 1);
        let mut ticker = PopupTicker::new(Some(Duration::from_millis(500)), Instant::now());
        let mut ticked = false;
        assert!(poll_fd_then_tick(r, &mut ticker, None, || ticked = true));
        assert!(!ticked, "an event is not a tick");
        unsafe {
            libc::close(r);
            libc::close(w);
        }
    }

    #[test]
    fn test_ticker_wait_and_no_tick_mode() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let t = PopupTicker::new(Some(ms(16)), t0);
        assert_eq!(t.wait(t0, None), ms(16));
        assert_eq!(t.wait(t0 + ms(10), None), ms(6));
        assert_eq!(t.wait(t0 + ms(20), None), Duration::ZERO, "overdue tick: no sleep");
        assert_eq!(t.wait(t0, Some(t0 + ms(5))), ms(5), "deadline wins");
        // Nanosecond waits: a 540 Hz frame is not rounded to a whole millisecond.
        let fast = PopupTicker::new(Some(Duration::from_nanos(1_851_852)), t0);
        assert_eq!(fast.wait(t0 + Duration::from_nanos(500_000), None), Duration::from_nanos(1_351_852));
        // Default ticks stay 100 ms; no ticks still wakes for max_wait checks.
        let d = PopupTicker::new(Some(POPUP_TICK_DEFAULT), t0);
        assert_eq!(d.wait(t0, None), ms(100));
        let mut off = PopupTicker::new(None, t0);
        assert_eq!(off.wait(t0, None), ms(100));
        assert!(!off.fire_if_due(t0 + Duration::from_secs(5), || panic!("no ticks without interval")));
        // Silly intervals are clamped instead of spinning: 1 ms (1 kHz) .. 1 s.
        assert_eq!(POPUP_MIN_TICK, ms(1));
        for garbage in [Duration::ZERO, Duration::from_nanos(1), Duration::from_micros(10), Duration::from_nanos(250_000), Duration::from_nanos(999_999)] {
            assert_eq!(PopupTicker::new(Some(garbage), t0).interval(), Some(POPUP_MIN_TICK), "{garbage:?}");
        }
        assert_eq!(PopupTicker::new(Some(ms(1)), t0).interval(), Some(ms(1)), "1000 Hz ticks are kept");
        assert_eq!(PopupTicker::new(Some(Duration::from_secs(9)), t0).interval(), Some(Duration::from_secs(1)));
        // A garbage interval cannot fire faster than the floor.
        let mut spin = PopupTicker::new(Some(Duration::from_nanos(10)), t0);
        let mut n = 0;
        for k in 0..1000u64 {
            spin.fire_if_due(t0 + Duration::from_micros(k), || n += 1);
        }
        assert!(n <= 1, "{n} ticks in 1 ms");
    }

    #[test]
    fn test_ticker_schedule_does_not_drift() {
        let t0 = Instant::now();
        let iv = Duration::from_nanos(1_851_852);
        let mut t = PopupTicker::new(Some(iv), t0);
        let mut fired = 0u32;
        // Every wake-up lands 40 µs late; the schedule still advances by whole intervals.
        for k in 1..=1000u32 {
            let now = t0 + iv * k + Duration::from_micros(40);
            assert!(t.fire_if_due(now, || fired += 1), "tick {k}");
        }
        assert_eq!(fired, 1000);
        assert_eq!(t.last, t0 + iv * 1000, "no accumulated wake-up lateness");
        // A stall of more than two intervals restarts from now instead of bursting catch-up ticks.
        let stalled = t0 + iv * 1000 + iv * 5;
        assert!(t.fire_if_due(stalled, || {}));
        assert_eq!(t.last, stalled);
        assert!(!t.fire_if_due(stalled + iv / 2, || panic!("no burst after a stall")));
    }

    #[test]
    fn test_menu_builder_and_selectability() {
        let items = [
            MenuItem::action("open", "Open").with_shortcut("Enter"),
            MenuItem::Separator,
            MenuItem::submenu("View", vec![MenuItem::action("details", "Details").with_mark(MenuMark::Radio)]),
            MenuItem::action("del", "Delete").with_danger().with_enabled(false),
        ];
        assert!(items[0].is_selectable());
        assert!(!items[1].is_selectable());
        assert!(items[2].is_selectable());
        assert!(!items[3].is_selectable());
    }
}
