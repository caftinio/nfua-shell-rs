//! Native 200% HiDPI modal dialogs for Computer Management:
//! - `Customize View` (`View > Customize...`)
//! - `<name> Properties` for Local Users and Groups (read-only, General / Member Of tabs)
//! - `About Computer Management` (via `nfua_common_rs::dialogs::show_about_dialog` with strict 90° sharp NFUA logo)

use std::time::Duration;

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::modern_ui;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::UiStyle;
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::draw_modern;
use crate::icons::MmcIcons;
use crate::snapins;
use crate::theme_mmc::MmcPalette;
use crate::users::{Account, Group};

const SETTINGS_ACCOUNTS_NOTE: &str =
    "Use Settings > Accounts to add, remove or change accounts. This list is read-only.";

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

/// One-line About footer; the shared About dialog draws it on a single line, so it must stay
/// short enough for the narrowest dialog (was clipped mid-word at 200 %).
pub const ABOUT_FOOTER: &str = "Changes nothing itself; every hosted tool keeps its own safeguards.";

pub fn show_about_compmgmt(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    on_parent_expose: &mut dyn FnMut(),
) {
    let app_name = i18n::tr(snapins::TITLE);
    let summary = i18n::tr("Unified administration console for system tools, storage, and services.");
    let b0 = i18n::tr(
        "Hosts Task Scheduler, Event Viewer, Device Manager, Disk Management, Services, and Local Users and Groups.",
    );
    let b1 = i18n::tr(
        "Built-in Shared Folders view (Shares, Sessions, Open Files) and Performance summary linking to Task Manager.",
    );
    let b2 = i18n::tr(
        "Relays each hosted tool's menus, toolbar actions, and shortcuts inside the console.",
    );
    let b3 = i18n::tr(
        "Customizable layout (... menu > Customize View...) for Console Tree, Standard Toolbar, Status Bar, and Action Pane.",
    );
    let s0 = i18n::tr("Navigate back");
    let s1 = i18n::tr("Navigate forward");
    let s2 = i18n::tr("Open Properties for selected item");
    let s3 = i18n::tr("Refresh current view");
    let footer = i18n::tr(ABOUT_FOOTER);
    let bullets = [b0, b1, b2, b3];
    let shortcuts = [
        ("Alt+Left", s0),
        ("Alt+Right", s1),
        ("Alt+Enter", s2),
        ("F5", s3),
    ];
    let info = AboutInfo {
        app_name,
        version: env!("CARGO_PKG_VERSION"),
        summary,
        bullets: &bullets,
        shortcuts: &shortcuts,
        footer,
    };
    dialogs::show_about_dialog(
        conn,
        screen_num,
        parent,
        text,
        scale,
        light,
        &info,
        on_parent_expose,
    );
}

#[derive(Debug, Clone, Copy)]
pub struct CustomizeState {
    pub console_tree: bool,
    pub toolbar: bool,
    pub statusbar: bool,
    pub actions_pane: bool,
}

