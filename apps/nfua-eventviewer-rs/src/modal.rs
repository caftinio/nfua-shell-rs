//! Native zero-flicker 200% HiDPI modal dialogs for Event Viewer:
//! - `show_about` (wraps `nfua_common_rs::dialogs::show_about_dialog` with strict 90° NFUA logo)
//! - `show_event_properties` (General/Details + Copy + Prev/Next stepping)
//! - `show_log_properties` (Log path, disk size, file count, modified/oldest, event count, max use)
//! - `show_filter_dialog` (Time range, Critical/Error/Warning/Info checkboxes, Event IDs, Keywords, Clear/OK/Cancel)


use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::icons;
use crate::journal::{self, FilterState, LogKind, TimeRange, CRITICAL, ERROR, INFORMATION, WARNING};
use crate::palette::{Palette, Rgb};
use crate::ui::{
    keywords_ui, level_full_ui, time_range_label_ui, AppState, DetailsTab, DetailsView, Rect,
    MONO_LPX, UI_LPX,
};

const XK_BACKSPACE: u32 = 0xff08;

#[inline]
/// Character typed into a dialog field. Free-text fields (`layout_aware`) follow the active
/// XKB layout (Ukrainian, Caps Lock, AltGr); Event ID / unit fields keep the layout-independent
/// printable ASCII keysym so `1,3,5-99` types the same on every layout.
fn field_char(conn: &RustConnection, k: &x11rb::protocol::xproto::KeyPressEvent, ks: u32, layout_aware: bool) -> Option<char> {
    if u16::from(k.state) & u16::from(x11rb::protocol::xproto::KeyButMask::CONTROL) != 0 {
        return None;
    }
    if layout_aware {
        crate::typing::typed_char(conn, k.detail, k.state)
    } else if (0x20..=0x7e).contains(&ks) {
        char::from_u32(ks)
    } else {
        None
    }
}

/// Block until the X connection is readable or `timeout_ms` passes (replaces a fixed sleep:
/// input wakes the dialog at once, and an idle dialog wakes only a few times per second).
fn wait_x(conn: &RustConnection, timeout_ms: i32) {
    use std::os::fd::AsRawFd;
    let mut pfd = libc::pollfd { fd: conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd on the stack.
    unsafe {
        libc::poll(&mut pfd, 1, timeout_ms);
    }
}

/// Upper bound of one idle dialog wait.
const MODAL_IDLE_WAIT_MS: i32 = 250;

fn spx(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

#[allow(clippy::too_many_arguments)]
fn draw_text_vc(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    y: i32,
    h: i32,
    max_x: i32,
    lpx: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) {
    if max_x <= x || s.is_empty() {
        return;
    }
    let baseline = text.optical_baseline_y(y, h, lpx, scale, role);
    let elided = text.elide_right(s, max_x - x, lpx, scale, role);
    let bw = surf.width();
    let bh = surf.height();
    text.draw_line_bgra(
        surf.pixels_mut(),
        bw,
        bh,
        x,
        baseline,
        max_x,
        &elided,
        lpx,
        scale,
        role,
        col,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_btn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    lbl: &str,
    scale: f32,
    pal: &Palette,
    primary: bool,
    hovered: bool,
) {
    let px1 = spx(1, scale).max(1);
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, scale);
    let (bg, bdr, fg, role) = if primary {
        let fill = if hovered {
            if pal.tok.is_light {
                mix_rgb(pal.accent, (0, 0, 0), 0.10)
            } else {
                mix_rgb(pal.accent, (255, 255, 255), 0.14)
            }
        } else {
            pal.accent
        };
        (fill, fill, pal.on_accent, FontRole::UiBold)
    } else {
        let fill = if hovered { pal.button_hover } else { pal.button };
        let stroke = if hovered {
            pal.button_hover_border
        } else {
            pal.button_border
        };
        (fill, stroke, pal.text, FontRole::UiRegular)
    };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if !primary {
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, px1, bdr);
    }
    let tw = text.measure_width(lbl, UI_LPX, scale, role);
    let tx = r.x + ((r.w - tw) / 2).max(spx(6, scale));
    draw_text_vc(
        surf,
        text,
        lbl,
        tx,
        r.y,
        r.h,
        r.x + r.w - spx(6, scale),
        UI_LPX,
        scale,
        role,
        fg,
    );
}

fn create_centered_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    title: &str,
    w: u32,
    h: u32,
) -> Option<window_geom::ZeroFlickerWindow> {
    let scr = &conn.setup().roots[screen_num];
    let root = scr.root;
    let (px, py, pw, ph) = window_geom::query_outer_geometry(conn, root, parent)
        .unwrap_or((100, 100, scr.width_in_pixels as u32, scr.height_in_pixels as u32));
    let x = px + (pw as i32 - w as i32) / 2;
    let y = py + (ph as i32 - h as i32) / 2;
    let (cx, cy, cw, ch) = window_geom::clamp_to_workarea(conn, screen_num, x, y, w, h, w, h);
    let win = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        cx,
        cy,
        cw,
        ch,
        cw,
        ch,
        None,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::STRUCTURE_NOTIFY,
    )
    .ok()?;
    window_geom::set_window_title(conn, win.window, title);
    window_geom::set_wm_class(conn, win.window, "nfua-eventviewer", "nfua-eventviewer");
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win.window,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );
    let _ = conn.flush();
    Some(win)
}

/// Show native About Event Viewer modal via `nfua_common_rs::dialogs::show_about_dialog`
/// (strict 90° sharp NFUA 3×3 emblem, full shortcuts & features list).
pub fn show_about(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    repaint_parent: &mut dyn FnMut(),
) {
    let bullets = [
        i18n::tr("Built-in logs, per-unit logs, NFUA Shell logs, and saved JSON or journal files"),
        i18n::tr("Live filtering by severity, time range, boot, source, event ID, and search query"),
        i18n::tr("Non-blocking background journal streaming with instant column sorting"),
        i18n::tr("Copy event details or message, and export all or selected events to CSV / TXT"),
    ];
    let shortcuts = [
        ("Ctrl+L", i18n::tr("Filter current log")),
        ("Ctrl+F", i18n::tr("Focus live search box")),
        ("F3", i18n::tr("Find next match")),
        ("F5", i18n::tr("Refresh current log")),
        ("Enter", i18n::tr("Open selected event properties")),
        ("Alt+Enter", i18n::tr("Open log properties")),
        ("Ctrl+C", i18n::tr("Copy event details as text")),
        ("Ctrl+S", i18n::tr("Save / export events")),
        ("Alt+Left / Right", i18n::tr("Back / Forward in log history")),
        ("F1", i18n::tr("About Event Viewer")),
    ];
    let info = AboutInfo {
        app_name: i18n::tr("Event Viewer"),
        version: "1.0.0",
        summary: i18n::tr("Views system, application, security, setup, kernel, crash, and NFUA Shell logs from the systemd journal and saved log files."),
        bullets: &bullets,
        shortcuts: &shortcuts,
        footer: i18n::tr("NFUA OS Native Rust Event Viewer"),
    };
    dialogs::show_about_dialog(
        conn,
        screen_num,
        parent,
        text,
        scale,
        light,
        &info,
        repaint_parent,
    );
}

