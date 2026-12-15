//! Native 200% HiDPI zero-flicker modal dialogs for NFUA Commander.
//!
//! Uses `nfua_common_rs::dialogs` for About (strict 90° sharp 3×3 NFUA emblem),
//! Keyboard Shortcuts, and Delete Confirmation, plus native MIT-SHM modals for
//! Text Input (`F5`/`F6`/`F7`/`Shift+F4`/Rename), built-in `F3` Lister (Text + Hex),
//! and `Alt+F7` Search.

use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT,
    XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, InputFocus, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::fonts::{self, is_system_default_font, CommanderFontEngine, SYSTEM_DEFAULT_FONT};
use crate::fs_model::glob_match;
use crate::settings::{pt_to_logical_px, APP_NAME, APP_VERSION, DEFAULT_FONT_PT, MAX_FONT_PT, MIN_FONT_PT};
use crate::ui::{Palette, Rect};

const XK_BACKSPACE: u32 = 0xff08;
const XK_DELETE: u32 = 0xffff;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_F3: u32 = 0xffc0;

pub const COMMANDER_FEATURES: &[&str] = &[
    "Dual-pane file panels with folder tabs, history, directory hotlist, and quick filter",
    "Fast non-blocking directory scans, background dir-size calculation, and async file transfers",
    "Built-in F3 viewer (text + hex with custom font support), file search (Alt+F7), and command line",
    "Zero-flicker MIT-SHM 200% HiDPI rendering with Dark/Light modes, custom fonts, and yellow folders",
];

pub const COMMANDER_CORE_SHORTCUTS: &[(&str, &str)] = &[
    ("Tab / Enter / Backspace", "Switch panel / open item / parent folder"),
    ("F3 / F4 / Shift+F4", "View / edit / create new text file"),
    ("F5 / Shift+F5 / F6", "Copy / copy in same folder / move or rename"),
    ("F2 / Shift+F6 / Ctrl+M", "Rename in place / multi-rename tool"),
    ("F7 / F8 / Shift+F8", "New folder / move to trash / delete permanently"),
    ("Alt+F5 / Alt+F9 / Ctrl+PgDn", "Pack / unpack / browse inside archive"),
    ("Alt+F7 / Shift+F2 / Ctrl+Shift+F2", "Search / compare dirs / compare by content"),
    ("Ctrl+T / Ctrl+W / Ctrl+Tab", "New tab / close tab / next tab"),
    ("Ctrl+H / Ctrl+S / Ctrl+R", "Hidden files / live filter / reread"),
    ("Ctrl+D / Ctrl+U / Alt+Down", "Directory hotlist / swap panels / history"),
    ("Insert / Space / Num * / Ctrl+A", "Mark / mark & dir size / invert / select all"),
    ("F9 / F1 / Ctrl+Q / Alt+F4", "Terminal here / shortcuts / quit"),
];

pub const COMMANDER_SHORTCUT_GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "Navigation & Panels",
        &[
            ("Tab", "Switch active panel"),
            ("Enter", "Open file, enter folder, or run command line"),
            ("Backspace / Ctrl+PgUp", "Go to parent folder"),
            ("Alt+Left / Alt+Right", "History back / forward"),
            ("Alt+Down / Ctrl+D", "Directory history / directory hotlist"),
            ("Ctrl+Left / Ctrl+Right", "Open folder under cursor in left / right panel"),
            ("Ctrl+\\ / Ctrl+`", "Root directory / home directory"),
            ("Alt+F1 / Alt+F2", "Left / right drive list"),
            ("Ctrl+U / Ctrl+R", "Swap panels / reread source"),
            ("Ctrl+T / Ctrl+W / Ctrl+Tab", "New tab / close tab / next tab"),
        ],
    ),
    (
        "Selection & View",
        &[
            ("Insert / Space", "Mark & advance / mark & calculate folder size"),
            ("Shift+Up / Shift+Down", "Mark while moving cursor"),
            ("Ctrl+A / Ctrl+Shift+A", "Select all / unselect all"),
            ("Num + / Num - / Num *", "Select group / unselect group / invert marks"),
            ("Ctrl+H / Ctrl+S / Esc", "Toggle hidden / live filter / clear filter"),
            ("Ctrl+F3 / F4 / F5 / F6 / F7", "Sort by Name / Ext / Date / Size / Reverse"),
            ("Shift+F2 / Ctrl+L", "Compare directories / calculate occupied space"),
        ],
    ),
    (
        "File Operations & Command Line",
        &[
            ("F3 / F4 / Shift+F4", "Built-in viewer / editor / create new file"),
            ("F5 / Shift+F5 / F6", "Copy / copy in same dir / rename or move"),
            ("F2 / Shift+F6 / Ctrl+M / F7", "Rename / multi-rename / new folder"),
            ("F8 / Shift+F8", "Move to trash / delete permanently"),
            ("Alt+F5 / Alt+F9 / Ctrl+PgDn", "Pack / unpack / enter archive"),
            ("Alt+F7 / Ctrl+Shift+F2", "Search files / compare by content"),
            ("Ctrl+C / Ctrl+X / Ctrl+V", "Clipboard copy / cut / paste"),
            ("Ctrl+Enter / Ctrl+Shift+Enter", "Insert filename / full path to command line"),
            ("F9 / Shift+Enter", "Open terminal here / run command in terminal"),
            ("F1 / Ctrl+Q / Alt+F4", "Keyboard shortcuts / quit"),
        ],
    ),
];

pub fn show_commander_about(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    on_host_expose: &mut dyn FnMut(),
) {
    let bullets: Vec<&'static str> = COMMANDER_FEATURES.iter().map(|s| i18n::tr(s)).collect();
    let shortcuts: Vec<(&'static str, &'static str)> = COMMANDER_CORE_SHORTCUTS
        .iter()
        .map(|(k, v)| (i18n::tr(k), i18n::tr(v)))
        .collect();
    let info = AboutInfo {
        app_name: i18n::tr(APP_NAME),
        version: APP_VERSION,
        summary: i18n::tr("A classic dual-pane file manager for Linux."),
        bullets: &bullets,
        shortcuts: &shortcuts,
        footer: i18n::tr("NFUA OS · Press F1 anytime for the complete keyboard reference."),
    };
    dialogs::show_about_dialog(conn, screen_num, parent, text, scale, light, &info, on_host_expose);
}