/// Show the `Customize View` modal dialog, calling `on_toggle(key, val)` live on every change.
#[allow(clippy::too_many_arguments)]
pub fn show_customize_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &MmcPalette,
    scale: f32,
    mut state: CustomizeState,
    on_toggle: &mut dyn FnMut(&str, bool, &mut TextEngine),
    on_parent_expose: &mut dyn FnMut(),
) -> CustomizeState {
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let prompt = i18n::tr(
        "Select or clear the check boxes to show or hide items in the console window.",
    );
    let rows: [(&str, &str); 4] = [
        ("console_tree", i18n::tr("Console tree")),
        ("toolbar", i18n::tr("Standard toolbar")),
        ("statusbar", i18n::tr("Status bar")),
        ("actions_pane", i18n::tr("Action pane")),
    ];
    let ok_lbl = i18n::t(MsgKey::Ok);
    let max_cb_w = rows
        .iter()
        .map(|(_, l)| text.measure_width(l, 12.0, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let w = (px(380)
        .max(max_cb_w + px(70))
        .max(px(260))) as u32;
    let prompt_lines = wrapped_line_count(text, prompt, w as i32 - px(28), 12.0, scale, FontRole::UiRegular);
    let extra_prompt_h = (prompt_lines - 2).max(0) * ((12.0 * 1.35 * scale).round() as i32);
    let h = (px(220) + extra_prompt_h).max(170) as u32;
    let (cx, cy) = center_over_parent(conn, screen_num, parent, w, h);

    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        cx,
        cy,
        w,
        h,
        w,
        h,
        Some((w, h)),
        EventMask::EXPOSURE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::KEY_PRESS
            | EventMask::STRUCTURE_NOTIFY,
    ) else {
        return state;
    };

    let dlg_title = i18n::tr("Customize View");
    window_geom::set_window_title(conn, win.window, dlg_title);
    window_geom::set_wm_class(conn, win.window, "nfua-compmgmt", "nfua-compmgmt");
    set_transient_for(conn, win.window, parent);

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut focus_idx: usize = 0; // 0..4 checkboxes, 4 = OK button
    let mut hover_idx: Option<usize> = None;

    let ok_btn_w = (text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold) + px(28)).max(px(78));
    let prompt_y_end = px(14) + prompt_lines * ((12.0 * 1.35 * scale).round() as i32) + px(4);
    let layout = |w: i32, h: i32| -> ([Rect; 4], Rect) {
        let pad = px(14);
        let mut cbs = [Rect::default(); 4];
        let mut y = prompt_y_end;
        for cb in &mut cbs {
            *cb = Rect::new(pad, y, w - 2 * pad, px(24));
            y += px(26);
        }
        let ok_w = ok_btn_w;
        let ok_h = px(26);
        let ok_rect = Rect::new(w - pad - ok_w, h - px(12) - ok_h, ok_w, ok_h);
        (cbs, ok_rect)
    };

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  st: &CustomizeState,
                  focus: usize,
                  hover: Option<usize>| {
        let iw = surf.width() as i32;
        let ih = surf.height() as i32;
        let (cbs, ok_rect) = layout(iw, ih);
        surf.clear(pal.dialog);

        // Elevated card container
        let pad = px(14);
        let strip_h = px(48);
        let card_m = px(8);
        pal.draw_elevated_card(
            surf,
            card_m,
            card_m,
            iw - card_m * 2,
            (ih - strip_h - card_m * 2).max(px(80)),
            pal.tok.r_card,
            scale,
            pal.card,
            pal.hairline,
        );

        // Bottom strip
        surf.fill_rect(0, ih - strip_h, iw, strip_h, pal.dialog_strip);
        surf.fill_rect(0, ih - strip_h, iw, px(1).max(1), pal.dialog_strip_line);

        draw_wrapped(
            surf,
            text,
            pad,
            pad,
            iw - 2 * pad,
            prompt,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );

        let vals = [st.console_tree, st.toolbar, st.statusbar, st.actions_pane];
        let box_sz = px(14).max(10);
        let chk_r = pal.rad(4, box_sz, box_sz, scale);
        for (i, &(_, label)) in rows.iter().enumerate() {
            let r = cbs[i];
            let bx = r.x;
            let by = r.y + (r.h - box_sz) / 2;
            let is_hov = hover == Some(i);
            let is_foc = focus == i;
            let bg = if vals[i] { pal.accent } else { pal.field };
            let bdr = if vals[i] || is_hov || is_foc {
                pal.accent
            } else {
                pal.field_border
            };
            modern_ui::fill_rounded_rect(surf, bx, by, box_sz, box_sz, chk_r, bg);
            modern_ui::stroke_rounded_rect(surf, bx, by, box_sz, box_sz, chk_r, px(1).max(1), bdr);
            if vals[i] {
                draw_check_glyph(surf, bx, by, box_sz, pal.ink_on(bg));
            }
            let base_y = text.optical_baseline_y(r.y, r.h, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                bx + box_sz + px(8),
                base_y,
                r.x + r.w,
                label,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }

        // OK button
        let ok_bg = if hover == Some(4) {
            pal.accent_hover()
        } else {
            pal.accent
        };
        let ok_r = pal.pill_rad(ok_rect.w, ok_rect.h, scale);
        draw_modern::draw_pill(
            surf,
            ok_rect.x,
            ok_rect.y,
            ok_rect.w,
            ok_rect.h,
            ok_r,
            ok_bg,
            if focus == 4 {
                Some((pal.text, px(2).max(2)))
            } else {
                None
            },
        );
        let tw = text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold);
        let ok_by = text.optical_baseline_y(ok_rect.y, ok_rect.h, 12.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            ok_rect.x + (ok_rect.w - tw) / 2,
            ok_by,
            ok_rect.x + ok_rect.w,
            ok_lbl,
            12.0,
            scale,
            FontRole::UiBold,
            pal.ink_on(ok_bg),
        );
    };

    render(&mut surf, text, &state, focus_idx, hover_idx);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut running = true;
    while running {
        let mut dirty = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == win.window {
                        dirty = true;
                    } else if e.window == parent {
                        on_parent_expose();
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == win.window
                        && cm.data.as_data32()[0] == win.wm_delete_window
                    {
                        running = false;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let (cbs, ok_rect) = layout(surf.width() as i32, surf.height() as i32);
                    let mut nh = None;
                    for (i, r) in cbs.iter().enumerate() {
                        if r.contains(m.event_x as i32, m.event_y as i32) {
                            nh = Some(i);
                            break;
                        }
                    }
                    if nh.is_none() && ok_rect.contains(m.event_x as i32, m.event_y as i32) {
                        nh = Some(4);
                    }
                    if nh != hover_idx {
                        hover_idx = nh;
                        cursors.set(
                            conn,
                            win.window,
                            if hover_idx.is_some() {
                                CursorKind::Pointer
                            } else {
                                CursorKind::Arrow
                            },
                        );
                        dirty = true;
                    }
                }
                Event::ButtonPress(b) if b.event == win.window && b.detail == 1 => {
                    let (cbs, ok_rect) = layout(surf.width() as i32, surf.height() as i32);
                    for (i, r) in cbs.iter().enumerate() {
                        if r.contains(b.event_x as i32, b.event_y as i32) {
                            focus_idx = i;
                            let val = toggle_customize_field(&mut state, i);
                            on_toggle(rows[i].0, val, text);
                            dirty = true;
                            break;
                        }
                    }
                    if ok_rect.contains(b.event_x as i32, b.event_y as i32) {
                        running = false;
                    }
                }
                Event::KeyPress(k) if k.event == win.window => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if ks == XK_ESCAPE || ks == XK_RETURN {
                        running = false;
                    } else if ks == XK_TAB || ks == XK_DOWN {
                        focus_idx = (focus_idx + 1) % 5;
                        dirty = true;
                    } else if ks == XK_UP {
                        focus_idx = (focus_idx + 4) % 5;
                        dirty = true;
                    } else if ks == XK_SPACE && focus_idx < 4 {
                        let val = toggle_customize_field(&mut state, focus_idx);
                        on_toggle(rows[focus_idx].0, val, text);
                        dirty = true;
                    }
                }
                _ => {}
            }
        }
        if !running {
            break;
        }
        if dirty {
            render(&mut surf, text, &state, focus_idx, hover_idx);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        std::thread::sleep(Duration::from_millis(12));
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    on_parent_expose();
    state
}