/// Show Log Properties modal (Alt+Enter / Actions > Properties).
pub fn show_log_properties(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    state: &AppState,
    text: &mut TextEngine,
    repaint_parent: &mut dyn FnMut(),
) {
    let Some(spec) = state.current_spec() else { return };
    let sc = state.scale;
    let pal = Palette::for_style(state.light, state.ui_style, &state.accent_hex);
    let ds = journal::journal_disk_stats(spec);

    let title = if i18n::current_locale() == "en" {
        format!("Log Properties - {} (Type: Administrative)", spec.name)
    } else {
        format!(
            "{} - {} ({} {})",
            i18n::tr("Properties"),
            i18n::tr_dyn(&spec.name),
            i18n::tr("Type:"),
            i18n::tr("Administrative")
        )
    };
    let w = spx(700, sc) as u32;
    let h = spx(390, sc) as u32;
    let Some(win) = create_centered_modal(conn, screen_num, parent, &title, w, h) else {
        return;
    };

    let files_suffix = if ds.files > 0 {
        if i18n::current_locale() == "en" {
            format!(" in {} files", ds.files)
        } else {
            format!(" ({} {})", ds.files, i18n::tr("Files").to_lowercase())
        }
    } else {
        String::new()
    };
    let mut rows: Vec<(&str, String)> = vec![
        (i18n::tr("Full Name:"), spec.full_path.clone()),
        (i18n::tr("Log path:"), ds.location),
        (i18n::tr("Read from:"), i18n::tr_dyn(&ds.source_desc).into_owned()),
        (
            i18n::tr("Log size:"),
            format!("{}{}", journal::format_bytes(ds.bytes), files_suffix),
        ),
        (
            i18n::tr("Modified:"),
            if ds.newest_sec > 0 {
                journal::format_time(ds.newest_sec * 1_000_000)
            } else {
                "-".into()
            },
        ),
        (
            i18n::tr("Oldest file:"),
            if ds.oldest_sec > 0 {
                journal::format_time(ds.oldest_sec * 1_000_000)
            } else {
                "-".into()
            },
        ),
        (
            i18n::tr("Number of events:"),
            format!(
                "{}{}",
                journal::format_number(state.store.events.len() as u64),
                if state.store.history_done {
                    ""
                } else {
                    i18n::tr(" (still loading)")
                }
            ),
        ),
    ];
    if let (Some(first), Some(last)) = (state.store.events.first(), state.store.events.last()) {
        let lo = first.rt_usec.min(last.rt_usec);
        let hi = first.rt_usec.max(last.rt_usec);
        rows.push((
            i18n::tr("Time span:"),
            format!("{} - {}", journal::format_time(lo), journal::format_time(hi)),
        ));
    }
    if !matches!(spec.kind, LogKind::Setup | LogKind::Crashes) {
        rows.push((i18n::tr("Maximum log size:"), journal::journald_max_use()));
        rows.push((
            i18n::tr("When full:"),
            i18n::tr("Overwrite events as needed (oldest events first, by journald)").into(),
        ));
    }

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut hover_close = false;

    let close_lbl = i18n::tr("Close");
    let close_w = spx(84, sc).max(text.measure_width(close_lbl, UI_LPX, sc, FontRole::UiBold) + spx(28, sc));
    let close_r = Rect::new(
        w as i32 - close_w - spx(14, sc),
        h as i32 - spx(40, sc),
        close_w,
        spx(28, sc),
    );
    let kw_max = rows
        .iter()
        .map(|(k, _)| text.measure_width(k, UI_LPX, sc, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let kw = spx(136, sc).max(kw_max + spx(14, sc)).min(spx(240, sc));

    let draw = |surf: &mut ShmSurface, text: &mut TextEngine, hov: bool| {
        surf.clear(pal.chrome);
        let pad = spx(14, sc);
        let pane = Rect::new(pad, pad, w as i32 - pad * 2, h as i32 - spx(64, sc));
        draw_card(surf, pane.x, pane.y, pane.w, pane.h, sc, &pal.tok);

        let rh = spx(24, sc);
        let mut ry = pane.y + spx(12, sc);
        for (k, v) in &rows {
            draw_text_vc(
                surf,
                text,
                k,
                pane.x + spx(12, sc),
                ry,
                rh,
                pane.x + spx(12, sc) + kw,
                UI_LPX,
                sc,
                FontRole::UiRegular,
                pal.dim,
            );
            draw_text_vc(
                surf,
                text,
                v,
                pane.x + spx(18, sc) + kw,
                ry,
                rh,
                pane.x + pane.w - spx(12, sc),
                UI_LPX,
                sc,
                FontRole::UiRegular,
                pal.text,
            );
            ry += rh;
        }
        // Enable logging checked (read-only)
        let cbs = spx(13, sc);
        let cby = ry + spx(8, sc);
        icons::draw_checkbox(surf, pane.x + spx(12, sc), cby, cbs, true, sc, &pal);
        draw_text_vc(
            surf,
            text,
            i18n::tr("Enable logging"),
            pane.x + spx(32, sc),
            cby - spx(2, sc),
            spx(18, sc),
            pane.x + pane.w - spx(12, sc),
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.disabled,
        );

        draw_btn(surf, text, close_r, close_lbl, sc, &pal, true, hov);
    };

    draw(&mut surf, text, hover_close);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    'modal: loop {
        let mut need_paint = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::Expose(_) => need_paint = true,
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'modal;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let h = close_r.contains(m.event_x as i32, m.event_y as i32);
                    if h != hover_close {
                        hover_close = h;
                        need_paint = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    if close_r.contains(b.event_x as i32, b.event_y as i32) {
                        break 'modal;
                    }
                }
                Event::KeyPress(k) => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if ks == XK_ESCAPE || ks == XK_RETURN || ks == XK_SPACE {
                        break 'modal;
                    }
                }
                _ => {}
            }
        }
        if need_paint {
            draw(&mut surf, text, hover_close);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        // A frame's `present()` syncs, which can pull new events into the client queue:
        // drain again before blocking on the socket.
        if !need_paint {
            wait_x(conn, MODAL_IDLE_WAIT_MS);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    repaint_parent();
}

/// Show Event Properties modal (Enter / Double-click / Actions > Event Properties).
/// Supports Copy, Prev (▲), Next (▼), General/Details tab switching.
pub fn show_event_properties(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    state: &mut AppState,
    text: &mut TextEngine,
    on_copy: &mut dyn FnMut(String),
    repaint_parent: &mut dyn FnMut(),
) {
    if state.current_event_idx().is_none() {
        return;
    }
    let sc = state.scale;
    let pal = Palette::for_style(state.light, state.ui_style, &state.accent_hex);
    let w = spx(700, sc) as u32;
    let h = spx(540, sc) as u32;
    let init_title = {
        let Some(idx) = state.current_event_idx() else { return };
        format!(
            "{} - {} {}, {}",
            i18n::tr("Event Properties"),
            i18n::tr("Event"),
            state.store.events[idx].eid,
            state.store.source(idx)
        )
    };
    let Some(win) = create_centered_modal(conn, screen_num, parent, &init_title, w, h) else {
        return;
    };

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut tab = DetailsTab::General;
    let mut dview = DetailsView::Friendly;
    let mut hover_id: Option<&'static str> = None;

    let copy_lbl = i18n::tr("Copy");
    let close_lbl = i18n::tr("Close");
    let gen_lbl = i18n::tr("General");
    let det_lbl = i18n::tr("Details");

    let btn_y = h as i32 - spx(42, sc);
    let btn_h = spx(28, sc);
    let copy_w = spx(86, sc).max(text.measure_width(copy_lbl, UI_LPX, sc, FontRole::UiRegular) + spx(28, sc));
    let close_w = spx(84, sc).max(text.measure_width(close_lbl, UI_LPX, sc, FontRole::UiBold) + spx(28, sc));
    let copy_r = Rect::new(spx(14, sc), btn_y, copy_w, btn_h);
    let close_r = Rect::new(w as i32 - close_w - spx(14, sc), btn_y, close_w, btn_h);
    let down_r = Rect::new(close_r.x - spx(42, sc), btn_y, spx(34, sc), btn_h);
    let up_r = Rect::new(down_r.x - spx(40, sc), btn_y, spx(34, sc), btn_h);

    let tab_y = spx(12, sc);
    let tab_h = spx(28, sc);
    let gen_w = text.measure_width(gen_lbl, UI_LPX, sc, FontRole::UiBold) + spx(28, sc);
    let det_w = text.measure_width(det_lbl, UI_LPX, sc, FontRole::UiBold) + spx(28, sc);
    let tab_gen_r = Rect::new(spx(16, sc), tab_y + spx(2, sc), gen_w, tab_h - spx(4, sc));
    let tab_det_r = Rect::new(tab_gen_r.x + tab_gen_r.w + spx(4, sc), tab_y + spx(2, sc), det_w, tab_h - spx(4, sc));

    let draw = |surf: &mut ShmSurface,
                text: &mut TextEngine,
                state: &AppState,
                tab: DetailsTab,
                dview: DetailsView,
                hov: Option<&'static str>| {
        let px1 = spx(1, sc).max(1);
        surf.clear(pal.chrome);

        // Segmented pill tab strip
        let seg_r = Rect::new(
            spx(14, sc),
            tab_y,
            gen_w + det_w + spx(8, sc),
            tab_h,
        );
        let seg_rad = ModernTokens::radius_px(pal.tok.r_pill, seg_r.w, seg_r.h, sc);
        fill_rounded_rect(surf, seg_r.x, seg_r.y, seg_r.w, seg_r.h, seg_rad, pal.panel);
        stroke_rounded_rect(surf, seg_r.x, seg_r.y, seg_r.w, seg_r.h, seg_rad, px1, pal.border);

        for (t, r, lbl) in [
            (DetailsTab::General, tab_gen_r, gen_lbl),
            (DetailsTab::Details, tab_det_r, det_lbl),
        ] {
            let sel = tab == t;
            let tr_rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, sc);
            if sel {
                fill_rounded_rect(surf, r.x, r.y, r.w, r.h, tr_rad, pal.sel);
                stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, tr_rad, px1, pal.accent);
            }
            let role = if sel { FontRole::UiBold } else { FontRole::UiRegular };
            let tw = text.measure_width(lbl, UI_LPX, sc, role);
            draw_text_vc(
                surf,
                text,
                lbl,
                r.x + (r.w - tw) / 2,
                r.y,
                r.h,
                r.x + r.w - spx(4, sc),
                UI_LPX,
                sc,
                role,
                if sel { pal.text } else { pal.dim },
            );
        }

        let pane_r = Rect::new(
            spx(14, sc),
            tab_y + tab_h + spx(10, sc),
            w as i32 - spx(28, sc),
            btn_y - (tab_y + tab_h + spx(10, sc)) - spx(12, sc),
        );
        draw_card(surf, pane_r.x, pane_r.y, pane_r.w, pane_r.h, sc, &pal.tok);

        if let Some(idx) = state.current_event_idx() {
            let pad = spx(10, sc);
            let inner = Rect::new(
                pane_r.x + pad,
                pane_r.y + pad,
                pane_r.w - pad * 2,
                pane_r.h - pad * 2,
            );
            let log_name = state
                .current_spec()
                .map(|s| s.name.clone())
                .unwrap_or_else(|| "System".into());
            let log_kind = state
                .current_spec()
                .map(|s| s.kind)
                .unwrap_or(LogKind::System);
            let ev = &state.store.events[idx];

            if tab == DetailsTab::General {
                let msg_h = (inner.h / 2).max(spx(110, sc));
                let msg_r = Rect::new(inner.x, inner.y, inner.w, msg_h);
                let in_rad = ModernTokens::radius_px(pal.tok.r_input, msg_r.w, msg_r.h, sc);
                fill_rounded_rect(surf, msg_r.x, msg_r.y, msg_r.w, msg_r.h, in_rad, pal.code_bg);
                stroke_rounded_rect(surf, msg_r.x, msg_r.y, msg_r.w, msg_r.h, in_rad, px1, pal.border);
                let line_h = spx(18, sc);
                let mut ly = msg_r.y + spx(8, sc);
                let wrapped = crate::ui::wrap_text_lines(
                    text,
                    &ev.message,
                    msg_r.w - spx(18, sc),
                    MONO_LPX,
                    sc,
                    FontRole::Mono,
                );
                for ln in &wrapped {
                    if ly + line_h > msg_r.y + msg_r.h - spx(6, sc) {
                        break;
                    }
                    draw_text_vc(
                        surf,
                        text,
                        ln,
                        msg_r.x + spx(10, sc),
                        ly,
                        line_h,
                        msg_r.x + msg_r.w - spx(10, sc),
                        MONO_LPX,
                        sc,
                        FontRole::Mono,
                        pal.text,
                    );
                    ly += line_h;
                }
                let gy = msg_r.y + msg_r.h + spx(10, sc);
                let rh = spx(20, sc);
                let half = inner.w / 2;
                let left = [
                    (i18n::tr("Log Name:"), i18n::tr_dyn(&log_name).into_owned()),
                    (i18n::tr("Source:"), state.store.source(idx).to_string()),
                    (i18n::tr("Event ID:"), ev.eid.to_string()),
                    (i18n::tr("Level:"), level_full_ui(&state.store, idx)),
                    (i18n::tr("User:"), i18n::tr_dyn(&journal::user_name(ev.uid)).into_owned()),
                    (i18n::tr("Process:"), state.store.process_str(idx)),
                    (i18n::tr("Unit:"), state.store.unit(idx).to_string()),
                ];
                let right = [
                    (i18n::tr("Logged:"), journal::format_time(ev.rt_usec)),
                    (
                        i18n::tr("Task Category:"),
                        i18n::tr_dyn(journal::category_name(ev.cat)).into_owned(),
                    ),
                    (i18n::tr("Keywords:"), keywords_ui(&state.store, idx, log_kind)),
                    (i18n::tr("Computer:"), state.store.host_display(idx)),
                    (i18n::tr("Boot:"), state.store.boot(idx).chars().take(12).collect()),
                    (i18n::tr("Message ID:"), ev.message_id.clone()),
                ];
                let lkw = spx(80, sc)
                    .max(
                        left.iter()
                            .map(|(k, _)| text.measure_width(k, UI_LPX, sc, FontRole::UiRegular))
                            .max()
                            .unwrap_or(0)
                            + spx(8, sc),
                    )
                    .min(half - spx(90, sc));
                let rkw = spx(102, sc)
                    .max(
                        right
                            .iter()
                            .map(|(k, _)| text.measure_width(k, UI_LPX, sc, FontRole::UiRegular))
                            .max()
                            .unwrap_or(0)
                            + spx(8, sc),
                    )
                    .min(half - spx(90, sc));
                for (r, (k, v)) in left.iter().enumerate() {
                    let y = gy + (r as i32) * rh;
                    if y + rh > inner.y + inner.h {
                        break;
                    }
                    draw_text_vc(surf, text, k, inner.x, y, rh, inner.x + lkw, UI_LPX, sc, FontRole::UiRegular, pal.dim);
                    draw_text_vc(surf, text, v, inner.x + lkw + spx(4, sc), y, rh, inner.x + half - spx(8, sc), UI_LPX, sc, FontRole::UiRegular, pal.text);
                }
                for (r, (k, v)) in right.iter().enumerate() {
                    let y = gy + (r as i32) * rh;
                    if y + rh > inner.y + inner.h {
                        break;
                    }
                    let rx = inner.x + half;
                    draw_text_vc(surf, text, k, rx, y, rh, rx + rkw, UI_LPX, sc, FontRole::UiRegular, pal.dim);
                    draw_text_vc(surf, text, v, rx + rkw + spx(4, sc), y, rh, inner.x + inner.w, UI_LPX, sc, FontRole::UiRegular, pal.text);
                }
            } else {
                let raw = state.store.format_raw_fields(idx);
                let box_r = Rect::new(inner.x, inner.y, inner.w, inner.h);
                let in_rad = ModernTokens::radius_px(pal.tok.r_input, box_r.w, box_r.h, sc);
                fill_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, in_rad, pal.code_bg);
                stroke_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, in_rad, px1, pal.border);
                let line_h = spx(18, sc);
                let mut ly = box_r.y + spx(8, sc);
                let role = if dview == DetailsView::Text {
                    FontRole::Mono
                } else {
                    FontRole::UiRegular
                };
                let lpx = if dview == DetailsView::Text { MONO_LPX } else { UI_LPX };
                for ln in raw.lines() {
                    if ly + line_h > box_r.y + box_r.h - spx(6, sc) {
                        break;
                    }
                    draw_text_vc(surf, text, ln, box_r.x + spx(10, sc), ly, line_h, box_r.x + box_r.w - spx(10, sc), lpx, sc, role, pal.text);
                    ly += line_h;
                }
            }
        }

        draw_btn(surf, text, copy_r, copy_lbl, sc, &pal, false, hov == Some("copy"));
        draw_btn(surf, text, up_r, "▲", sc, &pal, false, hov == Some("up"));
        draw_btn(surf, text, down_r, "▼", sc, &pal, false, hov == Some("down"));
        draw_btn(surf, text, close_r, close_lbl, sc, &pal, true, hov == Some("close"));
    };

    draw(&mut surf, text, state, tab, dview, hover_id);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    'modal: loop {
        let mut need_paint = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::Expose(_) => need_paint = true,
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'modal;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if copy_r.contains(mx, my) {
                        Some("copy")
                    } else if up_r.contains(mx, my) {
                        Some("up")
                    } else if down_r.contains(mx, my) {
                        Some("down")
                    } else if close_r.contains(mx, my) {
                        Some("close")
                    } else {
                        None
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_paint = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if close_r.contains(mx, my) {
                        break 'modal;
                    } else if copy_r.contains(mx, my) {
                        if let Some(idx) = state.current_event_idx() {
                            let name = state.current_spec().map(|s| s.name.clone()).unwrap_or_default();
                            let kind = state.current_spec().map(|s| s.kind).unwrap_or(LogKind::System);
                            on_copy(state.store.format_details_text(idx, &name, kind));
                        }
                    } else if up_r.contains(mx, my) {
                        state.move_selection(-1);
                        repaint_parent();
                        if let Some(idx) = state.current_event_idx() {
                            let t = format!(
                                "{} - {} {}, {}",
                                i18n::tr("Event Properties"),
                                i18n::tr("Event"),
                                state.store.events[idx].eid,
                                state.store.source(idx)
                            );
                            window_geom::set_window_title(conn, win.window, &t);
                        }
                        need_paint = true;
                    } else if down_r.contains(mx, my) {
                        state.move_selection(1);
                        repaint_parent();
                        if let Some(idx) = state.current_event_idx() {
                            let t = format!(
                                "{} - {} {}, {}",
                                i18n::tr("Event Properties"),
                                i18n::tr("Event"),
                                state.store.events[idx].eid,
                                state.store.source(idx)
                            );
                            window_geom::set_window_title(conn, win.window, &t);
                        }
                        need_paint = true;
                    } else if tab_gen_r.contains(mx, my) {
                        tab = DetailsTab::General;
                        need_paint = true;
                    } else if tab_det_r.contains(mx, my) {
                        tab = DetailsTab::Details;
                        dview = DetailsView::Text;
                        need_paint = true;
                    }
                }
                Event::KeyPress(k) => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if ks == XK_ESCAPE {
                        break 'modal;
                    } else if ks == XK_UP {
                        state.move_selection(-1);
                        repaint_parent();
                        need_paint = true;
                    } else if ks == XK_DOWN {
                        state.move_selection(1);
                        repaint_parent();
                        need_paint = true;
                    }
                }
                _ => {}
            }
        }
        if need_paint {
            draw(&mut surf, text, state, tab, dview, hover_id);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        // A frame's `present()` syncs, which can pull new events into the client queue:
        // drain again before blocking on the socket.
        if !need_paint {
            wait_x(conn, MODAL_IDLE_WAIT_MS);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    repaint_parent();
}

/// Show Filter Current Log modal (`Ctrl+L` / Actions > Filter Current Log...).
pub fn show_filter_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    state: &AppState,
    text: &mut TextEngine,
    repaint_parent: &mut dyn FnMut(),
) -> Option<FilterState> {
    let sc = state.scale;
    let pal = Palette::for_style(state.light, state.ui_style, &state.accent_hex);
    let w = spx(560, sc) as u32;
    let h = spx(370, sc) as u32;
    let win = create_centered_modal(conn, screen_num, parent, i18n::tr("Filter Current Log"), w, h)?;

    let mut flt = state.filter.clone();
    let mut range_idx = TimeRange::PRESETS
        .iter()
        .position(|&r| r == flt.time_range)
        .unwrap_or(0);
    let mut focus_field = 0u8; // 0 = Event IDs, 1 = Keywords
    let mut err_msg: Option<String> = None;
    let mut hover_btn: Option<&'static str> = None;

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let pad = spx(14, sc);
    let logged_lbl = i18n::tr("Logged:");
    let level_lbl = i18n::tr("Event level:");
    let kw_lbl = i18n::tr("Keywords:");
    let max_lbl_w = [logged_lbl, level_lbl, kw_lbl]
        .iter()
        .map(|s| text.measure_width(s, UI_LPX, sc, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let lbl_end = (pad + spx(12, sc) + max_lbl_w + spx(10, sc))
        .max(spx(112, sc))
        .min(spx(210, sc));
    let fld_x = lbl_end + spx(4, sc);
    let fld_w = w as i32 - fld_x - pad - spx(14, sc);
    let col_gap = (fld_w / 2).max(spx(140, sc));
    let cb_w1 = col_gap - spx(8, sc);
    let cb_w2 = (w as i32 - (fld_x + col_gap) - pad - spx(12, sc)).max(spx(140, sc));

    let range_r = Rect::new(fld_x, spx(24, sc), fld_w, spx(28, sc));
    let cb_rects = [
        (CRITICAL, Rect::new(fld_x, spx(64, sc), cb_w1, spx(24, sc)), i18n::tr("Critical")),
        (ERROR, Rect::new(fld_x, spx(92, sc), cb_w1, spx(24, sc)), i18n::tr("Error")),
        (WARNING, Rect::new(fld_x + col_gap, spx(64, sc), cb_w2, spx(24, sc)), i18n::tr("Warning")),
        (INFORMATION, Rect::new(fld_x + col_gap, spx(92, sc), cb_w2, spx(24, sc)), i18n::tr("Information")),
    ];
    let ids_r = Rect::new(pad, spx(168, sc), w as i32 - pad * 2, spx(28, sc));
    let kw_r = Rect::new(fld_x, spx(210, sc), fld_w, spx(28, sc));

    let clear_lbl = i18n::tr("Clear");
    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");
    let btn_y = h as i32 - spx(42, sc);
    let btn_h = spx(28, sc);
    let clear_w = spx(84, sc).max(text.measure_width(clear_lbl, UI_LPX, sc, FontRole::UiRegular) + spx(28, sc));
    let ok_w = spx(84, sc).max(text.measure_width(ok_lbl, UI_LPX, sc, FontRole::UiBold) + spx(28, sc));
    let cancel_w = spx(84, sc).max(text.measure_width(cancel_lbl, UI_LPX, sc, FontRole::UiRegular) + spx(28, sc));
    let cancel_r = Rect::new(w as i32 - cancel_w - pad, btn_y, cancel_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - ok_w - spx(8, sc), btn_y, ok_w, btn_h);
    let clear_r = Rect::new(pad, btn_y, clear_w, btn_h);

    let all_ids_ph = if i18n::current_locale() == "en" {
        "<All Event IDs>".to_string()
    } else {
        format!("<{}: {}>", i18n::tr("All"), i18n::tr("Event ID"))
    };

    let draw = |surf: &mut ShmSurface,
                text: &mut TextEngine,
                flt: &FilterState,
                range_idx: usize,
                focus_field: u8,
                err_msg: &Option<String>,
                hov: Option<&'static str>| {
        let px1 = spx(1, sc).max(1);
        surf.clear(pal.chrome);
        let pane = Rect::new(pad, pad, w as i32 - pad * 2, btn_y - pad - spx(12, sc));
        draw_card(surf, pane.x, pane.y, pane.w, pane.h, sc, &pal.tok);

        let in_rad = ModernTokens::radius_px(pal.tok.r_input, range_r.w, range_r.h, sc);

        // Logged: time range cycle button
        draw_text_vc(surf, text, logged_lbl, pad + spx(12, sc), range_r.y, range_r.h, lbl_end, UI_LPX, sc, FontRole::UiRegular, pal.dim);
        fill_rounded_rect(surf, range_r.x, range_r.y, range_r.w, range_r.h, in_rad, pal.field);
        stroke_rounded_rect(surf, range_r.x, range_r.y, range_r.w, range_r.h, in_rad, px1, pal.field_border);
        let rlbl = time_range_label_ui(TimeRange::PRESETS[range_idx]);
        draw_text_vc(surf, text, &rlbl, range_r.x + spx(10, sc), range_r.y, range_r.h, range_r.x + range_r.w - spx(24, sc), UI_LPX, sc, FontRole::UiRegular, pal.text);
        icons::draw_chevron_down(surf, (range_r.x + range_r.w - spx(12, sc)) as f32, (range_r.y + range_r.h / 2) as f32, sc * 0.85, pal.chevron);

        // Event levels
        draw_text_vc(surf, text, level_lbl, pad + spx(12, sc), spx(64, sc), spx(24, sc), lbl_end, UI_LPX, sc, FontRole::UiRegular, pal.dim);
        let cbs = spx(14, sc);
        let ico_s = spx(14, sc);
        for &(lvl, r, lbl) in &cb_rects {
            icons::draw_checkbox(surf, r.x, r.y + (r.h - cbs) / 2, cbs, flt.level_enabled(lvl), sc, &pal);
            icons::draw_level_icon(surf, lvl, r.x + cbs + spx(6, sc), r.y + (r.h - ico_s) / 2, ico_s);
            draw_text_vc(surf, text, lbl, r.x + cbs + ico_s + spx(11, sc), r.y, r.h, r.x + r.w, UI_LPX, sc, FontRole::UiRegular, pal.text);
        }

        // Divider
        surf.fill_rect(pane.x + spx(12, sc), spx(124, sc), pane.w - spx(24, sc), px1, pal.line);

        // Event IDs
        draw_text_vc(
            surf,
            text,
            i18n::tr("Includes/Excludes Event IDs (e.g. 1,3,5-99,-76):"),
            pad + spx(12, sc),
            spx(136, sc),
            spx(22, sc),
            w as i32 - pad * 2,
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
        let ids_box = Rect::new(ids_r.x + spx(12, sc), ids_r.y, ids_r.w - spx(24, sc), ids_r.h);
        let ids_rad = ModernTokens::radius_px(pal.tok.r_input, ids_box.w, ids_box.h, sc);
        fill_rounded_rect(surf, ids_box.x, ids_box.y, ids_box.w, ids_box.h, ids_rad, pal.field);
        stroke_rounded_rect(surf, ids_box.x, ids_box.y, ids_box.w, ids_box.h, ids_rad, px1, if focus_field == 0 { pal.accent } else { pal.field_border });
        let id_disp = if flt.ids_text.is_empty() { all_ids_ph.as_str() } else { &flt.ids_text };
        draw_text_vc(
            surf,
            text,
            id_disp,
            ids_box.x + spx(10, sc),
            ids_box.y,
            ids_box.h,
            ids_box.x + ids_box.w - spx(10, sc),
            UI_LPX,
            sc,
            FontRole::UiRegular,
            if flt.ids_text.is_empty() { pal.placeholder } else { pal.text },
        );

        // Keywords / Search
        draw_text_vc(surf, text, kw_lbl, pad + spx(12, sc), kw_r.y, kw_r.h, lbl_end, UI_LPX, sc, FontRole::UiRegular, pal.dim);
        let kw_rad = ModernTokens::radius_px(pal.tok.r_input, kw_r.w, kw_r.h, sc);
        fill_rounded_rect(surf, kw_r.x, kw_r.y, kw_r.w, kw_r.h, kw_rad, pal.field);
        stroke_rounded_rect(surf, kw_r.x, kw_r.y, kw_r.w, kw_r.h, kw_rad, px1, if focus_field == 1 { pal.accent } else { pal.field_border });
        let kw_disp = if flt.search.is_empty() {
            i18n::tr("Words that must appear in the message")
        } else {
            &flt.search
        };
        draw_text_vc(
            surf,
            text,
            kw_disp,
            kw_r.x + spx(10, sc),
            kw_r.y,
            kw_r.h,
            kw_r.x + kw_r.w - spx(10, sc),
            UI_LPX,
            sc,
            FontRole::UiRegular,
            if flt.search.is_empty() { pal.placeholder } else { pal.text },
        );

        if let Some(ref e) = err_msg {
            draw_text_vc(surf, text, e, pad + spx(12, sc), spx(248, sc), spx(22, sc), w as i32 - pad * 2, UI_LPX, sc, FontRole::UiRegular, pal.tok.danger);
        }

        draw_btn(surf, text, clear_r, clear_lbl, sc, &pal, false, hov == Some("clear"));
        draw_btn(surf, text, ok_r, ok_lbl, sc, &pal, true, hov == Some("ok"));
        draw_btn(surf, text, cancel_r, cancel_lbl, sc, &pal, false, hov == Some("cancel"));
    };

    draw(&mut surf, text, &flt, range_idx, focus_field, &err_msg, hover_btn);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut accepted = false;
    'modal: loop {
        let mut need_paint = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::Expose(_) => need_paint = true,
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'modal;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if clear_r.contains(mx, my) {
                        Some("clear")
                    } else if ok_r.contains(mx, my) {
                        Some("ok")
                    } else if cancel_r.contains(mx, my) {
                        Some("cancel")
                    } else {
                        None
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        need_paint = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if cancel_r.contains(mx, my) {
                        break 'modal;
                    } else if ok_r.contains(mx, my) {
                        if !flt.ids_text.trim().is_empty() && journal::parse_ids(&flt.ids_text).is_err() {
                            err_msg = Some(i18n::tr("Invalid Event ID list (use e.g. 1,3,5-99,-76).").into());
                            need_paint = true;
                        } else {
                            flt.time_range = TimeRange::PRESETS[range_idx];
                            accepted = true;
                            break 'modal;
                        }
                    } else if clear_r.contains(mx, my) {
                        flt.clear();
                        range_idx = 0;
                        err_msg = None;
                        need_paint = true;
                    } else if range_r.contains(mx, my) {
                        range_idx = (range_idx + 1) % TimeRange::PRESETS.len();
                        need_paint = true;
                    } else if ids_r.contains(mx, my) {
                        focus_field = 0;
                        need_paint = true;
                    } else if kw_r.contains(mx, my) {
                        focus_field = 1;
                        need_paint = true;
                    } else {
                        for &(lvl, r, _) in &cb_rects {
                            if r.contains(mx, my) {
                                flt.toggle_level(lvl);
                                need_paint = true;
                                break;
                            }
                        }
                    }
                }
                Event::KeyPress(k) => {
                    let shift = (u16::from(k.state) & 1) != 0;
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break 'modal;
                    } else if ks == XK_RETURN {
                        if !flt.ids_text.trim().is_empty() && journal::parse_ids(&flt.ids_text).is_err() {
                            err_msg = Some(i18n::tr("Invalid Event ID list (use e.g. 1,3,5-99,-76).").into());
                            need_paint = true;
                        } else {
                            flt.time_range = TimeRange::PRESETS[range_idx];
                            accepted = true;
                            break 'modal;
                        }
                    } else if ks == XK_TAB {
                        focus_field = 1 - focus_field;
                        need_paint = true;
                    } else if ks == XK_BACKSPACE {
                        if focus_field == 0 {
                            flt.ids_text.pop();
                        } else {
                            flt.search.pop();
                        }
                        err_msg = None;
                        need_paint = true;
                    } else if let Some(ch) = field_char(conn, &k, ks, focus_field != 0) {
                        if focus_field == 0 {
                            flt.ids_text.push(ch);
                        } else {
                            flt.search.push(ch);
                        }
                        err_msg = None;
                        need_paint = true;
                    }
                }
                _ => {}
            }
        }
        if need_paint {
            draw(&mut surf, text, &flt, range_idx, focus_field, &err_msg, hover_btn);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        // A frame's `present()` syncs, which can pull new events into the client queue:
        // drain again before blocking on the socket.
        if !need_paint {
            wait_x(conn, MODAL_IDLE_WAIT_MS);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    repaint_parent();

    if accepted { Some(flt) } else { None }
}

/// Output of the Create Custom View modal.
#[derive(Debug, Clone)]
pub struct CustomViewInput {
    pub name: String,
    pub units_text: String,
    pub filter: FilterState,
}

/// Show Create Custom View modal (Name, Time Range, Event Levels, Units, Event IDs, Search).
#[allow(clippy::too_many_arguments)]
pub fn show_custom_view_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    state: &AppState,
    text: &mut TextEngine,
    default_name: &str,
    default_units: &str,
    repaint_parent: &mut dyn FnMut(),
) -> Option<CustomViewInput> {
    let sc = state.scale;
    let pal = Palette::for_style(state.light, state.ui_style, &state.accent_hex);
    let w = spx(580, sc) as u32;
    let h = spx(470, sc) as u32;
    let win = create_centered_modal(conn, screen_num, parent, i18n::tr("Create Custom View"), w, h)?;

    let mut name = default_name.to_string();
    let mut units_text = default_units.to_string();
    let mut flt = state.filter.clone();
    let mut range_idx = TimeRange::PRESETS
        .iter()
        .position(|&r| r == flt.time_range)
        .unwrap_or(0);
    // 0 = Name, 1 = Units, 2 = Event IDs, 3 = Search/Keywords
    let mut focus_field = 0u8;
    let mut err_msg: Option<String> = None;
    let mut hover_btn: Option<&'static str> = None;

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let pad = spx(14, sc);
    let name_lbl = i18n::tr("Name:");
    let logged_lbl = i18n::tr("Logged:");
    let level_lbl = i18n::tr("Event level:");
    let max_lbl_w = [name_lbl, logged_lbl, level_lbl]
        .iter()
        .map(|s| text.measure_width(s, UI_LPX, sc, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let lbl_w = (pad + spx(12, sc) + max_lbl_w + spx(8, sc))
        .max(spx(118, sc))
        .min(spx(214, sc));
    let fld_x = lbl_w + spx(8, sc);
    let fld_w = w as i32 - fld_x - pad - spx(12, sc);
    let fh = spx(28, sc);
    let col_gap = (fld_w / 2).max(spx(144, sc));
    let cb_w1 = col_gap - spx(8, sc);
    let cb_w2 = (w as i32 - (fld_x + col_gap) - pad - spx(12, sc)).max(spx(150, sc));

    let name_r = Rect::new(fld_x, spx(24, sc), fld_w, fh);
    let range_r = Rect::new(fld_x, spx(62, sc), fld_w, fh);
    let cb_rects = [
        (CRITICAL, Rect::new(fld_x, spx(102, sc), cb_w1, spx(24, sc)), i18n::tr("Critical")),
        (ERROR, Rect::new(fld_x, spx(130, sc), cb_w1, spx(24, sc)), i18n::tr("Error")),
        (WARNING, Rect::new(fld_x + col_gap, spx(102, sc), cb_w2, spx(24, sc)), i18n::tr("Warning")),
        (INFORMATION, Rect::new(fld_x + col_gap, spx(130, sc), cb_w2, spx(24, sc)), i18n::tr("Information")),
    ];
    let units_r = Rect::new(pad + spx(12, sc), spx(198, sc), w as i32 - (pad + spx(12, sc)) * 2, fh);
    let ids_r = Rect::new(pad + spx(12, sc), spx(260, sc), w as i32 - (pad + spx(12, sc)) * 2, fh);
    let kw_r = Rect::new(pad + spx(12, sc), spx(322, sc), w as i32 - (pad + spx(12, sc)) * 2, fh);

    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");
    let btn_y = h as i32 - spx(42, sc);
    let btn_h = spx(28, sc);
    let ok_w = spx(84, sc).max(text.measure_width(ok_lbl, UI_LPX, sc, FontRole::UiBold) + spx(28, sc));
    let cancel_w = spx(84, sc).max(text.measure_width(cancel_lbl, UI_LPX, sc, FontRole::UiRegular) + spx(28, sc));
    let cancel_r = Rect::new(w as i32 - cancel_w - pad, btn_y, cancel_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - ok_w - spx(8, sc), btn_y, ok_w, btn_h);

    let cur_log_ph = if i18n::current_locale() == "en" {
        "<Use current log>".to_string()
    } else {
        let cname = state
            .current_spec()
            .map(|s| i18n::tr_dyn(&s.name).into_owned())
            .unwrap_or_else(|| i18n::tr("Log").into());
        format!("<{}: {}>", i18n::tr("Log"), cname)
    };
    let all_ids_ph = if i18n::current_locale() == "en" {
        "<All Event IDs>".to_string()
    } else {
        format!("<{}: {}>", i18n::tr("All"), i18n::tr("Event ID"))
    };

    let draw_input = |surf: &mut ShmSurface,
                      text: &mut TextEngine,
                      r: Rect,
                      val: &str,
                      placeholder: &str,
                      focused: bool| {
        let px1 = spx(1, sc).max(1);
        let rad = ModernTokens::radius_px(pal.tok.r_input, r.w, r.h, sc);
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.field);
        stroke_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            px1,
            if focused { pal.accent } else { pal.field_border },
        );
        let disp = if val.is_empty() { placeholder } else { val };
        draw_text_vc(
            surf,
            text,
            disp,
            r.x + spx(10, sc),
            r.y,
            r.h,
            r.x + r.w - spx(10, sc),
            UI_LPX,
            sc,
            FontRole::UiRegular,
            if val.is_empty() { pal.placeholder } else { pal.text },
        );
    };

    let draw = |surf: &mut ShmSurface,
                text: &mut TextEngine,
                name: &str,
                units_text: &str,
                flt: &FilterState,
                range_idx: usize,
                focus_field: u8,
                err_msg: &Option<String>,
                hov: Option<&'static str>| {
        let px1 = spx(1, sc).max(1);
        surf.clear(pal.chrome);
        let pane = Rect::new(pad, pad, w as i32 - pad * 2, btn_y - pad - spx(12, sc));
        draw_card(surf, pane.x, pane.y, pane.w, pane.h, sc, &pal.tok);

        // Name
        draw_text_vc(surf, text, name_lbl, pad + spx(12, sc), name_r.y, name_r.h, lbl_w, UI_LPX, sc, FontRole::UiRegular, pal.dim);
        draw_input(surf, text, name_r, name, i18n::tr("Custom View Name"), focus_field == 0);

        // Logged: time range
        draw_text_vc(surf, text, logged_lbl, pad + spx(12, sc), range_r.y, range_r.h, lbl_w, UI_LPX, sc, FontRole::UiRegular, pal.dim);
        let in_rad = ModernTokens::radius_px(pal.tok.r_input, range_r.w, range_r.h, sc);
        fill_rounded_rect(surf, range_r.x, range_r.y, range_r.w, range_r.h, in_rad, pal.field);
        stroke_rounded_rect(surf, range_r.x, range_r.y, range_r.w, range_r.h, in_rad, px1, pal.field_border);
        let rlbl = time_range_label_ui(TimeRange::PRESETS[range_idx]);
        draw_text_vc(surf, text, &rlbl, range_r.x + spx(10, sc), range_r.y, range_r.h, range_r.x + range_r.w - spx(24, sc), UI_LPX, sc, FontRole::UiRegular, pal.text);
        icons::draw_chevron_down(surf, (range_r.x + range_r.w - spx(12, sc)) as f32, (range_r.y + range_r.h / 2) as f32, sc * 0.85, pal.chevron);

        // Event levels
        draw_text_vc(surf, text, level_lbl, pad + spx(12, sc), spx(102, sc), spx(24, sc), lbl_w, UI_LPX, sc, FontRole::UiRegular, pal.dim);
        let cbs = spx(14, sc);
        let ico_s = spx(14, sc);
        for &(lvl, r, lbl) in &cb_rects {
            icons::draw_checkbox(surf, r.x, r.y + (r.h - cbs) / 2, cbs, flt.level_enabled(lvl), sc, &pal);
            icons::draw_level_icon(surf, lvl, r.x + cbs + spx(6, sc), r.y + (r.h - ico_s) / 2, ico_s);
            draw_text_vc(surf, text, lbl, r.x + cbs + ico_s + spx(11, sc), r.y, r.h, r.x + r.w, UI_LPX, sc, FontRole::UiRegular, pal.text);
        }

        // Divider
        surf.fill_rect(pane.x + spx(12, sc), spx(164, sc), pane.w - spx(24, sc), px1, pal.line);

        // Units
        draw_text_vc(
            surf,
            text,
            i18n::tr("Units (optional, comma-separated, e.g. sshd.service, docker.service):"),
            pad + spx(12, sc),
            spx(174, sc),
            spx(20, sc),
            w as i32 - pad * 2,
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
        draw_input(surf, text, units_r, units_text, &cur_log_ph, focus_field == 1);

        // Event IDs
        draw_text_vc(
            surf,
            text,
            i18n::tr("Event IDs (optional, e.g. 1,3,5-99,-76):"),
            pad + spx(12, sc),
            spx(236, sc),
            spx(20, sc),
            w as i32 - pad * 2,
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
        draw_input(surf, text, ids_r, &flt.ids_text, &all_ids_ph, focus_field == 2);

        // Search / Keywords
        draw_text_vc(
            surf,
            text,
            i18n::tr("Keywords / Search text (optional):"),
            pad + spx(12, sc),
            spx(298, sc),
            spx(20, sc),
            w as i32 - pad * 2,
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
        draw_input(surf, text, kw_r, &flt.search, i18n::tr("Words that must appear in the message"), focus_field == 3);

        if let Some(ref e) = err_msg {
            draw_text_vc(
                surf,
                text,
                e,
                pad + spx(12, sc),
                spx(362, sc),
                spx(22, sc),
                w as i32 - pad * 2,
                UI_LPX,
                sc,
                FontRole::UiRegular,
                pal.tok.danger,
            );
        }

        draw_btn(surf, text, ok_r, ok_lbl, sc, &pal, true, hov == Some("ok"));
        draw_btn(surf, text, cancel_r, cancel_lbl, sc, &pal, false, hov == Some("cancel"));
    };

    draw(&mut surf, text, &name, &units_text, &flt, range_idx, focus_field, &err_msg, hover_btn);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut accepted = false;
    'modal: loop {
        let mut need_paint = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::Expose(_) => need_paint = true,
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'modal;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if ok_r.contains(mx, my) {
                        Some("ok")
                    } else if cancel_r.contains(mx, my) {
                        Some("cancel")
                    } else {
                        None
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        need_paint = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if cancel_r.contains(mx, my) {
                        break 'modal;
                    } else if ok_r.contains(mx, my) {
                        if name.trim().is_empty() {
                            err_msg = Some(i18n::tr("Enter a name for the custom view.").into());
                            focus_field = 0;
                            need_paint = true;
                        } else if !flt.ids_text.trim().is_empty()
                            && journal::parse_ids(&flt.ids_text).is_err()
                        {
                            err_msg = Some(i18n::tr("Invalid Event ID list (use e.g. 1,3,5-99,-76).").into());
                            focus_field = 2;
                            need_paint = true;
                        } else {
                            flt.time_range = TimeRange::PRESETS[range_idx];
                            accepted = true;
                            break 'modal;
                        }
                    } else if range_r.contains(mx, my) {
                        range_idx = (range_idx + 1) % TimeRange::PRESETS.len();
                        need_paint = true;
                    } else if name_r.contains(mx, my) {
                        focus_field = 0;
                        need_paint = true;
                    } else if units_r.contains(mx, my) {
                        focus_field = 1;
                        need_paint = true;
                    } else if ids_r.contains(mx, my) {
                        focus_field = 2;
                        need_paint = true;
                    } else if kw_r.contains(mx, my) {
                        focus_field = 3;
                        need_paint = true;
                    } else {
                        for &(lvl, r, _) in &cb_rects {
                            if r.contains(mx, my) {
                                flt.toggle_level(lvl);
                                need_paint = true;
                                break;
                            }
                        }
                    }
                }
                Event::KeyPress(k) => {
                    let shift = (u16::from(k.state) & 1) != 0;
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break 'modal;
                    } else if ks == XK_RETURN {
                        if name.trim().is_empty() {
                            err_msg = Some(i18n::tr("Enter a name for the custom view.").into());
                            focus_field = 0;
                            need_paint = true;
                        } else if !flt.ids_text.trim().is_empty()
                            && journal::parse_ids(&flt.ids_text).is_err()
                        {
                            err_msg = Some(i18n::tr("Invalid Event ID list (use e.g. 1,3,5-99,-76).").into());
                            focus_field = 2;
                            need_paint = true;
                        } else {
                            flt.time_range = TimeRange::PRESETS[range_idx];
                            accepted = true;
                            break 'modal;
                        }
                    } else if ks == XK_TAB {
                        focus_field = (focus_field + 1) % 4;
                        need_paint = true;
                    } else if ks == XK_BACKSPACE {
                        match focus_field {
                            0 => {
                                name.pop();
                            }
                            1 => {
                                units_text.pop();
                            }
                            2 => {
                                flt.ids_text.pop();
                            }
                            _ => {
                                flt.search.pop();
                            }
                        }
                        err_msg = None;
                        need_paint = true;
                    } else if let Some(ch) =
                        field_char(conn, &k, ks, focus_field == 0 || focus_field == 3)
                    {
                        match focus_field {
                            0 => name.push(ch),
                            1 => units_text.push(ch),
                            2 => flt.ids_text.push(ch),
                            _ => flt.search.push(ch),
                        }
                        err_msg = None;
                        need_paint = true;
                    }
                }
                _ => {}
            }
        }
        if need_paint {
            draw(
                &mut surf,
                text,
                &name,
                &units_text,
                &flt,
                range_idx,
                focus_field,
                &err_msg,
                hover_btn,
            );
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        // A frame's `present()` syncs, which can pull new events into the client queue:
        // drain again before blocking on the socket.
        if !need_paint {
            wait_x(conn, MODAL_IDLE_WAIT_MS);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    repaint_parent();

    if accepted {
        Some(CustomViewInput {
            name: name.trim().to_string(),
            units_text: units_text.trim().to_string(),
            filter: flt,
        })
    } else {
        None
    }
}

/// Fallback inline path prompt modal when `nfua-filedialog`/`zenity`/`kdialog` are unavailable.
#[allow(clippy::too_many_arguments)]
pub fn show_path_input_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    state: &AppState,
    text: &mut TextEngine,
    title: &str,
    prompt: &str,
    initial_path: &str,
    repaint_parent: &mut dyn FnMut(),
) -> Option<String> {
    let sc = state.scale;
    let pal = Palette::for_style(state.light, state.ui_style, &state.accent_hex);
    let w = spx(540, sc) as u32;
    let h = spx(186, sc) as u32;
    let win = create_centered_modal(conn, screen_num, parent, title, w, h)?;

    let mut path_text = initial_path.to_string();
    let mut hover_btn: Option<&'static str> = None;
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let pad = spx(14, sc);
    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");
    let btn_y = h as i32 - spx(42, sc);
    let btn_h = spx(28, sc);
    let ok_w = spx(84, sc).max(text.measure_width(ok_lbl, UI_LPX, sc, FontRole::UiBold) + spx(28, sc));
    let cancel_w = spx(84, sc).max(text.measure_width(cancel_lbl, UI_LPX, sc, FontRole::UiRegular) + spx(28, sc));
    let cancel_r = Rect::new(w as i32 - cancel_w - pad, btn_y, cancel_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - ok_w - spx(8, sc), btn_y, ok_w, btn_h);
    let fld_r = Rect::new(pad + spx(12, sc), spx(58, sc), w as i32 - (pad + spx(12, sc)) * 2, spx(28, sc));

    let draw = |surf: &mut ShmSurface,
                text: &mut TextEngine,
                val: &str,
                hov: Option<&'static str>| {
        let px1 = spx(1, sc).max(1);
        surf.clear(pal.chrome);
        let pane = Rect::new(pad, pad, w as i32 - pad * 2, btn_y - pad - spx(12, sc));
        draw_card(surf, pane.x, pane.y, pane.w, pane.h, sc, &pal.tok);
        draw_text_vc(
            surf,
            text,
            prompt,
            pad + spx(12, sc),
            spx(28, sc),
            spx(22, sc),
            w as i32 - pad * 2,
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
        let rad = ModernTokens::radius_px(pal.tok.r_input, fld_r.w, fld_r.h, sc);
        fill_rounded_rect(surf, fld_r.x, fld_r.y, fld_r.w, fld_r.h, rad, pal.field);
        stroke_rounded_rect(surf, fld_r.x, fld_r.y, fld_r.w, fld_r.h, rad, px1, pal.accent);
        draw_text_vc(
            surf,
            text,
            val,
            fld_r.x + spx(10, sc),
            fld_r.y,
            fld_r.h,
            fld_r.x + fld_r.w - spx(10, sc),
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.text,
        );
        draw_btn(surf, text, ok_r, ok_lbl, sc, &pal, true, hov == Some("ok"));
        draw_btn(surf, text, cancel_r, cancel_lbl, sc, &pal, false, hov == Some("cancel"));
    };

    draw(&mut surf, text, &path_text, hover_btn);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut accepted = false;
    'modal: loop {
        let mut need_paint = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::Expose(_) => need_paint = true,
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'modal;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if ok_r.contains(mx, my) {
                        Some("ok")
                    } else if cancel_r.contains(mx, my) {
                        Some("cancel")
                    } else {
                        None
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        need_paint = true;
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if cancel_r.contains(mx, my) {
                        break 'modal;
                    } else if ok_r.contains(mx, my) && !path_text.trim().is_empty() {
                        accepted = true;
                        break 'modal;
                    }
                }
                Event::KeyPress(k) => {
                    let shift = (u16::from(k.state) & 1) != 0;
                    let ks = pkeys.shifted_keysym(k.detail, shift);
                    if ks == XK_ESCAPE {
                        break 'modal;
                    } else if ks == XK_RETURN && !path_text.trim().is_empty() {
                        accepted = true;
                        break 'modal;
                    } else if ks == XK_BACKSPACE {
                        path_text.pop();
                        need_paint = true;
                    } else if let Some(ch) = field_char(conn, &k, ks, true) {
                        path_text.push(ch);
                        need_paint = true;
                    }
                }
                _ => {}
            }
        }
        if need_paint {
            draw(&mut surf, text, &path_text, hover_btn);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        // A frame's `present()` syncs, which can pull new events into the client queue:
        // drain again before blocking on the socket.
        if !need_paint {
            wait_x(conn, MODAL_IDLE_WAIT_MS);
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    repaint_parent();

    if accepted {
        Some(path_text.trim().to_string())
    } else {
        None
    }
}
