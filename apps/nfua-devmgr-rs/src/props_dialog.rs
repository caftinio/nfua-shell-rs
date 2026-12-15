//! Native 200% HiDPI modal Device Properties dialog (`General`, `Driver`, `Details`,
//! `Events`, `Resources`) and Driver File Details sub-dialog matching `nfua-devmgr/props.py`.

use std::borrow::Cow;
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, InputFocus, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_LEFT, XK_RETURN, XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom;

use crate::devctl;
use crate::hw::{self, Device, DriverInfo, Scan};
use crate::icons::{Badge, IconCache};
use crate::theme::Palette;
use crate::ui::{draw_ellipsized, draw_status_pill, fill_round_rect, stroke_round_rect};

const XK_KP_ENTER: u32 = 0xff8d;
const XK_C: u32 = 0x0063;
const XK_A: u32 = 0x0061;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropsOutcome {
    Closed,
    ToggleDevice,
    UpdateDriver,
    RollbackDriver,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    General,
    Driver,
    Details,
    Events,
    Resources,
}

impl Tab {
    fn label(self) -> &'static str {
        match self {
            Tab::General => i18n::tr("General"),
            Tab::Driver => i18n::tr("Driver"),
            Tab::Details => i18n::tr("Details"),
            Tab::Events => i18n::tr("Events"),
            Tab::Resources => i18n::tr("Resources"),
        }
    }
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

