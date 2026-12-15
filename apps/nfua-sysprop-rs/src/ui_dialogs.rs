//! All System Properties modal & standalone sub-dialogs (zero-flicker MIT-SHM X11):
//! - Environment Variables (`--env`) + New/Edit Variable + PATH List Editor + Sources
//! - Startup and Recovery (`--startup`) + Diff viewer + `RealTimeIsUniversal.reg` writer
//! - Performance Options (`--performance`) + Virtual Memory + CPU Mitigations
//! - User Profiles (`--profiles`)
//! - Computer Name/Domain Changes + DNS Suffix & NetBIOS
//! - Red Warning (typed confirmation + recovery box) & Message dialogs.

use crate::envd::{self, EnvPlan, EnvRow};
use crate::i18n;
use crate::palette::{self, Palette};
use crate::rules::{self, RiskKind};
use crate::sysbus::{self, HelperClient, TimedatedClient};
use crate::sysinfo::{self, ComputerInfo, SwapInfo};
use crate::widgets::{
    bdr_px, draw_banner, draw_button, draw_button_styled, draw_checkbox, draw_combo_box,
    draw_footer_bar, draw_link_button, draw_pill_scrollbar, draw_radio, draw_section_card,
    draw_spinbox, draw_sub_card, draw_tab_widget, draw_table, draw_text_input, draw_wrapped_text,
    ellipsize, measure_wrapped_height, spx, ButtonStyle, Rect, TableRowData, TableState,
    TextInputState, MONO_FONT_LPX, SUB_FONT_LPX, TITLE_FONT_LPX, UI_FONT_LPX,
};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::modern_ui::{draw_card, fill_rounded_rect, stroke_rounded_rect};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, KeyButMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_KP_ENTER: u32 = 0xff8d;

pub struct UiCtx<'a> {
    pub conn: &'a RustConnection,
    pub screen_num: usize,
    pub depth: u8,
    pub scale: f32,
    pub text: &'a mut TextEngine,
    pub icons: &'a mut IconLoader,
    pub clip: &'a mut ClipboardManager,
    pub cursors: &'a mut CursorManager,
    pub keys: &'a PhysicalKeys,
    pub pal: Palette,
    pub geom_store: &'a WindowGeomStore,
}

pub fn log_change(kind: &str, user_names: &[String], sys_set: &[String], sys_remove: &[String]) {
    let mut t: libc::time_t = 0;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::time(&mut t);
        libc::localtime_r(&t, &mut tm);
    }
    let stamp = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    let rec = json!({
        "time": stamp,
        "kind": kind,
        "user": user_names,
        "system_set": sys_set,
        "system_remove": sys_remove,
    });
    let dir = paths::app_dir(XdgKind::Data, "sysprop")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Data).join("nfua").join("sysprop"));
    if fs::create_dir_all(&dir).is_ok() {
        let p = dir.join("changes.log");
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{rec}");
        }
    }
}

struct ModalWin<'a> {
    conn: &'a RustConnection,
    win: Window,
    gc: u32,
    wm_delete: u32,
    root: Window,
    w: u32,
    h: u32,
    surf: ShmSurface,
    geom_key: Option<String>,
    scale: f32,
    store: &'a WindowGeomStore,
}

impl<'a> ModalWin<'a> {
    #[allow(clippy::too_many_arguments)]
    fn create(
        ctx: &UiCtx<'a>,
        parent: Option<Window>,
        title: &str,
        logical_w: u32,
        logical_h: u32,
        resizable: bool,
        geom_key: Option<&str>,
    ) -> Result<Self, String> {
        i18n::reload();
        let phys_w = spx(logical_w as i32, ctx.scale).max(200) as u32;
        let phys_h = spx(logical_h as i32, ctx.scale).max(160) as u32;
        let saved = geom_key.and_then(|k| ctx.geom_store.load(k, ctx.scale));
        let (dx, dy, dw, dh) = if let Some(g) = saved {
            // A fixed-size dialog keeps only its place: its size follows the current layout.
            if resizable { (g.x, g.y, g.w, g.h) } else { (g.x, g.y, phys_w, phys_h) }
        } else if let Some(p) = parent {
            let root = ctx.conn.setup().roots[ctx.screen_num].root;
            if let Some((px, py, pw, ph)) = window_geom::query_outer_geometry(ctx.conn, root, p) {
                (
                    px + (pw as i32 - phys_w as i32) / 2,
                    py + (ph as i32 - phys_h as i32) / 2,
                    phys_w,
                    phys_h,
                )
            } else {
                (160, 100, phys_w, phys_h)
            }
        } else {
            let scr = &ctx.conn.setup().roots[ctx.screen_num];
            (
                (scr.width_in_pixels as i32 - phys_w as i32) / 2,
                (scr.height_in_pixels as i32 - phys_h as i32) / 2,
                phys_w,
                phys_h,
            )
        };
        let min_w = if resizable { phys_w.min(spx(340, ctx.scale) as u32) } else { dw };
        let min_h = if resizable { phys_h.min(spx(240, ctx.scale) as u32) } else { dh };
        let max_sz = if resizable { None } else { Some((dw, dh)) };
        let (x, y, w, h) = window_geom::clamp_to_workarea(ctx.conn, ctx.screen_num, dx, dy, dw, dh, min_w, min_h);
        let mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW;
        let created = window_geom::create_zero_flicker_window(
            ctx.conn,
            ctx.screen_num,
            x,
            y,
            w,
            h,
            min_w,
            min_h,
            max_sz,
            mask,
        )?;
        window_geom::set_window_title(ctx.conn, created.window, title);
        window_geom::set_wm_class(ctx.conn, created.window, "nfua-sysprop", "nfua-sysprop");
        if let Some(p) = parent {
            let _ = ctx.conn.change_property32(
                PropMode::REPLACE,
                created.window,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[p],
            );
        }
        let mut surf = ShmSurface::new(ctx.conn);
        surf.ensure_size(ctx.conn, w, h);
        Ok(Self {
            conn: ctx.conn,
            win: created.window,
            gc: created.gc,
            wm_delete: created.wm_delete_window,
            root: created.root,
            w,
            h,
            surf,
            geom_key: geom_key.map(String::from),
            scale: ctx.scale,
            store: ctx.geom_store,
        })
    }

    fn present(&self, depth: u8) {
        let _ = self.surf.present(self.conn, self.win, self.gc, depth);
    }

    fn map(&self) {
        let _ = self.conn.map_window(self.win);
        let _ = self.conn.flush();
    }

    fn is_delete(&self, ev: &Event) -> bool {
        if let Event::ClientMessage(cm) = ev {
            return cm.window == self.win
                && cm.format == 32
                && cm.data.as_data32()[0] == self.wm_delete;
        }
        false
    }
}

impl Drop for ModalWin<'_> {
    fn drop(&mut self) {
        if let Some(ref key) = self.geom_key {
            if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(self.conn, self.root, self.win) {
                let _ = self
                    .store
                    .save(key, SavedGeom::new(ox, oy, ow, oh, false, self.scale));
            }
        }
        let _ = self.conn.unmap_window(self.win);
        self.surf.release(self.conn);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.sync();
    }
}

fn root_pos_for(conn: &RustConnection, win: Window, local_x: i32, local_y: i32) -> (i32, i32) {
    let root = conn.setup().roots[0].root;
    if let Ok(c) = conn.translate_coordinates(win, root, local_x as i16, local_y as i16) {
        if let Ok(r) = c.reply() {
            return (r.dst_x as i32, r.dst_y as i32);
        }
    }
    (local_x, local_y)
}

// ---------------------------------------------------------------------------
// Message Dialog & Diff Dialog
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub enum MsgIcon {
    Info,
    Warning,
    Error,
}

