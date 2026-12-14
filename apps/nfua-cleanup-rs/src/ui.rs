//! Native X11 MIT-SHM HiDPI UI for `nfua-cleanup-rs` (**NFUA Disk Cleanup**).
//!
//! Styled with the official NFUA OS Modern Design Code (**C6 — Titanium Neon**,
//! Code C Plush Shapes) via `nfua_common_rs::modern_ui`, while preserving 100% of
//! Disk Cleanup's scanners, safety fences, polkit system cleanup, Storage Sense,
//! Restore Points, CLI flags, agent-session/automation safety gate, and keyboard/wheel
//! interactions:
//! - Drive Selection dialog (when multiple local Linux drives exist)
//! - Scan / Clean Progress dialog (Cancel during system rescan drops late answer)
//! - Main Disk Cleanup window:
//!   - Compact header bar with drive pill & System files / More Options switcher
//!   - Hero Reclaimable Space card (`12 lpx`, bold reclaimable counter, visual
//!     segmented breakdown bar, vivid accent `Clean selected files` full-pill CTA
//!     and `Rescan` pill)
//!   - Clean scrollable list of rounded `12 lpx` cleanup category cards with
//!     `draw_toggle_switch` pill toggles, crisp size badges, safety/info pills,
//!     and clear 1-line descriptions
//!   - Contextual Journal / Kernel version controls card + Storage Sense footer card
//! - Confirmation dialogs with red warnings (Recycle Bin, old kernels, Restore Points)
//! - Responsive scaling across 100%, 150%, and 200%+ HiDPI displays.

use std::collections::{HashMap, HashSet};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self as common_theme, ThemeCache};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, PropMode};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::categories::{self, JOURNAL_DEFAULT_SIZE};
use crate::cli::ParsedArgs;
use crate::dbus_client::{self, CleanupClient};
use crate::drives;
use crate::fmt_size::fmt_size;
use crate::gate;
use crate::icons::{CleanupIcon, IconCache};
use crate::model::{CategoryReport, Ctx, DriveInfo, KernelRow, ScanReport, APP, NAME, VERSION};
use crate::restore::{self, RestoreState};
use crate::sense;
use crate::strings;
use crate::theme::{Palette, Rgb};

const DEFAULT_LOGICAL_W: f32 = 700.0;
const DEFAULT_LOGICAL_H: f32 = 620.0;
const MIN_LOGICAL_W: f32 = 540.0;
const MIN_LOGICAL_H: f32 = 480.0;
const FONT_BODY_LPX: f32 = 12.0;
pub(crate) const FONT_SMALL_LPX: f32 = 11.0;
const FONT_TINY_LPX: f32 = 10.0;
const FONT_TITLE_LPX: f32 = 15.0;
const FONT_HERO_LPX: f32 = 25.0;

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
        self.w > 0
            && self.h > 0
            && px >= self.x
            && px < self.x + self.w
            && py >= self.y
            && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ButtonKind {
    Primary,
    Secondary,
    Danger,
    Ghost,
}

#[inline]
pub(crate) fn s(logical: f32, scale: f32) -> i32 {
    (logical * scale).round() as i32
}

#[inline]
fn bpx(scale: f32) -> i32 {
    scale.round().max(1.0) as i32
}

fn center_baseline(
    text: &mut TextEngine,
    y: i32,
    h: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> i32 {
    let (ascent, descent, _lh) = text.line_metrics(logical_px, scale, role);
    let glyph_h = (ascent + descent).max(1);
    y + (h - glyph_h) / 2 + ascent
}

fn wrap_lines(
    text: &mut TextEngine,
    s_in: &str,
    max_w_phys: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let mut lines = Vec::new();
    let max_w = max_w_phys.max(20);
    for para in s_in.split('\n') {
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
            let w = text.measure_width(&cand, logical_px, scale, role);
            if w <= max_w || cur.is_empty() {
                cur = cand;
            } else {
                lines.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    max_lines: usize,
    content: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
) -> i32 {
    let lines = wrap_lines(text, content, max_w, logical_px, scale, role);
    let (ascent, _descent, lh) = text.line_metrics(logical_px, scale, role);
    let line_h = lh.max(s(logical_px * 1.38, scale)).max(12);
    let mut cy = y;
    for line in lines.iter().take(max_lines) {
        if !line.is_empty() {
            surf.draw_text(
                text,
                x,
                cy + ascent,
                x + max_w,
                line,
                logical_px,
                scale,
                role,
                color,
            );
        }
        cy += line_h;
    }
    cy - y
}

/// Draw a disabled pill toggle matching `draw_toggle_switch` geometry.
fn draw_toggle_disabled(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    on: bool,
    pal: &Palette,
) {
    let r = h / 2;
    let track = mix_rgb(pal.card_disabled, pal.border, 0.72);
    fill_rounded_rect(surf, x, y, w, h, r, track);
    let pad = (h / 8).max(2);
    let knob = (h - pad * 2).max(4);
    let kx = if on { x + w - pad - knob } else { x + pad };
    let knob_col = if pal.light {
        mix_rgb(pal.card, pal.border_strong, 0.40)
    } else {
        mix_rgb(pal.card2, pal.text_muted, 0.40)
    };
    fill_rounded_rect(surf, kx, y + pad, knob, knob, knob / 2, knob_col);
}

/// Label weight of an enabled Secondary pill. It must not depend on hover / press:
/// callers size these pills from the regular-weight label width, so a bolder label
/// while pressed got elided ("Clean up system fi…") and shifted on every click.
pub(crate) fn secondary_label_role(default_ring: bool) -> FontRole {
    if default_ring {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    }
}

/// Room left for the label inside a pill of physical width `w` (padding + optional icon).
pub(crate) fn pill_text_room(w: i32, has_icon: bool, font_lpx: f32, scale: f32) -> i32 {
    let ic_sz = s(font_lpx + 2.5, scale).max(12);
    let gap = s(5.0, scale);
    (w - s(16.0, scale) - if has_icon { ic_sz + gap } else { 0 }).max(16)
}

/// Enter mirrors the "Clean selected files" button: with nothing ticked the button is
/// disabled, so Enter must do nothing instead of closing the window.
pub(crate) fn return_key_cleans(selected_count: usize) -> bool {
    selected_count > 0
}

/// Draw a Code C full-pill button (`Primary`, `Secondary`, `Danger`, or `Ghost`).
#[allow(clippy::too_many_arguments)]
fn draw_pill_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconCache,
    r: Rect,
    label: &str,
    icon: Option<CleanupIcon>,
    kind: ButtonKind,
    default_ring: bool,
    enabled: bool,
    hovered: bool,
    pressed: bool,
    font_lpx: f32,
    scale: f32,
    pal: &Palette,
) {
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    let bw = bpx(scale);
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, scale);

    let (bg, border, border_w, fg, role) = match kind {
        ButtonKind::Primary => {
            if !enabled {
                (pal.card2, Some(pal.border), bw, pal.text_disabled, FontRole::UiBold)
            } else if pressed {
                (pal.accent_pressed, None, 0, pal.accent_ink, FontRole::UiBold)
            } else if hovered {
                (pal.accent_hover, None, 0, pal.accent_ink, FontRole::UiBold)
            } else {
                (pal.accent, None, 0, pal.accent_ink, FontRole::UiBold)
            }
        }
        ButtonKind::Danger => {
            if !enabled {
                (pal.card2, Some(pal.border), bw, pal.text_disabled, FontRole::UiBold)
            } else if pressed {
                (pal.danger_pressed, None, 0, (255, 255, 255), FontRole::UiBold)
            } else if hovered {
                (pal.danger_hover, None, 0, (255, 255, 255), FontRole::UiBold)
            } else {
                (pal.danger, None, 0, (255, 255, 255), FontRole::UiBold)
            }
        }
        ButtonKind::Secondary => {
            if !enabled {
                (
                    pal.card_disabled,
                    Some(pal.border),
                    bw,
                    pal.text_disabled,
                    FontRole::UiRegular,
                )
            } else if pressed {
                (
                    pal.btn_pressed,
                    Some(pal.border_strong),
                    bw,
                    pal.text,
                    secondary_label_role(default_ring),
                )
            } else if hovered {
                (
                    pal.btn_hover,
                    Some(pal.border_strong),
                    bw,
                    pal.text,
                    secondary_label_role(default_ring),
                )
            } else {
                (
                    pal.btn_bg,
                    Some(if default_ring { pal.accent } else { pal.border }),
                    if default_ring { (bw * 2).max(2) } else { bw },
                    pal.text,
                    secondary_label_role(default_ring),
                )
            }
        }
        ButtonKind::Ghost => {
            if !enabled {
                (
                    pal.card_disabled,
                    Some(pal.border),
                    bw,
                    pal.text_disabled,
                    FontRole::UiRegular,
                )
            } else if pressed {
                (
                    pal.btn_pressed,
                    Some(pal.border_strong),
                    bw,
                    pal.text,
                    FontRole::UiRegular,
                )
            } else if hovered {
                (
                    pal.card_hover,
                    Some(pal.border_strong),
                    bw,
                    pal.text,
                    FontRole::UiRegular,
                )
            } else {
                (
                    pal.card,
                    Some(pal.border),
                    bw,
                    pal.text_muted,
                    FontRole::UiRegular,
                )
            }
        }
    };

    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if let Some(bc) = border {
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, border_w, bc);
    }

    let ic_sz = s(font_lpx + 2.5, scale).max(12) as u32;
    let gap = s(5.0, scale);
    let max_text_w = pill_text_room(r.w, icon.is_some(), font_lpx, scale);
    let shown = text.elide_right(label, max_text_w, font_lpx, scale, role);
    let tw = text.measure_width(&shown, font_lpx, scale, role);
    let total_w = if icon.is_some() {
        ic_sz as i32 + gap + tw
    } else {
        tw
    };
    let start_x = r.x + (r.w - total_w) / 2;
    let baseline = center_baseline(text, r.y, r.h, font_lpx, scale, role);

    let mut tx = start_x;
    if let Some(ic) = icon {
        let pm = icons.get(ic, ic_sz, fg);
        let iy = r.y + (r.h - ic_sz as i32) / 2;
        surf.blit_icon(tx, iy, pm);
        tx += ic_sz as i32 + gap;
    }
    surf.draw_text(
        text,
        tx,
        baseline,
        r.x + r.w - s(6.0, scale),
        &shown,
        font_lpx,
        scale,
        role,
        fg,
    );
}

/// Draw a compact rounded pill badge and return its physical pixel width.
#[allow(clippy::too_many_arguments)]
fn draw_pill_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    h: i32,
    label: &str,
    font_lpx: f32,
    role: FontRole,
    bg: Rgb,
    border: Option<Rgb>,
    fg: Rgb,
    scale: f32,
) -> i32 {
    let pad_x = s(8.0, scale);
    let tw = text.measure_width(label, font_lpx, scale, role);
    let w = (tw + pad_x * 2).max(h);
    let r = h / 2;
    fill_rounded_rect(surf, x, y, w, h, r, bg);
    if let Some(bc) = border {
        stroke_rounded_rect(surf, x, y, w, h, r, bpx(scale), bc);
    }
    let baseline = center_baseline(text, y, h, font_lpx, scale, role);
    surf.draw_text(
        text,
        x + (w - tw) / 2,
        baseline,
        x + w - s(3.0, scale),
        label,
        font_lpx,
        scale,
        role,
        fg,
    );
    w
}

fn draw_dropdown_arrow(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let half = s(4.0, scale).max(3);
    for row in 0..=half {
        let w = (half - row) * 2 + 1;
        surf.fill_rect(cx - (half - row), cy - half / 2 + row, w, 1, col);
    }
}

fn display_drive_name(d: &DriveInfo) -> String {
    if i18n::current_locale() == "en" {
        return d.name.clone();
    }
    if d.label.is_empty() {
        let lbl = if d.mount == "/" {
            i18n::tr("System")
        } else {
            i18n::tr("Local Disk")
        };
        format!("{lbl} ({})", d.mount)
    } else {
        d.name.clone()
    }
}

fn display_cat_name(e: &CategoryReport) -> String {
    if i18n::current_locale() == "en" {
        return e.name.clone();
    }
    let tr = strings::tr_dyn(&e.name);
    if tr != e.name.as_str() {
        return tr.into_owned();
    }
    if let Some(rest) = e.name.strip_prefix("Web browser cache ") {
        return format!("{} {rest}", i18n::tr("The web browser"));
    }
    e.name.clone()
}

fn journal_label(entry: &CategoryReport, choice: &Value) -> String {
    if let Some(sz) = choice.get("vacuum_size").and_then(Value::as_str) {
        let nice = sz.replace('M', " MB").replace('G', " GB");
        let est = entry.journal_estimate(sz).unwrap_or(0);
        if i18n::current_locale() == "en" {
            return format!("{nice} (frees about {})", fmt_size(est));
        }
        return format!("{nice} (~{})", fmt_size(est));
    }
    if let Some(age) = choice.get("vacuum_time").and_then(Value::as_str) {
        if i18n::current_locale() == "en" {
            let nice = age
                .replace("weeks", " weeks")
                .replace("months", " months")
                .replace("month", " month");
            return format!("the last {nice}");
        }
        let nice = age
            .replace("weeks", &format!(" {}", i18n::tr("Weeks").to_lowercase()))
            .replace("days", &format!(" {}", i18n::tr("Days").to_lowercase()))
            .replace("hours", &format!(" {}", i18n::tr("Hours").to_lowercase()));
        return nice;
    }
    i18n::tr("500 MB").to_string()
}

fn journal_choices(entry: &CategoryReport) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for sz in entry.journal_sizes() {
        let val = json!({"vacuum_size": sz});
        let lab = journal_label(entry, &val);
        out.push((lab, val));
    }
    for age in entry.journal_ages() {
        let val = json!({"vacuum_time": age});
        let lab = journal_label(entry, &val);
        out.push((lab, val));
    }
    out
}

fn kernel_badge(k: &KernelRow, pal: &Palette) -> Option<(&'static str, Rgb, Rgb)> {
    if k.running {
        Some((i18n::tr("Running"), pal.success_soft, pal.success))
    } else if k.blocked {
        Some((i18n::tr("Fallback"), pal.warning_soft, pal.warning))
    } else if k.newest {
        Some((i18n::tr("Newest"), pal.accent_soft, pal.accent))
    } else {
        None
    }
}

fn safety_pill_for(e: &CategoryReport, pal: &Palette) -> (&'static str, Rgb, Rgb) {
    if !e.available {
        (i18n::tr("Unavailable"), pal.warning_soft, pal.warning)
    } else if e.id == "trash" {
        (i18n::tr("Permanent"), pal.danger_soft, pal.danger)
    } else if e.id == "kernels" {
        (i18n::tr("System · Caution"), pal.danger_soft, pal.danger)
    } else if e.system {
        (i18n::tr("System"), pal.warning_soft, pal.warning)
    } else if e.default {
        (i18n::tr("Safe"), pal.success_soft, pal.success)
    } else {
        (i18n::tr("Optional"), pal.card2, pal.text_muted)
    }
}

fn launch_detached(argv: &[&str]) {
    if argv.is_empty() {
        return;
    }
    if let Ok(mut child) = Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        // Reap on a tiny thread so the launched helper never lingers as a zombie.
        let _ = std::thread::Builder::new()
            .name("reap-launch".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

/// Fallback theme re-check period when inotify is unavailable.
const THEME_POLL_MS: u64 = 400;

/// Block until the X socket (or the optional extra fd) is readable, a signal
/// arrives, or `timeout_ms` passes (`-1` = no timeout). Returns `true` when
/// the X socket hung up, so the caller stops instead of spinning.
pub(crate) fn wait_readable(xfd: i32, extra: Option<i32>, timeout_ms: i32) -> bool {
    let mut pfds = [
        libc::pollfd { fd: xfd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: extra.unwrap_or(-1), events: libc::POLLIN, revents: 0 },
    ];
    // SAFETY: `pfds` is a valid array of 2 pollfd structs; a negative fd is ignored by poll(2).
    let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
    rc > 0 && x_fd_hung_up(pfds[0].revents)
}

fn x_fd_hung_up(revents: libc::c_short) -> bool {
    revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

// --------------------------------------------------------------------------- Main UI Orchestrator

pub fn run_gui(args: &ParsedArgs) -> i32 {
    shm_surface::configure_glibc_allocator();
    let _ = i18n::reload_active_locale();
    let ctx = Ctx::for_user();
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-cleanup: cannot connect to X11 display: {e}");
            return 1;
        }
    };
    let scale = WindowScale::guess(&conn, screen_num, None);
    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("nfua-cleanup: failed to initialize FreeType/Fontconfig text engine");
            return 1;
        }
    };
    let mut icons = IconCache::new();
    let mut icon_loader = IconLoader::new();
    let theme_cache = ThemeCache::new();
    let theme_override = args.theme_override.as_deref();
    let pal = Palette::from_snapshot(theme_cache.snapshot(), theme_override);
    text.set_mode(TextMode::from(theme_cache.snapshot().font_smoothing));

    // Step 1: Pick drive
    let ds = drives::drives(&ctx);
    let chosen_drive: Option<DriveInfo> = if let Some(ref wanted) = args.drive {
        match drives::find(&ds, wanted) {
            Some(d) => Some(d.clone()),
            None => {
                eprintln!("nfua-cleanup: no such drive: {wanted}");
                return 1;
            }
        }
    } else if ds.len() == 1 {
        Some(ds[0].clone())
    } else if ds.is_empty() {
        return 0;
    } else if args.shot.is_some() {
        drives::drive_for_path(&ds, ctx.home.as_deref().unwrap_or("/")).cloned()
    } else {
        let default_idx = drives::drive_for_path(&ds, ctx.home.as_deref().unwrap_or("/"))
            .and_then(|home| ds.iter().position(|d| d.mount == home.mount))
            .unwrap_or(0);
        show_drive_picker(
            &conn,
            screen_num,
            &mut text,
            &mut icons,
            &mut icon_loader,
            &ds,
            default_idx,
            scale,
            &pal,
        )
    };

    let Some(drive) = chosen_drive else {
        return 0;
    };

    // Step 2: Initial scan (with progress window unless --shot)
    let report = if args.shot.is_some() {
        match categories::scan_run::<fn(usize, usize, &str)>(
            &ctx,
            Some(&drive.mount),
            args.system,
            None,
            None,
        ) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("nfua-cleanup: {e}");
                return 1;
            }
        }
    } else {
        match run_scan_with_progress(
            &conn,
            screen_num,
            &mut text,
            &mut icons,
            &ctx,
            &drive,
            args.system,
            scale,
            &pal,
        ) {
            Some(Ok(r)) => r,
            Some(Err(e)) => {
                let dname = display_drive_name(&drive);
                let msg = if i18n::current_locale() == "en" {
                    format!("Could not scan {dname}: {e}")
                } else {
                    format!("{dname}: {}", strings::tr_dyn(&e))
                };
                show_message_box(
                    &conn,
                    screen_num,
                    &mut text,
                    &mut icons,
                    &msg,
                    scale,
                    &pal,
                );
                return 1;
            }
            None => return 0,
        }
    };

    // Step 3: Main Disk Cleanup window
    let mut main_dlg = MainDialog::new(
        &conn,
        screen_num,
        ctx,
        drive,
        report,
        scale,
        theme_override.map(ToString::to_string),
        theme_cache,
    );

    if let Some(ref shot_path) = args.shot {
        main_dlg.render(&conn, &mut text, &mut icons);
        if let Err(e) = main_dlg.surf.save_png(Path::new(shot_path)) {
            eprintln!("nfua-cleanup: failed to save shot {shot_path}: {e}");
            main_dlg.cleanup(&conn);
            return 1;
        }
        main_dlg.cleanup(&conn);
        return 0;
    }

    main_dlg.run_loop(&conn, screen_num, &mut text, &mut icons, &mut icon_loader);
    main_dlg.cleanup(&conn);
    0
}