fn px(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

fn badge_of(dev: &Device) -> Badge {
    match &dev.problem {
        Some((22, _)) => Badge::Disabled,
        Some(_) => Badge::Warning,
        None => Badge::None,
    }
}

/// Timestamp column width: the widest timestamp plus padding, at least `min_w`,
/// at most two thirds of the table so the description stays readable.
fn events_ts_col_width(widest_ts: i32, min_w: i32, pad: i32, table_w: i32) -> i32 {
    (widest_ts + pad).max(min_w).min(table_w * 2 / 3)
}

/// Next highlighted index in the open property list for Up / Down (clamped, no wrap).
fn combo_step(hover: Option<usize>, current: usize, len: usize, down: bool) -> usize {
    if len == 0 {
        return 0;
    }
    let from = hover.unwrap_or(current).min(len - 1);
    if down {
        (from + 1).min(len - 1)
    } else {
        from.saturating_sub(1)
    }
}

/// Scroll offset that keeps `idx` inside a list window of `visible` rows.
fn combo_scroll_for(idx: usize, scroll: usize, visible: usize) -> usize {
    let visible = visible.max(1);
    if idx < scroll {
        idx
    } else if idx >= scroll + visible {
        idx + 1 - visible
    } else {
        scroll
    }
}

pub(crate) fn wrap_lines(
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

fn setup_dialog_atoms(conn: &RustConnection, win: Window, parent: Window, title: &str) {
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
    (
        ((scr.width_in_pixels as i32 - w as i32) / 2).max(20),
        ((scr.height_in_pixels as i32 - h as i32) / 2).max(20),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn show_properties_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut IconCache,
    sys_icons: &mut IconLoader,
    clip: &mut ClipboardManager,
    pal: &Palette,
    scale: f32,
    scan: &Scan,
    dev: &Device,
    helper_installed: Option<bool>,
    can_update_driver: bool,
    can_rollback_driver: bool,
    mut on_host_expose: impl FnMut(),
) -> PropsOutcome {
    let dlg_w = px(460, scale) as u32;
    let dlg_h = px(500, scale) as u32;
    let (wx, wy) = center_over_parent(conn, screen_num, parent, dlg_w, dlg_h);

    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION;
    let Ok(zw) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        wx,
        wy,
        dlg_w,
        dlg_h,
        px(400, scale) as u32,
        px(440, scale) as u32,
        None,
        ev_mask,
    ) else {
        return PropsOutcome::Closed;
    };
    let dlg_title = if i18n::current_locale() == "en" {
        format!("{} Properties", dev.name)
    } else {
        format!("{} — {}", dev.name, i18n::tr("Properties"))
    };
    setup_dialog_atoms(conn, zw.window, parent, &dlg_title);

    let drv = hw::driver_info(scan, dev);
    let detail_rows = hw::details(scan, dev);
    let mut events = hw::events_for_device(scan, dev);
    events.reverse(); // newest first, matching props.py

    let mut tabs = vec![Tab::General, Tab::Driver, Tab::Details];
    if !events.is_empty() {
        tabs.push(Tab::Events);
    }
    if !dev.resources.is_empty() {
        tabs.push(Tab::Resources);
    }

    let (disable_on, disable_word, _disable_tip, _) =
        devctl::action_info(&scan.src, dev.devpath.as_deref(), helper_installed, None);

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, dlg_w, dlg_h);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut cur_tab = 0usize;
    let mut prop_idx = 0usize;
    let mut combo_open = false;
    let mut combo_scroll = 0usize;
    let mut combo_hover: Option<usize> = None;
    let mut val_sel: Option<usize> = Some(0);
    let mut val_all_selected = false;
    let mut val_scroll = 0usize;
    let mut res_scroll = 0usize;
    let mut evt_sel = 0usize;
    let mut evt_scroll = 0usize;
    let mut hover_btn: Option<usize> = None; // 100=OK, 101=Cancel, 0..4=driver buttons

    #[derive(Default)]
    struct HitAreas {
        tabs: Vec<Rect>,
        ok: Rect,
        cancel: Rect,
        drv_btns: [Rect; 5],
        combo: Rect,
        combo_popup: Rect,
        combo_item_h: i32,
        combo_visible: usize,
        combo_sb_w: i32,
        combo_sb: Option<nfua_common_rs::scrollbar::VScrollbar>,
        val_list: Rect,
        val_row_h: i32,
        val_sb: Option<nfua_common_rs::scrollbar::VScrollbar>,
        evt_list: Rect,
        evt_row_h: i32,
    }
    #[derive(Clone, Copy)]
    enum PropsSbDrag {
        Val(nfua_common_rs::scrollbar::VScrollbar, i32),
        Combo(nfua_common_rs::scrollbar::VScrollbar, i32),
    }
    let mut sb_drag: Option<PropsSbDrag> = None;
    let mut hits = HitAreas::default();

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 icons: &mut IconCache,
                 cur_tab: usize,
                 prop_idx: usize,
                 combo_open: bool,
                 combo_scroll: usize,
                 combo_hover: Option<usize>,
                 val_sel: Option<usize>,
                 val_all_selected: bool,
                 val_scroll: usize,
                 res_scroll: usize,
                 evt_sel: usize,
                 evt_scroll: usize,
                 hover_btn: Option<usize>,
                 hits: &mut HitAreas| {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let m = px(12, scale);
        let b1 = px(1, scale).max(1);
        let lpx = 12.0f32;
        let btn_h = px(28, scale);
        let tab_h = px(32, scale);

        surf.clear(pal.window);

        // Segmented Pill Tabs Bar
        hits.tabs.clear();
        hits.val_sb = None;
        hits.combo_sb = None;
        let tab_bar = Rect::new(m, m, (w - 2 * m).max(px(100, scale)), tab_h);
        let tb_rad = pal.pill_rad(tab_bar.w, tab_bar.h, scale);
        fill_round_rect(surf, tab_bar.x, tab_bar.y, tab_bar.w, tab_bar.h, tb_rad, pal.chrome);
        stroke_round_rect(surf, tab_bar.x, tab_bar.y, tab_bar.w, tab_bar.h, tb_rad, b1, pal.border);

        let ins = px(3, scale);
        let avail = (tab_bar.w - ins * 2).max(1);
        let desired: Vec<i32> = tabs
            .iter()
            .map(|tab| {
                text.measure_width(tab.label(), 11.5, scale, FontRole::UiBold) + px(14, scale)
            })
            .collect();
        let sum_d: i32 = desired.iter().sum::<i32>().max(1);
        let mut x = tab_bar.x + ins;
        for (i, tab) in tabs.iter().enumerate() {
            let rem = tab_bar.x + tab_bar.w - ins - x;
            let tw = if i + 1 == tabs.len() {
                rem
            } else {
                (((desired[i] as i64 * avail as i64) / sum_d as i64) as i32)
                    .max(px(36, scale))
                    .min(rem)
            };
            let r = Rect::new(x, tab_bar.y + ins, tw, tab_bar.h - ins * 2);
            x += tw;
            hits.tabs.push(r);
            let sel = i == cur_tab;
            if sel {
                let srad = pal.pill_rad(r.w, r.h, scale);
                fill_round_rect(surf, r.x, r.y, r.w, r.h, srad, pal.accent);
            }
            let role = if sel {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let fg = if sel { pal.accent_text } else { pal.text_dim };
            let lbl = tab.label();
            let lbl_w = text.measure_width(lbl, 11.5, scale, role);
            let tab_base = text.optical_baseline_y(r.y, r.h, 11.5, scale, role);
            draw_ellipsized(
                surf,
                text,
                r.x + ((r.w - lbl_w) / 2).max(px(4, scale)),
                tab_base,
                (r.w - px(8, scale)).max(8),
                lbl,
                11.5,
                scale,
                role,
                fg,
            );
        }

        // Main Elevated Content Card
        let pane_y = tab_bar.y + tab_bar.h + px(10, scale);
        let strip_h = btn_h + px(20, scale);
        let pane_h = (h - pane_y - strip_h - px(6, scale)).max(px(120, scale));
        let pane = Rect::new(m, pane_y, (w - 2 * m).max(px(100, scale)), pane_h);
        pal.draw_card(surf, pane.x, pane.y, pane.w, pane.h, scale);
        let inp_rad = pal.input_rad(pane.w, px(26, scale), scale);

        // Inner page padding
        let pm = px(14, scale);
        let ix = pane.x + pm;
        let iy = pane.y + pm;
        let iw = pane.w - 2 * pm;
        let ib = pane.y + pane.h - pm;

        // Header icon tile + device name + crisp status pill
        let tile_sz = px(40, scale);
        let ic_sz = px(26, scale);
        let tile_rad = pal.tile_rad(tile_sz, tile_sz, scale);
        fill_round_rect(surf, ix, iy, tile_sz, tile_sz, tile_rad, pal.card2);
        stroke_round_rect(surf, ix, iy, tile_sz, tile_sz, tile_rad, b1, pal.border);
        let dev_ic = icons
            .device(dev.icon_key(), ic_sz as u32, badge_of(dev), false, pal)
            .clone();
        dev_ic.blit_to(surf, ix + (tile_sz - ic_sz) / 2, iy + (tile_sz - ic_sz) / 2);

        let (st_lbl, st_fg, st_bg, st_bdr) = match badge_of(dev) {
            Badge::Disabled => (i18n::tr("Disabled"), pal.dis_fg, pal.dis_bg, pal.dis_border),
            Badge::Warning => (i18n::tr("Warning"), pal.warn_fg, pal.warn_bg, pal.warn_border),
            Badge::None => (i18n::tr("Enabled"), pal.ok_fg, pal.ok_bg, pal.ok_border),
        };
        let pill_h = px(22, scale);
        let est_pw = text.measure_width(st_lbl, 10.5, scale, FontRole::UiBold) + px(24, scale);
        let pill_x = ix + iw - est_pw;
        draw_status_pill(
            surf,
            text,
            pal,
            pill_x,
            iy + (tile_sz - pill_h) / 2,
            pill_h,
            est_pw,
            st_lbl,
            st_fg,
            st_bg,
            st_bdr,
            scale,
        );
        let title_x = ix + tile_sz + px(12, scale);
        let title_w = (pill_x - px(8, scale) - title_x).max(px(40, scale));
        let dev_base = text.optical_baseline_y(iy, tile_sz, 13.0, scale, FontRole::UiBold);
        draw_ellipsized(
            surf,
            text,
            title_x,
            dev_base,
            title_w,
            &dev.name,
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );

        let mut cy = iy + tile_sz + px(12, scale);
        hits.drv_btns = [Rect::default(); 5];
        hits.combo = Rect::default();
        hits.combo_popup = Rect::default();
        hits.val_list = Rect::default();
        hits.evt_list = Rect::default();

        match tabs[cur_tab] {
            Tab::General => {
                surf.fill_rect(ix, cy, iw, b1, pal.line);
                cy += px(11, scale);
                let row_h = px(20, scale);
                let rows: [(&str, Cow<'_, str>); 3] = [
                    (i18n::tr("Device type:"), i18n::tr_dyn(dev.category_name())),
                    (i18n::tr("Manufacturer:"), i18n::tr_dyn(&dev.manufacturer)),
                    (
                        i18n::tr("Location:"),
                        if dev.location.is_empty() {
                            Cow::Borrowed(i18n::tr("Unknown"))
                        } else {
                            i18n::tr_dyn(&dev.location)
                        },
                    ),
                ];
                let kw = rows
                    .iter()
                    .map(|(k, _)| text.measure_width(k, lpx, scale, FontRole::UiRegular))
                    .max()
                    .unwrap_or(0)
                    + px(12, scale);
                let col2 = ix + kw.clamp(px(105, scale), (iw * 46 / 100).max(px(105, scale)));
                for (k, v) in rows {
                    draw_ellipsized(
                        surf,
                        text,
                        ix,
                        cy + px(13, scale),
                        (col2 - ix - px(6, scale)).max(px(40, scale)),
                        k,
                        lpx,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    draw_ellipsized(
                        surf,
                        text,
                        col2,
                        cy + px(13, scale),
                        (ix + iw - col2).max(px(40, scale)),
                        &v,
                        lpx,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    cy += row_h;
                }
                cy += px(10, scale);

                // Device status card
                surf.draw_text(
                    text,
                    ix,
                    cy + px(11, scale),
                    ix + iw,
                    i18n::tr("Device status"),
                    11.5,
                    scale,
                    FontRole::UiBold,
                    pal.text_dim,
                );
                let by = cy + px(18, scale);
                let bh = (ib - by).max(px(56, scale));
                pal.draw_subcard(surf, ix, by, iw, bh, scale);
                let bw = iw;

                let mut status_txt = i18n::tr_dyn(dev.status_text()).into_owned();
                if dev.problem.as_ref().map(|(c, _)| *c) == Some(28) {
                    status_txt.push_str(i18n::tr(
                        "\n\nThere is no driver for this device on this system (no kernel module claims it). Update Driver on the Driver tab lists what the distribution offers for it.",
                    ));
                }
                let lines = wrap_lines(text, &status_txt, bw - px(10, scale), lpx, scale, FontRole::UiRegular);
                let mut sy = by + px(16, scale);
                for ln in lines {
                    if sy > by + bh - px(4, scale) {
                        break;
                    }
                    if !ln.is_empty() {
                        surf.draw_text(
                            text,
                            ix + px(10, scale),
                            sy,
                            ix + bw - px(10, scale),
                            &ln,
                            lpx,
                            scale,
                            FontRole::UiRegular,
                            pal.field_text,
                        );
                    }
                    sy += px(16, scale);
                }
            }
            Tab::Driver => {
                surf.fill_rect(ix, cy, iw, b1, pal.line);
                cy += px(11, scale);
                let row_h = px(20, scale);
                let mut rows: Vec<(&str, String)> = Vec::new();
                if drv.none {
                    let na = i18n::tr("Not available");
                    rows.push((i18n::tr("Driver Provider:"), na.into()));
                    rows.push((i18n::tr("Driver Date:"), na.into()));
                    rows.push((i18n::tr("Driver Version:"), na.into()));
                    rows.push((i18n::tr("Digital Signer:"), na.into()));
                } else {
                    let dlabel = if !drv.module.is_empty() && drv.module != drv.name {
                        if i18n::current_locale() == "en" {
                            format!("{}  (module {})", drv.name, drv.module)
                        } else {
                            format!("{}  ({}: {})", drv.name, i18n::tr("Kernel module"), drv.module)
                        }
                    } else {
                        drv.name.clone()
                    };
                    rows.push((i18n::tr("Driver:"), dlabel));
                    rows.push((
                        i18n::tr("Driver Provider:"),
                        if drv.provider.is_empty() {
                            i18n::tr("Unknown").into()
                        } else {
                            i18n::tr_dyn(&drv.provider).into_owned()
                        },
                    ));
                    rows.push((
                        i18n::tr("Driver Date:"),
                        if drv.date.is_empty() {
                            i18n::tr("Not available").into()
                        } else {
                            drv.date.clone()
                        },
                    ));
                    rows.push((
                        i18n::tr("Driver Version:"),
                        if drv.version.is_empty() {
                            i18n::tr("Not available").into()
                        } else {
                            drv.version.clone()
                        },
                    ));
                    let signer = if !drv.signer.is_empty() {
                        drv.signer.clone()
                    } else if drv.builtin {
                        i18n::tr("Part of the signed kernel image").into()
                    } else {
                        i18n::tr("Not digitally signed").into()
                    };
                    rows.push((i18n::tr("Digital Signer:"), signer));
                }
                let kw = rows
                    .iter()
                    .map(|(k, _)| text.measure_width(k, lpx, scale, FontRole::UiRegular))
                    .max()
                    .unwrap_or(0)
                    + px(12, scale);
                let col2 = ix + kw.clamp(px(110, scale), (iw * 46 / 100).max(px(110, scale)));
                for (k, v) in &rows {
                    draw_ellipsized(
                        surf,
                        text,
                        ix,
                        cy + px(13, scale),
                        (col2 - ix - px(6, scale)).max(px(40, scale)),
                        k,
                        lpx,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    draw_ellipsized(
                        surf,
                        text,
                        col2,
                        cy + px(13, scale),
                        (ix + iw - col2).max(px(40, scale)),
                        v,
                        lpx,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    cy += row_h;
                }
                if drv.none {
                    cy += px(4, scale);
                    let note = i18n::tr("No driver files are required or have been loaded for this device.");
                    for ln in wrap_lines(text, note, iw, lpx, scale, FontRole::UiRegular) {
                        surf.draw_text(text, ix, cy + px(13, scale), ix + iw, &ln, lpx, scale, FontRole::UiRegular, pal.text);
                        cy += px(16, scale);
                    }
                }
                cy += px(10, scale);
                let dis_lbl = if disable_word == "Enable" {
                    i18n::tr("Enable Device")
                } else {
                    i18n::tr("Disable Device")
                };
                let dis_desc = if disable_word == "Enable" {
                    i18n::tr("Enable the device.")
                } else {
                    i18n::tr("Disable the device.")
                };
                let actions = [
                    (
                        i18n::tr("Driver Details"),
                        i18n::tr("View details about the installed driver files."),
                        !drv.none,
                    ),
                    (
                        i18n::tr("Update Driver"),
                        i18n::tr("Choose another driver or update the firmware of this device."),
                        can_update_driver,
                    ),
                    (
                        i18n::tr("Roll Back Driver"),
                        i18n::tr("If the device fails after a driver change, go back to the driver it used before."),
                        can_rollback_driver,
                    ),
                    (dis_lbl, dis_desc, disable_on),
                    (
                        i18n::tr("Uninstall Device"),
                        i18n::tr("Uninstall the device from the system (Advanced)."),
                        false,
                    ),
                ];
                let max_bw = actions
                    .iter()
                    .map(|(lbl, _, _)| text.measure_width(lbl, 11.5, scale, FontRole::UiRegular))
                    .max()
                    .unwrap_or(0)
                    + px(22, scale);
                let bw = max_bw.clamp(px(110, scale), (iw * 46 / 100).max(px(110, scale)));
                let desc_x = ix + bw + px(12, scale);
                let desc_w = (ix + iw - desc_x).max(px(80, scale));
                for (i, (blbl, bdesc, enabled)) in actions.iter().enumerate() {
                    let br = Rect::new(ix, cy, bw, btn_h);
                    hits.drv_btns[i] = br;
                    draw_btn(surf, text, br, blbl, *enabled, false, hover_btn == Some(i), pal, scale);
                    let dlines = wrap_lines(text, bdesc, desc_w, lpx, scale, FontRole::UiRegular);
                    let dfg = if *enabled { pal.text } else { pal.disabled_text };
                    let mut dy = cy + px(13, scale);
                    for ln in &dlines {
                        surf.draw_text(text, desc_x, dy, ix + iw, ln, lpx, scale, FontRole::UiRegular, dfg);
                        dy += px(15, scale);
                    }
                    let used_h = (dlines.len() as i32 * px(15, scale)).max(btn_h);
                    cy += used_h + px(10, scale);
                }
            }
            Tab::Details => {
                surf.draw_text(text, ix, cy + px(12, scale), ix + iw, i18n::tr("Property"), lpx, scale, FontRole::UiRegular, pal.text);
                cy += px(18, scale);
                let ch = px(23, scale);
                let combo_r = Rect::new(ix, cy, iw, ch);
                hits.combo = combo_r;
                fill_round_rect(surf, combo_r.x, combo_r.y, combo_r.w, combo_r.h, inp_rad, pal.field);
                stroke_round_rect(
                    surf,
                    combo_r.x,
                    combo_r.y,
                    combo_r.w,
                    combo_r.h,
                    inp_rad,
                    if combo_open { px(2, scale).max(2) } else { b1 },
                    if combo_open {
                        pal.field_border_focus
                    } else {
                        pal.field_border
                    },
                );
                let cur_prop = detail_rows
                    .get(prop_idx)
                    .map(|(k, _)| i18n::tr_dyn(k.as_str()))
                    .unwrap_or_default();
                surf.draw_text(
                    text,
                    combo_r.x + px(5, scale),
                    combo_r.y + px(16, scale),
                    combo_r.x + combo_r.w - px(22, scale),
                    &cur_prop,
                    lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.field_text,
                );
                let chev = icons.chevron(true, px(14, scale) as u32, pal).clone();
                chev.blit_to(
                    surf,
                    combo_r.x + combo_r.w - px(18, scale),
                    combo_r.y + (combo_r.h - px(14, scale)) / 2,
                );

                cy += ch + px(10, scale);
                surf.draw_text(text, ix, cy + px(12, scale), ix + iw, i18n::tr("Value"), lpx, scale, FontRole::UiRegular, pal.text);
                cy += px(18, scale);

                let list_h = (ib - cy).max(px(60, scale));
                let list_r = Rect::new(ix, cy, iw, list_h);
                hits.val_list = list_r;
                let row_h = px(20, scale);
                hits.val_row_h = row_h;
                let list_rad = pal.tile_rad(list_r.w, list_r.h, scale);
                fill_round_rect(surf, list_r.x, list_r.y, list_r.w, list_r.h, list_rad, pal.field);
                stroke_round_rect(surf, list_r.x, list_r.y, list_r.w, list_r.h, list_rad, b1, pal.border);

                if let Some((_, vals)) = detail_rows.get(prop_idx) {
                    let vis = ((list_h - 2 * b1) / row_h).max(1) as usize;
                    let start = val_scroll.min(vals.len().saturating_sub(vis));
                    let sb_w = if vals.len() > vis { px(14, scale) } else { 0 };
                    for (vi, v) in vals.iter().skip(start).take(vis).enumerate() {
                        let idx = start + vi;
                        let ry = list_r.y + b1 + vi as i32 * row_h;
                        let is_sel = val_all_selected || val_sel == Some(idx);
                        if is_sel {
                            surf.fill_rect(
                                list_r.x + b1,
                                ry,
                                list_r.w - 2 * b1 - sb_w,
                                row_h,
                                pal.accent,
                            );
                        }
                        let fg = if is_sel { pal.accent_text } else { pal.field_text };
                        let disp_v = i18n::tr_dyn(v);
                        surf.draw_text(
                            text,
                            list_r.x + px(5, scale),
                            ry + px(13, scale),
                            list_r.x + list_r.w - sb_w - px(4, scale),
                            &disp_v,
                            lpx,
                            scale,
                            FontRole::UiRegular,
                            fg,
                        );
                    }
                    if sb_w > 0 {
                        hits.val_sb = draw_vscroll(
                            surf,
                            list_r.x + list_r.w - sb_w - b1,
                            list_r.y + b1,
                            sb_w,
                            list_r.h - 2 * b1,
                            start,
                            vis,
                            vals.len(),
                            pal,
                        );
                    }
                }

                // Dropdown popup overlay (drawn last so it sits on top!)
                if combo_open {
                    let ih = px(19, scale);
                    let max_vis = detail_rows.len().min(12);
                    let ph = max_vis as i32 * ih + 2 * b1;
                    let py = combo_r.y + combo_r.h;
                    let pr = Rect::new(combo_r.x, py, combo_r.w, ph.min(ib - py + px(18, scale)));
                    hits.combo_popup = pr;
                    hits.combo_item_h = ih;
                    hits.combo_visible = ((pr.h - 2 * b1) / ih).max(1) as usize;
                    let pop_rad = pal.tile_rad(pr.w, pr.h, scale);
                    fill_round_rect(surf, pr.x, pr.y, pr.w, pr.h, pop_rad, pal.list);
                    stroke_round_rect(surf, pr.x, pr.y, pr.w, pr.h, pop_rad, b1, pal.accent);
                    let start = combo_scroll.min(detail_rows.len().saturating_sub(hits.combo_visible));
                    // More properties than fit: show a scrollbar so the hidden ones are discoverable.
                    let pop_sb_w = if detail_rows.len() > hits.combo_visible {
                        px(14, scale)
                    } else {
                        0
                    };
                    hits.combo_sb_w = pop_sb_w;
                    for (vi, (k, _)) in detail_rows
                        .iter()
                        .skip(start)
                        .take(hits.combo_visible)
                        .enumerate()
                    {
                        let idx = start + vi;
                        let ry = pr.y + b1 + vi as i32 * ih;
                        let hi = combo_hover == Some(idx) || (combo_hover.is_none() && idx == prop_idx);
                        if hi {
                            surf.fill_rect(pr.x + b1, ry, pr.w - 2 * b1 - pop_sb_w, ih, pal.hover);
                        }
                        let disp_k = i18n::tr_dyn(k);
                        surf.draw_text(
                            text,
                            pr.x + px(5, scale),
                            ry + px(14, scale),
                            pr.x + pr.w - pop_sb_w - px(5, scale),
                            &disp_k,
                            lpx,
                            scale,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    }
                    if pop_sb_w > 0 {
                        hits.combo_sb = draw_vscroll(
                            surf,
                            pr.x + pr.w - pop_sb_w - b1,
                            pr.y + b1,
                            pop_sb_w,
                            pr.h - 2 * b1,
                            start,
                            hits.combo_visible,
                            detail_rows.len(),
                            pal,
                        );
                    }
                }
            }
            Tab::Events => {
                let hdr_h = px(20, scale);
                let row_h = px(18, scale);
                let info_h = px(84, scale);
                let foot_h = px(18, scale);
                let tbl_h = (ib - cy - info_h - foot_h - px(28, scale)).max(px(80, scale));
                let tbl = Rect::new(ix, cy, iw, tbl_h);
                hits.evt_list = tbl;
                hits.evt_row_h = row_h;
                let tbl_rad = pal.tile_rad(tbl.w, tbl.h, scale);
                fill_round_rect(surf, tbl.x, tbl.y, tbl.w, tbl.h, tbl_rad, pal.field);
                stroke_round_rect(surf, tbl.x, tbl.y, tbl.w, tbl.h, tbl_rad, b1, pal.border);

                // Size the timestamp column to the widest timestamp so it is never cut off.
                let ts_hdr = i18n::tr("Timestamp");
                let ts_hdr_w = text.measure_width(ts_hdr, lpx, scale, FontRole::UiRegular);
                let widest_ts = events
                    .iter()
                    .map(|(ts, _)| text.measure_width(ts, lpx, scale, FontRole::UiRegular))
                    .max()
                    .unwrap_or(0)
                    .max(ts_hdr_w);
                let c1_w = events_ts_col_width(widest_ts, px(150, scale), px(14, scale), tbl.w);
                surf.fill_rect(tbl.x + b1, tbl.y + b1, tbl.w - 2 * b1, hdr_h, pal.card2);
                surf.fill_rect(tbl.x + b1, tbl.y + hdr_h, tbl.w - 2 * b1, b1, pal.line);
                surf.fill_rect(tbl.x + c1_w, tbl.y + b1, b1, hdr_h, pal.header_line);
                surf.draw_text(text, tbl.x + px(5, scale), tbl.y + px(14, scale), tbl.x + c1_w - 4, ts_hdr, lpx, scale, FontRole::UiRegular, pal.text_dim);
                surf.draw_text(text, tbl.x + c1_w + px(5, scale), tbl.y + px(14, scale), tbl.x + tbl.w - 4, i18n::tr("Description"), lpx, scale, FontRole::UiRegular, pal.text_dim);

                let vis = ((tbl.h - hdr_h - 2 * b1) / row_h).max(1) as usize;
                let start = evt_scroll.min(events.len().saturating_sub(vis));
                for (vi, (ts, msg)) in events.iter().skip(start).take(vis).enumerate() {
                    let idx = start + vi;
                    let ry = tbl.y + hdr_h + b1 + vi as i32 * row_h;
                    let sel = idx == evt_sel;
                    if sel {
                        surf.fill_rect(tbl.x + b1, ry, tbl.w - 2 * b1, row_h, pal.accent);
                    }
                    let fg = if sel { pal.accent_text } else { pal.field_text };
                    surf.draw_text(text, tbl.x + px(5, scale), ry + px(13, scale), tbl.x + c1_w - 4, ts, lpx, scale, FontRole::UiRegular, fg);
                    surf.draw_text(text, tbl.x + c1_w + px(5, scale), ry + px(13, scale), tbl.x + tbl.w - 4, msg, lpx, scale, FontRole::UiRegular, fg);
                }

                let iy2 = tbl.y + tbl.h + px(8, scale);
                surf.draw_text(text, ix, iy2 + px(12, scale), ix + iw, i18n::tr("Information"), lpx, scale, FontRole::UiRegular, pal.text);
                let ibox_y = iy2 + px(18, scale);
                let ibox_rad = pal.tile_rad(iw, info_h, scale);
                fill_round_rect(surf, ix, ibox_y, iw, info_h, ibox_rad, pal.field);
                stroke_round_rect(surf, ix, ibox_y, iw, info_h, ibox_rad, b1, pal.border);
                if let Some((ts, msg)) = events.get(evt_sel) {
                    let full = format!("{ts}\n{msg}");
                    let mut ly = ibox_y + px(15, scale);
                    for ln in wrap_lines(text, &full, iw - px(10, scale), lpx, scale, FontRole::UiRegular) {
                        if ly > ibox_y + info_h - 4 {
                            break;
                        }
                        surf.draw_text(text, ix + px(5, scale), ly, ix + iw - px(5, scale), &ln, lpx, scale, FontRole::UiRegular, pal.field_text);
                        ly += px(15, scale);
                    }
                }
                surf.draw_text(
                    text,
                    ix,
                    ib - px(2, scale),
                    ix + iw,
                    i18n::tr("Kernel log of this boot (journalctl -k), newest first."),
                    lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
            Tab::Resources => {
                surf.draw_text(text, ix, cy + px(12, scale), ix + iw, i18n::tr("Resource settings:"), lpx, scale, FontRole::UiRegular, pal.text);
                cy += px(18, scale);
                let conf_h = px(58, scale);
                let below_h = px(44, scale) + conf_h;
                let tbl_h = (ib - cy - below_h).max(px(80, scale));
                let tbl = Rect::new(ix, cy, iw, tbl_h);
                let hdr_h = px(20, scale);
                let row_h = px(18, scale);
                let res_hdr = i18n::tr("Resource type");
                let max_rw = dev
                    .resources
                    .iter()
                    .map(|(k, _)| text.measure_width(&i18n::tr_dyn(k), lpx, scale, FontRole::UiRegular))
                    .max()
                    .unwrap_or(0)
                    .max(text.measure_width(res_hdr, lpx, scale, FontRole::UiRegular))
                    + px(14, scale);
                let c1_w = max_rw.clamp(px(120, scale), (tbl.w * 48 / 100).max(px(120, scale)));
                let res_rad = pal.tile_rad(tbl.w, tbl.h, scale);
                fill_round_rect(surf, tbl.x, tbl.y, tbl.w, tbl.h, res_rad, pal.field);
                stroke_round_rect(surf, tbl.x, tbl.y, tbl.w, tbl.h, res_rad, b1, pal.border);
                surf.fill_rect(tbl.x + b1, tbl.y + b1, tbl.w - 2 * b1, hdr_h, pal.card2);
                surf.fill_rect(tbl.x + b1, tbl.y + hdr_h, tbl.w - 2 * b1, b1, pal.line);
                surf.fill_rect(tbl.x + c1_w, tbl.y + b1, b1, hdr_h, pal.header_line);
                surf.draw_text(text, tbl.x + px(5, scale), tbl.y + px(14, scale), tbl.x + c1_w - 4, res_hdr, lpx, scale, FontRole::UiRegular, pal.text_dim);
                surf.draw_text(text, tbl.x + c1_w + px(5, scale), tbl.y + px(14, scale), tbl.x + tbl.w - 4, i18n::tr("Setting"), lpx, scale, FontRole::UiRegular, pal.text_dim);

                let vis = ((tbl.h - hdr_h - 2 * b1) / row_h).max(1) as usize;
                let start = res_scroll.min(dev.resources.len().saturating_sub(vis));
                for (vi, (k, v)) in dev.resources.iter().skip(start).take(vis).enumerate() {
                    let ry = tbl.y + hdr_h + b1 + vi as i32 * row_h;
                    draw_ellipsized(
                        surf,
                        text,
                        tbl.x + px(5, scale),
                        ry + px(13, scale),
                        (c1_w - px(9, scale)).max(px(30, scale)),
                        &i18n::tr_dyn(k),
                        lpx,
                        scale,
                        FontRole::UiRegular,
                        pal.field_text,
                    );
                    surf.draw_text(text, tbl.x + c1_w + px(5, scale), ry + px(13, scale), tbl.x + tbl.w - 4, v, lpx, scale, FontRole::UiRegular, pal.field_text);
                }

                let mut y2 = tbl.y + tbl.h + px(10, scale);
                surf.draw_text(text, ix, y2 + px(12, scale), ix + iw, i18n::tr("Setting based on:   Current configuration"), lpx, scale, FontRole::UiRegular, pal.text);
                y2 += px(20, scale);
                surf.draw_text(text, ix, y2 + px(12, scale), ix + iw, i18n::tr("Conflicting device list:"), lpx, scale, FontRole::UiRegular, pal.text);
                y2 += px(16, scale);
                let ch2 = (ib - y2).max(px(36, scale));
                let ch2_rad = pal.tile_rad(iw, ch2, scale);
                fill_round_rect(surf, ix, y2, iw, ch2, ch2_rad, pal.field);
                stroke_round_rect(surf, ix, y2, iw, ch2, ch2_rad, b1, pal.border);
                surf.draw_text(text, ix + px(5, scale), y2 + px(15, scale), ix + iw - 4, i18n::tr("No conflicts."), lpx, scale, FontRole::UiRegular, pal.field_text);
            }
        }

        // Bottom chrome strip: [OK] [Cancel]
        let sy = h - strip_h;
        surf.fill_rect(0, sy, w, strip_h, pal.chrome);
        surf.fill_rect(0, sy, w, b1, pal.border);
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let bw = text
            .measure_width(ok_lbl, 11.5, scale, FontRole::UiBold)
            .max(text.measure_width(cancel_lbl, 11.5, scale, FontRole::UiRegular))
            + px(24, scale);
        let bw = bw.max(px(82, scale));
        let by = sy + (strip_h - btn_h) / 2;
        let cx = w - m - bw;
        let ox = cx - px(8, scale) - bw;
        hits.ok = Rect::new(ox, by, bw, btn_h);
        hits.cancel = Rect::new(cx, by, bw, btn_h);
        draw_btn(surf, text, hits.ok, ok_lbl, true, true, hover_btn == Some(100), pal, scale);
        draw_btn(surf, text, hits.cancel, cancel_lbl, true, false, hover_btn == Some(101), pal, scale);
    };

    paint(
        &mut surf,
        text,
        icons,
        cur_tab,
        prop_idx,
        combo_open,
        combo_scroll,
        combo_hover,
        val_sel,
        val_all_selected,
        val_scroll,
        res_scroll,
        evt_sel,
        evt_scroll,
        hover_btn,
        &mut hits,
    );
    let _ = conn.map_window(zw.window);
    let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, zw.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let copy_selected_values = |clip: &mut ClipboardManager, prop_idx: usize, val_sel: Option<usize>, val_all: bool| {
        if let Some((_, vals)) = detail_rows.get(prop_idx) {
            let txt = if val_all {
                vals.join("\n")
            } else if let Some(idx) = val_sel {
                vals.get(idx).cloned().unwrap_or_default()
            } else {
                vals.first().cloned().unwrap_or_default()
            };
            if !txt.is_empty() {
                clip.set_text(conn, zw.window, txt);
            }
        }
    };

    let mut outcome = PropsOutcome::Closed;
    while let Ok(ev) = conn.wait_for_event() {
        let mut dirty = false;
        match ev {
            Event::SelectionRequest(req) => {
                clip.handle_selection_request(conn, &req);
            }
            Event::SelectionClear(sc) => {
                clip.handle_selection_clear(&sc);
            }
            Event::Expose(e) => {
                if e.window == zw.window {
                    let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
                } else if e.window == parent {
                    on_host_expose();
                }
            }
            Event::ConfigureNotify(cn) if cn.window == zw.window => {
                let nw = cn.width as u32;
                let nh = cn.height as u32;
                if nw > 0 && nh > 0 && (nw != surf.width() || nh != surf.height()) {
                    surf.ensure_size(conn, nw, nh);
                    dirty = true;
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
                let x = m.event_x as i32;
                let y = m.event_y as i32;
                if let Some(drag) = sb_drag {
                    match drag {
                        PropsSbDrag::Combo(sb, grab) => {
                            let ns = sb.drag_scroll(y, grab) as usize;
                            if ns != combo_scroll {
                                combo_scroll = ns;
                                dirty = true;
                            }
                        }
                        PropsSbDrag::Val(sb, grab) => {
                            let ns = sb.drag_scroll(y, grab) as usize;
                            if ns != val_scroll {
                                val_scroll = ns;
                                dirty = true;
                            }
                        }
                    }
                } else if combo_open && hits.combo_popup.contains(x, y) {
                    let rel = (y - hits.combo_popup.y - 1) / hits.combo_item_h.max(1);
                    let idx = combo_scroll + rel.max(0) as usize;
                    let nh = if idx < detail_rows.len() { Some(idx) } else { None };
                    if nh != combo_hover {
                        combo_hover = nh;
                        dirty = true;
                    }
                } else {
                    let nh = if hits.ok.contains(x, y) {
                        Some(100)
                    } else if hits.cancel.contains(x, y) {
                        Some(101)
                    } else {
                        hits.drv_btns
                            .iter()
                            .enumerate()
                            .find(|(_, r)| r.contains(x, y))
                            .map(|(i, _)| i)
                    };
                    if nh != hover_btn {
                        hover_btn = nh;
                        dirty = true;
                    }
                }
            }
            Event::ButtonRelease(br) if br.event == zw.window && br.detail == 1 => {
                if sb_drag.take().is_some() {
                    dirty = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == zw.window => {
                let x = bp.event_x as i32;
                let y = bp.event_y as i32;
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    if combo_open {
                        let max_s = detail_rows.len().saturating_sub(hits.combo_visible);
                        if dir > 0 {
                            combo_scroll = combo_scroll.saturating_sub(1);
                        } else {
                            combo_scroll = (combo_scroll + 1).min(max_s);
                        }
                        dirty = true;
                    } else if tabs[cur_tab] == Tab::Details && hits.val_list.contains(x, y) {
                        let len = detail_rows.get(prop_idx).map(|(_, v)| v.len()).unwrap_or(0);
                        if dir > 0 {
                            val_scroll = val_scroll.saturating_sub(1);
                        } else {
                            val_scroll = (val_scroll + 1).min(len.saturating_sub(1));
                        }
                        dirty = true;
                    } else if tabs[cur_tab] == Tab::Resources {
                        if dir > 0 {
                            res_scroll = res_scroll.saturating_sub(1);
                        } else {
                            res_scroll = (res_scroll + 1).min(dev.resources.len().saturating_sub(1));
                        }
                        dirty = true;
                    } else if tabs[cur_tab] == Tab::Events {
                        if dir > 0 {
                            evt_scroll = evt_scroll.saturating_sub(1);
                        } else {
                            evt_scroll = (evt_scroll + 1).min(events.len().saturating_sub(1));
                        }
                        dirty = true;
                    }
                } else if bp.detail == 1 {
                    if combo_open
                        && hits.combo_sb.is_some_and(|sb| sb.hit_track(x, y))
                    {
                        if let Some((sb, (grab, jumped))) =
                            hits.combo_sb.and_then(|sb| sb.on_press(x, y).map(|r| (sb, r)))
                        {
                            sb_drag = Some(PropsSbDrag::Combo(sb, grab));
                            if let Some(ns) = jumped {
                                combo_scroll = ns as usize;
                            }
                            dirty = true;
                        }
                    } else if combo_open {
                        if hits.combo_popup.contains(x, y) {
                            let rel = (y - hits.combo_popup.y - 1) / hits.combo_item_h.max(1);
                            let idx = combo_scroll + rel.max(0) as usize;
                            if idx < detail_rows.len() {
                                prop_idx = idx;
                                val_sel = Some(0);
                                val_all_selected = false;
                                val_scroll = 0;
                            }
                        }
                        combo_open = false;
                        combo_hover = None;
                        dirty = true;
                    } else if hits.ok.contains(x, y) || hits.cancel.contains(x, y) {
                        break;
                    } else if let Some((ti, _)) = hits.tabs.iter().enumerate().find(|(_, r)| r.contains(x, y)) {
                        if ti != cur_tab {
                            cur_tab = ti;
                            combo_open = false;
                            dirty = true;
                        }
                    } else if tabs[cur_tab] == Tab::Driver {
                        if hits.drv_btns[0].contains(x, y) && !drv.none {
                            show_driver_details_dialog(
                                conn,
                                screen_num,
                                zw.window,
                                text,
                                icons,
                                pal,
                                scale,
                                dev,
                                &drv,
                                || {
                                    let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
                                    on_host_expose();
                                },
                            );
                            dirty = true;
                        } else if hits.drv_btns[1].contains(x, y) && can_update_driver {
                            outcome = PropsOutcome::UpdateDriver;
                            break;
                        } else if hits.drv_btns[2].contains(x, y) && can_rollback_driver {
                            outcome = PropsOutcome::RollbackDriver;
                            break;
                        } else if hits.drv_btns[3].contains(x, y) && disable_on {
                            outcome = PropsOutcome::ToggleDevice;
                            break;
                        }
                    } else if tabs[cur_tab] == Tab::Details {
                        if hits.combo.contains(x, y) {
                            combo_open = !combo_open;
                            combo_hover = Some(prop_idx);
                            if hits.combo_visible > 0 {
                                combo_scroll =
                                    combo_scroll_for(prop_idx, combo_scroll, hits.combo_visible);
                            } else if prop_idx < combo_scroll {
                                combo_scroll = prop_idx;
                            }
                            dirty = true;
                        } else if let Some((sb, (grab, jumped))) =
                            hits.val_sb.and_then(|sb| sb.on_press(x, y).map(|r| (sb, r)))
                        {
                            sb_drag = Some(PropsSbDrag::Val(sb, grab));
                            if let Some(ns) = jumped {
                                val_scroll = ns as usize;
                            }
                            dirty = true;
                        } else if hits.val_list.contains(x, y) {
                            let rel = (y - hits.val_list.y - 1) / hits.val_row_h.max(1);
                            let idx = val_scroll + rel.max(0) as usize;
                            let len = detail_rows.get(prop_idx).map(|(_, v)| v.len()).unwrap_or(0);
                            if idx < len {
                                val_sel = Some(idx);
                                val_all_selected = false;
                                dirty = true;
                            }
                        }
                    } else if tabs[cur_tab] == Tab::Events && hits.evt_list.contains(x, y) {
                        let hdr_h = px(20, scale);
                        if y > hits.evt_list.y + hdr_h {
                            let rel = (y - hits.evt_list.y - hdr_h - 1) / hits.evt_row_h.max(1);
                            let idx = evt_scroll + rel.max(0) as usize;
                            if idx < events.len() {
                                evt_sel = idx;
                                dirty = true;
                            }
                        }
                    }
                } else if bp.detail == 3 && tabs[cur_tab] == Tab::Details && hits.val_list.contains(x, y) {
                    let items = vec![
                        MenuItem::action("copy", i18n::tr("Copy")).with_shortcut("Ctrl+C"),
                        MenuItem::action("select_all", i18n::tr("Select All")).with_shortcut("Ctrl+A"),
                    ];
                    let mut rep = || {
                        let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
                        on_host_expose();
                    };
                    if let Some(pick) = context_menu::show_context_menu_with_expose(
                        conn,
                        screen_num,
                        text,
                        sys_icons,
                        &items,
                        bp.root_x as i32,
                        bp.root_y as i32,
                        scale,
                        Some(Duration::from_secs(30)),
                        Some(pal.light),
                        Some(&mut rep),
                    ) {
                        if pick == "copy" {
                            copy_selected_values(clip, prop_idx, val_sel, val_all_selected);
                        } else if pick == "select_all" {
                            val_all_selected = true;
                            dirty = true;
                        }
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == zw.window => {
                let sym = pkeys.group0_keysym(kp.detail);
                let ctrl = (u16::from(kp.state) & 0x4) != 0;
                if sym == XK_ESCAPE {
                    if combo_open {
                        // Cancel: the property stays what it was before the list opened.
                        combo_open = false;
                        combo_hover = None;
                        dirty = true;
                    } else {
                        break;
                    }
                } else if sym == XK_RETURN || sym == XK_KP_ENTER {
                    if combo_open {
                        if let Some(idx) = combo_hover.filter(|&i| i < detail_rows.len()) {
                            if idx != prop_idx {
                                prop_idx = idx;
                                val_sel = Some(0);
                                val_all_selected = false;
                                val_scroll = 0;
                            }
                        }
                        combo_open = false;
                        combo_hover = None;
                        dirty = true;
                    } else {
                        break;
                    }
                } else if combo_open && (sym == XK_DOWN || sym == XK_UP) {
                    // Keyboard moves the highlight inside the open list (committed by Enter).
                    let idx = combo_step(combo_hover, prop_idx, detail_rows.len(), sym == XK_DOWN);
                    combo_hover = Some(idx);
                    combo_scroll = combo_scroll_for(idx, combo_scroll, hits.combo_visible);
                    dirty = true;
                } else if ctrl && sym == XK_C && tabs[cur_tab] == Tab::Details {
                    copy_selected_values(clip, prop_idx, val_sel, val_all_selected);
                } else if ctrl && sym == XK_A && tabs[cur_tab] == Tab::Details {
                    val_all_selected = true;
                    dirty = true;
                } else if sym == XK_RIGHT && !combo_open {
                    cur_tab = (cur_tab + 1) % tabs.len();
                    dirty = true;
                } else if sym == XK_LEFT && !combo_open {
                    cur_tab = (cur_tab + tabs.len() - 1) % tabs.len();
                    dirty = true;
                } else if sym == XK_DOWN && tabs[cur_tab] == Tab::Details {
                    if prop_idx + 1 < detail_rows.len() {
                        prop_idx += 1;
                        val_sel = Some(0);
                        val_all_selected = false;
                        val_scroll = 0;
                        dirty = true;
                    }
                } else if sym == XK_UP && tabs[cur_tab] == Tab::Details && prop_idx > 0 {
                    prop_idx -= 1;
                    val_sel = Some(0);
                    val_all_selected = false;
                    val_scroll = 0;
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
                cur_tab,
                prop_idx,
                combo_open,
                combo_scroll,
                combo_hover,
                val_sel,
                val_all_selected,
                val_scroll,
                res_scroll,
                evt_sel,
                evt_scroll,
                hover_btn,
                &mut hits,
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
    outcome
}

#[allow(clippy::too_many_arguments)]
fn show_driver_details_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut IconCache,
    pal: &Palette,
    scale: f32,
    dev: &Device,
    drv: &DriverInfo,
    mut on_host_expose: impl FnMut(),
) {
    let dlg_w = px(420, scale) as u32;
    let dlg_h = px(420, scale) as u32;
    let (wx, wy) = center_over_parent(conn, screen_num, parent, dlg_w, dlg_h);
    let ev_mask = EventMask::EXPOSURE
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::POINTER_MOTION;
    let Ok(zw) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        wx,
        wy,
        dlg_w,
        dlg_h,
        dlg_w,
        dlg_h,
        Some((dlg_w, dlg_h)),
        ev_mask,
    ) else {
        return;
    };
    setup_dialog_atoms(conn, zw.window, parent, i18n::tr("Driver File Details"));

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, dlg_w, dlg_h);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut sel_row = 0usize;
    let mut ok_rect = Rect::default();
    let mut list_rect = Rect::default();
    let mut ok_hover = false;

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 icons: &mut IconCache,
                 sel_row: usize,
                 ok_hover: bool,
                 ok_rect: &mut Rect,
                 list_rect: &mut Rect| {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let m = px(14, scale);
        let b1 = px(1, scale).max(1);
        let lpx = 12.0f32;
        surf.clear(pal.window);

        let ic_sz = px(32, scale);
        let dev_ic = icons
            .device(dev.icon_key(), ic_sz as u32, badge_of(dev), false, pal)
            .clone();
        dev_ic.blit_to(surf, m, m);
        draw_ellipsized(
            surf,
            text,
            m + ic_sz + px(14, scale),
            m + px(21, scale),
            (w - m * 2 - ic_sz - px(14, scale)).max(px(40, scale)),
            &dev.name,
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );

        let mut cy = m + ic_sz + px(10, scale);
        surf.draw_text(text, m, cy + px(12, scale), w - m, i18n::tr("Driver files:"), lpx, scale, FontRole::UiBold, pal.text_dim);
        cy += px(18, scale);
        let lh = px(150, scale);
        *list_rect = Rect::new(m, cy, w - 2 * m, lh);
        let lrad = pal.tile_rad(list_rect.w, list_rect.h, scale);
        fill_round_rect(surf, list_rect.x, list_rect.y, list_rect.w, list_rect.h, lrad, pal.field);
        stroke_round_rect(surf, list_rect.x, list_rect.y, list_rect.w, list_rect.h, lrad, b1, pal.border);

        let row_h = px(18, scale);
        for (i, (fname, _)) in drv.files.iter().enumerate() {
            let ry = list_rect.y + b1 + i as i32 * row_h;
            if ry + row_h > list_rect.y + list_rect.h {
                break;
            }
            if i == sel_row {
                surf.fill_rect(list_rect.x + b1, ry, list_rect.w - 2 * b1, row_h, pal.accent);
            }
            let fg = if i == sel_row { pal.accent_text } else { pal.field_text };
            surf.draw_text(text, list_rect.x + px(5, scale), ry + px(13, scale), list_rect.x + list_rect.w - 4, fname, lpx, scale, FontRole::UiRegular, fg);
        }

        cy += lh + px(12, scale);
        let desc = drv
            .files
            .get(sel_row)
            .map(|(_, d)| d.as_str())
            .unwrap_or("");
        let meta = [
            (
                i18n::tr("Provider:"),
                if drv.provider.is_empty() { i18n::tr("Unknown") } else { &drv.provider },
            ),
            (
                i18n::tr("File version:"),
                if drv.version.is_empty() { i18n::tr("Not available") } else { &drv.version },
            ),
            (i18n::tr("Description:"), desc),
            (
                i18n::tr("License:"),
                if drv.license.is_empty() { i18n::tr("Not available") } else { &drv.license },
            ),
            (
                i18n::tr("Digital Signer:"),
                if drv.signer.is_empty() { i18n::tr("Not digitally signed") } else { &drv.signer },
            ),
        ];
        let kw = meta
            .iter()
            .map(|(k, _)| text.measure_width(k, lpx, scale, FontRole::UiRegular))
            .max()
            .unwrap_or(0)
            + px(12, scale);
        let col2 = m + kw.clamp(px(95, scale), ((w - 2 * m) * 44 / 100).max(px(95, scale)));
        for (k, v) in meta {
            draw_ellipsized(
                surf,
                text,
                m,
                cy + px(13, scale),
                (col2 - m - px(6, scale)).max(px(40, scale)),
                k,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            draw_ellipsized(
                surf,
                text,
                col2,
                cy + px(13, scale),
                (w - m - col2).max(px(40, scale)),
                v,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            cy += px(20, scale);
        }

        let ok_lbl = i18n::tr("OK");
        let bw = (text.measure_width(ok_lbl, 11.5, scale, FontRole::UiBold) + px(24, scale))
            .max(px(75, scale));
        let bh = px(26, scale);
        *ok_rect = Rect::new(w - m - bw, h - m - bh, bw, bh);
        draw_btn(surf, text, *ok_rect, ok_lbl, true, true, ok_hover, pal, scale);
    };

    paint(&mut surf, text, icons, sel_row, ok_hover, &mut ok_rect, &mut list_rect);
    let _ = conn.map_window(zw.window);
    let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
    let _ = conn.set_input_focus(InputFocus::PARENT, zw.window, x11rb::CURRENT_TIME);
    let _ = conn.flush();

    while let Ok(ev) = conn.wait_for_event() {
        let mut dirty = false;
        match ev {
            Event::Expose(e) => {
                if e.window == zw.window {
                    let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
                } else {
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
                let h = ok_rect.contains(m.event_x as i32, m.event_y as i32);
                if h != ok_hover {
                    ok_hover = h;
                    dirty = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == zw.window && bp.detail == 1 => {
                let x = bp.event_x as i32;
                let y = bp.event_y as i32;
                if ok_rect.contains(x, y) {
                    break;
                }
                if list_rect.contains(x, y) {
                    let idx = ((y - list_rect.y - 1) / px(18, scale).max(1)).max(0) as usize;
                    if idx < drv.files.len() {
                        sel_row = idx;
                        dirty = true;
                    }
                }
            }
            Event::KeyPress(kp) if kp.event == zw.window => {
                let sym = pkeys.group0_keysym(kp.detail);
                if sym == XK_ESCAPE || sym == XK_RETURN || sym == XK_KP_ENTER {
                    break;
                }
            }
            _ => {}
        }
        if dirty {
            paint(&mut surf, text, icons, sel_row, ok_hover, &mut ok_rect, &mut list_rect);
            let _ = surf.present(conn, zw.window, zw.gc, zw.depth);
        }
    }

    let _ = conn.unmap_window(zw.window);
    let _ = conn.destroy_window(zw.window);
    let _ = conn.free_gc(zw.gc);
    let _ = conn.set_input_focus(InputFocus::PARENT, parent, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    on_host_expose();
}

#[allow(clippy::too_many_arguments)]
fn draw_btn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    enabled: bool,
    is_default: bool,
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
            if hovered { pal.border_strong } else { pal.button_border },
            pal.text,
            FontRole::UiRegular,
        )
    };
    fill_round_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if !is_default || !enabled {
        stroke_round_rect(surf, r.x, r.y, r.w, r.h, rad, b1, border);
    }
    let lpx = 11.5f32;
    let tw = text.measure_width(label, lpx, scale, role);
    let tx = r.x + ((r.w - tw) / 2).max(px(6, scale));
    let ty = text.optical_baseline_y(r.y, r.h, lpx, scale, role);
    draw_ellipsized(surf, text, tx, ty, (r.w - px(10, scale)).max(8), label, lpx, scale, role, fg);
}

#[allow(clippy::too_many_arguments)]
fn draw_vscroll(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scroll: usize,
    vis: usize,
    total: usize,
    pal: &Palette,
) -> Option<VScrollbar> {
    let tr_rad = pal.pill_rad(w, h, 1.0);
    fill_round_rect(surf, x, y, w, h, tr_rad, pal.scroll_track);
    if total <= vis || h <= 4 {
        return None;
    }
    let sb = VScrollbar::from_counts(
        x,
        y,
        w,
        h,
        vis as i32,
        total as i32,
        scroll as i32,
        24,
        w.max(14),
    )?;
    let tw = (w - 4).max(3);
    let tx = x + (w - tw) / 2;
    fill_round_rect(surf, tx, sb.thumb_y, tw, sb.thumb_h, pal.pill_rad(tw, sb.thumb_h, 1.0), pal.scroll_handle);
    Some(sb)
}

#[cfg(test)]
mod qa_tests {
    use super::*;

    #[test]
    fn draw_vscroll_returns_interactive_scrollbar_for_value_and_combo_lists() {
        let pal = Palette::for_mode(nfua_common_rs::theme::ThemeMode::Dark, "#0078d7");
        let mut surf = ShmSurface::new_offscreen(60, 240);
        assert!(draw_vscroll(&mut surf, 40, 10, 14, 200, 0, 10, 10, &pal).is_none());
        let sb = draw_vscroll(&mut surf, 40, 10, 14, 200, 0, 8, 28, &pal).expect("vscroll");
        assert_eq!(sb.max_scroll, 20);
        let (grab, jumped) = sb.on_press(sb.track_x + 4, sb.thumb_y + 4).expect("thumb press");
        assert_eq!(jumped, None);
        assert_eq!(sb.drag_scroll(sb.track_y + sb.track_h + 40, grab), 20);
        assert_eq!(sb.drag_scroll(sb.track_y - 40, grab), 0);
        let (_, jumped2) = sb.on_press(sb.track_x + 4, sb.track_y + sb.track_h - 4).expect("track press");
        assert!(jumped2.unwrap() > 10);
    }

    #[test]
    fn short_property_list_scrollbar_does_not_panic() {
        let pal = Palette::for_mode(nfua_common_rs::theme::ThemeMode::Dark, "#0078d7");
        let mut surf = ShmSurface::new_offscreen(40, 40);
        // h = 10 < 24 px minimum thumb used to panic in `clamp(24, h)`.
        for h in [5, 10, 23, 24, 30] {
            draw_vscroll(&mut surf, 2, 2, 12, h, 3, 2, 40, &pal);
        }
    }

    #[test]
    fn combo_keyboard_moves_highlight_and_clamps() {
        // First Down starts from the current property, not from a stale highlight.
        assert_eq!(combo_step(None, 3, 19, true), 4);
        assert_eq!(combo_step(Some(4), 3, 19, true), 5);
        assert_eq!(combo_step(Some(18), 3, 19, true), 18);
        assert_eq!(combo_step(Some(0), 3, 19, false), 0);
        assert_eq!(combo_step(None, 3, 19, false), 2);
        assert_eq!(combo_step(Some(40), 3, 19, false), 17);
        assert_eq!(combo_step(None, 0, 0, true), 0);
    }

    #[test]
    fn combo_scroll_keeps_highlight_visible() {
        assert_eq!(combo_scroll_for(5, 0, 12), 0);
        assert_eq!(combo_scroll_for(12, 0, 12), 1);
        assert_eq!(combo_scroll_for(18, 0, 12), 7);
        assert_eq!(combo_scroll_for(2, 7, 12), 2);
        assert_eq!(combo_scroll_for(3, 0, 0), 3);
    }

    #[test]
    fn events_timestamp_column_fits_the_widest_timestamp() {
        // 2x scale: an ISO timestamp with offset is ~290 px, wider than the old fixed 300-28.
        assert_eq!(events_ts_col_width(290, 300, 28, 1500), 318);
        assert_eq!(events_ts_col_width(100, 300, 28, 1500), 300);
        assert_eq!(events_ts_col_width(2000, 300, 28, 1500), 1000);
    }
}

