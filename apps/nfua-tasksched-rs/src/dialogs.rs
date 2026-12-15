#![allow(clippy::while_let_loop)]
//! Modern HiDPI modal X11 dialogs for NFUA OS Task Scheduler (`nfua-tasksched-rs`).
//!
//! Includes:
//! - Streamlined single-page `+ New Task` modal + modernized tabbed Properties dialog
//!   (`show_task_dialog` + `render_task_dialog_into`)
//! - Create Basic Task Wizard (`show_basic_wizard`)
//! - New / Edit Trigger (`show_trigger_dialog`)
//! - New / Edit Action (`show_action_dialog`)
//! - Edit Timer Drop-in (`show_timer_edit_dialog`)
//! - Edit Cron Line (`show_cron_edit_dialog`)
//! - Danger Warning (`show_warning_box`) & Info/Alert (`show_info_box`)

use crate::model::{self, CronEditValue, HistoryRow, Task, TimerEditValue};
use crate::sched;
use crate::theme_ts::{self, GlyphKind, Rgb, TsPalette};
use crate::units::{self, ActionSpec, TaskSettings, TaskSpec, TriggerSpec};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DELETE, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT,
    XK_SPACE, XK_TAB,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom::{self, ZeroFlickerWindow};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use std::collections::BTreeMap;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, InputFocus, KeyButMask, MapState,
    PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const UI_LPX: f32 = 12.0;

fn is_wm_delete(w: &ZeroFlickerWindow, cm: &ClientMessageEvent) -> bool {
    cm.window == w.window
        && cm.type_ == w.wm_protocols
        && cm.data.as_data32()[0] == w.wm_delete_window
}

pub const SPANS: &[(f64, &str)] = &[
    (300.0, "5 minutes"),
    (600.0, "10 minutes"),
    (900.0, "15 minutes"),
    (1800.0, "30 minutes"),
    (3600.0, "1 hour"),
    (7200.0, "2 hours"),
    (14400.0, "4 hours"),
    (28800.0, "8 hours"),
    (43200.0, "12 hours"),
    (86400.0, "1 day"),
    (259200.0, "3 days"),
];

pub const DELAYS: &[(f64, &str)] = &[
    (30.0, "30 seconds"),
    (60.0, "1 minute"),
    (300.0, "5 minutes"),
    (900.0, "15 minutes"),
    (1800.0, "30 minutes"),
    (3600.0, "1 hour"),
    (7200.0, "2 hours"),
    (14400.0, "4 hours"),
    (28800.0, "8 hours"),
];

const LOGIN_DELAYS: &[(f64, &str)] = &[
    (0.0, "Immediate"),
    (30.0, "30s delay"),
    (60.0, "1m delay"),
    (300.0, "5m delay"),
];

pub fn kind_label(k: &str) -> &'static str {
    let en = match k {
        "once" => "One time",
        "daily" => "Daily",
        "weekly" => "Weekly",
        "monthly" => "Monthly",
        "boot" => "At startup",
        "logon" => "At login",
        _ => "Custom",
    };
    crate::i18n::tr(en)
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
}

// ---------------------------------------------------------------------------
// Text wrapping & clipping helpers
// ---------------------------------------------------------------------------

pub fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    role: FontRole,
    lpx: f32,
    scale: f32,
) -> Vec<String> {
    let mut out = Vec::new();
    let max_w = max_w.max(40);
    for para in s.split('\n') {
        if para.is_empty() {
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
            if theme_ts::measure_text(text, &cand, role, lpx, scale) <= max_w || cur.is_empty() {
                cur = cand;
            } else {
                out.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn draw_clipped_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    y: i32,
    max_w: i32,
    role: FontRole,
    lpx: f32,
    scale: f32,
    rgb: Rgb,
) {
    if max_w <= 4 || s.is_empty() {
        return;
    }
    let (asc, _, _) = text.line_metrics(lpx, scale, role);
    draw_clipped_text_baseline(surf, text, s, (x, y + asc, max_w), (role, lpx, scale), rgb);
}

pub fn draw_clipped_text_baseline(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    span: (i32, i32, i32),
    font: (FontRole, f32, f32),
    rgb: Rgb,
) {
    let (x, baseline_y, max_w) = span;
    let (role, lpx, scale) = font;
    if max_w <= 4 || s.is_empty() {
        return;
    }
    if theme_ts::measure_text(text, s, role, lpx, scale) <= max_w {
        theme_ts::draw_text_baseline(surf, text, s, (x, baseline_y), font, rgb);
        return;
    }
    let ell = "...";
    let ell_w = theme_ts::measure_text(text, ell, role, lpx, scale);
    let budget = (max_w - ell_w).max(0);
    let mut cut = String::new();
    for ch in s.chars() {
        cut.push(ch);
        if theme_ts::measure_text(text, &cut, role, lpx, scale) > budget {
            cut.pop();
            break;
        }
    }
    cut.push_str(ell);
    theme_ts::draw_text_baseline(surf, text, &cut, (x, baseline_y), font, rgb);
}

// ---------------------------------------------------------------------------
// Text input field helper
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct TextField {
    pub value: String,
    pub cursor: usize, // byte offset (always on char boundary)
    pub multiline: bool,
}

impl TextField {
    pub fn new(v: impl Into<String>, multiline: bool) -> Self {
        let value = v.into();
        let cursor = value.len();
        Self {
            value,
            cursor,
            multiline,
        }
    }

    pub fn insert_str(&mut self, s: &str) {
        let filtered: String = if self.multiline {
            s.chars()
                .filter(|&c| c == '\n' || (!c.is_control() && c != '\r'))
                .collect()
        } else {
            s.chars()
                .filter(|&c| !c.is_control() && c != '\n' && c != '\r')
                .collect()
        };
        if filtered.is_empty() {
            return;
        }
        let pos = self.cursor.min(self.value.len());
        self.value.insert_str(pos, &filtered);
        self.cursor = pos + filtered.len();
    }

    pub fn handle_key(
        &mut self,
        ks: u32,
        ctrl: bool,
        clip: &mut ClipboardManager,
        conn: &RustConnection,
        win: Window,
    ) -> bool {
        if ctrl {
            match ks {
                0x0061 | 0x0041 => {
                    self.cursor = self.value.len();
                    return true;
                }
                0x0063 | 0x0043 => {
                    clip.set_text(conn, win, self.value.clone());
                    return true;
                }
                0x0076 | 0x0056 => {
                    if let Some(pasted) = clip.read_text(conn, win, false, Duration::from_millis(120))
                    {
                        self.insert_str(&pasted);
                        return true;
                    }
                    return false;
                }
                _ => return false,
            }
        }
        match ks {
            XK_BACKSPACE => {
                if self.cursor > 0 && self.cursor <= self.value.len() {
                    let prev = self.value[..self.cursor]
                        .char_indices()
                        .next_back()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    self.value.replace_range(prev..self.cursor, "");
                    self.cursor = prev;
                    return true;
                }
            }
            XK_DELETE => {
                if self.cursor < self.value.len() {
                    let next = self.value[self.cursor..]
                        .char_indices()
                        .nth(1)
                        .map(|(i, _)| self.cursor + i)
                        .unwrap_or(self.value.len());
                    self.value.replace_range(self.cursor..next, "");
                    return true;
                }
            }
            XK_LEFT => {
                if self.cursor > 0 {
                    self.cursor = self.value[..self.cursor]
                        .char_indices()
                        .next_back()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    return true;
                }
            }
            XK_RIGHT => {
                if self.cursor < self.value.len() {
                    self.cursor = self.value[self.cursor..]
                        .char_indices()
                        .nth(1)
                        .map(|(i, _)| self.cursor + i)
                        .unwrap_or(self.value.len());
                    return true;
                }
            }
            XK_HOME => {
                self.cursor = 0;
                return true;
            }
            XK_END => {
                self.cursor = self.value.len();
                return true;
            }
            XK_RETURN | XK_KP_ENTER if self.multiline => {
                self.insert_str("\n");
                return true;
            }
            _ => {
                if let Some(ch) = keysym_to_char(ks) {
                    let mut buf = [0u8; 4];
                    self.insert_str(ch.encode_utf8(&mut buf));
                    return true;
                }
            }
        }
        false
    }
}

pub fn keysym_to_char(ks: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&ks) {
        return char::from_u32(ks);
    }
    if (0x0100_0000..=0x0110_ffff).contains(&ks) {
        return char::from_u32(ks & 0x00ff_ffff);
    }
    None
}

// ---------------------------------------------------------------------------
// Modern rounded widget helpers for dialogs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtnKind {
    Primary,
    Secondary,
    Danger,
}

#[allow(clippy::too_many_arguments)]
pub fn draw_pill_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    kind: BtnKind,
    hovered: bool,
    enabled: bool,
    scale: f32,
    pal: &TsPalette,
) {
    let rad = pal.radius(14, r.w, r.h, scale);
    let bdr = theme_ts::px(1, scale).max(1);
    let (bg, fg, stroke) = if !enabled {
        (pal.muted_bg, pal.text_muted, Some(pal.hairline))
    } else {
        match kind {
            BtnKind::Primary => (
                if hovered { pal.accent_hover } else { pal.accent },
                pal.on_accent,
                None,
            ),
            BtnKind::Danger => {
                let hovered_fg = nfua_common_rs::theme::contrast_ink(pal.crimson);
                (
                    if hovered { pal.crimson } else { pal.crimson_bg },
                    if hovered { hovered_fg } else { pal.crimson_fg },
                    Some(pal.crimson),
                )
            }
            BtnKind::Secondary => (
                if hovered { pal.btn_hover } else { pal.btn_bg },
                pal.text,
                Some(if hovered { pal.hairline_strong } else { pal.hairline }),
            ),
        }
    };
    theme_ts::fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if let Some(bc) = stroke {
        theme_ts::stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bdr, bc);
    }
    let role = if kind == BtnKind::Primary {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let hpad = theme_ts::px(10, scale);
    let max_tw = (r.w - hpad).max(8);
    let raw_tw = theme_ts::measure_text(text, label, role, UI_LPX, scale);
    let by = text.optical_baseline_y(r.y, r.h, UI_LPX, scale, role);
    if raw_tw <= max_tw {
        let tx = r.x + ((r.w - raw_tw) / 2).max(hpad / 2);
        theme_ts::draw_text_baseline(surf, text, label, (tx, by), (role, UI_LPX, scale), fg);
    } else {
        draw_clipped_text_baseline(surf, text, label, (r.x + hpad / 2, by, max_tw), (role, UI_LPX, scale), fg);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    default: bool,
    hovered: bool,
    enabled: bool,
    scale: f32,
    pal: &TsPalette,
) {
    let kind = if default {
        BtnKind::Primary
    } else {
        BtnKind::Secondary
    };
    draw_pill_button(surf, text, r, label, kind, hovered, enabled, scale, pal);
}

#[allow(clippy::too_many_arguments)]
fn draw_text_field_ph(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    field: &TextField,
    placeholder: &str,
    focused: bool,
    enabled: bool,
    scale: f32,
    pal: &TsPalette,
) {
    let rad = pal.radius(7, r.w, r.h, scale);
    let bdr = if focused && enabled {
        theme_ts::px(2, scale).max(2)
    } else {
        theme_ts::px(1, scale).max(1)
    };
    let bg = if enabled { pal.input_bg } else { pal.muted_bg };
    let bc = if focused && enabled {
        pal.accent
    } else {
        pal.input_border
    };
    theme_ts::fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    theme_ts::stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bdr, bc);

    let pad_x = theme_ts::px(10, scale);
    let pad_y = theme_ts::px(6, scale);
    let lh = theme_ts::text_line_h(text, FontRole::UiRegular, UI_LPX, scale);
    let fg = if enabled { pal.text } else { pal.text_muted };

    if field.value.is_empty() && !placeholder.is_empty() {
        if field.multiline {
            let ty = r.y + pad_y;
            draw_clipped_text(
                surf,
                text,
                placeholder,
                r.x + pad_x,
                ty,
                r.w - pad_x * 2,
                FontRole::UiRegular,
                UI_LPX,
                scale,
                pal.text_muted,
            );
            if focused && enabled {
                surf.fill_rect(r.x + pad_x, ty, theme_ts::px(1, scale).max(1), lh, pal.accent);
            }
        } else {
            let by = text.optical_baseline_y(r.y, r.h, UI_LPX, scale, FontRole::UiRegular);
            draw_clipped_text_baseline(
                surf,
                text,
                placeholder,
                (r.x + pad_x, by, r.w - pad_x * 2),
                (FontRole::UiRegular, UI_LPX, scale),
                pal.text_muted,
            );
            if focused && enabled {
                surf.fill_rect(r.x + pad_x, r.y + (r.h - lh) / 2, theme_ts::px(1, scale).max(1), lh, pal.accent);
            }
        }
        return;
    }

    if field.multiline {
        let mut y = r.y + pad_y;
        let max_y = r.y + r.h - pad_y;
        let mut byte_off = 0usize;
        for line in field.value.split('\n') {
            if y + lh > max_y + lh / 2 {
                break;
            }
            draw_clipped_text(
                surf,
                text,
                line,
                r.x + pad_x,
                y,
                r.w - pad_x * 2,
                FontRole::UiRegular,
                UI_LPX,
                scale,
                fg,
            );
            if focused && enabled && field.cursor >= byte_off && field.cursor <= byte_off + line.len()
            {
                let before = &line[..field.cursor - byte_off];
                let cx = r.x
                    + pad_x
                    + theme_ts::measure_text(text, before, FontRole::UiRegular, UI_LPX, scale);
                if cx < r.x + r.w - pad_x {
                    surf.fill_rect(cx, y, theme_ts::px(1, scale).max(1), lh, pal.accent);
                }
            }
            byte_off += line.len() + 1;
            y += lh + theme_ts::px(2, scale);
        }
    } else {
        let ty = r.y + (r.h - lh) / 2;
        let by = text.optical_baseline_y(r.y, r.h, UI_LPX, scale, FontRole::UiRegular);
        draw_clipped_text_baseline(
            surf,
            text,
            &field.value,
            (r.x + pad_x, by, r.w - pad_x * 2),
            (FontRole::UiRegular, UI_LPX, scale),
            fg,
        );
        if focused && enabled {
            let before = &field.value[..field.cursor.min(field.value.len())];
            let cx = r.x
                + pad_x
                + theme_ts::measure_text(text, before, FontRole::UiRegular, UI_LPX, scale);
            if cx < r.x + r.w - pad_x {
                surf.fill_rect(cx, ty, theme_ts::px(1, scale).max(1), lh, pal.accent);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_field(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    field: &TextField,
    focused: bool,
    enabled: bool,
    scale: f32,
    pal: &TsPalette,
) {
    draw_text_field_ph(surf, text, r, field, "", focused, enabled, scale, pal);
}

#[allow(clippy::too_many_arguments)]
fn draw_combo(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    enabled: bool,
    hovered: bool,
    scale: f32,
    pal: &TsPalette,
) {
    let rad = pal.radius(7, r.w, r.h, scale);
    let bdr = theme_ts::px(1, scale).max(1);
    let bg = if enabled { pal.input_bg } else { pal.muted_bg };
    let bc = if hovered && enabled {
        pal.hairline_strong
    } else {
        pal.input_border
    };
    theme_ts::fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    theme_ts::stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bdr, bc);
    let pad_x = theme_ts::px(10, scale);
    let fg = if enabled { pal.text } else { pal.text_muted };
    let by = text.optical_baseline_y(r.y, r.h, UI_LPX, scale, FontRole::UiRegular);
    draw_clipped_text_baseline(
        surf,
        text,
        label,
        (r.x + pad_x, by, r.w - theme_ts::px(24, scale)),
        (FontRole::UiRegular, UI_LPX, scale),
        fg,
    );
    theme_ts::draw_down_chevron(
        surf,
        r.x + r.w - theme_ts::px(12, scale),
        r.y + r.h / 2,
        scale,
        if enabled { pal.text_dim } else { pal.text_muted },
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_card_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    title: &str,
    scale: f32,
    pal: &TsPalette,
) {
    let rad = pal.radius(9, r.w, r.h, scale);
    let bdr = theme_ts::px(1, scale).max(1);
    theme_ts::fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.card);
    theme_ts::stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bdr, pal.hairline);
    if !title.is_empty() {
        theme_ts::draw_text_top(
            surf,
            text,
            title,
            r.x + theme_ts::px(12, scale),
            r.y + theme_ts::px(8, scale),
            FontRole::UiBold,
            11.0,
            scale,
            pal.text_dim,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_chip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    active: bool,
    hovered: bool,
    scale: f32,
    pal: &TsPalette,
) {
    let rad = pal.radius(999, r.w, r.h, scale);
    let bdr = theme_ts::px(1, scale).max(1);
    let (bg, fg, stroke) = if active {
        (pal.accent, pal.on_accent, None)
    } else if hovered {
        (pal.card_hover, pal.text, Some(pal.hairline_strong))
    } else {
        (pal.card, pal.text_dim, Some(pal.hairline))
    };
    theme_ts::fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if let Some(bc) = stroke {
        theme_ts::stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bdr, bc);
    }
    let role = if active {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let hpad = theme_ts::px(10, scale);
    let max_tw = (r.w - hpad).max(8);
    let raw_tw = theme_ts::measure_text(text, label, role, 11.5, scale);
    let by = text.optical_baseline_y(r.y, r.h, 11.5, scale, role);
    if raw_tw <= max_tw {
        theme_ts::draw_text_baseline(
            surf,
            text,
            label,
            (r.x + ((r.w - raw_tw) / 2).max(hpad / 2), by),
            (role, 11.5, scale),
            fg,
        );
    } else {
        draw_clipped_text_baseline(surf, text, label, (r.x + hpad / 2, by, max_tw), (role, 11.5, scale), fg);
    }
}

fn spawn_modal_window(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    w: u32,
    h: u32,
    title: &str,
) -> Result<(ZeroFlickerWindow, u32, u8), String> {
    crate::i18n::reload();
    let root = conn.setup().roots[screen_num].root;
    let depth = conn.setup().roots[screen_num].root_depth;
    let (px_i, py_i) =
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(conn, root, parent) {
            (ox + (ow as i32 - w as i32) / 2, oy + (oh as i32 - h as i32) / 2)
        } else {
            (140, 100)
        };
    let (x, y, cw, ch) = window_geom::clamp_to_workarea(conn, screen_num, px_i, py_i, w, h, 280, 160);
    let mwin = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        cw,
        ch,
        280,
        160,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    )
    .map_err(|e| e.to_string())?;
    window_geom::set_window_title(conn, mwin.window, title);
    window_geom::set_wm_class(conn, mwin.window, units::APP, "TaskScheduler");
    if parent != 0 {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            mwin.window,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[parent],
        );
    }
    if let Some(wt) = conn
        .intern_atom(false, b"_NET_WM_WINDOW_TYPE")
        .ok()
        .and_then(|c| c.reply().ok())
    {
        if let Some(dl) = conn
            .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DIALOG")
            .ok()
            .and_then(|c| c.reply().ok())
        {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                mwin.window,
                wt.atom,
                AtomEnum::ATOM,
                &[dl.atom],
            );
        }
    }
    let gc = mwin.gc;
    Ok((mwin, gc, depth))
}

fn is_viewable(conn: &RustConnection, win: Window) -> Option<bool> {
    conn.get_window_attributes(win)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|a| a.map_state == MapState::VIEWABLE)
}