#[allow(clippy::too_many_arguments)]
pub fn show_message_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    title: &str,
    body: &str,
    detail: Option<&str>,
    icon: MsgIcon,
    buttons: &[(&str, &str)],
    default_key: &str,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) -> Option<String> {
    let w_log = 450u32;
    let body_w = spx(356, ctx.scale);
    let mut h_px = spx(52, ctx.scale)
        + measure_wrapped_height(ctx.text, body, body_w, UI_FONT_LPX, ctx.scale, FontRole::UiRegular);
    if let Some(d) = detail {
        h_px += spx(10, ctx.scale)
            + measure_wrapped_height(ctx.text, d, body_w, UI_FONT_LPX, ctx.scale, FontRole::UiRegular);
    }
    h_px = h_px.max(spx(86, ctx.scale)) + spx(56, ctx.scale);
    let h_log = ((h_px as f32) / ctx.scale).ceil().max(156.0) as u32;

    let Ok(mut dlg) = ModalWin::create(ctx, parent, title, w_log, h_log, false, None) else {
        return None;
    };

    let mut hovered_btn: Option<usize> = None;
    let mut btn_rects: Vec<Rect> = Vec::new();

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 hovered_btn: Option<usize>,
                 btn_rects: &mut Vec<Rect>| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        let strip_h = spx(48, s);
        let body_h = h - strip_h;
        dlg.surf.clear(pal.dialog);

        let outer_pad = spx(12, s);
        let card_r = Rect::new(outer_pad, outer_pad, w - outer_pad * 2, (body_h - outer_pad * 2).max(spx(54, s)));
        draw_card(&mut dlg.surf, card_r.x, card_r.y, card_r.w, card_r.h, s, &pal.tok);

        let pad = spx(14, s);
        let isz = spx(32, s);
        match icon {
            MsgIcon::Info => palette::draw_info_icon(&mut dlg.surf, card_r.x + pad, card_r.y + pad, isz),
            MsgIcon::Warning => palette::draw_warning_icon(&mut dlg.surf, card_r.x + pad, card_r.y + pad, isz),
            MsgIcon::Error => palette::draw_error_icon(&mut dlg.surf, card_r.x + pad, card_r.y + pad, isz),
        }
        let tx = card_r.x + pad + isz + spx(12, s);
        let tw = (card_r.x + card_r.w - tx - pad).max(40);
        let mut cy = card_r.y + pad;
        cy += draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            tx,
            cy,
            tw,
            body,
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text,
        );
        if let Some(d) = detail {
            cy += spx(8, s);
            draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                tx,
                cy,
                tw,
                d,
                UI_FONT_LPX,
                s,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }

        draw_footer_bar(&mut dlg.surf, body_h, w, strip_h, s, pal);
        btn_rects.clear();
        let bh = spx(28, s);
        let gap = spx(8, s);
        let mut rx = w - outer_pad;
        let by = body_h + (strip_h - bh) / 2;
        let mut rects_rev = Vec::new();
        for &(k, lbl) in buttons.iter().rev() {
            let bw = (ctx.text.measure_width(lbl, UI_FONT_LPX, s, FontRole::UiBold) + spx(26, s))
                .max(spx(84, s));
            rx -= bw;
            rects_rev.push((k, lbl, Rect::new(rx, by, bw, bh)));
            rx -= gap;
        }
        rects_rev.reverse();
        for (i, (k, lbl, r)) in rects_rev.into_iter().enumerate() {
            draw_button(
                &mut dlg.surf,
                ctx.text,
                ctx.icons,
                r,
                lbl,
                s,
                pal,
                true,
                k == default_key,
                hovered_btn == Some(i),
                false,
                false,
            );
            btn_rects.push(r);
        }
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, hovered_btn, &mut btn_rects);
    dlg.map();
    paint(&mut dlg, ctx, hovered_btn, &mut btn_rects);

    while let Ok(ev) = ctx.conn.wait_for_event() {
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            return None;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, hovered_btn, &mut btn_rects);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let nh = btn_rects.iter().position(|r| r.contains(m.event_x as i32, m.event_y as i32));
                if nh != hovered_btn {
                    hovered_btn = nh;
                    ctx.cursors.set(
                        ctx.conn,
                        dlg.win,
                        if nh.is_some() { CursorKind::Pointer } else { CursorKind::Arrow },
                    );
                    paint(&mut dlg, ctx, hovered_btn, &mut btn_rects);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                if let Some(i) = btn_rects
                    .iter()
                    .position(|r| r.contains(bp.event_x as i32, bp.event_y as i32))
                {
                    return Some(buttons[i].0.to_string());
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    return None;
                }
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    return Some(default_key.to_string());
                }
            }
            Event::SelectionRequest(req) => {
                ctx.clip.handle_selection_request(ctx.conn, &req);
            }
            Event::SelectionClear(cl) => {
                ctx.clip.handle_selection_clear(&cl);
            }
            _ => {}
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn show_diff_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    title: &str,
    intro: &str,
    diff_text: &str,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let Ok(mut dlg) = ModalWin::create(ctx, parent, title, 580, 390, true, None) else {
        return;
    };
    let lines: Vec<String> = if diff_text.trim().is_empty() {
        vec![i18n::tr("(no change)").to_string()]
    } else {
        diff_text.lines().map(String::from).collect()
    };
    let mut scroll = 0usize;
    let mut sb_geom: Option<VScrollbar> = None;
    let mut sb_drag: Option<i32> = None;
    let mut sb_hover = false;
    let mut hover_close = false;
    let mut close_r = Rect::default();

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 scroll: usize,
                 sb_geom: &mut Option<VScrollbar>,
                 sb_dragging: bool,
                 sb_hover: bool,
                 hover_close: bool,
                 close_r: &mut Rect| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);
        let pad = spx(12, s);
        let mut cy = pad;
        cy += draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            pad,
            cy,
            w - pad * 2,
            intro,
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text,
        );
        cy += spx(10, s);
        let strip_h = spx(48, s);
        let box_r = Rect::new(pad, cy, w - pad * 2, (h - strip_h - pad - cy).max(spx(80, s)));
        let b = bdr_px(s);
        let rad = spx(10, s).min((box_r.w.min(box_r.h) / 2).max(0));
        fill_rounded_rect(&mut dlg.surf, box_r.x, box_r.y, box_r.w, box_r.h, rad, pal.field);
        stroke_rounded_rect(&mut dlg.surf, box_r.x, box_r.y, box_r.w, box_r.h, rad, b, pal.field_border);

        let (_, _, lh) = ctx.text.line_metrics(MONO_FONT_LPX, s, FontRole::Mono);
        let step = (lh + spx(3, s)).max(1);
        let inner_h = (box_r.h - spx(12, s)).max(step);
        let vis_lines = (inner_h / step).max(1) as usize;
        let max_scroll = lines.len().saturating_sub(vis_lines);
        let eff_scroll = scroll.min(max_scroll);
        let sb_w = spx(12, s);
        let track_h = (box_r.h - spx(8, s)).max(1);
        *sb_geom = VScrollbar::from_counts(
            box_r.x + box_r.w - b - sb_w - spx(3, s),
            box_r.y + spx(4, s),
            sb_w,
            track_h,
            vis_lines as i32,
            lines.len() as i32,
            eff_scroll as i32,
            VScrollbar::min_thumb_px(sb_w, track_h),
            sb_w.max(spx(16, s)).max(16),
        );
        let text_right = if sb_geom.is_some() {
            box_r.x + box_r.w - b - sb_w - spx(10, s)
        } else {
            box_r.x + box_r.w - spx(10, s)
        };
        let mut ly = box_r.y + spx(7, s);
        for ln in lines.iter().skip(eff_scroll) {
            if ly + step > box_r.y + box_r.h - spx(5, s) {
                break;
            }
            let col = if ln.starts_with('+') && !ln.starts_with("+++") {
                pal.diff_add
            } else if ln.starts_with('-') && !ln.starts_with("---") {
                pal.diff_del
            } else {
                pal.mono
            };
            let base = ctx.text.optical_baseline_y(ly, step, MONO_FONT_LPX, s, FontRole::Mono);
            dlg.surf.draw_text(
                ctx.text,
                box_r.x + spx(10, s),
                base,
                text_right,
                ln,
                MONO_FONT_LPX,
                s,
                FontRole::Mono,
                col,
            );
            ly += step;
        }
        if let Some(sb) = *sb_geom {
            draw_pill_scrollbar(&mut dlg.surf, &sb, sb_dragging, sb_hover, s, pal);
        }

        draw_footer_bar(&mut dlg.surf, h - strip_h, w, strip_h, s, pal);
        let close_lbl = i18n::tr("Close");
        let bw = (ctx.text.measure_width(close_lbl, UI_FONT_LPX, s, FontRole::UiBold) + spx(26, s))
            .max(spx(88, s));
        let bh = spx(28, s);
        *close_r = Rect::new(w - pad - bw, h - strip_h + (strip_h - bh) / 2, bw, bh);
        draw_button(
            &mut dlg.surf,
            ctx.text,
            ctx.icons,
            *close_r,
            close_lbl,
            s,
            pal,
            true,
            true,
            hover_close,
            false,
            false,
        );
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, scroll, &mut sb_geom, false, sb_hover, hover_close, &mut close_r);
    dlg.map();
    paint(&mut dlg, ctx, scroll, &mut sb_geom, false, sb_hover, hover_close, &mut close_r);

    while let Ok(ev) = ctx.conn.wait_for_event() {
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, scroll, &mut sb_geom, sb_drag.is_some(), sb_hover, hover_close, &mut close_r);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::ConfigureNotify(cn) if cn.window == dlg.win => {
                let nw = cn.width as u32;
                let nh = cn.height as u32;
                if (nw, nh) != (dlg.w, dlg.h) {
                    dlg.w = nw;
                    dlg.h = nh;
                    dlg.surf.ensure_size(ctx.conn, nw, nh);
                    paint(&mut dlg, ctx, scroll, &mut sb_geom, sb_drag.is_some(), sb_hover, hover_close, &mut close_r);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (mx, my) = (m.event_x as i32, m.event_y as i32);
                if let (Some(grab), Some(sb)) = (sb_drag, sb_geom) {
                    let ns = sb.drag_scroll(my, grab).max(0) as usize;
                    if ns != scroll {
                        scroll = ns;
                        paint(&mut dlg, ctx, scroll, &mut sb_geom, true, true, hover_close, &mut close_r);
                    }
                    continue;
                }
                let hc = close_r.contains(mx, my);
                let hs = sb_geom.is_some_and(|sb| sb.hit_track(mx, my));
                if hc != hover_close || hs != sb_hover {
                    hover_close = hc;
                    sb_hover = hs;
                    paint(&mut dlg, ctx, scroll, &mut sb_geom, false, sb_hover, hover_close, &mut close_r);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                if sb_drag.take().is_some() {
                    sb_hover = sb_geom.is_some_and(|sb| sb.hit_track(br.event_x as i32, br.event_y as i32));
                    paint(&mut dlg, ctx, scroll, &mut sb_geom, false, sb_hover, hover_close, &mut close_r);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                if bp.detail == 1 {
                    if let Some(sb) = sb_geom {
                        if let Some((grab, jump)) = sb.on_press(mx, my) {
                            sb_drag = Some(grab);
                            sb_hover = true;
                            if let Some(ns) = jump {
                                scroll = ns.max(0) as usize;
                            }
                            paint(&mut dlg, ctx, scroll, &mut sb_geom, true, true, hover_close, &mut close_r);
                            continue;
                        }
                    }
                    if close_r.contains(mx, my) {
                        break;
                    }
                }
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    let max_sc = sb_geom.map(|sb| sb.max_scroll as usize).unwrap_or(0);
                    if dir > 0 {
                        scroll = scroll.saturating_sub(1);
                    } else {
                        scroll = (scroll + 1).min(max_sc);
                    }
                    paint(&mut dlg, ctx, scroll, &mut sb_geom, sb_drag.is_some(), sb_hover, hover_close, &mut close_r);
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE || sym == XK_RETURN || sym == XK_KP_ENTER {
                    break;
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Red Warning Dialog (typed confirmation + console recovery box)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn show_red_warning_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    title: &str,
    heading: &str,
    body: &str,
    points: &[String],
    typed: Option<&str>,
    recovery: Option<&str>,
    go_label: &str,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) -> bool {
    let w_log = 500u32;
    let body_w = spx(448, ctx.scale);
    let mut h_px = spx(74, ctx.scale)
        + spx(24, ctx.scale)
        + measure_wrapped_height(ctx.text, body, body_w, UI_FONT_LPX, ctx.scale, FontRole::UiRegular);
    for pt in points {
        h_px += spx(6, ctx.scale)
            + measure_wrapped_height(
                ctx.text,
                &format!("•  {pt}"),
                body_w,
                UI_FONT_LPX,
                ctx.scale,
                FontRole::UiRegular,
            );
    }
    if let Some(rec) = recovery {
        h_px += spx(36, ctx.scale)
            + measure_wrapped_height(ctx.text, rec, body_w - spx(20, ctx.scale), MONO_FONT_LPX, ctx.scale, FontRole::Mono);
    }
    if typed.is_some() {
        h_px += spx(64, ctx.scale);
    }
    h_px += spx(68, ctx.scale);
    let h_log = ((h_px as f32) / ctx.scale).ceil().clamp(240.0, 640.0) as u32;

    let Ok(mut dlg) = ModalWin::create(ctx, parent, title, w_log, h_log, false, None) else {
        return false;
    };

    let mut typed_in = TextInputState::new("", 128);
    let mut go_r = Rect::default();
    let mut cancel_r = Rect::default();
    let mut edit_r = Rect::default();
    let mut hover_id: Option<u8> = None;

    let can_go = |typed_in: &TextInputState| -> bool {
        match typed {
            Some(want) => typed_in.text.trim() == want,
            None => true,
        }
    };

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 typed_in: &TextInputState,
                 hover_id: Option<u8>,
                 go_r: &mut Rect,
                 cancel_r: &mut Rect,
                 edit_r: &mut Rect| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        let strip_h = spx(48, s);
        let head_h = spx(50, s);
        let pad = spx(12, s);
        dlg.surf.clear(pal.dialog);
        dlg.surf.fill_rect(0, 0, w, head_h, pal.warn_head);

        let isz = spx(24, s);
        palette::draw_warning_icon(&mut dlg.surf, pad + spx(2, s), (head_h - isz) / 2, isz);
        let head_base = ctx.text.optical_baseline_y(0, head_h, TITLE_FONT_LPX, s, FontRole::UiBold);
        dlg.surf.draw_text(
            ctx.text,
            pad + isz + spx(12, s),
            head_base,
            w - pad,
            heading,
            TITLE_FONT_LPX,
            s,
            FontRole::UiBold,
            pal.warn_head_text,
        );

        let body_card = Rect::new(
            pad,
            head_h + pad,
            w - pad * 2,
            (h - strip_h - head_h - pad * 2).max(spx(80, s)),
        );
        draw_card(&mut dlg.surf, body_card.x, body_card.y, body_card.w, body_card.h, s, &pal.tok);

        let in_pad = spx(14, s);
        let mut cy = body_card.y + spx(12, s);
        let bx = body_card.x + in_pad;
        let bw = body_card.w - in_pad * 2;
        cy += draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            bx,
            cy,
            bw,
            body,
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text,
        );
        for pt in points {
            cy += spx(6, s);
            cy += draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                bx,
                cy,
                bw,
                &format!("•  {pt}"),
                UI_FONT_LPX,
                s,
                FontRole::UiRegular,
                pal.text,
            );
        }
        if let Some(rec) = recovery {
            cy += spx(10, s);
            let undo_lbl = i18n::tr("To undo it from a text console (Ctrl+Alt+F3):");
            let rh1 = measure_wrapped_height(
                ctx.text,
                undo_lbl,
                bw - spx(20, s),
                UI_FONT_LPX,
                s,
                FontRole::UiRegular,
            );
            let rh2 = measure_wrapped_height(ctx.text, rec, bw - spx(20, s), MONO_FONT_LPX, s, FontRole::Mono);
            let box_h = rh1 + rh2 + spx(18, s);
            let rb = Rect::new(bx, cy, bw, box_h);
            let r_rad = spx(8, s).min((rb.w.min(rb.h) / 2).max(0));
            fill_rounded_rect(&mut dlg.surf, rb.x, rb.y, rb.w, rb.h, r_rad, pal.warn_bg);
            stroke_rounded_rect(&mut dlg.surf, rb.x, rb.y, rb.w, rb.h, r_rad, bdr_px(s), pal.warn_line);
            let mut ry = rb.y + spx(8, s);
            ry += draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                rb.x + spx(10, s),
                ry,
                rb.w - spx(20, s),
                undo_lbl,
                UI_FONT_LPX,
                s,
                FontRole::UiBold,
                pal.text,
            );
            ry += spx(4, s);
            draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                rb.x + spx(10, s),
                ry,
                rb.w - spx(20, s),
                rec,
                MONO_FONT_LPX,
                s,
                FontRole::Mono,
                pal.mono,
            );
            cy += box_h;
        }
        if let Some(want) = typed {
            cy += spx(12, s);
            let type_prompt = i18n::tr("Type {0} to confirm:").replace("{0}", want);
            cy += draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                bx,
                cy,
                bw,
                &type_prompt,
                UI_FONT_LPX,
                s,
                FontRole::UiBold,
                pal.text,
            );
            cy += spx(5, s);
            *edit_r = Rect::new(bx, cy, bw, spx(28, s));
            draw_text_input(&mut dlg.surf, ctx.text, *edit_r, typed_in, true, hover_id == Some(3), s, pal);
        }

        draw_footer_bar(&mut dlg.surf, h - strip_h, w, strip_h, s, pal);
        let bh = spx(28, s);
        let by = h - strip_h + (strip_h - bh) / 2;
        let cancel_lbl = i18n::tr("Cancel");
        let cw = (ctx.text.measure_width(cancel_lbl, UI_FONT_LPX, s, FontRole::UiBold) + spx(26, s))
            .max(spx(88, s));
        let gw = (ctx.text.measure_width(go_label, UI_FONT_LPX, s, FontRole::UiBold) + spx(44, s))
            .max(spx(110, s));
        *cancel_r = Rect::new(w - pad - cw, by, cw, bh);
        *go_r = Rect::new(cancel_r.x - spx(8, s) - gw, by, gw, bh);
        draw_button_styled(
            &mut dlg.surf,
            ctx.text,
            ctx.icons,
            *go_r,
            go_label,
            ButtonStyle::Danger,
            s,
            pal,
            can_go(typed_in),
            hover_id == Some(1),
            false,
            true,
        );
        draw_button_styled(
            &mut dlg.surf,
            ctx.text,
            ctx.icons,
            *cancel_r,
            cancel_lbl,
            ButtonStyle::Primary,
            s,
            pal,
            true,
            hover_id == Some(2),
            false,
            false,
        );
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);
    dlg.map();
    paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);

    while let Ok(ev) = ctx.conn.wait_for_event() {
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            return false;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                let nh = if go_r.contains(x, y) {
                    Some(1)
                } else if cancel_r.contains(x, y) {
                    Some(2)
                } else if typed.is_some() && edit_r.contains(x, y) {
                    Some(3)
                } else {
                    None
                };
                if nh != hover_id {
                    hover_id = nh;
                    ctx.cursors.set(
                        ctx.conn,
                        dlg.win,
                        match nh {
                            Some(1) if can_go(&typed_in) => CursorKind::Pointer,
                            Some(2) => CursorKind::Pointer,
                            Some(3) => CursorKind::Text,
                            _ => CursorKind::Arrow,
                        },
                    );
                    paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if bp.detail == 1 {
                    if go_r.contains(x, y) && can_go(&typed_in) {
                        return true;
                    }
                    if cancel_r.contains(x, y) {
                        return false;
                    }
                    if typed.is_some() && edit_r.contains(x, y) {
                        typed_in.place_cursor_from_x(x, edit_r, ctx.text, ctx.scale, bp.state.contains(KeyButMask::SHIFT));
                        paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);
                    }
                } else if bp.detail == 3 && typed.is_some() && edit_r.contains(x, y) {
                    let (rx, ry) = root_pos_for(ctx.conn, dlg.win, x, y);
                    if typed_in.show_context_menu(
                        ctx.conn,
                        ctx.screen_num,
                        dlg.win,
                        ctx.text,
                        ctx.icons,
                        ctx.clip,
                        rx,
                        ry,
                        ctx.scale,
                        ctx.pal.light,
                    ) {
                        paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    return false;
                }
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    return typed.is_some() && can_go(&typed_in);
                }
                if typed.is_some() && typed_in.handle_key(&kp, ctx.keys, ctx.clip, ctx.conn, dlg.win) {
                    paint(&mut dlg, ctx, &typed_in, hover_id, &mut go_r, &mut cancel_r, &mut edit_r);
                }
            }
            Event::SelectionRequest(req) => {
                ctx.clip.handle_selection_request(ctx.conn, &req);
            }
            Event::SelectionClear(cl) => {
                ctx.clip.handle_selection_clear(&cl);
            }
            _ => {}
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Environment Variables Dialog (`--env`) + EditVar + ListEdit + Sources
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn show_edit_var_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    scope: &str,
    init_name: &str,
    init_val: &str,
    is_new: bool,
    taken: &[String],
    name_readonly: bool,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) -> Option<(String, String)> {
    let title = match (is_new, scope == "user") {
        (true, true) => i18n::tr("New User Variable"),
        (true, false) => i18n::tr("New System Variable"),
        (false, true) => i18n::tr("Edit User Variable"),
        (false, false) => i18n::tr("Edit System Variable"),
    };
    let Ok(mut dlg) = ModalWin::create(ctx, parent, title, 480, 214, false, None) else {
        return None;
    };
    let mut name_in = TextInputState::new(init_name, 255);
    name_in.read_only = name_readonly;
    let mut val_in = TextInputState::new(init_val, rules::MAX_VALUE);
    let mut focus_field = if init_name.is_empty() && !name_readonly { 0u8 } else { 1u8 };

    let mut name_r = Rect::default();
    let mut val_r = Rect::default();
    let mut ok_r = Rect::default();
    let mut cancel_r = Rect::default();
    let mut hovered: Option<u8> = None;

    let result_val = |v: &str| -> String {
        if scope == "user" {
            envd::percent_to_template(v)
        } else {
            v.to_string()
        }
    };

    let validate = |n_str: &str, v_str: &str| -> (bool, String) {
        let n = n_str.trim();
        let v = result_val(v_str);
        if n.is_empty() || v.is_empty() {
            return (false, String::new());
        }
        if !rules::name_ok(n) {
            return (
                false,
                i18n::tr("A variable name has letters, digits and _ only, and does not start with a digit.").into(),
            );
        }
        if taken.iter().any(|t| t == n) {
            return (
                false,
                i18n::tr("{0} already exists: use Edit.").replace("{0}", n),
            );
        }
        if scope == "system" {
            if let Err(e) = rules::check_system_value(n, &v) {
                return (false, e);
            }
        }
        (true, String::new())
    };

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 name_in: &TextInputState,
                 val_in: &TextInputState,
                 focus_field: u8,
                 hovered: Option<u8>,
                 name_r: &mut Rect,
                 val_r: &mut Rect,
                 ok_r: &mut Rect,
                 cancel_r: &mut Rect| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        let strip_h = spx(48, s);
        let pad = spx(12, s);
        dlg.surf.clear(pal.dialog);

        let card_r = Rect::new(pad, pad, w - pad * 2, (h - strip_h - pad * 2).max(spx(80, s)));
        let inner = draw_section_card(&mut dlg.surf, ctx.text, card_r, title, None, s, pal, true);

        let n_lbl = i18n::tr("Variable name:");
        let v_lbl = i18n::tr("Variable value:");
        let lbl_w = ctx
            .text
            .measure_width(n_lbl, UI_FONT_LPX, s, FontRole::UiRegular)
            .max(ctx.text.measure_width(v_lbl, UI_FONT_LPX, s, FontRole::UiRegular))
            .saturating_add(spx(10, s))
            .max(spx(102, s))
            .min(inner.w / 2);
        let fld_h = spx(28, s);
        let mut cy = inner.y;

        *name_r = Rect::new(inner.x + lbl_w, cy, inner.w - lbl_w, fld_h);
        let name_base = ctx.text.optical_baseline_y(cy, fld_h, UI_FONT_LPX, s, FontRole::UiRegular);
        dlg.surf.draw_text(
            ctx.text,
            inner.x,
            name_base,
            name_r.x - spx(6, s),
            n_lbl,
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text_dim,
        );
        draw_text_input(&mut dlg.surf, ctx.text, *name_r, name_in, focus_field == 0, hovered == Some(3), s, pal);

        cy += fld_h + spx(10, s);
        *val_r = Rect::new(inner.x + lbl_w, cy, inner.w - lbl_w, fld_h);
        let val_base = ctx.text.optical_baseline_y(cy, fld_h, UI_FONT_LPX, s, FontRole::UiRegular);
        dlg.surf.draw_text(
            ctx.text,
            inner.x,
            val_base,
            val_r.x - spx(6, s),
            v_lbl,
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text_dim,
        );
        draw_text_input(&mut dlg.surf, ctx.text, *val_r, val_in, focus_field == 1, hovered == Some(4), s, pal);

        cy += fld_h + spx(10, s);
        let hint = if scope == "user" {
            i18n::tr("Use ${NAME} (or %NAME%) for another variable's value; $$ for a dollar sign.")
        } else {
            i18n::tr("A system variable is read by the sign-in as it is: no $, quotes or backslashes.")
        };
        let (ok_en, prob) = validate(&name_in.text, &val_in.text);
        let (foot_msg, foot_col) = if !prob.is_empty() {
            (prob.as_str(), pal.error_text)
        } else {
            (hint, pal.text_dim)
        };
        draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            inner.x,
            cy,
            inner.w,
            foot_msg,
            SUB_FONT_LPX,
            s,
            FontRole::UiRegular,
            foot_col,
        );

        draw_footer_bar(&mut dlg.surf, h - strip_h, w, strip_h, s, pal);
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let bw = ctx
            .text
            .measure_width(ok_lbl, UI_FONT_LPX, s, FontRole::UiBold)
            .max(ctx.text.measure_width(cancel_lbl, UI_FONT_LPX, s, FontRole::UiRegular))
            .saturating_add(spx(26, s))
            .max(spx(86, s));
        let bh = spx(28, s);
        let by = h - strip_h + (strip_h - bh) / 2;
        *cancel_r = Rect::new(w - pad - bw, by, bw, bh);
        *ok_r = Rect::new(cancel_r.x - spx(8, s) - bw, by, bw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *ok_r, ok_lbl, s, pal, ok_en, true, hovered == Some(1), false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *cancel_r, cancel_lbl, s, pal, true, false, hovered == Some(2), false, false);
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
    dlg.map();
    paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);

    while let Ok(ev) = ctx.conn.wait_for_event() {
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            return None;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                let nh = if ok_r.contains(x, y) {
                    Some(1)
                } else if cancel_r.contains(x, y) {
                    Some(2)
                } else if name_r.contains(x, y) {
                    Some(3)
                } else if val_r.contains(x, y) {
                    Some(4)
                } else {
                    None
                };
                if nh != hovered {
                    hovered = nh;
                    ctx.cursors.set(
                        ctx.conn,
                        dlg.win,
                        match nh {
                            Some(1) | Some(2) => CursorKind::Pointer,
                            Some(3) | Some(4) => CursorKind::Text,
                            _ => CursorKind::Arrow,
                        },
                    );
                    paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if bp.detail == 1 {
                    if ok_r.contains(x, y) && validate(&name_in.text, &val_in.text).0 {
                        return Some((name_in.text.trim().to_string(), result_val(&val_in.text)));
                    }
                    if cancel_r.contains(x, y) {
                        return None;
                    }
                    if name_r.contains(x, y) {
                        focus_field = 0;
                        name_in.place_cursor_from_x(x, name_r, ctx.text, ctx.scale, bp.state.contains(KeyButMask::SHIFT));
                        paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                    } else if val_r.contains(x, y) {
                        focus_field = 1;
                        val_in.place_cursor_from_x(x, val_r, ctx.text, ctx.scale, bp.state.contains(KeyButMask::SHIFT));
                        paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                    }
                } else if bp.detail == 3 {
                    let (rx, ry) = root_pos_for(ctx.conn, dlg.win, x, y);
                    let changed = if name_r.contains(x, y) {
                        focus_field = 0;
                        name_in.show_context_menu(ctx.conn, ctx.screen_num, dlg.win, ctx.text, ctx.icons, ctx.clip, rx, ry, ctx.scale, ctx.pal.light)
                    } else if val_r.contains(x, y) {
                        focus_field = 1;
                        val_in.show_context_menu(ctx.conn, ctx.screen_num, dlg.win, ctx.text, ctx.icons, ctx.clip, rx, ry, ctx.scale, ctx.pal.light)
                    } else {
                        false
                    };
                    if changed {
                        paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    return None;
                }
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    if validate(&name_in.text, &val_in.text).0 {
                        return Some((name_in.text.trim().to_string(), result_val(&val_in.text)));
                    }
                    continue;
                }
                if sym == nfua_common_rs::shm_surface::XK_TAB {
                    focus_field = 1 - focus_field;
                    paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                    continue;
                }
                let chg = if focus_field == 0 {
                    name_in.handle_key(&kp, ctx.keys, ctx.clip, ctx.conn, dlg.win)
                } else {
                    val_in.handle_key(&kp, ctx.keys, ctx.clip, ctx.conn, dlg.win)
                };
                if chg {
                    paint(&mut dlg, ctx, &name_in, &val_in, focus_field, hovered, &mut name_r, &mut val_r, &mut ok_r, &mut cancel_r);
                }
            }
            Event::SelectionRequest(req) => {
                ctx.clip.handle_selection_request(ctx.conn, &req);
            }
            Event::SelectionClear(cl) => ctx.clip.handle_selection_clear(&cl),
            _ => {}
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn show_list_edit_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    scope: &str,
    var_name: &str,
    template: &str,
    session: &HashMap<String, String>,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) -> Option<String> {
    let Ok(mut dlg) = ModalWin::create(ctx, parent, i18n::tr("Edit environment variable"), 500, 420, true, None) else {
        return None;
    };
    let marker = format!("${{{var_name}}}");
    let parse_parts = |tpl: &str| -> Vec<String> {
        let mut out = Vec::new();
        let braceless = format!("${var_name}");
        for p in tpl.split(':') {
            if p == marker || p == braceless {
                out.push(marker.clone());
            } else if !p.is_empty() {
                out.push(p.to_string());
            }
        }
        if scope == "user" && var_name == "PATH" && !out.iter().any(|x| x == &marker) {
            out.insert(0, marker.clone());
        }
        out
    };

    let mut entries = parse_parts(template);
    let mut tbl = TableState {
        selected: if entries.is_empty() { None } else { Some(0) },
        ..TableState::default()
    };
    let mut table_r = Rect::default();
    let mut btns: Vec<(&'static str, Rect, bool)> = Vec::new();
    let mut hovered_btn: Option<usize> = None;

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 entries: &[String],
                 tbl: &TableState,
                 hovered_btn: Option<usize>,
                 table_r: &mut Rect,
                 btns: &mut Vec<(&'static str, Rect, bool)>| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);

        let pad = spx(12, s);
        let side_specs: &[(&str, &str)] = &[
            ("new", i18n::tr("New")),
            ("edit", i18n::tr("Edit")),
            ("delete", i18n::tr("Delete")),
            ("up", i18n::tr("Move Up")),
            ("down", i18n::tr("Move Down")),
            ("text", i18n::tr("Edit text...")),
        ];
        let mut btn_col_w = spx(106, s);
        for &(_, lbl) in side_specs {
            btn_col_w = btn_col_w.max(ctx.text.measure_width(lbl, UI_FONT_LPX, s, FontRole::UiRegular) + spx(26, s));
        }
        btn_col_w = btn_col_w.min((w / 2).max(spx(106, s)));
        let strip_h = spx(48, s);
        let card_r = Rect::new(pad, pad, w - pad * 2, (h - strip_h - pad * 2).max(spx(140, s)));
        let inner = draw_section_card(&mut dlg.surf, ctx.text, card_r, var_name, None, s, pal, true);
        let note_h = spx(32, s);
        *table_r = Rect::new(inner.x, inner.y, inner.w - spx(12, s) - btn_col_w, (inner.h - note_h).max(spx(90, s)));

        let rows: Vec<TableRowData> = entries
            .iter()
            .map(|e| {
                if e == &marker {
                    let n = session
                        .get(var_name)
                        .map(|v| v.split(':').filter(|p| !p.is_empty()).count())
                        .unwrap_or(0);
                    let cell = if i18n::is_uk() {
                        let noun = i18n::uk_plural(n, "тека", "теки", "тек");
                        format!("{marker}   (система + вхід: {n} {noun})")
                    } else if n == 1 {
                        i18n::tr("{0}   (system + sign-in: 1 folder)").replace("{0}", &marker)
                    } else {
                        i18n::tr("{0}   (system + sign-in: {1} folders)")
                            .replace("{0}", &marker)
                            .replace("{1}", &n.to_string())
                    };
                    TableRowData {
                        cells: vec![cell],
                        disabled: true,
                        icon: None,
                    }
                } else {
                    TableRowData {
                        cells: vec![e.clone()],
                        disabled: false,
                        icon: None,
                    }
                }
            })
            .collect();
        draw_table(&mut dlg.surf, ctx.text, *table_r, &[], &[320], &rows, tbl, s, pal);

        let sel_idx = tbl.selected;
        let is_marker = sel_idx.and_then(|i| entries.get(i)).map(|e| e == &marker).unwrap_or(false);
        let has_sel = sel_idx.is_some();

        btns.clear();
        let bx = table_r.x + table_r.w + spx(12, s);
        let bh = spx(28, s);
        let gap = spx(6, s);
        let mut by = inner.y;
        let specs: &[(&str, &str, bool, bool)] = &[
            ("new", side_specs[0].1, true, false),
            ("edit", side_specs[1].1, has_sel && !is_marker, false),
            ("delete", side_specs[2].1, has_sel && !is_marker, true),
            ("up", side_specs[3].1, sel_idx.map(|i| i > 0).unwrap_or(false), false),
            ("down", side_specs[4].1, sel_idx.map(|i| i + 1 < entries.len()).unwrap_or(false), true),
            ("text", side_specs[5].1, true, false),
        ];
        for (i, &(k, lbl, en, extra_gap)) in specs.iter().enumerate() {
            let r = Rect::new(bx, by, btn_col_w, bh);
            draw_button(&mut dlg.surf, ctx.text, ctx.icons, r, lbl, s, pal, en, false, hovered_btn == Some(i), false, false);
            btns.push((k, r, en));
            by += bh + gap + if extra_gap { spx(10, s) } else { 0 };
        }

        let note = if scope == "user" && var_name == "PATH" {
            i18n::tr("Folders below the greyed row are searched after the system's.").to_string()
        } else if scope == "system" && var_name == "PATH" {
            let missing: Vec<&str> = rules::ESSENTIAL_PATH
                .iter()
                .copied()
                .filter(|e| !entries.iter().any(|x| x.trim_end_matches('/') == *e))
                .collect();
            if !missing.is_empty() {
                i18n::tr("Missing: {0}. Without them the sign-in, sudo and most commands are not found.")
                    .replace("{0}", &missing.join(", "))
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        if !note.is_empty() {
            draw_wrapped_text(
                &mut dlg.surf,
                ctx.text,
                inner.x,
                table_r.y + table_r.h + spx(8, s),
                inner.w,
                &note,
                SUB_FONT_LPX,
                s,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }

        draw_footer_bar(&mut dlg.surf, h - strip_h, w, strip_h, s, pal);
        let ok_en = entries.iter().any(|e| !e.trim().is_empty());
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let bw = ctx
            .text
            .measure_width(ok_lbl, UI_FONT_LPX, s, FontRole::UiBold)
            .max(ctx.text.measure_width(cancel_lbl, UI_FONT_LPX, s, FontRole::UiRegular))
            .saturating_add(spx(26, s))
            .max(spx(86, s));
        let sy = h - strip_h + (strip_h - bh) / 2;
        let cancel_r = Rect::new(w - pad - bw, sy, bw, bh);
        let ok_r = Rect::new(cancel_r.x - spx(8, s) - bw, sy, bw, bh);
        let ok_idx = btns.len();
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, ok_r, ok_lbl, s, pal, ok_en, true, hovered_btn == Some(ok_idx), false, false);
        btns.push(("ok", ok_r, ok_en));
        let can_idx = btns.len();
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, cancel_r, cancel_lbl, s, pal, true, false, hovered_btn == Some(can_idx), false, false);
        btns.push(("cancel", cancel_r, true));
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
    dlg.map();
    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);

    let mut enter_click: Option<Event> = None;
    let mut last_row_click: Option<(&'static str, usize, u32)> = None;
    loop {
        let ev = match enter_click.take() {
            Some(ev) => ev,
            None => {
                let Ok(ev) = ctx.conn.wait_for_event() else { break };
                ev
            }
        };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            return None;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                if tbl.sb_drag.is_some() {
                    if tbl.sb_motion(table_r, false, entries.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                    }
                    continue;
                }
                let sb_changed = tbl.sb_motion(table_r, false, entries.len(), ctx.scale, x, y);
                let nh = btns.iter().position(|(_, r, _)| r.contains(x, y));
                if nh != hovered_btn || sb_changed {
                    hovered_btn = nh;
                    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                if tbl.sb_release(br.event_x as i32, br.event_y as i32) {
                    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    let vis = tbl.visible_count(table_r, false, ctx.scale);
                    tbl.scroll_by(if dir > 0 { -1 } else { 1 }, entries.len(), vis);
                    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                    continue;
                }
                if bp.detail != 1 {
                    continue;
                }
                if tbl.sb_press(table_r, false, entries.len(), ctx.scale, x, y) {
                    paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                    continue;
                }
                if table_r.contains(x, y) {
                    if let Some(r) = tbl.row_at(table_r, y, false, ctx.scale) {
                        if r < entries.len() {
                            tbl.selected = Some(r);
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                            // Double-click an entry = Edit (when the Edit button allows it).
                            if is_double_click(last_row_click, ("list", r, bp.time)) {
                                last_row_click = None;
                                if let Some(&(_, er, true)) = btns.iter().find(|(k, _, _)| *k == "edit") {
                                    enter_click = Some(click_at_center(dlg.win, er, bp.time));
                                }
                            } else {
                                last_row_click = Some(("list", r, bp.time));
                            }
                        }
                    }
                    continue;
                }
                if let Some((k, _, en)) = btns.iter().find(|(_, r, _)| r.contains(x, y)).copied() {
                    if !en {
                        continue;
                    }
                    match k {
                        "ok" => {
                            let joined: Vec<&str> = entries
                                .iter()
                                .map(|s| s.trim())
                                .filter(|s| !s.is_empty())
                                .collect();
                            return Some(joined.join(":"));
                        }
                        "cancel" => return None,
                        "new" => {
                            if let Some((_, val)) = show_edit_var_dialog(
                                ctx,
                                Some(dlg.win),
                                scope,
                                var_name,
                                "",
                                false,
                                &[],
                                true,
                                &mut |_| {},
                            ) {
                                let at = tbl.selected.map(|i| i + 1).unwrap_or(entries.len()).min(entries.len());
                                entries.insert(at, val);
                                tbl.selected = Some(at);
                            }
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                        }
                        "edit" => {
                            if let Some(idx) = tbl.selected {
                                if let Some(cur) = entries.get(idx).cloned() {
                                    if cur != marker {
                                        if let Some((_, val)) = show_edit_var_dialog(
                                            ctx,
                                            Some(dlg.win),
                                            scope,
                                            var_name,
                                            &cur,
                                            false,
                                            &[],
                                            true,
                                            &mut |_| {},
                                        ) {
                                            entries[idx] = val;
                                        }
                                    }
                                }
                            }
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                        }
                        "delete" => {
                            if let Some(idx) = tbl.selected {
                                if entries.get(idx).map(|e| e != &marker).unwrap_or(false) {
                                    entries.remove(idx);
                                    tbl.selected = if entries.is_empty() {
                                        None
                                    } else {
                                        Some(idx.min(entries.len() - 1))
                                    };
                                }
                            }
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                        }
                        "up" => {
                            if let Some(idx) = tbl.selected {
                                if idx > 0 {
                                    entries.swap(idx, idx - 1);
                                    tbl.selected = Some(idx - 1);
                                }
                            }
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                        }
                        "down" => {
                            if let Some(idx) = tbl.selected {
                                if idx + 1 < entries.len() {
                                    entries.swap(idx, idx + 1);
                                    tbl.selected = Some(idx + 1);
                                }
                            }
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                        }
                        "text" => {
                            let cur_tpl = entries.join(":");
                            if let Some((_, val)) = show_edit_var_dialog(
                                ctx,
                                Some(dlg.win),
                                scope,
                                var_name,
                                &cur_tpl,
                                false,
                                &[],
                                true,
                                &mut |_| {},
                            ) {
                                entries = parse_parts(&val);
                                tbl.selected = if entries.is_empty() { None } else { Some(0) };
                            }
                            paint(&mut dlg, ctx, &entries, &tbl, hovered_btn, &mut table_r, &mut btns);
                        }
                        _ => {}
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    return None;
                }
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    if let Some(&(_, r, true)) = btns.iter().find(|(k, _, _)| *k == "ok") {
                        enter_click = Some(click_at_center(dlg.win, r, kp.time));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn show_sources_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    session: &HashMap<String, String>,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let Ok(mut dlg) = ModalWin::create(ctx, parent, i18n::tr("Variables of this session"), 760, 480, true, None) else {
        return;
    };
    let src_map = envd::sources(session);
    let rows: Vec<TableRowData> = rules::session_source_rows(session, &src_map)
        .into_iter()
        .map(|(k, val, from)| TableRowData {
            cells: vec![k, val, i18n::source_list_tr(&from)],
            disabled: false,
            icon: None,
        })
        .collect();
    let mut tbl = TableState::default();
    let mut table_r = Rect::default();
    let mut close_r = Rect::default();
    let mut hover_close = false;

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 tbl: &TableState,
                 hover_close: bool,
                 table_r: &mut Rect,
                 close_r: &mut Rect| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);
        let pad = spx(12, s);
        let mut cy = pad;
        cy += draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            pad,
            cy,
            w - pad * 2,
            i18n::tr("Every variable programs started from the desktop get now, and the files or programs that set it. Greyed in the lists = set by the sign-in or another app."),
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text_dim,
        );
        cy += spx(10, s);
        let strip_h = spx(48, s);
        let card_r = Rect::new(pad, cy, w - pad * 2, (h - strip_h - pad - cy).max(spx(120, s)));
        let inner = draw_section_card(&mut dlg.surf, ctx.text, card_r, i18n::tr("Active Session Variables"), None, s, pal, true);
        *table_r = inner;
        draw_table(
            &mut dlg.surf,
            ctx.text,
            *table_r,
            &[i18n::tr("Variable"), i18n::tr("Value"), i18n::tr("Comes from")],
            &[190, 260, 250],
            &rows,
            tbl,
            s,
            pal,
        );
        draw_footer_bar(&mut dlg.surf, h - strip_h, w, strip_h, s, pal);
        let close_lbl = i18n::tr("Close");
        let bw = (ctx.text.measure_width(close_lbl, UI_FONT_LPX, s, FontRole::UiBold) + spx(26, s))
            .max(spx(88, s));
        let bh = spx(28, s);
        *close_r = Rect::new(w - pad - bw, h - strip_h + (strip_h - bh) / 2, bw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *close_r, close_lbl, s, pal, true, true, hover_close, false, false);
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
    dlg.map();
    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);

    while let Ok(ev) = ctx.conn.wait_for_event() {
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::ConfigureNotify(cn) if cn.window == dlg.win => {
                let (nw, nh) = (cn.width as u32, cn.height as u32);
                if (nw, nh) != (dlg.w, dlg.h) {
                    dlg.w = nw;
                    dlg.h = nh;
                    dlg.surf.ensure_size(ctx.conn, nw, nh);
                    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                if tbl.sb_drag.is_some() {
                    if tbl.sb_motion(table_r, true, rows.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                    }
                    continue;
                }
                let sb_changed = tbl.sb_motion(table_r, true, rows.len(), ctx.scale, x, y);
                let hc = close_r.contains(x, y);
                if hc != hover_close || sb_changed {
                    hover_close = hc;
                    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                if tbl.sb_release(br.event_x as i32, br.event_y as i32) {
                    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    let vis = tbl.visible_count(table_r, true, ctx.scale);
                    tbl.scroll_by(if dir > 0 { -1 } else { 1 }, rows.len(), vis);
                    paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                    continue;
                }
                if bp.detail == 1 {
                    if tbl.sb_press(table_r, true, rows.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                        continue;
                    }
                    if close_r.contains(x, y) {
                        break;
                    }
                    if table_r.contains(x, y) {
                        if let Some(r) = tbl.row_at(table_r, y, true, ctx.scale) {
                            if r < rows.len() {
                                tbl.selected = Some(r);
                                paint(&mut dlg, ctx, &tbl, hover_close, &mut table_r, &mut close_r);
                            }
                        }
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE || sym == XK_RETURN || sym == XK_KP_ENTER {
                    break;
                }
            }
            _ => {}
        }
    }
}

/// A left click in the middle of `r`, queued when Enter presses a dialog's default button so
/// the key takes exactly the click's path (enabled checks, confirmations).
fn click_at_center(win: Window, r: Rect, time: u32) -> Event {
    Event::ButtonPress(x11rb::protocol::xproto::ButtonPressEvent {
        response_type: x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
        detail: 1,
        sequence: 0,
        time,
        root: win,
        event: win,
        child: x11rb::NONE,
        root_x: 0,
        root_y: 0,
        event_x: (r.x + r.w / 2) as i16,
        event_y: (r.y + r.h / 2) as i16,
        state: KeyButMask::default(),
        same_screen: true,
    })
}

/// Double-click window for list rows (ms, X server time).
const DOUBLE_CLICK_MS: u32 = 500;

/// True when `now` is the second click on the same row of the same list within
/// [`DOUBLE_CLICK_MS`] of `prev`.
fn is_double_click(prev: Option<(&str, usize, u32)>, now: (&str, usize, u32)) -> bool {
    prev.is_some_and(|(scope, row, t)| {
        scope == now.0 && row == now.1 && now.2.wrapping_sub(t) <= DOUBLE_CLICK_MS
    })
}

pub fn show_env_vars_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    import_all: bool,
    shot_path: Option<&Path>,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let gate = sysbus::gate();
    let h_log = if gate.is_some() { 640 } else { 600 };
    let Ok(mut dlg) = ModalWin::create(
        ctx,
        parent,
        i18n::tr("Environment Variables"),
        650,
        h_log,
        true,
        if parent.is_none() { Some("env") } else { None },
    ) else {
        return;
    };

    let session = sysinfo::session_env();
    let etc_env = sysbus::real_path(envd::ETC_ENVIRONMENT);
    let user0: BTreeMap<String, EnvRow> = envd::user_rows(&session, None, envd::SYSTEM_DIRS)
        .into_iter()
        .map(|r| (r.name.clone(), r))
        .collect();
    let sys0: BTreeMap<String, EnvRow> = envd::system_rows(&session, &etc_env, envd::SYSTEM_DIRS)
        .into_iter()
        .map(|r| (r.name.clone(), r))
        .collect();
    let mut user = user0.clone();
    let mut sys = sys0.clone();
    let base_hash = rules::sha256_file(&etc_env);
    let helper_ok = HelperClient.installed();
    let uname = sysinfo::current_user_name();

    let others: Vec<String> = {
        let mut s: Vec<String> = user0
            .values()
            .filter(|r| r.editable && !envd::is_own(Path::new(&r.path)))
            .filter_map(|r| Path::new(&r.path).file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        s.sort();
        s.dedup();
        s
    };
    let extra_note = if !others.is_empty() && import_all {
        i18n::tr("At the next sign-in your own files ({0}) also reach programs started from the desktop, not only services.")
            .replace("{0}", &others.join(", "))
    } else {
        String::new()
    };

    let mut note_text = i18n::tr("New values apply to programs started after you sign out and back in.").to_string();
    let mut user_tbl = TableState::default();
    let mut sys_tbl = TableState::default();
    let mut u_table_r = Rect::default();
    let mut s_table_r = Rect::default();
    let mut src_link_r = Rect::default();
    let mut btns: Vec<(&'static str, Rect, bool)> = Vec::new();
    let mut hovered_btn: Option<usize> = None;
    let mut hovered_link = false;

    let sorted_rows = |m: &BTreeMap<String, EnvRow>| -> Vec<EnvRow> {
        let mut v: Vec<EnvRow> = m.values().cloned().collect();
        v.sort_by_key(|a| a.name.to_uppercase());
        v
    };

    let sys_reason = gate.as_deref().or(if !helper_ok { Some(sysbus::INSTALL_HINT) } else { None });

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 user: &BTreeMap<String, EnvRow>,
                 sys: &BTreeMap<String, EnvRow>,
                 user_tbl: &TableState,
                 sys_tbl: &TableState,
                 note_text: &str,
                 hovered_btn: Option<usize>,
                 hovered_link: bool,
                 u_table_r: &mut Rect,
                 s_table_r: &mut Rect,
                 src_link_r: &mut Rect,
                 btns: &mut Vec<(&'static str, Rect, bool)>| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);
        let pad = spx(12, s);
        let mut cy = pad;

        if let Some(ref gtxt) = gate {
            let g_tr = i18n::tr_dyn(gtxt);
            let br = draw_banner(&mut dlg.surf, ctx.text, pad, cy, w - pad * 2, &g_tr, pal.note_bg, pal.note_line, pal.text, s);
            cy = br.y + br.h + spx(10, s);
        }

        let strip_h = spx(48, s);
        let note_area_h = spx(74, s) + if extra_note.is_empty() { 0 } else { spx(28, s) };
        let avail_h = (h - strip_h - cy - note_area_h).max(spx(290, s));
        let grp_h = (avail_h - spx(10, s)) / 2;

        let u_list = sorted_rows(user);
        let s_list = sorted_rows(sys);

        btns.clear();
        let bh = spx(28, s);
        let del_lbl = i18n::tr("Delete");
        let edit_lbl = i18n::tr("Edit...");
        let new_lbl = i18n::tr("New...");
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let max_act_w = [del_lbl, edit_lbl, new_lbl]
            .iter()
            .map(|l| ctx.text.measure_width(l, UI_FONT_LPX, s, FontRole::UiRegular))
            .max()
            .unwrap_or(0);
        let bw = (max_act_w + spx(24, s))
            .max(ctx.text.measure_width(ok_lbl, UI_FONT_LPX, s, FontRole::UiBold) + spx(26, s))
            .max(ctx.text.measure_width(cancel_lbl, UI_FONT_LPX, s, FontRole::UiRegular) + spx(26, s))
            .max(spx(86, s));
        let bgap = spx(8, s);

        // User variables card
        let ug_r = Rect::new(pad, cy, w - pad * 2, grp_h);
        let u_title = i18n::tr("User variables for {0}").replace("{0}", &uname);
        let u_in = draw_section_card(&mut dlg.surf, ctx.text, ug_r, &u_title, None, s, pal, true);
        *u_table_r = Rect::new(u_in.x, u_in.y, u_in.w, (u_in.h - bh - spx(10, s)).max(spx(64, s)));
        let u_trows: Vec<TableRowData> = u_list
            .iter()
            .map(|r| TableRowData {
                cells: vec![r.name.clone(), rules::display_value(&r.name, &r.template)],
                disabled: !r.editable,
                icon: None,
            })
            .collect();
        draw_table(&mut dlg.surf, ctx.text, *u_table_r, &[i18n::tr("Variable"), i18n::tr("Value")], &[244, 340], &u_trows, user_tbl, s, pal);
        let u_sel_ed = user_tbl.selected.and_then(|i| u_list.get(i)).map(|r| r.editable).unwrap_or(false);
        let u_en = gate.is_none();
        let u_by = u_table_r.y + u_table_r.h + spx(10, s);
        let mut bx = u_in.x + u_in.w;
        for &(k, lbl, en) in &[("u_del", del_lbl, u_en && u_sel_ed), ("u_edit", edit_lbl, u_en && u_sel_ed), ("u_new", new_lbl, u_en)] {
            bx -= bw;
            let r = Rect::new(bx, u_by, bw, bh);
            let idx = btns.len();
            draw_button(&mut dlg.surf, ctx.text, ctx.icons, r, lbl, s, pal, en, false, hovered_btn == Some(idx), false, false);
            btns.push((k, r, en));
            bx -= bgap;
        }

        // System variables card
        cy += grp_h + spx(10, s);
        let sg_r = Rect::new(pad, cy, w - pad * 2, grp_h);
        let s_in = draw_section_card(&mut dlg.surf, ctx.text, sg_r, i18n::tr("System variables"), None, s, pal, true);
        *s_table_r = Rect::new(s_in.x, s_in.y, s_in.w, (s_in.h - bh - spx(10, s)).max(spx(64, s)));
        let s_trows: Vec<TableRowData> = s_list
            .iter()
            .map(|r| TableRowData {
                cells: vec![r.name.clone(), rules::display_value(&r.name, &r.template)],
                disabled: !r.editable,
                icon: None,
            })
            .collect();
        draw_table(&mut dlg.surf, ctx.text, *s_table_r, &[i18n::tr("Variable"), i18n::tr("Value")], &[244, 340], &s_trows, sys_tbl, s, pal);
        let s_sel_ed = sys_tbl.selected.and_then(|i| s_list.get(i)).map(|r| r.editable).unwrap_or(false);
        let s_en = sys_reason.is_none();
        let s_by = s_table_r.y + s_table_r.h + spx(10, s);
        let s_bw = (max_act_w + spx(42, s)).max(spx(94, s));
        let mut sbx = s_in.x + s_in.w;
        for &(k, lbl, en) in &[("s_del", del_lbl, s_en && s_sel_ed), ("s_edit", edit_lbl, s_en && s_sel_ed), ("s_new", new_lbl, s_en)] {
            sbx -= s_bw;
            let r = Rect::new(sbx, s_by, s_bw, bh);
            let idx = btns.len();
            draw_button(&mut dlg.surf, ctx.text, ctx.icons, r, lbl, s, pal, en, false, hovered_btn == Some(idx), false, true);
            btns.push((k, r, en));
            sbx -= bgap;
        }

        cy += grp_h + spx(10, s);
        cy += draw_wrapped_text(&mut dlg.surf, ctx.text, pad, cy, w - pad * 2, note_text, SUB_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
        if !extra_note.is_empty() {
            cy += spx(4, s);
            cy += draw_wrapped_text(&mut dlg.surf, ctx.text, pad, cy, w - pad * 2, &extra_note, SUB_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
        }
        cy += spx(6, s);
        *src_link_r = draw_link_button(
            &mut dlg.surf,
            ctx.text,
            ctx.icons,
            pad,
            cy,
            w - pad * 2,
            i18n::tr("Where does each variable come from?"),
            s,
            pal,
            true,
            hovered_link,
            false,
        );

        draw_footer_bar(&mut dlg.surf, h - strip_h, w, strip_h, s, pal);
        let sy = h - strip_h + (strip_h - bh) / 2;
        let cancel_r = Rect::new(w - pad - bw, sy, bw, bh);
        let ok_r = Rect::new(cancel_r.x - bgap - bw, sy, bw, bh);
        let oi = btns.len();
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, ok_r, ok_lbl, s, pal, true, true, hovered_btn == Some(oi), false, false);
        btns.push(("ok", ok_r, true));
        let ci = btns.len();
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, cancel_r, cancel_lbl, s, pal, true, false, hovered_btn == Some(ci), false, false);
        btns.push(("cancel", cancel_r, true));

        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
    if let Some(sp) = shot_path {
        let _ = dlg.surf.save_png(sp);
        return;
    }
    dlg.map();
    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);

    let mut last_row_click: Option<(&'static str, usize, u32)> = None;
    while let Ok(ev) = ctx.conn.wait_for_event() {
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        // A button click, Enter (default OK) or a double-clicked row (Edit) all end up here.
        let mut action: Option<&'static str> = None;
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::ConfigureNotify(cn) if cn.window == dlg.win => {
                let (nw, nh) = (cn.width as u32, cn.height as u32);
                if (nw, nh) != (dlg.w, dlg.h) {
                    dlg.w = nw;
                    dlg.h = nh;
                    dlg.surf.ensure_size(ctx.conn, nw, nh);
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                if user_tbl.sb_drag.is_some() {
                    if user_tbl.sb_motion(u_table_r, true, user.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                    }
                    continue;
                }
                if sys_tbl.sb_drag.is_some() {
                    if sys_tbl.sb_motion(s_table_r, true, sys.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                    }
                    continue;
                }
                let u_sb = user_tbl.sb_motion(u_table_r, true, user.len(), ctx.scale, x, y);
                let s_sb = sys_tbl.sb_motion(s_table_r, true, sys.len(), ctx.scale, x, y);
                let nh = btns.iter().position(|(_, r, _)| r.contains(x, y));
                let nl = src_link_r.contains(x, y);
                if nh != hovered_btn || nl != hovered_link || u_sb || s_sb {
                    hovered_btn = nh;
                    hovered_link = nl;
                    let ptr = nl || nh.map(|i| btns[i].2).unwrap_or(false);
                    ctx.cursors.set(ctx.conn, dlg.win, if ptr { CursorKind::Pointer } else { CursorKind::Arrow });
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                let (x, y) = (br.event_x as i32, br.event_y as i32);
                let u_rel = user_tbl.sb_release(x, y);
                let s_rel = sys_tbl.sb_release(x, y);
                if u_rel || s_rel {
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    let d = if dir > 0 { -1 } else { 1 };
                    if u_table_r.contains(x, y) {
                        let vis = user_tbl.visible_count(u_table_r, true, ctx.scale);
                        user_tbl.scroll_by(d, user.len(), vis);
                    } else if s_table_r.contains(x, y) {
                        let vis = sys_tbl.visible_count(s_table_r, true, ctx.scale);
                        sys_tbl.scroll_by(d, sys.len(), vis);
                    }
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                    continue;
                }
                if bp.detail != 1 {
                    continue;
                }
                if user_tbl.sb_press(u_table_r, true, user.len(), ctx.scale, x, y) {
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                    continue;
                }
                if sys_tbl.sb_press(s_table_r, true, sys.len(), ctx.scale, x, y) {
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                    continue;
                }
                let row_hit = if u_table_r.contains(x, y) {
                    Some(("user", user_tbl.row_at(u_table_r, y, true, ctx.scale).filter(|&r| r < user.len())))
                } else if s_table_r.contains(x, y) {
                    Some(("system", sys_tbl.row_at(s_table_r, y, true, ctx.scale).filter(|&r| r < sys.len())))
                } else {
                    None
                };
                if let Some((scope, row)) = row_hit {
                    if let Some(r) = row {
                        if scope == "user" {
                            user_tbl.selected = Some(r);
                        } else {
                            sys_tbl.selected = Some(r);
                        }
                        paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                        if is_double_click(last_row_click, (scope, r, bp.time)) {
                            last_row_click = None;
                            let k = if scope == "user" { "u_edit" } else { "s_edit" };
                            // Same rule as the Edit button: a disabled button means no editing.
                            if btns.iter().any(|&(b, _, en)| b == k && en) {
                                action = Some(k);
                            }
                        } else {
                            last_row_click = Some((scope, r, bp.time));
                        }
                    }
                    if action.is_none() {
                        continue;
                    }
                }
                if src_link_r.contains(x, y) {
                    show_sources_dialog(ctx, Some(dlg.win), &session, &mut |_| {});
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                    continue;
                }
                if action.is_none() {
                    match btns.iter().find(|(_, r, _)| r.contains(x, y)).copied() {
                        Some((k, _, true)) => action = Some(k),
                        _ => continue,
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    break;
                }
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    action = Some("ok");
                }
            }
            _ => {}
        }
        if let Some(k) = action {
            match k {
                "cancel" => break,
                "u_new" | "s_new" => {
                    let scope = if k == "u_new" { "user" } else { "system" };
                    let map = if scope == "user" { &user } else { &sys };
                    let taken: Vec<String> = map
                        .values()
                        .filter(|r| r.editable || scope == "user")
                        .map(|r| r.name.clone())
                        .collect();
                    if let Some((name, tpl)) = show_edit_var_dialog(ctx, Some(dlg.win), scope, "", "", true, &taken, false, &mut |_| {}) {
                        let p = if scope == "user" {
                            envd::own_path(None).to_string_lossy().into_owned()
                        } else {
                            etc_env.to_string_lossy().into_owned()
                        };
                        let val = if scope == "user" {
                            envd::expand(&tpl, &HashMap::new(), Some(&session))
                        } else {
                            tpl.clone()
                        };
                        let row = EnvRow {
                            name: name.clone(),
                            template: tpl,
                            value: val,
                            source: String::new(),
                            path: p,
                            scope: scope.into(),
                            editable: true,
                            why: String::new(),
                            note: String::new(),
                            shadowed: Vec::new(),
                        };
                        if scope == "user" {
                            user.insert(name, row);
                        } else {
                            sys.insert(name, row);
                        }
                    }
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                }
                "u_edit" | "s_edit" => {
                    let scope = if k == "u_edit" { "user" } else { "system" };
                    let list = if scope == "user" { sorted_rows(&user) } else { sorted_rows(&sys) };
                    let sel = if scope == "user" { user_tbl.selected } else { sys_tbl.selected };
                    if let Some(r) = sel.and_then(|i| list.get(i)) {
                        if r.editable {
                            let updated = if envd::is_list(&r.name, &r.template) {
                                show_list_edit_dialog(ctx, Some(dlg.win), scope, &r.name, &r.template, &session, &mut |_| {})
                                    .map(|tpl| (r.name.clone(), tpl))
                            } else {
                                let taken: Vec<String> = list
                                    .iter()
                                    .filter(|x| x.name != r.name && (x.editable || scope == "user"))
                                    .map(|x| x.name.clone())
                                    .collect();
                                show_edit_var_dialog(ctx, Some(dlg.win), scope, &r.name, &r.template, false, &taken, false, &mut |_| {})
                            };
                            if let Some((new_name, tpl)) = updated {
                                let target_map = if scope == "user" { &mut user } else { &mut sys };
                                if new_name != r.name {
                                    target_map.remove(&r.name);
                                }
                                let mut nr = r.clone();
                                nr.name = new_name.clone();
                                nr.value = if scope == "user" {
                                    envd::expand(&tpl, &HashMap::new(), Some(&session))
                                } else {
                                    tpl.clone()
                                };
                                nr.template = tpl;
                                target_map.insert(new_name, nr);
                            }
                        }
                    }
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                }
                "u_del" | "s_del" => {
                    let scope = if k == "u_del" { "user" } else { "system" };
                    let list = if scope == "user" { sorted_rows(&user) } else { sorted_rows(&sys) };
                    let sel = if scope == "user" { user_tbl.selected } else { sys_tbl.selected };
                    if let Some(r) = sel.and_then(|i| list.get(i)) {
                        if r.editable {
                            if scope == "user" {
                                user.remove(&r.name);
                            } else {
                                sys.remove(&r.name);
                            }
                        }
                    }
                    paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                }
                "ok" => {
                    // Compute diff plan
                    let mut plan = EnvPlan::new(None);
                    let mut uc: BTreeMap<String, Option<String>> = BTreeMap::new();
                    let all_u: std::collections::BTreeSet<&String> = user0.keys().chain(user.keys()).collect();
                    for n in all_u {
                        let a = user0.get(n);
                        let b = user.get(n);
                        if b.is_none() && a.map(|x| x.editable).unwrap_or(false) {
                            uc.insert(n.clone(), None);
                            let old = a.unwrap();
                            let mut ps: Vec<PathBuf> = old.shadowed.iter().map(PathBuf::from).collect();
                            ps.push(PathBuf::from(&old.path));
                            plan.remove_user(n, &ps);
                        } else if let Some(br) = b {
                            if br.editable && a.map(|ar| ar.template != br.template || !ar.editable).unwrap_or(true) {
                                uc.insert(n.clone(), Some(br.template.clone()));
                                let _ = plan.set_user(n, &br.template, Some(PathBuf::from(&br.path)));
                            }
                        }
                    }
                    let all_s: std::collections::BTreeSet<&String> = sys0.keys().chain(sys.keys()).collect();
                    for n in all_s {
                        let a = sys0.get(n);
                        let b = sys.get(n);
                        if b.is_none() && a.map(|x| x.editable).unwrap_or(false) {
                            plan.remove_system(n);
                        } else if let Some(br) = b {
                            if br.editable && a.map(|ar| ar.template != br.template || !ar.editable).unwrap_or(true) {
                                plan.set_system(n, &br.template);
                            }
                        }
                    }
                    if plan.is_empty() {
                        break;
                    }
                    // Risky check with typed confirmation
                    let mut risky_items: Vec<(&str, String, RiskKind)> = Vec::new();
                    for (n, t_opt) in &uc {
                        let exp = t_opt.as_deref().map(|t| envd::expand(t, &HashMap::new(), Some(&session)));
                        if let Some(rk) = rules::risk(n, exp.as_deref(), false) {
                            risky_items.push(("user", n.clone(), rk));
                        }
                    }
                    for (n, v) in &plan.sys_set {
                        if let Some(rk) = rules::risk(n, Some(v), true) {
                            risky_items.push(("system", n.clone(), rk));
                        }
                    }
                    for n in &plan.sys_remove {
                        if let Some(rk) = rules::risk(n, None, true) {
                            risky_items.push(("system", n.clone(), rk));
                        }
                    }
                    let mut confirmed = Vec::new();
                    let mut aborted = false;
                    for (sc, name, kind) in risky_items {
                        let (a, b) = i18n::risk_words_tr(kind, &name);
                        let where_str = if sc == "user" {
                            if kind == RiskKind::Session {
                                i18n::tr("your user variables (only systemd services get it: programs started from the desktop keep the session's own value)")
                            } else {
                                i18n::tr("your user variables (every program you start)")
                            }
                        } else {
                            i18n::tr("/etc/environment: every account, sudo and ssh sign-ins")
                        };
                        let rec = if sc == "user" {
                            format!("rm ~/.config/environment.d/{}   (or put back a copy from ~/.local/share/nfua/sysprop/backups/)", envd::OWN_FILE)
                        } else {
                            "/usr/bin/sudo /usr/bin/cp /var/lib/nfua-sysprop/backups/environment/<newest>/environment /etc/environment   (or: sudo nano /etc/environment)".into()
                        };
                        let heading = i18n::tr("Changing {0} can break the next sign-in")
                            .replace("{0}", &name);
                        let p1 = i18n::tr("Where: {0}").replace("{0}", where_str);
                        let ok = show_red_warning_dialog(
                            ctx,
                            Some(dlg.win),
                            i18n::tr("Environment Variables"),
                            &heading,
                            &format!("{a} {b}"),
                            &[p1, i18n::tr("It takes effect at the next sign-in.").into()],
                            Some(&name),
                            Some(&rec),
                            i18n::tr("Change it"),
                            &mut |_| {},
                        );
                        if !ok {
                            aborted = true;
                            break;
                        }
                        if sc == "system" {
                            confirmed.push(name);
                        }
                    }
                    if aborted {
                        paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                        continue;
                    }
                    if !plan.sys_set.is_empty() || !plan.sys_remove.is_empty() {
                        if confirmed.is_empty() {
                            let mut names: Vec<String> = plan.sys_set.keys().cloned().chain(plan.sys_remove.iter().cloned()).collect();
                            names.sort();
                            let vlist = i18n::tr("Variables: {0}").replace("{0}", &names.join(", "));
                            let ok = show_red_warning_dialog(
                                ctx,
                                Some(dlg.win),
                                i18n::tr("Environment Variables"),
                                i18n::tr("Change the system environment variables?"),
                                i18n::tr("System variables are in /etc/environment: every account on this PC gets them at sign-in, and so do sudo and ssh sign-ins (system services keep their own)."),
                                &[
                                    vlist,
                                    i18n::tr("A copy of the file is kept first (/var/lib/nfua-sysprop/backups).").into(),
                                    i18n::tr("You are asked for your password next.").into(),
                                ],
                                None,
                                None,
                                i18n::tr("Change"),
                                &mut |_| {},
                            );
                            if !ok {
                                paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                                continue;
                            }
                        }
                        if let Err(e) = HelperClient.set_system_env(&plan.sys_set, &plan.sys_remove, &confirmed, &base_hash) {
                            if e.kind == "Dismissed" {
                                note_text = i18n::tr("Nothing was changed: the password window was closed.").into();
                            } else {
                                let body = i18n::tr("The system variables were not changed.\n\n{0}")
                                    .replace("{0}", &e.message);
                                show_message_dialog(
                                    ctx,
                                    Some(dlg.win),
                                    i18n::tr("Environment Variables"),
                                    &body,
                                    None,
                                    MsgIcon::Error,
                                    &[("ok", i18n::tr("OK"))],
                                    "ok",
                                    &mut |_| {},
                                );
                            }
                            paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                            continue;
                        }
                    }
                    let uch = plan.user_changes();
                    if !uch.is_empty() {
                        if let Err(e) = envd::write_user(&uch) {
                            let body = i18n::tr("Your user variables were not saved:\n\n{0}")
                                .replace("{0}", &e.to_string());
                            show_message_dialog(
                                ctx,
                                Some(dlg.win),
                                i18n::tr("Environment Variables"),
                                &body,
                                None,
                                MsgIcon::Error,
                                &[("ok", i18n::tr("OK"))],
                                "ok",
                                &mut |_| {},
                            );
                            paint(&mut dlg, ctx, &user, &sys, &user_tbl, &sys_tbl, &note_text, hovered_btn, hovered_link, &mut u_table_r, &mut s_table_r, &mut src_link_r, &mut btns);
                            continue;
                        }
                    }
                    let u_names: Vec<String> = uc.keys().cloned().collect();
                    let s_names: Vec<String> = plan.sys_set.keys().cloned().collect();
                    log_change("environment", &u_names, &s_names, &plan.sys_remove);
                    break;
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Startup and Recovery Dialog (`--startup`)
// ---------------------------------------------------------------------------

/// "Helper missing" hint with the reason the boot menu needs it, as one sentence.
fn helper_reason_text(hint: &str) -> String {
    format!(
        "{} (it reads the boot menu, which only root may read, and changes it).",
        hint.trim_end().trim_end_matches('.')
    )
}

/// Height of a group frame starting at `top` that must reach past `content_bottom` by
/// `bottom_pad`, never smaller than its designed `min_h`.
fn fit_group_height(min_h: i32, top: i32, content_bottom: i32, bottom_pad: i32) -> i32 {
    min_h.max(content_bottom - top + bottom_pad)
}

pub fn show_startup_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    shot_path: Option<&Path>,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let Ok(mut dlg) = ModalWin::create(
        ctx,
        parent,
        i18n::tr("Startup and Recovery"),
        510,
        646,
        true,
        if parent.is_none() { Some("startup") } else { None },
    ) else {
        return;
    };

    let gate = sysbus::gate();
    let helper = HelperClient;
    let boot_res = if helper.installed() {
        helper.boot_state().ok()
    } else {
        None
    };

    let mut entries: Vec<(String, String)> = Vec::new();
    let mut selected_idx = 0usize;
    let mut list_on;
    let mut list_time;
    let mut rec_on;
    let mut rec_time;
    let mut osp_on;
    let osp_found_text;
    let mut boot_reason = gate.clone();
    let osp_reason: Option<String>;
    let mut base_hash = String::new();
    let mut menu_forced = false;
    let mut forced_timeout = 10i32;

    if let Some(ref st) = boot_res {
        base_hash = st.get("base").and_then(Value::as_str).unwrap_or("").to_string();
        menu_forced = st.get("menu_forced").and_then(Value::as_bool).unwrap_or(false);
        forced_timeout = st.get("forced_timeout").and_then(Value::as_i64).unwrap_or(10) as i32;
        let cur = st.get("default_entry").and_then(Value::as_str).unwrap_or("");
        if let Some(arr) = st.get("entries").and_then(Value::as_array) {
            for e in arr {
                if e.get("os").and_then(Value::as_bool).unwrap_or(false) {
                    let lbl = e.get("path").and_then(Value::as_str).unwrap_or("").replace(" > ", "  ›  ");
                    let val = e.get("value").and_then(Value::as_str).unwrap_or("").to_string();
                    if val == cur {
                        selected_idx = entries.len();
                    }
                    entries.push((lbl, val));
                }
            }
        }
        if entries.is_empty() {
            let gd = st
                .get("values")
                .and_then(|v| v.get("GRUB_DEFAULT"))
                .and_then(Value::as_str)
                .unwrap_or("0");
            let cur_lbl = i18n::tr("(current: {0})").replace("{0}", gd);
            entries.push((cur_lbl, gd.to_string()));
        }
        let v = &st["values"];
        let hidden = v.get("GRUB_TIMEOUT_STYLE").and_then(Value::as_str).unwrap_or("menu") == "hidden";
        list_on = !hidden;
        list_time = if !hidden {
            v.get("GRUB_TIMEOUT").and_then(Value::as_str).and_then(|s| s.parse().ok()).unwrap_or(5)
        } else {
            5
        };
        let rf = v
            .get("GRUB_RECORDFAIL_TIMEOUT")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<i32>().ok());
        rec_on = rf.map(|x| x > 0).unwrap_or(true);
        rec_time = rf.filter(|&x| x > 0).unwrap_or(30);

        let osp = st.get("os_prober");
        osp_on = osp.and_then(|o| o.get("on")).and_then(Value::as_bool).unwrap_or(false);
        let in_menu: Vec<String> = osp
            .and_then(|o| o.get("in_menu"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default();
        osp_found_text = if !in_menu.is_empty() {
            i18n::tr("In the boot menu now: {0}.").replace("{0}", &in_menu.join("; "))
        } else if osp_on {
            i18n::tr("os-prober found no other system the last time the boot menu was made.").into()
        } else {
            i18n::tr("Off: other systems are not added to the boot menu.").into()
        };
        let svc_ver = st.get("service").and_then(Value::as_str).unwrap_or("1.0");
        osp_reason = boot_reason.clone().or_else(|| {
            if !rules::version_at_least(svc_ver, rules::OSPROBER_HELPER_MIN) {
                Some(i18n::tr("The installed System Properties helper is older than this window.").into())
            } else if !osp.and_then(|o| o.get("installed")).and_then(Value::as_bool).unwrap_or(false) {
                Some(i18n::tr("os-prober is not installed (package os-prober).").into())
            } else {
                None
            }
        });
    } else {
        let vals = rules::parse_default_grub(&rules::read_text(&sysbus::real_path("/etc/default/grub")));
        let gd = vals.get("GRUB_DEFAULT").map(String::as_str).unwrap_or("0");
        entries.push((format!("(GRUB_DEFAULT={gd})"), gd.to_string()));
        list_on = vals.get("GRUB_TIMEOUT_STYLE").map(String::as_str).unwrap_or("menu") != "hidden";
        list_time = vals.get("GRUB_TIMEOUT").and_then(|s| s.parse().ok()).unwrap_or(5);
        rec_on = true;
        rec_time = vals.get("GRUB_RECORDFAIL_TIMEOUT").and_then(|s| s.parse().ok()).unwrap_or(30);
        osp_on = rules::os_prober_on(vals.get("GRUB_DISABLE_OS_PROBER").map(String::as_str), Some("")).unwrap_or(false);
        osp_found_text = i18n::tr("What os-prober put into the boot menu shows once the helper can read it.").into();
        boot_reason = Some(i18n::helper_reason_tr(&helper_reason_text(sysbus::INSTALL_HINT)));
        osp_reason = boot_reason.clone();
    }

    let start_tuple = (
        entries.get(selected_idx).map(|x| x.1.clone()).unwrap_or_default(),
        list_on,
        list_time,
        rec_on,
        rec_time,
        osp_on,
    );

    let clock_res = TimedatedClient.state();
    let mut local_rtc = clock_res.as_ref().map(|c| c.local_rtc).unwrap_or(false);
    let init_local_rtc = local_rtc;
    let clock_ok = clock_res.is_ok();
    let clock_reason = if !clock_ok {
        let err = clock_res.as_ref().err().map(|e| e.message.as_str()).unwrap_or(i18n::tr("unavailable"));
        Some(i18n::tr("The clock mode could not be read (timedated): {0}").replace("{0}", err))
    } else {
        gate.clone()
    };
    let mut rtc_now_text = match &clock_res {
        Ok(c) => {
            let mut t = if c.local_rtc {
                let tz = if c.timezone.is_empty() { "?" } else { &c.timezone };
                i18n::tr("Now: local time ({0}).").replace("{0}", tz)
            } else {
                i18n::tr("Now: UTC, as Linux keeps it; dual-boot OS needs RealTimeIsUniversal=1 to agree.").into()
            };
            if !c.ntp {
                t.push(' ');
                t.push_str(i18n::tr("Network time is off, so neither system corrects the clock on its own."));
            }
            t
        }
        Err(e) => i18n::tr("The clock mode could not be read (timedated): {0}")
            .replace("{0}", &e.message),
    };

    let mut status_text = boot_reason.as_deref().map(|s| i18n::tr_dyn(s).into_owned()).unwrap_or_default();
    let mut scroll_y = 0i32;

    #[derive(Default)]
    struct StartupHits {
        combo: Rect,
        chk_list: Rect,
        spin_list_up: Rect,
        spin_list_dn: Rect,
        chk_rec: Rect,
        spin_rec_up: Rect,
        spin_rec_dn: Rect,
        chk_osp: Rect,
        btn_probe: Rect,
        rad_local: Rect,
        rad_utc: Rect,
        btn_reg: Rect,
        btn_preview: Rect,
        btn_ok: Rect,
        btn_cancel: Rect,
        sb: Option<VScrollbar>,
        sb_drag: Option<i32>,
        sb_hover: bool,
    }
    let mut hits = StartupHits::default();
    let mut hover_tag: Option<&'static str> = None;

    let boot_en = boot_res.is_some() && boot_reason.is_none();
    let osp_en = boot_res.is_some() && osp_reason.is_none();
    let clk_en = clock_ok && clock_reason.is_none();

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 entries: &[(String, String)],
                 selected_idx: usize,
                 list_on: bool,
                 list_time: i32,
                 rec_on: bool,
                 rec_time: i32,
                 osp_on: bool,
                 local_rtc: bool,
                 rtc_now_text: &str,
                 status_text: &str,
                 scroll_y: i32,
                 hover_tag: Option<&'static str>,
                 hits: &mut StartupHits| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        let strip_h = spx(48, s);
        let body_h = h - strip_h;
        dlg.surf.clear(pal.dialog);

        let pad = spx(12, s);
        let sb_gutter = spx(16, s);
        let gw = w - pad * 2 - sb_gutter;
        let in_pad = spx(14, s);
        let giw = gw - in_pad * 2;
        let bh = spx(28, s);
        let row_h = spx(28, s);
        let card_head_h = spx(38, s);
        let card_bot_pad = spx(12, s);
        let mut cy = pad - scroll_y;

        // ---- Card 1: System startup (pre-measure dynamic notes so card draws cleanly first) ----
        let forced_note = if menu_forced && (!list_on || list_time == 0) {
            i18n::tr("On this PC the list still shows for {0} seconds: the boot loader always shows it when the time is 0 and another system is found.")
                .replace("{0}", &forced_timeout.to_string())
        } else if !list_on {
            i18n::tr("The list then shows only while you hold Esc as the PC starts.").into()
        } else {
            String::new()
        };
        let forced_h = if forced_note.is_empty() {
            0
        } else {
            measure_wrapped_height(ctx.text, &forced_note, giw, SUB_FONT_LPX, s, FontRole::UiRegular) + spx(6, s)
        };
        let probe_lbl = i18n::tr("Look for them now...");
        let probe_w = (ctx.text.measure_width(probe_lbl, UI_FONT_LPX, s, FontRole::UiRegular) + spx(26, s))
            .max(spx(150, s))
            .min(giw / 2);
        let osp_txt_h = measure_wrapped_height(ctx.text, &osp_found_text, (giw - probe_w - spx(10, s)).max(60), SUB_FONT_LPX, s, FontRole::UiRegular);
        let def_os_lbl = i18n::tr("Default operating system:");
        let g1_body_top = cy + card_head_h;
        let def_lbl_h = measure_wrapped_height(ctx.text, def_os_lbl, giw, UI_FONT_LPX, s, FontRole::UiRegular);
        let osp_row_y = g1_body_top + def_lbl_h + spx(6, s) + row_h + spx(10, s) + (row_h + spx(8, s)) * 2 + forced_h + spx(24, s);
        let g1_h = fit_group_height(spx(236, s), cy, osp_row_y + osp_txt_h.max(bh), card_bot_pad);
        let in1 = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(pad, cy, gw, g1_h), i18n::tr("System startup"), None, s, pal, true);

        let gx = in1.x;
        let mut y1 = in1.y;
        y1 += draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y1, giw, def_os_lbl, UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
        y1 += spx(5, s);
        hits.combo = Rect::new(gx, y1, giw, row_h);
        let cur_lbl = entries.get(selected_idx).map(|x| x.0.as_str()).unwrap_or("");
        draw_combo_box(&mut dlg.surf, ctx.text, hits.combo, cur_lbl, boot_en, hover_tag == Some("combo"), false, s, pal);
        y1 += row_h + spx(10, s);

        let sec_lbl = i18n::tr("seconds");
        let sec_w = (ctx.text.measure_width(sec_lbl, UI_FONT_LPX, s, FontRole::UiRegular) + spx(8, s))
            .min(spx(56, s))
            .max(spx(30, s));
        let spin_w = spx(64, s);
        let chk_w = giw - spin_w - sec_w - spx(14, s);
        hits.chk_list = draw_checkbox(&mut dlg.surf, ctx.text, gx, y1 + spx(4, s), chk_w, i18n::tr("Time to display list of OSes:"), list_on, boot_en, hover_tag == Some("chk_list"), s, pal);
        let spin1_r = Rect::new(gx + chk_w + spx(6, s), y1, spin_w, row_h);
        let (u1, d1) = draw_spinbox(&mut dlg.surf, ctx.text, spin1_r, list_time, boot_en && list_on, hover_tag == Some("s1u"), hover_tag == Some("s1d"), false, s, pal);
        hits.spin_list_up = u1;
        hits.spin_list_dn = d1;
        let sec1_base = ctx.text.optical_baseline_y(y1, row_h, UI_FONT_LPX, s, FontRole::UiRegular);
        dlg.surf.draw_text(ctx.text, spin1_r.x + spin_w + spx(6, s), sec1_base, gx + giw, sec_lbl, UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);

        y1 += row_h + spx(8, s);
        hits.chk_rec = draw_checkbox(&mut dlg.surf, ctx.text, gx, y1 + spx(4, s), chk_w, i18n::tr("Time for recovery options:"), rec_on, boot_en, hover_tag == Some("chk_rec"), s, pal);
        let spin2_r = Rect::new(gx + chk_w + spx(6, s), y1, spin_w, row_h);
        let (u2, d2) = draw_spinbox(&mut dlg.surf, ctx.text, spin2_r, rec_time, boot_en && rec_on, hover_tag == Some("s2u"), hover_tag == Some("s2d"), false, s, pal);
        hits.spin_rec_up = u2;
        hits.spin_rec_dn = d2;
        let sec2_base = ctx.text.optical_baseline_y(y1, row_h, UI_FONT_LPX, s, FontRole::UiRegular);
        dlg.surf.draw_text(ctx.text, spin2_r.x + spin_w + spx(6, s), sec2_base, gx + giw, sec_lbl, UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);

        y1 += row_h + spx(8, s);
        if !forced_note.is_empty() {
            y1 += draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y1, giw, &forced_note, SUB_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
            y1 += spx(6, s);
        }
        hits.chk_osp = draw_checkbox(&mut dlg.surf, ctx.text, gx, y1, giw, i18n::tr("Show other operating systems at startup"), osp_on, osp_en, hover_tag == Some("chk_osp"), s, pal);
        y1 += spx(24, s);
        let osp_row_h = osp_txt_h.max(bh);
        hits.btn_probe = Rect::new(gx + giw - probe_w, y1 + (osp_row_h - bh) / 2, probe_w, bh);
        draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y1, (giw - probe_w - spx(10, s)).max(60), &osp_found_text, SUB_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, hits.btn_probe, probe_lbl, s, pal, osp_en, false, hover_tag == Some("probe"), false, false);

        // ---- Card 2: Dual boot clock ----
        cy += g1_h + spx(10, s);
        let reg_lbl = i18n::tr("Save registry file...");
        let reg_w = (ctx.text.measure_width(reg_lbl, UI_FONT_LPX, s, FontRole::UiRegular) + spx(26, s))
            .max(spx(150, s))
            .min(giw / 2);
        let reg_msg = i18n::tr("Dual-boot systems may keep the hardware clock in local time while Linux uses UTC; when they differ, the clock is hours off after switching. For UTC, import the saved file and restart.");
        let rtc_h = measure_wrapped_height(ctx.text, rtc_now_text, giw, UI_FONT_LPX, s, FontRole::UiRegular);
        let utc_lbl = i18n::tr("Hardware clock in UTC (requires RealTimeIsUniversal on the other OS)");
        let utc_h = measure_wrapped_height(ctx.text, utc_lbl, (giw - spx(24, s)).max(80), UI_FONT_LPX, s, FontRole::UiRegular).max(spx(22, s));
        let reg_note_h = measure_wrapped_height(ctx.text, reg_msg, (giw - reg_w - spx(10, s)).max(60), SUB_FONT_LPX, s, FontRole::UiRegular);
        let g2_content_bottom = cy + card_head_h + rtc_h + spx(8, s) + spx(24, s) + utc_h + spx(10, s) + reg_note_h.max(bh);
        let g2_h = fit_group_height(spx(190, s), cy, g2_content_bottom, card_bot_pad);
        let in2 = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(pad, cy, gw, g2_h), i18n::tr("Dual boot: keep the clock in step"), None, s, pal, true);

        let mut y2 = in2.y;
        y2 += draw_wrapped_text(&mut dlg.surf, ctx.text, gx, y2, giw, rtc_now_text, UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
        y2 += spx(8, s);
        hits.rad_local = draw_radio(&mut dlg.surf, ctx.text, gx, y2, giw, i18n::tr("Hardware clock in local time"), local_rtc, clk_en, hover_tag == Some("rl"), s, pal);
        y2 += spx(24, s);
        hits.rad_utc = draw_radio(&mut dlg.surf, ctx.text, gx, y2, giw, utc_lbl, !local_rtc, clk_en, hover_tag == Some("ru"), s, pal);
        y2 += utc_h + spx(8, s);
        let reg_row_h = reg_note_h.max(bh);
        hits.btn_reg = Rect::new(gx + giw - reg_w, y2 + (reg_row_h - bh) / 2, reg_w, bh);
        draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            gx,
            y2,
            (giw - reg_w - spx(10, s)).max(60),
            reg_msg,
            SUB_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text_dim,
        );
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, hits.btn_reg, reg_lbl, s, pal, true, false, hover_tag == Some("reg"), false, false);

        // ---- Card 3: System failure (read-only / disabled) ----
        cy += g2_h + spx(10, s);
        let g3_h = spx(280, s);
        let in3 = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(pad, cy, gw, g3_h), i18n::tr("System failure"), None, s, pal, true);
        let mut y3 = in3.y;
        draw_checkbox(&mut dlg.surf, ctx.text, gx, y3, giw, i18n::tr("Write an event to the system log"), true, false, false, s, pal);
        y3 += spx(24, s);
        draw_checkbox(&mut dlg.surf, ctx.text, gx, y3, giw, i18n::tr("Automatically restart"), true, false, false, s, pal);
        y3 += spx(26, s);
        let sub_r = Rect::new(gx, y3, giw, spx(146, s));
        let sub_in = draw_sub_card(&mut dlg.surf, ctx.text, sub_r, i18n::tr("Write debugging information"), s, pal, false);
        let sx = sub_in.x;
        let siw = sub_in.w;
        let mut sy3 = sub_in.y;
        draw_combo_box(&mut dlg.surf, ctx.text, Rect::new(sx, sy3, siw, spx(24, s)), i18n::tr("Automatic memory dump"), false, false, false, s, pal);
        sy3 += spx(28, s);
        sy3 += draw_wrapped_text(&mut dlg.surf, ctx.text, sx, sy3, siw, i18n::tr("Dump file:"), SUB_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
        sy3 += spx(3, s);
        let mut df = TextInputState::new("/var/crash", 64);
        df.enabled = false;
        draw_text_input(&mut dlg.surf, ctx.text, Rect::new(sx, sy3, siw, spx(24, s)), &df, false, false, s, pal);
        sy3 += spx(28, s);
        draw_checkbox(&mut dlg.surf, ctx.text, sx, sy3, siw, i18n::tr("Overwrite any existing file"), true, false, false, s, pal);
        sy3 += spx(20, s);
        draw_checkbox(&mut dlg.surf, ctx.text, sx, sy3, siw, i18n::tr("Disable automatic deletion when disk space is low"), false, false, false, s, pal);

        y3 += sub_r.h + spx(8, s);
        draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            gx,
            y3,
            giw,
            i18n::tr("kdump is not installed, so Linux keeps no crash dumps here; after a kernel panic the PC restarts as the kernel decides."),
            SUB_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text_dim,
        );

        cy += g3_h + spx(8, s);
        if !status_text.is_empty() {
            cy += draw_wrapped_text(&mut dlg.surf, ctx.text, pad, cy, gw, status_text, UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
        }
        let content_h = (cy + scroll_y + spx(12, s)).max(body_h);
        let sb_w = spx(12, s);
        let sbx = w - sb_w - spx(4, s);
        let track_h = (body_h - spx(8, s)).max(1);
        hits.sb = VScrollbar::compute(
            sbx,
            spx(4, s),
            sb_w,
            track_h,
            body_h,
            content_h,
            scroll_y,
            VScrollbar::min_thumb_px(sb_w, track_h),
            sb_w.max(spx(16, s)).max(16),
        );
        if let Some(sb) = hits.sb {
            draw_pill_scrollbar(&mut dlg.surf, &sb, hits.sb_drag.is_some(), hits.sb_hover, s, pal);
        }

        // Fixed pinned footer bar (painted cleanly over scrolled body)
        draw_footer_bar(&mut dlg.surf, body_h, w, strip_h, s, pal);
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let preview_lbl = i18n::tr("Show changes...");
        let bw = ctx
            .text
            .measure_width(ok_lbl, UI_FONT_LPX, s, FontRole::UiBold)
            .max(ctx.text.measure_width(cancel_lbl, UI_FONT_LPX, s, FontRole::UiRegular))
            .saturating_add(spx(26, s))
            .max(spx(86, s));
        let pw = (ctx.text.measure_width(preview_lbl, UI_FONT_LPX, s, FontRole::UiRegular) + spx(26, s))
            .max(spx(136, s));
        let bgap = spx(8, s);
        let by = body_h + (strip_h - bh) / 2;
        hits.btn_cancel = Rect::new(w - pad - bw, by, bw, bh);
        hits.btn_ok = Rect::new(hits.btn_cancel.x - bgap - bw, by, bw, bh);
        hits.btn_preview = Rect::new(hits.btn_ok.x - bgap - pw, by, pw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, hits.btn_preview, preview_lbl, s, pal, boot_res.is_some(), false, hover_tag == Some("preview"), false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, hits.btn_ok, ok_lbl, s, pal, boot_en || clk_en, true, hover_tag == Some("ok"), false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, hits.btn_cancel, cancel_lbl, s, pal, true, false, hover_tag == Some("cancel"), false, false);
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
    if let Some(sp) = shot_path {
        let _ = dlg.surf.save_png(sp);
        return;
    }
    dlg.map();
    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);

    let mut enter_click: Option<Event> = None;
    loop {
        let ev = match enter_click.take() {
            Some(ev) => ev,
            None => {
                let Ok(ev) = ctx.conn.wait_for_event() else { break };
                ev
            }
        };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::ConfigureNotify(cn) if cn.window == dlg.win => {
                let (nw, nh) = (cn.width as u32, cn.height as u32);
                if (nw, nh) != (dlg.w, dlg.h) {
                    dlg.w = nw;
                    dlg.h = nh;
                    dlg.surf.ensure_size(ctx.conn, nw, nh);
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                    let mut next_sy = scroll_y;
                    VScrollbar::clamp_to_optional(&mut next_sy, hits.sb.as_ref());
                    if next_sy != scroll_y {
                        scroll_y = next_sy;
                        paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                    }
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                if let (Some(grab), Some(sb)) = (hits.sb_drag, hits.sb) {
                    let ns = sb.drag_scroll(y, grab);
                    if ns != scroll_y {
                        scroll_y = ns;
                        paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                    }
                    continue;
                }
                let next_sb_hover = hits.sb.is_some_and(|sb| sb.hit_track(x, y));
                let sb_changed = next_sb_hover != hits.sb_hover;
                hits.sb_hover = next_sb_hover;
                let nh = if hits.btn_ok.contains(x, y) {
                    Some("ok")
                } else if hits.btn_cancel.contains(x, y) {
                    Some("cancel")
                } else if hits.btn_preview.contains(x, y) {
                    Some("preview")
                } else if hits.btn_reg.contains(x, y) {
                    Some("reg")
                } else if hits.btn_probe.contains(x, y) {
                    Some("probe")
                } else if hits.combo.contains(x, y) {
                    Some("combo")
                } else if hits.chk_list.contains(x, y) {
                    Some("chk_list")
                } else if hits.chk_rec.contains(x, y) {
                    Some("chk_rec")
                } else if hits.chk_osp.contains(x, y) {
                    Some("chk_osp")
                } else if hits.spin_list_up.contains(x, y) {
                    Some("s1u")
                } else if hits.spin_list_dn.contains(x, y) {
                    Some("s1d")
                } else if hits.spin_rec_up.contains(x, y) {
                    Some("s2u")
                } else if hits.spin_rec_dn.contains(x, y) {
                    Some("s2d")
                } else if hits.rad_local.contains(x, y) {
                    Some("rl")
                } else if hits.rad_utc.contains(x, y) {
                    Some("ru")
                } else {
                    None
                };
                if nh != hover_tag || sb_changed {
                    hover_tag = nh;
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                if hits.sb_drag.take().is_some() {
                    hits.sb_hover = hits.sb.is_some_and(|sb| sb.hit_track(br.event_x as i32, br.event_y as i32));
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    let max_sc = hits
                        .sb
                        .map(|sb| sb.max_scroll)
                        .unwrap_or_else(|| (spx(680, ctx.scale) - dlg.h as i32).max(0));
                    scroll_y = (scroll_y + if dir > 0 { -spx(24, ctx.scale) } else { spx(24, ctx.scale) }).clamp(0, max_sc);
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                    continue;
                }
                if bp.detail != 1 {
                    continue;
                }
                if let Some(sb) = hits.sb {
                    if let Some((grab, jump)) = sb.on_press(x, y) {
                        hits.sb_drag = Some(grab);
                        hits.sb_hover = true;
                        if let Some(ns) = jump {
                            scroll_y = ns;
                        }
                        paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                        continue;
                    }
                }
                if hits.btn_cancel.contains(x, y) {
                    break;
                }
                if hits.btn_reg.contains(x, y) {
                    let dest = paths::home_dir().join(rules::REG_NAME);
                    match fs::write(&dest, rules::reg_bytes()) {
                        Ok(()) => {
                            let body = i18n::tr("Saved {0}.\n\nIn the other OS: open it (double-click, Yes), then restart. From then on it keeps the hardware clock in UTC, as Linux does.")
                                .replace("{0}", &dest.display().to_string());
                            show_message_dialog(
                                ctx,
                                Some(dlg.win),
                                i18n::tr("Startup and Recovery"),
                                &body,
                                None,
                                MsgIcon::Info,
                                &[("ok", i18n::tr("OK"))],
                                "ok",
                                &mut |_| {},
                            );
                        }
                        Err(e) => {
                            show_message_dialog(
                                ctx,
                                Some(dlg.win),
                                i18n::tr("Startup and Recovery"),
                                i18n::tr("The file was not saved."),
                                Some(&e.to_string()),
                                MsgIcon::Error,
                                &[("ok", i18n::tr("OK"))],
                                "ok",
                                &mut |_| {},
                            );
                        }
                    }
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                    continue;
                }
                if boot_en && hits.combo.contains(x, y) && !entries.is_empty() {
                    let items: Vec<MenuItem> = entries
                        .iter()
                        .enumerate()
                        .map(|(i, (lbl, _))| MenuItem::action(i.to_string(), lbl.clone()))
                        .collect();
                    let (rx, ry) = root_pos_for(ctx.conn, dlg.win, hits.combo.x, hits.combo.y + hits.combo.h);
                    if let Some(id) = context_menu::show_context_menu_themed(ctx.conn, ctx.screen_num, ctx.text, ctx.icons, &items, rx, ry, ctx.scale, None, Some(ctx.pal.light)) {
                        if let Ok(idx) = id.parse::<usize>() {
                            if idx < entries.len() {
                                selected_idx = idx;
                            }
                        }
                    }
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                    continue;
                }
                if boot_en && hits.chk_list.contains(x, y) {
                    list_on = !list_on;
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if boot_en && list_on && hits.spin_list_up.contains(x, y) {
                    list_time = (list_time + 1).min(999);
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if boot_en && list_on && hits.spin_list_dn.contains(x, y) {
                    list_time = (list_time - 1).max(0);
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if boot_en && hits.chk_rec.contains(x, y) {
                    rec_on = !rec_on;
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if boot_en && rec_on && hits.spin_rec_up.contains(x, y) {
                    rec_time = (rec_time + 1).min(999);
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if boot_en && rec_on && hits.spin_rec_dn.contains(x, y) {
                    rec_time = (rec_time - 1).max(0);
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if osp_en && hits.chk_osp.contains(x, y) {
                    osp_on = !osp_on;
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if clk_en && hits.rad_local.contains(x, y) {
                    local_rtc = true;
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if clk_en && hits.rad_utc.contains(x, y) {
                    local_rtc = false;
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if osp_en && hits.btn_probe.contains(x, y) {
                    match helper.probe_others() {
                        Ok(val) => {
                            let found = val.as_array().cloned().unwrap_or_default();
                            let msg = if found.is_empty() {
                                i18n::tr("os-prober found no other operating system on this PC's drives.").into()
                            } else {
                                let lines: Vec<String> = found
                                    .iter()
                                    .map(|f| {
                                        let nm = f.get("name").and_then(Value::as_str).unwrap_or("");
                                        let dev = f.get("device").and_then(Value::as_str).unwrap_or("");
                                        i18n::tr("{0} on {1}").replace("{0}", nm).replace("{1}", dev)
                                    })
                                    .collect();
                                i18n::tr("os-prober found:\n\n{0}").replace("{0}", &lines.join("\n"))
                            };
                            show_message_dialog(ctx, Some(dlg.win), i18n::tr("Startup and Recovery"), &msg, None, MsgIcon::Info, &[("ok", i18n::tr("OK"))], "ok", &mut |_| {});
                        }
                        Err(e) if e.kind == "Dismissed" => {
                            status_text = i18n::tr("Nothing was changed: the password window was closed.").into();
                        }
                        Err(e) => {
                            show_message_dialog(ctx, Some(dlg.win), i18n::tr("Startup and Recovery"), i18n::tr("os-prober could not look for other systems."), Some(&e.message), MsgIcon::Error, &[("ok", i18n::tr("OK"))], "ok", &mut |_| {});
                        }
                    }
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if boot_res.is_some() && hits.btn_preview.contains(x, y) {
                    let mut req = serde_json::Map::new();
                    let cur_def = entries.get(selected_idx).map(|x| x.1.clone()).unwrap_or_default();
                    if cur_def != start_tuple.0 {
                        req.insert("default".into(), json!(cur_def));
                    }
                    req.insert("menu".into(), json!(list_on));
                    req.insert("timeout".into(), json!(if list_on { list_time } else { 0 }));
                    if (if rec_on { rec_time } else { 0 }) != (if start_tuple.3 { start_tuple.4 } else { 0 }) {
                        req.insert("recordfail_timeout".into(), json!(if rec_on { rec_time } else { 0 }));
                    }
                    if osp_en && osp_on != start_tuple.5 {
                        req.insert("os_prober".into(), json!(osp_on));
                    }
                    match helper.preview_boot(&req) {
                        Ok(diff) => {
                            show_diff_dialog(
                                ctx,
                                Some(dlg.win),
                                i18n::tr("Startup and Recovery"),
                                i18n::tr("What OK would write to /etc/default/grub (then update-grub rebuilds the boot menu; it also looks for other systems with os-prober):"),
                                &diff,
                                &mut |_| {},
                            );
                        }
                        Err(e) => {
                            show_message_dialog(ctx, Some(dlg.win), i18n::tr("Startup and Recovery"), &e.message, None, MsgIcon::Error, &[("ok", i18n::tr("OK"))], "ok", &mut |_| {});
                        }
                    }
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                } else if (boot_en || clk_en) && hits.btn_ok.contains(x, y) {
                    let cur_def = entries.get(selected_idx).map(|x| x.1.clone()).unwrap_or_default();
                    let mut req = serde_json::Map::new();
                    if boot_en {
                        if cur_def != start_tuple.0 {
                            req.insert("default".into(), json!(cur_def));
                        }
                        if (list_on, list_time) != (start_tuple.1, start_tuple.2) {
                            req.insert("menu".into(), json!(list_on));
                            req.insert("timeout".into(), json!(if list_on { list_time } else { 0 }));
                        }
                        if (rec_on, rec_time) != (start_tuple.3, start_tuple.4) {
                            req.insert("recordfail_timeout".into(), json!(if rec_on { rec_time } else { 0 }));
                        }
                        if osp_en && osp_on != start_tuple.5 {
                            req.insert("os_prober".into(), json!(osp_on));
                        }
                    }
                    let clk_chg = clk_en && local_rtc != init_local_rtc;
                    if req.is_empty() && !clk_chg {
                        break;
                    }
                    let mut stay_open = false;
                    if clk_chg {
                        let ok = show_red_warning_dialog(
                            ctx,
                            Some(dlg.win),
                            i18n::tr("Startup and Recovery"),
                            i18n::tr("Change how the hardware clock keeps time?"),
                            i18n::tr("Some operating systems read the hardware clock as local time, Linux as UTC (world time). When they disagree, the clock is off by your time zone's hours after switching systems."),
                            &[
                                if local_rtc {
                                    i18n::tr("Hardware clock in local time: another OS then shows the right time with no change there.").into()
                                } else {
                                    i18n::tr("Hardware clock in UTC: another OS needs the registry file (RealTimeIsUniversal=1), or its clock is off by your time zone's hours.").into()
                                },
                                i18n::tr("You are asked for your password (timedated).").into(),
                            ],
                            None,
                            None,
                            i18n::tr("Change"),
                            &mut |_| {},
                        );
                        if !ok {
                            paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                            continue;
                        }
                        match TimedatedClient.set_local_rtc(local_rtc) {
                            Ok(()) => {
                                log_change("clock", &[], &[], &[]);
                                if !local_rtc {
                                    stay_open = true;
                                    rtc_now_text = i18n::tr("Now: UTC, as Linux keeps it; dual-boot OS needs RealTimeIsUniversal=1 to agree.").into();
                                    status_text = i18n::tr("The hardware clock keeps UTC now. Save the registry file with \"Save registry file...\" below; OK closes this window.").into();
                                    show_message_dialog(
                                        ctx,
                                        Some(dlg.win),
                                        i18n::tr("Startup and Recovery"),
                                        i18n::tr("The hardware clock now keeps UTC.\n\nSave the registry file (the button in this dialog) and import it in the other OS, or its clock is off after the next switch."),
                                        None,
                                        MsgIcon::Info,
                                        &[("ok", i18n::tr("OK"))],
                                        "ok",
                                        &mut |_| {},
                                    );
                                }
                            }
                            Err(e) => {
                                status_text = if e.kind == "Dismissed" {
                                    i18n::tr("Nothing was changed: the password window was closed.").into()
                                } else {
                                    i18n::tr("The clock mode was not changed: {0}")
                                        .replace("{0}", &e.message)
                                };
                                paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                                continue;
                            }
                        }
                    }
                    if !req.is_empty() {
                        let ok = show_red_warning_dialog(
                            ctx,
                            Some(dlg.win),
                            i18n::tr("Startup and Recovery"),
                            i18n::tr("Change how this PC starts?"),
                            i18n::tr("A wrong default can start another system instead of this one."),
                            &[
                                i18n::tr("/etc/default/grub is copied first; update-grub then rebuilds the boot menu, and if it fails both files are put back.").into(),
                                i18n::tr("You are asked for your password every time.").into(),
                            ],
                            None,
                            None,
                            i18n::tr("Change"),
                            &mut |_| {},
                        );
                        if !ok {
                            paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                            continue;
                        }
                        req.insert("base".into(), json!(base_hash));
                        match helper.set_boot(&req) {
                            Ok(_) => {
                                log_change("boot", &[], &[], &[]);
                                show_message_dialog(ctx, Some(dlg.win), i18n::tr("Startup and Recovery"), i18n::tr("The boot menu was rebuilt."), None, MsgIcon::Info, &[("ok", i18n::tr("OK"))], "ok", &mut |_| {});
                            }
                            Err(e) => {
                                status_text = if e.kind == "Dismissed" {
                                    i18n::tr("Nothing was changed: the password window was closed.").into()
                                } else {
                                    i18n::tr("The boot menu was not changed: {0}")
                                        .replace("{0}", &e.message)
                                };
                                paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                                continue;
                            }
                        }
                    }
                    if !stay_open {
                        break;
                    }
                    paint(&mut dlg, ctx, &entries, selected_idx, list_on, list_time, rec_on, rec_time, osp_on, local_rtc, &rtc_now_text, &status_text, scroll_y, hover_tag, &mut hits);
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    break;
                }
                // Enter = the default OK button; the click path keeps its own enabled checks.
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    enter_click = Some(click_at_center(dlg.win, hits.btn_ok, kp.time));
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Performance Options (`--performance`) + Virtual Memory
// ---------------------------------------------------------------------------

/// Bottom line of the Visual Effects tab.
const EFFECTS_HINT: &str =
    "All visual effects apply live with zero full-screen compositor overhead — fullscreen games stay at native latency.";

fn show_virtual_memory_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    swap: &SwapInfo,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let Ok(mut dlg) = ModalWin::create(ctx, parent, i18n::tr("Virtual Memory"), 460, 490, false, None) else {
        return;
    };
    let mut ok_r = Rect::default();
    let mut cancel_r = Rect::default();
    let mut hover: Option<u8> = None;

    let rows: Vec<TableRowData> = swap
        .areas
        .iter()
        .map(|a| TableRowData {
            cells: vec![i18n::tr_dyn(&a.label).into_owned(), i18n::unit_priority(a.size / 1_048_576, a.priority)],
            disabled: false,
            icon: None,
        })
        .collect();
    let tbl = TableState::default();

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 hover: Option<u8>,
                 ok_r: &mut Rect,
                 cancel_r: &mut Rect| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);
        let pad = spx(12, s);
        let strip_h = spx(48, s);
        let gw = w - pad * 2;
        let mut cy = pad;
        draw_checkbox(&mut dlg.surf, ctx.text, pad, cy, gw, i18n::tr("Automatically manage paging file size for all drives"), false, false, false, s, pal);
        cy += spx(28, s);

        let g1_h = spx(222, s);
        let in1 = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(pad, cy, gw, g1_h), i18n::tr("Paging file size for each drive"), None, s, pal, true);
        let mut y1 = in1.y;
        draw_table(&mut dlg.surf, ctx.text, Rect::new(in1.x, y1, in1.w, spx(92, s)), &[i18n::tr("Drive [Volume Label]"), i18n::tr("Paging File Size (MB)")], &[240, 150], &rows, &tbl, s, pal);
        y1 += spx(98, s);
        let sel_lbl_raw = swap.areas.first().map(|a| i18n::tr_dyn(&a.label)).unwrap_or_else(|| std::borrow::Cow::Borrowed("-"));
        let sel_txt = i18n::tr("Selected drive:   {0}").replace("{0}", &sel_lbl_raw);
        y1 += draw_wrapped_text(&mut dlg.surf, ctx.text, in1.x, y1, in1.w, &sel_txt, UI_FONT_LPX, s, FontRole::UiBold, pal.text);
        y1 += spx(6, s);
        draw_radio(&mut dlg.surf, ctx.text, in1.x, y1, in1.w, i18n::tr("Custom size:"), false, false, false, s, pal);
        y1 += spx(20, s);
        draw_radio(&mut dlg.surf, ctx.text, in1.x, y1, in1.w, i18n::tr("System managed size"), false, false, false, s, pal);
        y1 += spx(20, s);
        draw_radio(&mut dlg.surf, ctx.text, in1.x, y1, in1.w, i18n::tr("No paging file"), false, false, false, s, pal);

        cy += g1_h + spx(10, s);
        let g2_h = spx(126, s);
        let in2 = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(pad, cy, gw, g2_h), i18n::tr("Total paging file size for all drives"), None, s, pal, true);
        let mut y2 = in2.y;
        let mb = i18n::mb_unit();
        let vm_rows = [
            (i18n::tr("Minimum allowed:"), format!("0 {mb}")),
            (i18n::tr("Recommended:"), format!("{} {mb}", swap.ram / 1_048_576 / 4)),
            (i18n::tr("Currently allocated:"), format!("{} {mb}", swap.total / 1_048_576)),
            (i18n::tr("Swappiness / page-cluster:"), format!("{} / {}", swap.swappiness, swap.page_cluster)),
        ];
        let lbl_col_w = vm_rows
            .iter()
            .map(|(a, _)| ctx.text.measure_width(a, UI_FONT_LPX, s, FontRole::UiRegular) + spx(12, s))
            .max()
            .unwrap_or(0)
            .max(spx(210, s))
            .min(in2.w - spx(80, s));
        for (a, b) in vm_rows {
            draw_wrapped_text(&mut dlg.surf, ctx.text, in2.x, y2, lbl_col_w - spx(8, s), a, UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
            draw_wrapped_text(&mut dlg.surf, ctx.text, in2.x + lbl_col_w, y2, (in2.w - lbl_col_w).max(40), &b, UI_FONT_LPX, s, FontRole::UiBold, pal.text);
            y2 += spx(20, s);
        }

        cy += g2_h + spx(8, s);
        draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            pad,
            cy,
            gw,
            i18n::tr("Swap is tuned by hand; it is shown here, not changed."),
            SUB_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text_dim,
        );

        draw_footer_bar(&mut dlg.surf, h - strip_h, w, strip_h, s, pal);
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let bw = ctx
            .text
            .measure_width(ok_lbl, UI_FONT_LPX, s, FontRole::UiBold)
            .max(ctx.text.measure_width(cancel_lbl, UI_FONT_LPX, s, FontRole::UiRegular))
            .saturating_add(spx(26, s))
            .max(spx(86, s));
        let bh = spx(28, s);
        let by = h - strip_h + (strip_h - bh) / 2;
        *cancel_r = Rect::new(w - pad - bw, by, bw, bh);
        *ok_r = Rect::new(cancel_r.x - spx(8, s) - bw, by, bw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *ok_r, ok_lbl, s, pal, true, true, hover == Some(1), false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *cancel_r, cancel_lbl, s, pal, true, false, hover == Some(2), false, false);
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, hover, &mut ok_r, &mut cancel_r);
    dlg.map();
    paint(&mut dlg, ctx, hover, &mut ok_r, &mut cancel_r);

    while let Ok(ev) = ctx.conn.wait_for_event() {
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, hover, &mut ok_r, &mut cancel_r);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                let nh = if ok_r.contains(x, y) { Some(1) } else if cancel_r.contains(x, y) { Some(2) } else { None };
                if nh != hover {
                    hover = nh;
                    paint(&mut dlg, ctx, hover, &mut ok_r, &mut cancel_r);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if ok_r.contains(x, y) || cancel_r.contains(x, y) {
                    break;
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE || sym == XK_RETURN || sym == XK_KP_ENTER {
                    break;
                }
            }
            _ => {}
        }
    }
}

pub fn show_performance_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    shot_path: Option<&Path>,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let Ok(mut dlg) = ModalWin::create(
        ctx,
        parent,
        i18n::tr("Performance Options"),
        540,
        610,
        false,
        if parent.is_none() { Some("performance") } else { None },
    ) else {
        return;
    };

    let gate = sysbus::gate();
    let swap = sysinfo::swaps();
    let state0 = sysinfo::effects();
    // What is on disk now; `eff_vals` is what the dialog shows. Apply writes only the difference.
    let mut eff_base: BTreeMap<String, bool> = sysinfo::EFFECTS
        .iter()
        .map(|&(k, _)| (k.to_string(), state0.get(k).and_then(|x| *x).unwrap_or(false)))
        .collect();
    let mut eff_vals = eff_base.clone();
    let mut mit_state = sysinfo::mitigations();
    let mut mit_want_on = mit_state.next_boot;
    let nx_ok = rules::read_text(Path::new("/proc/cpuinfo")).contains(" nx ");

    let mut active_tab = 0usize;
    let mut preset_idx = sysinfo::matching_preset(&eff_vals); // 0=auto,1=appearance,2=performance,3=custom
    let mut tab_rects: Vec<Rect> = Vec::new();
    let mut radio_rects: Vec<Rect> = Vec::new();
    let mut eff_rects: Vec<(usize, Rect)> = Vec::new();
    let mut eff_sb = EffScrollState::default();
    let mut eff_hover: Option<usize> = None;
    let mut vm_btn = Rect::default();
    let mut mit_on_r = Rect::default();
    let mut mit_off_r = Rect::default();
    let mut ok_r = Rect::default();
    let mut cancel_r = Rect::default();
    let mut apply_r = Rect::default();
    let mut vuln_r = Rect::default();
    let mut vtbl = TableState::default();
    let mut hover_tab: Option<usize> = None;

    let eff_changes = |eff_vals: &BTreeMap<String, bool>, eff_base: &BTreeMap<String, bool>| -> BTreeMap<String, bool> {
        eff_vals
            .iter()
            .filter(|(k, v)| eff_base.get(*k) != Some(*v))
            .map(|(k, &v)| (k.clone(), v))
            .collect()
    };
    let has_changes = |eff_vals: &BTreeMap<String, bool>, eff_base: &BTreeMap<String, bool>, mit_want_on: bool, mit_state: &rules::MitigationsState| -> bool {
        if gate.is_some() {
            return false;
        }
        let eff_chg = !eff_changes(eff_vals, eff_base).is_empty();
        let mit_chg = mit_want_on != mit_state.next_boot && mit_state.helper_installed;
        eff_chg || mit_chg
    };

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 active_tab: usize,
                 preset_idx: usize,
                 eff_vals: &BTreeMap<String, bool>,
                 eff_base: &BTreeMap<String, bool>,
                 mit_want_on: bool,
                 mit_state: &rules::MitigationsState,
                 hover_tab: Option<usize>,
                 tab_rects: &mut Vec<Rect>,
                 radio_rects: &mut Vec<Rect>,
                 eff_rects: &mut Vec<(usize, Rect)>,
                 eff_sb: &mut EffScrollState,
                 eff_hover: Option<usize>,
                 vm_btn: &mut Rect,
                 mit_on_r: &mut Rect,
                 mit_off_r: &mut Rect,
                 ok_r: &mut Rect,
                 cancel_r: &mut Rect,
                 apply_r: &mut Rect,
                 vuln_r: &mut Rect,
                 vtbl: &TableState| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);

        let pad = spx(12, s);
        let top_pad = spx(10, s);
        let strip_h = spx(48, s);
        let body_bottom = h - strip_h;
        let titles = [
            i18n::tr("Visual Effects"),
            i18n::tr("Advanced"),
            i18n::tr("Data Execution Prevention"),
            i18n::tr("CPU Mitigations"),
        ];
        let (tr, pane) = draw_tab_widget(&mut dlg.surf, ctx.text, pad, top_pad, w - pad * 2, body_bottom - top_pad - spx(8, s), &titles, active_tab, hover_tab, s, pal);
        *tab_rects = tr;

        radio_rects.clear();
        eff_rects.clear();
        eff_sb.sb = None;
        let x = pane.x;
        let pw = pane.w;
        let mut cy = pane.y;

        match active_tab {
            0 => {
                let inner = draw_section_card(
                    &mut dlg.surf,
                    ctx.text,
                    pane,
                    i18n::tr("Visual Effects"),
                    Some(i18n::tr("Select settings for the appearance and performance of NFUA OS on this computer")),
                    s,
                    pal,
                    true,
                );
                let mut iy = inner.y;
                let labels = [
                    i18n::tr("Let NFUA OS choose what's best for my computer"),
                    i18n::tr("Adjust for best appearance"),
                    i18n::tr("Adjust for best performance"),
                    i18n::tr("Custom:"),
                ];
                for (i, lbl) in labels.iter().enumerate() {
                    let r = draw_radio(&mut dlg.surf, ctx.text, inner.x, iy, inner.w, lbl, preset_idx == i, gate.is_none(), false, s, pal);
                    radio_rects.push(r);
                    iy += spx(22, s);
                }
                iy += spx(6, s);
                let eff_hint = i18n::tr(EFFECTS_HINT);
                let hint_h = measure_wrapped_height(ctx.text, eff_hint, inner.w, SUB_FONT_LPX, s, FontRole::UiRegular);
                let (_, _, lh) = ctx.text.line_metrics(UI_FONT_LPX, s, FontRole::UiRegular);
                let cb_h = lh.max(spx(15, s)) + spx(2, s);
                let row_h = spx(24, s).max(cb_h + spx(4, s));
                let b = bdr_px(s);
                let inner_pad = spx(4, s);
                let total = sysinfo::EFFECTS.len();
                let room = inner.y + inner.h - hint_h - spx(8, s) - iy - inner_pad * 2;
                let vis = ((room / row_h).max(3) as usize).min(total);
                eff_sb.max_scroll = total - vis;
                eff_sb.scroll = eff_sb.scroll.min(eff_sb.max_scroll);
                let first = eff_sb.scroll;
                let lr = Rect::new(inner.x, iy, inner.w, row_h * vis as i32 + inner_pad * 2);
                eff_sb.list = lr;
                let lrad = spx(8, s).min((lr.w.min(lr.h) / 2).max(0));
                fill_rounded_rect(&mut dlg.surf, lr.x, lr.y, lr.w, lr.h, lrad, pal.table);

                let sb_w = spx(12, s);
                let track_h = (lr.h - spx(6, s)).max(1);
                let sb = VScrollbar::from_counts(
                    lr.x + lr.w - b - sb_w - spx(3, s),
                    lr.y + spx(3, s),
                    sb_w,
                    track_h,
                    vis as i32,
                    total as i32,
                    first as i32,
                    VScrollbar::min_thumb_px(sb_w, track_h),
                    sb_w.max(spx(16, s)).max(16),
                );
                eff_sb.sb = sb;
                let row_w = lr.w - b * 2 - if sb.is_some() { sb_w + spx(6, s) } else { spx(4, s) };
                let avail = gate.is_none();
                let mut ey = lr.y + inner_pad;
                for (i, &(k, lbl)) in sysinfo::EFFECTS.iter().enumerate().skip(first).take(vis) {
                    let row = Rect::new(lr.x + b + spx(3, s), ey, row_w, row_h);
                    if avail && eff_hover == Some(i) {
                        fill_rounded_rect(&mut dlg.surf, row.x, row.y + spx(1, s), row.w, row.h - spx(2, s), spx(5, s), pal.table_hover);
                    }
                    let checked = *eff_vals.get(k).unwrap_or(&false);
                    let cx = row.x + spx(8, s);
                    draw_checkbox(&mut dlg.surf, ctx.text, cx, ey + (row_h - cb_h) / 2, row.x + row.w - cx - spx(6, s), i18n::tr(lbl), checked, avail, avail && eff_hover == Some(i), s, pal);
                    eff_rects.push((i, row));
                    ey += row_h;
                }
                if let Some(sb) = sb {
                    draw_pill_scrollbar(&mut dlg.surf, &sb, eff_sb.drag.is_some(), eff_sb.hover, s, pal);
                }
                stroke_rounded_rect(&mut dlg.surf, lr.x, lr.y, lr.w, lr.h, lrad, b, pal.field_border);
                iy += lr.h + spx(8, s);
                draw_wrapped_text(&mut dlg.surf, ctx.text, inner.x, iy, inner.w, eff_hint, SUB_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
            }
            1 => {
                let g1_h = spx(146, s);
                let in1 = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(x, cy, pw, g1_h), i18n::tr("Processor scheduling"), None, s, pal, true);
                let mut y1 = in1.y;
                y1 += draw_wrapped_text(&mut dlg.surf, ctx.text, in1.x, y1, in1.w, i18n::tr("Choose how to allocate processor resources."), UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
                y1 += spx(8, s);
                y1 += draw_wrapped_text(&mut dlg.surf, ctx.text, in1.x, y1, in1.w, i18n::tr("Adjust for best performance of:"), UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
                y1 += spx(6, s);
                draw_radio(&mut dlg.surf, ctx.text, in1.x, y1, in1.w, i18n::tr("Programs"), true, false, false, s, pal);
                y1 += spx(22, s);
                draw_radio(&mut dlg.surf, ctx.text, in1.x, y1, in1.w, i18n::tr("Background services"), false, false, false, s, pal);

                cy += g1_h + spx(10, s);
                let g2_h = spx(150, s);
                let in2 = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(x, cy, pw, g2_h), i18n::tr("Virtual memory"), None, s, pal, true);
                let mut y2 = in2.y;
                y2 += draw_wrapped_text(&mut dlg.surf, ctx.text, in2.x, y2, in2.w, i18n::tr("A paging file is an area on the hard disk that NFUA OS uses as if it were RAM."), UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
                y2 += spx(12, s);
                let sz_str = i18n::format_size(swap.total);
                let tot_line = i18n::tr("Total paging file size for all drives:   {0}")
                    .replace("{0}", &sz_str);
                draw_wrapped_text(&mut dlg.surf, ctx.text, in2.x, y2, in2.w, &tot_line, UI_FONT_LPX, s, FontRole::UiBold, pal.text);
                let vm_lbl = i18n::tr("Change...");
                let bw = (ctx.text.measure_width(vm_lbl, UI_FONT_LPX, s, FontRole::UiRegular) + spx(26, s))
                    .max(spx(104, s))
                    .min(in2.w / 2);
                let bh = spx(28, s);
                *vm_btn = Rect::new(in2.x + in2.w - bw, in2.y + in2.h - bh, bw, bh);
                draw_button(&mut dlg.surf, ctx.text, ctx.icons, *vm_btn, vm_lbl, s, pal, true, false, false, false, false);
            }
            2 => {
                let g1_h = spx(218, s);
                let inner = draw_section_card(
                    &mut dlg.surf,
                    ctx.text,
                    Rect::new(x, cy, pw, g1_h),
                    i18n::tr("Data Execution Prevention (DEP)"),
                    Some(i18n::tr("Helps protect memory against damage from unauthorized code execution")),
                    s,
                    pal,
                    true,
                );
                let mut iy = inner.y;
                draw_radio(&mut dlg.surf, ctx.text, inner.x, iy, inner.w, i18n::tr("Turn on DEP for essential NFUA OS programs and services only"), false, false, false, s, pal);
                iy += spx(24, s);
                draw_radio(&mut dlg.surf, ctx.text, inner.x, iy, inner.w, i18n::tr("Turn on DEP for all programs and services except those I select:"), true, false, false, s, pal);
                let note = if nx_ok {
                    i18n::tr("Your computer's processor supports hardware-based DEP (the NX bit), and Linux uses it for all programs.")
                } else {
                    i18n::tr("The NX bit was not found in /proc/cpuinfo.")
                };
                iy += spx(34, s);
                draw_banner(&mut dlg.surf, ctx.text, inner.x, iy, inner.w, note, pal.note_bg, pal.note_line, pal.text, s);
            }
            _ => {
                let g1_h = spx(96, s);
                let in1 = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(x, cy, pw, g1_h), i18n::tr("CPU security mitigations status"), None, s, pal, true);
                let mut y1 = in1.y;
                let cur_lbl = i18n::tr_dyn(&mit_state.current_label);
                let cur_line = i18n::tr("Current boot:   {0}").replace("{0}", &cur_lbl);
                draw_wrapped_text(&mut dlg.surf, ctx.text, in1.x, y1, in1.w, &cur_line, UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
                y1 += spx(22, s);
                let nxt_val = i18n::tr_dyn(&mit_state.next_label);
                let nxt = if mit_state.pending_reboot {
                    i18n::tr("{0} (pending reboot)").replace("{0}", &nxt_val)
                } else {
                    nxt_val.into_owned()
                };
                let nxt_line = i18n::tr("Next boot:      {0}").replace("{0}", &nxt);
                draw_wrapped_text(&mut dlg.surf, ctx.text, in1.x, y1, in1.w, &nxt_line, UI_FONT_LPX, s, FontRole::UiBold, pal.text);

                cy += g1_h + spx(10, s);
                let g2_h = spx(172, s);
                let in2 = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(x, cy, pw, g2_h), i18n::tr("Boot policy (/etc/default/grub.d/60-nfua-mitigations.cfg)"), None, s, pal, true);
                let mut y2 = in2.y;
                let mit_en = gate.is_none() && mit_state.helper_installed;
                *mit_on_r = draw_radio(&mut dlg.surf, ctx.text, in2.x, y2, in2.w, i18n::tr("On — Safe Default (recommended)"), mit_want_on, mit_en, false, s, pal);
                y2 += spx(22, s);
                *mit_off_r = draw_radio(&mut dlg.surf, ctx.text, in2.x, y2, in2.w, i18n::tr("Off — Max Performance (mitigations=off)"), !mit_want_on, mit_en, false, s, pal);
                y2 += spx(26, s);
                draw_wrapped_text(
                    &mut dlg.surf,
                    ctx.text,
                    in2.x,
                    y2,
                    in2.w,
                    i18n::tr("Trade-off disclosure: Disabling CPU mitigations stops hardware and kernel protections against speculative-execution and side-channel leaks. Changes require a reboot and administrator password."),
                    SUB_FONT_LPX,
                    s,
                    FontRole::UiRegular,
                    pal.text_dim,
                );

                cy += g2_h + spx(10, s);
                let s_sum = &mit_state.summary;
                let sum_line = if i18n::is_uk() {
                    format!(
                        "{} {} ({} пом'якшено, {} вразливі, {} не стосується)",
                        s_sum.total,
                        i18n::uk_plural(s_sum.total, "запис", "записи", "записів"),
                        s_sum.mitigated,
                        s_sum.vulnerable,
                        s_sum.not_affected
                    )
                } else {
                    i18n::tr("{0} entries ({1} mitigated, {2} vulnerable, {3} not affected)")
                        .replace("{0}", &s_sum.total.to_string())
                        .replace("{1}", &s_sum.mitigated.to_string())
                        .replace("{2}", &s_sum.vulnerable.to_string())
                        .replace("{3}", &s_sum.not_affected.to_string())
                };
                let rem_card_h = (pane.y + pane.h - cy).max(spx(110, s));
                let in3 = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(x, cy, pw, rem_card_h), i18n::tr("Kernel CPU Vulnerability Status"), Some(&sum_line), s, pal, true);
                let vrows: Vec<TableRowData> = mit_state
                    .vulnerabilities
                    .iter()
                    .map(|v| TableRowData {
                        cells: vec![v.name.clone(), v.status.clone()],
                        disabled: false,
                        icon: None,
                    })
                    .collect();
                *vuln_r = in3;
                draw_table(&mut dlg.surf, ctx.text, *vuln_r, &[i18n::tr("Vulnerability"), i18n::tr("Status")], &[145, 300], &vrows, vtbl, s, pal);
            }
        }

        draw_footer_bar(&mut dlg.surf, body_bottom, w, strip_h, s, pal);
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let apply_lbl = i18n::tr("Apply");
        let bw = ctx
            .text
            .measure_width(ok_lbl, UI_FONT_LPX, s, FontRole::UiBold)
            .max(ctx.text.measure_width(cancel_lbl, UI_FONT_LPX, s, FontRole::UiRegular))
            .max(ctx.text.measure_width(apply_lbl, UI_FONT_LPX, s, FontRole::UiRegular))
            .saturating_add(spx(26, s))
            .max(spx(86, s));
        let bh = spx(28, s);
        let bgap = spx(8, s);
        let by = body_bottom + (strip_h - bh) / 2;
        *apply_r = Rect::new(w - pad - bw, by, bw, bh);
        *cancel_r = Rect::new(apply_r.x - bgap - bw, by, bw, bh);
        *ok_r = Rect::new(cancel_r.x - bgap - bw, by, bw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *ok_r, ok_lbl, s, pal, true, true, false, false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *cancel_r, cancel_lbl, s, pal, true, false, false, false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *apply_r, apply_lbl, s, pal, has_changes(eff_vals, eff_base, mit_want_on, mit_state), false, false, false, false);
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
    if let Some(sp) = shot_path {
        let _ = dlg.surf.save_png(sp);
        return;
    }
    dlg.map();
    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);

    let mut enter_click: Option<Event> = None;
    loop {
        let ev = match enter_click.take() {
            Some(ev) => ev,
            None => {
                let Ok(ev) = ctx.conn.wait_for_event() else { break };
                ev
            }
        };
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                if active_tab == 0 && eff_sb.drag.is_some() {
                    if eff_sb.on_motion(x, y) {
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    }
                    continue;
                }
                if active_tab == 3 && vtbl.sb_drag.is_some() {
                    if vtbl.sb_motion(vuln_r, true, mit_state.vulnerabilities.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    }
                    continue;
                }
                let eff_sb_changed = active_tab == 0 && eff_sb.on_motion(x, y);
                let sb_changed = active_tab == 3
                    && vtbl.sb_motion(vuln_r, true, mit_state.vulnerabilities.len(), ctx.scale, x, y);
                let nt = tab_rects.iter().position(|r| r.contains(x, y));
                let ne = if active_tab == 0 && gate.is_none() {
                    eff_rects.iter().find(|(_, r)| r.contains(x, y)).map(|(i, _)| *i)
                } else {
                    None
                };
                if nt != hover_tab || eff_sb_changed || sb_changed || ne != eff_hover {
                    hover_tab = nt;
                    eff_hover = ne;
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                let (x, y) = (br.event_x as i32, br.event_y as i32);
                let c1 = eff_sb.on_release(x, y);
                let c2 = vtbl.sb_release(x, y);
                if c1 || c2 {
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    if active_tab == 0 && eff_sb.list.contains(x, y) {
                        let next = if dir > 0 { eff_sb.scroll.saturating_sub(1) } else { (eff_sb.scroll + 1).min(eff_sb.max_scroll) };
                        if next != eff_sb.scroll {
                            eff_sb.scroll = next;
                            paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                            // The row under the pointer changed: highlight the new one.
                            let ne = if gate.is_none() { eff_rects.iter().find(|(_, r)| r.contains(x, y)).map(|(i, _)| *i) } else { None };
                            if ne != eff_hover {
                                eff_hover = ne;
                                paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                            }
                        }
                    } else if active_tab == 3 && vuln_r.contains(x, y) {
                        let vis = vtbl.visible_count(vuln_r, true, ctx.scale);
                        vtbl.scroll_by(if dir > 0 { -1 } else { 1 }, mit_state.vulnerabilities.len(), vis);
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    }
                    continue;
                }
                if bp.detail != 1 {
                    continue;
                }
                if active_tab == 0 && eff_sb.on_press(x, y) {
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    continue;
                }
                if active_tab == 3 && vtbl.sb_press(vuln_r, true, mit_state.vulnerabilities.len(), ctx.scale, x, y) {
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    continue;
                }
                if let Some(t) = tab_rects.iter().position(|r| r.contains(x, y)) {
                    active_tab = t;
                    eff_sb.drag = None;
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    continue;
                }
                if cancel_r.contains(x, y) {
                    break;
                }
                if active_tab == 0 && gate.is_none() {
                    if let Some(ri) = radio_rects.iter().position(|r| r.contains(x, y)) {
                        preset_idx = ri;
                        if let Some(vals) = sysinfo::effects_preset(ri) {
                            eff_vals = vals;
                        }
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                        continue;
                    }
                    if let Some(&(i, _)) = eff_rects.iter().find(|(_, r)| r.contains(x, y)) {
                        let k = sysinfo::EFFECTS[i].0;
                        let cur = *eff_vals.get(k).unwrap_or(&false);
                        eff_vals.insert(k.to_string(), !cur);
                        preset_idx = 3;
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                        continue;
                    }
                } else if active_tab == 1 && vm_btn.contains(x, y) {
                    show_virtual_memory_dialog(ctx, Some(dlg.win), &swap, &mut |_| {});
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    continue;
                } else if active_tab == 3 && gate.is_none() && mit_state.helper_installed {
                    if mit_on_r.contains(x, y) {
                        mit_want_on = true;
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                        continue;
                    } else if mit_off_r.contains(x, y) {
                        mit_want_on = false;
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                        continue;
                    }
                }
                if ok_r.contains(x, y) || (apply_r.contains(x, y) && has_changes(&eff_vals, &eff_base, mit_want_on, &mit_state)) {
                    let close = ok_r.contains(x, y);
                    if gate.is_none() {
                        let ch = eff_changes(&eff_vals, &eff_base);
                        if !ch.is_empty() {
                            let _ = sysinfo::set_effects(&ch);
                            let names: Vec<String> = ch.keys().cloned().collect();
                            log_change("effects", &names, &[], &[]);
                            // What really landed on disk; a row that failed keeps Apply enabled.
                            let now = sysinfo::effects();
                            for (k, v) in eff_base.iter_mut() {
                                if let Some(Some(n)) = now.get(k) {
                                    *v = *n;
                                }
                            }
                        }
                        if mit_want_on != mit_state.next_boot && mit_state.helper_installed {
                            let ok = show_red_warning_dialog(
                                ctx,
                                Some(dlg.win),
                                i18n::tr("CPU Security Mitigations"),
                                if mit_want_on {
                                    i18n::tr("Enable CPU security mitigations (Safe Default)?")
                                } else {
                                    i18n::tr("Disable CPU security mitigations (mitigations=off)?")
                                },
                                if mit_want_on {
                                    i18n::tr("CPU speculative-execution mitigations will be restored to their safe defaults at the next boot.")
                                } else {
                                    i18n::tr("Disabling mitigations removes speculative-execution protections to maximize CPU speed. Never run untrusted code in this mode.")
                                },
                                &[
                                    i18n::tr("Creates an atomic backup and runs update-grub (auto-rollback on error).").into(),
                                    i18n::tr("Requires administrator authentication and a computer restart to take effect.").into(),
                                ],
                                None,
                                None,
                                i18n::tr("Change"),
                                &mut |_| {},
                            );
                            if ok && HelperClient.set_mitigations(mit_want_on, &mit_state.base).is_ok() {
                                mit_state = sysinfo::mitigations();
                            }
                        }
                    }
                    if close {
                        break;
                    }
                    paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    break;
                }
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    enter_click = Some(click_at_center(dlg.win, ok_r, kp.time));
                }
                if active_tab == 0 && (sym == XK_UP || sym == XK_DOWN) {
                    let next = if sym == XK_UP { eff_sb.scroll.saturating_sub(1) } else { (eff_sb.scroll + 1).min(eff_sb.max_scroll) };
                    if next != eff_sb.scroll {
                        eff_sb.scroll = next;
                        paint(&mut dlg, ctx, active_tab, preset_idx, &eff_vals, &eff_base, mit_want_on, &mit_state, hover_tab, &mut tab_rects, &mut radio_rects, &mut eff_rects, &mut eff_sb, eff_hover, &mut vm_btn, &mut mit_on_r, &mut mit_off_r, &mut ok_r, &mut cancel_r, &mut apply_r, &mut vuln_r, &vtbl);
                    }
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// User Profiles Dialog (`--profiles`)
// ---------------------------------------------------------------------------

pub fn show_profiles_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    shot_path: Option<&Path>,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) {
    let Ok(mut dlg) = ModalWin::create(
        ctx,
        parent,
        i18n::tr("User Profiles"),
        540,
        396,
        true,
        if parent.is_none() { Some("profiles") } else { None },
    ) else {
        return;
    };

    let host = rules::read_text(Path::new("/proc/sys/kernel/hostname"))
        .trim()
        .to_ascii_uppercase();
    let profs = sysinfo::profiles();
    let rows: Vec<TableRowData> = profs
        .iter()
        .map(|p| {
            let sz = p.size.map(i18n::format_size).unwrap_or_else(|| "—".into());
            let md = p.modified.map(sysinfo::format_date).unwrap_or_default();
            TableRowData {
                cells: vec![
                    format!("{host}\\{}", p.name),
                    sz,
                    i18n::tr_dyn(&p.kind).into_owned(),
                    i18n::tr_dyn(&p.status).into_owned(),
                    md,
                ],
                disabled: false,
                icon: None,
            }
        })
        .collect();
    let mut tbl = TableState {
        selected: if rows.is_empty() { None } else { Some(0) },
        ..TableState::default()
    };
    let has_accounts = sysinfo::tool("nfua-accounts").is_some();

    let mut table_r = Rect::default();
    let mut link_r = Rect::default();
    let mut btns: Vec<(&'static str, Rect, bool)> = Vec::new();
    let mut hover_btn: Option<usize> = None;

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 tbl: &TableState,
                 hover_btn: Option<usize>,
                 table_r: &mut Rect,
                 link_r: &mut Rect,
                 btns: &mut Vec<(&'static str, Rect, bool)>| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        dlg.surf.clear(pal.dialog);
        let pad = spx(12, s);
        let strip_h = spx(48, s);
        let mut cy = pad;
        cy += draw_wrapped_text(
            &mut dlg.surf,
            ctx.text,
            pad,
            cy,
            w - pad * 2,
            i18n::tr("User profiles contain settings for desktops and other information related to your sign-in. A different profile can be created on each computer you use, or you can select a roaming profile."),
            UI_FONT_LPX,
            s,
            FontRole::UiRegular,
            pal.text_dim,
        );
        cy += spx(10, s);

        let bh = spx(28, s);
        let link_area = spx(32, s);
        let card_h = (h - strip_h - pad - cy - link_area).max(spx(140, s));
        let inner = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(pad, cy, w - pad * 2, card_h), i18n::tr("Profiles stored on this computer"), None, s, pal, true);
        *table_r = Rect::new(inner.x, inner.y, inner.w, (inner.h - bh - spx(10, s)).max(spx(80, s)));
        draw_table(
            &mut dlg.surf,
            ctx.text,
            *table_r,
            &[i18n::tr("Name"), i18n::tr("Size"), i18n::tr("Type"), i18n::tr("Status"), i18n::tr("Modified")],
            &[156, 78, 64, 62, 100],
            &rows,
            tbl,
            s,
            pal,
        );

        let cur_prof = tbl.selected.and_then(|i| profs.get(i));
        btns.clear();
        let copy_lbl = i18n::tr("Copy To");
        let del_lbl = i18n::tr("Delete");
        let typ_lbl = i18n::tr("Change Type");
        let gap = spx(8, s);
        let bw = [copy_lbl, del_lbl, typ_lbl]
            .iter()
            .map(|l| ctx.text.measure_width(l, UI_FONT_LPX, s, FontRole::UiRegular) + spx(24, s))
            .max()
            .unwrap_or(0)
            .max(spx(104, s))
            .min(((inner.w - gap * 2) / 3).max(spx(90, s)));
        let row_y = table_r.y + table_r.h + spx(10, s);
        let mut bx = inner.x + inner.w;
        let del_en = cur_prof.map(|p| has_accounts && !p.current).unwrap_or(false);
        let typ_en = cur_prof.is_some() && has_accounts;
        for &(k, lbl, en) in &[("copy", copy_lbl, false), ("delete", del_lbl, del_en), ("type", typ_lbl, typ_en)] {
            bx -= bw;
            let r = Rect::new(bx, row_y, bw, bh);
            let idx = btns.len();
            draw_button(&mut dlg.surf, ctx.text, ctx.icons, r, lbl, s, pal, en, false, hover_btn == Some(idx), false, false);
            btns.push((k, r, en));
            bx -= gap;
        }

        let ly = cy + card_h + spx(8, s);
        *link_r = draw_link_button(&mut dlg.surf, ctx.text, ctx.icons, pad, ly, w - pad * 2, i18n::tr("To create new user accounts, open User Accounts in Control Panel."), s, pal, has_accounts, false, false);

        draw_footer_bar(&mut dlg.surf, h - strip_h, w, strip_h, s, pal);
        let sy = h - strip_h + (strip_h - bh) / 2;
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let b86 = ctx
            .text
            .measure_width(ok_lbl, UI_FONT_LPX, s, FontRole::UiBold)
            .max(ctx.text.measure_width(cancel_lbl, UI_FONT_LPX, s, FontRole::UiRegular))
            .saturating_add(spx(26, s))
            .max(spx(86, s));
        let cancel_r = Rect::new(w - pad - b86, sy, b86, bh);
        let ok_r = Rect::new(cancel_r.x - gap - b86, sy, b86, bh);
        let oi = btns.len();
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, ok_r, ok_lbl, s, pal, true, true, hover_btn == Some(oi), false, false);
        btns.push(("ok", ok_r, true));
        let ci = btns.len();
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, cancel_r, cancel_lbl, s, pal, true, false, hover_btn == Some(ci), false, false);
        btns.push(("cancel", cancel_r, true));
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
    if let Some(sp) = shot_path {
        let _ = dlg.surf.save_png(sp);
        return;
    }
    dlg.map();
    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);

    while let Ok(ev) = ctx.conn.wait_for_event() {
        crate::keymap::observe(ctx.conn, &ev);
        if dlg.is_delete(&ev) {
            break;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                if tbl.sb_drag.is_some() {
                    if tbl.sb_motion(table_r, true, rows.len(), ctx.scale, x, y) {
                        paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                    }
                    continue;
                }
                let sb_changed = tbl.sb_motion(table_r, true, rows.len(), ctx.scale, x, y);
                let nh = btns.iter().position(|(_, r, _)| r.contains(x, y));
                if nh != hover_btn || sb_changed {
                    hover_btn = nh;
                    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                }
            }
            Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                if tbl.sb_release(br.event_x as i32, br.event_y as i32) {
                    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    if table_r.contains(x, y) {
                        let vis = tbl.visible_count(table_r, true, ctx.scale);
                        tbl.scroll_by(if dir > 0 { -1 } else { 1 }, rows.len(), vis);
                        paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                    }
                    continue;
                }
                if bp.detail != 1 {
                    continue;
                }
                if tbl.sb_press(table_r, true, rows.len(), ctx.scale, x, y) {
                    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                    continue;
                }
                if table_r.contains(x, y) {
                    if let Some(r) = tbl.row_at(table_r, y, true, ctx.scale) {
                        if r < rows.len() {
                            tbl.selected = Some(r);
                            paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                        }
                    }
                    continue;
                }
                if has_accounts && link_r.contains(x, y) {
                    if let Some(p) = sysinfo::tool("nfua-accounts") {
                        let _ = sysinfo::launch_detached(&p, &[]);
                    }
                    continue;
                }
                if let Some((k, _, en)) = btns.iter().find(|(_, r, _)| r.contains(x, y)).copied() {
                    if !en {
                        continue;
                    }
                    match k {
                        "ok" | "cancel" => break,
                        "type" | "delete" => {
                            if let (Some(p), Some(prof)) = (sysinfo::tool("nfua-accounts"), tbl.selected.and_then(|i| profs.get(i))) {
                                let _ = sysinfo::launch_detached(&p, &["--page".into(), k.into(), prof.name.clone()]);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE || sym == XK_RETURN || sym == XK_KP_ENTER {
                    break;
                }
                if sym == XK_UP {
                    tbl.selected = tbl.selected.map(|i| i.saturating_sub(1));
                    let vis = tbl.visible_count(table_r, true, ctx.scale);
                    tbl.ensure_visible(rows.len(), vis);
                    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                } else if sym == XK_DOWN && !rows.is_empty() {
                    tbl.selected = Some(tbl.selected.map(|i| (i + 1).min(rows.len() - 1)).unwrap_or(0));
                    let vis = tbl.visible_count(table_r, true, ctx.scale);
                    tbl.ensure_visible(rows.len(), vis);
                    paint(&mut dlg, ctx, &tbl, hover_btn, &mut table_r, &mut link_r, &mut btns);
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Computer Name/Domain Changes Dialog + More... (DNS Suffix & NetBIOS)
// ---------------------------------------------------------------------------

pub fn show_name_changes_dialog(
    ctx: &mut UiCtx<'_>,
    parent: Option<Window>,
    info: &ComputerInfo,
    on_host_expose: &mut dyn FnMut(&RustConnection),
) -> bool {
    let Ok(mut dlg) = ModalWin::create(ctx, parent, i18n::tr("Computer Name/Domain Changes"), 436, 444, false, None) else {
        return false;
    };
    let mut name_in = TextInputState::new(&info.static_name, 63);
    let mut name_r = Rect::default();
    let mut more_r = Rect::default();
    let mut ok_r = Rect::default();
    let mut cancel_r = Rect::default();
    let mut hover: Option<u8> = None;

    let validate = |s: &str| -> (bool, String) {
        let t = s.trim();
        if t.is_empty() {
            return (false, String::new());
        }
        if rules::check_hostname(t).is_err() {
            return (
                false,
                i18n::tr("The new computer name may contain only letters (a-z, A-Z), numbers (0-9) and hyphens (-), may not start or end with a hyphen and may not be only numbers.").into(),
            );
        }
        (true, String::new())
    };

    let paint = |dlg: &mut ModalWin<'_>,
                 ctx: &mut UiCtx<'_>,
                 name_in: &TextInputState,
                 hover: Option<u8>,
                 name_r: &mut Rect,
                 more_r: &mut Rect,
                 ok_r: &mut Rect,
                 cancel_r: &mut Rect| {
        let s = ctx.scale;
        let pal = &ctx.pal;
        let w = dlg.w as i32;
        let h = dlg.h as i32;
        let strip_h = spx(48, s);
        dlg.surf.clear(pal.dialog);
        let pad = spx(12, s);
        let gw = w - pad * 2;
        let bh = spx(28, s);
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let more_lbl = i18n::tr("More...");
        let bw = ctx
            .text
            .measure_width(ok_lbl, UI_FONT_LPX, s, FontRole::UiBold)
            .max(ctx.text.measure_width(cancel_lbl, UI_FONT_LPX, s, FontRole::UiRegular))
            .saturating_add(spx(26, s))
            .max(spx(86, s));
        let more_w = (ctx.text.measure_width(more_lbl, UI_FONT_LPX, s, FontRole::UiRegular) + spx(26, s))
            .max(spx(86, s));
        let mut cy = pad;

        let g1_h = spx(172, s);
        let in1 = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(pad, cy, gw, g1_h), i18n::tr("Computer Name"), None, s, pal, true);
        let mut y1 = in1.y;
        y1 += draw_wrapped_text(&mut dlg.surf, ctx.text, in1.x, y1, in1.w, i18n::tr("Change the name and network identity of this computer."), UI_FONT_LPX, s, FontRole::UiRegular, pal.text_dim);
        y1 += spx(8, s);
        *name_r = Rect::new(in1.x, y1, in1.w, spx(28, s));
        draw_text_input(&mut dlg.surf, ctx.text, *name_r, name_in, true, hover == Some(4), s, pal);
        y1 += spx(34, s);
        let trim_n = name_in.text.trim();
        let full_raw = i18n::tr("Full computer name:  {0}").replace("{0}", trim_n);
        let full_lbl = ellipsize(ctx.text, &full_raw, (in1.w - more_w - spx(10, s)).max(40), UI_FONT_LPX, s, FontRole::UiRegular);
        draw_wrapped_text(&mut dlg.surf, ctx.text, in1.x, y1 + spx(5, s), (in1.w - more_w - spx(10, s)).max(40), &full_lbl, UI_FONT_LPX, s, FontRole::UiRegular, pal.text);
        *more_r = Rect::new(in1.x + in1.w - more_w, y1, more_w, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *more_r, more_lbl, s, pal, true, false, hover == Some(3), false, false);

        cy += g1_h + spx(10, s);
        let mg_h = spx(150, s);
        let in2 = draw_section_card(&mut dlg.surf, ctx.text, Rect::new(pad, cy, gw, mg_h), i18n::tr("Member of"), None, s, pal, true);
        let mut my = in2.y;
        draw_radio(&mut dlg.surf, ctx.text, in2.x, my, in2.w, i18n::tr("Domain:"), false, false, false, s, pal);
        my += spx(22, s);
        let mut dom = TextInputState::new("", 64);
        dom.enabled = false;
        draw_text_input(&mut dlg.surf, ctx.text, Rect::new(in2.x, my, in2.w, spx(24, s)), &dom, false, false, s, pal);
        my += spx(30, s);
        draw_radio(&mut dlg.surf, ctx.text, in2.x, my, in2.w, i18n::tr("Workgroup:"), true, false, false, s, pal);
        my += spx(22, s);
        let mut wg = TextInputState::new(info.workgroup.as_deref().unwrap_or("WORKGROUP"), 64);
        wg.enabled = false;
        draw_text_input(&mut dlg.surf, ctx.text, Rect::new(in2.x, my, in2.w, spx(24, s)), &wg, false, false, s, pal);

        cy += mg_h + spx(8, s);
        let (ok_en, prob) = validate(&name_in.text);
        if !prob.is_empty() {
            draw_wrapped_text(&mut dlg.surf, ctx.text, pad, cy, gw, &prob, SUB_FONT_LPX, s, FontRole::UiRegular, pal.error_text);
        }

        draw_footer_bar(&mut dlg.surf, h - strip_h, w, strip_h, s, pal);
        let by = h - strip_h + (strip_h - bh) / 2;
        *cancel_r = Rect::new(w - pad - bw, by, bw, bh);
        *ok_r = Rect::new(cancel_r.x - spx(8, s) - bw, by, bw, bh);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *ok_r, ok_lbl, s, pal, ok_en, true, hover == Some(1), false, false);
        draw_button(&mut dlg.surf, ctx.text, ctx.icons, *cancel_r, cancel_lbl, s, pal, true, false, hover == Some(2), false, false);
        dlg.present(ctx.depth);
    };

    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
    dlg.map();
    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);

    while let Ok(ev) = ctx.conn.wait_for_event() {
        crate::keymap::observe(ctx.conn, &ev);
        let mut submit = false;
        if dlg.is_delete(&ev) {
            return false;
        }
        match ev {
            Event::Expose(ex) => {
                if ex.window == dlg.win {
                    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                } else if parent == Some(ex.window) {
                    on_host_expose(ctx.conn);
                }
            }
            Event::MotionNotify(m) if m.event == dlg.win => {
                let (x, y) = (m.event_x as i32, m.event_y as i32);
                let nh = if ok_r.contains(x, y) {
                    Some(1)
                } else if cancel_r.contains(x, y) {
                    Some(2)
                } else if more_r.contains(x, y) {
                    Some(3)
                } else if name_r.contains(x, y) {
                    Some(4)
                } else {
                    None
                };
                if nh != hover {
                    hover = nh;
                    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                }
            }
            Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                let (x, y) = (bp.event_x as i32, bp.event_y as i32);
                if cancel_r.contains(x, y) {
                    return false;
                }
                if more_r.contains(x, y) {
                    let nb: String = name_in.text.trim().to_ascii_uppercase().chars().take(15).collect();
                    let nb_body = i18n::tr("NetBIOS computer name: {0}").replace("{0}", &nb);
                    show_message_dialog(
                        ctx,
                        Some(dlg.win),
                        i18n::tr("DNS Suffix and NetBIOS Computer Name"),
                        &nb_body,
                        Some(i18n::tr("This name is used for interoperability with older computers and services (Samba's folder sharing).")),
                        MsgIcon::Info,
                        &[("ok", i18n::tr("OK"))],
                        "ok",
                        &mut |_| {},
                    );
                    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                    continue;
                }
                if name_r.contains(x, y) {
                    name_in.place_cursor_from_x(x, name_r, ctx.text, ctx.scale, bp.state.contains(KeyButMask::SHIFT));
                    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                    continue;
                }
                if ok_r.contains(x, y) && validate(&name_in.text).0 {
                    submit = true;
                }
            }
            Event::KeyPress(kp) if kp.event == dlg.win => {
                let sym = ctx.keys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE {
                    return false;
                }
                // Enter = the default OK button (only while the name is valid, like the button).
                if sym == XK_RETURN || sym == XK_KP_ENTER {
                    submit = validate(&name_in.text).0;
                    if !submit {
                        continue;
                    }
                }
                if name_in.handle_key(&kp, ctx.keys, ctx.clip, ctx.conn, dlg.win) {
                    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                }
            }
            Event::SelectionRequest(req) => {
                ctx.clip.handle_selection_request(ctx.conn, &req);
            }
            Event::SelectionClear(cl) => ctx.clip.handle_selection_clear(&cl),
            _ => {}
        }
        if submit {
            let n = name_in.text.trim().to_string();
            if n == info.static_name {
                return false;
            }
            if n.len() > 15 {
                let nb: String = n.to_ascii_uppercase().chars().take(15).collect();
                let len_msg = i18n::tr("The computer name is longer than 15 characters. Older computers and folder sharing (Samba's NetBIOS name) will see it shortened to \"{0}\". Do you want to continue?")
                    .replace("{0}", &nb);
                let cont = show_message_dialog(
                    ctx,
                    Some(dlg.win),
                    i18n::tr("Computer Name/Domain Changes"),
                    &len_msg,
                    None,
                    MsgIcon::Warning,
                    &[("yes", i18n::tr("Yes")), ("no", i18n::tr("No"))],
                    "no",
                    &mut |_| {},
                );
                if cont.as_deref() != Some("yes") {
                    paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                    continue;
                }
            }
            let old = if !info.kernel_name.is_empty() {
                &info.kernel_name
            } else {
                &info.static_name
            };
            let hd = i18n::tr("Rename this computer to {0}?").replace("{0}", &n);
            let bd = i18n::tr("The new name takes effect when you restart the PC. Things that know this PC as {0}:").replace("{0}", old);
            let pt1 = i18n::tr("Other computers: drive mappings and ssh known_hosts entries for {0} stop matching.").replace("{0}", old);
            let pt2 = i18n::tr("Devices and services on your network that use {0}.local.").replace("{0}", old);
            let ok = show_red_warning_dialog(
                ctx,
                Some(dlg.win),
                i18n::tr("Computer Name/Domain Changes"),
                &hd,
                &bd,
                &[
                    pt1,
                    pt2,
                    i18n::tr("A copy of /etc/hostname and /etc/hosts is kept first; you are asked for your password.").into(),
                ],
                None,
                None,
                i18n::tr("Rename"),
                &mut |_| {},
            );
            if !ok {
                paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
                continue;
            }
            match HelperClient.set_computer_name(&n, &info.base) {
                Ok(_) => {
                    log_change("hostname", &[], &[], &[]);
                    show_message_dialog(
                        ctx,
                        Some(dlg.win),
                        i18n::tr("Computer Name/Domain Changes"),
                        i18n::tr("You must restart your computer to apply these changes."),
                        Some(i18n::tr("Before restarting, save any open files and close all programs.")),
                        MsgIcon::Info,
                        &[("ok", i18n::tr("OK"))],
                        "ok",
                        &mut |_| {},
                    );
                    return true;
                }
                Err(e) => {
                    let body = i18n::tr("The computer was not renamed.\n\n{0}")
                        .replace("{0}", &e.message);
                    show_message_dialog(
                        ctx,
                        Some(dlg.win),
                        i18n::tr("Computer Name/Domain Changes"),
                        &body,
                        None,
                        MsgIcon::Error,
                        &[("ok", i18n::tr("OK"))],
                        "ok",
                        &mut |_| {},
                    );
                }
            }
            paint(&mut dlg, ctx, &name_in, hover, &mut name_r, &mut more_r, &mut ok_r, &mut cancel_r);
        }
    }
    false
}

#[derive(Default)]
struct EffScrollState {
    scroll: usize,
    max_scroll: usize,
    list: Rect,
    sb: Option<VScrollbar>,
    hover: bool,
    drag: Option<(VScrollbar, i32)>,
}

impl EffScrollState {
    fn on_press(&mut self, x: i32, y: i32) -> bool {
        let Some(sb) = self.sb else {
            return false;
        };
        let Some((grab, jumped)) = sb.on_press(x, y) else {
            return false;
        };
        self.drag = Some((sb, grab));
        self.hover = true;
        if let Some(ns) = jumped {
            self.scroll = (ns as usize).min(self.max_scroll);
        }
        true
    }

    fn on_motion(&mut self, x: i32, y: i32) -> bool {
        if let Some((sb, grab)) = self.drag {
            let ns = (sb.drag_scroll(y, grab) as usize).min(self.max_scroll);
            let changed = ns != self.scroll;
            self.scroll = ns;
            return changed;
        }
        let nh = self.sb.is_some_and(|sb| sb.hit_track(x, y));
        let changed = nh != self.hover;
        self.hover = nh;
        changed
    }

    fn on_release(&mut self, x: i32, y: i32) -> bool {
        if self.drag.take().is_some() {
            self.hover = self.sb.is_some_and(|sb| sb.hit_track(x, y));
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_click_needs_the_same_row_within_the_window() {
        assert!(is_double_click(Some(("user", 2, 1000)), ("user", 2, 1400)));
        assert!(is_double_click(Some(("list", 0, u32::MAX - 100)), ("list", 0, 200)), "server time wraps");
        assert!(!is_double_click(None, ("user", 2, 1000)));
        assert!(!is_double_click(Some(("user", 2, 1000)), ("user", 3, 1100)));
        assert!(!is_double_click(Some(("user", 2, 1000)), ("system", 2, 1100)));
        assert!(!is_double_click(Some(("user", 2, 1000)), ("user", 2, 1000 + DOUBLE_CLICK_MS + 1)));
    }

    #[test]
    fn enter_becomes_a_left_click_in_the_default_button() {
        let Event::ButtonPress(bp) = click_at_center(42, Rect::new(100, 200, 150, 48), 7) else {
            panic!("not a button press");
        };
        assert_eq!((bp.event, bp.detail, bp.time), (42, 1, 7));
        assert_eq!((bp.event_x, bp.event_y), (175, 224));
        assert!(Rect::new(100, 200, 150, 48).contains(bp.event_x as i32, bp.event_y as i32));
    }

    #[test]
    fn group_frames_grow_with_their_text() {
        // Fits: the designed height stays.
        assert_eq!(fit_group_height(344, 100, 380, 20), 344);
        // A three-line clock error pushed the note to 520: the frame now reaches past it.
        assert_eq!(fit_group_height(344, 100, 520, 20), 440);
    }

    #[test]
    fn helper_hint_reads_as_one_sentence() {
        let t = helper_reason_text(sysbus::INSTALL_HINT);
        assert!(t.ends_with("installer (it reads the boot menu, which only root may read, and changes it)."), "{t}");
        assert!(!t.contains(". ("));
        assert_eq!(helper_reason_text("No helper"), "No helper (it reads the boot menu, which only root may read, and changes it).");
    }

    #[test]
    fn visual_effects_scrollbar_supports_thumb_drag_and_track_jump() {
        let mut st = EffScrollState {
            scroll: 0,
            max_scroll: 10,
            list: Rect::new(20, 100, 400, 200),
            sb: VScrollbar::from_counts(404, 103, 12, 194, 8, 18, 0, 20, 14),
            hover: false,
            drag: None,
        };
        let sb = st.sb.expect("effects scrollbar");
        assert!(st.on_press(sb.track_x + 2, sb.thumb_y + 4));
        assert!(st.drag.is_some());
        assert!(st.on_motion(sb.track_x - 40, sb.track_y + sb.track_h + 30));
        assert_eq!(st.scroll, 10);
        assert!(st.on_motion(sb.track_x + 40, sb.track_y - 30));
        assert_eq!(st.scroll, 0);
        assert!(st.on_release(sb.track_x, sb.track_y));
        assert!(st.drag.is_none());
        assert!(st.on_press(sb.hit_x + 1, sb.track_y + sb.track_h - 4));
        assert!(st.scroll > 5);
        assert!(st.on_release(sb.hit_x + 1, sb.track_y + sb.track_h - 4));
    }
}
