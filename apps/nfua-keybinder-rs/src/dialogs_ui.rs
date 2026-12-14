//! Native 200% HiDPI modal dialogs for Key Binder:
//! - `show_edit_dialog`: KeyCaptureButton (real X11 key press capture!), Advanced modifiers & keysym,
//!   Action radios + searchable app picker / shell / WM / remap dropdowns, live dry-run plan preview.
//! - `show_plan_dialog`: Restore default / Restore all dry-run preview + Apply/Close.
//! - `show_keep_dialog`: 15 s keep-or-revert safety countdown (auto-reverts on timeout).
//! - `show_overlay_dialog`: Key overlay settings (Toggle/Hold, Idle seconds spinbox, Bind/Show/Save).
//!
//! 1:1 behavioral parity with `nfua_keybinder/editor.py`.

use crate::combo::{self, Mods};
use crate::draw::{self, RectF};
use crate::look::Palette;
use crate::overlay::OverlaySettings;
use crate::readers::CollectResult;
use crate::{catalog, gate, overlay, plan, xkb};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::Value;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, KeyButMask, KeyPressEvent, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const EDIT_KINDS: [(&str, &str); 6] = [
    ("program", "Launch app"),
    ("shell", "System action"),
    ("wm", "Window action"),
    ("key", "Remap key"),
    ("none", "Disable"),
    ("default", "Default"),
];

pub struct EditInit {
    pub mods: Mods,
    pub keysym: String,
    pub kind: String,
    pub value: String,
    pub start_recording: bool,
}

/// Waits for X input (`timeout_ms < 0` = until an event arrives), flushing queued requests first.
fn poll_x11_ms(conn: &RustConnection, timeout_ms: i32) -> bool {
    let _ = conn.flush();
    let fd = conn.stream().as_raw_fd();
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut pfd, 1, timeout_ms) > 0 }
}

fn set_transient(conn: &RustConnection, dlg: Window, parent: Window) {
    let _ = conn.change_property(
        PropMode::REPLACE,
        dlg,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        32,
        1,
        &parent.to_ne_bytes(),
    );
}

fn center_over_parent(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    w: u32,
    h: u32,
) -> (i32, i32, u32, u32) {
    let root = conn.setup().roots[screen_num].root;
    let (px, py) = if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(conn, root, parent)
    {
        (ox + (ow as i32 - w as i32) / 2, oy + (oh as i32 - h as i32) / 2)
    } else {
        (120, 100)
    };
    window_geom::clamp_to_workarea(conn, screen_num, px, py, w, h, 360, 220)
}

fn is_modifier_keysym(sym: u32) -> bool {
    matches!(
        sym,
        0xFFE1..=0xFFEE | 0xFE03 | 0xFE01 | 0xFE05
    )
}

/// Convert an X11 `KeyPressEvent` into `(Mods, Option<keysym_name>)`.
pub fn x11_event_to_combo(ev: &KeyPressEvent, pkeys: &PhysicalKeys) -> (Mods, Option<String>) {
    let mut mods = Mods::new();
    let st = ev.state;
    if st.contains(KeyButMask::CONTROL) {
        mods.insert("ctrl");
    }
    if st.contains(KeyButMask::SHIFT) {
        mods.insert("shift");
    }
    if st.contains(KeyButMask::MOD1) {
        mods.insert("alt");
    }
    if st.contains(KeyButMask::MOD4) {
        mods.insert("super");
    }
    let sym = pkeys.group0_keysym(ev.detail);
    if sym == 0 || is_modifier_keysym(sym) {
        return (mods, None);
    }
    let name = xkb::keysym_name(sym);
    (mods, name)
}

fn key_event_ascii(ev: &KeyPressEvent, pkeys: &PhysicalKeys) -> Option<char> {
    let shift = ev.state.contains(KeyButMask::SHIFT);
    let sym = pkeys.shifted_keysym(ev.detail, shift);
    if (0x20..=0x7E).contains(&sym) {
        char::from_u32(sym)
    } else {
        None
    }
}

fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: RectF,
    label: &str,
    scale: f32,
    pal: Palette,
    state: (bool, bool, bool),
) {
    let (primary, hovered, enabled) = state;
    let rad = 4.0 * scale;
    let (bg, border, fg, bw) = if !enabled {
        (pal.key_top, pal.key_edge, pal.text_dim, scale)
    } else if primary {
        (
            pal.bg,
            pal.select,
            pal.on_checked,
            if hovered { 2.0 * scale } else { scale },
        )
    } else {
        (
            pal.key_top,
            if hovered { pal.select } else { pal.key_edge },
            pal.text,
            scale,
        )
    };
    draw::fill_rrect(surf, r, rad, bg, 255);
    if primary && enabled {
        draw::fill_rrect(surf, r, rad, pal.mod_on_bg, pal.mod_on_alpha);
    }
    draw::stroke_rrect(surf, r, rad, bw, border, 255);
    let role = if primary && enabled {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let lpx = 13.0;
    let tw = text.measure_width(label, lpx, scale, role);
    let (asc, desc, _) = text.line_metrics(lpx, scale, role);
    let tx = r.x as i32 + ((r.w as i32 - tw) / 2).max(4);
    let ty = r.y as i32 + (r.h as i32 + asc - desc.abs()) / 2;
    surf.draw_text(text, tx, ty, r.right() as i32 - 4, label, lpx, scale, role, fg);
}

fn draw_input(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: RectF,
    value: &str,
    placeholder: &str,
    focused: bool,
    look: (f32, Palette),
) {
    let (scale, pal) = look;
    let rad = 4.0 * scale;
    draw::fill_rrect(surf, r, rad, pal.key_bottom, 255);
    draw::stroke_rrect(
        surf,
        r,
        rad,
        scale,
        if focused { pal.select } else { pal.key_edge },
        255,
    );
    let lpx = 13.0;
    let (asc, desc, _) = text.line_metrics(lpx, scale, FontRole::UiRegular);
    let ty = r.y as i32 + (r.h as i32 + asc - desc.abs()) / 2;
    let pad = (8.0 * scale) as i32;
    let max_w = (r.w as i32 - 2 * pad).max(16);
    if value.is_empty() {
        let el = text.elide_right(placeholder, max_w, lpx, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            r.x as i32 + pad,
            ty,
            r.right() as i32 - pad,
            &el,
            lpx,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    } else {
        let el = text.elide_right(value, max_w, lpx, scale, FontRole::UiRegular);
        let w_drawn = surf.draw_text(
            text,
            r.x as i32 + pad,
            ty,
            r.right() as i32 - pad,
            &el,
            lpx,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        if focused {
            let cx = (r.x.round() as i32 + pad + w_drawn + 1).min(r.right().round() as i32 - pad);
            let cy0 = (r.y + 5.0 * scale).round() as i32;
            let cy1 = (r.bottom() - 5.0 * scale).round() as i32;
            let cw = scale.round().max(1.0) as i32;
            surf.fill_rect(cx, cy0, cw, (cy1 - cy0).max(1), pal.select);
        }
    }
}

fn draw_combo_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: RectF,
    label: &str,
    open: bool,
    scale: f32,
    pal: Palette,
) {
    let rad = 4.0 * scale;
    draw::fill_rrect(surf, r, rad, pal.key_bottom, 255);
    draw::stroke_rrect(
        surf,
        r,
        rad,
        scale,
        if open { pal.select } else { pal.key_edge },
        255,
    );
    let lpx = 13.0;
    let (asc, desc, _) = text.line_metrics(lpx, scale, FontRole::UiRegular);
    let ty = r.y as i32 + (r.h as i32 + asc - desc.abs()) / 2;
    let pad = (8.0 * scale) as i32;
    let arrow_w = (22.0 * scale) as i32;
    let el = text.elide_right(label, (r.w as i32 - pad - arrow_w).max(16), lpx, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        r.x as i32 + pad,
        ty,
        r.right() as i32 - arrow_w,
        &el,
        lpx,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    surf.draw_text(
        text,
        r.right() as i32 - (16.0 * scale) as i32,
        ty,
        r.right() as i32 - 2,
        "▾",
        lpx,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
}

fn draw_checkbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: RectF,
    label: &str,
    checked: bool,
    scale: f32,
    pal: Palette,
) {
    let box_sz = 15.0 * scale;
    let bx = r.x;
    let by = r.y + (r.h - box_sz) * 0.5;
    let br = RectF::new(bx, by, box_sz, box_sz);
    draw::fill_rrect(
        surf,
        br,
        3.0 * scale,
        if checked { pal.layer_mod } else { pal.key_bottom },
        255,
    );
    draw::stroke_rrect(
        surf,
        br,
        3.0 * scale,
        scale,
        if checked { pal.layer_mod } else { pal.key_edge },
        255,
    );
    if checked {
        let p1 = (bx + box_sz * 0.22, by + box_sz * 0.52);
        let p2 = (bx + box_sz * 0.44, by + box_sz * 0.74);
        let p3 = (bx + box_sz * 0.78, by + box_sz * 0.28);
        draw::draw_aa_line(surf, p1.0, p1.1, p2.0, p2.1, 2.0 * scale, pal.on_checked, 255);
        draw::draw_aa_line(surf, p2.0, p2.1, p3.0, p3.1, 2.0 * scale, pal.on_checked, 255);
    }
    let lpx = 13.0;
    let (asc, desc, _) = text.line_metrics(lpx, scale, FontRole::UiRegular);
    let ty = r.y as i32 + (r.h as i32 + asc - desc.abs()) / 2;
    surf.draw_text(
        text,
        (bx + box_sz + 6.0 * scale) as i32,
        ty,
        r.right() as i32,
        label,
        lpx,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
}

fn draw_radio(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: RectF,
    label: &str,
    checked: bool,
    enabled: bool,
    look: (f32, Palette),
) {
    let (scale, pal) = look;
    let rad = 7.0 * scale;
    let cx = r.x + rad + 1.0 * scale;
    let cy = r.y + r.h * 0.5;
    draw::fill_circle(surf, cx, cy, rad, pal.key_bottom, 255);
    draw::stroke_circle(
        surf,
        cx,
        cy,
        rad,
        (1.2 * scale).max(1.0),
        if checked && enabled { pal.select } else { pal.key_edge },
        255,
    );
    if checked {
        draw::fill_circle(
            surf,
            cx,
            cy,
            rad * 0.48,
            if enabled { pal.select } else { pal.text_dim },
            255,
        );
    }
    let lpx = 13.0;
    let (asc, desc, _) = text.line_metrics(lpx, scale, FontRole::UiRegular);
    let ty = r.y as i32 + (r.h as i32 + asc - desc.abs()) / 2;
    surf.draw_text(
        text,
        (cx + rad + 6.0 * scale) as i32,
        ty,
        r.right() as i32,
        label,
        lpx,
        scale,
        FontRole::UiRegular,
        if enabled { pal.text } else { pal.text_dim },
    );
}

fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    lpx: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let mut out = Vec::new();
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
            if text.measure_width(&cand, lpx, scale, role) <= max_w || cur.is_empty() {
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
    out
}

pub fn plan_preview_lines(p: Option<&Value>, err: Option<&str>, pal: Palette) -> Vec<((u8, u8, u8), bool, String)> {
    let mut out = Vec::new();
    if let Some(e) = err {
        out.push((pal.conflict, true, format!("Not possible: {e}")));
        return out;
    }
    let Some(p) = p else {
        return out;
    };
    let combo_s = p.get("combo").and_then(Value::as_str).unwrap_or("");
    let act_s = p.get("action").map(plan::action_text).unwrap_or_default();
    out.push((pal.text, true, format!("{combo_s} → {act_s}")));
    if p.get("safety").and_then(|s| s.get("level")).and_then(Value::as_str) == Some("red") {
        let why = p["safety"].get("why").and_then(Value::as_str).unwrap_or("touches input");
        let secs = p["safety"].get("keep_or_revert_s").and_then(Value::as_u64).unwrap_or(15);
        out.push((
            pal.conflict,
            true,
            format!("Warning: this {why}. Applying it will ask again and undo itself after {secs} s unless you keep it."),
        ));
    }
    if let Some(gw) = p.get("game_warning").and_then(Value::as_str) {
        out.push((pal.search, false, format!("Games: {gw}.")));
    }
    if let Some(conf) = p.get("conflict").and_then(Value::as_array) {
        if !conf.is_empty() {
            out.push((pal.text, true, "Already used — applying replaces:".into()));
            for x in conf {
                let lbl = x.get("label").and_then(Value::as_str).unwrap_or("");
                let src = x.get("source").and_then(Value::as_str).unwrap_or("");
                let extra = if x.get("own_settings").and_then(Value::as_bool).unwrap_or(false) {
                    " (changed only in its own settings: both would act)"
                } else {
                    ""
                };
                out.push((pal.text, false, format!("  • {lbl} ({src}){extra}")));
            }
        } else if p.get("replaces").and_then(Value::as_array).map(|a| a.is_empty()).unwrap_or(true) {
            out.push((pal.text, false, "Free combination: nothing is replaced.".into()));
        }
    }
    if let Some(writes) = p.get("writes").and_then(Value::as_array) {
        out.push((pal.text, true, "Would write:".into()));
        for w in writes {
            let wh = w.get("where").and_then(Value::as_str).unwrap_or("");
            if let Some(v) = w.get("value").and_then(Value::as_str) {
                out.push((pal.text_dim, false, format!("  • {wh} = {v}")));
            } else {
                out.push((pal.text_dim, false, format!("  • {wh}")));
            }
        }
    }
    if let Some(notes) = p.get("notes").and_then(Value::as_array) {
        for n in notes {
            if let Some(s) = n.as_str() {
                out.push((pal.text_dim, false, s.to_string()));
            }
        }
    }
    let ok = p.get("would_write_here").and_then(Value::as_bool).unwrap_or(false);
    let tail = if ok {
        "Apply writes the change; it can be undone (Undo, or nfua-keybinder --undo)."
    } else {
        p.get("why_not").and_then(Value::as_str).unwrap_or("")
    };
    if !tail.is_empty() {
        out.push((pal.text_dim, false, tail.to_string()));
    }
    out
}

pub fn restore_all_preview_lines(r: &Value, pal: Palette) -> Vec<((u8, u8, u8), bool, String)> {
    let mut out = Vec::new();
    let b_cnt = r["counts"]["back_to_default"].as_u64().unwrap_or(0);
    let r_cnt = r["counts"]["removed"].as_u64().unwrap_or(0);
    let d_cnt = r["counts"]["defaults_back"].as_u64().unwrap_or(0);
    out.push((pal.text, true, "Restore all: the Xfce shortcut lists back to their defaults.".into()));
    let why = r["safety"]["why"].as_str().unwrap_or("");
    let secs = r["safety"]["keep_or_revert_s"].as_u64().unwrap_or(15);
    out.push((
        pal.conflict,
        true,
        format!("Warning: this {why}. It will undo itself after {secs} s unless you keep it."),
    ));
    out.push((
        pal.text,
        false,
        format!("{b_cnt} back to their default, {r_cnt} own bindings removed, {d_cnt} defaults come back."),
    ));
    for (title, key) in [
        ("Back to default", "back_to_default"),
        ("Removed", "removed"),
        ("Defaults back", "defaults_back"),
    ] {
        if let Some(rows) = r.get(key).and_then(Value::as_array) {
            if !rows.is_empty() {
                out.push((pal.text, true, title.into()));
                for row in rows {
                    let c = row.get("combo").and_then(Value::as_str).unwrap_or("");
                    let line = match key {
                        "back_to_default" => format!(
                            "  • {c}: {} → {}",
                            row.get("now").and_then(Value::as_str).unwrap_or(""),
                            row.get("default").and_then(Value::as_str).unwrap_or("")
                        ),
                        "removed" => format!("  • {c}: {}", row.get("now").and_then(Value::as_str).unwrap_or("")),
                        _ => format!("  • {c}: {}", row.get("default").and_then(Value::as_str).unwrap_or("")),
                    };
                    out.push((pal.text_dim, false, line));
                }
            }
        }
    }
    let ok = r.get("would_write_here").and_then(Value::as_bool).unwrap_or(false);
    let tail = if ok {
        "Apply writes the change; it can be undone (Undo, or nfua-keybinder --undo)."
    } else {
        r.get("why_not").and_then(Value::as_str).unwrap_or("")
    };
    if !tail.is_empty() {
        out.push((pal.text_dim, false, tail.into()));
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditFocus {
    None,
    KeyInput,
    AppSearch,
    CommandInput,
}

#[allow(clippy::too_many_arguments)]
pub fn show_edit_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    pal: Palette,
    result: &CollectResult,
    init: EditInit,
    on_host_expose: &mut dyn FnMut(),
) -> Option<Value> {
    let mut w = (820.0 * scale).round() as u32;
    let mut h = (520.0 * scale).round() as u32;
    let (x, y, cw, ch) = center_over_parent(conn, screen_num, parent, w, h);
    w = cw;
    h = ch;

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION;
    let win = window_geom::create_zero_flicker_window(
        conn, screen_num, x, y, w, h, (560.0 * scale) as u32, (360.0 * scale) as u32, None, mask,
    )
    .ok()?;
    set_transient(conn, win.window, parent);
    window_geom::set_window_title(conn, win.window, "Edit shortcut");
    window_geom::set_wm_class(conn, win.window, "nfua-keybinder", "nfua-keybinder");

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(conn);
    let depth = conn.setup().roots[screen_num].root_depth;

    let mut mods = init.mods;
    let mut keysym = init.keysym;
    let mut recording = init.start_recording;
    let mut held_hint = String::new();
    let mut show_adv = false;
    let mut show_details = false;
    let mut focus = EditFocus::None;

    let mut kind_idx = EDIT_KINDS
        .iter()
        .position(|&(k, _)| k == init.kind)
        .unwrap_or(1); // default "shell"
    let mut app_search = String::new();
    let mut command_str = if init.kind == "program" {
        init.value.clone()
    } else {
        String::new()
    };

    let mut all_programs: Vec<(String, String)> = result
        .programs
        .iter()
        .filter(|p| !p.hidden)
        .map(|p| (p.name.clone(), p.exec.clone()))
        .collect();
    all_programs.sort_by_key(|a| a.0.to_lowercase());
    let mut prog_idx = 0usize;

    let shell_items: Vec<(String, String)> = catalog::actions_list()
        .iter()
        .map(|a| (a.label.clone(), a.id.clone()))
        .collect();
    let mut shell_idx = if init.kind == "shell" {
        shell_items
            .iter()
            .position(|(_, id)| id == &init.value)
            .unwrap_or(0)
    } else {
        0
    };

    let mut wm_items: Vec<(String, String)> = catalog::wm_data()
        .actions
        .iter()
        .map(|(k, v)| (v.clone(), k.clone()))
        .collect();
    wm_items.sort_by(|a, b| a.0.cmp(&b.0));
    let mut wm_idx = if init.kind == "wm" {
        wm_items
            .iter()
            .position(|(_, k)| k == &init.value)
            .unwrap_or(0)
    } else {
        0
    };

    let remap_items: Vec<(String, String)> = plan::remap_targets()
        .into_iter()
        .map(|s| (combo::key_text(Some(&s)), s))
        .collect();
    let mut remap_idx = if init.kind == "key" {
        remap_items
            .iter()
            .position(|(_, s)| s == &init.value)
            .unwrap_or(0)
    } else {
        0
    };

    let mut dropdown_open = false;
    let mut dropdown_scroll = 0usize;
    let mut preview_scroll = 0usize;
    // Last scroll offset that still shows text (set by the renderer)
    let preview_max = std::cell::Cell::new(0usize);
    let mut hover_pos = (-1.0f32, -1.0f32);

    let compute_plan = |mods: &Mods,
                        keysym: &str,
                        kind_idx: usize,
                        command_str: &str,
                        shell_idx: usize,
                        wm_idx: usize,
                        remap_idx: usize|
     -> (Option<Value>, Option<String>) {
        let mut parts: Vec<String> = combo::MODS
            .iter()
            .filter(|&&m| mods.contains(m))
            .map(|&m| combo::mod_text(m).to_string())
            .collect();
        parts.push(keysym.trim().to_string());
        let kind = EDIT_KINDS[kind_idx].0;
        let act = match kind {
            "program" => format!("program:{}", command_str.trim()),
            "shell" => format!(
                "shell:{}",
                shell_items.get(shell_idx).map(|x| x.1.as_str()).unwrap_or("")
            ),
            "wm" => format!(
                "wm:{}",
                wm_items.get(wm_idx).map(|x| x.1.as_str()).unwrap_or("")
            ),
            "key" => format!(
                "key:{}",
                remap_items.get(remap_idx).map(|x| x.1.as_str()).unwrap_or("")
            ),
            _ => kind.to_string(),
        };
        let spec = format!("{}={act}", parts.join("+"));
        match plan::make(&spec, result) {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(e)),
        }
    };

    let filtered_progs = |q: &str| -> Vec<(String, String)> {
        let ql = q.trim().to_lowercase();
        let mut list = vec![("(pick an app or type a command)".to_string(), String::new())];
        for (nm, ex) in &all_programs {
            if ql.is_empty() || nm.to_lowercase().contains(&ql) || ex.to_lowercase().contains(&ql) {
                list.push((nm.clone(), ex.clone()));
            }
        }
        list
    };

    let mut cur_plan: Option<Value>;
    let mut cur_err: Option<String>;
    (cur_plan, cur_err) = compute_plan(&mods, &keysym, kind_idx, &command_str, shell_idx, wm_idx, remap_idx);

    struct Layout {
        capture: RectF,
        adv_link: RectF,
        mod_checks: [RectF; 4],
        key_input: RectF,
        radios: [RectF; 6],
        app_search: RectF,
        combo_box: RectF,
        cmd_input: RectF,
        summary: RectF,
        details_link: RectF,
        preview: RectF,
        dropdown_box: RectF,
        apply_btn: RectF,
        close_btn: RectF,
    }

    let build_layout = |text: &mut TextEngine,
                        w: u32,
                        h: u32,
                        show_adv: bool,
                        show_details: bool,
                        kind_idx: usize| -> Layout {
        let pad = 16.0 * scale;
        let full_w = w as f32 - 2.0 * pad;
        let mut y = pad + 26.0 * scale;
        let capture = RectF::new(pad, y, full_w, 42.0 * scale);
        y += 50.0 * scale;
        let adv_link = RectF::new(pad, y, 290.0 * scale, 22.0 * scale);
        y += 26.0 * scale;
        let mut mod_checks = [RectF::default(); 4];
        let mut key_input = RectF::default();
        if show_adv {
            let mut mx = pad + 44.0 * scale;
            for (i, r) in mod_checks.iter_mut().enumerate() {
                let cw = match i {
                    1 | 3 => 68.0 * scale,
                    _ => 58.0 * scale,
                };
                *r = RectF::new(mx, y, cw, 28.0 * scale);
                mx += cw + 4.0 * scale;
            }
            mx += 16.0 * scale;
            key_input = RectF::new(mx, y, (pad + full_w - mx).max(120.0 * scale), 28.0 * scale);
            y += 36.0 * scale;
        }
        let mut radios = [RectF::default(); 6];
        let mut rx = pad + 56.0 * scale;
        for (i, &(_, lbl)) in EDIT_KINDS.iter().enumerate() {
            let rw = (28.0 + lbl.len() as f32 * 7.6) * scale;
            radios[i] = RectF::new(rx, y, rw, 26.0 * scale);
            rx += rw + 6.0 * scale;
        }
        y += 34.0 * scale;

        let mut app_search_r = RectF::default();
        let mut combo_box = RectF::default();
        let mut cmd_input = RectF::default();
        if kind_idx == 0 {
            app_search_r = RectF::new(pad, y, full_w, 30.0 * scale);
            y += 36.0 * scale;
            let half = (full_w - 8.0 * scale) * 0.5;
            combo_box = RectF::new(pad, y, half, 30.0 * scale);
            cmd_input = RectF::new(pad + half + 8.0 * scale, y, half, 30.0 * scale);
            y += 38.0 * scale;
        } else if kind_idx <= 3 {
            combo_box = RectF::new(pad, y, full_w, 30.0 * scale);
            y += 38.0 * scale;
        } else {
            y += 28.0 * scale;
        }

        let summary = RectF::new(pad, y, full_w, 56.0 * scale);
        y += 64.0 * scale;
        let details_link = RectF::new(pad, y, 110.0 * scale, 22.0 * scale);
        y += 26.0 * scale;

        let btn_h = 30.0 * scale;
        let btn_y = h as f32 - pad - btn_h;
        let preview = if show_details {
            RectF::new(pad, y, full_w, (btn_y - y - 10.0 * scale).max(60.0 * scale))
        } else {
            RectF::default()
        };
        let dd_h = ((h as f32 - combo_box.bottom() - pad).min(210.0 * scale)).max(80.0 * scale);
        let dropdown_box = RectF::new(combo_box.x, combo_box.bottom() + 2.0 * scale, combo_box.w, dd_h);

        let close_lbl = i18n::t(MsgKey::Close);
        let apply_lbl = i18n::t(MsgKey::Apply);
        let close_w = (text.measure_width(close_lbl, 13.0, scale, FontRole::UiRegular) as f32
            + 26.0 * scale)
            .max(84.0 * scale);
        let apply_w = (text.measure_width(apply_lbl, 13.0, scale, FontRole::UiBold) as f32
            + 26.0 * scale)
            .max(88.0 * scale);
        let close_btn = RectF::new(w as f32 - pad - close_w, btn_y, close_w, btn_h);
        let apply_btn = RectF::new(close_btn.x - 8.0 * scale - apply_w, btn_y, apply_w, btn_h);

        Layout {
            capture,
            adv_link,
            mod_checks,
            key_input,
            radios,
            app_search: app_search_r,
            combo_box,
            cmd_input,
            summary,
            details_link,
            preview,
            dropdown_box,
            apply_btn,
            close_btn,
        }
    };

    let current_dd_items = |kind_idx: usize, app_search: &str| -> Vec<(String, String)> {
        match kind_idx {
            0 => filtered_progs(app_search),
            1 => shell_items.clone(),
            2 => wm_items.clone(),
            3 => remap_items.clone(),
            _ => Vec::new(),
        }
    };

    let can_apply = |p: &Option<Value>| -> bool {
        let Some(plan) = p else {
            return false;
        };
        let ok = plan
            .get("would_write_here")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let blocked = plan
            .get("notes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .any(|n| n.as_str().map(|s| s.starts_with("cannot be applied")).unwrap_or(false))
            })
            .unwrap_or(false);
        ok && !blocked
    };

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  w: u32,
                  _h: u32,
                  lay: &Layout,
                  mods: &Mods,
                  keysym: &str,
                  recording: bool,
                  held_hint: &str,
                  show_adv: bool,
                  show_details: bool,
                  focus: EditFocus,
                  kind_idx: usize,
                  app_search: &str,
                  command_str: &str,
                  prog_idx: usize,
                  shell_idx: usize,
                  wm_idx: usize,
                  remap_idx: usize,
                  dropdown_open: bool,
                  dropdown_scroll: usize,
                  preview_scroll: usize,
                  cur_plan: &Option<Value>,
                  cur_err: &Option<String>,
                  hover_pos: (f32, f32)| {
        surf.clear(pal.bg);
        let pad = 16.0 * scale;
        let (h_asc, _, _) = text.line_metrics(16.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            pad as i32,
            pad as i32 + h_asc,
            (w as f32 - pad) as i32,
            i18n::tr("Edit shortcut"),
            16.0,
            scale,
            FontRole::UiBold,
            pal.select,
        );

        // KeyCaptureButton
        draw::fill_rrect(
            surf,
            lay.capture,
            6.0 * scale,
            if recording { pal.alt_row } else { pal.board },
            255,
        );
        draw::stroke_rrect(
            surf,
            lay.capture,
            6.0 * scale,
            2.0 * scale,
            if recording { pal.select } else { pal.key_edge_hi },
            255,
        );
        let cap_text = if recording {
            if !held_hint.is_empty() {
                held_hint.to_string()
            } else {
                i18n::tr("Press keys to record… (Esc to cancel)").to_string()
            }
        } else if !keysym.trim().is_empty() {
            format!(
                "{}: {}  ({})",
                i18n::tr("Shortcut"),
                combo::text(mods, Some(keysym.trim()), None),
                i18n::tr("click to change")
            )
        } else {
            i18n::tr("Press keys to record…").to_string()
        };
        let cap_tw = text.measure_width(&cap_text, 14.0, scale, FontRole::UiBold);
        let (c_asc, c_desc, _) = text.line_metrics(14.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            lay.capture.x as i32 + ((lay.capture.w as i32 - cap_tw) / 2).max(6),
            lay.capture.y as i32 + (lay.capture.h as i32 + c_asc - c_desc.abs()) / 2,
            lay.capture.right() as i32 - 6,
            &cap_text,
            14.0,
            scale,
            FontRole::UiBold,
            if recording { pal.select } else { pal.text },
        );

        // Advanced toggle link
        let adv_lbl = if show_adv {
            i18n::tr("Advanced: manual modifiers & keysym ▾")
        } else {
            i18n::tr("Advanced: manual modifiers & keysym ▸")
        };
        let (l_asc, l_desc, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            lay.adv_link.x as i32,
            lay.adv_link.y as i32 + (lay.adv_link.h as i32 + l_asc - l_desc.abs()) / 2,
            lay.adv_link.right() as i32,
            adv_lbl,
            13.0,
            scale,
            FontRole::UiRegular,
            pal.select,
        );

        if show_adv {
            let ky = lay.mod_checks[0].y as i32 + (lay.mod_checks[0].h as i32 + l_asc - l_desc.abs()) / 2;
            surf.draw_text(text, pad as i32, ky, (pad + 42.0 * scale) as i32, i18n::tr("Keys:"), 13.0, scale, FontRole::UiRegular, pal.text);
            for (i, &m) in combo::MODS.iter().enumerate() {
                draw_checkbox(surf, text, lay.mod_checks[i], combo::mod_text(m), mods.contains(m), scale, pal);
            }
            surf.draw_text(
                text,
                (lay.key_input.x - 14.0 * scale) as i32,
                ky,
                lay.key_input.x as i32,
                "+",
                13.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            draw_input(
                surf,
                text,
                lay.key_input,
                keysym,
                "key name (s, F5, Delete, XF86AudioMute ...)",
                focus == EditFocus::KeyInput,
                (scale, pal),
            );
        }

        // Action radio row
        let ay = lay.radios[0].y as i32 + (lay.radios[0].h as i32 + l_asc - l_desc.abs()) / 2;
        surf.draw_text(text, pad as i32, ay, (pad + 54.0 * scale) as i32, i18n::tr("Action:"), 13.0, scale, FontRole::UiRegular, pal.text);
        for (i, &(k, lbl)) in EDIT_KINDS.iter().enumerate() {
            let en = !(k == "key" && !mods.is_empty());
            draw_radio(surf, text, lay.radios[i], i18n::tr(lbl), kind_idx == i, en, (scale, pal));
        }

        // Action stack
        let dd_items = current_dd_items(kind_idx, app_search);
        match kind_idx {
            0 => {
                let app_ph = if i18n::active_locale() == "en" {
                    "Search installed apps…".to_string()
                } else {
                    format!("{}…", i18n::t(MsgKey::Search))
                };
                draw_input(
                    surf,
                    text,
                    lay.app_search,
                    app_search,
                    &app_ph,
                    focus == EditFocus::AppSearch,
                    (scale, pal),
                );
                let cur_lbl = dd_items.get(prog_idx).map(|x| x.0.as_str()).unwrap_or("(pick an app or type a command)");
                draw_combo_box(surf, text, lay.combo_box, cur_lbl, dropdown_open, scale, pal);
                draw_input(
                    surf,
                    text,
                    lay.cmd_input,
                    command_str,
                    "or type command line",
                    focus == EditFocus::CommandInput,
                    (scale, pal),
                );
            }
            1 => {
                let cur_lbl = shell_items.get(shell_idx).map(|x| x.0.as_str()).unwrap_or("");
                draw_combo_box(surf, text, lay.combo_box, cur_lbl, dropdown_open, scale, pal);
            }
            2 => {
                let cur_lbl = wm_items.get(wm_idx).map(|x| x.0.as_str()).unwrap_or("");
                draw_combo_box(surf, text, lay.combo_box, cur_lbl, dropdown_open, scale, pal);
            }
            3 => {
                let cur_lbl = remap_items.get(remap_idx).map(|x| x.0.as_str()).unwrap_or("");
                draw_combo_box(surf, text, lay.combo_box, cur_lbl, dropdown_open, scale, pal);
            }
            4 => {
                surf.draw_text(
                    text,
                    pad as i32,
                    (lay.radios[0].bottom() + 18.0 * scale) as i32,
                    (w as f32 - pad) as i32,
                    "The key does nothing (the binding stays, empty).",
                    13.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            _ => {
                surf.draw_text(
                    text,
                    pad as i32,
                    (lay.radios[0].bottom() + 18.0 * scale) as i32,
                    (w as f32 - pad) as i32,
                    "The desktop's default comes back for this combination.",
                    13.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        }

        // Summary box
        draw::fill_rrect(surf, lay.summary, 6.0 * scale, pal.board, 255);
        draw::stroke_rrect(surf, lay.summary, 6.0 * scale, scale, pal.board_line, 255);
        let sx = (lay.summary.x + 10.0 * scale) as i32;
        let smax = (lay.summary.right() - 10.0 * scale) as i32;
        if let Some(ref e) = cur_err {
            surf.draw_text(
                text,
                sx,
                (lay.summary.y + 22.0 * scale) as i32,
                smax,
                &format!("Not ready: {e}"),
                13.0,
                scale,
                FontRole::UiBold,
                pal.conflict,
            );
        } else if let Some(ref p) = cur_plan {
            let head = format!(
                "{} → {}",
                p.get("combo").and_then(Value::as_str).unwrap_or(""),
                p.get("action").map(plan::action_text).unwrap_or_default()
            );
            surf.draw_text(text, sx, (lay.summary.y + 21.0 * scale) as i32, smax, &head, 13.0, scale, FontRole::UiBold, pal.text);
            let (sub_col, sub_txt) = if p["safety"]["level"].as_str() == Some("red") {
                (
                    pal.conflict,
                    format!(
                        "Safety: {} (auto-reverts in {} s unless kept)",
                        p["safety"]["why"].as_str().unwrap_or(""),
                        p["safety"]["keep_or_revert_s"].as_u64().unwrap_or(15)
                    ),
                )
            } else if let Some(conf) = p.get("conflict").and_then(Value::as_array).filter(|c| !c.is_empty()) {
                let nms: Vec<&str> = conf.iter().filter_map(|x| x.get("label").and_then(Value::as_str)).collect();
                (pal.search, format!("Replaces existing: {}", nms.join(", ")))
            } else {
                (pal.text_dim, "Free shortcut — nothing replaced".into())
            };
            let el = text.elide_right(&sub_txt, smax - sx, 12.5, scale, FontRole::UiRegular);
            surf.draw_text(text, sx, (lay.summary.y + 42.0 * scale) as i32, smax, &el, 12.5, scale, FontRole::UiRegular, sub_col);
        }

        // Details toggle link
        let det_lbl = if show_details { "Details ▾" } else { "Details ▸" };
        surf.draw_text(
            text,
            lay.details_link.x as i32,
            lay.details_link.y as i32 + (lay.details_link.h as i32 + l_asc - l_desc.abs()) / 2,
            lay.details_link.right() as i32,
            det_lbl,
            13.0,
            scale,
            FontRole::UiRegular,
            pal.select,
        );

        // Preview browser when expanded
        if show_details && lay.preview.h > 20.0 {
            draw::fill_rrect(surf, lay.preview, 4.0 * scale, pal.board, 255);
            draw::stroke_rrect(surf, lay.preview, 4.0 * scale, scale, pal.board_line, 255);
            let lines = plan_preview_lines(cur_plan.as_ref(), cur_err.as_deref(), pal);
            let px0 = (lay.preview.x + 10.0 * scale) as i32;
            let pmax = (lay.preview.right() - 10.0 * scale) as i32;
            let line_h = (19.0 * scale) as i32;
            let mut flat: Vec<((u8, u8, u8), FontRole, String)> = Vec::new();
            for (col, bold, txt) in lines {
                let role = if bold { FontRole::UiBold } else { FontRole::UiRegular };
                for wl in wrap_lines(text, &txt, (pmax - px0).max(40), 12.5, scale, role) {
                    flat.push((col, role, wl));
                }
            }
            let vis = ((lay.preview.h - 14.0 * scale) as i32 / line_h.max(1)).max(1) as usize;
            preview_max.set(flat.len().saturating_sub(vis));
            let mut py = (lay.preview.y + 8.0 * scale) as i32 + l_asc;
            for (col, role, wl) in flat.iter().skip(preview_scroll) {
                if py > (lay.preview.bottom() - 6.0 * scale) as i32 {
                    break;
                }
                surf.draw_text(text, px0, py, pmax, wl, 12.5, scale, *role, *col);
                py += line_h;
            }
        }

        // Bottom buttons
        let apply_ok = can_apply(cur_plan);
        draw_button(
            surf,
            text,
            lay.apply_btn,
            i18n::t(MsgKey::Apply),
            scale,
            pal,
            (apply_ok, lay.apply_btn.contains(hover_pos.0, hover_pos.1), apply_ok),
        );
        draw_button(
            surf,
            text,
            lay.close_btn,
            i18n::t(MsgKey::Close),
            scale,
            pal,
            (false, lay.close_btn.contains(hover_pos.0, hover_pos.1), true),
        );

        // Open dropdown popup overlay
        if dropdown_open && !dd_items.is_empty() {
            let row_h = (26.0 * scale) as i32;
            let max_rows = ((lay.dropdown_box.h as i32) / row_h).max(1) as usize;
            let vis = dd_items.len().min(max_rows);
            let box_r = RectF::new(
                lay.dropdown_box.x,
                lay.dropdown_box.y,
                lay.dropdown_box.w,
                (vis as i32 * row_h + 4) as f32,
            );
            draw::fill_rrect(surf, box_r, 4.0 * scale, pal.key_bottom, 255);
            draw::stroke_rrect(surf, box_r, 4.0 * scale, scale, pal.select, 255);
            let cur_sel = match kind_idx {
                0 => prog_idx,
                1 => shell_idx,
                2 => wm_idx,
                3 => remap_idx,
                _ => 0,
            };
            for (vi, (lbl, _)) in dd_items.iter().enumerate().skip(dropdown_scroll).take(vis) {
                let ry = box_r.y + 2.0 + ((vi - dropdown_scroll) as i32 * row_h) as f32;
                let row_r = RectF::new(box_r.x + 2.0, ry, box_r.w - 4.0, row_h as f32);
                if vi == cur_sel || row_r.contains(hover_pos.0, hover_pos.1) {
                    surf.fill_rect(row_r.x as i32, row_r.y as i32, row_r.w as i32, row_r.h as i32, pal.sel_row);
                }
                let el = text.elide_right(lbl, (row_r.w - 14.0 * scale) as i32, 12.5, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    (row_r.x + 8.0 * scale) as i32,
                    ry as i32 + (row_h + l_asc - l_desc.abs()) / 2,
                    row_r.right() as i32 - 4,
                    &el,
                    12.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        }
    };

    let mut lay = build_layout(text, w, h, show_adv, show_details, kind_idx);
    render(
        &mut surf, text, w, h, &lay, &mods, &keysym, recording, &held_hint, show_adv,
        show_details, focus, kind_idx, &app_search, &command_str, prog_idx, shell_idx,
        wm_idx, remap_idx, dropdown_open, dropdown_scroll, preview_scroll, &cur_plan, &cur_err,
        hover_pos,
    );
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, depth);
    let _ = conn.flush();

    let mut outcome: Option<Value> = None;
    let mut dirty = false;

    'dlg: loop {
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => break 'dlg,
            };
            match ev {
                Event::Expose(e) => {
                    if e.window == parent {
                        on_host_expose();
                    } else if e.window == win.window && e.count == 0 {
                        let _ = surf.present(conn, win.window, win.gc, depth);
                    }
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    let nw = (e.width as u32).max(1);
                    let nh = (e.height as u32).max(1);
                    if nw != w || nh != h {
                        w = nw;
                        h = nh;
                        surf.ensure_size(conn, w, h);
                        lay = build_layout(text, w, h, show_adv, show_details, kind_idx);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'dlg;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    hover_pos = (m.event_x as f32, m.event_y as f32);
                    let is_text = (show_adv && lay.key_input.contains(hover_pos.0, hover_pos.1))
                        || (kind_idx == 0
                            && (lay.app_search.contains(hover_pos.0, hover_pos.1)
                                || lay.cmd_input.contains(hover_pos.0, hover_pos.1)));
                    let is_ptr = lay.capture.contains(hover_pos.0, hover_pos.1)
                        || lay.adv_link.contains(hover_pos.0, hover_pos.1)
                        || lay.details_link.contains(hover_pos.0, hover_pos.1)
                        || lay.apply_btn.contains(hover_pos.0, hover_pos.1)
                        || lay.close_btn.contains(hover_pos.0, hover_pos.1)
                        || (kind_idx <= 3 && lay.combo_box.contains(hover_pos.0, hover_pos.1));
                    cursors.set(
                        conn,
                        win.window,
                        if is_text {
                            CursorKind::Text
                        } else if is_ptr {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        },
                    );
                    dirty = true;
                }
                Event::ButtonPress(bp) if bp.event == win.window => {
                    let px = bp.event_x as f32;
                    let py = bp.event_y as f32;
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if dropdown_open {
                            let len = current_dd_items(kind_idx, &app_search).len();
                            if dir > 0 {
                                dropdown_scroll = dropdown_scroll.saturating_sub(1);
                            } else {
                                dropdown_scroll = (dropdown_scroll + 1).min(len.saturating_sub(1));
                            }
                            dirty = true;
                        } else if show_details && lay.preview.contains(px, py) {
                            if dir > 0 {
                                preview_scroll = preview_scroll.saturating_sub(1);
                            } else {
                                preview_scroll = (preview_scroll + 1).min(preview_max.get());
                            }
                            dirty = true;
                        }
                        continue;
                    }
                    if bp.detail != 1 {
                        continue;
                    }
                    if dropdown_open {
                        let dd_items = current_dd_items(kind_idx, &app_search);
                        let row_h = (26.0 * scale) as i32;
                        let max_rows = ((lay.dropdown_box.h as i32) / row_h).max(1) as usize;
                        let vis = dd_items.len().min(max_rows);
                        let box_r = RectF::new(
                            lay.dropdown_box.x,
                            lay.dropdown_box.y,
                            lay.dropdown_box.w,
                            (vis as i32 * row_h + 4) as f32,
                        );
                        if box_r.contains(px, py) {
                            let idx = dropdown_scroll + ((py - box_r.y - 2.0).max(0.0) as i32 / row_h) as usize;
                            if idx < dd_items.len() {
                                match kind_idx {
                                    0 => {
                                        prog_idx = idx;
                                        if !dd_items[idx].1.is_empty() {
                                            command_str = dd_items[idx].1.clone();
                                        }
                                    }
                                    1 => shell_idx = idx,
                                    2 => wm_idx = idx,
                                    3 => remap_idx = idx,
                                    _ => {}
                                }
                                (cur_plan, cur_err) = compute_plan(&mods, &keysym, kind_idx, &command_str, shell_idx, wm_idx, remap_idx);
                            }
                        }
                        dropdown_open = false;
                        dirty = true;
                        continue;
                    }

                    focus = EditFocus::None;
                    if lay.capture.contains(px, py) {
                        recording = !recording;
                        held_hint.clear();
                        dirty = true;
                    } else if lay.adv_link.contains(px, py) {
                        recording = false;
                        show_adv = !show_adv;
                        lay = build_layout(text, w, h, show_adv, show_details, kind_idx);
                        dirty = true;
                    } else if lay.details_link.contains(px, py) {
                        recording = false;
                        show_details = !show_details;
                        lay = build_layout(text, w, h, show_adv, show_details, kind_idx);
                        dirty = true;
                    } else if lay.close_btn.contains(px, py) {
                        break 'dlg;
                    } else if lay.apply_btn.contains(px, py) && can_apply(&cur_plan) {
                        outcome = cur_plan.clone();
                        break 'dlg;
                    } else if show_adv && lay.key_input.contains(px, py) {
                        recording = false;
                        focus = EditFocus::KeyInput;
                        dirty = true;
                    } else if kind_idx == 0 && lay.app_search.contains(px, py) {
                        recording = false;
                        focus = EditFocus::AppSearch;
                        dirty = true;
                    } else if kind_idx == 0 && lay.cmd_input.contains(px, py) {
                        recording = false;
                        focus = EditFocus::CommandInput;
                        dirty = true;
                    } else if kind_idx <= 3 && lay.combo_box.contains(px, py) {
                        recording = false;
                        dropdown_open = true;
                        dropdown_scroll = 0;
                        dirty = true;
                    } else {
                        if show_adv {
                            for (i, &m) in combo::MODS.iter().enumerate() {
                                if lay.mod_checks[i].contains(px, py) {
                                    recording = false;
                                    mods.toggle(m);
                                    if !mods.is_empty() && kind_idx == 3 {
                                        kind_idx = 1;
                                        lay = build_layout(text, w, h, show_adv, show_details, kind_idx);
                                    }
                                    (cur_plan, cur_err) = compute_plan(&mods, &keysym, kind_idx, &command_str, shell_idx, wm_idx, remap_idx);
                                    dirty = true;
                                }
                            }
                        }
                        for (i, &(k, _)) in EDIT_KINDS.iter().enumerate() {
                            if lay.radios[i].contains(px, py) {
                                if k == "key" && !mods.is_empty() {
                                    continue;
                                }
                                recording = false;
                                kind_idx = i;
                                lay = build_layout(text, w, h, show_adv, show_details, kind_idx);
                                (cur_plan, cur_err) = compute_plan(&mods, &keysym, kind_idx, &command_str, shell_idx, wm_idx, remap_idx);
                                dirty = true;
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == win.window => {
                    let g0 = pkeys.group0_keysym(kp.detail);
                    if recording {
                        if g0 == XK_ESCAPE && !kp.state.contains(KeyButMask::CONTROL) && !kp.state.contains(KeyButMask::MOD1) && !kp.state.contains(KeyButMask::SHIFT) && !kp.state.contains(KeyButMask::MOD4) {
                            recording = false;
                            held_hint.clear();
                            dirty = true;
                            continue;
                        }
                        let (cap_mods, cap_sym) = x11_event_to_combo(&kp, &pkeys);
                        if let Some(sym) = cap_sym {
                            mods = cap_mods;
                            keysym = sym;
                            recording = false;
                            held_hint.clear();
                            if !mods.is_empty() && kind_idx == 3 {
                                kind_idx = 1;
                                lay = build_layout(text, w, h, show_adv, show_details, kind_idx);
                            }
                            (cur_plan, cur_err) = compute_plan(&mods, &keysym, kind_idx, &command_str, shell_idx, wm_idx, remap_idx);
                            dirty = true;
                        } else {
                            let held: Vec<&str> = combo::MODS
                                .iter()
                                .filter(|&&m| cap_mods.contains(m))
                                .map(|&m| combo::mod_text(m))
                                .collect();
                            held_hint = if held.is_empty() {
                                String::new()
                            } else {
                                format!("{} + …", held.join(" + "))
                            };
                            dirty = true;
                        }
                        continue;
                    }

                    if g0 == XK_ESCAPE {
                        if dropdown_open {
                            dropdown_open = false;
                            dirty = true;
                        } else {
                            break 'dlg;
                        }
                        continue;
                    }
                    if focus != EditFocus::None {
                        let target = match focus {
                            EditFocus::KeyInput => &mut keysym,
                            EditFocus::AppSearch => &mut app_search,
                            EditFocus::CommandInput => &mut command_str,
                            EditFocus::None => unreachable!(),
                        };
                        if g0 == 0xff08 {
                            // BackSpace
                            target.pop();
                        } else if let Some(ch) = key_event_ascii(&kp, &pkeys) {
                            target.push(ch);
                        }
                        if focus == EditFocus::AppSearch {
                            let fp = filtered_progs(&app_search);
                            if !app_search.trim().is_empty() && fp.len() > 1 {
                                prog_idx = 1;
                                command_str = fp[1].1.clone();
                            } else {
                                prog_idx = 0;
                            }
                        }
                        (cur_plan, cur_err) = compute_plan(&mods, &keysym, kind_idx, &command_str, shell_idx, wm_idx, remap_idx);
                        dirty = true;
                    } else if g0 == XK_RETURN && can_apply(&cur_plan) {
                        outcome = cur_plan.clone();
                        break 'dlg;
                    }
                }
                _ => {}
            }
        }
        if dirty {
            render(
                &mut surf, text, w, h, &lay, &mods, &keysym, recording, &held_hint, show_adv,
                show_details, focus, kind_idx, &app_search, &command_str, prog_idx, shell_idx,
                wm_idx, remap_idx, dropdown_open, dropdown_scroll, preview_scroll, &cur_plan,
                &cur_err, hover_pos,
            );
            let _ = surf.present(conn, win.window, win.gc, depth);
            dirty = false;
        }
        let _ = poll_x11_ms(conn, -1);
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_host_expose();
    outcome
}

/// Read-only dry-run plan dialog (Restore default / Restore all). Returns `true` if user clicked Apply.
#[allow(clippy::too_many_arguments)]
pub fn show_plan_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    pal: Palette,
    title: &str,
    lines: &[((u8, u8, u8), bool, String)],
    allowed: bool,
    on_host_expose: &mut dyn FnMut(),
) -> bool {
    let mut w = (760.0 * scale).round() as u32;
    let mut h = (520.0 * scale).round() as u32;
    let (x, y, cw, ch) = center_over_parent(conn, screen_num, parent, w, h);
    w = cw;
    h = ch;
    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::POINTER_MOTION;
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn, screen_num, x, y, w, h, (460.0 * scale) as u32, (280.0 * scale) as u32, None, mask,
    ) else {
        return false;
    };
    set_transient(conn, win.window, parent);
    window_geom::set_window_title(conn, win.window, title);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);
    let depth = conn.setup().roots[screen_num].root_depth;
    let (writes_ok, _) = gate::writes_allowed(false);
    let apply_ok = allowed && writes_ok;
    let mut scroll = 0usize;
    let scroll_max = std::cell::Cell::new(0usize);
    let mut hover = (-1.0f32, -1.0f32);

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, w: u32, h: u32, scroll: usize, hover: (f32, f32)| -> (RectF, RectF) {
        surf.clear(pal.bg);
        let pad = 16.0 * scale;
        let btn_h = 30.0 * scale;
        let box_r = RectF::new(pad, pad, w as f32 - 2.0 * pad, h as f32 - 3.0 * pad - btn_h);
        draw::fill_rrect(surf, box_r, 4.0 * scale, pal.board, 255);
        draw::stroke_rrect(surf, box_r, 4.0 * scale, scale, pal.board_line, 255);

        let (asc, _, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);
        let px0 = (box_r.x + 12.0 * scale) as i32;
        let pmax = (box_r.right() - 12.0 * scale) as i32;
        let line_h = (20.0 * scale) as i32;
        let mut flat: Vec<((u8, u8, u8), FontRole, String)> = Vec::new();
        for (col, bold, txt) in lines {
            let role = if *bold { FontRole::UiBold } else { FontRole::UiRegular };
            for wl in wrap_lines(text, txt, (pmax - px0).max(60), 13.0, scale, role) {
                flat.push((*col, role, wl));
            }
        }
        let vis = ((box_r.h - 18.0 * scale) as i32 / line_h.max(1)).max(1) as usize;
        scroll_max.set(flat.len().saturating_sub(vis));
        let mut py = (box_r.y + 10.0 * scale) as i32 + asc;
        for (col, role, wl) in flat.iter().skip(scroll) {
            if py > (box_r.bottom() - 8.0 * scale) as i32 {
                break;
            }
            surf.draw_text(text, px0, py, pmax, wl, 13.0, scale, *role, *col);
            py += line_h;
        }

        let close_lbl = i18n::t(MsgKey::Close);
        let apply_lbl = i18n::t(MsgKey::Apply);
        let close_w = (text.measure_width(close_lbl, 13.0, scale, FontRole::UiRegular) as f32
            + 26.0 * scale)
            .max(84.0 * scale);
        let apply_w = (text.measure_width(apply_lbl, 13.0, scale, FontRole::UiBold) as f32
            + 26.0 * scale)
            .max(88.0 * scale);
        let by = h as f32 - pad - btn_h;
        let close_r = RectF::new(w as f32 - pad - close_w, by, close_w, btn_h);
        let apply_r = RectF::new(close_r.x - 8.0 * scale - apply_w, by, apply_w, btn_h);
        draw_button(surf, text, apply_r, apply_lbl, scale, pal, (apply_ok, apply_r.contains(hover.0, hover.1), apply_ok));
        draw_button(surf, text, close_r, close_lbl, scale, pal, (false, close_r.contains(hover.0, hover.1), true));
        (apply_r, close_r)
    };

    let (mut apply_r, mut close_r) = render(&mut surf, text, w, h, scroll, hover);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, depth);
    let _ = conn.flush();

    let mut accepted = false;
    let mut dirty = false;
    'pl: loop {
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => break 'pl,
            };
            match ev {
                Event::Expose(e) => {
                    if e.window == parent {
                        on_host_expose();
                    } else if e.window == win.window && e.count == 0 {
                        let _ = surf.present(conn, win.window, win.gc, depth);
                    }
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    let nw = (e.width as u32).max(1);
                    let nh = (e.height as u32).max(1);
                    if nw != w || nh != h {
                        w = nw;
                        h = nh;
                        surf.ensure_size(conn, w, h);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'pl;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    hover = (m.event_x as f32, m.event_y as f32);
                    dirty = true;
                }
                Event::ButtonPress(bp) if bp.event == win.window => {
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if dir > 0 {
                            scroll = scroll.saturating_sub(1);
                        } else {
                            scroll = (scroll + 1).min(scroll_max.get());
                        }
                        dirty = true;
                        continue;
                    }
                    if bp.detail == 1 {
                        let (px, py) = (bp.event_x as f32, bp.event_y as f32);
                        if close_r.contains(px, py) {
                            break 'pl;
                        } else if apply_r.contains(px, py) && apply_ok {
                            accepted = true;
                            break 'pl;
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == win.window => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    if sym == XK_ESCAPE {
                        break 'pl;
                    } else if sym == XK_UP {
                        scroll = scroll.saturating_sub(1);
                        dirty = true;
                    } else if sym == XK_DOWN {
                        scroll = (scroll + 1).min(scroll_max.get());
                        dirty = true;
                    }
                }
                _ => {}
            }
        }
        if dirty {
            (apply_r, close_r) = render(&mut surf, text, w, h, scroll, hover);
            let _ = surf.present(conn, win.window, win.gc, depth);
            dirty = false;
        }
        let _ = poll_x11_ms(conn, -1);
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_host_expose();
    accepted
}

/// 15 s Keep-or-Revert safety countdown dialog. Returns `true` ONLY if user clicks "Keep changes".
#[allow(clippy::too_many_arguments)]
pub fn show_keep_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    pal: Palette,
    seconds: u32,
    what: &str,
    on_host_expose: &mut dyn FnMut(),
) -> bool {
    let w = (460.0 * scale).round() as u32;
    let h = (190.0 * scale).round() as u32;
    let (x, y, cw, ch) = center_over_parent(conn, screen_num, parent, w, h);
    let mask = EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION;
    let Ok(win) = window_geom::create_zero_flicker_window(conn, screen_num, x, y, cw, ch, cw, ch, None, mask) else {
        return false;
    };
    set_transient(conn, win.window, parent);
    window_geom::set_window_title(conn, win.window, "Keep these key changes?");
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let pkeys = PhysicalKeys::from_connection(conn);
    let depth = conn.setup().roots[screen_num].root_depth;
    let mut left = seconds.max(1);
    let mut last_tick = Instant::now();
    let mut hover = (-1.0f32, -1.0f32);

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, left: u32, hover: (f32, f32)| -> (RectF, RectF) {
        surf.clear(pal.bg);
        let pad = 16.0 * scale;
        let (h_asc, _, _) = text.line_metrics(16.0, scale, FontRole::UiBold);
        surf.draw_text(text, pad as i32, pad as i32 + h_asc, cw as i32 - pad as i32, i18n::tr("Keep these key changes?"), 16.0, scale, FontRole::UiBold, pal.select);
        let el = text.elide_right(what, cw as i32 - (2.0 * pad) as i32, 13.0, scale, FontRole::UiRegular);
        surf.draw_text(text, pad as i32, (pad + 48.0 * scale) as i32, cw as i32 - pad as i32, &el, 13.0, scale, FontRole::UiRegular, pal.text);
        let msg = i18n::tr("The change is undone by itself in {s} s unless you keep it.").replace("{s}", &left.to_string());
        surf.draw_text(text, pad as i32, (pad + 80.0 * scale) as i32, cw as i32 - pad as i32, &msg, 13.0, scale, FontRole::UiBold, pal.conflict);

        let btn_h = 30.0 * scale;
        let by = ch as f32 - pad - btn_h;
        let keep_lbl = i18n::tr("Keep changes");
        let undo_lbl = i18n::tr("Undo now");
        let undo_w = (text.measure_width(undo_lbl, 13.0, scale, FontRole::UiBold) as f32 + 24.0 * scale).max(104.0 * scale);
        let keep_w = (text.measure_width(keep_lbl, 13.0, scale, FontRole::UiRegular) as f32 + 24.0 * scale).max(122.0 * scale);
        let undo_r = RectF::new(cw as f32 - pad - undo_w, by, undo_w, btn_h);
        let keep_r = RectF::new(undo_r.x - 8.0 * scale - keep_w, by, keep_w, btn_h);
        draw_button(surf, text, keep_r, keep_lbl, scale, pal, (false, keep_r.contains(hover.0, hover.1), true));
        draw_button(surf, text, undo_r, undo_lbl, scale, pal, (true, undo_r.contains(hover.0, hover.1), true));
        (keep_r, undo_r)
    };

    let (mut keep_r, mut undo_r) = render(&mut surf, text, left, hover);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, depth);
    let _ = conn.flush();

    let mut keep = false;
    let mut dirty = false;
    'kp: loop {
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => break 'kp,
            };
            match ev {
                Event::Expose(e) => {
                    if e.window == parent {
                        on_host_expose();
                    } else if e.window == win.window && e.count == 0 {
                        let _ = surf.present(conn, win.window, win.gc, depth);
                    }
                }
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'kp;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    hover = (m.event_x as f32, m.event_y as f32);
                    dirty = true;
                }
                Event::ButtonPress(bp) if bp.event == win.window && bp.detail == 1 => {
                    let (px, py) = (bp.event_x as f32, bp.event_y as f32);
                    if keep_r.contains(px, py) {
                        keep = true;
                        break 'kp;
                    } else if undo_r.contains(px, py) {
                        break 'kp;
                    }
                }
                Event::KeyPress(kp) if kp.event == win.window => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    // Default button is Undo now (Enter or Esc reverts safely!)
                    if sym == XK_ESCAPE || sym == XK_RETURN {
                        break 'kp;
                    }
                }
                _ => {}
            }
        }
        if last_tick.elapsed() >= Duration::from_secs(1) {
            last_tick = Instant::now();
            left = left.saturating_sub(1);
            if left == 0 {
                break 'kp;
            }
            dirty = true;
        }
        if dirty {
            (keep_r, undo_r) = render(&mut surf, text, left, hover);
            let _ = surf.present(conn, win.window, win.gc, depth);
            dirty = false;
        }
        let to_tick = Duration::from_secs(1).saturating_sub(last_tick.elapsed());
        let _ = poll_x11_ms(conn, to_tick.as_millis() as i32 + 1);
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_host_expose();
    keep
}

pub enum OverlayDialogAction {
    Closed,
    BindKey,
    ShowNow,
}

#[allow(clippy::too_many_arguments)]
pub fn show_overlay_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    pal: Palette,
    result: &CollectResult,
    on_host_expose: &mut dyn FnMut(),
) -> OverlayDialogAction {
    let w = (640.0 * scale).round() as u32;
    let h = (330.0 * scale).round() as u32;
    let (x, y, cw, ch) = center_over_parent(conn, screen_num, parent, w, h);
    let mask = EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION;
    let Ok(win) = window_geom::create_zero_flicker_window(conn, screen_num, x, y, cw, ch, cw, ch, None, mask) else {
        return OverlayDialogAction::Closed;
    };
    set_transient(conn, win.window, parent);
    window_geom::set_window_title(conn, win.window, "Key overlay");
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let mut wheel = WheelCoalescer::new();
    let pkeys = PhysicalKeys::from_connection(conn);
    let depth = conn.setup().roots[screen_num].root_depth;

    let mut cfg = overlay::settings();
    let (writes_ok, why_not) = gate::writes_allowed(false);
    let bound_list = overlay::bound_keys(result);
    let bound_line = format!(
        "Shown by: {}",
        if bound_list.is_empty() {
            "no key yet (pick one with Bind a key)".to_string()
        } else {
            bound_list.join(", ")
        }
    );
    let mut msg = String::new();
    let mut hover = (-1.0f32, -1.0f32);

    struct OvRects {
        toggle_rb: RectF,
        hold_rb: RectF,
        spin_box: RectF,
        spin_up: RectF,
        spin_dn: RectF,
        bind_b: RectF,
        show_b: RectF,
        save_b: RectF,
        close_b: RectF,
    }

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, cfg: &OverlaySettings, msg: &str, hover: (f32, f32)| -> OvRects {
        surf.clear(pal.bg);
        let pad = 16.0 * scale;
        let (h_asc, _, _) = text.line_metrics(16.0, scale, FontRole::UiBold);
        surf.draw_text(text, pad as i32, pad as i32 + h_asc, cw as i32 - pad as i32, i18n::tr("Key overlay (cheat sheet)"), 16.0, scale, FontRole::UiBold, pal.select);
        surf.draw_text(text, pad as i32, (pad + 44.0 * scale) as i32, cw as i32 - pad as i32, i18n::tr("A see-through keyboard over the desktop with the bindings of the modifiers you hold."), 12.5, scale, FontRole::UiRegular, pal.text);
        surf.draw_text(text, pad as i32, (pad + 64.0 * scale) as i32, cw as i32 - pad as i32, i18n::tr("It never takes the keyboard or the mouse and never shows over a full-screen game."), 12.5, scale, FontRole::UiRegular, pal.text);
        surf.draw_text(text, pad as i32, (pad + 94.0 * scale) as i32, cw as i32 - pad as i32, &bound_line, 13.0, scale, FontRole::UiBold, pal.text);

        let ry = pad + 114.0 * scale;
        let toggle_rb = RectF::new(pad, ry, 310.0 * scale, 26.0 * scale);
        let hold_rb = RectF::new(pad + 318.0 * scale, ry, 280.0 * scale, 26.0 * scale);
        draw_radio(surf, text, toggle_rb, i18n::tr("Toggle: the key shows it, again hides it"), cfg.mode == "toggle", true, (scale, pal));
        draw_radio(surf, text, hold_rb, i18n::tr("Hold: shown while keys are held"), cfg.mode == "hold", true, (scale, pal));

        let sy = ry + 38.0 * scale;
        surf.draw_text(text, pad as i32, (sy + 19.0 * scale) as i32, cw as i32 - pad as i32, i18n::tr("Hide after (toggle mode, no key held):"), 13.0, scale, FontRole::UiRegular, pal.text);
        let spin_box = RectF::new(pad + 265.0 * scale, sy, 110.0 * scale, 28.0 * scale);
        draw::fill_rrect(surf, spin_box, 4.0 * scale, pal.key_bottom, 255);
        draw::stroke_rrect(surf, spin_box, 4.0 * scale, scale, pal.key_edge, 255);
        let btn_w = 24.0 * scale;
        let spin_up = RectF::new(spin_box.right() - btn_w, spin_box.y, btn_w, spin_box.h * 0.5);
        let spin_dn = RectF::new(spin_box.right() - btn_w, spin_box.y + spin_box.h * 0.5, btn_w, spin_box.h * 0.5);
        surf.fill_rect(spin_up.x as i32, spin_up.y as i32 + 1, spin_up.w as i32 - 1, spin_up.h as i32 - 1, if spin_up.contains(hover.0, hover.1) { pal.sel_row } else { pal.key_top });
        surf.fill_rect(spin_dn.x as i32, spin_dn.y as i32, spin_dn.w as i32 - 1, spin_dn.h as i32 - 1, if spin_dn.contains(hover.0, hover.1) { pal.sel_row } else { pal.key_top });
        surf.draw_text(text, (spin_box.x + 10.0 * scale) as i32, (spin_box.y + 19.0 * scale) as i32, spin_up.x as i32, &format!("{} s", cfg.idle_s), 13.0, scale, FontRole::UiRegular, pal.text);
        surf.draw_text(text, (spin_up.x + 7.0 * scale) as i32, (spin_up.y + 12.0 * scale) as i32, spin_up.right() as i32, "▲", 9.0, scale, FontRole::UiRegular, pal.text);
        surf.draw_text(text, (spin_dn.x + 7.0 * scale) as i32, (spin_dn.y + 11.0 * scale) as i32, spin_dn.right() as i32, "▼", 9.0, scale, FontRole::UiRegular, pal.text);

        let ay = sy + 44.0 * scale;
        let bind_lbl = i18n::tr("Bind a key…");
        let show_lbl = i18n::tr("Show it now");
        let bind_w = (text.measure_width(bind_lbl, 13.0, scale, FontRole::UiRegular) as f32 + 24.0 * scale).max(118.0 * scale);
        let show_w = (text.measure_width(show_lbl, 13.0, scale, FontRole::UiRegular) as f32 + 24.0 * scale).max(118.0 * scale);
        let bind_b = RectF::new(pad, ay, bind_w, 30.0 * scale);
        let show_b = RectF::new(bind_b.right() + 10.0 * scale, ay, show_w, 30.0 * scale);
        draw_button(surf, text, bind_b, bind_lbl, scale, pal, (false, bind_b.contains(hover.0, hover.1), writes_ok));
        draw_button(surf, text, show_b, show_lbl, scale, pal, (false, show_b.contains(hover.0, hover.1), true));

        if !msg.is_empty() {
            surf.draw_text(text, pad as i32, (ay + 50.0 * scale) as i32, cw as i32 - pad as i32, msg, 12.5, scale, FontRole::UiRegular, pal.select);
        } else if !writes_ok {
            let el = text.elide_right(&why_not, cw as i32 - (2.0 * pad) as i32, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(text, pad as i32, (ay + 50.0 * scale) as i32, cw as i32 - pad as i32, &el, 11.5, scale, FontRole::UiRegular, pal.text_dim);
        }

        let btn_h = 30.0 * scale;
        let by = ch as f32 - pad - btn_h;
        let close_lbl = i18n::t(MsgKey::Close);
        let save_lbl = i18n::t(MsgKey::Save);
        let close_w = (text.measure_width(close_lbl, 13.0, scale, FontRole::UiRegular) as f32
            + 26.0 * scale)
            .max(84.0 * scale);
        let save_w = (text.measure_width(save_lbl, 13.0, scale, FontRole::UiBold) as f32
            + 26.0 * scale)
            .max(84.0 * scale);
        let close_b = RectF::new(cw as f32 - pad - close_w, by, close_w, btn_h);
        let save_b = RectF::new(close_b.x - 8.0 * scale - save_w, by, save_w, btn_h);
        draw_button(surf, text, save_b, save_lbl, scale, pal, (writes_ok, save_b.contains(hover.0, hover.1), writes_ok));
        draw_button(surf, text, close_b, close_lbl, scale, pal, (false, close_b.contains(hover.0, hover.1), true));

        OvRects { toggle_rb, hold_rb, spin_box, spin_up, spin_dn, bind_b, show_b, save_b, close_b }
    };

    let mut r = render(&mut surf, text, &cfg, &msg, hover);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, depth);
    let _ = conn.flush();

    let mut action = OverlayDialogAction::Closed;
    let mut dirty = false;
    'ov: loop {
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => break 'ov,
            };
            match ev {
                Event::Expose(e) => {
                    if e.window == parent {
                        on_host_expose();
                    } else if e.window == win.window && e.count == 0 {
                        let _ = surf.present(conn, win.window, win.gc, depth);
                    }
                }
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'ov;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    hover = (m.event_x as f32, m.event_y as f32);
                    dirty = true;
                }
                Event::ButtonPress(bp) if bp.event == win.window => {
                    let (px, py) = (bp.event_x as f32, bp.event_y as f32);
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if r.spin_box.contains(px, py) && wheel.accept(dir, bp.time) {
                            cfg.idle_s = if dir < 0 {
                                (cfg.idle_s + 1).min(600)
                            } else {
                                cfg.idle_s.saturating_sub(1).max(3)
                            };
                            dirty = true;
                        }
                        continue;
                    }
                    if bp.detail != 1 {
                        continue;
                    }
                    if r.toggle_rb.contains(px, py) {
                        cfg.mode = "toggle".into();
                        dirty = true;
                    } else if r.hold_rb.contains(px, py) {
                        cfg.mode = "hold".into();
                        dirty = true;
                    } else if r.spin_up.contains(px, py) {
                        cfg.idle_s = (cfg.idle_s + 1).min(600);
                        dirty = true;
                    } else if r.spin_dn.contains(px, py) {
                        cfg.idle_s = cfg.idle_s.saturating_sub(1).max(3);
                        dirty = true;
                    } else if r.bind_b.contains(px, py) && writes_ok {
                        action = OverlayDialogAction::BindKey;
                        break 'ov;
                    } else if r.show_b.contains(px, py) {
                        action = OverlayDialogAction::ShowNow;
                        break 'ov;
                    } else if r.save_b.contains(px, py) && writes_ok {
                        match overlay::save_settings(&cfg) {
                            Ok(saved) => {
                                cfg = saved;
                                msg = "Saved.".into();
                            }
                            Err(e) => msg = e,
                        }
                        dirty = true;
                    } else if r.close_b.contains(px, py) {
                        break 'ov;
                    }
                }
                Event::KeyPress(kp)
                    if kp.event == win.window && pkeys.group0_keysym(kp.detail) == XK_ESCAPE =>
                {
                    break 'ov;
                }
                _ => {}
            }
        }
        if dirty {
            r = render(&mut surf, text, &cfg, &msg, hover);
            let _ = surf.present(conn, win.window, win.gc, depth);
            dirty = false;
        }
        let _ = poll_x11_ms(conn, -1);
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    on_host_expose();
    action
}