/// Map a modal dialog and give it the keyboard.
///
/// Without this, keys kept going to the (blocked) window that had focus before the dialog
/// opened whenever the window manager does not focus new transients by itself (or there
/// is none): Escape / Enter did nothing and typed text never reached the Name field.
/// Focus can only be set once the window is viewable, so wait briefly for the window
/// manager to map it.
fn map_modal(conn: &RustConnection, screen_num: usize, win: Window) {
    let _ = conn.map_window(win);
    let _ = conn.flush();
    let root = conn.setup().roots[screen_num].root;
    let deadline = std::time::Instant::now() + Duration::from_millis(400);
    loop {
        match is_viewable(conn, win) {
            Some(true) => {
                window_geom::raise_and_activate(conn, root, win);
                return;
            }
            None => return,
            Some(false) => {}
        }
        if std::time::Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Destroy a modal dialog and hand the keyboard back to the window that opened it
/// (the main window, or the dialog a sub-dialog was opened from).
fn close_modal(conn: &RustConnection, win: Window, parent: Window) {
    let _ = conn.destroy_window(win);
    if parent != 0 && is_viewable(conn, parent) == Some(true) {
        let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, parent, x11rb::CURRENT_TIME);
    }
    let _ = conn.flush();
}

/// Block until the next dialog event (no idle timeout: 0 wakeups/s while a dialog
/// waits for the user). `None` means the dialog must close: the X connection is gone
/// (otherwise `poll` would return at once forever and spin at 100 % CPU) or
/// SIGTERM / SIGINT / SIGHUP asked the app to quit (the dialog is cancelled).
fn wait_dialog_event(conn: &RustConnection) -> Option<Event> {
    loop {
        if crate::wake::stop_requested() {
            return None;
        }
        match conn.poll_for_event() {
            Ok(Some(ev)) => return Some(ev),
            Ok(None) => {}
            Err(_) => return None,
        }
        let mut pfds = [
            libc::pollfd {
                fd: conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: crate::wake::read_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // Without a wake pipe (fd -1 is ignored by poll) keep a slow tick so a
        // termination signal is still noticed.
        let timeout = if crate::wake::read_fd() >= 0 { -1 } else { 500 };
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout);
        }
        if pfds[1].revents != 0 {
            // D-Bus / embed wakes are handled by the main loop after the dialog
            // (it re-checks its flags every pass), so the pipe can be emptied here.
            crate::wake::drain();
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Danger Warning Box & Simple Info Box
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_warning_box(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    pal: &TsPalette,
    head: &str,
    body: &str,
    on_parent_expose: &mut dyn FnMut(),
) -> bool {
    let w = theme_ts::px(510, scale) as u32;
    let body_w = w as i32 - theme_ts::px(82, scale);
    let head_lines = wrap_lines(text, head, body_w, FontRole::UiBold, 13.0, scale);
    let body_lines = wrap_lines(text, body, body_w, FontRole::UiRegular, UI_LPX, scale);
    let lh_h = theme_ts::text_line_h(text, FontRole::UiBold, 13.0, scale);
    let lh = theme_ts::text_line_h(text, FontRole::UiRegular, UI_LPX, scale);
    let strip_h = theme_ts::px(54, scale);
    let content_h = theme_ts::px(36, scale)
        + head_lines.len() as i32 * (lh_h + theme_ts::px(3, scale))
        + body_lines.len() as i32 * (lh + theme_ts::px(3, scale))
        + theme_ts::px(16, scale);
    let h = (content_h.max(theme_ts::px(130, scale)) + strip_h) as u32;

    let Ok((mwin, gc, depth)) =
        spawn_modal_window(conn, screen_num, parent, w, h, crate::i18n::tr("Task Scheduler"))
    else {
        return false;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut hover_btn: Option<usize> = None; // 0=Yes, 1=No
    let mut focus_btn = 1usize; // No is default!

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 hover_btn: Option<usize>,
                 focus_btn: usize|
     -> (Rect, Rect) {
        let wi = surf.width() as i32;
        let hi = surf.height() as i32;
        surf.clear(pal.canvas);
        let pad = theme_ts::px(18, scale);
        let icon_sz = theme_ts::px(30, scale);
        theme_ts::draw_glyph(surf, GlyphKind::Warning, pad, pad, icon_sz, pal.amber, pal);

        let tx = pad + icon_sz + theme_ts::px(14, scale);
        let mut y = pad;
        for l in &head_lines {
            theme_ts::draw_text_top(surf, text, l, tx, y, FontRole::UiBold, 13.0, scale, pal.crimson_fg);
            y += lh_h + theme_ts::px(3, scale);
        }
        y += theme_ts::px(6, scale);
        for l in &body_lines {
            theme_ts::draw_text_top(surf, text, l, tx, y, FontRole::UiRegular, UI_LPX, scale, pal.text);
            y += lh + theme_ts::px(3, scale);
        }

        let sy = hi - strip_h;
        surf.fill_rect(0, sy, wi, strip_h, pal.sidebar);
        surf.fill_rect(0, sy, wi, theme_ts::px(1, scale).max(1), pal.hairline);
        let bw = theme_ts::px(88, scale);
        let bh = theme_ts::px(30, scale);
        let by = sy + (strip_h - bh) / 2;
        let no_lbl = crate::i18n::tr("No");
        let yes_lbl = crate::i18n::tr("Yes");
        let no_w = bw.max(theme_ts::measure_text(text, no_lbl, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(24, scale));
        let yes_w = bw.max(theme_ts::measure_text(text, yes_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
        let no_r = Rect::new(wi - theme_ts::px(16, scale) - no_w, by, no_w, bh);
        let yes_r = Rect::new(no_r.x - theme_ts::px(10, scale) - yes_w, by, yes_w, bh);
        draw_pill_button(
            surf,
            text,
            yes_r,
            yes_lbl,
            BtnKind::Danger,
            hover_btn == Some(0) || focus_btn == 0,
            true,
            scale,
            pal,
        );
        draw_pill_button(
            surf,
            text,
            no_r,
            no_lbl,
            if focus_btn == 1 {
                BtnKind::Primary
            } else {
                BtnKind::Secondary
            },
            hover_btn == Some(1),
            true,
            scale,
            pal,
        );
        (yes_r, no_r)
    };

    let (mut yes_r, mut no_r) = paint(&mut surf, text, hover_btn, focus_btn);
    map_modal(conn, screen_num, mwin.window);
    let _ = surf.present(conn, mwin.window, gc, depth);
    let _ = conn.flush();

    let mut answer = false;
    loop {
        let Some(ev) = wait_dialog_event(conn) else {
            break;
        };
        {
            match ev {
                Event::Expose(e) if e.window == mwin.window => {
                    let _ = surf.present(conn, mwin.window, gc, depth);
                    let _ = conn.flush();
                }
                Event::Expose(e) if e.window == parent => on_parent_expose(),
                Event::ClientMessage(cm) if is_wm_delete(&mwin, &cm) => break,
                Event::MotionNotify(m) if m.event == mwin.window => {
                    let nh = if yes_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(0)
                    } else if no_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(1)
                    } else {
                        None
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        (yes_r, no_r) = paint(&mut surf, text, hover_btn, focus_btn);
                        let _ = surf.present(conn, mwin.window, gc, depth);
                        let _ = conn.flush();
                    }
                }
                Event::ButtonRelease(b) if b.event == mwin.window && b.detail == 1 => {
                    if yes_r.contains(b.event_x as i32, b.event_y as i32) {
                        answer = true;
                        break;
                    }
                    if no_r.contains(b.event_x as i32, b.event_y as i32) {
                        answer = false;
                        break;
                    }
                }
                Event::KeyPress(k) if k.event == mwin.window => {
                    let ks = pkeys.group0_keysym(k.detail);
                    match ks {
                        XK_ESCAPE | 0x006e | 0x004e => {
                            answer = false;
                            break;
                        }
                        0x0079 | 0x0059 => {
                            answer = true;
                            break;
                        }
                        XK_RETURN | XK_KP_ENTER | XK_SPACE => {
                            answer = focus_btn == 0;
                            break;
                        }
                        XK_TAB | XK_LEFT | XK_RIGHT => {
                            focus_btn = 1 - focus_btn;
                            (yes_r, no_r) = paint(&mut surf, text, hover_btn, focus_btn);
                            let _ = surf.present(conn, mwin.window, gc, depth);
                            let _ = conn.flush();
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    surf.release(conn);
    close_modal(conn, mwin.window, parent);
    let _ = conn.flush();
    on_parent_expose();
    answer
}

#[allow(clippy::too_many_arguments)]
pub fn show_info_box(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    pal: &TsPalette,
    title: &str,
    body: &str,
    on_parent_expose: &mut dyn FnMut(),
) {
    let w = theme_ts::px(460, scale) as u32;
    let body_w = w as i32 - theme_ts::px(36, scale);
    let lines = wrap_lines(text, body, body_w, FontRole::UiRegular, UI_LPX, scale);
    let lh = theme_ts::text_line_h(text, FontRole::UiRegular, UI_LPX, scale);
    let strip_h = theme_ts::px(54, scale);
    let content_h = theme_ts::px(36, scale) + lines.len() as i32 * (lh + theme_ts::px(3, scale));
    let h = (content_h.max(theme_ts::px(98, scale)) + strip_h) as u32;

    let Ok((mwin, gc, depth)) = spawn_modal_window(conn, screen_num, parent, w, h, title) else {
        return;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut hovered = false;

    let paint = |surf: &mut ShmSurface, text: &mut TextEngine, hovered: bool| -> Rect {
        let wi = surf.width() as i32;
        let hi = surf.height() as i32;
        surf.clear(pal.canvas);
        let pad = theme_ts::px(18, scale);
        let mut y = pad;
        for l in &lines {
            theme_ts::draw_text_top(surf, text, l, pad, y, FontRole::UiRegular, UI_LPX, scale, pal.text);
            y += lh + theme_ts::px(3, scale);
        }
        let sy = hi - strip_h;
        surf.fill_rect(0, sy, wi, strip_h, pal.sidebar);
        surf.fill_rect(0, sy, wi, theme_ts::px(1, scale).max(1), pal.hairline);
        let bw = theme_ts::px(88, scale);
        let bh = theme_ts::px(30, scale);
        let ok_r = Rect::new(
            wi - theme_ts::px(16, scale) - bw,
            sy + (strip_h - bh) / 2,
            bw,
            bh,
        );
        draw_pill_button(surf, text, ok_r, crate::i18n::tr("OK"), BtnKind::Primary, hovered, true, scale, pal);
        ok_r
    };

    let mut ok_r = paint(&mut surf, text, hovered);
    map_modal(conn, screen_num, mwin.window);
    let _ = surf.present(conn, mwin.window, gc, depth);
    let _ = conn.flush();

    loop {
        let Some(ev) = wait_dialog_event(conn) else {
            break;
        };
        {
            match ev {
                Event::Expose(e) if e.window == mwin.window => {
                    let _ = surf.present(conn, mwin.window, gc, depth);
                    let _ = conn.flush();
                }
                Event::Expose(e) if e.window == parent => on_parent_expose(),
                Event::ClientMessage(cm) if is_wm_delete(&mwin, &cm) => break,
                Event::MotionNotify(m) if m.event == mwin.window => {
                    let nh = ok_r.contains(m.event_x as i32, m.event_y as i32);
                    if nh != hovered {
                        hovered = nh;
                        ok_r = paint(&mut surf, text, hovered);
                        let _ = surf.present(conn, mwin.window, gc, depth);
                        let _ = conn.flush();
                    }
                }
                Event::ButtonRelease(b) if b.event == mwin.window && b.detail == 1 => {
                    if ok_r.contains(b.event_x as i32, b.event_y as i32) {
                        break;
                    }
                }
                Event::KeyPress(k) if k.event == mwin.window => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if matches!(ks, XK_ESCAPE | XK_RETURN | XK_KP_ENTER | XK_SPACE) {
                        break;
                    }
                }
                _ => {}
            }
        }
    }

    surf.release(conn);
    close_modal(conn, mwin.window, parent);
    let _ = conn.flush();
    on_parent_expose();
}

// ---------------------------------------------------------------------------
// 2. Modern Single-Page `+ New Task` Dialog & Tabbed Properties Dialog
// ---------------------------------------------------------------------------

fn step_time_hhmm(val: &str, delta_mins: i32) -> String {
    let parts: Vec<&str> = val.trim().split(':').collect();
    let h = parts
        .first()
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(3)
        .clamp(0, 23);
    let m = parts
        .get(1)
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(0)
        .clamp(0, 59);
    let total = (h * 60 + m + delta_mins).rem_euclid(24 * 60);
    format!("{:02}:{:02}", total / 60, total % 60)
}

#[derive(Debug, Clone)]
pub struct TaskDialogState {
    pub title: String,
    pub is_create: bool,
    pub advanced_mode: bool,
    pub editable: bool,
    pub reason: String,
    pub location: String,
    pub author: String,
    pub scope_user: bool,
    pub has_open_file: bool,
    pub active_tab: usize, // 0=General, 1=Triggers, 2=Actions, 3=Conditions, 4=Settings, 5=History
    pub name: TextField,
    pub desc: TextField,
    pub enabled: bool,
    pub triggers: Vec<TriggerSpec>,
    pub readonly_triggers: Vec<(String, String)>,
    pub selected_trigger: Option<usize>,
    pub actions: Vec<ActionSpec>,
    pub selected_action: Option<usize>,
    pub ac_power: bool,
    pub persistent: bool,
    pub rnd_on: bool,
    pub rnd_idx: usize,
    pub to_on: bool,
    pub to_idx: usize,
    pub history: Option<Vec<HistoryRow>>,
    /// First visible row of the History tab table (wheel / keys scroll it).
    pub history_scroll: usize,
    pub created: Option<f64>,
    pub focus_field: usize, // Properties tab 0: 0=name, 1=desc
    // Streamlined single-page `+ New Task` fields
    pub cmd_fld: TextField,
    pub args_fld: TextField,
    pub preset: usize, // 0=Every hour, 1=Daily, 2=Weekly, 3=At Login, 4=Custom
    pub time_fld: TextField,
    pub week_days: [bool; 7],
    pub login_delay_idx: usize,
    pub custom_kind: usize, // 0=One time, 1=Monthly, 2=At Startup
    pub date_fld: TextField,
    pub month_day_fld: TextField,
    pub create_focus: usize, // 0=name, 1=cmd, 2=args, 3=time, 4=date/monthday
    pub error: String,
}

impl TaskDialogState {
    pub fn for_create(spec: Option<&TaskSpec>) -> Self {
        let sp = spec.cloned().unwrap_or_default();
        let rnd_idx = DELAYS
            .iter()
            .position(|(v, _)| (*v - sp.settings.random_delay).abs() < 1.0)
            .unwrap_or(4);
        let to_idx = SPANS
            .iter()
            .position(|(v, _)| (*v - sp.settings.timeout).abs() < 1.0)
            .unwrap_or(10);

        let (ty, tm, td) = sched::today_ymd();
        let mut preset = 1usize; // Daily default
        let mut time_str = "03:00".to_string();
        let mut week_days = [false; 7];
        week_days[0] = true; // Monday default
        let mut login_delay_idx = 0usize;
        let mut custom_kind = 0usize;
        let mut date_str = format!("{ty:04}-{tm:02}-{td:02}");
        let mut month_day_str = "1".to_string();

        if let Some(t) = sp.triggers.first() {
            if let Some(ref tm_s) = t.time {
                if !tm_s.is_empty() {
                    time_str = tm_s.clone();
                }
            }
            match t.kind.as_str() {
                "daily" if t.repeat.map(|r| (r - 3600.0).abs() < 1.0).unwrap_or(false) => {
                    preset = 0;
                }
                "daily" => {
                    preset = 1;
                }
                "weekly" => {
                    preset = 2;
                    if !t.days.is_empty() {
                        week_days = [false; 7];
                        for &d in &t.days {
                            if d < 7 {
                                week_days[d] = true;
                            }
                        }
                    }
                }
                "logon" => {
                    preset = 3;
                    let d = t.delay.unwrap_or(0.0);
                    login_delay_idx = LOGIN_DELAYS
                        .iter()
                        .position(|(v, _)| (*v - d).abs() < 1.0)
                        .unwrap_or(0);
                }
                "once" => {
                    preset = 4;
                    custom_kind = 0;
                    if let Some(ref ds) = t.date {
                        date_str = ds.clone();
                    }
                }
                "monthly" => {
                    preset = 4;
                    custom_kind = 1;
                    if t.last_day {
                        month_day_str = "last".to_string();
                    } else if !t.monthdays.is_empty() {
                        month_day_str = t
                            .monthdays
                            .iter()
                            .map(|d| d.to_string())
                            .collect::<Vec<_>>()
                            .join(",");
                    }
                }
                "boot" => {
                    preset = 4;
                    custom_kind = 2;
                }
                _ => {}
            }
        }

        let (cmd_s, args_s) = if let Some(a) = sp.actions.first() {
            (a.program.clone(), a.arguments.clone())
        } else {
            (String::new(), String::new())
        };

        Self {
            title: crate::i18n::tr("Create New Task").to_string(),
            is_create: true,
            advanced_mode: false,
            editable: true,
            reason: String::new(),
            location: "\\".to_string(),
            author: if sp.author.is_empty() {
                units::current_user_name()
            } else {
                sp.author
            },
            scope_user: true,
            has_open_file: false,
            active_tab: 0,
            name: TextField::new(sp.name, false),
            desc: TextField::new(sp.description, true),
            enabled: sp.enabled,
            triggers: sp.triggers,
            readonly_triggers: Vec::new(),
            selected_trigger: None,
            actions: sp.actions,
            selected_action: None,
            ac_power: sp.settings.ac_power,
            persistent: sp.settings.persistent,
            rnd_on: sp.settings.random_delay > 0.0,
            rnd_idx,
            to_on: sp.settings.timeout > 0.0,
            to_idx,
            history: None,
            history_scroll: 0,
            created: sp.created,
            focus_field: 0,
            cmd_fld: TextField::new(cmd_s, false),
            args_fld: TextField::new(args_s, false),
            preset,
            time_fld: TextField::new(time_str, false),
            week_days,
            login_delay_idx,
            custom_kind,
            date_fld: TextField::new(date_str, false),
            month_day_fld: TextField::new(month_day_str, false),
            create_focus: 0,
            error: String::new(),
        }
    }

    pub fn for_properties(
        task: &Task,
        editable: bool,
        reason: String,
        history: Option<Vec<HistoryRow>>,
    ) -> Self {
        let sp = task.to_editable_spec();
        let mut st = Self::for_create(Some(&sp));
        st.title = crate::i18n::format_props_title(&task.name);
        st.is_create = false;
        st.advanced_mode = true;
        st.editable = editable;
        st.reason = reason;
        st.location = crate::i18n::location_label(&task.location());
        st.author = task.author.clone();
        st.scope_user = task.scope == "user";
        st.has_open_file = !editable && task.kind == "timer" && !task.paths.is_empty();
        if !task.owned {
            st.readonly_triggers = task.triggers.clone();
        }
        st.history = history;
        st
    }

    fn build_quick_trigger(&self) -> TriggerSpec {
        let tm = self.time_fld.value.trim().to_string();
        match self.preset {
            0 => TriggerSpec {
                kind: "daily".to_string(),
                time: Some(if tm.is_empty() { "00:00".to_string() } else { tm }),
                repeat: Some(3600.0),
                ..Default::default()
            },
            1 => TriggerSpec {
                kind: "daily".to_string(),
                time: Some(tm),
                ..Default::default()
            },
            2 => TriggerSpec {
                kind: "weekly".to_string(),
                time: Some(tm),
                days: (0..7).filter(|&i| self.week_days[i]).collect(),
                ..Default::default()
            },
            3 => TriggerSpec {
                kind: "logon".to_string(),
                time: None,
                delay: Some(
                    LOGIN_DELAYS
                        .get(self.login_delay_idx)
                        .map(|(v, _)| *v)
                        .unwrap_or(0.0),
                ),
                ..Default::default()
            },
            _ => match self.custom_kind {
                0 => TriggerSpec {
                    kind: "once".to_string(),
                    time: Some(tm),
                    date: Some(self.date_fld.value.trim().to_string()),
                    ..Default::default()
                },
                1 => {
                    let raw = self.month_day_fld.value.trim().to_ascii_lowercase();
                    let mut last_day = false;
                    let mut mdays = Vec::new();
                    for tok in raw.split(',') {
                        let t = tok.trim();
                        if t == "last" {
                            last_day = true;
                        } else if let Ok(v) = t.parse::<u32>() {
                            if (1..=31).contains(&v) {
                                mdays.push(v);
                            }
                        }
                    }
                    if !last_day && mdays.is_empty() {
                        mdays.push(1);
                    }
                    TriggerSpec {
                        kind: "monthly".to_string(),
                        time: Some(tm),
                        monthdays: mdays,
                        last_day,
                        ..Default::default()
                    }
                }
                _ => TriggerSpec {
                    kind: "boot".to_string(),
                    time: None,
                    delay: Some(0.0),
                    ..Default::default()
                },
            },
        }
    }

    fn build_quick_action(&self) -> ActionSpec {
        let cmd = self.cmd_fld.value.trim();
        let args = self.args_fld.value.trim();
        if args.is_empty() && !cmd.is_empty() && !Path::new(cmd).is_file() {
            if let Ok(words) = units::split_shell_words(cmd) {
                if words.len() > 1 {
                    let joined_args = words[1..]
                        .iter()
                        .map(|w| units::shell_quote(w))
                        .collect::<Vec<_>>()
                        .join(" ");
                    return ActionSpec {
                        program: words[0].clone(),
                        arguments: joined_args,
                        start_in: String::new(),
                    };
                }
            }
        }
        ActionSpec {
            program: cmd.to_string(),
            arguments: args.to_string(),
            start_in: String::new(),
        }
    }

    fn sync_quick_into_advanced(&mut self) {
        self.triggers = vec![self.build_quick_trigger()];
        let act = self.build_quick_action();
        if !act.program.is_empty() {
            self.actions = vec![act];
        }
    }

    pub fn to_spec(&self) -> TaskSpec {
        let (triggers, actions) = if self.is_create && !self.advanced_mode {
            (vec![self.build_quick_trigger()], vec![self.build_quick_action()])
        } else {
            (self.triggers.clone(), self.actions.clone())
        };
        TaskSpec {
            name: self.name.value.trim().to_string(),
            description: self.desc.value.trim().to_string(),
            author: self.author.clone(),
            created: self.created,
            triggers,
            actions,
            settings: TaskSettings {
                persistent: self.persistent,
                random_delay: if self.rnd_on {
                    DELAYS.get(self.rnd_idx).map(|(v, _)| *v).unwrap_or(1800.0)
                } else {
                    0.0
                },
                timeout: if self.to_on {
                    SPANS.get(self.to_idx).map(|(v, _)| *v).unwrap_or(259200.0)
                } else {
                    0.0
                },
                ac_power: self.ac_power,
            },
            enabled: self.enabled,
        }
    }
}

#[derive(Default)]
pub struct TaskDialogHits {
    // Tabbed mode hits
    tabs: Vec<Rect>,
    name_rect: Rect,
    desc_rect: Rect,
    enabled_rect: Rect,
    trig_rows: Vec<Rect>,
    trig_new: Rect,
    trig_edit: Rect,
    trig_del: Rect,
    act_rows: Vec<Rect>,
    act_new: Rect,
    act_edit: Rect,
    act_del: Rect,
    ac_rect: Rect,
    pers_rect: Rect,
    rnd_chk: Rect,
    rnd_combo: Rect,
    to_chk: Rect,
    to_combo: Rect,
    /// History tab: the table rect, visible rows, and interactive scrollbar geometry.
    history_list: Rect,
    history_page: usize,
    history_sb: Option<nfua_common_rs::scrollbar::VScrollbar>,
    // Single-page Create mode hits
    cmd_rect: Rect,
    args_rect: Rect,
    preset_pills: [Rect; 5],
    time_rect: Rect,
    time_step_btns: [(i32, Rect); 4],
    week_pills: [Rect; 7],
    login_delay_pills: [Rect; 4],
    custom_kind_pills: [Rect; 3],
    date_or_mday_rect: Rect,
    mode_toggle_btn: Rect,
    // Footer hits
    ok_btn: Rect,
    cancel_btn: Rect,
    open_file_btn: Rect,
}

/// Deterministic renderer for Create Task / Properties dialog (used live & by `--shot-create`).
pub fn render_task_dialog_into(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &TaskDialogState,
    scale: f32,
    pal: &TsPalette,
    hover_pt: Option<(i32, i32)>,
) -> TaskDialogHits {
    if st.is_create && !st.advanced_mode {
        return render_create_single_page(surf, text, st, scale, pal, hover_pt);
    }
    render_properties_tabbed(surf, text, st, scale, pal, hover_pt)
}

fn render_create_single_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &TaskDialogState,
    scale: f32,
    pal: &TsPalette,
    hover_pt: Option<(i32, i32)>,
) -> TaskDialogHits {
    let mut hits = TaskDialogHits::default();
    let wi = surf.width() as i32;
    let hi = surf.height() as i32;
    let bdr = theme_ts::px(1, scale).max(1);
    let pad = theme_ts::px(20, scale);
    let iw = wi - pad * 2;
    let lh = theme_ts::text_line_h(text, FontRole::UiRegular, UI_LPX, scale);
    let lh_lbl = theme_ts::text_line_h(text, FontRole::UiBold, 11.5, scale);
    let strip_h = theme_ts::px(58, scale);
    let fh = theme_ts::px(32, scale);
    let hover = |r: Rect| hover_pt.map(|(x, y)| r.contains(x, y)).unwrap_or(false);

    surf.clear(pal.canvas);

    // Header band
    let hdr_h = theme_ts::px(60, scale);
    surf.fill_rect(0, 0, wi, hdr_h, pal.sidebar);
    surf.fill_rect(0, hdr_h - bdr, wi, bdr, pal.hairline);
    let ic_sz = theme_ts::px(22, scale);
    theme_ts::draw_glyph(
        surf,
        GlyphKind::ClockLogo,
        pad,
        theme_ts::px(18, scale),
        ic_sz,
        pal.accent,
        pal,
    );
    draw_clipped_text(
        surf,
        text,
        crate::i18n::tr("Create New Task"),
        pad + ic_sz + theme_ts::px(10, scale),
        theme_ts::px(11, scale),
        (wi - pad * 2 - ic_sz - theme_ts::px(10, scale)).max(80),
        FontRole::UiBold,
        15.0,
        scale,
        pal.text,
    );
    draw_clipped_text(
        surf,
        text,
        crate::i18n::tr("Creates a systemd user timer (nfua-task-*) you can toggle or edit anytime"),
        pad + ic_sz + theme_ts::px(10, scale),
        theme_ts::px(33, scale),
        (wi - pad * 2 - ic_sz - theme_ts::px(10, scale)).max(80),
        FontRole::UiRegular,
        11.0,
        scale,
        pal.text_dim,
    );

    let mut y = hdr_h + theme_ts::px(14, scale);

    // 1. Task Name
    theme_ts::draw_text_top(surf, text, crate::i18n::tr("Task Name"), pad, y, FontRole::UiBold, 11.5, scale, pal.text);
    y += lh_lbl + theme_ts::px(5, scale);
    hits.name_rect = Rect::new(pad, y, iw, fh);
    draw_text_field_ph(
        surf,
        text,
        hits.name_rect,
        &st.name,
        crate::i18n::tr("e.g. Nightly Backup, Cleanup Cache..."),
        st.create_focus == 0,
        true,
        scale,
        pal,
    );
    y += fh + theme_ts::px(12, scale);

    // 2. Command / Script + Arguments side-by-side
    let cmd_w = (iw * 62) / 100;
    let gap = theme_ts::px(10, scale);
    let args_w = iw - cmd_w - gap;
    theme_ts::draw_text_top(surf, text, crate::i18n::tr("Command / Script"), pad, y, FontRole::UiBold, 11.5, scale, pal.text);
    theme_ts::draw_text_top(
        surf,
        text,
        crate::i18n::tr("Arguments (optional)"),
        pad + cmd_w + gap,
        y,
        FontRole::UiBold,
        11.5,
        scale,
        pal.text_dim,
    );
    y += lh_lbl + theme_ts::px(5, scale);
    hits.cmd_rect = Rect::new(pad, y, cmd_w, fh);
    hits.args_rect = Rect::new(pad + cmd_w + gap, y, args_w, fh);
    draw_text_field_ph(
        surf,
        text,
        hits.cmd_rect,
        &st.cmd_fld,
        crate::i18n::tr("/usr/bin/my-script.sh"),
        st.create_focus == 1,
        true,
        scale,
        pal,
    );
    draw_text_field_ph(
        surf,
        text,
        hits.args_rect,
        &st.args_fld,
        crate::i18n::tr("--quiet"),
        st.create_focus == 2,
        true,
        scale,
        pal,
    );
    y += fh + theme_ts::px(14, scale);

    // 3. Schedule / Trigger preset pills
    theme_ts::draw_text_top(surf, text, crate::i18n::tr("Schedule Trigger"), pad, y, FontRole::UiBold, 11.5, scale, pal.text);
    y += lh_lbl + theme_ts::px(6, scale);

    let presets = [
        crate::i18n::tr("Every hour"),
        crate::i18n::tr("Daily"),
        crate::i18n::tr("Weekly"),
        crate::i18n::tr("At Login"),
        crate::i18n::tr("Custom"),
    ];
    let p_gap = theme_ts::px(6, scale);
    let p_h = theme_ts::px(28, scale);
    let p_budget = iw - p_gap * 4;
    let p_raw: Vec<i32> = presets
        .iter()
        .map(|lbl| (theme_ts::measure_text(text, lbl, FontRole::UiBold, 11.5, scale) + theme_ts::px(20, scale)).max(theme_ts::px(68, scale)))
        .collect();
    let p_sum: i32 = p_raw.iter().sum();
    let mut px_p = pad;
    for (i, &lbl) in presets.iter().enumerate() {
        let pw = if p_sum <= p_budget {
            let extra = (p_budget - p_sum) / 5;
            p_raw[i] + extra
        } else {
            ((p_raw[i] as i64 * p_budget as i64) / p_sum.max(1) as i64) as i32
        };
        let pw = if i == 4 { (pad + iw - px_p).max(20) } else { pw };
        let pr = Rect::new(px_p, y, pw, p_h);
        draw_chip(surf, text, pr, lbl, st.preset == i, hover(pr), scale, pal);
        hits.preset_pills[i] = pr;
        px_p += pw + p_gap;
    }
    y += p_h + theme_ts::px(10, scale);

    // 4. Dynamic Schedule Card
    let sched_card_h = theme_ts::px(98, scale);
    let sc_r = Rect::new(pad, y, iw, sched_card_h);
    draw_card_box(surf, text, sc_r, "", scale, pal);
    let sx = sc_r.x + theme_ts::px(14, scale);
    let sy = sc_r.y + theme_ts::px(12, scale);

    let draw_time_picker = |surf: &mut ShmSurface,
                            text: &mut TextEngine,
                            tx: i32,
                            ty: i32,
                            label: &str,
                            hits: &mut TaskDialogHits| {
        theme_ts::draw_text_top(
            surf,
            text,
            label,
            tx,
            ty + (fh - lh) / 2,
            FontRole::UiRegular,
            UI_LPX,
            scale,
            pal.text_dim,
        );
        let lw = theme_ts::measure_text(text, label, FontRole::UiRegular, UI_LPX, scale)
            + theme_ts::px(10, scale);
        let tf_r = Rect::new(tx + lw, ty, theme_ts::px(76, scale), fh);
        draw_text_field_ph(
            surf,
            text,
            tf_r,
            &st.time_fld,
            "03:00",
            st.create_focus == 3,
            true,
            scale,
            pal,
        );
        hits.time_rect = tf_r;

        let steps = [(-60, "-1h"), (60, "+1h"), (-15, "-15m"), (15, "+15m")];
        let mut bx = tf_r.x + tf_r.w + theme_ts::px(8, scale);
        let bw = theme_ts::px(44, scale);
        let bh = theme_ts::px(26, scale);
        let by = ty + (fh - bh) / 2;
        for (idx, &(delta, lbl)) in steps.iter().enumerate() {
            if bx + bw > sc_r.x + sc_r.w - theme_ts::px(8, scale) {
                break;
            }
            let br = Rect::new(bx, by, bw, bh);
            draw_chip(surf, text, br, lbl, false, hover(br), scale, pal);
            hits.time_step_btns[idx] = (delta, br);
            bx += bw + theme_ts::px(5, scale);
        }
    };

    match st.preset {
        0 => {
            draw_time_picker(surf, text, sx, sy, crate::i18n::tr("Start at:"), &mut hits);
            draw_clipped_text(
                surf,
                text,
                crate::i18n::tr("Repeats every 1 hour indefinitely after the scheduled start time."),
                sx,
                sy + fh + theme_ts::px(12, scale),
                sc_r.w - theme_ts::px(28, scale),
                FontRole::UiRegular,
                11.0,
                scale,
                pal.text_dim,
            );
        }
        1 => {
            draw_time_picker(surf, text, sx, sy, crate::i18n::tr("Run daily at:"), &mut hits);
            draw_clipped_text(
                surf,
                text,
                crate::i18n::tr("Triggers once every day at the chosen 24-hour local time (HH:MM)."),
                sx,
                sy + fh + theme_ts::px(12, scale),
                sc_r.w - theme_ts::px(28, scale),
                FontRole::UiRegular,
                11.0,
                scale,
                pal.text_dim,
            );
        }
        2 => {
            draw_time_picker(surf, text, sx, sy, crate::i18n::tr("Run at:"), &mut hits);
            let dy = sy + fh + theme_ts::px(12, scale);
            let dgap = theme_ts::px(6, scale);
            let dw = (sc_r.w - theme_ts::px(28, scale) - dgap * 6) / 7;
            let dh = theme_ts::px(26, scale);
            for i in 0..7 {
                let dr = Rect::new(sx + i as i32 * (dw + dgap), dy, dw, dh);
                draw_chip(surf, text, dr, crate::i18n::day_abbr(i), st.week_days[i], hover(dr), scale, pal);
                hits.week_pills[i] = dr;
            }
        }
        3 => {
            theme_ts::draw_text_top(
                surf,
                text,
                crate::i18n::tr("Startup delay after login:"),
                sx,
                sy,
                FontRole::UiRegular,
                UI_LPX,
                scale,
                pal.text_dim,
            );
            let py = sy + lh + theme_ts::px(10, scale);
            let pgap = theme_ts::px(8, scale);
            let pw = (sc_r.w - theme_ts::px(28, scale) - pgap * 3) / 4;
            let ph = theme_ts::px(28, scale);
            for (i, &(_, lbl)) in LOGIN_DELAYS.iter().enumerate() {
                let pr = Rect::new(sx + i as i32 * (pw + pgap), py, pw, ph);
                draw_chip(surf, text, pr, crate::i18n::tr(lbl), st.login_delay_idx == i, hover(pr), scale, pal);
                hits.login_delay_pills[i] = pr;
            }
        }
        _ => {
            let ckinds = [
                crate::i18n::tr("One time"),
                crate::i18n::tr("Monthly"),
                crate::i18n::tr("At Startup"),
            ];
            let cgap = theme_ts::px(6, scale);
            let ch = theme_ts::px(26, scale);
            let mut cx_c = sx;
            for (i, &lbl) in ckinds.iter().enumerate() {
                let cw = (theme_ts::measure_text(text, lbl, FontRole::UiBold, 11.5, scale) + theme_ts::px(20, scale))
                    .max(theme_ts::px(96, scale));
                let cr = Rect::new(cx_c, sy, cw, ch);
                draw_chip(surf, text, cr, lbl, st.custom_kind == i, hover(cr), scale, pal);
                hits.custom_kind_pills[i] = cr;
                cx_c += cw + cgap;
            }
            let row2 = sy + ch + theme_ts::px(12, scale);
            if st.custom_kind == 0 {
                let dlbl = crate::i18n::tr("Date:");
                theme_ts::draw_text_top(
                    surf,
                    text,
                    dlbl,
                    sx,
                    row2 + (fh - lh) / 2,
                    FontRole::UiRegular,
                    UI_LPX,
                    scale,
                    pal.text_dim,
                );
                let dlw = theme_ts::measure_text(text, dlbl, FontRole::UiRegular, UI_LPX, scale)
                    + theme_ts::px(8, scale);
                let dr = Rect::new(sx + dlw, row2, theme_ts::px(108, scale), fh);
                draw_text_field_ph(
                    surf,
                    text,
                    dr,
                    &st.date_fld,
                    crate::i18n::tr("YYYY-MM-DD"),
                    st.create_focus == 4,
                    true,
                    scale,
                    pal,
                );
                hits.date_or_mday_rect = dr;
                draw_time_picker(surf, text, dr.x + dr.w + theme_ts::px(12, scale), row2, crate::i18n::tr("Time:"), &mut hits);
            } else if st.custom_kind == 1 {
                let mlbl = crate::i18n::tr("Day(s):");
                theme_ts::draw_text_top(
                    surf,
                    text,
                    mlbl,
                    sx,
                    row2 + (fh - lh) / 2,
                    FontRole::UiRegular,
                    UI_LPX,
                    scale,
                    pal.text_dim,
                );
                let mlw = theme_ts::measure_text(text, mlbl, FontRole::UiRegular, UI_LPX, scale)
                    + theme_ts::px(8, scale);
                let dr = Rect::new(sx + mlw, row2, theme_ts::px(100, scale), fh);
                draw_text_field_ph(
                    surf,
                    text,
                    dr,
                    &st.month_day_fld,
                    crate::i18n::tr("1,15 or last"),
                    st.create_focus == 4,
                    true,
                    scale,
                    pal,
                );
                hits.date_or_mday_rect = dr;
                draw_time_picker(surf, text, dr.x + dr.w + theme_ts::px(12, scale), row2, crate::i18n::tr("Time:"), &mut hits);
            } else {
                draw_clipped_text(
                    surf,
                    text,
                    crate::i18n::tr("Triggers on your first login after the system boots (OnBootSec=0)."),
                    sx,
                    row2 + theme_ts::px(6, scale),
                    sc_r.w - theme_ts::px(28, scale),
                    FontRole::UiRegular,
                    11.5,
                    scale,
                    pal.text_dim,
                );
            }
        }
    }
    y += sched_card_h + theme_ts::px(12, scale);

    // 5. Quick Options row (3 clean checkboxes)
    let csz = theme_ts::px(15, scale);
    let opt_w = iw / 3;
    let opts = [
        (0, st.persistent, crate::i18n::tr("Run missed starts")),
        (1, st.ac_power, crate::i18n::tr("AC power only")),
        (2, st.enabled, crate::i18n::tr("Enable immediately")),
    ];
    for (i, checked, lbl) in opts {
        let ox = pad + i * opt_w;
        theme_ts::draw_checkbox(surf, ox, y + (lh - csz) / 2, csz, checked, true, pal);
        draw_clipped_text(
            surf,
            text,
            lbl,
            ox + csz + theme_ts::px(7, scale),
            y,
            opt_w - csz - theme_ts::px(14, scale),
            FontRole::UiRegular,
            11.5,
            scale,
            pal.text,
        );
        let r = Rect::new(ox, y - theme_ts::px(2, scale), opt_w - theme_ts::px(6, scale), lh.max(csz) + theme_ts::px(6, scale));
        match i {
            0 => hits.pers_rect = r,
            1 => hits.ac_rect = r,
            _ => hits.enabled_rect = r,
        }
    }
    y += lh.max(csz) + theme_ts::px(12, scale);

    // 6. Live Schedule Preview Pill (or Validation Error Banner)
    let prev_h = theme_ts::px(30, scale);
    let prev_r = pal.radius(8, iw, prev_h, scale);
    if !st.error.is_empty() {
        let err_tr = crate::i18n::translate_error(&st.error);
        theme_ts::fill_rounded_rect(surf, pad, y, iw, prev_h, prev_r, pal.crimson_bg);
        theme_ts::stroke_rounded_rect(surf, pad, y, iw, prev_h, prev_r, bdr, pal.crimson);
        let err_by = text.optical_baseline_y(y, prev_h, 11.5, scale, FontRole::UiBold);
        draw_clipped_text_baseline(
            surf,
            text,
            &err_tr,
            (pad + theme_ts::px(10, scale), err_by, iw - theme_ts::px(20, scale)),
            (FontRole::UiBold, 11.5, scale),
            pal.crimson_fg,
        );
    } else {
        let preview_trig = st.build_quick_trigger();
        let trig_tr = crate::i18n::translate_sched_text(&units::trigger_spec_text(&preview_trig));
        let preview = crate::i18n::format_schedule_preview(&trig_tr);
        theme_ts::fill_rounded_rect(surf, pad, y, iw, prev_h, prev_r, pal.accent_soft);
        let prev_by = text.optical_baseline_y(y, prev_h, 11.5, scale, FontRole::UiRegular);
        draw_clipped_text_baseline(
            surf,
            text,
            &preview,
            (pad + theme_ts::px(12, scale), prev_by, iw - theme_ts::px(24, scale)),
            (FontRole::UiRegular, 11.5, scale),
            pal.text,
        );
    }

    // 7. Footer action strip
    let sy_bot = hi - strip_h;
    surf.fill_rect(0, sy_bot, wi, strip_h, pal.sidebar);
    surf.fill_rect(0, sy_bot, wi, bdr, pal.hairline);
    let bh = theme_ts::px(32, scale);
    let by = sy_bot + (strip_h - bh) / 2;

    let adv_lbl = crate::i18n::tr("Advanced...");
    let adv_w = theme_ts::px(116, scale)
        .max(theme_ts::measure_text(text, adv_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(26, scale));
    hits.mode_toggle_btn = Rect::new(pad, by, adv_w, bh);
    draw_pill_button(
        surf,
        text,
        hits.mode_toggle_btn,
        adv_lbl,
        BtnKind::Secondary,
        hover(hits.mode_toggle_btn),
        true,
        scale,
        pal,
    );

    let create_lbl = crate::i18n::tr("Create Task");
    let cancel_lbl = crate::i18n::tr("Cancel");
    let create_w = theme_ts::px(116, scale)
        .max(theme_ts::measure_text(text, create_lbl, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(26, scale));
    let cancel_w = theme_ts::px(84, scale)
        .max(theme_ts::measure_text(text, cancel_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
    hits.ok_btn = Rect::new(wi - pad - create_w, by, create_w, bh);
    hits.cancel_btn = Rect::new(hits.ok_btn.x - theme_ts::px(10, scale) - cancel_w, by, cancel_w, bh);
    draw_pill_button(
        surf,
        text,
        hits.cancel_btn,
        cancel_lbl,
        BtnKind::Secondary,
        hover(hits.cancel_btn),
        true,
        scale,
        pal,
    );
    draw_pill_button(
        surf,
        text,
        hits.ok_btn,
        create_lbl,
        BtnKind::Primary,
        hover(hits.ok_btn),
        true,
        scale,
        pal,
    );

    hits
}

fn render_properties_tabbed(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &TaskDialogState,
    scale: f32,
    pal: &TsPalette,
    hover_pt: Option<(i32, i32)>,
) -> TaskDialogHits {
    let mut hits = TaskDialogHits::default();
    let wi = surf.width() as i32;
    let hi = surf.height() as i32;
    let bdr = theme_ts::px(1, scale).max(1);
    let pad = theme_ts::px(16, scale);
    let lh = theme_ts::text_line_h(text, FontRole::UiRegular, UI_LPX, scale);
    let strip_h = theme_ts::px(54, scale);
    let hover = |r: Rect| hover_pt.map(|(x, y)| r.contains(x, y)).unwrap_or(false);

    surf.clear(pal.canvas);

    let mut top_y = pad;
    if !st.reason.is_empty() {
        let rlines = wrap_lines(text, &st.reason, wi - pad * 2 - theme_ts::px(20, scale), FontRole::UiRegular, 11.0, scale);
        let lh_s = theme_ts::text_line_h(text, FontRole::UiRegular, 11.0, scale);
        let box_h = rlines.len() as i32 * (lh_s + theme_ts::px(2, scale)) + theme_ts::px(12, scale);
        let box_r = pal.radius(8, wi - pad * 2, box_h, scale);
        theme_ts::fill_rounded_rect(surf, pad, top_y, wi - pad * 2, box_h, box_r, pal.card);
        theme_ts::stroke_rounded_rect(surf, pad, top_y, wi - pad * 2, box_h, box_r, bdr, pal.hairline);
        let mut ry = top_y + theme_ts::px(6, scale);
        for l in &rlines {
            theme_ts::draw_text_top(surf, text, l, pad + theme_ts::px(10, scale), ry, FontRole::UiRegular, 11.0, scale, pal.text_dim);
            ry += lh_s + theme_ts::px(2, scale);
        }
        top_y += box_h + theme_ts::px(10, scale);
    }

    // Modern pill tab bar
    let mut tab_names = vec![
        crate::i18n::tr("General"),
        crate::i18n::tr("Triggers"),
        crate::i18n::tr("Actions"),
        crate::i18n::tr("Conditions"),
        crate::i18n::tr("Settings"),
    ];
    if st.history.is_some() {
        tab_names.push(crate::i18n::tr("History"));
    }
    let tab_h = theme_ts::px(28, scale);
    let mut tx = pad;
    for (i, &tname) in tab_names.iter().enumerate() {
        let tw = theme_ts::measure_text(text, tname, FontRole::UiBold, 11.5, scale) + theme_ts::px(20, scale);
        let tr = Rect::new(tx, top_y, tw, tab_h);
        draw_chip(surf, text, tr, tname, i == st.active_tab, hover(tr), scale, pal);
        hits.tabs.push(tr);
        tx += tw + theme_ts::px(6, scale);
    }

    // Card pane body
    let pane_y = top_y + tab_h + theme_ts::px(10, scale);
    let pane_h = (hi - strip_h - pad - pane_y).max(theme_ts::px(120, scale));
    let pane = Rect::new(pad, pane_y, wi - pad * 2, pane_h);
    let pane_r = pal.radius(10, pane.w, pane.h, scale);
    theme_ts::fill_rounded_rect(surf, pane.x, pane.y, pane.w, pane.h, pane_r, pal.card);
    theme_ts::stroke_rounded_rect(surf, pane.x, pane.y, pane.w, pane.h, pane_r, bdr, pal.hairline);

    let ix = pane.x + theme_ts::px(14, scale);
    let iw = pane.w - theme_ts::px(28, scale);
    let mut y = pane.y + theme_ts::px(14, scale);

    match st.active_tab {
        0 => {
            let lbls = ["Name", "Location", "Author", "Description"];
            let max_lw = lbls
                .iter()
                .map(|k| theme_ts::measure_text(text, crate::i18n::tr(k), FontRole::UiBold, 11.5, scale) + theme_ts::px(14, scale))
                .max()
                .unwrap_or(0);
            let lbl_w = theme_ts::px(90, scale).max(max_lw);
            let field_x = ix + lbl_w;
            let field_w = iw - lbl_w;
            let fh = theme_ts::px(28, scale);

            theme_ts::draw_text_top(surf, text, crate::i18n::tr("Name"), ix, y + (fh - lh) / 2, FontRole::UiBold, 11.5, scale, pal.text_dim);
            hits.name_rect = Rect::new(field_x, y, field_w, fh);
            draw_text_field(surf, text, hits.name_rect, &st.name, st.focus_field == 0, st.editable, scale, pal);
            y += fh + theme_ts::px(8, scale);

            theme_ts::draw_text_top(surf, text, crate::i18n::tr("Location"), ix, y, FontRole::UiBold, 11.5, scale, pal.text_dim);
            draw_clipped_text(surf, text, &st.location, field_x, y, field_w, FontRole::UiRegular, UI_LPX, scale, pal.text);
            y += lh + theme_ts::px(6, scale);

            theme_ts::draw_text_top(surf, text, crate::i18n::tr("Author"), ix, y, FontRole::UiBold, 11.5, scale, pal.text_dim);
            draw_clipped_text(surf, text, &st.author, field_x, y, field_w, FontRole::UiRegular, UI_LPX, scale, pal.text);
            y += lh + theme_ts::px(8, scale);

            theme_ts::draw_text_top(surf, text, crate::i18n::tr("Description"), ix, y + theme_ts::px(4, scale), FontRole::UiBold, 11.5, scale, pal.text_dim);
            let dh = theme_ts::px(64, scale);
            hits.desc_rect = Rect::new(field_x, y, field_w, dh);
            draw_text_field(surf, text, hits.desc_rect, &st.desc, st.focus_field == 1, st.editable, scale, pal);
            y += dh + theme_ts::px(12, scale);

            let sec_h = theme_ts::px(64, scale);
            let sec_r = pal.radius(8, iw, sec_h, scale);
            theme_ts::fill_rounded_rect(surf, ix, y, iw, sec_h, sec_r, pal.canvas);
            theme_ts::stroke_rounded_rect(surf, ix, y, iw, sec_h, sec_r, bdr, pal.hairline);
            let sx = ix + theme_ts::px(12, scale);
            let sy = y + theme_ts::px(9, scale);
            let acct = if st.scope_user {
                crate::i18n::format_user_account(&units::current_user_name())
            } else {
                crate::i18n::tr("Account: SYSTEM (system manager service)").to_string()
            };
            theme_ts::draw_text_top(surf, text, crate::i18n::tr("Security"), sx, sy, FontRole::UiBold, 11.0, scale, pal.text_dim);
            draw_clipped_text(surf, text, &acct, sx, sy + lh + theme_ts::px(4, scale), iw - theme_ts::px(24, scale), FontRole::UiRegular, UI_LPX, scale, pal.text);
            y += sec_h + theme_ts::px(12, scale);

            let csz = theme_ts::px(15, scale);
            let en_lbl = crate::i18n::tr("Enabled");
            theme_ts::draw_checkbox(surf, ix, y + (lh - csz) / 2, csz, st.enabled, st.editable, pal);
            theme_ts::draw_text_top(
                surf,
                text,
                en_lbl,
                ix + csz + theme_ts::px(8, scale),
                y,
                FontRole::UiRegular,
                UI_LPX,
                scale,
                if st.editable { pal.text } else { pal.text_muted },
            );
            let en_w = theme_ts::px(110, scale).max(theme_ts::measure_text(text, en_lbl, FontRole::UiRegular, UI_LPX, scale) + csz + theme_ts::px(16, scale));
            hits.enabled_rect = Rect::new(ix, y, en_w, lh.max(csz) + theme_ts::px(4, scale));
        }
        1 => {
            let btn_h = theme_ts::px(28, scale);
            let raw_h = lh + theme_ts::px(6, scale);
            let list_h = (pane.y + pane.h - theme_ts::px(14, scale) - btn_h - raw_h - theme_ts::px(14, scale) - y)
                .max(theme_ts::px(80, scale));
            let lr = Rect::new(ix, y, iw, list_h);
            let lr_r = pal.radius(8, lr.w, lr.h, scale);
            theme_ts::fill_rounded_rect(surf, lr.x, lr.y, lr.w, lr.h, lr_r, pal.canvas);
            theme_ts::stroke_rounded_rect(surf, lr.x, lr.y, lr.w, lr.h, lr_r, bdr, pal.hairline);

            let hdr_h = theme_ts::px(26, scale);
            let c0 = theme_ts::px(110, scale).max(theme_ts::measure_text(text, crate::i18n::tr("Trigger"), FontRole::UiBold, 11.0, scale) + theme_ts::px(24, scale));
            let c2 = theme_ts::px(80, scale).max(theme_ts::measure_text(text, crate::i18n::tr("Disabled"), FontRole::UiRegular, 11.5, scale) + theme_ts::px(20, scale));
            let c1 = (lr.w - c0 - c2).max(theme_ts::px(100, scale));
            surf.fill_rect(lr.x + bdr, lr.y + hdr_h, lr.w - bdr * 2, bdr, pal.hairline);
            for (cx, title) in [
                (lr.x, crate::i18n::tr("Trigger")),
                (lr.x + c0, crate::i18n::tr("Details")),
                (lr.x + c0 + c1, crate::i18n::tr("Status")),
            ] {
                theme_ts::draw_text_top(
                    surf,
                    text,
                    title,
                    cx + theme_ts::px(8, scale),
                    lr.y + (hdr_h - lh) / 2,
                    FontRole::UiBold,
                    11.0,
                    scale,
                    pal.text_dim,
                );
            }

            let row_h = theme_ts::px(24, scale);
            let mut ry = lr.y + hdr_h + bdr;
            let row_count = if !st.readonly_triggers.is_empty() {
                st.readonly_triggers.len()
            } else {
                st.triggers.len()
            };
            for i in 0..row_count {
                if ry + row_h > lr.y + lr.h {
                    break;
                }
                let rr = Rect::new(lr.x + bdr, ry, lr.w - bdr * 2, row_h);
                let sel = st.selected_trigger == Some(i);
                if sel {
                    surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.accent_soft);
                }
                let (kstr, dstr, sstr) = if !st.readonly_triggers.is_empty() {
                    let (ref txt, ref raw) = st.readonly_triggers[i];
                    let k = if raw.contains("OnCalendar") {
                        crate::i18n::tr("Schedule")
                    } else if raw.contains("OnStartup") {
                        crate::i18n::tr("At login")
                    } else if raw.contains("OnBoot") {
                        crate::i18n::tr("At startup")
                    } else {
                        raw.split('=').next().unwrap_or(crate::i18n::tr("Trigger"))
                    };
                    (
                        k.to_string(),
                        crate::i18n::translate_sched_text(txt),
                        if st.enabled { crate::i18n::tr("Enabled") } else { crate::i18n::tr("Disabled") }.to_string(),
                    )
                } else {
                    let t = &st.triggers[i];
                    (
                        kind_label(&t.kind).to_string(),
                        crate::i18n::translate_sched_text(&units::trigger_spec_text(t)),
                        crate::i18n::tr("Enabled").to_string(),
                    )
                };
                draw_clipped_text(surf, text, &kstr, lr.x + theme_ts::px(8, scale), ry + (row_h - lh) / 2, c0 - theme_ts::px(12, scale), FontRole::UiBold, 11.5, scale, pal.text);
                draw_clipped_text(surf, text, &dstr, lr.x + c0 + theme_ts::px(8, scale), ry + (row_h - lh) / 2, c1 - theme_ts::px(12, scale), FontRole::UiRegular, 11.5, scale, pal.text);
                draw_clipped_text(surf, text, &sstr, lr.x + c0 + c1 + theme_ts::px(8, scale), ry + (row_h - lh) / 2, c2 - theme_ts::px(12, scale), FontRole::UiRegular, 11.5, scale, pal.text_dim);
                hits.trig_rows.push(rr);
                ry += row_h;
            }

            let raw_y = lr.y + lr.h + theme_ts::px(6, scale);
            let raw_preview = if !st.readonly_triggers.is_empty() {
                st.readonly_triggers
                    .iter()
                    .map(|(_, r)| r.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            } else if let Some(t) = st.triggers.first() {
                units::calendar_lines(t)
                    .ok()
                    .and_then(|v| v.first().map(|c| format!("OnCalendar={c}")))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            draw_clipped_text(surf, text, &raw_preview, ix, raw_y, iw, FontRole::Mono, 11.0, scale, pal.text_dim);

            let by = raw_y + raw_h + theme_ts::px(4, scale);
            let gap = theme_ts::px(8, scale);
            let l_new = crate::i18n::tr("New...");
            let l_edit = crate::i18n::tr("Edit...");
            let l_del = crate::i18n::tr("Delete");
            let w_new = theme_ts::px(82, scale).max(theme_ts::measure_text(text, l_new, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(24, scale));
            let w_edit = theme_ts::px(82, scale).max(theme_ts::measure_text(text, l_edit, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
            let w_del = theme_ts::px(82, scale).max(theme_ts::measure_text(text, l_del, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
            hits.trig_new = Rect::new(ix, by, w_new, btn_h);
            hits.trig_edit = Rect::new(ix + w_new + gap, by, w_edit, btn_h);
            hits.trig_del = Rect::new(ix + w_new + w_edit + gap * 2, by, w_del, btn_h);
            let picked = st.selected_trigger.is_some();
            draw_pill_button(surf, text, hits.trig_new, l_new, BtnKind::Primary, hover(hits.trig_new), st.editable, scale, pal);
            draw_pill_button(surf, text, hits.trig_edit, l_edit, BtnKind::Secondary, hover(hits.trig_edit), picked, scale, pal);
            draw_pill_button(surf, text, hits.trig_del, l_del, BtnKind::Danger, hover(hits.trig_del), picked && st.editable, scale, pal);
        }
        2 => {
            let btn_h = theme_ts::px(28, scale);
            let list_h = (pane.y + pane.h - theme_ts::px(14, scale) - btn_h - theme_ts::px(10, scale) - y)
                .max(theme_ts::px(80, scale));
            let lr = Rect::new(ix, y, iw, list_h);
            let lr_r = pal.radius(8, lr.w, lr.h, scale);
            theme_ts::fill_rounded_rect(surf, lr.x, lr.y, lr.w, lr.h, lr_r, pal.canvas);
            theme_ts::stroke_rounded_rect(surf, lr.x, lr.y, lr.w, lr.h, lr_r, bdr, pal.hairline);

            let hdr_h = theme_ts::px(26, scale);
            let act_lbl = crate::i18n::tr("Start program");
            let c0 = theme_ts::px(120, scale).max(theme_ts::measure_text(text, act_lbl, FontRole::UiBold, 11.5, scale) + theme_ts::px(24, scale));
            let c1 = (lr.w - c0).max(theme_ts::px(100, scale));
            surf.fill_rect(lr.x + bdr, lr.y + hdr_h, lr.w - bdr * 2, bdr, pal.hairline);
            theme_ts::draw_text_top(surf, text, crate::i18n::tr("Action"), lr.x + theme_ts::px(8, scale), lr.y + (hdr_h - lh) / 2, FontRole::UiBold, 11.0, scale, pal.text_dim);
            theme_ts::draw_text_top(surf, text, crate::i18n::tr("Command"), lr.x + c0 + theme_ts::px(8, scale), lr.y + (hdr_h - lh) / 2, FontRole::UiBold, 11.0, scale, pal.text_dim);

            let row_h = theme_ts::px(24, scale);
            let mut ry = lr.y + hdr_h + bdr;
            for (i, a) in st.actions.iter().enumerate() {
                if ry + row_h > lr.y + lr.h {
                    break;
                }
                let rr = Rect::new(lr.x + bdr, ry, lr.w - bdr * 2, row_h);
                if st.selected_action == Some(i) {
                    surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.accent_soft);
                }
                draw_clipped_text(surf, text, act_lbl, lr.x + theme_ts::px(8, scale), ry + (row_h - lh) / 2, c0 - theme_ts::px(12, scale), FontRole::UiBold, 11.5, scale, pal.text);
                draw_clipped_text(surf, text, &units::action_text(a), lr.x + c0 + theme_ts::px(8, scale), ry + (row_h - lh) / 2, c1 - theme_ts::px(12, scale), FontRole::Mono, 11.5, scale, pal.text);
                hits.act_rows.push(rr);
                ry += row_h;
            }

            let by = lr.y + lr.h + theme_ts::px(10, scale);
            let gap = theme_ts::px(8, scale);
            let l_new = crate::i18n::tr("New...");
            let l_edit = crate::i18n::tr("Edit...");
            let l_del = crate::i18n::tr("Delete");
            let w_new = theme_ts::px(82, scale).max(theme_ts::measure_text(text, l_new, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(24, scale));
            let w_edit = theme_ts::px(82, scale).max(theme_ts::measure_text(text, l_edit, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
            let w_del = theme_ts::px(82, scale).max(theme_ts::measure_text(text, l_del, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
            hits.act_new = Rect::new(ix, by, w_new, btn_h);
            hits.act_edit = Rect::new(ix + w_new + gap, by, w_edit, btn_h);
            hits.act_del = Rect::new(ix + w_new + w_edit + gap * 2, by, w_del, btn_h);
            let picked = st.selected_action.is_some();
            draw_pill_button(surf, text, hits.act_new, l_new, BtnKind::Primary, hover(hits.act_new), st.editable, scale, pal);
            draw_pill_button(surf, text, hits.act_edit, l_edit, BtnKind::Secondary, hover(hits.act_edit), picked, scale, pal);
            draw_pill_button(surf, text, hits.act_del, l_del, BtnKind::Danger, hover(hits.act_del), picked && st.editable, scale, pal);
        }
        3 => {
            let intro = wrap_lines(
                text,
                crate::i18n::tr("Conditions determine whether the task is allowed to start when its trigger fires."),
                iw,
                FontRole::UiRegular,
                UI_LPX,
                scale,
            );
            for l in &intro {
                theme_ts::draw_text_top(surf, text, l, ix, y, FontRole::UiRegular, UI_LPX, scale, pal.text_dim);
                y += lh + theme_ts::px(2, scale);
            }
            y += theme_ts::px(12, scale);
            let csz = theme_ts::px(15, scale);
            let chk_y0 = y;
            theme_ts::draw_checkbox(surf, ix, y + (lh - csz) / 2, csz, st.ac_power, st.editable, pal);
            let ac_lines = wrap_lines(
                text,
                crate::i18n::tr("Start the task only if the computer is on AC power"),
                iw - csz - theme_ts::px(10, scale),
                FontRole::UiRegular,
                UI_LPX,
                scale,
            );
            for l in &ac_lines {
                theme_ts::draw_text_top(
                    surf,
                    text,
                    l,
                    ix + csz + theme_ts::px(8, scale),
                    y,
                    FontRole::UiRegular,
                    UI_LPX,
                    scale,
                    if st.editable { pal.text } else { pal.text_muted },
                );
                y += lh + theme_ts::px(2, scale);
            }
            hits.ac_rect = Rect::new(ix, chk_y0, iw, (y - chk_y0).max(csz) + theme_ts::px(4, scale));
            y += theme_ts::px(16, scale);
            for l in wrap_lines(
                text,
                crate::i18n::tr("Idle, network, and wake-to-run conditions are not supported by systemd user timers."),
                iw,
                FontRole::UiRegular,
                11.0,
                scale,
            ) {
                theme_ts::draw_text_top(surf, text, &l, ix, y, FontRole::UiRegular, 11.0, scale, pal.text_muted);
                y += lh + theme_ts::px(2, scale);
            }
        }
        4 => {
            let csz = theme_ts::px(15, scale);
            let fh = theme_ts::px(28, scale);
            let col2_x = ix + (iw * 58) / 100;
            let col2_w = ix + iw - col2_x;
            let fg_en = if st.editable { pal.text } else { pal.text_muted };

            let p_y0 = y;
            theme_ts::draw_checkbox(surf, ix, y + (lh - csz) / 2, csz, st.persistent, st.editable, pal);
            for l in wrap_lines(
                text,
                crate::i18n::tr("Run task as soon as possible after a scheduled start is missed"),
                iw - csz - theme_ts::px(10, scale),
                FontRole::UiRegular,
                UI_LPX,
                scale,
            ) {
                theme_ts::draw_text_top(
                    surf,
                    text,
                    &l,
                    ix + csz + theme_ts::px(8, scale),
                    y,
                    FontRole::UiRegular,
                    UI_LPX,
                    scale,
                    fg_en,
                );
                y += lh + theme_ts::px(2, scale);
            }
            hits.pers_rect = Rect::new(ix, p_y0, iw, (y - p_y0).max(csz) + theme_ts::px(6, scale));
            y += theme_ts::px(10, scale);

            theme_ts::draw_checkbox(surf, ix, y + (fh - csz) / 2, csz, st.rnd_on, st.editable, pal);
            draw_clipped_text(
                surf,
                text,
                crate::i18n::tr("Random delay up to:"),
                ix + csz + theme_ts::px(8, scale),
                y + (fh - lh) / 2,
                col2_x - ix - csz - theme_ts::px(16, scale),
                FontRole::UiRegular,
                UI_LPX,
                scale,
                fg_en,
            );
            hits.rnd_chk = Rect::new(ix, y, col2_x - ix - theme_ts::px(8, scale), fh);
            hits.rnd_combo = Rect::new(col2_x, y, col2_w, fh);
            let rnd_lbl = DELAYS.get(st.rnd_idx).map(|(_, s)| *s).unwrap_or("30 minutes");
            draw_combo(surf, text, hits.rnd_combo, crate::i18n::tr(rnd_lbl), st.editable, hover(hits.rnd_combo), scale, pal);
            y += fh + theme_ts::px(10, scale);

            theme_ts::draw_checkbox(surf, ix, y + (fh - csz) / 2, csz, st.to_on, st.editable, pal);
            draw_clipped_text(
                surf,
                text,
                crate::i18n::tr("Stop if running longer than:"),
                ix + csz + theme_ts::px(8, scale),
                y + (fh - lh) / 2,
                col2_x - ix - csz - theme_ts::px(16, scale),
                FontRole::UiRegular,
                UI_LPX,
                scale,
                fg_en,
            );
            hits.to_chk = Rect::new(ix, y, col2_x - ix - theme_ts::px(8, scale), fh);
            hits.to_combo = Rect::new(col2_x, y, col2_w, fh);
            let to_lbl = SPANS.get(st.to_idx).map(|(_, s)| *s).unwrap_or("3 days");
            draw_combo(surf, text, hits.to_combo, crate::i18n::tr(to_lbl), st.editable, hover(hits.to_combo), scale, pal);
        }
        5 => {
            if let Some(ref rows) = st.history {
                let cnt = crate::i18n::format_events_recorded(rows.len());
                theme_ts::draw_text_top(surf, text, &cnt, ix, y, FontRole::UiBold, 11.5, scale, pal.text_dim);
                y += lh + theme_ts::px(8, scale);
                let lr = Rect::new(ix, y, iw, (pane.y + pane.h - theme_ts::px(14, scale) - y).max(theme_ts::px(60, scale)));
                let lr_r = pal.radius(8, lr.w, lr.h, scale);
                theme_ts::fill_rounded_rect(surf, lr.x, lr.y, lr.w, lr.h, lr_r, pal.canvas);
                theme_ts::stroke_rounded_rect(surf, lr.x, lr.y, lr.w, lr.h, lr_r, bdr, pal.hairline);
                let hdr_h = theme_ts::px(24, scale);
                let c0 = theme_ts::px(86, scale);
                let c1 = theme_ts::px(136, scale);
                let c2 = theme_ts::px(110, scale);
                let cols = [
                    (crate::i18n::tr("Level"), c0),
                    (crate::i18n::tr("Date & Time"), c1),
                    (crate::i18n::tr("Category"), c2),
                    (crate::i18n::tr("Message"), (lr.w - c0 - c1 - c2).max(theme_ts::px(90, scale))),
                ];
                surf.fill_rect(lr.x + bdr, lr.y + hdr_h, lr.w - bdr * 2, bdr, pal.hairline);
                let mut cx = lr.x;
                let hdr_by = text.optical_baseline_y(lr.y, hdr_h, 11.0, scale, FontRole::UiBold);
                for (name, cw) in cols {
                    draw_clipped_text_baseline(surf, text, name, (cx + theme_ts::px(6, scale), hdr_by, cw - theme_ts::px(10, scale)), (FontRole::UiBold, 11.0, scale), pal.text_dim);
                    cx += cw;
                }
                let row_h = theme_ts::px(22, scale);
                let body_top = lr.y + hdr_h + bdr;
                let page = (((lr.y + lr.h - body_top) / row_h.max(1)).max(1)) as usize;
                hits.history_list = lr;
                hits.history_page = page;
                let first = clamp_history_scroll(st.history_scroll, rows.len(), page);
                hits.history_sb = history_scrollbar_geom(lr, body_top, page, rows.len(), first, scale);
                if let Some(sb) = hits.history_sb {
                    theme_ts::fill_rounded_rect(
                        surf,
                        sb.track_x,
                        sb.thumb_y,
                        sb.track_w,
                        sb.thumb_h,
                        pal.radius(999, sb.track_w, sb.thumb_h, scale),
                        pal.scroll_thumb,
                    );
                }
                let mut ry = body_top;
                for r in rows.iter().skip(first) {
                    if ry + row_h > lr.y + lr.h {
                        break;
                    }
                    let dt = sched::format_datetime(Some(r.time));
                    let lvl_tr = crate::i18n::history_level_tr(&r.level);
                    let cat_tr = crate::i18n::history_category_tr(&r.category);
                    let msg_tr = crate::i18n::history_message_tr(&r.message);
                    let vals = [lvl_tr.as_ref(), &dt, cat_tr.as_ref(), &msg_tr];
                    let mut rx = lr.x;
                    for (vi, (val, (_, cw))) in vals.iter().zip(cols.iter()).enumerate() {
                        let col = if vi == 0 && r.level.eq_ignore_ascii_case("error") {
                            pal.crimson_fg
                        } else if vi == 0 && r.level.eq_ignore_ascii_case("warning") {
                            pal.amber_fg
                        } else if vi == 1 {
                            pal.text_dim
                        } else {
                            pal.text
                        };
                        draw_clipped_text(surf, text, val, rx + theme_ts::px(6, scale), ry + (row_h - lh) / 2, cw - theme_ts::px(10, scale), FontRole::UiRegular, 11.0, scale, col);
                        rx += *cw;
                    }
                    ry += row_h;
                }
            }
        }
        _ => {}
    }

    if !st.error.is_empty() {
        let err_tr = crate::i18n::translate_error(&st.error);
        draw_clipped_text(
            surf,
            text,
            &err_tr,
            ix,
            pane.y + pane.h - lh - theme_ts::px(8, scale),
            iw,
            FontRole::UiBold,
            11.5,
            scale,
            pal.crimson_fg,
        );
    }

    // Bottom button strip
    let sy = hi - strip_h;
    surf.fill_rect(0, sy, wi, strip_h, pal.sidebar);
    surf.fill_rect(0, sy, wi, bdr, pal.hairline);
    let bh = theme_ts::px(30, scale);
    let by = sy + (strip_h - bh) / 2;

    if st.is_create {
        let lbl = crate::i18n::tr("Simple view");
        let bw = theme_ts::px(124, scale).max(theme_ts::measure_text(text, lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
        hits.mode_toggle_btn = Rect::new(pad, by, bw, bh);
        draw_pill_button(surf, text, hits.mode_toggle_btn, lbl, BtnKind::Secondary, hover(hits.mode_toggle_btn), true, scale, pal);
    } else if st.has_open_file {
        let lbl = crate::i18n::tr("Open unit file");
        let ow = theme_ts::px(122, scale).max(theme_ts::measure_text(text, lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
        hits.open_file_btn = Rect::new(pad, by, ow, bh);
        draw_pill_button(surf, text, hits.open_file_btn, lbl, BtnKind::Secondary, hover(hits.open_file_btn), true, scale, pal);
    }

    if st.editable {
        let ok_lbl = if st.is_create { crate::i18n::tr("Create Task") } else { crate::i18n::tr("Save") };
        let can_lbl = crate::i18n::tr("Cancel");
        let ok_w = theme_ts::px(106, scale).max(theme_ts::measure_text(text, ok_lbl, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(26, scale));
        let can_w = theme_ts::px(84, scale).max(theme_ts::measure_text(text, can_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
        hits.ok_btn = Rect::new(wi - pad - ok_w, by, ok_w, bh);
        hits.cancel_btn = Rect::new(hits.ok_btn.x - theme_ts::px(10, scale) - can_w, by, can_w, bh);
        draw_pill_button(surf, text, hits.cancel_btn, can_lbl, BtnKind::Secondary, hover(hits.cancel_btn), true, scale, pal);
        draw_pill_button(surf, text, hits.ok_btn, ok_lbl, BtnKind::Primary, hover(hits.ok_btn), true, scale, pal);
    } else {
        let cls_lbl = crate::i18n::tr("Close");
        let cls_w = theme_ts::px(84, scale).max(theme_ts::measure_text(text, cls_lbl, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(26, scale));
        hits.ok_btn = Rect::new(wi - pad - cls_w, by, cls_w, bh);
        draw_pill_button(surf, text, hits.ok_btn, cls_lbl, BtnKind::Primary, hover(hits.ok_btn), true, scale, pal);
    }

    hits
}

pub enum TaskDialogOutcome {
    Accepted(TaskSpec),
    OpenUnitFile,
    Cancelled,
}

#[allow(clippy::too_many_arguments)]
/// Clamp the History tab's first visible row so the last page stays full.
pub(crate) fn clamp_history_scroll(first: usize, total: usize, page: usize) -> usize {
    first.min(total.saturating_sub(page.max(1)))
}

/// Move the History tab's first visible row by `delta` rows (wheel / keys), clamped.
pub(crate) fn scroll_history(first: usize, delta: i32, total: usize, page: usize) -> usize {
    let moved = if delta < 0 {
        first.saturating_sub(delta.unsigned_abs() as usize)
    } else {
        first.saturating_add(delta as usize)
    };
    clamp_history_scroll(moved, total, page)
}

#[allow(clippy::too_many_arguments)]
pub fn show_task_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    scale: f32,
    pal: &TsPalette,
    mut st: TaskDialogState,
    task_opt: Option<&Task>,
    on_parent_expose: &mut dyn FnMut(),
) -> TaskDialogOutcome {
    let w = theme_ts::px(600, scale) as u32;
    let h = theme_ts::px(540, scale) as u32;
    let Ok((mwin, gc, depth)) = spawn_modal_window(conn, screen_num, parent, w, h, &st.title) else {
        return TaskDialogOutcome::Cancelled;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut hover_pt: Option<(i32, i32)> = None;

    let mut hits = render_task_dialog_into(&mut surf, text, &st, scale, pal, hover_pt);
    map_modal(conn, screen_num, mwin.window);
    let _ = surf.present(conn, mwin.window, gc, depth);
    let _ = conn.flush();

    let mut outcome = TaskDialogOutcome::Cancelled;
    let mut history_sb_drag: Option<(nfua_common_rs::scrollbar::VScrollbar, i32)> = None;

    loop {
        let Some(ev) = wait_dialog_event(conn) else {
            break;
        };
        {
            let mut dirty = false;
            match ev {
                Event::Expose(e) if e.window == mwin.window => {
                    let _ = surf.present(conn, mwin.window, gc, depth);
                    let _ = conn.flush();
                }
                Event::Expose(e) if e.window == parent => on_parent_expose(),
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(ev) => {
                    clip.handle_selection_clear(&ev);
                }
                Event::ClientMessage(cm) if is_wm_delete(&mwin, &cm) => break,
                Event::MotionNotify(m) if m.event == mwin.window => {
                    let pt = (m.event_x as i32, m.event_y as i32);
                    hover_pt = Some(pt);
                    if let Some((sb, grab)) = history_sb_drag {
                        let ns = sb.drag_scroll(pt.1, grab) as usize;
                        if ns != st.history_scroll {
                            st.history_scroll = ns;
                            dirty = true;
                        }
                    } else {
                        let on_text = if st.is_create && !st.advanced_mode {
                            hits.name_rect.contains(pt.0, pt.1)
                                || hits.cmd_rect.contains(pt.0, pt.1)
                                || hits.args_rect.contains(pt.0, pt.1)
                                || hits.time_rect.contains(pt.0, pt.1)
                                || hits.date_or_mday_rect.contains(pt.0, pt.1)
                        } else {
                            st.active_tab == 0
                                && st.editable
                                && (hits.name_rect.contains(pt.0, pt.1)
                                    || hits.desc_rect.contains(pt.0, pt.1))
                        };
                        let ckind = if on_text {
                            CursorKind::Text
                        } else {
                            CursorKind::Arrow
                        };
                        cursors.set(conn, mwin.window, ckind);
                        dirty = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == mwin.window && b.detail == 1 => {
                    if history_sb_drag.take().is_some() {
                        dirty = true;
                    }
                }
                Event::ButtonPress(b)
                    if b.event == mwin.window
                        && matches!(b.detail, 4 | 5)
                        && st.active_tab == 5
                        && hits.history_list.contains(b.event_x as i32, b.event_y as i32) =>
                {
                    if let Some(ref rows) = st.history {
                        let delta = if b.detail == 4 { -3 } else { 3 };
                        st.history_scroll = scroll_history(
                            st.history_scroll,
                            delta,
                            rows.len(),
                            hits.history_page,
                        );
                        dirty = true;
                    }
                }
                Event::ButtonPress(b) if b.event == mwin.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);

                    if st.active_tab == 5 {
                        if let Some((sb, (grab, jumped))) =
                            hits.history_sb.and_then(|sb| sb.on_press(mx, my).map(|r| (sb, r)))
                        {
                            history_sb_drag = Some((sb, grab));
                            if let Some(ns) = jumped {
                                st.history_scroll = ns as usize;
                            }
                            dirty = true;
                        }
                    }

                    if history_sb_drag.is_some() {
                        // Consumed by History tab scrollbar press/jump.
                    } else if st.is_create && hits.mode_toggle_btn.contains(mx, my) {
                        if !st.advanced_mode {
                            st.sync_quick_into_advanced();
                        }
                        st.advanced_mode = !st.advanced_mode;
                        st.error.clear();
                        dirty = true;
                    } else if st.is_create && !st.advanced_mode {
                        if hits.name_rect.contains(mx, my) {
                            st.create_focus = 0;
                            dirty = true;
                        } else if hits.cmd_rect.contains(mx, my) {
                            st.create_focus = 1;
                            dirty = true;
                        } else if hits.args_rect.contains(mx, my) {
                            st.create_focus = 2;
                            dirty = true;
                        } else if hits.time_rect.contains(mx, my) {
                            st.create_focus = 3;
                            dirty = true;
                        } else if hits.date_or_mday_rect.contains(mx, my) {
                            st.create_focus = 4;
                            dirty = true;
                        } else if hits.pers_rect.contains(mx, my) {
                            st.persistent = !st.persistent;
                            dirty = true;
                        } else if hits.ac_rect.contains(mx, my) {
                            st.ac_power = !st.ac_power;
                            dirty = true;
                        } else if hits.enabled_rect.contains(mx, my) {
                            st.enabled = !st.enabled;
                            dirty = true;
                        } else {
                            for (i, pr) in hits.preset_pills.iter().enumerate() {
                                if pr.contains(mx, my) {
                                    st.preset = i;
                                    if i == 0 && st.time_fld.value.trim().is_empty() {
                                        st.time_fld = TextField::new("00:00", false);
                                    }
                                    st.error.clear();
                                    dirty = true;
                                }
                            }
                            for &(delta, br) in &hits.time_step_btns {
                                if br.contains(mx, my) {
                                    let next = step_time_hhmm(&st.time_fld.value, delta);
                                    st.time_fld = TextField::new(next, false);
                                    st.error.clear();
                                    dirty = true;
                                }
                            }
                            if st.preset == 2 {
                                for (i, dr) in hits.week_pills.iter().enumerate() {
                                    if dr.contains(mx, my) {
                                        st.week_days[i] = !st.week_days[i];
                                        if !st.week_days.iter().any(|&v| v) {
                                            st.week_days[i] = true;
                                        }
                                        st.error.clear();
                                        dirty = true;
                                    }
                                }
                            } else if st.preset == 3 {
                                for (i, pr) in hits.login_delay_pills.iter().enumerate() {
                                    if pr.contains(mx, my) {
                                        st.login_delay_idx = i;
                                        dirty = true;
                                    }
                                }
                            } else if st.preset == 4 {
                                for (i, cr) in hits.custom_kind_pills.iter().enumerate() {
                                    if cr.contains(mx, my) {
                                        st.custom_kind = i;
                                        st.error.clear();
                                        dirty = true;
                                    }
                                }
                            }
                        }
                    } else {
                        for (i, tr) in hits.tabs.iter().enumerate() {
                            if tr.contains(mx, my) {
                                st.active_tab = i;
                                st.error.clear();
                                dirty = true;
                            }
                        }
                        if st.active_tab == 0 {
                            if hits.name_rect.contains(mx, my) {
                                st.focus_field = 0;
                                dirty = true;
                            } else if hits.desc_rect.contains(mx, my) {
                                st.focus_field = 1;
                                dirty = true;
                            } else if st.editable && hits.enabled_rect.contains(mx, my) {
                                st.enabled = !st.enabled;
                                dirty = true;
                            }
                        } else if st.active_tab == 1 {
                            for (i, rr) in hits.trig_rows.iter().enumerate() {
                                if rr.contains(mx, my) {
                                    st.selected_trigger = Some(i);
                                    dirty = true;
                                }
                            }
                            if st.editable && hits.trig_new.contains(mx, my) {
                                let mut sub_expose = || {
                                    let _ = surf.present(conn, mwin.window, gc, depth);
                                    let _ = conn.flush();
                                    on_parent_expose();
                                };
                                if let Some(t) = show_trigger_dialog(
                                    conn,
                                    screen_num,
                                    mwin.window,
                                    text,
                                    clip,
                                    scale,
                                    pal,
                                    None,
                                    true,
                                    &mut sub_expose,
                                ) {
                                    st.triggers.push(t);
                                    st.selected_trigger = Some(st.triggers.len() - 1);
                                    dirty = true;
                                }
                            } else if hits.trig_edit.contains(mx, my) {
                                if let Some(idx) = st.selected_trigger {
                                    let mut sub_expose = || {
                                        let _ = surf.present(conn, mwin.window, gc, depth);
                                        let _ = conn.flush();
                                        on_parent_expose();
                                    };
                                    if !st.readonly_triggers.is_empty() {
                                        if let Some((txt, raw)) = st.readonly_triggers.get(idx) {
                                            let where_msg = if task_opt
                                                .map(|t| t.has_op("change"))
                                                .unwrap_or(false)
                                            {
                                                crate::i18n::tr("Use Edit in the Inspector to change this schedule via a drop-in.")
                                            } else {
                                                crate::i18n::tr("This task is read-only here.")
                                            };
                                            let txt_tr = crate::i18n::translate_sched_text(txt);
                                            show_info_box(
                                                conn,
                                                screen_num,
                                                mwin.window,
                                                text,
                                                scale,
                                                pal,
                                                crate::i18n::tr("Task Scheduler"),
                                                &format!("{txt_tr}\n\n{raw}\n\n{where_msg}"),
                                                &mut sub_expose,
                                            );
                                        }
                                    } else if let Some(cur) = st.triggers.get(idx).cloned() {
                                        if let Some(updated) = show_trigger_dialog(
                                            conn,
                                            screen_num,
                                            mwin.window,
                                            text,
                                            clip,
                                            scale,
                                            pal,
                                            Some(&cur),
                                            st.editable,
                                            &mut sub_expose,
                                        ) {
                                            if st.editable {
                                                st.triggers[idx] = updated;
                                                dirty = true;
                                            }
                                        }
                                    }
                                }
                            } else if st.editable && hits.trig_del.contains(mx, my) {
                                if let Some(idx) = st.selected_trigger {
                                    if idx < st.triggers.len() {
                                        st.triggers.remove(idx);
                                        st.selected_trigger = None;
                                        dirty = true;
                                    }
                                }
                            }
                        } else if st.active_tab == 2 {
                            for (i, rr) in hits.act_rows.iter().enumerate() {
                                if rr.contains(mx, my) {
                                    st.selected_action = Some(i);
                                    dirty = true;
                                }
                            }
                            if st.editable && hits.act_new.contains(mx, my) {
                                let mut sub_expose = || {
                                    let _ = surf.present(conn, mwin.window, gc, depth);
                                    let _ = conn.flush();
                                    on_parent_expose();
                                };
                                if let Some(a) = show_action_dialog(
                                    conn,
                                    screen_num,
                                    mwin.window,
                                    text,
                                    clip,
                                    scale,
                                    pal,
                                    None,
                                    true,
                                    &mut sub_expose,
                                ) {
                                    st.actions.push(a);
                                    st.selected_action = Some(st.actions.len() - 1);
                                    dirty = true;
                                }
                            } else if hits.act_edit.contains(mx, my) {
                                if let Some(idx) = st.selected_action {
                                    if let Some(cur) = st.actions.get(idx).cloned() {
                                        let mut sub_expose = || {
                                            let _ = surf.present(conn, mwin.window, gc, depth);
                                            let _ = conn.flush();
                                            on_parent_expose();
                                        };
                                        if let Some(updated) = show_action_dialog(
                                            conn,
                                            screen_num,
                                            mwin.window,
                                            text,
                                            clip,
                                            scale,
                                            pal,
                                            Some(&cur),
                                            st.editable,
                                            &mut sub_expose,
                                        ) {
                                            if st.editable {
                                                st.actions[idx] = updated;
                                                dirty = true;
                                            }
                                        }
                                    }
                                }
                            } else if st.editable && hits.act_del.contains(mx, my) {
                                if let Some(idx) = st.selected_action {
                                    if idx < st.actions.len() {
                                        st.actions.remove(idx);
                                        st.selected_action = None;
                                        dirty = true;
                                    }
                                }
                            }
                        } else if st.active_tab == 3 && st.editable && hits.ac_rect.contains(mx, my)
                        {
                            st.ac_power = !st.ac_power;
                            dirty = true;
                        } else if st.active_tab == 4 && st.editable {
                            if hits.pers_rect.contains(mx, my) {
                                st.persistent = !st.persistent;
                                dirty = true;
                            } else if hits.rnd_chk.contains(mx, my) {
                                st.rnd_on = !st.rnd_on;
                                dirty = true;
                            } else if hits.rnd_combo.contains(mx, my) {
                                st.rnd_idx = (st.rnd_idx + 1) % DELAYS.len();
                                dirty = true;
                            } else if hits.to_chk.contains(mx, my) {
                                st.to_on = !st.to_on;
                                dirty = true;
                            } else if hits.to_combo.contains(mx, my) {
                                st.to_idx = (st.to_idx + 1) % SPANS.len();
                                dirty = true;
                            }
                        }
                    }

                    // Footer buttons
                    if st.has_open_file && hits.open_file_btn.contains(mx, my) {
                        outcome = TaskDialogOutcome::OpenUnitFile;
                        break;
                    }
                    if hits.cancel_btn.contains(mx, my) {
                        outcome = TaskDialogOutcome::Cancelled;
                        break;
                    }
                    if hits.ok_btn.contains(mx, my) {
                        if !st.editable {
                            outcome = TaskDialogOutcome::Cancelled;
                            break;
                        }
                        let sp = st.to_spec();
                        match units::check_spec(&sp) {
                            Ok(()) => {
                                outcome = TaskDialogOutcome::Accepted(sp);
                                break;
                            }
                            Err(e) => {
                                st.error = e;
                                dirty = true;
                            }
                        }
                    }
                }
                Event::KeyPress(k) if k.event == mwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break;
                    }
                    if st.is_create && !st.advanced_mode {
                        if ks == XK_TAB {
                            let max_f = if st.preset == 4 && st.custom_kind <= 1 {
                                5
                            } else if st.preset == 3 || (st.preset == 4 && st.custom_kind == 2) {
                                3
                            } else {
                                4
                            };
                            st.create_focus = (st.create_focus + 1) % max_f;
                            dirty = true;
                        } else if matches!(ks, XK_RETURN | XK_KP_ENTER) && ctrl {
                            let sp = st.to_spec();
                            match units::check_spec(&sp) {
                                Ok(()) => {
                                    outcome = TaskDialogOutcome::Accepted(sp);
                                    break;
                                }
                                Err(e) => {
                                    st.error = e;
                                    dirty = true;
                                }
                            }
                        } else {
                            let fld = match st.create_focus {
                                0 => &mut st.name,
                                1 => &mut st.cmd_fld,
                                2 => &mut st.args_fld,
                                3 => &mut st.time_fld,
                                _ => {
                                    if st.custom_kind == 0 {
                                        &mut st.date_fld
                                    } else {
                                        &mut st.month_day_fld
                                    }
                                }
                            };
                            if fld.handle_key(ks, ctrl, clip, conn, mwin.window) {
                                st.error.clear();
                                dirty = true;
                            }
                        }
                    } else if ks == XK_TAB && st.active_tab == 0 {
                        st.focus_field = 1 - st.focus_field;
                        dirty = true;
                    } else if st.active_tab == 0 && st.editable {
                        let fld = if st.focus_field == 0 {
                            &mut st.name
                        } else {
                            &mut st.desc
                        };
                        if fld.handle_key(ks, ctrl, clip, conn, mwin.window) {
                            st.error.clear();
                            dirty = true;
                        }
                    } else if matches!(ks, XK_RETURN | XK_KP_ENTER) && !st.editable {
                        break;
                    }
                }
                _ => {}
            }
            if dirty {
                hits = render_task_dialog_into(&mut surf, text, &st, scale, pal, hover_pt);
                let _ = surf.present(conn, mwin.window, gc, depth);
                let _ = conn.flush();
            }
        }
    }

    cursors.release(conn);
    surf.release(conn);
    close_modal(conn, mwin.window, parent);
    let _ = conn.flush();
    on_parent_expose();
    outcome
}

// ---------------------------------------------------------------------------
// 3. New / Edit Trigger Dialog
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_trigger_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    scale: f32,
    pal: &TsPalette,
    existing: Option<&TriggerSpec>,
    editable: bool,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<TriggerSpec> {
    let init = existing.cloned().unwrap_or_default();
    let title = if existing.is_some() {
        crate::i18n::tr("Edit Trigger")
    } else {
        crate::i18n::tr("New Trigger")
    };
    let w = theme_ts::px(600, scale) as u32;
    let h = theme_ts::px(500, scale) as u32;
    let Ok((mwin, gc, depth)) = spawn_modal_window(conn, screen_num, parent, w, h, title) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut begin_idx: usize = match init.kind.as_str() {
        "logon" => 1,
        "boot" => 2,
        _ => 0,
    };
    let mut sched_kind: usize = match init.kind.as_str() {
        "once" => 0,
        "daily" => 1,
        "weekly" => 2,
        "monthly" => 3,
        _ => 1,
    };
    let (ty, tm, td) = sched::today_ymd();
    let mut date_fld = TextField::new(
        init.date
            .clone()
            .unwrap_or_else(|| format!("{ty:04}-{tm:02}-{td:02}")),
        false,
    );
    let mut time_fld = TextField::new(
        init.time.clone().unwrap_or_else(|| "03:00".to_string()),
        false,
    );
    let mut focus_time = true;
    let mut days = [false; 7];
    for d in &init.days {
        if *d < 7 {
            days[*d] = true;
        }
    }
    let mut months = [false; 12];
    for m in &init.months {
        if (1..=12).contains(m) {
            months[(*m - 1) as usize] = true;
        }
    }
    let mut mdays = [false; 32];
    for d in &init.monthdays {
        if (1..=31).contains(d) {
            mdays[(*d - 1) as usize] = true;
        }
    }
    if init.last_day {
        mdays[31] = true;
    }
    let mut delay_on = init.delay.unwrap_or(0.0) > 0.0;
    let mut delay_idx = DELAYS
        .iter()
        .position(|(v, _)| (*v - init.delay.unwrap_or(0.0)).abs() < 1.0)
        .unwrap_or(0);
    let mut repeat_on = init.repeat.unwrap_or(0.0) > 0.0;
    let mut repeat_idx = SPANS
        .iter()
        .position(|(v, _)| (*v - init.repeat.unwrap_or(3600.0)).abs() < 1.0)
        .unwrap_or(4);
    let mut error = String::new();

    #[allow(clippy::too_many_arguments)]
    let build_trigger = |begin_idx: usize,
                         sched_kind: usize,
                         date_fld: &TextField,
                         time_fld: &TextField,
                         days: &[bool; 7],
                         months: &[bool; 12],
                         mdays: &[bool; 32],
                         delay_on: bool,
                         delay_idx: usize,
                         repeat_on: bool,
                         repeat_idx: usize|
     -> TriggerSpec {
        let mut t = TriggerSpec {
            kind: match begin_idx {
                1 => "logon".to_string(),
                2 => "boot".to_string(),
                _ => match sched_kind {
                    0 => "once",
                    1 => "daily",
                    2 => "weekly",
                    _ => "monthly",
                }
                .to_string(),
            },
            time: if begin_idx == 0 {
                Some(time_fld.value.trim().to_string())
            } else {
                None
            },
            days: if begin_idx == 0 && sched_kind == 2 {
                (0..7).filter(|&i| days[i]).collect()
            } else {
                Vec::new()
            },
            months: if begin_idx == 0 && sched_kind == 3 {
                (0..12)
                    .filter(|&i| months[i])
                    .map(|i| (i + 1) as u32)
                    .collect()
            } else {
                Vec::new()
            },
            monthdays: if begin_idx == 0 && sched_kind == 3 {
                (0..31)
                    .filter(|&i| mdays[i])
                    .map(|i| (i + 1) as u32)
                    .collect()
            } else {
                Vec::new()
            },
            last_day: begin_idx == 0 && sched_kind == 3 && mdays[31],
            date: if begin_idx == 0 && sched_kind == 0 {
                Some(date_fld.value.trim().to_string())
            } else {
                None
            },
            delay: if begin_idx != 0 && delay_on {
                DELAYS.get(delay_idx).map(|(v, _)| *v)
            } else {
                None
            },
            repeat: if repeat_on {
                SPANS.get(repeat_idx).map(|(v, _)| *v)
            } else {
                None
            },
        };
        if begin_idx != 0 && t.delay.is_none() {
            t.delay = Some(0.0);
        }
        t
    };

    #[derive(Default)]
    struct TrigHits {
        begin_combo: Rect,
        radios: [Rect; 4],
        date_r: Rect,
        time_r: Rect,
        days_r: [Rect; 7],
        months_r: [Rect; 12],
        mdays_r: [Rect; 32],
        delay_chk: Rect,
        delay_combo: Rect,
        rep_chk: Rect,
        rep_combo: Rect,
        ok_r: Rect,
        cancel_r: Rect,
    }

    #[allow(clippy::too_many_arguments)]
    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 begin_idx: usize,
                 sched_kind: usize,
                 date_fld: &TextField,
                 time_fld: &TextField,
                 focus_time: bool,
                 days: &[bool; 7],
                 months: &[bool; 12],
                 mdays: &[bool; 32],
                 delay_on: bool,
                 delay_idx: usize,
                 repeat_on: bool,
                 repeat_idx: usize,
                 error: &str|
     -> TrigHits {
        let mut hts = TrigHits::default();
        let wi = surf.width() as i32;
        let hi = surf.height() as i32;
        let pad = theme_ts::px(14, scale);
        let lh = theme_ts::text_line_h(text, FontRole::UiRegular, UI_LPX, scale);
        let fh = theme_ts::px(26, scale);
        let csz = theme_ts::px(14, scale);
        let strip_h = theme_ts::px(52, scale);

        surf.clear(pal.canvas);
        let mut y = pad;

        let begin_lbl = crate::i18n::tr("Begin the task:");
        theme_ts::draw_text_top(
            surf,
            text,
            begin_lbl,
            pad,
            y + (fh - lh) / 2,
            FontRole::UiBold,
            11.5,
            scale,
            pal.text,
        );
        let blw = theme_ts::measure_text(text, begin_lbl, FontRole::UiBold, 11.5, scale)
            + theme_ts::px(12, scale);
        let bx = pad + theme_ts::px(100, scale).max(blw);
        hts.begin_combo = Rect::new(bx, y, wi - bx - pad, fh);
        let blbl = crate::i18n::tr(["On a schedule", "At login", "At startup"][begin_idx]);
        draw_combo(surf, text, hts.begin_combo, blbl, editable, false, scale, pal);
        y += fh + theme_ts::px(12, scale);

        let set_h = theme_ts::px(270, scale);
        draw_card_box(surf, text, Rect::new(pad, y, wi - pad * 2, set_h), crate::i18n::tr("Schedule"), scale, pal);
        let sx = pad + theme_ts::px(12, scale);
        let sy0 = y + theme_ts::px(28, scale);

        if begin_idx == 0 {
            let rnames = [
                crate::i18n::tr("One time"),
                crate::i18n::tr("Daily"),
                crate::i18n::tr("Weekly"),
                crate::i18n::tr("Monthly"),
            ];
            let max_rw = rnames
                .iter()
                .map(|rn| theme_ts::measure_text(text, rn, FontRole::UiRegular, UI_LPX, scale) + csz + theme_ts::px(18, scale))
                .max()
                .unwrap_or(0)
                .max(theme_ts::px(90, scale));
            for (i, &rn) in rnames.iter().enumerate() {
                let ry = sy0 + i as i32 * theme_ts::px(24, scale);
                theme_ts::draw_radio(surf, sx, ry + (lh - csz) / 2, csz, sched_kind == i, editable, pal);
                theme_ts::draw_text_top(surf, text, rn, sx + csz + theme_ts::px(7, scale), ry, FontRole::UiRegular, UI_LPX, scale, pal.text);
                hts.radios[i] = Rect::new(sx, ry, max_rw, theme_ts::px(22, scale));
            }

            let rx = sx + max_rw + theme_ts::px(10, scale);
            let start_lbl = crate::i18n::tr("Start:");
            theme_ts::draw_text_top(surf, text, start_lbl, rx, sy0 + (fh - lh) / 2, FontRole::UiRegular, UI_LPX, scale, pal.text_dim);
            let slw = theme_ts::measure_text(text, start_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(10, scale);
            let mut fx = rx + theme_ts::px(42, scale).max(slw);
            if sched_kind == 0 {
                hts.date_r = Rect::new(fx, sy0, theme_ts::px(96, scale), fh);
                draw_text_field(surf, text, hts.date_r, date_fld, !focus_time, editable, scale, pal);
                fx += theme_ts::px(104, scale);
            }
            hts.time_r = Rect::new(fx, sy0, theme_ts::px(68, scale), fh);
            draw_text_field(surf, text, hts.time_r, time_fld, focus_time, editable, scale, pal);

            let right_avail = (wi - pad - theme_ts::px(10, scale) - rx).max(theme_ts::px(160, scale));
            let mut cy = sy0 + fh + theme_ts::px(10, scale);
            if sched_kind == 1 {
                theme_ts::draw_text_top(surf, text, crate::i18n::tr("Repeats every day."), rx, cy, FontRole::UiRegular, UI_LPX, scale, pal.text_dim);
            } else if sched_kind == 2 {
                let cw = right_avail / 4;
                for i in 0..7 {
                    let gx = rx + (i as i32 % 4) * cw;
                    let gy = cy + (i as i32 / 4) * theme_ts::px(24, scale);
                    theme_ts::draw_checkbox(surf, gx, gy + (lh - csz) / 2, csz, days[i], editable, pal);
                    draw_clipped_text(surf, text, crate::i18n::day_name(i), gx + csz + theme_ts::px(6, scale), gy, cw - csz - theme_ts::px(10, scale), FontRole::UiRegular, UI_LPX, scale, pal.text);
                    hts.days_r[i] = Rect::new(gx, gy, cw - 4, theme_ts::px(22, scale));
                }
            } else if sched_kind == 3 {
                theme_ts::draw_text_top(surf, text, crate::i18n::tr("Months (none = every month):"), rx, cy, FontRole::UiRegular, 11.0, scale, pal.text_dim);
                cy += lh + theme_ts::px(4, scale);
                let cw = right_avail / 4;
                for i in 0..12 {
                    let gx = rx + (i as i32 % 4) * cw;
                    let gy = cy + (i as i32 / 4) * theme_ts::px(19, scale);
                    theme_ts::draw_checkbox(surf, gx, gy + (lh - csz) / 2, csz, months[i], editable, pal);
                    draw_clipped_text(surf, text, crate::i18n::month_name(i), gx + csz + theme_ts::px(5, scale), gy, cw - csz - theme_ts::px(9, scale), FontRole::UiRegular, 11.0, scale, pal.text);
                    hts.months_r[i] = Rect::new(gx, gy, cw - 4, theme_ts::px(18, scale));
                }
                cy += 3 * theme_ts::px(19, scale) + theme_ts::px(6, scale);
                theme_ts::draw_text_top(surf, text, crate::i18n::tr("Days:"), rx, cy, FontRole::UiRegular, 11.0, scale, pal.text_dim);
                cy += lh + theme_ts::px(3, scale);
                let dw = right_avail / 8;
                for i in 0..32 {
                    let gx = rx + (i as i32 % 8) * dw;
                    let gy = cy + (i as i32 / 8) * theme_ts::px(19, scale);
                    theme_ts::draw_checkbox(surf, gx, gy + (lh - csz) / 2, csz, mdays[i], editable, pal);
                    let lbl = if i < 31 { format!("{}", i + 1) } else { crate::i18n::tr("Last").to_string() };
                    theme_ts::draw_text_top(surf, text, &lbl, gx + csz + theme_ts::px(4, scale), gy, FontRole::UiRegular, 10.5, scale, pal.text);
                    hts.mdays_r[i] = Rect::new(gx, gy, dw - 2, theme_ts::px(18, scale));
                }
            }
        } else {
            let note_str = if begin_idx == 1 {
                crate::i18n::tr("Runs when your user systemd manager starts at login.")
            } else {
                crate::i18n::tr("Runs at your first login after system boot.")
            };
            theme_ts::draw_text_top(surf, text, note_str, sx, sy0, FontRole::UiRegular, UI_LPX, scale, pal.text_dim);
        }

        y += set_h + theme_ts::px(10, scale);

        let adv_h = theme_ts::px(94, scale);
        draw_card_box(surf, text, Rect::new(pad, y, wi - pad * 2, adv_h), crate::i18n::tr("Advanced"), scale, pal);
        let ay0 = y + theme_ts::px(28, scale);
        let delay_en = editable && begin_idx != 0;
        let lbl_delay = crate::i18n::tr("Delay task for:");
        let lbl_rep = crate::i18n::tr("Repeat every:");
        let adv_lw = theme_ts::measure_text(text, lbl_delay, FontRole::UiRegular, UI_LPX, scale)
            .max(theme_ts::measure_text(text, lbl_rep, FontRole::UiRegular, UI_LPX, scale))
            + csz
            + theme_ts::px(16, scale);
        let col2 = sx + theme_ts::px(150, scale).max(adv_lw);
        let cw2 = theme_ts::px(160, scale).min(wi - pad * 2 - (col2 - pad));

        theme_ts::draw_checkbox(surf, sx, ay0 + (fh - csz) / 2, csz, delay_on, delay_en, pal);
        theme_ts::draw_text_top(
            surf,
            text,
            lbl_delay,
            sx + csz + theme_ts::px(7, scale),
            ay0 + (fh - lh) / 2,
            FontRole::UiRegular,
            UI_LPX,
            scale,
            if delay_en { pal.text } else { pal.text_muted },
        );
        hts.delay_chk = Rect::new(sx, ay0, col2 - sx - 4, fh);
        hts.delay_combo = Rect::new(col2, ay0, cw2, fh);
        draw_combo(surf, text, hts.delay_combo, crate::i18n::tr(DELAYS[delay_idx].1), delay_en, false, scale, pal);

        let ay1 = ay0 + fh + theme_ts::px(6, scale);
        theme_ts::draw_checkbox(surf, sx, ay1 + (fh - csz) / 2, csz, repeat_on, editable, pal);
        theme_ts::draw_text_top(
            surf,
            text,
            lbl_rep,
            sx + csz + theme_ts::px(7, scale),
            ay1 + (fh - lh) / 2,
            FontRole::UiRegular,
            UI_LPX,
            scale,
            if editable { pal.text } else { pal.text_muted },
        );
        hts.rep_chk = Rect::new(sx, ay1, col2 - sx - 4, fh);
        hts.rep_combo = Rect::new(col2, ay1, cw2, fh);
        draw_combo(surf, text, hts.rep_combo, crate::i18n::tr(SPANS[repeat_idx].1), editable, false, scale, pal);

        if !error.is_empty() {
            let err_tr = crate::i18n::translate_error(error);
            draw_clipped_text(surf, text, &err_tr, pad, hi - strip_h - lh - theme_ts::px(6, scale), wi - pad * 2, FontRole::UiBold, 11.5, scale, pal.crimson_fg);
        }

        let sy = hi - strip_h;
        surf.fill_rect(0, sy, wi, strip_h, pal.sidebar);
        surf.fill_rect(0, sy, wi, theme_ts::px(1, scale).max(1), pal.hairline);
        let ok_lbl = crate::i18n::tr("OK");
        let can_lbl = crate::i18n::tr("Cancel");
        let can_w = theme_ts::px(84, scale).max(theme_ts::measure_text(text, can_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
        let ok_w = theme_ts::px(84, scale).max(theme_ts::measure_text(text, ok_lbl, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(24, scale));
        let bh = theme_ts::px(30, scale);
        let by = sy + (strip_h - bh) / 2;
        hts.cancel_r = Rect::new(wi - pad - can_w, by, can_w, bh);
        hts.ok_r = Rect::new(hts.cancel_r.x - theme_ts::px(10, scale) - ok_w, by, ok_w, bh);
        draw_button(surf, text, hts.ok_r, ok_lbl, editable, false, editable, scale, pal);
        draw_button(surf, text, hts.cancel_r, can_lbl, false, false, true, scale, pal);
        hts
    };

    let mut hts = paint(
        &mut surf,
        text,
        begin_idx,
        sched_kind,
        &date_fld,
        &time_fld,
        focus_time,
        &days,
        &months,
        &mdays,
        delay_on,
        delay_idx,
        repeat_on,
        repeat_idx,
        &error,
    );
    map_modal(conn, screen_num, mwin.window);
    let _ = surf.present(conn, mwin.window, gc, depth);
    let _ = conn.flush();

    let mut result = None;
    loop {
        let Some(ev) = wait_dialog_event(conn) else {
            break;
        };
        {
            let mut dirty = false;
            match ev {
                Event::Expose(e) if e.window == mwin.window => {
                    let _ = surf.present(conn, mwin.window, gc, depth);
                    let _ = conn.flush();
                }
                Event::Expose(e) if e.window == parent => on_parent_expose(),
                Event::ClientMessage(cm) if is_wm_delete(&mwin, &cm) => break,
                Event::ButtonPress(b) if b.event == mwin.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if hts.cancel_r.contains(mx, my) {
                        break;
                    }
                    if editable && hts.ok_r.contains(mx, my) {
                        let cand = build_trigger(
                            begin_idx,
                            sched_kind,
                            &date_fld,
                            &time_fld,
                            &days,
                            &months,
                            &mdays,
                            delay_on,
                            delay_idx,
                            repeat_on,
                            repeat_idx,
                        );
                        let dummy = TaskSpec {
                            name: "x".to_string(),
                            triggers: vec![cand.clone()],
                            actions: vec![ActionSpec {
                                program: "/bin/true".to_string(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        };
                        match units::check_spec(&dummy) {
                            Ok(()) => {
                                result = Some(cand);
                                break;
                            }
                            Err(e) => {
                                error = e;
                                dirty = true;
                            }
                        }
                    } else if editable {
                        if hts.begin_combo.contains(mx, my) {
                            begin_idx = (begin_idx + 1) % 3;
                            dirty = true;
                        } else if begin_idx == 0 {
                            for (i, r) in hts.radios.iter().enumerate() {
                                if r.contains(mx, my) {
                                    sched_kind = i;
                                    dirty = true;
                                }
                            }
                            if sched_kind == 0 && hts.date_r.contains(mx, my) {
                                focus_time = false;
                                dirty = true;
                            }
                            if hts.time_r.contains(mx, my) {
                                focus_time = true;
                                dirty = true;
                            }
                            if sched_kind == 2 {
                                for (i, r) in hts.days_r.iter().enumerate() {
                                    if r.contains(mx, my) {
                                        days[i] = !days[i];
                                        dirty = true;
                                    }
                                }
                            }
                            if sched_kind == 3 {
                                for (i, r) in hts.months_r.iter().enumerate() {
                                    if r.contains(mx, my) {
                                        months[i] = !months[i];
                                        dirty = true;
                                    }
                                }
                                for (i, r) in hts.mdays_r.iter().enumerate() {
                                    if r.contains(mx, my) {
                                        mdays[i] = !mdays[i];
                                        dirty = true;
                                    }
                                }
                            }
                        }
                        if begin_idx != 0 && hts.delay_chk.contains(mx, my) {
                            delay_on = !delay_on;
                            dirty = true;
                        } else if begin_idx != 0 && hts.delay_combo.contains(mx, my) {
                            delay_idx = (delay_idx + 1) % DELAYS.len();
                            dirty = true;
                        } else if hts.rep_chk.contains(mx, my) {
                            repeat_on = !repeat_on;
                            dirty = true;
                        } else if hts.rep_combo.contains(mx, my) {
                            repeat_idx = (repeat_idx + 1) % SPANS.len();
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(k) if k.event == mwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break;
                    }
                    if editable && begin_idx == 0 {
                        let fld = if !focus_time && sched_kind == 0 {
                            &mut date_fld
                        } else {
                            &mut time_fld
                        };
                        if fld.handle_key(ks, ctrl, clip, conn, mwin.window) {
                            error.clear();
                            dirty = true;
                        }
                    }
                }
                _ => {}
            }
            if dirty {
                hts = paint(
                    &mut surf,
                    text,
                    begin_idx,
                    sched_kind,
                    &date_fld,
                    &time_fld,
                    focus_time,
                    &days,
                    &months,
                    &mdays,
                    delay_on,
                    delay_idx,
                    repeat_on,
                    repeat_idx,
                    &error,
                );
                let _ = surf.present(conn, mwin.window, gc, depth);
                let _ = conn.flush();
            }
        }
    }

    surf.release(conn);
    close_modal(conn, mwin.window, parent);
    let _ = conn.flush();
    on_parent_expose();
    result
}


// ---------------------------------------------------------------------------
// 4. New / Edit Action Dialog
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_action_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    scale: f32,
    pal: &TsPalette,
    existing: Option<&ActionSpec>,
    editable: bool,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<ActionSpec> {
    let init = existing.cloned().unwrap_or_default();
    let title = if existing.is_some() {
        crate::i18n::tr("Edit Action")
    } else {
        crate::i18n::tr("New Action")
    };
    let w = theme_ts::px(480, scale) as u32;
    let h = theme_ts::px(310, scale) as u32;
    let Ok((mwin, gc, depth)) = spawn_modal_window(conn, screen_num, parent, w, h, title) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut prog = TextField::new(init.program, false);
    let mut args = TextField::new(init.arguments, false);
    let mut start_in = TextField::new(init.start_in, false);
    let mut focus = 0usize;
    let mut error = String::new();

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 prog: &TextField,
                 args: &TextField,
                 start_in: &TextField,
                 focus: usize,
                 error: &str|
     -> (Rect, Rect, Rect, Rect, Rect, Rect) {
        let wi = surf.width() as i32;
        let hi = surf.height() as i32;
        let pad = theme_ts::px(16, scale);
        let lh = theme_ts::text_line_h(text, FontRole::UiRegular, UI_LPX, scale);
        let fh = theme_ts::px(30, scale);
        let strip_h = theme_ts::px(52, scale);
        let iw = wi - pad * 2;
        let browse_lbl = crate::i18n::tr("Browse...");
        let browse_w = theme_ts::px(86, scale)
            .max(theme_ts::measure_text(text, browse_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(22, scale));
        let browse_gap = theme_ts::px(8, scale);
        surf.clear(pal.canvas);

        let mut y = pad;
        theme_ts::draw_text_top(surf, text, crate::i18n::tr("Program / script"), pad, y, FontRole::UiBold, 11.5, scale, pal.text);
        y += lh + theme_ts::px(5, scale);
        let r_prog = Rect::new(pad, y, (iw - browse_w - browse_gap).max(theme_ts::px(120, scale)), fh);
        let r_browse = Rect::new(r_prog.x + r_prog.w + browse_gap, y, browse_w, fh);
        draw_text_field_ph(surf, text, r_prog, prog, crate::i18n::tr("/usr/bin/my-script.sh"), focus == 0, editable, scale, pal);
        draw_button(surf, text, r_browse, browse_lbl, false, false, editable, scale, pal);
        y += fh + theme_ts::px(12, scale);

        theme_ts::draw_text_top(surf, text, crate::i18n::tr("Arguments (optional)"), pad, y, FontRole::UiBold, 11.5, scale, pal.text_dim);
        y += lh + theme_ts::px(5, scale);
        let r_args = Rect::new(pad, y, iw, fh);
        draw_text_field(surf, text, r_args, args, focus == 1, editable, scale, pal);
        y += fh + theme_ts::px(12, scale);

        theme_ts::draw_text_top(surf, text, crate::i18n::tr("Working directory (optional)"), pad, y, FontRole::UiBold, 11.5, scale, pal.text_dim);
        y += lh + theme_ts::px(5, scale);
        let r_sin = Rect::new(pad, y, iw, fh);
        draw_text_field(surf, text, r_sin, start_in, focus == 2, editable, scale, pal);

        if !error.is_empty() {
            let err_tr = crate::i18n::translate_error(error);
            draw_clipped_text(surf, text, &err_tr, pad, hi - strip_h - lh - theme_ts::px(6, scale), iw, FontRole::UiBold, 11.5, scale, pal.crimson_fg);
        }

        let bsy = hi - strip_h;
        surf.fill_rect(0, bsy, wi, strip_h, pal.sidebar);
        surf.fill_rect(0, bsy, wi, theme_ts::px(1, scale).max(1), pal.hairline);
        let ok_lbl = crate::i18n::tr("OK");
        let can_lbl = crate::i18n::tr("Cancel");
        let can_w = theme_ts::px(84, scale).max(theme_ts::measure_text(text, can_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
        let ok_w = theme_ts::px(84, scale).max(theme_ts::measure_text(text, ok_lbl, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(24, scale));
        let bh = theme_ts::px(30, scale);
        let by = bsy + (strip_h - bh) / 2;
        let cancel_r = Rect::new(wi - pad - can_w, by, can_w, bh);
        let ok_r = Rect::new(cancel_r.x - theme_ts::px(10, scale) - ok_w, by, ok_w, bh);
        draw_button(surf, text, ok_r, ok_lbl, editable, false, editable, scale, pal);
        draw_button(surf, text, cancel_r, can_lbl, false, false, true, scale, pal);
        (r_prog, r_browse, r_args, r_sin, ok_r, cancel_r)
    };

    let (mut r_prog, mut r_browse, mut r_args, mut r_sin, mut ok_r, mut cancel_r) =
        paint(&mut surf, text, &prog, &args, &start_in, focus, &error);
    map_modal(conn, screen_num, mwin.window);
    let _ = surf.present(conn, mwin.window, gc, depth);
    let _ = conn.flush();

    let mut result = None;
    loop {
        let Some(ev) = wait_dialog_event(conn) else {
            break;
        };
        {
            let mut dirty = false;
            match ev {
                Event::Expose(e) if e.window == mwin.window => {
                    let _ = surf.present(conn, mwin.window, gc, depth);
                    let _ = conn.flush();
                }
                Event::Expose(e) if e.window == parent => on_parent_expose(),
                Event::ClientMessage(cm) if is_wm_delete(&mwin, &cm) => break,
                Event::ButtonPress(b) if b.event == mwin.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if cancel_r.contains(mx, my) {
                        break;
                    }
                    if editable && ok_r.contains(mx, my) {
                        let act = ActionSpec {
                            program: prog.value.trim().to_string(),
                            arguments: args.value.trim().to_string(),
                            start_in: start_in.value.trim().to_string(),
                        };
                        match units::exec_line(&act)
                            .and_then(|_| units::validate_start_in(&act.start_in).map(|_| ()))
                        {
                            Ok(()) => {
                                result = Some(act);
                                break;
                            }
                            Err(e) => {
                                error = e;
                                dirty = true;
                            }
                        }
                    } else if editable && r_browse.contains(mx, my) {
                        let mut repaint_modal = || {
                            let _ = surf.present(conn, mwin.window, gc, depth);
                            let _ = conn.flush();
                            on_parent_expose();
                        };
                        if let Some(chosen) = pick_program_file(
                            conn,
                            screen_num,
                            mwin.window,
                            text,
                            clip,
                            scale,
                            pal,
                            &prog.value,
                            &mut repaint_modal,
                        ) {
                            prog.value = chosen;
                            prog.cursor = prog.value.len();
                            error.clear();
                            focus = 0;
                        }
                        dirty = true;
                    } else if r_prog.contains(mx, my) {
                        focus = 0;
                        dirty = true;
                    } else if r_args.contains(mx, my) {
                        focus = 1;
                        dirty = true;
                    } else if r_sin.contains(mx, my) {
                        focus = 2;
                        dirty = true;
                    }
                }
                Event::KeyPress(k) if k.event == mwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break;
                    }
                    if ks == XK_TAB {
                        focus = (focus + 1) % 3;
                        dirty = true;
                    } else if editable {
                        let fld = match focus {
                            0 => &mut prog,
                            1 => &mut args,
                            _ => &mut start_in,
                        };
                        if fld.handle_key(ks, ctrl, clip, conn, mwin.window) {
                            error.clear();
                            dirty = true;
                        }
                    }
                }
                _ => {}
            }
            if dirty {
                (r_prog, r_browse, r_args, r_sin, ok_r, cancel_r) =
                    paint(&mut surf, text, &prog, &args, &start_in, focus, &error);
                let _ = surf.present(conn, mwin.window, gc, depth);
                let _ = conn.flush();
            }
        }
    }

    surf.release(conn);
    close_modal(conn, mwin.window, parent);
    let _ = conn.flush();
    on_parent_expose();
    result
}


// ---------------------------------------------------------------------------
// 5. Guided Task Wizard (`show_basic_wizard`)
// ---------------------------------------------------------------------------

pub struct WizardResult {
    pub spec: TaskSpec,
    pub open_props: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn show_basic_wizard(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    scale: f32,
    pal: &TsPalette,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<WizardResult> {
    let w = theme_ts::px(640, scale) as u32;
    let h = theme_ts::px(460, scale) as u32;
    let Ok((mwin, gc, depth)) = spawn_modal_window(
        conn,
        screen_num,
        parent,
        w,
        h,
        crate::i18n::tr("Create Basic Task Wizard"),
    ) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut page = 0usize;
    let mut name = TextField::new("", false);
    let mut desc = TextField::new("", true);
    let mut trig_kind = 0usize;
    let (ty, tm, td) = sched::today_ymd();
    let mut date_fld = TextField::new(format!("{ty:04}-{tm:02}-{td:02}"), false);
    let mut time_fld = TextField::new("03:00", false);
    let mut days = [false; 7];
    days[0] = true;
    let mut prog = TextField::new("", false);
    let mut args = TextField::new("", false);
    let mut start_in = TextField::new("", false);
    let mut open_props = false;
    let mut focus = 0usize;
    let mut error = String::new();

    let kind_names = ["daily", "weekly", "monthly", "once", "boot", "logon"];
    #[allow(clippy::too_many_arguments)]
    let build_spec = |name: &TextField,
                      desc: &TextField,
                      trig_kind: usize,
                      date_fld: &TextField,
                      time_fld: &TextField,
                      days: &[bool; 7],
                      prog: &TextField,
                      args: &TextField,
                      start_in: &TextField|
     -> TaskSpec {
        let k = kind_names[trig_kind];
        let trig = if k == "boot" || k == "logon" {
            TriggerSpec {
                kind: k.to_string(),
                time: None,
                delay: Some(0.0),
                ..Default::default()
            }
        } else {
            TriggerSpec {
                kind: k.to_string(),
                time: Some(time_fld.value.trim().to_string()),
                date: if k == "once" {
                    Some(date_fld.value.trim().to_string())
                } else {
                    None
                },
                days: if k == "weekly" {
                    (0..7).filter(|&i| days[i]).collect()
                } else {
                    Vec::new()
                },
                monthdays: if k == "monthly" { vec![1] } else { Vec::new() },
                ..Default::default()
            }
        };
        TaskSpec {
            name: name.value.trim().to_string(),
            description: desc.value.trim().to_string(),
            author: units::current_user_name(),
            created: None,
            triggers: vec![trig],
            actions: vec![ActionSpec {
                program: prog.value.trim().to_string(),
                arguments: args.value.trim().to_string(),
                start_in: start_in.value.trim().to_string(),
            }],
            settings: TaskSettings::default(),
            enabled: true,
        }
    };

    #[derive(Default)]
    struct WizHits {
        f0: Rect,
        f1: Rect,
        f2: Rect,
        browse_r: Rect,
        radios: [Rect; 6],
        days_r: [Rect; 7],
        open_chk: Rect,
        back_r: Rect,
        next_r: Rect,
        cancel_r: Rect,
    }

    #[allow(clippy::too_many_arguments)]
    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 page: usize,
                 name: &TextField,
                 desc: &TextField,
                 trig_kind: usize,
                 date_fld: &TextField,
                 time_fld: &TextField,
                 days: &[bool; 7],
                 prog: &TextField,
                 args: &TextField,
                 start_in: &TextField,
                 open_props: bool,
                 focus: usize,
                 error: &str|
     -> WizHits {
        let mut hts = WizHits::default();
        let wi = surf.width() as i32;
        let hi = surf.height() as i32;
        let bdr = theme_ts::px(1, scale).max(1);
        let pad = theme_ts::px(16, scale);
        let lh = theme_ts::text_line_h(text, FontRole::UiRegular, UI_LPX, scale);
        let fh = theme_ts::px(28, scale);
        let csz = theme_ts::px(14, scale);
        let head_h = theme_ts::px(48, scale);
        let strip_h = theme_ts::px(52, scale);
        let side_w = theme_ts::px(156, scale);

        surf.clear(pal.canvas);
        surf.fill_rect(0, 0, wi, head_h, pal.sidebar);
        surf.fill_rect(0, head_h - bdr, wi, bdr, pal.hairline);

        let k_lbl = kind_label(kind_names[trig_kind]);
        let heads = [
            crate::i18n::tr("Create a Basic Task"),
            crate::i18n::tr("Task Trigger"),
            k_lbl,
            crate::i18n::tr("Action"),
            crate::i18n::tr("Start a Program"),
            crate::i18n::tr("Summary"),
        ];
        theme_ts::draw_text_top(
            surf,
            text,
            heads[page],
            pad,
            theme_ts::px(13, scale),
            FontRole::UiBold,
            16.0,
            scale,
            pal.text,
        );

        surf.fill_rect(0, head_h, side_w, hi - head_h - strip_h, pal.sidebar);
        surf.fill_rect(side_w, head_h, bdr, hi - head_h - strip_h, pal.hairline);
        let steps = [
            crate::i18n::tr("Name"),
            crate::i18n::tr("Trigger"),
            k_lbl,
            crate::i18n::tr("Action"),
            crate::i18n::tr("Program"),
            crate::i18n::tr("Finish"),
        ];
        let mut sy = head_h + theme_ts::px(14, scale);
        for (i, &st_name) in steps.iter().enumerate() {
            if i == 2 && trig_kind >= 4 {
                continue;
            }
            let active = i == page;
            if active {
                let sw_box = side_w - theme_ts::px(16, scale);
                let sh_box = lh + theme_ts::px(8, scale);
                theme_ts::fill_rounded_rect(
                    surf,
                    theme_ts::px(8, scale),
                    sy - theme_ts::px(4, scale),
                    sw_box,
                    sh_box,
                    pal.radius(6, sw_box, sh_box, scale),
                    pal.accent_soft,
                );
            }
            draw_clipped_text(
                surf,
                text,
                st_name,
                theme_ts::px(16, scale),
                sy,
                side_w - theme_ts::px(24, scale),
                if active { FontRole::UiBold } else { FontRole::UiRegular },
                UI_LPX,
                scale,
                if active { pal.accent } else { pal.text_dim },
            );
            sy += lh + theme_ts::px(14, scale);
        }

        let bx = side_w + pad;
        let bw = wi - bx - pad;
        let mut y = head_h + pad;

        match page {
            0 => {
                theme_ts::draw_text_top(surf, text, crate::i18n::tr("Name"), bx, y, FontRole::UiBold, 11.5, scale, pal.text);
                y += lh + theme_ts::px(5, scale);
                hts.f0 = Rect::new(bx, y, bw, fh);
                draw_text_field(surf, text, hts.f0, name, focus == 0, true, scale, pal);
                y += fh + theme_ts::px(12, scale);
                theme_ts::draw_text_top(surf, text, crate::i18n::tr("Description"), bx, y, FontRole::UiBold, 11.5, scale, pal.text_dim);
                y += lh + theme_ts::px(5, scale);
                hts.f1 = Rect::new(bx, y, bw, theme_ts::px(90, scale));
                draw_text_field(surf, text, hts.f1, desc, focus == 1, true, scale, pal);
            }
            1 => {
                theme_ts::draw_text_top(surf, text, crate::i18n::tr("When do you want the task to start?"), bx, y, FontRole::UiBold, UI_LPX, scale, pal.text);
                y += lh + theme_ts::px(12, scale);
                let opts = [
                    crate::i18n::tr("Daily"),
                    crate::i18n::tr("Weekly"),
                    crate::i18n::tr("Monthly"),
                    crate::i18n::tr("One time"),
                    crate::i18n::tr("When the computer starts"),
                    crate::i18n::tr("When I log on"),
                ];
                for (i, &lbl) in opts.iter().enumerate() {
                    theme_ts::draw_radio(surf, bx, y + (lh - csz) / 2, csz, trig_kind == i, true, pal);
                    theme_ts::draw_text_top(surf, text, lbl, bx + csz + theme_ts::px(8, scale), y, FontRole::UiRegular, UI_LPX, scale, pal.text);
                    hts.radios[i] = Rect::new(bx, y, bw, theme_ts::px(24, scale));
                    y += theme_ts::px(26, scale);
                }
            }
            2 => {
                let heading = match trig_kind {
                    0 => crate::i18n::tr("Start every day at:"),
                    1 => crate::i18n::tr("Start at this time on the selected days:"),
                    2 => crate::i18n::tr("Start on day 1 of every month at:"),
                    _ => crate::i18n::tr("Start once at:"),
                };
                theme_ts::draw_text_top(surf, text, heading, bx, y, FontRole::UiBold, UI_LPX, scale, pal.text);
                y += lh + theme_ts::px(12, scale);
                let mut fx = bx;
                if trig_kind == 3 {
                    hts.f0 = Rect::new(fx, y, theme_ts::px(110, scale), fh);
                    draw_text_field(surf, text, hts.f0, date_fld, focus == 0, true, scale, pal);
                    fx += theme_ts::px(120, scale);
                }
                hts.f1 = Rect::new(fx, y, theme_ts::px(80, scale), fh);
                draw_text_field(surf, text, hts.f1, time_fld, focus == 1 || trig_kind != 3, true, scale, pal);
                y += fh + theme_ts::px(14, scale);
                if trig_kind == 1 {
                    let cw = bw / 4;
                    for i in 0..7 {
                        let gx = bx + (i as i32 % 4) * cw;
                        let gy = y + (i as i32 / 4) * theme_ts::px(26, scale);
                        theme_ts::draw_checkbox(surf, gx, gy + (lh - csz) / 2, csz, days[i], true, pal);
                        draw_clipped_text(surf, text, crate::i18n::day_name(i), gx + csz + theme_ts::px(6, scale), gy, cw - csz - theme_ts::px(10, scale), FontRole::UiRegular, UI_LPX, scale, pal.text);
                        hts.days_r[i] = Rect::new(gx, gy, cw - 4, theme_ts::px(24, scale));
                    }
                }
            }
            3 => {
                theme_ts::draw_text_top(surf, text, crate::i18n::tr("Action to perform:"), bx, y, FontRole::UiBold, UI_LPX, scale, pal.text);
                y += lh + theme_ts::px(12, scale);
                theme_ts::draw_radio(surf, bx, y + (lh - csz) / 2, csz, true, true, pal);
                theme_ts::draw_text_top(surf, text, crate::i18n::tr("Start a program"), bx + csz + theme_ts::px(8, scale), y, FontRole::UiRegular, UI_LPX, scale, pal.text);
            }
            4 => {
                let browse_lbl = crate::i18n::tr("Browse...");
                let browse_w = theme_ts::px(82, scale)
                    .max(theme_ts::measure_text(text, browse_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(22, scale));
                let browse_gap = theme_ts::px(8, scale);
                theme_ts::draw_text_top(surf, text, crate::i18n::tr("Program / script"), bx, y, FontRole::UiBold, 11.5, scale, pal.text);
                y += lh + theme_ts::px(5, scale);
                hts.f0 = Rect::new(bx, y, (bw - browse_w - browse_gap).max(theme_ts::px(100, scale)), fh);
                hts.browse_r = Rect::new(hts.f0.x + hts.f0.w + browse_gap, y, browse_w, fh);
                draw_text_field(surf, text, hts.f0, prog, focus == 0, true, scale, pal);
                draw_button(surf, text, hts.browse_r, browse_lbl, false, false, true, scale, pal);
                y += fh + theme_ts::px(10, scale);
                theme_ts::draw_text_top(surf, text, crate::i18n::tr("Arguments (optional)"), bx, y, FontRole::UiBold, 11.5, scale, pal.text_dim);
                y += lh + theme_ts::px(5, scale);
                hts.f1 = Rect::new(bx, y, bw, fh);
                draw_text_field(surf, text, hts.f1, args, focus == 1, true, scale, pal);
                y += fh + theme_ts::px(10, scale);
                theme_ts::draw_text_top(surf, text, crate::i18n::tr("Working directory (optional)"), bx, y, FontRole::UiBold, 11.5, scale, pal.text_dim);
                y += lh + theme_ts::px(5, scale);
                hts.f2 = Rect::new(bx, y, bw, fh);
                draw_text_field(surf, text, hts.f2, start_in, focus == 2, true, scale, pal);
            }
            _ => {
                let sp = build_spec(name, desc, trig_kind, date_fld, time_fld, days, prog, args, start_in);
                let rows = [
                    (crate::i18n::tr("Name:"), sp.name.clone()),
                    (crate::i18n::tr("Trigger:"), crate::i18n::translate_sched_text(&units::trigger_spec_text(&sp.triggers[0]))),
                    (crate::i18n::tr("Action:"), units::action_text(&sp.actions[0])),
                ];
                let kw = rows
                    .iter()
                    .map(|(k, _)| theme_ts::measure_text(text, k, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(12, scale))
                    .max()
                    .unwrap_or(0)
                    .max(theme_ts::px(80, scale));
                for (k, v) in rows {
                    theme_ts::draw_text_top(surf, text, k, bx, y, FontRole::UiBold, UI_LPX, scale, pal.text_dim);
                    for l in wrap_lines(text, &v, bw - kw - theme_ts::px(4, scale), FontRole::UiRegular, UI_LPX, scale) {
                        theme_ts::draw_text_top(surf, text, &l, bx + kw, y, FontRole::UiRegular, UI_LPX, scale, pal.text);
                        y += lh + theme_ts::px(3, scale);
                    }
                    y += theme_ts::px(6, scale);
                }
                let cy = hi - strip_h - theme_ts::px(42, scale);
                theme_ts::draw_checkbox(surf, bx, cy + (lh - csz) / 2, csz, open_props, true, pal);
                theme_ts::draw_text_top(surf, text, crate::i18n::tr("Open Properties after creation"), bx + csz + theme_ts::px(8, scale), cy, FontRole::UiRegular, UI_LPX, scale, pal.text);
                hts.open_chk = Rect::new(bx, cy, bw, lh.max(csz) + theme_ts::px(4, scale));
            }
        }

        if !error.is_empty() {
            let err_tr = crate::i18n::translate_error(error);
            draw_clipped_text(surf, text, &err_tr, bx, hi - strip_h - lh - theme_ts::px(6, scale), bw, FontRole::UiBold, 11.5, scale, pal.crimson_fg);
        }

        let bsy = hi - strip_h;
        surf.fill_rect(0, bsy, wi, strip_h, pal.sidebar);
        surf.fill_rect(0, bsy, wi, bdr, pal.hairline);
        let back_lbl = crate::i18n::tr("Back");
        let next_lbl = if page == 5 { crate::i18n::tr("Finish") } else { crate::i18n::tr("Next") };
        let can_lbl = crate::i18n::tr("Cancel");
        let can_w = theme_ts::px(84, scale).max(theme_ts::measure_text(text, can_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
        let next_w = theme_ts::px(84, scale).max(theme_ts::measure_text(text, next_lbl, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(24, scale));
        let back_w = theme_ts::px(84, scale).max(theme_ts::measure_text(text, back_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
        let bth = theme_ts::px(30, scale);
        let bty = bsy + (strip_h - bth) / 2;
        hts.cancel_r = Rect::new(wi - pad - can_w, bty, can_w, bth);
        hts.next_r = Rect::new(hts.cancel_r.x - theme_ts::px(8, scale) - next_w, bty, next_w, bth);
        hts.back_r = Rect::new(hts.next_r.x - theme_ts::px(8, scale) - back_w, bty, back_w, bth);
        draw_button(surf, text, hts.back_r, back_lbl, false, false, page > 0, scale, pal);
        draw_button(surf, text, hts.next_r, next_lbl, true, false, true, scale, pal);
        draw_button(surf, text, hts.cancel_r, can_lbl, false, false, true, scale, pal);
        hts
    };

    let mut hts = paint(
        &mut surf, text, page, &name, &desc, trig_kind, &date_fld, &time_fld, &days, &prog, &args,
        &start_in, open_props, focus, &error,
    );
    map_modal(conn, screen_num, mwin.window);
    let _ = surf.present(conn, mwin.window, gc, depth);
    let _ = conn.flush();

    let mut out = None;
    loop {
        let Some(ev) = wait_dialog_event(conn) else {
            break;
        };
        {
            let mut dirty = false;
            match ev {
                Event::Expose(e) if e.window == mwin.window => {
                    let _ = surf.present(conn, mwin.window, gc, depth);
                    let _ = conn.flush();
                }
                Event::Expose(e) if e.window == parent => on_parent_expose(),
                Event::ClientMessage(cm) if is_wm_delete(&mwin, &cm) => break,
                Event::ButtonPress(b) if b.event == mwin.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if hts.cancel_r.contains(mx, my) {
                        break;
                    }
                    if hts.back_r.contains(mx, my) && page > 0 {
                        page = if page == 3 && trig_kind >= 4 { 1 } else { page - 1 };
                        focus = 0;
                        error.clear();
                        dirty = true;
                    } else if hts.next_r.contains(mx, my) {
                        if page == 0 && name.value.trim().is_empty() {
                            error = "Enter a name for the task.".to_string();
                            dirty = true;
                        } else if page == 4 && prog.value.trim().is_empty() {
                            error = "The action needs a program.".to_string();
                            dirty = true;
                        } else if page == 5 {
                            let sp = build_spec(&name, &desc, trig_kind, &date_fld, &time_fld, &days, &prog, &args, &start_in);
                            match units::check_spec(&sp) {
                                Ok(()) => {
                                    out = Some(WizardResult { spec: sp, open_props });
                                    break;
                                }
                                Err(e) => {
                                    error = e;
                                    dirty = true;
                                }
                            }
                        } else {
                            page = if page == 1 && trig_kind >= 4 { 3 } else { page + 1 };
                            focus = 0;
                            error.clear();
                            dirty = true;
                        }
                    } else if page == 0 {
                        if hts.f0.contains(mx, my) { focus = 0; dirty = true; }
                        else if hts.f1.contains(mx, my) { focus = 1; dirty = true; }
                    } else if page == 1 {
                        for (i, r) in hts.radios.iter().enumerate() {
                            if r.contains(mx, my) { trig_kind = i; dirty = true; }
                        }
                    } else if page == 2 {
                        if trig_kind == 3 && hts.f0.contains(mx, my) { focus = 0; dirty = true; }
                        else if hts.f1.contains(mx, my) { focus = 1; dirty = true; }
                        else if trig_kind == 1 {
                            for (i, r) in hts.days_r.iter().enumerate() {
                                if r.contains(mx, my) { days[i] = !days[i]; dirty = true; }
                            }
                        }
                    } else if page == 4 {
                        if hts.browse_r.contains(mx, my) {
                            let mut repaint_modal = || {
                                let _ = surf.present(conn, mwin.window, gc, depth);
                                let _ = conn.flush();
                                on_parent_expose();
                            };
                            if let Some(chosen) = pick_program_file(
                                conn,
                                screen_num,
                                mwin.window,
                                text,
                                clip,
                                scale,
                                pal,
                                &prog.value,
                                &mut repaint_modal,
                            ) {
                                prog.value = chosen;
                                prog.cursor = prog.value.len();
                                error.clear();
                                focus = 0;
                            }
                            dirty = true;
                        } else if hts.f0.contains(mx, my) { focus = 0; dirty = true; }
                        else if hts.f1.contains(mx, my) { focus = 1; dirty = true; }
                        else if hts.f2.contains(mx, my) { focus = 2; dirty = true; }
                    } else if page == 5 && hts.open_chk.contains(mx, my) {
                        open_props = !open_props;
                        dirty = true;
                    }
                }
                Event::KeyPress(k) if k.event == mwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break;
                    }
                    if ks == XK_TAB {
                        focus = (focus + 1) % if page == 4 { 3 } else { 2 };
                        dirty = true;
                    } else {
                        let fld: Option<&mut TextField> = match page {
                            0 => Some(if focus == 0 { &mut name } else { &mut desc }),
                            2 => Some(if trig_kind == 3 && focus == 0 { &mut date_fld } else { &mut time_fld }),
                            4 => Some(match focus { 0 => &mut prog, 1 => &mut args, _ => &mut start_in }),
                            _ => None,
                        };
                        if let Some(f) = fld {
                            if f.handle_key(ks, ctrl, clip, conn, mwin.window) {
                                error.clear();
                                dirty = true;
                            }
                        }
                    }
                }
                _ => {}
            }
            if dirty {
                hts = paint(
                    &mut surf, text, page, &name, &desc, trig_kind, &date_fld, &time_fld, &days,
                    &prog, &args, &start_in, open_props, focus, &error,
                );
                let _ = surf.present(conn, mwin.window, gc, depth);
                let _ = conn.flush();
            }
        }
    }

    surf.release(conn);
    close_modal(conn, mwin.window, parent);
    let _ = conn.flush();
    on_parent_expose();
    out
}

// ---------------------------------------------------------------------------
// 6. Edit Timer Drop-in Dialog
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_timer_edit_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    scale: f32,
    pal: &TsPalette,
    task: &Task,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<TimerEditValue> {
    let w = theme_ts::px(560, scale) as u32;
    let h = theme_ts::px(440, scale) as u32;
    let title = crate::i18n::format_edit_title(&task.name);
    let Ok((mwin, gc, depth)) = spawn_modal_window(conn, screen_num, parent, w, h, &title) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut raw_lines = Vec::new();
    for (_, raw) in &task.triggers {
        for part in raw.split("; ") {
            if part.contains('=') {
                raw_lines.push(part.trim().to_string());
            }
        }
    }
    let mut sched_fld = TextField::new(raw_lines.join("\n"), true);
    let cmd_init = task.actions.first().map(units::action_text).unwrap_or_default();
    let mut cmd_fld = TextField::new(cmd_init, false);
    let cmd_enabled = task.exec_count <= 1;
    let mut persistent = task.settings.persistent;
    let mut delay_fld = TextField::new(format!("{}", task.settings.random_delay.round() as i64), false);
    let mut focus = 0usize;
    let mut error = String::new();

    let where_path = if task.scope == "system" {
        format!("/etc/systemd/system/{}.d/{}", task.unit, model::DROPIN)
    } else {
        model::unit_dir()
            .join(format!("{}.d", task.unit))
            .join(model::DROPIN)
            .to_string_lossy()
            .into_owned()
    };
    let orig_unit = if task.fragment.is_empty() { &task.unit } else { &task.fragment };
    let note = crate::i18n::format_timer_dropin_note(&where_path, orig_unit, task.scope == "system");

    let preview_words = |s: &str| -> String {
        let mut sec: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for line in s.lines() {
            if let Some((k, v)) = line.split_once('=') {
                sec.entry(k.trim().to_string())
                    .or_default()
                    .push(v.trim().to_string());
            }
        }
        let tr = sched::timer_triggers(&sec, task.scope == "user");
        if tr.is_empty() {
            crate::i18n::tr("No trigger.").to_string()
        } else {
            tr.into_iter()
                .map(|(t, _)| crate::i18n::translate_sched_text(&t))
                .collect::<Vec<_>>()
                .join(" · ")
        }
    };

    #[allow(clippy::too_many_arguments)]
    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 sched_fld: &TextField,
                 cmd_fld: &TextField,
                 persistent: bool,
                 delay_fld: &TextField,
                 focus: usize,
                 error: &str|
     -> (Rect, Rect, Rect, Rect, Rect, Rect) {
        let wi = surf.width() as i32;
        let hi = surf.height() as i32;
        let pad = theme_ts::px(16, scale);
        let lh = theme_ts::text_line_h(text, FontRole::UiRegular, UI_LPX, scale);
        let fh = theme_ts::px(28, scale);
        let csz = theme_ts::px(14, scale);
        let strip_h = theme_ts::px(52, scale);
        let iw = wi - pad * 2;
        surf.clear(pal.canvas);

        let mut y = pad;
        draw_clipped_text(surf, text, crate::i18n::tr("Timer directives (OnCalendar=, OnBootSec=, OnStartupSec=...)"), pad, y, iw, FontRole::UiBold, 11.5, scale, pal.text);
        y += lh + theme_ts::px(6, scale);
        let r_sched = Rect::new(pad, y, iw, theme_ts::px(82, scale));
        draw_text_field(surf, text, r_sched, sched_fld, focus == 0, true, scale, pal);
        y += r_sched.h + theme_ts::px(6, scale);

        let prev = preview_words(&sched_fld.value);
        draw_clipped_text(surf, text, &prev, pad, y, iw, FontRole::UiRegular, 11.0, scale, pal.accent);
        y += lh + theme_ts::px(12, scale);

        theme_ts::draw_text_top(surf, text, crate::i18n::tr("Command / ExecStart"), pad, y, FontRole::UiBold, 11.5, scale, pal.text);
        y += lh + theme_ts::px(5, scale);
        let r_cmd = Rect::new(pad, y, iw, fh);
        draw_text_field(surf, text, r_cmd, cmd_fld, focus == 1, cmd_enabled, scale, pal);
        y += fh + theme_ts::px(12, scale);

        theme_ts::draw_checkbox(surf, pad, y + (lh - csz) / 2, csz, persistent, true, pal);
        draw_clipped_text(
            surf,
            text,
            crate::i18n::tr("Run missed starts as soon as possible (Persistent=true)"),
            pad + csz + theme_ts::px(8, scale),
            y,
            iw - csz - theme_ts::px(10, scale),
            FontRole::UiRegular,
            UI_LPX,
            scale,
            pal.text,
        );
        let r_pers = Rect::new(pad, y, iw, lh.max(csz) + theme_ts::px(4, scale));
        y += lh + theme_ts::px(12, scale);

        let dlbl = crate::i18n::tr("Random delay:");
        theme_ts::draw_text_top(surf, text, dlbl, pad, y + (fh - lh) / 2, FontRole::UiRegular, UI_LPX, scale, pal.text);
        let dlw = theme_ts::measure_text(text, dlbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(10, scale);
        let dx = pad + theme_ts::px(106, scale).max(dlw);
        let r_delay = Rect::new(dx, y, theme_ts::px(90, scale), fh);
        draw_text_field(surf, text, r_delay, delay_fld, focus == 2, true, scale, pal);
        theme_ts::draw_text_top(surf, text, crate::i18n::tr("seconds"), dx + theme_ts::px(98, scale), y + (fh - lh) / 2, FontRole::UiRegular, UI_LPX, scale, pal.text_dim);
        y += fh + theme_ts::px(12, scale);

        for l in wrap_lines(text, &note, iw, FontRole::UiRegular, 11.0, scale) {
            if y + lh > hi - strip_h - lh - theme_ts::px(8, scale) {
                break;
            }
            theme_ts::draw_text_top(surf, text, &l, pad, y, FontRole::UiRegular, 11.0, scale, pal.text_dim);
            y += lh + theme_ts::px(2, scale);
        }

        if !error.is_empty() {
            let err_tr = crate::i18n::translate_error(error);
            draw_clipped_text(surf, text, &err_tr, pad, hi - strip_h - lh - theme_ts::px(6, scale), iw, FontRole::UiBold, 11.5, scale, pal.crimson_fg);
        }

        let bsy = hi - strip_h;
        surf.fill_rect(0, bsy, wi, strip_h, pal.sidebar);
        surf.fill_rect(0, bsy, wi, theme_ts::px(1, scale).max(1), pal.hairline);
        let ok_lbl = crate::i18n::tr("Save");
        let can_lbl = crate::i18n::tr("Cancel");
        let can_w = theme_ts::px(88, scale).max(theme_ts::measure_text(text, can_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
        let ok_w = theme_ts::px(88, scale).max(theme_ts::measure_text(text, ok_lbl, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(24, scale));
        let bh = theme_ts::px(30, scale);
        let by = bsy + (strip_h - bh) / 2;
        let cancel_r = Rect::new(wi - pad - can_w, by, can_w, bh);
        let ok_r = Rect::new(cancel_r.x - theme_ts::px(10, scale) - ok_w, by, ok_w, bh);
        draw_button(surf, text, ok_r, ok_lbl, true, false, true, scale, pal);
        draw_button(surf, text, cancel_r, can_lbl, false, false, true, scale, pal);
        (r_sched, r_cmd, r_pers, r_delay, ok_r, cancel_r)
    };

    let (mut r_sched, mut r_cmd, mut r_pers, mut r_delay, mut ok_r, mut cancel_r) =
        paint(&mut surf, text, &sched_fld, &cmd_fld, persistent, &delay_fld, focus, &error);
    map_modal(conn, screen_num, mwin.window);
    let _ = surf.present(conn, mwin.window, gc, depth);
    let _ = conn.flush();

    let mut result = None;
    loop {
        let Some(ev) = wait_dialog_event(conn) else {
            break;
        };
        {
            let mut dirty = false;
            match ev {
                Event::Expose(e) if e.window == mwin.window => {
                    let _ = surf.present(conn, mwin.window, gc, depth);
                    let _ = conn.flush();
                }
                Event::Expose(e) if e.window == parent => on_parent_expose(),
                Event::ClientMessage(cm) if is_wm_delete(&mwin, &cm) => break,
                Event::ButtonPress(b) if b.event == mwin.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if cancel_r.contains(mx, my) {
                        break;
                    }
                    if ok_r.contains(mx, my) {
                        let val = TimerEditValue {
                            schedule: sched_fld.value.lines().map(str::to_string).collect(),
                            command: if cmd_enabled {
                                cmd_fld.value.trim().to_string()
                            } else {
                                String::new()
                            },
                            persistent,
                            random_delay: delay_fld
                                .value
                                .trim()
                                .parse::<i64>()
                                .unwrap_or(0)
                                .clamp(0, 86400),
                        };
                        match model::timer_dropins(&val, task) {
                            Ok(_) => {
                                result = Some(val);
                                break;
                            }
                            Err(e) => {
                                error = e;
                                dirty = true;
                            }
                        }
                    } else if r_sched.contains(mx, my) {
                        focus = 0;
                        dirty = true;
                    } else if cmd_enabled && r_cmd.contains(mx, my) {
                        focus = 1;
                        dirty = true;
                    } else if r_pers.contains(mx, my) {
                        persistent = !persistent;
                        dirty = true;
                    } else if r_delay.contains(mx, my) {
                        focus = 2;
                        dirty = true;
                    }
                }
                Event::KeyPress(k) if k.event == mwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break;
                    }
                    if ks == XK_TAB {
                        focus = (focus + 1) % 3;
                        dirty = true;
                    } else {
                        let fld = match focus {
                            0 => &mut sched_fld,
                            1 if cmd_enabled => &mut cmd_fld,
                            _ => &mut delay_fld,
                        };
                        if fld.handle_key(ks, ctrl, clip, conn, mwin.window) {
                            error.clear();
                            dirty = true;
                        }
                    }
                }
                _ => {}
            }
            if dirty {
                (r_sched, r_cmd, r_pers, r_delay, ok_r, cancel_r) =
                    paint(&mut surf, text, &sched_fld, &cmd_fld, persistent, &delay_fld, focus, &error);
                let _ = surf.present(conn, mwin.window, gc, depth);
                let _ = conn.flush();
            }
        }
    }

    surf.release(conn);
    close_modal(conn, mwin.window, parent);
    let _ = conn.flush();
    on_parent_expose();
    result
}


// ---------------------------------------------------------------------------
// 7. Edit Cron Line Dialog
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_cron_edit_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    scale: f32,
    pal: &TsPalette,
    task: &Task,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<CronEditValue> {
    let c = task.cron.as_ref()?;
    let w = theme_ts::px(520, scale) as u32;
    let h = theme_ts::px(if c.system { 330 } else { 280 }, scale) as u32;
    let title = crate::i18n::format_edit_title(&task.name);
    let Ok((mwin, gc, depth)) = spawn_modal_window(conn, screen_num, parent, w, h, &title) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut sched_fld = TextField::new(c.schedule.clone(), false);
    let mut user_fld = TextField::new(c.user.clone().unwrap_or_else(|| "root".to_string()), false);
    let mut cmd_fld = TextField::new(c.command.clone(), false);
    let mut focus = 0usize;
    let mut error = String::new();

    let note = crate::i18n::format_cron_edit_note(c.line, c.system, &c.etc);

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 sched_fld: &TextField,
                 user_fld: &TextField,
                 cmd_fld: &TextField,
                 focus: usize,
                 error: &str|
     -> (Rect, Rect, Rect, Rect, Rect) {
        let wi = surf.width() as i32;
        let hi = surf.height() as i32;
        let pad = theme_ts::px(16, scale);
        let lh = theme_ts::text_line_h(text, FontRole::UiRegular, UI_LPX, scale);
        let fh = theme_ts::px(28, scale);
        let strip_h = theme_ts::px(52, scale);
        let iw = wi - pad * 2;
        surf.clear(pal.canvas);

        let mut y = pad;
        draw_clipped_text(surf, text, crate::i18n::tr("Schedule (min hour dom mon dow, or @daily / @reboot)"), pad, y, iw, FontRole::UiBold, 11.5, scale, pal.text);
        y += lh + theme_ts::px(5, scale);
        let r_sched = Rect::new(pad, y, iw, fh);
        draw_text_field(surf, text, r_sched, sched_fld, focus == 0, true, scale, pal);
        y += fh + theme_ts::px(5, scale);

        let words = crate::i18n::translate_sched_text(&sched::cron_text(&sched_fld.value));
        draw_clipped_text(surf, text, &words, pad, y, iw, FontRole::UiRegular, 11.0, scale, pal.accent);
        y += lh + theme_ts::px(10, scale);

        let mut r_user = Rect::default();
        if c.system {
            let ulbl = crate::i18n::tr("Run as user:");
            theme_ts::draw_text_top(surf, text, ulbl, pad, y + (fh - lh) / 2, FontRole::UiBold, 11.5, scale, pal.text);
            let ulw = theme_ts::measure_text(text, ulbl, FontRole::UiBold, 11.5, scale) + theme_ts::px(10, scale);
            let uoff = theme_ts::px(92, scale).max(ulw);
            r_user = Rect::new(pad + uoff, y, iw - uoff, fh);
            draw_text_field(surf, text, r_user, user_fld, focus == 1, true, scale, pal);
            y += fh + theme_ts::px(10, scale);
        }

        theme_ts::draw_text_top(surf, text, crate::i18n::tr("Command"), pad, y, FontRole::UiBold, 11.5, scale, pal.text);
        y += lh + theme_ts::px(5, scale);
        let r_cmd = Rect::new(pad, y, iw, fh);
        draw_text_field(surf, text, r_cmd, cmd_fld, focus == 2, true, scale, pal);
        y += fh + theme_ts::px(10, scale);

        for l in wrap_lines(text, &note, iw, FontRole::UiRegular, 11.0, scale) {
            theme_ts::draw_text_top(surf, text, &l, pad, y, FontRole::UiRegular, 11.0, scale, pal.text_dim);
            y += lh + theme_ts::px(2, scale);
        }
        if !error.is_empty() {
            let err_tr = crate::i18n::translate_error(error);
            draw_clipped_text(surf, text, &err_tr, pad, hi - strip_h - lh - theme_ts::px(6, scale), iw, FontRole::UiBold, 11.5, scale, pal.crimson_fg);
        }

        let bsy = hi - strip_h;
        surf.fill_rect(0, bsy, wi, strip_h, pal.sidebar);
        surf.fill_rect(0, bsy, wi, theme_ts::px(1, scale).max(1), pal.hairline);
        let ok_lbl = crate::i18n::tr("Save");
        let can_lbl = crate::i18n::tr("Cancel");
        let can_w = theme_ts::px(88, scale).max(theme_ts::measure_text(text, can_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
        let ok_w = theme_ts::px(88, scale).max(theme_ts::measure_text(text, ok_lbl, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(24, scale));
        let bh = theme_ts::px(30, scale);
        let by = bsy + (strip_h - bh) / 2;
        let cancel_r = Rect::new(wi - pad - can_w, by, can_w, bh);
        let ok_r = Rect::new(cancel_r.x - theme_ts::px(10, scale) - ok_w, by, ok_w, bh);
        draw_button(surf, text, ok_r, ok_lbl, true, false, true, scale, pal);
        draw_button(surf, text, cancel_r, can_lbl, false, false, true, scale, pal);
        (r_sched, r_user, r_cmd, ok_r, cancel_r)
    };

    let (mut r_sched, mut r_user, mut r_cmd, mut ok_r, mut cancel_r) =
        paint(&mut surf, text, &sched_fld, &user_fld, &cmd_fld, focus, &error);
    map_modal(conn, screen_num, mwin.window);
    let _ = surf.present(conn, mwin.window, gc, depth);
    let _ = conn.flush();

    let mut result = None;
    loop {
        let Some(ev) = wait_dialog_event(conn) else {
            break;
        };
        {
            let mut dirty = false;
            match ev {
                Event::Expose(e) if e.window == mwin.window => {
                    let _ = surf.present(conn, mwin.window, gc, depth);
                    let _ = conn.flush();
                }
                Event::Expose(e) if e.window == parent => on_parent_expose(),
                Event::ClientMessage(cm) if is_wm_delete(&mwin, &cm) => break,
                Event::ButtonPress(b) if b.event == mwin.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if cancel_r.contains(mx, my) {
                        break;
                    }
                    if ok_r.contains(mx, my) {
                        let val = CronEditValue {
                            schedule: sched_fld.value.trim().to_string(),
                            command: cmd_fld.value.trim().to_string(),
                            user: if c.system {
                                Some(user_fld.value.trim().to_string())
                            } else {
                                None
                            },
                        };
                        match model::cron_line(task, &val) {
                            Ok(_) => {
                                result = Some(val);
                                break;
                            }
                            Err(e) => {
                                error = e;
                                dirty = true;
                            }
                        }
                    } else if r_sched.contains(mx, my) {
                        focus = 0;
                        dirty = true;
                    } else if c.system && r_user.contains(mx, my) {
                        focus = 1;
                        dirty = true;
                    } else if r_cmd.contains(mx, my) {
                        focus = 2;
                        dirty = true;
                    }
                }
                Event::KeyPress(k) if k.event == mwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break;
                    }
                    if ks == XK_TAB {
                        focus = if c.system {
                            (focus + 1) % 3
                        } else if focus == 0 {
                            2
                        } else {
                            0
                        };
                        dirty = true;
                    } else {
                        let fld = match focus {
                            0 => &mut sched_fld,
                            1 if c.system => &mut user_fld,
                            _ => &mut cmd_fld,
                        };
                        if fld.handle_key(ks, ctrl, clip, conn, mwin.window) {
                            error.clear();
                            dirty = true;
                        }
                    }
                }
                _ => {}
            }
            if dirty {
                (r_sched, r_user, r_cmd, ok_r, cancel_r) =
                    paint(&mut surf, text, &sched_fld, &user_fld, &cmd_fld, focus, &error);
                let _ = surf.present(conn, mwin.window, gc, depth);
                let _ = conn.flush();
            }
        }
    }

    surf.release(conn);
    close_modal(conn, mwin.window, parent);
    let _ = conn.flush();
    on_parent_expose();
    result
}

// ---------------------------------------------------------------------------
// 7. File & Folder Pickers (`nfua-filedialog` -> `zenity` -> `kdialog` -> path modal)
// ---------------------------------------------------------------------------

/// Expand a leading `~` or `~/` path relative to `home`.
pub(crate) fn expand_tilde_path(raw: &str, home: &Path) -> Option<std::path::PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" {
        Some(home.to_path_buf())
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        Some(home.join(rest))
    } else {
        Some(std::path::PathBuf::from(trimmed))
    }
}

/// Resolve the initial directory for the program file picker from an existing field value.
pub(crate) fn resolve_picker_start_dir(current: &str, home: &Path) -> std::path::PathBuf {
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        let p = expand_tilde_path(trimmed, home).unwrap_or_else(|| std::path::PathBuf::from(trimmed));
        if p.is_dir() {
            return p;
        }
        if let Some(parent) = p.parent() {
            if !parent.as_os_str().is_empty() && parent.is_dir() {
                return parent.to_path_buf();
            }
        }
    }
    if home.is_dir() {
        home.to_path_buf()
    } else {
        std::path::PathBuf::from("/")
    }
}

/// Inline modal path prompt fallback when no external file dialog binary is available.
#[allow(clippy::too_many_arguments)]
fn show_path_input_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    scale: f32,
    pal: &TsPalette,
    title: &str,
    label: &str,
    initial: &str,
    must_be_dir: bool,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<String> {
    let w = theme_ts::px(480, scale) as u32;
    let h = theme_ts::px(184, scale) as u32;
    let Ok((mwin, gc, depth)) = spawn_modal_window(conn, screen_num, parent, w, h, title) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut fld = TextField::new(initial.to_string(), false);
    let mut error = String::new();

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 fld: &TextField,
                 error: &str|
     -> (Rect, Rect, Rect) {
        let wi = surf.width() as i32;
        let hi = surf.height() as i32;
        let pad = theme_ts::px(16, scale);
        let lh = theme_ts::text_line_h(text, FontRole::UiRegular, UI_LPX, scale);
        let fh = theme_ts::px(30, scale);
        let strip_h = theme_ts::px(52, scale);
        let iw = wi - pad * 2;
        surf.clear(pal.canvas);

        let mut y = pad;
        theme_ts::draw_text_top(surf, text, label, pad, y, FontRole::UiBold, 11.5, scale, pal.text);
        y += lh + theme_ts::px(6, scale);
        let r_fld = Rect::new(pad, y, iw, fh);
        draw_text_field(surf, text, r_fld, fld, true, true, scale, pal);

        if !error.is_empty() {
            draw_clipped_text(
                surf,
                text,
                error,
                pad,
                hi - strip_h - lh - theme_ts::px(6, scale),
                iw,
                FontRole::UiBold,
                11.5,
                scale,
                pal.crimson_fg,
            );
        }

        let bsy = hi - strip_h;
        surf.fill_rect(0, bsy, wi, strip_h, pal.sidebar);
        surf.fill_rect(0, bsy, wi, theme_ts::px(1, scale).max(1), pal.hairline);
        let ok_lbl = crate::i18n::tr("OK");
        let can_lbl = crate::i18n::tr("Cancel");
        let can_w = theme_ts::px(84, scale).max(theme_ts::measure_text(text, can_lbl, FontRole::UiRegular, UI_LPX, scale) + theme_ts::px(24, scale));
        let ok_w = theme_ts::px(84, scale).max(theme_ts::measure_text(text, ok_lbl, FontRole::UiBold, UI_LPX, scale) + theme_ts::px(24, scale));
        let bh = theme_ts::px(30, scale);
        let by = bsy + (strip_h - bh) / 2;
        let cancel_r = Rect::new(wi - pad - can_w, by, can_w, bh);
        let ok_r = Rect::new(cancel_r.x - theme_ts::px(10, scale) - ok_w, by, ok_w, bh);
        draw_button(surf, text, ok_r, ok_lbl, true, false, true, scale, pal);
        draw_button(surf, text, cancel_r, can_lbl, false, false, true, scale, pal);
        (r_fld, ok_r, cancel_r)
    };

    let (mut _r_fld, mut ok_r, mut cancel_r) = paint(&mut surf, text, &fld, &error);
    map_modal(conn, screen_num, mwin.window);
    let _ = surf.present(conn, mwin.window, gc, depth);
    let _ = conn.flush();

    let mut result = None;
    loop {
        let Some(ev) = wait_dialog_event(conn) else {
            break;
        };
        {
            let mut dirty = false;
            match ev {
                Event::Expose(e) if e.window == mwin.window => {
                    let _ = surf.present(conn, mwin.window, gc, depth);
                    let _ = conn.flush();
                }
                Event::Expose(e) if e.window == parent => on_parent_expose(),
                Event::ClientMessage(cm) if is_wm_delete(&mwin, &cm) => break,
                Event::ButtonPress(b) if b.event == mwin.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if cancel_r.contains(mx, my) {
                        break;
                    }
                    if ok_r.contains(mx, my) {
                        let home = model::home_dir();
                        match expand_tilde_path(&fld.value, &home) {
                            Some(p) if !must_be_dir || p.is_dir() => {
                                result = Some(p.to_string_lossy().into_owned());
                                break;
                            }
                            Some(_) => {
                                error = crate::i18n::tr("Enter an existing folder path.").to_string();
                                dirty = true;
                            }
                            None => {
                                error = crate::i18n::tr("Enter a path.").to_string();
                                dirty = true;
                            }
                        }
                    }
                }
                Event::KeyPress(k) if k.event == mwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break;
                    }
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        let home = model::home_dir();
                        match expand_tilde_path(&fld.value, &home) {
                            Some(p) if !must_be_dir || p.is_dir() => {
                                result = Some(p.to_string_lossy().into_owned());
                                break;
                            }
                            Some(_) => {
                                error = crate::i18n::tr("Enter an existing folder path.").to_string();
                                dirty = true;
                            }
                            None => {
                                error = crate::i18n::tr("Enter a path.").to_string();
                                dirty = true;
                            }
                        }
                    } else if fld.handle_key(ks, ctrl, clip, conn, mwin.window) {
                        error.clear();
                        dirty = true;
                    }
                }
                _ => {}
            }
            if dirty {
                (_r_fld, ok_r, cancel_r) = paint(&mut surf, text, &fld, &error);
                let _ = surf.present(conn, mwin.window, gc, depth);
                let _ = conn.flush();
            }
        }
    }

    surf.release(conn);
    close_modal(conn, mwin.window, parent);
    let _ = conn.flush();
    on_parent_expose();
    result
}

/// Choose a destination folder for task export (`nfua-filedialog --folder` -> `zenity` ->
/// `kdialog` -> inline path prompt fallback).
#[allow(clippy::too_many_arguments)]
pub fn pick_export_folder(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    scale: f32,
    pal: &TsPalette,
    start_dir: &Path,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<std::path::PathBuf> {
    use std::process::{Command, Stdio};
    let dir_str = start_dir.to_string_lossy().into_owned();
    let theme_arg = if pal.light { "light" } else { "dark" };

    let exp_title = crate::i18n::tr("Export task to folder");
    if let Ok(out) = Command::new("nfua-filedialog")
        .args([
            "--folder",
            "--title",
            exp_title,
            "--dir",
            &dir_str,
            "--theme",
            theme_arg,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        on_parent_expose();
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            return expand_tilde_path(&line, start_dir).filter(|p| p.is_dir());
        }
        return None;
    }

    let with_slash = if dir_str.ends_with('/') {
        dir_str.clone()
    } else {
        format!("{dir_str}/")
    };
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            "--directory",
            &format!("--title={exp_title}"),
            &format!("--filename={with_slash}"),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        on_parent_expose();
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            return expand_tilde_path(&line, start_dir).filter(|p| p.is_dir());
        }
        return None;
    }

    if let Ok(out) = Command::new("kdialog")
        .args(["--getexistingdirectory", &dir_str])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        on_parent_expose();
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            return expand_tilde_path(&line, start_dir).filter(|p| p.is_dir());
        }
        return None;
    }

    show_path_input_dialog(
        conn,
        screen_num,
        parent,
        text,
        clip,
        scale,
        pal,
        exp_title,
        crate::i18n::tr("Destination folder path"),
        &dir_str,
        true,
        on_parent_expose,
    )
    .map(std::path::PathBuf::from)
}

/// Choose a program or script file (`nfua-filedialog --open` -> `zenity` -> `kdialog` ->
/// inline path prompt fallback).
#[allow(clippy::too_many_arguments)]
pub fn pick_program_file(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    scale: f32,
    pal: &TsPalette,
    current: &str,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<String> {
    use std::process::{Command, Stdio};
    let home = model::home_dir();
    let start_dir = resolve_picker_start_dir(current, &home);
    let dir_str = start_dir.to_string_lossy().into_owned();
    let theme_arg = if pal.light { "light" } else { "dark" };

    let choose_title = crate::i18n::tr("Choose program or script");
    let all_filter = crate::i18n::tr("All files|*");
    if let Ok(out) = Command::new("nfua-filedialog")
        .args([
            "--open",
            "--title",
            choose_title,
            "--dir",
            &dir_str,
            "--theme",
            theme_arg,
            "--filter",
            all_filter,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        on_parent_expose();
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !line.is_empty() {
                return Some(line);
            }
        }
        return None;
    }

    let with_slash = if dir_str.ends_with('/') {
        dir_str.clone()
    } else {
        format!("{dir_str}/")
    };
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            &format!("--title={choose_title}"),
            &format!("--filename={with_slash}"),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        on_parent_expose();
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !line.is_empty() {
                return Some(line);
            }
        }
        return None;
    }

    if let Ok(out) = Command::new("kdialog")
        .args(["--getopenfilename", &dir_str])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        on_parent_expose();
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !line.is_empty() {
                return Some(line);
            }
        }
        return None;
    }

    show_path_input_dialog(
        conn,
        screen_num,
        parent,
        text,
        clip,
        scale,
        pal,
        choose_title,
        crate::i18n::tr("Program or script path"),
        if current.trim().is_empty() {
            &dir_str
        } else {
            current.trim()
        },
        false,
        on_parent_expose,
    )
}

fn history_scrollbar_geom(
    lr: Rect,
    body_top: i32,
    page: usize,
    total: usize,
    first: usize,
    scale: f32,
) -> Option<nfua_common_rs::scrollbar::VScrollbar> {
    if total <= page || page == 0 {
        return None;
    }
    let track_h = (lr.y + lr.h - body_top - theme_ts::px(4, scale)).max(1);
    let tw = theme_ts::px(4, scale).max(2);
    let track_x = lr.x + lr.w - tw - theme_ts::px(3, scale);
    let min_thumb = nfua_common_rs::scrollbar::VScrollbar::min_thumb_px(tw, track_h);
    let min_hit = theme_ts::px(16, scale).max(tw);
    nfua_common_rs::scrollbar::VScrollbar::from_counts(
        track_x,
        body_top,
        tw,
        track_h,
        page as i32,
        total as i32,
        first as i32,
        min_thumb,
        min_hit,
    )
}

#[cfg(test)]
mod picker_tests {
    use super::*;

    #[test]
    fn history_tab_scroll_reaches_every_row_and_clamps() {
        // 300 events, 13 rows visible: the last page must start at row 287.
        assert_eq!(scroll_history(0, 3, 300, 13), 3);
        assert_eq!(scroll_history(3, -3, 300, 13), 0);
        assert_eq!(scroll_history(0, -3, 300, 13), 0);
        assert_eq!(scroll_history(280, 30, 300, 13), 287);
        assert_eq!(clamp_history_scroll(10_000, 300, 13), 287);
        // Fewer rows than fit: never scrolls.
        assert_eq!(scroll_history(0, 3, 5, 13), 0);
        assert_eq!(clamp_history_scroll(4, 0, 13), 0);
        assert_eq!(clamp_history_scroll(4, 10, 0), 4);
    }

    #[test]
    fn every_modal_dialog_takes_and_returns_keyboard_focus() {
        // A dialog mapped without asking for focus left Escape / Enter / typing going to
        // the blocked window underneath. All dialogs must go through map_modal/close_modal.
        let src = include_str!("dialogs.rs");
        let bare_map = ["conn.map_window(", "mwin.window)"].concat();
        let bare_destroy = ["conn.destroy_window(", "mwin.window)"].concat();
        assert!(!src.contains(&bare_map), "a dialog maps itself without map_modal");
        assert!(!src.contains(&bare_destroy), "a dialog closes itself without close_modal");
        let spawned = src.matches(&["spawn_modal_window", "("].concat()).count() - 1;
        let mapped = src.matches(&["map_modal(conn, ", "screen_num"].concat()).count();
        assert_eq!(spawned, mapped, "every spawned dialog must be mapped with map_modal");
    }
    use std::path::PathBuf;

    #[test]
    fn expand_tilde_handles_empty_home_and_relative_paths() {
        let home = Path::new("/tmp/ts-home");
        assert_eq!(expand_tilde_path("", home), None);
        assert_eq!(expand_tilde_path("   ", home), None);
        assert_eq!(expand_tilde_path("~", home), Some(PathBuf::from("/tmp/ts-home")));
        assert_eq!(
            expand_tilde_path("~/scripts/run.sh", home),
            Some(PathBuf::from("/tmp/ts-home/scripts/run.sh"))
        );
        assert_eq!(
            expand_tilde_path("/usr/bin/echo", home),
            Some(PathBuf::from("/usr/bin/echo"))
        );
    }

    #[test]
    fn resolve_picker_start_dir_uses_parent_or_home() {
        let tmp = std::env::temp_dir().join(format!("nfua-ts-picker-{}", std::process::id()));
        let sub = tmp.join("bin");
        let _ = std::fs::create_dir_all(&sub);
        let script = sub.join("job.sh");
        let _ = std::fs::write(&script, "#!/bin/sh\n");

        assert_eq!(resolve_picker_start_dir(&script.to_string_lossy(), &tmp), sub);
        assert_eq!(resolve_picker_start_dir(&sub.to_string_lossy(), &tmp), sub);
        assert_eq!(resolve_picker_start_dir("", &tmp), tmp);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Dialog loops sleep without a timeout and close when the X connection dies or
    /// a termination signal arrives (the old 50 ms tick woke 20x/s and spun on a dead X).
    #[test]
    fn dialog_loops_block_and_exit_on_dead_connection() {
        let src = include_str!("dialogs.rs");
        let old = concat!("if let Some(ev) = ", "wait_dialog_event(conn) {");
        assert!(!src.contains(old));
        let new = concat!("let Some(ev) = ", "wait_dialog_event(conn) else {");
        assert_eq!(src.matches(new).count(), 9);
        assert!(!src.contains(concat!("libc::poll(&mut pfd, 1, ", "50)")));
    }

    #[test]
    fn history_tab_scrollbar_supports_thumb_drag_and_track_jump() {
        for scale in [1.0f32, 1.5, 2.0] {
            let lr = Rect::new(20, 80, 500, 260);
            let body_top = 104;
            assert!(history_scrollbar_geom(lr, body_top, 10, 10, 0, scale).is_none());
            let sb = history_scrollbar_geom(lr, body_top, 10, 40, 0, scale).expect("history scrollbar");
            assert_eq!(sb.max_scroll, 30);
            let (grab, jumped) = sb.on_press(sb.track_x + 1, sb.thumb_y + 2).expect("thumb press");
            assert_eq!(jumped, None);
            assert_eq!(sb.drag_scroll(sb.track_y + sb.track_h + 40, grab), 30);
            assert_eq!(sb.drag_scroll(sb.track_y - 40, grab), 0);
            let (_, jumped2) = sb.on_press(sb.hit_x + 1, sb.track_y + sb.track_h - 4).expect("track press");
            assert!(jumped2.unwrap() >= 15);
        }
    }
}
