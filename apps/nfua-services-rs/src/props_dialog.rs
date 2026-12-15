//! Modern dark/light HiDPI modal dialogs for `nfua-services-rs`:
//! - Full **Service Properties** modal (`General`, `Log On`, editable `Recovery`, `Dependencies`)
//! - **Typed-name danger confirmation** modal (for disabling critical services like `lightdm`)
//! - **Stop Other Services** confirmation modal (when running dependents will also stop)
//! - **Blocked / Info** message modal (red cross for hard blocks, accent `?` for info/errors)
//!
//! All dialogs render into zero-flicker MIT-SHM backbuffers, set `WM_TRANSIENT_FOR`,
//! repaint the uncomposited host window on `Expose`, and honor Light/Dark themes and
//! HiDPI font smoothing.

use std::os::fd::AsRawFd;

use nfua_common_rs::i18n;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, InputFocus, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::draw::{
    draw_ellipsized, fill_circle, fill_round_rect, scale_px as s, stroke_round_rect,
    wrap_text as wrap_lines,
};
use crate::icons::{Glyph, IconCache};
use crate::model::{
    current_username, dropin_path, RecoveryConfig, Service, RESTART_LABELS,
};
use crate::palette::{Palette, ON_STATUS};
use crate::protect::Scope;
use crate::ui::tr_text;

const XK_BACKSPACE: u32 = 0xff08;
const XK_DELETE: u32 = 0xffff;
const XK_KP_ENTER: u32 = 0xff8d;
/// Shift+Tab: with Shift held most keymaps report `ISO_Left_Tab`, not `Tab`.
const XK_ISO_LEFT_TAB: u32 = 0xfe20;

/// `$HOME/...` shown as `~/...` (display only: shorter, and no account folder in screenshots).
fn tilde_home(path: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let home = home.trim_end_matches('/');
    match path.strip_prefix(home) {
        Some(rest) if !home.is_empty() && rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// Ctrl+Tab / Ctrl+Shift+Tab cycle the four property tabs; `None` for any other key.
fn ctrl_tab_target(active_tab: usize, ks: u32, ctrl: bool, shift: bool) -> Option<usize> {
    if !ctrl || !(ks == XK_TAB || ks == XK_ISO_LEFT_TAB) {
        return None;
    }
    let back = shift || ks == XK_ISO_LEFT_TAB;
    Some(if back { (active_tab + 3) % 4 } else { (active_tab + 1) % 4 })
}

#[derive(Debug, Clone, Copy, Default)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Clone, Copy)]
enum BtnTone {
    Neutral,
    Primary,
    Emerald,
    Crimson,
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    pal: &Palette,
    scale: f32,
    enabled: bool,
    hovered: bool,
    tone: BtnTone,
) {
    let rad = pal.pill_rad(r.w, r.h, scale);
    let b1 = s(1, scale).max(1);
    let (bg, bdr, fg, role) = if !enabled {
        (pal.input_bg, pal.hairline, pal.text_muted, FontRole::UiRegular)
    } else {
        match tone {
            BtnTone::Primary => (
                if hovered { pal.accent_border } else { pal.accent },
                pal.accent,
                pal.on_accent,
                FontRole::UiBold,
            ),
            BtnTone::Emerald => {
                let solid = if pal.light { (0x16, 0xa3, 0x4a) } else { (0x15, 0x80, 0x3d) };
                let solid_hov = if pal.light { (0x15, 0x80, 0x3d) } else { (0x16, 0xa3, 0x4a) };
                (
                    if hovered { solid_hov } else { solid },
                    solid,
                    ON_STATUS,
                    FontRole::UiBold,
                )
            }
            BtnTone::Crimson => (
                if hovered { pal.crimson_bg } else { pal.card_elevated },
                if hovered { pal.crimson } else { pal.crimson_border },
                pal.crimson,
                FontRole::UiBold,
            ),
            BtnTone::Neutral => (
                if hovered { pal.btn_hover } else { pal.btn_bg },
                if hovered { pal.border_strong } else { pal.hairline },
                pal.text,
                FontRole::UiRegular,
            ),
        }
    };
    fill_round_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    stroke_round_rect(surf, r.x, r.y, r.w, r.h, rad, b1, bdr);
    let tw = text.measure_width(label, 12.0, scale, role);
    let tx = r.x + ((r.w - tw) / 2).max(s(4, scale));
    let ty = text.optical_baseline_y(r.y, r.h, 12.0, scale, role);
    draw_ellipsized(surf, text, tx, ty, (r.w - s(8, scale)).max(8), label, 12.0, scale, role, fg);
}

fn create_modal_window(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    title: &str,
    w: u32,
    h: u32,
) -> Result<(Window, u32, u8, u32, u32), String> {
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;

    let (px, py) =
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(conn, root, parent) {
            (
                ox + (ow as i32 - w as i32) / 2,
                oy + (oh as i32 - h as i32) / 2,
            )
        } else {
            (
                (screen.width_in_pixels as i32 - w as i32) / 2,
                (screen.height_in_pixels as i32 - h as i32) / 2,
            )
        };
    let (cx, cy, cw, ch) =
        window_geom::clamp_client_to_workarea(conn, screen_num, px, py, w, h, w, h);
    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let zwin = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        cx,
        cy,
        cw,
        ch,
        cw,
        ch,
        Some((cw, ch)),
        mask,
    )?;
    window_geom::set_window_title(conn, zwin.window, title);
    window_geom::set_wm_class(conn, zwin.window, "nfua-services", "nfua-services");
    if parent != 0 && parent != root {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            zwin.window,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[parent],
        );
    }
    let _ = conn.flush();
    Ok((
        zwin.window,
        zwin.gc,
        depth,
        zwin.wm_protocols,
        zwin.wm_delete_window,
    ))
}

/// Sleep until X input (or a stop signal) arrives. `false` = the dialog must close now
/// (X connection lost, or SIGTERM / SIGINT asked the app to quit).
fn wait_dialog_input(conn: &RustConnection, x_lost: bool) -> bool {
    !x_lost
        && !crate::stop_requested()
        && crate::wake::wait_x11(conn.stream().as_raw_fd(), -1)
        && !crate::stop_requested()
}

fn keysym_to_ascii_char(ks: u32) -> Option<char> {
    if (0x20..=0x7e).contains(&ks) {
        char::from_u32(ks)
    } else {
        None
    }
}

// ------------------------------------------------------------------ Simple / Typed / List Message Modal

#[derive(Debug, Clone)]
pub struct MessageModalOpts<'a> {
    pub title: &'a str,
    pub heading: Option<&'a str>,
    pub text: &'a str,
    pub items: &'a [String],
    pub after: Option<&'a str>,
    pub glyph: Glyph,
    pub typed_target: Option<&'a str>,
    pub yes_no: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageOutcome {
    Yes(String),
    Ok,
    Cancel,
}

