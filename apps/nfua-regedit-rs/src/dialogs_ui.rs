//! Native 200% HiDPI X11 modal dialogs for `nfua-regedit-rs`, matching `dialogs.py` 1:1.
//!
//! Zero-flicker MIT-SHM rendering before `map_window`, uncomposited parent expose repaints,
//! `ClipboardManager` Copy/Paste, `CursorManager` HiDPI cursors, and full keyboard navigation.

use crate::icons::{self, MsgIconKind};
use crate::registry::JournalEntry;
use crate::ui::{draw_text_input, pt_in, FindOptions, Palette, TextInput};
use crate::values::{self, DialogKind, GVal, Val};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::modern_ui;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT,
    XK_SPACE, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xkb;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::RwLock;
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as XprotoExt, EventMask, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

pub const XK_BACKSPACE: u32 = 0xff08;
pub const XK_DELETE: u32 = 0xffff;

/// Context shared across modal dialogs.
pub struct DialogCtx<'a> {
    pub conn: &'a RustConnection,
    pub screen_num: usize,
    pub parent: Window,
    pub text: &'a mut TextEngine,
    pub clip: &'a mut ClipboardManager,
    pub cursors: &'a mut CursorManager,
    pub scale: f32,
    pub pal: &'a Palette,
    pub pkeys: &'a PhysicalKeys,
    pub wm_delete: u32,
    pub wm_protocols: u32,
    pub wm_icon: &'a [u32],
    pub on_parent_expose: &'a mut dyn FnMut(),
}

/// Number of this crate's own modal dialogs open right now (their loops block on the X socket, so
/// a quit signal cannot reach them; the signal handler ends the process at once instead).
pub static MODAL_DEPTH: AtomicUsize = AtomicUsize::new(0);

/// Helper that creates a centered, zero-flicker transient modal dialog window and cleans up on Drop.
struct ModalWindow<'a> {
    conn: &'a RustConnection,
    win: Window,
    gc: u32,
    depth: u8,
    surf: ShmSurface,
}

impl<'a> ModalWindow<'a> {
    fn create(
        ctx: &mut DialogCtx<'a>,
        title: &str,
        w: u32,
        h: u32,
    ) -> Result<Self, String> {
        crate::i18n::reload();
        let screen = &ctx.conn.setup().roots[ctx.screen_num];
        let depth = screen.root_depth;
        let scr_w = screen.width_in_pixels as i32;
        let scr_h = screen.height_in_pixels as i32;

        // Center over parent window
        let (px, py, pw, ph) = window_geom::query_outer_geometry(ctx.conn, screen.root, ctx.parent)
            .unwrap_or((0, 0, scr_w as u32, scr_h as u32));
        let x = (px + (pw as i32 - w as i32) / 2).clamp(8, (scr_w - w as i32 - 8).max(8));
        let y = (py + (ph as i32 - h as i32) / 2).clamp(8, (scr_h - h as i32 - 8).max(8));

        let mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW;
        let zfw = window_geom::create_zero_flicker_window(
            ctx.conn,
            ctx.screen_num,
            x,
            y,
            w,
            h,
            w,
            h,
            Some((w, h)),
            mask,
        )?;
        window_geom::set_window_title(ctx.conn, zfw.window, title);
        window_geom::set_wm_class(ctx.conn, zfw.window, "nfua-regedit", "nfua-regedit");
        let _ = ctx.conn.change_property32(
            PropMode::REPLACE,
            zfw.window,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[ctx.parent],
        );
        let _ = ctx.conn.change_property32(
            PropMode::REPLACE,
            zfw.window,
            ctx.wm_protocols,
            AtomEnum::ATOM,
            &[ctx.wm_delete],
        );
        if !ctx.wm_icon.is_empty() {
            if let Ok(Ok(rep)) = ctx.conn.intern_atom(false, b"_NET_WM_ICON").map(|c| c.reply()) {
                let _ = ctx.conn.change_property32(
                    PropMode::REPLACE,
                    zfw.window,
                    rep.atom,
                    AtomEnum::CARDINAL,
                    ctx.wm_icon,
                );
            }
        }
        let mut surf = ShmSurface::new(ctx.conn);
        surf.ensure_size(ctx.conn, w, h);
        MODAL_DEPTH.fetch_add(1, Ordering::SeqCst);
        Ok(Self {
            conn: ctx.conn,
            win: zfw.window,
            gc: zfw.gc,
            depth,
            surf,
        })
    }

