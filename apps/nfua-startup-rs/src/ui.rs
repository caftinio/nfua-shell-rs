//! Native X11 200% HiDPI UI for NFUA Startup — 1:1 pixel & behavior parity with `app.py`.
//!
//! Uses `nfua-common-rs` toolkit modules:
//! - `window_geom` (drift-free geometry save/restore + zero-flicker window creation)
//! - `xcursor::CursorManager` (themed HiDPI Xcursors)
//! - `wheel::WheelCoalescer::dir_from_button` (natural per-event scrolling)
//! - `context_menu` (Sort dropdown & row right-click menu with host expose repaints)
//! - `dialogs` (Unsaved-changes guard, Shortcuts, About)
//! - `ShmSurface` + `TextEngine` + `IconLoader` + `ThemeCache`

use crate::catalog::{self, CatalogItem, ItemKind};
use crate::engine::{Engine, ItemStatus};
use crate::keytext::TextKeymap;
use crate::profiles::{self, ProfileStatus};
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, AboutInfo, UnsavedChoice};
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::shm_surface::{
    detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_RETURN,
    XK_SPACE, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{ThemeCache, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::Path;
use std::os::unix::io::AsRawFd;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    self, AtomEnum, ConnectionExt, CreateGCAux, EventMask, KeyButMask, ModMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

// Additional X11 keysyms
const XK_BACKSPACE: u32 = 0xff08;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

// Logical layout constants (1:1 with app.py)
const DEFAULT_W: u32 = 1080;
const DEFAULT_H: u32 = 700;
const MIN_W: u32 = 720;
const MIN_H: u32 = 460;
const HEADER_H: i32 = 64;
const BANNER_H: i32 = 38;
const PBAR_H: i32 = 36;
const FBAR_H: i32 = 36;
const FOOTER_H: i32 = 44;
const SCROLL_W: i32 = 17;
const ROW_H: i32 = 48;
/// Details pane scroll per wheel event (logical px).
const DETAILS_WHEEL_STEP: i32 = 32;
const HEAD_H: i32 = 34;

// Logical font sizes (matching Qt 9pt=12px, 8.5pt=11.3px, 10pt=13.3px, 12pt=16px, 15pt=20px)
const FONT_BASE: f32 = 12.0;
const FONT_SMALL: f32 = 11.3;
const FONT_BADGE: f32 = 11.0;
const FONT_HEAD: f32 = 13.3;
const FONT_BIG: f32 = 16.0;
const FONT_TITLE: f32 = 20.0;

// ---------------------------------------------------------------------------
// Palette (1:1 with app.PAIRS)
// ---------------------------------------------------------------------------

type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
struct Palette {
    bg: Rgb,
    pane: Rgb,
    title: Rgb,
    bar: Rgb,
    dialog: Rgb,
    text: Rgb,
    dim: Rgb,
    dim2: Rgb,
    line: Rgb,
    hover: Rgb,
    sel: Rgb,
    sel_unfocused: Rgb,
    accent: Rgb,
    green: Rgb,
    amber: Rgb,
    red: Rgb,
    heading: Rgb,
    other_desktop: Rgb,
    not_running: Rgb,
    check_off: Rgb,
    check_off_hover: Rgb,
    check_disabled: Rgb,
    check_fill_dis: Rgb,
    check_tick_dis: Rgb,
    toggle_knob: Rgb,
    toggle_off_knob: Rgb,
    button: Rgb,
    button_hover: Rgb,
    button_down: Rgb,
    button_border: Rgb,
    button_border_hover: Rgb,
    button_border_dis: Rgb,
    button_text_dis: Rgb,
    primary_text: Rgb,
    primary_hover: Rgb,
    primary_down: Rgb,
    primary_border_hover: Rgb,
    input_bg: Rgb,
    input_border: Rgb,
    pill_bg: Rgb,
    pill_hover: Rgb,
    pill_border: Rgb,
    badge_low_bg: Rgb,
    badge_low_fg: Rgb,
    badge_med_bg: Rgb,
    badge_med_fg: Rgb,
    badge_high_bg: Rgb,
    badge_high_fg: Rgb,
    badge_info_bg: Rgb,
    badge_info_fg: Rgb,
    scroll_track: Rgb,
    scroll_handle: Rgb,
    scroll_handle_hover: Rgb,
    splitter: Rgb,
    banner: Rgb,
    banner_text: Rgb,
}

impl Palette {
    fn for_mode(light: bool) -> Self {
        if !light {
            Self {
                bg: (0x20, 0x20, 0x20),
                pane: (0x19, 0x19, 0x19),
                title: (0x2b, 0x2b, 0x2b),
                bar: (0x2b, 0x2b, 0x2b),
                dialog: (0x2b, 0x2b, 0x2b),
                text: (0xff, 0xff, 0xff),
                dim: (0xa6, 0xa6, 0xa6),
                dim2: (0x8a, 0x8a, 0x8a),
                line: (0x3a, 0x3a, 0x3a),
                hover: (0x2d, 0x2d, 0x2d),
                sel: (0x3a, 0x3a, 0x3a),
                sel_unfocused: (0x30, 0x30, 0x30),
                accent: (0x00, 0x78, 0xd7),
                green: (0x6c, 0xcb, 0x5f),
                amber: (0xf2, 0xc9, 0x4c),
                red: (0xff, 0x6b, 0x6b),
                heading: (0x5f, 0xb2, 0xf2),
                other_desktop: (0x8a, 0x8a, 0x8a),
                not_running: (0x6d, 0x6d, 0x6d),
                check_off: (0xc8, 0xc8, 0xc8),
                check_off_hover: (0xff, 0xff, 0xff),
                check_disabled: (0x5a, 0x5a, 0x5a),
                check_fill_dis: (0x4d, 0x4d, 0x4d),
                check_tick_dis: (0x9a, 0x9a, 0x9a),
                toggle_knob: (0xff, 0xff, 0xff),
                toggle_off_knob: (0xc8, 0xc8, 0xc8),
                button: (0x33, 0x33, 0x33),
                button_hover: (0x3d, 0x3d, 0x3d),
                button_down: (0x66, 0x66, 0x66),
                button_border: (0x9b, 0x9b, 0x9b),
                button_border_hover: (0xd6, 0xd6, 0xd6),
                button_border_dis: (0x55, 0x55, 0x55),
                button_text_dis: (0x6d, 0x6d, 0x6d),
                primary_text: (0xff, 0xff, 0xff),
                primary_hover: (0x1a, 0x86, 0xd9),
                primary_down: (0x00, 0x5a, 0x9e),
                primary_border_hover: (0x5a, 0xa9, 0xe6),
                input_bg: (0x18, 0x18, 0x18),
                input_border: (0x4a, 0x4a, 0x4a),
                pill_bg: (0x2b, 0x2b, 0x2b),
                pill_hover: (0x38, 0x38, 0x38),
                pill_border: (0x48, 0x48, 0x48),
                badge_low_bg: (0x1b, 0x35, 0x24),
                badge_low_fg: (0x7c, 0xe3, 0x74),
                badge_med_bg: (0x39, 0x2e, 0x15),
                badge_med_fg: (0xf5, 0xcf, 0x58),
                badge_high_bg: (0x3f, 0x1d, 0x1d),
                badge_high_fg: (0xff, 0x85, 0x85),
                badge_info_bg: (0x1c, 0x2e, 0x40),
                badge_info_fg: (0x75, 0xbd, 0xf8),
                scroll_track: (0x17, 0x17, 0x17),
                scroll_handle: (0x4d, 0x4d, 0x4d),
                scroll_handle_hover: (0x7a, 0x7a, 0x7a),
                splitter: (0x2b, 0x2b, 0x2b),
                banner: (0x3b, 0x34, 0x20),
                banner_text: (0xff, 0xff, 0xff),
            }
        } else {
            Self {
                bg: (0xff, 0xff, 0xff),
                pane: (0xf3, 0xf3, 0xf3),
                title: (0xf0, 0xf0, 0xf0),
                bar: (0xf0, 0xf0, 0xf0),
                dialog: (0xf0, 0xf0, 0xf0),
                text: (0x00, 0x00, 0x00),
                dim: (0x57, 0x57, 0x57),
                dim2: (0x5f, 0x5f, 0x5f),
                line: (0xd7, 0xd7, 0xd7),
                hover: (0xe5, 0xf3, 0xff),
                sel: (0xcc, 0xe8, 0xff),
                sel_unfocused: (0xd9, 0xd9, 0xd9),
                accent: (0x00, 0x78, 0xd7),
                green: (0x10, 0x7c, 0x10),
                amber: (0x8a, 0x51, 0x00),
                red: (0xc4, 0x2b, 0x1c),
                heading: (0x00, 0x63, 0xb1),
                other_desktop: (0x5f, 0x5f, 0x5f),
                not_running: (0x8a, 0x8a, 0x8a),
                check_off: (0x33, 0x33, 0x33),
                check_off_hover: (0x00, 0x00, 0x00),
                check_disabled: (0xc6, 0xc6, 0xc6),
                check_fill_dis: (0xcc, 0xcc, 0xcc),
                check_tick_dis: (0xff, 0xff, 0xff),
                toggle_knob: (0xff, 0xff, 0xff),
                toggle_off_knob: (0x44, 0x44, 0x44),
                button: (0xe1, 0xe1, 0xe1),
                button_hover: (0xe5, 0xf1, 0xfb),
                button_down: (0xcc, 0xe4, 0xf7),
                button_border: (0xad, 0xad, 0xad),
                button_border_hover: (0x00, 0x78, 0xd7),
                button_border_dis: (0xbf, 0xbf, 0xbf),
                button_text_dis: (0x83, 0x83, 0x83),
                primary_text: (0xff, 0xff, 0xff),
                primary_hover: (0x1a, 0x86, 0xd9),
                primary_down: (0x00, 0x5a, 0x9e),
                primary_border_hover: (0x00, 0x5a, 0x9e),
                input_bg: (0xff, 0xff, 0xff),
                input_border: (0xad, 0xad, 0xad),
                pill_bg: (0xe6, 0xe6, 0xe6),
                pill_hover: (0xd8, 0xe9, 0xf9),
                pill_border: (0xbd, 0xbd, 0xbd),
                badge_low_bg: (0xe3, 0xf4, 0xe6),
                badge_low_fg: (0x0e, 0x6b, 0x0e),
                badge_med_bg: (0xff, 0xf1, 0xd0),
                badge_med_fg: (0x7a, 0x49, 0x00),
                badge_high_bg: (0xfd, 0xe3, 0xe1),
                badge_high_fg: (0xa9, 0x20, 0x14),
                badge_info_bg: (0xe3, 0xef, 0xfb),
                badge_info_fg: (0x00, 0x55, 0x9b),
                scroll_track: (0xf0, 0xf0, 0xf0),
                scroll_handle: (0xcd, 0xcd, 0xcd),
                scroll_handle_hover: (0xa6, 0xa6, 0xa6),
                splitter: (0xd7, 0xd7, 0xd7),
                banner: (0xff, 0xf4, 0xce),
                banner_text: (0x00, 0x00, 0x00),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Formatting & text helpers
// ---------------------------------------------------------------------------

/// Case-insensitive search match for any script (Latin, Ukrainian Cyrillic, ...):
/// `to_ascii_lowercase` would leave `МОЇ` and `мої` different.
fn search_matches(hay: &str, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    q.is_empty() || hay.to_lowercase().contains(&q)
}

/// Longest suffix of `s` (on a char boundary) that `fits`; the whole string when it fits.
fn tail_that_fits(s: &str, mut fits: impl FnMut(&str) -> bool) -> &str {
    if fits(s) {
        return s;
    }
    for (i, _) in s.char_indices().skip(1) {
        if fits(&s[i..]) {
            return &s[i..];
        }
    }
    ""
}

fn fmt_mem(b: u64) -> String {
    crate::i18n::fmt_mem(b)
}

fn fmt_ms(ms: f64) -> String {
    crate::i18n::fmt_ms(ms)
}

fn kind_text(it: &CatalogItem) -> &'static str {
    crate::i18n::kind_text(it)
}

fn impact_info(it: &CatalogItem, pal: &Palette) -> (&'static str, Rgb, Rgb) {
    if it.essential {
        return (crate::i18n::tr("Core shell · Required for desktop"), pal.badge_med_bg, pal.badge_med_fg);
    }
    if it.kind == ItemKind::KeptOff {
        return (crate::i18n::tr("Kept off · Compatibility override"), pal.badge_info_bg, pal.badge_info_fg);
    }
    if it.scheduled {
        return (crate::i18n::tr("Scheduled · Background timer"), pal.badge_info_bg, pal.badge_info_fg);
    }
    if it.confirm.is_some() || it.warn.is_some() || it.warn_on.is_some() {
        return (crate::i18n::tr("Important · Review before disabling"), pal.badge_info_bg, pal.badge_info_fg);
    }
    (crate::i18n::tr("Optional · Safe to disable"), pal.badge_low_bg, pal.badge_low_fg)
}

fn status_line(it: &CatalogItem, st: Option<&ItemStatus>, pal: &Palette, include_mem: bool) -> (String, Option<Rgb>) {
    let Some(s) = st else {
        return ("…".into(), None);
    };
    if !s.installed {
        return (crate::i18n::tr("Not installed").into(), None);
    }
    if let Some(ref only) = s.only {
        return (
            crate::i18n::format_only_desktop(only, it.kind == ItemKind::KeptOff, s.on_disk),
            Some(pal.other_desktop),
        );
    }
    if !s.pids.is_empty() {
        let mut pid_str = s
            .pids
            .iter()
            .take(2)
            .map(|p| p.pid.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        if s.pids.len() > 2 {
            pid_str.push('…');
        }
        if include_mem {
            let pss = s.total_pss();
            let src = if s.pids.iter().any(|p| p.mem_source == "PSS") {
                "PSS"
            } else {
                "RSS"
            };
            let mem = fmt_mem(pss);
            return (
                crate::i18n::format_running_pid(&pid_str, Some((&mem, src))),
                Some(pal.green),
            );
        }
        return (crate::i18n::format_running_pid(&pid_str, None), Some(pal.green));
    }
    if it.scheduled {
        if s.active.as_deref() == Some("active") {
            let parts: Vec<&str> = s.next.as_deref().unwrap_or("").split(' ').collect();
            if parts.len() >= 3 {
                let joined = format!("{} {} {}", parts[0], parts[1], parts[2]);
                let trimmed = if joined.len() > 3 {
                    &joined[..joined.len() - 3]
                } else {
                    &joined
                };
                return (crate::i18n::format_scheduled_next(trimmed), Some(pal.green));
            }
            return (crate::i18n::tr("Scheduled").into(), Some(pal.green));
        }
        return (
            if !s.on_disk {
                crate::i18n::tr("Off (not scheduled)").into()
            } else {
                crate::i18n::tr("Enabled, timer not running").into()
            },
            None,
        );
    }
    if it.kind == ItemKind::UserUnit && s.active.as_deref() == Some("active") {
        let lbl = if s.sub.as_deref() == Some("waiting") {
            crate::i18n::tr("Waiting (timer)")
        } else {
            crate::i18n::tr("Active")
        };
        return (lbl.into(), Some(pal.green));
    }
    if it.oneshot || it.kind == ItemKind::DropIn {
        if it.kind == ItemKind::DropIn {
            return (
                if s.on_disk { crate::i18n::tr("Active").into() } else { crate::i18n::tr("Off").into() },
                if s.on_disk { Some(pal.green) } else { None },
            );
        }
        if it.proof_unit.is_some() {
            let ok = s.active.as_deref() == Some("active");
            return (
                if ok {
                    crate::i18n::tr("Ran at login").into()
                } else {
                    crate::i18n::tr("Did not run this session").into()
                },
                if ok { Some(pal.green) } else { None },
            );
        }
        if matches!(it.kind, ItemKind::Xdg | ItemKind::XdgGen) && !s.desktop.is_empty() && !s.unit_loaded {
            return (
                if s.on_disk {
                    crate::i18n::tr("Starts at login").into()
                } else {
                    crate::i18n::tr("Off").into()
                },
                None,
            );
        }
        if matches!(s.active.as_deref(), Some("active" | "inactive")) && s.run_ms.is_some() {
            let ok = matches!(s.exit.as_deref(), None | Some("0"))
                && matches!(s.result.as_deref(), None | Some("success"));
            if ok {
                return (crate::i18n::tr("Ran at login").into(), Some(pal.green));
            }
            return (
                crate::i18n::format_ran_exit(s.exit.as_deref().unwrap_or("?")),
                Some(pal.red),
            );
        }
        return (crate::i18n::tr("Did not run this session").into(), None);
    }
    if it.kind == ItemKind::KeptOff {
        return (
            if s.on_disk {
                crate::i18n::tr("Runs at login").into()
            } else {
                crate::i18n::tr("Kept off").into()
            },
            None,
        );
    }
    (crate::i18n::tr("Not running").into(), Some(pal.not_running))
}

fn cost_line(it: &CatalogItem, st: Option<&ItemStatus>) -> String {
    let mut parts = Vec::new();
    if let Some(s) = st {
        if let Some(ref c) = s.cost {
            if let Some(cpu_ms) = c.cpu_ms {
                if !it.oneshot {
                    parts.push(crate::i18n::format_cost_start_cpu(&fmt_ms(cpu_ms as f64)));
                }
            } else if let Some(run_ms) = c.run_ms {
                parts.push(crate::i18n::format_cost_took(&fmt_ms(run_ms as f64)));
            }
        } else if let Some(run_ms) = s.run_ms {
            if it.oneshot {
                parts.push(crate::i18n::format_cost_took(&fmt_ms(run_ms)));
            }
        }
    }
    let owner = it.owner.trim();
    if !owner.is_empty() && owner != "NFUA OS" {
        parts.push(crate::i18n::owner_tr(owner).into_owned());
    }
    parts.join(" · ")
}

// ---------------------------------------------------------------------------
// Antialiased SDF geometry drawing helpers on ShmSurface
// ---------------------------------------------------------------------------

#[inline]
fn blend_px(buf: &mut [u8], off: usize, rgb: Rgb, a: u8) {
    if a == 0 {
        return;
    }
    if a == 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
        return;
    }
    let au = a as u32;
    let inv = 255 - au;
    buf[off] = ((rgb.2 as u32 * au + buf[off] as u32 * inv + 127) / 255) as u8;
    buf[off + 1] = ((rgb.1 as u32 * au + buf[off + 1] as u32 * inv + 127) / 255) as u8;
    buf[off + 2] = ((rgb.0 as u32 * au + buf[off + 2] as u32 * inv + 127) / 255) as u8;
    buf[off + 3] = 255;
}

fn fill_rounded_rect(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r: f32, rgb: Rgb) {
    if w <= 0 || h <= 0 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = x.max(0).min(bw);
    let y0 = y.max(0).min(bh);
    let x1 = (x + w).max(0).min(bw);
    let y1 = (y + h).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let rad = r.min(w as f32 * 0.5).min(h as f32 * 0.5).max(0.0);
    let cx = x as f32 + w as f32 * 0.5;
    let cy = y as f32 + h as f32 * 0.5;
    let hx = w as f32 * 0.5 - rad;
    let hy = h as f32 * 0.5 - rad;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();

    for py in y0..y1 {
        let dy = ((py as f32 + 0.5) - cy).abs() - hy;
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let dx = ((px as f32 + 0.5) - cx).abs() - hx;
            let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - rad;
            if dist <= -0.5 {
                let off = (row_off + px as usize) * 4;
                buf[off] = rgb.2;
                buf[off + 1] = rgb.1;
                buf[off + 2] = rgb.0;
                buf[off + 3] = 255;
            } else if dist < 0.5 {
                let a = ((0.5 - dist) * 255.0).round().clamp(0.0, 255.0) as u8;
                let off = (row_off + px as usize) * 4;
                blend_px(buf, off, rgb, a);
            }
        }
    }
}

fn stroke_rounded_rect(
    surf: &mut ShmSurface,
    rect: Rect,
    r: f32,
    stroke: f32,
    rgb: Rgb,
) {
    let Rect { x, y, w, h } = rect;
    if w <= 0 || h <= 0 || stroke <= 0.0 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = (x - 1).max(0).min(bw);
    let y0 = (y - 1).max(0).min(bh);
    let x1 = (x + w + 1).max(0).min(bw);
    let y1 = (y + h + 1).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let rad = r.min(w as f32 * 0.5).min(h as f32 * 0.5).max(0.0);
    let cx = x as f32 + w as f32 * 0.5;
    let cy = y as f32 + h as f32 * 0.5;
    let hx = w as f32 * 0.5 - rad;
    let hy = h as f32 * 0.5 - rad;
    let half_s = stroke * 0.5;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();

    for py in y0..y1 {
        let dy = ((py as f32 + 0.5) - cy).abs() - hy;
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let dx = ((px as f32 + 0.5) - cx).abs() - hx;
            let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - rad;
            let ring = (dist + half_s).abs() - half_s;
            if ring < 0.5 {
                let a = ((0.5 - ring) * 255.0).round().clamp(0.0, 255.0) as u8;
                if a > 0 {
                    let off = (row_off + px as usize) * 4;
                    blend_px(buf, off, rgb, a);
                }
            }
        }
    }
}

fn fill_circle(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = (cx - r - 1.0).floor() as i32;
    let y0 = (cy - r - 1.0).floor() as i32;
    let x1 = (cx + r + 1.0).ceil() as i32;
    let y1 = (cy + r + 1.0).ceil() as i32;
    let x0 = x0.max(0).min(bw);
    let y0 = y0.max(0).min(bh);
    let x1 = x1.max(0).min(bw);
    let y1 = y1.max(0).min(bh);
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = dx.hypot(dy) - r;
            if dist <= -0.5 {
                let off = (row_off + px as usize) * 4;
                buf[off] = rgb.2;
                buf[off + 1] = rgb.1;
                buf[off + 2] = rgb.0;
                buf[off + 3] = 255;
            } else if dist < 0.5 {
                let a = ((0.5 - dist) * 255.0).round().clamp(0.0, 255.0) as u8;
                let off = (row_off + px as usize) * 4;
                blend_px(buf, off, rgb, a);
            }
        }
    }
}

fn draw_chevron_down(surf: &mut ShmSurface, cx: i32, cy: i32, size: i32, rgb: Rgb) {
    let h = (size / 2).max(3);
    for dy in 0..h {
        let span = (h - 1 - dy) * 2 + 1;
        surf.fill_rect(cx - span / 2, cy - h / 2 + dy, span, 1, rgb);
    }
}

fn draw_chevron_right(surf: &mut ShmSurface, cx: i32, cy: i32, size: i32, rgb: Rgb) {
    let w = (size / 2).max(3);
    for dx in 0..w {
        let span = (w - 1 - dx) * 2 + 1;
        surf.fill_rect(cx - w / 2 + dx, cy - span / 2, 1, span, rgb);
    }
}

fn draw_admin_shield(surf: &mut ShmSurface, cx: i32, cy: i32, size: i32, pal: &Palette) {
    let half = (size / 2).max(4);
    let x0 = cx - half;
    let y0 = cy - half;
    let w = half * 2;
    let h = half * 2;
    // Crisp 4-quadrant shield emblem matching NFUA admin shield proportions
    let col_a = pal.accent;
    let col_b = pal.amber;
    let mid_y = y0 + h / 2;
    for row in 0..h {
        let inset = if row <= h / 2 {
            0
        } else {
            ((row - h / 2) * half) / (h - h / 2).max(1)
        };
        let lx = x0 + inset;
        let rx = x0 + w - inset;
        if lx < rx {
            let mx = cx.clamp(lx, rx);
            if y0 + row < mid_y {
                surf.fill_rect(lx, y0 + row, mx - lx, 1, col_a);
                surf.fill_rect(mx, y0 + row, rx - mx, 1, col_b);
            } else {
                surf.fill_rect(lx, y0 + row, mx - lx, 1, col_b);
                surf.fill_rect(mx, y0 + row, rx - mx, 1, col_a);
            }
        }
    }
}

fn draw_toggle(
    surf: &mut ShmSurface,
    rect: Rect,
    scale: f32,
    state: (bool, bool, bool),
    pal: &Palette,
) {
    let Rect { x, y, w, h } = rect;
    let (checked, enabled, hover) = state;
    let r = h as f32 * 0.5;
    let knob_r = (h as f32 - 6.0 * scale) * 0.5;
    if checked {
        let fill = if hover && enabled {
            pal.primary_hover
        } else if enabled {
            pal.accent
        } else {
            pal.check_fill_dis
        };
        fill_rounded_rect(surf, x, y, w, h, r, fill);
        let kx = x as f32 + w as f32 - 3.0 * scale - knob_r;
        let ky = y as f32 + h as f32 * 0.5;
        let knob_col = if enabled { pal.toggle_knob } else { pal.check_tick_dis };
        fill_circle(surf, kx, ky, knob_r, knob_col);
    } else {
        let border = if hover && enabled {
            pal.check_off_hover
        } else if enabled {
            pal.check_off
        } else {
            pal.check_disabled
        };
        stroke_rounded_rect(surf, Rect::new(x, y, w, h), r, (1.5 * scale).max(1.0), border);
        let kx = x as f32 + 3.5 * scale + knob_r;
        let ky = y as f32 + h as f32 * 0.5;
        let knob_col = if hover && enabled {
            pal.check_off_hover
        } else if enabled {
            pal.toggle_off_knob
        } else {
            pal.check_disabled
        };
        fill_circle(surf, kx, ky, knob_r, knob_col);
    }
}

fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    label: &str,
    scale: f32,
    flags: (bool, bool, bool, bool),
    pal: &Palette,
) {
    let (primary, enabled, hover, down) = flags;
    let bg = if primary && enabled {
        if down {
            pal.primary_down
        } else if hover {
            pal.primary_hover
        } else {
            pal.accent
        }
    } else if down && enabled {
        pal.button_down
    } else if hover && enabled {
        pal.button_hover
    } else {
        pal.button
    };
    let border = if !enabled {
        pal.button_border_dis
    } else if primary {
        if hover {
            pal.primary_border_hover
        } else {
            pal.accent
        }
    } else if hover {
        pal.button_border_hover
    } else {
        pal.button_border
    };
    let fg = if !enabled {
        pal.button_text_dis
    } else if primary {
        pal.primary_text
    } else {
        pal.text
    };
    let bw = (scale.round() as i32).max(1);
    surf.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
    surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, bw, border);

    let max_tw = (rect.w - bw * 4).max(1);
    let raw_tw = text.measure_width(label, FONT_BASE, scale, FontRole::UiRegular);
    let (drawn_lbl, tw) = if raw_tw > max_tw {
        let el = text.elide_right(label, max_tw, FONT_BASE, scale, FontRole::UiRegular);
        let ew = text.measure_width(&el, FONT_BASE, scale, FontRole::UiRegular);
        (std::borrow::Cow::Owned(el), ew)
    } else {
        (std::borrow::Cow::Borrowed(label), raw_tw)
    };
    let (asc, desc, _) = text.line_metrics(FONT_BASE, scale, FontRole::UiRegular);
    let tx = rect.x + ((rect.w - tw) / 2).max(bw * 2);
    let ty = rect.y + (rect.h + asc - desc) / 2;
    surf.draw_text(
        text,
        tx,
        ty,
        rect.x + rect.w - bw * 2,
        &drawn_lbl,
        FONT_BASE,
        scale,
        FontRole::UiRegular,
        fg,
    );
}

