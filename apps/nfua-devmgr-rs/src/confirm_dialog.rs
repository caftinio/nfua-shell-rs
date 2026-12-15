//! Native 200% HiDPI modal dialogs for Disable Device confirmation (with red risks, typed
//! confirmation word `"disable"`, optional network-share unmount checkbox) and the 15-second
//! Keep-or-Revert countdown for keyboard/mouse devices — matching `nfua-devmgr/disable.py`.

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, InputFocus, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use nfua_common_rs::i18n;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN, XK_SPACE, XK_TAB,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom;

use crate::devctl::{Assessment, DISABLE_WARNING, PERSIST_NOTE, REVERT_SECONDS, TYPED_WORD};
use crate::icons::IconCache;
use crate::theme::Palette;
use crate::ui::{draw_ellipsized, fill_round_rect, stroke_round_rect};

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmResult {
    Accepted { unmount_network: bool },
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepResult {
    Keep,
    Revert,
    TimedOut,
}

#[derive(Debug, Clone, Copy, Default)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

fn px(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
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

fn sentence_bullet(s: &str) -> String {
    let mut chars = s.chars();
    let cap = match chars.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
        None => String::new(),
    };
    if cap.ends_with('.') {
        format!("•  {cap}")
    } else {
        format!("•  {cap}.")
    }
}

fn setup_modal_atoms(conn: &RustConnection, win: Window, parent: Window, title: &str) {
    window_geom::set_window_title(conn, win, title);
    window_geom::set_wm_class(conn, win, "nfua-devmgr", "nfua-devmgr");
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );
    if let (Some(a_type), Some(a_dlg)) = (
        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE").ok().and_then(|c| c.reply().ok()),
        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DIALOG").ok().and_then(|c| c.reply().ok()),
    ) {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            a_type.atom,
            AtomEnum::ATOM,
            &[a_dlg.atom],
        );
    }
}

fn center_over_parent(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    w: u32,
    h: u32,
) -> (i32, i32) {
    let root = conn.setup().roots[screen_num].root;
    if let Some((px0, py0, pw, ph)) = window_geom::query_outer_geometry(conn, root, parent) {
        let cx = px0 + (pw as i32 - w as i32) / 2;
        let cy = py0 + (ph as i32 - h as i32) / 2;
        let (x, y, _, _) = window_geom::clamp_client_to_workarea(conn, screen_num, cx, cy, w, h, w, h);
        return (x, y);
    }
    let scr = &conn.setup().roots[screen_num];
    let cx = (scr.width_in_pixels as i32 - w as i32) / 2;
    let cy = (scr.height_in_pixels as i32 - h as i32) / 2;
    (cx.max(20), cy.max(20))
}

