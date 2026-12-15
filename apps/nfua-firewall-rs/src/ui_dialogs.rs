//! Native HiDPI zero-flicker modal dialogs for `nfua-firewall-rs` modernized with
//! **C6 — Titanium Neon** (`nfua_common_rs::modern_ui::{ModernTokens, fill_rounded_rect,
//! stroke_rounded_rect, draw_card, draw_toggle_switch, mix_rgb}`):
//! Info/Warning message, Monospace Ruleset viewer, App Details, Network Profile selector,
//! Firewall Properties, Turn-on Plan, Rule Properties / New Rule (with quick port presets),
//! and Add an App.

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::icons::{draw_checkbox_clipped, draw_radio_clipped, FirewallIcons};
use crate::model::{
    check_addresses, check_name, check_ports, lan_profile_for, listening_apps, program_ports,
    summarize_proto_ports, AllowPortSpec, AllowedAppRow, FirewallState, FwRule, ListeningApp,
    PlanItem, LOG_LEVELS,
};
use crate::theme::{px, Palette};
use crate::typing;
use crate::ui_draw::{
    button_width, draw_badge_pill_clipped, draw_button, draw_card_clipped,
    draw_toggle_modern_clipped, draw_text_centered_y_clipped, draw_text_elided_cy_clipped,
    draw_text_top_clipped, draw_vscrollbar_clipped, draw_wrapped_clipped,
    fill_rounded_rect_clipped, measure_wrapped_height, stroke_rounded_rect_clipped, UiRect,
};

fn create_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    title: &str,
    logical_w: i32,
    logical_h: i32,
    scale: f32,
) -> Result<
    (
        window_geom::ZeroFlickerWindow,
        u32,
        u32,
        x11rb::protocol::xproto::Atom,
        x11rb::protocol::xproto::Atom,
    ),
    String,
> {
    let w = px(logical_w, scale).max(320) as u32;
    let h = px(logical_h, scale).max(160) as u32;
    let screen = &conn.setup().roots[screen_num];
    let sw = screen.width_in_pixels as i32;
    let sh = screen.height_in_pixels as i32;
    let (x, y, cw, ch) = window_geom::clamp_client_to_workarea(
        conn,
        screen_num,
        (sw - w as i32) / 2,
        (sh - h as i32) / 2,
        w,
        h,
        320,
        160,
    );
    let win = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        cw,
        ch,
        320,
        160,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    )?;
    window_geom::set_window_title(conn, win.window, title);
    window_geom::set_wm_class(conn, win.window, "nfua-firewall", "nfua-firewall");
    if parent != 0 {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win.window,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[parent],
        );
    }
    let wm_proto = conn
        .intern_atom(false, b"WM_PROTOCOLS")
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?
        .atom;
    let wm_del = conn
        .intern_atom(false, b"WM_DELETE_WINDOW")
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?
        .atom;
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win.window,
        wm_proto,
        AtomEnum::ATOM,
        &[wm_del],
    );
    Ok((win, cw, ch, wm_proto, wm_del))
}

fn is_close_event(ev: &Event, win: Window, wm_proto: u32, wm_del: u32) -> bool {
    match ev {
        Event::ClientMessage(cm) if cm.window == win && cm.type_ == wm_proto => {
            cm.data.as_data32()[0] == wm_del
        }
        Event::DestroyNotify(dn) if dn.window == win => true,
        _ => false,
    }
}

fn keycode_keysym(conn: &RustConnection, keycode: u8) -> u32 {
    let setup = conn.setup();
    if keycode < setup.min_keycode {
        return 0;
    }
    conn.get_keyboard_mapping(keycode, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.keysyms.first().copied())
        .unwrap_or(0)
}