fn toggle_customize_field(st: &mut CustomizeState, idx: usize) -> bool {
    match idx {
        0 => {
            st.console_tree = !st.console_tree;
            st.console_tree
        }
        1 => {
            st.toolbar = !st.toolbar;
            st.toolbar
        }
        2 => {
            st.statusbar = !st.statusbar;
            st.statusbar
        }
        _ => {
            st.actions_pane = !st.actions_pane;
            st.actions_pane
        }
    }
}

pub enum AccountSubject<'a> {
    User(&'a Account),
    Group(&'a Group),
}

/// Show `<name> Properties` modal dialog for a Local User or Group (read-only).
#[allow(clippy::too_many_arguments)]
pub fn show_account_properties_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut MmcIcons,
    clip: &mut ClipboardManager,
    pal: &MmcPalette,
    scale: f32,
    subject: AccountSubject<'_>,
    settings_page: Option<&str>,
    on_parent_expose: &mut dyn FnMut(),
) {
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let lbl_full = i18n::tr("Full name:");
    let lbl_desc = i18n::tr("Description:");
    let lbl_uid = i18n::tr("User ID:");
    let lbl_pg = i18n::tr("Primary group:");
    let lbl_home = i18n::tr("Home folder:");
    let lbl_shell = i18n::tr("Shell:");
    let lbl_gid = i18n::tr("Group ID:");
    let cb_nologin = i18n::tr("Account can't sign in (no login shell)");
    let cb_admin = i18n::tr("Administrator (member of sudo)");
    let settings_btn_lbl = i18n::tr("Open Settings > Accounts");
    let ok_lbl = i18n::t(MsgKey::Ok);
    let note_txt = i18n::tr(SETTINGS_ACCOUNTS_NOTE);

    let max_field_lbl_w = [
        lbl_full,
        lbl_desc,
        lbl_uid,
        lbl_pg,
        lbl_home,
        lbl_shell,
        lbl_gid,
    ]
    .iter()
    .map(|s| text.measure_width(s, 12.0, scale, FontRole::UiRegular))
    .max()
    .unwrap_or(0);
    let user_label_w = (max_field_lbl_w + px(14)).max(px(108));
    let max_cb_w = [cb_nologin, cb_admin]
        .iter()
        .map(|s| text.measure_width(s, 12.0, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0)
        + px(64);
    let btn_row_min_w = text.measure_width(settings_btn_lbl, 12.0, scale, FontRole::UiRegular)
        + text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold)
        + px(90);
    let w = px(400)
        .max(user_label_w + px(260))
        .max(max_cb_w)
        .max(btn_row_min_w)
        .max(320) as u32;
    let note_lines = wrapped_line_count(text, note_txt, w as i32 - px(20), 11.5, scale, FontRole::UiRegular);
    let extra_note_h = (note_lines - 2).max(0) * ((11.5 * 1.35 * scale).round() as i32);
    let h = (px(470) + extra_note_h).max(380) as u32;
    let (cx, cy) = center_over_parent(conn, screen_num, parent, w, h);

    let subj_name = match subject {
        AccountSubject::User(a) => a.name.as_str(),
        AccountSubject::Group(g) => g.name.as_str(),
    };
    let title = if i18n::current_locale() == "en" {
        format!("{subj_name} Properties")
    } else {
        format!("{subj_name} — {}", i18n::t(MsgKey::Properties))
    };

    let Ok(win) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        cx,
        cy,
        w,
        h,
        px(340) as u32,
        px(360) as u32,
        None,
        EventMask::EXPOSURE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::KEY_PRESS
            | EventMask::STRUCTURE_NOTIFY,
    ) else {
        return;
    };

    window_geom::set_window_title(conn, win.window, &title);
    window_geom::set_wm_class(conn, win.window, "nfua-compmgmt", "nfua-compmgmt");
    set_transient_for(conn, win.window, parent);

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, w, h);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(conn);

    let is_user = matches!(subject, AccountSubject::User(_));
    let mut active_tab: usize = 0; // 0 = General, 1 = Member Of (users only)
    let mut list_scroll: usize = 0;
    let mut selected_list_row: Option<usize> = None;
    let mut hover_btn: Option<usize> = None; // 0 = OK, 1 = Settings
    let mut hover_scroll = false;
    let mut drag_scroll: Option<i32> = None;

    let has_settings = settings_page.map(|s| !s.is_empty()).unwrap_or(false)
        && snapins::find_command("nfua-settings").is_some();

    let render = |surf: &mut ShmSurface,
                      text: &mut TextEngine,
                      icons: &mut MmcIcons,
                      tab: usize,
                      scroll: usize,
                      sel_row: Option<usize>,
                      hov_btn: Option<usize>,
                      sb_active: bool|
     -> (Vec<Rect>, Rect, Option<Rect>, Rect, Option<VScrollbar>) {
        let iw = surf.width() as i32;
        let ih = surf.height() as i32;
        surf.clear(pal.dialog);

        let pad = px(10);
        let tab_h = px(28);
        let tab_y = pad;
        let mut tab_rects = Vec::new();
        let tab_gen = i18n::tr("General");
        let tab_mem = i18n::tr("Member Of");
        let tab_labels: Vec<&str> = if is_user {
            vec![tab_gen, tab_mem]
        } else {
            vec![tab_gen]
        };
        let mut tx = pad;
        for (i, &lbl) in tab_labels.iter().enumerate() {
            let tw = text.measure_width(lbl, 12.0, scale, FontRole::UiBold) + px(20);
            let tr = Rect::new(tx, tab_y, tw, tab_h);
            let is_act = i == tab;
            let tr_rad = pal.rad(8, tr.w, tr.h, scale);
            let bg = if is_act { pal.card } else { pal.pill_bg };
            let bdr = if is_act { pal.accent_border } else { pal.hairline };
            modern_ui::fill_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, tr_rad, bg);
            modern_ui::stroke_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, tr_rad, px(1).max(1), bdr);
            let role = if is_act { FontRole::UiBold } else { FontRole::UiRegular };
            let fg = if is_act { pal.text } else { pal.text_dim };
            let lw = text.measure_width(lbl, 12.0, scale, role);
            let tab_by = text.optical_baseline_y(tr.y, tr.h, 12.0, scale, role);
            surf.draw_text(
                text,
                tr.x + (tr.w - lw) / 2,
                tab_by,
                tr.x + tr.w,
                lbl,
                12.0,
                scale,
                role,
                fg,
            );
            tab_rects.push(tr);
            tx += tw + px(6);
        }

        let footer_h = px(82) + extra_note_h;
        let pane_y = tab_y + tab_h + px(8);
        let pane_h = (ih - pane_y - footer_h).max(px(120));
        let pane = Rect::new(pad, pane_y, iw - 2 * pad, pane_h);
        pal.draw_elevated_card(
            surf,
            pane.x,
            pane.y,
            pane.w,
            pane.h,
            pal.tok.r_card,
            scale,
            pal.card,
            pal.hairline,
        );

        let inner_x = pane.x + px(14);
        let inner_w = pane.w - px(28);
        let mut list_area = Rect::default();
        let mut list_sb: Option<VScrollbar> = None;

        match &subject {
            AccountSubject::User(a) if tab == 0 => {
                let mut y = pane.y + px(14);
                surf.draw_text(
                    text,
                    inner_x,
                    y + px(14),
                    inner_x + inner_w,
                    &a.name,
                    15.0,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                y += px(28);
                let label_w = user_label_w.min((inner_w - px(80)).max(px(80)));
                let field_x = inner_x + label_w;
                let field_w = (inner_w - label_w).max(px(80));
                let row_h = px(24);
                let f_rad = pal.input_rad(field_w, row_h, scale);
                let fields = [
                    (lbl_full, a.full.clone()),
                    (lbl_desc, a.display_description()),
                    (lbl_uid, a.uid.to_string()),
                    (lbl_pg, a.primary.clone()),
                    (lbl_home, a.home.clone()),
                    (lbl_shell, a.shell.clone()),
                ];
                for (lbl, val) in &fields {
                    let row_by = text.optical_baseline_y(y, row_h, 12.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        inner_x,
                        row_by,
                        field_x - px(4),
                        lbl,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    modern_ui::fill_rounded_rect(surf, field_x, y, field_w, row_h, f_rad, pal.field);
                    modern_ui::stroke_rounded_rect(
                        surf,
                        field_x,
                        y,
                        field_w,
                        row_h,
                        f_rad,
                        px(1).max(1),
                        pal.field_border,
                    );
                    surf.draw_text(
                        text,
                        field_x + px(7),
                        row_by,
                        field_x + field_w - px(6),
                        val,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.field_text,
                    );
                    y += row_h + px(6);
                }

                // Two read-only checkboxes
                y += px(4);
                let cbs = [
                    (!a.can_sign_in(), cb_nologin),
                    (a.admin, cb_admin),
                ];
                let bsz = px(13).max(10);
                let chk_r = pal.rad(4, bsz, bsz, scale);
                for (checked, label) in cbs {
                    let by = y + (px(20) - bsz) / 2;
                    let chk_bg = if checked { pal.disabled_text } else { pal.dialog_strip };
                    modern_ui::fill_rounded_rect(surf, inner_x, by, bsz, bsz, chk_r, chk_bg);
                    modern_ui::stroke_rounded_rect(
                        surf,
                        inner_x,
                        by,
                        bsz,
                        bsz,
                        chk_r,
                        px(1).max(1),
                        pal.border,
                    );
                    if checked {
                        draw_check_glyph(surf, inner_x, by, bsz, pal.card);
                    }
                    surf.draw_text(
                        text,
                        inner_x + bsz + px(8),
                        y + px(14),
                        inner_x + inner_w,
                        label,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.disabled_text,
                    );
                    y += px(24);
                }
            }
            AccountSubject::User(a) => {
                let mut y = pane.y + px(14);
                let mem_of_hdr = i18n::tr("Member of:");
                surf.draw_text(
                    text,
                    inner_x,
                    y + px(12),
                    inner_x + inner_w,
                    mem_of_hdr,
                    12.0,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                y += px(22);
                list_area = Rect::new(inner_x, y, inner_w, (pane.y + pane.h - y - px(14)).max(px(60)));
                list_sb = draw_member_list(
                    surf,
                    text,
                    icons,
                    pal,
                    scale,
                    list_area,
                    &a.groups,
                    "group",
                    scroll,
                    sel_row,
                    sb_active,
                );
            }
            AccountSubject::Group(g) => {
                let mut y = pane.y + px(14);
                surf.draw_text(
                    text,
                    inner_x,
                    y + px(14),
                    inner_x + inner_w,
                    &g.name,
                    15.0,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                y += px(28);
                let label_w = (text
                    .measure_width(lbl_desc, 12.0, scale, FontRole::UiRegular)
                    .max(text.measure_width(lbl_gid, 12.0, scale, FontRole::UiRegular))
                    + px(14))
                .max(px(92))
                .min((inner_w - px(80)).max(px(72)));
                let field_x = inner_x + label_w;
                let field_w = (inner_w - label_w).max(px(80));
                let row_h = px(24);
                let f_rad = pal.input_rad(field_w, row_h, scale);
                for (lbl, val) in [
                    (lbl_desc, g.display_description()),
                    (lbl_gid, g.gid.to_string()),
                ] {
                    let row_by = text.optical_baseline_y(y, row_h, 12.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        inner_x,
                        row_by,
                        field_x - px(4),
                        lbl,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    modern_ui::fill_rounded_rect(surf, field_x, y, field_w, row_h, f_rad, pal.field);
                    modern_ui::stroke_rounded_rect(
                        surf,
                        field_x,
                        y,
                        field_w,
                        row_h,
                        f_rad,
                        px(1).max(1),
                        pal.field_border,
                    );
                    surf.draw_text(
                        text,
                        field_x + px(7),
                        row_by,
                        field_x + field_w - px(6),
                        &val,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.field_text,
                    );
                    y += row_h + px(6);
                }
                y += px(4);
                let members_hdr = i18n::tr("Members:");
                surf.draw_text(
                    text,
                    inner_x,
                    y + px(12),
                    inner_x + inner_w,
                    members_hdr,
                    12.0,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                y += px(20);
                let primary_tag = if i18n::current_locale() == "en" {
                    "primary group".to_string()
                } else {
                    lbl_pg.trim_end_matches(':').to_lowercase()
                };
                let items: Vec<String> = g
                    .all_members()
                    .into_iter()
                    .map(|m| {
                        let primary_only = g.primary_of.contains(&m) && !g.members.contains(&m);
                        if primary_only {
                            format!("{m}  ({primary_tag})")
                        } else {
                            m
                        }
                    })
                    .collect();
                list_area = Rect::new(inner_x, y, inner_w, (pane.y + pane.h - y - px(14)).max(px(60)));
                list_sb = draw_member_list(
                    surf,
                    text,
                    icons,
                    pal,
                    scale,
                    list_area,
                    &items,
                    "user",
                    scroll,
                    sel_row,
                    sb_active,
                );
            }
        }

        // Footer note
        let note_y = pane.y + pane.h + px(8);
        draw_wrapped(
            surf,
            text,
            pad,
            note_y,
            iw - 2 * pad,
            note_txt,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );

        // Buttons row
        let btn_h = px(28);
        let btn_y = ih - pad - btn_h;
        let ok_w = (text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold) + px(28)).max(px(82));
        let ok_rect = Rect::new(iw - pad - ok_w, btn_y, ok_w, btn_h);

        let settings_rect = if has_settings {
            let sw = text.measure_width(
                settings_btn_lbl,
                12.0,
                scale,
                FontRole::UiRegular,
            ) + px(22);
            Some(Rect::new(pad, btn_y, sw, btn_h))
        } else {
            None
        };

        if let Some(sr) = settings_rect {
            let bg = if hov_btn == Some(1) {
                pal.button_hover
            } else {
                pal.button
            };
            let sr_rad = pal.pill_rad(sr.w, sr.h, scale);
            draw_modern::draw_pill(
                surf,
                sr.x,
                sr.y,
                sr.w,
                sr.h,
                sr_rad,
                bg,
                Some((pal.button_border, px(1).max(1))),
            );
            let tw = text.measure_width(settings_btn_lbl, 12.0, scale, FontRole::UiRegular);
            let sr_by = text.optical_baseline_y(sr.y, sr.h, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                sr.x + (sr.w - tw) / 2,
                sr_by,
                sr.x + sr.w,
                settings_btn_lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }

        let ok_bg = if hov_btn == Some(0) {
            pal.accent_hover()
        } else {
            pal.accent
        };
        let ok_rad = pal.pill_rad(ok_rect.w, ok_rect.h, scale);
        draw_modern::draw_pill(surf, ok_rect.x, ok_rect.y, ok_rect.w, ok_rect.h, ok_rad, ok_bg, None);
        let ok_tw = text.measure_width(ok_lbl, 12.0, scale, FontRole::UiBold);
        let ok_by = text.optical_baseline_y(ok_rect.y, ok_rect.h, 12.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            ok_rect.x + (ok_rect.w - ok_tw) / 2,
            ok_by,
            ok_rect.x + ok_rect.w,
            ok_lbl,
            12.0,
            scale,
            FontRole::UiBold,
            pal.ink_on(ok_bg),
        );

        (tab_rects, ok_rect, settings_rect, list_area, list_sb)
    };

    let (mut tab_rects, mut ok_rect, mut settings_rect, mut list_area, mut list_sb) = render(
        &mut surf,
        text,
        icons,
        active_tab,
        list_scroll,
        selected_list_row,
        hover_btn,
        false,
    );
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let total_list_len = || -> usize {
        match &subject {
            AccountSubject::User(a) => a.groups.len(),
            AccountSubject::Group(g) => g.all_members().len(),
        }
    };

    let mut running = true;
    while running {
        let mut dirty = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == win.window {
                        dirty = true;
                    } else if e.window == parent {
                        on_parent_expose();
                    }
                }
                Event::ConfigureNotify(cfg) if cfg.window == win.window => {
                    let nw = (cfg.width as u32).max(200);
                    let nh = (cfg.height as u32).max(200);
                    if nw != surf.width() || nh != surf.height() {
                        surf.ensure_size(conn, nw, nh);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == win.window
                        && cm.data.as_data32()[0] == win.wm_delete_window
                    {
                        running = false;
                    }
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(sc) => {
                    clip.handle_selection_clear(&sc);
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let mx = m.event_x as i32;
                    let my = m.event_y as i32;
                    if let Some(grab_off) = drag_scroll {
                        if let Some(sb) = list_sb {
                            let ns = sb.drag_scroll(my, grab_off).max(0) as usize;
                            if ns != list_scroll {
                                list_scroll = ns;
                                dirty = true;
                            }
                        }
                        continue;
                    }
                    let nh = if ok_rect.contains(mx, my) {
                        Some(0)
                    } else if settings_rect.map(|r| r.contains(mx, my)).unwrap_or(false) {
                        Some(1)
                    } else {
                        None
                    };
                    let nh_sb = list_sb.is_some_and(|sb| sb.hit_track(mx, my));
                    if nh != hover_btn || nh_sb != hover_scroll {
                        hover_btn = nh;
                        hover_scroll = nh_sb;
                        dirty = true;
                    }
                    let on_tab = tab_rects.iter().any(|r| r.contains(mx, my));
                    cursors.set(
                        conn,
                        win.window,
                        if hover_btn.is_some() || on_tab {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        },
                    );
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    if drag_scroll.take().is_some() {
                        dirty = true;
                    }
                }
                Event::ButtonPress(b) if b.event == win.window => {
                    let bx = b.event_x as i32;
                    let by = b.event_y as i32;
                    if b.detail == 4 || b.detail == 5 {
                        if list_area.contains(bx, by) {
                            let n = total_list_len();
                            let row_h = px(20).max(16);
                            let vis = (list_area.h / row_h).max(1) as usize;
                            let max_sc = n.saturating_sub(vis);
                            if b.detail == 4 {
                                list_scroll = list_scroll.saturating_sub(3);
                            } else {
                                list_scroll = (list_scroll + 3).min(max_sc);
                            }
                            dirty = true;
                        }
                        continue;
                    }
                    if b.detail == 1 {
                        if let Some(sb) = list_sb {
                            if let Some((grab_off, jumped)) = sb.on_press(bx, by) {
                                if let Some(ns) = jumped {
                                    list_scroll = ns.max(0) as usize;
                                }
                                drag_scroll = Some(grab_off);
                                dirty = true;
                                continue;
                            }
                        }
                        for (i, r) in tab_rects.iter().enumerate() {
                            if r.contains(bx, by) && i != active_tab {
                                active_tab = i;
                                list_scroll = 0;
                                selected_list_row = None;
                                dirty = true;
                            }
                        }
                        if ok_rect.contains(bx, by) {
                            running = false;
                        } else if settings_rect.map(|r| r.contains(bx, by)).unwrap_or(false) {
                            if let (Some(exe), Some(page)) =
                                (snapins::find_command("nfua-settings"), settings_page)
                            {
                                let _ = snapins::start_detached(&[
                                    exe.to_string_lossy().into_owned(),
                                    "--page".to_string(),
                                    page.to_string(),
                                ]);
                            }
                        } else if list_area.contains(bx, by) {
                            let row_h = px(20).max(16);
                            let idx = list_scroll + ((by - list_area.y) / row_h) as usize;
                            if idx < total_list_len() {
                                selected_list_row = Some(idx);
                                dirty = true;
                            }
                        }
                    }
                }
                Event::KeyPress(k) if k.event == win.window => {
                    let ks = pkeys.group0_keysym(k.detail);
                    let ctrl = (u16::from(k.state) & 4) != 0;
                    if ks == XK_ESCAPE || ks == XK_RETURN {
                        running = false;
                    } else if ctrl && (ks == b'c' as u32 || ks == b'C' as u32) {
                        let summary = match &subject {
                            AccountSubject::User(a) => format!(
                                "{}\t{}\t{}\tuid={}\thome={}\tshell={}",
                                a.name,
                                a.full,
                                a.display_description(),
                                a.uid,
                                a.home,
                                a.shell
                            ),
                            AccountSubject::Group(g) => format!(
                                "{}\t{}\tgid={}\tmembers={}",
                                g.name,
                                g.display_description(),
                                g.gid,
                                g.all_members().join(",")
                            ),
                        };
                        clip.set_text(conn, win.window, summary);
                    }
                }
                _ => {}
            }
        }
        if !running {
            break;
        }
        if dirty {
            let res = render(
                &mut surf,
                text,
                icons,
                active_tab,
                list_scroll,
                selected_list_row,
                hover_btn,
                drag_scroll.is_some() || hover_scroll,
            );
            tab_rects = res.0;
            ok_rect = res.1;
            settings_rect = res.2;
            list_area = res.3;
            list_sb = res.4;
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        std::thread::sleep(Duration::from_millis(12));
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    on_parent_expose();
}

#[allow(clippy::too_many_arguments)]
fn draw_member_list(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut MmcIcons,
    pal: &MmcPalette,
    scale: f32,
    area: Rect,
    items: &[String],
    icon_name: &str,
    scroll: usize,
    selected: Option<usize>,
    sb_active: bool,
) -> Option<VScrollbar> {
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let card_r = pal.rad(8, area.w, area.h, scale);
    modern_ui::fill_rounded_rect(surf, area.x, area.y, area.w, area.h, card_r, pal.field);
    modern_ui::stroke_rounded_rect(surf, area.x, area.y, area.w, area.h, card_r, px(1).max(1), pal.field_border);

    let row_h = px(22).max(18);
    let ic_sz = px(16).max(12) as u32;
    let vis = ((area.h - px(6)) / row_h).max(1) as usize;
    let bar_w = px(6).max(4);
    let track_h = (area.h - px(6)).max(1);
    let sb = VScrollbar::from_counts(
        area.x + area.w - bar_w - px(3),
        area.y + px(3),
        bar_w,
        track_h,
        vis as i32,
        items.len() as i32,
        scroll as i32,
        VScrollbar::min_thumb_px(bar_w, track_h),
        px(16).max(bar_w),
    );
    let text_right = if sb.is_some() {
        area.x + area.w - bar_w - px(8)
    } else {
        area.x + area.w - px(8)
    };
    let mut y = area.y + px(3);
    for (idx, item) in items.iter().enumerate().skip(scroll).take(vis) {
        let is_sel = selected == Some(idx);
        let row_w = (text_right - area.x - px(4)).max(1);
        let row_r = pal.rad(6, row_w, row_h, scale);
        if is_sel {
            modern_ui::fill_rounded_rect(surf, area.x + px(3), y, row_w, row_h, row_r, pal.nav_active);
            let bar_w_l = px(3).max(2);
            let bar_r = if pal.ui_style == UiStyle::Classic { 0 } else { bar_w_l / 2 };
            modern_ui::fill_rounded_rect(
                surf,
                area.x + px(4),
                y + px(3),
                bar_w_l,
                (row_h - px(6)).max(4),
                bar_r,
                pal.accent,
            );
        } else if idx % 2 == 1 {
            modern_ui::fill_rounded_rect(surf, area.x + px(3), y, row_w, row_h, row_r, pal.row_alt);
        }
        let pix = icons.get(icon_name, ic_sz, pal, false);
        surf.blit_icon(area.x + px(10), y + (row_h - ic_sz as i32) / 2, pix);
        let role = if is_sel { FontRole::UiBold } else { FontRole::UiRegular };
        let row_by = text.optical_baseline_y(y, row_h, 12.0, scale, role);
        surf.draw_text(
            text,
            area.x + px(10) + ic_sz as i32 + px(6),
            row_by,
            text_right,
            item,
            12.0,
            scale,
            role,
            if is_sel { pal.text } else { pal.field_text },
        );
        y += row_h;
    }
    if let Some(sb) = sb {
        let col = if sb_active {
            pal.border_strong
        } else {
            pal.scroll_handle
        };
        let th_r = pal.pill_rad(sb.track_w, sb.thumb_h, scale);
        modern_ui::fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, th_r, col);
    }
    sb
}

fn draw_check_glyph(surf: &mut ShmSurface, x: i32, y: i32, size: i32, col: (u8, u8, u8)) {
    let t = (size / 7).max(1);
    let x1 = x + size * 22 / 100;
    let y1 = y + size * 52 / 100;
    let x2 = x + size * 42 / 100;
    let y2 = y + size * 74 / 100;
    let x3 = x + size * 80 / 100;
    let y3 = y + size * 28 / 100;
    let steps1 = (x2 - x1).abs().max((y2 - y1).abs()).max(1);
    for i in 0..=steps1 {
        let cx = x1 + (x2 - x1) * i / steps1;
        let cy = y1 + (y2 - y1) * i / steps1;
        surf.fill_rect(cx, cy, t, t, col);
    }
    let steps2 = (x3 - x2).abs().max((y3 - y2).abs()).max(1);
    for i in 0..=steps2 {
        let cx = x2 + (x3 - x2) * i / steps2;
        let cy = y2 + (y3 - y2) * i / steps2;
        surf.fill_rect(cx, cy, t, t, col);
    }
}

fn wrapped_line_count(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    lpx: f32,
    scale: f32,
    role: FontRole,
) -> i32 {
    let mut cur = String::new();
    let mut lines = 0i32;
    for word in s.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if !cur.is_empty() && text.measure_width(&cand, lpx, scale, role) > max_w {
            lines += 1;
            cur = word.to_string();
        } else {
            cur = cand;
        }
    }
    if !cur.is_empty() {
        lines += 1;
    }
    lines.max(1)
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    s: &str,
    lpx: f32,
    scale: f32,
    role: FontRole,
    col: (u8, u8, u8),
) -> i32 {
    let lh = ((lpx * 1.35) * scale).round() as i32;
    let mut cur = String::new();
    let mut cy = y;
    for word in s.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if !cur.is_empty() && text.measure_width(&cand, lpx, scale, role) > max_w {
            surf.draw_text(text, x, cy + (lh * 3 / 4), x + max_w, &cur, lpx, scale, role, col);
            cy += lh;
            cur = word.to_string();
        } else {
            cur = cand;
        }
    }
    if !cur.is_empty() {
        surf.draw_text(text, x, cy + (lh * 3 / 4), x + max_w, &cur, lpx, scale, role, col);
        cy += lh;
    }
    cy
}

fn center_over_parent(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    w: u32,
    h: u32,
) -> (i32, i32) {
    let root = conn.setup().roots[screen_num].root;
    let (px, py, pw, ph) = window_geom::query_outer_geometry(conn, root, parent)
        .unwrap_or((120, 100, 1000, 640));
    let x = px + (pw as i32 - w as i32) / 2;
    let y = py + (ph as i32 - h as i32) / 2;
    let (cx, cy, _, _) = window_geom::clamp_to_workarea(conn, screen_num, x, y, w, h, w, h);
    (cx, cy)
}

fn set_transient_for(conn: &RustConnection, win: Window, parent: Window) {
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );
    let _ = conn.flush();
}