#[allow(clippy::too_many_arguments)]
pub fn show_confirm_disable_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut IconCache,
    pal: &Palette,
    scale: f32,
    dev_name: &str,
    assess: &Assessment,
    mut on_host_expose: impl FnMut(),
) -> ConfirmResult {
    let lpx = 12.0f32;
    let line_h = px(17, scale);
    let pad = px(12, scale);
    let icon_sz = px(32, scale);
    let col_x = pad + icon_sz + px(12, scale);
    let dlg_w = px(460, scale);
    let text_w = dlg_w - col_x - pad;

    let reds: Vec<&str> = assess
        .risks
        .iter()
        .filter(|r| r.red)
        .map(|r| r.text.as_str())
        .collect();
    let plains: Vec<&str> = assess
        .risks
        .iter()
        .filter(|r| !r.red)
        .map(|r| r.text.as_str())
        .collect();

    // Pre-wrap text blocks to compute exact dialog height
    let lead_lines = wrap_lines(text, i18n::tr(DISABLE_WARNING), text_w, lpx, scale, FontRole::UiRegular);
    let mut red_blocks: Vec<Vec<String>> = reds
        .iter()
        .map(|r| wrap_lines(text, &sentence_bullet(i18n::tr_dyn(r).as_ref()), text_w, lpx, scale, FontRole::UiRegular))
        .collect();
    if assess.revert {
        let rev_txt = if i18n::current_locale() == "en" {
            format!(
                "A keyboard or mouse stops with it. You then have {REVERT_SECONDS} seconds to choose Keep with what still works; with no answer the device is enabled again by itself."
            )
        } else {
            format!(
                "{REVERT_SECONDS} {}: {} / {}",
                i18n::tr("Seconds").to_lowercase(),
                i18n::tr("Keep change"),
                i18n::tr("Revert")
            )
        };
        red_blocks.push(wrap_lines(text, &rev_txt, text_w, lpx, scale, FontRole::UiRegular));
    }
    let plain_blocks: Vec<Vec<String>> = plains
        .iter()
        .map(|r| wrap_lines(text, &sentence_bullet(i18n::tr_dyn(r).as_ref()), text_w, lpx, scale, FontRole::UiRegular))
        .collect();
    let has_net_chk = !assess.net_mounts.is_empty();
    let net_chk_text = if has_net_chk {
        let mps = assess
            .net_mounts
            .iter()
            .map(|(mp, _)| mp.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if i18n::current_locale() == "en" {
            format!("Unmount the network shares first ({mps})")
        } else {
            format!("{} ({mps})", i18n::tr("Unmount"))
        }
    } else {
        String::new()
    };
    let persist_full = if i18n::current_locale() == "en" {
        format!("{PERSIST_NOTE} Your password is asked next.")
    } else {
        i18n::tr(PERSIST_NOTE).to_string()
    };
    let persist_lines = wrap_lines(
        text,
        &persist_full,
        text_w,
        lpx,
        scale,
        FontRole::UiRegular,
    );

    let gap = px(8, scale);
    let mut content_h = pad + lead_lines.len() as i32 * line_h + gap;
    if !reds.is_empty() || !red_blocks.is_empty() {
        if !reds.is_empty() {
            content_h += line_h + gap / 2;
        }
        for b in &red_blocks {
            content_h += b.len() as i32 * line_h + gap;
        }
        content_h += px(18, scale);
    }
    for b in &plain_blocks {
        content_h += b.len() as i32 * line_h + gap;
    }
    if has_net_chk {
        content_h += px(22, scale) + gap;
    }
    content_h += persist_lines.len() as i32 * line_h + gap;
    if assess.typed {
        content_h += px(30, scale) + gap;
    }
    let btn_h = px(28, scale);
    let dlg_h = (content_h + btn_h + pad * 2 + px(4, scale)).max(px(188, scale));

    let (wx, wy) = center_over_parent(conn, screen_num, parent, dlg_w as u32, dlg_h as u32);
    let ev_mask = EventMask::EXPOSURE
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION;
    let Ok(zw) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        wx,
        wy,
        dlg_w as u32,
        dlg_h as u32,
        dlg_w as u32,
        dlg_h as u32,
        Some((dlg_w as u32, dlg_h as u32)),
        ev_mask,
    ) else {
        return ConfirmResult::Cancelled;
    };
    setup_modal_atoms(conn, zw.window, parent, dev_name);

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, dlg_w as u32, dlg_h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut typed = String::new();
    let mut unmount_net = has_net_chk;
    // Focus: 0 = No (default!), 1 = Yes, 2 = Typed input
    let mut focus = if assess.typed { 2usize } else { 0usize };
    let mut hover_btn: Option<usize> = None;
    let mut yes_rect = Rect::default();
    let mut no_rect = Rect::default();
    let mut chk_rect = Rect::default();
    let mut input_rect = Rect::default();

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 icons: &mut IconCache,
                 typed: &str,
                 unmount_net: bool,
                 focus: usize,
                 hover_btn: Option<usize>,
                 yes_rect: &mut Rect,
                 no_rect: &mut Rect,
                 chk_rect: &mut Rect,
                 input_rect: &mut Rect| {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let b1 = px(1, scale).max(1);
        surf.clear(pal.window);
        let warn_ic = icons.tool("warning_big", icon_sz as u32, true, pal).clone();
        warn_ic.blit_to(surf, pad, pad);

        let mut y = pad;
        let ascent = px(13, scale);
        for ln in &lead_lines {
            surf.draw_text(text, col_x, y + ascent, w - pad, ln, lpx, scale, FontRole::UiBold, pal.text);
            y += line_h;
        }
        y += gap;

        if !reds.is_empty() || !red_blocks.is_empty() {
            let mut rlines = 0i32;
            for b in &red_blocks {
                rlines += b.len() as i32;
            }
            let rbox_h = (if !reds.is_empty() { line_h + gap / 2 } else { 0 })
                + rlines * line_h
                + (red_blocks.len().saturating_sub(1) as i32) * gap
                + px(16, scale);
            let rrad = pal.tile_rad(text_w, rbox_h, scale);
            fill_round_rect(surf, col_x, y, text_w, rbox_h, rrad, pal.danger_bg);
            stroke_round_rect(surf, col_x, y, text_w, rbox_h, rrad, b1, pal.danger_border);
            let mut ry = y + px(8, scale);
            if !reds.is_empty() {
                surf.draw_text(
                    text,
                    col_x + px(10, scale),
                    ry + ascent,
                    col_x + text_w - px(8, scale),
                    i18n::tr("On this PC:"),
                    lpx,
                    scale,
                    FontRole::UiBold,
                    pal.danger_fg,
                );
                ry += line_h + gap / 2;
            }
            for b in &red_blocks {
                for ln in b {
                    surf.draw_text(
                        text,
                        col_x + px(10, scale),
                        ry + ascent,
                        col_x + text_w - px(8, scale),
                        ln,
                        lpx,
                        scale,
                        FontRole::UiRegular,
                        pal.danger_fg,
                    );
                    ry += line_h;
                }
                ry += gap;
            }
            y += rbox_h + gap;
        }
        for b in &plain_blocks {
            for ln in b {
                surf.draw_text(text, col_x, y + ascent, w - pad, ln, lpx, scale, FontRole::UiRegular, pal.text);
                y += line_h;
            }
            y += gap;
        }
        if has_net_chk {
            let box_sz = px(14, scale);
            let by = y + (px(20, scale) - box_sz) / 2;
            *chk_rect = Rect {
                x: col_x,
                y,
                w: text_w,
                h: px(20, scale),
            };
            let crad = pal.rad(4, box_sz, box_sz, scale);
            fill_round_rect(surf, col_x, by, box_sz, box_sz, crad, pal.box_bg);
            stroke_round_rect(
                surf,
                col_x,
                by,
                box_sz,
                box_sz,
                crad,
                b1,
                if unmount_net { pal.accent } else { pal.box_border },
            );
            if unmount_net {
                let m = px(3, scale).max(2);
                let inner = box_sz - 2 * m;
                fill_round_rect(
                    surf,
                    col_x + m,
                    by + m,
                    inner,
                    inner,
                    pal.rad(2, inner, inner, scale),
                    pal.accent,
                );
            }
            surf.draw_text(
                text,
                col_x + box_sz + px(6, scale),
                y + ascent + px(1, scale),
                w - pad,
                &net_chk_text,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            y += px(22, scale) + gap;
        }
        for ln in &persist_lines {
            surf.draw_text(text, col_x, y + ascent, w - pad, ln, lpx, scale, FontRole::UiRegular, pal.text_dim);
            y += line_h;
        }
        y += gap;

        if assess.typed {
            let prompt = if i18n::current_locale() == "en" {
                format!("Type  {TYPED_WORD}  to confirm:")
            } else {
                format!("{}{TYPED_WORD}:", i18n::tr("To continue, type "))
            };
            let pw = text.measure_width(&prompt, lpx, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                col_x,
                y + px(17, scale),
                w - pad,
                &prompt,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let ix = col_x + pw + px(8, scale);
            let iw = px(124, scale).min(w - pad - ix);
            let ih = px(26, scale);
            *input_rect = Rect {
                x: ix,
                y,
                w: iw,
                h: ih,
            };
            let irad = pal.input_rad(iw, ih, scale);
            let matched = typed.trim().eq_ignore_ascii_case(TYPED_WORD);
            fill_round_rect(surf, ix, y, iw, ih, irad, pal.field);
            let bcol = if matched {
                pal.ok_fg
            } else if focus == 2 {
                pal.field_border_focus
            } else {
                pal.field_border
            };
            stroke_round_rect(
                surf,
                ix,
                y,
                iw,
                ih,
                irad,
                if focus == 2 || matched { px(2, scale).max(2) } else { b1 },
                bcol,
            );
            let tx = ix + px(7, scale);
            let drawn = surf.draw_text(
                text,
                tx,
                y + px(17, scale),
                ix + iw - px(6, scale),
                typed,
                lpx,
                scale,
                FontRole::Mono,
                pal.field_text,
            );
            if focus == 2 {
                surf.fill_rect(
                    (tx + drawn).min(ix + iw - px(6, scale)),
                    y + px(5, scale),
                    b1,
                    ih - px(10, scale),
                    pal.accent,
                );
            }
        }

        // Bottom chrome strip + buttons: [Yes] [No] (No is default!)
        let strip_h = btn_h + pad * 2;
        let sy = h - strip_h;
        surf.fill_rect(0, sy, w, strip_h, pal.chrome);
        surf.fill_rect(0, sy, w, b1, pal.border);
        let yes_lbl = i18n::tr("Yes");
        let no_lbl = i18n::tr("No");
        let bw = text
            .measure_width(yes_lbl, 11.5, scale, FontRole::UiRegular)
            .max(text.measure_width(no_lbl, 11.5, scale, FontRole::UiBold))
            + px(28, scale);
        let bw = bw.max(px(82, scale));
        let by = sy + (strip_h - btn_h) / 2;
        let nx = w - pad - bw;
        let yx = nx - px(8, scale) - bw;
        *yes_rect = Rect {
            x: yx,
            y: by,
            w: bw,
            h: btn_h,
        };
        *no_rect = Rect {
            x: nx,
            y: by,
            w: bw,
            h: btn_h,
        };
        let yes_ok = !assess.typed || typed.trim().eq_ignore_ascii_case(TYPED_WORD);

        draw_modal_button(
            surf,
            text,
            *yes_rect,
            yes_lbl,
            yes_ok,
            false,
            focus == 1,
            hover_btn == Some(1),
            pal,
            scale,
        );
        draw_modal_button(
            surf,
            text,
            *no_rect,
            no_lbl,
            true,
            true,
            focus == 0,
            hover_btn == Some(0),
            pal,
            scale,
        );
    };

    paint(
        &mut surf,
        text,
        icons,
        &typed,
        unmount_net,
        focus,
        hover_btn,
        &mut yes_rect,
        &mut no_rect,
        &mut chk_rect,
        &mut input_rect,
    );
    let _ = conn.map_window(zw.window);
    let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, zw.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let mut result = ConfirmResult::Cancelled;
    while let Ok(ev) = conn.wait_for_event() {
        let mut dirty = false;
        match ev {
            Event::Expose(e) => {
                if e.window == zw.window {
                    let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
                } else if e.window == parent {
                    on_host_expose();
                }
            }
            Event::ClientMessage(cm) => {
                if cm.window == zw.window
                    && cm.type_ == zw.wm_protocols
                    && cm.data.as_data32()[0] == zw.wm_delete_window
                {
                    break;
                }
            }
            Event::MotionNotify(m) if m.event == zw.window => {
                let nh = if yes_rect.contains(m.event_x as i32, m.event_y as i32) {
                    Some(1)
                } else if no_rect.contains(m.event_x as i32, m.event_y as i32) {
                    Some(0)
                } else {
                    None
                };
                if nh != hover_btn {
                    hover_btn = nh;
                    dirty = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == zw.window && bp.detail == 1 => {
                let x = bp.event_x as i32;
                let y = bp.event_y as i32;
                let yes_ok = !assess.typed || typed.trim().eq_ignore_ascii_case(TYPED_WORD);
                if no_rect.contains(x, y) {
                    result = ConfirmResult::Cancelled;
                    break;
                } else if yes_rect.contains(x, y) && yes_ok {
                    result = ConfirmResult::Accepted {
                        unmount_network: unmount_net,
                    };
                    break;
                } else if has_net_chk && chk_rect.contains(x, y) {
                    unmount_net = !unmount_net;
                    dirty = true;
                } else if assess.typed && input_rect.contains(x, y) {
                    focus = 2;
                    dirty = true;
                }
            }
            Event::KeyPress(kp) if kp.event == zw.window => {
                let sym = pkeys.group0_keysym(kp.detail);
                let shift = (u16::from(kp.state) & 0x1) != 0;
                let yes_ok = !assess.typed || typed.trim().eq_ignore_ascii_case(TYPED_WORD);
                if sym == XK_ESCAPE {
                    result = ConfirmResult::Cancelled;
                    break;
                } else if sym == XK_RETURN || sym == XK_KP_ENTER {
                    if focus == 1 && yes_ok {
                        result = ConfirmResult::Accepted {
                            unmount_network: unmount_net,
                        };
                        break;
                    } else if focus == 0 {
                        result = ConfirmResult::Cancelled;
                        break;
                    } else if focus == 2 && yes_ok {
                        result = ConfirmResult::Accepted {
                            unmount_network: unmount_net,
                        };
                        break;
                    }
                } else if sym == XK_TAB {
                    focus = if assess.typed {
                        (focus + 1) % 3
                    } else {
                        (focus + 1) % 2
                    };
                    dirty = true;
                } else if assess.typed && focus == 2 {
                    if sym == XK_BACKSPACE {
                        if typed.pop().is_some() {
                            dirty = true;
                        }
                    } else {
                        let ssym = pkeys.shifted_keysym(kp.detail, shift);
                        if (0x20..=0x7e).contains(&ssym) && typed.len() < 24 {
                            typed.push(ssym as u8 as char);
                            dirty = true;
                        }
                    }
                } else if sym == XK_SPACE && focus == 1 && yes_ok {
                    result = ConfirmResult::Accepted {
                        unmount_network: unmount_net,
                    };
                    break;
                }
            }
            _ => {}
        }
        if dirty {
            paint(
                &mut surf,
                text,
                icons,
                &typed,
                unmount_net,
                focus,
                hover_btn,
                &mut yes_rect,
                &mut no_rect,
                &mut chk_rect,
                &mut input_rect,
            );
            let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
        }
    }

    let _ = conn.unmap_window(zw.window);
    let _ = conn.destroy_window(zw.window);
    let _ = conn.free_gc(zw.gc);
    let _ = conn.set_input_focus(InputFocus::PARENT, parent, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    on_host_expose();
    result
}

#[allow(clippy::too_many_arguments)]
pub fn show_keep_change_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut IconCache,
    pal: &Palette,
    scale: f32,
    dev_name: &str,
    seconds: u32,
    mut on_host_expose: impl FnMut(),
) -> KeepResult {
    let lpx = 12.0f32;
    let line_h = px(17, scale);
    let pad = px(12, scale);
    let icon_sz = px(32, scale);
    let col_x = pad + icon_sz + px(12, scale);
    let dlg_w = px(416, scale);
    let dlg_h = px(154, scale);
    let btn_h = px(28, scale);
    let text_w = dlg_w - col_x - pad;

    let (wx, wy) = center_over_parent(conn, screen_num, parent, dlg_w as u32, dlg_h as u32);
    let ev_mask = EventMask::EXPOSURE
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::POINTER_MOTION;
    let Ok(zw) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        wx,
        wy,
        dlg_w as u32,
        dlg_h as u32,
        dlg_w as u32,
        dlg_h as u32,
        Some((dlg_w as u32, dlg_h as u32)),
        ev_mask,
    ) else {
        return KeepResult::Revert;
    };
    setup_modal_atoms(conn, zw.window, parent, i18n::tr("Device Manager"));

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, dlg_w as u32, dlg_h as u32);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut left = seconds.max(1);
    let mut next_tick = Instant::now() + Duration::from_secs(1);
    // Focus starts on Revert (default)!
    let mut focus = 0usize; // 0 = Revert, 1 = Keep
    let mut hover_btn: Option<usize> = None;
    let mut keep_rect = Rect::default();
    let mut rev_rect = Rect::default();

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 icons: &mut IconCache,
                 left: u32,
                 focus: usize,
                 hover_btn: Option<usize>,
                 keep_rect: &mut Rect,
                 rev_rect: &mut Rect| {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        surf.clear(pal.window);
        let q_ic = icons.tool("question_big", icon_sz as u32, true, pal).clone();
        q_ic.blit_to(surf, pad, pad);

        let body = if i18n::current_locale() == "en" {
            format!(
                "{dev_name} is disabled.\n\nDo you want to keep this change? If you do nothing, the device is enabled again in {left} seconds."
            )
        } else {
            format!(
                "{dev_name} — {}.\n\n{} ({left} {})",
                i18n::tr("Disabled"),
                i18n::tr("Keep change"),
                i18n::tr("Seconds").to_lowercase()
            )
        };
        let lines = wrap_lines(text, &body, text_w, lpx, scale, FontRole::UiRegular);
        let ascent = px(13, scale);
        let mut y = pad;
        for ln in &lines {
            if !ln.is_empty() {
                surf.draw_text(text, col_x, y + ascent, w - pad, ln, lpx, scale, FontRole::UiRegular, pal.text);
            }
            y += line_h;
        }
        let keep_lbl = i18n::tr("Keep change");
        let rev_lbl = i18n::tr("Revert");
        let bw = text
            .measure_width(keep_lbl, 11.5, scale, FontRole::UiRegular)
            .max(text.measure_width(rev_lbl, 11.5, scale, FontRole::UiBold))
            + px(24, scale);
        let bw = bw.max(px(96, scale));
        let by = h - pad - btn_h;
        let rx = w - pad - bw;
        let kx = rx - px(8, scale) - bw;
        *keep_rect = Rect {
            x: kx,
            y: by,
            w: bw,
            h: btn_h,
        };
        *rev_rect = Rect {
            x: rx,
            y: by,
            w: bw,
            h: btn_h,
        };
        draw_modal_button(
            surf,
            text,
            *keep_rect,
            keep_lbl,
            true,
            false,
            focus == 1,
            hover_btn == Some(1),
            pal,
            scale,
        );
        draw_modal_button(
            surf,
            text,
            *rev_rect,
            rev_lbl,
            true,
            true,
            focus == 0,
            hover_btn == Some(0),
            pal,
            scale,
        );
    };

    paint(
        &mut surf,
        text,
        icons,
        left,
        focus,
        hover_btn,
        &mut keep_rect,
        &mut rev_rect,
    );
    let _ = conn.map_window(zw.window);
    let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, zw.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let xfd = conn.stream().as_raw_fd();
    let res;
    loop {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            let mut dirty = false;
            match ev {
                Event::Expose(e) => {
                    if e.window == zw.window {
                        let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
                    } else if e.window == parent {
                        on_host_expose();
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == zw.window
                        && cm.type_ == zw.wm_protocols
                        && cm.data.as_data32()[0] == zw.wm_delete_window
                    {
                        res = KeepResult::Revert;
                        let _ = conn.unmap_window(zw.window);
                        let _ = conn.destroy_window(zw.window);
                        let _ = conn.free_gc(zw.gc);
                        let _ = conn.flush();
                        on_host_expose();
                        return res;
                    }
                }
                Event::MotionNotify(m) if m.event == zw.window => {
                    let nh = if keep_rect.contains(m.event_x as i32, m.event_y as i32) {
                        Some(1)
                    } else if rev_rect.contains(m.event_x as i32, m.event_y as i32) {
                        Some(0)
                    } else {
                        None
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == zw.window && bp.detail == 1 => {
                    let x = bp.event_x as i32;
                    let y = bp.event_y as i32;
                    if keep_rect.contains(x, y) {
                        res = KeepResult::Keep;
                        let _ = conn.unmap_window(zw.window);
                        let _ = conn.destroy_window(zw.window);
                        let _ = conn.free_gc(zw.gc);
                        let _ = conn.flush();
                        on_host_expose();
                        return res;
                    } else if rev_rect.contains(x, y) {
                        res = KeepResult::Revert;
                        let _ = conn.unmap_window(zw.window);
                        let _ = conn.destroy_window(zw.window);
                        let _ = conn.free_gc(zw.gc);
                        let _ = conn.flush();
                        on_host_expose();
                        return res;
                    }
                }
                Event::KeyPress(kp) if kp.event == zw.window => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    if sym == XK_ESCAPE {
                        res = KeepResult::Revert;
                        let _ = conn.unmap_window(zw.window);
                        let _ = conn.destroy_window(zw.window);
                        let _ = conn.free_gc(zw.gc);
                        let _ = conn.flush();
                        on_host_expose();
                        return res;
                    } else if sym == XK_RETURN || sym == XK_KP_ENTER {
                        res = if focus == 1 {
                            KeepResult::Keep
                        } else {
                            KeepResult::Revert
                        };
                        let _ = conn.unmap_window(zw.window);
                        let _ = conn.destroy_window(zw.window);
                        let _ = conn.free_gc(zw.gc);
                        let _ = conn.flush();
                        on_host_expose();
                        return res;
                    } else if sym == XK_TAB {
                        focus = (focus + 1) % 2;
                        dirty = true;
                    }
                }
                _ => {}
            }
            if dirty {
                paint(
                    &mut surf,
                    text,
                    icons,
                    left,
                    focus,
                    hover_btn,
                    &mut keep_rect,
                    &mut rev_rect,
                );
                let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
            }
        }
        let now = Instant::now();
        if now >= next_tick {
            if left <= 1 {
                res = KeepResult::TimedOut;
                break;
            }
            left -= 1;
            next_tick = now + Duration::from_secs(1);
            paint(
                &mut surf,
                text,
                icons,
                left,
                focus,
                hover_btn,
                &mut keep_rect,
                &mut rev_rect,
            );
            let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
        }
        let mut pfd = libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        };
        let wait_ms = next_tick
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(20, 200) as i32;
        unsafe {
            libc::poll(&mut pfd, 1, wait_ms);
        }
    }

    let _ = conn.unmap_window(zw.window);
    let _ = conn.destroy_window(zw.window);
    let _ = conn.free_gc(zw.gc);
    let _ = conn.set_input_focus(InputFocus::PARENT, parent, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    on_host_expose();
    res
}

#[allow(clippy::too_many_arguments)]
fn draw_modal_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    enabled: bool,
    is_default: bool,
    focused: bool,
    hovered: bool,
    pal: &Palette,
    scale: f32,
) {
    let rad = pal.pill_rad(r.w, r.h, scale);
    let b1 = px(1, scale).max(1);
    let (bg, border, fg, role) = if !enabled {
        (pal.chrome, pal.button_border_disabled, pal.disabled_text, FontRole::UiRegular)
    } else if is_default {
        (
            if hovered { pal.accent_border } else { pal.accent },
            pal.accent,
            pal.accent_text,
            FontRole::UiBold,
        )
    } else {
        (
            if hovered { pal.button_hover_dialog } else { pal.button },
            if focused {
                pal.accent
            } else if hovered {
                pal.border_strong
            } else {
                pal.button_border
            },
            pal.text,
            FontRole::UiRegular,
        )
    };
    fill_round_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if !is_default || !enabled {
        stroke_round_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            if focused && enabled { px(2, scale).max(2) } else { b1 },
            border,
        );
    }
    let lpx = 11.5f32;
    let tw = text.measure_width(label, lpx, scale, role);
    let tx = r.x + ((r.w - tw) / 2).max(px(6, scale));
    let ty = text.optical_baseline_y(r.y, r.h, lpx, scale, role);
    draw_ellipsized(surf, text, tx, ty, (r.w - px(10, scale)).max(8), label, lpx, scale, role, fg);
}

/// Interactive confirmation dialog for Driver Switch, Roll Back Driver, or Firmware Update.
/// Displays red warnings, package/version details, and optional recovery instructions.
#[allow(clippy::too_many_arguments)]
pub fn show_plan_confirm_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    title: &str,
    heading: &str,
    red_warnings: &[String],
    details: &[String],
    confirm_label: &str,
    allow_confirm: bool,
    mut on_host_expose: impl FnMut(),
) -> bool {
    let w = px(540, scale) as u32;
    let h = px(440, scale) as u32;
    let screen = &conn.setup().roots[screen_num];
    let (cx, cy) = window_geom::query_outer_geometry(conn, screen.root, parent)
        .map(|(px_, py_, pw, ph)| {
            (
                px_ + (pw as i32 - w as i32) / 2,
                py_ + (ph as i32 - h as i32) / 2,
            )
        })
        .unwrap_or((
            (screen.width_in_pixels as i32 - w as i32) / 2,
            (screen.height_in_pixels as i32 - h as i32) / 2,
        ));
    let (wx, wy, cw, ch) = window_geom::clamp_client_to_workarea(conn, screen_num, cx, cy, w, h, w, h);
    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION;
    let Ok(zw) = window_geom::create_zero_flicker_window(
        conn, screen_num, wx, wy, cw, ch, cw, ch, Some((cw, ch)), ev_mask,
    ) else {
        return false;
    };
    window_geom::set_window_title(conn, zw.window, title);
    window_geom::set_wm_class(conn, zw.window, "nfua-devmgr", "nfua-devmgr");
    let _ = conn.change_property32(
        PropMode::REPLACE,
        zw.window,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let pkeys = PhysicalKeys::from_connection(conn);
    let pad = px(14, scale);
    let b1 = px(1, scale).max(1);
    let lpx = 12.0f32;
    let cancel_lbl = i18n::tr(if allow_confirm { "Cancel" } else { "Close" });
    let ok_w = (text.measure_width(confirm_label, 11.5, scale, FontRole::UiBold) + px(28, scale)).max(px(110, scale));
    let cancel_w = (text.measure_width(cancel_lbl, 11.5, scale, FontRole::UiBold) + px(28, scale)).max(px(100, scale));
    let btn_h = px(28, scale);
    let btn_y = ch as i32 - pad - btn_h;
    let cancel_r = Rect {
        x: cw as i32 - pad - cancel_w,
        y: btn_y,
        w: cancel_w,
        h: btn_h,
    };
    let ok_r = Rect {
        x: cancel_r.x - px(8, scale) - ok_w,
        y: btn_y,
        w: ok_w,
        h: btn_h,
    };
    let mut hover: Option<u8> = None;
    let mut scroll_y: i32 = 0;

    let mut content_lines: Vec<(bool, String)> = Vec::new();
    for w_ln in red_warnings {
        for wl in wrap_lines(text, &format!("! {w_ln}"), cw as i32 - pad * 2 - px(16, scale), lpx, scale, FontRole::UiBold) {
            content_lines.push((true, wl));
        }
    }
    if !red_warnings.is_empty() && !details.is_empty() {
        content_lines.push((false, String::new()));
    }
    for d_ln in details {
        for wl in wrap_lines(text, d_ln, cw as i32 - pad * 2 - px(16, scale), lpx, scale, FontRole::UiRegular) {
            content_lines.push((false, wl));
        }
    }

    let box_y = pad + px(34, scale);
    let box_h = (btn_y - box_y - px(12, scale)).max(px(100, scale));
    let row_h = px(17, scale);
    let total_h = content_lines.len() as i32 * row_h + px(12, scale);
    let max_scroll = (total_h - box_h).max(0);

    let paint = |surf: &mut ShmSurface, text: &mut TextEngine, scroll_y: i32, hover: Option<u8>| {
        surf.clear(pal.window);
        surf.draw_text(
            text,
            pad,
            pad + px(16, scale),
            cw as i32 - pad,
            heading,
            13.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let box_x = pad;
        let box_w = cw as i32 - pad * 2;
        pal.draw_card(surf, box_x, box_y, box_w, box_h, scale);

        let mut cy = box_y + px(8, scale) - scroll_y;
        for (is_red, ln) in &content_lines {
            if cy + row_h >= box_y + b1 && cy <= box_y + box_h - px(4, scale) {
                let col = if *is_red { pal.danger_fg } else { pal.text };
                let role = if *is_red { FontRole::UiBold } else { FontRole::UiRegular };
                surf.draw_text(
                    text,
                    box_x + px(8, scale),
                    cy + px(12, scale),
                    box_x + box_w - px(8, scale),
                    ln,
                    lpx,
                    scale,
                    role,
                    col,
                );
            }
            cy += row_h;
        }

        draw_modal_button(
            surf,
            text,
            ok_r,
            confirm_label,
            allow_confirm,
            allow_confirm,
            false,
            hover == Some(1),
            pal,
            scale,
        );
        draw_modal_button(
            surf,
            text,
            cancel_r,
            cancel_lbl,
            true,
            !allow_confirm,
            false,
            hover == Some(2),
            pal,
            scale,
        );
        let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
        let _ = conn.flush();
    };

    paint(&mut surf, text, scroll_y, hover);
    let _ = conn.map_window(zw.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zw.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
    let _ = conn.flush();

    let mut accepted = false;
    'dlg: while let Ok(first) = conn.wait_for_event() {
        // Nothing here is time-based: block until the next X event (no idle wakeups),
        // then handle everything already queued.
        let mut next = Some(first);
        while let Some(ev) = next.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            match ev {
                Event::Expose(e) if e.window == zw.window => paint(&mut surf, text, scroll_y, hover),
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zw.window => {
                    if cm.data.as_data32()[0] == zw.wm_delete_window {
                        break 'dlg;
                    }
                }
                Event::MotionNotify(m) if m.event == zw.window => {
                    let h2 = if ok_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(1)
                    } else if cancel_r.contains(m.event_x as i32, m.event_y as i32) {
                        Some(2)
                    } else {
                        None
                    };
                    if h2 != hover {
                        hover = h2;
                        paint(&mut surf, text, scroll_y, hover);
                    }
                }
                Event::ButtonPress(b) if b.event == zw.window => {
                    if b.detail == 4 {
                        scroll_y = (scroll_y - row_h * 3).max(0);
                        paint(&mut surf, text, scroll_y, hover);
                    } else if b.detail == 5 {
                        scroll_y = (scroll_y + row_h * 3).min(max_scroll);
                        paint(&mut surf, text, scroll_y, hover);
                    }
                }
                Event::ButtonRelease(b) if b.event == zw.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    if ok_r.contains(x, y) && allow_confirm {
                        accepted = true;
                        break 'dlg;
                    } else if cancel_r.contains(x, y) {
                        break 'dlg;
                    }
                }
                Event::KeyPress(k) if k.event == zw.window => {
                    let sym = pkeys.group0_keysym(k.detail);
                    if sym == XK_ESCAPE {
                        break 'dlg;
                    } else if sym == XK_RETURN || sym == XK_KP_ENTER {
                        if allow_confirm {
                            accepted = true;
                        }
                        break 'dlg;
                    }
                }
                _ => {}
            }
        }
    }

    let _ = conn.unmap_window(zw.window);
    let _ = conn.destroy_window(zw.window);
    let _ = conn.free_gc(zw.gc);
    surf.release(conn);
    let _ = conn.set_input_focus(InputFocus::PARENT, parent, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    on_host_expose();
    accepted
}