/// Simple modal message dialog (info / warning / error) styled in C6 — Titanium Neon.
#[allow(clippy::too_many_arguments)]
pub fn show_message_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    title: &str,
    body: &str,
    icon_name: &str,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) {
    let measured_h = {
        let est_tw = px(480 - 16 * 2 - 28 - 28 - 14, scale).max(120);
        let th = measure_wrapped_height(text, body, est_tw, 12.0, scale, FontRole::UiRegular);
        let logical_body = ((th as f32) / scale.max(0.5)).ceil() as i32;
        (logical_body + 16 * 2 + 28 + 56 + 20).clamp(210, 520)
    };
    let Ok((win, cw, ch, wm_proto, wm_del)) =
        create_modal(conn, screen_num, parent, title, 480, measured_h, scale)
    else {
        return;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut hover = (-1, -1);
    let mut ok_rect = UiRect::default();

    let mut draw = |surf: &mut ShmSurface, w: i32, h: i32, hover: (i32, i32), ok_rect: &mut UiRect| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        let pad = px(16, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let card_r = UiRect::new(pad, pad, (w - pad * 2).max(40), (h - strip_h - pad * 2).max(40));
        draw_card(surf, card_r.x, card_r.y, card_r.w, card_r.h, scale, &pal.tok);

        let inner_pad = px(14, scale);
        let ic_sz = px(28, scale);
        let body_clip = UiRect::new(
            card_r.x + inner_pad,
            card_r.y + inner_pad,
            (card_r.w - inner_pad * 2).max(0),
            (card_r.h - inner_pad * 2).max(0),
        );
        icons.blit_clipped(
            surf,
            card_r.x + inner_pad,
            card_r.y + inner_pad,
            body_clip,
            icon_name,
            ic_sz as u32,
            pal,
        );
        let tx = card_r.x + inner_pad + ic_sz + px(14, scale);
        draw_wrapped_clipped(
            surf,
            text,
            tx,
            card_r.y + inner_pad,
            (card_r.right() - inner_pad - tx).max(80),
            body_clip,
            body,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
            false,
        );

        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bw = button_width(text, i18n::tr("OK"), false, scale);
        let bh = px(30, scale);
        *ok_rect = UiRect::new(w - pad - bw, h - strip_h + (strip_h - bh) / 2, bw, bh);
        draw_button(
            surf,
            text,
            icons,
            *ok_rect,
            i18n::tr("OK"),
            None,
            true,
            ok_rect.contains(hover.0, hover.1),
            true,
            scale,
            pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(&mut surf, w, h, hover, &mut ok_rect);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let mut pressed_ok = false;

    while let Ok(ev) = conn.wait_for_event() {
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                draw(&mut surf, w, h, hover, &mut ok_rect);
            }
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                w = cn.width as i32;
                h = cn.height as i32;
                draw(&mut surf, w, h, hover, &mut ok_rect);
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                cursors.set(
                    conn,
                    win.window,
                    if ok_rect.contains(hover.0, hover.1) {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                draw(&mut surf, w, h, hover, &mut ok_rect);
            }
            Event::ButtonPress(b) if b.event == win.window && b.detail == 1 => {
                pressed_ok = ok_rect.contains(b.event_x as i32, b.event_y as i32);
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                let was = std::mem::take(&mut pressed_ok);
                if was && ok_rect.contains(b.event_x as i32, b.event_y as i32) {
                    break;
                }
            }
            Event::KeyPress(k) if k.event == win.window => {
                let sym = keycode_keysym(conn, k.detail);
                if matches!(sym, 0xff1b | 0xff0d | 0x0020) {
                    break;
                }
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
}

/// Monospace scrollable ruleset viewer with Copy button (`ClipboardManager`).
#[allow(clippy::too_many_arguments)]
pub fn show_text_view_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    clipboard: &mut ClipboardManager,
    title: &str,
    content: &str,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) {
    let Ok((win, cw, ch, wm_proto, wm_del)) =
        create_modal(conn, screen_num, parent, title, 760, 520, scale)
    else {
        return;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let lines: Vec<&str> = content.lines().collect();
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut scroll_y = 0i32;
    let mut hover = (-1, -1);
    let mut copy_rect = UiRect::default();
    let mut close_rect = UiRect::default();
    let mut copied = false;
    let mut pressed_btn: Option<u8> = None;
    let mut vscroll: Option<VScrollbar> = None;
    let mut sb_drag: Option<i32> = None;

    let mut draw = |surf: &mut ShmSurface,
                    w: i32,
                    h: i32,
                    scroll_y: &mut i32,
                    hover: (i32, i32),
                    copy_r: &mut UiRect,
                    close_r: &mut UiRect,
                    vscroll: &mut Option<VScrollbar>,
                    sb_dragging: bool,
                    copied: bool| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        let pad = px(14, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let sb_w = px(14, scale);
        let box_r = UiRect::new(
            pad,
            pad,
            (w - pad * 2).max(20),
            (h - strip_h - pad * 2).max(20),
        );
        let rad = ModernTokens::radius_px(pal.tok.r_card, box_r.w, box_r.h, scale);
        fill_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, rad, pal.tok.card);

        let row_h = px(19, scale);
        let inner_pad = px(8, scale);
        let inner_y = box_r.y + inner_pad;
        let inner_h = (box_r.h - inner_pad * 2).max(0);
        let total_h = (lines.len() as i32) * row_h + px(8, scale);
        let max_s = (total_h - inner_h).max(0);
        *scroll_y = (*scroll_y).clamp(0, max_s);
        let vscroll_w = if max_s > 0 { sb_w } else { 0 };
        let text_clip = UiRect::new(
            box_r.x + inner_pad,
            inner_y,
            (box_r.w - inner_pad * 2 - vscroll_w).max(0),
            inner_h,
        );

        for (i, line) in lines.iter().enumerate() {
            let ry = inner_y + (i as i32) * row_h - *scroll_y;
            if ry + row_h <= text_clip.y || ry >= text_clip.bottom() {
                continue;
            }
            draw_text_elided_cy_clipped(
                surf,
                text,
                text_clip.x + px(4, scale),
                ry,
                row_h,
                (text_clip.w - px(8, scale)).max(0),
                text_clip,
                line,
                11.5,
                scale,
                FontRole::Mono,
                pal.field_text,
            );
        }
        *vscroll = None;
        if max_s > 0 {
            let sb_r = UiRect::new(box_r.right() - sb_w - px(4, scale), inner_y, sb_w, inner_h);
            let min_thumb = (sb_r.w * 2).max(24).min(sb_r.h);
            let min_hit = (14.0 * scale).round() as i32;
            *vscroll = VScrollbar::compute(
                sb_r.x, sb_r.y, sb_r.w, sb_r.h, inner_h, total_h, *scroll_y, min_thumb, min_hit,
            );
            let hov = sb_dragging || vscroll.is_some_and(|s| s.hit_track(hover.0, hover.1));
            draw_vscrollbar_clipped(
                surf,
                sb_r,
                sb_r,
                total_h,
                inner_h,
                *scroll_y,
                hov,
                pal,
            );
        }
        stroke_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, rad, line_t, pal.tok.border);

        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = h - strip_h + (strip_h - bh) / 2;
        let close_lbl = i18n::tr("Close");
        let close_w = button_width(text, close_lbl, false, scale);
        let copy_lbl = if copied {
            i18n::tr("Copied")
        } else {
            i18n::tr("Copy All")
        };
        let copy_w = button_width(text, copy_lbl, false, scale);
        *close_r = UiRect::new(w - pad - close_w, by, close_w, bh);
        *copy_r = UiRect::new(close_r.x - px(8, scale) - copy_w, by, copy_w, bh);
        draw_button(
            surf,
            text,
            icons,
            *copy_r,
            copy_lbl,
            None,
            true,
            copy_r.contains(hover.0, hover.1),
            false,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            icons,
            *close_r,
            close_lbl,
            None,
            true,
            close_r.contains(hover.0, hover.1),
            true,
            scale,
            pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(
        &mut surf,
        w,
        h,
        &mut scroll_y,
        hover,
        &mut copy_rect,
        &mut close_rect,
        &mut vscroll,
        sb_drag.is_some(),
        copied,
    );
    let _ = conn.map_window(win.window);
    let _ = conn.flush();

    while let Ok(ev) = conn.wait_for_event() {
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::SelectionRequest(req) => {
                clipboard.handle_selection_request(conn, &req);
            }
            Event::SelectionClear(ev) => {
                clipboard.handle_selection_clear(&ev);
            }
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                draw(
                    &mut surf,
                    w,
                    h,
                    &mut scroll_y,
                    hover,
                    &mut copy_rect,
                    &mut close_rect,
                    &mut vscroll,
                    sb_drag.is_some(),
                    copied,
                );
            }
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                w = cn.width as i32;
                h = cn.height as i32;
                draw(
                    &mut surf,
                    w,
                    h,
                    &mut scroll_y,
                    hover,
                    &mut copy_rect,
                    &mut close_rect,
                    &mut vscroll,
                    sb_drag.is_some(),
                    copied,
                );
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                if let Some(grab) = sb_drag {
                    if let Some(sb) = vscroll {
                        scroll_y = sb.drag_scroll(hover.1, grab);
                        draw(
                            &mut surf,
                            w,
                            h,
                            &mut scroll_y,
                            hover,
                            &mut copy_rect,
                            &mut close_rect,
                            &mut vscroll,
                            true,
                            copied,
                        );
                    }
                    continue;
                }
                let ptr = copy_rect.contains(hover.0, hover.1)
                    || close_rect.contains(hover.0, hover.1)
                    || vscroll.is_some_and(|s| s.hit_track(hover.0, hover.1));
                cursors.set(
                    conn,
                    win.window,
                    if ptr {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                draw(
                    &mut surf,
                    w,
                    h,
                    &mut scroll_y,
                    hover,
                    &mut copy_rect,
                    &mut close_rect,
                    &mut vscroll,
                    false,
                    copied,
                );
            }
            Event::ButtonPress(b) if b.event == win.window => {
                if let Some(dir) = WheelCoalescer::dir_from_button(b.detail) {
                    scroll_y -= dir * px(18, scale);
                    draw(
                        &mut surf,
                        w,
                        h,
                        &mut scroll_y,
                        hover,
                        &mut copy_rect,
                        &mut close_rect,
                        &mut vscroll,
                        sb_drag.is_some(),
                        copied,
                    );
                } else if b.detail == 1 {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if let Some(sb) = vscroll {
                        if let Some((grab, jump)) = sb.on_press(mx, my) {
                            if let Some(ns) = jump {
                                scroll_y = ns;
                            }
                            sb_drag = Some(grab);
                            draw(
                                &mut surf,
                                w,
                                h,
                                &mut scroll_y,
                                hover,
                                &mut copy_rect,
                                &mut close_rect,
                                &mut vscroll,
                                true,
                                copied,
                            );
                            continue;
                        }
                    }
                    pressed_btn = if close_rect.contains(mx, my) {
                        Some(1)
                    } else if copy_rect.contains(mx, my) {
                        Some(2)
                    } else {
                        None
                    };
                }
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                if sb_drag.take().is_some() {
                    draw(
                        &mut surf,
                        w,
                        h,
                        &mut scroll_y,
                        hover,
                        &mut copy_rect,
                        &mut close_rect,
                        &mut vscroll,
                        false,
                        copied,
                    );
                    continue;
                }
                let was = pressed_btn.take();
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                let now = if close_rect.contains(mx, my) {
                    Some(1)
                } else if copy_rect.contains(mx, my) {
                    Some(2)
                } else {
                    None
                };
                if was == Some(1) && now == Some(1) {
                    break;
                }
                if was == Some(2) && now == Some(2) {
                    clipboard.set_text(conn, parent, content.to_string());
                    copied = true;
                    draw(
                        &mut surf,
                        w,
                        h,
                        &mut scroll_y,
                        hover,
                        &mut copy_rect,
                        &mut close_rect,
                        &mut vscroll,
                        false,
                        copied,
                    );
                }
            }
            Event::KeyPress(k) if k.event == win.window => {
                let sym = keycode_keysym(conn, k.detail);
                if sym == 0xff1b {
                    break;
                }
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
}

/// App details dialog for Allowed apps page.
#[allow(clippy::too_many_arguments)]
pub fn show_app_details_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    app_row: &AllowedAppRow,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) {
    let app_disp = i18n::tr_dyn(&app_row.name);
    let mut lines = vec![
        format!("{} {app_disp}", i18n::tr("Name:")),
        format!(
            "{}: {}",
            i18n::tr("Ports"),
            if app_row.ports.is_empty() {
                i18n::tr("Any").into()
            } else {
                app_row.ports.replace('|', ", ")
            }
        ),
    ];
    if !app_row.description.is_empty() {
        lines.push(format!("{} {}", i18n::tr("Description:"), i18n::tr_dyn(&app_row.description)));
    }
    if !app_row.file.is_empty() {
        lines.push(format!("{}: /etc/ufw/applications.d/{}", i18n::tr("Profile"), app_row.file));
    }
    if app_row.lan_only {
        lines.push(i18n::tr("Scope: Local network only (subnet of connected interfaces)").into());
    }
    if let Some(ref prog) = app_row.program {
        if !prog.is_empty() {
            lines.push(format!("{} {prog}", i18n::tr("Program:")));
        }
    }
    let body = lines.join("\n\n");
    let title = if i18n::current_locale() == "en" {
        format!("{} Details", app_row.name)
    } else {
        format!("{app_disp} — {}", i18n::tr("Details"))
    };
    show_message_dialog(
        conn,
        screen_num,
        parent,
        text,
        icons,
        &title,
        &body,
        "info",
        scale,
        pal,
        repaint_parent,
    );
}

/// Network category dialog (Private vs Public for a clicked network interface).
#[allow(clippy::too_many_arguments)]
pub fn show_network_category_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    iface: &str,
    current_cat: &str,
    gate: Option<&str>,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> Option<String> {
    let title = if i18n::current_locale() == "en" {
        format!("Network Profile \u{2014} {iface}")
    } else {
        format!("{} \u{2014} {iface}", i18n::tr("Network Profiles"))
    };
    let Ok((win, cw, ch, wm_proto, wm_del)) = create_modal(
        conn,
        screen_num,
        parent,
        &title,
        490,
        296,
        scale,
    ) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut chosen_private = current_cat == "private";
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut hover = (-1, -1);
    let mut priv_r = UiRect::default();
    let mut pub_r = UiRect::default();
    let mut ok_r = UiRect::default();
    let mut cancel_r = UiRect::default();
    let mut accepted = false;
    let can_edit = gate.is_none();

    let mut draw = |surf: &mut ShmSurface,
                    w: i32,
                    h: i32,
                    chosen_private: bool,
                    hover: (i32, i32),
                    priv_r: &mut UiRect,
                    pub_r: &mut UiRect,
                    ok_r: &mut UiRect,
                    cancel_r: &mut UiRect| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        let pad = px(16, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let body_clip = UiRect::new(0, 0, w, (h - strip_h).max(0));
        let mut cy = pad;
        let head = if i18n::current_locale() == "en" {
            format!("Network profile for {iface}")
        } else {
            format!("{}: {iface}", i18n::tr("Network Profiles"))
        };
        cy += draw_wrapped_clipped(
            surf,
            text,
            pad,
            cy,
            (w - pad * 2).max(80),
            body_clip,
            &head,
            15.0,
            scale,
            FontRole::UiBold,
            pal.text,
            false,
        ) + px(12, scale);

        let ctl = px(16, scale);
        let card_pad = px(12, scale);
        let card_w = (w - pad * 2).max(80);
        let card_h = px(74, scale);
        let rad = ModernTokens::radius_px(pal.tok.r_card, card_w, card_h, scale);

        for (is_priv, title_s, desc_s) in [
            (
                true,
                i18n::tr("Private Network"),
                i18n::tr("Home or work network where you trust other devices"),
            ),
            (
                false,
                i18n::tr("Public Network"),
                i18n::tr("Stricter profile — LAN-only apps and discovery stay closed"),
            ),
        ] {
            let selected = chosen_private == is_priv;
            let cr = UiRect::new(pad, cy, card_w, card_h);
            let bg = if selected { pal.tok.accent_soft } else { pal.tok.card };
            let bcol = if selected { pal.tok.accent } else { pal.tok.border };
            let bw = if selected { px(2, scale).max(2) } else { line_t };
            fill_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, rad, bg);
            stroke_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, rad, bw, bcol);
            draw_radio_clipped(
                surf,
                cr.x + card_pad,
                cr.y + (card_h - ctl) / 2,
                ctl,
                body_clip,
                selected,
                can_edit,
                pal,
            );
            let tx = cr.x + card_pad + ctl + px(12, scale);
            let tw = (cr.right() - card_pad - tx).max(60);
            draw_text_top_clipped(
                surf,
                text,
                tx,
                cr.y + px(12, scale),
                body_clip,
                title_s,
                13.0,
                scale,
                FontRole::UiBold,
                pal.tok.text,
            );
            draw_wrapped_clipped(
                surf,
                text,
                tx,
                cr.y + px(33, scale),
                tw,
                body_clip,
                desc_s,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.tok.muted,
                false,
            );
            if is_priv {
                *priv_r = cr.intersect(body_clip);
            } else {
                *pub_r = cr.intersect(body_clip);
            }
            cy += card_h + px(10, scale);
        }

        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = h - strip_h + (strip_h - bh) / 2;
        let cancel_lbl = i18n::tr("Cancel");
        let save_lbl = i18n::tr("Save");
        let cw = button_width(text, cancel_lbl, false, scale);
        let ow = button_width(text, save_lbl, true, scale);
        *cancel_r = UiRect::new(w - pad - cw, by, cw, bh);
        *ok_r = UiRect::new(cancel_r.x - px(8, scale) - ow, by, ow, bh);
        draw_button(
            surf,
            text,
            icons,
            *ok_r,
            save_lbl,
            Some("shield_uac"),
            can_edit,
            can_edit && ok_r.contains(hover.0, hover.1),
            true,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            icons,
            *cancel_r,
            cancel_lbl,
            None,
            true,
            cancel_r.contains(hover.0, hover.1),
            false,
            scale,
            pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(
        &mut surf,
        w,
        h,
        chosen_private,
        hover,
        &mut priv_r,
        &mut pub_r,
        &mut ok_r,
        &mut cancel_r,
    );
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let mut pressed_cat: Option<u8> = None;

    while let Ok(ev) = conn.wait_for_event() {
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                draw(
                    &mut surf,
                    w,
                    h,
                    chosen_private,
                    hover,
                    &mut priv_r,
                    &mut pub_r,
                    &mut ok_r,
                    &mut cancel_r,
                );
            }
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                w = cn.width as i32;
                h = cn.height as i32;
                draw(
                    &mut surf,
                    w,
                    h,
                    chosen_private,
                    hover,
                    &mut priv_r,
                    &mut pub_r,
                    &mut ok_r,
                    &mut cancel_r,
                );
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                let ptr = cancel_r.contains(hover.0, hover.1)
                    || (can_edit
                        && (ok_r.contains(hover.0, hover.1)
                            || priv_r.contains(hover.0, hover.1)
                            || pub_r.contains(hover.0, hover.1)));
                cursors.set(
                    conn,
                    win.window,
                    if ptr {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                draw(
                    &mut surf,
                    w,
                    h,
                    chosen_private,
                    hover,
                    &mut priv_r,
                    &mut pub_r,
                    &mut ok_r,
                    &mut cancel_r,
                );
            }
            Event::ButtonPress(b) if b.event == win.window && b.detail == 1 => {
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                pressed_cat = if cancel_r.contains(mx, my) {
                    Some(1)
                } else if can_edit && priv_r.contains(mx, my) {
                    Some(2)
                } else if can_edit && pub_r.contains(mx, my) {
                    Some(3)
                } else if can_edit && ok_r.contains(mx, my) {
                    Some(4)
                } else {
                    None
                };
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                let was = pressed_cat.take();
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                let now = if cancel_r.contains(mx, my) {
                    Some(1)
                } else if can_edit && priv_r.contains(mx, my) {
                    Some(2)
                } else if can_edit && pub_r.contains(mx, my) {
                    Some(3)
                } else if can_edit && ok_r.contains(mx, my) {
                    Some(4)
                } else {
                    None
                };
                if was.is_some() && was == now {
                    match now {
                        Some(1) => break,
                        Some(2) => {
                            chosen_private = true;
                            draw(
                                &mut surf,
                                w,
                                h,
                                chosen_private,
                                hover,
                                &mut priv_r,
                                &mut pub_r,
                                &mut ok_r,
                                &mut cancel_r,
                            );
                        }
                        Some(3) => {
                            chosen_private = false;
                            draw(
                                &mut surf,
                                w,
                                h,
                                chosen_private,
                                hover,
                                &mut priv_r,
                                &mut pub_r,
                                &mut ok_r,
                                &mut cancel_r,
                            );
                        }
                        Some(4) => {
                            accepted = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }
            Event::KeyPress(k) if k.event == win.window => {
                let sym = keycode_keysym(conn, k.detail);
                if sym == 0xff1b {
                    break;
                }
                if sym == 0xff0d && can_edit {
                    accepted = true;
                    break;
                }
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
    if accepted {
        Some(if chosen_private {
            "private".into()
        } else {
            "public".into()
        })
    } else {
        None
    }
}

/// Turn on NFUA Firewall dialog showing proposed allow rules + exact `ufw` commands.
#[allow(clippy::too_many_arguments)]
pub fn show_turn_on_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    plan: &[PlanItem],
    gate: Option<&str>,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> Option<Vec<Value>> {
    let Ok((win, cw, ch, wm_proto, wm_del)) =
        create_modal(conn, screen_num, parent, i18n::tr("Turn on NFUA Firewall"), 680, 500, scale)
    else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut chosen: HashSet<String> = plan
        .iter()
        .filter(|p| p.on && !p.exists)
        .map(|p| p.key.clone())
        .collect();
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut scroll_y = 0i32;
    let mut hover = (-1, -1);
    let mut item_rects: Vec<(UiRect, String)> = Vec::new();
    let mut ok_r = UiRect::default();
    let mut cancel_r = UiRect::default();
    let mut vscroll: Option<VScrollbar> = None;
    let mut sb_drag: Option<i32> = None;
    let mut accepted = false;
    let can_edit = gate.is_none();

    let mut draw = |surf: &mut ShmSurface,
                    w: i32,
                    h: i32,
                    scroll_y: &mut i32,
                    chosen: &HashSet<String>,
                    hover: (i32, i32),
                    item_rects: &mut Vec<(UiRect, String)>,
                    ok_r: &mut UiRect,
                    cancel_r: &mut UiRect,
                    vscroll: &mut Option<VScrollbar>,
                    sb_dragging: bool| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        item_rects.clear();
        let pad = px(16, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let sb_w = px(14, scale);
        let body_h = (h - strip_h).max(0);
        let inner_w = (w - pad * 2 - sb_w).max(80);
        let body_clip = UiRect::new(0, 0, (w - sb_w).max(0), body_h);
        let start_y = pad - *scroll_y;
        let mut cy = start_y;

        cy += draw_wrapped_clipped(
            surf,
            text,
            pad,
            cy,
            inner_w,
            body_clip,
            i18n::tr("Proposed Allow Rules Before Enabling"),
            15.5,
            scale,
            FontRole::UiBold,
            pal.tok.text,
            false,
        ) + px(6, scale);
        cy += draw_wrapped_clipped(
            surf,
            text,
            pad,
            cy,
            inner_w,
            body_clip,
            crate::tr_tpl(
                "Selected rules are added first, then the firewall is turned on (one administrator prompt). Loopback, outgoing connections, and replies are always allowed.",
                "Спочатку додаються вибрані правила, а потім вмикається брандмауер (один запит адміністратора). Локальна петля (loopback), вихідні з’єднання та відповіді дозволені завжди.",
            ),
            12.0,
            scale,
            FontRole::UiRegular,
            pal.tok.muted,
            false,
        ) + px(12, scale);

        let cb_sz = px(16, scale);
        let cpad = px(12, scale);
        if plan.is_empty() {
            let empty_r = UiRect::new(pad, cy, inner_w, px(56, scale));
            draw_card_clipped(surf, empty_r, body_clip, scale, &pal.tok);
            draw_wrapped_clipped(
                surf,
                text,
                pad + cpad,
                cy + cpad,
                (inner_w - cpad * 2).max(40),
                body_clip,
                i18n::tr("No additional allow rules proposed. Turning on will block new unsolicited incoming connections."),
                12.0,
                scale,
                FontRole::UiRegular,
                pal.tok.text,
                false,
            );
            cy += empty_r.h + px(10, scale);
        } else {
            for p in plan {
                let checked = chosen.contains(&p.key) || p.exists;
                let tx = pad + cpad + cb_sz + px(10, scale);
                let tw = (inner_w - cpad * 2 - cb_sz - px(10, scale)).max(80);
                let p_title = i18n::tr_dyn(&p.title);
                let p_why = i18n::tr_dyn(&p.why);
                let th = measure_wrapped_height(text, &p_title, tw, 12.5, scale, FontRole::UiBold);
                let wh = measure_wrapped_height(text, &p_why, tw, 11.5, scale, FontRole::UiRegular);
                let cmd_s = p.commands.join("\n");
                let ch_h = measure_wrapped_height(text, &cmd_s, tw - px(14, scale), 11.0, scale, FontRole::Mono);
                let cmd_box_h = ch_h + px(10, scale);
                let row_h = cpad + th + px(4, scale) + wh + px(6, scale) + cmd_box_h + cpad;
                let row_r = UiRect::new(pad, cy, inner_w, row_h);
                let row_vis = row_r.intersect(body_clip);
                if !row_vis.is_empty() {
                    draw_card_clipped(surf, row_r, body_clip, scale, &pal.tok);
                    draw_checkbox_clipped(
                        surf,
                        pad + cpad,
                        cy + cpad + px(1, scale),
                        cb_sz,
                        body_clip,
                        checked,
                        can_edit && !p.exists,
                        pal,
                    );
                    let mut iy = cy + cpad;
                    iy += draw_wrapped_clipped(
                        surf, text, tx, iy, tw, body_clip, &p_title, 12.5, scale, FontRole::UiBold,
                        pal.tok.text, false,
                    ) + px(4, scale);
                    iy += draw_wrapped_clipped(
                        surf, text, tx, iy, tw, body_clip, &p_why, 11.5, scale, FontRole::UiRegular,
                        pal.tok.muted, false,
                    ) + px(6, scale);
                    let cmd_r = UiRect::new(tx, iy, tw, cmd_box_h);
                    let cmd_rad = ModernTokens::radius_px(pal.tok.r_input, cmd_r.w, cmd_r.h, scale);
                    fill_rounded_rect_clipped(surf, cmd_r, cmd_rad, body_clip, pal.tok.card2);
                    stroke_rounded_rect_clipped(surf, cmd_r, cmd_rad, line_t, body_clip, pal.tok.border);
                    draw_wrapped_clipped(
                        surf,
                        text,
                        tx + px(8, scale),
                        iy + px(5, scale),
                        (tw - px(16, scale)).max(40),
                        body_clip,
                        &cmd_s,
                        11.0,
                        scale,
                        FontRole::Mono,
                        pal.tok.muted,
                        false,
                    );
                    if can_edit && !p.exists {
                        item_rects.push((row_vis, p.key.clone()));
                    }
                }
                cy += row_h + px(8, scale);
            }
        }

        let content_h = (cy - start_y) + pad * 2;
        let max_s = (content_h - body_h).max(0);
        *scroll_y = (*scroll_y).clamp(0, max_s);
        *vscroll = None;
        if max_s > 0 {
            let sb_r = UiRect::new(w - sb_w, 0, sb_w, body_h);
            let min_thumb = (sb_r.w * 2).max(24).min(sb_r.h);
            let min_hit = (14.0 * scale).round() as i32;
            *vscroll = VScrollbar::compute(
                sb_r.x, sb_r.y, sb_r.w, sb_r.h, body_h, content_h, *scroll_y, min_thumb, min_hit,
            );
            let hov = sb_dragging || vscroll.is_some_and(|s| s.hit_track(hover.0, hover.1));
            draw_vscrollbar_clipped(
                surf,
                sb_r,
                sb_r,
                content_h,
                body_h,
                *scroll_y,
                hov,
                pal,
            );
        }

        surf.fill_rect(0, body_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, body_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = body_h + (strip_h - bh) / 2;
        let cancel_lbl = i18n::tr("Cancel");
        let turn_lbl = i18n::tr("Turn On Firewall");
        let cw = button_width(text, cancel_lbl, false, scale);
        let ow = button_width(text, turn_lbl, true, scale);
        *cancel_r = UiRect::new(w - pad - cw, by, cw, bh);
        *ok_r = UiRect::new(cancel_r.x - px(8, scale) - ow, by, ow, bh);
        draw_button(
            surf,
            text,
            icons,
            *ok_r,
            turn_lbl,
            Some("shield_uac"),
            can_edit,
            can_edit && ok_r.contains(hover.0, hover.1),
            true,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            icons,
            *cancel_r,
            cancel_lbl,
            None,
            true,
            cancel_r.contains(hover.0, hover.1),
            false,
            scale,
            pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(
        &mut surf,
        w,
        h,
        &mut scroll_y,
        &chosen,
        hover,
        &mut item_rects,
        &mut ok_r,
        &mut cancel_r,
        &mut vscroll,
        sb_drag.is_some(),
    );
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let mut pressed_turnon: Option<String> = None;

    while let Ok(ev) = conn.wait_for_event() {
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                draw(
                    &mut surf,
                    w,
                    h,
                    &mut scroll_y,
                    &chosen,
                    hover,
                    &mut item_rects,
                    &mut ok_r,
                    &mut cancel_r,
                    &mut vscroll,
                    sb_drag.is_some(),
                );
            }
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                w = cn.width as i32;
                h = cn.height as i32;
                draw(
                    &mut surf,
                    w,
                    h,
                    &mut scroll_y,
                    &chosen,
                    hover,
                    &mut item_rects,
                    &mut ok_r,
                    &mut cancel_r,
                    &mut vscroll,
                    sb_drag.is_some(),
                );
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                if let Some(grab) = sb_drag {
                    if let Some(sb) = vscroll {
                        scroll_y = sb.drag_scroll(hover.1, grab);
                        draw(
                            &mut surf,
                            w,
                            h,
                            &mut scroll_y,
                            &chosen,
                            hover,
                            &mut item_rects,
                            &mut ok_r,
                            &mut cancel_r,
                            &mut vscroll,
                            true,
                        );
                    }
                    continue;
                }
                let ptr = cancel_r.contains(hover.0, hover.1)
                    || (can_edit && ok_r.contains(hover.0, hover.1))
                    || vscroll.is_some_and(|s| s.hit_track(hover.0, hover.1))
                    || item_rects.iter().any(|(r, _)| r.contains(hover.0, hover.1));
                cursors.set(
                    conn,
                    win.window,
                    if ptr {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                draw(
                    &mut surf,
                    w,
                    h,
                    &mut scroll_y,
                    &chosen,
                    hover,
                    &mut item_rects,
                    &mut ok_r,
                    &mut cancel_r,
                    &mut vscroll,
                    false,
                );
            }
            Event::ButtonPress(b) if b.event == win.window => {
                if let Some(dir) = WheelCoalescer::dir_from_button(b.detail) {
                    scroll_y -= dir * px(18, scale);
                    draw(
                        &mut surf,
                        w,
                        h,
                        &mut scroll_y,
                        &chosen,
                        hover,
                        &mut item_rects,
                        &mut ok_r,
                        &mut cancel_r,
                        &mut vscroll,
                        sb_drag.is_some(),
                    );
                } else if b.detail == 1 {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if let Some(sb) = vscroll {
                        if let Some((grab, jump)) = sb.on_press(mx, my) {
                            if let Some(ns) = jump {
                                scroll_y = ns;
                            }
                            sb_drag = Some(grab);
                            draw(
                                &mut surf,
                                w,
                                h,
                                &mut scroll_y,
                                &chosen,
                                hover,
                                &mut item_rects,
                                &mut ok_r,
                                &mut cancel_r,
                                &mut vscroll,
                                true,
                            );
                            continue;
                        }
                    }
                    pressed_turnon = if cancel_r.contains(mx, my) {
                        Some("__cancel__".to_string())
                    } else if can_edit && ok_r.contains(mx, my) {
                        Some("__ok__".to_string())
                    } else {
                        item_rects
                            .iter()
                            .find(|(r, _)| r.contains(mx, my))
                            .map(|(_, k)| k.clone())
                    };
                }
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                if sb_drag.take().is_some() {
                    draw(
                        &mut surf,
                        w,
                        h,
                        &mut scroll_y,
                        &chosen,
                        hover,
                        &mut item_rects,
                        &mut ok_r,
                        &mut cancel_r,
                        &mut vscroll,
                        false,
                    );
                    continue;
                }
                let was = pressed_turnon.take();
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                let now = if cancel_r.contains(mx, my) {
                    Some("__cancel__".to_string())
                } else if can_edit && ok_r.contains(mx, my) {
                    Some("__ok__".to_string())
                } else {
                    item_rects
                        .iter()
                        .find(|(r, _)| r.contains(mx, my))
                        .map(|(_, k)| k.clone())
                };
                if was.is_some() && was == now {
                    match now.as_deref() {
                        Some("__cancel__") => break,
                        Some("__ok__") => {
                            accepted = true;
                            break;
                        }
                        Some(key) => {
                            if chosen.contains(key) {
                                chosen.remove(key);
                            } else {
                                chosen.insert(key.to_string());
                            }
                            draw(
                                &mut surf,
                                w,
                                h,
                                &mut scroll_y,
                                &chosen,
                                hover,
                                &mut item_rects,
                                &mut ok_r,
                                &mut cancel_r,
                                &mut vscroll,
                                false,
                            );
                        }
                        None => {}
                    }
                }
            }
            Event::KeyPress(k) if k.event == win.window => {
                let sym = keycode_keysym(conn, k.detail);
                if sym == 0xff1b {
                    break;
                }
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();

    if accepted {
        let mut out = Vec::new();
        for p in plan {
            if chosen.contains(&p.key) && !p.exists {
                out.push(p.fields.clone());
                if let Some(ref also) = p.also {
                    out.push(also.clone());
                }
            }
        }
        Some(out)
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub struct FwPropertiesResult {
    pub enabled: bool,
    pub block_private: bool,
    pub block_public: bool,
    pub logging: String,
}

/// NFUA Firewall Properties modal (modernized with `draw_card`, `draw_toggle_switch`, and pill chips).
#[allow(clippy::too_many_arguments)]
pub fn show_fw_properties_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    state: &FirewallState,
    gate: Option<&str>,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> Option<FwPropertiesResult> {
    let Ok((win, cw, ch, wm_proto, wm_del)) = create_modal(
        conn,
        screen_num,
        parent,
        i18n::tr("NFUA Firewall Properties"),
        540,
        400,
        scale,
    ) else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut res = FwPropertiesResult {
        enabled: state.enabled,
        block_private: state.block_all.private,
        block_public: state.block_all.public,
        logging: state.logging.clone(),
    };
    let can_edit = gate.is_none();
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut hover = (-1, -1);
    let mut accepted = false;
    let mut rects: Vec<(UiRect, &'static str)> = Vec::new();

    let mut draw = |surf: &mut ShmSurface,
                    w: i32,
                    h: i32,
                    res: &FwPropertiesResult,
                    hover: (i32, i32),
                    rects: &mut Vec<(UiRect, &'static str)>| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        rects.clear();
        let pad = px(16, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let body_clip = UiRect::new(0, 0, w, (h - strip_h).max(0));
        let card_w = (w - pad * 2).max(120);
        let cpad = px(14, scale);
        let sw_w = px(44, scale);
        let sw_h = px(22, scale);
        let mut cy = pad;

        // Card 1: Firewall State
        let c1_h = px(68, scale);
        let c1_r = UiRect::new(pad, cy, card_w, c1_h);
        draw_card(surf, c1_r.x, c1_r.y, c1_r.w, c1_r.h, scale, &pal.tok);
        draw_text_top_clipped(
            surf,
            text,
            c1_r.x + cpad,
            c1_r.y + px(14, scale),
            body_clip,
            i18n::tr("Firewall Protection"),
            13.5,
            scale,
            FontRole::UiBold,
            pal.tok.text,
        );
        let sub_state = if res.enabled {
            i18n::tr("Active across Private & Public profiles")
        } else {
            i18n::tr("Off (manual mode — incoming traffic unfiltered)")
        };
        draw_text_top_clipped(
            surf,
            text,
            c1_r.x + cpad,
            c1_r.y + px(36, scale),
            body_clip,
            sub_state,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.tok.muted,
        );
        let sw_r = UiRect::new(
            c1_r.right() - cpad - sw_w,
            c1_r.y + (c1_h - sw_h) / 2,
            sw_w,
            sw_h,
        );
        draw_toggle_modern_clipped(
            surf,
            sw_r,
            body_clip,
            res.enabled,
            can_edit,
            can_edit && sw_r.contains(hover.0, hover.1),
            false,
            &pal.tok,
        );
        if can_edit {
            rects.push((sw_r.intersect(body_clip), "fw_toggle"));
        }
        cy += c1_h + px(12, scale);

        // Card 2: Strict Incoming Blocking
        let c2_h = px(114, scale);
        let c2_r = UiRect::new(pad, cy, card_w, c2_h);
        draw_card(surf, c2_r.x, c2_r.y, c2_r.w, c2_r.h, scale, &pal.tok);
        draw_text_top_clipped(
            surf,
            text,
            c2_r.x + cpad,
            c2_r.y + px(12, scale),
            body_clip,
            i18n::tr("Block All Incoming Connections"),
            13.0,
            scale,
            FontRole::UiBold,
            pal.tok.text,
        );
        let row_h = px(34, scale);
        for (idx, (lbl, val, tag)) in [
            (
                i18n::tr("Private profile: block all incoming (ignore allowed apps)"),
                res.block_private,
                "block_priv",
            ),
            (
                i18n::tr("Public profile: block all incoming (ignore allowed apps)"),
                res.block_public,
                "block_pub",
            ),
        ]
        .iter()
        .enumerate()
        {
            let ry = c2_r.y + px(38, scale) + idx as i32 * row_h;
            let tx = c2_r.x + cpad;
            let t_sw_r = UiRect::new(c2_r.right() - cpad - sw_w, ry + (row_h - sw_h) / 2, sw_w, sw_h);
            draw_text_elided_cy_clipped(
                surf,
                text,
                tx,
                ry,
                row_h,
                (t_sw_r.x - tx - px(10, scale)).max(40),
                body_clip,
                lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                if res.enabled { pal.tok.text } else { pal.disabled_text },
            );
            let en = can_edit && res.enabled;
            draw_toggle_modern_clipped(
                surf,
                t_sw_r,
                body_clip,
                *val,
                en,
                en && t_sw_r.contains(hover.0, hover.1),
                false,
                &pal.tok,
            );
            if en {
                rects.push((t_sw_r.intersect(body_clip), *tag));
            }
        }
        cy += c2_h + px(12, scale);

        // Card 3: Kernel Logging Level
        let c3_h = px(90, scale);
        let c3_r = UiRect::new(pad, cy, card_w, c3_h);
        draw_card(surf, c3_r.x, c3_r.y, c3_r.w, c3_r.h, scale, &pal.tok);
        draw_text_top_clipped(
            surf,
            text,
            c3_r.x + cpad,
            c3_r.y + px(12, scale),
            body_clip,
            crate::tr_tpl("Logging Level", "Рівень журналювання"),
            13.0,
            scale,
            FontRole::UiBold,
            pal.tok.text,
        );
        let gap = px(8, scale);
        let pill_w = ((card_w - cpad * 2 - gap * 4) / 5).max(px(48, scale));
        let pill_h = px(30, scale);
        let py = c3_r.y + px(44, scale);
        for (i, &lvl) in LOG_LEVELS.iter().enumerate() {
            let rx = c3_r.x + cpad + i as i32 * (pill_w + gap);
            let r = UiRect::new(rx, py, pill_w, pill_h);
            let r_clip = r.intersect(body_clip);
            let active = res.logging == lvl;
            let hov = can_edit && r_clip.contains(hover.0, hover.1);
            let (bg, bcol, fg) = if active {
                (pal.tok.accent, Some(pal.tok.accent), pal.tok.accent_ink)
            } else if hov {
                (pal.tok.hover, Some(pal.tok.border_strong), pal.tok.text)
            } else {
                (pal.tok.card2, Some(pal.tok.border), pal.tok.muted)
            };
            draw_badge_pill_clipped(
                surf,
                text,
                r,
                body_clip,
                lvl,
                bg,
                bcol,
                fg,
                12.0,
                active,
                scale,
                pal.corner_style.is_rounded(),
            );
            if can_edit && !r_clip.is_empty() {
                let tag = match i {
                    0 => "log_off",
                    1 => "log_low",
                    2 => "log_medium",
                    3 => "log_high",
                    _ => "log_full",
                };
                rects.push((r_clip, tag));
            }
        }

        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = h - strip_h + (strip_h - bh) / 2;
        let cancel_lbl = i18n::tr("Cancel");
        let save_lbl = i18n::tr("Save Changes");
        let cw = button_width(text, cancel_lbl, false, scale);
        let ow = button_width(text, save_lbl, true, scale);
        let cancel_r = UiRect::new(w - pad - cw, by, cw, bh);
        let ok_r = UiRect::new(cancel_r.x - px(8, scale) - ow, by, ow, bh);
        draw_button(
            surf,
            text,
            icons,
            ok_r,
            save_lbl,
            Some("shield_uac"),
            can_edit,
            can_edit && ok_r.contains(hover.0, hover.1),
            true,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            icons,
            cancel_r,
            cancel_lbl,
            None,
            true,
            cancel_r.contains(hover.0, hover.1),
            false,
            scale,
            pal,
        );
        if can_edit {
            rects.push((ok_r, "ok"));
        }
        rects.push((cancel_r, "cancel"));
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(&mut surf, w, h, &res, hover, &mut rects);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let mut pressed_prop: Option<&'static str> = None;

    while let Ok(ev) = conn.wait_for_event() {
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                draw(&mut surf, w, h, &res, hover, &mut rects);
            }
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                w = cn.width as i32;
                h = cn.height as i32;
                draw(&mut surf, w, h, &res, hover, &mut rects);
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                let ptr = rects.iter().any(|(r, _)| r.contains(hover.0, hover.1));
                cursors.set(
                    conn,
                    win.window,
                    if ptr {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                draw(&mut surf, w, h, &res, hover, &mut rects);
            }
            Event::ButtonPress(b) if b.event == win.window && b.detail == 1 => {
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                pressed_prop = rects
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(mx, my))
                    .map(|(_, tag)| *tag);
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                let was = pressed_prop.take();
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                let now = rects
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(mx, my))
                    .map(|(_, tag)| *tag);
                if let Some(tag) = now.filter(|t| was == Some(*t)) {
                    match tag {
                        "cancel" => break,
                        "ok" => {
                            accepted = true;
                            break;
                        }
                        "fw_toggle" => res.enabled = !res.enabled,
                        "block_priv" => res.block_private = !res.block_private,
                        "block_pub" => res.block_public = !res.block_public,
                        "log_off" => res.logging = "off".into(),
                        "log_low" => res.logging = "low".into(),
                        "log_medium" => res.logging = "medium".into(),
                        "log_high" => res.logging = "high".into(),
                        "log_full" => res.logging = "full".into(),
                        _ => {}
                    }
                    draw(&mut surf, w, h, &res, hover, &mut rects);
                }
            }
            Event::KeyPress(k) if k.event == win.window => {
                let sym = keycode_keysym(conn, k.detail);
                if sym == 0xff1b {
                    break;
                }
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
    if accepted {
        Some(res)
    } else {
        None
    }
}

/// State snapshot used to apply presets and assemble `AddRule` / `UpdateRule` payloads cleanly.
struct RuleEditorPayloadInput<'a> {
    existing: Option<&'a FwRule>,
    default_dir: &'a str,
    allow_prefill: Option<&'a AllowPortSpec>,
    ports_locked: bool,
    name: &'a str,
    ports: &'a str,
    remote_addrs: &'a str,
    group: &'a str,
    action: &'a str,
    proto: &'a str,
    prof_priv: bool,
    prof_pub: bool,
    enabled: bool,
}

#[allow(clippy::too_many_arguments)]
fn apply_rule_preset(
    tag: &str,
    is_new_rule: bool,
    user_touched_profiles: bool,
    name: &mut String,
    ports: &mut String,
    proto: &mut String,
    prof_priv: &mut bool,
    prof_pub: &mut bool,
) {
    let (p_name, p_port, private_only) = match tag {
        "pre_ssh" => ("SSH", "22", true),
        "pre_http" => ("HTTP", "80", false),
        "pre_https" => ("HTTPS", "443", false),
        "pre_samba" => ("Samba", "445", true),
        _ => return,
    };
    *ports = p_port.into();
    *proto = "tcp".into();
    let cur = name.trim();
    if cur.is_empty() || matches!(cur, "SSH" | "HTTP" | "HTTPS" | "Samba") {
        *name = p_name.into();
    }
    if is_new_rule && private_only && !user_touched_profiles {
        *prof_priv = true;
        *prof_pub = false;
    }
}

fn build_rule_editor_payload(inp: &RuleEditorPayloadInput<'_>) -> Value {
    let mut profs = Vec::new();
    if inp.prof_priv {
        profs.push("private");
    }
    if inp.prof_pub {
        profs.push("public");
    }
    let clean_ports = if inp.ports_locked {
        String::new()
    } else {
        check_ports(inp.ports).unwrap_or_default()
    };
    let effective_dir = inp
        .existing
        .map(|r| r.direction.as_str())
        .unwrap_or(inp.default_dir);
    let is_outbound = effective_dir == "out";
    let (local_ports, remote_ports) = if inp.ports_locked {
        (String::new(), String::new())
    } else if is_outbound {
        (
            inp.existing.map(|r| r.local_ports.clone()).unwrap_or_default(),
            clean_ports,
        )
    } else {
        (
            clean_ports,
            inp.existing.map(|r| r.remote_ports.clone()).unwrap_or_default(),
        )
    };
    let local_addrs = inp
        .existing
        .map(|r| r.local_addresses.clone())
        .unwrap_or_default();
    let iface = inp
        .existing
        .map(|r| r.interface.as_str())
        .unwrap_or("");
    let desc = inp
        .existing
        .map(|r| r.description.as_str())
        .unwrap_or("");
    let mut obj = json!({
        "name": inp.name.trim(),
        "group": inp.group.trim(),
        "description": desc,
        "direction": effective_dir,
        "action": inp.action,
        "protocol": if inp.ports_locked { "any" } else { inp.proto },
        "local_ports": local_ports,
        "remote_ports": remote_ports,
        "local_addresses": local_addrs,
        "remote_addresses": inp.remote_addrs.trim(),
        "interface": iface,
        "profiles": profs,
        "enabled": inp.enabled,
    });
    if let Some(r) = inp.existing {
        if !r.app.is_empty() {
            obj["app"] = json!(r.app);
        }
        if !r.program.is_empty() {
            obj["program"] = json!(r.program);
        }
    } else if let Some(sp) = inp.allow_prefill {
        if !sp.program.is_empty() {
            obj["program"] = json!(sp.program);
        }
    }
    obj
}

/// Interactive Rule Properties / New Rule dialog (and Add an App when `allow_prefill` is passed).
/// Single-page C6 — Titanium Neon dialog with `12 lpx` cards, quick common-port presets
/// (`SSH 22`, `HTTP 80`, `HTTPS 443`, `Samba 445`, `Custom`), segmented `Allow | Deny | Reject | Limit`
/// and `TCP | UDP | Both` pills, `draw_toggle_switch` Enabled toggle, and clear inline validation.
#[allow(clippy::too_many_arguments)]
pub fn show_rule_editor_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    state: &FirewallState,
    existing: Option<&FwRule>,
    default_dir: &str,
    allow_prefill: Option<&AllowPortSpec>,
    gate: Option<&str>,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> Option<Value> {
    let lan_hit = allow_prefill.and_then(|sp| lan_profile_for(state, &sp.proto, &sp.port));
    let is_readonly = existing
        .map(|r| {
            r.origin == "builtin"
                || r.route
                || r.id.starts_with("block-all-")
                || r.id.starts_with("killswitch-")
        })
        .unwrap_or(false)
        || gate.is_some();

    let title = if allow_prefill.is_some() {
        i18n::tr("Allow an App or Port").to_string()
    } else if let Some(r) = existing {
        if i18n::current_locale() == "en" {
            format!("{} — Rule Properties", r.name)
        } else {
            format!("{} — {}", r.name, i18n::tr("Properties"))
        }
    } else if default_dir == "out" {
        i18n::tr("New Outbound Rule").to_string()
    } else {
        i18n::tr("New Inbound Rule").to_string()
    };

    let Ok((win, cw, ch, wm_proto, wm_del)) =
        create_modal(conn, screen_num, parent, &title, 620, 550, scale)
    else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);

    // Editable fields
    let mut name = if let Some(p) = lan_hit {
        if p.title.is_empty() {
            p.name.clone()
        } else {
            p.title.clone()
        }
    } else if let Some(sp) = allow_prefill {
        if sp.name.is_empty() {
            format!("Port {}", sp.port)
        } else {
            sp.name.clone()
        }
    } else if let Some(r) = existing {
        r.name.clone()
    } else {
        String::new()
    };
    let effective_dir = existing.map(|r| r.direction.as_str()).unwrap_or(default_dir);
    let is_outbound = effective_dir == "out";
    let mut ports = if let Some(p) = lan_hit {
        p.ports.replace('|', ", ")
    } else if let Some(sp) = allow_prefill {
        sp.port.replace(':', "-")
    } else if let Some(r) = existing {
        if is_outbound {
            r.remote_ports.replace(':', "-")
        } else {
            r.local_ports.replace(':', "-")
        }
    } else {
        String::new()
    };
    let mut remote_addrs = existing
        .map(|r| r.remote_addresses.join(", "))
        .unwrap_or_default();
    let mut group = if allow_prefill.is_some() {
        "Allowed apps".to_string()
    } else {
        existing.map(|r| r.group.clone()).unwrap_or_default()
    };
    let mut action = existing
        .map(|r| r.action.clone())
        .unwrap_or_else(|| "allow".into());
    let mut proto = if let Some(sp) = allow_prefill {
        sp.proto.clone()
    } else {
        existing
            .map(|r| r.protocol.clone())
            .unwrap_or_else(|| "tcp".into())
    };
    let mut prof_priv = if allow_prefill.is_some() {
        true
    } else {
        existing
            .map(|r| r.profiles.iter().any(|p| p == "private"))
            .unwrap_or(true)
    };
    let mut prof_pub = if allow_prefill.is_some() {
        false
    } else {
        existing
            .map(|r| r.profiles.iter().any(|p| p == "public"))
            .unwrap_or(true)
    };
    let mut enabled = existing.map(|r| r.enabled).unwrap_or(true);
    let mut user_touched_profiles = false;
    let mut focus_field: usize = 0; // 0=name, 1=ports, 2=remote_addrs, 3=group
    let mut err_msg = String::new();
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut hover = (-1, -1);
    let mut rects: Vec<(UiRect, &'static str)> = Vec::new();
    let mut accepted = false;
    let ports_locked =
        lan_hit.is_some() || existing.map(|r| !r.app.is_empty()).unwrap_or(false);

    #[allow(clippy::too_many_arguments)]
    let mut draw = |surf: &mut ShmSurface,
                    w: i32,
                    h: i32,
                    name: &str,
                    ports: &str,
                    remote_addrs: &str,
                    group: &str,
                    action: &str,
                    proto: &str,
                    prof_priv: bool,
                    prof_pub: bool,
                    enabled: bool,
                    focus: usize,
                    err_msg: &str,
                    hover: (i32, i32),
                    rects: &mut Vec<(UiRect, &'static str)>| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        rects.clear();
        let pad = px(16, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let body_clip = UiRect::new(0, 0, w, (h - strip_h).max(0));
        let card_w = (w - pad * 2).max(160);
        let cpad = px(14, scale);
        let port_label = if is_outbound {
            i18n::tr("Remote Port")
        } else {
            i18n::tr("Local Ports")
        };
        let lbl_keys = [
            i18n::tr("Rule Name"),
            port_label,
            i18n::tr("Remote Addr"),
            i18n::tr("Group"),
            i18n::tr("Action"),
            i18n::tr("Protocol"),
            i18n::tr("Profiles"),
        ];
        let max_lbl_w = lbl_keys
            .iter()
            .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiBold))
            .max()
            .unwrap_or(0);
        let lbl_w = px(120, scale).max(max_lbl_w + px(14, scale)).min(px(190, scale));
        let fld_x = pad + cpad + lbl_w;
        let fld_w = (pad + card_w - cpad - fld_x).max(120);
        let fld_h = px(30, scale);
        let mut cy = pad;

        // Optional info/read-only notice banner
        if let Some(lp) = lan_hit {
            let note = if i18n::current_locale() == "en" {
                format!(
                    "Local network only profile ({}): ports are fixed to {}.",
                    lp.name,
                    lp.ports.replace('|', ", ")
                )
            } else {
                format!(
                    "{} ({}): {}",
                    i18n::tr("Scope: Local network only (subnet of connected interfaces)"),
                    i18n::tr_dyn(&lp.name),
                    lp.ports.replace('|', ", ")
                )
            };
            let nh = measure_wrapped_height(text, &note, card_w - cpad * 2, 11.5, scale, FontRole::UiRegular) + px(16, scale);
            let nr = UiRect::new(pad, cy, card_w, nh);
            let nrad = ModernTokens::radius_px(pal.tok.r_input, nr.w, nr.h, scale);
            fill_rounded_rect(surf, nr.x, nr.y, nr.w, nr.h, nrad, pal.tok.accent_soft);
            stroke_rounded_rect(surf, nr.x, nr.y, nr.w, nr.h, nrad, line_t, pal.tok.accent);
            draw_wrapped_clipped(
                surf, text, nr.x + cpad, nr.y + px(8, scale), (card_w - cpad * 2).max(60),
                body_clip, &note, 11.5, scale, FontRole::UiRegular, pal.tok.text, false,
            );
            cy += nh + px(10, scale);
        } else if is_readonly {
            let note = if gate.is_some() {
                i18n::tr("Read-only automation session: changes are disabled.")
            } else {
                i18n::tr("Built-in or system-managed rule (read-only).")
            };
            let nh = px(32, scale);
            let nr = UiRect::new(pad, cy, card_w, nh);
            let nrad = ModernTokens::radius_px(pal.tok.r_input, nr.w, nr.h, scale);
            fill_rounded_rect(surf, nr.x, nr.y, nr.w, nr.h, nrad, pal.cp_warn_bg);
            stroke_rounded_rect(surf, nr.x, nr.y, nr.w, nr.h, nrad, line_t, pal.cp_warn_line);
            draw_text_elided_cy_clipped(
                surf, text, nr.x + cpad, nr.y, nr.h, (nr.w - cpad * 2).max(40), body_clip,
                note, 11.5, scale, FontRole::UiRegular, pal.tok.text,
            );
            cy += nh + px(10, scale);
        }

        // Card 1: Rule Details + Quick Common-Port Presets
        let show_presets = !is_readonly && !ports_locked;
        let preset_h = if show_presets { px(26, scale) + px(10, scale) } else { 0 };
        let c1_h = cpad + (fld_h + px(10, scale)) * 4 + preset_h + px(4, scale);
        let c1_r = UiRect::new(pad, cy, card_w, c1_h);
        draw_card(surf, c1_r.x, c1_r.y, c1_r.w, c1_r.h, scale, &pal.tok);
        let mut iy = cy + cpad;

        let fields: [(&str, &str, usize, bool, &'static str); 4] = [
            (i18n::tr("Rule Name"), name, 0, !is_readonly && lan_hit.is_none(), "f_name"),
            (port_label, ports, 1, !is_readonly && !ports_locked, "f_ports"),
            (i18n::tr("Remote Addr"), remote_addrs, 2, !is_readonly && lan_hit.is_none(), "f_remote"),
            (i18n::tr("Group"), group, 3, !is_readonly && lan_hit.is_none(), "f_group"),
        ];
        for (lbl, val, idx, editable, tag) in fields {
            draw_text_centered_y_clipped(
                surf,
                text,
                pad + cpad,
                iy,
                fld_h,
                UiRect::new(pad + cpad, iy, (lbl_w - px(8, scale)).max(0), fld_h).intersect(body_clip),
                lbl,
                12.0,
                scale,
                FontRole::UiBold,
                pal.tok.muted,
            );
            let r = UiRect::new(fld_x, iy, fld_w, fld_h);
            let r_clip = r.intersect(body_clip);
            let irad = ModernTokens::radius_px(pal.tok.r_input, r.w, r.h, scale);
            let is_foc = editable && focus == idx;
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, irad, pal.field);
            stroke_rounded_rect(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                irad,
                if is_foc { px(2, scale).max(2) } else { line_t },
                if is_foc { pal.field_border_focus } else { pal.field_border },
            );
            let display = if is_foc {
                format!("{val}|")
            } else if val.is_empty() && (idx == 1 || idx == 2) {
                i18n::tr("Any").to_string()
            } else if val.is_empty() && idx == 0 {
                i18n::tr("e.g. Web Server, SSH...").to_string()
            } else {
                val.to_string()
            };
            let fg = if !editable {
                pal.disabled_text
            } else if val.is_empty() && !is_foc {
                pal.tok.muted
            } else {
                pal.field_text
            };
            draw_text_elided_cy_clipped(
                surf,
                text,
                r.x + px(10, scale),
                r.y,
                r.h,
                (r.w - px(20, scale)).max(0),
                r_clip,
                &display,
                12.0,
                scale,
                FontRole::UiRegular,
                fg,
            );
            if editable && !r_clip.is_empty() {
                rects.push((r_clip, tag));
            }
            iy += fld_h + px(10, scale);

            // Quick Common-Port Presets directly under Local Ports
            if idx == 1 && show_presets {
                let ph = px(24, scale);
                draw_text_centered_y_clipped(
                    surf,
                    text,
                    pad + cpad,
                    iy,
                    ph,
                    UiRect::new(pad + cpad, iy, (lbl_w - px(8, scale)).max(0), ph).intersect(body_clip),
                    i18n::tr("Presets"),
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.muted,
                );
                let mut px_cur = fld_x;
                for &(plbl, pport, ptag) in &[
                    ("SSH 22", "22", "pre_ssh"),
                    ("HTTP 80", "80", "pre_http"),
                    ("HTTPS 443", "443", "pre_https"),
                    ("Samba 445", "445", "pre_samba"),
                    (i18n::tr("Custom"), "", "pre_custom"),
                ] {
                    let pw = text.measure_width(plbl, 11.0, scale, FontRole::UiBold) + px(16, scale);
                    if px_cur + pw > fld_x + fld_w + px(4, scale) {
                        break;
                    }
                    let pr = UiRect::new(px_cur, iy, pw, ph);
                    let active = !pport.is_empty() && ports.trim() == pport && proto == "tcp";
                    let phov = pr.intersect(body_clip).contains(hover.0, hover.1);
                    let (bg, bcol, fg) = if active {
                        (pal.tok.accent_soft, Some(pal.tok.accent), pal.tok.accent)
                    } else if phov {
                        (pal.tok.hover, Some(pal.tok.border_strong), pal.tok.text)
                    } else {
                        (pal.tok.card2, Some(pal.tok.border), pal.tok.muted)
                    };
                    draw_badge_pill_clipped(
                        surf,
                        text,
                        pr,
                        body_clip,
                        plbl,
                        bg,
                        bcol,
                        fg,
                        11.0,
                        active,
                        scale,
                        pal.corner_style.is_rounded(),
                    );
                    rects.push((pr.intersect(body_clip), ptag));
                    px_cur += pw + px(6, scale);
                }
                iy += ph + px(10, scale);
            }
        }
        cy += c1_h + px(12, scale);

        // Card 2: Action, Protocol & Profiles / Enabled
        let row_sp = px(38, scale);
        let c2_h = cpad * 2 + row_sp * 3 - px(6, scale);
        let c2_r = UiRect::new(pad, cy, card_w, c2_h);
        draw_card(surf, c2_r.x, c2_r.y, c2_r.w, c2_r.h, scale, &pal.tok);
        let mut py = cy + cpad;
        let pill_h = px(28, scale);

        // Action segmented pills (Allow | Deny | Reject | Limit)
        draw_text_centered_y_clipped(
            surf, text, pad + cpad, py, pill_h,
            UiRect::new(pad + cpad, py, (lbl_w - px(8, scale)).max(0), pill_h).intersect(body_clip),
            i18n::tr("Action"), 12.0, scale, FontRole::UiBold, pal.tok.muted,
        );
        let act_en = !is_readonly && allow_prefill.is_none();
        type ActionSegItem<'a> = (&'a str, &'a str, &'static str, (u8, u8, u8));
        let act_items: &[ActionSegItem<'_>] = &[
            ("allow", i18n::tr("Allow"), "a_allow", pal.tok.success),
            ("deny", i18n::tr("Deny"), "a_deny", pal.tok.danger),
            ("reject", i18n::tr("Reject"), "a_reject", pal.tok.danger),
            ("limit", i18n::tr("Limit"), "a_limit", pal.tok.warning),
        ];
        let act_gap = px(6, scale);
        let act_w = ((fld_w - act_gap * 3) / 4).max(px(62, scale));
        for (i, &(a_val, a_lbl, tag, sem_col)) in act_items.iter().enumerate() {
            let r = UiRect::new(fld_x + i as i32 * (act_w + act_gap), py, act_w, pill_h);
            let r_clip = r.intersect(body_clip);
            let active = action == a_val;
            let hov = act_en && r_clip.contains(hover.0, hover.1);
            let (bg, bcol, fg) = if active {
                (
                    mix_rgb(pal.tok.card, sem_col, if pal.is_light { 0.16 } else { 0.26 }),
                    Some(sem_col),
                    sem_col,
                )
            } else if hov {
                (pal.tok.hover, Some(pal.tok.border_strong), pal.tok.text)
            } else {
                (
                    pal.tok.card2,
                    Some(pal.tok.border),
                    if act_en { pal.tok.muted } else { pal.disabled_text },
                )
            };
            draw_badge_pill_clipped(
                surf,
                text,
                r,
                body_clip,
                a_lbl,
                bg,
                bcol,
                fg,
                12.0,
                active,
                scale,
                pal.corner_style.is_rounded(),
            );
            if act_en && !r_clip.is_empty() {
                rects.push((r_clip, tag));
            }
        }
        py += row_sp;

        // Protocol segmented pills (TCP | UDP | Both)
        draw_text_centered_y_clipped(
            surf, text, pad + cpad, py, pill_h,
            UiRect::new(pad + cpad, py, (lbl_w - px(8, scale)).max(0), pill_h).intersect(body_clip),
            i18n::tr("Protocol"), 12.0, scale, FontRole::UiBold, pal.tok.muted,
        );
        let proto_en = !is_readonly && !ports_locked;
        let proto_w = ((fld_w - act_gap * 2) / 3).min(px(108, scale)).max(px(66, scale));
        for (i, &(p_val, p_lbl, tag)) in [
            ("tcp", "TCP", "p_tcp"),
            ("udp", "UDP", "p_udp"),
            ("any", i18n::tr("Both"), "p_any"),
        ]
        .iter()
        .enumerate()
        {
            let r = UiRect::new(fld_x + i as i32 * (proto_w + act_gap), py, proto_w, pill_h);
            let r_clip = r.intersect(body_clip);
            let active = proto == p_val;
            let hov = proto_en && r_clip.contains(hover.0, hover.1);
            let (bg, bcol, fg) = if active {
                (pal.tok.accent, Some(pal.tok.accent), pal.tok.accent_ink)
            } else if hov {
                (pal.tok.hover, Some(pal.tok.border_strong), pal.tok.text)
            } else {
                (
                    pal.tok.card2,
                    Some(pal.tok.border),
                    if proto_en { pal.tok.muted } else { pal.disabled_text },
                )
            };
            draw_badge_pill_clipped(
                surf,
                text,
                r,
                body_clip,
                p_lbl,
                bg,
                bcol,
                fg,
                12.0,
                active,
                scale,
                pal.corner_style.is_rounded(),
            );
            if proto_en && !r_clip.is_empty() {
                rects.push((r_clip, tag));
            }
        }
        py += row_sp;

        // Profiles + Enabled toggle switch
        draw_text_centered_y_clipped(
            surf, text, pad + cpad, py, pill_h,
            UiRect::new(pad + cpad, py, (lbl_w - px(8, scale)).max(0), pill_h).intersect(body_clip),
            i18n::tr("Profiles"), 12.0, scale, FontRole::UiBold, pal.tok.muted,
        );
        let ctl = px(15, scale);
        let priv_lbl = i18n::tr("Private");
        let pub_lbl = if i18n::current_locale() == "en" {
            "Public"
        } else {
            i18n::tr("Public Network")
        };
        let en_lbl = i18n::tr("Enabled");
        let pr1_w = (ctl + px(12, scale) + text.measure_width(priv_lbl, 12.0, scale, FontRole::UiRegular)).max(px(88, scale));
        let pr2_w = (ctl + px(12, scale) + text.measure_width(pub_lbl, 12.0, scale, FontRole::UiRegular)).max(px(84, scale));
        let pr1 = UiRect::new(fld_x, py, pr1_w, pill_h);
        draw_checkbox_clipped(surf, pr1.x, py + (pill_h - ctl) / 2, ctl, body_clip, prof_priv, !is_readonly, pal);
        draw_text_centered_y_clipped(
            surf, text, pr1.x + ctl + px(7, scale), py, pill_h, pr1.intersect(body_clip),
            priv_lbl, 12.0, scale, FontRole::UiRegular, pal.tok.text,
        );
        let pr2 = UiRect::new(pr1.right() + px(8, scale), py, pr2_w, pill_h);
        draw_checkbox_clipped(surf, pr2.x, py + (pill_h - ctl) / 2, ctl, body_clip, prof_pub, !is_readonly, pal);
        draw_text_centered_y_clipped(
            surf, text, pr2.x + ctl + px(7, scale), py, pill_h, pr2.intersect(body_clip),
            pub_lbl, 12.0, scale, FontRole::UiRegular, pal.tok.text,
        );

        let sw_w = px(42, scale);
        let sw_h = px(22, scale);
        let en_lbl_w = text.measure_width(en_lbl, 12.0, scale, FontRole::UiBold);
        let sw_x = fld_x + fld_w - sw_w;
        let sw_r = UiRect::new(sw_x, py + (pill_h - sw_h) / 2, sw_w, sw_h);
        draw_text_centered_y_clipped(
            surf,
            text,
            sw_x - en_lbl_w - px(10, scale),
            py,
            pill_h,
            body_clip,
            en_lbl,
            12.0,
            scale,
            FontRole::UiBold,
            pal.tok.muted,
        );
        draw_toggle_modern_clipped(
            surf,
            sw_r,
            body_clip,
            enabled,
            !is_readonly,
            !is_readonly && sw_r.contains(hover.0, hover.1),
            false,
            &pal.tok,
        );
        if !is_readonly {
            rects.push((pr1.intersect(body_clip), "prof_priv"));
            rects.push((pr2.intersect(body_clip), "prof_pub"));
            rects.push((sw_r.intersect(body_clip), "enabled"));
        }
        cy += c2_h + px(10, scale);

        // Clear inline validation banner
        if !err_msg.is_empty() {
            let eh = measure_wrapped_height(text, err_msg, (card_w - cpad * 2).max(80), 11.5, scale, FontRole::UiBold)
                + px(14, scale);
            let er = UiRect::new(pad, cy, card_w, eh);
            let erad = ModernTokens::radius_px(pal.tok.r_input, er.w, er.h, scale);
            let ebg = mix_rgb(pal.tok.card, pal.tok.danger, if pal.is_light { 0.12 } else { 0.22 });
            fill_rounded_rect_clipped(surf, er, erad, body_clip, ebg);
            stroke_rounded_rect_clipped(surf, er, erad, line_t, body_clip, pal.tok.danger);
            draw_wrapped_clipped(
                surf,
                text,
                er.x + cpad,
                er.y + px(7, scale),
                (card_w - cpad * 2).max(60),
                body_clip,
                err_msg,
                11.5,
                scale,
                FontRole::UiBold,
                if pal.is_light { pal.tok.danger } else { (255, 190, 190) },
                false,
            );
        }

        // Bottom footer strip
        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = h - strip_h + (strip_h - bh) / 2;
        let cancel_lbl = if is_readonly {
            i18n::tr("Close")
        } else {
            i18n::tr("Cancel")
        };
        let cw = button_width(text, cancel_lbl, false, scale);
        let cancel_r = UiRect::new(w - pad - cw, by, cw, bh);
        if !is_readonly {
            let ok_lbl = if allow_prefill.is_some() {
                i18n::tr("Add Rule")
            } else if existing.is_some() {
                i18n::tr("Save Rule")
            } else {
                i18n::tr("Create Rule")
            };
            let ow = button_width(text, ok_lbl, true, scale);
            let ok_r = UiRect::new(cancel_r.x - px(8, scale) - ow, by, ow, bh);
            draw_button(
                surf,
                text,
                icons,
                ok_r,
                ok_lbl,
                Some("shield_uac"),
                true,
                ok_r.contains(hover.0, hover.1),
                true,
                scale,
                pal,
            );
            rects.push((ok_r, "ok"));
        }
        draw_button(
            surf,
            text,
            icons,
            cancel_r,
            cancel_lbl,
            None,
            true,
            cancel_r.contains(hover.0, hover.1),
            is_readonly,
            scale,
            pal,
        );
        rects.push((cancel_r, "cancel"));
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(
        &mut surf,
        w,
        h,
        &name,
        &ports,
        &remote_addrs,
        &group,
        &action,
        &proto,
        prof_priv,
        prof_pub,
        enabled,
        focus_field,
        &err_msg,
        hover,
        &mut rects,
    );
    let _ = conn.map_window(win.window);
    let _ = conn.flush();

    let try_accept = |name: &str,
                      ports: &str,
                      remote_addrs: &str,
                      prof_priv: bool,
                      prof_pub: bool,
                      err_msg: &mut String|
     -> bool {
        if lan_hit.is_none() {
            if let Err(e) = check_name(name) {
                *err_msg = i18n::tr_dyn(&e).into_owned();
                return false;
            }
            if !ports_locked {
                if let Err(e) = check_ports(ports) {
                    *err_msg = i18n::tr_dyn(&e).into_owned();
                    return false;
                }
            }
            if let Err(e) = check_addresses(remote_addrs) {
                *err_msg = i18n::tr_dyn(&e).into_owned();
                return false;
            }
        }
        if !prof_priv && !prof_pub {
            *err_msg = i18n::tr("Select at least one network profile (Private or Public).").into();
            return false;
        }
        err_msg.clear();
        true
    };
    let mut pressed_rule: Option<&'static str> = None;

    while let Ok(ev) = conn.wait_for_event() {
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                draw(
                    &mut surf,
                    w,
                    h,
                    &name,
                    &ports,
                    &remote_addrs,
                    &group,
                    &action,
                    &proto,
                    prof_priv,
                    prof_pub,
                    enabled,
                    focus_field,
                    &err_msg,
                    hover,
                    &mut rects,
                );
            }
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                w = cn.width as i32;
                h = cn.height as i32;
                draw(
                    &mut surf,
                    w,
                    h,
                    &name,
                    &ports,
                    &remote_addrs,
                    &group,
                    &action,
                    &proto,
                    prof_priv,
                    prof_pub,
                    enabled,
                    focus_field,
                    &err_msg,
                    hover,
                    &mut rects,
                );
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                let ck = match rects
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(hover.0, hover.1))
                    .map(|(_, t)| *t)
                {
                    Some("f_name" | "f_ports" | "f_remote" | "f_group") => CursorKind::Text,
                    Some(_) => CursorKind::Pointer,
                    None => CursorKind::Arrow,
                };
                cursors.set(conn, win.window, ck);
                draw(
                    &mut surf,
                    w,
                    h,
                    &name,
                    &ports,
                    &remote_addrs,
                    &group,
                    &action,
                    &proto,
                    prof_priv,
                    prof_pub,
                    enabled,
                    focus_field,
                    &err_msg,
                    hover,
                    &mut rects,
                );
            }
            Event::ButtonPress(b) if b.event == win.window && b.detail == 1 => {
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                pressed_rule = rects
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(mx, my))
                    .map(|(_, tag)| *tag);
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                let was = pressed_rule.take();
                let (mx, my) = (b.event_x as i32, b.event_y as i32);
                let now = rects
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(mx, my))
                    .map(|(_, tag)| *tag);
                if let Some(tag) = now.filter(|t| was == Some(*t)) {
                    match tag {
                        "cancel" => break,
                        "ok" => {
                            if try_accept(&name, &ports, &remote_addrs, prof_priv, prof_pub, &mut err_msg) {
                                accepted = true;
                                break;
                            }
                        }
                        "f_name" => focus_field = 0,
                        "f_ports" => focus_field = 1,
                        "f_remote" => focus_field = 2,
                        "f_group" => focus_field = 3,
                        "pre_ssh" | "pre_http" | "pre_https" | "pre_samba" => {
                            apply_rule_preset(
                                tag,
                                existing.is_none(),
                                user_touched_profiles,
                                &mut name,
                                &mut ports,
                                &mut proto,
                                &mut prof_priv,
                                &mut prof_pub,
                            );
                        }
                        "pre_custom" => {
                            focus_field = 1;
                        }
                        "p_tcp" => proto = "tcp".into(),
                        "p_udp" => proto = "udp".into(),
                        "p_any" => proto = "any".into(),
                        "a_allow" => action = "allow".into(),
                        "a_deny" => action = "deny".into(),
                        "a_reject" => action = "reject".into(),
                        "a_limit" => action = "limit".into(),
                        "prof_priv" => {
                            prof_priv = !prof_priv;
                            user_touched_profiles = true;
                        }
                        "prof_pub" => {
                            prof_pub = !prof_pub;
                            user_touched_profiles = true;
                        }
                        "enabled" => enabled = !enabled,
                        _ => {}
                    }
                    draw(
                        &mut surf,
                        w,
                        h,
                        &name,
                        &ports,
                        &remote_addrs,
                        &group,
                        &action,
                        &proto,
                        prof_priv,
                        prof_pub,
                        enabled,
                        focus_field,
                        &err_msg,
                        hover,
                        &mut rects,
                    );
                }
            }
            Event::KeyPress(k) if k.event == win.window => {
                let sym = keycode_keysym(conn, k.detail);
                if sym == 0xff1b {
                    break;
                }
                if sym == 0xff09 {
                    focus_field = (focus_field + 1) % 4;
                } else if sym == 0xff0d && !is_readonly {
                    if try_accept(&name, &ports, &remote_addrs, prof_priv, prof_pub, &mut err_msg) {
                        accepted = true;
                        break;
                    }
                } else if !is_readonly {
                    let target: Option<&mut String> = match focus_field {
                        0 if lan_hit.is_none() => Some(&mut name),
                        1 if !ports_locked => Some(&mut ports),
                        2 if lan_hit.is_none() => Some(&mut remote_addrs),
                        3 if lan_hit.is_none() => Some(&mut group),
                        _ => None,
                    };
                    if let Some(buf) = target {
                        if sym == 0xff08 {
                            buf.pop();
                        } else {
                            if let Some(ch) = typing::typed_char(conn, k.detail, k.state) {
                                typing::push_char(buf, ch, 80);
                            }
                        }
                    }
                }
                draw(
                    &mut surf,
                    w,
                    h,
                    &name,
                    &ports,
                    &remote_addrs,
                    &group,
                    &action,
                    &proto,
                    prof_priv,
                    prof_pub,
                    enabled,
                    focus_field,
                    &err_msg,
                    hover,
                    &mut rects,
                );
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();

    if !accepted {
        return None;
    }
    if let Some(lp) = lan_hit {
        return Some(json!({
            "app_key": format!("app:{}", lp.name),
            "name": name,
            "private": prof_priv,
            "public": prof_pub,
        }));
    }
    Some(build_rule_editor_payload(&RuleEditorPayloadInput {
        existing,
        default_dir,
        allow_prefill,
        ports_locked,
        name: &name,
        ports: &ports,
        remote_addrs: &remote_addrs,
        group: &group,
        action: &action,
        proto: &proto,
        prof_priv,
        prof_pub,
        enabled,
    }))
}

pub(crate) fn browse_for_program() -> Option<String> {
    let title = i18n::tr("Browse for an app");
    let all_filter = format!("{}|*", i18n::tr("All files"));
    if let Ok(out) = Command::new("nfua-filedialog")
        .args([
            "--open",
            "--title",
            title,
            "--dir",
            "/usr/bin",
            "--filter",
            &all_filter,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(p);
            }
        }
        return None;
    }
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            &format!("--title={title}"),
            "--filename=/usr/bin/",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(p);
            }
        }
    }
    None
}

/// C6 — Titanium Neon "Add an app" modal: pick from currently listening apps or browse an
/// executable, auto-detect listening ports, choose Protocol & Private/Public network types.
#[allow(clippy::too_many_arguments)]
pub fn show_add_app_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    state: &FirewallState,
    prefill: Option<&AllowPortSpec>,
    gate: Option<&str>,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> Option<Value> {
    let lan_hit = prefill.and_then(|sp| lan_profile_for(state, &sp.proto, &sp.port).cloned());
    let apps: Vec<ListeningApp> = listening_apps();

    let mut path_str = prefill.map(|s| s.program.clone()).unwrap_or_default();
    let mut name_str = prefill.map(|s| s.name.clone()).unwrap_or_default();
    let mut proto = prefill
        .map(|s| s.proto.clone())
        .unwrap_or_else(|| "any".into());
    let mut ports_str = prefill
        .map(|s| s.port.replace(':', "-"))
        .unwrap_or_default();
    let mut prof_priv = true;
    let mut prof_pub = false;
    let mut selected_app: Option<usize> = None;
    let mut list_scroll = 0i32;
    let mut focus_field: usize = 0; // 0=path, 1=name, 2=ports
    let mut err_msg = String::new();
    let is_locked = lan_hit.is_some();

    let Ok((win, cw, ch, wm_proto, wm_del)) =
        create_modal(conn, screen_num, parent, i18n::tr("Add an app"), 590, 540, scale)
    else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut hover = (-1, -1);
    let mut rects: Vec<(UiRect, String)> = Vec::new();
    let mut list_box = UiRect::default();
    let mut list_vscroll: Option<VScrollbar> = None;
    let mut list_sb_drag: Option<i32> = None;
    let mut accepted = false;

    let mut draw = |surf: &mut ShmSurface,
                    w: i32,
                    h: i32,
                    path_str: &str,
                    name_str: &str,
                    proto: &str,
                    ports_str: &str,
                    prof_priv: bool,
                    prof_pub: bool,
                    selected_app: Option<usize>,
                    list_scroll: i32,
                    focus_field: usize,
                    err_msg: &str,
                    hover: (i32, i32),
                    rects: &mut Vec<(UiRect, String)>,
                    list_box: &mut UiRect,
                    list_vscroll: &mut Option<VScrollbar>,
                    list_sb_dragging: bool| {
        rects.clear();
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        let pad = px(16, scale);
        let cpad = px(14, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let card_w = (w - pad * 2).max(160);
        let body_clip = UiRect::new(0, 0, w, (h - strip_h).max(40));
        let mut cy = pad;

        if let Some(lp) = lan_hit.as_ref() {
            let note = if i18n::current_locale() == "en" {
                format!(
                    "Local network only: \u{201c}{}\u{201d} is allowed only from local subnets of the chosen network types.",
                    lp.title
                )
            } else {
                format!(
                    "{}: \u{201c}{}\u{201d}",
                    i18n::tr("Scope: Local network only (subnet of connected interfaces)"),
                    i18n::tr_dyn(&lp.title)
                )
            };
            let nh = measure_wrapped_height(text, &note, (card_w - cpad * 2).max(80), 11.5, scale, FontRole::UiRegular)
                + px(16, scale);
            let nr = UiRect::new(pad, cy, card_w, nh);
            draw_card_clipped(surf, nr, body_clip, scale, &pal.tok);
            draw_wrapped_clipped(
                surf, text, nr.x + cpad, nr.y + px(8, scale), (card_w - cpad * 2).max(80),
                body_clip, &note, 11.5, scale, FontRole::UiRegular, pal.tok.accent, false,
            );
            cy += nh + px(10, scale);
        }

        // Card 1: Currently listening apps
        let row_h = px(28, scale);
        let list_h = px(116, scale);
        let c1_h = px(34, scale) + list_h + cpad;
        let c1 = UiRect::new(pad, cy, card_w, c1_h);
        draw_card_clipped(surf, c1, body_clip, scale, &pal.tok);
        draw_text_top_clipped(
            surf, text, c1.x + cpad, c1.y + px(10, scale), body_clip,
            i18n::tr("Apps listening on the network now"), 12.0, scale, FontRole::UiBold, pal.tok.text,
        );
        let lb = UiRect::new(c1.x + cpad, c1.y + px(32, scale), (card_w - cpad * 2).max(80), list_h);
        *list_box = lb;
        let lrad = ModernTokens::radius_px(pal.tok.r_input, lb.w, lb.h, scale);
        fill_rounded_rect_clipped(surf, lb, lrad, body_clip, pal.tok.card2);
        stroke_rounded_rect_clipped(surf, lb, lrad, line_t, body_clip, pal.tok.border);

        if apps.is_empty() {
            draw_text_centered_y_clipped(
                surf, text, lb.x + px(10, scale), lb.y, lb.h, lb.intersect(body_clip),
                i18n::tr("(none of your programs is listening on the network right now)"),
                11.5, scale, FontRole::UiRegular, pal.tok.muted,
            );
        } else {
            let clip_l = lb.intersect(body_clip);
            let mut ry = lb.y - list_scroll;
            for (idx, app) in apps.iter().enumerate() {
                let rr = UiRect::new(lb.x + px(2, scale), ry, (lb.w - px(14, scale)).max(40), row_h);
                if rr.bottom() > clip_l.y && rr.y < clip_l.bottom() {
                    let is_sel = selected_app == Some(idx);
                    let is_hov = !is_locked && rr.intersect(clip_l).contains(hover.0, hover.1);
                    let row_rad = pal.radius(4, rr.w, rr.h, scale);
                    if is_sel {
                        fill_rounded_rect_clipped(surf, rr, row_rad, clip_l, pal.tok.accent_soft);
                    } else if is_hov {
                        fill_rounded_rect_clipped(surf, rr, row_rad, clip_l, pal.tok.card);
                    }
                    let line = format!("{}  ({})", app.name, app.summary);
                    draw_text_elided_cy_clipped(
                        surf, text, rr.x + px(8, scale), rr.y, rr.h,
                        (rr.w - px(16, scale)).max(20), clip_l, &line,
                        11.5, scale, if is_sel { FontRole::UiBold } else { FontRole::UiRegular },
                        if is_sel { pal.tok.accent } else { pal.tok.text },
                    );
                    if !is_locked {
                        rects.push((rr.intersect(clip_l), format!("app:{idx}")));
                    }
                }
                ry += row_h;
            }
            let total_h = apps.len() as i32 * row_h;
            *list_vscroll = None;
            if total_h > lb.h {
                let sb = UiRect::new(lb.right() - px(10, scale), lb.y + px(2, scale), px(8, scale), lb.h - px(4, scale));
                let min_thumb = (sb.w * 2).max(24).min(sb.h);
                let min_hit = (14.0 * scale).round() as i32;
                *list_vscroll = VScrollbar::compute(
                    sb.x, sb.y, sb.w, sb.h, lb.h, total_h, list_scroll, min_thumb, min_hit,
                );
                let hov = list_sb_dragging || list_vscroll.is_some_and(|s| s.hit_track(hover.0, hover.1));
                draw_vscrollbar_clipped(surf, sb, clip_l, total_h, lb.h, list_scroll, hov, pal);
            }
        }
        cy += c1_h + px(10, scale);

        // Card 2: App path, Name, Protocol, Ports, Network types
        let lbls = [
            i18n::tr("Path"),
            i18n::tr("Name"),
            i18n::tr("Protocol"),
            i18n::tr("Ports"),
            i18n::tr("Networks"),
        ];
        let max_lbl_w = lbls
            .iter()
            .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiBold))
            .max()
            .unwrap_or(0);
        let lbl_w = px(92, scale).max(max_lbl_w + px(14, scale)).min(px(160, scale));
        let fld_x = pad + cpad + lbl_w;
        let fld_w = (card_w - cpad * 2 - lbl_w).max(120);
        let inp_h = px(28, scale);
        let row_sp = px(36, scale);
        let c2_h = cpad * 2 + row_sp * 5 + px(22, scale);
        let c2 = UiRect::new(pad, cy, card_w, c2_h);
        draw_card_clipped(surf, c2, body_clip, scale, &pal.tok);

        let mut py = c2.y + cpad;
        let browse_lbl = i18n::tr("Browse...");
        let browse_w = button_width(text, browse_lbl, false, scale);
        let path_w = (fld_w - browse_w - px(8, scale)).max(80);
        let draw_input = |surf: &mut ShmSurface,
                          text: &mut TextEngine,
                          label: &str,
                          val: &str,
                          placeholder: &str,
                          y: i32,
                          iw: i32,
                          focused: bool,
                          tag: &str,
                          rects: &mut Vec<(UiRect, String)>| {
            draw_text_centered_y_clipped(
                surf, text, pad + cpad, y, inp_h,
                UiRect::new(pad + cpad, y, (lbl_w - px(8, scale)).max(0), inp_h).intersect(body_clip),
                label, 12.0, scale, FontRole::UiBold, pal.tok.muted,
            );
            let ir = UiRect::new(fld_x, y, iw, inp_h);
            let rad = ModernTokens::radius_px(pal.tok.r_input, ir.w, ir.h, scale);
            fill_rounded_rect_clipped(surf, ir, rad, body_clip, pal.tok.card2);
            stroke_rounded_rect_clipped(
                surf, ir, rad, line_t, body_clip,
                if focused && !is_locked { pal.tok.accent } else { pal.tok.border },
            );
            let disp = if val.is_empty() && !focused { placeholder } else { val };
            let col = if val.is_empty() && !focused { pal.tok.muted } else { pal.tok.text };
            let shown = if focused && !is_locked { format!("{val}|") } else { disp.to_string() };
            draw_text_elided_cy_clipped(
                surf, text, ir.x + px(8, scale), ir.y, ir.h, (ir.w - px(16, scale)).max(20),
                ir.intersect(body_clip), &shown, 12.0, scale, FontRole::UiRegular, col,
            );
            if !is_locked {
                rects.push((ir.intersect(body_clip), tag.to_string()));
            }
        };

        let path_ph = if i18n::current_locale() == "en" {
            "/usr/bin/app (optional)"
        } else {
            "/usr/bin/app"
        };
        draw_input(surf, text, i18n::tr("Path"), path_str, path_ph, py, path_w, focus_field == 0, "field:0", rects);
        let br_r = UiRect::new(fld_x + path_w + px(8, scale), py, browse_w, inp_h);
        draw_button(
            surf, text, icons, br_r, browse_lbl, None, !is_locked,
            !is_locked && br_r.contains(hover.0, hover.1), false, scale, pal,
        );
        if !is_locked {
            rects.push((br_r.intersect(body_clip), "browse".into()));
        }
        py += row_sp;

        draw_input(surf, text, i18n::tr("Name"), name_str, i18n::tr("Rule display name"), py, fld_w, focus_field == 1, "field:1", rects);
        py += row_sp;

        // Protocol pills
        draw_text_centered_y_clipped(
            surf, text, pad + cpad, py, inp_h,
            UiRect::new(pad + cpad, py, (lbl_w - px(8, scale)).max(0), inp_h).intersect(body_clip),
            i18n::tr("Protocol"), 12.0, scale, FontRole::UiBold, pal.tok.muted,
        );
        let p_opts = [("any", i18n::tr("TCP and UDP")), ("tcp", "TCP"), ("udp", "UDP")];
        let mut px_cur = fld_x;
        for (pk, plbl) in p_opts {
            let tw = text.measure_width(plbl, 11.5, scale, FontRole::UiBold);
            let pw = tw + px(22, scale);
            let pr = UiRect::new(px_cur, py, pw, inp_h);
            let active = proto == pk;
            let hov = !is_locked && pr.contains(hover.0, hover.1);
            let rad = ModernTokens::radius_px(pal.tok.r_input, pr.w, pr.h, scale);
            let bg = if active {
                pal.tok.accent_soft
            } else if hov {
                pal.tok.card2
            } else {
                pal.tok.card
            };
            let brd = if active { pal.tok.accent } else { pal.tok.border };
            fill_rounded_rect_clipped(surf, pr, rad, body_clip, bg);
            stroke_rounded_rect_clipped(surf, pr, rad, line_t, body_clip, brd);
            draw_text_centered_y_clipped(
                surf, text, pr.x + (pr.w - tw) / 2, pr.y, pr.h, pr.intersect(body_clip),
                plbl, 11.5, scale, FontRole::UiBold,
                if active { pal.tok.accent } else { pal.tok.text },
            );
            if !is_locked {
                rects.push((pr.intersect(body_clip), format!("proto:{pk}")));
            }
            px_cur += pw + px(8, scale);
        }
        py += row_sp;

        draw_input(surf, text, i18n::tr("Ports"), ports_str, i18n::tr("e.g. 51413 or 27031-27036"), py, fld_w, focus_field == 2, "field:2", rects);
        py += row_sp;

        // Network types checkboxes
        draw_text_centered_y_clipped(
            surf, text, pad + cpad, py, inp_h,
            UiRect::new(pad + cpad, py, (lbl_w - px(8, scale)).max(0), inp_h).intersect(body_clip),
            i18n::tr("Networks"), 12.0, scale, FontRole::UiBold, pal.tok.muted,
        );
        let ctl = px(15, scale);
        let priv_lbl = i18n::tr("Private");
        let pub_lbl = if i18n::current_locale() == "en" {
            "Public"
        } else {
            i18n::tr("Public Network")
        };
        let pr1_w = (ctl + px(14, scale) + text.measure_width(priv_lbl, 12.0, scale, FontRole::UiRegular)).max(px(108, scale));
        let pr2_w = (ctl + px(14, scale) + text.measure_width(pub_lbl, 12.0, scale, FontRole::UiRegular)).max(px(108, scale));
        let pr1 = UiRect::new(fld_x, py, pr1_w, inp_h);
        draw_checkbox_clipped(surf, pr1.x, py + (inp_h - ctl) / 2, ctl, body_clip, prof_priv, true, pal);
        draw_text_centered_y_clipped(
            surf, text, pr1.x + ctl + px(7, scale), py, inp_h, pr1.intersect(body_clip),
            priv_lbl, 12.0, scale, FontRole::UiRegular, pal.tok.text,
        );
        let pr2 = UiRect::new(pr1.right() + px(10, scale), py, pr2_w, inp_h);
        draw_checkbox_clipped(surf, pr2.x, py + (inp_h - ctl) / 2, ctl, body_clip, prof_pub, true, pal);
        draw_text_centered_y_clipped(
            surf, text, pr2.x + ctl + px(7, scale), py, inp_h, pr2.intersect(body_clip),
            pub_lbl, 12.0, scale, FontRole::UiRegular, pal.tok.text,
        );
        rects.push((pr1.intersect(body_clip), "prof_priv".into()));
        rects.push((pr2.intersect(body_clip), "prof_pub".into()));
        py += row_sp;

        draw_text_elided_cy_clipped(
            surf, text, pad + cpad, py, px(20, scale), (card_w - cpad * 2).max(80),
            body_clip, crate::tr_tpl(
                "The firewall filters by port: running apps have their listening ports filled in automatically.",
                "Брандмауер фільтрує за портом: для запущених програм порти прослуховування підставляються автоматично.",
            ),
            11.0, scale, FontRole::UiRegular, pal.tok.muted,
        );
        cy += c2_h + px(8, scale);

        if !err_msg.is_empty() {
            let eh = measure_wrapped_height(text, err_msg, (card_w - cpad * 2).max(80), 11.5, scale, FontRole::UiBold)
                + px(12, scale);
            let er = UiRect::new(pad, cy, card_w, eh);
            let erad = ModernTokens::radius_px(pal.tok.r_input, er.w, er.h, scale);
            let ebg = mix_rgb(pal.tok.card, pal.tok.danger, if pal.is_light { 0.12 } else { 0.22 });
            fill_rounded_rect_clipped(surf, er, erad, body_clip, ebg);
            stroke_rounded_rect_clipped(surf, er, erad, line_t, body_clip, pal.tok.danger);
            draw_wrapped_clipped(
                surf, text, er.x + cpad, er.y + px(6, scale), (card_w - cpad * 2).max(60),
                body_clip, err_msg, 11.5, scale, FontRole::UiBold,
                if pal.is_light { pal.tok.danger } else { (255, 190, 190) }, false,
            );
        }

        // Bottom strip
        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = h - strip_h + (strip_h - bh) / 2;
        let cancel_lbl = i18n::tr("Cancel");
        let add_lbl = i18n::tr("Add");
        let cw_b = button_width(text, cancel_lbl, false, scale);
        let cancel_r = UiRect::new(w - pad - cw_b, by, cw_b, bh);
        let ok_enabled = gate.is_none();
        let ow = button_width(text, add_lbl, true, scale);
        let ok_r = UiRect::new(cancel_r.x - px(8, scale) - ow, by, ow, bh);
        draw_button(
            surf, text, icons, ok_r, add_lbl, Some("shield_uac"), ok_enabled,
            ok_enabled && ok_r.contains(hover.0, hover.1), true, scale, pal,
        );
        draw_button(
            surf, text, icons, cancel_r, cancel_lbl, None, true,
            cancel_r.contains(hover.0, hover.1), false, scale, pal,
        );
        if ok_enabled {
            rects.push((ok_r, "ok".into()));
        }
        rects.push((cancel_r, "cancel".into()));
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(
        &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
        prof_priv, prof_pub, selected_app, list_scroll, focus_field,
        &err_msg, hover, &mut rects, &mut list_box, &mut list_vscroll, list_sb_drag.is_some(),
    );
    let _ = conn.map_window(win.window);
    let _ = conn.flush();

    let try_accept = |path_str: &str,
                      name_str: &str,
                      ports_str: &str,
                      prof_priv: bool,
                      prof_pub: bool,
                      err_msg: &mut String|
     -> bool {
        if !prof_priv && !prof_pub {
            *err_msg = i18n::tr("Choose at least one network type (Private or Public).").into();
            return false;
        }
        if lan_hit.is_some() {
            return true;
        }
        let eff_name = if name_str.trim().is_empty() {
            Path::new(path_str.trim())
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
        } else {
            name_str.trim()
        };
        if let Err(e) = check_name(eff_name) {
            *err_msg = i18n::tr_dyn(&e).into_owned();
            return false;
        }
        if ports_str.trim().is_empty() {
            *err_msg = crate::tr_tpl(
                "Which ports does it use? The firewall allows ports, not programs.",
                "Які порти вона використовує? Брандмауер дозволяє порти, а не програми.",
            )
            .into();
            return false;
        }
        if let Err(e) = check_ports(ports_str) {
            *err_msg = i18n::tr_dyn(&e).into_owned();
            return false;
        }
        true
    };

    while let Ok(ev) = conn.wait_for_event() {
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == win.window => {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            Event::Expose(_) => repaint_parent(),
            Event::ConfigureNotify(cn) if cn.window == win.window => {
                let nw = cn.width as i32;
                let nh = cn.height as i32;
                if nw != w || nh != h {
                    w = nw;
                    h = nh;
                    draw(
                        &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                        prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                        &err_msg, hover, &mut rects, &mut list_box, &mut list_vscroll, list_sb_drag.is_some(),
                    );
                }
            }
            Event::MotionNotify(mn) if mn.event == win.window => {
                hover = (mn.event_x as i32, mn.event_y as i32);
                if let Some(grab) = list_sb_drag {
                    if let Some(sb) = list_vscroll {
                        list_scroll = sb.drag_scroll(hover.1, grab);
                        draw(
                            &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                            prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                            &err_msg, hover, &mut rects, &mut list_box, &mut list_vscroll, true,
                        );
                    }
                    continue;
                }
                let hit = rects.iter().find(|(r, _)| r.contains(hover.0, hover.1));
                let kind = if list_vscroll.is_some_and(|s| s.hit_track(hover.0, hover.1)) {
                    CursorKind::Pointer
                } else {
                    match hit.map(|(_, t)| t.as_str()) {
                        Some(t) if t.starts_with("field:") => CursorKind::Text,
                        Some(_) => CursorKind::Pointer,
                        None => CursorKind::Arrow,
                    }
                };
                cursors.set(conn, win.window, kind);
                draw(
                    &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                    prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                    &err_msg, hover, &mut rects, &mut list_box, &mut list_vscroll, false,
                );
            }
            Event::ButtonPress(bp) if bp.event == win.window => {
                let (bx, by) = (bp.event_x as i32, bp.event_y as i32);
                if bp.detail == 4 || bp.detail == 5 {
                    if list_box.contains(bx, by) {
                        let d = if bp.detail == 4 { -1 } else { 1 };
                        let step = d * px(28, scale);
                        let max_s = (apps.len() as i32 * px(28, scale) - list_box.h).max(0);
                        list_scroll = (list_scroll + step).clamp(0, max_s);
                        draw(
                            &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                            prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                            &err_msg, hover, &mut rects, &mut list_box, &mut list_vscroll, list_sb_drag.is_some(),
                        );
                    }
                    continue;
                }
                if bp.detail != 1 {
                    continue;
                }
                if let Some(sb) = list_vscroll {
                    if let Some((grab, jump)) = sb.on_press(bx, by) {
                        if let Some(ns) = jump {
                            list_scroll = ns;
                        }
                        list_sb_drag = Some(grab);
                        draw(
                            &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                            prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                            &err_msg, hover, &mut rects, &mut list_box, &mut list_vscroll, true,
                        );
                        continue;
                    }
                }
                let hit = rects
                    .iter()
                    .find(|(r, _)| r.contains(bx, by))
                    .map(|(_, t)| t.clone());
                if let Some(tag) = hit {
                    if tag == "cancel" {
                        break;
                    } else if tag == "ok" {
                        if try_accept(&path_str, &name_str, &ports_str, prof_priv, prof_pub, &mut err_msg) {
                            accepted = true;
                            break;
                        }
                    } else if tag == "prof_priv" {
                        prof_priv = !prof_priv;
                        err_msg.clear();
                    } else if tag == "prof_pub" {
                        prof_pub = !prof_pub;
                        err_msg.clear();
                    } else if tag == "browse" {
                        if let Some(picked) = browse_for_program() {
                            path_str = picked.clone();
                            if name_str.trim().is_empty() {
                                if let Some(b) = Path::new(&picked).file_name().and_then(|s| s.to_str()) {
                                    name_str = b.to_string();
                                }
                            }
                            let (pr, pts) = program_ports(&picked);
                            if !pts.is_empty() {
                                proto = pr;
                                ports_str = pts;
                            }
                            err_msg.clear();
                        }
                    } else if let Some(rest) = tag.strip_prefix("proto:") {
                        proto = rest.to_string();
                        err_msg.clear();
                    } else if let Some(rest) = tag.strip_prefix("field:") {
                        if let Ok(fi) = rest.parse::<usize>() {
                            focus_field = fi;
                        }
                    } else if let Some(rest) = tag.strip_prefix("app:") {
                        if let Ok(idx) = rest.parse::<usize>() {
                            if let Some(app) = apps.get(idx) {
                                selected_app = Some(idx);
                                path_str = app.exe.clone();
                                name_str = app.name.clone();
                                let (pr, pts) = summarize_proto_ports(&app.ports);
                                proto = pr;
                                ports_str = pts;
                                err_msg.clear();
                            }
                        }
                    }
                    draw(
                        &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                        prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                        &err_msg, hover, &mut rects, &mut list_box, &mut list_vscroll, list_sb_drag.is_some(),
                    );
                }
            }
            Event::ButtonRelease(br) if br.event == win.window && br.detail == 1 => {
                if list_sb_drag.take().is_some() {
                    draw(
                        &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                        prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                        &err_msg, hover, &mut rects, &mut list_box, &mut list_vscroll, false,
                    );
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let sym = keycode_keysym(conn, kp.detail);
                if sym == 0xff1b {
                    break;
                } else if sym == 0xff0d {
                    if gate.is_none()
                        && try_accept(&path_str, &name_str, &ports_str, prof_priv, prof_pub, &mut err_msg)
                    {
                        accepted = true;
                        break;
                    }
                } else if sym == 0xff09 {
                    focus_field = (focus_field + 1) % 3;
                } else if !is_locked {
                    let target = match focus_field {
                        0 => &mut path_str,
                        1 => &mut name_str,
                        _ => &mut ports_str,
                    };
                    if sym == 0xff08 {
                        target.pop();
                        err_msg.clear();
                    } else if let Some(ch) = typing::typed_char(conn, kp.detail, kp.state) {
                        if typing::push_char(target, ch, 4096) {
                            err_msg.clear();
                        }
                    }
                }
                draw(
                    &mut surf, w, h, &path_str, &name_str, &proto, &ports_str,
                    prof_priv, prof_pub, selected_app, list_scroll, focus_field,
                    &err_msg, hover, &mut rects, &mut list_box, &mut list_vscroll, list_sb_drag.is_some(),
                );
            }
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();

    if !accepted {
        return None;
    }
    if let Some(lp) = lan_hit {
        return Some(json!({
            "app_key": format!("app:{}", lp.name),
            "name": lp.title,
            "private": prof_priv,
            "public": prof_pub,
        }));
    }
    let eff_name = if name_str.trim().is_empty() {
        Path::new(path_str.trim())
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("App")
            .to_string()
    } else {
        name_str.trim().to_string()
    };
    let mut profs = Vec::new();
    if prof_priv {
        profs.push("private");
    }
    if prof_pub {
        profs.push("public");
    }
    let clean_ports = check_ports(&ports_str).unwrap_or_default();
    let mut obj = json!({
        "name": eff_name,
        "group": "Allowed apps",
        "direction": "in",
        "action": "allow",
        "protocol": proto,
        "local_ports": clean_ports,
        "remote_addresses": "",
        "profiles": profs,
        "enabled": true,
    });
    if !path_str.trim().is_empty() {
        obj["program"] = json!(path_str.trim());
    }
    Some(obj)
}

/// Width of an option's text left of its switch: never below 40 logical px, scaled.
fn option_text_width(switch_x: i32, text_x: i32, scale: f32) -> i32 {
    (switch_x - text_x - px(10, scale)).max(px(40, scale))
}

/// One App Guard option: (key, en, uk, en detail, uk detail, value, risky).
type GuardOptRow = (&'static str, &'static str, &'static str, &'static str, &'static str, bool, bool);

fn appguard_option_rows(status: &crate::live::AppGuardStatus) -> Vec<GuardOptRow> {
    vec![
        ("enabled", "App rules (App Guard)", "Правила програм (App Guard)",
         "Per-app rules in the kernel. Off removes every app rule from the kernel.",
         "Правила для програм у ядрі. Вимкнення прибирає всі правила програм з ядра.", status.enabled, true),
        ("mode", "Deny by default", "Типово заборонено",
         "Only apps with an Allow rule reach the internet.",
         "До інтернету виходять лише програми з правилом «Дозволити».", status.mode == "deny", true),
        ("hardened", "Hardened identity", "Посилена ідентифікація",
         "A program is recognised by the file it started from; renaming its process does not help it.",
         "Програму розпізнає файл, з якого її запущено; перейменування процесу не допоможе.", status.hardened, false),
        ("fail", "Only warn if the rules cannot load", "Лише попередити, якщо правила не завантажаться",
         "Off (safe): the network stays closed except basics until the rules load.",
         "Вимкнено (безпечно): мережа закрита, окрім основного, доки правила не завантажаться.", status.fail == "alert", true),
        ("udp_bytes", "Count UDP bytes", "Рахувати байти UDP",
         "Adds a small cost to every packet. Keep off for gaming.",
         "Трохи сповільнює обробку кожного пакета. Для ігор залиште вимкненим.", status.udp_bytes, false),
        ("reverse_dns", "Look up host names", "Шукати імена вузлів",
         "Asks DNS for the names of remote addresses in Live Connections.",
         "Запитує в DNS імена віддалених адрес у «Активних з'єднаннях».", status.reverse_dns, false),
        ("alerts", "Notify on blocked attempts", "Сповіщати про заблоковані спроби",
         "At most one notification per app per second.",
         "Не частіше одного сповіщення на програму за секунду.", status.alerts, false),
    ]
}

/// Logical size of the App Guard options dialog: at least 600 px wide, wide enough that every
/// option title (12.5 pt bold) and detail (11 pt) fits on one line beside its switch, and tall
/// enough for every row above the button strip.
/// `measure` gives physical px; the chrome around the text mirrors the drawing code.
fn appguard_dialog_size(
    opts: &[GuardOptRow],
    uk: bool,
    scale: f32,
    measure: &mut dyn FnMut(&str, f32, FontRole) -> i32,
) -> (i32, i32) {
    let widest = opts
        .iter()
        .map(|o| {
            let (title, detail) = if uk { (o.2, o.4) } else { (o.1, o.3) };
            measure(title, 12.5, FontRole::UiBold).max(measure(detail, 11.0, FontRole::UiRegular))
        })
        .max()
        .unwrap_or(0);
    // Dialog padding, row padding on both sides, the switch and the gap before it.
    let chrome = px(16, scale) * 2 + px(14, scale) * 2 + px(44, scale) + px(10, scale);
    // 2 px headroom so rounding at fractional scales never costs the last pixel.
    let need = ((widest + chrome) as f32 / scale).ceil() as i32 + 2;
    // Rows are laid out in physical px (`px(58) + px(6)` each), which rounds up at 125 %.
    let rows = opts.len() as i32;
    let h_phys = px(16, scale) + rows * (px(58, scale) + px(6, scale)) + px(54, scale);
    (need.max(600), (h_phys as f32 / scale).ceil() as i32 + 2)
}

/// App Guard options: on/off, allow- or deny-by-default, hardened identity, what boot does when
/// the rules cannot load, UDP byte counters, reverse DNS, notifications. Returns only the
/// options that changed (`SetAppGuardOptions` keys).
#[allow(clippy::too_many_arguments)]
pub fn show_appguard_options_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut FirewallIcons,
    status: &crate::live::AppGuardStatus,
    gate: Option<&str>,
    scale: f32,
    pal: &Palette,
    repaint_parent: &mut dyn FnMut(),
) -> Option<Value> {
    use crate::tr_tpl;
    let mut opts = appguard_option_rows(status);
    let uk = i18n::current_locale() == "uk";
    let (dlg_w, dlg_h) = appguard_dialog_size(&opts, uk, scale, &mut |t, pt, role| text.measure_width(t, pt, scale, role));
    let Ok((win, cw, ch, wm_proto, wm_del)) =
        create_modal(conn, screen_num, parent, tr_tpl("App Guard options", "Параметри App Guard"), dlg_w, dlg_h, scale)
    else {
        return None;
    };
    let mut surf = ShmSurface::new(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let initial: Vec<bool> = opts.iter().map(|o| o.5).collect();
    let can_edit = gate.is_none();
    let mut w = cw as i32;
    let mut h = ch as i32;
    let mut hover = (-1, -1);
    let mut accepted = false;
    let mut rects: Vec<(UiRect, usize)> = Vec::new();
    const OK: usize = 1000;
    const CANCEL: usize = 1001;

    let mut draw = |surf: &mut ShmSurface, w: i32, h: i32, opts: &[(&str, &str, &str, &str, &str, bool, bool)], hover: (i32, i32), rects: &mut Vec<(UiRect, usize)>| {
        surf.ensure_size(conn, w as u32, h as u32);
        surf.clear(pal.dialog);
        rects.clear();
        let pad = px(16, scale);
        let strip_h = px(54, scale);
        let line_t = px(1, scale).max(1);
        let body_clip = UiRect::new(0, 0, w, (h - strip_h).max(0));
        let row_h = px(58, scale);
        let sw_w = px(44, scale);
        let sw_h = px(22, scale);
        let mut cy = pad;
        for (i, o) in opts.iter().enumerate() {
            let r = UiRect::new(pad, cy, (w - pad * 2).max(0), row_h);
            crate::ui_draw::fill_rect_clipped(surf, r, body_clip, pal.tok.card);
            crate::ui_draw::fill_rect_clipped(surf, UiRect::new(r.x, r.bottom() - line_t, r.w, line_t), body_clip, pal.tok.border);
            if o.6 {
                // Risky switches carry a red edge.
                crate::ui_draw::fill_rect_clipped(surf, UiRect::new(r.x, r.y, px(3, scale).max(2), r.h), body_clip, pal.tok.danger);
            }
            let tx = r.x + px(14, scale);
            let sw_r = UiRect::new(r.right() - px(14, scale) - sw_w, r.y + (row_h - sw_h) / 2, sw_w, sw_h);
            let tw = option_text_width(sw_r.x, tx, scale);
            draw_text_elided_cy_clipped(surf, text, tx, r.y + px(6, scale), px(22, scale), tw, body_clip, if uk { o.2 } else { o.1 }, 12.5, scale, FontRole::UiBold, pal.tok.text);
            draw_text_elided_cy_clipped(surf, text, tx, r.y + px(28, scale), px(22, scale), tw, body_clip, if uk { o.4 } else { o.3 }, 11.0, scale, FontRole::UiRegular, pal.tok.muted);
            let en = can_edit && (i == 0 || opts[0].5);
            draw_toggle_modern_clipped(surf, sw_r, body_clip, o.5, en, en && sw_r.contains(hover.0, hover.1), false, &pal.tok);
            if en {
                rects.push((sw_r.intersect(body_clip), i));
            }
            cy += row_h + px(6, scale);
        }
        surf.fill_rect(0, h - strip_h, w, strip_h, pal.dialog_strip);
        surf.fill_rect(0, h - strip_h, w, line_t, pal.dialog_strip_line);
        let bh = px(30, scale);
        let by = h - strip_h + (strip_h - bh) / 2;
        let cancel_lbl = i18n::tr("Cancel");
        let save_lbl = i18n::tr("Save Changes");
        let cwid = button_width(text, cancel_lbl, false, scale);
        let ow = button_width(text, save_lbl, true, scale);
        let cancel_r = UiRect::new(w - pad - cwid, by, cwid, bh);
        let ok_r = UiRect::new(cancel_r.x - px(8, scale) - ow, by, ow, bh);
        draw_button(surf, text, icons, ok_r, save_lbl, Some("shield_uac"), can_edit, can_edit && ok_r.contains(hover.0, hover.1), true, scale, pal);
        draw_button(surf, text, icons, cancel_r, cancel_lbl, None, true, cancel_r.contains(hover.0, hover.1), false, scale, pal);
        if can_edit {
            rects.push((ok_r, OK));
        }
        rects.push((cancel_r, CANCEL));
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    draw(&mut surf, w, h, &opts, hover, &mut rects);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let mut pressed: Option<usize> = None;
    while let Ok(ev) = conn.wait_for_event() {
        if is_close_event(&ev, win.window, wm_proto, wm_del) {
            break;
        }
        match ev {
            Event::Expose(e) if e.window == parent => repaint_parent(),
            Event::Expose(e) if e.window == win.window && e.count == 0 => draw(&mut surf, w, h, &opts, hover, &mut rects),
            Event::ConfigureNotify(c) if c.window == win.window => {
                w = c.width as i32;
                h = c.height as i32;
                draw(&mut surf, w, h, &opts, hover, &mut rects);
            }
            Event::MotionNotify(m) if m.event == win.window => {
                hover = (m.event_x as i32, m.event_y as i32);
                let ptr = rects.iter().any(|(r, _)| r.contains(hover.0, hover.1));
                cursors.set(conn, win.window, if ptr { CursorKind::Pointer } else { CursorKind::Arrow });
                draw(&mut surf, w, h, &opts, hover, &mut rects);
            }
            Event::ButtonPress(b) if b.event == win.window && b.detail == 1 => {
                pressed = rects.iter().rev().find(|(r, _)| r.contains(b.event_x as i32, b.event_y as i32)).map(|(_, t)| *t);
            }
            Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                let was = pressed.take();
                let now = rects.iter().rev().find(|(r, _)| r.contains(b.event_x as i32, b.event_y as i32)).map(|(_, t)| *t);
                match now.filter(|t| was == Some(*t)) {
                    Some(CANCEL) => break,
                    Some(OK) => {
                        accepted = true;
                        break;
                    }
                    Some(i) if i < opts.len() => {
                        opts[i].5 = !opts[i].5;
                        draw(&mut surf, w, h, &opts, hover, &mut rects);
                    }
                    _ => {}
                }
            }
            Event::KeyPress(k) if k.event == win.window && keycode_keysym(conn, k.detail) == 0xff1b => break,
            _ => {}
        }
    }
    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    repaint_parent();
    if !accepted {
        return None;
    }
    let mut out = serde_json::Map::new();
    for (i, o) in opts.iter().enumerate() {
        if o.5 == initial[i] {
            continue;
        }
        let v = match o.0 {
            "mode" => json!(if o.5 { "deny" } else { "allow" }),
            "fail" => json!(if o.5 { "alert" } else { "lockdown" }),
            _ => json!(o.5),
        };
        out.insert(o.0.into(), v);
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appguard_options_fit_on_one_line_in_both_languages_at_every_scale() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let opts = appguard_option_rows(&crate::live::AppGuardStatus::default());
        for uk in [false, true] {
            for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
                let mut m = |t: &str, pt: f32, role: FontRole| text.measure_width(t, pt, scale, role);
                let (lw, lh) = appguard_dialog_size(&opts, uk, scale, &mut m);
                assert!(lw >= 600, "{uk} {scale}");
                // The row geometry of the drawing code, in physical px.
                let (w, h) = (px(lw, scale), px(lh, scale));
                let pad = px(16, scale);
                let row_w = w - pad * 2;
                let tx = pad + px(14, scale);
                let sw_x = pad + row_w - px(14, scale) - px(44, scale);
                let tw = option_text_width(sw_x, tx, scale);
                for o in &opts {
                    let (title, detail) = if uk { (o.2, o.4) } else { (o.1, o.3) };
                    let t = m(title, 12.5, FontRole::UiBold);
                    let d = m(detail, 11.0, FontRole::UiRegular);
                    assert!(t <= tw && d <= tw, "{uk} {scale}: {title} {t} / {detail} {d} > {tw}");
                    // The text ends before the switch.
                    assert!(tx + t.max(d) < sw_x, "{uk} {scale}: {title}");
                }
                // Every row and the button strip fit in the height.
                let rows_end = pad + opts.len() as i32 * (px(58, scale) + px(6, scale));
                assert!(rows_end <= h - px(54, scale), "{uk} {scale}: {rows_end} > {}", h - px(54, scale));
            }
        }
    }

    #[test]
    fn option_text_minimum_scales_with_the_ui() {
        // Plenty of room: the room itself.
        assert_eq!(option_text_width(500, 100, 2.0), 500 - 100 - 20);
        // No room: 40 logical px at every scale, rounded (never truncated).
        for (scale, want) in [(1.0f32, 40), (1.25, 50), (1.5, 60), (1.75, 70), (2.0, 80)] {
            assert_eq!(option_text_width(0, 100, scale), want, "{scale}");
        }
    }

    #[test]
    fn test_rule_editor_preserves_remote_ports_local_addresses_interface_and_desc() {
        let existing = FwRule {
            id: "r1".into(),
            name: "Custom Rule".into(),
            group: "Services".into(),
            description: "Keep this description".into(),
            direction: "in".into(),
            action: "allow".into(),
            protocol: "tcp".into(),
            local_ports: "8080".into(),
            remote_ports: "50000:50100".into(),
            local_addresses: vec!["10.1.2.50".into()],
            remote_addresses: vec!["10.1.2.0/24".into()],
            profiles: vec!["private".into()],
            app: String::new(),
            program: String::new(),
            interface: "enp1s0".into(),
            origin: "nfua-firewall".into(),
            enabled: true,
            status: "active".into(),
            route: false,
        };
        let payload = build_rule_editor_payload(&RuleEditorPayloadInput {
            existing: Some(&existing),
            default_dir: "in",
            allow_prefill: None,
            ports_locked: false,
            name: "Custom Rule",
            ports: "8443",
            remote_addrs: "10.1.2.0/24",
            group: "Services",
            action: "allow",
            proto: "tcp",
            prof_priv: true,
            prof_pub: false,
            enabled: true,
        });
        assert_eq!(payload["local_ports"], "8443");
        assert_eq!(payload["remote_ports"], "50000:50100");
        assert_eq!(payload["local_addresses"], json!(["10.1.2.50"]));
        assert_eq!(payload["interface"], "enp1s0");
        assert_eq!(payload["description"], "Keep this description");
    }

    #[test]
    fn test_outbound_presets_set_remote_ports_and_sensitive_presets_default_private() {
        for (tag, port) in [
            ("pre_ssh", "22"),
            ("pre_http", "80"),
            ("pre_https", "443"),
            ("pre_samba", "445"),
        ] {
            let mut name = String::new();
            let mut ports = String::new();
            let mut proto = "tcp".to_string();
            let mut prof_priv = true;
            let mut prof_pub = true;
            apply_rule_preset(
                tag,
                true,
                false,
                &mut name,
                &mut ports,
                &mut proto,
                &mut prof_priv,
                &mut prof_pub,
            );
            if matches!(tag, "pre_ssh" | "pre_samba") {
                assert!(prof_priv && !prof_pub, "{tag} should default to private only");
            }
            let payload = build_rule_editor_payload(&RuleEditorPayloadInput {
                existing: None,
                default_dir: "out",
                allow_prefill: None,
                ports_locked: false,
                name: &name,
                ports: &ports,
                remote_addrs: "",
                group: "",
                action: "allow",
                proto: &proto,
                prof_priv,
                prof_pub,
                enabled: true,
            });
            assert_eq!(payload["direction"], "out");
            assert_eq!(payload["remote_ports"], port);
            assert_eq!(payload["local_ports"], "");
        }
    }
}