pub fn show_commander_shortcuts(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    on_host_expose: &mut dyn FnMut(),
) {
    let owned_groups: Vec<(&'static str, Vec<(&'static str, &'static str)>)> =
        COMMANDER_SHORTCUT_GROUPS
            .iter()
            .map(|(hdr, entries)| {
                (
                    i18n::tr(hdr),
                    entries
                        .iter()
                        .map(|(k, v)| (i18n::tr(k), i18n::tr(v)))
                        .collect(),
                )
            })
            .collect();
    let groups: Vec<(&'static str, &[(&'static str, &'static str)])> = owned_groups
        .iter()
        .map(|(h, v)| (*h, v.as_slice()))
        .collect();
    dialogs::show_shortcuts_dialog(
        conn,
        screen_num,
        parent,
        text,
        scale,
        light,
        i18n::tr("Keyboard Shortcuts — NFUA Commander"),
        &groups,
        on_host_expose,
    );
}

pub fn show_delete_confirm(
    x11: (&RustConnection, usize, Window),
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    what: &str,
    permanent: bool,
    on_host_expose: &mut dyn FnMut(),
) -> bool {
    let (conn, screen_num, parent) = x11;
    let heading = if permanent {
        format!("{} {what}?", i18n::tr("Permanently delete"))
    } else {
        format!("{} {what}?", i18n::tr("Move to trash"))
    };
    let body = if permanent {
        i18n::tr("This cannot be undone. Files will be erased immediately.")
    } else {
        i18n::tr("Selected item(s) will be moved to Trash.")
    };
    let opts = ConfirmOpts {
        title: i18n::tr(APP_NAME),
        heading: &heading,
        body,
        confirm_label: if permanent {
            i18n::tr("Delete")
        } else {
            i18n::tr("Move to Trash")
        },
        cancel_label: i18n::tr("Cancel"),
        danger: permanent,
    };
    dialogs::show_confirm_dialog(conn, screen_num, parent, text, scale, light, &opts, on_host_expose)
}

/// "Replace existing file?" confirmation (danger style, Cancel is the safe choice).
#[allow(clippy::too_many_arguments)]
pub fn show_replace_confirm(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    path: &str,
    on_host_expose: &mut dyn FnMut(),
) -> bool {
    let heading = i18n::tr("Replace the existing file?");
    let body = format!(
        "{path}\n{}. {}",
        i18n::tr("already exists"),
        i18n::tr("Do you want to replace it?")
    );
    let opts = ConfirmOpts {
        title: i18n::tr(APP_NAME),
        heading,
        body: &body,
        confirm_label: i18n::tr("Replace"),
        cancel_label: i18n::tr("Cancel"),
        danger: true,
    };
    dialogs::show_confirm_dialog(conn, screen_num, parent, text, scale, light, &opts, on_host_expose)
}

pub(crate) fn sc(v: f32, scale: f32) -> i32 {
    (v * scale).round() as i32
}

pub(crate) fn centered_dialog_pos(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    w: i32,
    h: i32,
) -> (i32, i32) {
    let root = conn.setup().roots[screen_num].root;
    let (px, py, pw, ph) = window_geom::query_outer_geometry(conn, root, parent)
        .unwrap_or_else(|| {
            let s = &conn.setup().roots[screen_num];
            (0, 0, s.width_in_pixels as u32, s.height_in_pixels as u32)
        });
    let x = px + (pw as i32 - w) / 2;
    let y = py + (ph as i32 - h) / 2;
    let (cx, cy, _, _) = window_geom::clamp_to_workarea(
        conn,
        screen_num,
        x,
        y,
        w.max(1) as u32,
        h.max(1) as u32,
        w.clamp(1, 300) as u32,
        h.clamp(1, 120) as u32,
    );
    (cx, cy)
}

pub(crate) fn setup_transient_dialog(
    conn: &RustConnection,
    win: Window,
    parent: Window,
    title: &str,
) {
    window_geom::set_window_title(conn, win, title);
    window_geom::set_wm_class(conn, win, "nfua-commander", "NFUACommander");
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );
    if let (Ok(wt), Ok(dlg)) = (
        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE")
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(()),
        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DIALOG")
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(()),
    ) {
        let _ = conn.change_property32(PropMode::REPLACE, win, wt.atom, AtomEnum::ATOM, &[dlg.atom]);
    }
}

pub(crate) fn decode_key_char(
    conn: &RustConnection,
    tkeys: &crate::keytext::TextKeymap,
    detail: u8,
    state: KeyButMask,
) -> Option<char> {
    tkeys.char_for(Some(conn), detail, state)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_line(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    y_center: i32,
    max_w: i32,
    lpx: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
) {
    if s.is_empty() || max_w <= 2 {
        return;
    }
    let clipped = text.elide_right(s, max_w, lpx, scale, role);
    let baseline = text.optical_baseline_y(y_center, 0, lpx, scale, role);
    let w = surf.width();
    let h = surf.height();
    text.draw_line_bgra(
        surf.pixels_mut(),
        w,
        h,
        x,
        baseline,
        x + max_w,
        &clipped,
        lpx,
        scale,
        role,
        color,
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_line_cf(
    surf: &mut ShmSurface,
    fonts: &mut CommanderFontEngine,
    s: &str,
    x: i32,
    y_center: i32,
    max_w: i32,
    lpx: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
) {
    if s.is_empty() || max_w <= 2 {
        return;
    }
    let clipped = fonts.elide_right(s, max_w, lpx, scale, role);
    let baseline = fonts.optical_baseline_y(y_center, 0, lpx, scale, role);
    let w = surf.width();
    let h = surf.height();
    fonts.draw_line_bgra(
        surf.pixels_mut(),
        w,
        h,
        x,
        baseline,
        x + max_w,
        &clipped,
        lpx,
        scale,
        role,
        color,
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_btn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    primary: bool,
    hovered: bool,
    pal: &Palette,
    lpx: f32,
    scale: f32,
) {
    let bg = if primary {
        if hovered {
            (
                pal.highlight.0.saturating_add(16),
                pal.highlight.1.saturating_add(16),
                pal.highlight.2.saturating_add(16),
            )
        } else {
            pal.highlight
        }
    } else if hovered {
        pal.button_hover
    } else {
        pal.button
    };
    let fg = if primary { pal.highlighted_text } else { pal.window_text };
    surf.fill_rect(r.x, r.y, r.w, r.h, bg);
    surf.stroke_rect(
        r.x,
        r.y,
        r.w,
        r.h,
        1,
        if primary { pal.cursor_border } else { pal.mid },
    );
    let tw = text.measure_width(label, lpx, scale, FontRole::UiRegular);
    draw_line(
        surf,
        text,
        label,
        r.x + (r.w - tw) / 2,
        r.y + r.h / 2,
        r.w - 8,
        lpx,
        scale,
        FontRole::UiRegular,
        fg,
    );
}

/// Native zero-flicker text input dialog (for F5 Copy, F6 Move, F7 MkDir, Rename, etc.).
#[allow(clippy::too_many_arguments)]
pub fn show_text_input_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    title: &str,
    prompt: &str,
    initial: &str,
    select_base: bool,
    on_host_expose: &mut dyn FnMut(),
) -> Option<String> {
    let w = sc(480.0, scale);
    let h = sc(142.0, scale);
    let (x, y) = centered_dialog_pos(conn, screen_num, parent, w, h);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w as u32,
        h as u32,
        w as u32,
        h as u32,
        Some((w as u32, h as u32)),
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::POINTER_MOTION,
    ) else {
        return None;
    };
    setup_transient_dialog(conn, win.window, parent, title);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let tkeys = crate::keytext::TextKeymap::from_connection(conn);
    let pal = Palette::for_mode(light);
    let lpx = 12.0;

    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");
    let pad = sc(16.0, scale);
    let input_r = Rect::new(pad, sc(46.0, scale), w - pad * 2, sc(30.0, scale));
    let btn_w = sc(92.0, scale).max(
        text.measure_width(ok_lbl, lpx, scale, FontRole::UiRegular)
            .max(text.measure_width(cancel_lbl, lpx, scale, FontRole::UiRegular))
            + sc(24.0, scale),
    );
    let btn_h = sc(30.0, scale);
    let btn_y = h - pad - btn_h;
    let cancel_r = Rect::new(w - pad - btn_w, btn_y, btn_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - sc(10.0, scale) - btn_w, btn_y, btn_w, btn_h);

    let mut val = initial.to_string();
    let chars_len = val.chars().count();
    let mut cursor = chars_len;
    let mut sel_range: Option<(usize, usize)> = if chars_len == 0 {
        None
    } else if select_base {
        if let Some((b, _)) = initial.rsplit_once('.') {
            if !b.is_empty() {
                let blen = b.chars().count();
                cursor = blen;
                Some((0, blen))
            } else {
                Some((0, chars_len))
            }
        } else {
            Some((0, chars_len))
        }
    } else {
        Some((0, chars_len))
    };

    let mut hover_ok = false;
    let mut hover_cancel = false;

    let render_dlg = |surf: &mut ShmSurface,
                      text: &mut TextEngine,
                      val: &str,
                      cursor: usize,
                      sel: Option<(usize, usize)>,
                      h_ok: bool,
                      h_cancel: bool| {
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, 1, pal.mid);
        draw_line(
            surf,
            text,
            prompt,
            pad,
            sc(24.0, scale),
            w - pad * 2,
            lpx,
            scale,
            FontRole::UiRegular,
            pal.window_text,
        );
        surf.fill_rect(input_r.x, input_r.y, input_r.w, input_r.h, pal.input_bg);
        surf.stroke_rect(input_r.x, input_r.y, input_r.w, input_r.h, 1, pal.cursor_border);
        let tx = input_r.x + sc(6.0, scale);
        if let Some((s0, s1)) = sel {
            if s1 > s0 {
                let p0: String = val.chars().take(s0).collect();
                let p1: String = val.chars().take(s1).collect();
                let x0 = tx + text.measure_width(&p0, lpx, scale, FontRole::UiRegular);
                let x1 = (tx + text.measure_width(&p1, lpx, scale, FontRole::UiRegular))
                    .min(input_r.x + input_r.w - 4);
                if x1 > x0 {
                    surf.fill_rect(x0, input_r.y + 4, x1 - x0, input_r.h - 8, pal.highlight);
                }
            }
        }
        draw_line(
            surf,
            text,
            val,
            tx,
            input_r.y + input_r.h / 2,
            input_r.w - sc(12.0, scale),
            lpx,
            scale,
            FontRole::UiRegular,
            if sel.is_some() && sel == Some((0, val.chars().count())) {
                pal.highlighted_text
            } else {
                pal.text
            },
        );
        if sel.is_none() {
            let pref: String = val.chars().take(cursor).collect();
            let cx = (tx + text.measure_width(&pref, lpx, scale, FontRole::UiRegular))
                .min(input_r.x + input_r.w - 4);
            surf.fill_rect(cx, input_r.y + 5, sc(1.0, scale).max(1), input_r.h - 10, pal.text);
        }
        draw_btn(surf, text, ok_r, ok_lbl, true, h_ok, &pal, lpx, scale);
        draw_btn(surf, text, cancel_r, cancel_lbl, false, h_cancel, &pal, lpx, scale);
    };

    let prev_focus = conn
        .get_input_focus()
        .ok()
        .and_then(|c| c.reply().ok());
    render_dlg(&mut surf, text, &val, cursor, sel_range, hover_ok, hover_cancel);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, win.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let mut result: Option<String> = None;
    while let Ok(ev) = conn.wait_for_event() {
        match ev {
            Event::Expose(e) => {
                if e.window == win.window && e.count == 0 {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                } else if e.window == parent && e.count == 0 {
                    on_host_expose();
                }
            }
            Event::ClientMessage(cm) => {
                if cm.window == win.window
                    && cm.type_ == win.wm_protocols
                    && cm.data.as_data32()[0] == win.wm_delete_window
                {
                    break;
                }
            }
            Event::MotionNotify(m) if m.event == win.window => {
                let ho = ok_r.contains(m.event_x as i32, m.event_y as i32);
                let hc = cancel_r.contains(m.event_x as i32, m.event_y as i32);
                if ho != hover_ok || hc != hover_cancel {
                    hover_ok = ho;
                    hover_cancel = hc;
                    render_dlg(&mut surf, text, &val, cursor, sel_range, hover_ok, hover_cancel);
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
            }
            Event::ButtonPress(b) if b.event == win.window && b.detail == 1 => {
                let px = b.event_x as i32;
                let py = b.event_y as i32;
                if ok_r.contains(px, py) {
                    result = Some(val);
                    break;
                }
                if cancel_r.contains(px, py) {
                    break;
                }
                if input_r.contains(px, py) {
                    sel_range = None;
                    cursor = val.chars().count();
                    render_dlg(&mut surf, text, &val, cursor, sel_range, hover_ok, hover_cancel);
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let ctrl = kp.state.contains(KeyButMask::CONTROL);
                let ks = pkeys.group0_keysym(kp.detail);
                if ks == XK_ESCAPE {
                    break;
                }
                if ks == XK_RETURN || ks == XK_KP_ENTER {
                    result = Some(val);
                    break;
                }
                if ctrl && (ks == b'a' as u32 || ks == b'A' as u32) {
                    let n = val.chars().count();
                    sel_range = Some((0, n));
                    cursor = n;
                } else if ks == XK_LEFT {
                    sel_range = None;
                    cursor = cursor.saturating_sub(1);
                } else if ks == XK_RIGHT {
                    sel_range = None;
                    cursor = (cursor + 1).min(val.chars().count());
                } else if ks == XK_HOME {
                    sel_range = None;
                    cursor = 0;
                } else if ks == XK_END {
                    sel_range = None;
                    cursor = val.chars().count();
                } else if ks == XK_BACKSPACE {
                    if let Some((s0, s1)) = sel_range.take() {
                        let mut chs: Vec<char> = val.chars().collect();
                        chs.drain(s0..s1.min(chs.len()));
                        val = chs.into_iter().collect();
                        cursor = s0;
                    } else if cursor > 0 {
                        let mut chs: Vec<char> = val.chars().collect();
                        chs.remove(cursor - 1);
                        val = chs.into_iter().collect();
                        cursor -= 1;
                    }
                } else if ks == XK_DELETE {
                    if let Some((s0, s1)) = sel_range.take() {
                        let mut chs: Vec<char> = val.chars().collect();
                        chs.drain(s0..s1.min(chs.len()));
                        val = chs.into_iter().collect();
                        cursor = s0;
                    } else {
                        let mut chs: Vec<char> = val.chars().collect();
                        if cursor < chs.len() {
                            chs.remove(cursor);
                            val = chs.into_iter().collect();
                        }
                    }
                } else if !ctrl {
                    if let Some(ch) = decode_key_char(conn, &tkeys, kp.detail, kp.state) {
                        let mut chs: Vec<char> = val.chars().collect();
                        if let Some((s0, s1)) = sel_range.take() {
                            chs.drain(s0..s1.min(chs.len()));
                            cursor = s0;
                        }
                        let pos = cursor.min(chs.len());
                        chs.insert(pos, ch);
                        val = chs.into_iter().collect();
                        cursor = pos + 1;
                    }
                }
                render_dlg(&mut surf, text, &val, cursor, sel_range, hover_ok, hover_cancel);
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            _ => {}
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    if let Some(pf) = prev_focus {
        let _ = conn.set_input_focus(pf.revert_to, pf.focus, x11rb::CURRENT_TIME);
    }
    let _ = conn.flush();
    on_host_expose();
    result
}

/// Simple clean info/warning dialog with OK button.
#[allow(clippy::too_many_arguments)]
pub fn show_message_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    title: &str,
    message: &str,
    on_host_expose: &mut dyn FnMut(),
) {
    let lines: Vec<&str> = message.lines().take(12).collect();
    let lpx = 12.0;
    let ok_lbl = i18n::tr("OK");
    let max_ln_w = lines
        .iter()
        .map(|ln| text.measure_width(ln, lpx, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let w = (max_ln_w + sc(36.0, scale)).clamp(sc(440.0, scale), sc(680.0, scale));
    let line_h = sc(20.0, scale);
    let h = (sc(86.0, scale) + lines.len() as i32 * line_h).max(sc(126.0, scale));
    let (x, y) = centered_dialog_pos(conn, screen_num, parent, w, h);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w as u32,
        h as u32,
        w as u32,
        h as u32,
        Some((w as u32, h as u32)),
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION,
    ) else {
        return;
    };
    setup_transient_dialog(conn, win.window, parent, title);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let pal = Palette::for_mode(light);
    let pad = sc(16.0, scale);
    let ok_w = sc(92.0, scale)
        .max(text.measure_width(ok_lbl, lpx, scale, FontRole::UiRegular) + sc(24.0, scale));
    let ok_r = Rect::new(w - pad - ok_w, h - pad - sc(30.0, scale), ok_w, sc(30.0, scale));
    let mut hover = false;

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, hov: bool| {
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, 1, pal.mid);
        for (i, ln) in lines.iter().enumerate() {
            draw_line(
                surf,
                text,
                ln,
                pad,
                pad + sc(10.0, scale) + i as i32 * line_h,
                w - pad * 2,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.window_text,
            );
        }
        draw_btn(surf, text, ok_r, ok_lbl, true, hov, &pal, lpx, scale);
    };

    let prev_focus = conn
        .get_input_focus()
        .ok()
        .and_then(|c| c.reply().ok());
    render(&mut surf, text, hover);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, win.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    while let Ok(ev) = conn.wait_for_event() {
        match ev {
            Event::Expose(e) if e.count == 0 => {
                if e.window == win.window {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                } else if e.window == parent {
                    on_host_expose();
                }
            }
            Event::ClientMessage(cm)
                if cm.window == win.window
                    && cm.type_ == win.wm_protocols
                    && cm.data.as_data32()[0] == win.wm_delete_window =>
            {
                break;
            }
            Event::MotionNotify(m) if m.event == win.window => {
                let h2 = ok_r.contains(m.event_x as i32, m.event_y as i32);
                if h2 != hover {
                    hover = h2;
                    render(&mut surf, text, hover);
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
            }
            Event::ButtonPress(b)
                if b.event == win.window && b.detail == 1 && ok_r.contains(b.event_x as i32, b.event_y as i32) =>
            {
                break;
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let ks = pkeys.group0_keysym(kp.detail);
                if ks == XK_ESCAPE || ks == XK_RETURN || ks == XK_KP_ENTER {
                    break;
                }
            }
            _ => {}
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    if let Some(pf) = prev_focus {
        let _ = conn.set_input_focus(pf.revert_to, pf.focus, x11rb::CURRENT_TIME);
    }
    let _ = conn.flush();
    on_host_expose();
}

/// The viewer shows at most this much of a file.
const LISTER_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Read at most `max_bytes` from the start of a regular file `path` (non-blocking, refuses FIFOs/devices).
fn read_head(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let md = file.metadata()?;
    if !md.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing non-regular file (FIFO, device, or directory)",
        ));
    }
    let mut buf = Vec::new();
    file.take(max_bytes).read_to_end(&mut buf)?;
    Ok(buf)
}

/// New scroll row after one wheel event: 1 row per event (the 3x wheel driver sends 3 events per
/// notch), button 4 = up, 5 = down, sideways buttons do nothing.
pub(crate) fn wheel_scrolled(row: usize, max_row: usize, button: u8) -> usize {
    match button {
        4 => row.saturating_sub(1),
        5 => (row + 1).min(max_row),
        _ => row,
    }
}

/// Built-in F3 File Viewer (Lister): Text (`1`) + Hex (`3`), using the configured viewer font.
#[allow(clippy::too_many_arguments)]
pub fn show_lister_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    fonts: &mut CommanderFontEngine,
    viewer_lpx: f32,
    viewer_font_label: &str,
    scale: f32,
    light: bool,
    path: &Path,
    on_host_expose: &mut dyn FnMut(),
) {
    let raw = match read_head(path, LISTER_MAX_BYTES) {
        Ok(b) => b,
        Err(e) => {
            show_message_dialog(
                conn,
                screen_num,
                parent,
                text,
                scale,
                light,
                i18n::tr(APP_NAME),
                &format!("{}: {}\n{e}", i18n::tr("Error"), path.display()),
                on_host_expose,
            );
            return;
        }
    };
    let looks_binary = raw.iter().take(4096).any(|&b| b == 0);
    let mut hex_mode = looks_binary;

    let text_lines: Vec<String> = String::from_utf8_lossy(&raw)
        .lines()
        .map(|s| s.replace('\t', "    "))
        .collect();
    let hex_lines: Vec<String> = raw
        .chunks(16)
        .enumerate()
        .map(|(i, chunk)| {
            let mut hex_part = String::with_capacity(48);
            let mut asc_part = String::with_capacity(16);
            for (j, &b) in chunk.iter().enumerate() {
                if j == 8 {
                    hex_part.push(' ');
                }
                hex_part.push_str(&format!("{b:02X} "));
                asc_part.push(if (0x20..=0x7e).contains(&b) { b as char } else { '.' });
            }
            format!("{:08X}  {:<49}  {}", i * 16, hex_part, asc_part)
        })
        .collect();

    let w = sc(920.0, scale);
    let h = sc(640.0, scale);
    let (x, y) = centered_dialog_pos(conn, screen_num, parent, w, h);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w as u32,
        h as u32,
        sc(480.0, scale) as u32,
        sc(300.0, scale) as u32,
        None,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::POINTER_MOTION,
    ) else {
        return;
    };
    let title = format!(
        "{} — {}",
        i18n::tr("F3 Viewer"),
        path.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string())
    );
    setup_transient_dialog(conn, win.window, parent, &title);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let pal = Palette::for_mode(light);
    let lpx = viewer_lpx.clamp(8.0, 32.0);
    let (_, _, lh) = fonts.line_metrics(lpx, scale, FontRole::Mono);
    let line_h = lh.max(sc(15.0, scale));
    let hdr_h = sc(30.0, scale);
    let foot_h = sc(24.0, scale);
    let vp_y = hdr_h + 1;
    let vp_h = (h - vp_y - foot_h).max(line_h);
    let vis_lines = (vp_h / line_h).max(1) as usize;
    let mut scroll: usize = 0;

    let lbl_txt = i18n::tr("1 Text");
    let lbl_hex = i18n::tr("3 Hex");
    let lbl_close = i18n::tr("Close");
    let txt_w = sc(74.0, scale)
        .max(text.measure_width(lbl_txt, 11.0, scale, FontRole::UiRegular) + sc(20.0, scale));
    let hex_w = sc(74.0, scale)
        .max(text.measure_width(lbl_hex, 11.0, scale, FontRole::UiRegular) + sc(20.0, scale));
    let close_w = sc(76.0, scale)
        .max(text.measure_width(lbl_close, 11.0, scale, FontRole::UiRegular) + sc(20.0, scale));
    let btn_txt = Rect::new(sc(8.0, scale), sc(3.0, scale), txt_w, hdr_h - sc(6.0, scale));
    let btn_hex = Rect::new(btn_txt.x + btn_txt.w + sc(6.0, scale), sc(3.0, scale), hex_w, hdr_h - sc(6.0, scale));
    let btn_close = Rect::new(w - sc(8.0, scale) - close_w, sc(3.0, scale), close_w, hdr_h - sc(6.0, scale));

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  fonts: &mut CommanderFontEngine,
                  hex: bool,
                  scroll: usize| {
        surf.clear(pal.base);
        surf.fill_rect(0, 0, w, hdr_h, pal.window);
        surf.fill_rect(0, hdr_h, w, 1, pal.mid);
        draw_btn(surf, text, btn_txt, lbl_txt, !hex, false, &pal, 11.0, scale);
        draw_btn(surf, text, btn_hex, lbl_hex, hex, false, &pal, 11.0, scale);
        draw_btn(surf, text, btn_close, lbl_close, false, false, &pal, 11.0, scale);

        let lines = if hex { &hex_lines } else { &text_lines };
        let end = (scroll + vis_lines).min(lines.len());
        for (idx, ln) in lines[scroll.min(end)..end].iter().enumerate() {
            let ry = vp_y + idx as i32 * line_h;
            draw_line_cf(
                surf,
                fonts,
                ln,
                sc(8.0, scale),
                ry + line_h / 2,
                w - sc(16.0, scale),
                lpx,
                scale,
                FontRole::Mono,
                pal.text,
            );
        }

        surf.fill_rect(0, h - foot_h, w, foot_h, pal.window);
        surf.fill_rect(0, h - foot_h, w, 1, pal.mid);
        let st = format!(
            "{}  ·  {} {}  ·  Line {} / {}  ·  {} {}  ·  1={}  3={}  {}",
            if hex { "HEX" } else { "UTF-8" },
            raw.len(),
            i18n::tr("Bytes").to_lowercase(),
            (scroll + 1).min(lines.len().max(1)),
            lines.len(),
            i18n::tr("Font:"),
            viewer_font_label,
            i18n::tr("Text"),
            "Hex",
            i18n::tr("Close (Esc)"),
        );
        draw_line(
            surf,
            text,
            &st,
            sc(8.0, scale),
            h - foot_h / 2,
            w - sc(16.0, scale),
            11.0,
            scale,
            FontRole::UiRegular,
            pal.window_text,
        );
    };

    let prev_focus = conn
        .get_input_focus()
        .ok()
        .and_then(|c| c.reply().ok());
    render(&mut surf, text, fonts, hex_mode, scroll);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, win.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    while let Ok(ev) = conn.wait_for_event() {
        let cur_len = if hex_mode { hex_lines.len() } else { text_lines.len() };
        let max_scroll = cur_len.saturating_sub(vis_lines);
        match ev {
            Event::Expose(e) if e.count == 0 => {
                if e.window == win.window {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                } else if e.window == parent {
                    on_host_expose();
                }
            }
            Event::ClientMessage(cm)
                if cm.window == win.window
                    && cm.type_ == win.wm_protocols
                    && cm.data.as_data32()[0] == win.wm_delete_window =>
            {
                break;
            }
            Event::ButtonPress(b) if b.event == win.window => {
                if matches!(b.detail, 4..=7) {
                    let next = wheel_scrolled(scroll, max_scroll, b.detail);
                    if next != scroll {
                        scroll = next;
                        render(&mut surf, text, fonts, hex_mode, scroll);
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    }
                } else if b.detail == 1 {
                    let px = b.event_x as i32;
                    let py = b.event_y as i32;
                    if btn_close.contains(px, py) {
                        break;
                    } else if btn_txt.contains(px, py) {
                        hex_mode = false;
                        scroll = 0;
                        render(&mut surf, text, fonts, hex_mode, scroll);
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    } else if btn_hex.contains(px, py) {
                        hex_mode = true;
                        scroll = 0;
                        render(&mut surf, text, fonts, hex_mode, scroll);
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let ks = pkeys.group0_keysym(kp.detail);
                if ks == XK_ESCAPE || ks == XK_F3 || ks == b'q' as u32 {
                    break;
                }
                match ks {
                    x if x == b'1' as u32 => {
                        hex_mode = false;
                        scroll = 0;
                    }
                    x if x == b'3' as u32 => {
                        hex_mode = true;
                        scroll = 0;
                    }
                    XK_UP => scroll = scroll.saturating_sub(1),
                    XK_DOWN => scroll = (scroll + 1).min(max_scroll),
                    XK_PAGE_UP => scroll = scroll.saturating_sub(vis_lines.saturating_sub(1).max(1)),
                    XK_PAGE_DOWN => scroll = (scroll + vis_lines.saturating_sub(1).max(1)).min(max_scroll),
                    XK_HOME => scroll = 0,
                    XK_END => scroll = max_scroll,
                    _ => continue,
                }
                render(&mut surf, text, fonts, hex_mode, scroll);
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            _ => {}
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    if let Some(pf) = prev_focus {
        let _ = conn.set_input_focus(pf.revert_to, pf.focus, x11rb::CURRENT_TIME);
    }
    let _ = conn.flush();
    on_host_expose();
}

/// Built-in `Alt+F7` recursive file Search modal. Returns chosen file path to jump to.
#[allow(clippy::too_many_arguments)]
pub fn show_search_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    start_dir: &Path,
    on_host_expose: &mut dyn FnMut(),
) -> Option<PathBuf> {
    let w = sc(680.0, scale);
    let h = sc(480.0, scale);
    let (x, y) = centered_dialog_pos(conn, screen_num, parent, w, h);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w as u32,
        h as u32,
        w as u32,
        h as u32,
        Some((w as u32, h as u32)),
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION,
    ) else {
        return None;
    };
    setup_transient_dialog(
        conn,
        win.window,
        parent,
        i18n::tr("Find Files — NFUA Commander"),
    );
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let tkeys = crate::keytext::TextKeymap::from_connection(conn);
    let pal = Palette::for_mode(light);
    let lpx = 12.0;
    let pad = sc(12.0, scale);
    let lbl_search = i18n::tr("Search");
    let lbl_stop = i18n::tr("Stop");
    let lbl_go = i18n::tr("Go to file");
    let lbl_close = i18n::tr("Close");
    let search_bw = sc(90.0, scale).max(
        text.measure_width(lbl_search, 11.5, scale, FontRole::UiRegular)
            .max(text.measure_width(lbl_stop, 11.5, scale, FontRole::UiRegular))
            + sc(24.0, scale),
    );
    let close_bw = sc(96.0, scale)
        .max(text.measure_width(lbl_close, 11.5, scale, FontRole::UiRegular) + sc(24.0, scale));
    let go_bw = sc(94.0, scale)
        .max(text.measure_width(lbl_go, 11.5, scale, FontRole::UiRegular) + sc(24.0, scale));
    let inp_r = Rect::new(pad, sc(32.0, scale), w - pad * 3 - search_bw, sc(28.0, scale));
    let btn_search = Rect::new(inp_r.x + inp_r.w + pad, inp_r.y, search_bw, inp_r.h);
    let list_r = Rect::new(pad, sc(70.0, scale), w - pad * 2, h - sc(122.0, scale));
    let btn_close = Rect::new(w - pad - close_bw, h - pad - sc(30.0, scale), close_bw, sc(30.0, scale));
    let btn_go = Rect::new(btn_close.x - sc(8.0, scale) - go_bw, btn_close.y, go_bw, sc(30.0, scale));
    let row_h = sc(20.0, scale);
    let vis_rows = (list_r.h / row_h).max(1) as usize;

    let mut pattern = "*".to_string();
    let mut results: Vec<PathBuf> = Vec::new();
    let mut sel: usize = 0;
    let mut scroll: usize = 0;
    let mut searching = false;
    let mut cancel_flag = Arc::new(AtomicBool::new(false));
    let mut rx_opt: Option<mpsc::Receiver<Option<PathBuf>>> = None;

    let start_search = |pat: &str,
                        dir: &Path,
                        cancel_flag: &mut Arc<AtomicBool>,
                        rx_opt: &mut Option<mpsc::Receiver<Option<PathBuf>>>,
                        results: &mut Vec<PathBuf>,
                        searching: &mut bool| {
        cancel_flag.store(true, Ordering::Relaxed);
        *cancel_flag = Arc::new(AtomicBool::new(false));
        results.clear();
        *searching = true;
        let (tx, rx) = mpsc::channel();
        *rx_opt = Some(rx);
        let c = Arc::clone(cancel_flag);
        let root = dir.to_path_buf();
        let mut p = pat.trim().to_string();
        if p.is_empty() {
            p = "*".into();
        } else if !p.contains('*') && !p.contains('?') {
            p = format!("*{p}*");
        }
        thread::spawn(move || {
            let mut stack = vec![root];
            let mut found = 0usize;
            while let Some(d) = stack.pop() {
                if c.load(Ordering::Relaxed) || found >= 500 {
                    break;
                }
                let Ok(rd) = fs::read_dir(&d) else { continue };
                for ent in rd.flatten() {
                    if c.load(Ordering::Relaxed) || found >= 500 {
                        break;
                    }
                    let name = ent.file_name().to_string_lossy().into_owned();
                    let ep = ent.path();
                    if glob_match(&p, &name) {
                        let _ = tx.send(Some(ep.clone()));
                        found += 1;
                    }
                    if ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        stack.push(ep);
                    }
                }
            }
            let _ = tx.send(None);
        });
    };

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  pat: &str,
                  results: &[PathBuf],
                  sel: usize,
                  scroll: usize,
                  searching: bool| {
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, 1, pal.mid);
        let lbl = format!("{} {}:", i18n::tr("Search"), start_dir.display());
        draw_line(surf, text, &lbl, pad, sc(16.0, scale), w - pad * 2, 11.0, scale, FontRole::UiRegular, pal.window_text);
        surf.fill_rect(inp_r.x, inp_r.y, inp_r.w, inp_r.h, pal.input_bg);
        surf.stroke_rect(inp_r.x, inp_r.y, inp_r.w, inp_r.h, 1, pal.cursor_border);
        draw_line(surf, text, pat, inp_r.x + 6, inp_r.y + inp_r.h / 2, inp_r.w - 12, lpx, scale, FontRole::UiRegular, pal.text);
        draw_btn(surf, text, btn_search, if searching { lbl_stop } else { lbl_search }, true, false, &pal, 11.5, scale);

        surf.fill_rect(list_r.x, list_r.y, list_r.w, list_r.h, pal.base);
        surf.stroke_rect(list_r.x, list_r.y, list_r.w, list_r.h, 1, pal.mid);
        let end = (scroll + vis_rows).min(results.len());
        for (i, p) in results[scroll.min(end)..end].iter().enumerate() {
            let row = scroll + i;
            let ry = list_r.y + i as i32 * row_h;
            if row == sel {
                surf.fill_rect(list_r.x + 1, ry, list_r.w - 2, row_h, pal.highlight);
            }
            let fg = if row == sel { pal.highlighted_text } else { pal.text };
            let rel = p.strip_prefix(start_dir).unwrap_or(p).display().to_string();
            draw_line(surf, text, &rel, list_r.x + 6, ry + row_h / 2, list_r.w - 12, 11.0, scale, FontRole::UiRegular, fg);
        }

        let st = if searching {
            format!("{} {}: {}", i18n::tr("Searching…"), i18n::tr("Found").to_lowercase(), results.len())
        } else {
            format!("{}: {} ({})", i18n::tr("Found"), results.len(), i18n::tr("Files").to_lowercase())
        };
        draw_line(surf, text, &st, pad, btn_go.y + btn_go.h / 2, btn_go.x - pad * 2, 11.0, scale, FontRole::UiRegular, pal.window_text);
        draw_btn(surf, text, btn_go, lbl_go, !results.is_empty(), false, &pal, 11.5, scale);
        draw_btn(surf, text, btn_close, lbl_close, false, false, &pal, 11.5, scale);
    };

    let prev_focus = conn
        .get_input_focus()
        .ok()
        .and_then(|c| c.reply().ok());
    render(&mut surf, text, &pattern, &results, sel, scroll, searching);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, win.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let mut chosen: Option<PathBuf> = None;
    loop {
        if let Some(ref rx) = rx_opt {
            let mut changed = false;
            for _ in 0..64 {
                match rx.try_recv() {
                    Ok(Some(p)) => {
                        results.push(p);
                        changed = true;
                    }
                    Ok(None) => {
                        searching = false;
                        changed = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
            if !searching {
                rx_opt = None;
            }
            if changed {
                render(&mut surf, text, &pattern, &results, sel, scroll, searching);
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
        }
        let ev_opt = if searching {
            match conn.poll_for_event() {
                Ok(Some(e)) => Some(e),
                Ok(None) => {
                    thread::sleep(Duration::from_millis(16));
                    continue;
                }
                Err(_) => break,
            }
        } else {
            match conn.wait_for_event() {
                Ok(e) => Some(e),
                Err(_) => break,
            }
        };
        let Some(ev) = ev_opt else { continue };
        match ev {
            Event::Expose(e) if e.count == 0 => {
                if e.window == win.window {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                } else if e.window == parent {
                    on_host_expose();
                }
            }
            Event::ClientMessage(cm)
                if cm.window == win.window
                    && cm.type_ == win.wm_protocols
                    && cm.data.as_data32()[0] == win.wm_delete_window =>
            {
                break;
            }
            Event::ButtonPress(b) if b.event == win.window && b.detail == 1 => {
                let px = b.event_x as i32;
                let py = b.event_y as i32;
                if btn_close.contains(px, py) {
                    break;
                }
                if btn_search.contains(px, py) {
                    if searching {
                        cancel_flag.store(true, Ordering::Relaxed);
                        searching = false;
                        rx_opt = None;
                    } else {
                        sel = 0;
                        scroll = 0;
                        start_search(&pattern, start_dir, &mut cancel_flag, &mut rx_opt, &mut results, &mut searching);
                    }
                    render(&mut surf, text, &pattern, &results, sel, scroll, searching);
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                } else if btn_go.contains(px, py) {
                    if let Some(p) = results.get(sel) {
                        chosen = Some(p.clone());
                        break;
                    }
                } else if list_r.contains(px, py) {
                    let idx = scroll + ((py - list_r.y) / row_h) as usize;
                    if idx < results.len() {
                        sel = idx;
                        render(&mut surf, text, &pattern, &results, sel, scroll, searching);
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let ks = pkeys.group0_keysym(kp.detail);
                if ks == XK_ESCAPE {
                    break;
                }
                if ks == XK_RETURN || ks == XK_KP_ENTER {
                    if !results.is_empty() && !searching && !kp.state.contains(KeyButMask::SHIFT) {
                        chosen = results.get(sel).cloned();
                        break;
                    } else {
                        sel = 0;
                        scroll = 0;
                        start_search(&pattern, start_dir, &mut cancel_flag, &mut rx_opt, &mut results, &mut searching);
                    }
                } else if ks == XK_DOWN && !results.is_empty() {
                    sel = (sel + 1).min(results.len() - 1);
                    if sel >= scroll + vis_rows {
                        scroll = sel + 1 - vis_rows;
                    }
                } else if ks == XK_UP && !results.is_empty() {
                    sel = sel.saturating_sub(1);
                    if sel < scroll {
                        scroll = sel;
                    }
                } else if ks == XK_BACKSPACE {
                    pattern.pop();
                } else if ks == XK_TAB {
                    // ignore
                } else if !kp.state.contains(KeyButMask::CONTROL) {
                    if let Some(ch) = decode_key_char(conn, &tkeys, kp.detail, kp.state) {
                        pattern.push(ch);
                    }
                }
                render(&mut surf, text, &pattern, &results, sel, scroll, searching);
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            _ => {}
        }
    }

    cancel_flag.store(true, Ordering::Relaxed);
    surf.release(conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    if let Some(pf) = prev_focus {
        let _ = conn.set_input_focus(pf.revert_to, pf.focus, x11rb::CURRENT_TIME);
    }
    let _ = conn.flush();
    on_host_expose();
    chosen
}


/// User font selection returned/applied by `show_font_dialog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontPickerSelection {
    pub font_family: String,
    pub font_size: u32,
    pub font_bold: bool,
    pub viewer_font_family: String,
    pub viewer_font_size: u32,
}

/// Callback event emitted while the Font Picker modal is open.
pub enum FontDialogEvent<'a> {
    HostExpose,
    Apply(&'a FontPickerSelection),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontTab {
    Panels,
    Viewer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontHover {
    None,
    TabPanels,
    TabViewer,
    ClearSearch,
    FamRow(usize),
    BtnMinus,
    BtnPlus,
    SizeRow(usize),
    BoldCheck,
    BtnReset,
    BtnOk,
    BtnApply,
    BtnCancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontDrag {
    None,
    FamSb(i32),
    SizeSb(i32),
}

const FONT_PICKER_SIZES: [u32; 17] = [
    8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
];

fn ensure_row_visible(idx: usize, scroll: &mut usize, vis_rows: usize, total: usize) {
    let max_s = total.saturating_sub(vis_rows);
    if idx < *scroll {
        *scroll = idx;
    } else if idx >= *scroll + vis_rows {
        *scroll = idx + 1 - vis_rows;
    }
    *scroll = (*scroll).min(max_s);
}

fn font_list_vscroll(
    list_r: Rect,
    sb_w: i32,
    vis_rows: usize,
    total: usize,
    scroll: usize,
    scale: f32,
) -> Option<VScrollbar> {
    let track_h = (list_r.h - 2).max(0);
    VScrollbar::from_counts(
        list_r.x + list_r.w - sb_w - 1,
        list_r.y + 1,
        sb_w,
        track_h,
        vis_rows as i32,
        total as i32,
        scroll as i32,
        VScrollbar::min_thumb_px(sb_w, track_h),
        sc(16.0, scale).max(16),
    )
}

/// Modern searchable Font Picker dialog (`Configuration -> Options -> Font…` / `Show -> Font…`).
///
/// Enumerates ALL installed system font families dynamically via `fc-list : family`,
/// provides instant search filtering, `8..=24 pt` size selection, Bold toggle,
/// live FreeType preview strip, and `Reset to default` / `Apply` / `OK` / `Cancel`.
#[allow(clippy::too_many_arguments)]
pub fn show_font_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    initial: &FontPickerSelection,
    on_event: &mut dyn FnMut(FontDialogEvent<'_>),
) -> Option<FontPickerSelection> {
    let installed = fonts::enumerate_system_fonts();
    let installed_count = installed.len();
    let mut all_families = Vec::with_capacity(installed_count + 1);
    all_families.push(SYSTEM_DEFAULT_FONT.to_string());
    for fam in installed {
        if !fam.eq_ignore_ascii_case(SYSTEM_DEFAULT_FONT) {
            all_families.push(fam);
        }
    }

    let mut sel = initial.clone();
    if is_system_default_font(&sel.font_family) {
        sel.font_family = SYSTEM_DEFAULT_FONT.to_string();
    }
    if is_system_default_font(&sel.viewer_font_family) {
        sel.viewer_font_family = SYSTEM_DEFAULT_FONT.to_string();
    }
    sel.font_size = sel.font_size.clamp(MIN_FONT_PT, MAX_FONT_PT);
    sel.viewer_font_size = sel.viewer_font_size.clamp(MIN_FONT_PT, MAX_FONT_PT);

    let init_panel_fam = (!is_system_default_font(&sel.font_family)).then_some(sel.font_family.as_str());
    let init_viewer_fam =
        (!is_system_default_font(&sel.viewer_font_family)).then_some(sel.viewer_font_family.as_str());
    let mut preview_fonts = CommanderFontEngine::new(init_panel_fam, init_viewer_fam, text.mode());

    let ui_lpx = 11.5;
    let lbl_panels = i18n::tr("File Panels");
    let lbl_viewer = i18n::tr("F3 Viewer");
    let lbl_reset = i18n::tr("Reset to default");
    let lbl_ok = i18n::tr("OK");
    let lbl_apply = i18n::tr("Apply");
    let lbl_cancel = i18n::tr("Cancel");

    let pad = sc(14.0, scale);
    let mw_btn = |t: &mut TextEngine, lbl: &str, min_lp: f32| -> i32 {
        sc(min_lp, scale).max(t.measure_width(lbl, ui_lpx, scale, FontRole::UiRegular) + sc(22.0, scale))
    };
    let tab_panels_w = mw_btn(text, lbl_panels, 116.0);
    let tab_viewer_w = mw_btn(text, lbl_viewer, 108.0);
    let reset_w = mw_btn(text, lbl_reset, 138.0);
    let ok_w = mw_btn(text, lbl_ok, 84.0);
    let apply_w = mw_btn(text, lbl_apply, 84.0);
    let cancel_w = mw_btn(text, lbl_cancel, 84.0);
    let min_bottom_w = pad * 2 + reset_w + ok_w + apply_w + cancel_w + sc(48.0, scale);
    let fam_w = sc(384.0, scale);
    let right_min_w = sc(240.0, scale)
        .max(
            text.measure_width(i18n::tr("Bold panel font"), ui_lpx, scale, FontRole::UiRegular)
                + sc(40.0, scale),
        )
        .max(
            text.measure_width(i18n::tr("Viewer renders in Regular weight"), 10.5, scale, FontRole::UiRegular)
                + sc(16.0, scale),
        );
    let w = sc(680.0, scale)
        .max(min_bottom_w)
        .max(pad * 2 + fam_w + sc(12.0, scale) + right_min_w);
    let h = sc(520.0, scale);
    let (x, y) = centered_dialog_pos(conn, screen_num, parent, w, h);
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        w as u32,
        h as u32,
        w as u32,
        h as u32,
        Some((w as u32, h as u32)),
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    ) else {
        return None;
    };
    setup_transient_dialog(conn, win.window, parent, i18n::tr("Font — NFUA Commander"));

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w as u32, h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let tkeys = crate::keytext::TextKeymap::from_connection(conn);
    let pal = Palette::for_mode(light);

    let tab_h = sc(28.0, scale);
    let tab_panels_r = Rect::new(pad, pad, tab_panels_w, tab_h);
    let tab_viewer_r = Rect::new(
        tab_panels_r.x + tab_panels_r.w + sc(6.0, scale),
        pad,
        tab_viewer_w,
        tab_h,
    );

    let right_x = pad + fam_w + sc(12.0, scale);
    let right_w = (w - pad - right_x).max(sc(120.0, scale));

    let hdr_y = sc(54.0, scale);
    let inp_y = sc(70.0, scale);
    let inp_h = sc(28.0, scale);
    let search_r = Rect::new(pad, inp_y, fam_w, inp_h);
    let clear_r = Rect::new(
        search_r.x + search_r.w - sc(24.0, scale),
        search_r.y + sc(3.0, scale),
        sc(21.0, scale),
        search_r.h - sc(6.0, scale),
    );

    let step_w = sc(32.0, scale);
    let btn_minus_r = Rect::new(right_x, inp_y, step_w, inp_h);
    let btn_plus_r = Rect::new(right_x + right_w - step_w, inp_y, step_w, inp_h);
    let size_disp_r = Rect::new(
        btn_minus_r.x + btn_minus_r.w + sc(4.0, scale),
        inp_y,
        (right_w - step_w * 2 - sc(8.0, scale)).max(sc(30.0, scale)),
        inp_h,
    );

    let list_y = sc(104.0, scale);
    let fam_list_r = Rect::new(pad, list_y, fam_w, sc(212.0, scale));
    let size_list_r = Rect::new(right_x, list_y, right_w, sc(172.0, scale));
    let bold_chk_r = Rect::new(right_x, sc(284.0, scale), right_w, sc(32.0, scale));

    let sb_w = sc(14.0, scale);
    let row_h = sc(22.0, scale);
    let fam_vis_rows = ((fam_list_r.h - 2) / row_h.max(1)).max(1) as usize;
    let size_vis_rows = ((size_list_r.h - 2) / row_h.max(1)).max(1) as usize;

    let prev_lbl_y = sc(334.0, scale);
    let prev_r = Rect::new(pad, sc(348.0, scale), w - pad * 2, sc(114.0, scale));

    let btn_h = sc(30.0, scale);
    let btn_y = h - pad - btn_h;
    let btn_reset_r = Rect::new(pad, btn_y, reset_w, btn_h);
    let btn_cancel_r = Rect::new(w - pad - cancel_w, btn_y, cancel_w, btn_h);
    let btn_apply_r = Rect::new(btn_cancel_r.x - sc(8.0, scale) - apply_w, btn_y, apply_w, btn_h);
    let btn_ok_r = Rect::new(btn_apply_r.x - sc(8.0, scale) - ok_w, btn_y, ok_w, btn_h);

    let mut tab = FontTab::Panels;
    let mut filter = String::new();
    let mut shown = fonts::filter_font_families(&all_families, &filter);
    let mut fam_scroll: usize = shown
        .iter()
        .position(|f| f.eq_ignore_ascii_case(&sel.font_family))
        .unwrap_or(0)
        .saturating_sub(3)
        .min(shown.len().saturating_sub(fam_vis_rows));
    let mut size_scroll: usize = FONT_PICKER_SIZES
        .iter()
        .position(|&sz| sz == sel.font_size)
        .unwrap_or(1)
        .saturating_sub(2)
        .min(FONT_PICKER_SIZES.len().saturating_sub(size_vis_rows));
    let mut hover = FontHover::None;
    let mut drag = FontDrag::None;
    let mut last_fam_click: Option<(Instant, usize)> = None;

    fn cur_family_of(t: FontTab, s: &FontPickerSelection) -> &str {
        match t {
            FontTab::Panels => &s.font_family,
            FontTab::Viewer => &s.viewer_font_family,
        }
    }
    let cur_size_of = |t: FontTab, s: &FontPickerSelection| -> u32 {
        match t {
            FontTab::Panels => s.font_size,
            FontTab::Viewer => s.viewer_font_size,
        }
    };
    let set_cur_family = |t: FontTab, s: &mut FontPickerSelection, fam: String| match t {
        FontTab::Panels => s.font_family = fam,
        FontTab::Viewer => s.viewer_font_family = fam,
    };
    let set_cur_size = |t: FontTab, s: &mut FontPickerSelection, sz: u32| {
        let clamped = sz.clamp(MIN_FONT_PT, MAX_FONT_PT);
        match t {
            FontTab::Panels => s.font_size = clamped,
            FontTab::Viewer => s.viewer_font_size = clamped,
        }
    };
    let sync_preview = |pf: &mut Option<CommanderFontEngine>, s: &FontPickerSelection| {
        if let Some(ref mut eng) = pf {
            let pfam = (!is_system_default_font(&s.font_family)).then_some(s.font_family.as_str());
            let vfam = (!is_system_default_font(&s.viewer_font_family))
                .then_some(s.viewer_font_family.as_str());
            eng.set_panel_font(pfam);
            eng.set_viewer_font(vfam);
        }
    };

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  pf: &mut Option<CommanderFontEngine>,
                  tab: FontTab,
                  sel: &FontPickerSelection,
                  filter: &str,
                  shown: &[String],
                  fam_scroll: usize,
                  size_scroll: usize,
                  hover: FontHover| {
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, 1, pal.mid);

        // 1. Target tabs (File Panels / F3 Viewer) + active summary
        draw_btn(
            surf,
            text,
            tab_panels_r,
            lbl_panels,
            tab == FontTab::Panels,
            hover == FontHover::TabPanels,
            &pal,
            ui_lpx,
            scale,
        );
        draw_btn(
            surf,
            text,
            tab_viewer_r,
            lbl_viewer,
            tab == FontTab::Viewer,
            hover == FontHover::TabViewer,
            &pal,
            ui_lpx,
            scale,
        );

        let cur_fam = cur_family_of(tab, sel);
        let disp_fam = if is_system_default_font(cur_fam) {
            i18n::tr(SYSTEM_DEFAULT_FONT)
        } else {
            cur_fam
        };
        let cur_sz = cur_size_of(tab, sel);
        let pt_lbl = i18n::tr("pt");
        let summary = if tab == FontTab::Panels {
            format!(
                "{disp_fam} · {cur_sz} {pt_lbl}{}",
                if sel.font_bold {
                    format!(" · {}", i18n::tr("Bold"))
                } else {
                    String::new()
                }
            )
        } else {
            format!("{disp_fam} · {cur_sz} {pt_lbl}")
        };
        let sum_x = tab_viewer_r.x + tab_viewer_r.w + sc(12.0, scale);
        draw_line(
            surf,
            text,
            &summary,
            sum_x,
            tab_panels_r.y + tab_panels_r.h / 2,
            (w - pad - sum_x).max(20),
            11.0,
            scale,
            FontRole::UiRegular,
            pal.hidden,
        );

        // 2. Column headers
        let fam_hdr = if filter.trim().is_empty() {
            format!(
                "{} ({}: {installed_count}):",
                i18n::tr("Font family"),
                i18n::tr("Installed").to_lowercase()
            )
        } else {
            format!(
                "{} ({} / {}):",
                i18n::tr("Font family"),
                shown.len(),
                all_families.len()
            )
        };
        draw_line(
            surf,
            text,
            &fam_hdr,
            pad,
            hdr_y,
            fam_w,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.window_text,
        );
        draw_line(
            surf,
            text,
            i18n::tr("Size (8–24 pt):"),
            right_x,
            hdr_y,
            right_w,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.window_text,
        );

        // 3. Search / filter input
        surf.fill_rect(search_r.x, search_r.y, search_r.w, search_r.h, pal.input_bg);
        surf.stroke_rect(
            search_r.x,
            search_r.y,
            search_r.w,
            search_r.h,
            1,
            pal.cursor_border,
        );
        let search_tx = search_r.x + sc(6.0, scale);
        let search_max_w = if filter.is_empty() {
            search_r.w - sc(12.0, scale)
        } else {
            clear_r.x - search_tx - sc(4.0, scale)
        };
        if filter.is_empty() {
            draw_line(
                surf,
                text,
                i18n::tr("Type to filter fonts (e.g. mono, arial, noto)…"),
                search_tx,
                search_r.y + search_r.h / 2,
                search_max_w,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.hidden,
            );
            surf.fill_rect(
                search_tx,
                search_r.y + sc(5.0, scale),
                sc(1.0, scale).max(1),
                search_r.h - sc(10.0, scale),
                pal.text,
            );
        } else {
            draw_line(
                surf,
                text,
                filter,
                search_tx,
                search_r.y + search_r.h / 2,
                search_max_w,
                ui_lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let cx = (search_tx + text.measure_width(filter, ui_lpx, scale, FontRole::UiRegular))
                .min(clear_r.x - sc(3.0, scale));
            surf.fill_rect(
                cx,
                search_r.y + sc(5.0, scale),
                sc(1.0, scale).max(1),
                search_r.h - sc(10.0, scale),
                pal.text,
            );
            let cbg = if hover == FontHover::ClearSearch {
                pal.button_hover
            } else {
                pal.button
            };
            surf.fill_rect(clear_r.x, clear_r.y, clear_r.w, clear_r.h, cbg);
            surf.stroke_rect(clear_r.x, clear_r.y, clear_r.w, clear_r.h, 1, pal.mid);
            let cw = text.measure_width("×", 11.5, scale, FontRole::UiRegular);
            draw_line(
                surf,
                text,
                "×",
                clear_r.x + (clear_r.w - cw) / 2,
                clear_r.y + clear_r.h / 2,
                clear_r.w - 2,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.window_text,
            );
        }

        // 4. Size stepper (- / current / +)
        draw_btn(
            surf,
            text,
            btn_minus_r,
            "−",
            false,
            hover == FontHover::BtnMinus,
            &pal,
            12.0,
            scale,
        );
        surf.fill_rect(
            size_disp_r.x,
            size_disp_r.y,
            size_disp_r.w,
            size_disp_r.h,
            pal.input_bg,
        );
        surf.stroke_rect(
            size_disp_r.x,
            size_disp_r.y,
            size_disp_r.w,
            size_disp_r.h,
            1,
            pal.mid,
        );
        let sz_txt = format!("{cur_sz} {pt_lbl}");
        let sz_tw = text.measure_width(&sz_txt, ui_lpx, scale, FontRole::UiBold);
        draw_line(
            surf,
            text,
            &sz_txt,
            size_disp_r.x + (size_disp_r.w - sz_tw) / 2,
            size_disp_r.y + size_disp_r.h / 2,
            size_disp_r.w - 6,
            ui_lpx,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        draw_btn(
            surf,
            text,
            btn_plus_r,
            "+",
            false,
            hover == FontHover::BtnPlus,
            &pal,
            12.0,
            scale,
        );

        // 5. Scrollable font family list
        surf.fill_rect(fam_list_r.x, fam_list_r.y, fam_list_r.w, fam_list_r.h, pal.base);
        surf.stroke_rect(fam_list_r.x, fam_list_r.y, fam_list_r.w, fam_list_r.h, 1, pal.mid);
        let need_fam_sb = shown.len() > fam_vis_rows;
        let fam_inner_w = fam_list_r.w - 2 - if need_fam_sb { sb_w } else { 0 };

        if shown.is_empty() {
            draw_line(
                surf,
                text,
                i18n::tr("No matching font families"),
                fam_list_r.x + sc(8.0, scale),
                fam_list_r.y + row_h,
                fam_inner_w - sc(12.0, scale),
                11.0,
                scale,
                FontRole::UiRegular,
                pal.hidden,
            );
        } else {
            let end = (fam_scroll + fam_vis_rows).min(shown.len());
            for (i, fam) in shown[fam_scroll.min(end)..end].iter().enumerate() {
                let row = fam_scroll + i;
                let ry = fam_list_r.y + 1 + (i as i32) * row_h;
                let is_sel = fam.eq_ignore_ascii_case(cur_fam);
                if is_sel {
                    surf.fill_rect(fam_list_r.x + 1, ry, fam_inner_w, row_h, pal.highlight);
                } else if hover == FontHover::FamRow(row) {
                    surf.fill_rect(fam_list_r.x + 1, ry, fam_inner_w, row_h, pal.button_hover);
                }
                let fg = if is_sel {
                    pal.highlighted_text
                } else {
                    pal.text
                };
                let is_sys = fam.eq_ignore_ascii_case(SYSTEM_DEFAULT_FONT);
                let role = if is_sys {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                };
                let fam_disp = if is_sys {
                    i18n::tr(SYSTEM_DEFAULT_FONT)
                } else {
                    fam.as_str()
                };
                draw_line(
                    surf,
                    text,
                    fam_disp,
                    fam_list_r.x + sc(7.0, scale),
                    ry + row_h / 2,
                    fam_inner_w - sc(12.0, scale),
                    11.0,
                    scale,
                    role,
                    fg,
                );
            }
        }
        if let Some(sb) = font_list_vscroll(fam_list_r, sb_w, fam_vis_rows, shown.len(), fam_scroll, scale) {
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.sb_track);
            surf.fill_rect(sb.track_x + 1, sb.thumb_y, (sb.track_w - 2).max(1), sb.thumb_h, pal.sb_thumb);
        }

        // 6. Scrollable size list (8..=24 pt)
        surf.fill_rect(
            size_list_r.x,
            size_list_r.y,
            size_list_r.w,
            size_list_r.h,
            pal.base,
        );
        surf.stroke_rect(
            size_list_r.x,
            size_list_r.y,
            size_list_r.w,
            size_list_r.h,
            1,
            pal.mid,
        );
        let need_sz_sb = FONT_PICKER_SIZES.len() > size_vis_rows;
        let sz_inner_w = size_list_r.w - 2 - if need_sz_sb { sb_w } else { 0 };
        let sz_end = (size_scroll + size_vis_rows).min(FONT_PICKER_SIZES.len());
        for (i, &sz) in FONT_PICKER_SIZES[size_scroll.min(sz_end)..sz_end].iter().enumerate() {
            let row = size_scroll + i;
            let ry = size_list_r.y + 1 + (i as i32) * row_h;
            let is_sel = sz == cur_sz;
            if is_sel {
                surf.fill_rect(size_list_r.x + 1, ry, sz_inner_w, row_h, pal.highlight);
            } else if hover == FontHover::SizeRow(row) {
                surf.fill_rect(size_list_r.x + 1, ry, sz_inner_w, row_h, pal.button_hover);
            }
            let fg = if is_sel {
                pal.highlighted_text
            } else {
                pal.text
            };
            let lbl = if sz == DEFAULT_FONT_PT {
                format!("{sz} {pt_lbl}{}", i18n::tr("  [default]"))
            } else {
                format!("{sz} {pt_lbl}")
            };
            draw_line(
                surf,
                text,
                &lbl,
                size_list_r.x + sc(8.0, scale),
                ry + row_h / 2,
                sz_inner_w - sc(12.0, scale),
                11.0,
                scale,
                FontRole::UiRegular,
                fg,
            );
        }
        if let Some(sb) = font_list_vscroll(size_list_r, sb_w, size_vis_rows, FONT_PICKER_SIZES.len(), size_scroll, scale) {
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.sb_track);
            surf.fill_rect(sb.track_x + 1, sb.thumb_y, (sb.track_w - 2).max(1), sb.thumb_h, pal.sb_thumb);
        }

        // 7. Bold toggle checkbox (Panels tab) / Viewer weight info (Viewer tab)
        if tab == FontTab::Panels {
            if hover == FontHover::BoldCheck {
                surf.fill_rect(
                    bold_chk_r.x,
                    bold_chk_r.y,
                    bold_chk_r.w,
                    bold_chk_r.h,
                    pal.button_hover,
                );
            }
            let box_sz = sc(16.0, scale);
            let bx = bold_chk_r.x + sc(4.0, scale);
            let by = bold_chk_r.y + (bold_chk_r.h - box_sz) / 2;
            surf.fill_rect(
                bx,
                by,
                box_sz,
                box_sz,
                if sel.font_bold {
                    pal.highlight
                } else {
                    pal.input_bg
                },
            );
            surf.stroke_rect(
                bx,
                by,
                box_sz,
                box_sz,
                1,
                if sel.font_bold {
                    pal.cursor_border
                } else {
                    pal.mid
                },
            );
            if sel.font_bold {
                let cw = text.measure_width("✓", 11.0, scale, FontRole::UiBold);
                draw_line(
                    surf,
                    text,
                    "✓",
                    bx + (box_sz - cw) / 2,
                    by + box_sz / 2,
                    box_sz,
                    11.0,
                    scale,
                    FontRole::UiBold,
                    pal.highlighted_text,
                );
            }
            draw_line(
                surf,
                text,
                i18n::tr("Bold panel font"),
                bx + box_sz + sc(8.0, scale),
                bold_chk_r.y + bold_chk_r.h / 2,
                bold_chk_r.w - box_sz - sc(14.0, scale),
                ui_lpx,
                scale,
                FontRole::UiRegular,
                pal.window_text,
            );
        } else {
            draw_line(
                surf,
                text,
                i18n::tr("Viewer renders in Regular weight"),
                bold_chk_r.x + sc(2.0, scale),
                bold_chk_r.y + bold_chk_r.h / 2,
                bold_chk_r.w - sc(4.0, scale),
                10.5,
                scale,
                FontRole::UiRegular,
                pal.hidden,
            );
        }

        // 8. Live Preview Strip
        let resolved_file = pf
            .as_ref()
            .and_then(|eng| match tab {
                FontTab::Panels => eng.panel_path_for(sel.font_bold),
                FontTab::Viewer => eng.viewer_path(),
            })
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let prev_title = format!("{} — {summary}", i18n::tr("Preview"));
        let file_w = if resolved_file.is_empty() {
            0
        } else {
            text.measure_width(resolved_file, 10.5, scale, FontRole::UiRegular) + sc(10.0, scale)
        };
        draw_line(
            surf,
            text,
            &prev_title,
            pad,
            prev_lbl_y,
            (prev_r.w - file_w).max(sc(120.0, scale)),
            11.0,
            scale,
            FontRole::UiRegular,
            pal.window_text,
        );
        if !resolved_file.is_empty() {
            let fx = prev_r.x + prev_r.w - file_w + sc(10.0, scale);
            draw_line(
                surf,
                text,
                resolved_file,
                fx,
                prev_lbl_y,
                file_w,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.hidden,
            );
        }

        surf.fill_rect(prev_r.x, prev_r.y, prev_r.w, prev_r.h, pal.base);
        surf.stroke_rect(prev_r.x, prev_r.y, prev_r.w, prev_r.h, 1, pal.mid);

        let prev_lpx = pt_to_logical_px(cur_sz);
        let prev_role = match tab {
            FontTab::Panels if sel.font_bold => FontRole::UiBold,
            FontTab::Panels => FontRole::UiRegular,
            FontTab::Viewer => FontRole::Mono,
        };
        let sample_1 = "2026-12-02  14:30   1,42 GB   example_file.rs";
        let sample_2 = match tab {
            FontTab::Panels => "[Documents]  <DIR>   Привіт є і ї ґ   notes_2026.txt",
            FontTab::Viewer => "00000000  4E 46 55 41 20 43 6F 6D  NFUA Commander",
        };
        let px_pad = sc(10.0, scale);
        let prev_max_w = prev_r.w - px_pad * 2;
        if let Some(ref mut eng) = pf {
            let (_asc, _desc, lh) = eng.line_metrics(prev_lpx, scale, prev_role);
            let gap = sc(8.0, scale);
            let inner_h = prev_r.h - sc(12.0, scale);
            if lh * 2 + gap <= inner_h {
                let top = prev_r.y + (prev_r.h - (lh * 2 + gap)) / 2;
                draw_line_cf(
                    surf,
                    eng,
                    sample_1,
                    prev_r.x + px_pad,
                    top + lh / 2,
                    prev_max_w,
                    prev_lpx,
                    scale,
                    prev_role,
                    pal.text,
                );
                draw_line_cf(
                    surf,
                    eng,
                    sample_2,
                    prev_r.x + px_pad,
                    top + lh + gap + lh / 2,
                    prev_max_w,
                    prev_lpx,
                    scale,
                    prev_role,
                    pal.hidden,
                );
            } else {
                draw_line_cf(
                    surf,
                    eng,
                    sample_1,
                    prev_r.x + px_pad,
                    prev_r.y + prev_r.h / 2,
                    prev_max_w,
                    prev_lpx,
                    scale,
                    prev_role,
                    pal.text,
                );
            }
        } else {
            draw_line(
                surf,
                text,
                sample_1,
                prev_r.x + px_pad,
                prev_r.y + prev_r.h / 2,
                prev_max_w,
                prev_lpx,
                scale,
                prev_role,
                pal.text,
            );
        }

        // 9. Action buttons (Reset to default | OK | Apply | Cancel)
        draw_btn(
            surf,
            text,
            btn_reset_r,
            lbl_reset,
            false,
            hover == FontHover::BtnReset,
            &pal,
            ui_lpx,
            scale,
        );
        draw_btn(
            surf,
            text,
            btn_ok_r,
            lbl_ok,
            true,
            hover == FontHover::BtnOk,
            &pal,
            ui_lpx,
            scale,
        );
        draw_btn(
            surf,
            text,
            btn_apply_r,
            lbl_apply,
            false,
            hover == FontHover::BtnApply,
            &pal,
            ui_lpx,
            scale,
        );
        draw_btn(
            surf,
            text,
            btn_cancel_r,
            lbl_cancel,
            false,
            hover == FontHover::BtnCancel,
            &pal,
            ui_lpx,
            scale,
        );
    };

    let hit_hover = |px: i32,
                     py: i32,
                     tab: FontTab,
                     filter: &str,
                     shown: &[String],
                     fam_scroll: usize,
                     size_scroll: usize|
     -> FontHover {
        if tab_panels_r.contains(px, py) {
            return FontHover::TabPanels;
        }
        if tab_viewer_r.contains(px, py) {
            return FontHover::TabViewer;
        }
        if !filter.is_empty() && clear_r.contains(px, py) {
            return FontHover::ClearSearch;
        }
        if btn_minus_r.contains(px, py) {
            return FontHover::BtnMinus;
        }
        if btn_plus_r.contains(px, py) {
            return FontHover::BtnPlus;
        }
        if tab == FontTab::Panels && bold_chk_r.contains(px, py) {
            return FontHover::BoldCheck;
        }
        if btn_reset_r.contains(px, py) {
            return FontHover::BtnReset;
        }
        if btn_ok_r.contains(px, py) {
            return FontHover::BtnOk;
        }
        if btn_apply_r.contains(px, py) {
            return FontHover::BtnApply;
        }
        if btn_cancel_r.contains(px, py) {
            return FontHover::BtnCancel;
        }
        let need_fam_sb = shown.len() > fam_vis_rows;
        let fam_content = Rect::new(
            fam_list_r.x + 1,
            fam_list_r.y + 1,
            fam_list_r.w - 2 - if need_fam_sb { sb_w } else { 0 },
            fam_list_r.h - 2,
        );
        if fam_content.contains(px, py) {
            let row = fam_scroll + ((py - fam_content.y) / row_h.max(1)) as usize;
            if row < shown.len() {
                return FontHover::FamRow(row);
            }
        }
        let need_sz_sb = FONT_PICKER_SIZES.len() > size_vis_rows;
        let sz_content = Rect::new(
            size_list_r.x + 1,
            size_list_r.y + 1,
            size_list_r.w - 2 - if need_sz_sb { sb_w } else { 0 },
            size_list_r.h - 2,
        );
        if sz_content.contains(px, py) {
            let row = size_scroll + ((py - sz_content.y) / row_h.max(1)) as usize;
            if row < FONT_PICKER_SIZES.len() {
                return FontHover::SizeRow(row);
            }
        }
        FontHover::None
    };

    let prev_focus = conn.get_input_focus().ok().and_then(|c| c.reply().ok());
    render(
        &mut surf,
        text,
        &mut preview_fonts,
        tab,
        &sel,
        &filter,
        &shown,
        fam_scroll,
        size_scroll,
        hover,
    );
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, win.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let mut accepted: Option<FontPickerSelection> = None;
    while let Ok(ev) = conn.wait_for_event() {
        match ev {
            Event::Expose(e) if e.count == 0 => {
                if e.window == win.window {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                } else if e.window == parent {
                    on_event(FontDialogEvent::HostExpose);
                }
            }
            Event::ClientMessage(cm)
                if cm.window == win.window
                    && cm.type_ == win.wm_protocols
                    && cm.data.as_data32()[0] == win.wm_delete_window =>
            {
                break;
            }
            Event::MotionNotify(m) if m.event == win.window => {
                let px = m.event_x as i32;
                let py = m.event_y as i32;
                let mut changed = false;
                match drag {
                    FontDrag::FamSb(grab) => {
                        if let Some(sb) = font_list_vscroll(fam_list_r, sb_w, fam_vis_rows, shown.len(), fam_scroll, scale) {
                            let ns = sb.drag_scroll(py, grab).max(0) as usize;
                            if ns != fam_scroll {
                                fam_scroll = ns;
                                changed = true;
                            }
                        }
                    }
                    FontDrag::SizeSb(grab) => {
                        if let Some(sb) = font_list_vscroll(size_list_r, sb_w, size_vis_rows, FONT_PICKER_SIZES.len(), size_scroll, scale) {
                            let ns = sb.drag_scroll(py, grab).max(0) as usize;
                            if ns != size_scroll {
                                size_scroll = ns;
                                changed = true;
                            }
                        }
                    }
                    FontDrag::None => {
                        let nh = hit_hover(px, py, tab, &filter, &shown, fam_scroll, size_scroll);
                        if nh != hover {
                            hover = nh;
                            changed = true;
                        }
                    }
                }
                if changed {
                    render(
                        &mut surf,
                        text,
                        &mut preview_fonts,
                        tab,
                        &sel,
                        &filter,
                        &shown,
                        fam_scroll,
                        size_scroll,
                        hover,
                    );
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
            }
            Event::ButtonRelease(br) if br.event == win.window && br.detail == 1 => {
                drag = FontDrag::None;
            }
            Event::ButtonPress(b) if b.event == win.window => {
                let px = b.event_x as i32;
                let py = b.event_y as i32;
                if matches!(b.detail, 4..=7) {
                    let before = (fam_scroll, size_scroll);
                    if fam_list_r.contains(px, py) {
                        let max_s = shown.len().saturating_sub(fam_vis_rows);
                        fam_scroll = wheel_scrolled(fam_scroll, max_s, b.detail);
                    } else if size_list_r.contains(px, py) {
                        let max_s = FONT_PICKER_SIZES.len().saturating_sub(size_vis_rows);
                        size_scroll = wheel_scrolled(size_scroll, max_s, b.detail);
                    }
                    if (fam_scroll, size_scroll) != before {
                        render(
                            &mut surf,
                            text,
                            &mut preview_fonts,
                            tab,
                            &sel,
                            &filter,
                            &shown,
                            fam_scroll,
                            size_scroll,
                            hover,
                        );
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    }
                    continue;
                }
                if b.detail != 1 {
                    continue;
                }

                if btn_cancel_r.contains(px, py) {
                    break;
                }
                if btn_ok_r.contains(px, py) {
                    on_event(FontDialogEvent::Apply(&sel));
                    accepted = Some(sel.clone());
                    break;
                }
                if btn_apply_r.contains(px, py) {
                    on_event(FontDialogEvent::Apply(&sel));
                    render(
                        &mut surf,
                        text,
                        &mut preview_fonts,
                        tab,
                        &sel,
                        &filter,
                        &shown,
                        fam_scroll,
                        size_scroll,
                        hover,
                    );
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                    continue;
                }
                if btn_reset_r.contains(px, py) {
                    sel = FontPickerSelection {
                        font_family: SYSTEM_DEFAULT_FONT.to_string(),
                        font_size: DEFAULT_FONT_PT,
                        font_bold: true,
                        viewer_font_family: SYSTEM_DEFAULT_FONT.to_string(),
                        viewer_font_size: DEFAULT_FONT_PT,
                    };
                    filter.clear();
                    shown = fonts::filter_font_families(&all_families, &filter);
                    fam_scroll = 0;
                    size_scroll = 0;
                    sync_preview(&mut preview_fonts, &sel);
                    render(
                        &mut surf,
                        text,
                        &mut preview_fonts,
                        tab,
                        &sel,
                        &filter,
                        &shown,
                        fam_scroll,
                        size_scroll,
                        hover,
                    );
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                    continue;
                }
                if tab_panels_r.contains(px, py) || tab_viewer_r.contains(px, py) {
                    let next_tab = if tab_panels_r.contains(px, py) {
                        FontTab::Panels
                    } else {
                        FontTab::Viewer
                    };
                    if next_tab != tab {
                        tab = next_tab;
                        let cf = cur_family_of(tab, &sel);
                        if let Some(idx) = shown.iter().position(|f| f.eq_ignore_ascii_case(cf)) {
                            ensure_row_visible(idx, &mut fam_scroll, fam_vis_rows, shown.len());
                        }
                        let csz = cur_size_of(tab, &sel);
                        if let Some(idx) = FONT_PICKER_SIZES.iter().position(|&sz| sz == csz) {
                            ensure_row_visible(
                                idx,
                                &mut size_scroll,
                                size_vis_rows,
                                FONT_PICKER_SIZES.len(),
                            );
                        }
                    }
                } else if !filter.is_empty() && clear_r.contains(px, py) {
                    filter.clear();
                    shown = fonts::filter_font_families(&all_families, &filter);
                    let cf = cur_family_of(tab, &sel);
                    if let Some(idx) = shown.iter().position(|f| f.eq_ignore_ascii_case(cf)) {
                        ensure_row_visible(idx, &mut fam_scroll, fam_vis_rows, shown.len());
                    } else {
                        fam_scroll = 0;
                    }
                } else if btn_minus_r.contains(px, py) {
                    let cur_sz = cur_size_of(tab, &sel);
                    set_cur_size(tab, &mut sel, cur_sz.saturating_sub(1));
                    let new_sz = cur_size_of(tab, &sel);
                    if let Some(idx) = FONT_PICKER_SIZES.iter().position(|&sz| sz == new_sz) {
                        ensure_row_visible(
                            idx,
                            &mut size_scroll,
                            size_vis_rows,
                            FONT_PICKER_SIZES.len(),
                        );
                    }
                } else if btn_plus_r.contains(px, py) {
                    let cur_sz = cur_size_of(tab, &sel);
                    set_cur_size(tab, &mut sel, cur_sz + 1);
                    let new_sz = cur_size_of(tab, &sel);
                    if let Some(idx) = FONT_PICKER_SIZES.iter().position(|&sz| sz == new_sz) {
                        ensure_row_visible(
                            idx,
                            &mut size_scroll,
                            size_vis_rows,
                            FONT_PICKER_SIZES.len(),
                        );
                    }
                } else if tab == FontTab::Panels && bold_chk_r.contains(px, py) {
                    sel.font_bold = !sel.font_bold;
                } else if fam_list_r.contains(px, py) {
                    if let Some((grab, jumped)) = font_list_vscroll(fam_list_r, sb_w, fam_vis_rows, shown.len(), fam_scroll, scale)
                        .and_then(|sb| sb.on_press(px, py))
                    {
                        drag = FontDrag::FamSb(grab);
                        if let Some(ns) = jumped {
                            fam_scroll = ns.max(0) as usize;
                        }
                    } else {
                        let row = fam_scroll + ((py - (fam_list_r.y + 1)) / row_h.max(1)) as usize;
                        if let Some(fam) = shown.get(row).cloned() {
                            let is_dbl = last_fam_click
                                .map(|(t, prev)| {
                                    prev == row && t.elapsed() <= Duration::from_millis(400)
                                })
                                .unwrap_or(false);
                            last_fam_click = if is_dbl {
                                None
                            } else {
                                Some((Instant::now(), row))
                            };
                            set_cur_family(tab, &mut sel, fam);
                            sync_preview(&mut preview_fonts, &sel);
                            if is_dbl {
                                on_event(FontDialogEvent::Apply(&sel));
                                accepted = Some(sel.clone());
                                break;
                            }
                        }
                    }
                } else if size_list_r.contains(px, py) {
                    if let Some((grab, jumped)) = font_list_vscroll(size_list_r, sb_w, size_vis_rows, FONT_PICKER_SIZES.len(), size_scroll, scale)
                        .and_then(|sb| sb.on_press(px, py))
                    {
                        drag = FontDrag::SizeSb(grab);
                        if let Some(ns) = jumped {
                            size_scroll = ns.max(0) as usize;
                        }
                    } else {
                        let row =
                            size_scroll + ((py - (size_list_r.y + 1)) / row_h.max(1)) as usize;
                        if let Some(&sz) = FONT_PICKER_SIZES.get(row) {
                            set_cur_size(tab, &mut sel, sz);
                        }
                    }
                }

                render(
                    &mut surf,
                    text,
                    &mut preview_fonts,
                    tab,
                    &sel,
                    &filter,
                    &shown,
                    fam_scroll,
                    size_scroll,
                    hover,
                );
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let ctrl = kp.state.contains(KeyButMask::CONTROL);
                let alt = kp.state.contains(KeyButMask::MOD1);
                let ks = pkeys.group0_keysym(kp.detail);

                if ks == XK_ESCAPE {
                    break;
                }
                if ks == XK_RETURN || ks == XK_KP_ENTER {
                    on_event(FontDialogEvent::Apply(&sel));
                    accepted = Some(sel.clone());
                    break;
                }
                if ks == XK_TAB {
                    tab = match tab {
                        FontTab::Panels => FontTab::Viewer,
                        FontTab::Viewer => FontTab::Panels,
                    };
                    let cf = cur_family_of(tab, &sel);
                    if let Some(idx) = shown.iter().position(|f| f.eq_ignore_ascii_case(cf)) {
                        ensure_row_visible(idx, &mut fam_scroll, fam_vis_rows, shown.len());
                    }
                    let csz = cur_size_of(tab, &sel);
                    if let Some(idx) = FONT_PICKER_SIZES.iter().position(|&sz| sz == csz) {
                        ensure_row_visible(
                            idx,
                            &mut size_scroll,
                            size_vis_rows,
                            FONT_PICKER_SIZES.len(),
                        );
                    }
                } else if ctrl && (ks == b'b' as u32 || ks == b'B' as u32) {
                    if tab == FontTab::Panels {
                        sel.font_bold = !sel.font_bold;
                    }
                } else if ctrl && (ks == b'+' as u32 || ks == b'=' as u32) {
                    let cur_sz = cur_size_of(tab, &sel);
                    set_cur_size(tab, &mut sel, cur_sz + 1);
                    let new_sz = cur_size_of(tab, &sel);
                    if let Some(idx) = FONT_PICKER_SIZES.iter().position(|&sz| sz == new_sz) {
                        ensure_row_visible(
                            idx,
                            &mut size_scroll,
                            size_vis_rows,
                            FONT_PICKER_SIZES.len(),
                        );
                    }
                } else if ctrl && ks == b'-' as u32 {
                    let cur_sz = cur_size_of(tab, &sel);
                    set_cur_size(tab, &mut sel, cur_sz.saturating_sub(1));
                    let new_sz = cur_size_of(tab, &sel);
                    if let Some(idx) = FONT_PICKER_SIZES.iter().position(|&sz| sz == new_sz) {
                        ensure_row_visible(
                            idx,
                            &mut size_scroll,
                            size_vis_rows,
                            FONT_PICKER_SIZES.len(),
                        );
                    }
                } else if ctrl && (ks == b'u' as u32 || ks == b'U' as u32 || ks == b'a' as u32 || ks == b'A' as u32) {
                    filter.clear();
                    shown = fonts::filter_font_families(&all_families, &filter);
                    fam_scroll = 0;
                } else if matches!(ks, XK_UP | XK_DOWN | XK_PAGE_UP | XK_PAGE_DOWN | XK_HOME | XK_END)
                    && !shown.is_empty()
                {
                    let cur_fam = cur_family_of(tab, &sel);
                    let cur_idx = shown
                        .iter()
                        .position(|f| f.eq_ignore_ascii_case(cur_fam))
                        .unwrap_or(0);
                    let page = fam_vis_rows.saturating_sub(1).max(1);
                    let next_idx = match ks {
                        XK_UP => cur_idx.saturating_sub(1),
                        XK_DOWN => (cur_idx + 1).min(shown.len() - 1),
                        XK_PAGE_UP => cur_idx.saturating_sub(page),
                        XK_PAGE_DOWN => (cur_idx + page).min(shown.len() - 1),
                        XK_HOME => 0,
                        XK_END => shown.len() - 1,
                        _ => cur_idx,
                    };
                    set_cur_family(tab, &mut sel, shown[next_idx].clone());
                    ensure_row_visible(next_idx, &mut fam_scroll, fam_vis_rows, shown.len());
                    sync_preview(&mut preview_fonts, &sel);
                } else if ks == XK_BACKSPACE {
                    filter.pop();
                    shown = fonts::filter_font_families(&all_families, &filter);
                    let cur_fam = cur_family_of(tab, &sel);
                    if let Some(idx) = shown.iter().position(|f| f.eq_ignore_ascii_case(cur_fam)) {
                        ensure_row_visible(idx, &mut fam_scroll, fam_vis_rows, shown.len());
                    } else {
                        fam_scroll = 0;
                    }
                } else if !ctrl && !alt {
                    if let Some(ch) = decode_key_char(conn, &tkeys, kp.detail, kp.state) {
                        filter.push(ch);
                        shown = fonts::filter_font_families(&all_families, &filter);
                        fam_scroll = 0;
                        let cur_fam = cur_family_of(tab, &sel);
                        if !shown.iter().any(|f| f.eq_ignore_ascii_case(cur_fam)) {
                            if let Some(first) = shown.first().cloned() {
                                set_cur_family(tab, &mut sel, first);
                                sync_preview(&mut preview_fonts, &sel);
                            }
                        }
                    }
                }

                render(
                    &mut surf,
                    text,
                    &mut preview_fonts,
                    tab,
                    &sel,
                    &filter,
                    &shown,
                    fam_scroll,
                    size_scroll,
                    hover,
                );
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            _ => {}
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    if let Some(pf) = prev_focus {
        let _ = conn.set_input_focus(pf.revert_to, pf.focus, x11rb::CURRENT_TIME);
    }
    let _ = conn.flush();
    on_event(FontDialogEvent::HostExpose);
    accepted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_reads_only_the_head_of_a_huge_file() {
        let p = std::env::temp_dir().join(format!("nfua-cmdr-head-{}", std::process::id()));
        // Sparse 64 GiB: reading it whole could never fit this test's memory
        let f = fs::File::create(&p).unwrap();
        f.set_len(64 << 30).unwrap();
        drop(f);
        let head = read_head(&p, LISTER_MAX_BYTES).unwrap();
        assert_eq!(head.len() as u64, LISTER_MAX_BYTES);
        fs::write(&p, b"short").unwrap();
        assert_eq!(read_head(&p, LISTER_MAX_BYTES).unwrap(), b"short");
        let _ = fs::remove_file(&p);
        assert!(read_head(&p, LISTER_MAX_BYTES).is_err());
    }

    #[test]
    fn viewer_refuses_fifo_and_dev_zero() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        assert!(read_head(Path::new("/dev/zero"), LISTER_MAX_BYTES).is_err());
        let fifo = std::env::temp_dir().join(format!("nfua-cmdr-fifo-{}", std::process::id()));
        let _ = fs::remove_file(&fifo);
        let cfifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);
        assert!(read_head(&fifo, LISTER_MAX_BYTES).is_err());
        let _ = fs::remove_file(&fifo);
    }

    #[test]
    fn wheel_moves_one_row_per_event() {
        assert_eq!(wheel_scrolled(5, 9, 4), 4);
        assert_eq!(wheel_scrolled(5, 9, 5), 6);
        assert_eq!(wheel_scrolled(0, 9, 4), 0);
        assert_eq!(wheel_scrolled(9, 9, 5), 9);
        assert_eq!(wheel_scrolled(5, 9, 7), 5);
    }
}