#[allow(clippy::too_many_arguments)]
pub fn show_message_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut IconCache,
    pal: &Palette,
    scale: f32,
    opts: &MessageModalOpts<'_>,
    on_host_expose: &mut dyn FnMut(),
) -> MessageOutcome {
    let pad = s(18, scale);
    let icon_sz = s(32, scale);
    let col_w = s(390, scale);
    let dlg_w = (pad * 2 + icon_sz + s(14, scale) + col_w) as u32;

    let head_lines = opts
        .heading
        .map(|h| wrap_lines(text, h, col_w, 13.0, scale, FontRole::UiBold))
        .unwrap_or_default();
    let body_lines = wrap_lines(text, opts.text, col_w, 12.0, scale, FontRole::UiRegular);
    let after_lines = opts
        .after
        .map(|a| wrap_lines(text, a, col_w, 12.0, scale, FontRole::UiRegular))
        .unwrap_or_default();

    let lh = s(17, scale);
    let mut body_h = pad * 2;
    if !head_lines.is_empty() {
        body_h += head_lines.len() as i32 * s(19, scale) + s(8, scale);
    }
    body_h += body_lines.len() as i32 * lh;
    let list_h = if !opts.items.is_empty() {
        s(10, scale) + (opts.items.len().min(6) as i32) * s(22, scale) + s(10, scale)
    } else {
        0
    };
    body_h += list_h;
    if !after_lines.is_empty() {
        body_h += s(10, scale) + after_lines.len() as i32 * lh;
    }
    if opts.typed_target.is_some() {
        body_h += s(12, scale) + s(30, scale);
    }
    body_h = body_h.max(pad * 2 + icon_sz + s(14, scale));
    let strip_h = s(52, scale);
    let dlg_h = (body_h + strip_h) as u32;

    let Ok((win, gc, depth, wm_protocols, wm_delete)) =
        create_modal_window(conn, screen_num, parent, opts.title, dlg_w, dlg_h)
    else {
        return MessageOutcome::Cancel;
    };

    let keys = PhysicalKeys::from_connection(conn);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, dlg_w, dlg_h);

    let mut typed_val = String::new();
    let mut hover_btn: Option<usize> = None;

    let ok_lbl = i18n::tr("OK");
    let yes_lbl = i18n::tr("Yes");
    let no_lbl = i18n::tr("No");
    let btn_w = if opts.yes_no {
        let w1 = text.measure_width(yes_lbl, 11.5, scale, FontRole::UiBold);
        let w2 = text.measure_width(no_lbl, 11.5, scale, FontRole::UiBold);
        (w1.max(w2) + s(28, scale)).max(s(86, scale))
    } else {
        let w1 = text.measure_width(ok_lbl, 11.5, scale, FontRole::UiBold);
        (w1 + s(28, scale)).max(s(86, scale))
    };
    let btn_h = s(30, scale);
    let btn_y = body_h + (strip_h - btn_h) / 2;
    let btns: Vec<Rect> = if opts.yes_no {
        let r_no = Rect::new(dlg_w as i32 - pad - btn_w, btn_y, btn_w, btn_h);
        let r_yes = Rect::new(r_no.x - s(10, scale) - btn_w, btn_y, btn_w, btn_h);
        vec![r_yes, r_no]
    } else {
        vec![Rect::new(dlg_w as i32 - pad - btn_w, btn_y, btn_w, btn_h)]
    };

    let draw_all = |surf: &mut ShmSurface,
                    text: &mut TextEngine,
                    icons: &mut IconCache,
                    typed_val: &str,
                    hover_btn: Option<usize>| {
        let b1 = s(1, scale).max(1);
        surf.clear(pal.canvas);
        let col_x = pad + icon_sz + s(14, scale);
        icons.draw(surf, opts.glyph, pad, pad, icon_sz, pal, true);

        let mut y = pad + s(13, scale);
        for line in &head_lines {
            surf.draw_text(
                text,
                col_x,
                y,
                col_x + col_w,
                line,
                13.0,
                scale,
                FontRole::UiBold,
                pal.crimson,
            );
            y += s(19, scale);
        }
        if !head_lines.is_empty() {
            y += s(6, scale);
        }
        for line in &body_lines {
            if !line.is_empty() {
                surf.draw_text(
                    text,
                    col_x,
                    y,
                    col_x + col_w,
                    line,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            y += lh;
        }
        if !opts.items.is_empty() {
            let ly = y - s(4, scale);
            let box_h = (opts.items.len().min(6) as i32) * s(22, scale) + s(8, scale);
            let list_rad = pal.tile_rad(col_w, box_h, scale);
            fill_round_rect(surf, col_x, ly, col_w, box_h, list_rad, pal.card);
            stroke_round_rect(surf, col_x, ly, col_w, box_h, list_rad, b1, pal.hairline);
            let mut iy = ly + s(17, scale);
            for item in opts.items.iter().take(6) {
                draw_ellipsized(
                    surf,
                    text,
                    col_x + s(10, scale),
                    iy,
                    col_w - s(20, scale),
                    item,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                iy += s(22, scale);
            }
            y = ly + box_h + s(16, scale);
        }
        if !after_lines.is_empty() {
            y += s(4, scale);
            for line in &after_lines {
                surf.draw_text(
                    text,
                    col_x,
                    y,
                    col_x + col_w,
                    line,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                y += lh;
            }
        }
        if let Some(target) = opts.typed_target {
            let fy = y - s(4, scale);
            let fh = s(30, scale);
            let inp_rad = pal.input_rad(col_w, fh, scale);
            let matched = typed_val.trim().eq_ignore_ascii_case(target);
            fill_round_rect(surf, col_x, fy, col_w, fh, inp_rad, pal.input_bg);
            stroke_round_rect(
                surf,
                col_x,
                fy,
                col_w,
                fh,
                inp_rad,
                s(2, scale).max(2),
                if matched { pal.emerald } else { pal.accent },
            );
            let f_base = text.optical_baseline_y(fy, fh, 12.0, scale, FontRole::UiRegular);
            if typed_val.is_empty() {
                surf.draw_text(
                    text,
                    col_x + s(10, scale),
                    f_base,
                    col_x + col_w - s(10, scale),
                    target,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_muted,
                );
            } else {
                let w_txt = surf.draw_text(
                    text,
                    col_x + s(10, scale),
                    f_base,
                    col_x + col_w - s(12, scale),
                    typed_val,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                let cx = (col_x + s(10, scale) + w_txt + s(1, scale))
                    .min(col_x + col_w - s(6, scale));
                surf.fill_rect(cx, fy + s(6, scale), b1, fh - s(12, scale), pal.accent);
            }
        }

        // Bottom chrome strip
        surf.fill_rect(0, body_h, dlg_w as i32, strip_h, pal.chrome);
        surf.fill_rect(0, body_h, dlg_w as i32, b1, pal.hairline);

        if opts.yes_no {
            let yes_ok = match opts.typed_target {
                Some(t) => typed_val.trim().eq_ignore_ascii_case(t),
                None => true,
            };
            draw_pill_button(
                surf,
                text,
                btns[0],
                yes_lbl,
                pal,
                scale,
                yes_ok,
                hover_btn == Some(0),
                if opts.typed_target.is_some() || opts.heading.is_some() {
                    BtnTone::Crimson
                } else {
                    BtnTone::Neutral
                },
            );
            draw_pill_button(
                surf,
                text,
                btns[1],
                no_lbl,
                pal,
                scale,
                true,
                hover_btn == Some(1),
                BtnTone::Primary,
            );
        } else {
            draw_pill_button(
                surf,
                text,
                btns[0],
                ok_lbl,
                pal,
                scale,
                true,
                hover_btn == Some(0),
                BtnTone::Primary,
            );
        }
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };

    draw_all(&mut surf, text, icons, &typed_val, hover_btn);
    let _ = conn.map_window(win);
    let _ = conn.set_input_focus(InputFocus::PARENT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    draw_all(&mut surf, text, icons, &typed_val, hover_btn);

    let outcome;
    let mut x_lost = false;
    'dlg: loop {
        while let Some(ev) = crate::next_x_event(conn, &mut x_lost) {
            match ev {
                Event::Expose(e) if e.window == win => {
                    if e.count == 0 {
                        draw_all(&mut surf, text, icons, &typed_val, hover_btn);
                    }
                }
                Event::Expose(e) if e.window == parent => {
                    if e.count == 0 {
                        on_host_expose();
                    }
                }
                Event::ClientMessage(cm) if cm.window == win && cm.type_ == wm_protocols => {
                    if cm.data.as_data32()[0] == wm_delete {
                        outcome = MessageOutcome::Cancel;
                        break 'dlg;
                    }
                }
                Event::MotionNotify(m) if m.event == win => {
                    let next = btns
                        .iter()
                        .position(|r| r.contains(m.event_x as i32, m.event_y as i32));
                    if next != hover_btn {
                        hover_btn = next;
                        draw_all(&mut surf, text, icons, &typed_val, hover_btn);
                    }
                }
                Event::LeaveNotify(l) if l.event == win => {
                    if hover_btn.is_some() {
                        hover_btn = None;
                        draw_all(&mut surf, text, icons, &typed_val, hover_btn);
                    }
                }
                Event::ButtonPress(b) if b.event == win && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    if opts.yes_no {
                        let yes_ok = match opts.typed_target {
                            Some(t) => typed_val.trim().eq_ignore_ascii_case(t),
                            None => true,
                        };
                        if btns[0].contains(x, y) && yes_ok {
                            outcome = MessageOutcome::Yes(typed_val.trim().to_string());
                            break 'dlg;
                        }
                        if btns[1].contains(x, y) {
                            outcome = MessageOutcome::Cancel;
                            break 'dlg;
                        }
                    } else if btns[0].contains(x, y) {
                        outcome = MessageOutcome::Ok;
                        break 'dlg;
                    }
                }
                Event::KeyPress(kp) if kp.event == win => {
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let ks = keys.shifted_keysym(kp.detail, shift);
                    if ks == XK_ESCAPE {
                        outcome = MessageOutcome::Cancel;
                        break 'dlg;
                    }
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        if opts.yes_no {
                            if let Some(t) = opts.typed_target {
                                if typed_val.trim().eq_ignore_ascii_case(t) {
                                    outcome = MessageOutcome::Yes(typed_val.trim().to_string());
                                    break 'dlg;
                                }
                            } else {
                                outcome = MessageOutcome::Cancel;
                                break 'dlg;
                            }
                        } else {
                            outcome = MessageOutcome::Ok;
                            break 'dlg;
                        }
                    }
                    if opts.typed_target.is_some() {
                        if ks == XK_BACKSPACE {
                            typed_val.pop();
                            draw_all(&mut surf, text, icons, &typed_val, hover_btn);
                        } else if let Some(ch) = keysym_to_ascii_char(ks) {
                            if typed_val.len() < 80 {
                                typed_val.push(ch);
                                draw_all(&mut surf, text, icons, &typed_val, hover_btn);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if !wait_dialog_input(conn, x_lost) {
            outcome = MessageOutcome::Cancel;
            break 'dlg;
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.flush();
    on_host_expose();
    shm_surface::trim_heap();
    outcome
}

// ------------------------------------------------------------------ Service Properties Modal

#[derive(Debug, Clone)]
pub enum PropsAction {
    ServiceOp(String),
    ApplyStartup(String),
    ApplyRecovery(RecoveryConfig),
    RemoveRecovery,
}

const PROP_TABS: &[&str] = &["General", "Log On", "Recovery", "Dependencies"];

const DEP_UP: &[(&str, &str)] = &[
    ("Requires", "Requires (stops with it)"),
    ("Requisite", "Requisite"),
    ("BindsTo", "Binds to"),
    ("Wants", "Wants"),
    ("After", "Starts after"),
];

const DEP_DOWN: &[(&str, &str)] = &[
    ("RequiredBy", "Required by (stop with this service)"),
    ("RequisiteOf", "Requisite of"),
    ("BoundBy", "Bound by"),
    ("WantedBy", "Wanted by"),
    ("TriggeredBy", "Triggered by"),
    ("Before", "Starts before"),
];

const STARTUP_ITEMS: &[&str] = &[
    "Automatic (Delayed Start)",
    "Automatic",
    "Manual",
    "Disabled",
];

#[derive(Clone)]
struct DepRow {
    is_group: bool,
    group_key: String,
    label: String,
    expanded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusField {
    None,
    RestartAfter,
    Burst,
    Interval,
}

/// Show the modernized Service Properties modal with 4 pill tabs (`General`, `Log On`,
/// editable `Recovery`, `Dependencies`).
///
/// Invokes `on_action` whenever the user clicks Start/Stop/Pause/Resume, Apply, OK (if dirty),
/// or "Use the unit file's settings", returning the refreshed `Service` (if updated).
#[allow(clippy::too_many_arguments)]
pub fn show_properties_modal<FLookup, FAction>(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut IconCache,
    pal: &Palette,
    scale: f32,
    initial_service: &Service,
    initial_tab: usize,
    lookup_display: FLookup,
    mut on_action: FAction,
    on_host_expose: &mut dyn FnMut(),
) where
    FLookup: Fn(Scope, &str) -> Option<String>,
    FAction: FnMut(
        &Service,
        PropsAction,
        &mut TextEngine,
        &mut IconCache,
        &mut dyn FnMut(),
    ) -> Option<Service>,
{
    let pad = s(14, scale);
    let max_tab_tw = PROP_TABS
        .iter()
        .map(|&k| text.measure_width(i18n::tr(k), 11.5, scale, FontRole::UiBold))
        .max()
        .unwrap_or(0);
    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");
    let apply_lbl = i18n::tr("Apply");
    let ok_w = (text.measure_width(ok_lbl, 11.5, scale, FontRole::UiBold) + s(28, scale)).max(s(84, scale));
    let cancel_w =
        (text.measure_width(cancel_lbl, 11.5, scale, FontRole::UiBold) + s(28, scale)).max(s(84, scale));
    let apply_w =
        (text.measure_width(apply_lbl, 11.5, scale, FontRole::UiBold) + s(28, scale)).max(s(84, scale));
    let min_tabs_w = (max_tab_tw + s(22, scale)) * 4 + pad * 2 + s(8, scale);
    let min_btns_w = ok_w + cancel_w + apply_w + s(16, scale) + pad * 2 + s(24, scale);
    let dlg_w = (s(476, scale).max(min_tabs_w).max(min_btns_w)) as u32;
    let dlg_h = s(532, scale) as u32;
    let mut svc = initial_service.clone();
    let where_str = if svc.scope == Scope::System {
        i18n::tr("Local Computer").to_string()
    } else if i18n::current_locale() == "en" {
        format!("User: {}", current_username())
    } else {
        format!("{}: {}", i18n::tr("User"), current_username())
    };
    let title = if i18n::current_locale() == "en" {
        format!("{} Properties ({where_str})", svc.display)
    } else {
        format!("{} — {} ({where_str})", svc.display, i18n::tr("Properties"))
    };

    let Ok((win, gc, depth, wm_protocols, wm_delete)) =
        create_modal_window(conn, screen_num, parent, &title, dlg_w, dlg_h)
    else {
        return;
    };

    let keys = PhysicalKeys::from_connection(conn);
    let mut wheel = WheelCoalescer::new();
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, dlg_w, dlg_h);

    let mut active_tab = initial_tab.min(3);
    let mut startup_idx = STARTUP_ITEMS
        .iter()
        .position(|&x| x == svc.startup_base())
        .unwrap_or(2);
    let mut startup_open = false;

    let mut rec_orig = svc.recovery();
    let mut restart_idx = RESTART_LABELS
        .iter()
        .position(|(k, _)| *k == rec_orig.restart)
        .unwrap_or(0);
    let mut restart_open = false;
    let mut restart_sec_str = format!("{}", rec_orig.restart_sec.round() as u32);
    let mut burst_str = format!("{}", rec_orig.burst);
    let mut interval_sec_str = format!("{}", rec_orig.interval_sec.round() as u32);
    let mut focus_field = FocusField::None;

    let mut expanded_up: std::collections::HashSet<String> = ["Requires", "BindsTo", "Wants"]
        .into_iter()
        .map(String::from)
        .collect();
    let mut expanded_down: std::collections::HashSet<String> =
        ["RequiredBy", "BoundBy", "TriggeredBy"]
            .into_iter()
            .map(String::from)
            .collect();
    let mut scroll_up: i32 = 0;
    let mut scroll_down: i32 = 0;

    let mut mouse_x = -1;
    let mut mouse_y = -1;

    let strip_h = s(52, scale);
    let tab_bar_h = s(34, scale);
    let tab_bar_rect = Rect::new(pad, pad, dlg_w as i32 - pad * 2, tab_bar_h);
    let pane_y = pad + tab_bar_h + s(10, scale);
    let pane_x = pad;
    let pane_w = dlg_w as i32 - pad * 2;
    let pane_h = dlg_h as i32 - strip_h - pane_y - pad;

    let btn_h = s(30, scale);
    let btn_y = dlg_h as i32 - strip_h + (strip_h - btn_h) / 2;
    let r_apply = Rect::new(dlg_w as i32 - pad - apply_w, btn_y, apply_w, btn_h);
    let r_cancel = Rect::new(r_apply.x - s(8, scale) - cancel_w, btn_y, cancel_w, btn_h);
    let r_ok = Rect::new(r_cancel.x - s(8, scale) - ok_w, btn_y, ok_w, btn_h);

    let mut tab_rects = [Rect::default(); 4];
    {
        let ins = s(3, scale);
        let seg_w = (tab_bar_rect.w - ins * 2) / 4;
        for (i, slot) in tab_rects.iter_mut().enumerate() {
            let x = tab_bar_rect.x + ins + i as i32 * seg_w;
            let w = if i == 3 {
                tab_bar_rect.x + tab_bar_rect.w - ins - x
            } else {
                seg_w
            };
            *slot = Rect::new(x, tab_bar_rect.y + ins, w, tab_bar_rect.h - ins * 2);
        }
    }

    let build_dep_rows = |s_cur: &Service,
                          groups: &[(&'static str, &'static str)],
                          exp: &std::collections::HashSet<String>|
     -> Vec<DepRow> {
        let mut rows = Vec::new();
        for &(key, label) in groups {
            let list = s_cur.dep_list(key);
            if list.is_empty() {
                continue;
            }
            let is_exp = exp.contains(key);
            let label_tr = i18n::tr(label);
            rows.push(DepRow {
                is_group: true,
                group_key: key.to_string(),
                label: format!("{label_tr} ({})", list.len()),
                expanded: is_exp,
            });
            if is_exp {
                for n in list {
                    let disp = lookup_display(s_cur.scope, n).unwrap_or_else(|| n.clone());
                    rows.push(DepRow {
                        is_group: false,
                        group_key: key.to_string(),
                        label: disp,
                        expanded: false,
                    });
                }
            }
        }
        if rows.is_empty() {
            let empty_lbl = if i18n::current_locale() == "en" {
                "<No Dependencies>".into()
            } else {
                i18n::tr("(None)").into()
            };
            rows.push(DepRow {
                is_group: false,
                group_key: String::new(),
                label: empty_lbl,
                expanded: false,
            });
        }
        rows
    };

    let parse_rec = |r_idx: usize, rs: &str, bs: &str, is: &str, ours: bool| -> RecoveryConfig {
        RecoveryConfig {
            restart: RESTART_LABELS[r_idx].0.to_string(),
            restart_sec: rs.trim().parse::<u32>().unwrap_or(0).min(86400) as f64,
            burst: bs.trim().parse::<u32>().unwrap_or(0).min(1000),
            interval_sec: is.trim().parse::<u32>().unwrap_or(0).min(86400) as f64,
            ours,
        }
    };

    let is_dirty = |s_cur: &Service,
                    st_idx: usize,
                    r_idx: usize,
                    rs: &str,
                    bs: &str,
                    is: &str,
                    orig: &RecoveryConfig|
     -> bool {
        let chosen_st = STARTUP_ITEMS[st_idx];
        let st_changed = chosen_st != s_cur.startup_base() && s_cur.allowed()["startup"].0;
        let cur_rec = parse_rec(r_idx, rs, bs, is, orig.ours);
        let rec_changed = s_cur.allowed()["recovery"].0
            && (cur_rec.restart != orig.restart
                || (cur_rec.restart_sec.round() as u32) != (orig.restart_sec.round() as u32)
                || cur_rec.burst != orig.burst
                || (cur_rec.interval_sec.round() as u32) != (orig.interval_sec.round() as u32));
        st_changed || rec_changed
    };

    // Hit-test rectangles updated on every draw
    let mut r_startup_combo = Rect::default();
    let mut r_startup_items: Vec<Rect> = Vec::new();
    let mut r_svc_btns: [(String, Rect); 4] = [
        ("start".into(), Rect::default()),
        ("stop".into(), Rect::default()),
        ("pause".into(), Rect::default()),
        ("resume".into(), Rect::default()),
    ];
    let mut r_restart_combo = Rect::default();
    let mut r_restart_items: Vec<Rect> = Vec::new();
    let mut r_restart_after = Rect::default();
    let mut r_burst = Rect::default();
    let mut r_interval = Rect::default();
    let mut r_unitfile_btn = Rect::default();
    let mut r_dep_up_box = Rect::default();
    let mut r_dep_down_box = Rect::default();
    let mut dep_up_rows: Vec<(Rect, String)> = Vec::new();
    let mut dep_down_rows: Vec<(Rect, String)> = Vec::new();
    let mut sb_dep_up: Option<VScrollbar> = None;
    let mut sb_dep_down: Option<VScrollbar> = None;
    let mut dep_drag: Option<(bool, i32)> = None;

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  icons: &mut IconCache,
                  svc: &Service,
                  active_tab: usize,
                  startup_idx: usize,
                  startup_open: bool,
                  restart_idx: usize,
                  restart_open: bool,
                  restart_sec_str: &str,
                  burst_str: &str,
                  interval_sec_str: &str,
                  focus_field: FocusField,
                  rec_orig: &RecoveryConfig,
                  expanded_up: &std::collections::HashSet<String>,
                  expanded_down: &std::collections::HashSet<String>,
                  scroll_up: &mut i32,
                  scroll_down: &mut i32,
                  dep_drag: Option<(bool, i32)>,
                  mx: i32,
                  my: i32,
                  r_startup_combo: &mut Rect,
                  r_startup_items: &mut Vec<Rect>,
                  r_svc_btns: &mut [(String, Rect); 4],
                  r_restart_combo: &mut Rect,
                  r_restart_items: &mut Vec<Rect>,
                  r_restart_after: &mut Rect,
                  r_burst: &mut Rect,
                  r_interval: &mut Rect,
                  r_unitfile_btn: &mut Rect,
                  r_dep_up_box: &mut Rect,
                  r_dep_down_box: &mut Rect,
                  dep_up_rows: &mut Vec<(Rect, String)>,
                  dep_down_rows: &mut Vec<(Rect, String)>,
                  sb_dep_up: &mut Option<VScrollbar>,
                  sb_dep_down: &mut Option<VScrollbar>| {
        surf.clear(pal.canvas);
        let b1 = s(1, scale).max(1);
        let tab_track_rad = pal.pill_rad(tab_bar_rect.w, tab_bar_rect.h, scale);
        let fh = s(26, scale);
        let inp_rad = pal.input_rad(pane_w, fh, scale);

        // Segmented Pill Tab Bar
        fill_round_rect(
            surf,
            tab_bar_rect.x,
            tab_bar_rect.y,
            tab_bar_rect.w,
            tab_bar_rect.h,
            tab_track_rad,
            pal.chrome,
        );
        stroke_round_rect(
            surf,
            tab_bar_rect.x,
            tab_bar_rect.y,
            tab_bar_rect.w,
            tab_bar_rect.h,
            tab_track_rad,
            b1,
            pal.hairline,
        );

        for (i, &lbl) in PROP_TABS.iter().enumerate() {
            let lbl_tr = i18n::tr(lbl);
            let tr = tab_rects[i];
            let sel = i == active_tab;
            let hov = !sel && tr.contains(mx, my);
            let tr_rad = pal.pill_rad(tr.w, tr.h, scale);
            if sel {
                fill_round_rect(surf, tr.x, tr.y, tr.w, tr.h, tr_rad, pal.accent);
            } else if hov {
                fill_round_rect(surf, tr.x, tr.y, tr.w, tr.h, tr_rad, pal.btn_hover);
            }
            let role = if sel {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let fg = if sel {
                pal.on_accent
            } else {
                pal.text_secondary
            };
            let tw = text.measure_width(lbl_tr, 11.5, scale, role);
            let tx = tr.x + ((tr.w - tw) / 2).max(s(4, scale));
            let t_base = text.optical_baseline_y(tr.y, tr.h, 11.5, scale, role);
            draw_ellipsized(
                surf,
                text,
                tx,
                t_base,
                (tr.w - s(8, scale)).max(8),
                lbl_tr,
                11.5,
                scale,
                role,
                fg,
            );
        }

        // Main Content Card
        pal.draw_card(surf, pane_x, pane_y, pane_w, pane_h, scale);

        let ix = pane_x + s(16, scale);
        let iw = pane_w - s(32, scale);
        let col1_max = [
            "Service name:",
            "Display name:",
            "Description:",
            "Startup type:",
            "Service status:",
            "This account:",
            "Other groups:",
        ]
        .into_iter()
        .map(|k| text.measure_width(i18n::tr(k), 11.5, scale, FontRole::UiBold))
        .max()
        .unwrap_or(0);
        let col1_w = (col1_max + s(14, scale)).max(s(112, scale)).min(iw / 2);
        let vx = ix + col1_w;
        let vw = iw - col1_w;
        let al = svc.allowed();
        let lh = s(16, scale);

        r_startup_items.clear();
        r_restart_items.clear();
        dep_up_rows.clear();
        dep_down_rows.clear();

        match active_tab {
            0 => {
                // ---------------- GENERAL ----------------
                let mut y = pane_y + s(16, scale);
                surf.draw_text(text, ix, y + s(12, scale), vx - s(4, scale), i18n::tr("Service name:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                draw_ellipsized(surf, text, vx, y + s(12, scale), vw, &svc.name, 11.5, scale, FontRole::Mono, pal.text);
                y += s(24, scale);

                // Display name
                surf.draw_text(text, ix, y + s(17, scale), vx - s(4, scale), i18n::tr("Display name:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                fill_round_rect(surf, vx, y, vw, fh, inp_rad, pal.input_bg);
                stroke_round_rect(surf, vx, y, vw, fh, inp_rad, b1, pal.hairline);
                draw_ellipsized(surf, text, vx + s(8, scale), y + s(17, scale), vw - s(16, scale), &svc.display, 12.0, scale, FontRole::UiRegular, pal.text);
                y += fh + s(10, scale);

                // Description multiline box
                surf.draw_text(text, ix, y + s(14, scale), vx - s(4, scale), i18n::tr("Description:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                let dh = s(58, scale);
                fill_round_rect(surf, vx, y, vw, dh, inp_rad, pal.input_bg);
                stroke_round_rect(surf, vx, y, vw, dh, inp_rad, b1, pal.hairline);
                let mut desc = svc.long_desc.clone();
                if !svc.description.is_empty() && svc.description != svc.display {
                    if !desc.is_empty() {
                        desc.push('\n');
                    }
                    desc.push_str(&svc.description);
                }
                if !svc.package.is_empty() {
                    if !desc.is_empty() {
                        desc.push('\n');
                    }
                    desc.push_str(&format!("{}: {}", i18n::tr("Package"), svc.package));
                }
                let dlines = wrap_lines(text, &desc, vw - s(16, scale), 11.5, scale, FontRole::UiRegular);
                for (li, line) in dlines.iter().take(3).enumerate() {
                    surf.draw_text(
                        text,
                        vx + s(8, scale),
                        y + s(16, scale) + li as i32 * lh,
                        vx + vw - s(8, scale),
                        line,
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                }
                y += dh + s(10, scale);

                // Path to executable
                surf.draw_text(text, ix, y + s(12, scale), ix + iw, i18n::tr("Path to executable:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                y += s(18, scale);
                fill_round_rect(surf, ix, y, iw, fh, inp_rad, pal.input_bg);
                stroke_round_rect(surf, ix, y, iw, fh, inp_rad, b1, pal.hairline);
                let cmd = if !svc.command.is_empty() {
                    svc.command.as_str()
                } else {
                    svc.fragment.as_str()
                };
                draw_ellipsized(surf, text, ix + s(8, scale), y + s(17, scale), iw - s(16, scale), cmd, 11.0, scale, FontRole::Mono, pal.text);
                y += fh + s(12, scale);

                // Startup type combo
                let st_ok = al["startup"].0;
                surf.draw_text(text, ix, y + s(17, scale), vx - s(4, scale), i18n::tr("Startup type:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                let cb = Rect::new(vx, y, vw, fh);
                *r_startup_combo = cb;
                fill_round_rect(surf, cb.x, cb.y, cb.w, cb.h, inp_rad, pal.input_bg);
                stroke_round_rect(
                    surf,
                    cb.x,
                    cb.y,
                    cb.w,
                    cb.h,
                    inp_rad,
                    if startup_open { s(2, scale).max(2) } else { b1 },
                    if startup_open { pal.accent } else { pal.border_strong },
                );
                let st_disp = tr_text(STARTUP_ITEMS[startup_idx]);
                draw_ellipsized(
                    surf,
                    text,
                    cb.x + s(8, scale),
                    cb.y + s(17, scale),
                    cb.w - s(26, scale),
                    &st_disp,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    if st_ok { pal.text } else { pal.text_muted },
                );
                let ax = cb.x + cb.w - s(14, scale);
                let ay = cb.y + cb.h / 2 - s(2, scale);
                for row in 0..s(4, scale) {
                    surf.fill_rect(ax + row, ay + row, s(7, scale) - row * 2, 1, if st_ok { pal.text_secondary } else { pal.text_muted });
                }
                y += fh + s(6, scale);

                // systemd unit file note
                let trig = svc.dep_list("TriggeredBy");
                let mut st_note = format!(
                    "systemd: unit file {}",
                    if svc.file_state.is_empty() { "-" } else { &svc.file_state }
                );
                if !svc.preset.is_empty() {
                    st_note.push_str(&format!(", preset {}", svc.preset));
                }
                if !trig.is_empty() {
                    st_note.push_str(&format!("; triggered by {}", trig.join(", ")));
                }
                for line in wrap_lines(text, &st_note, vw, 11.0, scale, FontRole::UiRegular).iter().take(2) {
                    surf.draw_text(text, vx, y + s(12, scale), ix + iw, line, 11.0, scale, FontRole::UiRegular, pal.text_muted);
                    y += s(14, scale);
                }

                // Protected / blocked banner if applicable
                let mut notes = Vec::new();
                if let Some(ref p) = svc.protected {
                    let pt = tr_text(p);
                    if i18n::current_locale() == "en" {
                        notes.push(format!("Warning: {pt}."));
                    } else {
                        notes.push(format!("{}: {pt}.", i18n::tr("Warning")));
                    }
                }
                if !svc.blocks.is_empty() {
                    let ks: Vec<&str> = svc.blocks.keys().map(|k| k.as_str()).collect();
                    if i18n::current_locale() == "en" {
                        notes.push(format!("Not offered here ({}).", ks.join(", ")));
                    } else {
                        notes.push(format!("{} ({}).", i18n::tr("Blocked"), ks.join(", ")));
                    }
                }
                if !notes.is_empty() {
                    y += s(6, scale);
                    let note_txt = notes.join(" ");
                    let nlines = wrap_lines(text, &note_txt, iw - s(16, scale), 10.5, scale, FontRole::UiRegular);
                    let show_n = nlines.len().min(3);
                    let nh = show_n as i32 * s(14, scale) + s(12, scale);
                    let is_blk = !svc.blocks.is_empty();
                    let note_rad = pal.tile_rad(iw, nh, scale);
                    fill_round_rect(surf, ix, y, iw, nh, note_rad, if is_blk { pal.crimson_bg } else { pal.amber_bg });
                    stroke_round_rect(surf, ix, y, iw, nh, note_rad, b1, if is_blk { pal.crimson_border } else { pal.amber_border });
                    for (li, line) in nlines.iter().take(show_n).enumerate() {
                        surf.draw_text(
                            text,
                            ix + s(8, scale),
                            y + s(15, scale) + li as i32 * s(14, scale),
                            ix + iw - s(8, scale),
                            line,
                            10.5,
                            scale,
                            FontRole::UiRegular,
                            if is_blk { pal.crimson } else { pal.amber },
                        );
                    }
                    y += nh + s(8, scale);
                } else {
                    y += s(10, scale);
                }

                surf.fill_rect(ix, y, iw, b1, pal.hairline);
                y += s(10, scale);

                // Service status pill + live dot
                let st_raw = if svc.status().is_empty() { "Stopped" } else { svc.status() };
                let st_word = i18n::tr(st_raw);
                let (dot_col, pill_bg, pill_bdr) = match svc.status() {
                    "Running" => (pal.emerald, pal.emerald_bg, pal.emerald_border),
                    "Failed" => (pal.crimson, pal.crimson_bg, pal.crimson_border),
                    "Paused" | "Stopping" => (pal.amber, pal.amber_bg, pal.amber_border),
                    "Starting" => (pal.accent, pal.accent_soft, pal.accent_border),
                    _ => (pal.muted_pill_text, pal.muted_pill_bg, pal.muted_pill_border),
                };
                surf.draw_text(text, ix, y + s(14, scale), vx - s(4, scale), i18n::tr("Service status:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                let sp_h = s(22, scale);
                let dot_r = (3.0 * scale).max(2.5);
                let st_tw = text.measure_width(st_word, 11.5, scale, FontRole::UiBold);
                let sp_w = (s(9, scale) + (dot_r * 2.0).round() as i32 + s(6, scale) + st_tw + s(10, scale)).min(vw);
                let sp_rad = pal.pill_rad(sp_w, sp_h, scale);
                fill_round_rect(surf, vx, y, sp_w, sp_h, sp_rad, pill_bg);
                stroke_round_rect(surf, vx, y, sp_w, sp_h, sp_rad, b1, pill_bdr);
                fill_circle(surf, vx as f32 + s(9, scale) as f32 + dot_r, y as f32 + sp_h as f32 * 0.5, dot_r, dot_col);
                let sp_base = text.optical_baseline_y(y, sp_h, 11.5, scale, FontRole::UiBold);
                draw_ellipsized(
                    surf,
                    text,
                    vx + s(9, scale) + (dot_r * 2.0).round() as i32 + s(6, scale),
                    sp_base,
                    (sp_w - s(24, scale)).max(8),
                    st_word,
                    11.5,
                    scale,
                    FontRole::UiBold,
                    dot_col,
                );
                y += sp_h + s(8, scale);

                // Start / Stop / Pause / Resume row
                let gap = s(8, scale);
                let bw = (iw - gap * 3) / 4;
                let bh = s(28, scale);
                let labels = [
                    ("start", i18n::tr("Start"), BtnTone::Emerald),
                    ("stop", i18n::tr("Stop"), BtnTone::Crimson),
                    ("pause", i18n::tr("Pause"), BtnTone::Neutral),
                    ("resume", i18n::tr("Resume"), BtnTone::Neutral),
                ];
                for (i, &(key, lbl, tone)) in labels.iter().enumerate() {
                    let br = Rect::new(ix + i as i32 * (bw + gap), y, bw, bh);
                    r_svc_btns[i] = (key.to_string(), br);
                    let en = al[key].0;
                    draw_pill_button(surf, text, br, lbl, pal, scale, en, en && br.contains(mx, my), tone);
                }

                // Dropdown overlay if open
                if startup_open {
                    let choices = svc.startup_choices();
                    let ih = s(26, scale);
                    let pop_h = STARTUP_ITEMS.len() as i32 * ih + s(6, scale);
                    let pop_y = cb.y + cb.h + s(2, scale);
                    fill_round_rect(surf, cb.x, pop_y, cb.w, pop_h, inp_rad, pal.card_elevated);
                    stroke_round_rect(surf, cb.x, pop_y, cb.w, pop_h, inp_rad, b1, pal.accent);
                    for (i, &item) in STARTUP_ITEMS.iter().enumerate() {
                        let ir = Rect::new(cb.x + s(3, scale), pop_y + s(3, scale) + i as i32 * ih, cb.w - s(6, scale), ih);
                        r_startup_items.push(ir);
                        let ok = choices[item].0;
                        let hov = ok && ir.contains(mx, my);
                        if hov {
                            fill_round_rect(surf, ir.x, ir.y, ir.w, ir.h, pal.rad(5, ir.w, ir.h, scale), pal.accent);
                        }
                        let fg = if !ok {
                            pal.text_muted
                        } else if hov {
                            pal.on_accent
                        } else {
                            pal.text
                        };
                        let item_tr = tr_text(item);
                        draw_ellipsized(surf, text, ir.x + s(8, scale), ir.y + s(17, scale), ir.w - s(16, scale), &item_tr, 12.0, scale, FontRole::UiRegular, fg);
                    }
                }
            }
            1 => {
                // ---------------- LOG ON ----------------
                let mut y = pane_y + s(18, scale);
                surf.draw_text(text, ix, y + s(12, scale), ix + iw, i18n::tr("Log on as:"), 12.0, scale, FontRole::UiBold, pal.text);
                y += s(26, scale);

                let is_local_sys = svc.scope == Scope::System && !svc.dynamic_user && svc.logon() == "Local System";
                let draw_radio = |surf: &mut ShmSurface, rx: i32, ry: i32, checked: bool| {
                    let rad = (6.5 * scale).max(5.0);
                    let cx = rx as f32 + rad;
                    let cy = ry as f32 + rad;
                    fill_circle(surf, cx, cy, rad, pal.input_bg);
                    if checked {
                        fill_circle(surf, cx, cy, rad * 0.55, pal.accent);
                    }
                };
                draw_radio(surf, ix, y + s(1, scale), is_local_sys);
                surf.draw_text(text, ix + s(22, scale), y + s(12, scale), ix + iw, i18n::tr("Local System account"), 12.0, scale, FontRole::UiRegular, pal.text_secondary);
                y += s(28, scale);

                draw_radio(surf, ix, y + s(6, scale), !is_local_sys);
                let this_acct_lbl = i18n::tr("This account:");
                let acct_field_x = (ix + s(22, scale) + text.measure_width(this_acct_lbl, 12.0, scale, FontRole::UiRegular) + s(10, scale)).max(vx);
                let acct_field_w = (ix + iw - acct_field_x).max(s(80, scale));
                surf.draw_text(text, ix + s(22, scale), y + s(17, scale), acct_field_x - s(4, scale), this_acct_lbl, 12.0, scale, FontRole::UiRegular, pal.text_secondary);
                fill_round_rect(surf, acct_field_x, y, acct_field_w, fh, inp_rad, pal.input_bg);
                stroke_round_rect(surf, acct_field_x, y, acct_field_w, fh, inp_rad, b1, pal.hairline);
                let acct = if svc.scope == Scope::User {
                    current_username()
                } else if svc.dynamic_user {
                    if svc.user.is_empty() {
                        i18n::tr("(made for each run)").into()
                    } else {
                        svc.user.clone()
                    }
                } else if is_local_sys {
                    String::new()
                } else {
                    svc.user.clone()
                };
                draw_ellipsized(surf, text, acct_field_x + s(8, scale), y + s(17, scale), acct_field_w - s(16, scale), &acct, 12.0, scale, FontRole::Mono, pal.text);
                y += fh + s(18, scale);

                surf.draw_text(text, ix, y + s(12, scale), vx - s(4, scale), i18n::tr("Group:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                let grp = if svc.group.is_empty() { "-" } else { &svc.group };
                surf.draw_text(text, vx, y + s(12, scale), ix + iw, grp, 12.0, scale, FontRole::Mono, pal.text);
                y += s(24, scale);

                surf.draw_text(text, ix, y + s(12, scale), vx - s(4, scale), i18n::tr("Other groups:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                let others = if svc.supplementary_groups.is_empty() {
                    "-".to_string()
                } else {
                    svc.supplementary_groups.join(", ")
                };
                draw_ellipsized(surf, text, vx, y + s(12, scale), vw, &others, 12.0, scale, FontRole::Mono, pal.text);
                y += s(30, scale);

                let note = i18n::tr(if svc.scope == Scope::User {
                    "A service of your own user manager runs as you (systemctl --user). The account is set in the unit file; this window shows it, it does not change it."
                } else if svc.dynamic_user {
                    "DynamicUser=yes: systemd makes a user of its own for each run of this service and removes it afterwards. The account is set in the unit file; this window shows it, it does not change it."
                } else if is_local_sys {
                    "No User= in the unit file: the service runs as root. The account is set in the unit file; this window shows it, it does not change it."
                } else {
                    "User= in the unit file. The account is set in the unit file; this window shows it, it does not change it."
                });
                for line in wrap_lines(text, note, iw, 11.5, scale, FontRole::UiRegular) {
                    surf.draw_text(text, ix, y + s(12, scale), ix + iw, &line, 11.5, scale, FontRole::UiRegular, pal.text_muted);
                    y += lh;
                }
            }
            2 => {
                // ---------------- RECOVERY (EDITABLE!) ----------------
                let rec_ok = al["recovery"].0;
                let mut y = pane_y + s(16, scale);
                draw_ellipsized(surf, text, ix, y + s(12, scale), iw, i18n::tr("Select the computer's response if this service fails."), 12.0, scale, FontRole::UiRegular, pal.text_secondary);
                y += s(28, scale);

                let r_lbl_max = [
                    "After a failure:",
                    "Restart service after:",
                    "Give up after:",
                    "Restarts so far:",
                    "Last result:",
                ]
                .into_iter()
                .map(|k| text.measure_width(i18n::tr(k), 11.5, scale, FontRole::UiBold))
                .max()
                .unwrap_or(0);
                let r_lbl_w = (r_lbl_max + s(14, scale)).max(s(130, scale)).min(iw / 2);
                let rvx = ix + r_lbl_w;
                let rvw = iw - r_lbl_w;

                // After a failure combo
                surf.draw_text(text, ix, y + s(17, scale), rvx - s(4, scale), i18n::tr("After a failure:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                let cb = Rect::new(rvx, y, rvw, fh);
                *r_restart_combo = cb;
                fill_round_rect(surf, cb.x, cb.y, cb.w, cb.h, inp_rad, pal.input_bg);
                stroke_round_rect(
                    surf,
                    cb.x,
                    cb.y,
                    cb.w,
                    cb.h,
                    inp_rad,
                    if restart_open { s(2, scale).max(2) } else { b1 },
                    if restart_open { pal.accent } else { pal.border_strong },
                );
                draw_ellipsized(
                    surf,
                    text,
                    cb.x + s(8, scale),
                    cb.y + s(17, scale),
                    cb.w - s(26, scale),
                    i18n::tr(RESTART_LABELS[restart_idx].1),
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    if rec_ok { pal.text } else { pal.text_muted },
                );
                let ax = cb.x + cb.w - s(14, scale);
                let ay = cb.y + cb.h / 2 - s(2, scale);
                for row in 0..s(4, scale) {
                    surf.fill_rect(ax + row, ay + row, s(7, scale) - row * 2, 1, if rec_ok { pal.text_secondary } else { pal.text_muted });
                }
                y += fh + s(12, scale);

                // Restart service after:
                let sec_lbl = i18n::tr("seconds");
                surf.draw_text(text, ix, y + s(17, scale), rvx - s(4, scale), i18n::tr("Restart service after:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                let ra_txt = if focus_field == FocusField::RestartAfter {
                    format!("{restart_sec_str}| {sec_lbl}")
                } else {
                    format!("{restart_sec_str} {sec_lbl}")
                };
                let ra_w = (text.measure_width(&ra_txt, 12.0, scale, FontRole::UiRegular) + s(24, scale))
                    .max(s(112, scale))
                    .min(rvw);
                let r_ra = Rect::new(rvx, y, ra_w, fh);
                *r_restart_after = r_ra;
                let ra_foc = focus_field == FocusField::RestartAfter;
                fill_round_rect(surf, r_ra.x, r_ra.y, r_ra.w, r_ra.h, inp_rad, pal.input_bg);
                stroke_round_rect(
                    surf,
                    r_ra.x,
                    r_ra.y,
                    r_ra.w,
                    r_ra.h,
                    inp_rad,
                    if ra_foc { s(2, scale).max(2) } else { b1 },
                    if ra_foc { pal.accent } else { pal.border_strong },
                );
                surf.draw_text(text, r_ra.x + s(8, scale), r_ra.y + s(17, scale), r_ra.x + r_ra.w - s(6, scale), &ra_txt, 12.0, scale, FontRole::UiRegular, if rec_ok { pal.text } else { pal.text_muted });
                y += fh + s(12, scale);

                // Give up after: [burst] starts in [interval]
                surf.draw_text(text, ix, y + s(17, scale), rvx - s(4, scale), i18n::tr("Give up after:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                let b_txt = if focus_field == FocusField::Burst {
                    format!("{burst_str}|")
                } else if burst_str == "0" || burst_str.is_empty() {
                    i18n::tr("no limit").into()
                } else {
                    burst_str.to_string()
                };
                let no_lim_w = text.measure_width(i18n::tr("no limit"), 12.0, scale, FontRole::UiRegular);
                let starts_lbl = i18n::tr("starts in");
                let si_tw = text.measure_width(starts_lbl, 11.5, scale, FontRole::UiRegular);
                let b_w = (no_lim_w + s(18, scale)).max(s(68, scale)).min((rvw / 3).max(s(64, scale)));
                let r_b = Rect::new(rvx, y, b_w, fh);
                *r_burst = r_b;
                let b_foc = focus_field == FocusField::Burst;
                fill_round_rect(surf, r_b.x, r_b.y, r_b.w, r_b.h, inp_rad, pal.input_bg);
                stroke_round_rect(
                    surf,
                    r_b.x,
                    r_b.y,
                    r_b.w,
                    r_b.h,
                    inp_rad,
                    if b_foc { s(2, scale).max(2) } else { b1 },
                    if b_foc { pal.accent } else { pal.border_strong },
                );
                draw_ellipsized(surf, text, r_b.x + s(8, scale), r_b.y + s(17, scale), r_b.w - s(14, scale), &b_txt, 12.0, scale, FontRole::UiRegular, if rec_ok { pal.text } else { pal.text_muted });

                let si_x = r_b.x + r_b.w + s(8, scale);
                let iv_min_w = s(86, scale);
                let si_w = si_tw.min((ix + iw - si_x - iv_min_w - s(8, scale)).max(s(36, scale)));
                draw_ellipsized(surf, text, si_x, y + s(17, scale), si_w, starts_lbl, 11.5, scale, FontRole::UiRegular, pal.text_secondary);

                let iv_x = si_x + si_w + s(8, scale);
                let iv_w = (ix + iw - iv_x).max(s(64, scale));
                let r_iv = Rect::new(iv_x, y, iv_w, fh);
                *r_interval = r_iv;
                let iv_foc = focus_field == FocusField::Interval;
                fill_round_rect(surf, r_iv.x, r_iv.y, r_iv.w, r_iv.h, inp_rad, pal.input_bg);
                stroke_round_rect(
                    surf,
                    r_iv.x,
                    r_iv.y,
                    r_iv.w,
                    r_iv.h,
                    inp_rad,
                    if iv_foc { s(2, scale).max(2) } else { b1 },
                    if iv_foc { pal.accent } else { pal.border_strong },
                );
                let iv_txt = if iv_foc {
                    format!("{interval_sec_str}| {sec_lbl}")
                } else {
                    format!("{interval_sec_str} {sec_lbl}")
                };
                draw_ellipsized(surf, text, r_iv.x + s(8, scale), r_iv.y + s(17, scale), r_iv.w - s(14, scale), &iv_txt, 12.0, scale, FontRole::UiRegular, if rec_ok { pal.text } else { pal.text_muted });
                y += fh + s(16, scale);

                // Restarts so far / Last result
                surf.draw_text(text, ix, y + s(12, scale), rvx - s(4, scale), i18n::tr("Restarts so far:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                surf.draw_text(text, rvx, y + s(12, scale), ix + iw, &svc.n_restarts.to_string(), 12.0, scale, FontRole::Mono, pal.text);
                y += s(22, scale);

                surf.draw_text(text, ix, y + s(12, scale), rvx - s(4, scale), i18n::tr("Last result:"), 11.5, scale, FontRole::UiBold, pal.text_secondary);
                let mut res_s = if svc.result.is_empty() { "-".to_string() } else { svc.result.clone() };
                if svc.exec_main_status != 0 {
                    res_s.push_str(&format!(" ({}: {})", i18n::tr("Exit"), svc.exec_main_status));
                }
                surf.draw_text(text, rvx, y + s(12, scale), ix + iw, &res_s, 12.0, scale, FontRole::Mono, pal.text);
                y += s(26, scale);

                // Drop-in note
                let dp = tilde_home(&dropin_path(svc));
                let mut note = if rec_ok {
                    if i18n::current_locale() == "en" {
                        format!("Apply writes these settings to {dp} (a drop-in: the unit file itself is not changed) and reloads systemd.")
                    } else {
                        format!("{dp} ({})", i18n::tr("Apply"))
                    }
                } else {
                    tr_text(&al["recovery"].1).into_owned()
                };
                if rec_ok && svc.scope == Scope::System {
                    note.push_str(i18n::tr(" systemd asks for your password (polkit)."));
                }
                if rec_ok && rec_orig.ours {
                    note.push_str(i18n::tr(" The settings shown come from that file now."));
                }
                for line in wrap_lines(text, &note, iw, 11.0, scale, FontRole::UiRegular).iter().take(6) {
                    surf.draw_text(text, ix, y + s(12, scale), ix + iw, line, 11.0, scale, FontRole::UiRegular, pal.text_muted);
                    y += s(15, scale);
                }
                y += s(12, scale);

                // "Use the unit file's settings" button
                let ub_lbl = i18n::tr("Use the unit file's settings");
                let ub_w = (text.measure_width(ub_lbl, 11.5, scale, FontRole::UiBold) + s(28, scale))
                    .max(s(195, scale))
                    .min(iw);
                let ub = Rect::new(ix, y, ub_w, s(28, scale));
                *r_unitfile_btn = ub;
                let ub_en = rec_ok && rec_orig.ours;
                draw_pill_button(surf, text, ub, ub_lbl, pal, scale, ub_en, ub_en && ub.contains(mx, my), BtnTone::Neutral);

                // Restart policy dropdown overlay
                if restart_open {
                    let ih = s(24, scale);
                    let pop_h = RESTART_LABELS.len() as i32 * ih + s(6, scale);
                    let pop_y = cb.y + cb.h + s(2, scale);
                    fill_round_rect(surf, cb.x, pop_y, cb.w, pop_h, inp_rad, pal.card_elevated);
                    stroke_round_rect(surf, cb.x, pop_y, cb.w, pop_h, inp_rad, b1, pal.accent);
                    for (i, &(_, lbl)) in RESTART_LABELS.iter().enumerate() {
                        let ir = Rect::new(cb.x + s(3, scale), pop_y + s(3, scale) + i as i32 * ih, cb.w - s(6, scale), ih);
                        r_restart_items.push(ir);
                        let hov = ir.contains(mx, my);
                        if hov {
                            fill_round_rect(surf, ir.x, ir.y, ir.w, ir.h, pal.rad(5, ir.w, ir.h, scale), pal.accent);
                        }
                        draw_ellipsized(
                            surf,
                            text,
                            ir.x + s(7, scale),
                            ir.y + s(16, scale),
                            ir.w - s(14, scale),
                            i18n::tr(lbl),
                            11.0,
                            scale,
                            FontRole::UiRegular,
                            if hov { pal.on_accent } else { pal.text },
                        );
                    }
                }
            }
            _ => {
                // ---------------- DEPENDENCIES ----------------
                let mut y = pane_y + s(14, scale);
                for line in wrap_lines(
                    text,
                    i18n::tr("Some services depend on other services or units. If a service is stopped or not running properly, dependent services can be affected."),
                    iw,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                )
                .iter()
                .take(3)
                {
                    surf.draw_text(text, ix, y + s(12, scale), ix + iw, line, 11.5, scale, FontRole::UiRegular, pal.text_secondary);
                    y += s(15, scale);
                }
                y += s(8, scale);
                let h1 = if i18n::current_locale() == "en" {
                    format!("{} depends on:", svc.display)
                } else {
                    format!("{}: {}", svc.display, i18n::tr("Dependencies"))
                };
                draw_ellipsized(surf, text, ix, y + s(12, scale), iw, &h1, 11.5, scale, FontRole::UiBold, pal.text);
                y += s(20, scale);

                let tree_h = (pane_y + pane_h - y - s(42, scale)) / 2;
                let r_up = Rect::new(ix, y, iw, tree_h.max(s(86, scale)));
                *r_dep_up_box = r_up;
                fill_round_rect(surf, r_up.x, r_up.y, r_up.w, r_up.h, inp_rad, pal.input_bg);
                stroke_round_rect(surf, r_up.x, r_up.y, r_up.w, r_up.h, inp_rad, b1, pal.hairline);

                let rows_up = build_dep_rows(svc, DEP_UP, expanded_up);
                let rh = s(22, scale);
                let sb_w = s(8, scale);
                let min_hit_w = (14.0 * scale).round() as i32;
                let vis_up = ((r_up.h - s(6, scale)) / rh).max(1);
                let max_up = (rows_up.len() as i32 - vis_up).max(0);
                *scroll_up = (*scroll_up).clamp(0, max_up);
                let up_content_w = if max_up > 0 {
                    r_up.w - b1 * 2 - sb_w - s(4, scale)
                } else {
                    r_up.w - b1 * 2
                };
                let mut ry = r_up.y + s(4, scale) - *scroll_up * rh;
                for row in &rows_up {
                    if ry + rh > r_up.y && ry < r_up.y + r_up.h - s(2, scale) {
                        let rr = Rect::new(r_up.x + b1, ry, up_content_w, rh);
                        if row.is_group {
                            dep_up_rows.push((rr, row.group_key.clone()));
                            let tri = if row.expanded { "▾" } else { "▸" };
                            surf.draw_text(text, rr.x + s(8, scale), rr.y + s(15, scale), rr.x + s(22, scale), tri, 11.0, scale, FontRole::UiRegular, pal.text_muted);
                            draw_ellipsized(surf, text, rr.x + s(22, scale), rr.y + s(15, scale), rr.w - s(28, scale), &row.label, 11.5, scale, FontRole::UiBold, pal.text);
                        } else if row.group_key.is_empty() {
                            surf.draw_text(text, rr.x + s(10, scale), rr.y + s(15, scale), rr.x + rr.w - s(6, scale), &row.label, 11.5, scale, FontRole::UiRegular, pal.text_muted);
                        } else {
                            icons.draw(surf, Glyph::Service, rr.x + s(24, scale), rr.y + s(3, scale), s(15, scale), pal, true);
                            draw_ellipsized(surf, text, rr.x + s(44, scale), rr.y + s(15, scale), rr.w - s(50, scale), &row.label, 11.5, scale, FontRole::UiRegular, pal.text_secondary);
                        }
                    }
                    ry += rh;
                }
                *sb_dep_up = VScrollbar::from_counts(
                    r_up.x + r_up.w - sb_w - s(2, scale),
                    r_up.y + s(3, scale),
                    sb_w,
                    (r_up.h - s(6, scale)).max(1),
                    vis_up,
                    rows_up.len() as i32,
                    *scroll_up,
                    s(20, scale),
                    min_hit_w,
                );
                if let Some(sb) = *sb_dep_up {
                    fill_round_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.pill_rad(sb.track_w, sb.track_h, scale), pal.scroll_track);
                    let active = matches!(dep_drag, Some((true, _))) || sb.hit_track(mx, my);
                    let col = if active { pal.scroll_thumb_hover } else { pal.scroll_thumb };
                    let tw = (sb.track_w - s(2, scale)).max(3);
                    fill_round_rect(surf, sb.track_x + (sb.track_w - tw) / 2, sb.thumb_y, tw, sb.thumb_h, pal.pill_rad(tw, sb.thumb_h, scale), col);
                }
                y = r_up.y + r_up.h + s(12, scale);

                let h2 = if i18n::current_locale() == "en" {
                    format!("Dependent on {}:", svc.display)
                } else {
                    format!("{} ({})", i18n::tr("Dependencies"), svc.display)
                };
                draw_ellipsized(surf, text, ix, y + s(12, scale), iw, &h2, 11.5, scale, FontRole::UiBold, pal.text);
                y += s(20, scale);

                let r_dn = Rect::new(ix, y, iw, (pane_y + pane_h - y - s(10, scale)).max(s(86, scale)));
                *r_dep_down_box = r_dn;
                fill_round_rect(surf, r_dn.x, r_dn.y, r_dn.w, r_dn.h, inp_rad, pal.input_bg);
                stroke_round_rect(surf, r_dn.x, r_dn.y, r_dn.w, r_dn.h, inp_rad, b1, pal.hairline);

                let rows_dn = build_dep_rows(svc, DEP_DOWN, expanded_down);
                let vis_dn = ((r_dn.h - s(6, scale)) / rh).max(1);
                let max_dn = (rows_dn.len() as i32 - vis_dn).max(0);
                *scroll_down = (*scroll_down).clamp(0, max_dn);
                let dn_content_w = if max_dn > 0 {
                    r_dn.w - b1 * 2 - sb_w - s(4, scale)
                } else {
                    r_dn.w - b1 * 2
                };
                let mut ry2 = r_dn.y + s(4, scale) - *scroll_down * rh;
                for row in &rows_dn {
                    if ry2 + rh > r_dn.y && ry2 < r_dn.y + r_dn.h - s(2, scale) {
                        let rr = Rect::new(r_dn.x + b1, ry2, dn_content_w, rh);
                        if row.is_group {
                            dep_down_rows.push((rr, row.group_key.clone()));
                            let tri = if row.expanded { "▾" } else { "▸" };
                            surf.draw_text(text, rr.x + s(8, scale), rr.y + s(15, scale), rr.x + s(22, scale), tri, 11.0, scale, FontRole::UiRegular, pal.text_muted);
                            draw_ellipsized(surf, text, rr.x + s(22, scale), rr.y + s(15, scale), rr.w - s(28, scale), &row.label, 11.5, scale, FontRole::UiBold, pal.text);
                        } else if row.group_key.is_empty() {
                            surf.draw_text(text, rr.x + s(10, scale), rr.y + s(15, scale), rr.x + rr.w - s(6, scale), &row.label, 11.5, scale, FontRole::UiRegular, pal.text_muted);
                        } else {
                            icons.draw(surf, Glyph::Service, rr.x + s(24, scale), rr.y + s(3, scale), s(15, scale), pal, true);
                            draw_ellipsized(surf, text, rr.x + s(44, scale), rr.y + s(15, scale), rr.w - s(50, scale), &row.label, 11.5, scale, FontRole::UiRegular, pal.text_secondary);
                        }
                    }
                    ry2 += rh;
                }
                *sb_dep_down = VScrollbar::from_counts(
                    r_dn.x + r_dn.w - sb_w - s(2, scale),
                    r_dn.y + s(3, scale),
                    sb_w,
                    (r_dn.h - s(6, scale)).max(1),
                    vis_dn,
                    rows_dn.len() as i32,
                    *scroll_down,
                    s(20, scale),
                    min_hit_w,
                );
                if let Some(sb) = *sb_dep_down {
                    fill_round_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.pill_rad(sb.track_w, sb.track_h, scale), pal.scroll_track);
                    let active = matches!(dep_drag, Some((false, _))) || sb.hit_track(mx, my);
                    let col = if active { pal.scroll_thumb_hover } else { pal.scroll_thumb };
                    let tw = (sb.track_w - s(2, scale)).max(3);
                    fill_round_rect(surf, sb.track_x + (sb.track_w - tw) / 2, sb.thumb_y, tw, sb.thumb_h, pal.pill_rad(tw, sb.thumb_h, scale), col);
                }
            }
        }

        // Bottom chrome strip
        let sy = dlg_h as i32 - strip_h;
        surf.fill_rect(0, sy, dlg_w as i32, strip_h, pal.chrome);
        surf.fill_rect(0, sy, dlg_w as i32, b1, pal.hairline);

        let dirty = is_dirty(
            svc,
            startup_idx,
            restart_idx,
            restart_sec_str,
            burst_str,
            interval_sec_str,
            rec_orig,
        );
        draw_pill_button(surf, text, r_ok, ok_lbl, pal, scale, true, r_ok.contains(mx, my), BtnTone::Primary);
        draw_pill_button(surf, text, r_cancel, cancel_lbl, pal, scale, true, r_cancel.contains(mx, my), BtnTone::Neutral);
        draw_pill_button(surf, text, r_apply, apply_lbl, pal, scale, dirty, dirty && r_apply.contains(mx, my), BtnTone::Neutral);

        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };

    macro_rules! redraw {
        () => {
            render(
                &mut surf,
                text,
                icons,
                &svc,
                active_tab,
                startup_idx,
                startup_open,
                restart_idx,
                restart_open,
                &restart_sec_str,
                &burst_str,
                &interval_sec_str,
                focus_field,
                &rec_orig,
                &expanded_up,
                &expanded_down,
                &mut scroll_up,
                &mut scroll_down,
                dep_drag,
                mouse_x,
                mouse_y,
                &mut r_startup_combo,
                &mut r_startup_items,
                &mut r_svc_btns,
                &mut r_restart_combo,
                &mut r_restart_items,
                &mut r_restart_after,
                &mut r_burst,
                &mut r_interval,
                &mut r_unitfile_btn,
                &mut r_dep_up_box,
                &mut r_dep_down_box,
                &mut dep_up_rows,
                &mut dep_down_rows,
                &mut sb_dep_up,
                &mut sb_dep_down,
            );
        };
    }

    redraw!();
    let _ = conn.map_window(win);
    let _ = conn.set_input_focus(InputFocus::PARENT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    redraw!();

    let apply_changes = |on_action: &mut FAction,
                         text: &mut TextEngine,
                         icons: &mut IconCache,
                         on_host_expose: &mut dyn FnMut(),
                         svc: &mut Service,
                         rec_orig: &mut RecoveryConfig,
                         startup_idx: &mut usize,
                         restart_idx: &mut usize,
                         restart_sec_str: &mut String,
                         burst_str: &mut String,
                         interval_sec_str: &mut String| {
        let chosen_st = STARTUP_ITEMS[*startup_idx];
        if chosen_st != svc.startup_base() && svc.allowed()["startup"].0 {
            if let Some(updated) = on_action(
                svc,
                PropsAction::ApplyStartup(chosen_st.to_string()),
                text,
                icons,
                on_host_expose,
            ) {
                *svc = updated;
            }
        }
        let cur_rec = parse_rec(
            *restart_idx,
            restart_sec_str,
            burst_str,
            interval_sec_str,
            rec_orig.ours,
        );
        let rec_changed = svc.allowed()["recovery"].0
            && (cur_rec.restart != rec_orig.restart
                || (cur_rec.restart_sec.round() as u32) != (rec_orig.restart_sec.round() as u32)
                || cur_rec.burst != rec_orig.burst
                || (cur_rec.interval_sec.round() as u32) != (rec_orig.interval_sec.round() as u32));
        if rec_changed {
            if let Some(updated) = on_action(
                svc,
                PropsAction::ApplyRecovery(cur_rec),
                text,
                icons,
                on_host_expose,
            ) {
                *svc = updated;
            }
        }
        *startup_idx = STARTUP_ITEMS
            .iter()
            .position(|&x| x == svc.startup_base())
            .unwrap_or(2);
        *rec_orig = svc.recovery();
        *restart_idx = RESTART_LABELS
            .iter()
            .position(|(k, _)| *k == rec_orig.restart)
            .unwrap_or(0);
        *restart_sec_str = format!("{}", rec_orig.restart_sec.round() as u32);
        *burst_str = format!("{}", rec_orig.burst);
        *interval_sec_str = format!("{}", rec_orig.interval_sec.round() as u32);
    };

    let mut x_lost = false;
    'props: loop {
        let mut dirty_paint = false;
        while let Some(ev) = crate::next_x_event(conn, &mut x_lost) {
            match ev {
                Event::Expose(e) if e.window == win => {
                    if e.count == 0 {
                        dirty_paint = true;
                    }
                }
                Event::Expose(e) if e.window == parent => {
                    if e.count == 0 {
                        on_host_expose();
                    }
                }
                Event::ClientMessage(cm) if cm.window == win && cm.type_ == wm_protocols => {
                    if cm.data.as_data32()[0] == wm_delete {
                        break 'props;
                    }
                }
                Event::MotionNotify(m) if m.event == win => {
                    mouse_x = m.event_x as i32;
                    mouse_y = m.event_y as i32;
                    if let Some((is_up, grab_off)) = dep_drag {
                        if is_up {
                            if let Some(sb) = sb_dep_up {
                                scroll_up = sb.drag_scroll(mouse_y, grab_off);
                            }
                        } else if let Some(sb) = sb_dep_down {
                            scroll_down = sb.drag_scroll(mouse_y, grab_off);
                        }
                    }
                    dirty_paint = true;
                }
                Event::ButtonRelease(b) if b.event == win && b.detail == 1 => {
                    if dep_drag.take().is_some() {
                        dirty_paint = true;
                    }
                }
                Event::LeaveNotify(l) if l.event == win => {
                    mouse_x = -1;
                    mouse_y = -1;
                    dirty_paint = true;
                }
                Event::ButtonPress(b) if b.event == win => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    if let Some(dir) = WheelCoalescer::dir_from_button(b.detail) {
                        let step = if dir > 0 { -1 } else { 1 };
                        if active_tab == 3 {
                            if r_dep_up_box.contains(x, y) {
                                let max_up = sb_dep_up.map_or(0, |sb| sb.max_scroll);
                                scroll_up = (scroll_up + step).clamp(0, max_up);
                                dirty_paint = true;
                            } else if r_dep_down_box.contains(x, y) {
                                let max_dn = sb_dep_down.map_or(0, |sb| sb.max_scroll);
                                scroll_down = (scroll_down + step).clamp(0, max_dn);
                                dirty_paint = true;
                            }
                        } else if active_tab == 2
                            && svc.allowed()["recovery"].0
                            && wheel.accept(dir, b.time)
                        {
                            // Number boxes: one step per physical notch
                            let delta = if dir > 0 { 1i32 } else { -1i32 };
                            if r_restart_after.contains(x, y) {
                                let v = (restart_sec_str.parse::<i32>().unwrap_or(0) + delta)
                                    .clamp(0, 86400);
                                restart_sec_str = v.to_string();
                                dirty_paint = true;
                            } else if r_burst.contains(x, y) {
                                let v = (burst_str.parse::<i32>().unwrap_or(0) + delta)
                                    .clamp(0, 1000);
                                burst_str = v.to_string();
                                dirty_paint = true;
                            } else if r_interval.contains(x, y) {
                                let v = (interval_sec_str.parse::<i32>().unwrap_or(0) + delta)
                                    .clamp(0, 86400);
                                interval_sec_str = v.to_string();
                                dirty_paint = true;
                            }
                        }
                        continue;
                    }
                    if b.detail != 1 {
                        continue;
                    }

                    if startup_open {
                        let choices = svc.startup_choices();
                        for (i, r) in r_startup_items.iter().enumerate() {
                            if r.contains(x, y) && choices[STARTUP_ITEMS[i]].0 {
                                startup_idx = i;
                                break;
                            }
                        }
                        startup_open = false;
                        dirty_paint = true;
                        continue;
                    }
                    if restart_open {
                        for (i, r) in r_restart_items.iter().enumerate() {
                            if r.contains(x, y) {
                                restart_idx = i;
                                break;
                            }
                        }
                        restart_open = false;
                        dirty_paint = true;
                        continue;
                    }

                    if r_cancel.contains(x, y) {
                        break 'props;
                    }
                    if r_ok.contains(x, y) {
                        apply_changes(
                            &mut on_action,
                            text,
                            icons,
                            on_host_expose,
                            &mut svc,
                            &mut rec_orig,
                            &mut startup_idx,
                            &mut restart_idx,
                            &mut restart_sec_str,
                            &mut burst_str,
                            &mut interval_sec_str,
                        );
                        break 'props;
                    }
                    if r_apply.contains(x, y)
                        && is_dirty(
                            &svc,
                            startup_idx,
                            restart_idx,
                            &restart_sec_str,
                            &burst_str,
                            &interval_sec_str,
                            &rec_orig,
                        )
                    {
                        apply_changes(
                            &mut on_action,
                            text,
                            icons,
                            on_host_expose,
                            &mut svc,
                            &mut rec_orig,
                            &mut startup_idx,
                            &mut restart_idx,
                            &mut restart_sec_str,
                            &mut burst_str,
                            &mut interval_sec_str,
                        );
                        dirty_paint = true;
                        continue;
                    }

                    if let Some(ti) = tab_rects.iter().position(|r| r.contains(x, y)) {
                        active_tab = ti;
                        focus_field = FocusField::None;
                        dirty_paint = true;
                        continue;
                    }

                    focus_field = FocusField::None;
                    match active_tab {
                        0 => {
                            if r_startup_combo.contains(x, y) && svc.allowed()["startup"].0 {
                                startup_open = true;
                                dirty_paint = true;
                            } else {
                                let al = svc.allowed();
                                for (k, r) in &r_svc_btns {
                                    if r.contains(x, y) && al[k.as_str()].0 {
                                        if let Some(updated) = on_action(
                                            &svc,
                                            PropsAction::ServiceOp(k.clone()),
                                            text,
                                            icons,
                                            on_host_expose,
                                        ) {
                                            svc = updated;
                                        }
                                        dirty_paint = true;
                                        break;
                                    }
                                }
                            }
                        }
                        2 => {
                            let rec_ok = svc.allowed()["recovery"].0;
                            if rec_ok && r_restart_combo.contains(x, y) {
                                restart_open = true;
                                dirty_paint = true;
                            } else if rec_ok && r_restart_after.contains(x, y) {
                                focus_field = FocusField::RestartAfter;
                                dirty_paint = true;
                            } else if rec_ok && r_burst.contains(x, y) {
                                focus_field = FocusField::Burst;
                                dirty_paint = true;
                            } else if rec_ok && r_interval.contains(x, y) {
                                focus_field = FocusField::Interval;
                                dirty_paint = true;
                            } else if rec_ok && rec_orig.ours && r_unitfile_btn.contains(x, y) {
                                if let Some(updated) = on_action(
                                    &svc,
                                    PropsAction::RemoveRecovery,
                                    text,
                                    icons,
                                    on_host_expose,
                                ) {
                                    svc = updated;
                                    rec_orig = svc.recovery();
                                    restart_idx = RESTART_LABELS
                                        .iter()
                                        .position(|(k, _)| *k == rec_orig.restart)
                                        .unwrap_or(0);
                                    restart_sec_str =
                                        format!("{}", rec_orig.restart_sec.round() as u32);
                                    burst_str = format!("{}", rec_orig.burst);
                                    interval_sec_str =
                                        format!("{}", rec_orig.interval_sec.round() as u32);
                                }
                                dirty_paint = true;
                            }
                        }
                        3 => {
                            if let Some(sb) = sb_dep_up {
                                if let Some((grab_off, jumped)) = sb.on_press(x, y) {
                                    if let Some(ns) = jumped {
                                        scroll_up = ns;
                                    }
                                    dep_drag = Some((true, grab_off));
                                    dirty_paint = true;
                                    continue;
                                }
                            }
                            if let Some(sb) = sb_dep_down {
                                if let Some((grab_off, jumped)) = sb.on_press(x, y) {
                                    if let Some(ns) = jumped {
                                        scroll_down = ns;
                                    }
                                    dep_drag = Some((false, grab_off));
                                    dirty_paint = true;
                                    continue;
                                }
                            }
                            for (r, gk) in &dep_up_rows {
                                if r.contains(x, y) {
                                    if !expanded_up.remove(gk) {
                                        expanded_up.insert(gk.clone());
                                    }
                                    dirty_paint = true;
                                    break;
                                }
                            }
                            for (r, gk) in &dep_down_rows {
                                if r.contains(x, y) {
                                    if !expanded_down.remove(gk) {
                                        expanded_down.insert(gk.clone());
                                    }
                                    dirty_paint = true;
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Event::KeyPress(kp) if kp.event == win => {
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let ks = keys.shifted_keysym(kp.detail, shift);
                    if ks == XK_ESCAPE {
                        if startup_open || restart_open {
                            startup_open = false;
                            restart_open = false;
                            dirty_paint = true;
                        } else {
                            break 'props;
                        }
                    } else if let Some(t) = ctrl_tab_target(active_tab, ks, ctrl, shift) {
                        active_tab = t;
                        focus_field = FocusField::None;
                        dirty_paint = true;
                    } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                        if focus_field != FocusField::None {
                            focus_field = FocusField::None;
                            dirty_paint = true;
                        } else {
                            apply_changes(
                                &mut on_action,
                                text,
                                icons,
                                on_host_expose,
                                &mut svc,
                                &mut rec_orig,
                                &mut startup_idx,
                                &mut restart_idx,
                                &mut restart_sec_str,
                                &mut burst_str,
                                &mut interval_sec_str,
                            );
                            break 'props;
                        }
                    } else if focus_field != FocusField::None {
                        let (buf, max_v) = match focus_field {
                            FocusField::RestartAfter => (&mut restart_sec_str, 86400u32),
                            FocusField::Burst => (&mut burst_str, 1000u32),
                            FocusField::Interval => (&mut interval_sec_str, 86400u32),
                            FocusField::None => unreachable!(),
                        };
                        if ks == XK_BACKSPACE {
                            buf.pop();
                            if buf.is_empty() {
                                buf.push('0');
                            }
                            dirty_paint = true;
                        } else if ks == XK_DELETE {
                            *buf = "0".into();
                            dirty_paint = true;
                        } else if ks == XK_UP {
                            let v = buf.parse::<u32>().unwrap_or(0).saturating_add(1).min(max_v);
                            *buf = v.to_string();
                            dirty_paint = true;
                        } else if ks == XK_DOWN {
                            let v = buf.parse::<u32>().unwrap_or(0).saturating_sub(1);
                            *buf = v.to_string();
                            dirty_paint = true;
                        } else if let Some(ch) = keysym_to_ascii_char(ks) {
                            if ch.is_ascii_digit() {
                                if buf == "0" {
                                    buf.clear();
                                }
                                buf.push(ch);
                                if let Ok(v) = buf.parse::<u32>() {
                                    if v > max_v {
                                        *buf = max_v.to_string();
                                    }
                                }
                                dirty_paint = true;
                            }
                        }
                    } else if ks == XK_SPACE && active_tab == 0 && svc.allowed()["startup"].0 {
                        startup_open = !startup_open;
                        dirty_paint = true;
                    }
                }
                _ => {}
            }
        }
        if dirty_paint {
            redraw!();
        }
        if !wait_dialog_input(conn, x_lost) {
            break 'props;
        }
    }

    surf.release(conn);
    let _ = conn.destroy_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.flush();
    on_host_expose();
    shm_surface::trim_heap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde_home_only_shortens_paths_inside_home() {
        let home = std::env::var("HOME").unwrap_or_default();
        if home.len() > 1 {
            let p = format!("{}/.config/systemd/user/a.service.d/90.conf", home.trim_end_matches('/'));
            assert_eq!(tilde_home(&p), "~/.config/systemd/user/a.service.d/90.conf");
            // A sibling folder that merely shares the prefix is left alone.
            let sib = format!("{}x/file", home.trim_end_matches('/'));
            assert_eq!(tilde_home(&sib), sib);
        }
        assert_eq!(
            tilde_home("/etc/systemd/system/a.service.d/90.conf"),
            "/etc/systemd/system/a.service.d/90.conf"
        );
    }

    #[test]
    fn ctrl_shift_tab_cycles_backwards_even_as_iso_left_tab() {
        assert_eq!(ctrl_tab_target(0, XK_TAB, true, false), Some(1));
        assert_eq!(ctrl_tab_target(3, XK_TAB, true, false), Some(0));
        // Shift+Tab arrives as ISO_Left_Tab on most keymaps.
        assert_eq!(ctrl_tab_target(0, XK_ISO_LEFT_TAB, true, true), Some(3));
        assert_eq!(ctrl_tab_target(2, XK_ISO_LEFT_TAB, true, true), Some(1));
        assert_eq!(ctrl_tab_target(0, XK_TAB, true, true), Some(3));
        assert_eq!(ctrl_tab_target(0, XK_TAB, false, false), None);
        assert_eq!(ctrl_tab_target(0, XK_ISO_LEFT_TAB, false, true), None);
        assert_eq!(ctrl_tab_target(0, XK_RETURN, true, false), None);
    }
}