fn draw_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    label: &str,
    scale: f32,
    flags: (bool, bool, bool, bool, bool),
    pal: &Palette,
) {
    let (checked, enabled, hover, down, recommended) = flags;
    let (bg, border, fg) = if checked && enabled {
        let bg = if down {
            pal.primary_down
        } else if hover {
            pal.primary_hover
        } else {
            pal.accent
        };
        (bg, bg, pal.primary_text)
    } else {
        let bg = if down && enabled {
            pal.button_down
        } else if hover && enabled {
            pal.pill_hover
        } else {
            pal.pill_bg
        };
        let border = if hover && enabled {
            pal.button_border_hover
        } else {
            pal.pill_border
        };
        let fg = if enabled { pal.text } else { pal.button_text_dis };
        (bg, border, fg)
    };
    let rad = 11.5 * scale;
    fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, bg);
    if !(checked && enabled) {
        stroke_rounded_rect(surf, rect, rad, (1.0 * scale).max(1.0), border);
    }

    let mut txt_w_avail = rect.w;
    if recommended {
        let dot_col = if checked && enabled { pal.primary_text } else { pal.green };
        let dot_x = rect.x as f32 + rect.w as f32 - 9.0 * scale;
        let dot_y = rect.y as f32 + rect.h as f32 * 0.5 + 0.5;
        fill_circle(surf, dot_x, dot_y, 2.5 * scale, dot_col);
        txt_w_avail -= (8.0 * scale).round() as i32;
    }
    let pad_el = (txt_w_avail - (6.0 * scale).round() as i32).max(4);
    let el = text.elide_right(label, pad_el, FONT_BASE, scale, FontRole::UiRegular);
    let tw = text.measure_width(&el, FONT_BASE, scale, FontRole::UiRegular);
    let (asc, desc, _) = text.line_metrics(FONT_BASE, scale, FontRole::UiRegular);
    let tx = rect.x + (txt_w_avail - tw) / 2;
    let ty = rect.y + (rect.h + asc - desc) / 2;
    surf.draw_text(
        text,
        tx.max(rect.x + 2),
        ty,
        rect.x + txt_w_avail,
        &el,
        FONT_BASE,
        scale,
        FontRole::UiRegular,
        fg,
    );
}