    fn show_and_present(&self) {
        let _ = self.conn.map_window(self.win);
        let _ = self.surf.present(self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
    }

    fn present(&self) {
        let _ = self.surf.present(self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
    }
}

impl Drop for ModalWindow<'_> {
    fn drop(&mut self) {
        MODAL_DEPTH.fetch_sub(1, Ordering::SeqCst);
        self.surf.release(self.conn);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
    }
}

/// Word-wrap plain text into lines fitting within `max_w` device pixels.
pub fn wrap_text(
    text_eng: &mut TextEngine,
    src: &str,
    max_w: i32,
    font_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let mut out = Vec::new();
    for para in src.split('\n') {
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
            if !cur.is_empty() && text_eng.measure_width(&cand, font_px, scale, role) > max_w {
                out.push(cur);
                cur = word.to_string();
            } else {
                cur = cand;
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn draw_txt(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    px: f32,
    scale: f32,
    role: FontRole,
    rgb: (u8, u8, u8),
) {
    let clip = surf.width() as i32 - 4;
    surf.draw_text(text, x, y, clip, label, px, scale, role, rgb);
}

/// Draw a modern pill/rounded dialog button (or crisp sharp rectangle in Classic mode).
#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    rect: (i32, i32, i32, i32),
    label: &str,
    enabled: bool,
    hovered: bool,
    is_default: bool,
    scale: f32,
    pal: &Palette,
) {
    draw_button_toned(surf, text_eng, rect, label, enabled, hovered, is_default, false, scale, pal);
}

#[allow(clippy::too_many_arguments)]
fn draw_button_toned(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    rect: (i32, i32, i32, i32),
    label: &str,
    enabled: bool,
    hovered: bool,
    is_default: bool,
    danger_fill: bool,
    scale: f32,
    pal: &Palette,
) {
    let (x, y, w, h) = rect;
    let px1 = scale.round().max(1.0) as i32;
    let r = pal.pill_rad(w, h, scale);
    let (bg, border, fg) = if !enabled {
        (pal.window, pal.border, pal.btn_disabled_text)
    } else if danger_fill {
        let base = pal.danger_band;
        let fill = if hovered { modern_ui::mix_rgb(base, (255, 255, 255), 0.14) } else { base };
        (fill, fill, (255, 255, 255))
    } else if is_default {
        let fill = if hovered {
            modern_ui::mix_rgb(pal.accent, pal.on_accent, 0.12)
        } else {
            pal.accent
        };
        (fill, fill, pal.on_accent)
    } else if hovered {
        (pal.btn_hover, pal.border_strong, pal.text)
    } else {
        (pal.btn, pal.btn_border, pal.text)
    };
    modern_ui::fill_rounded_rect(surf, x, y, w, h, r, bg);
    modern_ui::stroke_rounded_rect(surf, x, y, w, h, r, px1, border);
    let role = if (is_default || danger_fill) && enabled {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let tw = text_eng.measure_width(label, 12.0, scale, role);
    let ty = text_eng.optical_baseline_y(y, h, 12.0, scale, role);
    draw_txt(surf, text_eng, x + (w - tw) / 2, ty, label, 12.0, scale, role, fg);
}

/// Draw a radio button circle + label.
#[allow(clippy::too_many_arguments)]
fn draw_radio(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    x: i32,
    y: i32,
    checked: bool,
    label: &str,
    scale: f32,
    pal: &Palette,
) {
    let r = (6.5 * scale).round() as i32;
    let cx = x + r;
    let cy = y + (10.0 * scale).round() as i32;
    let border = if checked { pal.accent } else { pal.text_dim };
    // Crisp circular ring
    for dy in -r..=r {
        for dx in -r..=r {
            let d = ((dx * dx + dy * dy) as f32).sqrt();
            let rf = r as f32;
            if d <= rf && d >= rf - (1.5 * scale).max(1.2) {
                surf.fill_rect(cx + dx, cy + dy, 1, 1, border);
            } else if checked && d <= rf * 0.48 {
                surf.fill_rect(cx + dx, cy + dy, 1, 1, pal.accent);
            }
        }
    }
    let tx = x + r * 2 + (6.0 * scale).round() as i32;
    let ty = text_eng.optical_baseline_y(y, (20.0 * scale).round() as i32, 12.0, scale, FontRole::UiRegular);
    draw_txt(surf, text_eng, tx, ty, label, 12.0, scale, FontRole::UiRegular, pal.text);
}

/// Draw a checkbox square (rounded in Modern, sharp in Classic) + label.
#[allow(clippy::too_many_arguments)]
fn draw_checkbox(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    x: i32,
    y: i32,
    checked: bool,
    label: &str,
    scale: f32,
    pal: &Palette,
) {
    let sz = (14.0 * scale).round() as i32;
    let px1 = scale.round().max(1.0) as i32;
    let by = y + ((20.0 * scale).round() as i32 - sz) / 2;
    let r = pal.rad(4, sz, sz, scale);
    if checked {
        modern_ui::fill_rounded_rect(surf, x, by, sz, sz, r, pal.accent);
        // Crisp checkmark
        let thick = (1.6 * scale).round().max(1.0) as i32;
        let x1 = x + (sz as f32 * 0.22) as i32;
        let y1 = by + (sz as f32 * 0.52) as i32;
        let x2 = x + (sz as f32 * 0.42) as i32;
        let y2 = by + (sz as f32 * 0.74) as i32;
        let x3 = x + (sz as f32 * 0.80) as i32;
        let y3 = by + (sz as f32 * 0.26) as i32;
        draw_seg(surf, x1, y1, x2, y2, thick, pal.on_accent);
        draw_seg(surf, x2, y2, x3, y3, thick, pal.on_accent);
    } else {
        modern_ui::fill_rounded_rect(surf, x, by, sz, sz, r, pal.field);
        modern_ui::stroke_rounded_rect(surf, x, by, sz, sz, r, px1, pal.border_strong);
    }
    let tx = x + sz + (6.0 * scale).round() as i32;
    let ty = text_eng.optical_baseline_y(y, (20.0 * scale).round() as i32, 12.0, scale, FontRole::UiRegular);
    draw_txt(surf, text_eng, tx, ty, label, 12.0, scale, FontRole::UiRegular, pal.text);
}

fn draw_seg(surf: &mut ShmSurface, x0: i32, y0: i32, x1: i32, y1: i32, thick: i32, rgb: (u8, u8, u8)) {
    let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
    for i in 0..=steps {
        let x = x0 + (x1 - x0) * i / steps;
        let y = y0 + (y1 - y0) * i / steps;
        surf.fill_rect(x - thick / 2, y - thick / 2, thick, thick, rgb);
    }
}

/// Draw a group box card with top-left title text.
#[allow(clippy::too_many_arguments)]
fn draw_group_box(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    rect: (i32, i32, i32, i32),
    title: &str,
    scale: f32,
    pal: &Palette,
) {
    let (x, y, w, h) = rect;
    let px1 = scale.round().max(1.0) as i32;
    let (asc, _desc, lh) = text_eng.line_metrics(11.5, scale, FontRole::UiRegular);
    let top_y = y + lh / 2;
    let gh = (h - lh / 2).max(2);
    let r = pal.tile_rad(w, gh, scale);
    modern_ui::fill_rounded_rect(surf, x, top_y, w, gh, r, pal.tree);
    modern_ui::stroke_rounded_rect(surf, x, top_y, w, gh, r, px1, pal.line);
    let tw = text_eng.measure_width(title, 11.5, scale, FontRole::UiBold);
    let tx = x + (8.0 * scale).round() as i32;
    let pad = (4.0 * scale).round() as i32;
    surf.fill_rect(tx - pad, y, tw + pad * 2, lh, pal.dialog);
    draw_txt(surf, text_eng, tx, y + asc, title, 11.5, scale, FontRole::UiBold, pal.text_dim);
}

/// The full keyboard map (every layout group, AltGr level) used to decode typed text.
/// `PhysicalKeys` only knows the first layout group: typing with a second layout (Ukrainian)
/// active would give Latin letters.
static TEXT_KEYMAP: RwLock<Option<(xkb::CoreKeymap, u16)>> = RwLock::new(None);

/// Read (or re-read after an XKB keymap change) the full keyboard map of `conn`.
pub fn load_text_keymap(conn: &RustConnection) {
    let map = xkb::CoreKeymap::from_connection(conn);
    let l3 = xkb::level3_mask(conn, &map);
    if let Ok(mut g) = TEXT_KEYMAP.write() {
        *g = (!map.is_empty()).then_some((map, l3));
    }
}

/// The character one key press types (active layout group, Shift / Caps / AltGr levels), via
/// `nfua_common_rs::xkb`; falls back to the first group when no full map was read.
pub fn typed_char(pkeys: &PhysicalKeys, detail: u8, state: KeyButMask) -> Option<char> {
    match TEXT_KEYMAP.read() {
        Ok(g) => typed_char_with(g.as_ref(), pkeys, detail, state),
        Err(_) => typed_char_with(None, pkeys, detail, state),
    }
}

fn typed_char_with(
    map: Option<&(xkb::CoreKeymap, u16)>,
    pkeys: &PhysicalKeys,
    detail: u8,
    state: KeyButMask,
) -> Option<char> {
    if let Some((map, l3)) = map {
        return xkb::keysym_to_char(map.lookup_with_level3(detail, u16::from(state), *l3));
    }
    xkb::keysym_to_char(pkeys.shifted_keysym(detail, state.contains(KeyButMask::SHIFT)))
}

/// Handle common editing keys on a `TextInput` (returns `true` if modified/handled).
/// Alt (Mod1) chords are commands (menu / dialog mnemonics), never text. AltGr is Mod5 and still types.
pub fn is_alt_chord(state: KeyButMask) -> bool {
    state.contains(KeyButMask::MOD1)
}

/// Find dialog mnemonics: Alt+K Keys, Alt+V Values, Alt+D Data, Alt+W Match whole string, Alt+N Find Next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindMnemonic {
    Keys,
    Values,
    Data,
    Whole,
    FindNext,
}

pub fn find_mnemonic(base_ks: u32) -> Option<FindMnemonic> {
    match base_ks | 0x20 {
        0x6b => Some(FindMnemonic::Keys),
        0x76 => Some(FindMnemonic::Values),
        0x64 => Some(FindMnemonic::Data),
        0x77 => Some(FindMnemonic::Whole),
        0x6e => Some(FindMnemonic::FindNext),
        _ => None,
    }
}

pub fn handle_text_input_key(
    input: &mut TextInput,
    detail: u8,
    state: KeyButMask,
    pkeys: &PhysicalKeys,
    clip: &mut ClipboardManager,
    conn: &RustConnection,
    win: Window,
) -> bool {
    if is_alt_chord(state) {
        return false;
    }
    let ctrl = state.contains(KeyButMask::CONTROL);
    let shift = state.contains(KeyButMask::SHIFT);
    let ks = pkeys.shifted_keysym(detail, shift);
    let base_ks = pkeys.group0_keysym(detail);

    if ctrl {
        match base_ks {
            0x61 | 0x41 => {
                input.select_all();
                return true;
            }
            0x63 | 0x43 => {
                if input.has_selection() {
                    clip.set_text(conn, win, input.selected_text());
                }
                return true;
            }
            0x78 | 0x58 => {
                if input.has_selection() {
                    clip.set_text(conn, win, input.selected_text());
                    input.delete_selection();
                }
                return true;
            }
            0x76 | 0x56 => {
                if let Some(pasted) = clip.read_text(conn, win, false, Duration::from_millis(150)) {
                    let clean = pasted.replace(['\r', '\n'], "");
                    input.insert_str(&clean);
                }
                return true;
            }
            _ => return false,
        }
    }

    match ks {
        XK_BACKSPACE => {
            input.backspace();
            true
        }
        XK_DELETE => {
            input.delete_forward();
            true
        }
        XK_LEFT => {
            input.move_left(shift);
            true
        }
        XK_RIGHT => {
            input.move_right(shift);
            true
        }
        XK_HOME => {
            input.move_home(shift);
            true
        }
        XK_END => {
            input.move_end(shift);
            true
        }
        _ => {
            if let Some(ch) = typed_char(pkeys, detail, state) {
                let mut buf = [0u8; 4];
                input.insert_str(ch.encode_utf8(&mut buf));
                true
            } else {
                false
            }
        }
    }
}

// ====================================================================== 1. Message / Guard Warning Dialog

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsgKind {
    Info,
    Warning,
    Question,
    Error,
    Danger,
}

pub struct MsgOpts<'a> {
    pub title: &'a str,
    pub text: &'a str,
    pub kind: MsgKind,
    pub buttons: &'a [(&'a str, &'a str)], // (label, answer_id)
    pub detail: Option<&'a str>,
    pub default_ans: Option<&'a str>,
    pub confirm_word: Option<&'a str>,
}

/// Show a modal message or 3-tier guard warning dialog.
/// Returns the chosen answer id (e.g. `"yes"`, `"no"`, `"export"`, `"ok"`), or `None` on Escape/close.
pub fn show_message_dialog(ctx: &mut DialogCtx<'_>, opts: &MsgOpts<'_>) -> Option<String> {
    let scale = ctx.scale;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let margin = s(12);
    let gap = s(8);
    let icon_sz = s(32);
    let danger_banner = crate::i18n::tr("WARNING: this is a protected setting of this PC");
    let mut min_win_w = margin * 2 + icon_sz + s(12) + s(420);
    if opts.kind == MsgKind::Danger {
        let bw_need = ctx.text.measure_width(danger_banner, 12.0, scale, FontRole::UiBold) + margin * 2 + s(20);
        min_win_w = min_win_w.max(bw_need);
    }
    if let Some(word) = opts.confirm_word {
        let (p1, p3) = crate::i18n::format_confirm_prompt(word);
        let p_need = margin * 2
            + icon_sz
            + s(12)
            + ctx.text.measure_width(p1, 12.0, scale, FontRole::UiRegular)
            + ctx.text.measure_width(word, 12.0, scale, FontRole::UiBold)
            + ctx.text.measure_width(p3, 12.0, scale, FontRole::UiRegular)
            + s(8);
        min_win_w = min_win_w.max(p_need);
    }
    let total_btn_w: i32 = opts
        .buttons
        .iter()
        .enumerate()
        .map(|(i, (lbl, _))| {
            let tw = ctx.text.measure_width(lbl, 12.0, scale, FontRole::UiRegular);
            (tw + s(24)).max(s(75)) + if i > 0 { s(8) } else { 0 }
        })
        .sum();
    min_win_w = min_win_w.max(total_btn_w + margin * 2);
    let body_w = (min_win_w - margin * 2 - icon_sz - s(12)).max(s(420));
    let win_w = min_win_w as u32;

    let main_role = if opts.kind == MsgKind::Danger {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let main_lines = wrap_text(ctx.text, opts.text, body_w, 12.0, scale, main_role);
    let detail_lines = opts
        .detail
        .map(|d| wrap_text(ctx.text, d, body_w, 11.5, scale, FontRole::UiRegular))
        .unwrap_or_default();

    let (_, _, lh_main) = ctx.text.line_metrics(12.0, scale, main_role);
    let (_, _, lh_det) = ctx.text.line_metrics(11.5, scale, FontRole::UiRegular);
    let band_h = if opts.kind == MsgKind::Danger {
        s(26)
    } else {
        0
    };
    let confirm_h = if opts.confirm_word.is_some() {
        s(56)
    } else {
        0
    };
    let btn_h = s(26);

    let text_col_h = (main_lines.len() as i32) * (lh_main + s(2))
        + if detail_lines.is_empty() {
            0
        } else {
            s(8) + (detail_lines.len() as i32) * (lh_det + s(2))
        }
        + confirm_h;
    let content_h = text_col_h.max(icon_sz);
    let win_h = (margin
        + if band_h > 0 { band_h + gap } else { 0 }
        + content_h
        + s(14)
        + btn_h
        + margin) as u32;

    let Ok(mut modal) = ModalWindow::create(ctx, opts.title, win_w, win_h) else {
        return None;
    };

    let mut typed = TextInput::new("");
    let mut hovered_btn: Option<usize> = None;
    let default_id = opts.default_ans.unwrap_or_else(|| {
        opts.buttons
            .iter()
            .find(|(_, id)| *id == "ok" || *id == "yes")
            .map(|(_, id)| *id)
            .unwrap_or("ok")
    });

    // Compute button rects (right-aligned)
    let mut btn_rects: Vec<(i32, i32, i32, i32)> = Vec::with_capacity(opts.buttons.len());
    let mut bx = win_w as i32 - margin;
    let by = win_h as i32 - margin - btn_h;
    for (label, _) in opts.buttons.iter().rev() {
        let tw = ctx.text.measure_width(label, 12.0, scale, FontRole::UiRegular);
        let bw = (tw + s(24)).max(s(75));
        bx -= bw;
        btn_rects.push((bx, by, bw, btn_h));
        bx -= s(8);
    }
    btn_rects.reverse();

    let typed_rect_y = margin
        + if band_h > 0 { band_h + gap } else { 0 }
        + (main_lines.len() as i32) * (lh_main + s(2))
        + if detail_lines.is_empty() {
            0
        } else {
            s(8) + (detail_lines.len() as i32) * (lh_det + s(2))
        }
        + s(28);
    let typed_rect = (margin + icon_sz + s(12), typed_rect_y, body_w, s(24));

    let paint = |modal: &mut ModalWindow<'_>,
                 text: &mut TextEngine,
                 pal: &Palette,
                 typed: &TextInput,
                 hovered_btn: Option<usize>| {
        modal.surf.clear(pal.dialog);
        let mut y = margin;
        if opts.kind == MsgKind::Danger {
            let bw = win_w as i32 - margin * 2;
            let br = pal.tile_rad(bw, band_h, scale);
            modern_ui::fill_rounded_rect(&mut modal.surf, margin, y, bw, band_h, br, pal.danger_band);
            let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiBold);
            draw_txt(&mut modal.surf, 
                text,
                margin + s(10),
                y + (band_h - lh) / 2 + asc,
                danger_banner,
                12.0,
                scale,
                FontRole::UiBold,
                (255, 255, 255),
            );
            y += band_h + gap;
        }
        let icon_kind = match opts.kind {
            MsgKind::Info => MsgIconKind::Info,
            MsgKind::Warning => MsgIconKind::Warning,
            MsgKind::Question => MsgIconKind::Question,
            MsgKind::Error | MsgKind::Danger => MsgIconKind::Error,
        };
        icons::draw_msg_icon(&mut modal.surf, text, margin, y, icon_sz, scale, icon_kind);

        let tx = margin + icon_sz + s(12);
        let mut ty = y;
        let (asc_m, _, _) = text.line_metrics(12.0, scale, main_role);
        let main_fg = if opts.kind == MsgKind::Danger {
            pal.danger_text
        } else {
            pal.text
        };
        for line in &main_lines {
            draw_txt(&mut modal.surf, text, tx, ty + asc_m, line, 12.0, scale, main_role, main_fg);
            ty += lh_main + s(2);
        }
        if !detail_lines.is_empty() {
            ty += s(8);
            let (asc_d, _, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
            for line in &detail_lines {
                if !line.is_empty() {
                    draw_txt(&mut modal.surf, 
                        text,
                        tx,
                        ty + asc_d,
                        line,
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                }
                ty += lh_det + s(2);
            }
        }
        if let Some(word) = opts.confirm_word {
            ty += s(6);
            let (asc_p, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let (p1, p3) = crate::i18n::format_confirm_prompt(word);
            draw_txt(&mut modal.surf, text, tx, ty + asc_p, p1, 12.0, scale, FontRole::UiRegular, pal.text);
            let w1 = text.measure_width(p1, 12.0, scale, FontRole::UiRegular);
            draw_txt(&mut modal.surf, 
                text,
                tx + w1,
                ty + asc_p,
                word,
                12.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let w2 = text.measure_width(word, 12.0, scale, FontRole::UiBold);
            draw_txt(&mut modal.surf, 
                text,
                tx + w1 + w2,
                ty + asc_p,
                p3,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            draw_text_input(
                &mut modal.surf,
                text,
                typed_rect,
                typed,
                true,
                false,
                Some(pal.danger_band),
                scale,
                pal,
            );
        }

        let yes_ok = opts
            .confirm_word
            .map(|w| typed.text.trim() == w)
            .unwrap_or(true);
        for (idx, ((label, ans), &rect)) in opts.buttons.iter().zip(btn_rects.iter()).enumerate() {
            let enabled = *ans != "yes" || yes_ok;
            let is_danger_yes = opts.kind == MsgKind::Danger && *ans == "yes";
            draw_button_toned(
                &mut modal.surf,
                text,
                rect,
                label,
                enabled,
                hovered_btn == Some(idx),
                *ans == default_id,
                is_danger_yes,
                scale,
                pal,
            );
        }
    };

    paint(&mut modal, ctx.text, ctx.pal, &typed, hovered_btn);
    modal.show_and_present();

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else {
            return None;
        };
        match ev {
            Event::Expose(e) if e.window == ctx.parent => {
                (ctx.on_parent_expose)();
            }
            Event::Expose(e) if e.window == modal.win && e.count == 0 => {
                modal.present();
            }
            Event::SelectionRequest(req) => {
                ctx.clip.handle_selection_request(ctx.conn, &req);
            }
            Event::SelectionClear(ev) => {
                ctx.clip.handle_selection_clear(&ev);
            }
            Event::ClientMessage(cm)
                if cm.window == modal.win
                    && cm.type_ == ctx.wm_protocols
                    && cm.data.as_data32()[0] == ctx.wm_delete =>
            {
                return None;
            }
            Event::MotionNotify(m) if m.event == modal.win => {
                let next_hov = btn_rects
                    .iter()
                    .position(|&r| pt_in(r, m.event_x as i32, m.event_y as i32));
                if opts.confirm_word.is_some()
                    && pt_in(typed_rect, m.event_x as i32, m.event_y as i32)
                {
                    ctx.cursors.set(ctx.conn, modal.win, CursorKind::Text);
                } else {
                    ctx.cursors.set(ctx.conn, modal.win, CursorKind::Arrow);
                }
                if next_hov != hovered_btn {
                    hovered_btn = next_hov;
                    paint(&mut modal, ctx.text, ctx.pal, &typed, hovered_btn);
                    modal.present();
                }
            }
            Event::ButtonRelease(b) if b.event == modal.win && b.detail == 1 => {
                if let Some(idx) = btn_rects
                    .iter()
                    .position(|&r| pt_in(r, b.event_x as i32, b.event_y as i32))
                {
                    let ans = opts.buttons[idx].1;
                    let yes_ok = opts
                        .confirm_word
                        .map(|w| typed.text.trim() == w)
                        .unwrap_or(true);
                    if ans == "yes" && !yes_ok {
                        continue;
                    }
                    return Some(ans.to_string());
                }
            }
            Event::KeyPress(k) if k.event == modal.win => {
                let ks = ctx
                    .pkeys
                    .shifted_keysym(k.detail, k.state.contains(KeyButMask::SHIFT));
                if ks == XK_ESCAPE {
                    return None;
                }
                if ks == XK_RETURN {
                    let yes_ok = opts
                        .confirm_word
                        .map(|w| typed.text.trim() == w)
                        .unwrap_or(true);
                    if default_id == "yes" && !yes_ok {
                        continue;
                    }
                    return Some(default_id.to_string());
                }
                if opts.confirm_word.is_some()
                    && handle_text_input_key(
                        &mut typed,
                        k.detail,
                        k.state,
                        ctx.pkeys,
                        ctx.clip,
                        ctx.conn,
                        modal.win,
                    )
                {
                    paint(&mut modal, ctx.text, ctx.pal, &typed, hovered_btn);
                    modal.present();
                }
            }
            _ => {}
        }
    }
}

// ====================================================================== 2. Edit Value Dialog

pub fn show_edit_value_dialog(
    ctx: &mut DialogCtx<'_>,
    name: &str,
    val: &Val,
    note: Option<&str>,
) -> Option<Val> {
    let kind = val.dialog_kind();
    let title = crate::i18n::tr(match kind {
        DialogKind::String | DialogKind::Double | DialogKind::GVariant => "Edit String",
        DialogKind::Bool | DialogKind::Dword => "Edit DWORD (32-bit) Value",
        DialogKind::Qword => "Edit QWORD (64-bit) Value",
        DialogKind::Multi => "Edit Multi-String",
    });

    let scale = ctx.scale;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let margin = s(12);
    let btn_h = s(26);
    let field_h = s(24);
    let is_num = matches!(kind, DialogKind::Dword | DialogKind::Qword | DialogKind::Bool);
    let is_multi = kind == DialogKind::Multi;

    let mut hex_base = matches!(kind, DialogKind::Dword | DialogKind::Qword);
    let initial_data = match kind {
        DialogKind::Bool => val.number().to_string(),
        DialogKind::Dword => format!("{:x}", (val.number() as u128 & 0xFFFF_FFFF) as u32),
        DialogKind::Qword => format!("{:x}", (val.number() as u128 & 0xFFFF_FFFF_FFFF_FFFF) as u64),
        DialogKind::Double | DialogKind::String => val.data_text(),
        DialogKind::GVariant => match val {
            Val::GVariant(g) => g.print_text(),
            Val::Json(j) => j.to_string(),
        },
        DialogKind::Multi => String::new(),
    };

    let default_name = crate::i18n::tr("(Default)");
    let name_in = TextInput::new(if name.is_empty() { default_name } else { name });
    let mut data_in = TextInput::new(initial_data);
    data_in.select_all();

    // Multi-line state for REG_MULTI_SZ
    let mut multi_lines: Vec<String> = if is_multi {
        let items: Vec<String> = val.items().into_iter().map(GVal::item_text).collect();
        if items.is_empty() {
            vec![String::new()]
        } else {
            items
        }
    } else {
        Vec::new()
    };
    let mut multi_row: usize = 0;
    let mut multi_col: usize = multi_lines.first().map(|l| l.chars().count()).unwrap_or(0);

    let hint = if kind == DialogKind::Bool {
        crate::i18n::tr("This is a boolean: 1 = true, 0 = false.").to_string()
    } else {
        let raw_tip = val.tooltip();
        crate::i18n::tr_dyn_or(&raw_tip).into_owned()
    };
    let note_tr = note.map(|n| crate::i18n::tr_dyn_or(n).into_owned());
    let full_note = match (hint.is_empty(), note_tr.as_deref()) {
        (true, None) => String::new(),
        (false, None) => hint,
        (true, Some(n)) => n.to_string(),
        (false, Some(n)) => format!("{hint}\n{n}"),
    };

    let lbl_val_name = crate::i18n::tr("Value name:");
    let lbl_val_data = crate::i18n::tr("Value data:");
    let lbl_base = crate::i18n::tr("Base");
    let lbl_hex = crate::i18n::tr("Hexadecimal");
    let lbl_dec = crate::i18n::tr("Decimal");
    let lbl_ok = crate::i18n::tr("OK");
    let lbl_cancel = crate::i18n::tr("Cancel");

    let ok_tw = ctx.text.measure_width(lbl_ok, 12.0, scale, FontRole::UiBold);
    let cancel_tw = ctx.text.measure_width(lbl_cancel, 12.0, scale, FontRole::UiRegular);
    let btn_w = (ok_tw.max(cancel_tw) + s(24)).max(s(78));
    let mut min_w = s(380).max(margin * 2 + btn_w * 2 + s(8));
    if is_num {
        let base_title_w = ctx.text.measure_width(lbl_base, 11.5, scale, FontRole::UiBold) + s(24);
        let hex_w = ctx.text.measure_width(lbl_hex, 12.0, scale, FontRole::UiRegular) + s(38);
        let dec_w = ctx.text.measure_width(lbl_dec, 12.0, scale, FontRole::UiRegular) + s(38);
        let base_min_w = base_title_w.max(hex_w).max(dec_w).max(s(134));
        min_w = min_w.max(margin * 2 + s(222) + base_min_w);
    }
    let win_w = min_w as u32;
    let note_lines = if full_note.is_empty() {
        Vec::new()
    } else {
        wrap_text(ctx.text, &full_note, win_w as i32 - margin * 2, 11.5, scale, FontRole::UiRegular)
    };
    let (_, _, lh_note) = ctx.text.line_metrics(11.5, scale, FontRole::UiRegular);
    let note_h = if note_lines.is_empty() {
        0
    } else {
        s(8) + note_lines.len() as i32 * (lh_note + s(2))
    };

    let data_section_h = if is_multi {
        s(200)
    } else if is_num {
        s(76)
    } else {
        s(46)
    };
    let win_h = (margin + s(46) + s(10) + data_section_h + note_h + s(14) + btn_h + margin) as u32;

    let Ok(mut modal) = ModalWindow::create(ctx, title, win_w, win_h) else {
        return None;
    };

    let name_rect = (margin, margin + s(18), win_w as i32 - margin * 2, field_h);
    let data_top = margin + s(54);
    let data_rect = if is_multi {
        (margin, data_top + s(18), win_w as i32 - margin * 2, s(180))
    } else if is_num {
        (margin, data_top + s(18), s(210), field_h)
    } else {
        (margin, data_top + s(18), win_w as i32 - margin * 2, field_h)
    };
    let base_rect = (margin + s(222), data_top, win_w as i32 - margin * 2 - s(222), s(68));
    let hex_radio_rect = (base_rect.0 + s(10), base_rect.1 + s(18), base_rect.2 - s(16), s(20));
    let dec_radio_rect = (base_rect.0 + s(10), base_rect.1 + s(40), base_rect.2 - s(16), s(20));

    let btn_y = win_h as i32 - margin - btn_h;
    let cancel_rect = (win_w as i32 - margin - btn_w, btn_y, btn_w, btn_h);
    let ok_rect = (cancel_rect.0 - s(8) - btn_w, btn_y, btn_w, btn_h);
    let mut hovered_btn: Option<usize> = None;

    let paint = |modal: &mut ModalWindow<'_>,
                 text: &mut TextEngine,
                 pal: &Palette,
                 data_in: &TextInput,
                 hex_base: bool,
                 multi_lines: &[String],
                 multi_row: usize,
                 multi_col: usize,
                 hovered_btn: Option<usize>| {
        modal.surf.clear(pal.dialog);
        let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        draw_txt(&mut modal.surf, 
            text,
            margin,
            margin + asc,
            lbl_val_name,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        draw_text_input(
            &mut modal.surf,
            text,
            name_rect,
            &name_in,
            false,
            true,
            None,
            scale,
            pal,
        );

        draw_txt(&mut modal.surf, 
            text,
            margin,
            data_top + asc,
            lbl_val_data,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        if is_multi {
            let px1 = scale.round().max(1.0) as i32;
            let r = pal.input_rad(data_rect.2, data_rect.3, scale);
            modern_ui::fill_rounded_rect(&mut modal.surf, data_rect.0, data_rect.1, data_rect.2, data_rect.3, r, pal.field);
            modern_ui::stroke_rounded_rect(&mut modal.surf, data_rect.0, data_rect.1, data_rect.2, data_rect.3, r, (1.5 * scale).round().max(1.0) as i32, pal.accent);
            let pad = s(5);
            let line_h = lh + s(3);
            let max_vis = ((data_rect.3 - pad * 2) / line_h).max(1) as usize;
            let start_row = multi_row.saturating_sub(max_vis - 1);
            for (vi, r) in (start_row..multi_lines.len().min(start_row + max_vis)).enumerate() {
                let ly = data_rect.1 + pad + vi as i32 * line_h;
                let line = &multi_lines[r];
                let el = text.elide_right(line, data_rect.2 - pad * 2, 12.0, scale, FontRole::UiRegular);
                draw_txt(&mut modal.surf, 
                    text,
                    data_rect.0 + pad,
                    ly + asc,
                    &el,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.field_text,
                );
                if r == multi_row {
                    let b = line
                        .char_indices()
                        .nth(multi_col)
                        .map(|(idx, _)| idx)
                        .unwrap_or(line.len());
                    let cx = data_rect.0 + pad + text.measure_width(&line[..b], 12.0, scale, FontRole::UiRegular);
                    modal.surf.fill_rect(
                        cx.clamp(data_rect.0 + pad, (data_rect.0 + data_rect.2 - pad).max(data_rect.0 + pad)),
                        ly,
                        px1,
                        lh,
                        pal.field_text,
                    );
                }
            }
        } else {
            draw_text_input(
                &mut modal.surf,
                text,
                data_rect,
                data_in,
                true,
                false,
                None,
                scale,
                pal,
            );
            if is_num {
                draw_group_box(&mut modal.surf, text, base_rect, lbl_base, scale, pal);
                draw_radio(
                    &mut modal.surf,
                    text,
                    hex_radio_rect.0,
                    hex_radio_rect.1,
                    hex_base,
                    lbl_hex,
                    scale,
                    pal,
                );
                draw_radio(
                    &mut modal.surf,
                    text,
                    dec_radio_rect.0,
                    dec_radio_rect.1,
                    !hex_base,
                    lbl_dec,
                    scale,
                    pal,
                );
            }
        }

        if !note_lines.is_empty() {
            let mut ny = data_top + data_section_h + s(4);
            let (asc_n, _, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
            for line in &note_lines {
                draw_txt(&mut modal.surf, 
                    text,
                    margin,
                    ny + asc_n,
                    line,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                ny += lh_note + s(2);
            }
        }

        draw_button(
            &mut modal.surf,
            text,
            ok_rect,
            lbl_ok,
            true,
            hovered_btn == Some(0),
            true,
            scale,
            pal,
        );
        draw_button(
            &mut modal.surf,
            text,
            cancel_rect,
            lbl_cancel,
            true,
            hovered_btn == Some(1),
            false,
            scale,
            pal,
        );
    };

    paint(
        &mut modal,
        ctx.text,
        ctx.pal,
        &data_in,
        hex_base,
        &multi_lines,
        multi_row,
        multi_col,
        hovered_btn,
    );
    modal.show_and_present();

    let try_parse = |data_in: &TextInput, hex_base: bool, multi_lines: &[String]| -> Result<Val, values::BadValue> {
        let base = if hex_base { 16 } else { 10 };
        match kind {
            DialogKind::String => Ok(Val::of_gval(GVal::Str(data_in.text.clone()))),
            DialogKind::Double => Ok(Val::of_gval(GVal::Double(values::parse_double(&data_in.text)?))),
            DialogKind::Bool => {
                let n = values::parse_int(&data_in.text, "u", base)?;
                if n != 0 && n != 1 {
                    return Err(values::BadValue(
                        crate::i18n::tr("This value is a boolean: type 1 (true) or 0 (false).").into(),
                    ));
                }
                Ok(Val::of_gval(GVal::Bool(n != 0)))
            }
            DialogKind::Dword | DialogKind::Qword => {
                let sig = val.sig();
                let n = values::parse_int(&data_in.text, &sig, base)?;
                Ok(Val::of_gval(GVal::from_int_sig(&sig, n)?))
            }
            DialogKind::Multi => {
                let refs: Vec<&str> = multi_lines.iter().map(String::as_str).collect();
                values::multi_from_lines(&refs, Some(val))
            }
            DialogKind::GVariant => values::gvariant_from_text(&data_in.text, &val.sig()),
        }
    };

    let switch_base = |new_hex: bool, hex_base: &mut bool, data_in: &mut TextInput| {
        if *hex_base == new_hex {
            return;
        }
        let sig = if kind == DialogKind::Bool {
            "u".to_string()
        } else {
            val.sig()
        };
        let old_base = if *hex_base { 16 } else { 10 };
        let parsed = if data_in.text.trim().is_empty() {
            Ok(0)
        } else {
            values::parse_int(&data_in.text, &sig, old_base)
        };
        if let Ok(n) = parsed {
            let next = if new_hex {
                if kind == DialogKind::Qword {
                    format!("{:x}", (n as u128 & 0xFFFF_FFFF_FFFF_FFFF) as u64)
                } else {
                    format!("{:x}", (n as u128 & 0xFFFF_FFFF) as u32)
                }
            } else {
                n.to_string()
            };
            data_in.set_text(next);
        }
        *hex_base = new_hex;
    };

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else {
            return None;
        };
        match ev {
            Event::Expose(e) if e.window == ctx.parent => {
                (ctx.on_parent_expose)();
            }
            Event::Expose(e) if e.window == modal.win && e.count == 0 => {
                modal.present();
            }
            Event::SelectionRequest(req) => {
                ctx.clip.handle_selection_request(ctx.conn, &req);
            }
            Event::SelectionClear(ev) => {
                ctx.clip.handle_selection_clear(&ev);
            }
            Event::ClientMessage(cm)
                if cm.window == modal.win
                    && cm.type_ == ctx.wm_protocols
                    && cm.data.as_data32()[0] == ctx.wm_delete =>
            {
                return None;
            }
            Event::MotionNotify(m) if m.event == modal.win => {
                let x = m.event_x as i32;
                let y = m.event_y as i32;
                if pt_in(data_rect, x, y) {
                    ctx.cursors.set(ctx.conn, modal.win, CursorKind::Text);
                } else {
                    ctx.cursors.set(ctx.conn, modal.win, CursorKind::Arrow);
                }
                let next_hov = if pt_in(ok_rect, x, y) {
                    Some(0)
                } else if pt_in(cancel_rect, x, y) {
                    Some(1)
                } else {
                    None
                };
                if next_hov != hovered_btn {
                    hovered_btn = next_hov;
                    paint(
                        &mut modal,
                        ctx.text,
                        ctx.pal,
                        &data_in,
                        hex_base,
                        &multi_lines,
                        multi_row,
                        multi_col,
                        hovered_btn,
                    );
                    modal.present();
                }
            }
            Event::ButtonRelease(b) if b.event == modal.win && b.detail == 1 => {
                let x = b.event_x as i32;
                let y = b.event_y as i32;
                if pt_in(cancel_rect, x, y) {
                    return None;
                }
                if pt_in(ok_rect, x, y) {
                    match try_parse(&data_in, hex_base, &multi_lines) {
                        Ok(v) => return Some(v),
                        Err(err) => {
                            let mut err_ctx = DialogCtx {
                                conn: ctx.conn,
                                screen_num: ctx.screen_num,
                                parent: modal.win,
                                text: ctx.text,
                                clip: ctx.clip,
                                cursors: ctx.cursors,
                                scale: ctx.scale,
                                pal: ctx.pal,
                                pkeys: ctx.pkeys,
                                wm_delete: ctx.wm_delete,
                                wm_protocols: ctx.wm_protocols,
                                wm_icon: ctx.wm_icon,
                                on_parent_expose: &mut || {
                                    modal.present();
                                },
                            };
                            let err_msg = crate::i18n::tr_dyn_or(&err.0).into_owned();
                            show_message_dialog(
                                &mut err_ctx,
                                &MsgOpts {
                                    title,
                                    text: &err_msg,
                                    kind: MsgKind::Warning,
                                    buttons: &[(lbl_ok, "ok")],
                                    detail: None,
                                    default_ans: Some("ok"),
                                    confirm_word: None,
                                },
                            );
                            modal.present();
                        }
                    }
                } else if is_num && pt_in(hex_radio_rect, x, y) {
                    switch_base(true, &mut hex_base, &mut data_in);
                    paint(
                        &mut modal,
                        ctx.text,
                        ctx.pal,
                        &data_in,
                        hex_base,
                        &multi_lines,
                        multi_row,
                        multi_col,
                        hovered_btn,
                    );
                    modal.present();
                } else if is_num && pt_in(dec_radio_rect, x, y) {
                    switch_base(false, &mut hex_base, &mut data_in);
                    paint(
                        &mut modal,
                        ctx.text,
                        ctx.pal,
                        &data_in,
                        hex_base,
                        &multi_lines,
                        multi_row,
                        multi_col,
                        hovered_btn,
                    );
                    modal.present();
                }
            }
            Event::KeyPress(k) if k.event == modal.win => {
                let ctrl = k.state.contains(KeyButMask::CONTROL);
                let shift = k.state.contains(KeyButMask::SHIFT);
                let ks = ctx.pkeys.shifted_keysym(k.detail, shift);
                if ks == XK_ESCAPE {
                    return None;
                }
                if ks == XK_RETURN && (!is_multi || ctrl) {
                    match try_parse(&data_in, hex_base, &multi_lines) {
                        Ok(v) => return Some(v),
                        Err(err) => {
                            let mut err_ctx = DialogCtx {
                                conn: ctx.conn,
                                screen_num: ctx.screen_num,
                                parent: modal.win,
                                text: ctx.text,
                                clip: ctx.clip,
                                cursors: ctx.cursors,
                                scale: ctx.scale,
                                pal: ctx.pal,
                                pkeys: ctx.pkeys,
                                wm_delete: ctx.wm_delete,
                                wm_protocols: ctx.wm_protocols,
                                wm_icon: ctx.wm_icon,
                                on_parent_expose: &mut || {
                                    modal.present();
                                },
                            };
                            let err_msg = crate::i18n::tr_dyn_or(&err.0).into_owned();
                            show_message_dialog(
                                &mut err_ctx,
                                &MsgOpts {
                                    title,
                                    text: &err_msg,
                                    kind: MsgKind::Warning,
                                    buttons: &[(lbl_ok, "ok")],
                                    detail: None,
                                    default_ans: Some("ok"),
                                    confirm_word: None,
                                },
                            );
                            modal.present();
                        }
                    }
                    continue;
                }
                if is_multi {
                    let changed = handle_multi_key(
                        &mut multi_lines,
                        &mut multi_row,
                        &mut multi_col,
                        k.detail,
                        k.state,
                        ctx.pkeys,
                        ctx.clip,
                        ctx.conn,
                        modal.win,
                    );
                    if changed {
                        paint(
                            &mut modal,
                            ctx.text,
                            ctx.pal,
                            &data_in,
                            hex_base,
                            &multi_lines,
                            multi_row,
                            multi_col,
                            hovered_btn,
                        );
                        modal.present();
                    }
                } else if handle_text_input_key(
                    &mut data_in,
                    k.detail,
                    k.state,
                    ctx.pkeys,
                    ctx.clip,
                    ctx.conn,
                    modal.win,
                ) {
                    paint(
                        &mut modal,
                        ctx.text,
                        ctx.pal,
                        &data_in,
                        hex_base,
                        &multi_lines,
                        multi_row,
                        multi_col,
                        hovered_btn,
                    );
                    modal.present();
                }
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_multi_key(
    lines: &mut Vec<String>,
    row: &mut usize,
    col: &mut usize,
    detail: u8,
    state: KeyButMask,
    pkeys: &PhysicalKeys,
    clip: &mut ClipboardManager,
    conn: &RustConnection,
    win: Window,
) -> bool {
    if lines.is_empty() {
        lines.push(String::new());
    }
    *row = (*row).min(lines.len() - 1);
    let ctrl = state.contains(KeyButMask::CONTROL);
    let shift = state.contains(KeyButMask::SHIFT);
    let ks = pkeys.shifted_keysym(detail, shift);
    let base_ks = pkeys.group0_keysym(detail);

    if ctrl && matches!(base_ks, 0x76 | 0x56) {
        if let Some(pasted) = clip.read_text(conn, win, false, Duration::from_millis(150)) {
            for (i, part) in pasted.replace('\r', "").split('\n').enumerate() {
                if i > 0 {
                    let b = char_byte(&lines[*row], *col);
                    let tail = lines[*row].split_off(b);
                    *row += 1;
                    lines.insert(*row, tail);
                    *col = 0;
                }
                let b = char_byte(&lines[*row], *col);
                lines[*row].insert_str(b, part);
                *col += part.chars().count();
            }
            return true;
        }
        return false;
    }

    match ks {
        XK_RETURN => {
            let b = char_byte(&lines[*row], *col);
            let tail = lines[*row].split_off(b);
            *row += 1;
            lines.insert(*row, tail);
            *col = 0;
            true
        }
        XK_BACKSPACE => {
            if *col > 0 {
                let s = char_byte(&lines[*row], *col - 1);
                let e = char_byte(&lines[*row], *col);
                lines[*row].replace_range(s..e, "");
                *col -= 1;
            } else if *row > 0 {
                let cur = lines.remove(*row);
                *row -= 1;
                *col = lines[*row].chars().count();
                lines[*row].push_str(&cur);
            }
            true
        }
        XK_DELETE => {
            let len = lines[*row].chars().count();
            if *col < len {
                let s = char_byte(&lines[*row], *col);
                let e = char_byte(&lines[*row], *col + 1);
                lines[*row].replace_range(s..e, "");
            } else if *row + 1 < lines.len() {
                let next = lines.remove(*row + 1);
                lines[*row].push_str(&next);
            }
            true
        }
        XK_UP => {
            if *row > 0 {
                *row -= 1;
                *col = (*col).min(lines[*row].chars().count());
            }
            true
        }
        XK_DOWN => {
            if *row + 1 < lines.len() {
                *row += 1;
                *col = (*col).min(lines[*row].chars().count());
            }
            true
        }
        XK_LEFT => {
            if *col > 0 {
                *col -= 1;
            } else if *row > 0 {
                *row -= 1;
                *col = lines[*row].chars().count();
            }
            true
        }
        XK_RIGHT => {
            let len = lines[*row].chars().count();
            if *col < len {
                *col += 1;
            } else if *row + 1 < lines.len() {
                *row += 1;
                *col = 0;
            }
            true
        }
        XK_HOME => {
            *col = 0;
            true
        }
        XK_END => {
            *col = lines[*row].chars().count();
            true
        }
        _ => {
            if let Some(ch) = typed_char(pkeys, detail, state) {
                let b = char_byte(&lines[*row], *col);
                let mut buf = [0u8; 4];
                lines[*row].insert_str(b, ch.encode_utf8(&mut buf));
                *col += 1;
                true
            } else {
                false
            }
        }
    }
}

fn char_byte(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(s.len())
}

// ====================================================================== 3. Find Dialog

pub fn show_find_dialog(ctx: &mut DialogCtx<'_>, initial: &FindOptions) -> Option<FindOptions> {
    let scale = ctx.scale;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let margin = s(12);
    let lbl_what = crate::i18n::tr("Find what:");
    let lbl_look = crate::i18n::tr("Look at");
    let lbl_keys = crate::i18n::tr("Keys");
    let lbl_vals = crate::i18n::tr("Values");
    let lbl_data = crate::i18n::tr("Data");
    let lbl_whole = crate::i18n::tr("Match whole string only");
    let lbl_next = crate::i18n::tr("Find Next");
    let lbl_cancel = crate::i18n::tr("Cancel");

    let next_tw = ctx.text.measure_width(lbl_next, 12.0, scale, FontRole::UiBold);
    let cancel_tw = ctx.text.measure_width(lbl_cancel, 12.0, scale, FontRole::UiRegular);
    let btn_w = (next_tw.max(cancel_tw) + s(24)).max(s(88));
    let lab_w = ctx.text.measure_width(lbl_what, 12.0, scale, FontRole::UiRegular) + s(8);
    let whole_tw = ctx.text.measure_width(lbl_whole, 12.0, scale, FontRole::UiRegular);
    let keys_tw = ctx.text.measure_width(lbl_keys, 12.0, scale, FontRole::UiRegular);
    let vals_tw = ctx.text.measure_width(lbl_vals, 12.0, scale, FontRole::UiRegular);
    let data_tw = ctx.text.measure_width(lbl_data, 12.0, scale, FontRole::UiRegular);
    let look_tw = ctx.text.measure_width(lbl_look, 11.5, scale, FontRole::UiBold);
    let chk_min_w = s(44) + whole_tw.max(keys_tw).max(vals_tw).max(data_tw).max(look_tw);
    let left_w = (lab_w + s(130)).max(chk_min_w).max(s(278));
    let win_w = (margin * 2 + left_w + s(10) + btn_w).max(s(400)) as u32;
    let win_h = s(185) as u32;

    let Ok(mut modal) = ModalWindow::create(ctx, crate::i18n::tr("Find"), win_w, win_h) else {
        return None;
    };

    let mut what = TextInput::new(&initial.text);
    what.select_all();
    let mut keys = initial.keys;
    let mut values = initial.values;
    let mut data = initial.data;
    let mut whole = initial.whole;
    let mut hovered_btn: Option<usize> = None;

    let btn_h = s(26);
    let btn_x = win_w as i32 - margin - btn_w;
    let next_rect = (btn_x, margin, btn_w, btn_h);
    let cancel_rect = (btn_x, margin + btn_h + s(6), btn_w, btn_h);

    let input_rect = (margin + lab_w, margin, (left_w - lab_w).max(s(120)), s(24));
    let grp_rect = (margin, margin + s(32), left_w, s(92));
    let chk_keys = (grp_rect.0 + s(10), grp_rect.1 + s(18), grp_rect.2 - s(20), s(22));
    let chk_vals = (grp_rect.0 + s(10), grp_rect.1 + s(40), grp_rect.2 - s(20), s(22));
    let chk_data = (grp_rect.0 + s(10), grp_rect.1 + s(62), grp_rect.2 - s(20), s(22));
    let chk_whole = (margin, grp_rect.1 + grp_rect.3 + s(10), left_w, s(22));

    let paint = |modal: &mut ModalWindow<'_>,
                 text: &mut TextEngine,
                 pal: &Palette,
                 what: &TextInput,
                 keys: bool,
                 values: bool,
                 data: bool,
                 whole: bool,
                 hovered_btn: Option<usize>| {
        modal.surf.clear(pal.dialog);
        let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        draw_txt(&mut modal.surf, 
            text,
            margin,
            input_rect.1 + (input_rect.3 - lh) / 2 + asc,
            lbl_what,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        draw_text_input(&mut modal.surf, text, input_rect, what, true, false, None, scale, pal);

        draw_group_box(&mut modal.surf, text, grp_rect, lbl_look, scale, pal);
        draw_checkbox(&mut modal.surf, text, chk_keys.0, chk_keys.1, keys, lbl_keys, scale, pal);
        draw_checkbox(&mut modal.surf, text, chk_vals.0, chk_vals.1, values, lbl_vals, scale, pal);
        draw_checkbox(&mut modal.surf, text, chk_data.0, chk_data.1, data, lbl_data, scale, pal);
        draw_checkbox(
            &mut modal.surf,
            text,
            chk_whole.0,
            chk_whole.1,
            whole,
            lbl_whole,
            scale,
            pal,
        );

        let can_find = !what.text.trim().is_empty() && (keys || values || data);
        draw_button(
            &mut modal.surf,
            text,
            next_rect,
            lbl_next,
            can_find,
            hovered_btn == Some(0),
            true,
            scale,
            pal,
        );
        draw_button(
            &mut modal.surf,
            text,
            cancel_rect,
            lbl_cancel,
            true,
            hovered_btn == Some(1),
            false,
            scale,
            pal,
        );
    };

    paint(&mut modal, ctx.text, ctx.pal, &what, keys, values, data, whole, hovered_btn);
    modal.show_and_present();

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else {
            return None;
        };
        match ev {
            Event::Expose(e) if e.window == ctx.parent => (ctx.on_parent_expose)(),
            Event::Expose(e) if e.window == modal.win && e.count == 0 => modal.present(),
            Event::SelectionRequest(req) => { let _ = ctx.clip.handle_selection_request(ctx.conn, &req); }
            Event::SelectionClear(ev) => ctx.clip.handle_selection_clear(&ev),
            Event::ClientMessage(cm)
                if cm.window == modal.win
                    && cm.type_ == ctx.wm_protocols
                    && cm.data.as_data32()[0] == ctx.wm_delete =>
            {
                return None;
            }
            Event::MotionNotify(m) if m.event == modal.win => {
                let x = m.event_x as i32;
                let y = m.event_y as i32;
                if pt_in(input_rect, x, y) {
                    ctx.cursors.set(ctx.conn, modal.win, CursorKind::Text);
                } else {
                    ctx.cursors.set(ctx.conn, modal.win, CursorKind::Arrow);
                }
                let next = if pt_in(next_rect, x, y) {
                    Some(0)
                } else if pt_in(cancel_rect, x, y) {
                    Some(1)
                } else {
                    None
                };
                if next != hovered_btn {
                    hovered_btn = next;
                    paint(&mut modal, ctx.text, ctx.pal, &what, keys, values, data, whole, hovered_btn);
                    modal.present();
                }
            }
            Event::ButtonRelease(b) if b.event == modal.win && b.detail == 1 => {
                let x = b.event_x as i32;
                let y = b.event_y as i32;
                if pt_in(cancel_rect, x, y) {
                    return None;
                }
                if pt_in(next_rect, x, y) {
                    if !what.text.trim().is_empty() && (keys || values || data) {
                        return Some(FindOptions {
                            text: what.text.trim().to_string(),
                            keys,
                            values,
                            data,
                            whole,
                        });
                    }
                } else if pt_in(chk_keys, x, y) {
                    keys = !keys;
                } else if pt_in(chk_vals, x, y) {
                    values = !values;
                } else if pt_in(chk_data, x, y) {
                    data = !data;
                } else if pt_in(chk_whole, x, y) {
                    whole = !whole;
                } else {
                    continue;
                }
                paint(&mut modal, ctx.text, ctx.pal, &what, keys, values, data, whole, hovered_btn);
                modal.present();
            }
            Event::KeyPress(k) if k.event == modal.win => {
                let ks = ctx
                    .pkeys
                    .shifted_keysym(k.detail, k.state.contains(KeyButMask::SHIFT));
                if ks == XK_ESCAPE {
                    return None;
                }
                if ks == XK_RETURN {
                    if !what.text.trim().is_empty() && (keys || values || data) {
                        return Some(FindOptions {
                            text: what.text.trim().to_string(),
                            keys,
                            values,
                            data,
                            whole,
                        });
                    }
                    continue;
                }
                if is_alt_chord(k.state) {
                    match find_mnemonic(ctx.pkeys.group0_keysym(k.detail)) {
                        Some(FindMnemonic::Keys) => keys = !keys,
                        Some(FindMnemonic::Values) => values = !values,
                        Some(FindMnemonic::Data) => data = !data,
                        Some(FindMnemonic::Whole) => whole = !whole,
                        Some(FindMnemonic::FindNext) => {
                            if !what.text.trim().is_empty() && (keys || values || data) {
                                return Some(FindOptions {
                                    text: what.text.trim().to_string(),
                                    keys,
                                    values,
                                    data,
                                    whole,
                                });
                            }
                            continue;
                        }
                        None => continue,
                    }
                    paint(&mut modal, ctx.text, ctx.pal, &what, keys, values, data, whole, hovered_btn);
                    modal.present();
                    continue;
                }
                if handle_text_input_key(
                    &mut what,
                    k.detail,
                    k.state,
                    ctx.pkeys,
                    ctx.clip,
                    ctx.conn,
                    modal.win,
                ) {
                    paint(&mut modal, ctx.text, ctx.pal, &what, keys, values, data, whole, hovered_btn);
                    modal.present();
                }
            }
            _ => {}
        }
    }
}

// ====================================================================== 4. Single-Line Input Dialog (Add Favorite / File Path)

pub fn show_prompt_dialog(
    ctx: &mut DialogCtx<'_>,
    title: &str,
    label: &str,
    initial: &str,
    ok_label: &str,
) -> Option<String> {
    let scale = ctx.scale;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let margin = s(12);
    let cancel_label = crate::i18n::tr("Cancel");
    let ok_tw = ctx.text.measure_width(ok_label, 12.0, scale, FontRole::UiBold);
    let cancel_tw = ctx.text.measure_width(cancel_label, 12.0, scale, FontRole::UiRegular);
    let btn_w = (ok_tw.max(cancel_tw) + s(24)).max(s(78));
    let lbl_tw = ctx.text.measure_width(label, 12.0, scale, FontRole::UiRegular);
    let win_w = (margin * 2 + btn_w * 2 + s(8))
        .max(lbl_tw + margin * 2)
        .max(s(380)) as u32;
    let win_h = s(112) as u32;
    let Ok(mut modal) = ModalWindow::create(ctx, title, win_w, win_h) else {
        return None;
    };
    let mut input = TextInput::new(initial);
    input.select_all();
    let input_rect = (margin, margin + s(20), win_w as i32 - margin * 2, s(24));
    let btn_h = s(26);
    let by = win_h as i32 - margin - btn_h;
    let cancel_rect = (win_w as i32 - margin - btn_w, by, btn_w, btn_h);
    let ok_rect = (cancel_rect.0 - s(8) - btn_w, by, btn_w, btn_h);
    let mut hovered: Option<usize> = None;

    let paint = |modal: &mut ModalWindow<'_>, text: &mut TextEngine, pal: &Palette, input: &TextInput, hov: Option<usize>| {
        modal.surf.clear(pal.dialog);
        let (asc, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        draw_txt(&mut modal.surf, text, margin, margin + asc, label, 12.0, scale, FontRole::UiRegular, pal.text);
        draw_text_input(&mut modal.surf, text, input_rect, input, true, false, None, scale, pal);
        draw_button(&mut modal.surf, text, ok_rect, ok_label, !input.text.trim().is_empty(), hov == Some(0), true, scale, pal);
        draw_button(&mut modal.surf, text, cancel_rect, cancel_label, true, hov == Some(1), false, scale, pal);
    };

    paint(&mut modal, ctx.text, ctx.pal, &input, hovered);
    modal.show_and_present();

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else {
            return None;
        };
        match ev {
            Event::Expose(e) if e.window == ctx.parent => (ctx.on_parent_expose)(),
            Event::Expose(e) if e.window == modal.win && e.count == 0 => modal.present(),
            Event::SelectionRequest(req) => { let _ = ctx.clip.handle_selection_request(ctx.conn, &req); }
            Event::SelectionClear(ev) => ctx.clip.handle_selection_clear(&ev),
            Event::ClientMessage(cm)
                if cm.window == modal.win
                    && cm.type_ == ctx.wm_protocols
                    && cm.data.as_data32()[0] == ctx.wm_delete =>
            {
                return None;
            }
            Event::MotionNotify(m) if m.event == modal.win => {
                let x = m.event_x as i32;
                let y = m.event_y as i32;
                let next = if pt_in(ok_rect, x, y) {
                    Some(0)
                } else if pt_in(cancel_rect, x, y) {
                    Some(1)
                } else {
                    None
                };
                if next != hovered {
                    hovered = next;
                    paint(&mut modal, ctx.text, ctx.pal, &input, hovered);
                    modal.present();
                }
            }
            Event::ButtonRelease(b) if b.event == modal.win && b.detail == 1 => {
                let x = b.event_x as i32;
                let y = b.event_y as i32;
                if pt_in(cancel_rect, x, y) {
                    return None;
                }
                if pt_in(ok_rect, x, y) && !input.text.trim().is_empty() {
                    return Some(input.text.trim().to_string());
                }
            }
            Event::KeyPress(k) if k.event == modal.win => {
                let ks = ctx.pkeys.shifted_keysym(k.detail, k.state.contains(KeyButMask::SHIFT));
                if ks == XK_ESCAPE {
                    return None;
                }
                if ks == XK_RETURN {
                    if !input.text.trim().is_empty() {
                        return Some(input.text.trim().to_string());
                    }
                    continue;
                }
                if handle_text_input_key(&mut input, k.detail, k.state, ctx.pkeys, ctx.clip, ctx.conn, modal.win) {
                    paint(&mut modal, ctx.text, ctx.pal, &input, hovered);
                    modal.present();
                }
            }
            _ => {}
        }
    }
}

// ====================================================================== 5. Remove Favorites Dialog

pub fn show_remove_favorites_dialog(ctx: &mut DialogCtx<'_>, names: &[String]) -> Option<Vec<String>> {
    let scale = ctx.scale;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let margin = s(12);
    let lbl_ok = crate::i18n::tr("OK");
    let lbl_cancel = crate::i18n::tr("Cancel");
    let lbl_prompt = crate::i18n::tr("Select Favorite(s):");
    let ok_tw = ctx.text.measure_width(lbl_ok, 12.0, scale, FontRole::UiBold);
    let cancel_tw = ctx.text.measure_width(lbl_cancel, 12.0, scale, FontRole::UiRegular);
    let btn_w = (ok_tw.max(cancel_tw) + s(24)).max(s(78));
    let win_w = (margin * 2 + btn_w * 2 + s(8)).max(s(340)) as u32;
    let win_h = s(240) as u32;
    let Ok(mut modal) = ModalWindow::create(ctx, crate::i18n::tr("Remove Favorites"), win_w, win_h) else {
        return None;
    };
    let list_rect = (margin, margin + s(20), win_w as i32 - margin * 2, s(156));
    let row_h = s(20);
    let btn_h = s(26);
    let by = win_h as i32 - margin - btn_h;
    let cancel_rect = (win_w as i32 - margin - btn_w, by, btn_w, btn_h);
    let ok_rect = (cancel_rect.0 - s(8) - btn_w, by, btn_w, btn_h);

    let mut selected: BTreeSet<usize> = BTreeSet::new();
    let mut hovered: Option<usize> = None;

    let paint = |modal: &mut ModalWindow<'_>, text: &mut TextEngine, pal: &Palette, sel: &BTreeSet<usize>, hov: Option<usize>| {
        modal.surf.clear(pal.dialog);
        let px1 = scale.round().max(1.0) as i32;
        let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        draw_txt(&mut modal.surf, text, margin, margin + asc, lbl_prompt, 12.0, scale, FontRole::UiRegular, pal.text);
        let r = pal.tile_rad(list_rect.2, list_rect.3, scale);
        modern_ui::fill_rounded_rect(&mut modal.surf, list_rect.0, list_rect.1, list_rect.2, list_rect.3, r, pal.field);
        for (idx, name) in names.iter().enumerate() {
            let ry = list_rect.1 + px1 + idx as i32 * row_h;
            if ry + row_h > list_rect.1 + list_rect.3 - px1 {
                break;
            }
            let fg = if sel.contains(&idx) {
                let pr = pal.rad(5, list_rect.2 - s(8), row_h - s(2), scale);
                modern_ui::fill_rounded_rect(&mut modal.surf, list_rect.0 + s(4), ry + s(1), list_rect.2 - s(8), row_h - s(2), pr, pal.row_sel);
                pal.row_sel_text
            } else {
                if idx % 2 == 1 {
                    modal.surf.fill_rect(list_rect.0 + px1, ry, list_rect.2 - px1 * 2, row_h, pal.row_alt);
                }
                pal.field_text
            };
            let el = text.elide_right(name, list_rect.2 - s(14), 12.0, scale, FontRole::UiRegular);
            draw_txt(&mut modal.surf, text, list_rect.0 + s(8), ry + (row_h - lh) / 2 + asc, &el, 12.0, scale, FontRole::UiRegular, fg);
        }
        modern_ui::stroke_rounded_rect(&mut modal.surf, list_rect.0, list_rect.1, list_rect.2, list_rect.3, r, px1, pal.field_border);
        draw_button(&mut modal.surf, text, ok_rect, lbl_ok, !sel.is_empty(), hov == Some(0), true, scale, pal);
        draw_button(&mut modal.surf, text, cancel_rect, lbl_cancel, true, hov == Some(1), false, scale, pal);
    };

    paint(&mut modal, ctx.text, ctx.pal, &selected, hovered);
    modal.show_and_present();

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else {
            return None;
        };
        match ev {
            Event::Expose(e) if e.window == ctx.parent => (ctx.on_parent_expose)(),
            Event::Expose(e) if e.window == modal.win && e.count == 0 => modal.present(),
            Event::ClientMessage(cm)
                if cm.window == modal.win
                    && cm.type_ == ctx.wm_protocols
                    && cm.data.as_data32()[0] == ctx.wm_delete =>
            {
                return None;
            }
            Event::MotionNotify(m) if m.event == modal.win => {
                let x = m.event_x as i32;
                let y = m.event_y as i32;
                let next = if pt_in(ok_rect, x, y) {
                    Some(0)
                } else if pt_in(cancel_rect, x, y) {
                    Some(1)
                } else {
                    None
                };
                if next != hovered {
                    hovered = next;
                    paint(&mut modal, ctx.text, ctx.pal, &selected, hovered);
                    modal.present();
                }
            }
            Event::ButtonRelease(b) if b.event == modal.win && b.detail == 1 => {
                let x = b.event_x as i32;
                let y = b.event_y as i32;
                if pt_in(cancel_rect, x, y) {
                    return None;
                }
                if pt_in(ok_rect, x, y) {
                    let chosen: Vec<String> = selected.iter().filter_map(|&i| names.get(i).cloned()).collect();
                    return Some(chosen);
                }
                if pt_in(list_rect, x, y) {
                    let idx = ((y - list_rect.1) / row_h).max(0) as usize;
                    if idx < names.len() {
                        if b.state.contains(KeyButMask::CONTROL) {
                            if !selected.remove(&idx) {
                                selected.insert(idx);
                            }
                        } else {
                            selected.clear();
                            selected.insert(idx);
                        }
                        paint(&mut modal, ctx.text, ctx.pal, &selected, hovered);
                        modal.present();
                    }
                }
            }
            Event::KeyPress(k) if k.event == modal.win => {
                let ks = ctx.pkeys.shifted_keysym(k.detail, k.state.contains(KeyButMask::SHIFT));
                if ks == XK_ESCAPE {
                    return None;
                }
                if ks == XK_RETURN || ks == XK_SPACE {
                    let chosen: Vec<String> = selected.iter().filter_map(|&i| names.get(i).cloned()).collect();
                    if !chosen.is_empty() {
                        return Some(chosen);
                    }
                }
            }
            _ => {}
        }
    }
}

// ====================================================================== 6. Changes Dialog (Undo Journal)

fn shorten(opt: Option<&str>, max_chars: usize) -> String {
    let Some(s) = opt else {
        return crate::i18n::tr("(none)").into();
    };
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('\u{2026}');
        out
    }
}

/// Show Edit > Changes dialog. Returns `true` if the user clicked "Undo last change".
pub fn show_changes_dialog(ctx: &mut DialogCtx<'_>, entries: &[JournalEntry]) -> bool {
    let scale = ctx.scale;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let margin = s(12);
    let lbl_undo = crate::i18n::tr("Undo last change");
    let lbl_close = crate::i18n::tr("Close");
    let btn_h = s(26);
    let close_w = (ctx.text.measure_width(lbl_close, 12.0, scale, FontRole::UiBold) + s(24)).max(s(80));
    let undo_w = (ctx.text.measure_width(lbl_undo, 12.0, scale, FontRole::UiRegular) + s(24)).max(s(136));
    let win_w = (margin * 2 + close_w + s(8) + undo_w + s(40)).max(s(780)) as u32;
    let win_h = s(400) as u32;
    let Ok(mut modal) = ModalWindow::create(ctx, crate::i18n::tr("Changes"), win_w, win_h) else {
        return false;
    };

    let (_, _, lh_intro) = ctx.text.line_metrics(11.5, scale, FontRole::UiRegular);
    let intro_lines = wrap_text(
        ctx.text,
        crate::i18n::tr("Every change made with the Registry Editor, newest first. The old value was saved before each change; Undo puts back the newest change that is not undone yet."),
        win_w as i32 - margin * 2,
        11.5,
        scale,
        FontRole::UiRegular,
    );
    let intro_h = (intro_lines.len() as i32 * (lh_intro + s(2))).max(s(28));
    let by = win_h as i32 - margin - btn_h;
    let close_rect = (win_w as i32 - margin - close_w, by, close_w, btn_h);
    let undo_rect = (close_rect.0 - s(8) - undo_w, by, undo_w, btn_h);
    let table_y = margin + intro_h + s(8);
    let table_rect = (margin, table_y, win_w as i32 - margin * 2, (by - margin - table_y).max(s(100)));
    let hdr_h = s(22);
    let row_h = s(20);

    // Flatten newest-first rows
    let mut rows: Vec<[String; 6]> = Vec::new();
    for e in entries.iter().rev() {
        let state = if e.done == Some(true) {
            String::new()
        } else if e.done == Some(false) {
            let tag = match e.state.as_deref() {
                Some("rolled_back") => crate::i18n::tr("rolled back"),
                Some("partial") => crate::i18n::tr("partial"),
                _ => crate::i18n::tr("failed"),
            };
            let err_tr = crate::i18n::tr_dyn_or(e.error.as_deref().unwrap_or(""));
            format!(" ({tag}: {err_tr})")
        } else {
            format!(" ({})", crate::i18n::tr("not finished"))
        };
        let undone = if e.undone_by.is_some() {
            format!(" ({})", crate::i18n::tr("undone"))
        } else {
            String::new()
        };
        if let Some(first) = e.rows.first() {
            let name_col = if e.rows.len() > 1 {
                format!("{} ({})", first.name, crate::i18n::plural_more(e.rows.len() - 1))
            } else {
                first.name.clone()
            };
            rows.push([
                e.time.clone(),
                format!("{}{}{}", crate::i18n::change_what_tr(&e.what), undone, state),
                first.path.clone(),
                name_col,
                shorten(first.old.as_deref(), 40),
                shorten(first.new.as_deref(), 40),
            ]);
        }
    }

    let mut scroll_y: i32 = 0;
    let mut hovered: Option<usize> = None;
    let cols_w = [s(125), s(115), s(210), s(110), s(95), s(95)];
    let headers = [
        crate::i18n::tr("Time"),
        crate::i18n::tr("Change"),
        crate::i18n::tr("Key"),
        crate::i18n::tr("Name"),
        crate::i18n::tr("Old"),
        crate::i18n::tr_col_new(),
    ];

    let paint = |modal: &mut ModalWindow<'_>, text: &mut TextEngine, pal: &Palette, scroll_y: i32, hov: Option<usize>| {
        modal.surf.clear(pal.dialog);
        let px1 = scale.round().max(1.0) as i32;
        let (asc, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        for (i, line) in intro_lines.iter().enumerate() {
            draw_txt(&mut modal.surf, 
                text,
                margin,
                margin + i as i32 * (lh + s(2)) + asc,
                line,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }

        let tr = pal.tile_rad(table_rect.2, table_rect.3, scale);
        modern_ui::fill_rounded_rect(&mut modal.surf, table_rect.0, table_rect.1, table_rect.2, table_rect.3, tr, pal.table);
        modal.surf.fill_rect(table_rect.0 + px1, table_rect.1 + px1, table_rect.2 - px1 * 2, hdr_h, pal.table_header);
        let mut cx = table_rect.0 + px1;
        let hdr_ty = text.optical_baseline_y(table_rect.1, hdr_h, 11.5, scale, FontRole::UiBold);
        for (ci, &hlabel) in headers.iter().enumerate() {
            draw_txt(&mut modal.surf, 
                text,
                cx + s(4),
                hdr_ty,
                hlabel,
                11.5,
                scale,
                FontRole::UiBold,
                pal.text_dim,
            );
            cx += cols_w[ci];
            if ci + 1 < headers.len() {
                modal.surf.fill_rect(cx - px1, table_rect.1 + px1, px1, hdr_h, pal.header_line);
            }
        }
        modal.surf.fill_rect(table_rect.0 + px1, table_rect.1 + hdr_h, table_rect.2 - px1 * 2, px1, pal.line);

        let body_top = table_rect.1 + hdr_h + px1;
        let body_bot = table_rect.1 + table_rect.3 - px1;
        let first = (scroll_y / row_h).max(0) as usize;
        for (idx, r) in rows.iter().enumerate().skip(first) {
            let ry = body_top + idx as i32 * row_h - scroll_y;
            if ry + row_h > body_bot {
                break;
            }
            if idx % 2 == 1 {
                modal.surf.fill_rect(table_rect.0 + px1, ry, table_rect.2 - px1 * 2, row_h, pal.row_alt);
            }
            let mut rx = table_rect.0 + px1;
            let row_ty = text.optical_baseline_y(ry, row_h, 11.5, scale, FontRole::UiRegular);
            for (ci, cell) in r.iter().enumerate() {
                let cw = cols_w[ci] - s(8);
                let el = text.elide_right(cell, cw.max(1), 11.5, scale, FontRole::UiRegular);
                draw_txt(&mut modal.surf, 
                    text,
                    rx + s(4),
                    row_ty,
                    &el,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.table_text,
                );
                rx += cols_w[ci];
            }
        }
        modern_ui::stroke_rounded_rect(&mut modal.surf, table_rect.0, table_rect.1, table_rect.2, table_rect.3, tr, px1, pal.border);

        draw_button(&mut modal.surf, text, undo_rect, lbl_undo, !rows.is_empty(), hov == Some(0), false, scale, pal);
        draw_button(&mut modal.surf, text, close_rect, lbl_close, true, hov == Some(1), true, scale, pal);
    };

    paint(&mut modal, ctx.text, ctx.pal, scroll_y, hovered);
    modal.show_and_present();

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else {
            return false;
        };
        match ev {
            Event::Expose(e) if e.window == ctx.parent => (ctx.on_parent_expose)(),
            Event::Expose(e) if e.window == modal.win && e.count == 0 => modal.present(),
            Event::ClientMessage(cm)
                if cm.window == modal.win
                    && cm.type_ == ctx.wm_protocols
                    && cm.data.as_data32()[0] == ctx.wm_delete =>
            {
                return false;
            }
            Event::MotionNotify(m) if m.event == modal.win => {
                let x = m.event_x as i32;
                let y = m.event_y as i32;
                let next = if pt_in(undo_rect, x, y) {
                    Some(0)
                } else if pt_in(close_rect, x, y) {
                    Some(1)
                } else {
                    None
                };
                if next != hovered {
                    hovered = next;
                    paint(&mut modal, ctx.text, ctx.pal, scroll_y, hovered);
                    modal.present();
                }
            }
            Event::ButtonPress(b) if b.event == modal.win && (b.detail == 4 || b.detail == 5) => {
                let max_s = (rows.len() as i32 * row_h - (table_rect.3 - hdr_h)).max(0);
                if b.detail == 4 {
                    scroll_y = (scroll_y - row_h * 2).max(0);
                } else {
                    scroll_y = (scroll_y + row_h * 2).min(max_s);
                }
                paint(&mut modal, ctx.text, ctx.pal, scroll_y, hovered);
                modal.present();
            }
            Event::ButtonRelease(b) if b.event == modal.win && b.detail == 1 => {
                let x = b.event_x as i32;
                let y = b.event_y as i32;
                if pt_in(close_rect, x, y) {
                    return false;
                }
                if pt_in(undo_rect, x, y) && !rows.is_empty() {
                    return true;
                }
            }
            Event::KeyPress(k) if k.event == modal.win => {
                let ks = ctx.pkeys.shifted_keysym(k.detail, k.state.contains(KeyButMask::SHIFT));
                if ks == XK_ESCAPE || ks == XK_RETURN {
                    return false;
                }
            }
            _ => {}
        }
    }
}

// ====================================================================== 7. Import Preview Dialog

pub struct ImportRowPreview {
    pub path: String,
    pub name: String,
    pub old: Option<String>,
    pub new: String,
    pub note: String,
    pub is_protected: bool,
}

pub fn show_import_preview_dialog(
    ctx: &mut DialogCtx<'_>,
    filename: &str,
    rows: &[ImportRowPreview],
) -> bool {
    let scale = ctx.scale;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let margin = s(12);
    let lbl_import = crate::i18n::tr("Import");
    let lbl_cancel = crate::i18n::tr("Cancel");
    let btn_h = s(26);
    let imp_tw = ctx.text.measure_width(lbl_import, 12.0, scale, FontRole::UiBold);
    let can_tw = ctx.text.measure_width(lbl_cancel, 12.0, scale, FontRole::UiRegular);
    let btn_w = (imp_tw.max(can_tw) + s(24)).max(s(82));
    let win_w = (margin * 2 + btn_w * 2 + s(40)).max(s(740)) as u32;
    let win_h = s(380) as u32;
    let Ok(mut modal) = ModalWindow::create(ctx, crate::i18n::tr("Import Registry File"), win_w, win_h) else {
        return false;
    };

    let intro = crate::i18n::format_import_intro(filename, rows.len());
    let (_, _, lh_intro) = ctx.text.line_metrics(11.5, scale, FontRole::UiRegular);
    let wrapped = wrap_text(ctx.text, &intro, win_w as i32 - margin * 2, 11.5, scale, FontRole::UiRegular);
    let intro_h = (wrapped.len() as i32 * (lh_intro + s(2))).max(s(26));
    let by = win_h as i32 - margin - btn_h;
    let cancel_rect = (win_w as i32 - margin - btn_w, by, btn_w, btn_h);
    let import_rect = (cancel_rect.0 - s(8) - btn_w, by, btn_w, btn_h);
    let table_y = margin + intro_h + s(8);
    let table_rect = (margin, table_y, win_w as i32 - margin * 2, (by - margin - table_y).max(s(100)));
    let hdr_h = s(22);
    let row_h = s(20);
    let cols_w = [s(220), s(110), s(115), s(115), s(150)];
    let headers = [
        crate::i18n::tr("Key"),
        crate::i18n::tr("Name"),
        crate::i18n::tr("Old"),
        crate::i18n::tr_col_new(),
        crate::i18n::tr("Note"),
    ];
    let mut scroll_y: i32 = 0;
    let mut hovered: Option<usize> = None;

    let paint = |modal: &mut ModalWindow<'_>, text: &mut TextEngine, pal: &Palette, scroll_y: i32, hov: Option<usize>| {
        modal.surf.clear(pal.dialog);
        let px1 = scale.round().max(1.0) as i32;
        let (asc, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        for (i, line) in wrapped.iter().enumerate() {
            draw_txt(&mut modal.surf, text, margin, margin + i as i32 * (lh + s(2)) + asc, line, 11.5, scale, FontRole::UiRegular, pal.text);
        }

        let tr = pal.tile_rad(table_rect.2, table_rect.3, scale);
        modern_ui::fill_rounded_rect(&mut modal.surf, table_rect.0, table_rect.1, table_rect.2, table_rect.3, tr, pal.table);
        modal.surf.fill_rect(table_rect.0 + px1, table_rect.1 + px1, table_rect.2 - px1 * 2, hdr_h, pal.table_header);
        let mut cx = table_rect.0 + px1;
        let hdr_ty = text.optical_baseline_y(table_rect.1, hdr_h, 11.5, scale, FontRole::UiBold);
        for (ci, &hlabel) in headers.iter().enumerate() {
            draw_txt(&mut modal.surf, text, cx + s(4), hdr_ty, hlabel, 11.5, scale, FontRole::UiBold, pal.text_dim);
            cx += cols_w[ci];
            if ci + 1 < headers.len() {
                modal.surf.fill_rect(cx - px1, table_rect.1 + px1, px1, hdr_h, pal.header_line);
            }
        }
        modal.surf.fill_rect(table_rect.0 + px1, table_rect.1 + hdr_h, table_rect.2 - px1 * 2, px1, pal.line);

        let body_top = table_rect.1 + hdr_h + px1;
        let body_bot = table_rect.1 + table_rect.3 - px1;
        let first = (scroll_y / row_h).max(0) as usize;
        for (idx, r) in rows.iter().enumerate().skip(first) {
            let ry = body_top + idx as i32 * row_h - scroll_y;
            if ry + row_h > body_bot {
                break;
            }
            if idx % 2 == 1 {
                modal.surf.fill_rect(table_rect.0 + px1, ry, table_rect.2 - px1 * 2, row_h, pal.row_alt);
            }
            let cells = [
                r.path.as_str(),
                r.name.as_str(),
                &shorten(r.old.as_deref(), 40),
                &shorten(Some(&r.new), 40),
                r.note.as_str(),
            ];
            let mut rx = table_rect.0 + px1;
            let row_ty = text.optical_baseline_y(ry, row_h, 11.5, scale, FontRole::UiRegular);
            for (ci, cell) in cells.iter().enumerate() {
                let cw = cols_w[ci] - s(8);
                let el = text.elide_right(cell, cw.max(1), 11.5, scale, FontRole::UiRegular);
                let fg = if ci == 4 && r.is_protected {
                    pal.danger_text
                } else {
                    pal.table_text
                };
                draw_txt(&mut modal.surf, text, rx + s(4), row_ty, &el, 11.5, scale, FontRole::UiRegular, fg);
                rx += cols_w[ci];
            }
        }
        modern_ui::stroke_rounded_rect(&mut modal.surf, table_rect.0, table_rect.1, table_rect.2, table_rect.3, tr, px1, pal.border);

        draw_button(&mut modal.surf, text, import_rect, lbl_import, true, hov == Some(0), true, scale, pal);
        draw_button(&mut modal.surf, text, cancel_rect, lbl_cancel, true, hov == Some(1), false, scale, pal);
    };

    paint(&mut modal, ctx.text, ctx.pal, scroll_y, hovered);
    modal.show_and_present();

    loop {
        let Ok(ev) = ctx.conn.wait_for_event() else {
            return false;
        };
        match ev {
            Event::Expose(e) if e.window == ctx.parent => (ctx.on_parent_expose)(),
            Event::Expose(e) if e.window == modal.win && e.count == 0 => modal.present(),
            Event::ClientMessage(cm)
                if cm.window == modal.win
                    && cm.type_ == ctx.wm_protocols
                    && cm.data.as_data32()[0] == ctx.wm_delete =>
            {
                return false;
            }
            Event::MotionNotify(m) if m.event == modal.win => {
                let x = m.event_x as i32;
                let y = m.event_y as i32;
                let next = if pt_in(import_rect, x, y) {
                    Some(0)
                } else if pt_in(cancel_rect, x, y) {
                    Some(1)
                } else {
                    None
                };
                if next != hovered {
                    hovered = next;
                    paint(&mut modal, ctx.text, ctx.pal, scroll_y, hovered);
                    modal.present();
                }
            }
            Event::ButtonPress(b) if b.event == modal.win && (b.detail == 4 || b.detail == 5) => {
                let max_s = (rows.len() as i32 * row_h - (table_rect.3 - hdr_h)).max(0);
                if b.detail == 4 {
                    scroll_y = (scroll_y - row_h * 2).max(0);
                } else {
                    scroll_y = (scroll_y + row_h * 2).min(max_s);
                }
                paint(&mut modal, ctx.text, ctx.pal, scroll_y, hovered);
                modal.present();
            }
            Event::ButtonRelease(b) if b.event == modal.win && b.detail == 1 => {
                let x = b.event_x as i32;
                let y = b.event_y as i32;
                if pt_in(cancel_rect, x, y) {
                    return false;
                }
                if pt_in(import_rect, x, y) {
                    return true;
                }
            }
            Event::KeyPress(k) if k.event == modal.win => {
                let ks = ctx.pkeys.shifted_keysym(k.detail, k.state.contains(KeyButMask::SHIFT));
                if ks == XK_ESCAPE {
                    return false;
                }
                if ks == XK_RETURN {
                    return true;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod qa_tests {
    use super::*;

    #[test]
    fn alt_chords_never_type_into_text_fields() {
        // Manual QA 2026-12-03: Alt+M in the Find dialog typed "m" ("general" became "generalm").
        assert!(is_alt_chord(KeyButMask::MOD1));
        assert!(is_alt_chord(KeyButMask::MOD1 | KeyButMask::SHIFT));
        assert!(!is_alt_chord(KeyButMask::SHIFT));
        assert!(!is_alt_chord(KeyButMask::MOD5), "AltGr still types");
        assert!(!is_alt_chord(KeyButMask::from(0u16)));
    }

    #[test]
    fn text_fields_type_in_the_active_layout_group() {
        // Keycode 42 = the `g` key of a `us,ua` keymap: g G Cyrillic_ghe Cyrillic_GHE.
        let map = (xkb::CoreKeymap::from_parts(42, 4, vec![0x67, 0x47, 0x06c7, 0x06e7]), xkb::DEFAULT_LEVEL3_MASK);
        let pk = PhysicalKeys::default();
        let st = |bits: u16| KeyButMask::from(bits);
        assert_eq!(typed_char_with(Some(&map), &pk, 42, st(0)), Some('g'));
        assert_eq!(typed_char_with(Some(&map), &pk, 42, st(1)), Some('G'));
        assert_eq!(typed_char_with(Some(&map), &pk, 42, st(1 << 13)), Some('г'));
        assert_eq!(typed_char_with(Some(&map), &pk, 42, st((1 << 13) | 1)), Some('Г'));
        // Unknown keys and no map at all never panic or type junk.
        assert_eq!(typed_char_with(Some(&map), &pk, 9, st(0)), None);
        assert_eq!(typed_char_with(Some(&map), &pk, 255, st(0xffff)), None);
        assert_eq!(typed_char_with(None, &pk, 42, st(0)), None);
    }

    #[test]
    fn find_dialog_access_keys() {
        assert_eq!(find_mnemonic('k' as u32), Some(FindMnemonic::Keys));
        assert_eq!(find_mnemonic('V' as u32), Some(FindMnemonic::Values));
        assert_eq!(find_mnemonic('d' as u32), Some(FindMnemonic::Data));
        assert_eq!(find_mnemonic('w' as u32), Some(FindMnemonic::Whole));
        assert_eq!(find_mnemonic('n' as u32), Some(FindMnemonic::FindNext));
        assert_eq!(find_mnemonic('m' as u32), None);
    }
}
