//! Native X11 override-redirect popup & menubar dropdown renderer for Event Viewer.
//!
//! Uses `nfua_common_rs::context_menu::{MenuItem, MenuMark, MenuOutcome}` and RAII
//! `KeyboardGrabGuard` / `PointerGrabGuard`, with exact dynamic shortcut spacing so
//! menu labels (e.g. `"About Event Viewer..."` next to `"F1"`, `"Save All Events As..."`
//! next to `"Ctrl+S"`, long boot entries, and nested `Theme ▸` submenus) NEVER clip.

use std::time::{Duration, Instant};

use nfua_common_rs::context_menu::{MenuItem, MenuMark, MenuOutcome};
use nfua_common_rs::icon_loader::{blit_rgba_to_bgra, IconLoader};
use nfua_common_rs::modern_ui::{fill_rounded_rect, stroke_rounded_rect, ModernTokens};
use nfua_common_rs::shm_surface::{
    create_popup_window, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode};
use nfua_common_rs::x11::{KeyboardGrabGuard, PointerGrabGuard};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, EventMask, StackMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

#[derive(Debug, Clone)]
pub struct MenuGeometry {
    pub width: u32,
    pub height: u32,
    pub row_rects: Vec<(i32, i32)>, // (y, h) per item
}

#[inline]
fn spx(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

/// Measure exact popup dimensions so neither labels nor shortcuts clip.
pub fn measure_menu(items: &[MenuItem], text: &mut TextEngine, scale: f32) -> MenuGeometry {
    let pad_y = spx(5, scale);
    let row_h = spx(26, scale);
    let sep_h = spx(9, scale);
    let min_w = spx(190, scale);
    let max_w = spx(480, scale);
    let label_x = spx(30, scale);
    let right_pad = spx(14, scale);
    let sc_gap = spx(24, scale);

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
                let lw = text.measure_width(label, 12.0, scale, FontRole::UiRegular);
                let sw = shortcut
                    .as_deref()
                    .map(|sc| sc_gap + text.measure_width(sc, 11.0, scale, FontRole::UiRegular))
                    .unwrap_or(0);
                widest = widest.max((label_x + lw + sw + right_pad + spx(8, scale)).min(max_w));
                row_rects.push((y, row_h));
                y += row_h;
            }
            MenuItem::Submenu { label, .. } => {
                let lw = text.measure_width(label, 12.0, scale, FontRole::UiRegular);
                widest = widest.max((label_x + lw + spx(32, scale) + right_pad).min(max_w));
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

/// Compute the available label pixel width for an item inside a menu of width `pw`.
pub fn available_label_width(
    it: &MenuItem,
    pw: i32,
    text: &mut TextEngine,
    scale: f32,
) -> i32 {
    let label_x = spx(30, scale);
    let right_pad = spx(14, scale);
    match it {
        MenuItem::Action { shortcut, .. } => {
            let max_x = if let Some(sc) = shortcut.as_deref() {
                let sc_w = text.measure_width(sc, 11.0, scale, FontRole::UiRegular);
                pw - right_pad - sc_w - spx(16, scale)
            } else {
                pw - right_pad
            };
            (max_x - label_x).max(spx(24, scale))
        }
        MenuItem::Submenu { .. } => (pw - spx(26, scale) - label_x).max(spx(24, scale)),
        MenuItem::Separator => 0,
    }
}

fn draw_checkmark(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: (u8, u8, u8)) {
    let s = |v: f32| (v * scale).round() as i32;
    let t = s(1.2).max(1);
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

fn draw_radio_dot(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: (u8, u8, u8)) {
    let r = (3.0 * scale).round().max(2.0) as i32;
    let r2 = (r * r) as f32;
    for dy in -r..=r {
        for dx in -r..=r {
            if ((dx * dx + dy * dy) as f32) <= r2 + 0.5 {
                surf.fill_rect(cx + dx, cy + dy, 1, 1, col);
            }
        }
    }
}

fn draw_right_tri(surf: &mut ShmSurface, rx: i32, cy: i32, scale: f32, col: (u8, u8, u8)) {
    let half = (3.5 * scale).round() as i32;
    for d in 0..=half {
        let h = (half - d) * 2 + 1;
        surf.fill_rect(rx + d, cy - (half - d), 1, h.max(1), col);
    }
}

/// Render a menu into an existing `ShmSurface` with explicit Light/Dark override.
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
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let th = theme::current_theme();
    let light = light_override.unwrap_or(th.shell_mode == ThemeMode::Light);
    let tok = ModernTokens::from_mode_accent(light, &th.accent);
    let accent = tok.accent;
    let bg = tok.card;
    let border = tok.border_strong;
    let sep = tok.border;
    let hover_bg = tok.hover;
    let fg = tok.text;
    let dim = tok.muted;
    let danger_col = tok.danger;
    let bw = spx(1, scale).max(1);
    let hov_r = ModernTokens::radius_px(6, pw, spx(26, scale), scale);

    surf.clear(bg);
    surf.stroke_rect(0, 0, pw, ph, bw, border);

    let ico_sz = spx(16, scale);
    let label_x = spx(30, scale);
    let right_pad = spx(14, scale);
    let sw_u = surf.width();
    let sh_u = surf.height();

    for (idx, (it, &(ry, rh))) in items.iter().zip(geom.row_rects.iter()).enumerate() {
        match it {
            MenuItem::Separator => {
                surf.fill_rect(
                    spx(8, scale),
                    ry + rh / 2,
                    pw - spx(16, scale),
                    bw,
                    sep,
                );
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
                    let hx = spx(4, scale);
                    let hy = ry + spx(1, scale);
                    let hw = pw - spx(8, scale);
                    let hh = rh - spx(2, scale);
                    fill_rounded_rect(surf, hx, hy, hw, hh, hov_r, hover_bg);
                    stroke_rounded_rect(surf, hx, hy, hw, hh, hov_r, bw, tok.border);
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
                        draw_checkmark(surf, spx(14, scale), ry + rh / 2, scale, accent);
                    }
                    MenuMark::Radio => {
                        draw_radio_dot(
                            surf,
                            spx(14, scale),
                            ry + rh / 2,
                            scale,
                            accent,
                        );
                    }
                    MenuMark::None => {
                        if let Some(ic) = icon.as_deref() {
                            if let Some(pix) = icons.load(ic, ico_sz as u32) {
                                blit_rgba_to_bgra(
                                    surf.pixels_mut(),
                                    sw_u,
                                    sh_u,
                                    spx(10, scale),
                                    ry + (rh - ico_sz) / 2,
                                    pix,
                                );
                            }
                        }
                    }
                }

                let avail = available_label_width(it, pw, text, scale);
                let max_x = label_x + avail;
                let el = text.elide_right(label, avail, 12.0, scale, FontRole::UiRegular);
                let base = text.optical_baseline_y(ry, rh, 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    label_x,
                    base,
                    max_x,
                    &el,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    col,
                );

                if let Some(sc) = shortcut.as_deref() {
                    let sw = text.measure_width(sc, 11.0, scale, FontRole::UiRegular);
                    let sbase = text.optical_baseline_y(ry, rh, 11.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        pw - right_pad - sw,
                        sbase,
                        pw - spx(6, scale),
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
                    let hx = spx(4, scale);
                    let hy = ry + spx(1, scale);
                    let hw = pw - spx(8, scale);
                    let hh = rh - spx(2, scale);
                    fill_rounded_rect(surf, hx, hy, hw, hh, hov_r, hover_bg);
                    stroke_rounded_rect(surf, hx, hy, hw, hh, hov_r, bw, tok.border);
                }
                if let Some(ic) = icon.as_deref() {
                    if let Some(pix) = icons.load(ic, ico_sz as u32) {
                        blit_rgba_to_bgra(
                            surf.pixels_mut(),
                            sw_u,
                            sh_u,
                            spx(10, scale),
                            ry + (rh - ico_sz) / 2,
                            pix,
                        );
                    }
                }
                let avail = available_label_width(it, pw, text, scale);
                let el = text.elide_right(label, avail, 12.0, scale, FontRole::UiRegular);
                let base = text.optical_baseline_y(ry, rh, 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    label_x,
                    base,
                    label_x + avail,
                    &el,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    fg,
                );
                draw_right_tri(surf, pw - spx(14, scale), ry + rh / 2, scale, fg);
            }
        }
    }
}

struct PopupMenuGuard<'a> {
    conn: &'a RustConnection,
    win: Window,
    gc: u32,
    surf: ShmSurface,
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

#[allow(clippy::too_many_arguments)]
pub fn show_menubar_menu_with_expose<'a>(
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
    mut on_host_expose: Option<&mut dyn FnMut()>,
    menubar_rects: &[(i32, i32, i32, i32)],
    current_menu_idx: usize,
) -> MenuOutcome {
    if items.is_empty() {
        return MenuOutcome::Closed;
    }
    let screen = &conn.setup().roots[screen_num];
    let depth = screen.root_depth;
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;
    let pkeys = PhysicalKeys::from_connection(conn);

    let geom = measure_menu(items, text, scale);
    let mx = root_x.min(scr_w - geom.width as i32 - 4).max(2);
    let my = root_y.min(scr_h - geom.height as i32 - 4).max(2);

    let Ok((win, gc)) = create_popup_window(
        conn,
        screen_num,
        mx as i16,
        my as i16,
        geom.width as u16,
        geom.height as u16,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::POINTER_MOTION,
    ) else {
        return MenuOutcome::Closed;
    };
    let _ = conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().save_under(1));
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, geom.width, geom.height);
    let mut popup = PopupMenuGuard {
        conn,
        win,
        gc,
        surf,
    };

    let mut hovered: Option<usize> = None;
    render_menu_into_themed(
        &mut popup.surf,
        text,
        icons,
        items,
        &geom,
        hovered,
        scale,
        light_override,
    );
    let _ = conn.configure_window(
        popup.win,
        &ConfigureWindowAux::new()
            .x(mx)
            .y(my)
            .width(geom.width)
            .height(geom.height)
            .stack_mode(StackMode::ABOVE),
    );
    let _ = conn.map_window(popup.win);
    let _ = popup.surf.present(conn, popup.win, popup.gc, depth);
    let _ = conn.sync();

    // Compile-time leak-proof RAII keyboard + pointer grab guards.
    let _kbd_grab = KeyboardGrabGuard::acquire(conn, popup.win, true).ok().flatten();
    let _ptr_grab = PointerGrabGuard::acquire(
        conn,
        popup.win,
        true,
        EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
    )
    .ok()
    .flatten();

    type SubPopup<'b> = (
        PopupMenuGuard<'b>,
        usize,
        Vec<MenuItem>,
        MenuGeometry,
        i32,
        i32,
        Option<usize>,
    );
    let mut sub_popup: Option<SubPopup<'_>> = None;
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

    let close_sub = |sub: &mut Option<SubPopup<'a>>, host_cb: &mut Option<&mut dyn FnMut()>| {
        if sub.take().is_some() {
            if let Some(cb) = host_cb.as_deref_mut() {
                cb();
            }
        }
    };

    let open_sub = |parent_idx: usize,
                    sub_items: &[MenuItem],
                    init_hov: Option<usize>,
                    sub: &mut Option<SubPopup<'a>>,
                    text: &mut TextEngine,
                    icons: &mut IconLoader,
                    host_cb: &mut Option<&mut dyn FnMut()>| {
        if let Some((_, pidx, _, _, _, _, _)) = sub.as_ref() {
            if *pidx == parent_idx {
                return;
            }
        }
        close_sub(sub, host_cb);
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
        if let Ok((swin, sgc)) = create_popup_window(
            conn,
            screen_num,
            sx as i16,
            sy as i16,
            sg.width as u16,
            sg.height as u16,
            EventMask::EXPOSURE,
        ) {
            let _ =
                conn.change_window_attributes(swin, &ChangeWindowAttributesAux::new().save_under(1));
            let _ = conn.configure_window(
                swin,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            );
            let mut ssurf = ShmSurface::new(conn);
            ssurf.ensure_size(conn, sg.width, sg.height);
            let mut sp = PopupMenuGuard {
                conn,
                win: swin,
                gc: sgc,
                surf: ssurf,
            };
            render_menu_into_themed(
                &mut sp.surf,
                text,
                icons,
                sub_items,
                &sg,
                init_hov,
                scale,
                light_override,
            );
            let _ = conn.map_window(sp.win);
            let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
            let _ = conn.sync();
            *sub = Some((sp, parent_idx, sub_items.to_vec(), sg, sx, sy, init_hov));
        }
    };

    let step_selectable = |list: &[MenuItem], cur: Option<usize>, dir: i32| -> Option<usize> {
        if list.is_empty() {
            return None;
        }
        let n = list.len() as i32;
        let start = cur.map(|c| c as i32).unwrap_or(if dir > 0 { -1 } else { n });
        for step in 1..=n {
            let cand = ((start + dir * step).rem_euclid(n)) as usize;
            if list[cand].is_selectable() {
                return Some(cand);
            }
        }
        None
    };

    'modal: loop {
        if let Some(limit) = max_wait {
            if started.elapsed() >= limit {
                break;
            }
        }
        let mut need_repaint = false;
        let mut need_sub_repaint = false;
        let mut need_host_expose = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == popup.win {
                        need_repaint = true;
                    } else if sub_popup.as_ref().is_some_and(|(sp, ..)| e.window == sp.win) {
                        need_sub_repaint = true;
                    } else if e.count == 0 {
                        need_host_expose = true;
                    }
                }
                Event::MotionNotify(e) => {
                    let rx = e.root_x as i32;
                    let ry = e.root_y as i32;
                    if !menubar_rects.is_empty() {
                        if let Some((midx, _)) =
                            menubar_rects.iter().enumerate().find(|(i, &(bx, by, bw, bh))| {
                                *i != current_menu_idx
                                    && rx >= bx
                                    && rx < bx + bw
                                    && ry >= by
                                    && ry < by + bh
                            })
                        {
                            switch_to = Some(midx);
                            break 'modal;
                        }
                    }
                    let mut in_sub = false;
                    if let Some((ref mut sp, pidx, ref sitems, ref sgeom, sx, sy, ref mut shov)) =
                        sub_popup
                    {
                        if rx >= sx
                            && rx < sx + sgeom.width as i32
                            && ry >= sy
                            && ry < sy + sgeom.height as i32
                        {
                            in_sub = true;
                            if hovered != Some(pidx) {
                                hovered = Some(pidx);
                                need_repaint = true;
                            }
                            let nh = hit_row(ry - sy, sgeom).filter(|&i| sitems[i].is_selectable());
                            if nh != *shov {
                                *shov = nh;
                                render_menu_into_themed(
                                    &mut sp.surf,
                                    text,
                                    icons,
                                    sitems,
                                    sgeom,
                                    *shov,
                                    scale,
                                    light_override,
                                );
                                let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                                let _ = conn.flush();
                            }
                        }
                    }
                    if !in_sub
                        && rx >= mx
                        && rx < mx + geom.width as i32
                        && ry >= my
                        && ry < my + geom.height as i32
                    {
                        let nh = hit_row(ry - my, &geom).filter(|&i| items[i].is_selectable());
                        if nh != hovered {
                            hovered = nh;
                            need_repaint = true;
                            match hovered.and_then(|i| match &items[i] {
                                MenuItem::Submenu {
                                    items: sub_items, ..
                                } => Some((i, sub_items.as_slice())),
                                _ => None,
                            }) {
                                Some((i, sub_items)) => {
                                    open_sub(
                                        i,
                                        sub_items,
                                        None,
                                        &mut sub_popup,
                                        text,
                                        icons,
                                        &mut on_host_expose,
                                    );
                                }
                                None => {
                                    close_sub(&mut sub_popup, &mut on_host_expose);
                                }
                            }
                        } else if let Some((ref mut sp, _, ref sitems, ref sgeom, _, _, ref mut shov)) =
                            sub_popup
                        {
                            if shov.is_some() {
                                *shov = None;
                                render_menu_into_themed(
                                    &mut sp.surf,
                                    text,
                                    icons,
                                    sitems,
                                    sgeom,
                                    None,
                                    scale,
                                    light_override,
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
                    if let Some((_, _, ref sitems, ref sgeom, sx, sy, _)) = sub_popup {
                        if rx >= sx
                            && rx < sx + sgeom.width as i32
                            && ry >= sy
                            && ry < sy + sgeom.height as i32
                        {
                            if let Some(i) = hit_row(ry - sy, sgeom) {
                                if let MenuItem::Action {
                                    id, enabled: true, ..
                                } = &sitems[i]
                                {
                                    result = Some(id.clone());
                                }
                            }
                            break 'modal;
                        }
                    }
                    if rx >= mx
                        && rx < mx + geom.width as i32
                        && ry >= my
                        && ry < my + geom.height as i32
                    {
                        if let Some(i) = hit_row(ry - my, &geom) {
                            match &items[i] {
                                MenuItem::Action {
                                    id, enabled: true, ..
                                } => {
                                    result = Some(id.clone());
                                    break 'modal;
                                }
                                MenuItem::Submenu {
                                    items: sub_items, ..
                                } => {
                                    hovered = Some(i);
                                    need_repaint = true;
                                    open_sub(
                                        i,
                                        sub_items,
                                        None,
                                        &mut sub_popup,
                                        text,
                                        icons,
                                        &mut on_host_expose,
                                    );
                                }
                                _ => {}
                            }
                        }
                    } else {
                        result = None;
                        break 'modal;
                    }
                }
                Event::KeyPress(e) => {
                    let ks = pkeys.group0_keysym(e.detail);
                    if ks == XK_ESCAPE {
                        if sub_popup.is_some() {
                            close_sub(&mut sub_popup, &mut on_host_expose);
                            need_repaint = true;
                        } else {
                            result = None;
                            break 'modal;
                        }
                    } else if ks == XK_LEFT {
                        if sub_popup.is_some() {
                            close_sub(&mut sub_popup, &mut on_host_expose);
                            need_repaint = true;
                        } else if !menubar_rects.is_empty() && current_menu_idx < menubar_rects.len()
                        {
                            let prev = (current_menu_idx + menubar_rects.len() - 1)
                                % menubar_rects.len();
                            switch_to = Some(prev);
                            break 'modal;
                        }
                    } else if ks == XK_RIGHT {
                        if sub_popup.is_none() {
                            if let Some(hi) = hovered {
                                if let MenuItem::Submenu {
                                    items: sub_items, ..
                                } = &items[hi]
                                {
                                    let first_sel =
                                        sub_items.iter().position(MenuItem::is_selectable);
                                    open_sub(
                                        hi,
                                        sub_items,
                                        first_sel,
                                        &mut sub_popup,
                                        text,
                                        icons,
                                        &mut on_host_expose,
                                    );
                                    continue;
                                }
                            }
                            if !menubar_rects.is_empty() && current_menu_idx < menubar_rects.len() {
                                let next = (current_menu_idx + 1) % menubar_rects.len();
                                switch_to = Some(next);
                                break 'modal;
                            }
                        }
                    } else if ks == XK_UP || ks == XK_DOWN {
                        let dir = if ks == XK_DOWN { 1 } else { -1 };
                        if let Some((ref mut sp, _, ref sitems, ref sgeom, _, _, ref mut shov)) =
                            sub_popup
                        {
                            *shov = step_selectable(sitems, *shov, dir);
                            render_menu_into_themed(
                                &mut sp.surf,
                                text,
                                icons,
                                sitems,
                                sgeom,
                                *shov,
                                scale,
                                light_override,
                            );
                            let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                            let _ = conn.flush();
                        } else {
                            hovered = step_selectable(items, hovered, dir);
                            need_repaint = true;
                        }
                    } else if ks == XK_RETURN {
                        if let Some((_, _, ref sitems, _, _, _, shov)) = sub_popup {
                            if let Some(si) = shov {
                                if let MenuItem::Action {
                                    id, enabled: true, ..
                                } = &sitems[si]
                                {
                                    result = Some(id.clone());
                                    break 'modal;
                                }
                            }
                        } else if let Some(hi) = hovered {
                            match &items[hi] {
                                MenuItem::Action {
                                    id, enabled: true, ..
                                } => {
                                    result = Some(id.clone());
                                    break 'modal;
                                }
                                MenuItem::Submenu {
                                    items: sub_items, ..
                                } => {
                                    let first_sel =
                                        sub_items.iter().position(MenuItem::is_selectable);
                                    open_sub(
                                        hi,
                                        sub_items,
                                        first_sel,
                                        &mut sub_popup,
                                        text,
                                        icons,
                                        &mut on_host_expose,
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if need_host_expose {
            if let Some(ref mut cb) = on_host_expose {
                cb();
            }
        }
        if need_repaint {
            render_menu_into_themed(
                &mut popup.surf,
                text,
                icons,
                items,
                &geom,
                hovered,
                scale,
                light_override,
            );
            let _ = popup.surf.present(conn, popup.win, popup.gc, depth);
            let _ = conn.flush();
        }
        if need_sub_repaint {
            if let Some((ref mut sp, _, ref sitems, ref sgeom, _, _, shov)) = sub_popup {
                render_menu_into_themed(
                    &mut sp.surf,
                    text,
                    icons,
                    sitems,
                    sgeom,
                    shov,
                    scale,
                    light_override,
                );
                let _ = sp.surf.present(conn, sp.win, sp.gc, depth);
                let _ = conn.flush();
            }
        }
        std::thread::sleep(Duration::from_millis(8));
    }

    drop(sub_popup);
    drop(popup);
    if let Some(cb) = on_host_expose {
        cb();
    }

    if let Some(idx) = switch_to {
        MenuOutcome::SwitchMenu(idx)
    } else if let Some(id) = result {
        MenuOutcome::Picked(id)
    } else {
        MenuOutcome::Closed
    }
}

/// Audit helper: recursively checks every item in `items` and returns any `(label, elided)`
/// pair where `elide_right` would shorten the label at `scale`.
#[cfg(test)]
pub fn find_truncated_menu_labels(
    items: &[MenuItem],
    text: &mut TextEngine,
    scale: f32,
) -> Vec<(String, String)> {
    let mut bad = Vec::new();
    let geom = measure_menu(items, text, scale);
    let pw = geom.width as i32;
    for it in items {
        match it {
            MenuItem::Action { label, .. } => {
                let avail = available_label_width(it, pw, text, scale);
                let el = text.elide_right(label, avail, 12.0, scale, FontRole::UiRegular);
                if el != *label {
                    bad.push((label.clone(), el));
                }
            }
            MenuItem::Submenu { label, items: sub, .. } => {
                let avail = available_label_width(it, pw, text, scale);
                let el = text.elide_right(label, avail, 12.0, scale, FontRole::UiRegular);
                if el != *label {
                    bad.push((label.clone(), el));
                }
                bad.extend(find_truncated_menu_labels(sub, text, scale));
            }
            MenuItem::Separator => {}
        }
    }
    bad
}