// --------------------------------------------------------------------------- Drive Picker Dialog

#[allow(clippy::too_many_arguments)]
fn show_drive_picker(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconCache,
    icon_loader: &mut IconLoader,
    ds: &[DriveInfo],
    default_idx: usize,
    scale: f32,
    pal: &Palette,
) -> Option<DriveInfo> {
    let w = s(430.0, scale).max(320) as u32;
    let h = s(212.0, scale).max(170) as u32;
    let screen = &conn.setup().roots[screen_num];
    let x = ((screen.width_in_pixels as i32) - (w as i32)) / 2;
    let y = ((screen.height_in_pixels as i32) - (h as i32)) / 2;
    let (cx, cy, cw, ch) = window_geom::clamp_to_workarea(conn, screen_num, x, y, w, h, w, h);

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let win = window_geom::create_zero_flicker_window(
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
    )
    .ok()?;
    let picker_title = format!("{} — {}", i18n::tr(NAME), i18n::tr("Select Drive"));
    window_geom::set_window_title(conn, win.window, &picker_title);
    window_geom::set_wm_class(conn, win.window, APP, APP);

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let mut wheel = WheelCoalescer::new();

    let mut selected = default_idx.min(ds.len().saturating_sub(1));
    let mut hover_btn = 0u8; // 1=combo, 2=ok, 3=exit
    let mut pressed_btn = 0u8;

    let ok_lbl = i18n::t(MsgKey::Continue);
    let exit_lbl = i18n::tr("Exit");
    let exit_w_meas = (text.measure_width(exit_lbl, FONT_BODY_LPX, scale, FontRole::UiRegular)
        + s(28.0, scale))
    .max(s(84.0, scale));
    let ok_w_meas = (text.measure_width(ok_lbl, FONT_BODY_LPX, scale, FontRole::UiBold)
        + s(28.0, scale))
    .max(s(104.0, scale));

    let layout = |ww: i32, hh: i32| -> (Rect, Rect, Rect, Rect) {
        let pad = s(16.0, scale);
        let card = Rect::new(pad, s(66.0, scale), ww - pad * 2, s(76.0, scale));
        let combo = Rect::new(
            card.x + s(12.0, scale),
            card.y + s(32.0, scale),
            card.w - s(24.0, scale),
            s(32.0, scale),
        );
        let bh = s(32.0, scale);
        let by = hh - pad - bh;
        let exit_r = Rect::new(ww - pad - exit_w_meas, by, exit_w_meas, bh);
        let ok_r = Rect::new(exit_r.x - s(8.0, scale) - ok_w_meas, by, ok_w_meas, bh);
        (card, combo, ok_r, exit_r)
    };

    let render_picker = |surf: &mut ShmSurface,
                         text: &mut TextEngine,
                         icons: &mut IconCache,
                         sel: usize,
                         hov: u8,
                         prs: u8| {
        let ww = surf.width() as i32;
        let hh = surf.height() as i32;
        let pad = s(16.0, scale);
        let (card, combo, ok_r, exit_r) = layout(ww, hh);
        surf.clear(pal.dialog);

        // Header icon well + title
        let well_sz = s(38.0, scale);
        let well_r = ModernTokens::radius_px(9, well_sz, well_sz, scale);
        fill_rounded_rect(surf, pad, pad, well_sz, well_sz, well_r, pal.accent_soft);
        let ic20 = s(20.0, scale) as u32;
        surf.blit_icon(
            pad + (well_sz - ic20 as i32) / 2,
            pad + (well_sz - ic20 as i32) / 2,
            icons.get(CleanupIcon::Drive, ic20, pal.accent),
        );
        let tx = pad + well_sz + s(12.0, scale);
        let title_base = center_baseline(text, pad, s(20.0, scale), 14.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            tx,
            title_base,
            ww - pad,
            i18n::tr("Select Drive"),
            14.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let sub_base = center_baseline(
            text,
            pad + s(20.0, scale),
            s(18.0, scale),
            FONT_SMALL_LPX,
            scale,
            FontRole::UiRegular,
        );
        surf.draw_text(
            text,
            tx,
            sub_base,
            ww - pad,
            i18n::tr("Choose a local drive to analyze and reclaim space."),
            FONT_SMALL_LPX,
            scale,
            FontRole::UiRegular,
            pal.text_muted,
        );

        // Elevated drive selector card
        draw_card(surf, card.x, card.y, card.w, card.h, scale, &pal.tok);
        let lbl_base = center_baseline(
            text,
            card.y + s(8.0, scale),
            s(18.0, scale),
            FONT_SMALL_LPX,
            scale,
            FontRole::UiBold,
        );
        surf.draw_text(
            text,
            combo.x,
            lbl_base,
            card.x + card.w - s(12.0, scale),
            i18n::tr("Target drive"),
            FONT_SMALL_LPX,
            scale,
            FontRole::UiBold,
            pal.text_muted,
        );

        // Rounded combo box
        let combo_r = ModernTokens::radius_px(pal.tok.r_input, combo.w, combo.h, scale);
        fill_rounded_rect(surf, combo.x, combo.y, combo.w, combo.h, combo_r, pal.field);
        stroke_rounded_rect(
            surf,
            combo.x,
            combo.y,
            combo.w,
            combo.h,
            combo_r,
            bpx(scale),
            if hov == 1 { pal.accent } else { pal.border_strong },
        );
        let ic16 = s(16.0, scale) as u32;
        surf.blit_icon(
            combo.x + s(9.0, scale),
            combo.y + (combo.h - ic16 as i32) / 2,
            icons.get(CleanupIcon::Drive, ic16, pal.accent),
        );
        if let Some(d) = ds.get(sel) {
            let cbase = center_baseline(
                text,
                combo.y,
                combo.h,
                FONT_BODY_LPX,
                scale,
                FontRole::UiRegular,
            );
            let free_lbl = if i18n::current_locale() == "en" {
                "free".to_string()
            } else {
                i18n::tr("Free").to_lowercase()
            };
            let free_str = if d.size > 0 {
                format!("{} {free_lbl}", fmt_size(d.free))
            } else {
                String::new()
            };
            let free_w = if free_str.is_empty() {
                0
            } else {
                text.measure_width(&free_str, FONT_SMALL_LPX, scale, FontRole::UiRegular)
            };
            let dname_disp = display_drive_name(d);
            let right_edge = combo.x + combo.w - s(24.0, scale);
            let name_max_w = (right_edge - (combo.x + s(32.0, scale)) - free_w - s(10.0, scale)).max(40);
            let shown_name = text.elide_right(&dname_disp, name_max_w, FONT_BODY_LPX, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                combo.x + s(32.0, scale),
                cbase,
                right_edge - free_w - s(6.0, scale),
                &shown_name,
                FONT_BODY_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            if !free_str.is_empty() {
                let fbase = center_baseline(
                    text,
                    combo.y,
                    combo.h,
                    FONT_SMALL_LPX,
                    scale,
                    FontRole::UiRegular,
                );
                surf.draw_text(
                    text,
                    right_edge - free_w,
                    fbase,
                    right_edge + s(2.0, scale),
                    &free_str,
                    FONT_SMALL_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text_muted,
                );
            }
        }
        draw_dropdown_arrow(
            surf,
            combo.x + combo.w - s(13.0, scale),
            combo.y + combo.h / 2,
            scale,
            pal.text_muted,
        );

        draw_pill_button(
            surf,
            text,
            icons,
            ok_r,
            ok_lbl,
            None,
            ButtonKind::Primary,
            true,
            true,
            hov == 2,
            prs == 2,
            FONT_BODY_LPX,
            scale,
            pal,
        );
        draw_pill_button(
            surf,
            text,
            icons,
            exit_r,
            exit_lbl,
            None,
            ButtonKind::Secondary,
            false,
            true,
            hov == 3,
            prs == 3,
            FONT_BODY_LPX,
            scale,
            pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    render_picker(&mut surf, text, icons, selected, hover_btn, pressed_btn);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let _ = surf.present(conn, win.window, win.gc, win.depth);

    let mut result = None;
    while let Ok(ev) = conn.wait_for_event() {
        let (_card, combo, ok_r, exit_r) = layout(surf.width() as i32, surf.height() as i32);
        match ev {
            Event::Expose(e) if e.count == 0 => {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            Event::ClientMessage(cm) => {
                if cm.type_ == win.wm_protocols
                    && cm.data.as_data32().first().copied() == Some(win.wm_delete_window)
                {
                    break;
                }
            }
            Event::MotionNotify(m) => {
                let nh = if combo.contains(m.event_x as i32, m.event_y as i32) {
                    1
                } else if ok_r.contains(m.event_x as i32, m.event_y as i32) {
                    2
                } else if exit_r.contains(m.event_x as i32, m.event_y as i32) {
                    3
                } else {
                    0
                };
                if nh != hover_btn {
                    hover_btn = nh;
                    cursors.set(
                        conn,
                        win.window,
                        if nh != 0 {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        },
                    );
                    render_picker(&mut surf, text, icons, selected, hover_btn, pressed_btn);
                }
            }
            Event::LeaveNotify(_) => {
                if hover_btn != 0 {
                    hover_btn = 0;
                    render_picker(&mut surf, text, icons, selected, hover_btn, pressed_btn);
                }
            }
            Event::ButtonPress(bp) => {
                if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                    if wheel.accept(dir, bp.time) && !ds.is_empty() {
                        if dir > 0 && selected + 1 < ds.len() {
                            selected += 1;
                            render_picker(&mut surf, text, icons, selected, hover_btn, pressed_btn);
                        } else if dir < 0 && selected > 0 {
                            selected -= 1;
                            render_picker(&mut surf, text, icons, selected, hover_btn, pressed_btn);
                        }
                    }
                    continue;
                }
                if bp.detail == 1 {
                    let px = bp.event_x as i32;
                    let py = bp.event_y as i32;
                    if combo.contains(px, py) {
                        let items: Vec<MenuItem> = ds
                            .iter()
                            .enumerate()
                            .map(|(i, d)| {
                                let dname_disp = display_drive_name(d);
                                let mut it = MenuItem::action(i.to_string(), &dname_disp);
                                if i == selected {
                                    it = it.with_mark(MenuMark::Check);
                                }
                                it
                            })
                            .collect();
                        let rx = (bp.root_x as i32) - px + combo.x;
                        let ry = (bp.root_y as i32) - py + combo.y + combo.h;
                        let mut repaint = || {
                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                        };
                        if let Some(picked) = context_menu::show_context_menu_with_expose(
                            conn,
                            screen_num,
                            text,
                            icon_loader,
                            &items,
                            rx,
                            ry,
                            scale,
                            None,
                            Some(pal.light),
                            Some(&mut repaint),
                        ) {
                            if let Ok(idx) = picked.parse::<usize>() {
                                if idx < ds.len() {
                                    selected = idx;
                                }
                            }
                        }
                        render_picker(&mut surf, text, icons, selected, hover_btn, pressed_btn);
                    } else if ok_r.contains(px, py) {
                        pressed_btn = 2;
                        render_picker(&mut surf, text, icons, selected, hover_btn, pressed_btn);
                    } else if exit_r.contains(px, py) {
                        pressed_btn = 3;
                        render_picker(&mut surf, text, icons, selected, hover_btn, pressed_btn);
                    }
                }
            }
            Event::ButtonRelease(br) if br.detail == 1 => {
                let px = br.event_x as i32;
                let py = br.event_y as i32;
                let was = pressed_btn;
                pressed_btn = 0;
                if was == 2 && ok_r.contains(px, py) {
                    result = ds.get(selected).cloned();
                    break;
                } else if was == 3 && exit_r.contains(px, py) {
                    break;
                }
                render_picker(&mut surf, text, icons, selected, hover_btn, pressed_btn);
            }
            Event::KeyPress(kp) => {
                if keys.is_keycode(kp.detail, shm_surface::XK_RETURN) {
                    result = ds.get(selected).cloned();
                    break;
                } else if keys.is_keycode(kp.detail, shm_surface::XK_ESCAPE) {
                    break;
                } else if keys.is_keycode(kp.detail, shm_surface::XK_DOWN) && selected + 1 < ds.len() {
                    selected += 1;
                    render_picker(&mut surf, text, icons, selected, hover_btn, pressed_btn);
                } else if keys.is_keycode(kp.detail, shm_surface::XK_UP) && selected > 0 {
                    selected -= 1;
                    render_picker(&mut surf, text, icons, selected, hover_btn, pressed_btn);
                }
            }
            _ => {}
        }
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    result
}

// --------------------------------------------------------------------------- Progress Window (Scan / Clean)

#[allow(clippy::too_many_arguments)]
fn run_scan_with_progress(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconCache,
    ctx: &Ctx,
    drive: &DriveInfo,
    system_too: bool,
    scale: f32,
    pal: &Palette,
) -> Option<Result<ScanReport, String>> {
    let (tx_prog, rx_prog) = mpsc::channel::<(usize, usize, String)>();
    let (tx_done, rx_done) = mpsc::channel::<Result<ScanReport, String>>();
    let ctx_bg = ctx.clone();
    let mount = drive.mount.clone();
    thread::spawn(move || {
        let res = categories::scan_run(
            &ctx_bg,
            Some(&mount),
            system_too,
            None,
            Some(move |i: usize, n: usize, name: &str| {
                let _ = tx_prog.send((i, n, name.to_string()));
            }),
        );
        let _ = tx_done.send(res);
    });

    let dname = display_drive_name(drive);
    let msg = if i18n::current_locale() == "en" {
        format!("{NAME} is calculating how much space you can reclaim on {dname}.")
    } else {
        format!("{} ({dname})", i18n::tr("Choose a local drive to analyze and reclaim space."))
    };
    run_progress_window(
        conn,
        screen_num,
        text,
        icons,
        &msg,
        true,
        scale,
        pal,
        || {
            let mut latest = None;
            while let Ok((i, n, name)) = rx_prog.try_recv() {
                let pct = (i * 100) / n.max(1);
                let step = if name.is_empty() {
                    String::new()
                } else {
                    strings::tr_dyn(&name).into_owned()
                };
                latest = Some((pct as u32, step));
            }
            latest
        },
        || rx_done.try_recv().ok(),
    )
}

#[allow(clippy::too_many_arguments)]
fn run_clean_with_progress(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconCache,
    ctx: &Ctx,
    ids: Vec<String>,
    names: HashMap<String, String>,
    options: HashMap<String, Value>,
    need_helper: bool,
    scale: f32,
    pal: &Palette,
) -> Vec<crate::model::CleanedResult> {
    let (tx_prog, rx_prog) = mpsc::channel::<(usize, usize, String)>();
    let (tx_done, rx_done) = mpsc::channel::<Vec<crate::model::CleanedResult>>();
    let ctx_bg = ctx.clone();
    let ids_bg = ids.clone();
    thread::spawn(move || {
        let helper = if need_helper {
            CleanupClient::connect(None).ok()
        } else {
            None
        };
        let total = ids_bg.len().max(1);
        let res = categories::clean_run(
            &ctx_bg,
            &ids_bg,
            &options,
            helper.as_ref(),
            Some(|cid: &str, _freed: u64| {
                let idx = ids_bg.iter().position(|x| x == cid).map(|i| i + 1).unwrap_or(0);
                let label = names.get(cid).cloned().unwrap_or_default();
                let _ = tx_prog.send((idx, total, label));
            }),
        )
        .unwrap_or_else(|e| {
            vec![crate::model::CleanedResult {
                problems: vec![e],
                ..Default::default()
            }]
        });
        let _ = tx_done.send(res);
    });

    let msg = if i18n::current_locale() == "en" {
        format!("{NAME} is cleaning selected files safely.")
    } else {
        i18n::tr("Clean selected files").to_string()
    };
    run_progress_window(
        conn,
        screen_num,
        text,
        icons,
        &msg,
        false,
        scale,
        pal,
        || {
            let mut latest = None;
            while let Ok((i, n, name)) = rx_prog.try_recv() {
                let pct = (i * 100) / n.max(1);
                let step = if name.is_empty() {
                    String::new()
                } else {
                    strings::tr_dyn(&name).into_owned()
                };
                latest = Some((pct as u32, step));
            }
            latest
        },
        || rx_done.try_recv().ok(),
    )
    .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
fn run_progress_window<T, FP, FD>(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconCache,
    message: &str,
    cancelable: bool,
    scale: f32,
    pal: &Palette,
    mut poll_progress: FP,
    mut poll_done: FD,
) -> Option<T>
where
    FP: FnMut() -> Option<(u32, String)>,
    FD: FnMut() -> Option<T>,
{
    let w = s(440.0, scale) as u32;
    let h = s(184.0, scale) as u32;
    let screen = &conn.setup().roots[screen_num];
    let x = ((screen.width_in_pixels as i32) - (w as i32)) / 2;
    let y = ((screen.height_in_pixels as i32) - (h as i32)) / 2;
    let (cx, cy, cw, ch) = window_geom::clamp_to_workarea(conn, screen_num, x, y, w, h, w, h);

    let mask = EventMask::EXPOSURE
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION;
    let win = window_geom::create_zero_flicker_window(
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
    )
    .ok()?;
    window_geom::set_window_title(conn, win.window, i18n::tr(NAME));
    window_geom::set_wm_class(conn, win.window, APP, APP);

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    cursors.set(conn, win.window, CursorKind::Wait);

    let pad = s(16.0, scale);
    let cancel_lbl = i18n::t(MsgKey::Cancel);
    let bw = (text.measure_width(cancel_lbl, FONT_BODY_LPX, scale, FontRole::UiRegular)
        + s(28.0, scale))
    .max(s(92.0, scale));
    let bh = s(30.0, scale);
    let cancel_r = Rect::new((cw as i32) - pad - bw, (ch as i32) - pad - bh, bw, bh);

    let mut pct = 0u32;
    let mut step = String::new();
    let mut hover_cancel = false;
    let mut press_cancel = false;

    let render_prog = |surf: &mut ShmSurface,
                       text: &mut TextEngine,
                       icons: &mut IconCache,
                       pct: u32,
                       step: &str,
                       hov: bool,
                       prs: bool| {
        let ww = surf.width() as i32;
        surf.clear(pal.dialog);

        let card_h = (cancel_r.y - pad - s(12.0, scale)).max(s(96.0, scale));
        let card = Rect::new(pad, pad, ww - pad * 2, card_h);
        draw_card(surf, card.x, card.y, card.w, card.h, scale, &pal.tok);

        let cpad = s(14.0, scale);
        let well_sz = s(36.0, scale);
        let well_r = ModernTokens::radius_px(9, well_sz, well_sz, scale);
        fill_rounded_rect(
            surf,
            card.x + cpad,
            card.y + cpad,
            well_sz,
            well_sz,
            well_r,
            pal.accent_soft,
        );
        let ic20 = s(20.0, scale) as u32;
        surf.blit_icon(
            card.x + cpad + (well_sz - ic20 as i32) / 2,
            card.y + cpad + (well_sz - ic20 as i32) / 2,
            icons.get(CleanupIcon::App, ic20, pal.accent),
        );

        let tx = card.x + cpad + well_sz + s(12.0, scale);
        let tw_avail = card.x + card.w - cpad - tx;
        draw_wrapped(
            surf,
            text,
            tx,
            card.y + cpad + s(1.0, scale),
            tw_avail,
            2,
            message,
            FONT_BODY_LPX,
            scale,
            FontRole::UiBold,
            pal.text,
        );

        // Full-pill progress track
        let bar_x = card.x + cpad;
        let bar_w = card.w - cpad * 2;
        let bar_h = s(10.0, scale).max(6);
        let bar_y = card.y + card.h - cpad - s(24.0, scale) - bar_h;
        let bar_r = bar_h / 2;
        fill_rounded_rect(surf, bar_x, bar_y, bar_w, bar_h, bar_r, pal.card2);
        stroke_rounded_rect(surf, bar_x, bar_y, bar_w, bar_h, bar_r, bpx(scale), pal.border);

        let fill_w = (bar_w * (pct.min(100) as i32)) / 100;
        if fill_w > 0 {
            let fw = fill_w.max(bar_h.min(bar_w));
            fill_rounded_rect(surf, bar_x, bar_y, fw, bar_h, bar_r, pal.accent);
        }

        // Step label + percentage badge
        let row_y = bar_y + bar_h + s(8.0, scale);
        let pct_str = format!("{}%", pct.min(100));
        let pct_h = s(20.0, scale);
        let pct_w = text.measure_width(&pct_str, FONT_TINY_LPX, scale, FontRole::UiBold)
            + s(16.0, scale);
        draw_pill_badge(
            surf,
            text,
            bar_x + bar_w - pct_w,
            row_y,
            pct_h,
            &pct_str,
            FONT_TINY_LPX,
            FontRole::UiBold,
            pal.accent_soft,
            None,
            pal.accent,
            scale,
        );
        let step_max = (bar_w - pct_w - s(10.0, scale)).max(40);
        let shown_step = text.elide_right(step, step_max, FONT_SMALL_LPX, scale, FontRole::UiRegular);
        let sbase = center_baseline(text, row_y, pct_h, FONT_SMALL_LPX, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            bar_x,
            sbase,
            bar_x + step_max,
            &shown_step,
            FONT_SMALL_LPX,
            scale,
            FontRole::UiRegular,
            pal.text_muted,
        );

        draw_pill_button(
            surf,
            text,
            icons,
            cancel_r,
            cancel_lbl,
            None,
            ButtonKind::Secondary,
            false,
            cancelable,
            hov,
            prs,
            FONT_BODY_LPX,
            scale,
            pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    render_prog(&mut surf, text, icons, pct, &step, hover_cancel, press_cancel);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let _ = surf.present(conn, win.window, win.gc, win.depth);

    let result;
    loop {
        if let Some(done) = poll_done() {
            result = Some(done);
            break;
        }
        if let Some((np, ns)) = poll_progress() {
            if np != pct || ns != step {
                pct = np;
                step = ns;
                render_prog(&mut surf, text, icons, pct, &step, hover_cancel, press_cancel);
            }
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.count == 0 => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::ClientMessage(cm) => {
                    if cancelable
                        && cm.type_ == win.wm_protocols
                        && cm.data.as_data32().first().copied() == Some(win.wm_delete_window)
                    {
                        cursors.release(conn);
                        surf.release(conn);
                        let _ = conn.destroy_window(win.window);
                        let _ = conn.free_gc(win.gc);
                        let _ = conn.flush();
                        return None;
                    }
                }
                Event::MotionNotify(m) if cancelable => {
                    let nh = cancel_r.contains(m.event_x as i32, m.event_y as i32);
                    if nh != hover_cancel {
                        hover_cancel = nh;
                        cursors.set(
                            conn,
                            win.window,
                            if nh { CursorKind::Pointer } else { CursorKind::Wait },
                        );
                        render_prog(&mut surf, text, icons, pct, &step, hover_cancel, press_cancel);
                    }
                }
                Event::ButtonPress(bp) if bp.detail == 1 && cancelable => {
                    if cancel_r.contains(bp.event_x as i32, bp.event_y as i32) {
                        press_cancel = true;
                        render_prog(&mut surf, text, icons, pct, &step, hover_cancel, press_cancel);
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 && cancelable => {
                    let was = press_cancel;
                    press_cancel = false;
                    if was && cancel_r.contains(br.event_x as i32, br.event_y as i32) {
                        cursors.release(conn);
                        surf.release(conn);
                        let _ = conn.destroy_window(win.window);
                        let _ = conn.free_gc(win.gc);
                        let _ = conn.flush();
                        return None;
                    }
                    render_prog(&mut surf, text, icons, pct, &step, hover_cancel, press_cancel);
                }
                Event::KeyPress(kp)
                    if cancelable && keys.is_keycode(kp.detail, shm_surface::XK_ESCAPE) =>
                {
                    cursors.release(conn);
                    surf.release(conn);
                    let _ = conn.destroy_window(win.window);
                    let _ = conn.free_gc(win.gc);
                    let _ = conn.flush();
                    return None;
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(16));
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    result
}

// --------------------------------------------------------------------------- Warning Confirm Dialogs & MessageBox

#[allow(clippy::too_many_arguments)]
fn show_warning_confirm(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconCache,
    heading: &str,
    sub_body: Option<&str>,
    warnings: &[String],
    ok_label: &str,
    ok_shield: bool,
    scale: f32,
    pal: &Palette,
) -> bool {
    let w = s(468.0, scale) as u32;
    let pad = s(16.0, scale);
    let cpad = s(14.0, scale);
    let (_, _, lh_head) = text.line_metrics(13.0, scale, FontRole::UiBold);
    let (_, _, lh_body) = text.line_metrics(FONT_BODY_LPX, scale, FontRole::UiRegular);
    let line_h_head = lh_head.max(s(18.0, scale));
    let line_h_body = lh_body.max(s(16.5, scale));

    let head_w = (w as i32) - pad * 2 - cpad * 2 - s(48.0, scale);
    let head_lines = wrap_lines(text, heading, head_w, 13.0, scale, FontRole::UiBold).len();
    let mut main_card_h = cpad * 2 + (head_lines as i32 * line_h_head).max(s(36.0, scale));
    if let Some(sub) = sub_body {
        let sl = wrap_lines(
            text,
            sub,
            (w as i32) - pad * 2 - cpad * 2,
            FONT_BODY_LPX,
            scale,
            FontRole::UiRegular,
        )
        .len();
        main_card_h += s(8.0, scale) + sl as i32 * line_h_body;
    }

    let mut warn_card_h = 0;
    if !warnings.is_empty() {
        let ww_text = (w as i32) - pad * 2 - cpad * 2;
        let mut inner = 0;
        for wn in warnings {
            let wl = wrap_lines(text, wn, ww_text, FONT_BODY_LPX, scale, FontRole::UiRegular).len();
            inner += wl as i32 * line_h_body + s(4.0, scale);
        }
        warn_card_h = cpad * 2 + inner;
    }

    let bh = s(32.0, scale);
    let h = (pad * 2
        + main_card_h
        + if warn_card_h > 0 {
            s(10.0, scale) + warn_card_h
        } else {
            0
        }
        + s(14.0, scale)
        + bh)
        .max(s(154.0, scale)) as u32;

    let screen = &conn.setup().roots[screen_num];
    let x = ((screen.width_in_pixels as i32) - (w as i32)) / 2;
    let y = ((screen.height_in_pixels as i32) - (h as i32)) / 2;
    let (cx, cy, cw, ch) = window_geom::clamp_to_workarea(conn, screen_num, x, y, w, h, w, h);

    let mask = EventMask::EXPOSURE
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION;
    let Ok(win) = window_geom::create_zero_flicker_window(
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
    ) else {
        return false;
    };
    window_geom::set_window_title(conn, win.window, i18n::tr(NAME));
    window_geom::set_wm_class(conn, win.window, APP, APP);

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);

    let cancel_lbl = i18n::t(MsgKey::Cancel);
    let cancel_w = (text.measure_width(cancel_lbl, FONT_BODY_LPX, scale, FontRole::UiRegular)
        + s(28.0, scale))
    .max(s(92.0, scale));
    let ok_w = (text.measure_width(ok_label, FONT_BODY_LPX, scale, FontRole::UiBold)
        + s(if ok_shield { 46.0 } else { 30.0 }, scale))
    .max(s(104.0, scale));
    let by = (ch as i32) - pad - bh;
    let cancel_r = Rect::new((cw as i32) - pad - cancel_w, by, cancel_w, bh);
    let ok_r = Rect::new(cancel_r.x - s(8.0, scale) - ok_w, by, ok_w, bh);

    let mut hov = 0u8;
    let mut prs = 0u8;

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, icons: &mut IconCache, h: u8, p: u8| {
        let ww = surf.width() as i32;
        surf.clear(pal.dialog);

        // Main heading card
        let card_w = ww - pad * 2;
        draw_card(surf, pad, pad, card_w, main_card_h, scale, &pal.tok);
        let well_sz = s(36.0, scale);
        let well_r = ModernTokens::radius_px(9, well_sz, well_sz, scale);
        fill_rounded_rect(
            surf,
            pad + cpad,
            pad + cpad,
            well_sz,
            well_sz,
            well_r,
            pal.danger_soft,
        );
        let ic20 = s(20.0, scale) as u32;
        surf.blit_icon(
            pad + cpad + (well_sz - ic20 as i32) / 2,
            pad + cpad + (well_sz - ic20 as i32) / 2,
            icons.get(CleanupIcon::Warning, ic20, pal.danger),
        );
        let used = draw_wrapped(
            surf,
            text,
            pad + cpad + well_sz + s(12.0, scale),
            pad + cpad + s(1.0, scale),
            card_w - cpad * 2 - well_sz - s(12.0, scale),
            4,
            heading,
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        if let Some(sub) = sub_body {
            let sy = pad + cpad + used.max(well_sz) + s(8.0, scale);
            draw_wrapped(
                surf,
                text,
                pad + cpad,
                sy,
                card_w - cpad * 2,
                4,
                sub,
                FONT_BODY_LPX,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );
        }

        // Danger warning callout card
        if !warnings.is_empty() {
            let wy = pad + main_card_h + s(10.0, scale);
            let wr = ModernTokens::radius_px(pal.tok.r_input, card_w, warn_card_h, scale);
            fill_rounded_rect(surf, pad, wy, card_w, warn_card_h, wr, pal.danger_soft);
            stroke_rounded_rect(
                surf,
                pad,
                wy,
                card_w,
                warn_card_h,
                wr,
                bpx(scale),
                mix_rgb(pal.danger, pal.border, 0.45),
            );
            let mut cy_cur = wy + cpad;
            for wn in warnings {
                let u = draw_wrapped(
                    surf,
                    text,
                    pad + cpad,
                    cy_cur,
                    card_w - cpad * 2,
                    4,
                    wn,
                    FONT_BODY_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.warn_text,
                );
                cy_cur += u + s(4.0, scale);
            }
        }

        draw_pill_button(
            surf,
            text,
            icons,
            ok_r,
            ok_label,
            if ok_shield {
                Some(CleanupIcon::Shield)
            } else {
                None
            },
            ButtonKind::Danger,
            false,
            true,
            h == 1,
            p == 1,
            FONT_BODY_LPX,
            scale,
            pal,
        );
        draw_pill_button(
            surf,
            text,
            icons,
            cancel_r,
            cancel_lbl,
            None,
            ButtonKind::Secondary,
            true,
            true,
            h == 2,
            p == 2,
            FONT_BODY_LPX,
            scale,
            pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    render(&mut surf, text, icons, hov, prs);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let _ = surf.present(conn, win.window, win.gc, win.depth);

    let mut accepted = false;
    while let Ok(ev) = conn.wait_for_event() {
        match ev {
            Event::Expose(e) if e.count == 0 => {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            Event::ClientMessage(cm) => {
                if cm.type_ == win.wm_protocols
                    && cm.data.as_data32().first().copied() == Some(win.wm_delete_window)
                {
                    break;
                }
            }
            Event::MotionNotify(m) => {
                let nh = if ok_r.contains(m.event_x as i32, m.event_y as i32) {
                    1
                } else if cancel_r.contains(m.event_x as i32, m.event_y as i32) {
                    2
                } else {
                    0
                };
                if nh != hov {
                    hov = nh;
                    cursors.set(
                        conn,
                        win.window,
                        if nh != 0 {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        },
                    );
                    render(&mut surf, text, icons, hov, prs);
                }
            }
            Event::ButtonPress(bp) if bp.detail == 1 => {
                if ok_r.contains(bp.event_x as i32, bp.event_y as i32) {
                    prs = 1;
                    render(&mut surf, text, icons, hov, prs);
                } else if cancel_r.contains(bp.event_x as i32, bp.event_y as i32) {
                    prs = 2;
                    render(&mut surf, text, icons, hov, prs);
                }
            }
            Event::ButtonRelease(br) if br.detail == 1 => {
                let was = prs;
                prs = 0;
                if was == 1 && ok_r.contains(br.event_x as i32, br.event_y as i32) {
                    accepted = true;
                    break;
                } else if was == 2 && cancel_r.contains(br.event_x as i32, br.event_y as i32) {
                    break;
                }
                render(&mut surf, text, icons, hov, prs);
            }
            Event::KeyPress(kp)
                if keys.is_keycode(kp.detail, shm_surface::XK_ESCAPE)
                    || keys.is_keycode(kp.detail, shm_surface::XK_RETURN) =>
            {
                // Cancel is default on destructive confirm dialogs
                break;
            }
            _ => {}
        }
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    accepted
}

fn show_message_box(
    conn: &RustConnection,
    screen_num: usize,
    text: &mut TextEngine,
    icons: &mut IconCache,
    msg: &str,
    scale: f32,
    pal: &Palette,
) {
    let w = s(440.0, scale) as u32;
    let pad = s(16.0, scale);
    let cpad = s(14.0, scale);
    let (_, _, lh) = text.line_metrics(FONT_BODY_LPX, scale, FontRole::UiRegular);
    let line_h = lh.max(s(17.0, scale));
    let lines = wrap_lines(
        text,
        msg,
        (w as i32) - pad * 2 - cpad * 2,
        FONT_BODY_LPX,
        scale,
        FontRole::UiRegular,
    );
    let card_h = (cpad * 2 + (lines.len().min(12) as i32) * line_h).max(s(56.0, scale));
    let bh = s(30.0, scale);
    let h = (pad * 2 + card_h + s(12.0, scale) + bh).max(s(128.0, scale)) as u32;

    let screen = &conn.setup().roots[screen_num];
    let x = ((screen.width_in_pixels as i32) - (w as i32)) / 2;
    let y = ((screen.height_in_pixels as i32) - (h as i32)) / 2;
    let (cx, cy, cw, ch) = window_geom::clamp_to_workarea(conn, screen_num, x, y, w, h, w, h);

    let mask = EventMask::EXPOSURE
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION;
    let Ok(win) = window_geom::create_zero_flicker_window(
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
    ) else {
        return;
    };
    window_geom::set_window_title(conn, win.window, i18n::tr(NAME));
    window_geom::set_wm_class(conn, win.window, APP, APP);

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);

    let ok_lbl = i18n::t(MsgKey::Ok);
    let bw = (text.measure_width(ok_lbl, FONT_BODY_LPX, scale, FontRole::UiBold)
        + s(28.0, scale))
    .max(s(88.0, scale));
    let ok_r = Rect::new((cw as i32) - pad - bw, (ch as i32) - pad - bh, bw, bh);
    let mut hov = false;
    let mut prs = false;

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, icons: &mut IconCache, h: bool, p: bool| {
        let ww = surf.width() as i32;
        surf.clear(pal.dialog);
        draw_card(surf, pad, pad, ww - pad * 2, card_h, scale, &pal.tok);
        draw_wrapped(
            surf,
            text,
            pad + cpad,
            pad + cpad,
            ww - pad * 2 - cpad * 2,
            12,
            msg,
            FONT_BODY_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        draw_pill_button(
            surf,
            text,
            icons,
            ok_r,
            ok_lbl,
            None,
            ButtonKind::Primary,
            true,
            true,
            h,
            p,
            FONT_BODY_LPX,
            scale,
            pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };

    render(&mut surf, text, icons, hov, prs);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let _ = surf.present(conn, win.window, win.gc, win.depth);

    while let Ok(ev) = conn.wait_for_event() {
        match ev {
            Event::Expose(e) if e.count == 0 => {
                let _ = surf.present(conn, win.window, win.gc, win.depth);
            }
            Event::ClientMessage(cm) => {
                if cm.type_ == win.wm_protocols
                    && cm.data.as_data32().first().copied() == Some(win.wm_delete_window)
                {
                    break;
                }
            }
            Event::MotionNotify(m) => {
                let nh = ok_r.contains(m.event_x as i32, m.event_y as i32);
                if nh != hov {
                    hov = nh;
                    cursors.set(
                        conn,
                        win.window,
                        if nh { CursorKind::Pointer } else { CursorKind::Arrow },
                    );
                    render(&mut surf, text, icons, hov, prs);
                }
            }
            Event::ButtonPress(bp) if bp.detail == 1 => {
                if ok_r.contains(bp.event_x as i32, bp.event_y as i32) {
                    prs = true;
                    render(&mut surf, text, icons, hov, prs);
                }
            }
            Event::ButtonRelease(br) if br.detail == 1 => {
                let was = prs;
                prs = false;
                if was && ok_r.contains(br.event_x as i32, br.event_y as i32) {
                    break;
                }
                render(&mut surf, text, icons, hov, prs);
            }
            Event::KeyPress(kp)
                if keys.is_keycode(kp.detail, shm_surface::XK_RETURN)
                    || keys.is_keycode(kp.detail, shm_surface::XK_ESCAPE) =>
            {
                break;
            }
            _ => {}
        }
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
}

// --------------------------------------------------------------------------- Main Disk Cleanup Dialog

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    DiskCleanup,
    MoreOptions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    None,
    Tab(ActiveTab),
    RescanBtn,
    CleanBtn,
    SelectAllBtn,
    DeselectAllBtn,
    CatRow(usize),
    CatToggle(usize),
    CatScrollThumb,
    CatScrollTrack,
    KernelScrollThumb,
    KernelScrollTrack,
    SenseToggle,
    JournalCombo,
    KernelRow(usize),
    SystemFilesBtn,
    ViewFilesBtn,
    ProgramsBtn,
    RestoreBtn,
    CancelBtn,
}

#[derive(Default)]
struct Layout {
    tab_cleanup: Rect,
    tab_more: Rect,
    rescan_btn: Rect,
    clean_btn: Rect,
    select_all_btn: Rect,
    deselect_all_btn: Rect,
    list_viewport: Rect,
    list_inner: Rect,
    list_sb: Option<VScrollbar>,
    list_rows: Vec<(usize, Rect, Rect)>, // (entry_idx, card_rect, toggle_hit_rect)
    sense_row: Rect,
    journal_combo: Rect,
    kernel_box: Rect,
    kernel_sb: Option<VScrollbar>,
    kernel_rows: Vec<(usize, Rect)>, // (kernel_idx, row_rect)
    system_btn: Rect,
    view_btn: Rect,
    programs_btn: Rect,
    restore_btn: Rect,
    cancel_btn: Rect,
}

struct MainDialog {
    win: window_geom::ZeroFlickerWindow,
    geom_store: Option<WindowGeomStore>,
    surf: ShmSurface,
    cursors: CursorManager,
    keys: PhysicalKeys,
    wheel: WheelCoalescer,
    scale: f32,
    win_scale: WindowScale,
    theme_cache: ThemeCache,
    theme_override: Option<String>,
    pal: Palette,
    ctx: Ctx,
    drive: DriveInfo,
    report: ScanReport,
    tab: ActiveTab,
    ticked: HashSet<String>,
    selected_idx: usize,
    list_scroll: usize,
    journal_choice: Value,
    kernel_ticks: HashSet<String>,
    kernel_scroll: usize,
    sense_checked: bool,
    sense_status_text: String,
    restore_state: RestoreState,
    layout: Layout,
    hover: Hit,
    pressed: Hit,
    sb_drag: Option<(bool, i32)>,
}

impl MainDialog {
    #[allow(clippy::too_many_arguments)]
    fn new(
        conn: &RustConnection,
        screen_num: usize,
        ctx: Ctx,
        drive: DriveInfo,
        report: ScanReport,
        scale: f32,
        theme_override: Option<String>,
        theme_cache: ThemeCache,
    ) -> Self {
        let pal = Palette::from_snapshot(theme_cache.snapshot(), theme_override.as_deref());
        let geom_store = WindowGeomStore::for_app(APP).ok();
        let place_hint = geom_store
            .as_ref()
            .and_then(|st| st.load("main", scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2));
        let scale = WindowScale::guess(conn, screen_num, place_hint);
        let def_w = s(DEFAULT_LOGICAL_W, scale).max(540) as u32;
        let def_h = s(DEFAULT_LOGICAL_H, scale).max(480) as u32;
        let min_w = s(MIN_LOGICAL_W, scale).max(460) as u32;
        let min_h = s(MIN_LOGICAL_H, scale).max(420) as u32;

        let screen = &conn.setup().roots[screen_num];
        let centered_x = ((screen.width_in_pixels as i32) - (def_w as i32)) / 2;
        let centered_y = ((screen.height_in_pixels as i32) - (def_h as i32)) / 2;
        let saved = geom_store
            .as_ref()
            .and_then(|st| st.load("main", scale))
            .unwrap_or_else(|| SavedGeom::new(centered_x, centered_y, def_w, def_h, false, scale));
        let (x, y, w, h) = window_geom::clamp_to_workarea(
            conn,
            screen_num,
            saved.x,
            saved.y,
            saved.w.max(min_w),
            saved.h.max(min_h),
            min_w,
            min_h,
        );

        let mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW;
        let win = window_geom::create_zero_flicker_window(
            conn,
            screen_num,
            x,
            y,
            w,
            h,
            min_w,
            min_h,
            None,
            mask,
        )
        .expect("create main Disk Cleanup window");

        let dname = report
            .drive
            .as_ref()
            .map(display_drive_name)
            .unwrap_or_else(|| display_drive_name(&drive));
        let win_title = if i18n::current_locale() == "en" {
            format!("{NAME} for {dname}")
        } else {
            format!("{} — {dname}", i18n::tr(NAME))
        };
        window_geom::set_window_title(conn, win.window, &win_title);
        window_geom::set_wm_class(conn, win.window, APP, APP);
        let win_scale = WindowScale::attach(conn, win.root, win.window, scale);

        let mut surf = ShmSurface::new(conn);
        surf.ensure_size(conn, w, h);
        let cursors = CursorManager::new(conn, screen_num, scale);
        let keys = PhysicalKeys::from_connection(conn);

        let mut dlg = Self {
            win,
            geom_store,
            surf,
            cursors,
            keys,
            wheel: WheelCoalescer::new(),
            scale,
            win_scale,
            theme_cache,
            theme_override,
            pal,
            ctx,
            drive,
            report,
            tab: ActiveTab::DiskCleanup,
            ticked: HashSet::new(),
            selected_idx: 0,
            list_scroll: 0,
            journal_choice: json!({"vacuum_size": JOURNAL_DEFAULT_SIZE}),
            kernel_ticks: HashSet::new(),
            kernel_scroll: 0,
            sense_checked: false,
            sense_status_text: i18n::tr("Schedule: off").to_string(),
            restore_state: RestoreState::default(),
            layout: Layout::default(),
            hover: Hit::None,
            pressed: Hit::None,
            sb_drag: None,
        };
        dlg.sync_from_report();
        dlg.refresh_sense_ui();
        dlg
    }

    fn sync_from_report(&mut self) {
        self.ticked.clear();
        self.kernel_ticks.clear();
        self.list_scroll = 0;
        self.kernel_scroll = 0;
        self.selected_idx = 0;
        for e in &self.report.categories {
            if e.default && e.available && e.id != "kernels" {
                self.ticked.insert(e.id.clone());
            }
        }
        if self.report.system {
            self.restore_state = restore::state();
        }
    }

    fn refresh_sense_ui(&mut self) {
        let cfg = sense::load_settings(&self.ctx);
        let st = sense::timer_status(&self.ctx);
        self.sense_checked = cfg.storage_sense && st.installed && st.enabled;
        self.sense_status_text = if cfg.storage_sense && st.installed && st.enabled && st.active {
            if i18n::current_locale() == "en" {
                format!("Daily ({} active)", st.unit)
            } else {
                format!("{} ({}: {})", i18n::tr("Daily"), st.unit, i18n::tr("Active").to_lowercase())
            }
        } else if cfg.storage_sense && st.installed && st.enabled {
            if i18n::current_locale() == "en" {
                format!("Daily ({} enabled)", st.unit)
            } else {
                format!("{} ({}: {})", i18n::tr("Daily"), st.unit, i18n::tr("Enabled").to_lowercase())
            }
        } else if cfg.storage_sense {
            i18n::tr("Timer inactive — toggle to activate").to_string()
        } else {
            i18n::tr("Off").to_string()
        };
    }

    fn size_of(&self, e: &CategoryReport) -> u64 {
        if e.id == "journal" {
            if let Some(key) = self.journal_choice.get("vacuum_size").and_then(Value::as_str) {
                return e.journal_estimate(key).unwrap_or(0);
            }
            return e.size;
        }
        if e.id == "kernels" {
            return e
                .kernels()
                .iter()
                .filter(|k| self.kernel_ticks.contains(&k.version))
                .map(|k| k.size)
                .sum();
        }
        e.size
    }

    fn total_ticked(&self) -> u64 {
        self.report
            .categories
            .iter()
            .filter(|e| e.available && self.ticked.contains(&e.id))
            .map(|e| self.size_of(e))
            .sum()
    }

    fn selected_count(&self) -> usize {
        self.report
            .categories
            .iter()
            .filter(|e| e.available && self.ticked.contains(&e.id))
            .count()
    }

    fn available_count(&self) -> usize {
        self.report
            .categories
            .iter()
            .filter(|e| e.available)
            .count()
    }

    fn has_selected_cleanable(&self) -> bool {
        self.selected_count() > 0
    }

    fn total_free_up_to(&self) -> u64 {
        let mut all: u64 = self
            .report
            .categories
            .iter()
            .filter(|e| e.available && e.id != "kernels")
            .map(|e| if e.id == "journal" { self.size_of(e) } else { e.size })
            .sum();
        if let Some(k) = self.report.categories.iter().find(|e| e.id == "kernels") {
            if k.available {
                all += k.offered_kernels_size();
            }
        }
        all
    }

    fn selected_entry(&self) -> Option<&CategoryReport> {
        self.report.categories.get(self.selected_idx)
    }

    fn card_h(&self) -> i32 {
        s(58.0, self.scale).max(46)
    }

    fn card_gap(&self) -> i32 {
        s(8.0, self.scale).max(5)
    }

    fn card_stride(&self) -> i32 {
        self.card_h() + self.card_gap()
    }

    fn visible_list_rows(&self) -> usize {
        let stride = self.card_stride().max(1);
        let h = self.layout.list_inner.h + self.card_gap();
        (h / stride).max(1) as usize
    }

    fn ensure_selected_visible(&mut self) {
        let vis = self.visible_list_rows();
        if self.selected_idx < self.list_scroll {
            self.list_scroll = self.selected_idx;
        } else if self.selected_idx >= self.list_scroll + vis {
            self.list_scroll = self.selected_idx + 1 - vis;
        }
    }

    fn current_options(&self) -> HashMap<String, Value> {
        let mut o = HashMap::new();
        o.insert("journal".into(), self.journal_choice.clone());
        if !self.kernel_ticks.is_empty() {
            let mut vs: Vec<String> = self.kernel_ticks.iter().cloned().collect();
            vs.sort();
            o.insert("kernels".into(), json!({"versions": vs}));
        }
        o
    }

    fn render(&mut self, conn: &RustConnection, text: &mut TextEngine, icons: &mut IconCache) {
        let ww = self.surf.width() as i32;
        let hh = self.surf.height() as i32;
        let sc = self.scale;
        let bw = bpx(sc);
        let pal = self.pal;

        self.surf.clear(pal.dialog);
        self.layout = Layout::default();

        let outer = s(16.0, sc);
        let pw = (ww - outer * 2).max(s(320.0, sc));
        let mut cy = outer;

        // 1. Compact Header Bar
        let hdr_h = s(34.0, sc);
        let well_sz = s(30.0, sc);
        let well_y = cy + (hdr_h - well_sz) / 2;
        let well_r = ModernTokens::radius_px(8, well_sz, well_sz, sc);
        fill_rounded_rect(&mut self.surf, outer, well_y, well_sz, well_sz, well_r, pal.accent_soft);
        let ic18 = s(18.0, sc) as u32;
        self.surf.blit_icon(
            outer + (well_sz - ic18 as i32) / 2,
            well_y + (well_sz - ic18 as i32) / 2,
            icons.get(CleanupIcon::App, ic18, pal.accent),
        );

        let app_title = i18n::tr(NAME);
        let title_x = outer + well_sz + s(10.0, sc);
        let title_w = text.measure_width(app_title, FONT_TITLE_LPX, sc, FontRole::UiBold);
        let title_base = center_baseline(text, cy, hdr_h, FONT_TITLE_LPX, sc, FontRole::UiBold);
        self.surf.draw_text(
            text,
            title_x,
            title_base,
            title_x + title_w + s(4.0, sc),
            app_title,
            FONT_TITLE_LPX,
            sc,
            FontRole::UiBold,
            pal.text,
        );

        // Right-side header controls: either segmented tabs (system mode) or System Files pill
        let right_edge = outer + pw;
        let right_controls_x = if self.report.system {
            let tab_h = s(28.0, sc);
            let tab_y = cy + (hdr_h - tab_h) / 2;
            let t1_lbl = i18n::tr("Disk Cleanup");
            let t2_lbl = i18n::tr("More Options");
            let t1_w = text.measure_width(t1_lbl, FONT_SMALL_LPX, sc, FontRole::UiBold)
                + s(22.0, sc);
            let t2_w = text.measure_width(t2_lbl, FONT_SMALL_LPX, sc, FontRole::UiBold)
                + s(22.0, sc);
            let track_pad = s(3.0, sc);
            let track_w = t1_w + t2_w + track_pad * 2;
            let track_h = tab_h + track_pad * 2;
            let track_x = right_edge - track_w;
            let track_y = tab_y - track_pad;
            let track_r = track_h / 2;

            fill_rounded_rect(&mut self.surf, track_x, track_y, track_w, track_h, track_r, pal.tok.sidebar);
            stroke_rounded_rect(&mut self.surf, track_x, track_y, track_w, track_h, track_r, bw, pal.border);

            self.layout.tab_cleanup = Rect::new(track_x + track_pad, tab_y, t1_w, tab_h);
            self.layout.tab_more = Rect::new(track_x + track_pad + t1_w, tab_y, t2_w, tab_h);

            for (tab_id, rect, label) in [
                (ActiveTab::DiskCleanup, self.layout.tab_cleanup, t1_lbl),
                (ActiveTab::MoreOptions, self.layout.tab_more, t2_lbl),
            ] {
                let active = self.tab == tab_id;
                let hovered = self.hover == Hit::Tab(tab_id);
                let tr = rect.h / 2;
                if active {
                    fill_rounded_rect(&mut self.surf, rect.x, rect.y, rect.w, rect.h, tr, pal.accent_soft);
                    stroke_rounded_rect(&mut self.surf, rect.x, rect.y, rect.w, rect.h, tr, bw, pal.accent);
                } else if hovered {
                    fill_rounded_rect(&mut self.surf, rect.x, rect.y, rect.w, rect.h, tr, pal.card_hover);
                }
                let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
                let fg = if active { pal.text } else { pal.text_muted };
                let tw = text.measure_width(label, FONT_SMALL_LPX, sc, role);
                let tb = center_baseline(text, rect.y, rect.h, FONT_SMALL_LPX, sc, role);
                self.surf.draw_text(
                    text,
                    rect.x + (rect.w - tw) / 2,
                    tb,
                    rect.x + rect.w - s(4.0, sc),
                    label,
                    FONT_SMALL_LPX,
                    sc,
                    role,
                    fg,
                );
            }
            track_x - s(10.0, sc)
        } else {
            let sys_label = if pw >= s(600.0, sc) {
                i18n::tr("Clean up system files")
            } else {
                i18n::tr("System files")
            };
            let btn_h = s(30.0, sc);
            let sys_w = text.measure_width(sys_label, FONT_SMALL_LPX, sc, FontRole::UiRegular)
                + s(40.0, sc);
            self.layout.system_btn = Rect::new(
                right_edge - sys_w,
                cy + (hdr_h - btn_h) / 2,
                sys_w,
                btn_h,
            );
            draw_pill_button(
                &mut self.surf,
                text,
                icons,
                self.layout.system_btn,
                sys_label,
                Some(CleanupIcon::Shield),
                ButtonKind::Secondary,
                false,
                true,
                self.hover == Hit::SystemFilesBtn,
                self.pressed == Hit::SystemFilesBtn,
                FONT_SMALL_LPX,
                sc,
                &pal,
            );
            self.layout.system_btn.x - s(10.0, sc)
        };

        // Drive pill next to title
        let dname = self
            .report
            .drive
            .as_ref()
            .map(display_drive_name)
            .unwrap_or_else(|| display_drive_name(&self.drive));
        let pill_x = title_x + title_w + s(10.0, sc);
        let pill_avail = right_controls_x - pill_x;
        if pill_avail >= s(72.0, sc) {
            let pill_h = s(24.0, sc);
            let pill_y = cy + (hdr_h - pill_h) / 2;
            let ic13 = s(13.0, sc) as u32;
            let d_max_w = (pill_avail - ic13 as i32 - s(24.0, sc)).max(32);
            let d_shown = text.elide_right(&dname, d_max_w, FONT_SMALL_LPX, sc, FontRole::UiRegular);
            let d_tw = text.measure_width(&d_shown, FONT_SMALL_LPX, sc, FontRole::UiRegular);
            let pill_w = (ic13 as i32 + d_tw + s(20.0, sc)).min(pill_avail);
            let pr = pill_h / 2;
            fill_rounded_rect(&mut self.surf, pill_x, pill_y, pill_w, pill_h, pr, pal.card2);
            stroke_rounded_rect(&mut self.surf, pill_x, pill_y, pill_w, pill_h, pr, bw, pal.border);
            self.surf.blit_icon(
                pill_x + s(7.0, sc),
                pill_y + (pill_h - ic13 as i32) / 2,
                icons.get(CleanupIcon::Drive, ic13, pal.text_muted),
            );
            let db = center_baseline(text, pill_y, pill_h, FONT_SMALL_LPX, sc, FontRole::UiRegular);
            self.surf.draw_text(
                text,
                pill_x + s(11.0, sc) + ic13 as i32,
                db,
                pill_x + pill_w - s(6.0, sc),
                &d_shown,
                FONT_SMALL_LPX,
                sc,
                FontRole::UiRegular,
                pal.text,
            );
        }

        cy += hdr_h + s(12.0, sc);

        // 2. Active Tab Body
        let body_bottom = hh - outer;
        match self.tab {
            ActiveTab::DiskCleanup => self.render_cleanup_tab(outer, cy, pw, body_bottom, text, icons),
            ActiveTab::MoreOptions => self.render_more_tab(outer, cy, pw, body_bottom, text, icons),
        }

        let _ = self.surf.present(conn, self.win.window, self.win.gc, self.win.depth);
    }

    fn render_cleanup_tab(
        &mut self,
        px: i32,
        start_y: i32,
        pw: i32,
        bottom_y: i32,
        text: &mut TextEngine,
        icons: &mut IconCache,
    ) {
        let sc = self.scale;
        let bw = bpx(sc);
        let pal = self.pal;
        let mut cy = start_y;

        // ---- Hero Reclaimable Space Card (12 lpx rounded) ----
        let hero_h = s(122.0, sc);
        let hero = Rect::new(px, cy, pw, hero_h);
        draw_card(&mut self.surf, hero.x, hero.y, hero.w, hero.h, sc, &pal.tok);

        let hpad_x = s(16.0, sc);
        let hpad_y = s(13.0, sc);
        let hx = hero.x + hpad_x;
        let hw = hero.w - hpad_x * 2;

        // Right-aligned hero CTAs: [Rescan] [Clean selected files]
        let cta_h = s(34.0, sc);
        let cta_y = hero.y + hpad_y + s(10.0, sc);
        let clean_label = if pw >= s(580.0, sc) {
            i18n::tr("Clean selected files")
        } else {
            i18n::tr("Clean selected")
        };
        let rescan_lbl = i18n::tr("Rescan");
        let clean_w = text.measure_width(clean_label, FONT_BODY_LPX, sc, FontRole::UiBold)
            + s(44.0, sc);
        let rescan_w = text.measure_width(rescan_lbl, FONT_BODY_LPX, sc, FontRole::UiRegular)
            + s(28.0, sc);
        let cta_gap = s(8.0, sc);

        self.layout.clean_btn = Rect::new(hx + hw - clean_w, cta_y, clean_w, cta_h);
        self.layout.rescan_btn = Rect::new(
            self.layout.clean_btn.x - cta_gap - rescan_w,
            cta_y,
            rescan_w,
            cta_h,
        );

        let can_clean = self.has_selected_cleanable();
        draw_pill_button(
            &mut self.surf,
            text,
            icons,
            self.layout.rescan_btn,
            rescan_lbl,
            None,
            ButtonKind::Secondary,
            false,
            true,
            self.hover == Hit::RescanBtn,
            self.pressed == Hit::RescanBtn,
            FONT_BODY_LPX,
            sc,
            &pal,
        );
        draw_pill_button(
            &mut self.surf,
            text,
            icons,
            self.layout.clean_btn,
            clean_label,
            Some(CleanupIcon::App),
            ButtonKind::Primary,
            true,
            can_clean,
            self.hover == Hit::CleanBtn,
            self.pressed == Hit::CleanBtn,
            FONT_BODY_LPX,
            sc,
            &pal,
        );

        // Hero left column: Eyebrow + bold reclaimable size counter + summary caption
        let left_max_x = self.layout.rescan_btn.x - s(14.0, sc);
        let eye_y = hero.y + hpad_y;
        let eye_h = s(16.0, sc);
        let eye_label = i18n::tr("RECLAIMABLE SPACE");
        let eye_w = text.measure_width(eye_label, FONT_TINY_LPX, sc, FontRole::UiBold);
        let eye_base = center_baseline(text, eye_y, eye_h, FONT_TINY_LPX, sc, FontRole::UiBold);
        self.surf.draw_text(
            text,
            hx,
            eye_base,
            left_max_x,
            eye_label,
            FONT_TINY_LPX,
            sc,
            FontRole::UiBold,
            pal.text_muted,
        );

        let sel_n = self.selected_count();
        let avail_n = self.available_count();
        let count_txt = if i18n::current_locale() == "en" {
            format!("{sel_n}/{avail_n} selected")
        } else {
            format!("{sel_n}/{avail_n}")
        };
        let count_x = hx + eye_w + s(8.0, sc);
        let count_w = text.measure_width(&count_txt, FONT_TINY_LPX, sc, FontRole::UiBold) + s(16.0, sc);
        if count_x + count_w <= left_max_x {
            draw_pill_badge(
                &mut self.surf,
                text,
                count_x,
                eye_y - s(1.0, sc),
                s(18.0, sc),
                &count_txt,
                FONT_TINY_LPX,
                FontRole::UiBold,
                if sel_n > 0 { pal.accent_soft } else { pal.card2 },
                None,
                if sel_n > 0 { pal.accent } else { pal.text_muted },
                sc,
            );
        }

        let hero_total = fmt_size(self.total_ticked());
        let num_y = eye_y + eye_h + s(4.0, sc);
        let num_h = s(32.0, sc);
        let num_base = center_baseline(text, num_y, num_h, FONT_HERO_LPX, sc, FontRole::UiBold);
        let num_w = text.measure_width(&hero_total, FONT_HERO_LPX, sc, FontRole::UiBold);
        self.surf.draw_text(
            text,
            hx,
            num_base,
            left_max_x,
            &hero_total,
            FONT_HERO_LPX,
            sc,
            FontRole::UiBold,
            pal.text,
        );

        let cap_x = hx + num_w + s(10.0, sc);
        let cap_avail = left_max_x - cap_x;
        if cap_avail >= s(54.0, sc) {
            let cap_raw = if i18n::current_locale() == "en" {
                format!("of {} reclaimable", fmt_size(self.total_free_up_to()))
            } else {
                format!("/ {} ({})", fmt_size(self.total_free_up_to()), i18n::tr("Available").to_lowercase())
            };
            let cap_shown = text.elide_right(&cap_raw, cap_avail, FONT_SMALL_LPX, sc, FontRole::UiRegular);
            let cap_base = num_base - s(2.0, sc);
            self.surf.draw_text(
                text,
                cap_x,
                cap_base,
                left_max_x,
                &cap_shown,
                FONT_SMALL_LPX,
                sc,
                FontRole::UiRegular,
                pal.text_muted,
            );
        }

        // Visual Breakdown Bar
        let bar_y = hero.y + s(74.0, sc);
        let bar_h = s(10.0, sc).max(6);
        let bar_r = bar_h / 2;
        fill_rounded_rect(&mut self.surf, hx, bar_y, hw, bar_h, bar_r, pal.card2);
        stroke_rounded_rect(&mut self.surf, hx, bar_y, hw, bar_h, bar_r, bw, pal.border);

        let mut segs: Vec<(String, u64, Rgb)> = self
            .report
            .categories
            .iter()
            .filter(|e| e.available && self.ticked.contains(&e.id))
            .map(|e| (display_cat_name(e), self.size_of(e), pal.category_color(&e.id)))
            .filter(|(_, sz, _)| *sz > 0)
            .collect();
        segs.sort_by_key(|a| std::cmp::Reverse(a.1));

        let denom = self.total_free_up_to().max(self.total_ticked()).max(1);
        let inner_bx = hx + bw;
        let inner_bw = (hw - bw * 2).max(0);
        let inner_bh = (bar_h - bw * 2).max(2);
        let seg_gap = s(2.0, sc).max(1);
        let mut sx = inner_bx;
        let max_sx = inner_bx + inner_bw;
        for (_, sz, col) in &segs {
            let rem = max_sx - sx;
            if rem <= 2 {
                break;
            }
            let frac = (*sz as f64) / (denom as f64);
            let seg_w = ((inner_bw as f64 * frac).round() as i32)
                .max(s(5.0, sc))
                .min(rem);
            let sr = (inner_bh / 2).min(seg_w / 2);
            fill_rounded_rect(&mut self.surf, sx, bar_y + bw, seg_w, inner_bh, sr, *col);
            sx += seg_w + seg_gap;
        }

        // Compact legend row beneath the breakdown bar
        let leg_y = bar_y + bar_h + s(10.0, sc);
        let leg_h = s(16.0, sc);
        let leg_base = center_baseline(text, leg_y, leg_h, FONT_TINY_LPX, sc, FontRole::UiRegular);
        if segs.is_empty() {
            let hint = if sel_n > 0 {
                i18n::tr("Selected categories currently hold 0 bytes.")
            } else {
                i18n::tr("Toggle categories below to choose files to clean.")
            };
            self.surf.draw_text(
                text,
                hx,
                leg_base,
                hx + hw,
                hint,
                FONT_TINY_LPX,
                sc,
                FontRole::UiRegular,
                pal.text_muted,
            );
        } else {
            let mut lx = hx;
            let dot = s(7.0, sc).max(5);
            let mut shown_cnt = 0usize;
            for (name, sz, col) in segs.iter().take(4) {
                let short = if name.chars().count() > 20 {
                    let s2: String = name.chars().take(19).collect();
                    format!("{s2}…")
                } else {
                    name.clone()
                };
                let item_txt = format!("{short} {}", fmt_size(*sz));
                let tw = text.measure_width(&item_txt, FONT_TINY_LPX, sc, FontRole::UiRegular);
                let needed = dot + s(5.0, sc) + tw + s(12.0, sc);
                if lx + dot + s(5.0, sc) + tw > hx + hw - s(48.0, sc) && shown_cnt > 0 {
                    break;
                }
                let dy = leg_y + (leg_h - dot) / 2;
                fill_rounded_rect(&mut self.surf, lx, dy, dot, dot, dot / 2, *col);
                self.surf.draw_text(
                    text,
                    lx + dot + s(5.0, sc),
                    leg_base,
                    hx + hw,
                    &item_txt,
                    FONT_TINY_LPX,
                    sc,
                    FontRole::UiRegular,
                    pal.text_muted,
                );
                lx += needed;
                shown_cnt += 1;
            }
            if segs.len() > shown_cnt && lx + s(38.0, sc) <= hx + hw {
                let more = if i18n::current_locale() == "en" {
                    format!("+{} more", segs.len() - shown_cnt)
                } else {
                    format!("+{} {}", segs.len() - shown_cnt, i18n::tr("More").to_lowercase())
                };
                self.surf.draw_text(
                    text,
                    lx,
                    leg_base,
                    hx + hw,
                    &more,
                    FONT_TINY_LPX,
                    sc,
                    FontRole::UiBold,
                    pal.text_muted,
                );
            }
        }

        cy += hero_h + s(12.0, sc);

        // ---- Section Toolbar Row ----
        let tb_h = s(24.0, sc);
        let sel_entry = self.selected_entry().cloned();
        let view_enabled = sel_entry.as_ref().map(|e| e.view_exists()).unwrap_or(false);
        let g_gap = s(6.0, sc);
        let view_lbl = i18n::tr("View files");
        let desel_lbl = i18n::tr("Deselect all");
        let selall_lbl = i18n::tr("Select all");
        let view_w = text.measure_width(view_lbl, FONT_SMALL_LPX, sc, FontRole::UiRegular)
            + s(20.0, sc);
        let desel_w = text.measure_width(desel_lbl, FONT_SMALL_LPX, sc, FontRole::UiRegular)
            + s(20.0, sc);
        let selall_w = text.measure_width(selall_lbl, FONT_SMALL_LPX, sc, FontRole::UiRegular)
            + s(20.0, sc);

        self.layout.view_btn = Rect::new(px + pw - view_w, cy, view_w, tb_h);
        self.layout.deselect_all_btn =
            Rect::new(self.layout.view_btn.x - g_gap - desel_w, cy, desel_w, tb_h);
        self.layout.select_all_btn = Rect::new(
            self.layout.deselect_all_btn.x - g_gap - selall_w,
            cy,
            selall_w,
            tb_h,
        );

        let sec_label = i18n::tr("Cleanup categories");
        let sec_w = text.measure_width(sec_label, FONT_BODY_LPX, sc, FontRole::UiBold);
        let n_badge = if i18n::current_locale() == "en" {
            format!("{} items", self.report.categories.len())
        } else {
            i18n::format_items_count(i18n::current_locale(), self.report.categories.len())
        };
        let nb_w = text.measure_width(&n_badge, FONT_TINY_LPX, sc, FontRole::UiBold) + s(16.0, sc);
        let sec_avail = (self.layout.select_all_btn.x - px - s(8.0, sc)).max(40);
        let shown_sec = text.elide_right(sec_label, sec_avail, FONT_BODY_LPX, sc, FontRole::UiBold);
        let sec_base = center_baseline(text, cy, tb_h, FONT_BODY_LPX, sc, FontRole::UiBold);
        self.surf.draw_text(
            text,
            px,
            sec_base,
            self.layout.select_all_btn.x - s(4.0, sc),
            &shown_sec,
            FONT_BODY_LPX,
            sc,
            FontRole::UiBold,
            pal.text,
        );
        if px + sec_w + s(8.0, sc) + nb_w <= self.layout.select_all_btn.x - s(6.0, sc) {
            draw_pill_badge(
                &mut self.surf,
                text,
                px + sec_w + s(8.0, sc),
                cy + s(2.0, sc),
                s(20.0, sc),
                &n_badge,
                FONT_TINY_LPX,
                FontRole::UiBold,
                pal.card2,
                Some(pal.border),
                pal.text_muted,
                sc,
            );
        }

        draw_pill_button(
            &mut self.surf,
            text,
            icons,
            self.layout.select_all_btn,
            selall_lbl,
            None,
            ButtonKind::Ghost,
            false,
            true,
            self.hover == Hit::SelectAllBtn,
            self.pressed == Hit::SelectAllBtn,
            FONT_SMALL_LPX,
            sc,
            &pal,
        );
        draw_pill_button(
            &mut self.surf,
            text,
            icons,
            self.layout.deselect_all_btn,
            desel_lbl,
            None,
            ButtonKind::Ghost,
            false,
            true,
            self.hover == Hit::DeselectAllBtn,
            self.pressed == Hit::DeselectAllBtn,
            FONT_SMALL_LPX,
            sc,
            &pal,
        );
        draw_pill_button(
            &mut self.surf,
            text,
            icons,
            self.layout.view_btn,
            view_lbl,
            None,
            ButtonKind::Ghost,
            false,
            view_enabled,
            self.hover == Hit::ViewFilesBtn,
            self.pressed == Hit::ViewFilesBtn,
            FONT_SMALL_LPX,
            sc,
            &pal,
        );

        cy += tb_h + s(8.0, sc);

        // ---- Bottom Reservations: Footer (Storage Sense + Close) & Contextual Drawer ----
        let footer_h = s(48.0, sc);
        let footer_y = bottom_y - footer_h;

        let sel_is_journal = sel_entry
            .as_ref()
            .map(|e| e.id == "journal" && e.available)
            .unwrap_or(false);
        let sel_is_kernels = sel_entry
            .as_ref()
            .map(|e| e.id == "kernels" && e.available)
            .unwrap_or(false);

        let drawer_h = if sel_is_kernels {
            s(112.0, sc)
        } else if sel_is_journal {
            s(48.0, sc)
        } else {
            0
        };
        let drawer_gap = if drawer_h > 0 { s(8.0, sc) } else { 0 };
        let drawer_y = footer_y - s(10.0, sc) - drawer_h;
        let list_bottom = drawer_y - drawer_gap;
        let list_h = (list_bottom - cy).max(self.card_h());

        // ---- Scrollable Rounded Category Cards ----
        self.layout.list_viewport = Rect::new(px, cy, pw, list_h);
        let card_h = self.card_h();
        let card_gap = self.card_gap();
        let stride = self.card_stride();
        let vis_rows = (((list_h + card_gap) / stride).max(1)) as usize;
        let total_rows = self.report.categories.len();
        let need_scroll = total_rows > vis_rows;
        let sb_w = if need_scroll { s(10.0, sc) } else { 0 };
        let sb_gap = if need_scroll { s(8.0, sc) } else { 0 };
        let cards_w = pw - sb_w - sb_gap;
        self.layout.list_inner = Rect::new(px, cy, cards_w, list_h);

        let max_scroll = total_rows.saturating_sub(vis_rows);
        if self.list_scroll > max_scroll {
            self.list_scroll = max_scroll;
        }

        let tog_w = s(40.0, sc);
        let tog_h = s(22.0, sc);
        let well_sz = s(36.0, sc);
        let ic18 = s(18.0, sc) as u32;
        let card_r = ModernTokens::radius_px(pal.tok.r_card, cards_w, card_h, sc);
        let bar_w = s(pal.tok.accent_bar_w as f32, sc).max(3);

        for slot in 0..vis_rows {
            let idx = self.list_scroll + slot;
            if idx >= total_rows {
                break;
            }
            let e = &self.report.categories[idx];
            let ry = cy + (slot as i32) * stride;
            let card = Rect::new(px, ry, cards_w, card_h);
            let is_sel = idx == self.selected_idx;
            let is_hov = matches!(self.hover, Hit::CatRow(i) | Hit::CatToggle(i) if i == idx);
            let checked = self.ticked.contains(&e.id);

            // Plush 12 lpx card background & border
            if !e.available {
                fill_rounded_rect(&mut self.surf, card.x, card.y, card.w, card.h, card_r, pal.card_disabled);
                stroke_rounded_rect(&mut self.surf, card.x, card.y, card.w, card.h, card_r, bw, pal.border);
            } else if is_sel {
                let sel_bg = mix_rgb(pal.card, pal.accent, if pal.light { 0.05 } else { 0.11 });
                fill_rounded_rect(&mut self.surf, card.x, card.y, card.w, card.h, card_r, sel_bg);
                stroke_rounded_rect(
                    &mut self.surf,
                    card.x,
                    card.y,
                    card.w,
                    card.h,
                    card_r,
                    (bw * 2).max(2),
                    pal.accent,
                );
                // Code C left accent bar
                let ab_h = (card.h - s(20.0, sc)).max(s(18.0, sc));
                let ab_y = card.y + (card.h - ab_h) / 2;
                fill_rounded_rect(
                    &mut self.surf,
                    card.x + s(5.0, sc),
                    ab_y,
                    bar_w,
                    ab_h,
                    bar_w / 2,
                    pal.accent,
                );
            } else if is_hov {
                fill_rounded_rect(&mut self.surf, card.x, card.y, card.w, card.h, card_r, pal.card_hover);
                stroke_rounded_rect(
                    &mut self.surf,
                    card.x,
                    card.y,
                    card.w,
                    card.h,
                    card_r,
                    bw,
                    pal.border_strong,
                );
            } else {
                draw_card(&mut self.surf, card.x, card.y, card.w, card.h, sc, &pal.tok);
            }

            // Left icon well
            let cat_col = pal.category_color(&e.id);
            let well_x = card.x + s(13.0, sc);
            let well_y = card.y + (card.h - well_sz) / 2;
            let well_r = ModernTokens::radius_px(9, well_sz, well_sz, sc);
            let well_bg = if e.available {
                mix_rgb(pal.card, cat_col, if pal.light { 0.12 } else { 0.18 })
            } else {
                pal.card2
            };
            fill_rounded_rect(&mut self.surf, well_x, well_y, well_sz, well_sz, well_r, well_bg);
            let icon_fg = if e.available { cat_col } else { pal.text_disabled };
            self.surf.blit_icon(
                well_x + (well_sz - ic18 as i32) / 2,
                well_y + (well_sz - ic18 as i32) / 2,
                icons.get(CleanupIcon::for_category(&e.id), ic18, icon_fg),
            );

            // Right side: Toggle switch + Size badge pill
            let tog_x = card.x + card.w - s(14.0, sc) - tog_w;
            let tog_y = card.y + (card.h - tog_h) / 2;
            let tog_hit = Rect::new(
                tog_x - s(5.0, sc),
                tog_y - s(5.0, sc),
                tog_w + s(10.0, sc),
                tog_h + s(10.0, sc),
            );
            if e.available {
                draw_toggle_switch(&mut self.surf, tog_x, tog_y, tog_w, tog_h, checked, &pal.tok);
            } else {
                draw_toggle_disabled(&mut self.surf, tog_x, tog_y, tog_w, tog_h, false, &pal);
            }

            let sz_val = self.size_of(e);
            let size_str = if e.id == "kernels" && self.kernel_ticks.is_empty() {
                if i18n::current_locale() == "en" {
                    format!("{} avail", fmt_size(e.offered_kernels_size()))
                } else {
                    format!("{} · {}", fmt_size(e.offered_kernels_size()), i18n::tr("Available").to_lowercase())
                }
            } else {
                fmt_size(sz_val)
            };
            let sz_h = s(24.0, sc);
            let sz_tw = text.measure_width(&size_str, FONT_SMALL_LPX, sc, FontRole::UiBold);
            let sz_w = (sz_tw + s(18.0, sc)).max(s(62.0, sc));
            let sz_x = tog_x - s(10.0, sc) - sz_w;
            let sz_y = card.y + (card.h - sz_h) / 2;
            let (sz_bg, sz_border, sz_fg) = if !e.available {
                (pal.card2, Some(pal.border), pal.text_disabled)
            } else if checked && sz_val > 0 {
                (pal.accent_soft, None, pal.accent)
            } else {
                (pal.card2, Some(pal.border), pal.text)
            };
            draw_pill_badge(
                &mut self.surf,
                text,
                sz_x,
                sz_y,
                sz_h,
                &size_str,
                FONT_SMALL_LPX,
                FontRole::UiBold,
                sz_bg,
                sz_border,
                sz_fg,
                sc,
            );

            // Middle column: Line 1 (Category name + safety/info pills), Line 2 (1-line description or reason)
            let mid_x = well_x + well_sz + s(12.0, sc);
            let mid_right = sz_x - s(10.0, sc);
            let mid_w = (mid_right - mid_x).max(s(80.0, sc));

            let line1_y = card.y + s(9.0, sc);
            let line1_h = s(20.0, sc);
            let (pill_txt, pill_bg, pill_fg) = safety_pill_for(e, &pal);
            let pill_h = s(18.0, sc);
            let pill_w = text.measure_width(pill_txt, FONT_TINY_LPX, sc, FontRole::UiBold)
                + s(16.0, sc);
            let est_lbl = if i18n::current_locale() == "en" { "Est." } else { "~" };
            let est_w = if e.estimate && e.available {
                text.measure_width(est_lbl, FONT_TINY_LPX, sc, FontRole::UiBold) + s(16.0, sc)
            } else {
                0
            };
            let badges_need = pill_w + s(8.0, sc) + if est_w > 0 { est_w + s(5.0, sc) } else { 0 };
            let name_budget = (mid_w - badges_need).max(s(90.0, sc));
            let name_fg = if e.available { pal.text } else { pal.text_disabled };
            let cname_disp = display_cat_name(e);
            let shown_name = text.elide_right(&cname_disp, name_budget, 12.5, sc, FontRole::UiBold);
            let shown_name_w = text.measure_width(&shown_name, 12.5, sc, FontRole::UiBold);
            let name_base = center_baseline(text, line1_y, line1_h, 12.5, sc, FontRole::UiBold);
            self.surf.draw_text(
                text,
                mid_x,
                name_base,
                mid_right,
                &shown_name,
                12.5,
                sc,
                FontRole::UiBold,
                name_fg,
            );

            let mut bx = mid_x + shown_name_w + s(8.0, sc);
            if bx + pill_w <= mid_right {
                let w1 = draw_pill_badge(
                    &mut self.surf,
                    text,
                    bx,
                    line1_y + s(1.0, sc),
                    pill_h,
                    pill_txt,
                    FONT_TINY_LPX,
                    FontRole::UiBold,
                    pill_bg,
                    None,
                    pill_fg,
                    sc,
                );
                bx += w1 + s(5.0, sc);
            }
            if est_w > 0 && bx + est_w <= mid_right {
                draw_pill_badge(
                    &mut self.surf,
                    text,
                    bx,
                    line1_y + s(1.0, sc),
                    pill_h,
                    est_lbl,
                    FONT_TINY_LPX,
                    FontRole::UiBold,
                    pal.card2,
                    Some(pal.border),
                    pal.text_muted,
                    sc,
                );
            }

            let line2_y = card.y + s(31.0, sc);
            let line2_h = s(18.0, sc);
            let (desc_cow, desc_col) = if !e.available && !e.reason.is_empty() {
                (strings::tr_dyn(&e.reason), pal.warn_text)
            } else {
                (strings::tr_dyn(&e.description), pal.text_muted)
            };
            let shown_desc = text.elide_right(&desc_cow, mid_w, FONT_SMALL_LPX, sc, FontRole::UiRegular);
            let desc_base = center_baseline(text, line2_y, line2_h, FONT_SMALL_LPX, sc, FontRole::UiRegular);
            self.surf.draw_text(
                text,
                mid_x,
                desc_base,
                mid_right,
                &shown_desc,
                FONT_SMALL_LPX,
                sc,
                FontRole::UiRegular,
                desc_col,
            );

            self.layout.list_rows.push((idx, card, tog_hit));
        }

        // Modern rounded pill scrollbar
        self.layout.list_sb = None;
        if need_scroll {
            let sb_x = px + pw - sb_w;
            let track_h = list_h.max(s(32.0, sc));
            let min_hit_w = (14.0 * sc).round() as i32;
            if let Some(sb) = VScrollbar::from_counts(
                sb_x,
                cy,
                sb_w,
                track_h,
                vis_rows as i32,
                total_rows as i32,
                self.list_scroll as i32,
                s(28.0, sc),
                min_hit_w,
            ) {
                self.layout.list_sb = Some(sb);
                fill_rounded_rect(
                    &mut self.surf,
                    sb.track_x,
                    sb.track_y,
                    sb.track_w,
                    sb.track_h,
                    sb.track_w / 2,
                    pal.scroll_track,
                );
                let pad_sb = bpx(sc);
                let tw = (sb.track_w - pad_sb * 2).max(4);
                let hcol = if matches!(self.sb_drag, Some((false, _)))
                    || matches!(self.hover, Hit::CatScrollThumb | Hit::CatScrollTrack)
                {
                    pal.scroll_thumb_hover
                } else {
                    pal.scroll_thumb
                };
                fill_rounded_rect(
                    &mut self.surf,
                    sb.track_x + pad_sb,
                    sb.thumb_y,
                    tw,
                    sb.thumb_h,
                    tw / 2,
                    hcol,
                );
            }
        }

        // ---- Contextual Options Card (Journal or Kernels) ----
        if let Some(ref e) = sel_entry {
            if sel_is_journal {
                let dr = Rect::new(px, drawer_y, pw, drawer_h);
                draw_card(&mut self.surf, dr.x, dr.y, dr.w, dr.h, sc, &pal.tok);
                let dpad = s(14.0, sc);
                let lbl = i18n::tr("Keep system journal at:");
                let lw = text.measure_width(lbl, FONT_BODY_LPX, sc, FontRole::UiBold) + s(12.0, sc);
                let lb = center_baseline(text, dr.y, dr.h, FONT_BODY_LPX, sc, FontRole::UiBold);
                self.surf.draw_text(
                    text,
                    dr.x + dpad,
                    lb,
                    dr.x + dpad + lw,
                    lbl,
                    FONT_BODY_LPX,
                    sc,
                    FontRole::UiBold,
                    pal.text,
                );
                let ch = s(30.0, sc);
                let cr = Rect::new(
                    dr.x + dpad + lw,
                    dr.y + (dr.h - ch) / 2,
                    (dr.w - dpad * 2 - lw).max(s(120.0, sc)),
                    ch,
                );
                self.layout.journal_combo = cr;
                let cr_rad = ModernTokens::radius_px(pal.tok.r_input, cr.w, cr.h, sc);
                fill_rounded_rect(&mut self.surf, cr.x, cr.y, cr.w, cr.h, cr_rad, pal.field);
                stroke_rounded_rect(
                    &mut self.surf,
                    cr.x,
                    cr.y,
                    cr.w,
                    cr.h,
                    cr_rad,
                    bw,
                    if self.hover == Hit::JournalCombo {
                        pal.accent
                    } else {
                        pal.border_strong
                    },
                );
                let cur_lab = journal_label(e, &self.journal_choice);
                let shown_j = text.elide_right(
                    &cur_lab,
                    (cr.w - s(32.0, sc)).max(40),
                    FONT_BODY_LPX,
                    sc,
                    FontRole::UiRegular,
                );
                let jb = center_baseline(text, cr.y, cr.h, FONT_BODY_LPX, sc, FontRole::UiRegular);
                self.surf.draw_text(
                    text,
                    cr.x + s(10.0, sc),
                    jb,
                    cr.x + cr.w - s(24.0, sc),
                    &shown_j,
                    FONT_BODY_LPX,
                    sc,
                    FontRole::UiRegular,
                    pal.text,
                );
                draw_dropdown_arrow(
                    &mut self.surf,
                    cr.x + cr.w - s(13.0, sc),
                    cr.y + cr.h / 2,
                    sc,
                    pal.text_muted,
                );
            } else if sel_is_kernels {
                let dr = Rect::new(px, drawer_y, pw, drawer_h);
                draw_card(&mut self.surf, dr.x, dr.y, dr.w, dr.h, sc, &pal.tok);
                let dpad = s(12.0, sc);
                let khdr_h = s(22.0, sc);
                let kh_title = i18n::tr("Installed kernel versions");
                let kh_tw = text.measure_width(kh_title, FONT_SMALL_LPX, sc, FontRole::UiBold);
                let kh_base = center_baseline(
                    text,
                    dr.y + s(6.0, sc),
                    khdr_h,
                    FONT_SMALL_LPX,
                    sc,
                    FontRole::UiBold,
                );
                self.surf.draw_text(
                    text,
                    dr.x + dpad,
                    kh_base,
                    dr.x + dr.w - dpad,
                    kh_title,
                    FONT_SMALL_LPX,
                    sc,
                    FontRole::UiBold,
                    pal.text,
                );
                let prot_txt = i18n::tr("Running & fallback protected");
                let prot_w = text.measure_width(prot_txt, FONT_TINY_LPX, sc, FontRole::UiBold)
                    + s(16.0, sc);
                let prot_x = dr.x + dpad + kh_tw + s(8.0, sc);
                if prot_x + prot_w <= dr.x + dr.w - dpad {
                    draw_pill_badge(
                        &mut self.surf,
                        text,
                        prot_x,
                        dr.y + s(8.0, sc),
                        s(18.0, sc),
                        prot_txt,
                        FONT_TINY_LPX,
                        FontRole::UiBold,
                        pal.success_soft,
                        None,
                        pal.success,
                        sc,
                    );
                }

                let kr = Rect::new(
                    dr.x + dpad,
                    dr.y + s(30.0, sc),
                    dr.w - dpad * 2,
                    (dr.h - s(38.0, sc)).max(s(48.0, sc)),
                );
                self.layout.kernel_box = kr;
                let kr_rad = ModernTokens::radius_px(8, kr.w, kr.h, sc);
                fill_rounded_rect(&mut self.surf, kr.x, kr.y, kr.w, kr.h, kr_rad, pal.field);
                stroke_rounded_rect(&mut self.surf, kr.x, kr.y, kr.w, kr.h, kr_rad, bw, pal.border);

                let krows = e.kernels();
                let krh = s(24.0, sc).max(20);
                let kvis = ((kr.h - bw * 2) / krh).max(1) as usize;
                let kmax = krows.len().saturating_sub(kvis);
                if self.kernel_scroll > kmax {
                    self.kernel_scroll = kmax;
                }
                let ktog_w = s(32.0, sc);
                let ktog_h = s(17.0, sc);
                for slot in 0..kvis {
                    let ki = self.kernel_scroll + slot;
                    let Some(k) = krows.get(ki) else { break };
                    let kry = kr.y + bw + (slot as i32) * krh;
                    let rrect = Rect::new(kr.x + bw, kry, kr.w - bw * 2, krh);
                    if self.hover == Hit::KernelRow(ki) && !k.blocked {
                        fill_rounded_rect(
                            &mut self.surf,
                            rrect.x + s(2.0, sc),
                            rrect.y + s(1.0, sc),
                            rrect.w - s(4.0, sc),
                            rrect.h - s(2.0, sc),
                            s(6.0, sc),
                            pal.card_hover,
                        );
                    }
                    let kchecked = self.kernel_ticks.contains(&k.version);
                    let ktx = rrect.x + s(8.0, sc);
                    let kty = rrect.y + (krh - ktog_h) / 2;
                    if k.blocked {
                        draw_toggle_disabled(&mut self.surf, ktx, kty, ktog_w, ktog_h, false, &pal);
                    } else {
                        draw_toggle_switch(&mut self.surf, ktx, kty, ktog_w, ktog_h, kchecked, &pal.tok);
                    }
                    let kfg = if k.blocked { pal.text_disabled } else { pal.text };
                    let ktxt = format!("{}  ({})", k.version, fmt_size(k.size));
                    let ktw = text.measure_width(&ktxt, FONT_SMALL_LPX, sc, FontRole::UiRegular);
                    let kb = center_baseline(text, rrect.y, krh, FONT_SMALL_LPX, sc, FontRole::UiRegular);
                    let text_x = ktx + ktog_w + s(8.0, sc);
                    self.surf.draw_text(
                        text,
                        text_x,
                        kb,
                        rrect.x + rrect.w - s(76.0, sc),
                        &ktxt,
                        FONT_SMALL_LPX,
                        sc,
                        FontRole::UiRegular,
                        kfg,
                    );
                    if let Some((b_txt, b_bg, b_fg)) = kernel_badge(k, &pal) {
                        let bx = text_x + ktw + s(8.0, sc);
                        let b_h = s(17.0, sc);
                        if bx + s(54.0, sc) < rrect.x + rrect.w {
                            draw_pill_badge(
                                &mut self.surf,
                                text,
                                bx,
                                rrect.y + (krh - b_h) / 2,
                                b_h,
                                b_txt,
                                FONT_TINY_LPX,
                                FontRole::UiBold,
                                b_bg,
                                None,
                                b_fg,
                                sc,
                            );
                        }
                    }
                    self.layout.kernel_rows.push((ki, rrect));
                }
                let ksb_w = s(8.0, sc);
                let min_hit_w = (14.0 * sc).round() as i32;
                self.layout.kernel_sb = VScrollbar::from_counts(
                    kr.x + kr.w - bw - ksb_w - s(2.0, sc),
                    kr.y + bw + s(2.0, sc),
                    ksb_w,
                    (kr.h - bw * 2 - s(4.0, sc)).max(1),
                    kvis as i32,
                    krows.len() as i32,
                    self.kernel_scroll as i32,
                    s(20.0, sc),
                    min_hit_w,
                );
                if let Some(ksb) = self.layout.kernel_sb {
                    fill_rounded_rect(
                        &mut self.surf,
                        ksb.track_x,
                        ksb.track_y,
                        ksb.track_w,
                        ksb.track_h,
                        ksb.track_w / 2,
                        pal.scroll_track,
                    );
                    let khcol = if matches!(self.sb_drag, Some((true, _)))
                        || matches!(self.hover, Hit::KernelScrollThumb | Hit::KernelScrollTrack)
                    {
                        pal.scroll_thumb_hover
                    } else {
                        pal.scroll_thumb
                    };
                    fill_rounded_rect(
                        &mut self.surf,
                        ksb.track_x + bpx(sc),
                        ksb.thumb_y,
                        (ksb.track_w - bpx(sc) * 2).max(3),
                        ksb.thumb_h,
                        (ksb.track_w - bpx(sc) * 2).max(3) / 2,
                        khcol,
                    );
                }
            }
        }

        // ---- Bottom Storage Sense + Close Card ----
        let foot = Rect::new(px, footer_y, pw, footer_h);
        draw_card(&mut self.surf, foot.x, foot.y, foot.w, foot.h, sc, &pal.tok);

        let fpad = s(14.0, sc);
        let close_lbl = i18n::t(MsgKey::Close);
        let close_w = (text.measure_width(close_lbl, FONT_BODY_LPX, sc, FontRole::UiRegular)
            + s(28.0, sc))
        .max(s(84.0, sc));
        let close_h = s(30.0, sc);
        self.layout.cancel_btn = Rect::new(
            foot.x + foot.w - fpad - close_w,
            foot.y + (foot.h - close_h) / 2,
            close_w,
            close_h,
        );
        draw_pill_button(
            &mut self.surf,
            text,
            icons,
            self.layout.cancel_btn,
            close_lbl,
            None,
            ButtonKind::Secondary,
            false,
            true,
            self.hover == Hit::CancelBtn,
            self.pressed == Hit::CancelBtn,
            FONT_BODY_LPX,
            sc,
            &pal,
        );

        let stog_w = s(38.0, sc);
        let stog_h = s(20.0, sc);
        let stog_x = foot.x + fpad;
        let stog_y = foot.y + (foot.h - stog_h) / 2;
        self.layout.sense_row = Rect::new(
            foot.x + s(6.0, sc),
            foot.y + s(4.0, sc),
            (self.layout.cancel_btn.x - foot.x - s(16.0, sc)).max(s(120.0, sc)),
            foot.h - s(8.0, sc),
        );
        draw_toggle_switch(
            &mut self.surf,
            stog_x,
            stog_y,
            stog_w,
            stog_h,
            self.sense_checked,
            &pal.tok,
        );

        let s_tx = stog_x + stog_w + s(10.0, sc);
        let s_max_x = self.layout.cancel_btn.x - s(12.0, sc);
        let s_title = i18n::tr("Storage Sense");
        let s_tw = text.measure_width(s_title, FONT_BODY_LPX, sc, FontRole::UiBold);
        let s_base1 = center_baseline(
            text,
            foot.y + s(6.0, sc),
            s(18.0, sc),
            FONT_BODY_LPX,
            sc,
            FontRole::UiBold,
        );
        self.surf.draw_text(
            text,
            s_tx,
            s_base1,
            s_max_x,
            s_title,
            FONT_BODY_LPX,
            sc,
            FontRole::UiBold,
            pal.text,
        );
        let pill_sx = s_tx + s_tw + s(8.0, sc);
        let pill_budget = s_max_x - pill_sx - s(16.0, sc);
        if pill_budget >= s(32.0, sc) {
            let shown_st = text.elide_right(
                &self.sense_status_text,
                pill_budget,
                FONT_TINY_LPX,
                sc,
                FontRole::UiBold,
            );
            draw_pill_badge(
                &mut self.surf,
                text,
                pill_sx,
                foot.y + s(7.0, sc),
                s(16.0, sc),
                &shown_st,
                FONT_TINY_LPX,
                FontRole::UiBold,
                if self.sense_checked {
                    pal.success_soft
                } else {
                    pal.card2
                },
                None,
                if self.sense_checked {
                    pal.success
                } else {
                    pal.text_muted
                },
                sc,
            );
        }
        let s_sub = text.elide_right(
            i18n::tr("Auto-empty Recycle Bin items older than 30 days"),
            (s_max_x - s_tx).max(40),
            FONT_TINY_LPX,
            sc,
            FontRole::UiRegular,
        );
        let s_base2 = center_baseline(
            text,
            foot.y + s(25.0, sc),
            s(16.0, sc),
            FONT_TINY_LPX,
            sc,
            FontRole::UiRegular,
        );
        self.surf.draw_text(
            text,
            s_tx,
            s_base2,
            s_max_x,
            &s_sub,
            FONT_TINY_LPX,
            sc,
            FontRole::UiRegular,
            pal.text_muted,
        );
    }

    fn render_more_tab(
        &mut self,
        px: i32,
        start_y: i32,
        pw: i32,
        bottom_y: i32,
        text: &mut TextEngine,
        icons: &mut IconCache,
    ) {
        let sc = self.scale;
        let pal = self.pal;
        let mut cy = start_y;
        let pad = s(16.0, sc);
        let well_sz = s(42.0, sc);
        let well_r = ModernTokens::radius_px(10, well_sz, well_sz, sc);
        let ic22 = s(22.0, sc) as u32;
        let clean_up_lbl = i18n::tr("Clean up...");
        let btn_w = (text.measure_width(clean_up_lbl, FONT_BODY_LPX, sc, FontRole::UiRegular)
            + s(28.0, sc))
        .max(s(126.0, sc));
        let btn_h = s(32.0, sc);

        // Card 1: Programs and Features
        let c1 = Rect::new(px, cy, pw, s(108.0, sc));
        draw_card(&mut self.surf, c1.x, c1.y, c1.w, c1.h, sc, &pal.tok);
        fill_rounded_rect(
            &mut self.surf,
            c1.x + pad,
            c1.y + (c1.h - well_sz) / 2,
            well_sz,
            well_sz,
            well_r,
            pal.accent_soft,
        );
        self.surf.blit_icon(
            c1.x + pad + (well_sz - ic22 as i32) / 2,
            c1.y + (c1.h - ic22 as i32) / 2,
            icons.get(CleanupIcon::Programs, ic22, pal.accent),
        );
        let tx = c1.x + pad + well_sz + s(14.0, sc);
        let tw_avail = (c1.w - pad * 3 - well_sz - s(14.0, sc) - btn_w).max(s(120.0, sc));
        let t1_base = center_baseline(
            text,
            c1.y + s(18.0, sc),
            s(20.0, sc),
            13.5,
            sc,
            FontRole::UiBold,
        );
        self.surf.draw_text(
            text,
            tx,
            t1_base,
            tx + tw_avail,
            i18n::tr("Programs and Features"),
            13.5,
            sc,
            FontRole::UiBold,
            pal.text,
        );
        draw_wrapped(
            &mut self.surf,
            text,
            tx,
            c1.y + s(44.0, sc),
            tw_avail,
            3,
            i18n::tr("Free more disk space by removing applications and packages you no longer use."),
            FONT_BODY_LPX,
            sc,
            FontRole::UiRegular,
            pal.text_muted,
        );
        self.layout.programs_btn = Rect::new(
            c1.x + c1.w - pad - btn_w,
            c1.y + (c1.h - btn_h) / 2,
            btn_w,
            btn_h,
        );
        draw_pill_button(
            &mut self.surf,
            text,
            icons,
            self.layout.programs_btn,
            clean_up_lbl,
            None,
            ButtonKind::Secondary,
            false,
            true,
            self.hover == Hit::ProgramsBtn,
            self.pressed == Hit::ProgramsBtn,
            FONT_BODY_LPX,
            sc,
            &pal,
        );
        cy += c1.h + s(12.0, sc);

        // Card 2: System Restore Points
        let c2 = Rect::new(px, cy, pw, s(126.0, sc));
        draw_card(&mut self.surf, c2.x, c2.y, c2.w, c2.h, sc, &pal.tok);
        let snap_bg = if self.restore_state.available {
            pal.warning_soft
        } else {
            pal.card2
        };
        let snap_fg = if self.restore_state.available {
            pal.warning
        } else {
            pal.text_disabled
        };
        fill_rounded_rect(
            &mut self.surf,
            c2.x + pad,
            c2.y + (c2.h - well_sz) / 2,
            well_sz,
            well_sz,
            well_r,
            snap_bg,
        );
        self.surf.blit_icon(
            c2.x + pad + (well_sz - ic22 as i32) / 2,
            c2.y + (c2.h - ic22 as i32) / 2,
            icons.get(CleanupIcon::Snapshots, ic22, snap_fg),
        );
        let t2_base = center_baseline(
            text,
            c2.y + s(18.0, sc),
            s(20.0, sc),
            13.5,
            sc,
            FontRole::UiBold,
        );
        self.surf.draw_text(
            text,
            tx,
            t2_base,
            tx + tw_avail,
            i18n::tr("System Restore"),
            13.5,
            sc,
            FontRole::UiBold,
            pal.text,
        );
        draw_wrapped(
            &mut self.surf,
            text,
            tx,
            c2.y + s(44.0, sc),
            tw_avail,
            2,
            i18n::tr("Free more disk space by deleting all but the most recent restore point."),
            FONT_BODY_LPX,
            sc,
            FontRole::UiRegular,
            pal.text_muted,
        );

        let status_y = c2.y + c2.h - s(30.0, sc);
        if self.restore_state.available {
            let n = self.restore_state.delete.len();
            let st = if i18n::current_locale() == "en" {
                format!(
                    "{n} older restore point{} can be removed",
                    if n == 1 { "" } else { "s" }
                )
            } else {
                format!("{}: {n}", i18n::tr("System Restore"))
            };
            draw_pill_badge(
                &mut self.surf,
                text,
                tx,
                status_y,
                s(20.0, sc),
                &st,
                FONT_TINY_LPX,
                FontRole::UiBold,
                pal.warning_soft,
                None,
                pal.warning,
                sc,
            );
        } else if !self.restore_state.reason.is_empty() {
            let reason_tr = strings::tr_dyn(&self.restore_state.reason);
            let shown = text.elide_right(
                &reason_tr,
                tw_avail,
                FONT_SMALL_LPX,
                sc,
                FontRole::UiRegular,
            );
            let sb = center_baseline(text, status_y, s(20.0, sc), FONT_SMALL_LPX, sc, FontRole::UiRegular);
            self.surf.draw_text(
                text,
                tx,
                sb,
                tx + tw_avail,
                &shown,
                FONT_SMALL_LPX,
                sc,
                FontRole::UiRegular,
                pal.text_disabled,
            );
        }

        self.layout.restore_btn = Rect::new(
            c2.x + c2.w - pad - btn_w,
            c2.y + (c2.h - btn_h) / 2,
            btn_w,
            btn_h,
        );
        draw_pill_button(
            &mut self.surf,
            text,
            icons,
            self.layout.restore_btn,
            clean_up_lbl,
            None,
            if self.restore_state.available {
                ButtonKind::Danger
            } else {
                ButtonKind::Secondary
            },
            false,
            self.restore_state.available,
            self.hover == Hit::RestoreBtn,
            self.pressed == Hit::RestoreBtn,
            FONT_BODY_LPX,
            sc,
            &pal,
        );

        // Bottom Close pill
        let close_lbl = i18n::t(MsgKey::Close);
        let close_w = (text.measure_width(close_lbl, FONT_BODY_LPX, sc, FontRole::UiRegular)
            + s(28.0, sc))
        .max(s(92.0, sc));
        let close_h = s(32.0, sc);
        self.layout.cancel_btn = Rect::new(px + pw - close_w, bottom_y - close_h, close_w, close_h);
        draw_pill_button(
            &mut self.surf,
            text,
            icons,
            self.layout.cancel_btn,
            close_lbl,
            None,
            ButtonKind::Secondary,
            false,
            true,
            self.hover == Hit::CancelBtn,
            self.pressed == Hit::CancelBtn,
            FONT_BODY_LPX,
            sc,
            &pal,
        );
    }

    fn hit_test(&self, px: i32, py: i32) -> Hit {
        if self.layout.cancel_btn.contains(px, py) {
            return Hit::CancelBtn;
        }
        if self.report.system {
            if self.layout.tab_cleanup.contains(px, py) {
                return Hit::Tab(ActiveTab::DiskCleanup);
            }
            if self.layout.tab_more.contains(px, py) {
                return Hit::Tab(ActiveTab::MoreOptions);
            }
        } else if self.layout.system_btn.contains(px, py) {
            return Hit::SystemFilesBtn;
        }

        match self.tab {
            ActiveTab::DiskCleanup => {
                if self.layout.clean_btn.contains(px, py) {
                    return Hit::CleanBtn;
                }
                if self.layout.rescan_btn.contains(px, py) {
                    return Hit::RescanBtn;
                }
                if self.layout.select_all_btn.contains(px, py) {
                    return Hit::SelectAllBtn;
                }
                if self.layout.deselect_all_btn.contains(px, py) {
                    return Hit::DeselectAllBtn;
                }
                if self.layout.view_btn.contains(px, py) {
                    return Hit::ViewFilesBtn;
                }
                if let Some(sb) = self.layout.list_sb {
                    if sb.hit_thumb(px, py) {
                        return Hit::CatScrollThumb;
                    }
                    if sb.hit_track(px, py) {
                        return Hit::CatScrollTrack;
                    }
                }
                if let Some(ksb) = self.layout.kernel_sb {
                    if ksb.hit_thumb(px, py) {
                        return Hit::KernelScrollThumb;
                    }
                    if ksb.hit_track(px, py) {
                        return Hit::KernelScrollTrack;
                    }
                }
                for &(idx, row_r, tog_r) in &self.layout.list_rows {
                    if tog_r.contains(px, py) {
                        return Hit::CatToggle(idx);
                    }
                    if row_r.contains(px, py) {
                        return Hit::CatRow(idx);
                    }
                }
                if self.layout.sense_row.contains(px, py) {
                    return Hit::SenseToggle;
                }
                if self.layout.journal_combo.contains(px, py) {
                    return Hit::JournalCombo;
                }
                for &(ki, row_r) in &self.layout.kernel_rows {
                    if row_r.contains(px, py) {
                        return Hit::KernelRow(ki);
                    }
                }
            }
            ActiveTab::MoreOptions => {
                if self.layout.programs_btn.contains(px, py) {
                    return Hit::ProgramsBtn;
                }
                if self.layout.restore_btn.contains(px, py) {
                    return Hit::RestoreBtn;
                }
            }
        }
        Hit::None
    }

    fn toggle_category(&mut self, idx: usize) {
        let Some(e) = self.report.categories.get(idx) else {
            return;
        };
        if !e.available {
            return;
        }
        if e.id == "kernels" {
            if self.ticked.contains("kernels") {
                self.ticked.remove("kernels");
                self.kernel_ticks.clear();
            } else {
                for k in e.kernels() {
                    if !k.blocked {
                        self.kernel_ticks.insert(k.version);
                    }
                }
                if !self.kernel_ticks.is_empty() {
                    self.ticked.insert("kernels".to_string());
                }
            }
            return;
        }
        if self.ticked.contains(&e.id) {
            self.ticked.remove(&e.id);
        } else {
            self.ticked.insert(e.id.clone());
        }
    }

    fn toggle_kernel(&mut self, k_idx: usize) {
        let Some(e) = self.selected_entry() else {
            return;
        };
        if e.id != "kernels" || !e.available {
            return;
        }
        let krows = e.kernels();
        let Some(k) = krows.get(k_idx) else {
            return;
        };
        if k.blocked {
            return;
        }
        if self.kernel_ticks.contains(&k.version) {
            self.kernel_ticks.remove(&k.version);
        } else {
            self.kernel_ticks.insert(k.version.clone());
        }
        if self.kernel_ticks.is_empty() {
            self.ticked.remove("kernels");
        } else {
            self.ticked.insert("kernels".to_string());
        }
    }

    fn on_rescan(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut TextEngine,
        icons: &mut IconCache,
    ) {
        let sys = self.report.system;
        let _ = conn.unmap_window(self.win.window);
        let _ = conn.flush();
        if let Some(Ok(rep)) = run_scan_with_progress(
            conn,
            screen_num,
            text,
            icons,
            &self.ctx,
            &self.drive,
            sys,
            self.scale,
            &self.pal,
        ) {
            self.report = rep;
            self.sync_from_report();
        }
        let _ = conn.map_window(self.win.window);
        let _ = conn.flush();
    }

    fn run_loop(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut TextEngine,
        icons: &mut IconCache,
        icon_loader: &mut IconLoader,
    ) {
        self.render(conn, text, icons);
        let _ = conn.map_window(self.win.window);
        let _ = conn.flush();
        let _ = self.surf.present(conn, self.win.window, self.win.gc, self.win.depth);

        // Live theme / font changes: inotify-driven (zero idle wakeups); a timed
        // re-check only when inotify is unavailable.
        let mut theme_watch = FileWatcher::new(&[common_theme::theme_file(), common_theme::fonts_file()]).ok();
        let xfd = conn.stream().as_raw_fd();
        let mut last_theme_poll = Instant::now();
        let mut quit = false;

        while !quit {
            let theme_due = match theme_watch.as_mut() {
                Some(w) => !w.drain_changes().is_empty(),
                None => last_theme_poll.elapsed() >= Duration::from_millis(THEME_POLL_MS),
            };
            if theme_due {
                last_theme_poll = Instant::now();
                if self.theme_cache.refresh() {
                    self.pal = Palette::from_snapshot(
                        self.theme_cache.snapshot(),
                        self.theme_override.as_deref(),
                    );
                    text.set_mode(TextMode::from(self.theme_cache.snapshot().font_smoothing));
                    self.render(conn, text, icons);
                }
            }

            loop {
                let ev = match conn.poll_for_event() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(e) => {
                        // X server gone: stop instead of spinning on a dead socket forever.
                        eprintln!("{APP}: X11 connection lost: {e}");
                        quit = true;
                        break;
                    }
                };
                if let Some(ch) = self.win_scale.on_event(conn, &ev) {
                    self.scale = ch.new;
                    icons.clear();
                    icon_loader.clear();
                    self.cursors.release(conn);
                    self.cursors = CursorManager::new(conn, screen_num, self.scale);
                    let min_w = s(MIN_LOGICAL_W, self.scale).max(460) as u32;
                    let min_h = s(MIN_LOGICAL_H, self.scale).max(420) as u32;
                    let mut hints = [0u32; 18];
                    hints[0] = 1 << 4; // PMinSize
                    hints[5] = min_w;
                    hints[6] = min_h;
                    let _ = conn.change_property32(
                        PropMode::REPLACE,
                        self.win.window,
                        AtomEnum::WM_NORMAL_HINTS,
                        AtomEnum::WM_SIZE_HINTS,
                        &hints,
                    );
                    self.sb_drag = None;
                    self.hover = Hit::None;
                    self.pressed = Hit::None;
                    self.render(conn, text, icons);
                }
                match ev {
                    Event::Expose(e) if e.count == 0 => {
                        let _ = self.surf.present(conn, self.win.window, self.win.gc, self.win.depth);
                    }
                    Event::ConfigureNotify(cfg) => {
                        let nw = (cfg.width as u32).max(1);
                        let nh = (cfg.height as u32).max(1);
                        if nw != self.surf.width() || nh != self.surf.height() {
                            self.surf.ensure_size(conn, nw, nh);
                            self.render(conn, text, icons);
                        }
                    }
                    Event::ClientMessage(cm) => {
                        if cm.type_ == self.win.wm_protocols
                            && cm.data.as_data32().first().copied() == Some(self.win.wm_delete_window)
                        {
                            quit = true;
                            break;
                        }
                    }
                    Event::MotionNotify(m) => {
                        let px = m.event_x as i32;
                        let py = m.event_y as i32;
                        if let Some((is_kernel, grab)) = self.sb_drag {
                            if is_kernel {
                                if let Some(ksb) = self.layout.kernel_sb {
                                    let next = ksb.drag_scroll(py, grab).max(0) as usize;
                                    if next != self.kernel_scroll {
                                        self.kernel_scroll = next;
                                        self.render(conn, text, icons);
                                    }
                                }
                            } else if let Some(sb) = self.layout.list_sb {
                                let next = sb.drag_scroll(py, grab).max(0) as usize;
                                if next != self.list_scroll {
                                    self.list_scroll = next;
                                    self.render(conn, text, icons);
                                }
                            }
                            continue;
                        }
                        let nh = self.hit_test(px, py);
                        if nh != self.hover {
                            self.hover = nh;
                            let cur = match nh {
                                Hit::None => CursorKind::Arrow,
                                Hit::CleanBtn => {
                                    if self.has_selected_cleanable() {
                                        CursorKind::Pointer
                                    } else {
                                        CursorKind::Arrow
                                    }
                                }
                                Hit::ViewFilesBtn => {
                                    if self.selected_entry().map(|e| e.view_exists()).unwrap_or(false) {
                                        CursorKind::Pointer
                                    } else {
                                        CursorKind::Arrow
                                    }
                                }
                                Hit::RestoreBtn => {
                                    if self.restore_state.available {
                                        CursorKind::Pointer
                                    } else {
                                        CursorKind::Arrow
                                    }
                                }
                                Hit::CatToggle(idx) => {
                                    if self
                                        .report
                                        .categories
                                        .get(idx)
                                        .map(|e| e.available)
                                        .unwrap_or(false)
                                    {
                                        CursorKind::Pointer
                                    } else {
                                        CursorKind::Arrow
                                    }
                                }
                                Hit::KernelRow(ki) => {
                                    let blocked = self
                                        .selected_entry()
                                        .and_then(|e| e.kernels().into_iter().nth(ki))
                                        .map(|k| k.blocked)
                                        .unwrap_or(true);
                                    if blocked {
                                        CursorKind::Arrow
                                    } else {
                                        CursorKind::Pointer
                                    }
                                }
                                _ => CursorKind::Pointer,
                            };
                            self.cursors.set(conn, self.win.window, cur);
                            self.render(conn, text, icons);
                        }
                    }
                    Event::LeaveNotify(_) => {
                        if self.hover != Hit::None && self.sb_drag.is_none() {
                            self.hover = Hit::None;
                            self.render(conn, text, icons);
                        }
                    }
                    Event::ButtonPress(bp) => {
                        let px = bp.event_x as i32;
                        let py = bp.event_y as i32;
                        if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                            self.handle_wheel(dir, bp.time, (px, py), conn, text, icons);
                            continue;
                        }
                        if bp.detail == 3 {
                            self.open_context_menu(
                                conn,
                                screen_num,
                                text,
                                icons,
                                icon_loader,
                                bp.root_x as i32,
                                bp.root_y as i32,
                                px,
                                py,
                            );
                            continue;
                        }
                        if bp.detail == 1 {
                            let hit = self.hit_test(px, py);
                            match hit {
                                Hit::Tab(t) => {
                                    if t != self.tab {
                                        self.tab = t;
                                        if t == ActiveTab::MoreOptions {
                                            self.restore_state = restore::state();
                                        }
                                        self.render(conn, text, icons);
                                    }
                                }
                                Hit::CatToggle(idx) => {
                                    self.selected_idx = idx;
                                    self.toggle_category(idx);
                                    self.render(conn, text, icons);
                                }
                                Hit::CatRow(idx) => {
                                    self.selected_idx = idx;
                                    self.render(conn, text, icons);
                                }
                                Hit::CatScrollThumb | Hit::CatScrollTrack => {
                                    if let Some(sb) = self.layout.list_sb {
                                        if let Some((grab, jump)) = sb.on_press(px, py) {
                                            self.sb_drag = Some((false, grab));
                                            if let Some(ns) = jump {
                                                self.list_scroll = ns.max(0) as usize;
                                            }
                                            self.render(conn, text, icons);
                                        }
                                    }
                                }
                                Hit::KernelScrollThumb | Hit::KernelScrollTrack => {
                                    if let Some(ksb) = self.layout.kernel_sb {
                                        if let Some((grab, jump)) = ksb.on_press(px, py) {
                                            self.sb_drag = Some((true, grab));
                                            if let Some(ns) = jump {
                                                self.kernel_scroll = ns.max(0) as usize;
                                            }
                                            self.render(conn, text, icons);
                                        }
                                    }
                                }
                                Hit::SenseToggle => {
                                    self.on_sense_toggle(conn, screen_num, text, icons);
                                }
                                Hit::JournalCombo => {
                                    let rx = (bp.root_x as i32) - px + self.layout.journal_combo.x;
                                    let ry = (bp.root_y as i32) - py
                                        + self.layout.journal_combo.y
                                        + self.layout.journal_combo.h;
                                    self.open_journal_dropdown(
                                        conn,
                                        screen_num,
                                        text,
                                        icons,
                                        icon_loader,
                                        rx,
                                        ry,
                                    );
                                }
                                Hit::KernelRow(ki) => {
                                    self.toggle_kernel(ki);
                                    self.render(conn, text, icons);
                                }
                                Hit::RescanBtn
                                | Hit::CleanBtn
                                | Hit::SelectAllBtn
                                | Hit::DeselectAllBtn
                                | Hit::SystemFilesBtn
                                | Hit::ViewFilesBtn
                                | Hit::ProgramsBtn
                                | Hit::RestoreBtn
                                | Hit::CancelBtn => {
                                    self.pressed = hit;
                                    self.render(conn, text, icons);
                                }
                                _ => {}
                            }
                        }
                    }
                    Event::ButtonRelease(br) if br.detail == 1 => {
                        if self.sb_drag.take().is_some() {
                            self.hover = self.hit_test(br.event_x as i32, br.event_y as i32);
                            self.render(conn, text, icons);
                            continue;
                        }
                        let was = self.pressed;
                        self.pressed = Hit::None;
                        let now_hit = self.hit_test(br.event_x as i32, br.event_y as i32);
                        if was == now_hit {
                            match was {
                                Hit::CancelBtn => {
                                    quit = true;
                                    break;
                                }
                                Hit::CleanBtn => {
                                    if return_key_cleans(self.selected_count())
                                        && self.on_ok(conn, screen_num, text, icons)
                                    {
                                        quit = true;
                                        break;
                                    }
                                }
                                Hit::RescanBtn => {
                                    self.on_rescan(conn, screen_num, text, icons);
                                }
                                Hit::SelectAllBtn => {
                                    for e in &self.report.categories {
                                        if e.available && e.id != "kernels" {
                                            self.ticked.insert(e.id.clone());
                                        }
                                    }
                                }
                                Hit::DeselectAllBtn => {
                                    self.ticked.clear();
                                    self.kernel_ticks.clear();
                                }
                                Hit::ViewFilesBtn => {
                                    if let Some(view) = self
                                        .selected_entry()
                                        .and_then(|e| e.view.as_deref())
                                        .filter(|p| Path::new(p).is_dir())
                                    {
                                        launch_detached(&["xdg-open", view]);
                                    }
                                }
                                Hit::SystemFilesBtn => {
                                    self.on_system_files(conn, screen_num, text, icons);
                                }
                                Hit::ProgramsBtn => {
                                    if let Some(cmd) = restore::which_cmd("nfua-programs") {
                                        launch_detached(&[&cmd]);
                                    } else {
                                        show_message_box(
                                            conn,
                                            screen_num,
                                            text,
                                            icons,
                                            i18n::tr("Programs and Features was not found."),
                                            self.scale,
                                            &self.pal,
                                        );
                                    }
                                }
                                Hit::RestoreBtn if self.restore_state.available => {
                                    self.on_clean_restore(conn, screen_num, text, icons);
                                }
                                _ => {}
                            }
                        }
                        self.render(conn, text, icons);
                    }
                    Event::KeyPress(kp) if self.handle_key(conn, screen_num, text, icons, kp.detail) => {
                        quit = true;
                        break;
                    }
                    _ => {}
                }
            }
            if quit {
                break;
            }
            // Idle: block in poll(2) until X input or a theme-file change
            // (0 wakeups/s instead of the old 12 ms sleep loop = ~83/s).
            let theme_fd = theme_watch.as_ref().map(FileWatcher::as_raw_fd);
            let timeout_ms = if theme_fd.is_some() {
                -1
            } else {
                THEME_POLL_MS.saturating_sub(last_theme_poll.elapsed().as_millis() as u64) as i32
            };
            if wait_readable(xfd, theme_fd, timeout_ms) {
                eprintln!("{APP}: X11 connection hung up");
                break;
            }
        }
    }

    fn handle_wheel(
        &mut self,
        dir: i32,
        time: u32,
        pos: (i32, i32),
        conn: &RustConnection,
        text: &mut TextEngine,
        icons: &mut IconCache,
    ) {
        let (px, py) = pos;
        if self.tab != ActiveTab::DiskCleanup {
            return;
        }
        if self.layout.journal_combo.contains(px, py) {
            if !self.wheel.accept(dir, time) {
                return;
            }
            if let Some(e) = self.selected_entry().cloned() {
                if e.id == "journal" && e.available {
                    let choices = journal_choices(&e);
                    if let Some(cur) = choices.iter().position(|(_, v)| v == &self.journal_choice) {
                        let next = (cur as i32 + dir).clamp(0, choices.len().saturating_sub(1) as i32) as usize;
                        if next != cur {
                            self.journal_choice = choices[next].1.clone();
                            self.render(conn, text, icons);
                        }
                    }
                }
            }
            return;
        }
        if self.layout.kernel_box.contains(px, py) {
            if let Some(e) = self.selected_entry() {
                let klen = e.kernels().len();
                let kvis = ((self.layout.kernel_box.h / s(24.0, self.scale).max(20)).max(1)) as usize;
                let kmax = klen.saturating_sub(kvis);
                let next = (self.kernel_scroll as i32 - dir).clamp(0, kmax as i32) as usize;
                if next != self.kernel_scroll {
                    self.kernel_scroll = next;
                    self.render(conn, text, icons);
                }
            }
            return;
        }
        if self.layout.list_viewport.contains(px, py) {
            let vis = self.visible_list_rows();
            let max_scroll = self.report.categories.len().saturating_sub(vis);
            let next = (self.list_scroll as i32 - dir).clamp(0, max_scroll as i32) as usize;
            if next != self.list_scroll {
                self.list_scroll = next;
                self.render(conn, text, icons);
            }
        }
    }

    fn handle_key(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut TextEngine,
        icons: &mut IconCache,
        keycode: u8,
    ) -> bool {
        if self.keys.is_keycode(keycode, shm_surface::XK_ESCAPE) {
            return true;
        }
        if self.keys.is_keycode(keycode, shm_surface::XK_RETURN) {
            if !return_key_cleans(self.selected_count()) {
                return false;
            }
            return self.on_ok(conn, screen_num, text, icons);
        }
        if self.keys.is_keycode(keycode, shm_surface::XK_TAB) && self.report.system {
            self.tab = match self.tab {
                ActiveTab::DiskCleanup => ActiveTab::MoreOptions,
                ActiveTab::MoreOptions => ActiveTab::DiskCleanup,
            };
            if self.tab == ActiveTab::MoreOptions {
                self.restore_state = restore::state();
            }
            self.render(conn, text, icons);
            return false;
        }
        if self.tab == ActiveTab::DiskCleanup && !self.report.categories.is_empty() {
            let max_i = self.report.categories.len() - 1;
            if self.keys.is_keycode(keycode, shm_surface::XK_DOWN) && self.selected_idx < max_i {
                self.selected_idx += 1;
                self.ensure_selected_visible();
                self.render(conn, text, icons);
            } else if self.keys.is_keycode(keycode, shm_surface::XK_UP) && self.selected_idx > 0 {
                self.selected_idx -= 1;
                self.ensure_selected_visible();
                self.render(conn, text, icons);
            } else if self.keys.is_keycode(keycode, shm_surface::XK_HOME) {
                self.selected_idx = 0;
                self.ensure_selected_visible();
                self.render(conn, text, icons);
            } else if self.keys.is_keycode(keycode, shm_surface::XK_END) {
                self.selected_idx = max_i;
                self.ensure_selected_visible();
                self.render(conn, text, icons);
            } else if self.keys.is_keycode(keycode, shm_surface::XK_SPACE) {
                self.toggle_category(self.selected_idx);
                self.render(conn, text, icons);
            }
        }
        // F5 rescan (0xffc2)
        if self.keys.is_keycode(keycode, 0xffc2) {
            self.on_rescan(conn, screen_num, text, icons);
            self.render(conn, text, icons);
        }
        // F1 About dialog (0xffbe)
        if self.keys.is_keycode(keycode, 0xffbe) {
            self.show_about(conn, screen_num, text);
            self.render(conn, text, icons);
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn open_journal_dropdown(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut TextEngine,
        icons: &mut IconCache,
        icon_loader: &mut IconLoader,
        root_x: i32,
        root_y: i32,
    ) {
        let Some(e) = self.selected_entry().cloned() else {
            return;
        };
        if e.id != "journal" || !e.available {
            return;
        }
        let choices = journal_choices(&e);
        let items: Vec<MenuItem> = choices
            .iter()
            .enumerate()
            .map(|(i, (lab, val))| {
                let mut it = MenuItem::action(i.to_string(), lab);
                if val == &self.journal_choice {
                    it = it.with_mark(MenuMark::Check);
                }
                it
            })
            .collect();
        let surf_ref = &self.surf;
        let win = self.win;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win.window, win.gc, win.depth);
        };
        if let Some(picked) = context_menu::show_context_menu_with_expose(
            conn,
            screen_num,
            text,
            icon_loader,
            &items,
            root_x,
            root_y,
            self.scale,
            None,
            Some(self.pal.light),
            Some(&mut repaint),
        ) {
            if let Ok(idx) = picked.parse::<usize>() {
                if let Some((_, val)) = choices.get(idx) {
                    self.journal_choice = val.clone();
                }
            }
        }
        self.render(conn, text, icons);
    }

    #[allow(clippy::too_many_arguments)]
    fn open_context_menu(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut TextEngine,
        icons: &mut IconCache,
        icon_loader: &mut IconLoader,
        root_x: i32,
        root_y: i32,
        px: i32,
        py: i32,
    ) {
        if let Hit::CatRow(idx) | Hit::CatToggle(idx) = self.hit_test(px, py) {
            self.selected_idx = idx;
            self.render(conn, text, icons);
        }
        let sel = self.selected_entry().cloned();
        let can_view = sel.as_ref().map(|e| e.view_exists()).unwrap_or(false);
        let can_toggle = sel.as_ref().map(|e| e.available).unwrap_or(false);

        let mut items = vec![
            MenuItem::action("toggle", i18n::tr("Toggle Selected Category"))
                .with_shortcut("Space")
                .with_enabled(can_toggle),
            MenuItem::action("select_all", i18n::tr("Select All Available")),
            MenuItem::action("deselect_all", i18n::tr("Deselect All")),
            MenuItem::Separator,
            MenuItem::action("view", i18n::tr("View Files")).with_enabled(can_view),
            MenuItem::action("rescan", i18n::tr("Rescan Drive")).with_shortcut("F5"),
        ];
        if !self.report.system {
            items.push(MenuItem::action("system", i18n::tr("Clean up system files")));
        }
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("shortcuts", i18n::tr("Keyboard Shortcuts")));
        items.push(MenuItem::action("about", i18n::tr("About Disk Cleanup")).with_shortcut("F1"));

        let surf_ref = &self.surf;
        let win = self.win;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win.window, win.gc, win.depth);
        };
        let picked = context_menu::show_context_menu_with_expose(
            conn,
            screen_num,
            text,
            icon_loader,
            &items,
            root_x,
            root_y,
            self.scale,
            None,
            Some(self.pal.light),
            Some(&mut repaint),
        );
        match picked.as_deref() {
            Some("toggle") => self.toggle_category(self.selected_idx),
            Some("select_all") => {
                for e in &self.report.categories {
                    if e.available && e.id != "kernels" {
                        self.ticked.insert(e.id.clone());
                    }
                }
            }
            Some("deselect_all") => {
                self.ticked.clear();
                self.kernel_ticks.clear();
            }
            Some("view") => {
                if let Some(view) = sel.as_ref().and_then(|e| e.view.as_deref()) {
                    if Path::new(view).is_dir() {
                        launch_detached(&["xdg-open", view]);
                    }
                }
            }
            Some("rescan") => self.on_rescan(conn, screen_num, text, icons),
            Some("system") => self.on_system_files(conn, screen_num, text, icons),
            Some("shortcuts") => {
                let surf_ref = &self.surf;
                let win = self.win;
                let mut repaint = || {
                    let _ = surf_ref.present(conn, win.window, win.gc, win.depth);
                };
                dialogs::show_shortcuts_dialog(
                    conn,
                    screen_num,
                    win.window,
                    text,
                    self.scale,
                    self.pal.light,
                    i18n::tr("Disk Cleanup — Keyboard Shortcuts"),
                    &[(
                        i18n::tr("Navigation & Actions"),
                        &[
                            (i18n::tr("Up / Down"), i18n::tr("Move selection across category cards")),
                            ("Home / End", i18n::tr("Jump to first / last category")),
                            ("Space", i18n::tr("Toggle selected category")),
                            ("F5", i18n::tr("Rescan drive")),
                            ("Tab", i18n::tr("Switch Disk Cleanup / More Options tab")),
                            ("Enter", i18n::tr("Clean selected categories")),
                            ("Esc", i18n::tr("Close Disk Cleanup")),
                            ("F1", i18n::tr("About Disk Cleanup")),
                        ],
                    )],
                    &mut repaint,
                );
            }
            Some("about") => self.show_about(conn, screen_num, text),
            _ => {}
        }
        self.render(conn, text, icons);
    }

    fn show_about(&self, conn: &RustConnection, screen_num: usize, text: &mut TextEngine) {
        let surf_ref = &self.surf;
        let win = self.win;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win.window, win.gc, win.depth);
        };
        dialogs::show_about_dialog(
            conn,
            screen_num,
            win.window,
            text,
            self.scale,
            self.pal.light,
            &AboutInfo {
                app_name: i18n::tr(NAME),
                version: VERSION,
                summary: i18n::tr("Reclaim disk space safely across user caches, Recycle Bin, logs, packages, and old kernels."),
                bullets: &[
                    i18n::tr("Fenced O_NOFOLLOW deletion guard (never crosses mounts or follows symlinks out)"),
                    i18n::tr("System cleanup via polkit-authorized io.github.nfuaos.Cleanup1 helper"),
                    i18n::tr("Storage Sense automatic Recycle Bin cleanup (>30 days) and Restore Points cleanup"),
                ],
                shortcuts: &[
                    ("Space", i18n::tr("Toggle selected category")),
                    ("F5", i18n::tr("Rescan drive")),
                    ("Enter", i18n::tr("Confirm & delete selected files")),
                    ("Esc", i18n::tr("Close Disk Cleanup")),
                ],
                footer: "NFUA OS",
            },
            &mut repaint,
        );
    }

    fn on_sense_toggle(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut TextEngine,
        icons: &mut IconCache,
    ) {
        if let Some(why) = gate::refusal(Some(&self.ctx.env)) {
            let why_tr = strings::tr_dyn(why);
            show_message_box(conn, screen_num, text, icons, &why_tr, self.scale, &self.pal);
            self.render(conn, text, icons);
            return;
        }
        let next = !self.sense_checked;
        match sense::save_setting(
            &self.ctx,
            "storage_sense",
            if next { "true" } else { "false" },
        ) {
            Ok(_) => {
                self.refresh_sense_ui();
                self.render(conn, text, icons);
            }
            Err(e) => {
                self.refresh_sense_ui();
                let tr_e = strings::tr_dyn(&e);
                show_message_box(conn, screen_num, text, icons, &tr_e, self.scale, &self.pal);
                self.render(conn, text, icons);
            }
        }
    }

    fn on_system_files(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut TextEngine,
        icons: &mut IconCache,
    ) {
        if let Some(why) = gate::refusal(Some(&self.ctx.env)) {
            let why_tr = strings::tr_dyn(why);
            show_message_box(conn, screen_num, text, icons, &why_tr, self.scale, &self.pal);
            return;
        }
        if !dbus_client::installed(None) {
            let msg = if i18n::current_locale() == "en" {
                format!(
                    "The system part of {NAME} is not installed, so system files cannot be cleaned yet. \
                     It is installed with the program's installer (install.py --helper)."
                )
            } else {
                format!(
                    "{}: {}",
                    i18n::tr(NAME),
                    i18n::tr("the system part is not installed")
                )
            };
            show_message_box(
                conn,
                screen_num,
                text,
                icons,
                &msg,
                self.scale,
                &self.pal,
            );
            return;
        }
        self.cursors.set(conn, self.win.window, CursorKind::Wait);
        let auth_res = match CleanupClient::connect(None) {
            Ok(c) => match c.authorize() {
                Ok(true) => Ok(()),
                Ok(false) => Err(i18n::tr(dbus_client::MSG_NOT_AUTHORIZED).to_string()),
                Err(e) => Err(strings::tr_dyn(&e.words()).into_owned()),
            },
            Err(e) => Err(strings::tr_dyn(&e.words()).into_owned()),
        };
        self.cursors.set(conn, self.win.window, CursorKind::Arrow);

        if let Err(words) = auth_res {
            show_message_box(conn, screen_num, text, icons, &words, self.scale, &self.pal);
            return;
        }

        // Hide main window, scan with system_too=true; if cancelled, bring main window back immediately!
        let _ = conn.unmap_window(self.win.window);
        let _ = conn.flush();
        if let Some(Ok(rep)) = run_scan_with_progress(
            conn,
            screen_num,
            text,
            icons,
            &self.ctx,
            &self.drive,
            true,
            self.scale,
            &self.pal,
        ) {
            self.report = rep;
            self.sync_from_report();
        }
        let _ = conn.map_window(self.win.window);
        let _ = conn.flush();
        self.render(conn, text, icons);
    }

    /// Returns `true` if main dialog should close (either nothing ticked or clean completed).
    fn on_ok(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut TextEngine,
        icons: &mut IconCache,
    ) -> bool {
        let chosen: Vec<CategoryReport> = self
            .report
            .categories
            .iter()
            .filter(|e| e.available && self.ticked.contains(&e.id))
            .cloned()
            .collect();
        if chosen.is_empty() {
            return true;
        }
        if let Some(why) = gate::refusal(Some(&self.ctx.env)) {
            let why_tr = strings::tr_dyn(why);
            show_message_box(conn, screen_num, text, icons, &why_tr, self.scale, &self.pal);
            return false;
        }

        let mut warnings = Vec::new();
        if chosen.iter().any(|e| e.id == "trash") {
            warnings.push(
                i18n::tr("Everything in the Recycle Bin is deleted for good and cannot be restored.")
                    .to_string(),
            );
        }
        if let Some(kcat) = chosen.iter().find(|e| e.id == "kernels") {
            for k in kcat.kernels() {
                if self.kernel_ticks.contains(&k.version) {
                    let mut w = if i18n::current_locale() == "en" {
                        format!(
                            "Kernel {} and its {} packages are removed.",
                            k.version,
                            k.packages.len()
                        )
                    } else {
                        format!("{} ({})", k.version, k.packages.len())
                    };
                    if k.newest {
                        w.push(' ');
                        w.push_str(
                            i18n::tr(" It is the newest kernel: the next start uses an older one.")
                                .trim(),
                        );
                    }
                    warnings.push(w);
                }
            }
        }

        let confirmed = show_warning_confirm(
            conn,
            screen_num,
            text,
            icons,
            i18n::tr("Are you sure you want to permanently delete these files?"),
            None,
            &warnings,
            i18n::tr("Delete Files"),
            false,
            self.scale,
            &self.pal,
        );
        if !confirmed {
            return false;
        }

        let ids: Vec<String> = chosen.iter().map(|e| e.id.clone()).collect();
        let names: HashMap<String, String> = chosen
            .iter()
            .map(|e| (e.id.clone(), e.name.clone()))
            .collect();
        let need_helper = chosen.iter().any(|e| e.system);
        let opts = self.current_options();

        let _ = conn.unmap_window(self.win.window);
        let _ = conn.flush();

        let res = run_clean_with_progress(
            conn,
            screen_num,
            text,
            icons,
            &self.ctx,
            ids,
            names,
            opts,
            need_helper,
            self.scale,
            &self.pal,
        );
        let problems: Vec<String> = res
            .into_iter()
            .flat_map(|r| r.problems.into_iter())
            .take(8)
            .collect();
        if !problems.is_empty() {
            show_message_box(
                conn,
                screen_num,
                text,
                icons,
                &format!("Some files could not be deleted:\n{}", problems.join("\n")),
                self.scale,
                &self.pal,
            );
        }
        true
    }

    fn on_clean_restore(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut TextEngine,
        icons: &mut IconCache,
    ) {
        if let Some(why) = gate::refusal(Some(&self.ctx.env)) {
            let why_tr = strings::tr_dyn(why);
            show_message_box(conn, screen_num, text, icons, &why_tr, self.scale, &self.pal);
            return;
        }
        self.restore_state = restore::state();
        if !self.restore_state.available {
            let reason_tr = strings::tr_dyn(&self.restore_state.reason);
            show_message_box(
                conn,
                screen_num,
                text,
                icons,
                &reason_tr,
                self.scale,
                &self.pal,
            );
            return;
        }
        let n = self.restore_state.delete.len();
        let newest_desc = self
            .restore_state
            .newest
            .as_ref()
            .filter(|p| !p.description.is_empty())
            .map(|p| p.description.as_str())
            .unwrap_or_else(|| i18n::tr("The newest point"));
        let sub = if i18n::current_locale() == "en" {
            format!(
                "{n} restore point{} will be deleted. \"{newest_desc}\" is kept.",
                if n == 1 { "" } else { "s" }
            )
        } else {
            format!("{} ({n}) — \"{newest_desc}\"", i18n::tr("System Restore"))
        };
        let mut warnings: Vec<String> = self
            .restore_state
            .pinned
            .iter()
            .map(|p| {
                let label = if p.description.is_empty() {
                    &p.id
                } else {
                    &p.description
                };
                if i18n::current_locale() == "en" {
                    format!("\"{label}\" is pinned and is deleted too.")
                } else {
                    format!("• {label}")
                }
            })
            .collect();
        warnings.push(
            i18n::tr("The system can no longer be restored to the deleted points.").to_string(),
        );

        let ok = show_warning_confirm(
            conn,
            screen_num,
            text,
            icons,
            i18n::tr("Are you sure you want to delete all but the most recent restore point?"),
            Some(&sub),
            &warnings,
            i18n::t(MsgKey::Delete),
            true,
            self.scale,
            &self.pal,
        );
        if !ok {
            return;
        }
        self.cursors.set(conn, self.win.window, CursorKind::Wait);
        let (_ok, msg) = restore::delete_all_but_newest(&self.restore_state.delete);
        self.cursors.set(conn, self.win.window, CursorKind::Arrow);
        self.restore_state = restore::state();
        let msg_tr = strings::tr_dyn(&msg);
        show_message_box(conn, screen_num, text, icons, &msg_tr, self.scale, &self.pal);
    }

    fn cleanup(&mut self, conn: &RustConnection) {
        if let Some(ref store) = self.geom_store {
            if let Some((ox, oy, ow, oh)) =
                window_geom::query_outer_geometry(conn, self.win.root, self.win.window)
            {
                let _ = store.save(
                    "main",
                    SavedGeom::new(ox, oy, ow, oh, false, self.scale),
                );
            }
        }
        self.cursors.release(conn);
        self.surf.release(conn);
        let _ = conn.destroy_window(self.win.window);
        let _ = conn.free_gc(self.win.gc);
        let _ = conn.flush();
    }
}