fn wrap_text(text: &mut TextEngine, s: &str, max_w: i32, font_px: f32, scale: f32, role: FontRole) -> Vec<String> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for para in s.split('\n') {
        if para.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text.measure_width(&cand, font_px, scale, role) <= max_w {
                cur = cand;
                continue;
            }
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            if text.measure_width(word, font_px, scale, role) <= max_w {
                cur = word.to_string();
            } else {
                // Single long token (e.g. file path): break cleanly by char
                let mut chunk = String::new();
                for ch in word.chars() {
                    let next = format!("{chunk}{ch}");
                    if !chunk.is_empty() && text.measure_width(&next, font_px, scale, role) > max_w {
                        lines.push(chunk);
                        chunk = ch.to_string();
                    } else {
                        chunk = next;
                    }
                }
                cur = chunk;
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    lines
}

// ---------------------------------------------------------------------------
// Rect & Hit targets
// ---------------------------------------------------------------------------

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

    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HitId {
    Profile(String),
    UndoProfile,
    BannerDismiss,
    SearchBox,
    SearchClear,
    Filter(String),
    SortBox,
    Splitter,
    ListScrollbar,
    DetailsScrollbar,
    GroupHead(String),
    RowToggle(String),
    Row(String),
    ActionStart,
    ActionStop,
    ActionRestart,
    OpenFile(String),
    RestoreDefaults,
    History,
    Discard,
    Save,
    SaveApply,
    Close,
}

#[derive(Debug, Clone)]
enum LayoutRow {
    Head { y: i32, h: i32, group: String },
    FlatHead { y: i32, h: i32, label: String },
    Item { y: i32, h: i32, id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilterMode {
    All,
    Enabled,
    Running,
    Heaviest,
}

impl FilterMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Enabled => "enabled",
            Self::Running => "running",
            Self::Heaviest => "heaviest",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortMode {
    Category,
    Ram,
    Name,
}

impl SortMode {
    fn label(self) -> &'static str {
        match self {
            Self::Category => crate::i18n::tr("Sort: Category"),
            Self::Ram => crate::i18n::tr("Sort: RAM ↓"),
            Self::Name => crate::i18n::tr("Sort: Name"),
        }
    }
}

// ---------------------------------------------------------------------------
// Modal rich confirmation / history dialog (scrollable, matching app.Confirm)
// ---------------------------------------------------------------------------

struct ModalLine {
    text: String,
    color: Rgb,
    bold: bool,
}

struct ModalHost<'a> {
    conn: &'a RustConnection,
    screen_num: usize,
    win: Window,
    text: &'a mut TextEngine,
    scale: f32,
    light: bool,
}

fn show_rich_confirm(
    host: ModalHost<'_>,
    title: &str,
    lines: &[ModalLine],
    buttons: &[&str],
    default_idx: usize,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<usize> {
    let ModalHost {
        conn,
        screen_num,
        win: parent_win,
        text,
        scale,
        light,
    } = host;
    let pal = Palette::for_mode(light);
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let screen = &conn.setup().roots[screen_num];
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;

    let pad_x = s(20);
    let pad_y = s(18);
    let mut btn_total_w = 0i32;
    for (i, label) in buttons.iter().enumerate() {
        let tw = text.measure_width(label, FONT_BASE, scale, FontRole::UiRegular);
        let bw = (tw + s(30)).max(s(80));
        btn_total_w += bw + if i > 0 { s(8) } else { 0 };
    }
    let body_w = s(500)
        .max(btn_total_w)
        .min(scr_w - pad_x * 2 - s(40))
        .max(s(280));
    let (_, _, base_lh) = text.line_metrics(FONT_BASE, scale, FontRole::UiRegular);
    let line_step = (base_lh + s(3)).max(s(16));

    // Pre-wrap lines
    let mut wrapped: Vec<(String, Rgb, bool, i32)> = Vec::new();
    let mut prev_bold = false;
    let mut content_h = 0i32;
    for ml in lines {
        if ml.text.is_empty() {
            continue;
        }
        if ml.bold && (prev_bold || !wrapped.is_empty()) {
            content_h += s(10);
        }
        prev_bold = ml.bold;
        let role = if ml.bold { FontRole::UiBold } else { FontRole::UiRegular };
        let wlines = wrap_text(text, &ml.text, body_w, FONT_BASE, scale, role);
        for wl in wlines {
            wrapped.push((wl, ml.color, ml.bold, content_h));
            content_h += line_step;
        }
    }
    content_h = content_h.max(line_step);

    let max_body_h = (scr_h - s(170)).max(s(160));
    let need_scroll = content_h > max_body_h;
    let view_h = content_h.min(max_body_h);
    let sb_w = if need_scroll { s(SCROLL_W) + s(4) } else { 0 };
    let btn_h = s(26);
    let win_w = (body_w + sb_w + pad_x * 2)
        .max(btn_total_w + pad_x * 2)
        .min(scr_w - s(24));
    let win_h = (pad_y + view_h + s(16) + btn_h + s(16)).min(scr_h - s(24));

    let (px, py, pw, ph) = window_geom::query_outer_geometry(conn, screen.root, parent_win)
        .unwrap_or((0, 0, scr_w as u32, scr_h as u32));
    let wx = (px + (pw as i32 - win_w) / 2).clamp(0, (scr_w - win_w).max(0));
    let wy = (py + (ph as i32 - win_h) / 2).clamp(0, (scr_h - win_h).max(0));

    let Ok(modal) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        wx,
        wy,
        win_w as u32,
        win_h as u32,
        win_w as u32,
        win_h as u32,
        Some((win_w as u32, win_h as u32)),
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::STRUCTURE_NOTIFY,
    ) else {
        return None;
    };
    window_geom::set_window_title(conn, modal.window, title);
    window_geom::set_wm_class(conn, modal.window, "nfua-startup", "nfua-startup");
    // Transient for parent
    let _ = conn.change_property(
        xproto::PropMode::REPLACE,
        modal.window,
        xproto::AtomEnum::WM_TRANSIENT_FOR,
        xproto::AtomEnum::WINDOW,
        32,
        1,
        &parent_win.to_ne_bytes(),
    );

    let Ok(gc) = conn.generate_id() else {
        let _ = conn.destroy_window(modal.window);
        return None;
    };
    let _ = conn.create_gc(gc, modal.window, &CreateGCAux::new());
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, win_w as u32, win_h as u32);

    let keys = PhysicalKeys::from_connection(conn);
    let mut scroll_y = 0i32;
    let max_scroll = (content_h - view_h).max(0);
    let mut sb_drag: Option<(nfua_common_rs::scrollbar::VScrollbar, i32)> = None;
    let mut hover_btn: Option<usize> = None;
    let mut down_btn: Option<usize> = None;

    // Button rects (right-aligned)
    let mut btn_rects: Vec<Rect> = Vec::new();
    let mut bx = win_w - pad_x;
    let by = win_h - s(16) - btn_h;
    for label in buttons.iter().rev() {
        let tw = text.measure_width(label, FONT_BASE, scale, FontRole::UiRegular);
        let bw = (tw + s(30)).max(s(80));
        bx -= bw;
        btn_rects.push(Rect::new(bx, by, bw, btn_h));
        bx -= s(8);
    }
    btn_rects.reverse();

    let paint = |surf: &mut ShmSurface,
                 text: &mut TextEngine,
                 scroll_y: i32,
                 hover_btn: Option<usize>,
                 down_btn: Option<usize>| {
        surf.clear(pal.dialog);
        let (asc, _, _) = text.line_metrics(FONT_BASE, scale, FontRole::UiRegular);
        let view_top = pad_y;
        let view_bot = pad_y + view_h;
        for (line_txt, col, bold, ly) in &wrapped {
            let draw_y = view_top + *ly - scroll_y;
            if draw_y + line_step < view_top || draw_y > view_bot {
                continue;
            }
            let role = if *bold { FontRole::UiBold } else { FontRole::UiRegular };
            surf.draw_text(
                text,
                pad_x,
                draw_y + asc,
                pad_x + body_w,
                line_txt,
                FONT_BASE,
                scale,
                role,
                *col,
            );
        }
        // Clip top/bottom bleed margins
        surf.fill_rect(0, 0, win_w, view_top, pal.dialog);
        surf.fill_rect(0, view_bot, win_w, win_h - view_bot, pal.dialog);

        if need_scroll {
            if let Some(sb) = modal_scrollbar_geom(pad_x, body_w, view_top, view_h, content_h, scroll_y, scale) {
                surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
                surf.fill_rect(sb.track_x + s(1), sb.thumb_y, (sb.track_w - s(2)).max(2), sb.thumb_h, pal.scroll_handle);
            }
        }

        for (i, (&label, &rc)) in buttons.iter().zip(btn_rects.iter()).enumerate() {
            draw_button(
                surf,
                text,
                rc,
                label,
                scale,
                (i == default_idx, true, hover_btn == Some(i), down_btn == Some(i)),
                &pal,
            );
        }
        let _ = surf.present(conn, modal.window, gc, modal.depth);
    };

    paint(&mut surf, text, scroll_y, hover_btn, down_btn);
    let _ = conn.map_window(modal.window);
    let _ = conn.flush();
    paint(&mut surf, text, scroll_y, hover_btn, down_btn);

    let mut result = None;
    loop {
        match conn.wait_for_event() {
            Ok(Event::Expose(ev)) => {
                if ev.window == modal.window {
                    paint(&mut surf, text, scroll_y, hover_btn, down_btn);
                } else if ev.window == parent_win {
                    on_parent_expose();
                }
            }
            Ok(Event::ClientMessage(cm)) => {
                if cm.window == modal.window
                    && cm.type_ == modal.wm_protocols
                    && cm.data.as_data32()[0] == modal.wm_delete_window
                {
                    break;
                }
            }
            Ok(Event::MotionNotify(ev)) if ev.event == modal.window => {
                if let Some((sb, grab)) = sb_drag {
                    let ns = sb.drag_scroll(ev.event_y as i32, grab).clamp(0, max_scroll);
                    if ns != scroll_y {
                        scroll_y = ns;
                        paint(&mut surf, text, scroll_y, hover_btn, down_btn);
                    }
                    continue;
                }
                let nb = btn_rects
                    .iter()
                    .position(|r| r.contains(ev.event_x as i32, ev.event_y as i32));
                if nb != hover_btn {
                    hover_btn = nb;
                    paint(&mut surf, text, scroll_y, hover_btn, down_btn);
                }
            }
            Ok(Event::ButtonPress(ev)) if ev.event == modal.window => {
                if let Some(dir) = WheelCoalescer::dir_from_button(ev.detail) {
                    if need_scroll {
                        let step = line_step;
                        if dir > 0 {
                            scroll_y = (scroll_y - step).max(0);
                        } else {
                            scroll_y = (scroll_y + step).min(max_scroll);
                        }
                        paint(&mut surf, text, scroll_y, hover_btn, down_btn);
                    }
                } else if ev.detail == 1 {
                    let (mx, my) = (ev.event_x as i32, ev.event_y as i32);
                    if need_scroll {
                        if let Some((sb, (grab, jumped))) =
                            modal_scrollbar_geom(pad_x, body_w, pad_y, view_h, content_h, scroll_y, scale)
                                .and_then(|sb| sb.on_press(mx, my).map(|r| (sb, r)))
                        {
                            sb_drag = Some((sb, grab));
                            down_btn = None;
                            if let Some(ns) = jumped {
                                scroll_y = ns.clamp(0, max_scroll);
                            }
                            paint(&mut surf, text, scroll_y, hover_btn, down_btn);
                            continue;
                        }
                    }
                    let nb = btn_rects
                        .iter()
                        .position(|r| r.contains(mx, my));
                    if nb != down_btn {
                        down_btn = nb;
                        paint(&mut surf, text, scroll_y, hover_btn, down_btn);
                    }
                }
            }
            Ok(Event::ButtonRelease(ev)) if ev.event == modal.window && ev.detail == 1 => {
                if sb_drag.take().is_some() {
                    paint(&mut surf, text, scroll_y, hover_btn, down_btn);
                    continue;
                }
                let nb = btn_rects
                    .iter()
                    .position(|r| r.contains(ev.event_x as i32, ev.event_y as i32));
                if down_btn.is_some() && nb == down_btn {
                    result = nb;
                    break;
                }
                down_btn = None;
                paint(&mut surf, text, scroll_y, hover_btn, down_btn);
            }
            Ok(Event::KeyPress(ev)) if ev.event == modal.window => {
                let sym = keys.group0_keysym(ev.detail);
                if sym == XK_ESCAPE {
                    break;
                } else if sym == XK_RETURN || sym == XK_SPACE {
                    result = Some(default_idx);
                    break;
                } else if (sym == XK_DOWN || sym == XK_PAGE_DOWN) && need_scroll {
                    let step = if sym == XK_PAGE_DOWN { view_h / 2 } else { line_step * 2 };
                    scroll_y = (scroll_y + step).min(max_scroll);
                    paint(&mut surf, text, scroll_y, hover_btn, down_btn);
                } else if (sym == XK_UP || sym == XK_PAGE_UP) && need_scroll {
                    let step = if sym == XK_PAGE_UP { view_h / 2 } else { line_step * 2 };
                    scroll_y = (scroll_y - step).max(0);
                    paint(&mut surf, text, scroll_y, hover_btn, down_btn);
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(modal.window);
    let _ = conn.flush();
    on_parent_expose();
    result
}

// ---------------------------------------------------------------------------
// Main UI Application State
// ---------------------------------------------------------------------------

struct AppState {
    eng: Engine,
    status: BTreeMap<String, ItemStatus>,
    disk: BTreeMap<String, bool>,
    ui_state: BTreeMap<String, bool>,
    prof_status: ProfileStatus,
    search_query: String,
    search_focused: bool,
    filter_mode: FilterMode,
    sort_mode: SortMode,
    collapsed: HashSet<String>,
    visible_items: Vec<CatalogItem>,
    layout_rows: Vec<LayoutRow>,
    list_content_h: i32,
    list_scroll_y: i32,
    details_content_h: i32,
    details_scroll_y: i32,
    selected_id: Option<String>,
    split_ratio: f32,
    dragging_split: bool,
    dragging_list_sb: bool,
    dragging_det_sb: bool,
    sb_drag_offset: i32,
    hover: Option<HitId>,
    down: Option<HitId>,
    window_focused: bool,
    banner_text: Option<String>,
    status_msg: String,
    last_click_id: Option<String>,
    last_click_at: Instant,
    hits: Vec<(Rect, HitId)>,
    sort_rect: Rect,
    list_view_rect: Rect,
    list_sb_rect: Rect,
    details_view_rect: Rect,
    details_sb_rect: Rect,
}

impl AppState {
    fn new(mut eng: Engine) -> Self {
        eng.interactive = true;
        let status = eng.status();
        let disk: BTreeMap<String, bool> = eng
            .items
            .iter()
            .map(|it| (it.id.clone(), status.get(&it.id).map(|s| s.on_disk).unwrap_or(false)))
            .collect();
        let ui_state = disk.clone();
        let prof_status = profiles::status(&mut eng, None);
        let banner_text = Self::compute_banner(&eng);
        let status_msg = Self::compute_initial_msg(&eng);

        let mut app = Self {
            eng,
            status,
            disk,
            ui_state,
            prof_status,
            search_query: String::new(),
            search_focused: false,
            filter_mode: FilterMode::All,
            sort_mode: SortMode::Category,
            collapsed: HashSet::new(),
            visible_items: Vec::new(),
            layout_rows: Vec::new(),
            list_content_h: 0,
            list_scroll_y: 0,
            details_content_h: 0,
            details_scroll_y: 0,
            selected_id: None,
            split_ratio: 650.0 / 1080.0,
            dragging_split: false,
            dragging_list_sb: false,
            dragging_det_sb: false,
            sb_drag_offset: 0,
            hover: None,
            down: None,
            window_focused: true,
            banner_text,
            status_msg,
            last_click_id: None,
            last_click_at: Instant::now() - Duration::from_secs(10),
            hits: Vec::new(),
            sort_rect: Rect::default(),
            list_view_rect: Rect::default(),
            list_sb_rect: Rect::default(),
            details_view_rect: Rect::default(),
            details_sb_rect: Rect::default(),
        };
        app.relayout_list();
        app
    }

    fn compute_banner(eng: &Engine) -> Option<String> {
        let lc = eng.cfg.get("last_check")?;
        let fixed = lc.get("fixed").and_then(|v| v.as_array())?;
        if fixed.is_empty() {
            return None;
        }
        let lc_time = lc.get("time").and_then(|v| v.as_str()).unwrap_or("");
        let seen = eng.cfg.get("seen_check").and_then(|v| v.as_str()).unwrap_or("");
        if seen == lc_time {
            return None;
        }
        let prefix_time = &lc_time[..lc_time.len().min(16)];
        let mut names = Vec::new();
        if let Some(evs) = eng.cfg.get("events").and_then(|v| v.as_array()) {
            for ev in evs {
                let txt = ev.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let tm = ev.get("time").and_then(|v| v.as_str()).unwrap_or("");
                if txt.starts_with("Login check") && tm >= prefix_time {
                    if let Some((_, rest)) = txt.split_once(": ") {
                        if let Some((who, _)) = rest.split_once(" was switched") {
                            names.push(who.to_string());
                        }
                    }
                }
            }
        }
        Some(crate::i18n::format_banner_names(&names))
    }

    fn compute_initial_msg(eng: &Engine) -> String {
        if let Some(lc) = eng.cfg.get("last_check") {
            let tm = lc.get("time").and_then(|v| v.as_str()).unwrap_or("");
            let short = if tm.len() >= 16 { &tm[5..16] } else { tm };
            let n = lc
                .get("fixed")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            crate::i18n::format_initial_check_msg(short, n)
        } else {
            crate::i18n::tr("Changes apply at the next login. “Save & Apply” also stops/starts them.")
                .into()
        }
    }

    fn pending(&self) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        for it in &self.eng.items {
            let u = self.ui_state.get(&it.id).copied().unwrap_or(false);
            let d = self.disk.get(&it.id).copied().unwrap_or(false);
            if u != d {
                out.push((it.id.clone(), u));
            }
        }
        out
    }

    fn item_pss(&self, iid: &str) -> u64 {
        self.status.get(iid).map(|s| s.total_pss()).unwrap_or(0)
    }

    fn group_pss(&self, group_name: &str) -> u64 {
        self.eng
            .items
            .iter()
            .filter(|it| it.group == group_name)
            .map(|it| self.item_pss(&it.id))
            .sum()
    }

    fn matches_filter(&self, it: &CatalogItem) -> bool {
        let st = self.status.get(&it.id);
        match self.filter_mode {
            FilterMode::All => {}
            FilterMode::Enabled => {
                if !self.ui_state.get(&it.id).copied().unwrap_or(false) {
                    return false;
                }
            }
            FilterMode::Running => {
                let running = st
                    .map(|s| !s.pids.is_empty() || s.active.as_deref() == Some("active"))
                    .unwrap_or(false);
                if !running {
                    return false;
                }
            }
            FilterMode::Heaviest => {
                if self.item_pss(&it.id) == 0 {
                    return false;
                }
            }
        }
        let q = self.search_query.trim();
        if !q.is_empty() {
            let fname = it
                .file
                .as_deref()
                .and_then(|f| Path::new(f).file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let hay = format!(
                "{} {} {} {} {} {} {} {} {} {} {}",
                it.name,
                it.id,
                it.desc,
                it.group,
                it.owner,
                crate::i18n::item_name(it),
                crate::i18n::item_desc(it),
                crate::i18n::group_tr(&it.group),
                crate::i18n::owner_tr(&it.owner),
                it.unit.as_deref().unwrap_or(""),
                fname
            );
            if !search_matches(&hay, q) {
                return false;
            }
        }
        true
    }

    fn relayout_list(&mut self) {
        let filtered: Vec<CatalogItem> = self
            .eng
            .items
            .iter()
            .filter(|it| self.matches_filter(it))
            .cloned()
            .collect();
        self.visible_items = filtered;

        let mut rows = Vec::new();
        let mut y = 4i32;
        let eff_sort = if self.filter_mode == FilterMode::Heaviest && self.sort_mode == SortMode::Category {
            SortMode::Ram
        } else {
            self.sort_mode
        };

        match eff_sort {
            SortMode::Category => {
                let auto_expand = !self.search_query.trim().is_empty() || self.filter_mode != FilterMode::All;
                for g in catalog::groups_for(&self.visible_items) {
                    let its: Vec<&CatalogItem> = self
                        .visible_items
                        .iter()
                        .filter(|it| it.group == g)
                        .collect();
                    if its.is_empty() {
                        continue;
                    }
                    rows.push(LayoutRow::Head {
                        y,
                        h: HEAD_H,
                        group: g.clone(),
                    });
                    y += HEAD_H;
                    if auto_expand || !self.collapsed.contains(&g) {
                        for it in its {
                            rows.push(LayoutRow::Item {
                                y,
                                h: ROW_H,
                                id: it.id.clone(),
                            });
                            y += ROW_H;
                        }
                    }
                }
            }
            SortMode::Ram => {
                let mut ordered = self.visible_items.clone();
                ordered.sort_by(|a, b| {
                    let pa = self.item_pss(&a.id);
                    let pb = self.item_pss(&b.id);
                    let ca = self
                        .status
                        .get(&a.id)
                        .and_then(|s| s.cost.as_ref())
                        .and_then(|c| c.mem)
                        .unwrap_or(0);
                    let cb = self
                        .status
                        .get(&b.id)
                        .and_then(|s| s.cost.as_ref())
                        .and_then(|c| c.mem)
                        .unwrap_or(0);
                    pb.cmp(&pa)
                        .then_with(|| cb.cmp(&ca))
                        .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
                });
                if !ordered.is_empty() {
                    rows.push(LayoutRow::FlatHead {
                        y,
                        h: HEAD_H,
                        label: crate::i18n::format_flat_head(true, ordered.len()),
                    });
                    y += HEAD_H;
                    for it in ordered {
                        rows.push(LayoutRow::Item {
                            y,
                            h: ROW_H,
                            id: it.id,
                        });
                        y += ROW_H;
                    }
                }
            }
            SortMode::Name => {
                let mut ordered = self.visible_items.clone();
                ordered.sort_by_key(|a| a.name.to_ascii_lowercase());
                if !ordered.is_empty() {
                    rows.push(LayoutRow::FlatHead {
                        y,
                        h: HEAD_H,
                        label: crate::i18n::format_flat_head(false, ordered.len()),
                    });
                    y += HEAD_H;
                    for it in ordered {
                        rows.push(LayoutRow::Item {
                            y,
                            h: ROW_H,
                            id: it.id,
                        });
                        y += ROW_H;
                    }
                }
            }
        }
        self.list_content_h = (y + 8).max(160);
        self.layout_rows = rows;

        let row_ids: Vec<String> = self
            .layout_rows
            .iter()
            .filter_map(|r| match r {
                LayoutRow::Item { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        if !row_ids.is_empty()
            && self
                .selected_id
                .as_ref()
                .map(|sel| !row_ids.contains(sel))
                .unwrap_or(true)
        {
            self.selected_id = Some(row_ids[0].clone());
            self.details_scroll_y = 0;
        }
    }

    fn refresh(&mut self) {
        self.eng.clear_units_cache();
        self.eng.refresh_units();
        self.status = self.eng.status();
        self.disk = self
            .eng
            .items
            .iter()
            .map(|it| (it.id.clone(), self.status.get(&it.id).map(|s| s.on_disk).unwrap_or(false)))
            .collect();
        for (k, &v) in &self.disk {
            self.ui_state.entry(k.clone()).or_insert(v);
        }
        self.prof_status = profiles::status(&mut self.eng, None);
        self.relayout_list();
    }

    fn sync_after_apply(&mut self, rep: &[(String, String)]) {
        self.eng.clear_units_cache();
        self.eng.refresh_units();
        self.status = self.eng.status();
        self.disk = self
            .eng
            .items
            .iter()
            .map(|it| (it.id.clone(), self.status.get(&it.id).map(|s| s.on_disk).unwrap_or(false)))
            .collect();
        self.ui_state = self.disk.clone();
        self.prof_status = profiles::status(&mut self.eng, None);
        self.relayout_list();
        let failed = rep.iter().filter(|(_, m)| m.starts_with("failed")).count();
        let saved = rep.len().saturating_sub(failed);
        let bk = self
            .eng
            .p
            .backups
            .to_string_lossy()
            .replace(&*self.eng.p.home.to_string_lossy(), "~");
        self.status_msg = crate::i18n::format_saved_msg(saved, failed, &bk);
    }

    fn summary_text(&self) -> String {
        let on = self
            .eng
            .items
            .iter()
            .filter(|it| {
                self.ui_state.get(&it.id).copied().unwrap_or(false)
                    && self.status.get(&it.id).map(|s| s.installed).unwrap_or(true)
            })
            .count();
        let n = self
            .eng
            .items
            .iter()
            .filter(|it| self.status.get(&it.id).map(|s| s.installed).unwrap_or(true))
            .count();
        let running: Vec<_> = self.status.values().flat_map(|s| s.pids.iter()).collect();
        let pss: u64 = running.iter().map(|p| p.pss.or(p.rss).unwrap_or(0)).sum();
        let src = if running.is_empty() || running.iter().any(|p| p.mem_source == "PSS") {
            "PSS"
        } else {
            "RSS"
        };
        crate::i18n::format_summary(on, n, running.len(), pss, src)
    }

    fn profile_status_text(&self) -> String {
        let st = &self.prof_status;
        let mut bits = Vec::new();
        if st.current == "custom" {
            bits.push(crate::i18n::tr("Custom").to_string());
        }
        let rec_lbl = crate::i18n::profile_pill_tr(st.recommended, profiles::pill_label(st.recommended));
        bits.push(crate::i18n::tr("Recommended: {0}").replace("{0}", &rec_lbl));
        if let Some(ref od) = st.outdated {
            let od_lbl = crate::i18n::profile_pill_tr(&od.profile, profiles::pill_label(&od.profile));
            bits.push(crate::i18n::tr("Outdated: click {0} to update").replace("{0}", &od_lbl));
        }
        if let Some(ref u) = st.undo {
            let u_lbl = crate::i18n::profile_pill_tr(&u.to, profiles::pill_label(&u.to));
            bits.push(crate::i18n::tr("Undo → {0}").replace("{0}", &u_lbl));
        }
        bits.join("  ·  ")
    }

    fn change_lines(&self, changes: &[(String, bool)], live: bool, pal: &Palette) -> Vec<ModalLine> {
        let mut out = Vec::new();
        for (iid, on) in changes {
            let Ok(it) = self.eng.item(iid) else {
                continue;
            };
            let verb = if *on {
                crate::i18n::tr("Start at login")
            } else {
                crate::i18n::tr("Don't start at login")
            };
            out.push(ModalLine {
                text: format!("{verb}: {}", crate::i18n::item_name(it)),
                color: pal.text,
                bold: true,
            });
            if !on && it.kind != ItemKind::KeptOff && !it.off_means.is_empty() {
                out.push(ModalLine {
                    text: crate::i18n::item_off_means(it).into_owned(),
                    color: pal.dim,
                    bold: false,
                });
            }
            if !on {
                if let Some(w) = crate::i18n::item_warn(it) {
                    out.push(ModalLine {
                        text: format!("⚠ {w}"),
                        color: pal.amber,
                        bold: false,
                    });
                }
            }
            if *on {
                if let Some(w) = crate::i18n::item_warn_on(it) {
                    out.push(ModalLine {
                        text: format!("⚠ {w}"),
                        color: pal.amber,
                        bold: false,
                    });
                }
            }
            if live && !on && it.closes_windows {
                out.push(ModalLine {
                    text: crate::i18n::tr("Stopping it now closes its open windows.").into(),
                    color: pal.amber,
                    bold: false,
                });
            }
        }
        out
    }

    fn ensure_selected_visible(&mut self, scale: f32) {
        let Some(ref sel) = self.selected_id else {
            return;
        };
        let view_h = ((self.list_view_rect.h as f32) / scale).round() as i32;
        if view_h <= 0 {
            return;
        }
        for r in &self.layout_rows {
            if let LayoutRow::Item { y, h, id } = r {
                if id == sel {
                    if *y < self.list_scroll_y {
                        self.list_scroll_y = *y;
                    } else if *y + *h > self.list_scroll_y + view_h {
                        self.list_scroll_y = (*y + *h - view_h).max(0);
                    }
                    break;
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Full-frame atomic render into ShmSurface
    // -----------------------------------------------------------------------

    fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        app_icon: Option<&IconPixmap>,
        scale: f32,
        pal: &Palette,
    ) {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let sf = |v: f32| (v * scale).round() as i32;
        let px1 = (scale.round() as i32).max(1);

        self.hits.clear();
        surf.clear(pal.bg);

        let mut top_y = 0i32;

        // ---- 1. Header (64px)
        let hdr_h = s(HEADER_H);
        surf.fill_rect(0, top_y, w, hdr_h, pal.title);
        let icon_sz = s(36);
        let icon_x = s(16);
        let icon_y = top_y + s(14);
        if let Some(ic) = app_icon {
            surf.blit_icon(icon_x, icon_y, ic);
        } else {
            surf.draw_nfua_logo_3x3(icon_x, icon_y, icon_sz);
        }
        let (t_asc, t_desc, _) = text.line_metrics(FONT_TITLE, scale, FontRole::UiRegular);
        let title_ty = top_y + s(8) + (s(28) + t_asc - t_desc) / 2;
        surf.draw_text(
            text,
            s(62),
            title_ty,
            w - s(18),
            crate::i18n::tr("NFUA Startup"),
            FONT_TITLE,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        let (b_asc, b_desc, _) = text.line_metrics(FONT_BASE, scale, FontRole::UiRegular);
        let sub_ty = top_y + s(36) + (s(20) + b_asc - b_desc) / 2;
        let summary = self.summary_text();
        surf.draw_text(
            text,
            s(63),
            sub_ty,
            w - s(18),
            &summary,
            FONT_BASE,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        top_y += hdr_h;

        // ---- 2. Optional login-check Banner
        if let Some(ref btxt) = self.banner_text.clone() {
            let bh = s(BANNER_H);
            surf.fill_rect(0, top_y, w, bh, pal.banner);
            // Info circle icon on left
            fill_circle(
                surf,
                s(24) as f32,
                (top_y + bh / 2) as f32,
                7.0 * scale,
                pal.amber,
            );
            let iw = text.measure_width("i", FONT_SMALL, scale, FontRole::UiBold);
            let (ia, id, _) = text.line_metrics(FONT_SMALL, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                s(24) - iw / 2,
                top_y + (bh + ia - id) / 2,
                s(38),
                "i",
                FONT_SMALL,
                scale,
                FontRole::UiBold,
                pal.banner,
            );
            let dismiss_lbl = crate::i18n::tr("Dismiss");
            let dis_w = (text.measure_width(dismiss_lbl, FONT_BASE, scale, FontRole::UiRegular) + s(24))
                .max(s(76));
            let dis_rect = Rect::new(w - s(12) - dis_w, top_y + (bh - s(24)) / 2, dis_w, s(24));
            draw_button(
                surf,
                text,
                dis_rect,
                dismiss_lbl,
                scale,
                (false, true, self.hover == Some(HitId::BannerDismiss), self.down == Some(HitId::BannerDismiss)),
                pal,
            );
            self.hits.push((dis_rect, HitId::BannerDismiss));

            let avail = dis_rect.x - s(54);
            let elided = text.elide_right(btxt, avail.max(40), FONT_BASE, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                s(46),
                top_y + (bh + b_asc - b_desc) / 2,
                dis_rect.x - s(8),
                &elided,
                FONT_BASE,
                scale,
                FontRole::UiRegular,
                pal.banner_text,
            );
            top_y += bh;
        }

        // ---- 3. ProfileBar (36px)
        let pbar_h = s(PBAR_H);
        surf.fill_rect(0, top_y, w, pbar_h, pal.pane);
        surf.fill_rect(0, top_y + pbar_h - px1, w, px1, pal.line);

        let mut px = s(12);
        let p_mid_y = top_y + (pbar_h + b_asc - b_desc) / 2;
        let plbl_w = surf.draw_text(
            text,
            px,
            p_mid_y,
            w,
            crate::i18n::tr("Profile:"),
            FONT_BASE,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        px += plbl_w + s(8);

        let pill_h = s(24);
        let pill_y = top_y + (pbar_h - pill_h) / 2;
        for pdef in profiles::PROFILES {
            let rec = self.prof_status.recommended == pdef.id;
            let checked = self.prof_status.current == pdef.id;
            let extra = if rec { s(10) } else { 0 };
            let plbl = crate::i18n::profile_pill_tr(pdef.id, pdef.pill_label);
            let tw = text.measure_width(&plbl, FONT_BASE, scale, FontRole::UiRegular);
            let pw = (tw + s(20) + extra).max(s(38));
            let rc = Rect::new(px, pill_y, pw, pill_h);
            let hid = HitId::Profile(pdef.id.into());
            draw_pill(
                surf,
                text,
                rc,
                &plbl,
                scale,
                (checked, true, self.hover.as_ref() == Some(&hid), self.down.as_ref() == Some(&hid), rec),
                pal,
            );
            self.hits.push((rc, hid));
            px += pw + s(6);
        }

        let undo_en = self.prof_status.undo.is_some();
        let undo_lbl = crate::i18n::tr("Undo profile");
        let undo_tw = text.measure_width(undo_lbl, FONT_BASE, scale, FontRole::UiRegular);
        let undo_w = (undo_tw + s(22)).max(s(56));
        let undo_rc = Rect::new(w - s(12) - undo_w, pill_y, undo_w, pill_h);
        draw_button(
            surf,
            text,
            undo_rc,
            undo_lbl,
            scale,
            (false, undo_en, self.hover == Some(HitId::UndoProfile), self.down == Some(HitId::UndoProfile)),
            pal,
        );
        self.hits.push((undo_rc, HitId::UndoProfile));

        let pstatus = self.profile_status_text();
        let ps_avail = (undo_rc.x - px - s(12)).max(20);
        let ps_elided = text.elide_right(&pstatus, ps_avail, FONT_BASE, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            px + s(4),
            p_mid_y,
            undo_rc.x - s(8),
            &ps_elided,
            FONT_BASE,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        top_y += pbar_h;

        // ---- 4. Split geometry
        let foot_h = s(FOOTER_H);
        let main_h = (h - top_y - foot_h).max(s(120));
        let split_x = ((w as f32) * self.split_ratio)
            .round()
            .clamp(s(340) as f32, (w - s(280)).max(s(340)) as f32) as i32;
        let left_w = split_x;
        let right_x = split_x + px1;
        let right_w = (w - right_x).max(s(100));

        // ---- 4A. Left Pane: FilterBar (36px)
        let fbar_h = s(FBAR_H);
        surf.fill_rect(0, top_y, left_w, fbar_h, pal.pane);
        surf.fill_rect(0, top_y + fbar_h - px1, left_w, px1, pal.line);

        let f_pill_y = top_y + (fbar_h - pill_h) / 2;
        // Compute right-to-left widths for Sort box + Filter pills so search box takes remaining stretch
        let sort_lbl = self.sort_mode.label();
        let sort_tw = text.measure_width(sort_lbl, FONT_BASE, scale, FontRole::UiRegular);
        let filter_defs = [
            (FilterMode::All, crate::i18n::tr("All")),
            (FilterMode::Enabled, crate::i18n::tr("Enabled")),
            (FilterMode::Running, crate::i18n::tr("Running")),
            (FilterMode::Heaviest, crate::i18n::tr("Heaviest")),
        ];
        let search_x = s(10);
        let min_search = s(64).min((left_w - search_x) / 5).max(s(24));
        let max_right_budget = (left_w - s(10) - search_x - min_search).max(s(80));
        let full_sort_w = (sort_tw + s(28)).max(s(110));
        let full_pills_w: i32 = filter_defs
            .iter()
            .map(|(_, lbl)| (text.measure_width(lbl, FONT_BASE, scale, FontRole::UiRegular) + s(20)).max(s(38)) + s(6))
            .sum();
        let compact = full_sort_w + full_pills_w > max_right_budget;
        let pill_gap = if compact { s(4) } else { s(6) };
        let sort_w = if compact {
            (sort_tw + s(22)).clamp(s(76), (max_right_budget * 30 / 100).max(s(76)))
        } else {
            full_sort_w
        };
        let sort_x = left_w - s(10) - sort_w;
        let sort_rc = Rect::new(sort_x, f_pill_y, sort_w, pill_h);
        self.sort_rect = sort_rc;

        let pill_pad = if compact { s(10) } else { s(20) };
        let pill_min = if compact { s(28) } else { s(38) };
        let raw_pws: Vec<i32> = filter_defs
            .iter()
            .map(|(_, lbl)| (text.measure_width(lbl, FONT_BASE, scale, FontRole::UiRegular) + pill_pad).max(pill_min))
            .collect();
        let raw_pills_sum: i32 = raw_pws.iter().sum();
        let pills_budget = (max_right_budget - sort_w - pill_gap * 5).max(s(40));
        let pws: Vec<i32> = if compact && raw_pills_sum > pills_budget {
            raw_pws
                .iter()
                .map(|&w0| ((w0 as f32 * pills_budget as f32) / raw_pills_sum.max(1) as f32).floor().max(s(20) as f32) as i32)
                .collect()
        } else {
            raw_pws
        };
        let mut f_rects = Vec::new();
        let mut fx = sort_x - pill_gap;
        for ((fm, lbl), &pw) in filter_defs.iter().zip(pws.iter()).rev() {
            fx -= pw;
            f_rects.push((*fm, *lbl, Rect::new(fx, f_pill_y, pw, pill_h)));
            fx -= pill_gap;
        }
        f_rects.reverse();

        // Search box
        let search_w = (fx - search_x).max(0);
        let search_rc = Rect::new(search_x, f_pill_y, search_w, pill_h);
        fill_rounded_rect(surf, search_rc.x, search_rc.y, search_rc.w, search_rc.h, 4.0 * scale, pal.input_bg);
        let s_border = if self.search_focused { pal.accent } else { pal.input_border };
        stroke_rounded_rect(
            surf,
            search_rc,
            4.0 * scale,
            (1.0 * scale).max(1.0),
            s_border,
        );
        self.hits.push((search_rc, HitId::SearchBox));

        let search_text_right = if !self.search_query.is_empty() {
            let clr_sz = s(16);
            let clr_rc = Rect::new(
                search_rc.x + search_rc.w - s(6) - clr_sz,
                search_rc.y + (search_rc.h - clr_sz) / 2,
                clr_sz,
                clr_sz,
            );
            surf.draw_x_mark(clr_rc.x, clr_rc.y, clr_rc.w, clr_rc.h, s(4), px1, pal.dim);
            self.hits.push((clr_rc, HitId::SearchClear));
            clr_rc.x - s(4)
        } else {
            search_rc.x + search_rc.w - s(8)
        };

        let s_ty = search_rc.y + (search_rc.h + b_asc - b_desc) / 2;
        if self.search_query.is_empty() {
            let ph = crate::i18n::format_search_placeholder(self.eng.items.len());
            let ph_el = text.elide_right(
                &ph,
                (search_text_right - search_rc.x - s(8)).max(20),
                FONT_BASE,
                scale,
                FontRole::UiRegular,
            );
            surf.draw_text(
                text,
                search_rc.x + s(8),
                s_ty,
                search_text_right,
                &ph_el,
                FONT_BASE,
                scale,
                FontRole::UiRegular,
                pal.dim2,
            );
        } else {
            // Keep the caret end visible: a query wider than the box shows its tail.
            let avail = (search_text_right - search_rc.x - s(8) - s(2)).max(1);
            let shown = tail_that_fits(&self.search_query, |t| {
                text.measure_width(t, FONT_BASE, scale, FontRole::UiRegular) <= avail
            });
            let tw = surf.draw_text(
                text,
                search_rc.x + s(8),
                s_ty,
                search_text_right,
                shown,
                FONT_BASE,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            if self.search_focused {
                let cx = (search_rc.x + s(8) + tw + s(1)).min(search_text_right);
                surf.fill_rect(cx, search_rc.y + s(4), px1, search_rc.h - s(8), pal.text);
            }
        }
        if self.search_focused && self.search_query.is_empty() {
            surf.fill_rect(
                search_rc.x + s(8),
                search_rc.y + s(4),
                px1,
                search_rc.h - s(8),
                pal.text,
            );
        }

        // Filter pills
        for (fm, lbl, rc) in f_rects {
            let hid = HitId::Filter(fm.as_str().into());
            draw_pill(
                surf,
                text,
                rc,
                lbl,
                scale,
                (self.filter_mode == fm, true, self.hover.as_ref() == Some(&hid), self.down.as_ref() == Some(&hid), false),
                pal,
            );
            self.hits.push((rc, hid));
        }

        // Sort ComboBox
        let sort_hover = self.hover == Some(HitId::SortBox);
        fill_rounded_rect(surf, sort_rc.x, sort_rc.y, sort_rc.w, sort_rc.h, 4.0 * scale, pal.pill_bg);
        stroke_rounded_rect(
            surf,
            sort_rc,
            4.0 * scale,
            (1.0 * scale).max(1.0),
            if sort_hover { pal.button_border_hover } else { pal.pill_border },
        );
        let sort_el = text.elide_right(sort_lbl, (sort_rc.w - s(22)).max(16), FONT_BASE, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            sort_rc.x + s(8),
            sort_rc.y + (sort_rc.h + b_asc - b_desc) / 2,
            sort_rc.x + sort_rc.w - s(18),
            &sort_el,
            FONT_BASE,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        draw_chevron_down(
            surf,
            sort_rc.x + sort_rc.w - s(10),
            sort_rc.y + sort_rc.h / 2 + px1,
            s(8),
            pal.dim,
        );
        self.hits.push((sort_rc, HitId::SortBox));

        // ---- 4B. Left Pane: Scrollable ItemList
        let list_y = top_y + fbar_h;
        let list_h = (main_h - fbar_h).max(s(40));
        let sb_w = s(SCROLL_W);
        let list_w = (left_w - sb_w).max(s(120));
        self.list_view_rect = Rect::new(0, list_y, list_w, list_h);
        self.list_sb_rect = Rect::new(list_w, list_y, sb_w, list_h);

        let list_view_h_log = ((list_h as f32) / scale).round() as i32;
        let max_list_scroll = (self.list_content_h - list_view_h_log).max(0);
        self.list_scroll_y = self.list_scroll_y.clamp(0, max_list_scroll);

        surf.fill_rect(0, list_y, list_w, list_h, pal.bg);

        let (sm_asc, sm_desc, _) = text.line_metrics(FONT_SMALL, scale, FontRole::UiRegular);
        let (hd_asc, hd_desc, _) = text.line_metrics(FONT_HEAD, scale, FontRole::UiRegular);
        let (bd_asc, bd_desc, _) = text.line_metrics(FONT_BADGE, scale, FontRole::UiBold);
        let status_w = if !crate::i18n::is_en() {
            (list_w * 36 / 100).clamp(s(210), s(295))
        } else {
            (list_w / 3).clamp(s(195), s(280))
        };

        if self.layout_rows.is_empty() {
            let msg = if self.eng.items.is_empty() {
                ""
            } else {
                crate::i18n::tr("No matching startup items")
            };
            if !msg.is_empty() {
                let tw = text.measure_width(msg, FONT_BASE, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    (list_w - tw) / 2,
                    list_y + (list_h + b_asc - b_desc) / 2,
                    list_w,
                    msg,
                    FONT_BASE,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
            }
        } else {
            let rows_snap = self.layout_rows.clone();
            for r in &rows_snap {
                match r {
                    LayoutRow::Head { y, h: rh, group } => {
                        let py = list_y + s(*y - self.list_scroll_y);
                        let ph = s(*rh);
                        if py + ph <= list_y || py >= list_y + list_h {
                            continue;
                        }
                        let hid = HitId::GroupHead(group.clone());
                        let vis_top = py.max(list_y);
                        let vis_bot = (py + ph).min(list_y + list_h);
                        if self.hover.as_ref() == Some(&hid) {
                            surf.fill_rect(0, vis_top, list_w, vis_bot - vis_top, pal.hover);
                        }
                        self.hits.push((Rect::new(0, vis_top, list_w, vis_bot - vis_top), hid));

                        let g_all: Vec<&CatalogItem> = self
                            .eng
                            .items
                            .iter()
                            .filter(|it| it.group == *group)
                            .collect();
                        let n = g_all.len();
                        let on = g_all
                            .iter()
                            .filter(|it| self.ui_state.get(&it.id).copied().unwrap_or(false))
                            .count();
                        let g_pss = self.group_pss(group);
                        let auto_expand = !self.search_query.trim().is_empty() || self.filter_mode != FilterMode::All;
                        let is_col = self.collapsed.contains(group) && !auto_expand;

                        let cy = py + s(17);
                        if cy >= list_y + s(4) && cy <= list_y + list_h - s(4) {
                            if is_col {
                                draw_chevron_right(surf, s(16), cy, s(8), pal.heading);
                            } else {
                                draw_chevron_down(surf, s(16), cy, s(8), pal.heading);
                            }
                            let ty = py + s(7) + (s(20) + hd_asc - hd_desc) / 2;
                            let g_disp = crate::i18n::group_tr(group);
                            let tw = surf.draw_text(
                                text,
                                s(28),
                                ty,
                                list_w - s(14),
                                &g_disp,
                                FONT_HEAD,
                                scale,
                                FontRole::UiRegular,
                                pal.heading,
                            );
                            let cnt = crate::i18n::format_group_count(on, n, g_pss);
                            let cty = py + s(7) + (s(20) + sm_asc - sm_desc) / 2;
                            let cw = surf.draw_text(
                                text,
                                s(36) + tw,
                                cty,
                                list_w - s(14),
                                &cnt,
                                FONT_SMALL,
                                scale,
                                FontRole::UiRegular,
                                pal.dim2,
                            );
                            let lx = s(46) + tw + cw;
                            let line_w = (list_w - lx - s(14)).max(0);
                            if line_w > 0 {
                                surf.fill_rect(lx, py + s(17), line_w, px1, pal.line);
                            }
                        }
                    }
                    LayoutRow::FlatHead { y, h: rh, label } => {
                        let py = list_y + s(*y - self.list_scroll_y);
                        let ph = s(*rh);
                        if py + ph <= list_y || py >= list_y + list_h {
                            continue;
                        }
                        let total_pss: u64 = self
                            .visible_items
                            .iter()
                            .map(|it| self.item_pss(&it.id))
                            .sum();
                        let txt = if total_pss > 0 {
                            format!("{label} · {} PSS", fmt_mem(total_pss))
                        } else {
                            label.clone()
                        };
                        let ty = py + s(7) + (s(20) + hd_asc - hd_desc) / 2;
                        let tw = surf.draw_text(
                            text,
                            s(14),
                            ty,
                            list_w - s(14),
                            &txt,
                            FONT_HEAD,
                            scale,
                            FontRole::UiRegular,
                            pal.heading,
                        );
                        let lx = s(26) + tw;
                        let line_w = (list_w - lx - s(14)).max(0);
                        if line_w > 0 {
                            surf.fill_rect(lx, py + s(17), line_w, px1, pal.line);
                        }
                    }
                    LayoutRow::Item { y, h: rh, id } => {
                        let py = list_y + s(*y - self.list_scroll_y);
                        let ph = s(*rh);
                        if py + ph <= list_y || py >= list_y + list_h {
                            continue;
                        }
                        let Ok(it) = self.eng.item(id).cloned() else {
                            continue;
                        };
                        let st = self.status.get(id);
                        let en = st.map(|s| s.installed).unwrap_or(true);
                        let checked = self.ui_state.get(id).copied().unwrap_or(false);
                        let changed = self.ui_state.get(id) != self.disk.get(id);
                        let is_sel = self.selected_id.as_deref() == Some(id.as_str());
                        let is_hov = matches!(
                            self.hover.as_ref(),
                            Some(HitId::Row(rid) | HitId::RowToggle(rid)) if rid == id
                        );

                        let vis_top = py.max(list_y);
                        let vis_bot = (py + ph).min(list_y + list_h);
                        if is_sel {
                            let bg = if self.window_focused { pal.sel } else { pal.sel_unfocused };
                            surf.fill_rect(0, vis_top, list_w, vis_bot - vis_top, bg);
                        } else if is_hov {
                            surf.fill_rect(0, vis_top, list_w, vis_bot - vis_top, pal.hover);
                        }
                        if changed {
                            let bar_top = (py + s(4)).max(list_y);
                            let bar_bot = (py + ph - s(4)).min(list_y + list_h);
                            if bar_bot > bar_top {
                                surf.fill_rect(0, bar_top, s(3), bar_bot - bar_top, pal.accent);
                            }
                        }

                        let tog_rc = Rect::new(s(14), py + s(15), s(36), s(18));
                        if tog_rc.y >= list_y && tog_rc.y + tog_rc.h <= list_y + list_h {
                            draw_toggle(
                                surf,
                                tog_rc,
                                scale,
                                (checked, en, is_hov),
                                pal,
                            );
                        }
                        // Hit targets: toggle zone (x < 56) & row zone (x >= 56)
                        let split_tog = s(56);
                        self.hits.push((
                            Rect::new(0, vis_top, split_tog, vis_bot - vis_top),
                            HitId::RowToggle(id.clone()),
                        ));
                        self.hits.push((
                            Rect::new(split_tog, vis_top, (list_w - split_tog).max(0), vis_bot - vis_top),
                            HitId::Row(id.clone()),
                        ));

                        // Only draw text when line is inside viewport
                        let x = s(60);
                        let name_w = (list_w - x - status_w - s(16)).max(s(80));
                        let name_col = if en { pal.text } else { pal.dim2 };
                        let disp_name = crate::i18n::item_name(&it);
                        let full_name = if en {
                            disp_name.into_owned()
                        } else {
                            crate::i18n::format_not_installed(&disp_name)
                        };
                        let line1_y = py + s(5);
                        if line1_y >= list_y && line1_y + s(19) <= list_y + list_h {
                            let el_name = text.elide_right(&full_name, name_w, FONT_BASE, scale, FontRole::UiBold);
                            let ty1 = line1_y + (s(19) + b_asc - b_desc) / 2;
                            let nw = surf.draw_text(
                                text,
                                x,
                                ty1,
                                x + name_w,
                                &el_name,
                                FONT_BASE,
                                scale,
                                FontRole::UiBold,
                                name_col,
                            );
                            let mut gx = x + nw + s(10);
                            if it.essential && gx + s(14) < x + name_w + s(40) {
                                draw_admin_shield(surf, gx + s(6), py + s(15), s(12), pal);
                                gx += s(18);
                            }
                            if changed {
                                let tag = if checked {
                                    crate::i18n::tr("pending: on")
                                } else {
                                    crate::i18n::tr("pending: off")
                                };
                                let tty = line1_y + (s(19) + sm_asc - sm_desc) / 2;
                                surf.draw_text(
                                    text,
                                    gx,
                                    tty,
                                    x + name_w + s(40),
                                    tag,
                                    FONT_SMALL,
                                    scale,
                                    FontRole::UiRegular,
                                    pal.heading,
                                );
                            }
                        }

                        let line2_y = py + s(25);
                        if line2_y >= list_y && line2_y + s(17) <= list_y + list_h {
                            let disp_desc = crate::i18n::item_desc(&it);
                            let el_desc = text.elide_right(&disp_desc, name_w, FONT_SMALL, scale, FontRole::UiRegular);
                            let ty2 = line2_y + (s(17) + sm_asc - sm_desc) / 2;
                            surf.draw_text(
                                text,
                                x,
                                ty2,
                                x + name_w,
                                &el_desc,
                                FONT_SMALL,
                                scale,
                                FontRole::UiRegular,
                                if en { pal.dim } else { pal.dim2 },
                            );
                        }

                        // Status column + color-coded PSS badge
                        let sx = list_w - status_w - s(12);
                        let mut badge_reserve = 0i32;
                        if let Some(s_ref) = st {
                            if !s_ref.pids.is_empty() {
                                let pss = s_ref.total_pss();
                                let btxt = fmt_mem(pss);
                                let bw = (text.measure_width(&btxt, FONT_BADGE, scale, FontRole::UiBold) + s(16))
                                    .max(s(54));
                                let bx = list_w - s(12) - bw;
                                let by = py + s(14);
                                let bh = s(20);
                                badge_reserve = bw + s(8);
                                if by >= list_y && by + bh <= list_y + list_h {
                                    let mb = pss as f64 / 1048576.0;
                                    let (bg_b, fg_b) = if mb >= 100.0 {
                                        (pal.badge_high_bg, pal.badge_high_fg)
                                    } else if mb >= 30.0 {
                                        (pal.badge_med_bg, pal.badge_med_fg)
                                    } else {
                                        (pal.badge_low_bg, pal.badge_low_fg)
                                    };
                                    fill_rounded_rect(surf, bx, by, bw, bh, 9.5 * scale, bg_b);
                                    let btw = text.measure_width(&btxt, FONT_BADGE, scale, FontRole::UiBold);
                                    surf.draw_text(
                                        text,
                                        bx + (bw - btw) / 2,
                                        by + (bh + bd_asc - bd_desc) / 2,
                                        bx + bw,
                                        &btxt,
                                        FONT_BADGE,
                                        scale,
                                        FontRole::UiBold,
                                        fg_b,
                                    );
                                }
                            }
                        }

                        let (st_line, dot_col) = status_line(&it, st, pal, false);
                        let text_w = (status_w - s(14) - badge_reserve).max(s(40));
                        if line1_y >= list_y && line1_y + s(19) <= list_y + list_h {
                            if let Some(dc) = dot_col {
                                fill_circle(surf, (sx + s(4)) as f32, (py + s(15)) as f32, 3.5 * scale, dc);
                            }
                            let el_st = text.elide_right(&st_line, text_w, FONT_SMALL, scale, FontRole::UiRegular);
                            surf.draw_text(
                                text,
                                sx + s(14),
                                line1_y + (s(19) + sm_asc - sm_desc) / 2,
                                sx + s(14) + text_w,
                                &el_st,
                                FONT_SMALL,
                                scale,
                                FontRole::UiRegular,
                                if en { pal.text } else { pal.dim2 },
                            );
                        }
                        if line2_y >= list_y && line2_y + s(17) <= list_y + list_h {
                            let sub = cost_line(&it, st);
                            if !sub.is_empty() {
                                let el_sub = text.elide_right(&sub, text_w, FONT_SMALL, scale, FontRole::UiRegular);
                                surf.draw_text(
                                    text,
                                    sx + s(14),
                                    line2_y + (s(17) + sm_asc - sm_desc) / 2,
                                    sx + s(14) + text_w,
                                    &el_sub,
                                    FONT_SMALL,
                                    scale,
                                    FontRole::UiRegular,
                                    pal.dim2,
                                );
                            }
                        }
                    }
                }
            }
        }

        // Left scrollbar
        self.render_scrollbar(
            surf,
            self.list_sb_rect,
            (self.list_content_h, list_view_h_log, self.list_scroll_y),
            self.hover == Some(HitId::ListScrollbar) || self.dragging_list_sb,
            scale,
            pal,
        );
        self.hits.push((self.list_sb_rect, HitId::ListScrollbar));

        // ---- 4C. Splitter handle (1px visual, 5px hit)
        surf.fill_rect(split_x, top_y, px1, main_h, pal.splitter);
        self.hits.push((
            Rect::new(split_x - s(2), top_y, s(5), main_h),
            HitId::Splitter,
        ));

        // ---- 4D. Right Pane: Scrollable Details Inspector
        let det_w = (right_w - sb_w).max(s(120));
        self.details_view_rect = Rect::new(right_x, top_y, det_w, main_h);
        self.details_sb_rect = Rect::new(right_x + det_w, top_y, sb_w, main_h);
        surf.fill_rect(right_x, top_y, det_w, main_h, pal.pane);

        self.render_details(surf, text, scale, pal);

        let det_view_h_log = ((main_h as f32) / scale).round() as i32;
        self.render_scrollbar(
            surf,
            self.details_sb_rect,
            (self.details_content_h, det_view_h_log, self.details_scroll_y),
            self.hover == Some(HitId::DetailsScrollbar) || self.dragging_det_sb,
            scale,
            pal,
        );
        self.hits.push((self.details_sb_rect, HitId::DetailsScrollbar));

        // ---- 5. Bottom FooterBar (44px)
        let foot_y = h - foot_h;
        surf.fill_rect(0, foot_y, w, foot_h, pal.bar);
        surf.fill_rect(0, foot_y, w, px1, pal.line);

        let btn_h = s(26);
        let btn_y = foot_y + (foot_h - btn_h) / 2;
        let n_pending = self.pending().len();
        let save_lbl = crate::i18n::format_save_btn(n_pending);
        let f_btns: [(&str, HitId, bool, bool); 6] = [
            (crate::i18n::tr("Restore defaults"), HitId::RestoreDefaults, false, true),
            (crate::i18n::tr("History"), HitId::History, false, true),
            (crate::i18n::tr("Discard"), HitId::Discard, false, n_pending > 0),
            (&save_lbl, HitId::Save, true, n_pending > 0),
            (crate::i18n::tr("Save & Apply"), HitId::SaveApply, false, n_pending > 0),
            (crate::i18n::tr("Close"), HitId::Close, false, true),
        ];

        let avail_w = (w - s(24)).max(6);
        let text_ws: Vec<i32> = f_btns
            .iter()
            .map(|(lbl, _, _, _)| text.measure_width(lbl, FONT_BASE, scale, FontRole::UiRegular))
            .collect();

        let full_pad = s(30);
        let full_min = s(80);
        let full_gap = s(8);
        let full_ws: Vec<i32> = text_ws.iter().map(|&tw| (tw + full_pad).max(full_min)).collect();
        let full_need: i32 = full_ws.iter().sum::<i32>() + full_gap * 5;

        let (btn_ws, gap) = if full_need <= avail_w {
            (full_ws, full_gap)
        } else {
            let cmp_pad = s(14);
            let cmp_min = s(50);
            let cmp_gap = s(4);
            let cmp_ws: Vec<i32> = text_ws.iter().map(|&tw| (tw + cmp_pad).max(cmp_min)).collect();
            let cmp_need: i32 = cmp_ws.iter().sum::<i32>() + cmp_gap * 5;
            if cmp_need <= avail_w {
                (cmp_ws, cmp_gap)
            } else {
                let tiny_gap = s(4).min((avail_w / 12).max(1));
                let budget = (avail_w - tiny_gap * 5).max(6);
                let total: i32 = cmp_ws.iter().sum::<i32>().max(1);
                let mut scaled: Vec<i32> = cmp_ws
                    .iter()
                    .map(|&bw| (((bw as i64 * budget as i64) / total as i64) as i32).max(1))
                    .collect();
                let mut sum: i32 = scaled.iter().sum();
                while sum > budget {
                    if let Some((idx, _)) = scaled.iter().enumerate().max_by_key(|(_, v)| **v) {
                        if scaled[idx] <= 1 {
                            break;
                        }
                        scaled[idx] -= 1;
                        sum -= 1;
                    } else {
                        break;
                    }
                }
                (scaled, tiny_gap)
            }
        };

        let mut lx = s(12);
        for i in 0..2 {
            let (lbl, ref hid, prim, en) = f_btns[i];
            let bw = btn_ws[i];
            let rc = Rect::new(lx, btn_y, bw, btn_h);
            draw_button(
                surf,
                text,
                rc,
                lbl,
                scale,
                (prim, en, self.hover.as_ref() == Some(hid), self.down.as_ref() == Some(hid)),
                pal,
            );
            self.hits.push((rc, hid.clone()));
            lx += bw + gap;
        }
        lx += s(2);

        let mut rx = w - s(12);
        let mut r_placed = Vec::new();
        for i in (2..6).rev() {
            let (lbl, ref hid, prim, en) = f_btns[i];
            let bw = btn_ws[i];
            rx -= bw;
            r_placed.push((lbl.to_string(), hid.clone(), prim, en, Rect::new(rx, btn_y, bw, btn_h)));
            rx -= gap;
        }
        for (lbl, hid, prim, en, rc) in r_placed {
            draw_button(
                surf,
                text,
                rc,
                &lbl,
                scale,
                (prim, en, self.hover.as_ref() == Some(&hid), self.down.as_ref() == Some(&hid)),
                pal,
            );
            self.hits.push((rc, hid));
        }

        if rx > lx + s(24) {
            let msg_avail = (rx - lx - s(4)).max(20);
            let msg_el = text.elide_right(&self.status_msg, msg_avail, FONT_BASE, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                lx,
                foot_y + (foot_h + b_asc - b_desc) / 2,
                rx,
                &msg_el,
                FONT_BASE,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
        }

        let _ = sf;
    }

    fn render_scrollbar(
        &self,
        surf: &mut ShmSurface,
        rect: Rect,
        metrics: (i32, i32, i32),
        hover: bool,
        scale: f32,
        pal: &Palette,
    ) {
        let (content_h_log, view_h_log, scroll_y_log) = metrics;
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        surf.fill_rect(rect.x, rect.y, rect.w, rect.h, pal.scroll_track);
        if content_h_log <= view_h_log || view_h_log <= 0 {
            return;
        }
        let max_s = (content_h_log - view_h_log).max(1);
        let thumb_h = ((view_h_log as f64 / content_h_log as f64) * rect.h as f64)
            .round()
            .max(s(24) as f64) as i32;
        let thumb_h = thumb_h.min(rect.h);
        let thumb_y = rect.y
            + ((scroll_y_log as f64 / max_s as f64) * (rect.h - thumb_h) as f64).round() as i32;
        let pad = (scale.round() as i32).max(1);
        let col = if hover {
            pal.scroll_handle_hover
        } else {
            pal.scroll_handle
        };
        surf.fill_rect(rect.x + pad, thumb_y, rect.w - pad * 2, thumb_h, col);
    }

    fn render_details(&mut self, surf: &mut ShmSurface, text: &mut TextEngine, scale: f32, pal: &Palette) {
        let Some(ref sel_id) = self.selected_id.clone() else {
            self.details_content_h = 0;
            return;
        };
        let Ok(it) = self.eng.item(sel_id).cloned() else {
            self.details_content_h = 0;
            return;
        };
        let st = self.status.get(sel_id).cloned();
        let checked = self.ui_state.get(sel_id).copied().unwrap_or(false);

        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let vr = self.details_view_rect;
        let pad_x = s(18);
        let x0 = vr.x + pad_x;
        let max_w = (vr.w - pad_x * 2).max(s(120));
        let view_top = vr.y;
        let view_bot = vr.y + vr.h;

        let view_h_log = ((vr.h as f32) / scale).round() as i32;
        let max_det_scroll = (self.details_content_h - view_h_log).max(0);
        self.details_scroll_y = self.details_scroll_y.clamp(0, max_det_scroll);

        let mut cy = 14i32; // logical Y inside details pane

        let draw_wrapped = |surf: &mut ShmSurface,
                            text: &mut TextEngine,
                            cy: &mut i32,
                            content: &str,
                            font_px: f32,
                            role: FontRole,
                            col: Rgb,
                            top_gap: i32| {
            if content.is_empty() {
                return;
            }
            *cy += top_gap;
            let (asc, _, lh) = text.line_metrics(font_px, scale, role);
            let step_log = ((lh as f32 / scale).ceil() as i32 + 2).max(14);
            let lines = wrap_text(text, content, max_w, font_px, scale, role);
            for ln in lines {
                let py = view_top + s(*cy - self.details_scroll_y);
                if py + lh >= view_top && py <= view_bot {
                    surf.draw_text(text, x0, py + asc, x0 + max_w, &ln, font_px, scale, role, col);
                }
                *cy += step_log;
            }
            *cy += 4;
        };

        // Title
        let det_name = crate::i18n::item_name(&it).into_owned();
        draw_wrapped(surf, text, &mut cy, &det_name, FONT_BIG, FontRole::UiRegular, pal.text, 0);

        // Subtitle
        let sub_txt = format!(
            "{} · {}{}",
            crate::i18n::group_tr(&it.group),
            crate::i18n::owner_tr(&it.owner),
            if it.essential {
                format!(" · {}", crate::i18n::tr("essential"))
            } else {
                String::new()
            }
        );
        draw_wrapped(surf, text, &mut cy, &sub_txt, FONT_SMALL, FontRole::UiRegular, pal.dim, 0);

        // Impact badge
        cy += 4;
        let (b_txt, b_bg, b_fg) = impact_info(&it, pal);
        let btw = text.measure_width(b_txt, FONT_BADGE, scale, FontRole::UiBold);
        let (ba, bd, _) = text.line_metrics(FONT_BADGE, scale, FontRole::UiBold);
        let badge_w = (btw + s(18)).min(max_w);
        let badge_h = s(22);
        let badge_py = view_top + s(cy - self.details_scroll_y);
        if badge_py + badge_h >= view_top && badge_py <= view_bot {
            fill_rounded_rect(surf, x0, badge_py, badge_w, badge_h, 4.0 * scale, b_bg);
            surf.draw_text(
                text,
                x0 + s(9),
                badge_py + (badge_h + ba - bd) / 2,
                x0 + badge_w - s(6),
                b_txt,
                FONT_BADGE,
                scale,
                FontRole::UiBold,
                b_fg,
            );
        }
        cy += 28;

        // Description
        let det_desc = crate::i18n::item_desc(&it).into_owned();
        draw_wrapped(surf, text, &mut cy, &det_desc, FONT_BASE, FontRole::UiRegular, pal.dim, 4);

        // Actions
        draw_wrapped(surf, text, &mut cy, crate::i18n::tr("Actions"), FONT_BASE, FontRole::UiBold, pal.text, 8);
        let installed = st.as_ref().map(|s| s.installed).unwrap_or(true);
        let running = st
            .as_ref()
            .map(|s| !s.pids.is_empty() || s.active.as_deref() == Some("active"))
            .unwrap_or(false);
        let can_run = installed && !it.oneshot && !matches!(it.kind, ItemKind::KeptOff | ItemKind::DropIn);
        let can_stop = can_run && (it.kind != ItemKind::SystemUnit || it.scheduled);
        let can_restart = can_run && it.kind != ItemKind::SystemUnit;

        let act_y = view_top + s(cy - self.details_scroll_y);
        let cbtn_h = s(24);
        if act_y + cbtn_h >= view_top && act_y <= view_bot {
            let mut ax = x0;
            for (lbl, hid, en) in [
                (crate::i18n::tr("Start"), HitId::ActionStart, can_run && !running),
                (crate::i18n::tr("Stop"), HitId::ActionStop, can_stop && running),
                (crate::i18n::tr("Restart"), HitId::ActionRestart, can_restart && running),
            ] {
                let bw = (text.measure_width(lbl, FONT_BASE, scale, FontRole::UiRegular) + s(22)).max(s(56));
                let rc = Rect::new(ax, act_y, bw, cbtn_h);
                draw_button(
                    surf,
                    text,
                    rc,
                    lbl,
                    scale,
                    (false, en, self.hover.as_ref() == Some(&hid), self.down.as_ref() == Some(&hid)),
                    pal,
                );
                if act_y >= view_top && act_y + cbtn_h <= view_bot {
                    self.hits.push((rc, hid));
                }
                ax += bw + s(6);
            }
        }
        cy += 30;

        // Status
        draw_wrapped(surf, text, &mut cy, crate::i18n::tr("Status"), FONT_BASE, FontRole::UiBold, pal.text, 8);
        let (st_full, _) = status_line(&it, st.as_ref(), pal, true);
        draw_wrapped(surf, text, &mut cy, &st_full, FONT_BASE, FontRole::UiRegular, pal.dim, 0);

        if let Some(ref s_ref) = st {
            if let Some(ref cost) = s_ref.cost {
                let mut bits = Vec::new();
                if let Some(cpu_ms) = cost.cpu_ms {
                    bits.push(format!("{} {}", fmt_ms(cpu_ms as f64), crate::i18n::tr("CPU")));
                }
                if let Some(mem) = cost.mem {
                    bits.push(format!("{} {}", fmt_mem(mem), crate::i18n::tr("memory")));
                }
                if let Some(run_ms) = cost.run_ms {
                    bits.push(crate::i18n::tr("ran {0}").replace("{0}", &fmt_ms(run_ms as f64)));
                }
                if !bits.is_empty() {
                    let line = crate::i18n::format_det_start_cost(
                        s_ref.cost_time.as_deref().unwrap_or(""),
                        &bits,
                    );
                    draw_wrapped(surf, text, &mut cy, &line, FONT_SMALL, FontRole::UiRegular, pal.dim, 0);
                }
            }
            for pi in s_ref.pids.iter().take(4) {
                let mut parts = Vec::new();
                if let Some(pss_v) = pi.pss {
                    let mut mp = format!("{} {}", fmt_mem(pss_v), pi.mem_source);
                    if let Some(rss_v) = pi.rss {
                        if rss_v != pss_v {
                            mp.push_str(&format!(" ({} RSS)", fmt_mem(rss_v)));
                        }
                    }
                    parts.push(mp);
                } else if let Some(rss_v) = pi.rss {
                    parts.push(format!("{} RSS", fmt_mem(rss_v)));
                }
                parts.push(
                    crate::i18n::tr("{0} s CPU").replace("{0}", &format!("{:.2}", pi.cpu)),
                );
                if let Some(age) = pi.age {
                    parts.push(
                        crate::i18n::tr("up {0} h")
                            .replace("{0}", &format!("{:.1}", age / 3600.0)),
                    );
                }
                let line = format!("PID {}: {}", pi.pid, parts.join(", "));
                draw_wrapped(surf, text, &mut cy, &line, FONT_SMALL, FontRole::UiRegular, pal.dim2, 0);
            }
        }

        // How it starts
        draw_wrapped(surf, text, &mut cy, crate::i18n::tr("How it starts"), FONT_BASE, FontRole::UiBold, pal.text, 8);
        draw_wrapped(surf, text, &mut cy, kind_text(&it), FONT_BASE, FontRole::UiRegular, pal.dim, 0);
        if it.scheduled {
            if let Some(ref s_ref) = st {
                let line = crate::i18n::format_det_next_run(s_ref.next.as_deref(), s_ref.last.as_deref());
                draw_wrapped(surf, text, &mut cy, &line, FONT_SMALL, FontRole::UiRegular, pal.dim2, 0);
            }
        }

        let home_str = self.eng.p.home.to_string_lossy().into_owned();
        if let Some(ref f) = it.file {
            let disp = f.replace(&home_str, "~");
            draw_wrapped(surf, text, &mut cy, &disp, FONT_SMALL, FontRole::UiRegular, pal.dim2, 0);
            let open_target = if Path::new(f).is_file() {
                Some(f.clone())
            } else {
                it.sys_file
                    .as_ref()
                    .filter(|sf| Path::new(sf).is_file())
                    .cloned()
            };
            if let Some(target_path) = open_target {
                let open_lbl = if it.kind == ItemKind::DropIn {
                    crate::i18n::tr("Open .conf")
                } else {
                    crate::i18n::tr("Open .desktop")
                };
                let oy = view_top + s(cy - self.details_scroll_y);
                let bw = (text.measure_width(open_lbl, FONT_BASE, scale, FontRole::UiRegular) + s(22)).max(s(56));
                let rc = Rect::new(x0, oy, bw, cbtn_h);
                let hid = HitId::OpenFile(target_path);
                if oy + cbtn_h >= view_top && oy <= view_bot {
                    draw_button(
                        surf,
                        text,
                        rc,
                        open_lbl,
                        scale,
                        (false, true, self.hover.as_ref() == Some(&hid), self.down.as_ref() == Some(&hid)),
                        pal,
                    );
                    if oy >= view_top && oy + cbtn_h <= view_bot {
                        self.hits.push((rc, hid));
                    }
                }
                cy += 30;
            }
        }
        if let Some(ref u) = it.unit {
            let ul = crate::i18n::format_det_unit_label(it.kind == ItemKind::SystemUnit, it.scheduled, u);
            draw_wrapped(surf, text, &mut cy, &ul, FONT_SMALL, FontRole::UiRegular, pal.dim2, 0);
        }

        // Command
        let argv = self.eng.exec_argv(&it);
        if !argv.is_empty() {
            draw_wrapped(surf, text, &mut cy, crate::i18n::tr("Command"), FONT_BASE, FontRole::UiBold, pal.text, 8);
            let cmd_s = argv.join(" ").replace(&home_str, "~");
            draw_wrapped(surf, text, &mut cy, &cmd_s, FONT_SMALL, FontRole::UiRegular, pal.dim2, 0);
        }
        if !it.quit.is_empty() {
            let q_cmd = it.quit.join(" ").replace(&home_str, "~");
            let q_s = crate::i18n::tr("Stopped with: {0}").replace("{0}", &q_cmd);
            draw_wrapped(surf, text, &mut cy, &q_s, FONT_SMALL, FontRole::UiRegular, pal.dim2, 0);
        }

        // Turning it off / on
        let off_head = if checked || it.kind != ItemKind::KeptOff {
            crate::i18n::tr("Turning it off")
        } else {
            crate::i18n::tr("Turning it on")
        };
        draw_wrapped(surf, text, &mut cy, off_head, FONT_BASE, FontRole::UiBold, pal.text, 8);
        let det_off_means = crate::i18n::item_off_means(&it).into_owned();
        draw_wrapped(surf, text, &mut cy, &det_off_means, FONT_BASE, FontRole::UiRegular, pal.dim, 0);
        for w_txt in [
            crate::i18n::item_confirm(&it).map(std::borrow::Cow::into_owned),
            crate::i18n::item_warn(&it).map(std::borrow::Cow::into_owned),
            crate::i18n::item_warn_on(&it).map(std::borrow::Cow::into_owned),
        ]
        .into_iter()
        .flatten()
        {
            if !w_txt.is_empty() {
                draw_wrapped(
                    surf,
                    text,
                    &mut cy,
                    &format!("⚠ {w_txt}"),
                    FONT_BASE,
                    FontRole::UiRegular,
                    pal.amber,
                    6,
                );
            }
        }

        self.details_content_h = cy + 16;
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<HitId> {
        for (rc, hid) in self.hits.iter().rev() {
            if rc.contains(x, y) {
                return Some(hid.clone());
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Open .desktop file safely (never xdg-open)
// ---------------------------------------------------------------------------

fn open_desktop_file(
    app: &mut AppState,
    path: &str,
    host: ModalHost<'_>,
    on_expose: &mut dyn FnMut(),
) {
    let ModalHost {
        conn,
        screen_num,
        win,
        text,
        scale,
        light,
    } = host;
    if !Path::new(path).is_file() {
        return;
    }
    if app.eng.in_test_sandbox() {
        let base = Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(path);
        app.status_msg = crate::i18n::tr("Opened {0} (sandbox).").replace("{0}", base);
        return;
    }
    if let Some(why) = app.eng.agent_readonly_guard() {
        app.status_msg = crate::i18n::tr_dyn(&why).into_owned();
        return;
    }
    // Try nfua-notepad if installed, otherwise show read-only preview modal
    let notepad_bin = app.eng.p.home.join(".local/bin/nfua-notepad");
    let prog = if notepad_bin.is_file() {
        Some(notepad_bin)
    } else if Path::new("/usr/bin/nfua-notepad").is_file() {
        Some(std::path::PathBuf::from("/usr/bin/nfua-notepad"))
    } else {
        None
    };
    if let Some(p) = prog {
        let mut cmd = Command::new(p);
        cmd.arg(path)
            .env_clear()
            .envs(app.eng.run.clean_env())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            // Reap the editor when it exits (no zombie while this window stays open).
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return;
        }
    }
    let pal = Palette::for_mode(light);
    let lines: Vec<ModalLine> = match fs::read_to_string(path) {
        Ok(txt) => {
            let v: Vec<ModalLine> = txt
                .lines()
                .take(40)
                .map(|l| ModalLine {
                    text: l.to_string(),
                    color: pal.dim,
                    bold: false,
                })
                .collect();
            if v.is_empty() {
                vec![ModalLine {
                    text: crate::i18n::tr("(empty file)").into(),
                    color: pal.dim,
                    bold: false,
                }]
            } else {
                v
            }
        }
        Err(e) => vec![ModalLine {
            text: e.to_string(),
            color: pal.red,
            bold: false,
        }],
    };
    let title = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_else(|| crate::i18n::tr("File"));
    let _ = show_rich_confirm(
        ModalHost { conn, screen_num, win, text, scale, light },
        title,
        &lines,
        &[crate::i18n::tr("Close")],
        0,
        on_expose,
    );
}

// ---------------------------------------------------------------------------
// Idle wait + quit signals
// ---------------------------------------------------------------------------

/// Fallback theme re-check period when inotify is unavailable.
const THEME_POLL_MS: u64 = 250;

static QUIT_SIGNAL: AtomicBool = AtomicBool::new(false);

extern "C" fn on_quit_signal(_sig: libc::c_int) {
    QUIT_SIGNAL.store(true, Ordering::SeqCst);
}

/// SIGTERM / SIGINT / SIGHUP end the loop like a close (window geometry saved, X resources
/// freed). No `SA_RESTART`, so a blocked `poll(2)` returns at once with `EINTR`.
fn install_quit_signals() {
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: a zeroed sigaction with a plain async-signal-safe handler (one atomic store).
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_quit_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

fn quit_requested() -> bool {
    QUIT_SIGNAL.load(Ordering::SeqCst)
}

/// Block until the X socket (or the optional extra fd) is readable, a signal arrives, or
/// `timeout_ms` passes (`-1` = no timeout). Returns `true` when the X socket hung up, so the
/// caller stops instead of spinning.
fn wait_readable(xfd: i32, extra: Option<i32>, timeout_ms: i32) -> bool {
    let mut pfds = [
        libc::pollfd { fd: xfd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: extra.unwrap_or(-1), events: libc::POLLIN, revents: 0 },
    ];
    // SAFETY: `pfds` is a valid array of 2 pollfd structs; a negative fd is ignored by poll(2).
    let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
    rc > 0 && pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

// ---------------------------------------------------------------------------
// Public GUI Entry Point
// ---------------------------------------------------------------------------

pub fn run_gui() -> Result<i32, String> {
    nfua_common_rs::shm_surface::configure_glibc_allocator();
    crate::i18n::reload();

    let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("X11 connect: {e}"))?;
    let store = WindowGeomStore::for_app("startup").ok();
    let fallback_scale = detect_scale_strict(Some(&conn), screen_num);
    let place_hint = store
        .as_ref()
        .and_then(|st| st.load("main", fallback_scale))
        .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2));
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);
    let mut theme_cache = ThemeCache::new();
    let mut snap = theme_cache.snapshot().clone();
    let mut light = snap.mode(ThemeTarget::Apps) == ThemeMode::Light;
    let mut pal = Palette::for_mode(light);

    let mut text = TextEngine::new(None).ok_or("FreeType/Fontconfig unavailable")?;
    let mut icons = IconLoader::new();
    let icon_px = ((36.0 * scale).round() as u32).clamp(16, 128);
    let mut app_icon = icons.load_any(&["nfua-startup", "autorunstuner.app"], icon_px);

    let eng = Engine::new(false)?;
    let mut app = AppState::new(eng);

    let default_phys_w = ((DEFAULT_W as f32) * scale).round() as u32;
    let default_phys_h = ((DEFAULT_H as f32) * scale).round() as u32;
    let mut min_phys_w = ((MIN_W as f32) * scale).round() as u32;
    let mut min_phys_h = ((MIN_H as f32) * scale).round() as u32;
    let screen = &conn.setup().roots[screen_num];
    let scr_w = screen.width_in_pixels as i32;
    let scr_h = screen.height_in_pixels as i32;

    let saved = store
        .as_ref()
        .and_then(|st| st.load("main", scale))
        .unwrap_or_else(|| {
            SavedGeom::new(
                ((scr_w - default_phys_w as i32) / 2).max(0),
                ((scr_h - default_phys_h as i32) / 2).max(0),
                default_phys_w,
                default_phys_h,
                false,
                scale,
            )
        });
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
        &conn,
        screen_num,
        saved.x,
        saved.y,
        saved.w,
        saved.h,
        min_phys_w,
        min_phys_h,
    );

    let win = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_phys_w,
        min_phys_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE,
    )
    .map_err(|e| format!("create window: {e}"))?;

    window_geom::set_window_title(&conn, win.window, crate::i18n::tr("NFUA Startup"));
    window_geom::set_wm_class(&conn, win.window, "nfua-startup", "nfua-startup");
    let mut win_scale = WindowScale::attach(&conn, win.root, win.window, scale);

    let gc = conn.generate_id().map_err(|e| format!("gc id: {e}"))?;
    conn.create_gc(gc, win.window, &CreateGCAux::new())
        .map_err(|e| format!("create_gc: {e}"))?;

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut keys = PhysicalKeys::from_connection(&conn);
    // Typed search text follows the active layout (us + ua), shortcuts stay on group-0 keys.
    let mut tkeys = TextKeymap::from_connection(&conn);

    // Paint initial frame BEFORE mapping (zero flash!)
    app.render(&mut surf, &mut text, app_icon.as_ref(), scale, &pal);
    conn.map_window(win.window)
        .map_err(|e| format!("map_window: {e}"))?;
    conn.flush().map_err(|e| format!("flush: {e}"))?;
    let _ = surf.present(&conn, win.window, gc, win.depth);

    // Optional deterministic screenshot hook for headless visual verification
    if let Ok(shot_path) = env::var("NFUA_STARTUP_SHOT_PATH") {
        if !shot_path.is_empty() {
            let _ = surf.save_png(Path::new(&shot_path));
        }
    }
    let quit_after = env::var("NFUA_STARTUP_QUIT_AFTER")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|ms| Instant::now() + Duration::from_millis(ms));

    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut running = true;
    let mut last_theme_poll = Instant::now();
    // Live Dark/Light + font + locale switching: inotify on theme.json / fonts.json / locale.json
    // (zero idle wakeups); a timed re-check only when inotify is unavailable.
    let mut locale_sig = nfua_common_rs::config::signature(&nfua_common_rs::i18n::locale_file());
    let mut theme_watch = FileWatcher::new(&[
        nfua_common_rs::theme::theme_file(),
        nfua_common_rs::theme::fonts_file(),
        nfua_common_rs::i18n::locale_file(),
    ])
    .ok();
    let xfd = conn.stream().as_raw_fd();
    install_quit_signals();

    while running {
        if quit_requested() {
            break;
        }
        if let Some(deadline) = quit_after {
            if Instant::now() >= deadline {
                break;
            }
        }

        let theme_due = match theme_watch.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => last_theme_poll.elapsed() >= Duration::from_millis(THEME_POLL_MS),
        };
        if theme_due {
            last_theme_poll = Instant::now();
            let theme_changed = theme_cache.refresh();
            let next_locale_sig =
                nfua_common_rs::config::signature(&nfua_common_rs::i18n::locale_file());
            let locale_changed = next_locale_sig != locale_sig;
            locale_sig = next_locale_sig;
            if locale_changed {
                crate::i18n::reload();
                window_geom::set_window_title(&conn, win.window, crate::i18n::tr("NFUA Startup"));
                app.banner_text = AppState::compute_banner(&app.eng);
                app.status_msg = AppState::compute_initial_msg(&app.eng);
                app.relayout_list();
            }
            if theme_changed || locale_changed {
                snap = theme_cache.snapshot().clone();
                let new_light = snap.mode(ThemeTarget::Apps) == ThemeMode::Light;
                text.reload_smoothing();
                if new_light != light {
                    light = new_light;
                    pal = Palette::for_mode(light);
                }
                app.render(&mut surf, &mut text, app_icon.as_ref(), scale, &pal);
                let _ = surf.present(&conn, win.window, gc, win.depth);
            }
        }

        // Idle: block in poll(2) until X input, a theme-file change, a quit signal or the
        // test hook's deadline (0 wakeups/s instead of the old 8 ms sleep loop = 125/s).
        let ev = match conn.poll_for_event() {
            Ok(Some(e)) => e,
            Ok(None) => {
                let _ = conn.flush();
                let theme_fd = theme_watch.as_ref().map(FileWatcher::as_raw_fd);
                let theme_ms = if theme_fd.is_some() {
                    None
                } else {
                    Some(THEME_POLL_MS.saturating_sub(last_theme_poll.elapsed().as_millis() as u64))
                };
                let quit_ms = quit_after
                    .map(|d| d.saturating_duration_since(Instant::now()).as_millis() as u64);
                let timeout_ms = match (theme_ms, quit_ms) {
                    (Some(a), Some(b)) => a.min(b) as i32,
                    (Some(a), None) | (None, Some(a)) => a.min(i32::MAX as u64) as i32,
                    (None, None) => -1,
                };
                if wait_readable(xfd, theme_fd, timeout_ms) {
                    break;
                }
                continue;
            }
            Err(_) => break,
        };

        let mut dirty = false;

        // Drain bursty MotionNotify events (coalesce to latest position for 160 Hz zero flicker!)
        let ev = if matches!(ev, Event::MotionNotify(_)) {
            let mut latest = ev;
            while let Ok(Some(next)) = conn.poll_for_event() {
                if matches!(next, Event::MotionNotify(_)) {
                    latest = next;
                } else {
                    // Process latest motion first, then handle non-motion immediately below
                    if let Event::MotionNotify(m) = latest {
                        if handle_motion(&mut app, &mut cursors, &conn, win.window, (m.event_x as i32, m.event_y as i32), cur_w as i32, scale) {
                            dirty = true;
                        }
                    }
                    latest = next;
                    break;
                }
            }
            latest
        } else {
            ev
        };

        if let Some(ch) = win_scale.on_event(&conn, &ev) {
            let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
            scale = ch.new;
            min_phys_w = ((MIN_W as f32) * scale).round() as u32;
            min_phys_h = ((MIN_H as f32) * scale).round() as u32;
            let mut hints = [0u32; 18];
            hints[0] = 1 << 4; // PMinSize
            hints[5] = min_phys_w;
            hints[6] = min_phys_h;
            let _ = conn.change_property32(
                PropMode::REPLACE,
                win.window,
                AtomEnum::WM_NORMAL_HINTS,
                AtomEnum::WM_SIZE_HINTS,
                &hints,
            );
            icons.clear();
            let icon_px = ((36.0 * scale).round() as u32).clamp(16, 128);
            app_icon = icons.load_any(&["nfua-startup", "autorunstuner.app"], icon_px);
            cursors.release(&conn);
            cursors = CursorManager::new(&conn, screen_num, scale);
            app.list_scroll_y = ((app.list_scroll_y as f32) * ratio).round().max(0.0) as i32;
            app.details_scroll_y = ((app.details_scroll_y as f32) * ratio).round().max(0.0) as i32;
            app.dragging_split = false;
            app.dragging_list_sb = false;
            app.dragging_det_sb = false;
            app.hover = None;
            app.down = None;
            dirty = true;
        }
        match ev {
            Event::Expose(e) if e.window == win.window && e.count == 0 => {
                let _ = surf.present(&conn, win.window, gc, win.depth);
            }
            Event::ConfigureNotify(e) if e.window == win.window => {
                let nw = (e.width as u32).max(min_phys_w);
                let nh = (e.height as u32).max(min_phys_h);
                if nw != cur_w || nh != cur_h {
                    cur_w = nw;
                    cur_h = nh;
                    surf.ensure_size(&conn, cur_w, cur_h);
                    dirty = true;
                }
            }
            Event::FocusIn(_) => {
                if !app.window_focused {
                    app.window_focused = true;
                    dirty = true;
                }
            }
            Event::FocusOut(_) => {
                if app.window_focused {
                    app.window_focused = false;
                    dirty = true;
                }
            }
            Event::LeaveNotify(_) => {
                if app.hover.is_some() {
                    app.hover = None;
                    cursors.set(&conn, win.window, CursorKind::Arrow);
                    dirty = true;
                }
            }
            Event::MotionNotify(m) if m.event == win.window => {
                if handle_motion(
                    &mut app,
                    &mut cursors,
                    &conn,
                    win.window,
                    (m.event_x as i32, m.event_y as i32),
                    cur_w as i32,
                    scale,
                ) {
                    dirty = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == win.window => {
                let x = bp.event_x as i32;
                let y = bp.event_y as i32;
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    let in_list =
                        app.list_view_rect.contains(x, y) || app.list_sb_rect.contains(x, y);
                    let unit = if in_list { ROW_H } else { DETAILS_WHEEL_STEP };
                    let step = if dir > 0 { -unit } else { unit };
                    if step != 0 {
                        if in_list {
                            let vh = ((app.list_view_rect.h as f32) / scale).round() as i32;
                            let max_s = (app.list_content_h - vh).max(0);
                            let next = (app.list_scroll_y + step).clamp(0, max_s);
                            if next != app.list_scroll_y {
                                app.list_scroll_y = next;
                                dirty = true;
                            }
                        } else if app.details_view_rect.contains(x, y) || app.details_sb_rect.contains(x, y) {
                            let vh = ((app.details_view_rect.h as f32) / scale).round() as i32;
                            let max_s = (app.details_content_h - vh).max(0);
                            let next = (app.details_scroll_y + step).clamp(0, max_s);
                            if next != app.details_scroll_y {
                                app.details_scroll_y = next;
                                dirty = true;
                            }
                        }
                    }
                } else if bp.detail == 1 {
                    let hit = app.hit_test(x, y);
                    let was_sf = app.search_focused;
                    app.search_focused = matches!(hit, Some(HitId::SearchBox | HitId::SearchClear));
                    if was_sf != app.search_focused {
                        dirty = true;
                    }
                    match hit {
                        Some(HitId::Splitter) => {
                            app.dragging_split = true;
                        }
                        Some(HitId::ListScrollbar) => {
                            app.dragging_list_sb = true;
                            app.sb_drag_offset = 0;
                            scroll_from_track(&mut app.list_scroll_y, app.list_sb_rect, app.list_content_h, scale, y);
                            dirty = true;
                        }
                        Some(HitId::DetailsScrollbar) => {
                            app.dragging_det_sb = true;
                            app.sb_drag_offset = 0;
                            scroll_from_track(&mut app.details_scroll_y, app.details_sb_rect, app.details_content_h, scale, y);
                            dirty = true;
                        }
                        other => {
                            if app.down != other {
                                app.down = other;
                                dirty = true;
                            }
                        }
                    }
                } else if bp.detail == 3 {
                    // Right-click context menu on a list row
                    if let Some(HitId::Row(iid) | HitId::RowToggle(iid)) = app.hit_test(x, y) {
                        app.selected_id = Some(iid.clone());
                        app.render(&mut surf, &mut text, app_icon.as_ref(), scale, &pal);
                        let _ = surf.present(&conn, win.window, gc, win.depth);

                        let (rx, ry) = (bp.root_x as i32, bp.root_y as i32);
                        let st = app.status.get(&iid);
                        let running_now = st
                            .map(|s| !s.pids.is_empty() || s.active.as_deref() == Some("active"))
                            .unwrap_or(false);
                        let checked = app.ui_state.get(&iid).copied().unwrap_or(false);
                        let it_opt = app.eng.item(&iid).ok().cloned();
                        if let Some(it) = it_opt {
                            let can_run = st.map(|s| s.installed).unwrap_or(true)
                                && !it.oneshot
                                && !matches!(it.kind, ItemKind::KeptOff | ItemKind::DropIn);
                            let mut menu = vec![
                                MenuItem::action(
                                    "toggle",
                                    if checked {
                                        crate::i18n::tr("Turn off at login")
                                    } else {
                                        crate::i18n::tr("Turn on at login")
                                    },
                                ),
                                MenuItem::Separator,
                                MenuItem::action("start", crate::i18n::tr("Start now")).with_enabled(can_run && !running_now),
                                MenuItem::action("stop", crate::i18n::tr("Stop now")).with_enabled(can_run && running_now),
                                MenuItem::action("restart", crate::i18n::tr("Restart now")).with_enabled(can_run && running_now && it.kind != ItemKind::SystemUnit),
                            ];
                            if let Some(ref f) = it.file {
                                if Path::new(f).is_file() {
                                    menu.push(MenuItem::Separator);
                                    menu.push(MenuItem::action("open", crate::i18n::tr("Open .desktop")));
                                }
                            }
                            menu.push(MenuItem::Separator);
                            menu.push(MenuItem::action("about", crate::i18n::tr("About NFUA Startup")));

                            let mut repaint = || {
                                let _ = surf.present(&conn, win.window, gc, win.depth);
                            };
                            let picked = show_context_menu_with_expose(
                                &conn,
                                screen_num,
                                &mut text,
                                &mut icons,
                                &menu,
                                rx,
                                ry,
                                scale,
                                None,
                                Some(light),
                                Some(&mut repaint),
                            );
                            if let Some(act) = picked {
                                match act.as_str() {
                                    "toggle" => {
                                        handle_toggle(&mut app, &iid, !checked, ModalHost { conn: &conn, screen_num, win: win.window, text: &mut text, scale, light }, &mut repaint);
                                    }
                                    "start" | "stop" | "restart" => {
                                        handle_item_action(&mut app, &iid, &act, &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint);
                                    }
                                    "open" => {
                                        if let Some(ref f) = it.file {
                                            open_desktop_file(&mut app, f, ModalHost { conn: &conn, screen_num, win: win.window, text: &mut text, scale, light }, &mut repaint);
                                        }
                                    }
                                    "about" => {
                                        show_about(&conn, screen_num, win.window, &mut text, scale, light, &mut repaint);
                                    }
                                    _ => {}
                                }
                                dirty = true;
                            }
                        }
                    }
                }
            }
            Event::ButtonRelease(br) if br.event == win.window && br.detail == 1 => {
                app.dragging_split = false;
                app.dragging_list_sb = false;
                app.dragging_det_sb = false;
                let x = br.event_x as i32;
                let y = br.event_y as i32;
                let released = app.hit_test(x, y);
                let pressed = app.down.take();
                if pressed.is_some() && pressed == released {
                    let mut repaint = || {
                        let _ = surf.present(&conn, win.window, gc, win.depth);
                    };
                    match released.unwrap() {
                        HitId::Profile(pid) => {
                            handle_apply_profile(&mut app, &pid, &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint);
                        }
                        HitId::UndoProfile => {
                            handle_undo_profile(&mut app, &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint);
                        }
                        HitId::BannerDismiss => {
                            app.banner_text = None;
                            if let Some(tm) = app.eng.cfg.get("last_check").and_then(|v| v.get("time")).cloned() {
                                if let Some(obj) = app.eng.cfg.as_object_mut() {
                                    obj.insert("seen_check".into(), tm);
                                }
                                let _ = app.eng.save_config();
                            }
                        }
                        HitId::SearchClear => {
                            app.search_query.clear();
                            app.list_scroll_y = 0;
                            app.relayout_list();
                        }
                        HitId::Filter(fid) => {
                            app.filter_mode = match fid.as_str() {
                                "enabled" => FilterMode::Enabled,
                                "running" => FilterMode::Running,
                                "heaviest" => FilterMode::Heaviest,
                                _ => FilterMode::All,
                            };
                            app.list_scroll_y = 0;
                            app.relayout_list();
                        }
                        HitId::SortBox => {
                            let mark = |m: SortMode| if app.sort_mode == m { MenuMark::Radio } else { MenuMark::None };
                            let menu = vec![
                                MenuItem::action("category", SortMode::Category.label()).with_mark(mark(SortMode::Category)),
                                MenuItem::action("ram", SortMode::Ram.label()).with_mark(mark(SortMode::Ram)),
                                MenuItem::action("name", SortMode::Name.label()).with_mark(mark(SortMode::Name)),
                            ];
                            let (ox, oy) = conn
                                .translate_coordinates(win.window, win.root, app.sort_rect.x as i16, (app.sort_rect.y + app.sort_rect.h) as i16)
                                .ok()
                                .and_then(|c| c.reply().ok())
                                .map(|r| (r.dst_x as i32, r.dst_y as i32))
                                .unwrap_or((br.root_x as i32, br.root_y as i32));
                            if let Some(pick) = show_context_menu_with_expose(
                                &conn,
                                screen_num,
                                &mut text,
                                &mut icons,
                                &menu,
                                ox,
                                oy,
                                scale,
                                None,
                                Some(light),
                                Some(&mut repaint),
                            ) {
                                app.sort_mode = match pick.as_str() {
                                    "ram" => SortMode::Ram,
                                    "name" => SortMode::Name,
                                    _ => SortMode::Category,
                                };
                                app.list_scroll_y = 0;
                                app.relayout_list();
                            }
                        }
                        HitId::GroupHead(g) => {
                            if app.search_query.trim().is_empty() && app.filter_mode == FilterMode::All {
                                if !app.collapsed.remove(&g) {
                                    app.collapsed.insert(g);
                                }
                                app.relayout_list();
                            }
                        }
                        HitId::RowToggle(iid) => {
                            if app.selected_id.as_deref() != Some(iid.as_str()) {
                                app.selected_id = Some(iid.clone());
                                app.details_scroll_y = 0;
                            }
                            let cur = app.ui_state.get(&iid).copied().unwrap_or(false);
                            handle_toggle(&mut app, &iid, !cur, ModalHost { conn: &conn, screen_num, win: win.window, text: &mut text, scale, light }, &mut repaint);
                        }
                        HitId::Row(iid) => {
                            let is_dbl = app.last_click_id.as_deref() == Some(iid.as_str())
                                && app.last_click_at.elapsed() <= Duration::from_millis(400);
                            app.last_click_id = Some(iid.clone());
                            app.last_click_at = Instant::now();
                            if app.selected_id.as_deref() != Some(iid.as_str()) {
                                app.selected_id = Some(iid.clone());
                                app.details_scroll_y = 0;
                            }
                            if is_dbl {
                                let cur = app.ui_state.get(&iid).copied().unwrap_or(false);
                                handle_toggle(&mut app, &iid, !cur, ModalHost { conn: &conn, screen_num, win: win.window, text: &mut text, scale, light }, &mut repaint);
                            }
                        }
                        HitId::ActionStart => {
                            if let Some(iid) = app.selected_id.clone() {
                                handle_item_action(&mut app, &iid, "start", &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint);
                            }
                        }
                        HitId::ActionStop => {
                            if let Some(iid) = app.selected_id.clone() {
                                handle_item_action(&mut app, &iid, "stop", &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint);
                            }
                        }
                        HitId::ActionRestart => {
                            if let Some(iid) = app.selected_id.clone() {
                                handle_item_action(&mut app, &iid, "restart", &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint);
                            }
                        }
                        HitId::OpenFile(path) => {
                            open_desktop_file(&mut app, &path, ModalHost { conn: &conn, screen_num, win: win.window, text: &mut text, scale, light }, &mut repaint);
                        }
                        HitId::RestoreDefaults => {
                            let ch = app.eng.restore_defaults_changes();
                            handle_save(&mut app, false, Some(ch), true, &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint);
                        }
                        HitId::History => {
                            show_history(&app, ModalHost { conn: &conn, screen_num, win: win.window, text: &mut text, scale, light }, &mut repaint);
                        }
                        HitId::Discard => {
                            app.ui_state = app.disk.clone();
                            app.relayout_list();
                        }
                        HitId::Save => {
                            handle_save(&mut app, false, None, false, &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint);
                        }
                        HitId::SaveApply => {
                            handle_save(&mut app, true, None, false, &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint);
                        }
                        HitId::Close
                            if confirm_close(&mut app, &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint) =>
                        {
                            running = false;
                        }
                        _ => {}
                    }
                    dirty = true;
                } else if pressed.is_some() {
                    dirty = true;
                }
            }
            Event::KeyPress(kp) if kp.event == win.window => {
                let ctrl = kp.state.contains(KeyButMask::CONTROL);
                let shift = kp.state.contains(KeyButMask::SHIFT);
                let base_sym = keys.group0_keysym(kp.detail);
                let mut repaint = || {
                    let _ = surf.present(&conn, win.window, gc, win.depth);
                };

                if ctrl && (base_sym == b's' as u32 || base_sym == b'S' as u32) {
                    handle_save(&mut app, false, None, false, &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint);
                    dirty = true;
                } else if ctrl && (base_sym == b'f' as u32 || base_sym == b'F' as u32) {
                    app.search_focused = true;
                    dirty = true;
                } else if base_sym == XK_F5 {
                    app.refresh();
                    app.status_msg = crate::i18n::tr("Refreshed startup state.").into();
                    dirty = true;
                } else if base_sym == XK_F1 {
                    if shift {
                        show_about(&conn, screen_num, win.window, &mut text, scale, light, &mut repaint);
                    } else {
                        dialogs::show_shortcuts_dialog(
                            &conn,
                            screen_num,
                            win.window,
                            &mut text,
                            scale,
                            light,
                            crate::i18n::tr("Keyboard Shortcuts"),
                            &[
                                (crate::i18n::tr("Navigation"), &[
                                    (crate::i18n::tr("Up / Down / J / K"), crate::i18n::tr("Move selection")),
                                    (crate::i18n::tr("Home / End"), crate::i18n::tr("Jump to first / last item")),
                                    (crate::i18n::tr("Space"), crate::i18n::tr("Toggle selected item")),
                                ]),
                                (crate::i18n::tr("Actions"), &[
                                    (crate::i18n::tr("Ctrl+S"), crate::i18n::tr("Save pending changes")),
                                    (crate::i18n::tr("Ctrl+F"), crate::i18n::tr("Focus search box")),
                                    (crate::i18n::tr("F5"), crate::i18n::tr("Refresh inventory and live memory")),
                                    (crate::i18n::tr("Esc"), crate::i18n::tr("Clear search or close window")),
                                    (crate::i18n::tr("F1 / Shift+F1"), crate::i18n::tr("Keyboard shortcuts / About")),
                                ]),
                            ],
                            &mut repaint,
                        );
                    }
                    dirty = true;
                } else if base_sym == XK_ESCAPE {
                    if app.search_focused && !app.search_query.is_empty() {
                        app.search_query.clear();
                        app.list_scroll_y = 0;
                        app.relayout_list();
                        dirty = true;
                    } else if confirm_close(&mut app, &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint) {
                        running = false;
                    }
                } else if app.search_focused && base_sym != XK_UP && base_sym != XK_DOWN {
                    // Up / Down fall through to the list below, so the filtered results can be
                    // walked straight from the search box.
                    if base_sym == XK_BACKSPACE {
                        if app.search_query.pop().is_some() {
                            app.list_scroll_y = 0;
                            app.relayout_list();
                            dirty = true;
                        }
                    } else if ctrl && (base_sym == b'a' as u32 || base_sym == b'u' as u32) {
                        app.search_query.clear();
                        app.list_scroll_y = 0;
                        app.relayout_list();
                        dirty = true;
                    } else if !ctrl {
                        if let Some(ch) = tkeys.char_for(Some(&conn), kp.detail, kp.state) {
                            app.search_query.push(ch);
                            app.list_scroll_y = 0;
                            app.relayout_list();
                            dirty = true;
                        }
                    }
                } else {
                    let row_ids: Vec<String> = app
                        .layout_rows
                        .iter()
                        .filter_map(|r| match r {
                            LayoutRow::Item { id, .. } => Some(id.clone()),
                            _ => None,
                        })
                        .collect();
                    if !row_ids.is_empty() {
                        let cur_idx = app
                            .selected_id
                            .as_ref()
                            .and_then(|s| row_ids.iter().position(|id| id == s));
                        if base_sym == XK_DOWN || base_sym == b'j' as u32 {
                            let next = cur_idx.map(|i| (i + 1).min(row_ids.len() - 1)).unwrap_or(0);
                            app.selected_id = Some(row_ids[next].clone());
                            app.details_scroll_y = 0;
                            app.ensure_selected_visible(scale);
                            dirty = true;
                        } else if base_sym == XK_UP || base_sym == b'k' as u32 {
                            let next = cur_idx.map(|i| i.saturating_sub(1)).unwrap_or(0);
                            app.selected_id = Some(row_ids[next].clone());
                            app.details_scroll_y = 0;
                            app.ensure_selected_visible(scale);
                            dirty = true;
                        } else if base_sym == XK_HOME {
                            app.selected_id = Some(row_ids[0].clone());
                            app.details_scroll_y = 0;
                            app.ensure_selected_visible(scale);
                            dirty = true;
                        } else if base_sym == XK_END {
                            app.selected_id = Some(row_ids[row_ids.len() - 1].clone());
                            app.details_scroll_y = 0;
                            app.ensure_selected_visible(scale);
                            dirty = true;
                        } else if base_sym == XK_SPACE {
                            if let Some(iid) = app.selected_id.clone() {
                                let cur = app.ui_state.get(&iid).copied().unwrap_or(false);
                                handle_toggle(&mut app, &iid, !cur, ModalHost { conn: &conn, screen_num, win: win.window, text: &mut text, scale, light }, &mut repaint);
                                dirty = true;
                            }
                        }
                    }
                }
            }
            Event::MappingNotify(_) => {
                // Layouts added or changed at runtime (e.g. `us` -> `us,ua`): re-read the keymap.
                keys = PhysicalKeys::from_connection(&conn);
                tkeys = TextKeymap::from_connection(&conn);
            }
            Event::ClientMessage(cm)
                if cm.window == win.window
                    && cm.type_ == win.wm_protocols
                    && cm.data.as_data32()[0] == win.wm_delete_window =>
            {
                let mut repaint = || {
                    let _ = surf.present(&conn, win.window, gc, win.depth);
                };
                if confirm_close(&mut app, &conn, screen_num, win.window, &mut text, &mut cursors, scale, light, &mut repaint) {
                    running = false;
                }
            }
            _ => {}
        }

        if dirty && running {
            app.render(&mut surf, &mut text, app_icon.as_ref(), scale, &pal);
            let _ = surf.present(&conn, win.window, gc, win.depth);
        }
    }

    // Persist outer window geometry cleanly on close
    if let Some(ref st) = store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window) {
            let maxd = window_geom::is_maximized(&conn, win.window);
            let _ = st.save("main", SavedGeom::new(ox, oy, ow, oh, maxd, scale));
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    let _ = ModMask::CONTROL;
    Ok(0)
}

fn handle_motion(
    app: &mut AppState,
    cursors: &mut CursorManager,
    conn: &RustConnection,
    win: Window,
    pos: (i32, i32),
    win_w: i32,
    scale: f32,
) -> bool {
    let (x, y) = pos;
    if app.dragging_split && win_w > 0 {
        app.split_ratio = (x as f32 / win_w as f32).clamp(0.32, 0.75);
        cursors.set(conn, win, CursorKind::ResizeEW);
        return true;
    }
    if app.dragging_list_sb {
        scroll_from_track(&mut app.list_scroll_y, app.list_sb_rect, app.list_content_h, scale, y);
        return true;
    }
    if app.dragging_det_sb {
        scroll_from_track(&mut app.details_scroll_y, app.details_sb_rect, app.details_content_h, scale, y);
        return true;
    }
    let hit = app.hit_test(x, y);
    let kind = match hit {
        Some(HitId::Splitter) => CursorKind::ResizeEW,
        Some(HitId::SearchBox) => CursorKind::Text,
        Some(
            HitId::Profile(_)
            | HitId::Filter(_)
            | HitId::SortBox
            | HitId::SearchClear
            | HitId::GroupHead(_)
            | HitId::RowToggle(_)
            | HitId::UndoProfile
            | HitId::BannerDismiss
            | HitId::ActionStart
            | HitId::ActionStop
            | HitId::ActionRestart
            | HitId::OpenFile(_)
            | HitId::RestoreDefaults
            | HitId::History
            | HitId::Discard
            | HitId::Save
            | HitId::SaveApply
            | HitId::Close,
        ) => CursorKind::Pointer,
        _ => CursorKind::Arrow,
    };
    cursors.set(conn, win, kind);
    if hit != app.hover {
        app.hover = hit;
        true
    } else {
        false
    }
}

fn scroll_from_track(scroll_y: &mut i32, sb: Rect, content_h_log: i32, scale: f32, py: i32) {
    let view_h_log = ((sb.h as f32) / scale).round() as i32;
    let max_s = (content_h_log - view_h_log).max(0);
    if max_s == 0 || sb.h <= 0 {
        *scroll_y = 0;
        return;
    }
    let frac = ((py - sb.y) as f64 / sb.h as f64).clamp(0.0, 1.0);
    *scroll_y = (frac * max_s as f64).round() as i32;
}

fn handle_toggle(
    app: &mut AppState,
    iid: &str,
    on: bool,
    host: ModalHost<'_>,
    repaint: &mut dyn FnMut(),
) {
    let ModalHost {
        conn,
        screen_num,
        win,
        text,
        scale,
        light,
    } = host;
    let Ok(it) = app.eng.item(iid).cloned() else {
        return;
    };
    if !app.status.get(iid).map(|s| s.installed).unwrap_or(true) {
        return;
    }
    if !on && (it.essential || it.confirm.is_some()) && app.disk.get(iid).copied().unwrap_or(false) {
        let pal = Palette::for_mode(light);
        let name_disp = crate::i18n::item_name(&it);
        let first = crate::i18n::item_confirm(&it)
            .map(std::borrow::Cow::into_owned)
            .unwrap_or_else(|| {
                crate::i18n::tr("{0} is marked essential.").replace("{0}", &name_disp)
            });
        let title = if it.essential {
            crate::i18n::tr("Turn off an essential item?").to_string()
        } else {
            crate::i18n::tr("Turn off {0}?").replace("{0}", &name_disp)
        };
        let lines = vec![
            ModalLine { text: first, color: pal.text, bold: true },
            ModalLine { text: crate::i18n::item_off_means(&it).into_owned(), color: pal.dim, bold: false },
            ModalLine { text: crate::i18n::tr("Turn it off anyway?").into(), color: pal.text, bold: false },
        ];
        if show_rich_confirm(
            ModalHost { conn, screen_num, win, text, scale, light },
            &title,
            &lines,
            &[crate::i18n::tr("Turn off"), crate::i18n::tr("Keep it on")],
            1,
            repaint,
        ) != Some(0)
        {
            return;
        }
    }
    app.ui_state.insert(iid.to_string(), on);
    app.relayout_list();
}

#[allow(clippy::too_many_arguments)]
fn handle_item_action(
    app: &mut AppState,
    iid: &str,
    action: &str,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    text: &mut TextEngine,
    cursors: &mut CursorManager,
    scale: f32,
    light: bool,
    repaint: &mut dyn FnMut(),
) {
    let Ok(it) = app.eng.item(iid).cloned() else {
        return;
    };
    let pal = Palette::for_mode(light);
    let name_disp = crate::i18n::item_name(&it).into_owned();
    if matches!(action, "stop" | "restart")
        && (it.essential || it.confirm.is_some() || it.closes_windows || it.warn.is_some())
    {
        let title_verb = if action == "stop" {
            crate::i18n::tr("Stop")
        } else {
            crate::i18n::tr("Restart")
        };
        let q_line = if action == "stop" {
            crate::i18n::tr("Stop {0} now?").replace("{0}", &name_disp)
        } else {
            crate::i18n::tr("Restart {0} now?").replace("{0}", &name_disp)
        };
        let mut lines = vec![ModalLine {
            text: q_line,
            color: pal.text,
            bold: true,
        }];
        if it.essential || it.confirm.is_some() {
            let txt = crate::i18n::item_confirm(&it)
                .map(std::borrow::Cow::into_owned)
                .unwrap_or_else(|| {
                    crate::i18n::tr("{0} is marked essential.").replace("{0}", &name_disp)
                });
            lines.push(ModalLine {
                text: txt,
                color: pal.amber,
                bold: false,
            });
        }
        if it.closes_windows {
            lines.push(ModalLine {
                text: crate::i18n::tr("Stopping it now closes its open windows.").into(),
                color: pal.amber,
                bold: false,
            });
        }
        if let Some(w) = crate::i18n::item_warn(&it) {
            lines.push(ModalLine {
                text: format!("⚠ {w}"),
                color: pal.amber,
                bold: false,
            });
        }
        let title = format!("{title_verb} {name_disp}");
        if show_rich_confirm(
            ModalHost { conn, screen_num, win, text, scale, light },
            &title,
            &lines,
            &[title_verb, crate::i18n::tr("Cancel")],
            1,
            repaint,
        ) != Some(0)
        {
            return;
        }
    }
    cursors.set(conn, win, CursorKind::Wait);
    let msg = match action {
        "start" => app.eng.start_now(&it),
        "stop" => app.eng.stop_now(&it, true),
        _ => app.eng.restart_now(&it),
    };
    app.refresh();
    let msg_tr = crate::i18n::tr_dyn(&msg);
    app.status_msg = format!("{name_disp}: {msg_tr}.");
    cursors.set(conn, win, CursorKind::Arrow);
}

#[allow(clippy::too_many_arguments)]
fn handle_save(
    app: &mut AppState,
    mut live: bool,
    changes_opt: Option<Vec<(String, bool)>>,
    defaults: bool,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    text: &mut TextEngine,
    cursors: &mut CursorManager,
    scale: f32,
    light: bool,
    repaint: &mut dyn FnMut(),
) -> bool {
    let changes = changes_opt.unwrap_or_else(|| app.pending());
    if changes.is_empty() && !defaults {
        return false;
    }
    let pal = Palette::for_mode(light);
    let mut lines = app.change_lines(&changes, live, &pal);
    let has_amber = lines.iter().any(|l| l.color == pal.amber);
    let needs_ask = defaults || has_amber || (live && !changes.is_empty());
    if needs_ask {
        let title = if defaults {
            crate::i18n::tr("Restore defaults")
        } else if live {
            crate::i18n::tr("Save & Apply")
        } else {
            crate::i18n::tr("Save")
        };
        if defaults {
            lines.insert(
                0,
                ModalLine {
                    text: if !changes.is_empty() {
                        crate::i18n::tr("Back to how the projects installed them:").into()
                    } else {
                        crate::i18n::tr("Everything is already as the projects installed it. Saved choices will be forgotten, so later project installs decide again.").into()
                    },
                    color: pal.text,
                    bold: false,
                },
            );
        }
        let btns: Vec<&str> = if defaults {
            vec![
                crate::i18n::tr("Restore"),
                crate::i18n::tr("Restore and apply now"),
                crate::i18n::tr("Cancel"),
            ]
        } else if live {
            vec![crate::i18n::tr("Apply now"), crate::i18n::tr("Cancel")]
        } else {
            vec![crate::i18n::tr("Save"), crate::i18n::tr("Cancel")]
        };
        let choice = show_rich_confirm(ModalHost { conn, screen_num, win, text, scale, light }, title, &lines, &btns, 0, repaint);
        match choice {
            None => return false,
            Some(c) if c == btns.len() - 1 => return false,
            Some(1) if defaults => live = true,
            _ => {}
        }
    }

    cursors.set(conn, win, CursorKind::Wait);
    let rep = if defaults {
        app.eng.restore_defaults(live)
    } else {
        app.eng.apply(&changes, live)
    };
    app.sync_after_apply(&rep);
    cursors.set(conn, win, CursorKind::Arrow);

    let failed: Vec<ModalLine> = rep
        .iter()
        .filter(|(_, m)| m.starts_with("failed"))
        .map(|(i, m)| {
            let item_disp = app
                .eng
                .item(i)
                .map(|it| crate::i18n::item_name(it).into_owned())
                .unwrap_or_else(|_| app.eng.name_of(i).to_string());
            ModalLine {
                text: format!("{item_disp}: {}", crate::i18n::tr_dyn(m)),
                color: pal.red,
                bold: false,
            }
        })
        .collect();
    if !failed.is_empty() {
        let _ = show_rich_confirm(
            ModalHost { conn, screen_num, win, text, scale, light },
            crate::i18n::tr("Some changes failed"),
            &failed,
            &[crate::i18n::tr("OK")],
            0,
            repaint,
        );
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn handle_apply_profile(
    app: &mut AppState,
    name: &str,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    text: &mut TextEngine,
    cursors: &mut CursorManager,
    scale: f32,
    light: bool,
    repaint: &mut dyn FnMut(),
) {
    let pal = Palette::for_mode(light);
    if !app.pending().is_empty() {
        let _ = show_rich_confirm(
            ModalHost { conn, screen_num, win, text, scale, light },
            crate::i18n::tr("Session profile"),
            &[ModalLine {
                text: crate::i18n::tr("Save or discard your unsaved changes first.").into(),
                color: pal.text,
                bold: false,
            }],
            &[crate::i18n::tr("OK")],
            0,
            repaint,
        );
        return;
    }
    let prof_title = crate::i18n::profile_title_tr(name, profiles::title(name));
    let changes = profiles::changes_for(&mut app.eng, name, None);
    if changes.is_empty() {
        let msg = crate::i18n::tr("{0} is already in place: nothing to change.")
            .replace("{0}", &prof_title);
        let _ = show_rich_confirm(
            ModalHost { conn, screen_num, win, text, scale, light },
            crate::i18n::tr("Session profile"),
            &[ModalLine {
                text: msg,
                color: pal.text,
                bold: false,
            }],
            &[crate::i18n::tr("OK")],
            0,
            repaint,
        );
        return;
    }
    let fp = profiles::footprints(&mut app.eng, Some(&app.status));
    let est = profiles::estimate(&mut app.eng, name, Some(&fp), None);
    let mut lines = app.change_lines(&changes, false, &pal);
    let tgt = est
        .target_mb
        .map(|t| crate::i18n::format_profile_target(t, est.mb < t as i64))
        .unwrap_or_default();
    lines.insert(
        0,
        ModalLine {
            text: crate::i18n::format_profile_switch_desc(&prof_title, est.mb, &tgt),
            color: pal.text,
            bold: false,
        },
    );
    if let Some(pdef) = profiles::get(name) {
        for &note in pdef.notes {
            lines.push(ModalLine {
                text: crate::i18n::profile_note_tr(note).into_owned(),
                color: pal.dim2,
                bold: false,
            });
        }
    }
    for (iid, ls) in profiles::asks(&app.eng, &changes) {
        if let Ok(it) = app.eng.item(&iid) {
            if it.essential || it.confirm.is_some() {
                let warn_msg = if let Some(c) = crate::i18n::item_confirm(it) {
                    c.into_owned()
                } else if let Some(w) = crate::i18n::item_warn(it) {
                    w.into_owned()
                } else {
                    ls.join(" ")
                };
                lines.push(ModalLine {
                    text: format!("⚠ {warn_msg}"),
                    color: pal.amber,
                    bold: false,
                });
            }
        }
    }
    let title = crate::i18n::tr("Apply {0}").replace("{0}", &prof_title);
    if show_rich_confirm(
        ModalHost { conn, screen_num, win, text, scale, light },
        &title,
        &lines,
        &[crate::i18n::tr("Apply"), crate::i18n::tr("Cancel")],
        1,
        repaint,
    ) != Some(0)
    {
        return;
    }
    cursors.set(conn, win, CursorKind::Wait);
    match profiles::apply(&mut app.eng, name, false) {
        Ok((rep, _)) => app.sync_after_apply(&rep),
        Err(err) => {
            app.status_msg =
                crate::i18n::tr("Failed: {0}").replace("{0}", &crate::i18n::tr_dyn(&err));
        }
    }
    cursors.set(conn, win, CursorKind::Arrow);
}

#[allow(clippy::too_many_arguments)]
fn handle_undo_profile(
    app: &mut AppState,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    text: &mut TextEngine,
    cursors: &mut CursorManager,
    scale: f32,
    light: bool,
    repaint: &mut dyn FnMut(),
) {
    let pal = Palette::for_mode(light);
    if !app.pending().is_empty() {
        let _ = show_rich_confirm(
            ModalHost { conn, screen_num, win, text, scale, light },
            crate::i18n::tr("Undo profile"),
            &[ModalLine {
                text: crate::i18n::tr("Save or discard your unsaved changes first.").into(),
                color: pal.text,
                bold: false,
            }],
            &[crate::i18n::tr("OK")],
            0,
            repaint,
        );
        return;
    }
    let (last, changes) = match profiles::plan_undo(&mut app.eng) {
        Ok(v) => v,
        Err(err) => {
            let _ = show_rich_confirm(
                ModalHost { conn, screen_num, win, text, scale, light },
                crate::i18n::tr("Undo profile"),
                &[ModalLine {
                    text: crate::i18n::tr_dyn(&err).into_owned(),
                    color: pal.text,
                    bold: false,
                }],
                &[crate::i18n::tr("OK")],
                0,
                repaint,
            );
            return;
        }
    };
    let mut lines = app.change_lines(&changes, false, &pal);
    let prof_name = last.get("profile").and_then(|v| v.as_str()).unwrap_or("");
    let tm = last.get("time").and_then(|v| v.as_str()).unwrap_or("");
    let prof_title = crate::i18n::profile_title_tr(prof_name, profiles::title(prof_name));
    lines.insert(
        0,
        ModalLine {
            text: crate::i18n::format_profile_undo_desc(&prof_title, tm, changes.len()),
            color: pal.text,
            bold: false,
        },
    );
    for (iid, ls) in profiles::asks(&app.eng, &changes) {
        if let Ok(it) = app.eng.item(&iid) {
            if it.essential || it.confirm.is_some() {
                let warn_msg = if let Some(c) = crate::i18n::item_confirm(it) {
                    c.into_owned()
                } else if let Some(w) = crate::i18n::item_warn(it) {
                    w.into_owned()
                } else {
                    ls.join(" ")
                };
                lines.push(ModalLine {
                    text: format!("⚠ {warn_msg}"),
                    color: pal.amber,
                    bold: false,
                });
            }
        }
    }
    if show_rich_confirm(
        ModalHost { conn, screen_num, win, text, scale, light },
        crate::i18n::tr("Undo profile"),
        &lines,
        &[crate::i18n::tr("Undo"), crate::i18n::tr("Cancel")],
        0,
        repaint,
    ) != Some(0)
    {
        return;
    }
    cursors.set(conn, win, CursorKind::Wait);
    match profiles::undo(&mut app.eng, false) {
        Ok((rep, _, _)) => app.sync_after_apply(&rep),
        Err(err) => {
            app.status_msg =
                crate::i18n::tr("Failed: {0}").replace("{0}", &crate::i18n::tr_dyn(&err));
        }
    }
    cursors.set(conn, win, CursorKind::Arrow);
}

fn show_history(app: &AppState, host: ModalHost<'_>, repaint: &mut dyn FnMut()) {
    let ModalHost {
        conn,
        screen_num,
        win,
        text,
        scale,
        light,
    } = host;
    let pal = Palette::for_mode(light);
    let mut lines = Vec::new();
    if let Some(evs) = app.eng.cfg.get("events").and_then(|v| v.as_array()) {
        let start = evs.len().saturating_sub(25);
        for ev in evs[start..].iter().rev() {
            let tm = ev.get("time").and_then(|v| v.as_str()).unwrap_or("");
            let short = if tm.len() >= 16 { &tm[5..16] } else { tm };
            let txt = ev.get("text").and_then(|v| v.as_str()).unwrap_or("");
            lines.push(ModalLine {
                text: format!("{short}  {txt}"),
                color: pal.dim,
                bold: false,
            });
        }
    }
    if lines.is_empty() {
        lines.push(ModalLine {
            text: crate::i18n::tr("Nothing changed through NFUA Startup yet.").into(),
            color: pal.dim,
            bold: false,
        });
    }
    let bk = app
        .eng
        .p
        .backups
        .to_string_lossy()
        .replace(&*app.eng.p.home.to_string_lossy(), "~");
    let backup_note = crate::i18n::tr(
        "Every changed file is backed up first: {0} (first copies in originals/).",
    )
    .replace("{0}", &bk);
    lines.push(ModalLine {
        text: backup_note,
        color: pal.dim2,
        bold: false,
    });
    let _ = show_rich_confirm(
        ModalHost { conn, screen_num, win, text, scale, light },
        crate::i18n::tr("History"),
        &lines,
        &[crate::i18n::tr("Close")],
        0,
        repaint,
    );
}

#[allow(clippy::too_many_arguments)]
fn confirm_close(
    app: &mut AppState,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    text: &mut TextEngine,
    cursors: &mut CursorManager,
    scale: f32,
    light: bool,
    repaint: &mut dyn FnMut(),
) -> bool {
    let pending = app.pending();
    if pending.is_empty() {
        return true;
    }
    let desc = crate::i18n::format_unsaved_desc(pending.len());
    match dialogs::show_unsaved_changes_dialog(conn, screen_num, win, text, scale, light, &desc, repaint) {
        UnsavedChoice::Save => {
            handle_save(app, false, None, false, conn, screen_num, win, text, cursors, scale, light, repaint);
            app.pending().is_empty()
        }
        UnsavedChoice::DontSave => true,
        UnsavedChoice::Cancel => false,
    }
}

fn show_about(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    repaint: &mut dyn FnMut(),
) {
    dialogs::show_about_dialog(
        conn,
        screen_num,
        win,
        text,
        scale,
        light,
        &AboutInfo {
            app_name: crate::i18n::tr("NFUA Startup"),
            version: env!("CARGO_PKG_VERSION"),
            summary: crate::i18n::tr("Manage NFUA OS login items, session profiles (Full, Balanced, Lite, Headless), and live startup memory."),
            bullets: &[
                crate::i18n::tr("Reversible XDG autostart, systemd user/system unit, and kept-off override management"),
                crate::i18n::tr("Real-time PSS memory badges and hardware-aware session profile recommendations"),
                crate::i18n::tr("Zero-flicker 200% HiDPI native X11 rendering with Dark and Light theme sync"),
            ],
            shortcuts: &[
                (crate::i18n::tr("Ctrl+S"), crate::i18n::tr("Save pending changes")),
                (crate::i18n::tr("Ctrl+F"), crate::i18n::tr("Focus search box")),
                (crate::i18n::tr("Space"), crate::i18n::tr("Toggle selected item")),
                (crate::i18n::tr("F5"), crate::i18n::tr("Refresh inventory")),
                (crate::i18n::tr("F1"), crate::i18n::tr("Show keyboard shortcuts")),
            ],
            footer: crate::i18n::tr("NFUA OS"),
        },
        repaint,
    );
}

fn modal_scrollbar_geom(
    pad_x: i32,
    body_w: i32,
    view_top: i32,
    view_h: i32,
    content_h: i32,
    scroll_y: i32,
    scale: f32,
) -> Option<nfua_common_rs::scrollbar::VScrollbar> {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let sx = pad_x + body_w + s(4);
    let sw = s(SCROLL_W);
    nfua_common_rs::scrollbar::VScrollbar::compute(
        sx,
        view_top,
        sw,
        view_h,
        view_h,
        content_h,
        scroll_y,
        s(24),
        sw.max(s(14)),
    )
}

#[cfg(test)]
mod search_tests {
    use super::search_matches;

    #[test]
    fn search_folds_ukrainian_case() {
        // Regression: the filter used `to_ascii_lowercase`, so Cyrillic never case-folded.
        assert!(search_matches("Мої нотатки /usr/bin/true", "МОЇ"));
        assert!(search_matches("Мої нотатки", "нот"));
        assert!(search_matches("ҐАНОК Єдиний", "ґанок єд"));
        assert!(!search_matches("Мої нотатки", "мой"));
    }

    #[test]
    fn long_query_shows_its_tail() {
        use super::tail_that_fits;
        // Regression: a long query drew from its start and hid what was being typed.
        let fits5 = |t: &str| t.chars().count() <= 5;
        assert_eq!(tail_that_fits("sync", fits5), "sync");
        assert_eq!(tail_that_fits("averylongquery", fits5), "query");
        // Multi-byte Cyrillic is cut on char boundaries only.
        assert_eq!(tail_that_fits("мої нотатки", fits5), "татки");
        assert_eq!(tail_that_fits("abc", |_| false), "");
    }

    #[test]
    fn search_latin_and_empty_query() {
        assert!(search_matches("Sync Agent third-party-sync.desktop", "SYNC"));
        assert!(search_matches("anything", "   "));
        assert!(!search_matches("Sync Agent", "taskbar"));
    }
}

#[cfg(test)]
mod render_chaos_tests {
    //! Tiny / odd window sizes must never panic the layout (negative widths, `clamp` with
    //! `min > max`, empty lists). The render runs in a child copy of this test binary so the
    //! sandbox environment never leaks into the other tests of this process.
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const CHILD_FLAG: &str = "NFUA_STARTUP_RENDER_CHAOS_CHILD";

    #[test]
    fn tiny_windows_render_without_panic() {
        if env::var_os(CHILD_FLAG).is_some() {
            return render_all_sizes();
        }
        let root = std::env::temp_dir().join(format!("nfua-startup-render-chaos-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dirs = ["home", "cfg", "data", "cache", "run", "fakebin", "projects", "sysroot/proc"];
        for d in dirs {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let _ = fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700));
        for tool in ["systemctl", "systemd-run"] {
            let p = root.join("fakebin").join(tool);
            fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .args(["--exact", "ui::render_chaos_tests::tiny_windows_render_without_panic", "--nocapture"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("cfg"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_CURRENT_DESKTOP", "XFCE")
            .env("NFUA_STARTUP_SANDBOX", "render-chaos")
            .env("NFUA_STARTUP_FAKE_BIN", root.join("fakebin"))
            .env("NFUA_STARTUP_PROJECTS", root.join("projects"))
            .env("NFUA_STARTUP_SYSROOT", root.join("sysroot"))
            .env(CHILD_FLAG, "1")
            .output()
            .unwrap();
        let _ = fs::remove_dir_all(&root);
        assert!(
            out.status.success(),
            "child render failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn render_all_sizes() {
        let Some(mut text) = TextEngine::new(None) else {
            return; // no fontconfig on this machine: nothing to draw with
        };
        let eng = Engine::new(false).expect("sandbox engine");
        let mut app = AppState::new(eng);
        app.selected_id = app.eng.items.first().map(|it| it.id.clone());
        for &(light, scale) in &[(false, 1.0f32), (true, 2.0), (false, 1.5)] {
            let pal = Palette::for_mode(light);
            for &(w, h) in &[(1u32, 1u32), (8, 8), (40, 30), (120, 80), (300, 200), (640, 120), (900, 600)] {
                for q in ["", "zzz-no-match", "мої нотатки дуже довгий запит для пошуку"] {
                    app.search_query = q.into();
                    app.list_scroll_y = i32::MAX / 4;
                    app.details_scroll_y = i32::MAX / 4;
                    app.relayout_list();
                    let mut surf = ShmSurface::new_offscreen(w, h);
                    app.render(&mut surf, &mut text, None, scale, &pal);
                    assert!(app.list_scroll_y >= 0 && app.details_scroll_y >= 0);
                }
            }
        }

        // Verify Ukrainian localization renders cleanly without button/pill overlap across narrow and default widths
        struct LocaleReset(&'static str);
        impl Drop for LocaleReset {
            fn drop(&mut self) {
                let _ = nfua_common_rs::i18n::set_active_locale(self.0);
            }
        }
        let prev_loc = nfua_common_rs::i18n::current_locale();
        let _loc_reset = LocaleReset(prev_loc);
        app.search_query.clear();
        app.relayout_list();
        let pal = Palette::for_mode(false);
        let _ = nfua_common_rs::i18n::set_active_locale("en");
        let mut surf_en = ShmSurface::new_offscreen(2160, 1400);
        app.render(&mut surf_en, &mut text, None, 2.0, &pal);

        let _ = nfua_common_rs::i18n::set_active_locale("uk");
        app.relayout_list();
        for &(w, h) in &[(1440u32, 920u32), (2160u32, 1400u32)] {
            let mut surf_uk = ShmSurface::new_offscreen(w, h);
            app.render(&mut surf_uk, &mut text, None, 2.0, &pal);
            if (w, h) == (2160, 1400) {
                assert_ne!(surf_en.pixels(), surf_uk.pixels());
            }
            let rects: Vec<&Rect> = app
                .hits
                .iter()
                .filter(|(_, id)| {
                    matches!(
                        id,
                        HitId::Profile(_)
                            | HitId::UndoProfile
                            | HitId::SearchBox
                            | HitId::Filter(_)
                            | HitId::SortBox
                            | HitId::RestoreDefaults
                            | HitId::History
                            | HitId::Discard
                            | HitId::Save
                            | HitId::SaveApply
                            | HitId::Close
                    )
                })
                .map(|(r, _)| r)
                .collect();
            for i in 0..rects.len() {
                for j in (i + 1)..rects.len() {
                    let (a, b) = (rects[i], rects[j]);
                    let ox = a.x < b.x + b.w && b.x < a.x + a.w;
                    let oy = a.y < b.y + b.h && b.y < a.y + a.h;
                    assert!(!(ox && oy), "uk rects overlap at {w}x{h}: {a:?} vs {b:?}");
                }
            }
        }
    }

    #[test]
    fn test_modal_scrollbar_supports_thumb_drag_and_track_jump() {
        for scale in [1.0f32, 1.5, 2.0] {
            assert!(modal_scrollbar_geom(16, 400, 16, 300, 300, 0, scale).is_none());
            let sb = modal_scrollbar_geom(16, 400, 16, 300, 900, 0, scale).expect("modal scrollbar");
            assert_eq!(sb.max_scroll, 600);
            let (grab, jumped) = sb.on_press(sb.track_x + 2, sb.thumb_y + 4).expect("thumb press");
            assert_eq!(jumped, None);
            assert_eq!(sb.drag_scroll(sb.track_y + sb.track_h + 50, grab), 600);
            assert_eq!(sb.drag_scroll(sb.track_y - 50, grab), 0);
            let (_, jumped2) = sb.on_press(sb.hit_x + 1, sb.track_y + sb.track_h - 4).expect("track press");
            assert!(jumped2.unwrap() > 300);
        }
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_filter_state() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let Ok(eng) = Engine::new(false) else {
            return;
        };
        let mut app = AppState::new(eng);
        app.filter_mode = FilterMode::Enabled;
        let pal = Palette::for_mode(true);
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            let w = ((DEFAULT_W as f32) * ch.new).round() as u32;
            let h = ((DEFAULT_H as f32) * ch.new).round() as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            app.render(&mut surf, &mut text, None, ch.new, &pal);
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert_eq!(app.filter_mode, FilterMode::Enabled);
        }
        let src = include_str!("ui.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, win.root, win.window, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
    }
}
