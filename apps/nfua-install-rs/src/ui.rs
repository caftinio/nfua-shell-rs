//! Modern native X11 MIT-SHM Store UI for `nfua-install-rs` (App Installer).
//!
//! Sleek, fast, HiDPI-native (100%–200%) NFUA OS App Store interface:
//! - Compact 224px left navigation rail with sharp 3x3 NFUA logo, active accent indicator bar,
//!   rounded hover/active pills, 20x20 icons, and live update badge count
//! - Modern Apps page: rounded live search bar (filter-as-you-type + Enter for full archive search),
//!   segmented Cards | List view switcher, source filter pill (`All` / `Official` / `Archive` / `Flathub`),
//!   category filter chips, sleek horizontal 96px Store cards (responsive 1/2/3 columns) with 44x44
//!   icons inside soft-tinted 52x52 tiles, colored source pills, 2-line elided descriptions, and
//!   pill action buttons (`Install` / `Installed`)
//! - Modern Compact List / Table view with crisp 20x20 app icons on every row, subtle alternating
//!   and hover highlights, colored source pills, and inline clickable action pills
//! - Elevated right Details pane (scrollable) with full description, extra notes, WinBoat (R7) &
//!   DaVinci Resolve (R8) live diagnostics, and Install/Remove/Open actions
//! - Matching modernized Updates, NFUA Extras, Sources & History, `.deb`/`.AppImage`, and modal UIs
//! - Zero-flicker MIT-SHM, `WindowGeomStore`, `CursorManager`, `WheelCoalescer`,
//!   `ClipboardManager`, `XdndTarget`, `show_context_menu_with_expose`, `F1` About dialog
//!   (with strict 90-degree sharp 3x3 NFUA logo), and single-instance Unix IPC `LineServer`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{InstanceLock, LineServer};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE,
    XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeCache, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xdnd::{XdndEvent, XdndTarget};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, KeyButMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::appimage;
use crate::licence;
use crate::aptplan::{self, AptPlan, PlanEntry, PlanRequest};
use crate::auto_updates::{self, AutoConfig, UserAutoPrefs};
use crate::autofix;
use crate::catalog::{self, AppItem, CatalogStore, DebRouteSpec, BROWSE_CATS, RESOLVE_DOWNLOAD_URL};
use crate::deb::{self, DownloadedDeb, FileInspection, FileKind, HelperSignal};
use crate::dpkg::{self, InstalledPkg};
use crate::geproton;
use crate::steam;
use crate::strings;
use nfua_common_rs::paths;
use crate::icons::{
    draw_check_icon, draw_checkbox, draw_cube_icon, draw_grid_icon, draw_list_icon,
    draw_procedural_app_icon, draw_search_icon, draw_shield_icon, draw_sidebar_icon,
    draw_spinner_icon, fill_rounded_rect, fill_rounded_rect_clipped, stroke_rounded_rect,
    stroke_rounded_rect_clipped, AppIcons, SidebarIconKind,
};
use nfua_common_rs::xkb::{self, keysym_to_char, CoreKeymap};
use crate::launch;
use crate::resolve_setup;
use crate::rollback::{self, AptHistoryEntry, RollbackSet};

const DEFAULT_W: i32 = 1040;
const DEFAULT_H: i32 = 650;
const MIN_W: i32 = 760;
const MIN_H: i32 = 480;
/// The official Epic Games Launcher package (post-install fix + uninstall undo).
const EPIC_PKG: &str = autofix::EPIC_PKG;
const SIDEBAR_W: i32 = 224;
const SCROLLBAR_W_LPX: i32 = 14;
const PATCH_NOTES_URL: &str = "https://nfuaos.org/patches";

/// CSS/Qt6 point-to-logical-pixel ratio at 96 DPI (matching `nfua_common_rs::dialogs`).
/// `TextEngine` takes logical pixels (`phys_px = round(lpx * scale)`), whereas Qt6 QSS
/// sizes (`9pt`, `9.5pt`, `10.5pt`, `12pt`, `15pt`) are specified in points (`1pt = 96/72 lpx`).
pub(crate) const PT_TO_LPX: f32 = 96.0 / 72.0;

/// Convert a Qt6/CSS point size to `TextEngine` logical pixels so 200% HiDPI text matches
/// Python/Qt6 and Polkit dialogs 1:1.
#[inline]
pub(crate) fn pt(points: f32) -> f32 {
    points * PT_TO_LPX
}

/// Detect runtime HiDPI scale factor (`QT_SCREEN_SCALE_FACTORS`, `GDK_SCALE`, XSETTINGS,
/// with safe `RESOURCE_MANAGER` `Xft.dpi > 108` fallback when strict detection returns `1.0`).
pub(crate) fn detect_effective_scale(conn: &RustConnection, screen_num: usize) -> f32 {
    let strict = detect_scale_strict(Some(conn), screen_num);
    if (strict - 1.0).abs() > 0.01 {
        return strict;
    }
    let root = conn.setup().roots[screen_num].root;
    if let Ok(cookie) = conn.get_property(false, root, AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, 0, 16384) {
        if let Ok(rep) = cookie.reply() {
            let text = String::from_utf8_lossy(&rep.value);
            for line in text.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("Xft.dpi") {
                        if let Ok(dpi) = v.trim().parse::<f32>() {
                            if dpi.is_finite() && dpi > 108.0 && dpi <= 480.0 {
                                return (dpi / 96.0).clamp(1.0, 4.0);
                            }
                        }
                    }
                }
            }
        }
    }
    strict
}

/// Compute strictly centered, never-clipped modal coordinates `(mx, my, mw, mh)` inside `(win_w, win_h)`.
pub(crate) fn compute_modal_rect(
    win_w: i32,
    win_h: i32,
    pref_logical_w: i32,
    pref_logical_h: i32,
    scale: f32,
) -> (i32, i32, i32, i32) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let margin_x = s(24).min((win_w / 10).max(0));
    let margin_y = s(24).min((win_h / 10).max(0));
    let max_w = (win_w - margin_x * 2).max(1);
    let max_h = (win_h - margin_y * 2).max(1);
    let mw = s(pref_logical_w).min(max_w).max(s(320).min(win_w)).min(win_w);
    let mh = s(pref_logical_h).min(max_h).max(s(180).min(win_h)).min(win_h);
    let mx = ((win_w - mw) / 2).clamp(0, (win_w - mw).max(0));
    let my = ((win_h - mh) / 2).clamp(0, (win_h - mh).max(0));
    (mx, my, mw, mh)
}

/// Non-blocking self-pipe used by background worker threads to wake `poll(2)` immediately.
pub(crate) struct WakePipe {
    read_fd: libc::c_int,
    write_fd: libc::c_int,
}

impl WakePipe {
    pub(crate) fn new() -> Self {
        let mut fds = [-1 as libc::c_int; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return Self {
                read_fd: -1,
                write_fd: -1,
            };
        }
        Self {
            read_fd: fds[0],
            write_fd: fds[1],
        }
    }

    pub(crate) fn read_fd(&self) -> libc::c_int {
        self.read_fd
    }

    pub(crate) fn wake(&self) {
        if self.write_fd >= 0 {
            let b: u8 = 1;
            unsafe {
                let _ = libc::write(self.write_fd, (&b as *const u8).cast(), 1);
            }
        }
    }

    pub(crate) fn drain(&self) {
        if self.read_fd >= 0 {
            let mut buf = [0u8; 64];
            loop {
                let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            if self.read_fd >= 0 {
                libc::close(self.read_fd);
            }
            if self.write_fd >= 0 {
                libc::close(self.write_fd);
            }
        }
    }
}

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_KP_HOME: u32 = 0xff95;
const XK_KP_LEFT: u32 = 0xff96;
const XK_KP_RIGHT: u32 = 0xff98;
const XK_KP_END: u32 = 0xff9c;
const XK_KP_DELETE: u32 = 0xff9f;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageId {
    Browse,
    Updates,
    Extras,
    Sources,
    Deb,
    AppImage,
}

impl PageId {
    pub fn from_arg(s: &str) -> Self {
        match s {
            "updates" => Self::Updates,
            "extras" => Self::Extras,
            "sources" | "flatpak" | "appimages" | "history" => Self::Sources,
            "deb" => Self::Deb,
            "appimage" => Self::AppImage,
            _ => Self::Browse,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Browse => "browse",
            Self::Updates => "updates",
            Self::Extras => "extras",
            Self::Sources => "sources",
            Self::Deb => "deb",
            Self::AppImage => "appimage",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Cards,
    Table,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceFilter {
    All,
    Official,
    Archive,
    Flathub,
}

impl SourceFilter {
    const ALL_VARIANTS: &'static [(Self, &'static str)] = &[
        (Self::All, "All"),
        (Self::Official, "Official"),
        (Self::Archive, "Archive"),
        (Self::Flathub, "Flathub"),
    ];

    fn matches(self, it: &AppItem) -> bool {
        match self {
            Self::All => true,
            Self::Official => {
                it.source == "Official"
                    || it.source == "Pro Tools"
                    || matches!(it.via.as_str(), "deb" | "resolve" | "geproton")
            }
            Self::Archive => it.via == "archive" || it.source == "Archive",
            Self::Flathub => it.via == "flathub" || it.source == "Flathub",
        }
    }

    /// Plain archive packages found by a full (Enter) search are "Archive" items, so they only
    /// belong under All and Archive.
    fn shows_archive_packages(self) -> bool {
        matches!(self, Self::All | Self::Archive)
    }

    fn label(self) -> &'static str {
        Self::ALL_VARIANTS
            .iter()
            .find(|(f, _)| *f == self)
            .map(|(_, l)| *l)
            .unwrap_or("")
    }
}

/// Convert a char index into a valid UTF-8 byte offset in `s`.
fn char_to_byte_idx(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(s.len())
}

/// Count Unicode scalar values in `s`.
fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Character class for double-click word selection (alphanumeric/word vs whitespace vs punctuation).
fn word_char_class(c: char) -> u8 {
    if c.is_alphanumeric() || c == '_' || c == '-' {
        1
    } else if c.is_whitespace() {
        0
    } else {
        2
    }
}

/// Return `(start_char, end_char)` word bounds around char index `ci` for double-click selection.
pub(crate) fn word_bounds_at(s: &str, ci: usize) -> (usize, usize) {
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let idx = ci.min(chars.len().saturating_sub(1));
    let cls = word_char_class(chars[idx]);
    let mut start = idx;
    while start > 0 && word_char_class(chars[start - 1]) == cls {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < chars.len() && word_char_class(chars[end]) == cls {
        end += 1;
    }
    (start, end)
}

/// Previous word boundary before `char_idx` (for Ctrl+Left / Ctrl+Backspace).
pub(crate) fn prev_word_boundary(s: &str, char_idx: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut target = char_idx.min(chars.len());
    while target > 0 && word_char_class(chars[target - 1]) == 0 {
        target -= 1;
    }
    if target > 0 {
        let cls = word_char_class(chars[target - 1]);
        while target > 0 && word_char_class(chars[target - 1]) == cls {
            target -= 1;
        }
    }
    target
}

/// Next word boundary after `char_idx` (for Ctrl+Right / Ctrl+Delete).
pub(crate) fn next_word_boundary(s: &str, char_idx: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut target = char_idx.min(n);
    while target < n && word_char_class(chars[target]) == 0 {
        target += 1;
    }
    if target < n {
        let cls = word_char_class(chars[target]);
        while target < n && word_char_class(chars[target]) == cls {
            target += 1;
        }
    }
    target
}

/// Map a pixel offset `rel_x` relative to the rendered slice starting at `view_start` chars
/// to the nearest char index in `full`.
pub(crate) fn hit_test_char_index(
    full: &str,
    view_start: usize,
    rel_x: i32,
    mut measure: impl FnMut(&str) -> i32,
) -> usize {
    let total = char_len(full);
    let vs = view_start.min(total);
    if rel_x <= 0 || vs >= total {
        return vs;
    }
    let vs_byte = char_to_byte_idx(full, vs);
    let slice = &full[vs_byte..];
    let mut prev_w = 0i32;
    for (idx, (b_off, ch)) in (vs..).zip(slice.char_indices()) {
        let end_b = b_off + ch.len_utf8();
        let next_w = measure(&slice[..end_b]);
        let mid = prev_w + (next_w - prev_w) / 2;
        if rel_x < mid {
            return idx;
        }
        prev_w = next_w;
    }
    total
}

/// Format an alternative-app row as `"Title — Description"`, omitting the separator if description is empty.
pub(crate) fn format_alternative_row_text(title: &str, about: &str) -> String {
    let t = title.trim();
    let a = about.trim();
    if a.is_empty() {
        t.to_string()
    } else {
        format!("{t} \u{2014} {a}")
    }
}

/// `"1 app"` / `"2 apps"`.
fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Footer text for an active search. Counts only what the current source filter shows, and
/// says how many hits the filter hides (the footer used to count hidden rows too, e.g.
/// "2 results" above a single visible row).
fn search_status_text(q: &str, full: bool, shown: usize, hidden: usize, filter: SourceFilter) -> String {
    let hidden_note = if hidden > 0 {
        format!(" ({} hidden by the {} filter)", plural(hidden, "more", "more"), filter.label())
    } else {
        String::new()
    };
    if full {
        if shown == 0 && hidden == 0 {
            format!("Nothing found for \u{201c}{q}\u{201d}.")
        } else {
            format!("{} for \u{201c}{q}\u{201d}{hidden_note}.", plural(shown, "result", "results"))
        }
    } else if shown == 0 && hidden == 0 {
        format!("No curated apps for \u{201c}{q}\u{201d} — press Enter to search archive packages.")
    } else {
        format!(
            "{} matching \u{201c}{q}\u{201d}{hidden_note} — press Enter to also search archive packages.",
            plural(shown, "app", "apps")
        )
    }
}

#[derive(Debug, Clone)]
pub struct LaunchOpts {
    pub page: PageId,
    pub initial_category: Option<String>,
    pub initial_entry: Option<String>,
    pub initial_package: Option<String>,
    pub initial_search: Option<String>,
    pub initial_select: Vec<String>,
    pub initial_file: Option<PathBuf>,
    pub install_ge_proton: bool,
    pub shot: Option<PathBuf>,
    pub shot_demo: Option<String>,
    pub standalone: bool,
    pub cfg_path: PathBuf,
    pub sock_path: PathBuf,
    pub keys: KeyTable,
}

#[inline]
fn blend_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    (
        (a.0 as f32 * inv + b.0 as f32 * t).round() as u8,
        (a.1 as f32 * inv + b.1 as f32 * t).round() as u8,
        (a.2 as f32 * inv + b.2 as f32 * t).round() as u8,
    )
}

#[derive(Debug, Clone, Copy)]
struct Palette {
    dark: bool,
    canvas: (u8, u8, u8),
    sidebar: (u8, u8, u8),
    card: (u8, u8, u8),
    card_hover: (u8, u8, u8),
    card_border: (u8, u8, u8),
    card_border_hover: (u8, u8, u8),
    field: (u8, u8, u8),
    field_border: (u8, u8, u8),
    icon_tile: (u8, u8, u8),
    row_alt: (u8, u8, u8),
    header_bg: (u8, u8, u8),
    line: (u8, u8, u8),
    button: (u8, u8, u8),
    button_hover: (u8, u8, u8),
    button_border: (u8, u8, u8),
    button_border_disabled: (u8, u8, u8),
    selected: (u8, u8, u8),
    nav_hover: (u8, u8, u8),
    nav_active: (u8, u8, u8),
    text: (u8, u8, u8),
    text_dim: (u8, u8, u8),
    text_disabled: (u8, u8, u8),
    accent: (u8, u8, u8),
    accent_hover: (u8, u8, u8),
    link: (u8, u8, u8),
    critical: (u8, u8, u8),
    critical_bg: (u8, u8, u8),
    installed_bg: (u8, u8, u8),
    installed_border: (u8, u8, u8),
    installed_fg: (u8, u8, u8),
    alpha_bg: (u8, u8, u8),
    alpha_border: (u8, u8, u8),
    alpha_fg: (u8, u8, u8),
    scroll_track: (u8, u8, u8),
    scroll_handle: (u8, u8, u8),
}

/// User accent adjusted once so fills, borders and glyphs stay visible (>= 3.5:1) on every
/// surface they are drawn on. An already readable accent is returned untouched.
fn visible_accent(accent: (u8, u8, u8), surfaces: &[(u8, u8, u8)]) -> (u8, u8, u8) {
    surfaces
        .iter()
        .fold(accent, |acc, &bg| theme::ensure_visible_on_bg(acc, bg, 3.5))
}

/// Hover shade of an accent fill. Moves away from the label ink, so the ink never flips between
/// the normal and the hovered state and its contrast only improves.
fn accent_hover(accent: (u8, u8, u8)) -> (u8, u8, u8) {
    let toward = if theme::contrast_ink(accent) == (255, 255, 255) {
        (0, 0, 0)
    } else {
        (255, 255, 255)
    };
    blend_rgb(accent, toward, 0.08)
}

impl Palette {
    fn from_theme(dark: bool, accent: (u8, u8, u8)) -> Self {
        if dark {
            let canvas = (0x06, 0x07, 0x09); // #060709
            let sidebar = (0x0c, 0x0e, 0x13); // #0c0e13
            let card = (0x12, 0x15, 0x1c); // #12151c
            let icon_tile = (0x1b, 0x20, 0x2b); // #1b202b
            let accent = visible_accent(accent, &[canvas, sidebar, card, icon_tile]);
            Self {
                dark: true,
                canvas,
                sidebar,
                card,
                card_hover: (0x24, 0x2b, 0x3a), // #242b3a
                card_border: (0x2c, 0x34, 0x45), // #2c3445
                card_border_hover: (0x4a, 0x57, 0x72), // #4a5772
                field: (0x0c, 0x0e, 0x13), // #0c0e13
                field_border: (0x2c, 0x34, 0x45), // #2c3445
                icon_tile,
                row_alt: (0x0c, 0x0e, 0x13), // #0c0e13
                header_bg: (0x0c, 0x0e, 0x13), // #0c0e13
                line: (0x2c, 0x34, 0x45), // #2c3445
                button: (0x1b, 0x20, 0x2b), // #1b202b
                button_hover: (0x24, 0x2b, 0x3a), // #242b3a
                button_border: (0x4a, 0x57, 0x72), // #4a5772
                button_border_disabled: (0x2c, 0x34, 0x45), // #2c3445
                selected: blend_rgb(card, accent, 0.16),
                nav_hover: (0x1b, 0x20, 0x2b), // #1b202b
                nav_active: blend_rgb(sidebar, accent, 0.18),
                text: (0xff, 0xff, 0xff), // #ffffff
                text_dim: (0x8f, 0x9b, 0xb0), // #8f9bb0
                text_disabled: (0x5a, 0x65, 0x7a),
                accent,
                accent_hover: accent_hover(accent),
                link: (96, 175, 255),
                critical: (0xef, 0x44, 0x44), // #ef4444
                critical_bg: (0x2b, 0x11, 0x16),
                installed_bg: (0x0d, 0x26, 0x19),
                installed_border: (0x1b, 0x4d, 0x32),
                installed_fg: (0x22, 0xc5, 0x5e), // #22c55e
                alpha_bg: (0x2a, 0x1f, 0x0c),
                alpha_border: (0x7a, 0x4f, 0x08),
                alpha_fg: (0xf5, 0x9e, 0x0b), // #f59e0b
                scroll_track: canvas,
                scroll_handle: (0x4a, 0x57, 0x72), // #4a5772
            }
        } else {
            let canvas = (245, 246, 248); // #f5f6f8
            let sidebar = (255, 255, 255); // #ffffff
            let card = (255, 255, 255); // #ffffff
            let icon_tile = (241, 243, 246);
            let accent = visible_accent(accent, &[canvas, sidebar, card, icon_tile]);
            Self {
                dark: false,
                canvas,
                sidebar,
                card,
                card_hover: (248, 249, 252),
                card_border: (224, 227, 232), // #e0e3e8
                card_border_hover: (192, 198, 208),
                field: (255, 255, 255),
                field_border: (212, 216, 224),
                icon_tile,
                row_alt: (249, 250, 252),
                header_bg: (244, 246, 249),
                line: (228, 231, 236),
                button: (241, 243, 246),
                button_hover: (230, 234, 240),
                button_border: (210, 214, 222),
                button_border_disabled: (229, 231, 235),
                selected: blend_rgb(card, accent, 0.10),
                nav_hover: (243, 244, 247),
                nav_active: blend_rgb(sidebar, accent, 0.12),
                text: (20, 23, 28),
                text_dim: (92, 100, 112),
                text_disabled: (156, 163, 175),
                accent,
                accent_hover: accent_hover(accent),
                link: (0, 102, 204),
                critical: (220, 38, 38),
                critical_bg: (254, 242, 242),
                installed_bg: (232, 248, 239),
                installed_border: (167, 232, 195),
                installed_fg: (18, 128, 72),
                alpha_bg: (254, 243, 199),
                alpha_border: (217, 119, 6),
                alpha_fg: (146, 64, 14),
                scroll_track: canvas,
                scroll_handle: (196, 201, 210),
            }
        }
    }
}

/// Soft modern pill colors `(bg, fg)` for a catalog source label.
fn source_badge_colors(pal: &Palette, source: &str) -> ((u8, u8, u8), (u8, u8, u8)) {
    match source {
        "Official" => {
            let (bg, fg) = if pal.dark {
                (
                    blend_rgb(pal.card, pal.accent, 0.22),
                    blend_rgb(pal.accent, (255, 255, 255), 0.42),
                )
            } else {
                (
                    blend_rgb(pal.card, pal.accent, 0.12),
                    blend_rgb(pal.accent, (0, 0, 0), 0.20),
                )
            };
            (bg, theme::ensure_visible_on_bg(fg, bg, 4.5))
        }
        "Flathub" => {
            if pal.dark {
                ((26, 42, 66), (125, 196, 255))
            } else {
                ((234, 241, 255), (45, 92, 196))
            }
        }
        "Recommended" => (pal.installed_bg, pal.installed_fg),
        "Pro Tools" => {
            if pal.dark {
                ((46, 33, 68), (196, 165, 255))
            } else {
                ((243, 236, 255), (109, 40, 217))
            }
        }
        _ => {
            // Archive / neutral
            if pal.dark {
                ((44, 48, 56), (182, 190, 202))
            } else {
                ((238, 240, 244), (86, 94, 108))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HitAction {
    Sidebar(PageId),
    SearchBox,
    SearchBtn,
    ClearSearch,
    AllBtn,
    ScrollToTop,
    ViewMode(ViewMode),
    SourceFilter(SourceFilter),
    Category(&'static str),
    SelectCard(String),
    ActionCard(String),
    InstallAptPkg(String),
    InstallFlatpakId { id: String, title: String },
    OpenUrl(String),
    SearchQuery(String),
    CloseDetails,
    DetailInstall(String),
    DetailRemove(String),
    DetailOpen(String),
    DetailSetupFlatpak,
    DetailResolveUrl,
    UpdatesPatchNotes,
    UpdatesCheck,
    UpdatesAll,
    UpdatesSelected,
    UpdatesTogglePkg(usize),
    UpdatesGeProton,
    UpdatesAuto,
    UpdatesClean,
    UpdatesRollback,
    ExtrasViewMode(ViewMode),
    ExtrasSelect(usize),
    ExtrasToggle(usize),
    ExtrasInstall,
    ExtrasRemove,
    SourcesTurnOnFlatpak,
    SourcesAddFlathub,
    SourcesAddAppImage,
    SourcesSelectAppImage(usize),
    SourcesRemoveAppImage,
    DebInstall,
    ModalConfirm,
    ModalCancel,
    ModalOpenApp(String),
    ModalRedTick,
    LicenceTick,
    LicenceAccept,
    LicenceDecline,
    ModalToggleDetails,
    ModalAutoToggleEnabled,
    ModalAutoCycleSchedule,
    ModalAutoCycleDay,
    ModalAutoTimeDelta(i32),
    ModalAutoCycleWhat,
    ModalAutoCycleMode,
    ModalAutoToggleFlatpak,
    ModalAutoToggleMaker,
    ModalAutoSave,
    ModalRollbackSelect(usize),
    ModalRollbackExecute,
    ModalPathInput,
    ModalPathSubmit,
}

#[derive(Debug, Clone)]
struct HitRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    action: HitAction,
    cursor: CursorKind,
}

impl HitRect {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScrollTarget {
    Browse,
    Detail,
    Updates,
    Extras,
    Sources,
    ModalConfirm,
    ModalProgressLog,
    ModalRollback,
    ModalEula,
    LicencePrompt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RectI {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) w: i32,
    pub(crate) h: i32,
}

impl RectI {
    #[inline]
    pub(crate) fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScrollbarGeom {
    pub(crate) track_rect: RectI,
    pub(crate) thumb_rect: RectI,
    pub(crate) max_scroll: i32,
    pub(crate) target: ScrollTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScrollDragState {
    pub(crate) target: ScrollTarget,
    pub(crate) start_mouse_y: i32,
    pub(crate) start_scroll_y: i32,
    pub(crate) track_h: i32,
    pub(crate) thumb_h: i32,
    pub(crate) max_scroll: i32,
}

/// Compute proportional scrollbar thumb `(thumb_y, thumb_h)` inside `[track_y, track_y + track_h)`.
pub(crate) fn compute_scrollbar_thumb(
    track_y: i32,
    track_h: i32,
    scroll: i32,
    max_scroll: i32,
    min_thumb_h: i32,
) -> (i32, i32) {
    if track_h <= 0 || max_scroll <= 0 {
        return (track_y, track_h.max(0));
    }
    let total = (track_h as f64) + (max_scroll as f64);
    let thumb_h = ((track_h as f64 * track_h as f64 / total).round() as i32)
        .max(min_thumb_h.min(track_h))
        .min(track_h);
    let clamped_scroll = scroll.clamp(0, max_scroll);
    let frac = (clamped_scroll as f64 / max_scroll as f64).clamp(0.0, 1.0);
    let travel = (track_h - thumb_h).max(0);
    let thumb_y = track_y + (travel as f64 * frac).round() as i32;
    (thumb_y, thumb_h)
}

/// Compute exact proportional scroll offset while dragging a scrollbar thumb.
pub(crate) fn compute_drag_scroll(
    start_scroll_y: i32,
    delta_y: i32,
    track_h: i32,
    thumb_h: i32,
    max_scroll: i32,
) -> i32 {
    if max_scroll <= 0 {
        return 0;
    }
    let travel = (track_h - thumb_h).max(1) as f64;
    let delta_scroll = ((delta_y as f64) * (max_scroll as f64) / travel).round() as i32;
    start_scroll_y.saturating_add(delta_scroll).clamp(0, max_scroll)
}

/// Compute scroll offset when clicking on a scrollbar track outside the thumb (jumps thumb center to `click_y`).
pub(crate) fn compute_track_click_scroll(
    click_y: i32,
    track_y: i32,
    track_h: i32,
    thumb_h: i32,
    max_scroll: i32,
) -> i32 {
    if max_scroll <= 0 {
        return 0;
    }
    let travel = (track_h - thumb_h).max(1) as f64;
    let desired_top = (click_y - thumb_h / 2) - track_y;
    let frac = (desired_top as f64 / travel).clamp(0.0, 1.0);
    ((frac * max_scroll as f64).round() as i32).clamp(0, max_scroll)
}

#[derive(Debug, Clone)]
pub(crate) struct ModalLine {
    pub(crate) text: String,
    pub(crate) version: Option<String>,
    pub(crate) is_header: bool,
    pub(crate) is_red: bool,
}

impl ModalLine {
    fn plain(text: impl Into<String>, is_red: bool) -> Self {
        Self {
            text: text.into(),
            version: None,
            is_header: false,
            is_red,
        }
    }

    fn header(text: impl Into<String>, is_red: bool) -> Self {
        Self {
            text: text.into(),
            version: None,
            is_header: true,
            is_red,
        }
    }

    fn pkg(name: impl Into<String>, version: impl Into<String>, is_red: bool) -> Self {
        Self {
            text: name.into(),
            version: Some(version.into()),
            is_header: false,
            is_red,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathPromptKind {
    AppImage,
    DaVinciResolve,
}

#[derive(Debug, Clone)]
pub(crate) enum PendingFollowup {
    None,
    WinBoatDeb {
        item: Box<AppItem>,
        missing_apt: Vec<String>,
    },
    ResolveInstall {
        source_path: PathBuf,
        edition: String,
        version: String,
        missing_apt: Vec<String>,
    },
    RollbackUndoSet {
        set_id: String,
        accept_remove: Vec<String>,
        accept_downgrade: Vec<String>,
    },
    ExtrasFlatpakAndSteps {
        flatpak_ids: Vec<String>,
        local_steps: Vec<(String, Vec<String>, PathBuf)>,
        is_remove: bool,
        /// Run [`PendingFollowup::SteamSetup`] afterwards.
        then_steam: bool,
    },
    /// Steam's packages are in place: fetch the client, GE-Proton, and make it the default.
    SteamSetup,
    /// Stage 1 + GE-Proton finished cleanly: seamlessly launch Steam's Stage 2 client updater.
    LaunchSteamStage2,
    /// Epic Games Store `.deb` finished cleanly: configure GPU rendering and launch seamlessly.
    ConfigureAndLaunchEpic,
    /// Discord `.deb` finished cleanly: select the catalog card without disabling Discord updates.
    ConfigureDiscord,
    /// Replace the user's own default compatibility tool (asked for in a confirmation).
    SetDefaultTool { tool: String },
    /// Confirmed Flatpak removal.
    FlatpakRemove {
        app_id: String,
        scope_flag: &'static str,
        title: String,
    },
    /// Confirmed APT package removal (runs safe APT simulation + polkit helper).
    AptRemove {
        pkg: String,
        title: String,
    },
    /// Confirmed AppImage removal.
    AppImageRemove {
        id: String,
        name: String,
    },
}

/// Resolved removal route for an `AppItem` (testable pure routing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoveRoute {
    Flatpak {
        app_id: String,
        scope_flag: &'static str,
        title: String,
    },
    Apt {
        pkg: String,
        title: String,
    },
    None,
}

/// Resolve whether removing `item` must invoke `flatpak uninstall` or `apt remove`.
pub(crate) fn resolve_remove_route(
    item: &AppItem,
    flatpak_apps: &[dpkg::FlatpakApp],
) -> RemoveRoute {
    if item.via == "geproton" {
        return RemoveRoute::None;
    }
    let fp_id = item.flatpak_id.as_deref();
    let is_flatpak = item.via == "flathub"
        || item.installed_version.as_deref() == Some("Flathub")
        || fp_id.is_some_and(|fid| flatpak_apps.iter().any(|a| a.id == fid));
    if is_flatpak {
        let app_id = fp_id
            .filter(|s| !s.is_empty())
            .unwrap_or(&item.pkg_id)
            .to_string();
        if app_id.is_empty() || !aptplan::valid_flatpak_id(&app_id) {
            return RemoveRoute::None;
        }
        let scope_flag = if flatpak_apps
            .iter()
            .any(|a| a.id == app_id && a.scope == "system")
        {
            "--system"
        } else {
            "--user"
        };
        return RemoveRoute::Flatpak {
            app_id,
            scope_flag,
            title: item.title.clone(),
        };
    }
    if !item.pkg_id.is_empty() {
        return RemoveRoute::Apt {
            pkg: item.pkg_id.clone(),
            title: item.title.clone(),
        };
    }
    RemoveRoute::None
}

/// Expanded plan for installing or removing NFUA Extras (supports `apt:`, `flatpak:`, and steps).
#[derive(Debug, Clone, Default)]
pub(crate) struct ExtrasActionPlan {
    pub(crate) apt_pkgs: Vec<String>,
    pub(crate) flatpak_ids: Vec<String>,
    pub(crate) local_steps: Vec<(String, Vec<String>, PathBuf)>,
}

pub(crate) fn plan_extras_action(
    extras: &[catalog::ExtraItem],
    selected_idx: usize,
    inst: &HashMap<String, InstalledPkg>,
    flatpak_apps: &[dpkg::FlatpakApp],
    is_remove: bool,
) -> ExtrasActionPlan {
    let mut plan = ExtrasActionPlan::default();
    let by_id: HashMap<&str, &catalog::ExtraItem> =
        extras.iter().map(|e| (e.id.as_str(), e)).collect();
    let fp_set: std::collections::HashSet<&str> =
        flatpak_apps.iter().map(|a| a.id.as_str()).collect();

    let mut chosen: Vec<&catalog::ExtraItem> = extras.iter().filter(|e| e.checked).collect();
    if chosen.is_empty() {
        if let Some(sel) = extras.get(selected_idx) {
            chosen.push(sel);
        }
    }

    let push_uniq = |vec: &mut Vec<String>, val: String| {
        if !val.is_empty() && !vec.contains(&val) {
            vec.push(val);
        }
    };

    let visit_comp = |comp: &catalog::ExtraItem, plan: &mut ExtrasActionPlan| {
        for st in &comp.steps {
            match st.kind.as_str() {
                "apt" => {
                    for p in &st.packages {
                        if is_remove {
                            if inst.contains_key(p)
                                && aptplan::critical_packages([p.as_str()]).is_empty()
                            {
                                push_uniq(&mut plan.apt_pkgs, p.clone());
                            }
                        } else if !inst.contains_key(p) {
                            push_uniq(&mut plan.apt_pkgs, p.clone());
                        }
                    }
                }
                "flatpak" => {
                    if let Some(ref fid) = st.flatpak {
                        if aptplan::valid_flatpak_id(fid) {
                            if is_remove {
                                if fp_set.contains(fid.as_str()) {
                                    push_uniq(&mut plan.flatpak_ids, fid.clone());
                                }
                            } else if !fp_set.contains(fid.as_str()) {
                                push_uniq(&mut plan.flatpak_ids, fid.clone());
                            }
                        }
                    }
                }
                "module" | "script" => {
                    let pkg_name = st.package.as_deref().or(st.module.as_deref());
                    if is_remove {
                        if let Some(pk) = pkg_name {
                            if inst.contains_key(pk)
                                && aptplan::critical_packages([pk]).is_empty()
                            {
                                push_uniq(&mut plan.apt_pkgs, pk.to_string());
                                continue;
                            }
                        }
                        if let Some((argv, cwd)) = catalog::extra_step_argv(st, true) {
                            plan.local_steps.push((comp.name.clone(), argv, cwd));
                        }
                    } else if let Some((argv, cwd)) = catalog::extra_step_argv(st, false) {
                        plan.local_steps.push((comp.name.clone(), argv, cwd));
                    } else if let Some(pk) = pkg_name {
                        if !inst.contains_key(pk) {
                            push_uniq(&mut plan.apt_pkgs, pk.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    };

    for ex in chosen {
        if ex.is_bundle {
            for part in &ex.parts {
                if let Some(pkg) = part.strip_prefix("apt:") {
                    if is_remove {
                        if inst.contains_key(pkg)
                            && aptplan::critical_packages([pkg]).is_empty()
                        {
                            push_uniq(&mut plan.apt_pkgs, pkg.to_string());
                        }
                    } else if !inst.contains_key(pkg) {
                        push_uniq(&mut plan.apt_pkgs, pkg.to_string());
                    }
                } else if let Some(fid) = part.strip_prefix("flatpak:") {
                    if aptplan::valid_flatpak_id(fid) {
                        if is_remove {
                            if fp_set.contains(fid) {
                                push_uniq(&mut plan.flatpak_ids, fid.to_string());
                            }
                        } else if !fp_set.contains(fid) {
                            push_uniq(&mut plan.flatpak_ids, fid.to_string());
                        }
                    }
                } else if let Some(comp) = by_id.get(part.as_str()) {
                    visit_comp(comp, &mut plan);
                }
            }
        } else {
            visit_comp(ex, &mut plan);
            // Also honor any explicit `apt:` or `flatpak:` parts attached directly
            for part in &ex.parts {
                if let Some(pkg) = part.strip_prefix("apt:") {
                    if is_remove {
                        if inst.contains_key(pkg)
                            && aptplan::critical_packages([pkg]).is_empty()
                        {
                            push_uniq(&mut plan.apt_pkgs, pkg.to_string());
                        }
                    } else if !inst.contains_key(pkg) {
                        push_uniq(&mut plan.apt_pkgs, pkg.to_string());
                    }
                } else if let Some(fid) = part.strip_prefix("flatpak:") {
                    if aptplan::valid_flatpak_id(fid) {
                        if is_remove {
                            if fp_set.contains(fid) {
                                push_uniq(&mut plan.flatpak_ids, fid.to_string());
                            }
                        } else if !fp_set.contains(fid) {
                            push_uniq(&mut plan.flatpak_ids, fid.to_string());
                        }
                    }
                }
            }
        }
    }
    plan
}

/// The publisher licence text in the confirm dialog.
#[derive(Debug, Clone)]
pub(crate) enum EulaState {
    Loading,
    Ready(licence::EulaDoc),
    /// Could not be read before set-up (why): the user is asked when the package shows it.
    Missing(String),
}

#[derive(Debug, Clone)]
pub(crate) struct EulaView {
    pub(crate) package: String,
    pub(crate) state: EulaState,
    pub(crate) scroll: i32,
    pub(crate) max_scroll: i32,
}

/// A running job's package presents its licence: read it, then accept or decline.
#[derive(Debug)]
pub(crate) struct LicencePrompt {
    pub(crate) job_id: u64,
    pub(crate) doc: licence::EulaDoc,
    pub(crate) ticked: bool,
    pub(crate) scroll: i32,
    pub(crate) max_scroll: i32,
    /// The job's question waits on this; dropping it declines.
    pub(crate) reply: mpsc::Sender<bool>,
}

#[derive(Debug, Clone)]
pub(crate) enum ModalKind {
    Confirm {
        lines: Vec<ModalLine>,
        needs_red_tick: bool,
        red_ticked: bool,
        is_error_only: bool,
        confirm_label: String,
        pending_req: Option<Box<PlanRequest>>,
        app_label: String,
        cleanup_dir: Option<PathBuf>,
        followup: PendingFollowup,
        scroll: i32,
        max_scroll: i32,
        /// A package that asks for its publisher's licence: the text to read before ticking.
        eula: Option<Box<EulaView>>,
    },
    Progress {
        status_line: String,
        /// `None` = animated indeterminate bar; `Some(0.0..=100.0)` = determinate fill.
        progress_pct: Option<f32>,
        started_at: Instant,
        cancellable: bool,
        confirm_cancel: bool,
        cancel_token: Option<String>,
        cancel_flag: Option<Arc<AtomicBool>>,
        finished: bool,
        finished_ok: bool,
        open_app_key: Option<String>,
        show_details: bool,
        log_lines: Vec<String>,
        log_scroll: i32,
        max_log_scroll: i32,
    },
    AutoUpdates {
        cfg: AutoConfig,
        prefs: UserAutoPrefs,
        error: Option<String>,
    },
    Rollback {
        sets: Vec<RollbackSet>,
        apt_history: Vec<AptHistoryEntry>,
        selected: usize,
        scroll: i32,
        max_scroll: i32,
    },
    PathPrompt {
        kind: PathPromptKind,
        text: String,
        cursor: usize,
        sel_anchor: Option<usize>,
        dragging: bool,
        view_start: usize,
        text_rect: RectI,
        click_count: u8,
        last_click_at: Option<Instant>,
        last_click_pos: (i32, i32),
        error: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct ModalState {
    pub(crate) title: String,
    pub(crate) heading: String,
    pub(crate) kind: ModalKind,
}

impl ModalState {
    fn info(title: impl Into<String>, heading: impl Into<String>, lines: Vec<ModalLine>, label: &str) -> Self {
        Self {
            title: title.into(),
            heading: heading.into(),
            kind: ModalKind::Confirm {
                lines,
                needs_red_tick: false,
                red_ticked: true,
                is_error_only: true,
                confirm_label: label.to_string(),
                pending_req: None,
                app_label: String::new(),
                cleanup_dir: None,
                followup: PendingFollowup::None,
                scroll: 0,
                max_scroll: 0,
                eula: None,
            },
        }
    }

    pub(crate) fn progress(
        title: impl Into<String>,
        heading: impl Into<String>,
        status_line: impl Into<String>,
        cancel_token: Option<String>,
    ) -> Self {
        Self::progress_with_flag(title, heading, status_line, cancel_token, None)
    }

    pub(crate) fn progress_with_flag(
        title: impl Into<String>,
        heading: impl Into<String>,
        status_line: impl Into<String>,
        cancel_token: Option<String>,
        cancel_flag: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self {
            title: title.into(),
            heading: heading.into(),
            kind: ModalKind::Progress {
                status_line: status_line.into(),
                progress_pct: None,
                started_at: Instant::now(),
                cancellable: true,
                confirm_cancel: false,
                cancel_token,
                cancel_flag,
                finished: false,
                finished_ok: false,
                open_app_key: None,
                show_details: false,
                log_lines: Vec::new(),
                log_scroll: 0,
                max_log_scroll: 0,
            },
        }
    }
}

pub(crate) enum BgEvent {
    UpdatesLoaded(AptPlan),
    AttachJob { job_id: u64, token: String },
    MirrorEnded {
        job_id: u64,
        inst: HashMap<String, InstalledPkg>,
        catalog: CatalogStore,
        history: Vec<dpkg::HistoryEntry>,
    },
    CancelFailed { job_id: u64, token: String },
    /// The licence text for the confirm dialog was read (or could not be).
    EulaLoaded {
        package: String,
        result: Result<licence::EulaDoc, String>,
    },
    /// A running job's package presents its licence and waits for the user.
    LicencePrompt {
        job_id: u64,
        doc: licence::EulaDoc,
        reply: mpsc::Sender<bool>,
    },
    Progress {
        job_id: u64,
        phase: String,
        pct: Option<f32>,
        status: String,
    },
    LogLine {
        job_id: u64,
        line: String,
    },
    PlanReady {
        job_id: u64,
        req: PlanRequest,
        plan: AptPlan,
        app_label: String,
        source_note: Option<String>,
        verified_summary: Option<String>,
        cleanup_dir: Option<PathBuf>,
    },
    ModalError {
        job_id: u64,
        title: String,
        heading: String,
        message: String,
    },
    /// GE-Proton is installed but not the default yet: ask what to do.
    OfferDefaultTool {
        job_id: u64,
        tool: String,
        outcome: steam::DefaultOutcome,
    },
    JobFinished {
        job_id: u64,
        ok: bool,
        message: String,
        inst: HashMap<String, InstalledPkg>,
        catalog: CatalogStore,
        history: Vec<dpkg::HistoryEntry>,
        refresh_updates: bool,
    },
    FilePicked {
        kind: PathPromptKind,
        path: Option<PathBuf>,
        fallback_prompt: bool,
    },
    AutoSaved {
        ok: bool,
        message: String,
        cfg: AutoConfig,
        prefs: UserAutoPrefs,
    },
}

fn cleanup_temp_dir(dir: Option<&Path>) {
    if let Some(d) = dir {
        let _ = std::fs::remove_dir_all(d);
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        if let Some(ModalState {
            kind: ModalKind::Confirm { cleanup_dir, .. },
            ..
        }) = self.modal.take()
        {
            cleanup_temp_dir(cleanup_dir.as_deref());
        }
    }
}

fn op_action_words(op: &str, app_label: &str) -> (String, String) {
    let suffix = if app_label.is_empty() {
        String::new()
    } else {
        format!(" {app_label}")
    };
    match op {
        "refresh" => ("Checking for updates".to_string(), "Refreshing package lists...".to_string()),
        "install" => (format!("Installing{suffix}"), format!("Installing{suffix}...")),
        "remove" | "purge" => (format!("Removing{suffix}"), format!("Removing{suffix}...")),
        "update" | "update-all" | "full-upgrade" => (
            format!("Updating{}", if app_label.is_empty() { " packages" } else { suffix.as_str() }),
            format!("Updating{}...", if app_label.is_empty() { " packages" } else { suffix.as_str() }),
        ),
        "deb" => (
            if app_label.is_empty() {
                "Installing package file".to_string()
            } else {
                format!("Installing {app_label}")
            },
            format!("Installing{suffix}..."),
        ),
        "autoremove" => (
            "Removing unused packages".to_string(),
            "Removing packages that are no longer needed...".to_string(),
        ),
        _ => (format!("Working{suffix}"), format!("Applying changes{suffix}...")),
    }
}

/// Answer a package's questions with the licence choice from the confirm dialog; the log line says what
/// was answered. Every other question keeps its package default.
/// The text next to the confirm dialog's tick: removals, a publisher licence, or both.
fn tick_label(req: Option<&PlanRequest>, lines: &[ModalLine], eula: Option<&EulaView>) -> &'static str {
    let red_pkgs = lines.iter().any(|l| l.is_red && l.version.is_some());
    match (req.is_some_and(|r| r.licence_accepted), red_pkgs, eula.map(licence_tick_state)) {
        (true, _, Some(licence::TickState::Loading)) => licence::TICK_TEXT_LOADING,
        (true, _, Some(licence::TickState::AskLive)) => licence::TICK_TEXT_ASK_LIVE,
        (true, true, _) => licence::TICK_TEXT_WITH_RED,
        (true, false, _) => licence::TICK_TEXT,
        _ => "I understand: listed packages will be removed or downgraded",
    }
}

fn licence_tick_state(e: &EulaView) -> licence::TickState {
    match e.state {
        EulaState::Loading => licence::TickState::Loading,
        EulaState::Ready(_) => licence::TickState::Read,
        EulaState::Missing(_) => licence::TickState::AskLive,
    }
}

fn answer_question(token: &str, qid: &str, questions: &str, accepted: bool) -> String {
    let (answers, licences) = licence::answers(questions, accepted);
    let sent = deb::answer_helper_question(token, qid, &Value::Object(answers).to_string());
    match (licences.is_empty(), accepted, sent) {
        (_, _, false) => "The package's question could not be answered; its defaults are kept.".to_string(),
        (true, _, true) => "The package asked a question; its default answer is kept.".to_string(),
        (false, true, true) => format!("Publisher licence accepted ({}).", licences.join(", ")),
        (false, false, true) => format!("Publisher licence not accepted ({}).", licences.join(", ")),
    }
}

fn phase_status_text(phase: &str, text: &str) -> String {
    if !text.trim().is_empty() {
        return text.trim().to_string();
    }
    match phase {
        "authorize" => "Waiting for authorization...".to_string(),
        "check" => "Checking what will change...".to_string(),
        "download" => "Downloading packages...".to_string(),
        "install" => "Downloading & installing...".to_string(),
        "done" => "Done!".to_string(),
        other => other.to_string(),
    }
}

/// Mirror a previous window's job. Its final Run reply belongs to the original
/// caller, so refresh installed state without assuming success or replaying any followup.
fn mirror_active_job(tx: &mpsc::Sender<BgEvent>, wake: &WakePipe, job_id: u64) -> bool {
    let Some(mut job) = deb::active_helper_job() else { return false };
    let token = job["token"].as_str().unwrap().to_owned();
    let _ = tx.send(BgEvent::AttachJob { job_id, token: token.clone() });
    loop {
        let phase = job["phase"].as_str().unwrap_or("install").to_owned();
        let status = phase_status_text(&phase, job["status"].as_str().unwrap_or(""));
        let pct = job["percent"].as_f64().map(|p| p as f32);
        if tx.send(BgEvent::Progress { job_id, phase, pct, status }).is_err() {
            return true;
        }
        wake.wake();
        std::thread::sleep(Duration::from_millis(750));
        let Some(next) = deb::active_helper_job().filter(|j| j["token"] == token) else { break };
        job = next;
    }
    let inst = dpkg::installed_packages();
    let _ = tx.send(BgEvent::MirrorEnded {
        job_id,
        catalog: CatalogStore::load(&inst),
        inst,
        history: dpkg::read_history(),
    });
    wake.wake();
    true
}

pub(crate) struct AppState {
    /// A running job asks for a licence (drawn over everything).
    pub(crate) licence_prompt: Option<LicencePrompt>,
    /// Where the confirm dialog's licence reader is (wheel routing).
    eula_rect: RectI,
    pub(crate) page: PageId,
    view_mode: ViewMode,
    extras_view_mode: ViewMode,
    active_cat: String,
    source_filter: SourceFilter,
    pub(crate) search_text: String,
    pub(crate) search_focused: bool,
    pub(crate) search_cursor: usize,
    pub(crate) search_sel_anchor: Option<usize>,
    pub(crate) search_dragging: bool,
    search_view_start: usize,
    search_text_rect: RectI,
    search_click_count: u8,
    search_last_click_at: Option<Instant>,
    search_last_click_pos: (i32, i32),
    pub(crate) search_active: bool,
    pub(crate) search_keys: Vec<String>,
    search_apt_rows: Vec<(String, String, Option<String>)>,
    /// The active search came from Enter / the Search button (curated + archive packages).
    search_full: bool,
    selected_key: Option<String>,
    selected_extra: usize,
    scroll_y: i32,
    max_scroll_y: i32,
    detail_scroll_y: i32,
    detail_max_scroll_y: i32,
    detail_rect: (i32, i32, i32, i32),
    updates_scroll_y: i32,
    updates_max_scroll_y: i32,
    extras_scroll_y: i32,
    extras_max_scroll_y: i32,
    sources_scroll_y: i32,
    sources_max_scroll_y: i32,
    scrollbars: Vec<ScrollbarGeom>,
    scroll_drag: Option<ScrollDragState>,
    hover_scrollbar: Option<(ScrollTarget, bool)>,
    status_note: String,
    /// Apps recently launched whose startup/unpacking indicator is active (prevents panic double-clicks).
    launching_apps: HashMap<String, (Instant, Duration)>,
    inst: HashMap<String, InstalledPkg>,
    catalog: CatalogStore,
    updates_loaded: bool,
    updates_plan: Option<AptPlan>,
    updates_checked_secs: Option<u64>,
    updates_ticked: Vec<bool>,
    appimages: Vec<dpkg::AppImageEntry>,
    selected_appimage: Option<usize>,
    history: Vec<dpkg::HistoryEntry>,
    auto_cfg: AutoConfig,
    auto_prefs: UserAutoPrefs,
    rollback_sets: Vec<RollbackSet>,
    apt_history: Vec<AptHistoryEntry>,
    pending_after_job: Option<PendingFollowup>,
    opened_file: Option<FileInspection>,
    pub(crate) modal: Option<ModalState>,
    pressed_action: Option<HitAction>,
    active_install_key: Option<String>,
    hover_idx: Option<usize>,
    mouse_x: i32,
    mouse_y: i32,
    read_only_banner: bool,
    scan_ms: f64,
    last_open_ms: f64,
    scale: f32,
    settings: serde_json::Map<String, Value>,
    cfg_path: PathBuf,
    bg_tx: mpsc::Sender<BgEvent>,
    bg_rx: mpsc::Receiver<BgEvent>,
    pub(crate) wake: Arc<WakePipe>,
    active_job_id: u64,
    next_job_id: u64,
}

impl AppState {
    pub(crate) fn new(opts: &LaunchOpts, scale: f32) -> Self {
        let t_scan = Instant::now();
        let inst = dpkg::installed_packages();
        let mut catalog = CatalogStore::load(&inst);
        let scan_ms = (t_scan.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
        let appimages = dpkg::read_appimages();
        let history = dpkg::read_history();
        let updates_checked_secs = dpkg::apt_last_checked();
        let auto_cfg = auto_updates::load_config(None);
        let auto_prefs = auto_updates::load_user_prefs();
        let rollback_sets = rollback::load_rollback_sets(None, &inst);
        let apt_history = rollback::load_apt_history(None, 30);

        let active_cat = opts
            .initial_category
            .as_deref()
            .map(catalog::norm_cat)
            .unwrap_or("all")
            .to_string();

        if !opts.initial_select.is_empty() {
            for ex in &mut catalog.extras {
                if opts.initial_select.iter().any(|s| s == &ex.id) {
                    ex.checked = true;
                }
            }
        }

        let mut selected_key = None;
        if opts.install_ge_proton {
            selected_key = Some("ge-proton".to_string());
        } else if let Some(ref eid) = opts.initial_entry {
            selected_key = catalog.resolve_entry(eid);
        } else if let Some(ref pkg) = opts.initial_package {
            selected_key = catalog.resolve_entry(pkg);
        }

        let mut page = opts.page;
        let mut opened_file = None;
        if let Some(ref fpath) = opts.initial_file {
            let insp = deb::inspect_file(fpath);
            page = if insp.kind == "appimage" {
                PageId::AppImage
            } else {
                PageId::Deb
            };
            opened_file = Some(insp);
        }

        let settings = config::read(&opts.cfg_path);
        let default_view = match settings.get("default_view").and_then(Value::as_str) {
            Some("table") => ViewMode::Table,
            _ => ViewMode::Cards,
        };
        // Only show automation read-only banner when explicitly inside an automation session AND not in --standalone clean preview
        let read_only_banner = aptplan::is_automation_session() && !opts.standalone;
        let (bg_tx, bg_rx) = mpsc::channel();
        let wake = Arc::new(WakePipe::new());

        let mut st = Self {
            page,
            view_mode: default_view,
            extras_view_mode: ViewMode::Cards,
            active_cat,
            source_filter: SourceFilter::All,
            search_text: String::new(),
            search_focused: false,
            search_cursor: 0,
            search_sel_anchor: None,
            search_dragging: false,
            search_view_start: 0,
            search_text_rect: RectI { x: 0, y: 0, w: 0, h: 0 },
            search_click_count: 0,
            search_last_click_at: None,
            search_last_click_pos: (0, 0),
            search_active: false,
            search_keys: Vec::new(),
            search_apt_rows: Vec::new(),
            search_full: false,
            selected_key,
            selected_extra: 0,
            scroll_y: 0,
            max_scroll_y: 0,
            detail_scroll_y: 0,
            detail_max_scroll_y: 0,
            detail_rect: (0, 0, 0, 0),
            updates_scroll_y: 0,
            updates_max_scroll_y: 0,
            extras_scroll_y: 0,
            extras_max_scroll_y: 0,
            sources_scroll_y: 0,
            sources_max_scroll_y: 0,
            scrollbars: Vec::new(),
            scroll_drag: None,
            hover_scrollbar: None,
            status_note: String::new(),
            launching_apps: HashMap::new(),
            inst,
            catalog,
            updates_loaded: false,
            updates_plan: None,
            updates_checked_secs,
            updates_ticked: Vec::new(),
            appimages,
            selected_appimage: None,
            history,
            auto_cfg,
            auto_prefs,
            rollback_sets,
            apt_history,
            pending_after_job: None,
            opened_file,
            licence_prompt: None,
            eula_rect: RectI { x: 0, y: 0, w: 0, h: 0 },
            modal: None,
            pressed_action: None,
            active_install_key: None,
            hover_idx: None,
            mouse_x: -1,
            mouse_y: -1,
            read_only_banner,
            scan_ms,
            last_open_ms: 0.0,
            scale,
            settings,
            cfg_path: opts.cfg_path.clone(),
            bg_tx,
            bg_rx,
            wake,
            active_job_id: 0,
            next_job_id: 1,
        };
        if let Some(ref q) = opts.initial_search {
            let keep_selected = st.selected_key.clone();
            st.apply_search_query(q);
            if keep_selected.is_some() {
                st.selected_key = keep_selected;
            }
        } else if let Some(ref eid) = opts.initial_entry {
            if eid.contains(',') {
                st.apply_entry_spec(eid);
            }
        } else if let Some(ref pkg) = opts.initial_package {
            let auto_plan = !st.read_only_banner && opts.shot.is_none();
            st.apply_package_spec(pkg, auto_plan);
        }
        st
    }

    /// Focus or prompt to install a package passed via `--package NAME` (e.g. `openssh-server`).
    /// If the package is not in the curated catalog, runs a full APT archive search so the package
    /// row is immediately visible, and (when interactive and not already installed) opens the
    /// native install-plan confirmation dialog directly.
    pub(crate) fn apply_package_spec(&mut self, pkg: &str, auto_plan: bool) {
        let pkg = pkg.trim();
        if pkg.is_empty() {
            return;
        }
        self.page = PageId::Browse;
        self.active_cat = "all".to_string();
        self.source_filter = SourceFilter::All;
        if let Some(k) = self.catalog.resolve_entry(pkg) {
            self.search_active = false;
            self.selected_key = Some(k.clone());
            self.detail_scroll_y = 0;
            if auto_plan {
                if let Some(it) = self.catalog.get(&k).cloned() {
                    if !it.installed {
                        self.install_catalog_item(it);
                    }
                }
            }
            return;
        }
        self.search_set_text(pkg.to_string());
        self.run_search();
        if let Some(pos) = self.search_apt_rows.iter().position(|(name, _, _)| name == pkg) {
            if pos > 0 {
                let exact = self.search_apt_rows.remove(pos);
                self.search_apt_rows.insert(0, exact);
            }
            let already_installed = self.search_apt_rows[0].2.is_some();
            if auto_plan && !already_installed {
                self.active_install_key = None;
                self.start_apt_change("install", vec![pkg.to_string()], None, Some(pkg.to_string()));
            }
        }
    }

    pub(crate) fn apply_entry_spec(&mut self, spec: &str) {
        self.page = PageId::Browse;
        self.active_cat = "all".to_string();
        let parts: Vec<&str> = spec.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
        if parts.len() > 1 {
            let mut keys = Vec::new();
            for p in &parts {
                if let Some(k) = self.catalog.resolve_entry(p) {
                    if !keys.contains(&k) {
                        keys.push(k);
                    }
                }
            }
            if !keys.is_empty() {
                self.search_clear_text();
                self.search_active = true;
                self.search_full = false;
                self.search_apt_rows.clear();
                self.selected_key = keys.first().cloned();
                self.status_note = format!(
                    "Showing {} selected apps \u{2014} click Install on each.",
                    keys.len()
                );
                self.search_keys = keys;
                self.scroll_y = 0;
                return;
            }
        }
        self.search_active = false;
        self.selected_key = parts.first().and_then(|p| self.catalog.resolve_entry(p));
    }

    #[inline]
    fn is_hovered(&self, x: i32, y: i32, w: i32, h: i32) -> bool {
        self.modal.is_none()
            && self.scroll_drag.is_none()
            && self.mouse_x >= x
            && self.mouse_x < x + w
            && self.mouse_y >= y
            && self.mouse_y < y + h
    }

    pub(crate) fn is_job_running(&self) -> bool {
        matches!(
            self.modal,
            Some(ModalState {
                kind: ModalKind::Progress { finished: false, .. },
                ..
            })
        )
    }

    pub(crate) fn scroll_active_page(&mut self, delta: i32) {
        match self.page {
            PageId::Browse => {
                self.scroll_y = (self.scroll_y + delta).clamp(0, self.max_scroll_y);
            }
            PageId::Updates => {
                self.updates_scroll_y = (self.updates_scroll_y + delta).clamp(0, self.updates_max_scroll_y);
            }
            PageId::Extras => {
                self.extras_scroll_y = (self.extras_scroll_y + delta).clamp(0, self.extras_max_scroll_y);
            }
            PageId::Sources => {
                self.sources_scroll_y = (self.sources_scroll_y + delta).clamp(0, self.sources_max_scroll_y);
            }
            _ => {}
        }
    }

    pub(crate) fn scroll_active_page_to_edge(&mut self, bottom: bool) {
        match self.page {
            PageId::Browse => {
                self.scroll_y = if bottom { self.max_scroll_y } else { 0 };
            }
            PageId::Updates => {
                self.updates_scroll_y = if bottom { self.updates_max_scroll_y } else { 0 };
            }
            PageId::Extras => {
                self.extras_scroll_y = if bottom { self.extras_max_scroll_y } else { 0 };
            }
            PageId::Sources => {
                self.sources_scroll_y = if bottom { self.sources_max_scroll_y } else { 0 };
            }
            _ => {}
        }
    }

    fn dispatch_hit_action(&mut self, act: HitAction) {
        match act {
            HitAction::Sidebar(pid) => {
                self.page = pid;
                self.scroll_y = 0;
                self.scroll_drag = None;
                if pid == PageId::Updates {
                    self.ensure_updates_loaded();
                }
            }
            HitAction::SearchBox => {
                self.search_focused = true;
            }
            HitAction::SearchBtn => {
                self.run_search();
            }
            HitAction::ClearSearch => {
                self.search_clear_text();
                self.search_active = false;
                self.search_keys.clear();
                self.search_apt_rows.clear();
                self.status_note.clear();
                self.scroll_y = 0;
                self.search_focused = true;
            }
            HitAction::AllBtn => {
                self.active_cat = "all".to_string();
                self.source_filter = SourceFilter::All;
                self.search_clear_text();
                self.search_active = false;
                self.search_keys.clear();
                self.search_apt_rows.clear();
                self.status_note.clear();
                self.scroll_y = 0;
            }
            HitAction::ScrollToTop => {
                self.scroll_active_page_to_edge(false);
            }
            HitAction::ViewMode(vm) => {
                self.view_mode = vm;
                self.scroll_y = 0;
            }
            HitAction::SourceFilter(sf) => {
                self.source_filter = sf;
                self.scroll_y = 0;
                self.refresh_search_status();
            }
            HitAction::Category(cid) => {
                self.active_cat = cid.to_string();
                self.search_clear_text();
                self.search_active = false;
                self.search_keys.clear();
                self.search_apt_rows.clear();
                self.status_note.clear();
                self.scroll_y = 0;
                if let Some(ref sel) = self.selected_key {
                    let (secs, _) = self.catalog.sections_for_category(&self.active_cat);
                    if !secs.iter().any(|sc| sc.keys.iter().any(|k| k == sel)) {
                        self.selected_key = None;
                    }
                }
            }
            HitAction::SelectCard(k) => {
                self.selected_key = Some(k);
                self.detail_scroll_y = 0;
            }
            HitAction::InstallAptPkg(pkg) => {
                self.active_install_key = self.catalog.resolve_entry(&pkg);
                self.start_apt_change("install", vec![pkg.clone()], None, Some(pkg));
            }
            HitAction::InstallFlatpakId { id, title } => {
                if !(self.catalog.flatpak_on && self.catalog.flathub_on) {
                    self.page = PageId::Sources;
                    return;
                }
                if !aptplan::valid_flatpak_id(&id) {
                    self.status_note = format!("Invalid Flatpak application ID: {id}");
                    return;
                }
                self.active_install_key = self.catalog.resolve_entry(&id);
                self.start_flatpak_job(
                    &format!("Installing {title}"),
                    &format!("Installing {title} from Flathub..."),
                    vec![
                        "install".into(),
                        "--user".into(),
                        "-y".into(),
                        "--".into(),
                        "flathub".into(),
                        id,
                    ],
                );
            }
            HitAction::OpenUrl(url) => {
                self.open_url(&url);
            }
            HitAction::SearchQuery(q) => {
                self.apply_search_query(&q);
            }
            HitAction::ActionCard(k) => {
                self.selected_key = Some(k.clone());
                if let Some(it) = self.catalog.get(&k).cloned() {
                    if it.installed {
                        self.handle_detail_remove_click(&k);
                    } else {
                        self.install_catalog_item(it);
                    }
                }
            }
            HitAction::CloseDetails => {
                self.selected_key = None;
            }
            HitAction::DetailInstall(k) => {
                if let Some(it) = self.catalog.get(&k).cloned() {
                    self.install_catalog_item(it);
                }
            }
            HitAction::DetailRemove(k) => {
                self.handle_detail_remove_click(&k);
            }
            HitAction::DetailOpen(k) => {
                if let Some(it) = self.catalog.get(&k).cloned() {
                    self.launch_app(&it);
                }
            }
            HitAction::DetailSetupFlatpak => {
                self.page = PageId::Sources;
            }
            HitAction::DetailResolveUrl => {
                self.open_url(RESOLVE_DOWNLOAD_URL);
            }
            HitAction::UpdatesPatchNotes => {
                self.open_url(PATCH_NOTES_URL);
            }
            HitAction::UpdatesCheck => {
                self.active_install_key = None;
                self.start_apt_change("refresh", Vec::new(), None, None);
            }
            HitAction::UpdatesAll => {
                self.active_install_key = None;
                self.start_apt_change("update-all", Vec::new(), None, None);
            }
            HitAction::UpdatesSelected => {
                self.active_install_key = None;
                let pkgs: Vec<String> = self
                    .updates_plan
                    .as_ref()
                    .map(|p| {
                        p.upgrade
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| self.updates_ticked.get(*i).copied().unwrap_or(false))
                            .map(|(_, u)| u.name.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                if !pkgs.is_empty() {
                    self.start_apt_change("update", pkgs, None, None);
                }
            }
            HitAction::UpdatesTogglePkg(idx) => {
                if let Some(b) = self.updates_ticked.get_mut(idx) {
                    *b = !*b;
                }
            }
            HitAction::UpdatesGeProton => {
                self.active_install_key = None;
                self.start_geproton_install();
            }
            HitAction::UpdatesAuto => {
                self.handle_updates_auto_click();
            }
            HitAction::UpdatesClean => {
                self.active_install_key = None;
                self.handle_updates_clean_click();
            }
            HitAction::UpdatesRollback => {
                self.open_rollback_modal();
            }
            HitAction::ExtrasViewMode(vm) => {
                self.extras_view_mode = vm;
            }
            HitAction::ExtrasSelect(idx) => {
                self.selected_extra = idx;
            }
            HitAction::ExtrasToggle(idx) => {
                if let Some(ex) = self.catalog.extras.get_mut(idx) {
                    ex.checked = !ex.checked;
                }
                self.selected_extra = idx;
            }
            HitAction::ExtrasInstall => {
                self.active_install_key = None;
                self.handle_extras_install();
            }
            HitAction::ExtrasRemove => {
                self.active_install_key = None;
                self.handle_extras_remove();
            }
            HitAction::SourcesTurnOnFlatpak => {
                self.active_install_key = None;
                self.start_apt_change("install", vec!["flatpak".to_string()], None, Some("Flatpak".to_string()));
            }
            HitAction::SourcesAddFlathub => {
                self.active_install_key = None;
                self.start_flatpak_job(
                    "Adding Flathub",
                    "Adding Flathub repository for your account...",
                    vec![
                        "remote-add".into(),
                        "--user".into(),
                        "--if-not-exists".into(),
                        "--".into(),
                        "flathub".into(),
                        "https://dl.flathub.org/repo/flathub.flatpakrepo".into(),
                    ],
                );
            }
            HitAction::SourcesAddAppImage => {
                self.open_file_picker(
                    PathPromptKind::AppImage,
                    "Add an AppImage",
                    "AppImage files (*.AppImage) | *.AppImage *.appimage",
                );
            }
            HitAction::SourcesSelectAppImage(idx) => {
                self.selected_appimage = Some(idx);
            }
            HitAction::SourcesRemoveAppImage => {
                self.handle_appimage_remove();
            }
            HitAction::DebInstall => {
                self.handle_deb_install_click();
            }
            HitAction::ModalRedTick => {
                if let Some(ModalState {
                    kind: ModalKind::Confirm { red_ticked, eula, .. },
                    ..
                }) = &mut self.modal
                {
                    // The licence cannot be accepted before its text is there to read.
                    if !eula.as_ref().is_some_and(|e| matches!(e.state, EulaState::Loading)) {
                        *red_ticked = !*red_ticked;
                    }
                }
            }
            HitAction::LicenceTick => {
                if let Some(p) = self.licence_prompt.as_mut() {
                    p.ticked = !p.ticked;
                }
            }
            HitAction::LicenceAccept => self.answer_licence_prompt(true),
            HitAction::LicenceDecline => self.answer_licence_prompt(false),
            HitAction::ModalToggleDetails => {
                if let Some(ModalState {
                    kind:
                        ModalKind::Progress {
                            show_details,
                            confirm_cancel,
                            ..
                        },
                    ..
                }) = &mut self.modal
                {
                    *show_details = !*show_details;
                    *confirm_cancel = false;
                }
            }
            HitAction::ModalConfirm => {
                self.scroll_drag = None;
                self.execute_confirmed_modal();
            }
            HitAction::ModalCancel => {
                self.scroll_drag = None;
                self.cancel_or_close_modal();
            }
            HitAction::ModalOpenApp(key) => {
                self.modal = None;
                if let Some(it) = self.catalog.get(&key).cloned() {
                    self.launch_app(&it);
                }
            }
            HitAction::ModalAutoToggleEnabled => {
                if let Some(ModalState {
                    kind: ModalKind::AutoUpdates { cfg, error, .. },
                    ..
                }) = &mut self.modal
                {
                    cfg.enabled = !cfg.enabled;
                    *error = None;
                }
            }
            HitAction::ModalAutoCycleSchedule => {
                if let Some(ModalState {
                    kind: ModalKind::AutoUpdates { cfg, error, .. },
                    ..
                }) = &mut self.modal
                {
                    cfg.schedule = if cfg.schedule == "weekly" {
                        "daily".to_string()
                    } else {
                        "weekly".to_string()
                    };
                    *error = None;
                }
            }
            HitAction::ModalAutoCycleDay => {
                if let Some(ModalState {
                    kind: ModalKind::AutoUpdates { cfg, error, .. },
                    ..
                }) = &mut self.modal
                {
                    cfg.day = (cfg.day + 1) % 7;
                    *error = None;
                }
            }
            HitAction::ModalAutoTimeDelta(delta) => {
                if let Some(ModalState {
                    kind: ModalKind::AutoUpdates { cfg, error, .. },
                    ..
                }) = &mut self.modal
                {
                    cfg.time = auto_updates::step_time_minutes(&cfg.time, delta);
                    *error = None;
                }
            }
            HitAction::ModalAutoCycleWhat => {
                if let Some(ModalState {
                    kind: ModalKind::AutoUpdates { cfg, error, .. },
                    ..
                }) = &mut self.modal
                {
                    cfg.what = if cfg.what == "all" {
                        "security".to_string()
                    } else {
                        "all".to_string()
                    };
                    *error = None;
                }
            }
            HitAction::ModalAutoCycleMode => {
                if let Some(ModalState {
                    kind: ModalKind::AutoUpdates { cfg, error, .. },
                    ..
                }) = &mut self.modal
                {
                    cfg.mode = if cfg.mode == "install" {
                        "notify".to_string()
                    } else {
                        "install".to_string()
                    };
                    *error = None;
                }
            }
            HitAction::ModalAutoToggleFlatpak => {
                if let Some(ModalState {
                    kind: ModalKind::AutoUpdates { prefs, error, .. },
                    ..
                }) = &mut self.modal
                {
                    prefs.flatpak_auto = !prefs.flatpak_auto;
                    *error = None;
                }
            }
            HitAction::ModalAutoToggleMaker => {
                if let Some(ModalState {
                    kind: ModalKind::AutoUpdates { prefs, error, .. },
                    ..
                }) = &mut self.modal
                {
                    prefs.maker_updates = !prefs.maker_updates;
                    *error = None;
                }
            }
            HitAction::ModalAutoSave => {
                self.save_auto_updates_modal();
            }
            HitAction::ModalRollbackSelect(idx) => {
                if let Some(ModalState {
                    kind: ModalKind::Rollback { selected, .. },
                    ..
                }) = &mut self.modal
                {
                    *selected = idx;
                }
            }
            HitAction::ModalRollbackExecute => {
                self.execute_rollback_selected();
            }
            HitAction::ModalPathInput => {}
            HitAction::ModalPathSubmit => {
                self.submit_path_prompt();
            }
        }
    }

    #[inline]
    fn scrollbar_visual_state(&self, target: ScrollTarget) -> (bool, bool) {
        let hovered = self.hover_scrollbar.is_some_and(|(t, _)| t == target);
        let dragging = self.scroll_drag.is_some_and(|d| d.target == target);
        (hovered, dragging)
    }

    fn get_scroll(&self, target: ScrollTarget) -> i32 {
        match target {
            ScrollTarget::Browse => self.scroll_y,
            ScrollTarget::Detail => self.detail_scroll_y,
            ScrollTarget::Updates => self.updates_scroll_y,
            ScrollTarget::Extras => self.extras_scroll_y,
            ScrollTarget::Sources => self.sources_scroll_y,
            ScrollTarget::ModalConfirm => match &self.modal {
                Some(ModalState {
                    kind: ModalKind::Confirm { scroll, .. },
                    ..
                }) => *scroll,
                _ => 0,
            },
            ScrollTarget::ModalProgressLog => match &self.modal {
                Some(ModalState {
                    kind: ModalKind::Progress { log_scroll, .. },
                    ..
                }) => *log_scroll,
                _ => 0,
            },
            ScrollTarget::ModalRollback => match &self.modal {
                Some(ModalState {
                    kind: ModalKind::Rollback { scroll, .. },
                    ..
                }) => *scroll,
                _ => 0,
            },
            ScrollTarget::ModalEula => match &self.modal {
                Some(ModalState {
                    kind: ModalKind::Confirm { eula: Some(e), .. },
                    ..
                }) => e.scroll,
                _ => 0,
            },
            ScrollTarget::LicencePrompt => self.licence_prompt.as_ref().map_or(0, |p| p.scroll),
        }
    }

    fn set_scroll(&mut self, target: ScrollTarget, val: i32) {
        match target {
            ScrollTarget::Browse => self.scroll_y = val.clamp(0, self.max_scroll_y),
            ScrollTarget::Detail => self.detail_scroll_y = val.clamp(0, self.detail_max_scroll_y),
            ScrollTarget::Updates => self.updates_scroll_y = val.clamp(0, self.updates_max_scroll_y),
            ScrollTarget::Extras => self.extras_scroll_y = val.clamp(0, self.extras_max_scroll_y),
            ScrollTarget::Sources => self.sources_scroll_y = val.clamp(0, self.sources_max_scroll_y),
            ScrollTarget::ModalConfirm => {
                if let Some(ModalState {
                    kind: ModalKind::Confirm { scroll, max_scroll, .. },
                    ..
                }) = &mut self.modal
                {
                    *scroll = val.clamp(0, *max_scroll);
                }
            }
            ScrollTarget::ModalProgressLog => {
                if let Some(ModalState {
                    kind:
                        ModalKind::Progress {
                            log_scroll,
                            max_log_scroll,
                            ..
                        },
                    ..
                }) = &mut self.modal
                {
                    *log_scroll = val.clamp(0, *max_log_scroll);
                }
            }
            ScrollTarget::ModalRollback => {
                if let Some(ModalState {
                    kind: ModalKind::Rollback { scroll, max_scroll, .. },
                    ..
                }) = &mut self.modal
                {
                    *scroll = val.clamp(0, *max_scroll);
                }
            }
            ScrollTarget::ModalEula => {
                if let Some(ModalState {
                    kind: ModalKind::Confirm { eula: Some(e), .. },
                    ..
                }) = &mut self.modal
                {
                    e.scroll = val.clamp(0, e.max_scroll);
                }
            }
            ScrollTarget::LicencePrompt => {
                if let Some(p) = self.licence_prompt.as_mut() {
                    p.scroll = val.clamp(0, p.max_scroll);
                }
            }
        }
    }

    /// The user's choice on the live licence prompt (`None` = closed: declined).
    pub(crate) fn answer_licence_prompt(&mut self, accept: bool) {
        if let Some(p) = self.licence_prompt.take() {
            let _ = p.reply.send(accept && p.ticked);
        }
    }

    fn alloc_job_id(&mut self) -> u64 {
        let id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1).max(1);
        self.active_job_id = id;
        id
    }

    pub(crate) fn is_progress_animating(&self) -> bool {
        !self.launching_apps.is_empty()
            || matches!(
                self.modal,
                Some(ModalState {
                    kind: ModalKind::Progress { finished: false, .. },
                    ..
                })
            )
    }

    pub(crate) fn is_launching(&self, key: &str) -> bool {
        self.launching_apps
            .get(key)
            .is_some_and(|(started, dur)| started.elapsed() < *dur)
    }

    pub(crate) fn prune_launching(&mut self) -> bool {
        let before = self.launching_apps.len();
        self.launching_apps
            .retain(|_, (started, dur)| started.elapsed() < *dur);
        self.launching_apps.len() != before
    }

    pub(crate) fn launch_button_label(&self, item: &AppItem) -> Option<String> {
        let (started, dur) = self.launching_apps.get(&item.key)?;
        if started.elapsed() >= *dur {
            return None;
        }
        if item.pkg_id == steam::PACKAGES[0] {
            Some("Unpacking Steam".to_string())
        } else if item.pkg_id == "epic-games-launcher" {
            Some("Starting Epic".to_string())
        } else {
            Some("Starting".to_string())
        }
    }

    pub(crate) fn card_launch_label(&self, item: &AppItem) -> Option<String> {
        let (started, dur) = self.launching_apps.get(&item.key)?;
        if started.elapsed() >= *dur {
            return None;
        }
        if item.pkg_id == steam::PACKAGES[0] {
            Some("Unpacking".to_string())
        } else {
            Some("Starting".to_string())
        }
    }

    fn launch_hold_duration(pkg_id: &str) -> Duration {
        if pkg_id == steam::PACKAGES[0] {
            Duration::from_secs(30)
        } else if pkg_id == "epic-games-launcher" {
            Duration::from_secs(12)
        } else {
            Duration::from_secs(4)
        }
    }

    /// Clear the search box text and reset cursor, selection, and horizontal scroll cleanly.
    pub(crate) fn search_clear_text(&mut self) {
        self.search_text.clear();
        self.search_cursor = 0;
        self.search_sel_anchor = None;
        self.search_dragging = false;
        self.search_view_start = 0;
    }

    /// Replace the search box text and place the caret at the end with no selection.
    pub(crate) fn search_set_text(&mut self, value: String) {
        self.search_text = value;
        self.search_cursor = char_len(&self.search_text);
        self.search_sel_anchor = None;
        self.search_dragging = false;
        self.search_view_start = 0;
    }

    /// Active `(start_char, end_char)` selection range in the search box, or `None` when collapsed.
    pub(crate) fn search_selection(&self) -> Option<(usize, usize)> {
        let len = char_len(&self.search_text);
        let cur = self.search_cursor.min(len);
        let anc = self.search_sel_anchor?.min(len);
        if anc == cur {
            None
        } else {
            Some((anc.min(cur), anc.max(cur)))
        }
    }

    /// Selected substring in the search box, if a non-empty selection is active.
    pub(crate) fn search_selected_text(&self) -> Option<String> {
        let (s, e) = self.search_selection()?;
        let sb = char_to_byte_idx(&self.search_text, s);
        let eb = char_to_byte_idx(&self.search_text, e);
        Some(self.search_text[sb..eb].to_string())
    }

    /// Select all text in the search box.
    pub(crate) fn search_select_all(&mut self) {
        let len = char_len(&self.search_text);
        self.search_cursor = len;
        self.search_sel_anchor = if len > 0 { Some(0) } else { None };
    }

    /// Delete the active search selection if any; returns `true` if text changed.
    pub(crate) fn search_delete_selection(&mut self) -> bool {
        let Some((s, e)) = self.search_selection() else {
            self.search_sel_anchor = None;
            return false;
        };
        let sb = char_to_byte_idx(&self.search_text, s);
        let eb = char_to_byte_idx(&self.search_text, e);
        self.search_text.replace_range(sb..eb, "");
        self.search_cursor = s;
        self.search_sel_anchor = None;
        true
    }

    /// Insert a single-line string at the search caret, replacing any active selection.
    pub(crate) fn search_insert_str(&mut self, raw: &str) {
        let clean: String = raw
            .chars()
            .map(|c| if c == '\r' || c == '\n' || c == '\t' { ' ' } else { c })
            .filter(|c| !c.is_control())
            .collect();
        if clean.is_empty() {
            return;
        }
        self.search_delete_selection();
        let len = char_len(&self.search_text);
        self.search_cursor = self.search_cursor.min(len);
        let bi = char_to_byte_idx(&self.search_text, self.search_cursor);
        self.search_text.insert_str(bi, &clean);
        self.search_cursor += char_len(&clean);
        self.search_sel_anchor = None;
    }

    /// Insert one typed character at the search caret, replacing any active selection.
    pub(crate) fn search_insert_char(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        self.search_insert_str(ch.encode_utf8(&mut buf));
    }

    /// Delete the active selection or the character immediately before the caret.
    pub(crate) fn search_backspace(&mut self) -> bool {
        if self.search_delete_selection() {
            return true;
        }
        let len = char_len(&self.search_text);
        let cur = self.search_cursor.min(len);
        if cur == 0 {
            return false;
        }
        let prev = cur - 1;
        let sb = char_to_byte_idx(&self.search_text, prev);
        let eb = char_to_byte_idx(&self.search_text, cur);
        self.search_text.replace_range(sb..eb, "");
        self.search_cursor = prev;
        self.search_sel_anchor = None;
        true
    }

    /// Delete the active selection or the character immediately after the caret.
    pub(crate) fn search_delete_forward(&mut self) -> bool {
        if self.search_delete_selection() {
            return true;
        }
        let len = char_len(&self.search_text);
        let cur = self.search_cursor.min(len);
        if cur >= len {
            return false;
        }
        let next = cur + 1;
        let sb = char_to_byte_idx(&self.search_text, cur);
        let eb = char_to_byte_idx(&self.search_text, next);
        self.search_text.replace_range(sb..eb, "");
        self.search_sel_anchor = None;
        true
    }

    /// Move the search caret to `target` char index, optionally extending the active selection.
    pub(crate) fn search_move_cursor(&mut self, target: usize, extend_sel: bool) {
        let len = char_len(&self.search_text);
        let cur = self.search_cursor.min(len);
        let dst = target.min(len);
        if extend_sel {
            if self.search_sel_anchor.is_none() {
                self.search_sel_anchor = Some(cur);
            }
            self.search_cursor = dst;
            if self.search_sel_anchor == Some(self.search_cursor) {
                self.search_sel_anchor = None;
            }
        } else {
            self.search_cursor = dst;
            self.search_sel_anchor = None;
        }
    }

    /// Move the search caret left (collapsing selection to its start when `extend_sel == false`).
    pub(crate) fn search_move_left(&mut self, extend_sel: bool) {
        if !extend_sel {
            if let Some((s, _)) = self.search_selection() {
                self.search_cursor = s;
                self.search_sel_anchor = None;
                return;
            }
        }
        let cur = self.search_cursor.min(char_len(&self.search_text));
        self.search_move_cursor(cur.saturating_sub(1), extend_sel);
    }

    /// Move the search caret right (collapsing selection to its end when `extend_sel == false`).
    pub(crate) fn search_move_right(&mut self, extend_sel: bool) {
        if !extend_sel {
            if let Some((_, e)) = self.search_selection() {
                self.search_cursor = e;
                self.search_sel_anchor = None;
                return;
            }
        }
        let len = char_len(&self.search_text);
        let cur = self.search_cursor.min(len);
        self.search_move_cursor((cur + 1).min(len), extend_sel);
    }

    /// Move the search caret by one word left (`dir < 0`) or right (`dir > 0`).
    pub(crate) fn search_move_word(&mut self, dir: i32, extend_sel: bool) {
        let len = char_len(&self.search_text);
        let cur = self.search_cursor.min(len);
        let dst = if dir < 0 {
            prev_word_boundary(&self.search_text, cur)
        } else {
            next_word_boundary(&self.search_text, cur)
        };
        self.search_move_cursor(dst, extend_sel);
    }

    /// Delete active selection or the word before the search caret (`Ctrl+Backspace`).
    pub(crate) fn search_backspace_word(&mut self) -> bool {
        if self.search_delete_selection() {
            return true;
        }
        let cur = self.search_cursor.min(char_len(&self.search_text));
        let start = prev_word_boundary(&self.search_text, cur);
        if start >= cur {
            return false;
        }
        let sb = char_to_byte_idx(&self.search_text, start);
        let eb = char_to_byte_idx(&self.search_text, cur);
        self.search_text.replace_range(sb..eb, "");
        self.search_cursor = start;
        self.search_sel_anchor = None;
        true
    }

    /// Delete active selection or the word after the search caret (`Ctrl+Delete`).
    pub(crate) fn search_delete_word(&mut self) -> bool {
        if self.search_delete_selection() {
            return true;
        }
        let cur = self.search_cursor.min(char_len(&self.search_text));
        let end = next_word_boundary(&self.search_text, cur);
        if end <= cur {
            return false;
        }
        let sb = char_to_byte_idx(&self.search_text, cur);
        let eb = char_to_byte_idx(&self.search_text, end);
        self.search_text.replace_range(sb..eb, "");
        self.search_sel_anchor = None;
        true
    }

    // ---- ModalKind::PathPrompt full mouse + keyboard editing ----

    pub(crate) fn path_prompt_selection(&self) -> Option<(usize, usize)> {
        let Some(ModalState {
            kind: ModalKind::PathPrompt { text, cursor, sel_anchor, .. },
            ..
        }) = &self.modal
        else {
            return None;
        };
        let len = char_len(text);
        let cur = (*cursor).min(len);
        let anc = (*sel_anchor)?.min(len);
        if anc == cur {
            None
        } else {
            Some((anc.min(cur), anc.max(cur)))
        }
    }

    pub(crate) fn path_prompt_selected_text(&self) -> Option<String> {
        let (s, e) = self.path_prompt_selection()?;
        let Some(ModalState {
            kind: ModalKind::PathPrompt { text, .. },
            ..
        }) = &self.modal
        else {
            return None;
        };
        let sb = char_to_byte_idx(text, s);
        let eb = char_to_byte_idx(text, e);
        Some(text[sb..eb].to_string())
    }

    pub(crate) fn path_prompt_text(&self) -> Option<String> {
        let Some(ModalState {
            kind: ModalKind::PathPrompt { text, .. },
            ..
        }) = &self.modal
        else {
            return None;
        };
        Some(text.clone())
    }

    pub(crate) fn path_prompt_select_all(&mut self) {
        if let Some(ModalState {
            kind: ModalKind::PathPrompt { text, cursor, sel_anchor, .. },
            ..
        }) = &mut self.modal
        {
            let len = char_len(text);
            *cursor = len;
            *sel_anchor = if len > 0 { Some(0) } else { None };
        }
    }

    pub(crate) fn path_prompt_delete_selection(&mut self) -> bool {
        let sel = self.path_prompt_selection();
        let Some(ModalState {
            kind: ModalKind::PathPrompt { text, cursor, sel_anchor, error, .. },
            ..
        }) = &mut self.modal
        else {
            return false;
        };
        let Some((s, e)) = sel else {
            *sel_anchor = None;
            return false;
        };
        let sb = char_to_byte_idx(text, s);
        let eb = char_to_byte_idx(text, e);
        text.replace_range(sb..eb, "");
        *cursor = s;
        *sel_anchor = None;
        *error = None;
        true
    }

    pub(crate) fn path_prompt_insert_str(&mut self, raw: &str) {
        let clean: String = raw
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        if clean.is_empty() {
            return;
        }
        self.path_prompt_delete_selection();
        if let Some(ModalState {
            kind: ModalKind::PathPrompt { text, cursor, sel_anchor, error, .. },
            ..
        }) = &mut self.modal
        {
            let len = char_len(text);
            *cursor = (*cursor).min(len);
            let bi = char_to_byte_idx(text, *cursor);
            text.insert_str(bi, &clean);
            *cursor += char_len(&clean);
            *sel_anchor = None;
            *error = None;
        }
    }

    pub(crate) fn path_prompt_insert_char(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        self.path_prompt_insert_str(ch.encode_utf8(&mut buf));
    }

    pub(crate) fn path_prompt_backspace(&mut self) -> bool {
        if self.path_prompt_delete_selection() {
            return true;
        }
        let Some(ModalState {
            kind: ModalKind::PathPrompt { text, cursor, sel_anchor, error, .. },
            ..
        }) = &mut self.modal
        else {
            return false;
        };
        let len = char_len(text);
        let cur = (*cursor).min(len);
        if cur == 0 {
            return false;
        }
        let prev = cur - 1;
        let sb = char_to_byte_idx(text, prev);
        let eb = char_to_byte_idx(text, cur);
        text.replace_range(sb..eb, "");
        *cursor = prev;
        *sel_anchor = None;
        *error = None;
        true
    }

    pub(crate) fn path_prompt_backspace_word(&mut self) -> bool {
        if self.path_prompt_delete_selection() {
            return true;
        }
        let Some(ModalState {
            kind: ModalKind::PathPrompt { text, cursor, sel_anchor, error, .. },
            ..
        }) = &mut self.modal
        else {
            return false;
        };
        let cur = (*cursor).min(char_len(text));
        let start = prev_word_boundary(text, cur);
        if start >= cur {
            return false;
        }
        let sb = char_to_byte_idx(text, start);
        let eb = char_to_byte_idx(text, cur);
        text.replace_range(sb..eb, "");
        *cursor = start;
        *sel_anchor = None;
        *error = None;
        true
    }

    pub(crate) fn path_prompt_delete_forward(&mut self) -> bool {
        if self.path_prompt_delete_selection() {
            return true;
        }
        let Some(ModalState {
            kind: ModalKind::PathPrompt { text, cursor, sel_anchor, error, .. },
            ..
        }) = &mut self.modal
        else {
            return false;
        };
        let len = char_len(text);
        let cur = (*cursor).min(len);
        if cur >= len {
            return false;
        }
        let sb = char_to_byte_idx(text, cur);
        let eb = char_to_byte_idx(text, cur + 1);
        text.replace_range(sb..eb, "");
        *sel_anchor = None;
        *error = None;
        true
    }

    pub(crate) fn path_prompt_delete_word(&mut self) -> bool {
        if self.path_prompt_delete_selection() {
            return true;
        }
        let Some(ModalState {
            kind: ModalKind::PathPrompt { text, cursor, sel_anchor, error, .. },
            ..
        }) = &mut self.modal
        else {
            return false;
        };
        let cur = (*cursor).min(char_len(text));
        let end = next_word_boundary(text, cur);
        if end <= cur {
            return false;
        }
        let sb = char_to_byte_idx(text, cur);
        let eb = char_to_byte_idx(text, end);
        text.replace_range(sb..eb, "");
        *sel_anchor = None;
        *error = None;
        true
    }

    pub(crate) fn path_prompt_move_cursor(&mut self, target: usize, extend_sel: bool) {
        if let Some(ModalState {
            kind: ModalKind::PathPrompt { text, cursor, sel_anchor, .. },
            ..
        }) = &mut self.modal
        {
            let len = char_len(text);
            let cur = (*cursor).min(len);
            let dst = target.min(len);
            if extend_sel {
                if sel_anchor.is_none() {
                    *sel_anchor = Some(cur);
                }
                *cursor = dst;
                if *sel_anchor == Some(*cursor) {
                    *sel_anchor = None;
                }
            } else {
                *cursor = dst;
                *sel_anchor = None;
            }
        }
    }

    pub(crate) fn path_prompt_move_left(&mut self, extend_sel: bool) {
        if !extend_sel {
            if let Some((s, _)) = self.path_prompt_selection() {
                self.path_prompt_move_cursor(s, false);
                return;
            }
        }
        let cur = match &self.modal {
            Some(ModalState { kind: ModalKind::PathPrompt { text, cursor, .. }, .. }) => {
                (*cursor).min(char_len(text))
            }
            _ => return,
        };
        self.path_prompt_move_cursor(cur.saturating_sub(1), extend_sel);
    }

    pub(crate) fn path_prompt_move_right(&mut self, extend_sel: bool) {
        if !extend_sel {
            if let Some((_, e)) = self.path_prompt_selection() {
                self.path_prompt_move_cursor(e, false);
                return;
            }
        }
        let (len, cur) = match &self.modal {
            Some(ModalState { kind: ModalKind::PathPrompt { text, cursor, .. }, .. }) => {
                let l = char_len(text);
                (l, (*cursor).min(l))
            }
            _ => return,
        };
        self.path_prompt_move_cursor((cur + 1).min(len), extend_sel);
    }

    pub(crate) fn path_prompt_move_word(&mut self, dir: i32, extend_sel: bool) {
        let dst = match &self.modal {
            Some(ModalState { kind: ModalKind::PathPrompt { text, cursor, .. }, .. }) => {
                let cur = (*cursor).min(char_len(text));
                if dir < 0 {
                    prev_word_boundary(text, cur)
                } else {
                    next_word_boundary(text, cur)
                }
            }
            _ => return,
        };
        self.path_prompt_move_cursor(dst, extend_sel);
    }

    pub(crate) fn path_prompt_mouse_press(
        &mut self,
        ci: usize,
        px: i32,
        py: i32,
        shift: bool,
        now: Instant,
        max_click_dist: i32,
    ) {
        let Some(ModalState {
            kind: ModalKind::PathPrompt {
                text,
                cursor,
                sel_anchor,
                dragging,
                click_count,
                last_click_at,
                last_click_pos,
                ..
            },
            ..
        }) = &mut self.modal
        else {
            return;
        };
        let len = char_len(text);
        let ci = ci.min(len);
        let is_multi = last_click_at.is_some_and(|t| {
            now.saturating_duration_since(t) <= Duration::from_millis(450)
                && (px - last_click_pos.0).abs() <= max_click_dist
                && (py - last_click_pos.1).abs() <= max_click_dist
        });
        *click_count = if is_multi {
            if *click_count >= 3 { 1 } else { *click_count + 1 }
        } else {
            1
        };
        *last_click_at = Some(now);
        *last_click_pos = (px, py);

        match *click_count {
            1 if shift => {
                let cur = (*cursor).min(len);
                if sel_anchor.is_none() {
                    *sel_anchor = Some(cur);
                }
                *cursor = ci;
                if *sel_anchor == Some(*cursor) {
                    *sel_anchor = None;
                }
                *dragging = true;
            }
            1 => {
                *cursor = ci;
                *sel_anchor = Some(ci);
                *dragging = true;
            }
            2 => {
                let (ws, we) = word_bounds_at(text, ci);
                *sel_anchor = if ws != we { Some(ws) } else { None };
                *cursor = we;
                *dragging = false;
            }
            _ => {
                *cursor = len;
                *sel_anchor = if len > 0 { Some(0) } else { None };
                *dragging = false;
            }
        }
    }

    pub(crate) fn path_prompt_is_dragging(&self) -> bool {
        matches!(
            self.modal,
            Some(ModalState { kind: ModalKind::PathPrompt { dragging: true, .. }, .. })
        )
    }

    pub(crate) fn path_prompt_hit_params(&self) -> Option<(String, usize, RectI)> {
        match &self.modal {
            Some(ModalState {
                kind: ModalKind::PathPrompt { text, view_start, text_rect, .. },
                ..
            }) => Some((text.clone(), *view_start, *text_rect)),
            _ => None,
        }
    }

    pub(crate) fn path_prompt_drag_to(&mut self, ci: usize) -> bool {
        if let Some(ModalState {
            kind: ModalKind::PathPrompt { text, cursor, .. },
            ..
        }) = &mut self.modal
        {
            let ci = ci.min(char_len(text));
            if ci != *cursor {
                *cursor = ci;
                return true;
            }
        }
        false
    }

    pub(crate) fn path_prompt_end_drag(&mut self) -> bool {
        if let Some(ModalState {
            kind: ModalKind::PathPrompt { cursor, sel_anchor, dragging, .. },
            ..
        }) = &mut self.modal
        {
            if *dragging {
                *dragging = false;
                if *sel_anchor == Some(*cursor) {
                    *sel_anchor = None;
                }
                return true;
            }
        }
        false
    }

    /// Handle a left-button press inside the search box with single/double/triple-click selection.
    pub(crate) fn search_mouse_press(
        &mut self,
        ci: usize,
        px: i32,
        py: i32,
        shift: bool,
        now: Instant,
        max_click_dist: i32,
    ) {
        let len = char_len(&self.search_text);
        let ci = ci.min(len);
        let is_multi = self.search_last_click_at.is_some_and(|t| {
            now.saturating_duration_since(t) <= Duration::from_millis(450)
                && (px - self.search_last_click_pos.0).abs() <= max_click_dist
                && (py - self.search_last_click_pos.1).abs() <= max_click_dist
        });
        self.search_click_count = if is_multi {
            if self.search_click_count >= 3 {
                1
            } else {
                self.search_click_count + 1
            }
        } else {
            1
        };
        self.search_last_click_at = Some(now);
        self.search_last_click_pos = (px, py);
        self.search_focused = true;

        match self.search_click_count {
            1 if shift => {
                self.search_move_cursor(ci, true);
                self.search_dragging = true;
            }
            1 => {
                self.search_cursor = ci;
                self.search_sel_anchor = Some(ci);
                self.search_dragging = true;
            }
            2 => {
                let (ws, we) = word_bounds_at(&self.search_text, ci);
                self.search_sel_anchor = if ws != we { Some(ws) } else { None };
                self.search_cursor = we;
                self.search_dragging = false;
            }
            _ => {
                self.search_select_all();
                self.search_dragging = false;
            }
        }
    }

    /// Whether an installed catalog item can be safely uninstalled from the Store UI.
    pub(crate) fn item_is_removable(&self, it: &AppItem) -> bool {
        if !it.installed {
            return false;
        }
        match resolve_remove_route(it, &self.catalog.flatpak_apps) {
            RemoveRoute::Flatpak { .. } => true,
            RemoveRoute::Apt { pkg, .. } => aptplan::critical_packages([pkg.as_str()]).is_empty(),
            RemoveRoute::None => false,
        }
    }

    /// Switch to Browse, populate `search_text`, and immediately run `run_live_filter()`.
    pub(crate) fn apply_search_query(&mut self, query: &str) {
        self.page = PageId::Browse;
        self.active_cat = "all".to_string();
        self.source_filter = SourceFilter::All;
        self.search_set_text(query.trim().to_string());
        self.run_live_filter();
        if let Some(first) = self.search_keys.first() {
            self.selected_key = Some(first.clone());
            self.detail_scroll_y = 0;
        }
    }

    /// Instant in-memory filter as the user types (zero disk I/O); pressing Enter runs full APT search.
    fn run_live_filter(&mut self) {
        let q = self.search_text.trim().to_string();
        self.scroll_y = 0;
        if q.is_empty() {
            self.search_active = false;
            self.search_keys.clear();
            self.search_apt_rows.clear();
            self.status_note.clear();
            return;
        }
        self.search_active = true;
        self.search_full = false;
        self.search_keys = self.catalog.search_items(&q);
        self.search_apt_rows.clear();
        self.refresh_search_status();
    }

    /// Curated search hits the current source filter lets through.
    fn visible_search_keys(&self) -> Vec<String> {
        self.search_keys
            .iter()
            .filter(|k| self.catalog.get(k).is_some_and(|it| self.source_filter.matches(it)))
            .cloned()
            .collect()
    }

    /// Archive package rows shown under the current source filter (capped like the renderers).
    fn visible_apt_row_count(&self) -> usize {
        if self.search_active && self.source_filter.shows_archive_packages() {
            self.search_apt_rows.len().min(30)
        } else {
            0
        }
    }

    /// Re-count the active search after a new query or a source filter change.
    fn refresh_search_status(&mut self) {
        if !self.search_active {
            return;
        }
        let q = self.search_text.trim().to_string();
        let total = self.search_keys.len() + self.search_apt_rows.len().min(30);
        let shown = self.visible_search_keys().len() + self.visible_apt_row_count();
        self.status_note = search_status_text(&q, self.search_full, shown, total - shown, self.source_filter);
    }

    fn run_search(&mut self) {
        let q = self.search_text.trim().to_string();
        self.scroll_y = 0;
        if q.is_empty() {
            self.search_active = false;
            self.search_keys.clear();
            self.search_apt_rows.clear();
            self.status_note.clear();
            return;
        }
        self.search_active = true;
        self.search_full = true;
        self.search_keys = self.catalog.search_items(&q);
        self.search_apt_rows = dpkg::search_apt_packages(&q, &self.inst, 40);
        self.refresh_search_status();
    }

    fn ensure_updates_loaded(&mut self) {
        if self.updates_loaded {
            return;
        }
        self.updates_loaded = true;
        self.updates_checked_secs = dpkg::apt_last_checked();
        let tx = self.bg_tx.clone();
        let wake = Arc::clone(&self.wake);
        std::thread::spawn(move || {
            let req = PlanRequest {
                op: "update-all".to_string(),
                ..Default::default()
            };
            let plan = aptplan::simulate(&req);
            let _ = tx.send(BgEvent::UpdatesLoaded(plan));
            wake.wake();
        });
    }

    pub(crate) fn poll_bg_events(&mut self) -> bool {
        self.wake.drain();
        let mut changed = self.prune_launching();
        while let Ok(ev) = self.bg_rx.try_recv() {
            changed = true;
            match ev {
                BgEvent::AttachJob { job_id, token } => {
                    if job_id == self.active_job_id {
                        self.pending_after_job = None;
                        self.active_install_key = None;
                        self.modal = Some(ModalState::progress(
                            "Package job", "Following an active package job", "Connecting...", Some(token),
                        ));
                    }
                }
                BgEvent::MirrorEnded { job_id, inst, catalog, history } => {
                    if job_id == self.active_job_id {
                        self.inst = inst;
                        self.catalog = catalog;
                        self.history = history;
                        self.updates_loaded = false;
                        self.modal = Some(ModalState::info(
                            "Package job", "No longer following the previous job",
                            vec![ModalLine::plain("Installed packages refreshed. Check the result before retrying.", false)],
                            "Close",
                        ));
                    }
                }
                BgEvent::CancelFailed { job_id, token } => {
                    if job_id == self.active_job_id {
                        if let Some(ModalState { kind: ModalKind::Progress {
                            finished: false, cancel_token: Some(current), cancellable, status_line, ..
                        }, .. }) = &mut self.modal {
                            if *current == token {
                                *cancellable = true;
                                *status_line = "Could not cancel. Try again.".into();
                            }
                        }
                    }
                }
                BgEvent::UpdatesLoaded(plan) => {
                    self.updates_ticked = vec![true; plan.upgrade.len()];
                    self.updates_plan = Some(plan);
                }
                BgEvent::EulaLoaded { package, result } => {
                    if let Some(ModalState {
                        kind: ModalKind::Confirm { eula: Some(e), .. },
                        ..
                    }) = &mut self.modal
                    {
                        if e.package == package && matches!(e.state, EulaState::Loading) {
                            e.state = match result {
                                Ok(doc) => EulaState::Ready(doc),
                                Err(why) => EulaState::Missing(why),
                            };
                            e.scroll = 0;
                        }
                    }
                }
                BgEvent::LicencePrompt { job_id, doc, reply } => {
                    if job_id != self.active_job_id {
                        // Not ours any more: dropping `reply` declines.
                        continue;
                    }
                    self.licence_prompt = Some(LicencePrompt { job_id, doc, ticked: false, scroll: 0, max_scroll: 0, reply });
                }
                BgEvent::Progress {
                    job_id,
                    phase,
                    pct,
                    status,
                } => {
                    if job_id != self.active_job_id {
                        continue;
                    }
                    if let Some(ModalState {
                        heading,
                        kind:
                            ModalKind::Progress {
                                status_line,
                                progress_pct,
                                cancellable,
                                ..
                            },
                        ..
                    }) = &mut self.modal
                    {
                        if phase == "plan" {
                            *heading = "Inspecting & planning package...".to_string();
                        }
                        if *cancellable {
                            *status_line = status;
                        }
                        if let Some(p) = pct {
                            *progress_pct = Some(p.clamp(0.0, 100.0));
                        } else if phase == "done" {
                            *progress_pct = Some(100.0);
                        } else if matches!(phase.as_str(), "authorize" | "check" | "refresh" | "plan") {
                            *progress_pct = None;
                        }
                    }
                }
                BgEvent::LogLine { job_id, line } => {
                    if job_id != self.active_job_id {
                        continue;
                    }
                    if let Some(ModalState {
                        kind: ModalKind::Progress { log_lines, .. },
                        ..
                    }) = &mut self.modal
                    {
                        if log_lines.len() >= 1000 {
                            log_lines.remove(0);
                        }
                        log_lines.push(line);
                    }
                }
                BgEvent::PlanReady {
                    job_id,
                    req,
                    plan,
                    app_label,
                    source_note,
                    verified_summary,
                    cleanup_dir,
                } => {
                    if job_id != self.active_job_id {
                        cleanup_temp_dir(cleanup_dir.as_deref());
                        continue;
                    }
                    self.present_plan_modal(
                        req,
                        plan,
                        app_label,
                        source_note,
                        verified_summary,
                        cleanup_dir,
                    );
                }
                BgEvent::ModalError {
                    job_id,
                    title,
                    heading,
                    message,
                } => {
                    if job_id != self.active_job_id {
                        continue;
                    }
                    let lines: Vec<ModalLine> = message
                        .lines()
                        .map(|l| ModalLine::plain(l, true))
                        .collect();
                    self.modal = Some(ModalState::info(
                        title,
                        heading,
                        if lines.is_empty() {
                            vec![ModalLine::plain("An unexpected error occurred.", true)]
                        } else {
                            lines
                        },
                        "Close",
                    ));
                }
                BgEvent::JobFinished {
                    job_id,
                    ok,
                    message,
                    inst,
                    catalog,
                    history,
                    refresh_updates,
                } => {
                    if self.licence_prompt.as_ref().is_some_and(|p| p.job_id == job_id) {
                        self.licence_prompt = None;
                    }
                    if job_id != self.active_job_id {
                        continue;
                    }
                    let epic_change = autofix::epic_transition(
                        self.inst.contains_key(EPIC_PKG),
                        inst.contains_key(EPIC_PKG),
                    );
                    if ok && !aptplan::is_automation_session() {
                        // Every route (single app, multi-select, bundles) gets the same Epic step;
                        // the single-app route runs it in its own follow-up right after this.
                        let own_followup =
                            matches!(self.pending_after_job, Some(PendingFollowup::ConfigureAndLaunchEpic));
                        match epic_change {
                            autofix::EpicTransition::Installed if !own_followup => {
                                let _ = autofix::epic_post_install_live(&paths::home_dir());
                            }
                            autofix::EpicTransition::Removed => {
                                let _ = autofix::remove_epic_nvidia_override(&paths::home_dir());
                            }
                            _ => {}
                        }
                    }
                    self.inst = inst;
                    self.catalog = catalog;
                    self.history = history;
                    self.appimages = dpkg::read_appimages();
                    self.rollback_sets = rollback::load_rollback_sets(None, &self.inst);
                    self.apt_history = rollback::load_apt_history(None, 30);
                    self.updates_checked_secs = dpkg::apt_last_checked();
                    if refresh_updates {
                        self.updates_loaded = false;
                        if self.page == PageId::Updates {
                            self.ensure_updates_loaded();
                        }
                    }
                    self.status_note = message.clone();
                    if ok {
                        if let Some(next_step) = self.pending_after_job.take() {
                            self.modal = None;
                            self.run_pending_followup(next_step);
                            continue;
                        }
                    } else {
                        self.pending_after_job = None;
                    }
                    let launchable_key = if ok {
                        self.active_install_key.take().filter(|k| {
                            self.catalog
                                .get(k)
                                .is_some_and(|it| it.installed && it.via != "geproton" && it.key != "ge-proton")
                        })
                    } else {
                        self.active_install_key = None;
                        None
                    };
                    if let Some(ModalState {
                        heading,
                        kind:
                            ModalKind::Progress {
                                status_line,
                                progress_pct,
                                cancellable,
                                confirm_cancel,
                                finished,
                                finished_ok,
                                open_app_key,
                                ..
                            },
                        ..
                    }) = &mut self.modal
                    {
                        *finished = true;
                        *finished_ok = ok;
                        *cancellable = false;
                        *confirm_cancel = false;
                        *open_app_key = launchable_key;
                        if ok {
                            *heading = "Finished successfully.".to_string();
                            *status_line = if message.is_empty() {
                                "Done!".to_string()
                            } else {
                                message
                            };
                            *progress_pct = Some(100.0);
                        } else {
                            *heading = "Could not complete change".to_string();
                            *status_line = message;
                            *progress_pct = Some(0.0);
                        }
                    }
                }
                BgEvent::OfferDefaultTool { job_id, tool, outcome } => {
                    if job_id == self.active_job_id {
                        self.offer_default_tool(tool, outcome);
                    }
                }
                BgEvent::FilePicked {
                    kind,
                    path,
                    fallback_prompt,
                } => {
                    if let Some(p) = path {
                        match kind {
                            PathPromptKind::AppImage => self.open_file(&p),
                            PathPromptKind::DaVinciResolve => self.start_resolve_archive_flow(&p),
                        }
                    } else if fallback_prompt {
                        self.open_path_prompt_modal(kind);
                    }
                }
                BgEvent::AutoSaved {
                    ok,
                    message,
                    cfg,
                    prefs,
                } => {
                    if ok {
                        self.auto_cfg = cfg;
                        self.auto_prefs = prefs;
                        self.status_note = message;
                        self.modal = None;
                    } else {
                        self.modal = Some(ModalState {
                            title: "Automatic updates".to_string(),
                            heading: "Configure automatic update checks and installs".to_string(),
                            kind: ModalKind::AutoUpdates {
                                cfg,
                                prefs,
                                error: Some(message),
                            },
                        });
                    }
                }
            }
        }
        changed
    }

    fn wait_updates_for_shot(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.updates_plan.is_none() && Instant::now() < deadline {
            if let Ok(BgEvent::UpdatesLoaded(plan)) = self.bg_rx.recv_timeout(Duration::from_millis(50)) {
                self.updates_ticked = vec![true; plan.upgrade.len()];
                self.updates_plan = Some(plan);
                break;
            }
        }
    }

    fn open_file(&mut self, path: &Path) {
        let low = path.to_string_lossy().to_ascii_lowercase();
        if (low.ends_with(".zip") || low.ends_with(".run")) && resolve_setup::inspect_archive(path).is_ok() {
            self.start_resolve_archive_flow(path);
            return;
        }
        let mut insp = deb::inspect_file(path);
        if !insp.name.is_empty() {
            insp.installed_version = self.inst.get(&insp.name).map(|p| p.version.clone());
        }
        self.page = if insp.kind == FileKind::AppImage.as_str() {
            PageId::AppImage
        } else {
            PageId::Deb
        };
        self.opened_file = Some(insp);
        self.scroll_y = 0;
    }

    /// Start non-blocking APT planning on a background worker thread and IMMEDIATELY show
    /// the responsive `"Planning changes..."` progress modal (zero UI thread blocking!).
    fn start_apt_change(
        &mut self,
        op: &str,
        pkgs: Vec<String>,
        deb_path: Option<String>,
        app_label: Option<String>,
    ) {
        self.start_apt_change_with_hash(op, pkgs, deb_path, None, app_label);
    }

    fn start_apt_change_with_hash(
        &mut self,
        op: &str,
        pkgs: Vec<String>,
        deb_path: Option<String>,
        deb_sha256: Option<String>,
        app_label: Option<String>,
    ) {
        if let Some(why) = aptplan::automation_refusal() {
            self.modal = Some(ModalState::info(
                "App Installer",
                "Read-only session",
                vec![ModalLine::plain(why, false)],
                "OK",
            ));
            return;
        }
        let label = app_label
            .filter(|s| !s.is_empty())
            .or_else(|| pkgs.first().cloned())
            .unwrap_or_default();
        let req = PlanRequest {
            op: op.to_string(),
            packages: pkgs,
            deb: deb_path,
            deb_sha256,
            ..Default::default()
        };
        if op == "refresh" {
            self.start_helper_job(req, label, None);
            return;
        }
        self.start_apt_plan_async(req, label, aptplan::simulate, |tx, wake, job_id| {
            let _ = tx.send(BgEvent::Progress {
                job_id,
                phase: "refresh".to_string(),
                pct: None,
                status: "Refreshing stale package lists (waiting for authorization)...".to_string(),
            });
            wake.wake();
            let tok = deb::new_token();
            let refresh_req = json!({
                "op": "refresh",
                "packages": [],
                "accept": {"remove": [], "downgrade": []},
                "token": tok,
            });
            deb::call_helper_run(&refresh_req).and_then(|res| {
                if deb::helper_ok(&res) {
                    Ok(())
                } else {
                    Err(deb::helper_error(&res, "Package list refresh failed."))
                }
            })
        });
    }

    /// Build a `DebRouteSpec` from an `AppItem` (`via == "deb"`).
    fn deb_route_for_item(item: &AppItem) -> DebRouteSpec {
        if let Some(ref r) = item.deb_route {
            let mut spec = r.clone();
            if spec.package.is_empty() {
                spec.package = item.pkg_id.clone();
            }
            if spec.source_note.is_empty() {
                spec.source_note = item.source_note.clone();
            }
            spec
        } else {
            DebRouteSpec {
                url: item.url.clone().unwrap_or_default(),
                hosts: Vec::new(),
                package: item.pkg_id.clone(),
                package_aliases: item.aliases.iter().cloned().collect(),
                digest: None,
                source_note: item.source_note.clone(),
            }
        }
    }

    /// Download, verify, and plan an official maker `.deb` (`via == "deb"`, e.g. Google Chrome,
    /// Discord, VS Code, PhotoCraft/ArtCraft, WinBoat) on a background thread with zero UI freeze!
    fn start_deb_program_install(&mut self, item: AppItem) {
        if let Some(why) = aptplan::automation_refusal() {
            self.modal = Some(ModalState::info(
                "App Installer",
                "Read-only session",
                vec![ModalLine::plain(why, false)],
                "OK",
            ));
            return;
        }
        if item.pkg_id == "epic-games-launcher" {
            self.pending_after_job = Some(PendingFollowup::ConfigureAndLaunchEpic);
        } else if item.pkg_id == "discord" {
            self.pending_after_job = Some(PendingFollowup::ConfigureDiscord);
        }
        let title_for_dl = item.title.clone();
        self.start_deb_program_install_with(
            item,
            move |spec, cancel_flag, tx, wake, job_id| {
                let tx_p = tx.clone();
                let wake_p = Arc::clone(wake);
                deb::download_maker_deb(spec, &title_for_dl, cancel_flag, move |pct, status| {
                    let _ = tx_p.send(BgEvent::Progress {
                        job_id,
                        phase: "download".to_string(),
                        pct,
                        status,
                    });
                    wake_p.wake();
                })
            },
            aptplan::simulate,
            |tx, wake, job_id| {
                let _ = tx.send(BgEvent::Progress {
                    job_id,
                    phase: "refresh".to_string(),
                    pct: None,
                    status: "Refreshing stale package lists (waiting for authorization)..."
                        .to_string(),
                });
                wake.wake();
                let tok = deb::new_token();
                let refresh_req = json!({
                    "op": "refresh",
                    "packages": [],
                    "accept": {"remove": [], "downgrade": []},
                    "token": tok,
                });
                deb::call_helper_run(&refresh_req).and_then(|res| {
                    if deb::helper_ok(&res) {
                        Ok(())
                    } else {
                        Err(deb::helper_error(&res, "Package list refresh failed."))
                    }
                })
            },
        );
    }

    /// Background maker `.deb` download + verify + `op: "deb"` APT plan worker with injectable
    /// download / simulate / refresh functions (used both in production and deterministic tests).
    pub(crate) fn start_deb_program_install_with<D, S, R>(
        &mut self,
        item: AppItem,
        download_fn: D,
        simulate_fn: S,
        refresh_fn: R,
    ) -> u64
    where
        D: FnOnce(
                &DebRouteSpec,
                &AtomicBool,
                &mpsc::Sender<BgEvent>,
                &Arc<WakePipe>,
                u64,
            ) -> Result<DownloadedDeb, String>
            + Send
            + 'static,
        S: Fn(&PlanRequest) -> AptPlan + Send + 'static,
        R: Fn(&mpsc::Sender<BgEvent>, &Arc<WakePipe>, u64) -> Result<(), String> + Send + 'static,
    {
        let spec = Self::deb_route_for_item(&item);
        let host = match deb::validate_https_url(&spec.url, &spec.hosts) {
            Ok(h) => h,
            Err(err) => {
                self.modal = Some(ModalState::info(
                    format!("Cannot download {}", item.title),
                    "Invalid package address",
                    vec![ModalLine::plain(err, true)],
                    "Close",
                ));
                return 0;
            }
        };
        if !aptplan::valid_package(&spec.package) {
            self.modal = Some(ModalState::info(
                format!("Cannot install {}", item.title),
                "Invalid package metadata",
                vec![ModalLine::plain(
                    format!("Catalog package name '{}' is not valid.", spec.package),
                    true,
                )],
                "Close",
            ));
            return 0;
        }

        let job_id = self.alloc_job_id();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.modal = Some(ModalState::progress_with_flag(
            format!("Installing {}", item.title),
            format!("Downloading {}...", item.title),
            format!("Connecting to {host}..."),
            None,
            Some(Arc::clone(&cancel_flag)),
        ));

        let tx = self.bg_tx.clone();
        let wake = Arc::clone(&self.wake);
        let app_title = item.title;
        let source_note = if spec.source_note.is_empty() {
            None
        } else {
            Some(spec.source_note.clone())
        };

        std::thread::spawn(move || {
            let dl = match download_fn(&spec, &cancel_flag, &tx, &wake, job_id) {
                Ok(d) => d,
                Err(err) => {
                    if !cancel_flag.load(Ordering::Relaxed) {
                        let _ = tx.send(BgEvent::ModalError {
                            job_id,
                            title: format!("Could not download {app_title}"),
                            heading: "Download failed".to_string(),
                            message: err,
                        });
                        wake.wake();
                    }
                    return;
                }
            };

            if cancel_flag.load(Ordering::Relaxed) {
                cleanup_temp_dir(Some(&dl.temp_dir));
                return;
            }

            let _ = tx.send(BgEvent::Progress {
                job_id,
                phase: "plan".to_string(),
                pct: None,
                status: format!("Inspecting & verifying {}...", app_title),
            });
            wake.wake();

            let arch = deb::host_arch();
            let insp = match deb::verify_downloaded_deb(
                &dl.deb_path,
                &spec.package,
                &spec.package_aliases,
                dl.expected_sha256.as_deref(),
                &arch,
            ) {
                Ok(i) => i,
                Err(err) => {
                    cleanup_temp_dir(Some(&dl.temp_dir));
                    let _ = tx.send(BgEvent::ModalError {
                        job_id,
                        title: format!("Package verification failed for {app_title}"),
                        heading: "Downloaded file was rejected".to_string(),
                        message: err,
                    });
                    wake.wake();
                    return;
                }
            };

            if cancel_flag.load(Ordering::Relaxed) {
                cleanup_temp_dir(Some(&dl.temp_dir));
                return;
            }

            let _ = tx.send(BgEvent::Progress {
                job_id,
                phase: "plan".to_string(),
                pct: None,
                status: "Inspecting & planning package...".to_string(),
            });
            wake.wake();

            let req = PlanRequest {
                op: "deb".to_string(),
                packages: Vec::new(),
                deb: Some(dl.deb_path.to_string_lossy().into_owned()),
                deb_sha256: Some(insp.sha256.clone()),
                ..Default::default()
            };
            let tx_r = tx.clone();
            let wake_r = Arc::clone(&wake);
            let plan = aptplan::plan_with_auto_refresh(&req, simulate_fn, move || {
                refresh_fn(&tx_r, &wake_r, job_id)
            });

            if cancel_flag.load(Ordering::Relaxed) {
                cleanup_temp_dir(Some(&dl.temp_dir));
                return;
            }

            let check_note = if dl.expected_sha256.is_some() {
                "SHA-256 checksum & package name verified"
            } else {
                "HTTPS download & package name verified"
            };
            let verified_summary = Some(format!(
                "Package file: {} {} ({}, {})",
                insp.name, insp.version, insp.arch, check_note
            ));

            let _ = tx.send(BgEvent::PlanReady {
                job_id,
                req,
                plan,
                app_label: app_title,
                source_note,
                verified_summary,
                cleanup_dir: Some(dl.temp_dir),
            });
            wake.wake();
        });
        job_id
    }

    /// Spawn background planning with injectable `simulate_fn` / `refresh_fn` (used both in
    /// production and by deterministic non-blocking unit tests).
    pub(crate) fn start_apt_plan_async<S, R>(
        &mut self,
        req: PlanRequest,
        app_label: String,
        simulate_fn: S,
        refresh_fn: R,
    ) -> u64
    where
        S: Fn(&PlanRequest) -> AptPlan + Send + 'static,
        R: Fn(&mpsc::Sender<BgEvent>, &Arc<WakePipe>, u64) -> Result<(), String> + Send + 'static,
    {
        let job_id = self.alloc_job_id();
        let heading = if app_label.is_empty() {
            "Checking what will change...".to_string()
        } else {
            format!("Checking what will change for {app_label}...")
        };
        self.modal = Some(ModalState::progress(
            "Planning changes",
            heading,
            "Simulating package plan with apt...",
            None,
        ));
        let tx = self.bg_tx.clone();
        let wake = Arc::clone(&self.wake);
        std::thread::spawn(move || {
            if mirror_active_job(&tx, &wake, job_id) {
                return;
            }
            let tx_r = tx.clone();
            let wake_r = Arc::clone(&wake);
            let plan = aptplan::plan_with_auto_refresh(&req, simulate_fn, move || {
                refresh_fn(&tx_r, &wake_r, job_id)
            });
            let _ = tx.send(BgEvent::PlanReady {
                job_id,
                req,
                plan,
                app_label,
                source_note: None,
                verified_summary: None,
                cleanup_dir: None,
            });
            wake.wake();
        });
        job_id
    }

    pub(crate) fn present_plan_modal(
        &mut self,
        req: PlanRequest,
        plan: AptPlan,
        app_label: String,
        source_note: Option<String>,
        verified_summary: Option<String>,
        cleanup_dir: Option<PathBuf>,
    ) {
        if !plan.ok {
            self.pending_after_job = None;
            cleanup_temp_dir(cleanup_dir.as_deref());
            let full_err = aptplan::format_full_error(&plan);
            let mut lines: Vec<ModalLine> = Vec::new();
            if plan.retried_after_refresh {
                lines.push(ModalLine::plain(
                    "Package lists were refreshed automatically (apt-get update), but apt still reported:",
                    false,
                ));
            }
            for ln in full_err.lines() {
                lines.push(ModalLine::plain(ln, true));
            }
            self.modal = Some(ModalState::info(
                "Cannot complete package plan",
                "apt cannot do this:",
                lines,
                "Close",
            ));
            return;
        }

        // Critical package hard block
        let rm_names: Vec<&str> = plan.remove.iter().map(|e| e.name.as_str()).collect();
        let crit = aptplan::critical_packages(rm_names);
        if !crit.is_empty() {
            self.pending_after_job = None;
            cleanup_temp_dir(cleanup_dir.as_deref());
            self.modal = Some(ModalState::info(
                "App Installer",
                "Blocked for desktop safety",
                vec![ModalLine::plain(
                    format!(
                        "This would remove {}, which the running desktop needs; it is not offered.",
                        crit.join(", ")
                    ),
                    true,
                )],
                "Close",
            ));
            return;
        }

        let has_changes = !plan.remove.is_empty()
            || !plan.downgrade.is_empty()
            || !plan.install.is_empty()
            || !plan.upgrade.is_empty();
        let nvidia_block_warnings: Vec<String> = plan
            .warnings
            .iter()
            .filter(|w| w.contains("NVIDIA driver packages were kept back"))
            .cloned()
            .collect();
        if !has_changes {
            cleanup_temp_dir(cleanup_dir.as_deref());
            if !nvidia_block_warnings.is_empty() {
                let warn_lines = nvidia_block_warnings
                    .into_iter()
                    .map(|w| ModalLine::plain(w, true))
                    .collect();
                self.modal = Some(ModalState::info(
                    "App Installer",
                    "Updates held back for safety",
                    warn_lines,
                    "Close",
                ));
                return;
            }
            // The packages are there already: go on with what was to follow them.
            if let Some(next_step) = self.pending_after_job.take() {
                self.modal = None;
                self.run_pending_followup(next_step);
                return;
            }
            self.modal = Some(ModalState::info(
                "App Installer",
                "Up to date",
                vec![ModalLine::plain(
                    "Nothing to do: everything asked for is already in place.",
                    false,
                )],
                "OK",
            ));
            return;
        }

        let mut lines: Vec<ModalLine> = Vec::new();
        let red = aptplan::red_lines(&plan);
        if plan.nvidia_safe_promoted {
            lines.push(ModalLine::plain(
                "Includes matching NVIDIA kernel driver updates (replaces superseded module packages so the new kernel boots with GPU drivers).",
                false,
            ));
        } else {
            for w in &nvidia_block_warnings {
                lines.push(ModalLine::plain(w, true));
            }
        }
        if !plan.remove.is_empty() {
            lines.push(ModalLine::header(
                format!("Will be REMOVED ({}):", plan.remove.len()),
                true,
            ));
            for e in &plan.remove {
                lines.push(ModalLine::pkg(&e.name, &e.version, true));
            }
        }
        if !plan.downgrade.is_empty() {
            lines.push(ModalLine::header(
                format!("Will be DOWNGRADED ({}):", plan.downgrade.len()),
                true,
            ));
            for e in &plan.downgrade {
                lines.push(ModalLine::pkg(
                    &e.name,
                    format!("{} -> {}", e.from.as_deref().unwrap_or(""), e.version),
                    true,
                ));
            }
        }
        if !plan.install.is_empty() {
            lines.push(ModalLine::header(
                format!("Will be installed ({}):", plan.install.len()),
                false,
            ));
            for e in &plan.install {
                lines.push(ModalLine::pkg(&e.name, &e.version, false));
            }
        }
        if !plan.upgrade.is_empty() {
            lines.push(ModalLine::header(
                format!("Will be updated ({}):", plan.upgrade.len()),
                false,
            ));
            for e in &plan.upgrade {
                lines.push(ModalLine::pkg(
                    &e.name,
                    format!("{} -> {}", e.from.as_deref().unwrap_or(""), e.version),
                    false,
                ));
            }
        }
        if verified_summary.is_some() || source_note.is_some() {
            lines.push(ModalLine::header("Package source:", false));
            if let Some(vs) = verified_summary {
                lines.push(ModalLine::plain(vs, false));
            }
            if let Some(sn) = source_note {
                if !sn.trim().is_empty() {
                    lines.push(ModalLine::plain(sn, false));
                }
            }
        }
        let mut final_req = req;
        if !plan.op.is_empty() {
            final_req.op = plan.op.clone();
        }
        final_req.accept_remove = plan.remove.iter().map(|e| e.name.clone()).collect();
        final_req.accept_downgrade = plan.downgrade.iter().map(|e| e.name.clone()).collect();
        // A package that asks for its publisher's licence: the tick below is the user's answer. The job
        // only starts once it is ticked, so the request carries the acceptance from here on.
        let licensed = licence::licence_packages(
            plan.install
                .iter()
                .chain(&plan.reinstall)
                .map(|e| e.name.as_str())
                .chain(final_req.packages.iter().map(String::as_str)),
        );
        let needs_licence = !licensed.is_empty() && licence::wants_debconf(&final_req);
        let mut eula = None;
        if needs_licence {
            lines.push(ModalLine::header("Publisher licence:", false));
            lines.push(ModalLine::plain(
                format!(
                    "{} downloads files from their publisher while it is set up. Read their End-User License \
                     Agreement below and tick the box to accept it; without it the package is not set up.",
                    licensed.join(", ")
                ),
                false,
            ));
            final_req.licence_accepted = true;
            let package = licensed[0].clone();
            eula = Some(Box::new(EulaView { package: package.clone(), state: EulaState::Loading, scroll: 0, max_scroll: 0 }));
            let (tx, wake) = (self.bg_tx.clone(), Arc::clone(&self.wake));
            std::thread::spawn(move || {
                let result = licence::load_eula(&package, &licence::EulaSources::live());
                let _ = tx.send(BgEvent::EulaLoaded { package, result });
                wake.wake();
            });
        }
        let title = match final_req.op.as_str() {
            "remove" | "purge" => "Confirm removal",
            "autoremove" => "Remove unused packages",
            _ => "Confirm changes",
        };
        self.modal = Some(ModalState {
            title: title.to_string(),
            heading: "These changes will be made to this PC:".to_string(),
            kind: ModalKind::Confirm {
                lines,
                needs_red_tick: !red.is_empty() || needs_licence,
                red_ticked: red.is_empty() && !needs_licence,
                is_error_only: false,
                confirm_label: "Continue".to_string(),
                pending_req: Some(Box::new(final_req)),
                app_label,
                cleanup_dir,
                followup: PendingFollowup::None,
                scroll: 0,
                max_scroll: 0,
                eula,
            },
        });
    }

    fn execute_confirmed_modal(&mut self) {
        if let Some(ModalState {
            kind:
                ModalKind::Confirm {
                    needs_red_tick: true,
                    red_ticked: false,
                    is_error_only: false,
                    ..
                },
            ..
        }) = self.modal
        {
            return;
        }
        let Some(modal) = self.modal.take() else { return };
        let ModalKind::Confirm {
            is_error_only,
            mut pending_req,
            app_label,
            cleanup_dir,
            followup,
            eula,
            ..
        } = modal.kind
        else {
            self.modal = Some(modal);
            return;
        };
        if is_error_only {
            cleanup_temp_dir(cleanup_dir.as_deref());
            return;
        }
        if let (Some(req), Some(e)) = (pending_req.as_deref_mut(), eula.as_deref()) {
            licence::apply_tick(req, licence_tick_state(e));
        }
        if let Some(req) = pending_req {
            if !matches!(followup, PendingFollowup::None) {
                self.pending_after_job = Some(followup);
            }
            self.start_helper_job(*req, app_label, cleanup_dir);
        } else {
            cleanup_temp_dir(cleanup_dir.as_deref());
            self.run_pending_followup(followup);
        }
    }

    fn run_pending_followup(&mut self, followup: PendingFollowup) {
        match followup {
            PendingFollowup::None => {}
            PendingFollowup::WinBoatDeb { item, missing_apt } => {
                if !missing_apt.is_empty() {
                    self.pending_after_job = Some(PendingFollowup::WinBoatDeb {
                        item,
                        missing_apt: Vec::new(),
                    });
                    self.start_apt_change(
                        "install",
                        missing_apt,
                        None,
                        Some("WinBoat prerequisites".to_string()),
                    );
                } else {
                    self.start_deb_program_install(*item);
                }
            }
            PendingFollowup::ResolveInstall {
                source_path,
                edition,
                version,
                missing_apt,
            } => {
                if !missing_apt.is_empty() {
                    self.pending_after_job = Some(PendingFollowup::ResolveInstall {
                        source_path,
                        edition,
                        version,
                        missing_apt: Vec::new(),
                    });
                    self.start_apt_change(
                        "install",
                        missing_apt,
                        None,
                        Some("DaVinci Resolve runtime packages".to_string()),
                    );
                } else {
                    self.start_resolve_extract_and_helper(source_path, edition, version);
                }
            }
            PendingFollowup::RollbackUndoSet {
                set_id,
                accept_remove,
                accept_downgrade,
            } => {
                self.start_undo_set_helper(set_id, accept_remove, accept_downgrade);
            }
            PendingFollowup::ExtrasFlatpakAndSteps {
                flatpak_ids,
                local_steps,
                is_remove,
                then_steam,
            } => {
                if then_steam {
                    self.pending_after_job = Some(PendingFollowup::SteamSetup);
                }
                self.start_extras_local_and_flatpak(flatpak_ids, local_steps, is_remove);
            }
            PendingFollowup::SteamSetup => {
                self.pending_after_job = Some(PendingFollowup::LaunchSteamStage2);
                self.start_geproton_job(true);
            }
            PendingFollowup::LaunchSteamStage2 => {
                if let Some(steam_item) = self
                    .catalog
                    .items
                    .iter()
                    .find(|it| it.pkg_id == steam::PACKAGES[0] && it.installed)
                    .cloned()
                {
                    self.selected_key = Some(steam_item.key.clone());
                    self.detail_scroll_y = 0;
                    if !steam::steam_running(&paths::home_dir()) {
                        self.launch_app(&steam_item);
                    } else {
                        self.status_note = "Steam and GE-Proton are installed and ready.".to_string();
                    }
                }
            }
            PendingFollowup::ConfigureAndLaunchEpic => {
                let gpu_note = if !aptplan::is_automation_session() {
                    autofix::epic_post_install_live(&paths::home_dir()).note()
                } else {
                    ""
                };
                if let Some(epic_item) = self
                    .catalog
                    .items
                    .iter()
                    .find(|it| it.pkg_id == EPIC_PKG && it.installed)
                    .cloned()
                {
                    self.selected_key = Some(epic_item.key.clone());
                    self.detail_scroll_y = 0;
                    if !aptplan::is_automation_session() {
                        self.launch_app(&epic_item);
                        if !gpu_note.is_empty() {
                            self.status_note = format!(
                                "Starting Epic Games Store in the background{gpu_note} \u{2014} window will appear shortly..."
                            );
                        }
                    } else {
                        self.status_note =
                            format!("Epic Games Store is installed and ready{gpu_note}.");
                    }
                } else {
                    self.status_note =
                        format!("Epic Games Store is installed and ready{gpu_note}.");
                }
            }
            PendingFollowup::ConfigureDiscord => {
                if let Some(discord_item) = self
                    .catalog
                    .items
                    .iter()
                    .find(|it| it.pkg_id == "discord")
                    .cloned()
                {
                    self.selected_key = Some(discord_item.key.clone());
                    self.detail_scroll_y = 0;
                }
                self.status_note = "Discord is installed and ready.".to_string();
            }
            PendingFollowup::SetDefaultTool { tool } => {
                match steam::apply_default(&paths::home_dir(), &tool, true) {
                    Ok(steam::DefaultOutcome::Set) => {
                        self.status_note = format!("{tool} is Steam's default compatibility tool now.");
                    }
                    Ok(outcome) => self.offer_default_tool(tool, outcome),
                    Err(e) => {
                        self.modal = Some(ModalState::info(
                            "GE-Proton",
                            "The default could not be changed",
                            vec![ModalLine::plain(e, true)],
                            "Close",
                        ));
                    }
                }
            }
            PendingFollowup::FlatpakRemove {
                app_id,
                scope_flag,
                title,
            } => {
                self.active_install_key = None;
                self.start_flatpak_job(
                    &format!("Removing {title}"),
                    &format!("Removing {title} (Flatpak)..."),
                    vec![
                        "uninstall".into(),
                        scope_flag.into(),
                        "-y".into(),
                        "--".into(),
                        app_id,
                    ],
                );
            }
            PendingFollowup::AptRemove { pkg, title } => {
                self.active_install_key = None;
                self.start_apt_change("remove", vec![pkg], None, Some(title));
            }
            PendingFollowup::AppImageRemove { id, name } => {
                self.active_install_key = None;
                if let Some(why) = aptplan::automation_refusal() {
                    self.modal = Some(ModalState::info(
                        "Remove AppImage",
                        "Read-only session",
                        vec![ModalLine::plain(why, false)],
                        "OK",
                    ));
                    return;
                }
                match appimage::remove(&id, None) {
                    Ok(removed) => {
                        dpkg::append_history("appimage-remove", std::slice::from_ref(&removed.name), true, Some(0), false);
                        self.appimages = dpkg::read_appimages();
                        self.history = dpkg::read_history();
                        self.selected_appimage = None;
                        self.status_note = format!("Removed AppImage {}.", removed.name);
                    }
                    Err(err) => {
                        self.modal = Some(ModalState::info(
                            format!("Remove {name}"),
                            "Could not remove AppImage",
                            vec![ModalLine::plain(err, true)],
                            "Close",
                        ));
                    }
                }
            }
        }
    }

    /// Verify that a staged `.deb` matches its pinned verified SHA-256 immediately before invoking helperd.
pub(crate) fn verify_pinned_deb_before_helper(
    dpath: &str,
    deb_sha256: Option<&str>,
) -> Result<String, String> {
    let expected = deb_sha256.ok_or_else(|| {
        "Missing verified SHA-256 digest for package file; installation refused.".to_string()
    })?;
    if !deb::is_valid_sha256_hex(expected) {
        return Err("Pinned package SHA-256 digest is invalid.".to_string());
    }
    let (_, sha) = deb::sha256_file(Path::new(dpath))?;
    if !sha.eq_ignore_ascii_case(expected) {
        return Err(
            "The package file changed after verification and was rejected for safety.".to_string(),
        );
    }
    Ok(sha)
}

/// Immediately switch to the live progress modal and execute the privileged helper call
    /// on a background thread so the UI never freezes (even while Polkit is open!).
    fn start_helper_job(
        &mut self,
        req: PlanRequest,
        app_label: String,
        cleanup_dir: Option<PathBuf>,
    ) {
        let token = deb::new_token();
        let (title, heading) = op_action_words(&req.op, &app_label);
        let job_id = self.alloc_job_id();
        self.modal = Some(ModalState::progress(
            title,
            heading,
            "Waiting for authorization...",
            Some(token.clone()),
        ));

        let tx = self.bg_tx.clone();
        let wake = Arc::clone(&self.wake);
        // Capture candidate binaries before removal so orphaned Desktop shortcuts can be cleaned up after success.
        let removal_targets: Vec<(String, Vec<String>)> = if matches!(req.op.as_str(), "remove" | "purge")
            && !aptplan::is_automation_session()
        {
            let places = launch::Places::system();
            req.packages
                .iter()
                .map(|pkg| (pkg.clone(), launch::package_binaries(pkg, &places)))
                .collect()
        } else {
            Vec::new()
        };
        std::thread::spawn(move || {
            let mut payload = json!({
                "op": req.op,
                "packages": req.packages,
                "accept": {
                    "remove": req.accept_remove,
                    "downgrade": req.accept_downgrade,
                },
                "token": token,
            });
            if !req.remove.is_empty() {
                payload["remove"] = json!(req.remove);
            }
            if !req.versions.is_empty() {
                payload["versions"] = json!(req.versions);
            }
            // A package that asks for a licence: its questions come to this window to be answered.
            if licence::wants_debconf(&req) {
                payload["debconf"] = json!(true);
                if licence::LicenceMode::of(&req) == licence::LicenceMode::Accepted
                    && licence::licence_packages(req.packages.iter().map(String::as_str))
                        .iter().any(|p| p == "ttf-mscorefonts-installer")
                {
                    payload["mscorefonts_accepted"] = json!(true);
                }
            }
            if let Some(ref dpath) = req.deb {
                let _ = tx.send(BgEvent::Progress {
                    job_id,
                    phase: "check".to_string(),
                    pct: None,
                    status: "Verifying package checksum...".to_string(),
                });
                wake.wake();
                let verified_res = Self::verify_pinned_deb_before_helper(dpath, req.deb_sha256.as_deref());
                match verified_res {
                    Ok(sha) => {
                        payload["deb"] = json!(dpath);
                        payload["sha256"] = json!(sha);
                    }
                    Err(e) => {
                        cleanup_temp_dir(cleanup_dir.as_deref());
                        let inst = dpkg::installed_packages();
                        let catalog = CatalogStore::load(&inst);
                        let history = dpkg::read_history();
                        let _ = tx.send(BgEvent::JobFinished {
                            job_id,
                            ok: false,
                            message: e,
                            inst,
                            catalog,
                            history,
                            refresh_updates: false,
                        });
                        wake.wake();
                        return;
                    }
                }
                let _ = tx.send(BgEvent::Progress {
                    job_id,
                    phase: "authorize".to_string(),
                    pct: None,
                    status: "Waiting for authorization...".to_string(),
                });
                wake.wake();
            }

            let tx_sig = tx.clone();
            let wake_sig = Arc::clone(&wake);
            let (q_token, mode) = (token.clone(), licence::LicenceMode::of(&req));
            let q_package = licence::licence_packages(req.packages.iter().map(String::as_str))
                .into_iter()
                .next()
                .unwrap_or_default();
            let mut q_seen: Option<licence::EulaDoc> = None;
            let run_res = deb::call_helper_run_streaming(&payload, &token, move |sig| {
                match sig {
                    HelperSignal::Progress { phase, percent, text } => {
                        let status = phase_status_text(&phase, &text);
                        let pct = if matches!(phase.as_str(), "download" | "install") && percent > 0.0 {
                            Some(percent)
                        } else if phase == "done" {
                            Some(100.0)
                        } else {
                            None
                        };
                        let _ = tx_sig.send(BgEvent::Progress {
                            job_id,
                            phase,
                            pct,
                            status,
                        });
                    }
                    HelperSignal::Step { phase, package, percent, text } => {
                        let fallback = if package.is_empty() {
                            phase_status_text(&phase, &text)
                        } else if text.trim().is_empty() {
                            format!("{} {}...", phase_status_text(&phase, ""), package)
                        } else {
                            text.trim().to_string()
                        };
                        let pct = if percent > 0.0 { Some(percent) } else { None };
                        let _ = tx_sig.send(BgEvent::Progress {
                            job_id,
                            phase,
                            pct,
                            status: fallback,
                        });
                    }
                    HelperSignal::Output(line) => {
                        let _ = tx_sig.send(BgEvent::LogLine { job_id, line });
                    }
                    HelperSignal::Transfer(t) => {
                        let _ = tx_sig.send(BgEvent::Progress {
                            job_id,
                            phase: "download".into(),
                            pct: Some(t.percent()),
                            status: t.status(),
                        });
                    }
                    HelperSignal::Question { qid, questions } => {
                        let accepted = match licence::question_step(&questions, &q_package, mode, &mut q_seen) {
                            licence::QuestionStep::Answer(_, names) => mode == licence::LicenceMode::Accepted && !names.is_empty(),
                            licence::QuestionStep::AskUser(doc) => {
                                // The package presents its licence now: show it and wait for the user
                                // (a little less than the helper waits, so the job never hangs).
                                let (rtx, rrx) = mpsc::channel();
                                let _ = tx_sig.send(BgEvent::LicencePrompt { job_id, doc, reply: rtx });
                                wake_sig.wake();
                                rrx.recv_timeout(Duration::from_secs(1780)).unwrap_or(false)
                            }
                        };
                        let line = answer_question(&q_token, &qid, &questions, accepted);
                        let _ = tx_sig.send(BgEvent::LogLine { job_id, line });
                    }
                }
                wake_sig.wake();
            });

            if matches!(&run_res, Err(e) if e == deb::BUSY_MESSAGE) && mirror_active_job(&tx, &wake, job_id) {
                cleanup_temp_dir(cleanup_dir.as_deref());
                return;
            }
            let (ok, message) = match run_res {
                Ok(res) => {
                    let ok = deb::helper_ok(&res);
                    let hist_pkgs = if req.packages.is_empty() && !app_label.is_empty() {
                        vec![app_label.clone()]
                    } else {
                        req.packages.clone()
                    };
                    let cancelled = res["cancelled"] == true;
                    dpkg::append_history(&req.op, &hist_pkgs, ok, res["rc"].as_i64().map(|n| n as i32), cancelled);
                    let note = res.get("note").and_then(Value::as_str).filter(|n| !n.trim().is_empty());
                    let msg = if cancelled {
                        "Package job cancelled.".to_string()
                    } else if ok {
                        note.map_or_else(|| "Done!".to_string(), |n| format!("Done! {n}"))
                    } else {
                        res.get("error")
                            .and_then(Value::as_str)
                            .or(note)
                            .unwrap_or("Package job finished with warnings.")
                            .to_string()
                    };
                    (ok, msg)
                }
                Err(err) => (false, err),
            };
            cleanup_temp_dir(cleanup_dir.as_deref());
            if ok && !removal_targets.is_empty() && !aptplan::is_automation_session() {
                let desktop_dir = paths::home_dir().join("Desktop");
                for (pkg, bins) in &removal_targets {
                    let _ = autofix::cleanup_removed_desktop_shortcuts(&desktop_dir, pkg, bins);
                }
            }
            let inst = dpkg::installed_packages();
            let catalog = CatalogStore::load(&inst);
            let history = dpkg::read_history();
            let _ = tx.send(BgEvent::JobFinished {
                job_id,
                ok,
                message,
                inst,
                catalog,
                history,
                refresh_updates: true,
            });
            wake.wake();
        });
    }

    /// Run a user-space Flatpak command (install or add Flathub remote) completely off-thread
    /// with live progress modal updates.
    fn start_flatpak_job(&mut self, title: &str, heading: &str, args: Vec<String>) {
        if let Some(why) = aptplan::automation_refusal() {
            self.modal = Some(ModalState::info(
                "App Installer",
                "Read-only session",
                vec![ModalLine::plain(why, false)],
                "OK",
            ));
            return;
        }
        let job_id = self.alloc_job_id();
        self.modal = Some(ModalState::progress(
            title,
            heading,
            "Downloading & installing from Flathub...",
            None,
        ));
        let tx = self.bg_tx.clone();
        let wake = Arc::clone(&self.wake);
        std::thread::spawn(move || {
            let child = Command::new("flatpak")
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn();
            let (ok, message) = match child {
                Ok(mut ch) => {
                    let stderr_reader = ch.stderr.take().map(|err| {
                        let tx_e = tx.clone();
                        let wake_e = Arc::clone(&wake);
                        std::thread::spawn(move || {
                            let mut last = String::new();
                            for ln in BufReader::new(err).lines().map_while(Result::ok) {
                                let t = ln.trim().to_string();
                                if !t.is_empty() {
                                    last = t.clone();
                                    let _ = tx_e.send(BgEvent::LogLine { job_id, line: t });
                                    wake_e.wake();
                                }
                            }
                            last
                        })
                    });
                    if let Some(out) = ch.stdout.take() {
                        for ln in BufReader::new(out).lines().map_while(Result::ok) {
                            let t = ln.trim().to_string();
                            if !t.is_empty() {
                                let _ = tx.send(BgEvent::Progress {
                                    job_id,
                                    phase: "install".to_string(),
                                    pct: None,
                                    status: t.clone(),
                                });
                                let _ = tx.send(BgEvent::LogLine { job_id, line: t });
                                wake.wake();
                            }
                        }
                    }
                    let status = ch.wait();
                    let last_err = stderr_reader
                        .and_then(|jh| jh.join().ok())
                        .unwrap_or_default();
                    let ok = status.map(|s| s.success()).unwrap_or(false);
                    if ok
                        && args.first().map(String::as_str) == Some("uninstall")
                        && !aptplan::is_automation_session()
                    {
                        if let Some(app_id) = args.last() {
                            let desktop_dir = paths::home_dir().join("Desktop");
                            let _ = autofix::cleanup_removed_desktop_shortcuts(
                                &desktop_dir,
                                app_id,
                                std::slice::from_ref(app_id),
                            );
                        }
                    }
                    if ok {
                        (true, "Done!".to_string())
                    } else if !last_err.is_empty() {
                        (false, last_err)
                    } else {
                        (false, "Flatpak command failed.".to_string())
                    }
                }
                Err(e) => (false, format!("Could not run flatpak: {e}")),
            };
            let inst = dpkg::installed_packages();
            let catalog = CatalogStore::load(&inst);
            let history = dpkg::read_history();
            let _ = tx.send(BgEvent::JobFinished {
                job_id,
                ok,
                message,
                inst,
                catalog,
                history,
                refresh_updates: false,
            });
            wake.wake();
        });
    }

    pub(crate) fn cancel_or_close_modal(&mut self) {
        let Some(modal) = self.modal.take() else { return };
        match modal.kind {
            ModalKind::Confirm { cleanup_dir, .. } => {
                cleanup_temp_dir(cleanup_dir.as_deref());
                self.pending_after_job = None;
                self.active_install_key = None;
            }
            ModalKind::AutoUpdates { .. }
            | ModalKind::Rollback { .. }
            | ModalKind::PathPrompt { .. } => {}
            ModalKind::Progress {
                finished,
                cancellable,
                confirm_cancel,
                cancel_token,
                cancel_flag,
                status_line,
                progress_pct,
                started_at,
                finished_ok,
                open_app_key,
                show_details,
                log_lines,
                log_scroll,
                max_log_scroll,
            } => {
                if finished {
                    // Dismiss completed progress modal
                } else if cancellable && !confirm_cancel {
                    // Require a second click before cancelling an in-flight install/operation
                    self.modal = Some(ModalState {
                        title: modal.title,
                        heading: modal.heading,
                        kind: ModalKind::Progress {
                            status_line: "Click Confirm cancel? again to stop this operation.".to_string(),
                            progress_pct,
                            started_at,
                            cancellable: true,
                            confirm_cancel: true,
                            cancel_token,
                            cancel_flag,
                            finished,
                            finished_ok,
                            open_app_key,
                            show_details,
                            log_lines,
                            log_scroll,
                            max_log_scroll,
                        },
                    });
                } else if cancellable {
                    self.active_install_key = None;
                    if let Some(tok) = cancel_token {
                        // Ask helper to cancel in-flight job off-thread; keep modal responsive!
                        self.modal = Some(ModalState {
                            title: modal.title,
                            heading: modal.heading,
                            kind: ModalKind::Progress {
                                status_line: "Cancelling...".to_string(),
                                progress_pct,
                                started_at,
                                cancellable: false,
                                confirm_cancel: false,
                                cancel_token: Some(tok.clone()),
                                cancel_flag,
                                finished,
                                finished_ok,
                                open_app_key,
                                show_details,
                                log_lines,
                                log_scroll,
                                max_log_scroll,
                            },
                        });
                        let (tx, wake, job_id) = (self.bg_tx.clone(), self.wake.clone(), self.active_job_id);
                        std::thread::spawn(move || {
                            if !deb::cancel_helper_job(&tok) {
                                let _ = tx.send(BgEvent::CancelFailed { job_id, token: tok });
                                wake.wake();
                            }
                        });
                    } else {
                        // In-flight download or planning: signal cancel flag, invalidate job_id, dismiss!
                        if let Some(flag) = cancel_flag {
                            flag.store(true, Ordering::Relaxed);
                        }
                        let _ = self.alloc_job_id();
                        self.pending_after_job = None;
                    }
                } else {
                    self.modal = Some(ModalState {
                        title: modal.title,
                        heading: modal.heading,
                        kind: ModalKind::Progress {
                            status_line,
                            progress_pct,
                            started_at,
                            cancellable,
                            confirm_cancel,
                            cancel_token,
                            cancel_flag,
                            finished,
                            finished_ok,
                            open_app_key,
                            show_details,
                            log_lines,
                            log_scroll,
                            max_log_scroll,
                        },
                    });
                }
            }
        }
    }

    // ----------------------------------------------------------------------- P0/P1 Parity Flows

    /// Open the Automatic Updates configuration modal (never invokes `apt autoremove`!).
    pub(crate) fn handle_updates_auto_click(&mut self) {
        self.auto_cfg = auto_updates::load_config(None);
        self.auto_prefs = auto_updates::load_user_prefs();
        self.modal = Some(ModalState {
            title: "Automatic updates".to_string(),
            heading: "Configure automatic update checks and installs".to_string(),
            kind: ModalKind::AutoUpdates {
                cfg: self.auto_cfg.clone(),
                prefs: self.auto_prefs.clone(),
                error: None,
            },
        });
    }

    /// Clean unused packages (`apt autoremove`).
    pub(crate) fn handle_updates_clean_click(&mut self) {
        self.start_apt_change("autoremove", Vec::new(), None, None);
    }

    fn save_auto_updates_modal(&mut self) {
        let Some(ModalState {
            kind: ModalKind::AutoUpdates { cfg, prefs, .. },
            ..
        }) = self.modal.clone()
        else {
            return;
        };
        if let Err(err) = auto_updates::validate(&cfg) {
            self.modal = Some(ModalState {
                title: "Automatic updates".to_string(),
                heading: "Configure automatic update checks and installs".to_string(),
                kind: ModalKind::AutoUpdates {
                    cfg,
                    prefs,
                    error: Some(err),
                },
            });
            return;
        }
        if let Some(why) = aptplan::automation_refusal() {
            self.modal = Some(ModalState {
                title: "Automatic updates".to_string(),
                heading: "Configure automatic update checks and installs".to_string(),
                kind: ModalKind::AutoUpdates {
                    cfg,
                    prefs,
                    error: Some(why.to_string()),
                },
            });
            return;
        }
        let job_id = self.alloc_job_id();
        self.modal = Some(ModalState::progress(
            "Automatic updates",
            "Saving automatic update settings...",
            "Waiting for authorization...",
            None,
        ));
        let tx = self.bg_tx.clone();
        let wake = Arc::clone(&self.wake);
        let _ = job_id;
        std::thread::spawn(move || {
            let (ok, message) = match auto_updates::apply_settings(&cfg, &prefs) {
                Ok(res) => {
                    let ok = deb::helper_ok(&res);
                    if ok {
                        (true, auto_updates::summary_line(&cfg))
                    } else {
                        (
                            false,
                            res.get("note")
                                .and_then(Value::as_str)
                                .unwrap_or("The automatic updates timer could not be updated.")
                                .to_string(),
                        )
                    }
                }
                Err(e) => (false, e),
            };
            let _ = tx.send(BgEvent::AutoSaved {
                ok,
                message,
                cfg,
                prefs,
            });
            wake.wake();
        });
    }

    /// Unified catalog install routing (Flathub, WinBoat prereqs, DaVinci Resolve guided setup,
    /// GE-Proton GitHub SHA-512 installer, official maker `.deb`, and distribution APT archive).
    pub(crate) fn install_catalog_item(&mut self, it: AppItem) {
        self.active_install_key = if it.via == "geproton" || it.key == "ge-proton" {
            None
        } else {
            Some(it.key.clone())
        };
        if it.via == "flathub" {
            if !(self.catalog.flatpak_on && self.catalog.flathub_on) {
                self.page = PageId::Sources;
                return;
            }
            if let Some(ref fid) = it.flatpak_id {
                if !aptplan::valid_flatpak_id(fid) {
                    self.status_note = format!("Invalid Flatpak application ID: {fid}");
                    return;
                }
                self.start_flatpak_job(
                    &format!("Installing {}", it.title),
                    &format!("Installing {} from Flathub...", it.title),
                    vec![
                        "install".into(),
                        "--user".into(),
                        "-y".into(),
                        "--".into(),
                        "flathub".into(),
                        fid.clone(),
                    ],
                );
            }
        } else if it.via == "geproton" || it.key == "ge-proton" {
            self.start_geproton_install();
        } else if it.key == "pro:davinci-resolve" || it.via == "resolve" {
            self.start_resolve_setup();
        } else if it.prog_id.as_deref() == Some("winboat") {
            self.start_winboat_install(it);
        } else if it.pkg_id == steam::PACKAGES[0] {
            self.start_steam_install(it.title);
        } else if it.via == "deb" {
            self.start_deb_program_install(it);
        } else if !it.pkg_id.is_empty() {
            self.start_apt_change("install", vec![it.pkg_id], None, Some(it.title));
        }
    }

    /// Unified catalog removal routing: Flathub apps confirm before `flatpak uninstall`, APT packages use `apt remove`.
    pub(crate) fn handle_detail_remove_click(&mut self, key: &str) {
        self.active_install_key = None;
        let Some(it) = self.catalog.get(key).cloned() else {
            return;
        };
        match resolve_remove_route(&it, &self.catalog.flatpak_apps) {
            RemoveRoute::Flatpak {
                app_id,
                scope_flag,
                title,
            } => {
                self.modal = Some(ModalState {
                    title: "Confirm removal".to_string(),
                    heading: format!("Remove {title}?"),
                    kind: ModalKind::Confirm {
                        lines: vec![
                            ModalLine::header("Will be removed (Flatpak):", true),
                            ModalLine::plain(format!("{title} ({app_id})"), true),
                            ModalLine::plain(
                                "Your personal files and app settings in your home folder are not deleted.",
                                false,
                            ),
                        ],
                        needs_red_tick: false,
                        red_ticked: true,
                        is_error_only: false,
                        confirm_label: "Remove".to_string(),
                        pending_req: None,
                        app_label: title.clone(),
                        cleanup_dir: None,
                        followup: PendingFollowup::FlatpakRemove {
                            app_id,
                            scope_flag,
                            title,
                        },
                        scroll: 0,
                        max_scroll: 0,
                        eula: None,
                    },
                });
            }
            RemoveRoute::Apt { pkg, title } => {
                if !aptplan::critical_packages([pkg.as_str()]).is_empty() {
                    self.status_note = format!(
                        "{title} is a required system package and cannot be removed."
                    );
                    return;
                }
                self.modal = Some(ModalState {
                    title: "Confirm removal".to_string(),
                    heading: format!("Remove {title}?"),
                    kind: ModalKind::Confirm {
                        lines: vec![
                            ModalLine::header("Will be removed:", true),
                            ModalLine::plain(format!("{title} ({pkg})"), true),
                            ModalLine::plain(
                                "Your personal files and app settings in your home folder are not deleted.",
                                false,
                            ),
                        ],
                        needs_red_tick: false,
                        red_ticked: true,
                        is_error_only: false,
                        confirm_label: "Remove".to_string(),
                        pending_req: None,
                        app_label: title.clone(),
                        cleanup_dir: None,
                        followup: PendingFollowup::AptRemove { pkg, title },
                        scroll: 0,
                        max_scroll: 0,
                        eula: None,
                    },
                });
            }
            RemoveRoute::None => {
                if it.via == "geproton" {
                    self.status_note = format!(
                        "GE-Proton builds live in {} and are kept intact for existing game prefixes.",
                        self.catalog.ge_state.compat_dir
                    );
                }
            }
        }
    }

    /// One-click Steam: its packages, then [`PendingFollowup::SteamSetup`].
    pub(crate) fn start_steam_install(&mut self, title: String) {
        if aptplan::automation_refusal().is_none() {
            self.pending_after_job = Some(PendingFollowup::SteamSetup);
        }
        let packages: Vec<String> = steam::PACKAGES.iter().map(|p| p.to_string()).collect();
        if aptplan::automation_refusal().is_some() || steam::i386_enabled() {
            self.start_apt_change("install", packages, None, Some(title));
            return;
        }
        // Without 32-bit packages apt cannot plan this yet; the helper switches them on first.
        self.modal = Some(ModalState {
            title: "Confirm changes".to_string(),
            heading: "These changes will be made to this PC:".to_string(),
            kind: ModalKind::Confirm {
                lines: std::iter::once(ModalLine::plain("Switch on 32-bit (i386) packages, which Steam needs", false))
                    .chain(std::iter::once(ModalLine::header("Will be installed, with what they need:", false)))
                    .chain(packages.iter().map(|p| ModalLine::plain(p.as_str(), false)))
                    .collect(),
                needs_red_tick: false,
                red_ticked: true,
                is_error_only: false,
                confirm_label: "Continue".to_string(),
                pending_req: Some(Box::new(PlanRequest { op: "install".to_string(), packages, ..Default::default() })),
                app_label: title,
                cleanup_dir: None,
                followup: PendingFollowup::SteamSetup,
                scroll: 0,
                max_scroll: 0,
                eula: None,
            },
        });
    }

    /// GE-Proton is installed but is not Steam's default: say why and offer it.
    pub(crate) fn offer_default_tool(&mut self, tool: String, outcome: steam::DefaultOutcome) {
        let (why, note) = match outcome {
            steam::DefaultOutcome::Set => return,
            steam::DefaultOutcome::NoSteam => {
                self.status_note = "Steam is not set up for this account yet.".to_string();
                return;
            }
            steam::DefaultOutcome::NeedsRuntime4 => {
                self.status_note = format!("{tool}: {}.", steam::RUNTIME4_NOTE);
                return;
            }
            steam::DefaultOutcome::KeptOther(cur) => (
                format!("Your default compatibility tool is {cur}. It was not changed."),
                "Games with their own choice keep it either way.",
            ),
            steam::DefaultOutcome::SteamRunning => (
                "Steam is running and would undo the change when it closes.".to_string(),
                "Close Steam completely, then press Make default.",
            ),
        };
        self.modal = Some(ModalState {
            title: "GE-Proton".to_string(),
            heading: format!("{tool} is installed. Make it Steam's default?"),
            kind: ModalKind::Confirm {
                lines: vec![ModalLine::plain(why, false), ModalLine::plain(note, false)],
                needs_red_tick: false,
                red_ticked: true,
                is_error_only: false,
                confirm_label: "Make default".to_string(),
                pending_req: None,
                app_label: String::new(),
                cleanup_dir: None,
                followup: PendingFollowup::SetDefaultTool { tool },
                scroll: 0,
                max_scroll: 0,
                eula: None,
            },
        });
    }

    /// Download, verify SHA-512, and extract the latest GE-Proton release off-thread.
    pub(crate) fn start_geproton_install(&mut self) {
        self.start_geproton_job(false);
    }

    /// GE-Proton job; with `with_steam` the Steam client is fetched first and a build that is
    /// already here is not downloaded again.
    fn start_geproton_job(&mut self, with_steam: bool) {
        let title = if with_steam { "Steam" } else { "GE-Proton" };
        if let Some(why) = aptplan::automation_refusal() {
            self.modal = Some(ModalState::info(
                title,
                "Read-only session",
                vec![ModalLine::plain(why, false)],
                "OK",
            ));
            return;
        }
        let job_id = self.alloc_job_id();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.modal = Some(ModalState::progress_with_flag(
            title,
            if with_steam { "Setting up Steam and GE-Proton..." } else { "Installing latest GE-Proton..." },
            "Connecting...",
            None,
            Some(Arc::clone(&cancel_flag)),
        ));
        let tx = self.bg_tx.clone();
        let wake = Arc::clone(&self.wake);
        std::thread::spawn(move || {
            let tx_p = tx.clone();
            let wake_p = Arc::clone(&wake);
            let report = move |pct: Option<f32>, status: String| {
                let _ = tx_p.send(BgEvent::Progress {
                    job_id,
                    phase: "download".to_string(),
                    pct,
                    status: status.clone(),
                });
                let _ = tx_p.send(BgEvent::LogLine {
                    job_id,
                    line: status,
                });
                wake_p.wake();
            };
            // Without the client the wrapper still works (it asks its own question), so go on.
            let mut steam_note = None;
            if with_steam {
                steam_note = steam::bootstrap(&cancel_flag, |line| report(None, line)).err();
                // No "Processing Vulkan shaders" before the first game; the user can turn it back on.
                if steam_note.is_none() {
                    match steam::disable_shader_precaching_for_home(&paths::home_dir()) {
                        Ok(steam::ShaderOutcome::Set) => {
                            report(None, "Steam shader pre-caching is off (Settings > Downloads).".to_string())
                        }
                        Ok(steam::ShaderOutcome::SteamRunning) => report(
                            None,
                            "Steam is running, so shader pre-caching was left as it is.".to_string(),
                        ),
                        Ok(steam::ShaderOutcome::NoSteam) => {}
                        Err(e) => report(None, format!("Shader pre-caching was left on: {e}")),
                    }
                }
            }
            let mut ge_path = None;
            let res = if cancel_flag.load(Ordering::Relaxed) {
                Err("Download cancelled.".to_string())
            } else {
                report(None, "Checking latest GE-Proton release on GitHub...".to_string());
                geproton::latest_release().and_then(|rel| {
                    let here = geproton::installed_path(&rel.tag).filter(|_| with_steam);
                    if let Some(path) = here {
                        ge_path = Some(path);
                        return Ok(format!("{} is already installed", rel.tag));
                    }
                    let r = geproton::install_latest(rel, &cancel_flag, report.clone())?;
                    dpkg::append_history("ge-proton", std::slice::from_ref(&r.tag), true, Some(0), false);
                    let kept_note = if r.kept_older.is_empty() {
                        String::new()
                    } else {
                        format!(" ({} older build(s) kept)", r.kept_older.len())
                    };
                    let text = format!("Installed {} into {}{}", r.name, r.compat_dirs.first().map(|d| display_path(d)).unwrap_or_else(|| "Steam".to_string()), kept_note);
                    ge_path = Some(r.path);
                    Ok(text)
                })
            };
            let mut offer = None;
            let (mut ok, mut message) = match res {
                Ok(text) => (true, text),
                Err(e) => {
                    let cancelled = cancel_flag.load(Ordering::Relaxed);
                    dpkg::append_history("ge-proton", &["GE-Proton".to_string()], false, Some(1), cancelled);
                    let lead = if with_steam { "Steam is installed, GE-Proton is not: " } else { "" };
                    (false, format!("{lead}{e}"))
                }
            };
            if let Some(path) = ge_path {
                let tool = steam::tool_name(&path);
                match steam::apply_default(&paths::home_dir(), &tool, false) {
                    Ok(steam::DefaultOutcome::Set) => message.push_str(". It is Steam's default compatibility tool."),
                    Ok(steam::DefaultOutcome::NoSteam) => {}
                    Ok(steam::DefaultOutcome::NeedsRuntime4) => {
                        report(None, format!("{tool}: {}.", steam::RUNTIME4_NOTE));
                        message = format!("{message}. {}.", steam::RUNTIME4_NOTE);
                    }
                    Ok(other) => offer = Some((tool, other)),
                    Err(e) => {
                        ok = false;
                        message = format!("{message}, but it is not Steam's default: {e}");
                    }
                }
            }
            if let Some(e) = steam_note {
                ok = false;
                message = format!("{message}. Steam asks once more at its first start: {e}");
            }
            let inst = dpkg::installed_packages();
            let catalog = CatalogStore::load(&inst);
            let history = dpkg::read_history();
            let _ = tx.send(BgEvent::JobFinished {
                job_id,
                ok,
                message,
                inst,
                catalog,
                history,
                refresh_updates: false,
            });
            if let Some((tool, outcome)) = offer.filter(|_| ok) {
                let _ = tx.send(BgEvent::OfferDefaultTool { job_id, tool, outcome });
            }
            wake.wake();
        });
    }

    /// Guided WinBoat installation (`winboat.py` parity): checks KVM, FreeRDP 3, native
    /// Docker/Podman vs Docker Desktop, and disk space before installing prerequisites + latest `.deb`.
    pub(crate) fn start_winboat_install(&mut self, item: AppItem) {
        if let Some(why) = aptplan::automation_refusal() {
            self.modal = Some(ModalState::info(
                "WinBoat",
                "Read-only session",
                vec![ModalLine::plain(why, false)],
                "OK",
            ));
            return;
        }
        let prereqs = catalog::check_winboat_prereqs(&self.inst);
        if prereqs.ready && prereqs.disk_ok && !prereqs.docker_desktop_detected && prereqs.missing_apt.is_empty() {
            self.start_deb_program_install(item);
            return;
        }
        let mut lines = vec![ModalLine::header("WinBoat Host Prerequisites:", false)];
        for sline in &prereqs.summary_lines {
            let red = sline.contains("missing")
                || sline.contains("unsupported")
                || sline.contains("not detected")
                || sline.contains("off in BIOS");
            lines.push(ModalLine::plain(sline.clone(), red));
        }
        if !prereqs.missing_apt.is_empty() {
            lines.push(ModalLine::header("Missing system packages to install first:", false));
            for p in &prereqs.missing_apt {
                lines.push(ModalLine::pkg(p, "APT prerequisite", false));
            }
        }
        if !prereqs.guidance.is_empty() {
            lines.push(ModalLine::plain(prereqs.guidance.clone(), !prereqs.kvm_ready || prereqs.docker_desktop_detected));
        }
        let needs_warn = !prereqs.kvm_ready || (prereqs.docker_desktop_detected && !prereqs.container_ok);
        let confirm_lbl = if prereqs.missing_apt.is_empty() {
            "Download & Install WinBoat"
        } else {
            "Install Prerequisites & WinBoat"
        };
        self.modal = Some(ModalState {
            title: "WinBoat Setup".to_string(),
            heading: "Review virtualization and container prerequisites before installing WinBoat:".to_string(),
            kind: ModalKind::Confirm {
                lines,
                needs_red_tick: needs_warn,
                red_ticked: !needs_warn,
                is_error_only: false,
                confirm_label: confirm_lbl.to_string(),
                pending_req: None,
                app_label: "WinBoat".to_string(),
                cleanup_dir: None,
                followup: PendingFollowup::WinBoatDeb {
                    item: Box::new(item),
                    missing_apt: prereqs.missing_apt,
                },
                scroll: 0,
                max_scroll: 0,
                eula: None,
            },
        });
    }

    /// Guided DaVinci Resolve setup (`resolve_setup.py` parity): open file picker for `.zip`/`.run`.
    pub(crate) fn start_resolve_setup(&mut self) {
        self.open_file_picker(
            PathPromptKind::DaVinciResolve,
            "Select DaVinci Resolve Linux installer (.zip or .run)",
            "DaVinci Resolve (*.zip *.run) | *.zip *.ZIP *.run",
        );
    }

    pub(crate) fn start_resolve_archive_flow(&mut self, path: &Path) {
        let meta = match resolve_setup::inspect_archive(path) {
            Ok(m) => m,
            Err(err) => {
                self.modal = Some(ModalState::info(
                    "DaVinci Resolve Setup",
                    "Could not use selected file",
                    vec![
                        ModalLine::plain(err, true),
                        ModalLine::plain(
                            "Download DaVinci_Resolve_*_Linux.zip (Free or Studio) from Blackmagic Design and select it here.",
                            false,
                        ),
                    ],
                    "Close",
                ));
                return;
            }
        };
        let rs = catalog::resolve_status(&self.inst);
        let mut lines = vec![
            ModalLine::header(
                format!("Detected: DaVinci Resolve {} {}", meta.edition, meta.version),
                false,
            ),
            ModalLine::plain(format!("Installer: {}", meta.run_name), false),
            ModalLine::plain(
                format!(
                    "GPU OpenCL ICD: {} (detected GPU: {})",
                    rs.opencl_icd,
                    rs.gpu_vendor.as_deref().unwrap_or("generic")
                ),
                false,
            ),
            ModalLine::plain(
                format!(
                    "Runtime & OpenCL packages: {}",
                    if rs.missing_packages.is_empty() {
                        "all already installed".to_string()
                    } else {
                        format!("will install {}", rs.missing_packages.join(", "))
                    }
                ),
                false,
            ),
            ModalLine::plain(
                "Post-install fixes: moves conflicting Ubuntu 26.04 GLib/GIO libs into /opt/resolve/libs/_disabled/ and checks StartupWMClass=resolve & HiDPI scaling.",
                false,
            ),
            ModalLine::plain(
                "Blackmagic's official installer runs with full system rights to install into /opt/resolve.",
                true,
            ),
        ];
        if !rs.missing_packages.is_empty() {
            lines.push(ModalLine::header("Missing OpenCL / runtime packages:", false));
            for p in &rs.missing_packages {
                lines.push(ModalLine::pkg(p, "required", false));
            }
        }
        self.modal = Some(ModalState {
            title: format!("Install DaVinci Resolve {}", meta.edition),
            heading: "Guided Pro Tools installation plan:".to_string(),
            kind: ModalKind::Confirm {
                lines,
                needs_red_tick: true,
                red_ticked: false,
                is_error_only: false,
                confirm_label: format!("Install Resolve {}", meta.edition),
                pending_req: None,
                app_label: format!("DaVinci Resolve {}", meta.edition),
                cleanup_dir: None,
                followup: PendingFollowup::ResolveInstall {
                    source_path: meta.source_path,
                    edition: meta.edition,
                    version: meta.version,
                    missing_apt: rs.missing_packages,
                },
                scroll: 0,
                max_scroll: 0,
                eula: None,
            },
        });
    }

    fn start_resolve_extract_and_helper(
        &mut self,
        source_path: PathBuf,
        edition: String,
        version: String,
    ) {
        if let Some(why) = aptplan::automation_refusal() {
            self.modal = Some(ModalState::info(
                "DaVinci Resolve",
                "Read-only session",
                vec![ModalLine::plain(why, false)],
                "OK",
            ));
            return;
        }
        let job_id = self.alloc_job_id();
        let token = deb::new_token();
        self.modal = Some(ModalState::progress(
            format!("Installing DaVinci Resolve {edition} {version}"),
            format!("Preparing DaVinci Resolve {edition} installer..."),
            "Extracting & verifying SHA-256 checksum...",
            Some(token.clone()),
        ));
        let tx = self.bg_tx.clone();
        let wake = Arc::clone(&self.wake);
        std::thread::spawn(move || {
            let staged = match resolve_setup::extract_installer(&source_path, None) {
                Ok(s) => s,
                Err(err) => {
                    let inst = dpkg::installed_packages();
                    let catalog = CatalogStore::load(&inst);
                    let history = dpkg::read_history();
                    let _ = tx.send(BgEvent::JobFinished {
                        job_id,
                        ok: false,
                        message: err,
                        inst,
                        catalog,
                        history,
                        refresh_updates: false,
                    });
                    wake.wake();
                    return;
                }
            };
            let _ = tx.send(BgEvent::Progress {
                job_id,
                phase: "authorize".to_string(),
                pct: None,
                status: format!(
                    "Extracted {} (SHA-256 verified). Waiting for authorization...",
                    staged.name
                ),
            });
            wake.wake();
            let payload = json!({
                "installer": staged.path.to_string_lossy(),
                "sha256": staged.sha256,
                "token": token,
            });
            let tx_sig = tx.clone();
            let wake_sig = Arc::clone(&wake);
            let res = deb::call_helper_method_streaming("InstallResolve", &payload, &token, move |sig| {
                match sig {
                    HelperSignal::Progress { phase, percent, text } => {
                        let _ = tx_sig.send(BgEvent::Progress {
                            job_id,
                            phase: phase.clone(),
                            pct: if percent > 0.0 { Some(percent) } else { None },
                            status: phase_status_text(&phase, &text),
                        });
                    }
                    HelperSignal::Step { phase, package, percent, text } => {
                        let msg = if text.trim().is_empty() {
                            format!("{phase} {package}")
                        } else {
                            text
                        };
                        let _ = tx_sig.send(BgEvent::Progress {
                            job_id,
                            phase,
                            pct: if percent > 0.0 { Some(percent) } else { None },
                            status: msg,
                        });
                    }
                    HelperSignal::Output(line) => {
                        let _ = tx_sig.send(BgEvent::LogLine { job_id, line });
                    }
                    // This request does not route package questions (no `debconf`) nor downloads in parallel.
                    HelperSignal::Question { .. } | HelperSignal::Transfer(_) => {}
                }
                wake_sig.wake();
            });
            cleanup_temp_dir(staged.staging_dir.as_deref());
            let (ok, message) = match res {
                Ok(v) => {
                    let ok = deb::helper_ok(&v);
                    dpkg::append_history(
                        "install-resolve",
                        &[format!("DaVinci Resolve {edition} {version}")],
                        ok,
                        Some(if ok { 0 } else { 1 }),
                        false,
                    );
                    if ok {
                        (
                            true,
                            format!("Installed DaVinci Resolve {edition} {version} cleanly."),
                        )
                    } else {
                        (
                            false,
                            v.get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("DaVinci Resolve installation failed.")
                                .to_string(),
                        )
                    }
                }
                Err(e) => (false, e),
            };
            let inst = dpkg::installed_packages();
            let catalog = CatalogStore::load(&inst);
            let history = dpkg::read_history();
            let _ = tx.send(BgEvent::JobFinished {
                job_id,
                ok,
                message,
                inst,
                catalog,
                history,
                refresh_updates: false,
            });
            wake.wake();
        });
    }

    /// Open Package Rollback modal listing rollback update sets + `/var/log/apt/history.log` entries.
    pub(crate) fn open_rollback_modal(&mut self) {
        self.rollback_sets = rollback::load_rollback_sets(None, &self.inst);
        self.apt_history = rollback::load_apt_history(None, 30);
        if self.rollback_sets.is_empty() && self.apt_history.is_empty() {
            self.modal = Some(ModalState::info(
                "Package Rollback",
                "No rollback history found",
                vec![ModalLine::plain(
                    "No update sets in /var/lib/nfua-install/rollback/ or APT transactions in /var/log/apt/history.log were found.",
                    false,
                )],
                "OK",
            ));
            return;
        }
        self.modal = Some(ModalState {
            title: "Package Rollback".to_string(),
            heading: "Select a recent update set or APT transaction to revert:".to_string(),
            kind: ModalKind::Rollback {
                sets: self.rollback_sets.clone(),
                apt_history: self.apt_history.clone(),
                selected: 0,
                scroll: 0,
                max_scroll: 0,
            },
        });
    }

    fn execute_rollback_selected(&mut self) {
        let Some(ModalState {
            kind:
                ModalKind::Rollback {
                    sets,
                    apt_history,
                    selected,
                    ..
                },
            ..
        }) = self.modal.take()
        else {
            return;
        };

        if selected < sets.len() {
            let s = &sets[selected];
            if !s.undoable {
                self.modal = Some(ModalState::info(
                    "Cannot undo update set",
                    format!("Update set {} cannot be undone", s.id),
                    vec![ModalLine::plain(
                        if s.why.is_empty() {
                            "This update set is no longer revertable.".to_string()
                        } else {
                            s.why.clone()
                        },
                        true,
                    )],
                    "Close",
                ));
                return;
            }
            let mut lines = vec![ModalLine::header(
                format!("Revert update set {} ({} changes):", s.id, s.changes.len()),
                true,
            )];
            let mut acc_rm = Vec::new();
            let mut acc_dn = Vec::new();
            for c in &s.changes {
                if c.action == "install" {
                    acc_rm.push(c.name.clone());
                    lines.push(ModalLine::pkg(&c.name, "will be removed", true));
                } else {
                    acc_dn.push(c.name.clone());
                    lines.push(ModalLine::pkg(
                        &c.name,
                        format!(
                            "{} -> {}",
                            c.to.as_deref().unwrap_or("?"),
                            c.from.as_deref().unwrap_or("?")
                        ),
                        true,
                    ));
                }
            }
            self.modal = Some(ModalState {
                title: "Confirm update rollback".to_string(),
                heading: "These packages will be downgraded or removed to undo the update:".to_string(),
                kind: ModalKind::Confirm {
                    lines,
                    needs_red_tick: true,
                    red_ticked: false,
                    is_error_only: false,
                    confirm_label: "Undo Update".to_string(),
                    pending_req: None,
                    app_label: format!("Undo {}", s.id),
                    cleanup_dir: None,
                    followup: PendingFollowup::RollbackUndoSet {
                        set_id: s.id.clone(),
                        accept_remove: acc_rm,
                        accept_downgrade: acc_dn,
                    },
                    scroll: 0,
                    max_scroll: 0,
                eula: None,
                },
            });
            return;
        }

        let hist_idx = selected.saturating_sub(sets.len());
        let Some(entry) = apt_history.get(hist_idx) else {
            return;
        };
        match rollback::build_history_revert_request(entry) {
            Ok(req) => {
                if let Some(why) = aptplan::automation_refusal() {
                    self.modal = Some(ModalState::info(
                        "Package Rollback",
                        "Read-only session",
                        vec![ModalLine::plain(why, false)],
                        "OK",
                    ));
                    return;
                }
                let label = format!("Revert {}", entry.start_date);
                self.start_apt_plan_async(req, label, aptplan::simulate, |_, _, _| Ok(()));
            }
            Err(err) => {
                self.modal = Some(ModalState::info(
                    "Package Rollback",
                    "Cannot revert transaction",
                    vec![ModalLine::plain(err, true)],
                    "Close",
                ));
            }
        }
    }

    fn start_undo_set_helper(
        &mut self,
        set_id: String,
        accept_remove: Vec<String>,
        accept_downgrade: Vec<String>,
    ) {
        if let Some(why) = aptplan::automation_refusal() {
            self.modal = Some(ModalState::info(
                "Undo update",
                "Read-only session",
                vec![ModalLine::plain(why, false)],
                "OK",
            ));
            return;
        }
        let token = deb::new_token();
        let job_id = self.alloc_job_id();
        self.modal = Some(ModalState::progress(
            "Undoing update",
            format!("Reverting update set {set_id}..."),
            "Waiting for authorization...",
            Some(token.clone()),
        ));
        let tx = self.bg_tx.clone();
        let wake = Arc::clone(&self.wake);
        std::thread::spawn(move || {
            let payload = json!({
                "token": token,
                "set": set_id,
                "accept": {
                    "remove": accept_remove,
                    "downgrade": accept_downgrade,
                }
            });
            let tx_sig = tx.clone();
            let wake_sig = Arc::clone(&wake);
            let res = deb::call_helper_method_streaming("Undo", &payload, &token, move |sig| {
                match sig {
                    HelperSignal::Progress { phase, percent, text } => {
                        let _ = tx_sig.send(BgEvent::Progress {
                            job_id,
                            phase: phase.clone(),
                            pct: if percent > 0.0 { Some(percent) } else { None },
                            status: phase_status_text(&phase, &text),
                        });
                    }
                    HelperSignal::Step { phase, package, percent, text } => {
                        let _ = tx_sig.send(BgEvent::Progress {
                            job_id,
                            phase,
                            pct: if percent > 0.0 { Some(percent) } else { None },
                            status: if text.is_empty() { package } else { text },
                        });
                    }
                    HelperSignal::Output(line) => {
                        let _ = tx_sig.send(BgEvent::LogLine { job_id, line });
                    }
                    // This request does not route package questions (no `debconf`) nor downloads in parallel.
                    HelperSignal::Question { .. } | HelperSignal::Transfer(_) => {}
                }
                wake_sig.wake();
            });
            let (ok, message) = match res {
                Ok(v) => {
                    let ok = deb::helper_ok(&v);
                    dpkg::append_history("undo", std::slice::from_ref(&set_id), ok, Some(if ok { 0 } else { 1 }), false);
                    if ok {
                        (true, format!("Reverted update set {set_id}."))
                    } else {
                        (
                            false,
                            v.get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("Undo failed.")
                                .to_string(),
                        )
                    }
                }
                Err(e) => (false, e),
            };
            let inst = dpkg::installed_packages();
            let catalog = CatalogStore::load(&inst);
            let history = dpkg::read_history();
            let _ = tx.send(BgEvent::JobFinished {
                job_id,
                ok,
                message,
                inst,
                catalog,
                history,
                refresh_updates: true,
            });
            wake.wake();
        });
    }

    /// Real NFUA Extras installation handling `apt:`, `flatpak:`, and module/script steps.
    pub(crate) fn handle_extras_install(&mut self) {
        let plan = plan_extras_action(
            &self.catalog.extras,
            self.selected_extra,
            &self.inst,
            &self.catalog.flatpak_apps,
            false,
        );
        if plan.apt_pkgs.is_empty() && plan.flatpak_ids.is_empty() && plan.local_steps.is_empty() {
            self.status_note = "Selected NFUA Extras are already installed.".to_string();
            return;
        }
        if !plan.apt_pkgs.is_empty() {
            let mut apt_pkgs = plan.apt_pkgs;
            let then_steam = apt_pkgs.iter().any(|p| p == steam::PACKAGES[0]);
            if then_steam {
                apt_pkgs.extend(steam::PACKAGES[1..].iter().map(|p| p.to_string()));
            }
            if !plan.flatpak_ids.is_empty() || !plan.local_steps.is_empty() {
                self.pending_after_job = Some(PendingFollowup::ExtrasFlatpakAndSteps {
                    flatpak_ids: plan.flatpak_ids,
                    local_steps: plan.local_steps,
                    is_remove: false,
                    then_steam,
                });
            } else if then_steam {
                self.pending_after_job = Some(PendingFollowup::SteamSetup);
            }
            self.start_apt_change(
                "install",
                apt_pkgs,
                None,
                Some("NFUA Extras".to_string()),
            );
        } else {
            self.start_extras_local_and_flatpak(plan.flatpak_ids, plan.local_steps, false);
        }
    }

    /// Real NFUA Extras removal handling `apt:`, `flatpak:`, and `--undo` module/script steps.
    pub(crate) fn handle_extras_remove(&mut self) {
        let plan = plan_extras_action(
            &self.catalog.extras,
            self.selected_extra,
            &self.inst,
            &self.catalog.flatpak_apps,
            true,
        );
        if plan.apt_pkgs.is_empty() && plan.flatpak_ids.is_empty() && plan.local_steps.is_empty() {
            self.status_note = "Nothing installed to remove for the selected NFUA Extra.".to_string();
            return;
        }
        if !plan.apt_pkgs.is_empty() {
            if !plan.flatpak_ids.is_empty() || !plan.local_steps.is_empty() {
                self.pending_after_job = Some(PendingFollowup::ExtrasFlatpakAndSteps {
                    flatpak_ids: plan.flatpak_ids,
                    local_steps: plan.local_steps,
                    is_remove: true,
                    then_steam: false,
                });
            }
            self.start_apt_change(
                "remove",
                plan.apt_pkgs,
                None,
                Some("NFUA Extras".to_string()),
            );
        } else {
            self.start_extras_local_and_flatpak(plan.flatpak_ids, plan.local_steps, true);
        }
    }

    fn start_extras_local_and_flatpak(
        &mut self,
        flatpak_ids: Vec<String>,
        local_steps: Vec<(String, Vec<String>, PathBuf)>,
        is_remove: bool,
    ) {
        if let Some(why) = aptplan::automation_refusal() {
            self.modal = Some(ModalState::info(
                "NFUA Extras",
                "Read-only session",
                vec![ModalLine::plain(why, false)],
                "OK",
            ));
            return;
        }
        let job_id = self.alloc_job_id();
        let verb = if is_remove { "Removing" } else { "Installing" };
        self.modal = Some(ModalState::progress(
            format!("{verb} NFUA Extras"),
            format!("{verb} selected components..."),
            "Running user-space setup steps...",
            None,
        ));
        let fp_apps = self.catalog.flatpak_apps.clone();
        let tx = self.bg_tx.clone();
        let wake = Arc::clone(&self.wake);
        std::thread::spawn(move || {
            let mut all_ok = true;
            let mut last_err = String::new();
            for fid in &flatpak_ids {
                if !aptplan::valid_flatpak_id(fid) {
                    all_ok = false;
                    last_err = format!("Invalid Flatpak application ID: {fid}");
                    continue;
                }
                let scope_flag = if fp_apps.iter().any(|a| a.id == *fid && a.scope == "system") {
                    "--system"
                } else {
                    "--user"
                };
                let args: Vec<String> = if is_remove {
                    vec!["uninstall".into(), scope_flag.into(), "-y".into(), "--".into(), fid.clone()]
                } else {
                    vec!["install".into(), "--user".into(), "-y".into(), "--".into(), "flathub".into(), fid.clone()]
                };
                let _ = tx.send(BgEvent::Progress {
                    job_id,
                    phase: "install".to_string(),
                    pct: None,
                    status: format!("{verb} Flatpak {fid}..."),
                });
                wake.wake();
                match Command::new("flatpak")
                    .args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .output()
                {
                    Ok(o) if o.status.success() => {}
                    Ok(o) => {
                        all_ok = false;
                        last_err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                    }
                    Err(e) => {
                        all_ok = false;
                        last_err = format!("Could not run flatpak: {e}");
                    }
                }
            }
            for (name, argv, cwd) in &local_steps {
                let Some((prog, rest)) = argv.split_first() else { continue };
                let _ = tx.send(BgEvent::Progress {
                    job_id,
                    phase: "install".to_string(),
                    pct: None,
                    status: format!("{verb} {name}..."),
                });
                wake.wake();
                match Command::new(prog)
                    .args(rest)
                    .current_dir(cwd)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .output()
                {
                    Ok(o) if o.status.success() => {
                        for ln in String::from_utf8_lossy(&o.stdout).lines() {
                            if !ln.trim().is_empty() {
                                let _ = tx.send(BgEvent::LogLine {
                                    job_id,
                                    line: ln.trim().to_string(),
                                });
                            }
                        }
                        wake.wake();
                    }
                    Ok(o) => {
                        all_ok = false;
                        let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                        last_err = if err.is_empty() {
                            format!("{name} step exited with {}", o.status)
                        } else {
                            err
                        };
                    }
                    Err(e) => {
                        all_ok = false;
                        last_err = format!("Could not run {name} step: {e}");
                    }
                }
            }
            let op = if is_remove { "extras-remove" } else { "extras-install" };
            let names: Vec<String> = flatpak_ids
                .into_iter()
                .chain(local_steps.into_iter().map(|(n, _, _)| n))
                .collect();
            dpkg::append_history(op, &names, all_ok, Some(if all_ok { 0 } else { 1 }), false);
            let inst = dpkg::installed_packages();
            let catalog = CatalogStore::load(&inst);
            let history = dpkg::read_history();
            let msg = if all_ok {
                "Done!".to_string()
            } else if last_err.is_empty() {
                "Some NFUA Extras steps failed.".to_string()
            } else {
                last_err
            };
            let _ = tx.send(BgEvent::JobFinished {
                job_id,
                ok: all_ok,
                message: msg,
                inst,
                catalog,
                history,
                refresh_updates: false,
            });
            wake.wake();
        });
    }

    /// Install the currently inspected `.deb` OR `.AppImage` file.
    pub(crate) fn handle_deb_install_click(&mut self) {
        let Some(info) = self.opened_file.clone() else {
            return;
        };
        if !info.problems.is_empty() {
            return;
        }
        if info.kind == "deb" {
            self.start_apt_change_with_hash(
                "deb",
                Vec::new(),
                Some(info.path),
                Some(info.sha256),
                Some(info.name),
            );
        } else if info.kind == "appimage" {
            self.start_appimage_install(PathBuf::from(&info.path), info.name);
        }
    }

    /// Install an `.AppImage` into `~/Applications/` with `.desktop` entry & icon (user space).
    pub(crate) fn start_appimage_install(&mut self, src: PathBuf, label: String) {
        if let Some(why) = aptplan::automation_refusal() {
            self.modal = Some(ModalState::info(
                "Install AppImage",
                "Read-only session",
                vec![ModalLine::plain(why, false)],
                "OK",
            ));
            return;
        }
        let job_id = self.alloc_job_id();
        self.modal = Some(ModalState::progress(
            format!("Installing {label}"),
            format!("Installing {label} into ~/Applications..."),
            "Copying AppImage, extracting icon, and registering desktop entry...",
            None,
        ));
        let tx = self.bg_tx.clone();
        let wake = Arc::clone(&self.wake);
        std::thread::spawn(move || {
            let (ok, message) = match appimage::install(&src, None) {
                Ok(res) => {
                    dpkg::append_history("appimage-install", std::slice::from_ref(&res.name), true, Some(0), false);
                    (
                        true,
                        format!(
                            "Installed {} into {} and added to launcher.",
                            res.name,
                            display_path(&res.file)
                        ),
                    )
                }
                Err(e) => {
                    dpkg::append_history("appimage-install", &[label], false, Some(1), false);
                    (false, e)
                }
            };
            let inst = dpkg::installed_packages();
            let catalog = CatalogStore::load(&inst);
            let history = dpkg::read_history();
            let _ = tx.send(BgEvent::JobFinished {
                job_id,
                ok,
                message,
                inst,
                catalog,
                history,
                refresh_updates: false,
            });
            wake.wake();
        });
    }

    /// Confirm before removing the selected AppImage from `~/Applications/`, menu entry, icon, and manifest.
    pub(crate) fn handle_appimage_remove(&mut self) {
        self.active_install_key = None;
        let Some(idx) = self.selected_appimage else {
            return;
        };
        let Some(entry) = self.appimages.get(idx).cloned() else {
            return;
        };
        self.modal = Some(ModalState {
            title: "Confirm removal".to_string(),
            heading: format!("Remove {}?", entry.name),
            kind: ModalKind::Confirm {
                lines: vec![
                    ModalLine::header("Will be removed (AppImage):", true),
                    ModalLine::plain(
                        format!("{} ({})", entry.name, display_path(Path::new(&entry.file))),
                        true,
                    ),
                    ModalLine::plain(
                        "This removes the AppImage file, menu shortcut, and icon.",
                        false,
                    ),
                ],
                needs_red_tick: false,
                red_ticked: true,
                is_error_only: false,
                confirm_label: "Remove".to_string(),
                pending_req: None,
                app_label: entry.name.clone(),
                cleanup_dir: None,
                followup: PendingFollowup::AppImageRemove {
                    id: entry.id,
                    name: entry.name,
                },
                scroll: 0,
                max_scroll: 0,
                eula: None,
            },
        });
    }

    /// Open a native file picker (`nfua-filedialog` / `zenity` / `kdialog`) off-thread, falling
    /// back cleanly to an interactive in-app Path Prompt modal when no external picker is available.
    fn open_file_picker(&mut self, kind: PathPromptKind, title: &str, zenity_filter: &str) {
        if aptplan::is_automation_session() {
            self.open_path_prompt_modal(kind);
            return;
        }
        let tx = self.bg_tx.clone();
        let wake = Arc::clone(&self.wake);
        let title_s = title.to_string();
        let filter_s = zenity_filter.to_string();
        std::thread::spawn(move || {
            let try_pick = |prog: &str, args: &[&str]| -> Option<Option<PathBuf>> {
                let out = Command::new(prog)
                    .args(args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .output()
                    .ok()?;
                if out.status.success() {
                    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !p.is_empty() {
                        return Some(Some(PathBuf::from(p)));
                    }
                }
                // Picker ran and user cancelled
                Some(None)
            };

            let picked = try_pick(
                "zenity",
                &[
                    "--file-selection",
                    &format!("--title={title_s}"),
                    &format!("--file-filter={filter_s}"),
                ],
            )
            .or_else(|| {
                let kfilter = match kind {
                    PathPromptKind::AppImage => "*.AppImage *.appimage|AppImage files",
                    PathPromptKind::DaVinciResolve => "*.zip *.run|DaVinci Resolve installers",
                };
                try_pick("kdialog", &["--getopenfilename", ".", kfilter, "--title", &title_s])
            });

            match picked {
                Some(maybe_path) => {
                    let _ = tx.send(BgEvent::FilePicked {
                        kind,
                        path: maybe_path,
                        fallback_prompt: false,
                    });
                }
                None => {
                    let _ = tx.send(BgEvent::FilePicked {
                        kind,
                        path: None,
                        fallback_prompt: true,
                    });
                }
            }
            wake.wake();
        });
    }

    pub(crate) fn open_path_prompt_modal(&mut self, kind: PathPromptKind) {
        let (title, heading) = match kind {
            PathPromptKind::AppImage => (
                "Add an AppImage",
                "Enter or paste the full path to an .AppImage file:",
            ),
            PathPromptKind::DaVinciResolve => (
                "Select DaVinci Resolve Installer",
                "Enter or paste the path to DaVinci_Resolve_*_Linux.zip or .run:",
            ),
        };
        self.modal = Some(ModalState {
            title: title.to_string(),
            heading: heading.to_string(),
            kind: ModalKind::PathPrompt {
                kind,
                text: String::new(),
                cursor: 0,
                sel_anchor: None,
                dragging: false,
                view_start: 0,
                text_rect: RectI { x: 0, y: 0, w: 0, h: 0 },
                click_count: 0,
                last_click_at: None,
                last_click_pos: (0, 0),
                error: None,
            },
        });
    }

    fn submit_path_prompt(&mut self) {
        let Some(ModalState {
            kind: ModalKind::PathPrompt { kind, text, cursor, sel_anchor, view_start, text_rect, .. },
            title,
            heading,
        }) = self.modal.take()
        else {
            return;
        };
        let raw = text.trim().trim_matches('"').trim_matches('\'');
        if raw.is_empty() {
            self.modal = Some(ModalState {
                title,
                heading,
                kind: ModalKind::PathPrompt {
                    kind,
                    text,
                    cursor,
                    sel_anchor,
                    dragging: false,
                    view_start,
                    text_rect,
                    click_count: 0,
                    last_click_at: None,
                    last_click_pos: (0, 0),
                    error: Some("Please enter a file path.".to_string()),
                },
            });
            return;
        }
        let expanded = if let Some(rest) = raw.strip_prefix("~/") {
            nfua_common_rs::paths::home_dir().join(rest)
        } else {
            PathBuf::from(raw)
        };
        if !expanded.is_file() {
            self.modal = Some(ModalState {
                title,
                heading,
                kind: ModalKind::PathPrompt {
                    kind,
                    text,
                    cursor,
                    sel_anchor,
                    dragging: false,
                    view_start,
                    text_rect,
                    click_count: 0,
                    last_click_at: None,
                    last_click_pos: (0, 0),
                    error: Some(format!("File not found: {}", display_path(&expanded))),
                },
            });
            return;
        }
        match kind {
            PathPromptKind::AppImage => self.open_file(&expanded),
            PathPromptKind::DaVinciResolve => self.start_resolve_archive_flow(&expanded),
        }
    }

    fn open_url(&mut self, url: &str) {
        if !url.starts_with("https://") {
            return;
        }
        if aptplan::is_automation_session() {
            self.status_note = format!("External link (read-only): {url}");
            return;
        }
        spawn_reaped(Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            );
        self.status_note = format!("Opened {url} in your browser.");
    }

    fn launch_app(&mut self, item: &AppItem) {
        if aptplan::is_automation_session() {
            self.status_note = format!("Launch {} skipped in read-only session.", item.title);
            return;
        }
        if self.is_launching(&item.key) {
            self.status_note = if item.pkg_id == steam::PACKAGES[0] {
                "Steam is already unpacking & starting in the background — please wait a few seconds.".to_string()
            } else {
                format!("{} is already starting in the background — please wait.", item.title)
            };
            return;
        }
        let flatpak = item
            .flatpak_id
            .as_ref()
            .filter(|_| item.installed_version.as_deref() == Some("Flathub"));
        let argv = match flatpak {
            Some(id) => vec!["flatpak".to_string(), "run".to_string(), id.clone()],
            None => launch::resolve(&item.pkg_id, &launch::Places::system()),
        };
        let res = launch::start(&argv);
        if res.is_ok() {
            let hold = Self::launch_hold_duration(&item.pkg_id);
            self.launching_apps.insert(item.key.clone(), (Instant::now(), hold));
            if item.pkg_id == steam::PACKAGES[0] {
                self.status_note = "Steam is unpacking & starting in the background — first launch takes ~15–30 s, all good!".to_string();
                spawn_reaped(Command::new("notify-send")
                    .args([
                        "-a", "App Installer",
                        "-i", "steam",
                        "Starting Steam",
                        "Unpacking Steam runtime in the background (~15–30 s on first launch) — no need to click again!",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    );
            } else if item.pkg_id == "epic-games-launcher" {
                self.status_note = "Starting Epic Games Store in the background — window will appear shortly...".to_string();
                spawn_reaped(Command::new("notify-send")
                    .args([
                        "-a", "App Installer",
                        "-i", "EpicGamesLauncher",
                        "Starting Epic Games Store",
                        "Loading in the background — window will appear shortly.",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    );
            } else {
                self.status_note = launch::note(&item.title, &res);
            }
        } else {
            self.status_note = launch::note(&item.title, &res);
        }
    }

    fn status_map(&self) -> serde_json::Map<String, Value> {
        let mut obj = serde_json::Map::new();
        obj.insert("app".into(), json!("nfua-install"));
        obj.insert("name".into(), json!("App Installer"));
        obj.insert("version".into(), json!("0.2.0"));
        obj.insert("backend".into(), json!("rust-x11-shm"));
        obj.insert("scale".into(), json!(((self.scale as f64) * 100.0).round() / 100.0));
        obj.insert("read_only".into(), json!(aptplan::is_automation_session()));
        obj.insert("helper".into(), json!(deb::helper_installed()));
        obj.insert("running".into(), json!(true));
        obj.insert("pid".into(), json!(std::process::id()));
        obj.insert("page".into(), json!(self.page.as_str()));
        obj.insert("category".into(), json!(self.active_cat));
        obj.insert("catalog_count".into(), json!(self.catalog.items.len()));
        obj.insert("dpkg_count".into(), json!(self.inst.len()));
        obj.insert("scan_ms".into(), json!(self.scan_ms));
        obj.insert("open_ms".into(), json!(self.last_open_ms));
        for (k, v) in theme::status_fields(ThemeTarget::Apps) {
            obj.insert(k, v);
        }
        obj
    }
}

/// Show a path with the home folder as `~`, so window text (and every screenshot of it) never
/// carries the account name. Paths outside the home folder are shown unchanged.
pub(crate) fn display_path(p: &Path) -> String {
    display_path_with_home(p, &paths::home_dir())
}

fn display_path_with_home(p: &Path, home: &Path) -> String {
    if home.as_os_str().is_empty() || home == Path::new("/") {
        return p.display().to_string();
    }
    match p.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

/// Start a fire-and-forget helper (`xdg-open`, `notify-send`) and collect its exit status on a
/// short-lived thread, so no zombie stays behind while the window is open.
fn spawn_reaped(cmd: &mut Command) -> bool {
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

/// Printable character for a key press under its modifier / XKB group `state`, or `None` for
/// function keys. Unlike the old ASCII-only check this accepts Ukrainian (and any Unicode) text.
/// `level3_mask` is the live AltGr modifier (see [`xkb::level3_mask`]).
fn typed_char(tkeys: &CoreKeymap, level3_mask: u16, keycode: u8, state: u16) -> Option<char> {
    keysym_to_char(tkeys.lookup_with_level3(keycode, state, level3_mask))
}

/// Word-wrap text into lines that fit inside `max_w` physical pixels.
fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    lpx: f32,
    scale: f32,
    role: FontRole,
    max_w: i32,
    max_lines: usize,
) -> Vec<String> {
    if max_w <= 8 || s.is_empty() || max_lines == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for para in s.split('\n') {
        if para.trim().is_empty() {
            if out.len() < max_lines {
                out.push(String::new());
            }
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            let w = text.measure_width(&cand, lpx, scale, role);
            if w <= max_w {
                cur = cand;
                continue;
            }
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                if out.len() >= max_lines {
                    return out;
                }
            }
            // A single token wider than the line (URL, host name, path) is broken into pieces
            // instead of running past the edge, where it used to be clipped silently.
            let mut pieces = break_long_word(word, max_w, |t| text.measure_width(t, lpx, scale, role));
            cur = pieces.pop().unwrap_or_default();
            for piece in pieces {
                out.push(piece);
                if out.len() >= max_lines {
                    return out;
                }
            }
        }
        if !cur.is_empty() && out.len() < max_lines {
            out.push(cur);
        }
        if out.len() >= max_lines {
            break;
        }
    }
    out
}

/// Split one over-wide token into pieces that each fit `max_w` (as measured by `measure`).
/// Prefers to break right after a `.`, `/`, `-`, `_` or `?` when one falls in the second half of
/// a piece, so host names and paths stay readable; otherwise breaks at the last fitting char.
fn break_long_word(word: &str, max_w: i32, mut measure: impl FnMut(&str) -> i32) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let rest: String = chars[start..].iter().collect();
        if measure(&rest) <= max_w {
            out.push(rest);
            break;
        }
        // Longest prefix that fits (always at least one char, so the loop advances).
        let mut end = start + 1;
        while end < chars.len() {
            let cand: String = chars[start..=end].iter().collect();
            if measure(&cand) > max_w {
                break;
            }
            end += 1;
        }
        let min_break = start + (end - start) / 2;
        if let Some(pos) = (min_break..end).rev().find(|&i| matches!(chars[i], '.' | '/' | '-' | '_' | '?')) {
            end = pos + 1;
        }
        out.push(chars[start..end].iter().collect());
        start = end;
    }
    out
}

/// Word-wrap text into at most `max_lines` lines, cleanly eliding the final line with `...`
/// whenever the text does not fit — guarantees descriptions NEVER overflow their card bounds.
fn wrap_lines_elided(
    text: &mut TextEngine,
    s: &str,
    lpx: f32,
    scale: f32,
    role: FontRole,
    max_w: i32,
    max_lines: usize,
) -> Vec<String> {
    if max_w <= 12 || s.is_empty() || max_lines == 0 {
        return Vec::new();
    }
    let words: Vec<&str> = s.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut idx = 0usize;
    while idx < words.len() && out.len() < max_lines {
        let is_last = out.len() + 1 == max_lines;
        if is_last {
            let rem = words[idx..].join(" ");
            out.push(elide_text(text, &rem, lpx, scale, role, max_w));
            break;
        }
        let mut cur = String::new();
        while idx < words.len() {
            let w = words[idx];
            let cand = if cur.is_empty() {
                w.to_string()
            } else {
                format!("{cur} {w}")
            };
            if text.measure_width(&cand, lpx, scale, role) <= max_w || cur.is_empty() {
                cur = cand;
                idx += 1;
            } else {
                break;
            }
        }
        if text.measure_width(&cur, lpx, scale, role) > max_w {
            cur = elide_text(text, &cur, lpx, scale, role, max_w);
        }
        out.push(cur);
    }
    out
}

/// Elide a single-line string with `...` to fit within `max_w` physical pixels.
fn elide_text(text: &mut TextEngine, s: &str, lpx: f32, scale: f32, role: FontRole, max_w: i32) -> String {
    if max_w <= 12 || text.measure_width(s, lpx, scale, role) <= max_w {
        return s.to_string();
    }
    let dots = "...";
    let dw = text.measure_width(dots, lpx, scale, role);
    let mut out = String::new();
    for ch in s.chars() {
        let mut cand = out.clone();
        cand.push(ch);
        if text.measure_width(&cand, lpx, scale, role) + dw > max_w {
            break;
        }
        out = cand;
    }
    out.push_str(dots);
    out
}

/// Compute a crisp rounded button width at true HiDPI font metrics so button labels never clip.
fn calc_button_width(
    text: &mut TextEngine,
    label: &str,
    scale: f32,
    with_shield: bool,
    min_logical_w: i32,
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let lbl = strings::tr_dyn(label);
    let tw = text.measure_width(&lbl, pt(9.0), scale, FontRole::UiBold);
    let sh = if with_shield { s(14) + s(6) } else { 0 };
    (tw + sh + s(26)).max(s(min_logical_w))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PillKind {
    Primary,
    Secondary,
    Installed,
    Working,
    Danger,
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    default_btn: bool,
    enabled: bool,
    hovered: bool,
    with_shield: bool,
) {
    let kind = if default_btn {
        PillKind::Primary
    } else {
        PillKind::Secondary
    };
    draw_pill_button(surf, text, pal, scale, x, y, w, h, label, kind, enabled, hovered, with_shield, false);
}

fn spinner_angle_deg() -> f32 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let ms = EPOCH.get_or_init(Instant::now).elapsed().as_millis() % 900;
    (ms as f32) * (360.0 / 900.0)
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    kind: PillKind,
    enabled: bool,
    hovered: bool,
    with_shield: bool,
    full_pill: bool,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let radius = if full_pill { h / 2 } else { s(7) };
    let bdr_w = s(1).max(1);

    let (bg, bdr, fg, role, draw_check) = if !enabled {
        (
            pal.field,
            Some(pal.button_border_disabled),
            pal.text_disabled,
            FontRole::UiRegular,
            false,
        )
    } else {
        match kind {
            PillKind::Primary => {
                let fill = if hovered { pal.accent_hover } else { pal.accent };
                (fill, None, theme::contrast_ink(fill), FontRole::UiBold, false)
            }
            PillKind::Secondary => (
                if hovered { pal.button_hover } else { pal.button },
                Some(if hovered { pal.card_border_hover } else { pal.button_border }),
                pal.text,
                FontRole::UiRegular,
                false,
            ),
            PillKind::Installed => {
                if hovered {
                    (
                        pal.critical_bg,
                        Some(pal.critical),
                        pal.critical,
                        FontRole::UiBold,
                        false,
                    )
                } else {
                    (
                        pal.installed_bg,
                        Some(pal.installed_border),
                        pal.installed_fg,
                        FontRole::UiBold,
                        true,
                    )
                }
            }
            PillKind::Working => (
                blend_rgb(pal.card, pal.accent, if pal.dark { 0.26 } else { 0.14 }),
                Some(pal.accent),
                if pal.dark { (0x93, 0xc5, 0xfd) } else { pal.accent },
                FontRole::UiBold,
                false,
            ),
            PillKind::Danger => (
                if hovered {
                    blend_rgb(pal.critical_bg, pal.critical, if pal.dark { 0.24 } else { 0.12 })
                } else {
                    pal.critical_bg
                },
                Some(pal.critical),
                pal.critical,
                FontRole::UiBold,
                false,
            ),
        }
    };

    fill_rounded_rect(surf, x, y, w, h, radius, bg);
    if let Some(bc) = bdr {
        stroke_rounded_rect(surf, (x, y, w, h), radius, bdr_w, bc);
    }

    let lpx = if full_pill { pt(8.5) } else { pt(9.0) };
    let (asc, desc, _) = text.line_metrics(lpx, scale, role);
    let draw_spinner = enabled && kind == PillKind::Working;
    let icon_sz = if with_shield {
        s(14)
    } else if draw_spinner {
        s(13)
    } else if draw_check {
        s(12)
    } else {
        0
    };
    let icon_gap = if icon_sz > 0 { s(5) } else { 0 };
    let max_lbl_w = (w - icon_sz - icon_gap - s(12)).max(s(24));
    let lbl = strings::tr_dyn(label);
    let vis = elide_text(text, &lbl, lpx, scale, role, max_lbl_w);
    let tw = text.measure_width(&vis, lpx, scale, role);
    let total_w = icon_sz + icon_gap + tw;
    let start_x = x + ((w - total_w) / 2).max(s(6));
    if with_shield {
        draw_shield_icon(surf, start_x, y + (h - icon_sz) / 2, icon_sz, fg);
    } else if draw_spinner {
        draw_spinner_icon(surf, start_x, y + (h - icon_sz) / 2, icon_sz, fg, spinner_angle_deg());
    } else if draw_check {
        draw_check_icon(surf, start_x, y + (h - icon_sz) / 2, icon_sz, fg);
    }
    let baseline = y + (h + asc - desc) / 2;
    surf.draw_text(
        text,
        start_x + icon_sz + icon_gap,
        baseline,
        x + w - s(5),
        &vis,
        lpx,
        scale,
        role,
        fg,
    );
}

/// Draw a compact rounded status / source pill badge and return its physical pixel width.
#[allow(clippy::too_many_arguments)]
fn draw_badge_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    y: i32,
    h: i32,
    label: &str,
    bg: (u8, u8, u8),
    bdr: Option<(u8, u8, u8)>,
    fg: (u8, u8, u8),
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let lpx = pt(7.8);
    let role = FontRole::UiBold;
    let lbl = strings::tr_dyn(label);
    let tw = text.measure_width(&lbl, lpx, scale, role);
    let pw = tw + s(14);
    let r = h / 2;
    fill_rounded_rect(surf, x, y, pw, h, r, bg);
    if let Some(bc) = bdr {
        stroke_rounded_rect(surf, (x, y, pw, h), r, s(1).max(1), bc);
    }
    let (a, d, _) = text.line_metrics(lpx, scale, role);
    surf.draw_text(
        text,
        x + s(7),
        y + (h + a - d) / 2,
        x + pw - s(4),
        &lbl,
        lpx,
        scale,
        role,
        fg,
    );
    pw
}

/// Compact rounded working pill badge with a live circling spinner before the label.
#[allow(clippy::too_many_arguments)]
fn draw_working_badge_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    y: i32,
    h: i32,
    label: &str,
    bg: (u8, u8, u8),
    bdr: Option<(u8, u8, u8)>,
    fg: (u8, u8, u8),
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let lpx = pt(7.8);
    let role = FontRole::UiBold;
    let sp_sz = s(11);
    let sp_gap = s(5);
    let lbl = strings::tr_dyn(label);
    let tw = text.measure_width(&lbl, lpx, scale, role);
    let pw = sp_sz + sp_gap + tw + s(14);
    let r = h / 2;
    fill_rounded_rect(surf, x, y, pw, h, r, bg);
    if let Some(bc) = bdr {
        stroke_rounded_rect(surf, (x, y, pw, h), r, s(1).max(1), bc);
    }
    draw_spinner_icon(surf, x + s(6), y + (h - sp_sz) / 2, sp_sz, fg, spinner_angle_deg());
    let (a, d, _) = text.line_metrics(lpx, scale, role);
    surf.draw_text(
        text,
        x + s(6) + sp_sz + sp_gap,
        y + (h + a - d) / 2,
        x + pw - s(4),
        &lbl,
        lpx,
        scale,
        role,
        fg,
    );
    pw
}

/// Sleek modern interactive rounded scrollbar (`14px` logical slot, `16px` hitzone, hover/drag feedback).
#[allow(clippy::too_many_arguments)]
fn draw_scrollbar(
    surf: &mut ShmSurface,
    pal: &Palette,
    scale: f32,
    x: i32,
    y: i32,
    h: i32,
    scroll: i32,
    max_scroll: i32,
    target: ScrollTarget,
    hovered: bool,
    dragging: bool,
) -> Option<ScrollbarGeom> {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let sw = s(SCROLLBAR_W_LPX);
    if max_scroll <= 0 || h <= s(24) {
        return None;
    }
    let (ty, thumb_h) = compute_scrollbar_thumb(y, h, scroll, max_scroll, s(28));
    let hit_pad = s(2).max(1);
    let track_rect = RectI {
        x: x - hit_pad,
        y,
        w: sw + hit_pad,
        h,
    };
    let thumb_rect = RectI {
        x: track_rect.x,
        y: ty,
        w: track_rect.w,
        h: thumb_h,
    };

    if hovered || dragging {
        let rail_w = s(10).max(4).min(sw);
        let rail_x = x + (sw - rail_w) / 2;
        let rail_col = blend_rgb(
            pal.scroll_track,
            pal.line,
            if pal.dark { 0.36 } else { 0.45 },
        );
        fill_rounded_rect(surf, rail_x, y, rail_w, h, rail_w / 2, rail_col);
    }

    let thumb_w = if hovered || dragging {
        s(8).max(4).min(sw)
    } else {
        s(6).max(3).min(sw)
    };
    let thumb_x = x + (sw - thumb_w) / 2;
    let thumb_col = if dragging {
        theme::ensure_visible_on_bg(pal.accent, pal.scroll_track, 3.8)
    } else if hovered {
        blend_rgb(
            pal.scroll_handle,
            pal.text,
            if pal.dark { 0.38 } else { 0.32 },
        )
    } else {
        pal.scroll_handle
    };
    fill_rounded_rect(surf, thumb_x, ty, thumb_w, thumb_h, thumb_w / 2, thumb_col);

    Some(ScrollbarGeom {
        track_rect,
        thumb_rect,
        max_scroll,
        target,
    })
}

#[allow(clippy::too_many_arguments)]
fn render_all(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut AppIcons,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
) -> Vec<HitRect> {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let mut hits: Vec<HitRect> = Vec::new();
    st.detail_rect = (0, 0, 0, 0);
    st.scrollbars.clear();

    surf.fill_rect(0, 0, w, h, pal.canvas);

    // ----------------------------------------------------------------- Left Navigation Rail (224 logical px)
    let sb_w = s(SIDEBAR_W);
    surf.fill_rect(0, 0, sb_w, h, pal.sidebar);
    surf.fill_rect(sb_w - s(1).max(1), 0, s(1).max(1), h, pal.line);

    // Sleek brand header with strict 90-degree sharp 3x3 NFUA logo (zero rounded wrapper!)
    let logo_sz = s(22);
    let hdr_x = s(12);
    let hdr_y = s(16);
    surf.draw_nfua_logo_3x3(hdr_x, hdr_y, logo_sz);
    let (ba, bd, _) = text.line_metrics(pt(11.0), scale, FontRole::UiBold);
    let title_x = hdr_x + logo_sz + s(9);
    let title_max_w = (sb_w - title_x - s(8)).max(s(40));
    let title_vis = elide_text(text, i18n::tr("App Installer"), pt(11.0), scale, FontRole::UiBold, title_max_w);
    surf.draw_text(
        text,
        title_x,
        hdr_y + (logo_sz + ba - bd) / 2,
        sb_w - s(8),
        &title_vis,
        pt(11.0),
        scale,
        FontRole::UiBold,
        pal.text,
    );

    let pending_updates = st
        .updates_plan
        .as_ref()
        .filter(|p| p.ok)
        .map(AptPlan::updates_waiting)
        .unwrap_or(0);

    let nav_items: &[(PageId, &str, SidebarIconKind)] = &[
        (PageId::Browse, "Apps", SidebarIconKind::Apps),
        (PageId::Updates, "Updates", SidebarIconKind::Updates),
        (PageId::Extras, "NFUA Extras", SidebarIconKind::Extras),
        (PageId::Sources, "Sources & History", SidebarIconKind::SourcesHistory),
    ];
    let mut ny = s(54);
    let row_h = s(36);
    let row_inset = s(8);
    let row_w = sb_w - row_inset * 2 - s(1);
    let ic_sz = s(20);
    for (pid, label, ic_kind) in nav_items {
        let selected = st.page == *pid;
        let hovered = st.is_hovered(row_inset, ny, row_w, row_h);
        let row_bg = if selected {
            pal.nav_active
        } else if hovered {
            pal.nav_hover
        } else {
            pal.sidebar
        };
        let vis_accent = theme::ensure_visible_on_bg(pal.accent, row_bg, 3.5);
        if selected {
            fill_rounded_rect(surf, row_inset, ny, row_w, row_h, s(6), pal.nav_active);
            // Crisp 3px rounded left accent indicator bar
            let bar_w = s(3).max(2);
            let bar_h = s(18);
            fill_rounded_rect(
                surf,
                row_inset,
                ny + (row_h - bar_h) / 2,
                bar_w,
                bar_h,
                bar_w / 2,
                vis_accent,
            );
        } else if hovered {
            fill_rounded_rect(surf, row_inset, ny, row_w, row_h, s(6), pal.nav_hover);
        }
        let ix = row_inset + s(11);
        let iy = ny + (row_h - ic_sz) / 2;
        let icon_ink = if selected {
            vis_accent
        } else if hovered {
            theme::ensure_visible_on_bg(pal.text, row_bg, 4.5)
        } else {
            theme::ensure_visible_on_bg(pal.text_dim, row_bg, 3.2)
        };
        draw_sidebar_icon(surf, ix, iy, ic_sz, *ic_kind, icon_ink, vis_accent, selected);
        let role = if selected {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let (na, nd, _) = text.line_metrics(pt(9.5), scale, role);
        let baseline = ny + (row_h + na - nd) / 2;
        let badge_reserve = if *pid == PageId::Updates && pending_updates > 0 {
            s(32)
        } else {
            0
        };
        surf.draw_text(
            text,
            ix + ic_sz + s(10),
            baseline,
            row_inset + row_w - s(8) - badge_reserve,
            i18n::tr(label),
            pt(9.5),
            scale,
            role,
            if selected || hovered { pal.text } else { pal.text_dim },
        );

        // Live badge count on Updates when updates are available
        if *pid == PageId::Updates && pending_updates > 0 {
            let cnt_str = if pending_updates > 99 {
                "99+".to_string()
            } else {
                pending_updates.to_string()
            };
            let bh = s(18);
            let tw = text.measure_width(&cnt_str, pt(7.8), scale, FontRole::UiBold);
            let bw = (tw + s(12)).max(s(22));
            let bx = row_inset + row_w - bw - s(6);
            let by = ny + (row_h - bh) / 2;
            fill_rounded_rect(surf, bx, by, bw, bh, bh / 2, pal.accent);
            let (ca, cd, _) = text.line_metrics(pt(7.8), scale, FontRole::UiBold);
            surf.draw_text(
                text,
                bx + (bw - tw) / 2,
                by + (bh + ca - cd) / 2,
                bx + bw - s(2),
                &cnt_str,
                pt(7.8),
                scale,
                FontRole::UiBold,
                theme::contrast_ink(pal.accent),
            );
        }

        hits.push(HitRect {
            x: row_inset,
            y: ny,
            w: row_w,
            h: row_h,
            action: HitAction::Sidebar(*pid),
            cursor: CursorKind::Pointer,
        });
        ny += row_h + s(3);
    }

    // Subtle footer stats at bottom of navigation rail
    let inst_curated = st.catalog.items.iter().filter(|it| it.installed).count();
    let foot_str = format!(
        "{} {} \u{00b7} {} {}",
        inst_curated,
        i18n::tr("installed"),
        st.catalog.items.len(),
        i18n::tr("apps")
    );
    let (fa, _, fh) = text.line_metrics(pt(8.2), scale, FontRole::UiRegular);
    let foot_y = h - fh - s(14);
    if foot_y > ny + s(20) {
        surf.fill_rect(s(14), foot_y - s(10), sb_w - s(28), s(1).max(1), pal.line);
        surf.draw_text(
            text,
            s(14),
            foot_y + fa,
            sb_w - s(12),
            &foot_str,
            pt(8.2),
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    // ----------------------------------------------------------------- Right Main Area
    let mut content_y = 0;
    let rx = sb_w;
    let rw = (w - sb_w).max(s(200));

    if st.read_only_banner {
        let bh = s(30);
        let bx = rx + s(18);
        let bw = rw - s(36);
        fill_rounded_rect(surf, bx, s(10), bw, bh, s(7), pal.alpha_bg);
        stroke_rounded_rect(surf, (bx, s(10), bw, bh), s(7), s(1).max(1), pal.alpha_border);
        let (ra, rd, _) = text.line_metrics(pt(8.5), scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            bx + s(12),
            s(10) + (bh + ra - rd) / 2,
            bx + bw - s(12),
            i18n::tr("Read-only: started from an automation session. Searching and checking plans still work."),
            pt(8.5),
            scale,
            FontRole::UiRegular,
            pal.alpha_fg,
        );
        content_y = bh + s(14);
    }

    match st.page {
        PageId::Browse => render_browse_page(surf, text, icons, st, pal, scale, rx, content_y, rw, h - content_y, &mut hits),
        PageId::Updates => render_updates_page(surf, text, icons, st, pal, scale, rx, content_y, rw, h - content_y, &mut hits),
        PageId::Extras => render_extras_page(surf, text, icons, st, pal, scale, rx, content_y, rw, h - content_y, &mut hits),
        PageId::Sources => render_sources_page(surf, text, icons, st, pal, scale, rx, content_y, rw, h - content_y, &mut hits),
        PageId::Deb | PageId::AppImage => render_file_page(surf, text, st, pal, scale, rx, content_y, rw, h - content_y, &mut hits),
    }

    // ----------------------------------------------------------------- Modal Overlay (Confirm / Progress / R39 Error)
    if st.modal.is_some() {
        hits.clear();
        st.scrollbars.clear();
        render_modal(surf, text, st, pal, scale, w, h, &mut hits);
    }
    if st.licence_prompt.is_some() {
        hits.clear();
        st.scrollbars.clear();
        render_licence_prompt(surf, text, st, pal, scale, w, h, &mut hits);
    }

    // Visual pressed highlight for whichever hit rect is actively held down
    if let Some(ref pa) = st.pressed_action {
        if let Some(hr) = hits
            .iter()
            .find(|hr| hr.action == *pa && hr.contains(st.mouse_x, st.mouse_y))
        {
            let rad = (hr.h / 2).min(s(8));
            let shade = if pal.dark { (0, 0, 0) } else { (15, 23, 42) };
            nfua_common_rs::modern_ui::fill_rounded_rect_alpha(surf, hr.x, hr.y, hr.w, hr.h, rad, shade, 0.18);
            stroke_rounded_rect(surf, (hr.x, hr.y, hr.w, hr.h), rad, s(1).max(1), pal.accent);
        }
    }

    hits
}

/// Rows of a licence reader: (text, is_title, is_blank). Paragraphs are wrapped to `wrap_w`.
fn eula_rows(text: &mut TextEngine, doc: &licence::EulaDoc, scale: f32, wrap_w: i32) -> Vec<(String, bool, bool)> {
    let mut rows = Vec::new();
    if !doc.title.trim().is_empty() {
        for l in wrap_lines(text, doc.title.trim(), pt(9.5), scale, FontRole::UiBold, wrap_w, 1000) {
            rows.push((l, true, false));
        }
        rows.push((String::new(), false, true));
    }
    for para in licence::display_paragraphs(&doc.text) {
        if para.is_empty() {
            rows.push((String::new(), false, true));
            continue;
        }
        for l in wrap_lines(text, &para, pt(9.0), scale, FontRole::UiRegular, wrap_w, 10_000) {
            rows.push((l, false, false));
        }
    }
    rows
}

/// A calm, scrollable licence reader (neutral card, regular text, own scrollbar).
#[allow(clippy::too_many_arguments)]
fn draw_eula_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    r: RectI,
    body: Result<&licence::EulaDoc, &str>,
    scroll: &mut i32,
    max_scroll: &mut i32,
    target: ScrollTarget,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, s(8), pal.field);
    stroke_rounded_rect(surf, (r.x, r.y, r.w, r.h), s(8), s(1).max(1), pal.field_border);
    let sb_w = s(SCROLLBAR_W_LPX);
    let pad = s(12);
    let wrap_w = r.w - pad * 2 - sb_w - s(4);
    let (ra, _, rlh) = text.line_metrics(pt(9.0), scale, FontRole::UiRegular);
    let (ta, _, tlh) = text.line_metrics(pt(9.5), scale, FontRole::UiBold);
    let rows: Vec<(String, bool, bool)> = match body {
        Ok(doc) => {
            let mut v = eula_rows(text, doc, scale, wrap_w);
            v.push((String::new(), false, true));
            for l in wrap_lines(text, &format!("Text read from {}.", doc.source), pt(9.0), scale, FontRole::UiRegular, wrap_w, 4) {
                v.push((l, false, false));
            }
            v
        }
        Err(msg) => wrap_lines(text, msg, pt(9.0), scale, FontRole::UiRegular, wrap_w, 40)
            .into_iter()
            .map(|l| (l, false, false))
            .collect(),
    };
    let step = |t: bool| if t { tlh + s(3) } else { rlh + s(3) };
    let content_h: i32 = rows.iter().map(|(_, t, _)| step(*t)).sum::<i32>() + pad * 2;
    *max_scroll = (content_h - r.h).max(0);
    *scroll = (*scroll).clamp(0, *max_scroll);
    let mut y = r.y + pad - *scroll;
    let dim = body.is_err();
    for (line, is_title, blank) in &rows {
        let lh = if *is_title { tlh } else { rlh };
        if !blank && y >= r.y + s(2) && y + lh <= r.y + r.h - s(2) {
            let (role, size, asc) = if *is_title { (FontRole::UiBold, pt(9.5), ta) } else { (FontRole::UiRegular, pt(9.0), ra) };
            let col = if dim { pal.text_dim } else { pal.text };
            surf.draw_text(text, r.x + pad, y + asc, r.x + r.w - pad - sb_w, line, size, scale, role, col);
        }
        y += step(*is_title);
    }
    if *max_scroll > 0 {
        let (hov, drag) = st.scrollbar_visual_state(target);
        if let Some(geom) =
            draw_scrollbar(surf, pal, scale, r.x + r.w - sb_w - s(2), r.y + s(4), r.h - s(8), *scroll, *max_scroll, target, hov, drag)
        {
            st.scrollbars.push(geom);
        }
    }
}

/// The confirm dialog's licence reader (loading / text / could not be read).
fn draw_eula_reader(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    r: RectI,
    e: &mut EulaView,
) {
    let (mut sc, mut mx) = (e.scroll, e.max_scroll);
    let missing;
    let body = match &e.state {
        EulaState::Ready(doc) => Ok(doc),
        EulaState::Loading => Err("Reading the End-User License Agreement from the package..."),
        EulaState::Missing(why) => {
            missing = format!(
                "{why} The package presents its End-User License Agreement while it is set up: App Installer \
                 then shows it to you in full, and you accept or decline it there. Nothing is accepted for you."
            );
            Err(missing.as_str())
        }
    };
    draw_eula_text(surf, text, st, pal, scale, r, body, &mut sc, &mut mx, ScrollTarget::ModalEula);
    e.scroll = sc;
    e.max_scroll = mx;
}

/// A running job's package presents its licence: the full text, a tick, Accept / Decline.
#[allow(clippy::too_many_arguments)]
fn render_licence_prompt(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let Some(mut p) = st.licence_prompt.take() else { return };
    surf.dim_all(105);
    let (mx, my, mw, mh) = compute_modal_rect(w, h, 640, 600, scale);
    let pad = s(20);
    fill_rounded_rect(surf, mx, my, mw, mh, s(12), pal.card);
    stroke_rounded_rect(surf, (mx, my, mw, mh), s(12), s(1).max(1), pal.card_border_hover);
    let (ta, _, tlh) = text.line_metrics(pt(12.0), scale, FontRole::UiBold);
    let (la, _, llh) = text.line_metrics(pt(9.5), scale, FontRole::UiRegular);
    let (ba, _, blh) = text.line_metrics(pt(9.0), scale, FontRole::UiBold);
    let mut y = my + s(18);
    surf.draw_text(text, mx + pad, y + ta, mx + mw - pad, i18n::tr("End-User License Agreement"), pt(12.0), scale, FontRole::UiBold, pal.text);
    y += tlh + s(4);
    let sub = i18n::tr("{pkg} asks you to accept its publisher's licence before it is set up.")
        .replace("{pkg}", &p.doc.package);
    for l in wrap_lines(text, &sub, pt(9.5), scale, FontRole::UiRegular, mw - pad * 2, 2) {
        surf.draw_text(text, mx + pad, y + la, mx + mw - pad, &l, pt(9.5), scale, FontRole::UiRegular, pal.text_dim);
        y += llh + s(2);
    }
    y += s(8);
    let btn_h = s(32);
    let tick_h = s(44);
    let r = RectI { x: mx + pad, y, w: mw - pad * 2, h: (my + mh - s(16) - btn_h - tick_h - s(8) - y).max(s(60)) };
    let (mut sc, mut msc) = (p.scroll, p.max_scroll);
    draw_eula_text(surf, text, st, pal, scale, r, Ok(&p.doc), &mut sc, &mut msc, ScrollTarget::LicencePrompt);
    p.scroll = sc;
    p.max_scroll = msc;
    let ty = r.y + r.h + s(10);
    let cb = s(16);
    draw_checkbox(surf, r.x, ty + s(2), cb, p.ticked, (pal.field, pal.accent, pal.accent));
    for (i, l) in wrap_lines(text, i18n::tr(licence::TICK_TEXT), pt(9.0), scale, FontRole::UiBold, r.w - cb - s(10), 2).iter().enumerate() {
        surf.draw_text(text, r.x + cb + s(8), ty + (i as i32) * (blh + s(2)) + ba, mx + mw - pad, l, pt(9.0), scale, FontRole::UiBold, pal.text);
    }
    hits.push(HitRect { x: r.x, y: ty - s(4), w: r.w, h: tick_h, action: HitAction::LicenceTick, cursor: CursorKind::Pointer });
    let by = my + mh - s(16) - btn_h;
    let bw_dec = calc_button_width(text, "Decline", scale, false, 96);
    let bw_ok = calc_button_width(text, "Accept", scale, true, 110);
    let dx = mx + mw - pad - bw_dec;
    let ox = dx - s(10) - bw_ok;
    let hov = |x: i32, bw: i32| st.mouse_x >= x && st.mouse_x < x + bw && st.mouse_y >= by && st.mouse_y < by + btn_h;
    let (ok_hov, dec_hov) = (hov(ox, bw_ok), hov(dx, bw_dec));
    draw_button(surf, text, pal, scale, ox, by, bw_ok, btn_h, "Accept", p.ticked, p.ticked, p.ticked && ok_hov, false);
    draw_button(surf, text, pal, scale, dx, by, bw_dec, btn_h, "Decline", !p.ticked, true, dec_hov, false);
    if p.ticked {
        hits.push(HitRect { x: ox, y: by, w: bw_ok, h: btn_h, action: HitAction::LicenceAccept, cursor: CursorKind::Pointer });
    }
    hits.push(HitRect { x: dx, y: by, w: bw_dec, h: btn_h, action: HitAction::LicenceDecline, cursor: CursorKind::Pointer });
    st.licence_prompt = Some(p);
}

/// Render strictly centered, never-clipped 200% HiDPI modal (`Confirm changes` or live `Progress`).
#[allow(clippy::too_many_arguments)]
fn render_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let m_x = st.mouse_x;
    let m_y = st.mouse_y;
    let m_hov = |x: i32, y: i32, bw: i32, bh: i32| m_x >= x && m_x < x + bw && m_y >= y && m_y < y + bh;
    let Some(mut modal) = st.modal.take() else { return };

    surf.dim_all(105);

    let (ta, _, th_line) = text.line_metrics(pt(12.0), scale, FontRole::UiBold);
    let (la, ld, lh_line) = text.line_metrics(pt(9.5), scale, FontRole::UiRegular);
    let (ba, _, bh_line) = text.line_metrics(pt(9.0), scale, FontRole::UiRegular);

    match &mut modal.kind {
        ModalKind::Confirm {
            lines,
            needs_red_tick,
            red_ticked,
            is_error_only,
            confirm_label,
            pending_req,
            followup,
            scroll,
            max_scroll,
            eula,
            ..
        } => {
            let tick_text = tick_label(pending_req.as_deref(), lines, eula.as_deref());
            // With a licence to read the dialog is taller: the change list on top, the text below.
            let (pref_w, pref_h) = if eula.is_some() { (640, 640) } else { (580, 440) };
            let (mx, my, mw, mh) = compute_modal_rect(w, h, pref_w, pref_h, scale);
            let pad = s(20);
            fill_rounded_rect(surf, mx, my, mw, mh, s(12), pal.card);
            stroke_rounded_rect(surf, (mx, my, mw, mh), s(12), s(1).max(1), pal.card_border_hover);

            // Header with icon tile + bold 12pt title + 9.5pt subtitle (zero overlap!)
            let tile_sz = s(40);
            let ic_sz = s(24);
            let hdr_y = my + s(18);
            fill_rounded_rect(surf, mx + pad, hdr_y, tile_sz, tile_sz, s(9), pal.icon_tile);
            draw_cube_icon(
                surf,
                mx + pad + (tile_sz - ic_sz) / 2,
                hdr_y + (tile_sz - ic_sz) / 2,
                ic_sz,
                pal.accent,
            );
            let tx = mx + pad + tile_sz + s(12);
            let tx_max = mx + mw - pad;
            let modal_title = strings::tr_dyn(&modal.title);
            surf.draw_text(
                text,
                tx,
                hdr_y + ta,
                tx_max,
                &modal_title,
                pt(12.0),
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let head_y = hdr_y + th_line + s(4);
            let modal_heading = strings::tr_dyn(&modal.heading);
            surf.draw_text(
                text,
                tx,
                head_y + la,
                tx_max,
                &modal_heading,
                pt(9.5),
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );

            let list_x = mx + pad;
            let list_y = (head_y + lh_line + s(12)).max(hdr_y + tile_sz + s(12));
            let list_w = mw - pad * 2;
            let btn_h = s(32);
            let red_block_h = if *needs_red_tick { s(44) } else { 0 };
            let bot_reserved = red_block_h + btn_h + s(30);
            let avail_h = (my + mh - list_y - bot_reserved).max(s(90));
            // The licence reader gets most of the room; the change list keeps at least a few rows.
            let (list_h, eula_y, eula_h) = match eula {
                Some(_) => {
                    let lh = (avail_h * 30 / 100).max(s(72));
                    let gap = s(10);
                    (lh, list_y + lh + gap, (avail_h - lh - gap).max(s(60)))
                }
                None => (avail_h, 0, 0),
            };

            fill_rounded_rect(surf, list_x, list_y, list_w, list_h, s(8), pal.field);
            stroke_rounded_rect(surf, (list_x, list_y, list_w, list_h), s(8), s(1).max(1), pal.line);

            let sb_w = s(SCROLLBAR_W_LPX);
            let inner_w = list_w - sb_w - s(6);
            let row_step = lh_line + s(5);

            // Pre-compute wrapped rows so total scroll height is exact
            enum DrawRow {
                Header(String, bool),
                Pkg(String, String, bool),
                Plain(String, bool),
            }
            let mut rows: Vec<DrawRow> = Vec::new();
            for ml in lines.iter() {
                if ml.is_header {
                    rows.push(DrawRow::Header(ml.text.clone(), ml.is_red));
                } else if let Some(ref ver) = ml.version {
                    rows.push(DrawRow::Pkg(ml.text.clone(), ver.clone(), ml.is_red));
                } else {
                    for wl in wrap_lines(text, &ml.text, pt(9.5), scale, FontRole::UiRegular, inner_w - s(16), 12) {
                        rows.push(DrawRow::Plain(wl, ml.is_red));
                    }
                }
            }

            let content_h = (rows.len() as i32) * row_step + s(12);
            *max_scroll = (content_h - list_h).max(0);
            *scroll = (*scroll).clamp(0, *max_scroll);

            let ver_col_x = list_x + (inner_w * 58 / 100);
            let mut ly = list_y + s(8) - *scroll;
            for row in &rows {
                if ly >= list_y + s(4) && ly + lh_line <= list_y + list_h - s(4) {
                    match row {
                        DrawRow::Header(txt, is_red) => {
                            let fg = if *is_red { pal.critical } else { pal.text };
                            surf.draw_text(
                                text,
                                list_x + s(12),
                                ly + la,
                                list_x + inner_w - s(8),
                                txt,
                                pt(9.5),
                                scale,
                                FontRole::UiBold,
                                fg,
                            );
                        }
                        DrawRow::Pkg(name, ver, is_red) => {
                            let name_fg = if *is_red { pal.critical } else { pal.text };
                            let ver_fg = if *is_red { pal.critical } else { pal.text_dim };
                            let nvis = elide_text(
                                text,
                                name,
                                pt(9.5),
                                scale,
                                FontRole::UiRegular,
                                (ver_col_x - (list_x + s(24)) - s(8)).max(s(40)),
                            );
                            let vvis = elide_text(
                                text,
                                ver,
                                pt(9.0),
                                scale,
                                FontRole::UiRegular,
                                (list_x + inner_w - ver_col_x - s(8)).max(s(40)),
                            );
                            surf.draw_text(
                                text,
                                list_x + s(24),
                                ly + la,
                                ver_col_x - s(6),
                                &nvis,
                                pt(9.5),
                                scale,
                                FontRole::UiRegular,
                                name_fg,
                            );
                            surf.draw_text(
                                text,
                                ver_col_x,
                                ly + la,
                                list_x + inner_w - s(6),
                                &vvis,
                                pt(9.0),
                                scale,
                                FontRole::UiRegular,
                                ver_fg,
                            );
                        }
                        DrawRow::Plain(txt, is_red) => {
                            let fg = if *is_red { pal.critical } else { pal.text };
                            surf.draw_text(
                                text,
                                list_x + s(12),
                                ly + la,
                                list_x + inner_w - s(8),
                                txt,
                                pt(9.5),
                                scale,
                                FontRole::UiRegular,
                                fg,
                            );
                        }
                    }
                }
                ly += row_step;
            }

            if *max_scroll > 0 {
                let (sb_hov, sb_drag) = st.scrollbar_visual_state(ScrollTarget::ModalConfirm);
                if let Some(geom) = draw_scrollbar(
                    surf,
                    pal,
                    scale,
                    list_x + list_w - sb_w - s(2),
                    list_y + s(4),
                    list_h - s(8),
                    *scroll,
                    *max_scroll,
                    ScrollTarget::ModalConfirm,
                    sb_hov,
                    sb_drag,
                ) {
                    st.scrollbars.push(geom);
                }
            }

            st.eula_rect = RectI { x: 0, y: 0, w: 0, h: 0 };
            if let Some(e) = eula.as_deref_mut() {
                let r = RectI { x: list_x, y: eula_y, w: list_w, h: eula_h };
                st.eula_rect = r;
                draw_eula_reader(surf, text, st, pal, scale, r, e);
            }
            let tick_top = if eula.is_some() { eula_y + eula_h } else { list_y + list_h };
            // Removals are a warning (red); a licence alone is a calm, readable choice.
            let red_pkgs = lines.iter().any(|l| l.is_red && l.version.is_some());
            let tick_col = if red_pkgs || eula.is_none() { pal.critical } else { pal.text };
            let tick_box = if red_pkgs || eula.is_none() { pal.critical } else { pal.accent };
            let tick_off = eula.as_ref().is_some_and(|e| matches!(e.state, EulaState::Loading));
            if *needs_red_tick {
                let ty = tick_top + s(10);
                let cb = s(16);
                let (tick_col, tick_box) = if tick_off { (pal.text_disabled, pal.text_disabled) } else { (tick_col, tick_box) };
                draw_checkbox(surf, list_x, ty + s(2), cb, *red_ticked, (pal.field, tick_box, tick_box));
                let warn_lines = wrap_lines(
                    text,
                    &strings::tr_dyn(tick_text),
                    pt(9.0),
                    scale,
                    FontRole::UiBold,
                    list_w - cb - s(10),
                    2,
                );
                for (wi, wl) in warn_lines.iter().enumerate() {
                    surf.draw_text(
                        text,
                        list_x + cb + s(8),
                        ty + (wi as i32) * (bh_line + s(2)) + ba,
                        mx + mw - pad,
                        wl,
                        pt(9.0),
                        scale,
                        FontRole::UiBold,
                        tick_col,
                    );
                }
                if !tick_off {
                    hits.push(HitRect {
                        x: list_x,
                        y: ty - s(4),
                        w: list_w,
                        h: red_block_h,
                        action: HitAction::ModalRedTick,
                        cursor: CursorKind::Pointer,
                    });
                }
            }

            let by = my + mh - s(16) - btn_h;
            if *is_error_only {
                let bw = calc_button_width(text, confirm_label, scale, false, 96);
                let bx = mx + mw - pad - bw;
                draw_button(surf, text, pal, scale, bx, by, bw, btn_h, confirm_label, true, true, m_hov(bx, by, bw, btn_h), false);
                hits.push(HitRect {
                    x: bx,
                    y: by,
                    w: bw,
                    h: btn_h,
                    action: HitAction::ModalCancel,
                    cursor: CursorKind::Pointer,
                });
            } else {
                let is_danger_confirm = matches!(
                    followup,
                    PendingFollowup::FlatpakRemove { .. }
                        | PendingFollowup::AptRemove { .. }
                        | PendingFollowup::AppImageRemove { .. }
                ) || confirm_label.eq_ignore_ascii_case("Remove");
                let ok_shield = !matches!(
                    followup,
                    PendingFollowup::FlatpakRemove { .. } | PendingFollowup::AppImageRemove { .. }
                );
                let bw_cancel = calc_button_width(text, "Cancel", scale, false, 96);
                let bw_ok = calc_button_width(text, confirm_label, scale, ok_shield, 118);
                let cx = mx + mw - pad - bw_cancel;
                let ox = cx - s(10) - bw_ok;
                let ok_en = !*needs_red_tick || *red_ticked;
                if is_danger_confirm {
                    draw_pill_button(
                        surf,
                        text,
                        pal,
                        scale,
                        ox,
                        by,
                        bw_ok,
                        btn_h,
                        confirm_label,
                        PillKind::Danger,
                        ok_en,
                        ok_en && m_hov(ox, by, bw_ok, btn_h),
                        ok_shield,
                        false,
                    );
                    // Safe Cancel default on destructive removal confirmations.
                    draw_button(
                        surf,
                        text,
                        pal,
                        scale,
                        cx,
                        by,
                        bw_cancel,
                        btn_h,
                        "Cancel",
                        true,
                        true,
                        m_hov(cx, by, bw_cancel, btn_h),
                        false,
                    );
                } else {
                    draw_button(surf, text, pal, scale, ox, by, bw_ok, btn_h, confirm_label, ok_en, ok_en, ok_en && m_hov(ox, by, bw_ok, btn_h), true);
                    draw_button(surf, text, pal, scale, cx, by, bw_cancel, btn_h, "Cancel", !ok_en, true, m_hov(cx, by, bw_cancel, btn_h), false);
                }
                if ok_en {
                    hits.push(HitRect {
                        x: ox,
                        y: by,
                        w: bw_ok,
                        h: btn_h,
                        action: HitAction::ModalConfirm,
                        cursor: CursorKind::Pointer,
                    });
                }
                hits.push(HitRect {
                    x: cx,
                    y: by,
                    w: bw_cancel,
                    h: btn_h,
                    action: HitAction::ModalCancel,
                    cursor: CursorKind::Pointer,
                });
            }
        }
        ModalKind::Progress {
            status_line,
            progress_pct,
            started_at,
            cancellable,
            confirm_cancel,
            finished,
            finished_ok,
            open_app_key,
            show_details,
            log_lines,
            log_scroll,
            max_log_scroll,
            ..
        } => {
            let pref_h = if *show_details { 390 } else { 226 };
            let (mx, my, mw, mh) = compute_modal_rect(w, h, 560, pref_h, scale);
            let pad = s(20);
            fill_rounded_rect(surf, mx, my, mw, mh, s(12), pal.card);
            stroke_rounded_rect(surf, (mx, my, mw, mh), s(12), s(1).max(1), pal.card_border_hover);

            let mut cy = my + s(18);
            let prog_title = strings::tr_dyn(&modal.title);
            surf.draw_text(
                text,
                mx + pad,
                cy + ta,
                mx + mw - pad,
                &prog_title,
                pt(12.0),
                scale,
                FontRole::UiBold,
                pal.text,
            );
            cy += th_line + s(6);
            let prog_heading = strings::tr_dyn(&modal.heading);
            surf.draw_text(
                text,
                mx + pad,
                cy + la,
                mx + mw - pad,
                &prog_heading,
                pt(9.5),
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            cy += lh_line + s(14);

            // Crisp rounded animated / determinate progress bar
            let bar_x = mx + pad;
            let bar_w = mw - pad * 2;
            let bar_h = s(12);
            let bar_r = bar_h / 2;
            fill_rounded_rect(surf, bar_x, cy, bar_w, bar_h, bar_r, pal.field);
            stroke_rounded_rect(surf, (bar_x, cy, bar_w, bar_h), bar_r, s(1).max(1), pal.line);

            let inner_x = bar_x + s(1);
            let inner_y = cy + s(1);
            let inner_w = (bar_w - s(2)).max(1);
            let inner_h = (bar_h - s(2)).max(1);
            let chunk_col = if *finished && !*finished_ok {
                pal.critical
            } else if *finished && *finished_ok {
                pal.installed_fg
            } else {
                pal.accent
            };
            match *progress_pct {
                Some(pct) => {
                    let frac = (pct / 100.0).clamp(0.0, 1.0);
                    let fill_w = ((inner_w as f32) * frac).round() as i32;
                    if fill_w > 0 {
                        fill_rounded_rect(surf, inner_x, inner_y, fill_w.min(inner_w), inner_h, inner_h / 2, chunk_col);
                    }
                }
                None => {
                    // Smooth 60Hz indeterminate back-and-forth pulse bar
                    let t = started_at.elapsed().as_secs_f32();
                    let pos = 0.5 - 0.5 * (t * 2.6).cos();
                    let seg_w = (inner_w * 30 / 100).max(s(48)).min(inner_w);
                    let seg_x = inner_x + (((inner_w - seg_w) as f32) * pos).round() as i32;
                    fill_rounded_rect(surf, seg_x, inner_y, seg_w, inner_h, inner_h / 2, chunk_col);
                }
            }
            cy += bar_h + s(12);

            // Live status line (+ percentage on right if determinate)
            let pct_label = progress_pct
                .filter(|p| *p > 0.0)
                .map(|p| format!("{}%", p.round() as i32));
            let pct_w = pct_label
                .as_deref()
                .map(|s_p| text.measure_width(s_p, pt(9.0), scale, FontRole::UiBold) + s(10))
                .unwrap_or(0);
            let status_fg = if *finished && !*finished_ok {
                pal.critical
            } else {
                pal.text_dim
            };
            let status_tr = strings::tr_dyn(status_line);
            let status_vis = elide_text(
                text,
                &status_tr,
                pt(9.5),
                scale,
                FontRole::UiRegular,
                (bar_w - pct_w).max(s(80)),
            );
            surf.draw_text(
                text,
                bar_x,
                cy + la,
                bar_x + bar_w - pct_w,
                &status_vis,
                pt(9.5),
                scale,
                FontRole::UiRegular,
                status_fg,
            );
            if let Some(ref pl) = pct_label {
                let pw = text.measure_width(pl, pt(9.0), scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    bar_x + bar_w - pw,
                    cy + (lh_line + la - ld) / 2,
                    bar_x + bar_w,
                    pl,
                    pt(9.0),
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
            }
            cy += lh_line + s(10);

            let btn_h = s(32);
            let by = my + mh - s(16) - btn_h;

            // Optional expandable live log pane
            if *show_details {
                let log_h = (by - cy - s(12)).max(s(64));
                fill_rounded_rect(surf, bar_x, cy, bar_w, log_h, s(8), pal.field);
                stroke_rounded_rect(surf, (bar_x, cy, bar_w, log_h), s(8), s(1).max(1), pal.line);
                let (ma, _, mlh) = text.line_metrics(pt(8.5), scale, FontRole::Mono);
                let lstep = mlh + s(3);
                let total_log_h = (log_lines.len() as i32) * lstep + s(8);
                *max_log_scroll = (total_log_h - log_h).max(0);
                *log_scroll = (*log_scroll).clamp(0, *max_log_scroll);
                let sb_w = s(SCROLLBAR_W_LPX);
                let log_inner_w = bar_w - sb_w - s(16);
                let mut ly = cy + s(6) - *log_scroll;
                for ln in log_lines.iter() {
                    if ly >= cy + s(4) && ly + mlh <= cy + log_h - s(4) {
                        let vis = elide_text(text, ln, pt(8.5), scale, FontRole::Mono, log_inner_w);
                        surf.draw_text(
                            text,
                            bar_x + s(10),
                            ly + ma,
                            bar_x + bar_w - sb_w - s(6),
                            &vis,
                            pt(8.5),
                            scale,
                            FontRole::Mono,
                            pal.text_dim,
                        );
                    }
                    ly += lstep;
                }
                if *max_log_scroll > 0 {
                    let (sb_hov, sb_drag) = st.scrollbar_visual_state(ScrollTarget::ModalProgressLog);
                    if let Some(geom) = draw_scrollbar(
                        surf,
                        pal,
                        scale,
                        bar_x + bar_w - sb_w - s(2),
                        cy + s(4),
                        log_h - s(8),
                        *log_scroll,
                        *max_log_scroll,
                        ScrollTarget::ModalProgressLog,
                        sb_hov,
                        sb_drag,
                    ) {
                        st.scrollbars.push(geom);
                    }
                }
            }

            // Bottom buttons: [Details] on left;
            // While running: [Cancel] / [Confirm cancel?] sits on the RIGHT (matching Confirm's [Cancel] position
            // so double-clicking [Continue]/[Install] on the left never accidentally cancels the job!).
            // When finished: [Open] (if launchable) + [Close] on the right.
            let det_lbl = if *show_details { "Hide details" } else { "Details" };
            let bw_det = calc_button_width(text, det_lbl, scale, false, 96);
            draw_button(surf, text, pal, scale, bar_x, by, bw_det, btn_h, det_lbl, false, true, m_hov(bar_x, by, bw_det, btn_h), false);
            hits.push(HitRect {
                x: bar_x,
                y: by,
                w: bw_det,
                h: btn_h,
                action: HitAction::ModalToggleDetails,
                cursor: CursorKind::Pointer,
            });

            if *finished {
                let bw_close = calc_button_width(text, "Close", scale, false, 92);
                let close_x = mx + mw - pad - bw_close;
                let has_open = *finished_ok && open_app_key.is_some();
                if let (true, Some(key)) = (*finished_ok, open_app_key.as_ref()) {
                    let bw_open = calc_button_width(text, "Open", scale, true, 96);
                    let open_x = close_x - s(10) - bw_open;
                    draw_button(
                        surf,
                        text,
                        pal,
                        scale,
                        open_x,
                        by,
                        bw_open,
                        btn_h,
                        "Open",
                        true,
                        true,
                        m_hov(open_x, by, bw_open, btn_h),
                        false,
                    );
                    hits.push(HitRect {
                        x: open_x,
                        y: by,
                        w: bw_open,
                        h: btn_h,
                        action: HitAction::ModalOpenApp(key.clone()),
                        cursor: CursorKind::Pointer,
                    });
                }
                draw_button(
                    surf,
                    text,
                    pal,
                    scale,
                    close_x,
                    by,
                    bw_close,
                    btn_h,
                    "Close",
                    !has_open,
                    true,
                    m_hov(close_x, by, bw_close, btn_h),
                    false,
                );
                hits.push(HitRect {
                    x: close_x,
                    y: by,
                    w: bw_close,
                    h: btn_h,
                    action: HitAction::ModalCancel,
                    cursor: CursorKind::Pointer,
                });
            } else {
                let can_cancel = *cancellable;
                let cancel_lbl = if *confirm_cancel { "Confirm cancel?" } else { "Cancel" };
                let bw_cancel = calc_button_width(text, cancel_lbl, scale, false, 96);
                let cancel_x = mx + mw - pad - bw_cancel;
                let bw_close = calc_button_width(text, "Close", scale, false, 92);
                let close_x = cancel_x - s(10) - bw_close;
                if close_x >= bar_x + bw_det + s(10) {
                    draw_button(surf, text, pal, scale, close_x, by, bw_close, btn_h, "Close", false, false, false, false);
                }
                if *confirm_cancel && can_cancel {
                    draw_pill_button(
                        surf,
                        text,
                        pal,
                        scale,
                        cancel_x,
                        by,
                        bw_cancel,
                        btn_h,
                        cancel_lbl,
                        PillKind::Danger,
                        true,
                        true,
                        false,
                        false,
                    );
                } else {
                    draw_button(
                        surf,
                        text,
                        pal,
                        scale,
                        cancel_x,
                        by,
                        bw_cancel,
                        btn_h,
                        cancel_lbl,
                        false,
                        can_cancel,
                        can_cancel && m_hov(cancel_x, by, bw_cancel, btn_h),
                        false,
                    );
                }
                if can_cancel {
                    hits.push(HitRect {
                        x: cancel_x,
                        y: by,
                        w: bw_cancel,
                        h: btn_h,
                        action: HitAction::ModalCancel,
                        cursor: CursorKind::Pointer,
                    });
                }
            }
        }
        ModalKind::AutoUpdates { cfg, prefs, error } => {
            let (mx, my, mw, mh) = compute_modal_rect(w, h, 560, 446, scale);
            let pad = s(20);
            fill_rounded_rect(surf, mx, my, mw, mh, s(12), pal.card);
            stroke_rounded_rect(surf, (mx, my, mw, mh), s(12), s(1).max(1), pal.card_border_hover);

            let mut cy = my + s(18);
            let auto_title = strings::tr_dyn(&modal.title);
            surf.draw_text(
                text,
                mx + pad,
                cy + ta,
                mx + mw - pad,
                &auto_title,
                pt(12.0),
                scale,
                FontRole::UiBold,
                pal.text,
            );
            cy += th_line + s(4);
            let desc = i18n::tr("App Installer never runs while Game Mode is on, a game is running, or on battery; every automatic update can be undone.");
            for wl in wrap_lines(text, desc, pt(8.8), scale, FontRole::UiRegular, mw - pad * 2, 2) {
                surf.draw_text(
                    text,
                    mx + pad,
                    cy + ba,
                    mx + mw - pad,
                    &wl,
                    pt(8.8),
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                cy += bh_line + s(2);
            }
            cy += s(8);

            let cb = s(16);
            let row_h = s(30);
            let lbl_w = s(126);
            let ctrl_x = mx + pad + lbl_w;
            let ctrl_w = (mw - pad * 2 - lbl_w).max(s(140));

            // Turn on automatic updates toggle
            draw_checkbox(
                surf,
                mx + pad,
                cy + (row_h - cb) / 2,
                cb,
                cfg.enabled,
                (pal.field, pal.card_border_hover, pal.accent),
            );
            surf.draw_text(
                text,
                mx + pad + cb + s(8),
                cy + (row_h + la - ld) / 2,
                mx + mw - pad,
                i18n::tr("Turn on automatic updates"),
                pt(9.5),
                scale,
                FontRole::UiBold,
                pal.text,
            );
            hits.push(HitRect {
                x: mx + pad,
                y: cy,
                w: mw - pad * 2,
                h: row_h,
                action: HitAction::ModalAutoToggleEnabled,
                cursor: CursorKind::Pointer,
            });
            cy += row_h + s(8);

            let on = cfg.enabled;
            let btn_h = s(28);
            // Row 1: How often
            surf.draw_text(
                text,
                mx + pad,
                cy + (btn_h + la - ld) / 2,
                ctrl_x - s(6),
                i18n::tr("How often:"),
                pt(9.2),
                scale,
                FontRole::UiRegular,
                if on { pal.text } else { pal.text_disabled },
            );
            let sched_lbl = if cfg.schedule == "weekly" {
                "Once a week"
            } else {
                "Every day"
            };
            draw_button(
                surf,
                text,
                pal,
                scale,
                ctrl_x,
                cy,
                ctrl_w,
                btn_h,
                sched_lbl,
                false,
                on,
                on && m_hov(ctrl_x, cy, ctrl_w, btn_h),
                false,
            );
            if on {
                hits.push(HitRect {
                    x: ctrl_x,
                    y: cy,
                    w: ctrl_w,
                    h: btn_h,
                    action: HitAction::ModalAutoCycleSchedule,
                    cursor: CursorKind::Pointer,
                });
            }
            cy += btn_h + s(6);

            // Row 2: Day (weekly only)
            let day_en = on && cfg.schedule == "weekly";
            surf.draw_text(
                text,
                mx + pad,
                cy + (btn_h + la - ld) / 2,
                ctrl_x - s(6),
                i18n::tr("Day:"),
                pt(9.2),
                scale,
                FontRole::UiRegular,
                if day_en { pal.text } else { pal.text_disabled },
            );
            let day_lbl = auto_updates::DAYS_LONG[(cfg.day as usize).min(6)];
            draw_button(
                surf,
                text,
                pal,
                scale,
                ctrl_x,
                cy,
                ctrl_w,
                btn_h,
                day_lbl,
                false,
                day_en,
                day_en && m_hov(ctrl_x, cy, ctrl_w, btn_h),
                false,
            );
            if day_en {
                hits.push(HitRect {
                    x: ctrl_x,
                    y: cy,
                    w: ctrl_w,
                    h: btn_h,
                    action: HitAction::ModalAutoCycleDay,
                    cursor: CursorKind::Pointer,
                });
            }
            cy += btn_h + s(6);

            // Row 3: Time (-30m / HH:MM / +30m)
            surf.draw_text(
                text,
                mx + pad,
                cy + (btn_h + la - ld) / 2,
                ctrl_x - s(6),
                i18n::tr("Time:"),
                pt(9.2),
                scale,
                FontRole::UiRegular,
                if on { pal.text } else { pal.text_disabled },
            );
            let step_w = s(36);
            let mid_w = (ctrl_w - step_w * 2 - s(12)).max(s(64));
            draw_button(
                surf,
                text,
                pal,
                scale,
                ctrl_x,
                cy,
                step_w,
                btn_h,
                "-",
                false,
                on,
                on && m_hov(ctrl_x, cy, step_w, btn_h),
                false,
            );
            let mid_x = ctrl_x + step_w + s(6);
            fill_rounded_rect(surf, mid_x, cy, mid_w, btn_h, s(6), pal.field);
            stroke_rounded_rect(surf, (mid_x, cy, mid_w, btn_h), s(6), s(1).max(1), pal.line);
            let tw = text.measure_width(&cfg.time, pt(9.5), scale, FontRole::UiBold);
            surf.draw_text(
                text,
                mid_x + (mid_w - tw) / 2,
                cy + (btn_h + la - ld) / 2,
                mid_x + mid_w - s(4),
                &cfg.time,
                pt(9.5),
                scale,
                FontRole::UiBold,
                if on { pal.text } else { pal.text_disabled },
            );
            let plus_x = mid_x + mid_w + s(6);
            draw_button(
                surf,
                text,
                pal,
                scale,
                plus_x,
                cy,
                step_w,
                btn_h,
                "+",
                false,
                on,
                on && m_hov(plus_x, cy, step_w, btn_h),
                false,
            );
            if on {
                hits.push(HitRect {
                    x: ctrl_x,
                    y: cy,
                    w: step_w,
                    h: btn_h,
                    action: HitAction::ModalAutoTimeDelta(-30),
                    cursor: CursorKind::Pointer,
                });
                hits.push(HitRect {
                    x: plus_x,
                    y: cy,
                    w: step_w,
                    h: btn_h,
                    action: HitAction::ModalAutoTimeDelta(30),
                    cursor: CursorKind::Pointer,
                });
            }
            cy += btn_h + s(6);

            // Row 4: Which updates
            surf.draw_text(
                text,
                mx + pad,
                cy + (btn_h + la - ld) / 2,
                ctrl_x - s(6),
                i18n::tr("Which:"),
                pt(9.2),
                scale,
                FontRole::UiRegular,
                if on { pal.text } else { pal.text_disabled },
            );
            let what_lbl = if cfg.what == "all" {
                "All updates"
            } else {
                "Security updates"
            };
            draw_button(
                surf,
                text,
                pal,
                scale,
                ctrl_x,
                cy,
                ctrl_w,
                btn_h,
                what_lbl,
                false,
                on,
                on && m_hov(ctrl_x, cy, ctrl_w, btn_h),
                false,
            );
            if on {
                hits.push(HitRect {
                    x: ctrl_x,
                    y: cy,
                    w: ctrl_w,
                    h: btn_h,
                    action: HitAction::ModalAutoCycleWhat,
                    cursor: CursorKind::Pointer,
                });
            }
            cy += btn_h + s(6);

            // Row 5: Then (Notify vs Install)
            surf.draw_text(
                text,
                mx + pad,
                cy + (btn_h + la - ld) / 2,
                ctrl_x - s(6),
                i18n::tr("Then:"),
                pt(9.2),
                scale,
                FontRole::UiRegular,
                if on { pal.text } else { pal.text_disabled },
            );
            let mode_lbl = if cfg.mode == "install" {
                "Install them"
            } else {
                "Tell me (install nothing)"
            };
            draw_button(
                surf,
                text,
                pal,
                scale,
                ctrl_x,
                cy,
                ctrl_w,
                btn_h,
                mode_lbl,
                false,
                on,
                on && m_hov(ctrl_x, cy, ctrl_w, btn_h),
                false,
            );
            if on {
                hits.push(HitRect {
                    x: ctrl_x,
                    y: cy,
                    w: ctrl_w,
                    h: btn_h,
                    action: HitAction::ModalAutoCycleMode,
                    cursor: CursorKind::Pointer,
                });
            }
            cy += btn_h + s(10);

            // Flatpak & Maker update checkboxes
            draw_checkbox(
                surf,
                mx + pad,
                cy + (s(24) - cb) / 2,
                cb,
                prefs.flatpak_auto,
                (pal.field, pal.card_border_hover, pal.accent),
            );
            surf.draw_text(
                text,
                mx + pad + cb + s(8),
                cy + (s(24) + la - ld) / 2,
                mx + mw - pad,
                i18n::tr("Include Flatpak app updates"),
                pt(9.0),
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            hits.push(HitRect {
                x: mx + pad,
                y: cy,
                w: mw - pad * 2,
                h: s(24),
                action: HitAction::ModalAutoToggleFlatpak,
                cursor: CursorKind::Pointer,
            });
            cy += s(26);

            draw_checkbox(
                surf,
                mx + pad,
                cy + (s(24) - cb) / 2,
                cb,
                prefs.maker_updates,
                (pal.field, pal.card_border_hover, pal.accent),
            );
            surf.draw_text(
                text,
                mx + pad + cb + s(8),
                cy + (s(24) + la - ld) / 2,
                mx + mw - pad,
                i18n::tr("Check maker / vendor app updates on schedule (notify only)"),
                pt(9.0),
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            hits.push(HitRect {
                x: mx + pad,
                y: cy,
                w: mw - pad * 2,
                h: s(24),
                action: HitAction::ModalAutoToggleMaker,
                cursor: CursorKind::Pointer,
            });
            cy += s(28);

            if let Some(ref err) = error {
                let evis = elide_text(text, err, pt(8.8), scale, FontRole::UiRegular, mw - pad * 2);
                surf.draw_text(
                    text,
                    mx + pad,
                    cy + ba,
                    mx + mw - pad,
                    &evis,
                    pt(8.8),
                    scale,
                    FontRole::UiRegular,
                    pal.critical,
                );
            }

            let foot_btn_h = s(32);
            let by = my + mh - s(16) - foot_btn_h;
            let bw_cancel = calc_button_width(text, "Cancel", scale, false, 96);
            let bw_ok = calc_button_width(text, "OK", scale, true, 104);
            let cx = mx + mw - pad - bw_cancel;
            let ox = cx - s(10) - bw_ok;
            draw_button(surf, text, pal, scale, ox, by, bw_ok, foot_btn_h, "OK", true, true, m_hov(ox, by, bw_ok, foot_btn_h), true);
            draw_button(surf, text, pal, scale, cx, by, bw_cancel, foot_btn_h, "Cancel", false, true, m_hov(cx, by, bw_cancel, foot_btn_h), false);
            hits.push(HitRect {
                x: ox,
                y: by,
                w: bw_ok,
                h: foot_btn_h,
                action: HitAction::ModalAutoSave,
                cursor: CursorKind::Pointer,
            });
            hits.push(HitRect {
                x: cx,
                y: by,
                w: bw_cancel,
                h: foot_btn_h,
                action: HitAction::ModalCancel,
                cursor: CursorKind::Pointer,
            });
        }
        ModalKind::Rollback {
            sets,
            apt_history,
            selected,
            scroll,
            max_scroll,
        } => {
            let (mx, my, mw, mh) = compute_modal_rect(w, h, 620, 460, scale);
            let pad = s(20);
            fill_rounded_rect(surf, mx, my, mw, mh, s(12), pal.card);
            stroke_rounded_rect(surf, (mx, my, mw, mh), s(12), s(1).max(1), pal.card_border_hover);

            let mut cy = my + s(18);
            let rb_title = strings::tr_dyn(&modal.title);
            let rb_heading = strings::tr_dyn(&modal.heading);
            surf.draw_text(text, mx + pad, cy + ta, mx + mw - pad, &rb_title, pt(12.0), scale, FontRole::UiBold, pal.text);
            cy += th_line + s(4);
            surf.draw_text(text, mx + pad, cy + la, mx + mw - pad, &rb_heading, pt(9.2), scale, FontRole::UiRegular, pal.text_dim);
            cy += lh_line + s(12);

            let btn_h = s(32);
            let list_x = mx + pad;
            let list_w = mw - pad * 2;
            let list_y = cy;
            let list_h = (my + mh - list_y - btn_h - s(30)).max(s(120));
            fill_rounded_rect(surf, list_x, list_y, list_w, list_h, s(8), pal.field);
            stroke_rounded_rect(surf, (list_x, list_y, list_w, list_h), s(8), s(1).max(1), pal.line);

            let total_rows = sets.len() + apt_history.len();
            let row_h = s(44);
            let content_h = (total_rows as i32) * row_h + s(8);
            *max_scroll = (content_h - list_h).max(0);
            *scroll = (*scroll).clamp(0, *max_scroll);

            let sb_w = s(SCROLLBAR_W_LPX);
            let inner_w = list_w - sb_w - s(6);
            let mut ry_row = list_y + s(4) - *scroll;

            for idx in 0..total_rows {
                if ry_row >= list_y + s(2) && ry_row + row_h <= list_y + list_h - s(2) {
                    let is_sel = *selected == idx;
                    let hov = m_hov(list_x + s(2), ry_row, inner_w, row_h);
                    let bg = if is_sel {
                        pal.selected
                    } else if hov {
                        pal.card_hover
                    } else if idx % 2 == 1 {
                        pal.row_alt
                    } else {
                        pal.field
                    };
                    fill_rounded_rect(surf, list_x + s(4), ry_row, inner_w - s(4), row_h - s(2), s(6), bg);
                    let (top_txt, sub_txt, badge_txt, badge_ok) = if idx < sets.len() {
                        let rs = &sets[idx];
                        let when = dpkg::format_datetime(rs.time as u64);
                        let top = format!("Update set {} ({}) — {} change(s)", rs.id, rs.op, rs.changes.len());
                        let sub = if rs.undoable {
                            format!("{when} · {} · Ready for full .deb rollback", dpkg::format_size(rs.bytes))
                        } else {
                            format!("{when} · {}", rs.why)
                        };
                        (top, sub, if rs.undoable { "Rollback Set" } else { "Unavailable" }, rs.undoable)
                    } else {
                        let he = &apt_history[idx - sets.len()];
                        let top = format!("{} — {}", he.start_date, he.summary_title());
                        let pkgs: Vec<&str> = he
                            .upgrade
                            .iter()
                            .chain(he.install.iter())
                            .chain(he.remove.iter())
                            .take(4)
                            .map(|p| p.name.as_str())
                            .collect();
                        let sub = if pkgs.is_empty() {
                            he.commandline.clone()
                        } else {
                            pkgs.join(", ")
                        };
                        (top, sub, "APT History", true)
                    };
                    let tvis = elide_text(text, &top_txt, pt(9.0), scale, FontRole::UiBold, inner_w - s(112));
                    let svis = elide_text(text, &sub_txt, pt(8.2), scale, FontRole::UiRegular, inner_w - s(20));
                    surf.draw_text(text, list_x + s(12), ry_row + s(6) + ba, list_x + inner_w - s(100), &tvis, pt(9.0), scale, FontRole::UiBold, pal.text);
                    surf.draw_text(text, list_x + s(12), ry_row + s(24) + ba, list_x + inner_w - s(12), &svis, pt(8.2), scale, FontRole::UiRegular, pal.text_dim);
                    let (bbg, bbdr, bfg) = if badge_ok {
                        (pal.installed_bg, Some(pal.installed_border), pal.installed_fg)
                    } else {
                        (pal.critical_bg, Some(pal.critical), pal.critical)
                    };
                    let bw_pill = text.measure_width(&strings::tr_dyn(badge_txt), pt(7.8), scale, FontRole::UiBold) + s(14);
                    let _ = draw_badge_pill(surf, text, scale, list_x + inner_w - bw_pill - s(8), ry_row + s(6), s(18), badge_txt, bbg, bbdr, bfg);
                    hits.push(HitRect {
                        x: list_x + s(2),
                        y: ry_row,
                        w: inner_w,
                        h: row_h,
                        action: HitAction::ModalRollbackSelect(idx),
                        cursor: CursorKind::Pointer,
                    });
                }
                ry_row += row_h;
            }

            if *max_scroll > 0 {
                let (sb_hov, sb_drag) = st.scrollbar_visual_state(ScrollTarget::ModalRollback);
                if let Some(geom) = draw_scrollbar(
                    surf,
                    pal,
                    scale,
                    list_x + list_w - sb_w - s(2),
                    list_y + s(4),
                    list_h - s(8),
                    *scroll,
                    *max_scroll,
                    ScrollTarget::ModalRollback,
                    sb_hov,
                    sb_drag,
                ) {
                    st.scrollbars.push(geom);
                }
            }

            let by = my + mh - s(16) - btn_h;
            let bw_cancel = calc_button_width(text, "Close", scale, false, 96);
            let bw_revert = calc_button_width(text, "Revert Selected...", scale, true, 152);
            let cx = mx + mw - pad - bw_cancel;
            let rx_b = cx - s(10) - bw_revert;
            let can_rev = *selected < total_rows;
            draw_button(surf, text, pal, scale, rx_b, by, bw_revert, btn_h, "Revert Selected...", can_rev, can_rev, can_rev && m_hov(rx_b, by, bw_revert, btn_h), true);
            draw_button(surf, text, pal, scale, cx, by, bw_cancel, btn_h, "Close", false, true, m_hov(cx, by, bw_cancel, btn_h), false);
            if can_rev {
                hits.push(HitRect {
                    x: rx_b,
                    y: by,
                    w: bw_revert,
                    h: btn_h,
                    action: HitAction::ModalRollbackExecute,
                    cursor: CursorKind::Pointer,
                });
            }
            hits.push(HitRect {
                x: cx,
                y: by,
                w: bw_cancel,
                h: btn_h,
                action: HitAction::ModalCancel,
                cursor: CursorKind::Pointer,
            });
        }
        ModalKind::PathPrompt {
            text: input_text,
            cursor,
            sel_anchor,
            view_start,
            text_rect,
            error,
            ..
        } => {
            let (mx, my, mw, mh) = compute_modal_rect(w, h, 560, 232, scale);
            let pad = s(20);
            fill_rounded_rect(surf, mx, my, mw, mh, s(12), pal.card);
            stroke_rounded_rect(surf, (mx, my, mw, mh), s(12), s(1).max(1), pal.card_border_hover);

            let mut cy = my + s(18);
            let pp_title = strings::tr_dyn(&modal.title);
            let pp_heading = strings::tr_dyn(&modal.heading);
            surf.draw_text(text, mx + pad, cy + ta, mx + mw - pad, &pp_title, pt(12.0), scale, FontRole::UiBold, pal.text);
            cy += th_line + s(6);
            surf.draw_text(text, mx + pad, cy + la, mx + mw - pad, &pp_heading, pt(9.2), scale, FontRole::UiRegular, pal.text_dim);
            cy += lh_line + s(12);

            let field_x = mx + pad;
            let field_w = mw - pad * 2;
            let field_h = s(34);
            fill_rounded_rect(surf, field_x, cy, field_w, field_h, s(7), pal.field);
            stroke_rounded_rect(surf, (field_x, cy, field_w, field_h), s(7), s(1).max(1), pal.accent);

            let t_x = field_x + s(10);
            let t_right = field_x + field_w - s(10);
            let t_avail = (t_right - t_x).max(s(20));
            let t_baseline = cy + (field_h + la - ld) / 2;
            *text_rect = RectI { x: t_x, y: cy, w: t_avail, h: field_h };

            let p_chars = char_len(input_text);
            *cursor = (*cursor).min(p_chars);
            if let Some(a) = *sel_anchor {
                *sel_anchor = Some(a.min(p_chars));
            }
            if *cursor < *view_start {
                *view_start = *cursor;
            }
            if *view_start > 0
                && text.measure_width(input_text, pt(9.2), scale, FontRole::UiRegular) <= t_avail
            {
                *view_start = 0;
            }
            while *view_start < *cursor {
                let sb = char_to_byte_idx(input_text, *view_start);
                let cb = char_to_byte_idx(input_text, *cursor);
                let pw = text.measure_width(&input_text[sb..cb], pt(9.2), scale, FontRole::UiRegular);
                if pw <= t_avail - s(2) {
                    break;
                }
                *view_start += 1;
            }

            if input_text.is_empty() {
                let svis = elide_text(text, "/path/to/file...", pt(9.2), scale, FontRole::UiRegular, t_avail);
                surf.draw_text(
                    text,
                    t_x,
                    t_baseline,
                    t_right,
                    &svis,
                    pt(9.2),
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            } else {
                let vs = (*view_start).min(p_chars);
                let vs_b = char_to_byte_idx(input_text, vs);
                let vis_slice = &input_text[vs_b..];

                if let Some(anc) = *sel_anchor {
                    let anc = anc.min(p_chars);
                    let cur = (*cursor).min(p_chars);
                    if anc != cur {
                        let ds = anc.min(cur).max(vs);
                        let de = anc.max(cur).max(vs);
                        if de > ds {
                            let s0 = char_to_byte_idx(input_text, ds);
                            let s1 = char_to_byte_idx(input_text, de);
                            let x0 = t_x + text.measure_width(&input_text[vs_b..s0], pt(9.2), scale, FontRole::UiRegular);
                            let x1 = (t_x + text.measure_width(&input_text[vs_b..s1], pt(9.2), scale, FontRole::UiRegular))
                                .min(t_right);
                            if x1 > x0 {
                                let sel_bg = blend_rgb(pal.field, pal.accent, if pal.dark { 0.42 } else { 0.25 });
                                fill_rounded_rect(surf, x0, cy + s(5), x1 - x0, field_h - s(10), s(3), sel_bg);
                            }
                        }
                    }
                }

                surf.draw_text(
                    text,
                    t_x,
                    t_baseline,
                    t_right,
                    vis_slice,
                    pt(9.2),
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }

            // Crisp vertical caret at exact measured X position
            let vs = (*view_start).min(p_chars);
            let vs_b = char_to_byte_idx(input_text, vs);
            let cb = char_to_byte_idx(input_text, *cursor);
            let cw = text.measure_width(&input_text[vs_b..cb], pt(9.2), scale, FontRole::UiRegular);
            let cx_caret = (t_x + cw).clamp(t_x, t_right - s(1).max(1));
            surf.fill_rect(cx_caret, cy + s(6), s(1).max(2), field_h - s(12), pal.accent);

            hits.push(HitRect {
                x: field_x,
                y: cy,
                w: field_w,
                h: field_h,
                action: HitAction::ModalPathInput,
                cursor: CursorKind::Text,
            });
            cy += field_h + s(8);
            if let Some(ref err) = error {
                let evis = elide_text(text, err, pt(8.6), scale, FontRole::UiRegular, field_w);
                surf.draw_text(text, field_x, cy + ba, field_x + field_w, &evis, pt(8.6), scale, FontRole::UiRegular, pal.critical);
            }

            let btn_h = s(32);
            let by = my + mh - s(16) - btn_h;
            let bw_cancel = calc_button_width(text, "Cancel", scale, false, 96);
            let bw_open = calc_button_width(text, "Open", scale, false, 100);
            let cx = mx + mw - pad - bw_cancel;
            let ox = cx - s(10) - bw_open;
            draw_button(surf, text, pal, scale, ox, by, bw_open, btn_h, "Open", true, true, m_hov(ox, by, bw_open, btn_h), false);
            draw_button(surf, text, pal, scale, cx, by, bw_cancel, btn_h, "Cancel", false, true, m_hov(cx, by, bw_cancel, btn_h), false);
            hits.push(HitRect {
                x: ox,
                y: by,
                w: bw_open,
                h: btn_h,
                action: HitAction::ModalPathSubmit,
                cursor: CursorKind::Pointer,
            });
            hits.push(HitRect {
                x: cx,
                y: by,
                w: bw_cancel,
                h: btn_h,
                action: HitAction::ModalCancel,
                cursor: CursorKind::Pointer,
            });
        }
    }

    st.modal = Some(modal);
}

#[allow(clippy::too_many_arguments)]
fn render_browse_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut AppIcons,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pad_x = s(20);
    let mx = rx + pad_x;
    let mw = rw - pad_x * 2;
    let mut y = ry + s(14);

    // --------------------------------------------------------- Top Header Row: Title + Source Filter + View Switcher
    let hdr_h = s(30);
    let (ta, td, _) = text.line_metrics(pt(14.5), scale, FontRole::UiBold);
    surf.draw_text(
        text,
        mx,
        y + (hdr_h + ta - td) / 2,
        mx + s(140),
        i18n::tr("Apps"),
        pt(14.5),
        scale,
        FontRole::UiBold,
        pal.text,
    );

    // Right-aligned segmented View Switcher pill: [Cards | List]
    let seg_h = s(28);
    let seg_y = y + (hdr_h - seg_h) / 2;
    let seg_pad = s(2);
    let ic_sm = s(12);
    let cards_lbl = i18n::tr("Cards");
    let list_lbl = i18n::tr("List");
    let w_cards = (text.measure_width(cards_lbl, pt(8.5), scale, FontRole::UiBold) + ic_sm + s(24)).max(s(72));
    let w_list = (text.measure_width(list_lbl, pt(8.5), scale, FontRole::UiBold) + ic_sm + s(24)).max(s(64));
    let view_seg_w = w_cards + w_list + seg_pad * 2;
    let view_seg_x = mx + mw - view_seg_w;

    fill_rounded_rect(surf, view_seg_x, seg_y, view_seg_w, seg_h, s(7), pal.field);
    stroke_rounded_rect(surf, (view_seg_x, seg_y, view_seg_w, seg_h), s(7), s(1).max(1), pal.card_border);

    let (va, vd, _) = text.line_metrics(pt(8.5), scale, FontRole::UiBold);
    let draw_view_seg = |surf: &mut ShmSurface, text: &mut TextEngine, sx: i32, sw: i32, lbl: &str, is_cards: bool, active: bool, hov: bool| {
        let sy = seg_y + seg_pad;
        let sh = seg_h - seg_pad * 2;
        if active {
            fill_rounded_rect(surf, sx, sy, sw, sh, s(5), pal.accent);
        } else if hov {
            fill_rounded_rect(surf, sx, sy, sw, sh, s(5), pal.nav_hover);
        }
        let fg = if active { theme::contrast_ink(pal.accent) } else if hov { pal.text } else { pal.text_dim };
        let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
        let lw = text.measure_width(lbl, pt(8.5), scale, role);
        let total = ic_sm + s(5) + lw;
        let ix = sx + (sw - total) / 2;
        let iy = sy + (sh - ic_sm) / 2;
        if is_cards {
            draw_grid_icon(surf, ix, iy, ic_sm, fg);
        } else {
            draw_list_icon(surf, ix, iy, ic_sm, fg);
        }
        surf.draw_text(
            text,
            ix + ic_sm + s(5),
            sy + (sh + va - vd) / 2,
            sx + sw - s(4),
            lbl,
            pt(8.5),
            scale,
            role,
            fg,
        );
    };

    let c_x = view_seg_x + seg_pad;
    let l_x = c_x + w_cards;
    draw_view_seg(surf, text, c_x, w_cards, cards_lbl, true, st.view_mode == ViewMode::Cards, st.is_hovered(c_x, seg_y, w_cards, seg_h));
    hits.push(HitRect { x: c_x, y: seg_y, w: w_cards, h: seg_h, action: HitAction::ViewMode(ViewMode::Cards), cursor: CursorKind::Pointer });
    draw_view_seg(surf, text, l_x, w_list, list_lbl, false, st.view_mode == ViewMode::Table, st.is_hovered(l_x, seg_y, w_list, seg_h));
    hits.push(HitRect { x: l_x, y: seg_y, w: w_list, h: seg_h, action: HitAction::ViewMode(ViewMode::Table), cursor: CursorKind::Pointer });

    // Source Filter segmented pill (`All` / `Official` / `Archive` / `Flathub`)
    // Fits inline to the left of View Switcher on wide windows, and wraps cleanly onto a 2nd row on narrow windows.
    let mut src_widths: Vec<(SourceFilter, &str, i32)> = Vec::new();
    let mut src_total_w = seg_pad * 2;
    for &(sf, slbl) in SourceFilter::ALL_VARIANTS {
        let tlbl = i18n::tr(slbl);
        let tw = (text.measure_width(tlbl, pt(8.3), scale, FontRole::UiBold) + s(16)).max(s(40));
        src_widths.push((sf, tlbl, tw));
        src_total_w += tw;
    }
    let inline_src_x = view_seg_x - s(10) - src_total_w;
    let src_inline = inline_src_x > mx + s(78);
    let (src_seg_x, src_seg_y) = if src_inline {
        (inline_src_x, seg_y)
    } else {
        (mx, y + hdr_h + s(6))
    };
    let draw_src_w = src_total_w.min(mw);
    fill_rounded_rect(surf, src_seg_x, src_seg_y, draw_src_w, seg_h, s(7), pal.field);
    stroke_rounded_rect(surf, (src_seg_x, src_seg_y, draw_src_w, seg_h), s(7), s(1).max(1), pal.card_border);
    {
        let mut sx = src_seg_x + seg_pad;
        let sy = src_seg_y + seg_pad;
        let sh = seg_h - seg_pad * 2;
        let (fa, fd, _) = text.line_metrics(pt(8.3), scale, FontRole::UiBold);
        let scale_w = if src_total_w > draw_src_w && src_total_w > seg_pad * 2 {
            (draw_src_w - seg_pad * 2) as f32 / (src_total_w - seg_pad * 2) as f32
        } else {
            1.0
        };
        for (sf, slbl, raw_sw) in src_widths {
            let sw = ((raw_sw as f32) * scale_w).floor().max(s(24) as f32) as i32;
            let active = st.source_filter == sf;
            let hov = st.is_hovered(sx, src_seg_y, sw, seg_h);
            if active {
                fill_rounded_rect(surf, sx, sy, sw, sh, s(5), pal.nav_active);
            } else if hov {
                fill_rounded_rect(surf, sx, sy, sw, sh, s(5), pal.nav_hover);
            }
            let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
            let fg = if active || hov { pal.text } else { pal.text_dim };
            let vis_lbl = elide_text(text, slbl, pt(8.3), scale, role, (sw - s(6)).max(s(16)));
            let lw = text.measure_width(&vis_lbl, pt(8.3), scale, role);
            surf.draw_text(
                text,
                sx + (sw - lw) / 2,
                sy + (sh + fa - fd) / 2,
                sx + sw - s(3),
                &vis_lbl,
                pt(8.3),
                scale,
                role,
                fg,
            );
            hits.push(HitRect {
                x: sx,
                y: src_seg_y,
                w: sw,
                h: seg_h,
                action: HitAction::SourceFilter(sf),
                cursor: CursorKind::Pointer,
            });
            sx += sw;
        }
    }

    if src_inline {
        y += hdr_h + s(10);
    } else {
        y = src_seg_y + seg_h + s(8);
    }

    // --------------------------------------------------------- Rounded Search Bar (rx=6) + Full Search Trigger
    let tb_h = s(32);
    let btn_gap = s(8);
    let w_search = calc_button_width(text, "Search", scale, false, 78);
    let field_w = (mw - w_search - btn_gap).max(s(140));
    let search_hov = st.is_hovered(mx, y, field_w, tb_h);
    let field_bdr = if st.search_focused {
        pal.accent
    } else if search_hov {
        pal.card_border_hover
    } else {
        pal.field_border
    };
    fill_rounded_rect(surf, mx, y, field_w, tb_h, s(6), pal.field);
    stroke_rounded_rect(surf, (mx, y, field_w, tb_h), s(6), s(1).max(1), field_bdr);

    let mag_sz = s(14);
    draw_search_icon(
        surf,
        mx + s(10),
        y + (tb_h - mag_sz) / 2,
        mag_sz,
        if st.search_focused { pal.accent } else { pal.text_dim },
    );

    let (sa, sd, _) = text.line_metrics(pt(9.5), scale, FontRole::UiRegular);
    let q_baseline = y + (tb_h + sa - sd) / 2;
    let q_x = mx + s(32);
    let clear_reserve = if !st.search_text.is_empty() { s(30) } else { s(10) };
    let q_avail_w = (field_w - s(32) - clear_reserve).max(s(40));
    let q_right = q_x + q_avail_w;
    st.search_text_rect = RectI {
        x: q_x,
        y,
        w: q_avail_w,
        h: tb_h,
    };

    // Keep cursor, selection, and horizontal text window strictly in bounds.
    let q_chars = char_len(&st.search_text);
    st.search_cursor = st.search_cursor.min(q_chars);
    if let Some(a) = st.search_sel_anchor {
        st.search_sel_anchor = Some(a.min(q_chars));
    }
    if st.search_cursor < st.search_view_start {
        st.search_view_start = st.search_cursor;
    }
    if st.search_view_start > 0
        && text.measure_width(&st.search_text, pt(9.5), scale, FontRole::UiRegular) <= q_avail_w
    {
        st.search_view_start = 0;
    }
    while st.search_view_start < st.search_cursor {
        let sb = char_to_byte_idx(&st.search_text, st.search_view_start);
        let cb = char_to_byte_idx(&st.search_text, st.search_cursor);
        let pw = text.measure_width(&st.search_text[sb..cb], pt(9.5), scale, FontRole::UiRegular);
        if pw <= q_avail_w - s(2) {
            break;
        }
        st.search_view_start += 1;
    }

    if st.search_text.is_empty() {
        let ph = elide_text(
            text,
            i18n::tr("Filter apps as you type, or press Enter to search all archive packages..."),
            pt(9.2),
            scale,
            FontRole::UiRegular,
            (field_w - s(42)).max(s(60)),
        );
        surf.draw_text(
            text,
            q_x,
            q_baseline,
            mx + field_w - s(8),
            &ph,
            pt(9.2),
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    } else {
        let vs = st.search_view_start.min(q_chars);
        let vs_b = char_to_byte_idx(&st.search_text, vs);
        let vis_slice = &st.search_text[vs_b..];

        // Clean accent highlight behind selected range
        if st.search_focused {
            if let Some((sel_s, sel_e)) = st.search_selection() {
                let ds = sel_s.max(vs);
                let de = sel_e.max(vs);
                if de > ds {
                    let s0 = char_to_byte_idx(&st.search_text, ds);
                    let s1 = char_to_byte_idx(&st.search_text, de);
                    let x0 = q_x + text.measure_width(&st.search_text[vs_b..s0], pt(9.5), scale, FontRole::UiRegular);
                    let x1 = (q_x + text.measure_width(&st.search_text[vs_b..s1], pt(9.5), scale, FontRole::UiRegular))
                        .min(q_right);
                    if x1 > x0 {
                        let sel_bg = blend_rgb(pal.field, pal.accent, if pal.dark { 0.42 } else { 0.25 });
                        fill_rounded_rect(surf, x0, y + s(5), x1 - x0, tb_h - s(10), s(3), sel_bg);
                    }
                }
            }
        }

        surf.draw_text(
            text,
            q_x,
            q_baseline,
            q_right,
            vis_slice,
            pt(9.5),
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        // Clear '×' button inside right edge of search bar
        let cl_sz = s(20);
        let cl_x = mx + field_w - cl_sz - s(6);
        let cl_y = y + (tb_h - cl_sz) / 2;
        let cl_hov = st.is_hovered(cl_x, cl_y, cl_sz, cl_sz);
        if cl_hov {
            fill_rounded_rect(surf, cl_x, cl_y, cl_sz, cl_sz, cl_sz / 2, pal.nav_hover);
        }
        surf.draw_x_mark(cl_x, cl_y, cl_sz, cl_sz, s(6), s(1).max(1), if cl_hov { pal.text } else { pal.text_dim });
        hits.push(HitRect {
            x: cl_x,
            y: cl_y,
            w: cl_sz,
            h: cl_sz,
            action: HitAction::ClearSearch,
            cursor: CursorKind::Pointer,
        });
    }
    if st.search_focused {
        let vs = st.search_view_start.min(q_chars);
        let vs_b = char_to_byte_idx(&st.search_text, vs);
        let cb = char_to_byte_idx(&st.search_text, st.search_cursor);
        let cw = text.measure_width(&st.search_text[vs_b..cb], pt(9.5), scale, FontRole::UiRegular);
        let cx = (q_x + cw).clamp(q_x, q_right - s(1).max(1));
        surf.fill_rect(cx, y + s(6), s(1).max(1), tb_h - s(12), pal.accent);
    }
    hits.push(HitRect {
        x: mx,
        y,
        w: field_w,
        h: tb_h,
        action: HitAction::SearchBox,
        cursor: CursorKind::Text,
    });

    let bx = mx + field_w + btn_gap;
    let search_btn_primary = !st.search_text.trim().is_empty();
    draw_button(
        surf,
        text,
        pal,
        scale,
        bx,
        y,
        w_search,
        tb_h,
        "Search",
        search_btn_primary,
        true,
        st.is_hovered(bx, y, w_search, tb_h),
        false,
    );
    hits.push(HitRect { x: bx, y, w: w_search, h: tb_h, action: HitAction::SearchBtn, cursor: CursorKind::Pointer });

    y += tb_h + s(10);

    // --------------------------------------------------------- Sleek Category Filter Chips (wraps onto 2nd row)
    let pill_h = s(26);
    let mut px = mx;
    for &(cid, lbl) in BROWSE_CATS {
        let active = !st.search_active && st.active_cat == cid;
        let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
        let tlbl = i18n::tr(lbl);
        let lw = text.measure_width(tlbl, pt(8.8), scale, role);
        let pw = (lw + s(24)).max(s(54)).min(mw);
        if px > mx && px + pw > mx + mw {
            px = mx;
            y += pill_h + s(6);
        }
        let hov = st.is_hovered(px, y, pw, pill_h);
        if active {
            fill_rounded_rect(surf, px, y, pw, pill_h, pill_h / 2, pal.accent);
        } else {
            fill_rounded_rect(
                surf,
                px,
                y,
                pw,
                pill_h,
                pill_h / 2,
                if hov { pal.card_hover } else { pal.card },
            );
            stroke_rounded_rect(
                surf,
                (px, y, pw, pill_h),
                pill_h / 2,
                s(1).max(1),
                if hov { pal.card_border_hover } else { pal.card_border },
            );
        }
        let (a, d, _) = text.line_metrics(pt(8.8), scale, role);
        let ink = if active {
            theme::contrast_ink(pal.accent)
        } else if hov {
            pal.text
        } else {
            pal.text_dim
        };
        surf.draw_text(
            text,
            px + (pw - lw) / 2,
            y + (pill_h + a - d) / 2,
            px + pw - s(4),
            tlbl,
            pt(8.8),
            scale,
            role,
            ink,
        );
        hits.push(HitRect {
            x: px,
            y,
            w: pw,
            h: pill_h,
            action: HitAction::Category(cid),
            cursor: CursorKind::Pointer,
        });
        px += pw + s(6);
    }
    y += pill_h + s(12);

    // --------------------------------------------------------- Main Store Viewport + Optional Right Details Card
    let status_h = s(26);
    let vp_y = y;
    let vp_h = (ry + rh - status_h - vp_y - s(6)).max(s(80));
    let details_open = st.selected_key.is_some();
    let split_gap = s(12);
    let details_w = if details_open {
        (mw * 36 / 100)
            .clamp(s(280), s(380))
            .min((mw - s(260)).max(s(220)))
    } else {
        0
    };
    let list_w = if details_open {
        (mw - details_w - split_gap).max(s(240))
    } else {
        mw
    };
    let sb_track_w = s(SCROLLBAR_W_LPX);
    let cards_area_w = list_w - sb_track_w - s(4);

    if st.view_mode == ViewMode::Table {
        render_browse_table(surf, text, icons, st, pal, scale, mx, vp_y, list_w, vp_h, hits);
    } else {
        render_browse_cards(surf, text, icons, st, pal, scale, mx, vp_y, cards_area_w, vp_h, hits);
        let (sb_hov, sb_drag) = st.scrollbar_visual_state(ScrollTarget::Browse);
        if let Some(geom) = draw_scrollbar(
            surf,
            pal,
            scale,
            mx + list_w - sb_track_w,
            vp_y,
            vp_h,
            st.scroll_y,
            st.max_scroll_y,
            ScrollTarget::Browse,
            sb_hov,
            sb_drag,
        ) {
            st.scrollbars.push(geom);
        }
    }

    // Re-mask bottom strip cleanly before drawing details & status line
    surf.fill_rect(rx, ry + rh - status_h - s(6), rw, status_h + s(6), pal.canvas);

    // Floating "↑ Back to top" pill once scrolled down
    if st.scroll_y > s(240) && st.max_scroll_y > 0 {
        let top_lbl = format!("\u{2191} {}", strings::tr("Back to top"));
        let top_h = s(28);
        let top_w = (text.measure_width(&top_lbl, pt(8.5), scale, FontRole::UiBold) + s(24)).clamp(s(104), s(168));
        let top_x = (mx + list_w - sb_track_w - top_w - s(10)).max(mx + s(8));
        let top_y = (vp_y + vp_h - top_h - s(10)).max(vp_y + s(8));
        let top_hov = st.is_hovered(top_x, top_y, top_w, top_h);
        fill_rounded_rect(
            surf,
            top_x,
            top_y,
            top_w,
            top_h,
            top_h / 2,
            if top_hov { pal.accent } else { pal.card },
        );
        stroke_rounded_rect(
            surf,
            (top_x, top_y, top_w, top_h),
            top_h / 2,
            s(1).max(1),
            if top_hov { pal.accent } else { pal.accent_hover },
        );
        let (ta_t, td_t, _) = text.line_metrics(pt(8.5), scale, FontRole::UiBold);
        let tw_t = text.measure_width(&top_lbl, pt(8.5), scale, FontRole::UiBold);
        surf.draw_text(
            text,
            top_x + (top_w - tw_t) / 2,
            top_y + (top_h + ta_t - td_t) / 2,
            top_x + top_w - s(6),
            &top_lbl,
            pt(8.5),
            scale,
            FontRole::UiBold,
            if top_hov { theme::contrast_ink(pal.accent) } else { pal.text },
        );
        hits.insert(
            0,
            HitRect {
                x: top_x,
                y: top_y,
                w: top_w,
                h: top_h,
                action: HitAction::ScrollToTop,
                cursor: CursorKind::Pointer,
            },
        );
    }

    if let Some(sel_key) = st.selected_key.clone() {
        let dx = mx + list_w + split_gap;
        render_details_pane(surf, text, icons, st, pal, scale, &sel_key, dx, vp_y, details_w, vp_h, hits);
    }

    // Bottom status bar
    let status_text = if !st.status_note.is_empty() {
        st.status_note.clone()
    } else if st.active_cat == "all" && st.source_filter == SourceFilter::All {
        format!("{} curated apps \u{00b7} Click any app for full details or type to filter.", st.catalog.items.len())
    } else {
        let (secs, _) = st.catalog.sections_for_category(&st.active_cat);
        let shown = secs
            .iter()
            .flat_map(|sc| sc.keys.iter())
            .filter(|k| st.catalog.get(k).is_some_and(|it| st.source_filter.matches(it)))
            .count();
        let cname = BROWSE_CATS
            .iter()
            .find(|(c, _)| *c == st.active_cat)
            .map(|(_, l)| *l)
            .unwrap_or("Apps");
        if st.source_filter == SourceFilter::All {
            format!("{} in {cname}.", plural(shown, "app", "apps"))
        } else {
            let sname = SourceFilter::ALL_VARIANTS
                .iter()
                .find(|(f, _)| *f == st.source_filter)
                .map(|(_, l)| *l)
                .unwrap_or("");
            format!("{} in {cname}.", plural(shown, &format!("{sname} app"), &format!("{sname} apps")))
        }
    };
    let (sta, std_d, _) = text.line_metrics(pt(8.5), scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        mx,
        ry + rh - status_h + (status_h + sta - std_d) / 2 - s(2),
        mx + mw,
        &status_text,
        pt(8.5),
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_browse_cards(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut AppIcons,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    area_x: i32,
    vp_y: i32,
    area_w: i32,
    vp_h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let gap = s(10);
    let area_w_lpx = ((area_w as f32) / scale).round() as i32;
    let cols = if area_w_lpx >= 1100 {
        3
    } else if area_w_lpx >= 680 {
        2
    } else {
        1
    };
    let cw = (area_w - gap * (cols - 1)) / cols;
    let card_h = s(96);
    let vp_bot = vp_y + vp_h;

    let raw_sections: Vec<(Option<String>, Vec<String>)> = if st.search_active {
        let mut secs = Vec::new();
        if !st.search_keys.is_empty() {
            secs.push((Some("Apps".to_string()), st.search_keys.clone()));
        }
        secs
    } else {
        let (secs, _) = st.catalog.sections_for_category(&st.active_cat);
        secs.into_iter().map(|sc| (sc.header, sc.keys)).collect()
    };

    // Apply SourceFilter and omit empty sections cleanly
    let sections: Vec<(Option<String>, Vec<String>)> = raw_sections
        .into_iter()
        .filter_map(|(hdr, keys)| {
            let filtered: Vec<String> = keys
                .into_iter()
                .filter(|k| st.catalog.get(k).is_some_and(|it| st.source_filter.matches(it)))
                .collect();
            if filtered.is_empty() {
                None
            } else {
                Some((hdr, filtered))
            }
        })
        .collect();

    let (ha, _, hh) = text.line_metrics(pt(10.0), scale, FontRole::UiBold);
    let (ta, td, th) = text.line_metrics(pt(10.0), scale, FontRole::UiBold);
    let (da, dd, dh) = text.line_metrics(pt(8.5), scale, FontRole::UiRegular);

    let mut cur_y = 0i32;

    let alt_match = if st.search_active {
        st.catalog.match_alternatives(&st.search_text)
    } else {
        None
    };

    if sections.is_empty() && st.visible_apt_row_count() == 0 && alt_match.is_none() {
        let empty_h = s(128);
        let ey = vp_y + s(24);
        if ey + empty_h <= vp_bot {
            fill_rounded_rect(surf, area_x, ey, area_w, empty_h, s(10), pal.card);
            stroke_rounded_rect(surf, (area_x, ey, area_w, empty_h), s(10), s(1).max(1), pal.card_border);
            let msg = if st.search_active && st.search_full {
                i18n::tr("Nothing found under this source filter. Pick All sources or reset filters.")
            } else if st.search_active {
                i18n::tr("No matching apps found. Press Enter to search archive packages or clear filters.")
            } else {
                i18n::tr("No apps match the current category and source filter.")
            };
            let mvis = elide_text(text, msg, pt(9.5), scale, FontRole::UiRegular, area_w - s(32));
            let mw_txt = text.measure_width(&mvis, pt(9.5), scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                area_x + (area_w - mw_txt) / 2,
                ey + s(32) + ta,
                area_x + area_w - s(16),
                &mvis,
                pt(9.5),
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            let bw = calc_button_width(text, "Reset filters", scale, false, 112);
            let bh = s(30);
            let bx = area_x + (area_w - bw) / 2;
            let by = ey + s(68);
            draw_button(
                surf,
                text,
                pal,
                scale,
                bx,
                by,
                bw,
                bh,
                "Reset filters",
                false,
                true,
                st.is_hovered(bx, by, bw, bh),
                false,
            );
            hits.push(HitRect {
                x: bx,
                y: by,
                w: bw,
                h: bh,
                action: HitAction::AllBtn,
                cursor: CursorKind::Pointer,
            });
        }
        st.max_scroll_y = 0;
        st.scroll_y = 0;
        return;
    }

    for (hdr, keys) in &sections {
        if let Some(h_txt) = hdr {
            let draw_y = vp_y + cur_y - st.scroll_y;
            if draw_y >= vp_y && draw_y + hh <= vp_bot {
                let h_tr = strings::tr_dyn(h_txt);
                surf.draw_text(
                    text,
                    area_x + s(2),
                    draw_y + ha + s(2),
                    area_x + area_w - s(4),
                    &h_tr,
                    pt(10.0),
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                let cnt_lbl = format!("{}", keys.len());
                let hw = text.measure_width(&h_tr, pt(10.0), scale, FontRole::UiBold);
                let pill_h = s(18);
                let pill_y = draw_y + (hh - pill_h) / 2 + s(1);
                draw_badge_pill(
                    surf,
                    text,
                    scale,
                    area_x + hw + s(10),
                    pill_y,
                    pill_h,
                    &cnt_lbl,
                    pal.card,
                    Some(pal.card_border),
                    pal.text_dim,
                );
            }
            cur_y += hh + s(10);
        }

        for row_keys in keys.chunks(cols as usize) {
            let draw_y = vp_y + cur_y - st.scroll_y;
            if draw_y + card_h > vp_y && draw_y < vp_bot {
                for (ci, k) in row_keys.iter().enumerate() {
                    let Some(it) = st.catalog.get(k).cloned() else { continue };
                    let cx = area_x + (ci as i32) * (cw + gap);
                    let is_sel = st.selected_key.as_deref() == Some(k.as_str());
                    let vis_y0 = draw_y.max(vp_y);
                    let vis_y1 = (draw_y + card_h).min(vp_bot);
                    let card_hov = vis_y1 > vis_y0 && st.is_hovered(cx, vis_y0, cw, vis_y1 - vis_y0);

                    let card_bg = if is_sel {
                        pal.selected
                    } else if card_hov {
                        pal.card_hover
                    } else {
                        pal.card
                    };
                    let card_bdr = if is_sel {
                        pal.accent
                    } else if card_hov {
                        pal.card_border_hover
                    } else {
                        pal.card_border
                    };

                    fill_rounded_rect_clipped(surf, cx, draw_y, cw, card_h, s(10), card_bg, vp_y, vp_bot);
                    stroke_rounded_rect_clipped(
                        surf,
                        cx,
                        draw_y,
                        cw,
                        card_h,
                        s(10),
                        s(1).max(1),
                        card_bdr,
                        vp_y,
                        vp_bot,
                    );

                    // Left: 52x52 soft-tinted rounded icon tile + crisp 44x44 app icon
                    let tile_sz = s(52);
                    let tile_x = cx + s(12);
                    let tile_y = draw_y + (card_h - tile_sz) / 2;
                    let ic_sz = s(44);
                    let ic_x = tile_x + (tile_sz - ic_sz) / 2;
                    let ic_y = tile_y + (tile_sz - ic_sz) / 2;
                    fill_rounded_rect_clipped(
                        surf,
                        tile_x,
                        tile_y,
                        tile_sz,
                        tile_sz,
                        s(10),
                        pal.icon_tile,
                        vp_y,
                        vp_bot,
                    );
                    if ic_y >= vp_y && ic_y + ic_sz <= vp_bot {
                        if let Some(pm) = icons.app_icon(&it.pkg_id, &it.icon_hint, it.flatpak_id.as_deref(), ic_sz as u32) {
                            surf.blit_icon(ic_x, ic_y, pm);
                        } else {
                            draw_procedural_app_icon(surf, ic_x, ic_y, ic_sz, &it.primary_cat, &it.icon_hint);
                        }
                    }

                    // Right: sleek pill action button (Install / Installed -> Uninstall on hover / Working / Set up)
                    let card_launching = st.card_launch_label(&it);
                    let can_uninstall = st.item_is_removable(&it);
                    let (btn_lbl, btn_kind): (String, PillKind) = if let Some(lbl) = card_launching {
                        (lbl, PillKind::Working)
                    } else if it.installed {
                        ("Installed".to_string(), PillKind::Installed)
                    } else if it.via == "flathub" && !(st.catalog.flatpak_on && st.catalog.flathub_on) {
                        ("Set up".to_string(), PillKind::Secondary)
                    } else {
                        ("Install".to_string(), PillKind::Primary)
                    };
                    let btn_h = s(28);
                    let check_extra = if matches!(btn_kind, PillKind::Installed | PillKind::Working) {
                        s(18)
                    } else {
                        0
                    };
                    let btn_tr = strings::tr_dyn(&btn_lbl);
                    let mut btn_tw = text.measure_width(&btn_tr, pt(8.5), scale, FontRole::UiBold) + check_extra;
                    if btn_kind == PillKind::Installed && can_uninstall {
                        let uninst_tw = text.measure_width(i18n::tr("Uninstall"), pt(8.5), scale, FontRole::UiBold);
                        btn_tw = btn_tw.max(uninst_tw);
                    }
                    let max_btn_w = if btn_kind == PillKind::Working { s(148) } else { s(140) };
                    let btn_w = (btn_tw + s(24))
                        .clamp(s(74), max_btn_w)
                        .min((cw * 2 / 5).max(s(66)));
                    let btn_x = cx + cw - s(12) - btn_w;
                    let btn_y = draw_y + (card_h - btn_h) / 2;

                    if btn_y >= vp_y && btn_y + btn_h <= vp_bot {
                        let raw_hov = btn_kind != PillKind::Working && st.is_hovered(btn_x, btn_y, btn_w, btn_h);
                        let btn_hov = raw_hov && (btn_kind != PillKind::Installed || can_uninstall);
                        let draw_lbl = if btn_kind == PillKind::Installed && btn_hov && can_uninstall {
                            "Uninstall"
                        } else {
                            btn_lbl.as_str()
                        };
                        draw_pill_button(
                            surf,
                            text,
                            pal,
                            scale,
                            btn_x,
                            btn_y,
                            btn_w,
                            btn_h,
                            draw_lbl,
                            btn_kind,
                            true,
                            btn_hov,
                            false,
                            true,
                        );
                        if btn_kind != PillKind::Working {
                            hits.push(HitRect {
                                x: btn_x,
                                y: btn_y,
                                w: btn_w,
                                h: btn_h,
                                action: HitAction::ActionCard(k.clone()),
                                cursor: CursorKind::Pointer,
                            });
                        }
                    }

                    // Center: Bold 1-line Title + Inline Source Badge Pill + Crisp 2-line Elided Description
                    let text_x = tile_x + tile_sz + s(12);
                    let text_right = btn_x - s(10);
                    let text_w = (text_right - text_x).max(s(48));

                    let line1_y = draw_y + s(14);
                    let pill_h = s(18);
                    let line1_h = th.max(pill_h);
                    if line1_y >= vp_y && line1_y + line1_h <= vp_bot {
                        let src_tr = strings::tr_dyn(&it.source);
                        let src_pw = text.measure_width(&src_tr, pt(7.8), scale, FontRole::UiBold) + s(14);
                        let has_alpha = !it.tag_badge.is_empty();
                        let alpha_pw = if has_alpha {
                            let alpha_tr = strings::tr_dyn(&it.tag_badge);
                            text.measure_width(&alpha_tr, pt(7.8), scale, FontRole::UiBold) + s(14)
                        } else {
                            0
                        };
                        let raw_title_w = text.measure_width(&it.title, pt(10.0), scale, FontRole::UiBold);
                        let min_title_w = raw_title_w.min(s(124));
                        let show_src = text_w >= min_title_w + s(6) + src_pw;
                        let show_alpha = show_src && has_alpha && text_w >= min_title_w + s(6) + src_pw + s(5) + alpha_pw;
                        let badges_w = if show_src {
                            src_pw + s(6) + if show_alpha { alpha_pw + s(5) } else { 0 }
                        } else {
                            0
                        };
                        let title_avail = (text_w - badges_w).max(s(44));
                        let title_vis = elide_text(text, &it.title, pt(10.0), scale, FontRole::UiBold, title_avail);
                        let title_w = text.measure_width(&title_vis, pt(10.0), scale, FontRole::UiBold);

                        surf.draw_text(
                            text,
                            text_x,
                            line1_y + (line1_h + ta - td) / 2,
                            text_x + title_avail,
                            &title_vis,
                            pt(10.0),
                            scale,
                            FontRole::UiBold,
                            pal.text,
                        );

                        let mut bx_pill = text_x + title_w + s(6);
                        let by_pill = line1_y + (line1_h - pill_h) / 2;
                        if show_src && bx_pill + src_pw <= text_right + s(2) {
                            let (sbg, sfg) = source_badge_colors(pal, &it.source);
                            let drawn_w = draw_badge_pill(
                                surf,
                                text,
                                scale,
                                bx_pill,
                                by_pill,
                                pill_h,
                                &it.source,
                                sbg,
                                None,
                                sfg,
                            );
                            bx_pill += drawn_w + s(5);
                        }
                        if show_alpha && bx_pill + alpha_pw <= text_right + s(2) {
                            let _ = draw_badge_pill(
                                surf,
                                text,
                                scale,
                                bx_pill,
                                by_pill,
                                pill_h,
                                &it.tag_badge,
                                pal.alpha_bg,
                                Some(pal.alpha_border),
                                pal.alpha_fg,
                            );
                        }
                    }

                    // 2-line muted description with guaranteed clean ellipsis
                    let desc_lines = wrap_lines_elided(
                        text,
                        &it.summary,
                        pt(8.5),
                        scale,
                        FontRole::UiRegular,
                        text_w,
                        2,
                    );
                    let mut dy_desc = line1_y + line1_h + s(6);
                    for dl in &desc_lines {
                        if dy_desc >= vp_y && dy_desc + dh <= vp_bot && dy_desc + dh <= draw_y + card_h - s(8) {
                            surf.draw_text(
                                text,
                                text_x,
                                dy_desc + da,
                                text_right,
                                dl,
                                pt(8.5),
                                scale,
                                FontRole::UiRegular,
                                pal.text_dim,
                            );
                        }
                        dy_desc += dh + s(3);
                    }

                    // Card click selects details (pushed AFTER button so button takes hit priority)
                    if vis_y1 > vis_y0 {
                        hits.push(HitRect {
                            x: cx,
                            y: vis_y0,
                            w: cw,
                            h: vis_y1 - vis_y0,
                            action: HitAction::SelectCard(k.clone()),
                            cursor: CursorKind::Pointer,
                        });
                    }
                }
            }
            cur_y += card_h + gap;
        }
        cur_y += s(8);
    }

    // Search results: smart alternatives + APT archive package matches
    if st.search_active {
        if let Some(alt) = alt_match {
            let draw_y = vp_y + cur_y - st.scroll_y;
            if draw_y >= vp_y && draw_y + hh <= vp_bot {
                surf.draw_text(
                    text,
                    area_x + s(2),
                    draw_y + ha,
                    area_x + area_w,
                    &alt.heading,
                    pt(9.8),
                    scale,
                    FontRole::UiBold,
                    pal.accent,
                );
            }
            cur_y += hh + s(8);
            for item in &alt.items {
                let row_h = s(40);
                let dy = vp_y + cur_y - st.scroll_y;
                if dy >= vp_y && dy + row_h <= vp_bot {
                    let row_hov = st.is_hovered(area_x, dy, area_w, row_h);
                    fill_rounded_rect(
                        surf,
                        area_x,
                        dy,
                        area_w,
                        row_h,
                        s(8),
                        if row_hov { pal.card_hover } else { pal.card },
                    );
                    stroke_rounded_rect(
                        surf,
                        (area_x, dy, area_w, row_h),
                        s(8),
                        s(1).max(1),
                        if row_hov { pal.card_border_hover } else { pal.card_border },
                    );
                    let ic_sz = s(20);
                    draw_cube_icon(surf, area_x + s(12), dy + (row_h - ic_sz) / 2, ic_sz, pal.accent);
                    let rbase = dy + (row_h + da - dd) / 2;
                    let raw_alt = format_alternative_row_text(&item.title, &item.about);
                    let line_txt = elide_text(
                        text,
                        &raw_alt,
                        pt(9.0),
                        scale,
                        FontRole::UiRegular,
                        (area_w - s(170)).max(s(80)),
                    );
                    surf.draw_text(
                        text,
                        area_x + s(40),
                        rbase,
                        area_x + area_w - s(124),
                        &line_txt,
                        pt(9.0),
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    let (sbg, sfg) = source_badge_colors(pal, &item.badge);
                    let bw_p = text.measure_width(&strings::tr_dyn(&item.badge), pt(7.8), scale, FontRole::UiBold) + s(14);
                    let _ = draw_badge_pill(
                        surf,
                        text,
                        scale,
                        area_x + area_w - bw_p - s(12),
                        dy + (row_h - s(18)) / 2,
                        s(18),
                        &item.badge,
                        sbg,
                        None,
                        sfg,
                    );
                    let alt_action = if let Some(k) = st
                        .catalog
                        .resolve_entry(&item.id)
                        .or_else(|| item.package.as_deref().and_then(|p| st.catalog.resolve_entry(p)))
                    {
                        HitAction::SelectCard(k)
                    } else if let Some(ref pkg) = item.package {
                        HitAction::InstallAptPkg(pkg.clone())
                    } else if let Some(ref url) = item.url {
                        HitAction::OpenUrl(url.clone())
                    } else if let Some(ref fid) = item.flatpak {
                        HitAction::InstallFlatpakId {
                            id: fid.clone(),
                            title: item.title.clone(),
                        }
                    } else {
                        HitAction::SearchQuery(item.title.clone())
                    };
                    hits.push(HitRect {
                        x: area_x,
                        y: dy,
                        w: area_w,
                        h: row_h,
                        action: alt_action,
                        cursor: CursorKind::Pointer,
                    });
                }
                cur_y += row_h + s(6);
            }
            cur_y += s(6);
        }
        if st.visible_apt_row_count() > 0 {
            let draw_y = vp_y + cur_y - st.scroll_y;
            if draw_y >= vp_y && draw_y + hh <= vp_bot {
                let arch_hdr = format!(
                    "{}{} ({})",
                    i18n::tr("Archive"),
                    i18n::tr(" packages"),
                    st.visible_apt_row_count()
                );
                surf.draw_text(
                    text,
                    area_x + s(2),
                    draw_y + ha,
                    area_x + area_w,
                    &arch_hdr,
                    pt(10.0),
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
            }
            cur_y += hh + s(8);
            for (pkg, summ, iver) in st.search_apt_rows.iter().take(30) {
                let row_h = s(38);
                let dy = vp_y + cur_y - st.scroll_y;
                if dy >= vp_y && dy + row_h <= vp_bot {
                    let row_hov = st.is_hovered(area_x, dy, area_w, row_h);
                    fill_rounded_rect(
                        surf,
                        area_x,
                        dy,
                        area_w,
                        row_h,
                        s(8),
                        if row_hov { pal.card_hover } else { pal.card },
                    );
                    stroke_rounded_rect(
                        surf,
                        (area_x, dy, area_w, row_h),
                        s(8),
                        s(1).max(1),
                        if row_hov { pal.card_border_hover } else { pal.card_border },
                    );
                    let ic_sz = s(20);
                    draw_cube_icon(surf, area_x + s(10), dy + (row_h - ic_sz) / 2, ic_sz, pal.text_dim);
                    let rbase = dy + (row_h + da - dd) / 2;
                    let name_w = s(190).min(area_w / 3);
                    let nvis = elide_text(text, pkg, pt(9.0), scale, FontRole::UiBold, name_w - s(8));
                    surf.draw_text(
                        text,
                        area_x + s(38),
                        rbase,
                        area_x + s(38) + name_w,
                        &nvis,
                        pt(9.0),
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    let apt_btn_lbl = if iver.is_some() { i18n::tr("Installed") } else { i18n::tr("Install") };
                    let apt_check = if iver.is_some() { s(18) } else { 0 };
                    let btn_w = (text.measure_width(apt_btn_lbl, pt(8.5), scale, FontRole::UiBold) + apt_check + s(22))
                        .clamp(s(86), s(136));
                    let btn_h = s(24);
                    let btn_x = area_x + area_w - btn_w - s(10);
                    let btn_y = dy + (row_h - btn_h) / 2;
                    let desc_x = area_x + s(44) + name_w;
                    let desc_w = (btn_x - desc_x - s(10)).max(s(40));
                    let sv = elide_text(text, summ, pt(8.5), scale, FontRole::UiRegular, desc_w);
                    surf.draw_text(
                        text,
                        desc_x,
                        rbase,
                        btn_x - s(8),
                        &sv,
                        pt(8.5),
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    if iver.is_some() {
                        draw_pill_button(
                            surf,
                            text,
                            pal,
                            scale,
                            btn_x,
                            btn_y,
                            btn_w,
                            btn_h,
                            "Installed",
                            PillKind::Installed,
                            true,
                            false,
                            false,
                            true,
                        );
                    } else {
                        let bhov = st.is_hovered(btn_x, btn_y, btn_w, btn_h);
                        draw_pill_button(
                            surf,
                            text,
                            pal,
                            scale,
                            btn_x,
                            btn_y,
                            btn_w,
                            btn_h,
                            "Install",
                            PillKind::Primary,
                            true,
                            bhov,
                            false,
                            true,
                        );
                        hits.push(HitRect {
                            x: btn_x,
                            y: btn_y,
                            w: btn_w,
                            h: btn_h,
                            action: HitAction::InstallAptPkg(pkg.clone()),
                            cursor: CursorKind::Pointer,
                        });
                    }
                }
                cur_y += row_h + s(5);
            }
        }
    }

    st.max_scroll_y = (cur_y - vp_h).max(0);
    st.scroll_y = st.scroll_y.clamp(0, st.max_scroll_y);
}

#[allow(clippy::too_many_arguments)]
fn render_browse_table(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut AppIcons,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let r = s(10);
    fill_rounded_rect(surf, x, y, w, h, r, pal.card);

    // Modern table header bar
    let hdr_h = s(32);
    let inner_x = x + s(1);
    let inner_w = w - s(2);
    fill_rounded_rect_clipped(surf, inner_x, y + s(1), inner_w, hdr_h + r, r - s(1), pal.header_bg, y + s(1), y + hdr_h);
    surf.fill_rect(inner_x, y + hdr_h, inner_w, s(1).max(1), pal.line);

    let sb_w = s(SCROLLBAR_W_LPX);
    let content_w = (w - sb_w - s(6)).max(s(220));
    let c_act = s(134);
    let c_src = s(106);
    let c_name = (content_w * 27 / 100).clamp(s(170), s(250));
    let c_desc = (content_w - c_name - c_src - c_act).max(s(80));

    let col_name_x = x + s(12);
    let col_desc_x = x + c_name;
    let col_src_x = col_desc_x + c_desc;
    let col_act_x = col_src_x + c_src;

    let (ha, hd, _) = text.line_metrics(pt(8.2), scale, FontRole::UiBold);
    let hbase = y + (hdr_h + ha - hd) / 2;
    let hdr_app = i18n::tr("App").to_uppercase();
    let hdr_desc = i18n::tr("Description").to_uppercase();
    let hdr_src = i18n::tr("Source").to_uppercase();
    let hdr_act = i18n::tr("Action").to_uppercase();
    surf.draw_text(text, col_name_x, hbase, col_desc_x - s(6), &hdr_app, pt(8.2), scale, FontRole::UiBold, pal.text_dim);
    surf.draw_text(text, col_desc_x + s(6), hbase, col_src_x - s(6), &hdr_desc, pt(8.2), scale, FontRole::UiBold, pal.text_dim);
    surf.draw_text(text, col_src_x + s(6), hbase, col_act_x - s(6), &hdr_src, pt(8.2), scale, FontRole::UiBold, pal.text_dim);
    surf.draw_text(text, col_act_x + s(6), hbase, x + content_w - s(6), &hdr_act, pt(8.2), scale, FontRole::UiBold, pal.text_dim);

    let raw_keys: Vec<String> = if st.search_active {
        st.search_keys.clone()
    } else {
        let (secs, _) = st.catalog.sections_for_category(&st.active_cat);
        secs.into_iter().flat_map(|sc| sc.keys).collect()
    };
    let keys: Vec<String> = raw_keys
        .into_iter()
        .filter(|k| st.catalog.get(k).is_some_and(|it| st.source_filter.matches(it)))
        .collect();

    let apt_rows_count = st.visible_apt_row_count();

    let row_h = s(36);
    let body_top = y + hdr_h + s(1);
    let body_bot = y + h - s(2);
    let body_h = (body_bot - body_top).max(s(36));
    let total_rows = keys.len() + apt_rows_count;
    let total_h = (total_rows as i32) * row_h + s(4);
    st.max_scroll_y = (total_h - body_h).max(0);
    st.scroll_y = st.scroll_y.clamp(0, st.max_scroll_y);

    let (na, nd, _) = text.line_metrics(pt(9.2), scale, FontRole::UiBold);
    let (da, dd, _) = text.line_metrics(pt(8.8), scale, FontRole::UiRegular);
    let ic_sz = s(20);
    let pill_h = s(18);
    let btn_h = s(24);
    let row_w = content_w - s(2);

    if total_rows == 0 {
        let msg = i18n::tr("No apps match the current filter.");
        let mw_txt = text.measure_width(msg, pt(9.5), scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x + (w - mw_txt) / 2,
            body_top + s(34) + na,
            x + w - s(16),
            msg,
            pt(9.5),
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    let mut ry = body_top - st.scroll_y;
    for (row_idx, k) in keys.iter().enumerate() {
        let Some(it) = st.catalog.get(k).cloned() else { continue };
        if ry >= body_top && ry + row_h <= body_bot {
            let sel = st.selected_key.as_deref() == Some(k.as_str());
            let hov = st.is_hovered(inner_x, ry, row_w, row_h);
            let row_bg = if sel {
                pal.selected
            } else if hov {
                pal.card_hover
            } else if row_idx % 2 == 1 {
                pal.row_alt
            } else {
                pal.card
            };
            surf.fill_rect(inner_x, ry, row_w, row_h, row_bg);
            if sel {
                let bar_w = s(3).max(2);
                surf.fill_rect(inner_x, ry + s(4), bar_w, row_h - s(8), pal.accent);
            }
            if row_idx + 1 < total_rows {
                surf.fill_rect(inner_x + s(12), ry + row_h - s(1).max(1), row_w - s(24), s(1).max(1), pal.line);
            }

            // Crisp 20x20 app icon on the left of every row
            let ix = col_name_x;
            let iy = ry + (row_h - ic_sz) / 2;
            if let Some(pm) = icons.app_icon(&it.pkg_id, &it.icon_hint, it.flatpak_id.as_deref(), ic_sz as u32) {
                surf.blit_icon(ix, iy, pm);
            } else {
                draw_procedural_app_icon(surf, ix, iy, ic_sz, &it.primary_cat, &it.icon_hint);
            }

            // Bold App Name
            let name_x = ix + ic_sz + s(10);
            let name_avail = (col_desc_x - name_x - s(8)).max(s(40));
            let nvis = elide_text(text, &it.title, pt(9.2), scale, FontRole::UiBold, name_avail);
            surf.draw_text(
                text,
                name_x,
                ry + (row_h + na - nd) / 2,
                col_desc_x - s(6),
                &nvis,
                pt(9.2),
                scale,
                FontRole::UiBold,
                pal.text,
            );

            // Muted Description
            let svis = elide_text(text, &it.summary, pt(8.8), scale, FontRole::UiRegular, (c_desc - s(14)).max(s(40)));
            surf.draw_text(
                text,
                col_desc_x + s(6),
                ry + (row_h + da - dd) / 2,
                col_src_x - s(6),
                &svis,
                pt(8.8),
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );

            // Colored Source Pill
            let (sbg, sfg) = source_badge_colors(pal, &it.source);
            let _ = draw_badge_pill(
                surf,
                text,
                scale,
                col_src_x + s(6),
                ry + (row_h - pill_h) / 2,
                pill_h,
                &it.source,
                sbg,
                None,
                sfg,
            );

            // Inline Clickable Action Pill Button in rightmost column
            let row_launching = st.card_launch_label(&it);
            let can_uninstall = st.item_is_removable(&it);
            let (btn_lbl, btn_kind): (String, PillKind) = if let Some(lbl) = row_launching {
                (lbl, PillKind::Working)
            } else if it.installed {
                ("Installed".to_string(), PillKind::Installed)
            } else if it.via == "flathub" && !(st.catalog.flatpak_on && st.catalog.flathub_on) {
                ("Set up".to_string(), PillKind::Secondary)
            } else {
                ("Install".to_string(), PillKind::Primary)
            };
            let max_row_btn = if btn_kind == PillKind::Working { s(136) } else { s(126) };
            let btn_w = (c_act - s(10)).clamp(s(76), max_row_btn);
            let btn_x = col_act_x + s(4);
            let btn_y = ry + (row_h - btn_h) / 2;
            let raw_hov = btn_kind != PillKind::Working && st.is_hovered(btn_x, btn_y, btn_w, btn_h);
            let btn_hov = raw_hov && (btn_kind != PillKind::Installed || can_uninstall);
            let draw_lbl = if btn_kind == PillKind::Installed && btn_hov && can_uninstall {
                "Uninstall"
            } else {
                btn_lbl.as_str()
            };
            draw_pill_button(
                surf,
                text,
                pal,
                scale,
                btn_x,
                btn_y,
                btn_w,
                btn_h,
                draw_lbl,
                btn_kind,
                true,
                btn_hov,
                false,
                true,
            );
            if btn_kind != PillKind::Working {
                hits.push(HitRect {
                    x: btn_x,
                    y: btn_y,
                    w: btn_w,
                    h: btn_h,
                    action: HitAction::ActionCard(k.clone()),
                    cursor: CursorKind::Pointer,
                });
            }
            hits.push(HitRect {
                x: inner_x,
                y: ry,
                w: row_w,
                h: row_h,
                action: HitAction::SelectCard(k.clone()),
                cursor: CursorKind::Pointer,
            });
        }
        ry += row_h;
    }

    // Archive APT package rows when full search is active
    if apt_rows_count > 0 {
        for (a_idx, (pkg, summ, iver)) in st.search_apt_rows.iter().take(apt_rows_count).enumerate() {
            let row_idx = keys.len() + a_idx;
            if ry >= body_top && ry + row_h <= body_bot {
                let hov = st.is_hovered(inner_x, ry, row_w, row_h);
                let row_bg = if hov {
                    pal.card_hover
                } else if row_idx % 2 == 1 {
                    pal.row_alt
                } else {
                    pal.card
                };
                surf.fill_rect(inner_x, ry, row_w, row_h, row_bg);
                if row_idx + 1 < total_rows {
                    surf.fill_rect(inner_x + s(12), ry + row_h - s(1).max(1), row_w - s(24), s(1).max(1), pal.line);
                }
                let ix = col_name_x;
                let iy = ry + (row_h - ic_sz) / 2;
                draw_cube_icon(surf, ix, iy, ic_sz, pal.text_dim);

                let name_x = ix + ic_sz + s(10);
                let nvis = elide_text(text, pkg, pt(9.2), scale, FontRole::UiBold, (col_desc_x - name_x - s(8)).max(s(40)));
                surf.draw_text(text, name_x, ry + (row_h + na - nd) / 2, col_desc_x - s(6), &nvis, pt(9.2), scale, FontRole::UiBold, pal.text);

                let svis = elide_text(text, summ, pt(8.8), scale, FontRole::UiRegular, (c_desc - s(14)).max(s(40)));
                surf.draw_text(text, col_desc_x + s(6), ry + (row_h + da - dd) / 2, col_src_x - s(6), &svis, pt(8.8), scale, FontRole::UiRegular, pal.text_dim);

                let (sbg, sfg) = source_badge_colors(pal, "Archive");
                let _ = draw_badge_pill(surf, text, scale, col_src_x + s(6), ry + (row_h - pill_h) / 2, pill_h, "Archive", sbg, None, sfg);

                let btn_w = (c_act - s(10)).clamp(s(76), s(126));
                let btn_x = col_act_x + s(4);
                let btn_y = ry + (row_h - btn_h) / 2;
                if iver.is_some() {
                    draw_pill_button(surf, text, pal, scale, btn_x, btn_y, btn_w, btn_h, "Installed", PillKind::Installed, true, false, false, true);
                } else {
                    let btn_hov = st.is_hovered(btn_x, btn_y, btn_w, btn_h);
                    draw_pill_button(surf, text, pal, scale, btn_x, btn_y, btn_w, btn_h, "Install", PillKind::Primary, true, btn_hov, false, true);
                    hits.push(HitRect {
                        x: btn_x,
                        y: btn_y,
                        w: btn_w,
                        h: btn_h,
                        action: HitAction::InstallAptPkg(pkg.clone()),
                        cursor: CursorKind::Pointer,
                    });
                }
            }
            ry += row_h;
        }
    }

    let (sb_hov, sb_drag) = st.scrollbar_visual_state(ScrollTarget::Browse);
    if let Some(geom) = draw_scrollbar(
        surf,
        pal,
        scale,
        x + w - sb_w - s(2),
        body_top + s(2),
        body_h - s(4),
        st.scroll_y,
        st.max_scroll_y,
        ScrollTarget::Browse,
        sb_hov,
        sb_drag,
    ) {
        st.scrollbars.push(geom);
    }
    stroke_rounded_rect(surf, (x, y, w, h), r, s(1).max(1), pal.card_border);
}

#[allow(clippy::too_many_arguments)]
fn render_details_pane(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut AppIcons,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    key: &str,
    dx: i32,
    dy: i32,
    dw: i32,
    dh: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let Some(it) = st.catalog.get(key).cloned() else { return };
    st.detail_rect = (dx, dy, dw, dh);

    let r = s(10);
    let pad = s(16);
    fill_rounded_rect(surf, dx, dy, dw, dh, r, pal.card);
    stroke_rounded_rect(surf, (dx, dy, dw, dh), r, s(1).max(1), pal.card_border);

    // Header: 60x60 soft icon tile + 48x48 icon + title + source/alpha pills + rounded X close button
    let tile_sz = s(58);
    let ic_sz = s(46);
    let tile_x = dx + pad;
    let tile_y = dy + pad;
    fill_rounded_rect(surf, tile_x, tile_y, tile_sz, tile_sz, s(12), pal.icon_tile);
    let ic_x = tile_x + (tile_sz - ic_sz) / 2;
    let ic_y = tile_y + (tile_sz - ic_sz) / 2;
    if let Some(pm) = icons.app_icon(&it.pkg_id, &it.icon_hint, it.flatpak_id.as_deref(), ic_sz as u32) {
        surf.blit_icon(ic_x, ic_y, pm);
    } else {
        draw_procedural_app_icon(surf, ic_x, ic_y, ic_sz, &it.primary_cat, &it.icon_hint);
    }

    let close_sz = s(26);
    let close_x = dx + dw - close_sz - s(12);
    let close_y = dy + s(12);
    let close_hov = st.is_hovered(close_x, close_y, close_sz, close_sz);
    if close_hov {
        fill_rounded_rect(surf, close_x, close_y, close_sz, close_sz, s(6), pal.nav_hover);
    }
    surf.draw_x_mark(
        close_x,
        close_y,
        close_sz,
        close_sz,
        s(7),
        s(1).max(1),
        if close_hov { pal.text } else { pal.text_dim },
    );
    hits.push(HitRect {
        x: close_x,
        y: close_y,
        w: close_sz,
        h: close_sz,
        action: HitAction::CloseDetails,
        cursor: CursorKind::Pointer,
    });

    let tx = tile_x + tile_sz + s(12);
    let tw = (close_x - tx - s(6)).max(s(80));
    let (na, _, nh) = text.line_metrics(pt(12.0), scale, FontRole::UiBold);
    let (sa, _, sh) = text.line_metrics(pt(9.2), scale, FontRole::UiRegular);
    let (fa, _, fh) = text.line_metrics(pt(8.6), scale, FontRole::UiRegular);

    let mut hy = tile_y + s(2);
    let title_vis = elide_text(text, &it.title, pt(12.0), scale, FontRole::UiBold, tw);
    surf.draw_text(text, tx, hy + na, tx + tw, &title_vis, pt(12.0), scale, FontRole::UiBold, pal.text);
    hy += nh + s(6);

    // Inline Source pill + optional Early Alpha pill + Installed badge
    let pill_h = s(19);
    let mut px = tx;
    let (sbg, sfg) = source_badge_colors(pal, &it.source);
    let sw = draw_badge_pill(surf, text, scale, px, hy, pill_h, &it.source, sbg, None, sfg);
    px += sw + s(5);
    if !it.tag_badge.is_empty() && px + s(60) < dx + dw - pad {
        let aw = draw_badge_pill(
            surf,
            text,
            scale,
            px,
            hy,
            pill_h,
            &it.tag_badge,
            pal.alpha_bg,
            Some(pal.alpha_border),
            pal.alpha_fg,
        );
        px += aw + s(5);
    }
    if let Some(lbl) = st.card_launch_label(&it) {
        if px + s(62) < dx + dw - pad {
            let work_bg = blend_rgb(pal.card, pal.accent, if pal.dark { 0.26 } else { 0.14 });
            let work_fg = if pal.dark { (0x93, 0xc5, 0xfd) } else { pal.accent };
            let _ = draw_working_badge_pill(
                surf,
                text,
                scale,
                px,
                hy,
                pill_h,
                &lbl,
                work_bg,
                Some(pal.accent),
                work_fg,
            );
        }
    } else if it.installed && px + s(62) < dx + dw - pad {
        let _ = draw_badge_pill(
            surf,
            text,
            scale,
            px,
            hy,
            pill_h,
            "Installed",
            pal.installed_bg,
            Some(pal.installed_border),
            pal.installed_fg,
        );
    }
    hy = (hy + pill_h + s(10)).max(tile_y + tile_sz + s(12));

    // Hairline divider below header
    surf.fill_rect(dx + pad, hy, dw - pad * 2, s(1).max(1), pal.line);

    let footer_h = s(54);
    let body_top = hy + s(10);
    let body_bot = dy + dh - footer_h - s(6);
    let body_h = (body_bot - body_top).max(s(40));
    let sb_w = s(SCROLLBAR_W_LPX);
    let content_w = (dw - pad * 2 - sb_w - s(4)).max(s(120));

    // Pre-build scrollable content blocks for exact height & smooth wheel scrolling
    enum DetailLine {
        Summary(String),
        Note(String),
        Fact(String),
        Body(String),
        Gap(i32),
    }
    let mut dlines: Vec<DetailLine> = Vec::new();
    for ln in wrap_lines(text, &it.summary, pt(9.2), scale, FontRole::UiRegular, content_w, 6) {
        dlines.push(DetailLine::Summary(ln));
    }
    dlines.push(DetailLine::Gap(s(10)));

    // Live launch / Stage-2 unpacking banner right in the Details pane so users never worry
    if st.is_launching(&it.key) {
        let live_msg = if it.pkg_id == steam::PACKAGES[0] {
            "Finishing Steam setup (Stage 2): unpacking the Steam client & runtime in the background (~15\u{2013}30 s). Steam will open automatically \u{2014} all good, no need to click again!"
        } else if it.pkg_id == "epic-games-launcher" {
            "Starting Epic Games Store in the background \u{2014} window will appear shortly, no need to click again."
        } else {
            "Starting in the background \u{2014} window will appear shortly."
        };
        for wl in wrap_lines(text, live_msg, pt(8.8), scale, FontRole::UiRegular, content_w - s(16), 6) {
            dlines.push(DetailLine::Note(wl));
        }
        dlines.push(DetailLine::Gap(s(10)));
    }

    // Extra note strip (e.g. Discord, OBS, DaVinci Resolve) — moved cleanly out of card grid into Details!
    if let Some(ref n) = it.note {
        for wl in wrap_lines(text, n, pt(8.8), scale, FontRole::UiRegular, content_w - s(16), 10) {
            dlines.push(DetailLine::Note(wl));
        }
        dlines.push(DetailLine::Gap(s(10)));
    }

    // Metadata & live diagnostics (R7 WinBoat, R8 DaVinci Resolve)
    let mut facts: Vec<String> = Vec::new();
    if !it.publisher.is_empty() {
        facts.push(format!("Publisher: {}", it.publisher));
    }
    if !it.pkg_id.is_empty() {
        facts.push(format!("Package ID: {}", it.pkg_id));
    }
    if !it.where_text.is_empty() {
        facts.push(it.where_text.clone());
    }
    if let Some(ref iv) = it.installed_version {
        facts.push(format!("Installed version: {iv}"));
    }
    if it.key == "pro:davinci-resolve" {
        let rs = &st.catalog.resolve_state;
        facts.push(format!(
            "GPU OpenCL ICD: {} (detected GPU: {})",
            rs.opencl_icd,
            rs.gpu_vendor.as_deref().unwrap_or("generic")
        ));
        facts.push(format!(
            "Runtime & OpenCL packages: {}",
            if rs.missing_packages.is_empty() {
                "all installed".to_string()
            } else {
                format!("will install {}", rs.missing_packages.join(", "))
            }
        ));
        if rs.installed {
            facts.push(if rs.conflicting_libs.is_empty() {
                "Ubuntu 26.04 library fix: clean (/opt/resolve/libs/_disabled/)".to_string()
            } else {
                format!("Ubuntu 26.04 library fix: {} conflicting bundled GLib/GIO libs need moving", rs.conflicting_libs.len())
            });
        }
    } else if it.prog_id.as_deref() == Some("winboat") {
        let wb = catalog::check_winboat_prereqs(&st.inst);
        facts.extend(wb.summary_lines);
    } else if it.pkg_id == "obs-studio" || it.key == "obs-studio" {
        let obs = catalog::check_obs_diagnostics(&st.inst);
        facts.extend(obs.summary_lines);
    }
    if !it.checked_date.is_empty() {
        facts.push(format!("Route checked on {}", it.checked_date));
    }

    for f in &facts {
        for wl in wrap_lines(text, f, pt(8.6), scale, FontRole::UiRegular, content_w - s(10), 4) {
            dlines.push(DetailLine::Fact(wl));
        }
    }
    dlines.push(DetailLine::Gap(s(8)));

    let mut desc_parts = Vec::new();
    if !it.source_note.is_empty() && it.note.as_deref() != Some(it.source_note.as_str()) {
        desc_parts.push(it.source_note.clone());
    }
    if !it.how.is_empty() && it.how != it.source_note && it.note.as_deref() != Some(it.how.as_str()) {
        desc_parts.push(it.how.clone());
    }
    if it.key == "pro:davinci-resolve" {
        desc_parts.push(
            "1. Click Open Download Page to download DaVinci_Resolve_*_Linux.zip (Free or Studio).\n2. Click Pick Zip... to auto-detect Free vs Studio, install OpenCL & runtime packages, and move conflicting GLib/GIO libs into _disabled/."
                .to_string(),
        );
    }
    for part in &desc_parts {
        for wl in wrap_lines(text, part, pt(8.8), scale, FontRole::UiRegular, content_w, 10) {
            dlines.push(DetailLine::Body(wl));
        }
        dlines.push(DetailLine::Gap(s(6)));
    }

    // Measure total scrollable height
    let line_height_of = |dl: &DetailLine| -> i32 {
        match dl {
            DetailLine::Summary(_) => sh + s(3),
            DetailLine::Note(_) => fh + s(4),
            DetailLine::Fact(_) => fh + s(4),
            DetailLine::Body(_) => fh + s(4),
            DetailLine::Gap(g) => *g,
        }
    };
    let total_body_h: i32 = dlines.iter().map(line_height_of).sum();
    st.detail_max_scroll_y = (total_body_h - body_h).max(0);
    st.detail_scroll_y = st.detail_scroll_y.clamp(0, st.detail_max_scroll_y);

    let mut cy = body_top - st.detail_scroll_y;
    for dl in &dlines {
        let step = line_height_of(dl);
        match dl {
            DetailLine::Summary(txt) => {
                if cy >= body_top && cy + sh <= body_bot {
                    surf.draw_text(text, dx + pad, cy + sa, dx + pad + content_w, txt, pt(9.2), scale, FontRole::UiRegular, pal.text);
                }
            }
            DetailLine::Note(txt) => {
                if cy >= body_top && cy + fh <= body_bot {
                    let bar_w = s(3).max(2);
                    surf.fill_rect(dx + pad, cy, bar_w, step, pal.accent);
                    surf.draw_text(text, dx + pad + s(10), cy + fa, dx + pad + content_w, txt, pt(8.8), scale, FontRole::UiRegular, pal.link);
                }
            }
            DetailLine::Fact(txt) => {
                if cy >= body_top && cy + fh <= body_bot {
                    surf.draw_text(text, dx + pad + s(4), cy + fa, dx + pad + content_w, txt, pt(8.6), scale, FontRole::UiRegular, pal.text_dim);
                }
            }
            DetailLine::Body(txt) => {
                if cy >= body_top && cy + fh <= body_bot {
                    surf.draw_text(text, dx + pad, cy + fa, dx + pad + content_w, txt, pt(8.8), scale, FontRole::UiRegular, pal.text);
                }
            }
            DetailLine::Gap(_) => {}
        }
        cy += step;
    }

    if st.detail_max_scroll_y > 0 {
        let (sb_hov, sb_drag) = st.scrollbar_visual_state(ScrollTarget::Detail);
        if let Some(geom) = draw_scrollbar(
            surf,
            pal,
            scale,
            dx + dw - sb_w - s(4),
            body_top,
            body_h,
            st.detail_scroll_y,
            st.detail_max_scroll_y,
            ScrollTarget::Detail,
            sb_hov,
            sb_drag,
        ) {
            st.scrollbars.push(geom);
        }
    }

    // Pinned modern footer action strip
    let foot_y = dy + dh - footer_h;
    surf.fill_rect(dx + pad, foot_y, dw - pad * 2, s(1).max(1), pal.line);
    let bh = s(32);
    let by = foot_y + (footer_h - bh) / 2;
    let mut bx = dx + pad;
    if it.key == "pro:davinci-resolve" {
        let bw1 = calc_button_width(text, "Download Page", scale, false, 118).min((dw - pad * 2 - s(8)) / 2);
        draw_button(surf, text, pal, scale, bx, by, bw1, bh, "Download Page", false, true, st.is_hovered(bx, by, bw1, bh), false);
        hits.push(HitRect { x: bx, y: by, w: bw1, h: bh, action: HitAction::DetailResolveUrl, cursor: CursorKind::Pointer });
        bx += bw1 + s(8);
        let bw2 = (dx + dw - pad - bx).max(s(96));
        draw_button(surf, text, pal, scale, bx, by, bw2, bh, "Pick Zip...", true, true, st.is_hovered(bx, by, bw2, bh), true);
        hits.push(HitRect { x: bx, y: by, w: bw2, h: bh, action: HitAction::DetailInstall(key.to_string()), cursor: CursorKind::Pointer });
    } else if it.via == "flathub" && !it.installed && !(st.catalog.flatpak_on && st.catalog.flathub_on) {
        let bw = calc_button_width(text, "Set up Flatpak...", scale, false, 136);
        draw_button(surf, text, pal, scale, bx, by, bw, bh, "Set up Flatpak...", true, true, st.is_hovered(bx, by, bw, bh), false);
        hits.push(HitRect { x: bx, y: by, w: bw, h: bh, action: HitAction::DetailSetupFlatpak, cursor: CursorKind::Pointer });
    } else if !it.installed {
        let with_sh = it.via != "flathub";
        let bw = calc_button_width(text, "Install", scale, with_sh, 116);
        draw_button(surf, text, pal, scale, bx, by, bw, bh, "Install", true, true, st.is_hovered(bx, by, bw, bh), with_sh);
        hits.push(HitRect { x: bx, y: by, w: bw, h: bh, action: HitAction::DetailInstall(key.to_string()), cursor: CursorKind::Pointer });
    } else {
        if let Some(lbl) = st.launch_button_label(&it) {
            let bw_open = calc_button_width(text, &lbl, scale, true, 156);
            draw_pill_button(surf, text, pal, scale, bx, by, bw_open, bh, &lbl, PillKind::Working, true, false, false, false);
            bx += bw_open + s(8);
        } else {
            let bw_open = calc_button_width(text, "Launch", scale, false, 96);
            draw_button(surf, text, pal, scale, bx, by, bw_open, bh, "Launch", true, true, st.is_hovered(bx, by, bw_open, bh), false);
            hits.push(HitRect { x: bx, y: by, w: bw_open, h: bh, action: HitAction::DetailOpen(key.to_string()), cursor: CursorKind::Pointer });
            bx += bw_open + s(8);
        }
        if (!it.pkg_id.is_empty() || it.flatpak_id.is_some())
            && it.via != "geproton"
            && aptplan::critical_packages([it.pkg_id.as_str()]).is_empty()
        {
            let bw_rm = calc_button_width(text, "Remove", scale, false, 96);
            draw_pill_button(
                surf,
                text,
                pal,
                scale,
                bx,
                by,
                bw_rm,
                bh,
                "Remove",
                PillKind::Danger,
                true,
                st.is_hovered(bx, by, bw_rm, bh),
                false,
                false,
            );
            hits.push(HitRect { x: bx, y: by, w: bw_rm, h: bh, action: HitAction::DetailRemove(key.to_string()), cursor: CursorKind::Pointer });
        }
    }
}

/// What the Updates page shows, decided from the last read-only simulation alone.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdatesView {
    /// The first simulation is still running.
    Loading,
    /// Package lists are out of date or were never fetched: invite a check, never an error.
    NeedsCheck,
    /// The simulation failed for another reason (e.g. another program holds the package lock).
    Failed(String),
    UpToDate,
    Available { total: usize, nfua: usize, security: usize, new: usize },
}

/// NFUA OS's own packages are listed first, under their own heading.
fn is_nfua_package(e: &PlanEntry) -> bool {
    e.name.to_ascii_lowercase().starts_with("nfua") || e.origin.to_ascii_lowercase().contains("nfua")
}

fn updates_view(plan: Option<&AptPlan>, checked_secs: Option<u64>) -> UpdatesView {
    let Some(p) = plan else { return UpdatesView::Loading };
    if p.stale_cache {
        return UpdatesView::NeedsCheck;
    }
    if !p.ok {
        let first = p
            .errors
            .first()
            .and_then(|e| e.lines().map(str::trim).find(|l| !l.is_empty()))
            .unwrap_or("APT did not say why")
            .to_string();
        return UpdatesView::Failed(first);
    }
    let total = p.updates_waiting();
    if total > 0 {
        return UpdatesView::Available {
            total,
            nfua: p.upgrade.iter().chain(&p.install).filter(|e| is_nfua_package(e)).count(),
            security: p.upgrade.iter().filter(|e| e.security).count(),
            new: p.install.len(),
        };
    }
    if checked_secs.is_none() {
        UpdatesView::NeedsCheck
    } else {
        UpdatesView::UpToDate
    }
}

/// Headline and one calm detail line for the status card. The headline total is the sidebar
/// badge total.
fn updates_hero_text(view: &UpdatesView, last_checked: &str) -> (String, String) {
    let last = format!("Last checked: {last_checked}");
    match view {
        UpdatesView::Loading => ("Looking for updates\u{2026}".to_string(), "Reading the local package list.".to_string()),
        UpdatesView::NeedsCheck => (
            "Check for NFUA OS & system updates".to_string(),
            format!("Package list is out of date \u{2014} click Check for updates to refresh. \u{00b7} {last}"),
        ),
        UpdatesView::Failed(why) => (
            "Couldn't read the package list".to_string(),
            format!("{why} \u{00b7} Click Check for updates to try again."),
        ),
        UpdatesView::UpToDate => ("You're up to date".to_string(), last),
        UpdatesView::Available { total, nfua, security, new } => {
            let mut parts = Vec::new();
            if *nfua > 0 {
                parts.push(format!("{} for NFUA OS", plural(*nfua, "update", "updates")));
            }
            if *security > 0 {
                parts.push(format!("{security} security"));
            }
            if *new > 0 {
                parts.push(plural(*new, "new package", "new packages"));
            }
            parts.push(last);
            (
                format!("{} available", plural(*total, "update", "updates")),
                parts.join(" \u{00b7} "),
            )
        }
    }
}

/// One line of the grouped update list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateRow {
    /// Group heading: NFUA OS (`true`) or System & Apps, with its item count.
    Heading(bool, usize),
    /// Index into `AptPlan::upgrade` (also the index into `updates_ticked`).
    Item(usize),
}

/// NFUA OS updates first, then System & Apps; a heading only for groups that have items.
fn update_rows(plan: &AptPlan) -> Vec<UpdateRow> {
    let (nfua, other): (Vec<usize>, Vec<usize>) =
        (0..plan.upgrade.len()).partition(|&i| is_nfua_package(&plan.upgrade[i]));
    let mut rows = Vec::with_capacity(plan.upgrade.len() + 2);
    for (is_nfua, group) in [(true, nfua), (false, other)] {
        if !group.is_empty() {
            rows.push(UpdateRow::Heading(is_nfua, group.len()));
            rows.extend(group.into_iter().map(UpdateRow::Item));
        }
    }
    rows
}

/// "Automatic updates: Off" / "Automatic updates: Daily at 03:00".
fn auto_updates_short(cfg: &AutoConfig) -> String {
    if !cfg.enabled {
        return "Automatic updates: Off".to_string();
    }
    let when = if cfg.schedule == "weekly" {
        format!("Weekly on {} at {}", auto_updates::DAYS_SHORT[(cfg.day as usize).min(6)], cfg.time)
    } else {
        format!("Daily at {}", cfg.time)
    };
    let what = if cfg.what == "all" { "" } else { ", security only" };
    format!("Automatic updates: {when}{what}")
}

/// Version pill: `old › new` (old dimmed, a drawn chevron, new bold), or just `› new` when the pair
/// would not fit in `max_w`. Drawn right-aligned so it ends at `right`; returns its left edge.
#[allow(clippy::too_many_arguments)]
fn draw_version_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    right: i32,
    y: i32,
    h: i32,
    e: &PlanEntry,
    max_w: i32,
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let lpx = pt(7.8);
    let (pad, gap, chev) = (s(8), s(5), s(5));
    let new_w = text.measure_width(&e.version, lpx, scale, FontRole::UiBold);
    let mut old = e.from.as_deref().filter(|f| !f.is_empty() && *f != e.version);
    let old_w = old.map_or(0, |f| text.measure_width(f, lpx, scale, FontRole::UiRegular));
    let pair_w = pad + old_w + gap + chev + gap + new_w + pad;
    if old.is_some() && pair_w > max_w {
        old = None;
    }
    let w = match old {
        Some(_) => pair_w,
        None => pad + chev + gap + new_w + pad,
    }
    .min(max_w.max(s(40)));
    let x = right - w;
    fill_rounded_rect(surf, x, y, w, h, h / 2, pal.header_bg);
    stroke_rounded_rect(surf, (x, y, w, h), h / 2, s(1).max(1), pal.line);
    let (a, d, _) = text.line_metrics(lpx, scale, FontRole::UiBold);
    let base = y + (h + a - d) / 2;
    let mut cx = x + pad;
    if let Some(f) = old {
        surf.draw_text(text, cx, base, cx + old_w + s(1), f, lpx, scale, FontRole::UiRegular, pal.text_dim);
        cx += old_w + gap;
    }
    // Chevron "›"
    let (mid, half) = (y as f32 + h as f32 / 2.0, chev as f32 * 0.8);
    let lw = (1.4 * scale).max(1.2);
    crate::icons::draw_line(surf, cx as f32, mid - half, cx as f32 + chev as f32 - lw / 2.0, mid, lw, pal.text_dim);
    crate::icons::draw_line(surf, cx as f32 + chev as f32 - lw / 2.0, mid, cx as f32, mid + half, lw, pal.text_dim);
    cx += chev + gap;
    surf.draw_text(text, cx, base, x + w - s(4), &e.version, lpx, scale, FontRole::UiBold, pal.text);
    x
}

fn link_width(text: &mut TextEngine, label: &str, scale: f32) -> i32 {
    text.measure_width(&strings::tr_dyn(label), pt(9.0), scale, FontRole::UiRegular) + ((4.0 * scale).round() as i32)
}

/// A quiet text link vertically centred in `h`; underlined on hover.
#[allow(clippy::too_many_arguments)]
fn draw_link(surf: &mut ShmSurface, text: &mut TextEngine, pal: &Palette, scale: f32, x: i32, y: i32, h: i32, label: &str, hovered: bool) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let lbl = strings::tr_dyn(label);
    let w = link_width(text, &lbl, scale);
    let (a, d, _) = text.line_metrics(pt(9.0), scale, FontRole::UiRegular);
    let base = y + (h + a - d) / 2;
    surf.draw_text(text, x + s(2), base, x + w, &lbl, pt(9.0), scale, FontRole::UiRegular, pal.link);
    if hovered {
        surf.fill_rect(x + s(2), base + s(2), w - s(4), s(1).max(1), pal.link);
    }
    w
}

#[allow(clippy::too_many_arguments)]
fn render_updates_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut AppIcons,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let one = s(1).max(1);
    let mx = rx + s(20);
    let mw = rw - s(40);
    let mut y = ry + s(14);
    let bottom = ry + rh - s(12);
    let bh = s(32);
    let (ta, td, th) = text.line_metrics(pt(14.5), scale, FontRole::UiBold);
    let (fa, fd, fh) = text.line_metrics(pt(8.8), scale, FontRole::UiRegular);

    // ---- Header: "Updates" + a quiet "Patch Notes" link on the right
    let hdr_h = th.max(s(28));
    let pn_lbl = i18n::tr("Patch Notes");
    let pn_w = link_width(text, pn_lbl, scale);
    let pn_x = mx + mw - pn_w;
    surf.draw_text(text, mx, y + (hdr_h + ta - td) / 2, pn_x - s(12), i18n::tr("Updates"), pt(14.5), scale, FontRole::UiBold, pal.text);
    let pn_hov = st.is_hovered(pn_x, y, pn_w, hdr_h);
    draw_link(surf, text, pal, scale, pn_x, y, hdr_h, pn_lbl, pn_hov);
    hits.push(HitRect { x: pn_x, y, w: pn_w, h: hdr_h, action: HitAction::UpdatesPatchNotes, cursor: CursorKind::Pointer });
    y += hdr_h + s(10);

    // ---- Status card: icon, headline, one detail line, one primary action
    let last_checked = st.updates_checked_secs.map(dpkg::format_datetime).unwrap_or_else(|| "never".to_string());
    let view = updates_view(st.updates_plan.as_ref(), st.updates_checked_secs);
    let (headline, detail) = updates_hero_text(&view, &last_checked);
    let hero_h = s(84);
    fill_rounded_rect(surf, mx, y, mw, hero_h, s(12), pal.card);
    stroke_rounded_rect(surf, (mx, y, mw, hero_h), s(12), one, pal.card_border);

    let (cta_lbl, cta_action, cta_on) = match &view {
        UpdatesView::Available { total, .. } => (format!("Install updates ({total})"), HitAction::UpdatesAll, true),
        UpdatesView::Loading => ("Check for updates".to_string(), HitAction::UpdatesCheck, false),
        _ => ("Check for updates".to_string(), HitAction::UpdatesCheck, true),
    };
    let cta_w = calc_button_width(text, &cta_lbl, scale, true, 150);
    let cta_x = mx + mw - s(18) - cta_w;
    let btn_y = y + (hero_h - bh) / 2;
    draw_button(surf, text, pal, scale, cta_x, btn_y, cta_w, bh, &cta_lbl, true, cta_on, cta_on && st.is_hovered(cta_x, btn_y, cta_w, bh), true);
    if cta_on {
        hits.push(HitRect { x: cta_x, y: btn_y, w: cta_w, h: bh, action: cta_action, cursor: CursorKind::Pointer });
    }
    let mut text_right = cta_x - s(16);
    if matches!(view, UpdatesView::Available { .. }) {
        let rc_w = calc_button_width(text, "Re-check", scale, false, 84);
        let rc_x = cta_x - s(8) - rc_w;
        draw_button(surf, text, pal, scale, rc_x, btn_y, rc_w, bh, "Re-check", false, true, st.is_hovered(rc_x, btn_y, rc_w, bh), false);
        hits.push(HitRect { x: rc_x, y: btn_y, w: rc_w, h: bh, action: HitAction::UpdatesCheck, cursor: CursorKind::Pointer });
        text_right = rc_x - s(16);
    }

    let circ = s(44);
    let ic_x = mx + s(18);
    let ic_y = y + (hero_h - circ) / 2;
    let (circ_bg, circ_bdr, ink) = match &view {
        UpdatesView::UpToDate => (pal.installed_bg, pal.installed_border, pal.installed_fg),
        UpdatesView::Failed(_) => (pal.alpha_bg, pal.alpha_border, pal.alpha_fg),
        UpdatesView::Available { .. } => (blend_rgb(pal.card, pal.accent, if pal.dark { 0.24 } else { 0.12 }), pal.accent, pal.accent),
        _ => (pal.icon_tile, pal.card_border, pal.text_dim),
    };
    fill_rounded_rect(surf, ic_x, ic_y, circ, circ, circ / 2, circ_bg);
    stroke_rounded_rect(surf, (ic_x, ic_y, circ, circ), circ / 2, one, circ_bdr);
    let gl = s(22);
    let (gx, gy) = (ic_x + (circ - gl) / 2, ic_y + (circ - gl) / 2);
    match &view {
        UpdatesView::UpToDate => draw_check_icon(surf, gx, gy, gl, ink),
        UpdatesView::Loading => draw_spinner_icon(surf, gx, gy, gl, ink, spinner_angle_deg()),
        _ => draw_sidebar_icon(surf, gx, gy, gl, SidebarIconKind::Updates, ink, pal.accent, false),
    }

    let tx = ic_x + circ + s(16);
    let (ha, hd, hh) = text.line_metrics(pt(12.5), scale, FontRole::UiBold);
    let block_h = hh + s(4) + fh;
    let top = y + (hero_h - block_h) / 2;
    let tmax = (text_right - tx).max(s(80));
    let hvis = elide_text(text, &strings::tr_dyn(&headline), pt(12.5), scale, FontRole::UiBold, tmax);
    surf.draw_text(text, tx, top + ha, tx + tmax, &hvis, pt(12.5), scale, FontRole::UiBold, pal.text);
    let dvis = elide_text(text, &strings::tr_dyn(&detail), pt(8.8), scale, FontRole::UiRegular, tmax);
    surf.draw_text(text, tx, top + hh + s(4) + fa, tx + tmax, &dvis, pt(8.8), scale, FontRole::UiRegular, pal.text_dim);
    let _ = (hd, fd);
    y += hero_h + s(14);

    // ---- Pinned bottom: gaming card, divider, maintenance & preferences bar
    let ge_h = s(58);
    let bar_y_pinned = bottom - bh;
    let ge_y_pinned = bar_y_pinned - s(12) - one - s(12) - ge_h;
    let list_plan = st.updates_plan.as_ref().filter(|p| p.ok && !p.upgrade.is_empty()).cloned();
    let ge_y = if let Some(plan) = list_plan {
        render_update_list(surf, text, st, pal, scale, mx, y, mw, (ge_y_pinned - s(14) - y).max(bh + s(8) + s(80)), &plan, hits);
        ge_y_pinned.max(y + bh + s(8) + s(80) + s(14))
    } else {
        st.updates_max_scroll_y = 0;
        st.updates_scroll_y = 0;
        y
    };

    // Gaming compatibility card
    let installed_tag = st.catalog.ge_state.installed.first().map(|g| g.tag.clone());
    let ge_lbl = if installed_tag.is_some() { "Check" } else { "Install" };
    let ge_bw = calc_button_width(text, ge_lbl, scale, false, 84);
    fill_rounded_rect(surf, mx, ge_y, mw, ge_h, s(12), pal.card);
    stroke_rounded_rect(surf, (mx, ge_y, mw, ge_h), s(12), one, pal.card_border);
    let tile = s(36);
    let tile_x = mx + s(14);
    let tile_y = ge_y + (ge_h - tile) / 2;
    fill_rounded_rect(surf, tile_x, tile_y, tile, tile, s(9), pal.icon_tile);
    let gic = s(24);
    if let Some(pm) = icons.app_icon("steam", "steam", None, gic as u32) {
        surf.blit_icon(tile_x + (tile - gic) / 2, tile_y + (tile - gic) / 2, pm);
    } else {
        draw_procedural_app_icon(surf, tile_x + (tile - gic) / 2, tile_y + (tile - gic) / 2, gic, "gaming", "ge-proton");
    }
    let gbx = mx + mw - ge_bw - s(14);
    let gby = ge_y + (ge_h - bh) / 2;
    let gtx = tile_x + tile + s(12);
    let gmax = (gbx - s(12) - gtx).max(s(60));
    let (ba, _, bhh) = text.line_metrics(pt(9.5), scale, FontRole::UiBold);
    let gtop = ge_y + (ge_h - (bhh + s(2) + fh)) / 2;
    let gt_vis = elide_text(text, i18n::tr("Gaming compatibility"), pt(9.5), scale, FontRole::UiBold, gmax);
    surf.draw_text(text, gtx, gtop + ba, gtx + gmax, &gt_vis, pt(9.5), scale, FontRole::UiBold, pal.text);
    let ge_sub = match &installed_tag {
        Some(tag) => format!("{tag} installed \u{00b7} used by Steam and NFUA Games"),
        None => i18n::tr("GE-Proton is not installed \u{00b7} needed by many Steam games").to_string(),
    };
    let ge_sub_vis = elide_text(text, &ge_sub, pt(8.8), scale, FontRole::UiRegular, gmax);
    surf.draw_text(text, gtx, gtop + bhh + s(2) + fa, gtx + gmax, &ge_sub_vis, pt(8.8), scale, FontRole::UiRegular, pal.text_dim);
    draw_button(surf, text, pal, scale, gbx, gby, ge_bw, bh, ge_lbl, false, true, st.is_hovered(gbx, gby, ge_bw, bh), false);
    hits.push(HitRect { x: gbx, y: gby, w: ge_bw, h: bh, action: HitAction::UpdatesGeProton, cursor: CursorKind::Pointer });

    // Maintenance & preferences bar
    let div_y = (ge_y + ge_h + s(12)).max(bar_y_pinned - s(12) - one);
    surf.fill_rect(mx, div_y, mw, one, pal.line);
    let bar_y = div_y + one + s(12);
    let mut right = mx + mw;
    let cw = calc_button_width(text, "Clean cache\u{2026}", scale, false, 104);
    right -= cw;
    draw_button(surf, text, pal, scale, right, bar_y, cw, bh, "Clean cache\u{2026}", false, true, st.is_hovered(right, bar_y, cw, bh), false);
    hits.push(HitRect { x: right, y: bar_y, w: cw, h: bh, action: HitAction::UpdatesClean, cursor: CursorKind::Pointer });
    if !st.rollback_sets.is_empty() || !st.apt_history.is_empty() {
        let uw = calc_button_width(text, "Undo last update", scale, false, 124);
        right -= s(8) + uw;
        draw_button(surf, text, pal, scale, right, bar_y, uw, bh, "Undo last update", false, true, st.is_hovered(right, bar_y, uw, bh), false);
        hits.push(HitRect { x: right, y: bar_y, w: uw, h: bh, action: HitAction::UpdatesRollback, cursor: CursorKind::Pointer });
    }
    let cfg_lbl = "Configure\u{2026}";
    let cfg_w = link_width(text, cfg_lbl, scale);
    let auto_max = (right - s(16) - cfg_w - s(8) - mx).max(s(60));
    let auto_short = auto_updates_short(&st.auto_cfg);
    let auto_vis = elide_text(text, &strings::tr_dyn(&auto_short), pt(8.8), scale, FontRole::UiRegular, auto_max);
    let auto_w = text.measure_width(&auto_vis, pt(8.8), scale, FontRole::UiRegular);
    surf.draw_text(text, mx, bar_y + (bh + fa - fd) / 2, mx + auto_max, &auto_vis, pt(8.8), scale, FontRole::UiRegular, pal.text_dim);
    let cfg_x = mx + auto_w + s(8);
    let cfg_hov = st.is_hovered(cfg_x, bar_y, cfg_w, bh);
    draw_link(surf, text, pal, scale, cfg_x, bar_y, bh, cfg_lbl, cfg_hov);
    hits.push(HitRect { x: cfg_x, y: bar_y, w: cfg_w, h: bh, action: HitAction::UpdatesAuto, cursor: CursorKind::Pointer });
}

/// Selection line plus the grouped, scrollable list of upgrades in `[y, y + avail)`.
#[allow(clippy::too_many_arguments)]
fn render_update_list(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    mx: i32,
    mut y: i32,
    mw: i32,
    avail: i32,
    plan: &AptPlan,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let one = s(1).max(1);
    let bh = s(32);
    let (fa, fd, _) = text.line_metrics(pt(8.8), scale, FontRole::UiRegular);

    // Selection line: "Update selected (K)" appears only for a partial selection.
    let m = plan.upgrade.len();
    let k = (0..m).filter(|&i| st.updates_ticked.get(i).copied().unwrap_or(false)).count();
    let mut sel_right = mx + mw;
    if k > 0 && k < m {
        let lbl = format!("Update selected ({k})");
        let w = calc_button_width(text, &lbl, scale, true, 140);
        sel_right -= w;
        draw_button(surf, text, pal, scale, sel_right, y, w, bh, &lbl, false, true, st.is_hovered(sel_right, y, w, bh), true);
        hits.push(HitRect { x: sel_right, y, w, h: bh, action: HitAction::UpdatesSelected, cursor: CursorKind::Pointer });
    }
    let sel_txt = if k == m {
        format!("All {m} selected \u{00b7} untick any you want to skip for now")
    } else if k == 0 {
        i18n::tr("None selected \u{00b7} Install updates still installs everything").to_string()
    } else {
        format!("{k} of {m} selected")
    };
    let sel_vis = elide_text(text, &sel_txt, pt(8.8), scale, FontRole::UiRegular, (sel_right - mx - s(16)).max(s(60)));
    surf.draw_text(text, mx + s(2), y + (bh + fa - fd) / 2, sel_right - s(12), &sel_vis, pt(8.8), scale, FontRole::UiRegular, pal.text_dim);
    y += bh + s(8);

    // Grouped list card
    let card_h = (avail - bh - s(8)).max(s(80));
    let r = s(12);
    fill_rounded_rect(surf, mx, y, mw, card_h, r, pal.card);
    let body_top = y + s(4);
    let body_bot = y + card_h - s(4);
    let body_h = body_bot - body_top;
    let sb_w = s(SCROLLBAR_W_LPX);
    let row_w = mw - sb_w - s(6);
    let rows = update_rows(plan);
    let head_h = s(30);
    let item_h = s(40);
    let total_h: i32 = rows.iter().map(|r| if matches!(r, UpdateRow::Heading(..)) { head_h } else { item_h }).sum::<i32>() + s(4);
    st.updates_max_scroll_y = (total_h - body_h).max(0);
    st.updates_scroll_y = st.updates_scroll_y.clamp(0, st.updates_max_scroll_y);

    let (ha, hd, _) = text.line_metrics(pt(8.2), scale, FontRole::UiBold);
    let (na, nd, _) = text.line_metrics(pt(9.2), scale, FontRole::UiBold);
    let cb = s(16);
    let ic = s(16);
    let pill_h = s(20);
    let mut r_y = body_top - st.updates_scroll_y;
    for (ri, row) in rows.iter().enumerate() {
        let h = if matches!(row, UpdateRow::Heading(..)) { head_h } else { item_h };
        if r_y >= body_top && r_y + h <= body_bot {
            match *row {
                UpdateRow::Heading(is_nfua, n) => {
                    let (lbl, col) = if is_nfua { ("NFUA OS", pal.accent) } else { (i18n::tr("SYSTEM & APPS"), pal.text_dim) };
                    let base = r_y + (h + ha - hd) / 2 + s(2);
                    surf.draw_text(text, mx + s(16), base, mx + row_w - s(80), lbl, pt(8.2), scale, FontRole::UiBold, col);
                    let cnt = plural(n, "update", "updates");
                    let cw = text.measure_width(&cnt, pt(8.2), scale, FontRole::UiRegular);
                    surf.draw_text(text, mx + row_w - s(12) - cw, base, mx + row_w, &cnt, pt(8.2), scale, FontRole::UiRegular, pal.text_dim);
                }
                UpdateRow::Item(idx) => {
                    let u = &plan.upgrade[idx];
                    let ticked = st.updates_ticked.get(idx).copied().unwrap_or(false);
                    let hov = st.is_hovered(mx + s(4), r_y, row_w - s(4), h);
                    if hov {
                        fill_rounded_rect(surf, mx + s(6), r_y + s(2), row_w - s(8), h - s(4), s(8), pal.card_hover);
                    }
                    if matches!(rows.get(ri + 1), Some(UpdateRow::Item(_))) {
                        surf.fill_rect(mx + s(48), r_y + h - one, row_w - s(60), one, pal.line);
                    }
                    draw_checkbox(surf, mx + s(16), r_y + (h - cb) / 2, cb, ticked, (pal.field, pal.card_border_hover, pal.accent));
                    let ix = mx + s(16) + cb + s(12);
                    let iy = r_y + (h - ic) / 2;
                    if u.security {
                        draw_shield_icon(surf, ix, iy, ic, pal.alpha_fg);
                    } else {
                        draw_cube_icon(surf, ix, iy, ic, if is_nfua_package(u) { pal.accent } else { pal.text_dim });
                    }
                    // Right side: optional Security badge, then the version badge.
                    let right = mx + row_w - s(12);
                    let py = r_y + (h - pill_h) / 2;
                    let mut bx = draw_version_badge(surf, text, pal, scale, right, py, pill_h, u, (row_w * 45 / 100).max(s(90)));
                    if u.security {
                        let sw = text.measure_width(i18n::tr("Security"), pt(7.8), scale, FontRole::UiBold) + s(14);
                        bx -= s(6) + sw;
                        draw_badge_pill(surf, text, scale, bx, py, pill_h, "Security", pal.alpha_bg, Some(pal.alpha_border), pal.alpha_fg);
                    }
                    let nx = ix + ic + s(10);
                    let nmax = (bx - s(12) - nx).max(s(40));
                    let nvis = elide_text(text, &u.name, pt(9.2), scale, FontRole::UiBold, nmax);
                    surf.draw_text(text, nx, r_y + (h + na - nd) / 2, nx + nmax, &nvis, pt(9.2), scale, FontRole::UiBold, pal.text);
                    hits.push(HitRect { x: mx + s(4), y: r_y, w: row_w - s(4), h, action: HitAction::UpdatesTogglePkg(idx), cursor: CursorKind::Pointer });
                }
            }
        }
        r_y += h;
    }
    let (sb_hov, sb_drag) = st.scrollbar_visual_state(ScrollTarget::Updates);
    if let Some(geom) = draw_scrollbar(
        surf,
        pal,
        scale,
        mx + mw - sb_w - s(2),
        body_top + s(2),
        body_h - s(4),
        st.updates_scroll_y,
        st.updates_max_scroll_y,
        ScrollTarget::Updates,
        sb_hov,
        sb_drag,
    ) {
        st.scrollbars.push(geom);
    }
    stroke_rounded_rect(surf, (mx, y, mw, card_h), r, one, pal.card_border);
}

#[allow(clippy::too_many_arguments)]
fn render_extras_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    _icons: &mut AppIcons,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let mx = rx + s(20);
    let mw = rw - s(40);
    let mut y = ry + s(14);

    let (ta, td, th) = text.line_metrics(pt(14.5), scale, FontRole::UiBold);
    let (sa, _sd, sh) = text.line_metrics(pt(9.2), scale, FontRole::UiRegular);
    let (fa, fd, fh) = text.line_metrics(pt(8.6), scale, FontRole::UiRegular);
    let (ha, hd, hh) = text.line_metrics(pt(10.0), scale, FontRole::UiBold);

    // Header row with title + sleek segmented Cards | List pill switcher on right
    let hdr_h = th.max(s(28));
    surf.draw_text(
        text,
        mx,
        y + (hdr_h + ta - td) / 2,
        mx + mw - s(160),
        i18n::tr("NFUA Extras"),
        pt(14.5),
        scale,
        FontRole::UiBold,
        pal.text,
    );

    let seg_h = s(28);
    let seg_y = y + (hdr_h - seg_h) / 2;
    let seg_pad = s(2);
    let ic_sm = s(12);
    let ex_cards_lbl = i18n::tr("Cards");
    let ex_list_lbl = i18n::tr("List");
    let w_cards = (text.measure_width(ex_cards_lbl, pt(8.5), scale, FontRole::UiBold) + ic_sm + s(24)).max(s(72));
    let w_list = (text.measure_width(ex_list_lbl, pt(8.5), scale, FontRole::UiBold) + ic_sm + s(24)).max(s(64));
    let seg_w = w_cards + w_list + seg_pad * 2;
    let seg_x = mx + mw - seg_w;
    fill_rounded_rect(surf, seg_x, seg_y, seg_w, seg_h, s(7), pal.field);
    stroke_rounded_rect(surf, (seg_x, seg_y, seg_w, seg_h), s(7), s(1).max(1), pal.card_border);

    let (va, vd, _) = text.line_metrics(pt(8.5), scale, FontRole::UiBold);
    let draw_ex_seg = |surf: &mut ShmSurface, text: &mut TextEngine, sx: i32, sw: i32, lbl: &str, is_cards: bool, act: bool, hov: bool| {
        let sy = seg_y + seg_pad;
        let sh_in = seg_h - seg_pad * 2;
        if act {
            fill_rounded_rect(surf, sx, sy, sw, sh_in, s(5), pal.accent);
        } else if hov {
            fill_rounded_rect(surf, sx, sy, sw, sh_in, s(5), pal.nav_hover);
        }
        let fg = if act { theme::contrast_ink(pal.accent) } else if hov { pal.text } else { pal.text_dim };
        let role = if act { FontRole::UiBold } else { FontRole::UiRegular };
        let lw = text.measure_width(lbl, pt(8.5), scale, role);
        let total = ic_sm + s(5) + lw;
        let ix = sx + (sw - total) / 2;
        let iy = sy + (sh_in - ic_sm) / 2;
        if is_cards {
            draw_grid_icon(surf, ix, iy, ic_sm, fg);
        } else {
            draw_list_icon(surf, ix, iy, ic_sm, fg);
        }
        surf.draw_text(text, ix + ic_sm + s(5), sy + (sh_in + va - vd) / 2, sx + sw - s(4), lbl, pt(8.5), scale, role, fg);
    };
    let cx_seg = seg_x + seg_pad;
    let lx_seg = cx_seg + w_cards;
    draw_ex_seg(surf, text, cx_seg, w_cards, ex_cards_lbl, true, st.extras_view_mode == ViewMode::Cards, st.is_hovered(cx_seg, seg_y, w_cards, seg_h));
    hits.push(HitRect { x: cx_seg, y: seg_y, w: w_cards, h: seg_h, action: HitAction::ExtrasViewMode(ViewMode::Cards), cursor: CursorKind::Pointer });
    draw_ex_seg(surf, text, lx_seg, w_list, ex_list_lbl, false, st.extras_view_mode == ViewMode::Table, st.is_hovered(lx_seg, seg_y, w_list, seg_h));
    hits.push(HitRect { x: lx_seg, y: seg_y, w: w_list, h: seg_h, action: HitAction::ExtrasViewMode(ViewMode::Table), cursor: CursorKind::Pointer });

    y += hdr_h + s(4);
    surf.draw_text(
        text,
        mx,
        y + sa,
        mx + mw,
        i18n::tr("Optional parts of NFUA OS and ready-made bundles. Tick several to install them together."),
        pt(9.2),
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    y += sh + s(12);

    // Split body: Left scrollable list (52%) + Right elevated details card (48%)
    let vp_y = y;
    let vp_h = (ry + rh - vp_y - s(16)).max(s(120));
    let vp_bot = vp_y + vp_h;
    let left_w = (mw * 52 / 100).max(s(260));
    let sb_w = s(SCROLLBAR_W_LPX);
    let card_w = left_w - sb_w - s(8);
    let right_x = mx + left_w + s(12);
    let right_w = mw - left_w - s(12);

    let mut cy = 0i32;
    let mut drew_bundles_hdr = false;
    let mut drew_comps_hdr = false;

    for (idx, ex) in st.catalog.extras.iter().enumerate() {
        if ex.is_bundle && !drew_bundles_hdr {
            drew_bundles_hdr = true;
            let dy = vp_y + cy - st.extras_scroll_y;
            if dy >= vp_y && dy + hh <= vp_bot {
                surf.draw_text(text, mx + s(2), dy + ha, mx + card_w, i18n::tr("Bundles"), pt(10.0), scale, FontRole::UiBold, pal.text);
            }
            cy += hh + s(8);
        }
        if !ex.is_bundle && !drew_comps_hdr {
            drew_comps_hdr = true;
            cy += s(6);
            let dy = vp_y + cy - st.extras_scroll_y;
            if dy >= vp_y && dy + hh <= vp_bot {
                surf.draw_text(text, mx + s(2), dy + ha, mx + card_w, i18n::tr("Components"), pt(10.0), scale, FontRole::UiBold, pal.text);
            }
            cy += hh + s(8);
        }

        let is_compact = st.extras_view_mode == ViewMode::Table;
        let desc_lines = if is_compact {
            Vec::new()
        } else {
            wrap_lines_elided(text, &ex.about, pt(8.5), scale, FontRole::UiRegular, card_w - s(86), 2)
        };
        let ch = if is_compact { s(40) } else { s(80) };
        let dy = vp_y + cy - st.extras_scroll_y;
        let sel = st.selected_extra == idx;
        if dy + ch > vp_y && dy < vp_bot {
            let vis_y0 = dy.max(vp_y);
            let vis_y1 = (dy + ch).min(vp_bot);
            let hov = vis_y1 > vis_y0 && st.is_hovered(mx, vis_y0, card_w, vis_y1 - vis_y0);
            let bg = if sel {
                pal.selected
            } else if hov {
                pal.card_hover
            } else {
                pal.card
            };
            let bdr = if sel {
                pal.accent
            } else if hov {
                pal.card_border_hover
            } else {
                pal.card_border
            };
            fill_rounded_rect_clipped(surf, mx, dy, card_w, ch, s(9), bg, vp_y, vp_bot);
            stroke_rounded_rect_clipped(surf, mx, dy, card_w, ch, s(9), s(1).max(1), bdr, vp_y, vp_bot);

            let cb_sz = s(16);
            let cb_y = if is_compact { dy + (ch - cb_sz) / 2 } else { dy + s(13) };
            if cb_y >= vp_y && cb_y + cb_sz <= vp_bot {
                draw_checkbox(surf, mx + s(12), cb_y, cb_sz, ex.checked, (pal.field, pal.card_border_hover, pal.accent));
                hits.push(HitRect {
                    x: mx + s(6),
                    y: (cb_y - s(6)).max(vp_y),
                    w: cb_sz + s(12),
                    h: (cb_sz + s(12)).min(vp_bot - (cb_y - s(6)).max(vp_y)).max(0),
                    action: HitAction::ExtrasToggle(idx),
                    cursor: CursorKind::Pointer,
                });

                let ic_x = mx + s(36);
                let ic_sz = if is_compact { s(20) } else { s(26) };
                let ic_y = if is_compact { dy + (ch - ic_sz) / 2 } else { dy + s(10) };
                if ic_y >= vp_y && ic_y + ic_sz <= vp_bot {
                    let vis_acc = theme::ensure_visible_on_bg(pal.accent, pal.card, 3.5);
                    if ex.is_bundle {
                        draw_sidebar_icon(surf, ic_x, ic_y, ic_sz, SidebarIconKind::Extras, vis_acc, vis_acc, true);
                    } else {
                        draw_cube_icon(surf, ic_x, ic_y, ic_sz, vis_acc);
                    }
                }

                // Colored state badge pill on right
                let (st_bg, st_bdr, st_fg) = if ex.state.eq_ignore_ascii_case("installed") {
                    (pal.installed_bg, Some(pal.installed_border), pal.installed_fg)
                } else if ex.state.to_ascii_lowercase().contains("part") {
                    (pal.alpha_bg, Some(pal.alpha_border), pal.alpha_fg)
                } else {
                    let (nb, nf) = source_badge_colors(pal, "Archive");
                    (nb, None, nf)
                };
                let pill_h = s(18);
                let state_tr = strings::tr_dyn(&ex.state);
                let sw = text.measure_width(&state_tr, pt(7.8), scale, FontRole::UiBold) + s(14);
                let sx = mx + card_w - sw - s(10);
                let sy = if is_compact { dy + (ch - pill_h) / 2 } else { dy + s(12) };
                let _ = draw_badge_pill(surf, text, scale, sx, sy, pill_h, &ex.state, st_bg, st_bdr, st_fg);

                let tx = ic_x + ic_sz + s(10);
                let title_vis = elide_text(text, &ex.name, pt(9.8), scale, FontRole::UiBold, (sx - tx - s(8)).max(s(40)));
                let title_y = if is_compact {
                    dy + (ch + ha - hd) / 2
                } else {
                    dy + s(11) + ha
                };
                surf.draw_text(text, tx, title_y, sx - s(6), &title_vis, pt(9.8), scale, FontRole::UiBold, pal.text);

                if !is_compact {
                    let mut ly = dy + s(14) + hh + s(4);
                    for dl in &desc_lines {
                        if ly >= vp_y && ly + fh <= vp_bot && ly + fh <= dy + ch - s(6) {
                            surf.draw_text(text, tx, ly + fa, mx + card_w - s(12), dl, pt(8.5), scale, FontRole::UiRegular, pal.text_dim);
                        }
                        ly += fh + s(2);
                    }
                }
            }
            if vis_y1 > vis_y0 {
                hits.push(HitRect {
                    x: mx + s(32),
                    y: vis_y0,
                    w: card_w - s(32),
                    h: vis_y1 - vis_y0,
                    action: HitAction::ExtrasSelect(idx),
                    cursor: CursorKind::Pointer,
                });
            }
        }
        cy += ch + s(8);
    }
    let max_ex_scroll = (cy - vp_h).max(0);
    st.extras_max_scroll_y = max_ex_scroll;
    st.extras_scroll_y = st.extras_scroll_y.clamp(0, max_ex_scroll);
    let (sb_hov, sb_drag) = st.scrollbar_visual_state(ScrollTarget::Extras);
    if let Some(geom) = draw_scrollbar(
        surf,
        pal,
        scale,
        mx + left_w - sb_w,
        vp_y,
        vp_h,
        st.extras_scroll_y,
        max_ex_scroll,
        ScrollTarget::Extras,
        sb_hov,
        sb_drag,
    ) {
        st.scrollbars.push(geom);
    }

    // Right elevated details card for selected Extra
    fill_rounded_rect(surf, right_x, vp_y, right_w, vp_h, s(10), pal.card);
    stroke_rounded_rect(surf, (right_x, vp_y, right_w, vp_h), s(10), s(1).max(1), pal.card_border);

    if let Some(ex) = st.catalog.extras.get(st.selected_extra) {
        let pad = s(16);
        let rx_in = right_x + pad;
        let rw_in = (right_w - pad * 2).max(s(80));
        let mut dy = vp_y + pad;

        let (na, _, nh) = text.line_metrics(pt(12.0), scale, FontRole::UiBold);
        surf.draw_text(text, rx_in, dy + na, rx_in + rw_in, &ex.name, pt(12.0), scale, FontRole::UiBold, pal.text);
        dy += nh + s(6);

        let (st_bg, st_bdr, st_fg) = if ex.state.eq_ignore_ascii_case("installed") {
            (pal.installed_bg, Some(pal.installed_border), pal.installed_fg)
        } else {
            let (nb, nf) = source_badge_colors(pal, "Archive");
            (nb, None, nf)
        };
        let _ = draw_badge_pill(surf, text, scale, rx_in, dy, s(19), &ex.state, st_bg, st_bdr, st_fg);
        dy += s(27);

        surf.fill_rect(rx_in, dy, rw_in, s(1).max(1), pal.line);
        dy += s(10);

        let footer_h = s(54);
        let foot_y = vp_y + vp_h - footer_h;
        let body_bot = foot_y - s(8);

        for wl in wrap_lines(text, &ex.about, pt(9.2), scale, FontRole::UiRegular, rw_in, 4) {
            if dy + sh > body_bot { break; }
            surf.draw_text(text, rx_in, dy + sa, rx_in + rw_in, &wl, pt(9.2), scale, FontRole::UiRegular, pal.text);
            dy += sh + s(3);
        }
        dy += s(8);
        for pl in &ex.plan_lines {
            for wl in wrap_lines(text, pl, pt(8.6), scale, FontRole::UiRegular, rw_in, 3) {
                if dy + fh > body_bot { break; }
                surf.draw_text(text, rx_in, dy + fa, rx_in + rw_in, &wl, pt(8.6), scale, FontRole::UiRegular, pal.text_dim);
                dy += fh + s(3);
            }
        }
        dy += s(8);
        for (gi, g) in ex.guide.iter().enumerate() {
            let line = format!("{}. {g}", gi + 1);
            for wl in wrap_lines(text, &line, pt(9.0), scale, FontRole::UiRegular, rw_in, 4) {
                if dy + sh > body_bot { break; }
                surf.draw_text(text, rx_in, dy + sa, rx_in + rw_in, &wl, pt(9.0), scale, FontRole::UiRegular, pal.text);
                dy += sh + s(3);
            }
        }

        // Pinned footer bar
        surf.fill_rect(rx_in, foot_y, rw_in, s(1).max(1), pal.line);
        let bh = s(32);
        let by = foot_y + (footer_h - bh) / 2;
        let ticked_n = st.catalog.extras.iter().filter(|e| e.checked).count();
        let inst_lbl = if ticked_n > 0 {
            format!("Install ({ticked_n})")
        } else {
            "Install".to_string()
        };
        let bw_rm = calc_button_width(text, "Remove", scale, false, 88);
        let bw_inst = calc_button_width(text, &inst_lbl, scale, false, 100);
        let can_inst = ex.can_install || ticked_n > 0;
        let rm_x = rx_in + rw_in - bw_rm;
        let inst_x = rm_x - s(8) - bw_inst;
        draw_button(surf, text, pal, scale, inst_x, by, bw_inst, bh, &inst_lbl, can_inst, can_inst, can_inst && st.is_hovered(inst_x, by, bw_inst, bh), false);
        if can_inst {
            hits.push(HitRect { x: inst_x, y: by, w: bw_inst, h: bh, action: HitAction::ExtrasInstall, cursor: CursorKind::Pointer });
        }
        draw_pill_button(
            surf,
            text,
            pal,
            scale,
            rm_x,
            by,
            bw_rm,
            bh,
            "Remove",
            PillKind::Danger,
            ex.can_remove,
            ex.can_remove && st.is_hovered(rm_x, by, bw_rm, bh),
            false,
            false,
        );
        if ex.can_remove {
            hits.push(HitRect { x: rm_x, y: by, w: bw_rm, h: bh, action: HitAction::ExtrasRemove, cursor: CursorKind::Pointer });
        }
    }
    let _ = fd;
}

#[allow(clippy::too_many_arguments)]
fn render_sources_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    _icons: &mut AppIcons,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let mx = rx + s(20);
    let mw = rw - s(40);
    let mut y = ry + s(14);

    let (ta, _, th) = text.line_metrics(pt(14.5), scale, FontRole::UiBold);
    let (sa, _sd, sh) = text.line_metrics(pt(9.2), scale, FontRole::UiRegular);
    let (fa, fd, fh) = text.line_metrics(pt(8.6), scale, FontRole::UiRegular);
    let (ha, hd, hh) = text.line_metrics(pt(11.0), scale, FontRole::UiBold);
    let (tha, thd, _) = text.line_metrics(pt(8.2), scale, FontRole::UiBold);

    surf.draw_text(text, mx, y + ta, mx + mw, i18n::tr("Sources & History"), pt(14.5), scale, FontRole::UiBold, pal.text);
    y += th + s(4);
    surf.draw_text(
        text,
        mx,
        y + sa,
        mx + mw,
        i18n::tr("Manage additional package sources (Flatpak and AppImages) and review recent changes."),
        pt(9.2),
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    y += sh + s(12);

    let vp_y = y;
    let vp_h = (ry + rh - vp_y - s(14)).max(s(120));
    let vp_bot = vp_y + vp_h;
    let sb_w = s(SCROLLBAR_W_LPX);
    let card_w = mw - sb_w - s(8);
    let bh = s(30);
    let mut cy = 0i32;

    // Card 1: Flatpak
    let fp_msg = if !st.catalog.flatpak_on {
        i18n::tr("Flatpak is off. Turning it on installs the flatpak package from the distribution. Flathub can then be added for your account.")
    } else if !st.catalog.flathub_on {
        i18n::tr("Flatpak is enabled. Add the Flathub repository to browse and install Flathub apps for your account.")
    } else {
        i18n::tr("Flatpak and Flathub are enabled. Sandboxed apps installed here appear in your launcher automatically.")
    };
    let fp_lines = wrap_lines(text, fp_msg, pt(9.0), scale, FontRole::UiRegular, card_w - s(32), 4);
    let fp_h = s(64) + (fp_lines.len() as i32) * (sh + s(2)) + bh + s(22);
    let dy1 = vp_y + cy - st.sources_scroll_y;
    if dy1 + fp_h > vp_y && dy1 < vp_bot {
        fill_rounded_rect_clipped(surf, mx, dy1, card_w, fp_h, s(10), pal.card, vp_y, vp_bot);
        stroke_rounded_rect_clipped(surf, mx, dy1, card_w, fp_h, s(10), s(1).max(1), pal.card_border, vp_y, vp_bot);
        let tile_sz = s(34);
        let tile_x = mx + s(16);
        let tile_y = dy1 + s(14);
        fill_rounded_rect_clipped(surf, tile_x, tile_y, tile_sz, tile_sz, s(8), pal.icon_tile, vp_y, vp_bot);
        if tile_y >= vp_y && tile_y + tile_sz <= vp_bot {
            let ic = s(20);
            let vis_acc = theme::ensure_visible_on_bg(pal.accent, pal.icon_tile, 3.5);
            draw_sidebar_icon(
                surf,
                tile_x + (tile_sz - ic) / 2,
                tile_y + (tile_sz - ic) / 2,
                ic,
                SidebarIconKind::Extras,
                vis_acc,
                vis_acc,
                true,
            );
            let htx = tile_x + tile_sz + s(12);
            surf.draw_text(text, htx, tile_y + (tile_sz + ha - hd) / 2 - s(6), mx + card_w - s(120), "Flatpak", pt(11.0), scale, FontRole::UiBold, pal.text);
            surf.draw_text(text, htx, tile_y + tile_sz - s(2), mx + card_w - s(16), i18n::tr("Sandboxed user apps. Nothing updates automatically."), pt(8.4), scale, FontRole::UiRegular, pal.text_dim);

            let (st_lbl, st_bg, st_bdr, st_fg) = if st.catalog.flatpak_on && st.catalog.flathub_on {
                ("Enabled", pal.installed_bg, Some(pal.installed_border), pal.installed_fg)
            } else if st.catalog.flatpak_on {
                ("Flathub off", pal.alpha_bg, Some(pal.alpha_border), pal.alpha_fg)
            } else {
                let (nb, nf) = source_badge_colors(pal, "Archive");
                ("Off", nb, None, nf)
            };
            let sw = text.measure_width(i18n::tr(st_lbl), pt(7.8), scale, FontRole::UiBold) + s(14);
            let _ = draw_badge_pill(surf, text, scale, mx + card_w - sw - s(16), tile_y + s(4), s(19), st_lbl, st_bg, st_bdr, st_fg);
        }
        let mut iy = tile_y + tile_sz + s(14);
        for wl in &fp_lines {
            if iy >= vp_y && iy + sh <= vp_bot {
                surf.draw_text(text, mx + s(16), iy + sa, mx + card_w - s(16), wl, pt(9.0), scale, FontRole::UiRegular, pal.text);
            }
            iy += sh + s(2);
        }
        iy += s(10);
        if iy >= vp_y && iy + bh <= vp_bot {
            if !st.catalog.flatpak_on {
                let bw = calc_button_width(text, "Turn on Flatpak...", scale, true, 156);
                let bx = mx + s(16);
                draw_button(surf, text, pal, scale, bx, iy, bw, bh, "Turn on Flatpak...", true, true, st.is_hovered(bx, iy, bw, bh), true);
                hits.push(HitRect { x: bx, y: iy, w: bw, h: bh, action: HitAction::SourcesTurnOnFlatpak, cursor: CursorKind::Pointer });
            } else if !st.catalog.flathub_on {
                let bw = calc_button_width(text, "Add Flathub...", scale, false, 132);
                let bx = mx + s(16);
                draw_button(surf, text, pal, scale, bx, iy, bw, bh, "Add Flathub...", true, true, st.is_hovered(bx, iy, bw, bh), false);
                hits.push(HitRect { x: bx, y: iy, w: bw, h: bh, action: HitAction::SourcesAddFlathub, cursor: CursorKind::Pointer });
            } else {
                let cnt = st.catalog.flatpak_apps.len();
                surf.draw_text(
                    text,
                    mx + s(16),
                    iy + (bh + fa - fd) / 2,
                    mx + card_w - s(16),
                    &format!("{cnt} Flatpak app{} currently installed.", if cnt == 1 { "" } else { "s" }),
                    pt(8.8),
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
        }
    }
    cy += fp_h + s(12);

    // Card 2: AppImages (shows all installed AppImages without truncation)
    let r_h_ai = s(30);
    let th_hdr_ai = s(28);
    let ai_rows_count = st.appimages.len().max(1) as i32;
    let tbl_h = (th_hdr_ai + s(4) + ai_rows_count * r_h_ai + s(4)).max(s(96));
    let ai_h = s(14) + s(34) + s(12) + tbl_h + s(12) + bh + s(14);
    let dy2 = vp_y + cy - st.sources_scroll_y;
    if dy2 + ai_h > vp_y && dy2 < vp_bot {
        fill_rounded_rect_clipped(surf, mx, dy2, card_w, ai_h, s(10), pal.card, vp_y, vp_bot);
        stroke_rounded_rect_clipped(surf, mx, dy2, card_w, ai_h, s(10), s(1).max(1), pal.card_border, vp_y, vp_bot);
        let tile_sz = s(34);
        let tile_x = mx + s(16);
        let tile_y = dy2 + s(14);
        fill_rounded_rect_clipped(surf, tile_x, tile_y, tile_sz, tile_sz, s(8), pal.icon_tile, vp_y, vp_bot);
        if tile_y >= vp_y && tile_y + tile_sz <= vp_bot {
            let ic = s(20);
            draw_cube_icon(surf, tile_x + (tile_sz - ic) / 2, tile_y + (tile_sz - ic) / 2, ic, pal.accent);
            let htx = tile_x + tile_sz + s(12);
            surf.draw_text(text, htx, tile_y + (tile_sz + ha - hd) / 2 - s(6), mx + card_w - s(120), "AppImages", pt(11.0), scale, FontRole::UiBold, pal.text);
            let ai_sub = elide_text(
                text,
                &format!("Stored in {} with menu entries (unsandboxed).", display_path(&dpkg::appimages_folder())),
                pt(8.4),
                scale,
                FontRole::UiRegular,
                (card_w - s(90)).max(s(120)),
            );
            surf.draw_text(text, htx, tile_y + tile_sz - s(2), mx + card_w - s(16), &ai_sub, pt(8.4), scale, FontRole::UiRegular, pal.text_dim);
        }
        let mut iy = tile_y + tile_sz + s(12);
        let tbl_x = mx + s(16);
        let tbl_w = card_w - s(32);
        let th_hdr = th_hdr_ai;
        if iy + th_hdr <= vp_bot && iy + tbl_h > vp_y {
            fill_rounded_rect_clipped(surf, tbl_x, iy, tbl_w, tbl_h, s(8), pal.field, vp_y, vp_bot);
            stroke_rounded_rect_clipped(surf, tbl_x, iy, tbl_w, tbl_h, s(8), s(1).max(1), pal.line, vp_y, vp_bot);
            if iy >= vp_y && iy + th_hdr <= vp_bot {
                fill_rounded_rect_clipped(surf, tbl_x + s(1), iy + s(1), tbl_w - s(2), th_hdr + s(8), s(7), pal.header_bg, iy + s(1), iy + th_hdr);
                surf.fill_rect(tbl_x + s(1), iy + th_hdr, tbl_w - s(2), s(1).max(1), pal.line);
                let hb = iy + (th_hdr + tha - thd) / 2;
                let hdr_name = i18n::tr("Name").to_uppercase();
                let hdr_ver = i18n::tr("Version").to_uppercase();
                let hdr_file = i18n::tr("File").to_uppercase();
                surf.draw_text(text, tbl_x + s(12), hb, tbl_x + s(170), &hdr_name, pt(8.2), scale, FontRole::UiBold, pal.text_dim);
                surf.draw_text(text, tbl_x + s(176), hb, tbl_x + s(264), &hdr_ver, pt(8.2), scale, FontRole::UiBold, pal.text_dim);
                surf.draw_text(text, tbl_x + s(270), hb, tbl_x + tbl_w - s(12), &hdr_file, pt(8.2), scale, FontRole::UiBold, pal.text_dim);
            }
            let mut r_y = iy + th_hdr + s(2);
            let r_h = r_h_ai;
            let ic_sm = s(16);
            if st.appimages.is_empty() {
                if r_y >= vp_y && r_y + fh <= vp_bot {
                    surf.draw_text(
                        text,
                        tbl_x + s(12),
                        r_y + s(14) + fa,
                        tbl_x + tbl_w - s(12),
                        i18n::tr("No AppImages installed yet. Drag and drop an .AppImage onto this window to install."),
                        pt(8.6),
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                }
            } else {
                for (ai_idx, a) in st.appimages.iter().enumerate() {
                    if r_y >= vp_y && r_y + r_h <= vp_bot && r_y + r_h <= iy + tbl_h - s(2) {
                        let is_sel = st.selected_appimage == Some(ai_idx);
                        let hov = st.is_hovered(tbl_x + s(2), r_y, tbl_w - s(4), r_h);
                        if is_sel {
                            surf.fill_rect(tbl_x + s(2), r_y, tbl_w - s(4), r_h, pal.selected);
                        } else if hov {
                            surf.fill_rect(tbl_x + s(2), r_y, tbl_w - s(4), r_h, pal.card_hover);
                        }
                        draw_cube_icon(surf, tbl_x + s(10), r_y + (r_h - ic_sm) / 2, ic_sm, pal.accent);
                        let rb = r_y + (r_h + fa - fd) / 2;
                        let nvis = elide_text(text, &a.name, pt(8.8), scale, FontRole::UiBold, s(134));
                        surf.draw_text(text, tbl_x + s(32), rb, tbl_x + s(170), &nvis, pt(8.8), scale, FontRole::UiBold, pal.text);
                        surf.draw_text(text, tbl_x + s(176), rb, tbl_x + s(264), &a.version, pt(8.6), scale, FontRole::UiRegular, pal.text_dim);
                        let fvis = elide_text(text, &display_path(Path::new(&a.file)), pt(8.6), scale, FontRole::UiRegular, (tbl_w - s(282)).max(s(40)));
                        surf.draw_text(text, tbl_x + s(270), rb, tbl_x + tbl_w - s(10), &fvis, pt(8.6), scale, FontRole::UiRegular, pal.text_dim);
                        hits.push(HitRect {
                            x: tbl_x + s(2),
                            y: r_y,
                            w: tbl_w - s(4),
                            h: r_h,
                            action: HitAction::SourcesSelectAppImage(ai_idx),
                            cursor: CursorKind::Pointer,
                        });
                    }
                    r_y += r_h;
                }
            }
        }
        iy += tbl_h + s(12);
        if iy >= vp_y && iy + bh <= vp_bot {
            let bw_add = calc_button_width(text, "Add an AppImage...", scale, false, 148);
            let bw_rm = calc_button_width(text, "Remove", scale, false, 88);
            let bx_add = mx + s(16);
            draw_button(surf, text, pal, scale, bx_add, iy, bw_add, bh, "Add an AppImage...", false, true, st.is_hovered(bx_add, iy, bw_add, bh), false);
            hits.push(HitRect { x: bx_add, y: iy, w: bw_add, h: bh, action: HitAction::SourcesAddAppImage, cursor: CursorKind::Pointer });
            let has_ai_sel = st
                .selected_appimage
                .is_some_and(|i| i < st.appimages.len());
            let rm_x = mx + card_w - s(16) - bw_rm;
            draw_pill_button(
                surf,
                text,
                pal,
                scale,
                rm_x,
                iy,
                bw_rm,
                bh,
                "Remove",
                PillKind::Danger,
                has_ai_sel,
                has_ai_sel && st.is_hovered(rm_x, iy, bw_rm, bh),
                false,
                false,
            );
            if has_ai_sel {
                hits.push(HitRect { x: rm_x, y: iy, w: bw_rm, h: bh, action: HitAction::SourcesRemoveAppImage, cursor: CursorKind::Pointer });
            }
        }
    }
    cy += ai_h + s(12);

    // Card 3: History
    let hi_h = s(248);
    let dy3 = vp_y + cy - st.sources_scroll_y;
    if dy3 + hi_h > vp_y && dy3 < vp_bot {
        fill_rounded_rect_clipped(surf, mx, dy3, card_w, hi_h, s(10), pal.card, vp_y, vp_bot);
        stroke_rounded_rect_clipped(surf, mx, dy3, card_w, hi_h, s(10), s(1).max(1), pal.card_border, vp_y, vp_bot);
        let tile_sz = s(34);
        let tile_x = mx + s(16);
        let tile_y = dy3 + s(14);
        fill_rounded_rect_clipped(surf, tile_x, tile_y, tile_sz, tile_sz, s(8), pal.icon_tile, vp_y, vp_bot);
        if tile_y >= vp_y && tile_y + tile_sz <= vp_bot {
            let ic = s(20);
            let vis_acc = theme::ensure_visible_on_bg(pal.accent, pal.icon_tile, 3.5);
            draw_sidebar_icon(
                surf,
                tile_x + (tile_sz - ic) / 2,
                tile_y + (tile_sz - ic) / 2,
                ic,
                SidebarIconKind::SourcesHistory,
                vis_acc,
                vis_acc,
                true,
            );
            let htx = tile_x + tile_sz + s(12);
            surf.draw_text(text, htx, tile_y + (tile_sz + ha - hd) / 2 - s(6), mx + card_w - s(20), i18n::tr("History"), pt(11.0), scale, FontRole::UiBold, pal.text);
            surf.draw_text(text, htx, tile_y + tile_sz - s(2), mx + card_w - s(16), i18n::tr("Recent install, update, and removal activity on this PC."), pt(8.4), scale, FontRole::UiRegular, pal.text_dim);
        }
        let iy = tile_y + tile_sz + s(12);
        let tbl_h = (dy3 + hi_h - iy - s(14)).max(s(64));
        let tbl_x = mx + s(16);
        let tbl_w = card_w - s(32);
        let th_hdr = s(28);
        if iy + th_hdr <= vp_bot && iy + tbl_h > vp_y {
            fill_rounded_rect_clipped(surf, tbl_x, iy, tbl_w, tbl_h, s(8), pal.field, vp_y, vp_bot);
            stroke_rounded_rect_clipped(surf, tbl_x, iy, tbl_w, tbl_h, s(8), s(1).max(1), pal.line, vp_y, vp_bot);
            if iy >= vp_y && iy + th_hdr <= vp_bot {
                fill_rounded_rect_clipped(surf, tbl_x + s(1), iy + s(1), tbl_w - s(2), th_hdr + s(8), s(7), pal.header_bg, iy + s(1), iy + th_hdr);
                surf.fill_rect(tbl_x + s(1), iy + th_hdr, tbl_w - s(2), s(1).max(1), pal.line);
                let hb = iy + (th_hdr + tha - thd) / 2;
                let hdr_date = i18n::tr("Date").to_uppercase();
                let hdr_act = i18n::tr("Action").to_uppercase();
                let hdr_status = i18n::tr("Status").to_uppercase();
                let hdr_pkgs = i18n::tr(" packages").trim().to_uppercase();
                surf.draw_text(text, tbl_x + s(12), hb, tbl_x + s(150), &hdr_date, pt(8.2), scale, FontRole::UiBold, pal.text_dim);
                surf.draw_text(text, tbl_x + s(156), hb, tbl_x + s(258), &hdr_act, pt(8.2), scale, FontRole::UiBold, pal.text_dim);
                surf.draw_text(text, tbl_x + s(264), hb, tbl_x + s(352), &hdr_status, pt(8.2), scale, FontRole::UiBold, pal.text_dim);
                surf.draw_text(text, tbl_x + s(358), hb, tbl_x + tbl_w - s(12), &hdr_pkgs, pt(8.2), scale, FontRole::UiBold, pal.text_dim);
            }
            let mut r_y = iy + th_hdr + s(2);
            let r_h = s(28);
            let pill_h = s(18);
            for h_ent in st.history.iter().rev().take(6) {
                if r_y + r_h > iy + tbl_h - s(2) || r_y + r_h > vp_bot {
                    break;
                }
                if r_y >= vp_y {
                    let dt = dpkg::format_datetime(h_ent.t as u64);
                    let rb = r_y + (r_h + fa - fd) / 2;
                    surf.draw_text(text, tbl_x + s(12), rb, tbl_x + s(150), &dt, pt(8.5), scale, FontRole::UiRegular, pal.text_dim);
                    surf.draw_text(text, tbl_x + s(156), rb, tbl_x + s(258), &h_ent.op, pt(8.6), scale, FontRole::UiBold, pal.text);
                    let (rlbl, rbg, rbdr, rfg) = if h_ent.cancelled {
                        ("Cancelled", pal.alpha_bg, Some(pal.alpha_border), pal.alpha_fg)
                    } else if h_ent.ok {
                        ("Done", pal.installed_bg, Some(pal.installed_border), pal.installed_fg)
                    } else {
                        ("Failed", pal.critical_bg, Some(pal.critical), pal.critical)
                    };
                    let _ = draw_badge_pill(surf, text, scale, tbl_x + s(264), r_y + (r_h - pill_h) / 2, pill_h, rlbl, rbg, rbdr, rfg);
                    let pkgs_str = elide_text(text, &h_ent.packages.join(", "), pt(8.5), scale, FontRole::UiRegular, (tbl_w - s(370)).max(s(40)));
                    surf.draw_text(text, tbl_x + s(358), rb, tbl_x + tbl_w - s(10), &pkgs_str, pt(8.5), scale, FontRole::UiRegular, pal.text_dim);
                }
                r_y += r_h;
            }
        }
    }
    cy += hi_h + s(12);

    let max_src = (cy - vp_h).max(0);
    st.sources_max_scroll_y = max_src;
    st.sources_scroll_y = st.sources_scroll_y.clamp(0, max_src);
    let (sb_hov, sb_drag) = st.scrollbar_visual_state(ScrollTarget::Sources);
    if let Some(geom) = draw_scrollbar(
        surf,
        pal,
        scale,
        mx + mw - sb_w,
        vp_y,
        vp_h,
        st.sources_scroll_y,
        max_src,
        ScrollTarget::Sources,
        sb_hov,
        sb_drag,
    ) {
        st.scrollbars.push(geom);
    }
    let _ = (hh, fh);
}

#[allow(clippy::too_many_arguments)]
fn render_file_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &AppState,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let mx = rx + s(20);
    let mw = rw - s(40);
    let mut y = ry + s(14);
    let (ta, _, th) = text.line_metrics(pt(14.5), scale, FontRole::UiBold);
    let (ha, _, _hh) = text.line_metrics(pt(12.0), scale, FontRole::UiBold);
    let (sa, _, sh) = text.line_metrics(pt(9.2), scale, FontRole::UiRegular);

    let title = if st.page == PageId::AppImage { "AppImage" } else { i18n::tr("Package file") };
    surf.draw_text(text, mx, y + ta, mx + mw, title, pt(14.5), scale, FontRole::UiBold, pal.text);
    y += th + s(12);

    if let Some(ref info) = st.opened_file {
        let card_h = (ry + rh - y - s(16)).max(s(200));
        let pad = s(20);
        fill_rounded_rect(surf, mx, y, mw, card_h, s(10), pal.card);
        stroke_rounded_rect(surf, (mx, y, mw, card_h), s(10), s(1).max(1), pal.card_border);

        let ix = mx + pad;
        let iw = mw - pad * 2;
        let mut cy = y + pad;
        let tile_sz = s(46);
        fill_rounded_rect(surf, ix, cy, tile_sz, tile_sz, s(10), pal.icon_tile);
        draw_cube_icon(surf, ix + s(9), cy + s(9), tile_sz - s(18), pal.accent);
        let head = if !info.name.is_empty() && !info.version.is_empty() {
            format!("{} {}", info.name, info.version)
        } else if !info.name.is_empty() {
            info.name.clone()
        } else {
            info.path.clone()
        };
        surf.draw_text(text, ix + tile_sz + s(14), cy + s(10) + ha, ix + iw, &head, pt(12.0), scale, FontRole::UiBold, pal.text);
        cy += tile_sz + s(14);
        surf.fill_rect(ix, cy, iw, s(1).max(1), pal.line);
        cy += s(14);

        let trust_h = s(46);
        let trust_y = y + card_h - s(64) - trust_h;
        let body_bot = trust_y - s(10);

        if !info.problems.is_empty() {
            for p in &info.problems {
                if cy + sh > body_bot { break; }
                surf.draw_text(text, ix, cy + sa, ix + iw, p, pt(9.2), scale, FontRole::UiRegular, pal.critical);
                cy += sh + s(4);
            }
        } else {
            let mut facts = vec![
                info.summary.clone(),
                format!("File: {} ({})", info.path, dpkg::format_size(info.size)),
            ];
            if !info.maintainer.is_empty() {
                facts.push(format!("Made by: {}", info.maintainer));
            }
            if !info.arch.is_empty() {
                facts.push(format!("Architecture: {}", info.arch));
            }
            if let Some(ref iv) = info.installed_version {
                facts.push(format!("Installed now: {iv}"));
            }
            if !info.sha256.is_empty() {
                facts.push(format!("SHA-256: {}", info.sha256));
            }
            for f in facts.into_iter().filter(|s| !s.is_empty()) {
                for wl in wrap_lines(text, &f, pt(9.2), scale, FontRole::UiRegular, iw, 2) {
                    if cy + sh > body_bot { break; }
                    surf.draw_text(text, ix, cy + sa, ix + iw, &wl, pt(9.2), scale, FontRole::UiRegular, pal.text);
                    cy += sh + s(3);
                }
            }
            cy += s(10);
            for wl in wrap_lines(text, &info.description, pt(9.0), scale, FontRole::UiRegular, iw, 10) {
                if cy + sh > body_bot { break; }
                surf.draw_text(text, ix, cy + sa, ix + iw, &wl, pt(9.0), scale, FontRole::UiRegular, pal.text_dim);
                cy += sh + s(3);
            }
        }

        // Subtle red-tinted trust notice banner
        fill_rounded_rect(surf, ix, trust_y, iw, trust_h, s(8), pal.critical_bg);
        stroke_rounded_rect(surf, (ix, trust_y, iw, trust_h), s(8), s(1).max(1), pal.critical);
        let trust = if st.page == PageId::AppImage {
            "AppImages run without a sandbox, with all of your rights: install only AppImages from people you trust."
        } else {
            "Install package files only from people you trust: a package runs its own setup steps with full rights over this PC."
        };
        for (i, wl) in wrap_lines(text, trust, pt(8.8), scale, FontRole::UiRegular, iw - s(20), 2).iter().enumerate() {
            surf.draw_text(text, ix + s(10), trust_y + s(8) + (i as i32) * (sh + s(2)) + sa, ix + iw - s(10), wl, pt(8.8), scale, FontRole::UiRegular, pal.critical);
        }

        let with_sh = st.page == PageId::Deb;
        let bw = calc_button_width(text, "Install", scale, with_sh, 114);
        let bh = s(32);
        let bx = ix + iw - bw;
        let by = y + card_h - bh - s(16);
        let can_inst = info.problems.is_empty();
        draw_button(surf, text, pal, scale, bx, by, bw, bh, "Install", can_inst, can_inst, can_inst && st.is_hovered(bx, by, bw, bh), with_sh);
        if can_inst {
            hits.push(HitRect { x: bx, y: by, w: bw, h: bh, action: HitAction::DebInstall, cursor: CursorKind::Pointer });
        }
    }
}

/// Populate deterministic demo modal state strictly for `--shot --shot-demo ...` 200% HiDPI proof captures.
fn apply_shot_demo_modal(st: &mut AppState, kind: &str) {
    if st.selected_key.is_none() {
        st.selected_key = st
            .catalog
            .resolve_entry("audacity")
            .or_else(|| st.catalog.items.first().map(|it| it.key.clone()));
    }
    match kind {
        "confirm" => {
            let demo_pkgs = [
                ("audacity", "3.7.7+dfsg-1"),
                ("audacity-data", "3.7.7+dfsg-1"),
                ("libflac++11", "1.5.0+ds-5"),
                ("libid3tag0", "0.16.3-4"),
                ("libopusfile0", "0.12-4build4"),
                ("libportaudio2", "19.7.0+git20260206"),
                ("libportmidi2", "2:2.0.8-1"),
                ("libportsmf0t64", "0.1~svn20101010"),
                ("libsbsms10", "2.3.0-1build2"),
                ("libsoundtouch1", "2.4.0+ds-1build1"),
                ("libsuil-0-0", "0.10.24-1"),
                ("libvamp-hostsdk3t64", "2.10.0-5build1"),
                ("libwxbase3.2-1t64", "3.2.9+dfsg-1"),
                ("libwxgtk3.2-1t64", "3.2.9+dfsg-1"),
                ("libqt5core5t64", "5.15.18+dfsg-2"),
                ("libqt5dbus5t64", "5.15.18+dfsg-2"),
                ("libqt5gui5t64", "5.15.18+dfsg-2"),
                ("libqt5network5t64", "5.15.18+dfsg-2"),
            ];
            let mut lines = vec![ModalLine::header(
                format!("Will be installed ({}):", demo_pkgs.len()),
                false,
            )];
            for (n, v) in demo_pkgs {
                lines.push(ModalLine::pkg(n, v, false));
            }
            st.modal = Some(ModalState {
                title: "Confirm changes".to_string(),
                heading: "These changes will be made to this PC:".to_string(),
                kind: ModalKind::Confirm {
                    lines,
                    needs_red_tick: false,
                    red_ticked: true,
                    is_error_only: false,
                    confirm_label: "Continue".to_string(),
                    pending_req: Some(Box::new(PlanRequest {
                        op: "install".to_string(),
                        packages: vec!["audacity".to_string()],
                        ..Default::default()
                    })),
                    app_label: "Audacity".to_string(),
                    cleanup_dir: None,
                    followup: PendingFollowup::None,
                    scroll: 0,
                    max_scroll: 0,
                eula: None,
                },
            });
        }
        "planning" => {
            st.modal = Some(ModalState::progress(
                "Planning changes",
                "Checking what will change for Audacity...",
                "Simulating package plan with apt...",
                None,
            ));
        }
        "progress" => {
            st.modal = Some(ModalState {
                title: "Installing Audacity".to_string(),
                heading: "Installing Audacity...".to_string(),
                kind: ModalKind::Progress {
                    status_line: "Downloading & installing audacity (3.7.7+dfsg-1)...".to_string(),
                    progress_pct: Some(64.0),
                    started_at: Instant::now(),
                    cancellable: true,
                    confirm_cancel: false,
                    cancel_token: None,
                    cancel_flag: None,
                    finished: false,
                    finished_ok: false,
                    open_app_key: None,
                    show_details: true,
                    log_lines: vec![
                        "Get:1 http://archive.ubuntu.com/ubuntu resolute/universe audacity-data 3.7.7+dfsg-1 [2.4 MB]".to_string(),
                        "Get:2 http://archive.ubuntu.com/ubuntu resolute/universe audacity 3.7.7+dfsg-1 [6.1 MB]".to_string(),
                        "Unpacking audacity-data (3.7.7+dfsg-1)...".to_string(),
                        "Unpacking audacity (3.7.7+dfsg-1)...".to_string(),
                        "Setting up audacity-data (3.7.7+dfsg-1)...".to_string(),
                    ],
                    log_scroll: 0,
                    max_log_scroll: 0,
                },
            });
        }
        _ => {}
    }
}

/// Theme signature poll interval when inotify is unavailable.
const THEME_FALLBACK_POLL: Duration = Duration::from_millis(400);

/// `poll(2)` timeout of the main loop: 16 ms (~60 Hz) only while a progress bar or launch
/// spinner animates, a short tick while IPC clients are connected (the line server expires idle
/// clients by time), the theme fallback poll without inotify, otherwise sleep until an fd fires.
pub(crate) fn idle_poll_timeout_ms(animating: bool, no_inotify: bool, ipc_clients: bool) -> libc::c_int {
    if animating {
        16
    } else if ipc_clients {
        100
    } else if no_inotify {
        THEME_FALLBACK_POLL.as_millis() as libc::c_int
    } else {
        -1
    }
}

/// Run the native X11 App Installer window with full toolkit integration.
pub fn run_ui(opts: LaunchOpts) -> i32 {
    let t0 = Instant::now();
    shm_surface::configure_glibc_allocator();
    i18n::reload_active_locale();
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as usize as libc::sighandler_t);
    }

    // Single-instance lock & IPC LineServer (skipped when --shot or --standalone)
    let _inst_lock = if !opts.standalone && opts.shot.is_none() {
        InstanceLock::acquire_app("nfua-install").ok().flatten()
    } else {
        None
    };
    let mut ipc_server = if !opts.standalone && opts.shot.is_none() {
        LineServer::bind(&opts.sock_path).ok().flatten()
    } else {
        None
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-install-rs: X11 connection failed: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let scale = detect_effective_scale(&conn, screen_num);

    let mut st = AppState::new(&opts, scale);
    if st.page == PageId::Updates {
        st.ensure_updates_loaded();
    }
    if opts.install_ge_proton && opts.shot.is_none() {
        st.start_geproton_install();
    }
    if opts.shot.is_some() {
        if let Some(ref demo) = opts.shot_demo {
            apply_shot_demo_modal(&mut st, demo);
        }
    }

    let mut pkeys = PhysicalKeys::from_connection(&conn);
    // XKB-aware connection: the active layout group arrives in the KeyPress state, so typed
    // text follows the US / Ukrainian layout switch.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut tkeys = CoreKeymap::from_connection(&conn);
    let mut l3_mask = xkb::level3_mask(&conn, &tkeys);
    let mut theme_cache = ThemeCache::new();
    let snap = theme_cache.snapshot().clone();
    let mut dark = snap.apps_mode != ThemeMode::Light;
    let mut accent = theme::hex_to_rgb(&snap.accent).unwrap_or((0, 120, 215));
    let mut pal = Palette::from_theme(dark, accent);

    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("nfua-install-rs: no usable UI font found");
        return 1;
    };
    text.set_mode(match snap.font_smoothing {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });
    let mut icons = AppIcons::new();
    let mut menu_icons = IconLoader::new();

    // Window geometry restore (zero drift, zero flash!)
    let geom_store = WindowGeomStore::for_app("nfua-install").ok();
    let default_w = ((DEFAULT_W as f32) * scale).round().max(1.0) as u32;
    let default_h = ((DEFAULT_H as f32) * scale).round().max(1.0) as u32;
    let min_w = ((MIN_W as f32) * scale).round().max(1.0) as u32;
    let min_h = ((MIN_H as f32) * scale).round().max(1.0) as u32;

    let (init_x, init_y, init_w, init_h) = if opts.shot.is_some() || opts.standalone {
        window_geom::clamp_client_to_workarea(&conn, screen_num, 120, 80, default_w, default_h, min_w, min_h)
    } else {
        let g = geom_store
            .as_ref()
            .and_then(|gs| gs.load("main", scale))
            .unwrap_or(SavedGeom::new(120, 80, default_w, default_h, false, scale));
        window_geom::clamp_client_to_workarea(&conn, screen_num, g.x, g.y, g.w, g.h, min_w, min_h)
    };

    let win = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        init_x,
        init_y,
        init_w,
        init_h,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("nfua-install-rs: window creation failed: {e}");
            return 1;
        }
    };
    window_geom::set_window_title(&conn, win.window, i18n::tr("App Installer"));
    window_geom::set_wm_class(&conn, win.window, "nfua-install", "nfua-install");

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clipboard = ClipboardManager::new(&conn).ok();
    let mut xdnd = XdndTarget::new(&conn).ok();
    if let Some(ref xd) = xdnd {
        let _ = xd.advertise(&conn, win.window);
    }

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, init_w, init_h);

    if opts.shot.is_some() && st.page == PageId::Updates {
        st.wait_updates_for_shot(Duration::from_millis(3500));
    }

    // Paint initial frame BEFORE map_window (zero flash!)
    let mut hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, scale);
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, screen.root_depth);
    let _ = conn.flush();

    let open_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
    st.last_open_ms = open_ms;

    if let Some(ref shot_path) = opts.shot {
        if let Some(parent) = shot_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = surf.save_png(shot_path);
        println!(
            "{}",
            json!({
                "open_ms": open_ms,
                "dpkg_scan_ms": st.scan_ms,
                "dpkg_count": st.inst.len(),
                "catalog_count": st.catalog.items.len(),
                "scale": ((scale as f64) * 100.0).round() / 100.0,
                "width": surf.width(),
                "height": surf.height(),
                "page": st.page.as_str(),
                "shot": shot_path,
            })
        );
        cursors.release(&conn);
        surf.release(&conn);
        return 0;
    }

    let xfd = conn.stream().as_raw_fd();
    let wake_fd = st.wake.read_fd();
    let mut running = true;
    let mut last_theme_check = Instant::now();
    let mut last_anim_paint = Instant::now();
    // inotify on theme.json / fonts.json: zero idle wakeups. Without inotify the old 400 ms
    // signature poll stays as the fallback.
    let mut theme_watcher =
        FileWatcher::new(&[theme::theme_file(), theme::fonts_file(), i18n::locale_file()]).ok();
    let mut theme_dirty = false;
    // An event pulled off the queue by the pre-sleep check, handled on the next pass.
    let mut pending_ev: Option<Event> = None;

    while running && !STOP.load(Ordering::SeqCst) {
        let mut need_redraw = false;

        if st.poll_bg_events() {
            need_redraw = true;
        }

        // Smooth 60Hz indeterminate progress bar animation while a background job runs
        if st.is_progress_animating() && last_anim_paint.elapsed() >= Duration::from_millis(16) {
            last_anim_paint = Instant::now();
            need_redraw = true;
        }

        // Live theme.json / fonts.json reload (inotify, or every 400 ms without it)
        let theme_due = if theme_watcher.is_some() {
            std::mem::take(&mut theme_dirty)
        } else {
            last_theme_check.elapsed() >= THEME_FALLBACK_POLL
        };
        if theme_due {
            last_theme_check = Instant::now();
            let prev_loc = i18n::active_locale();
            if i18n::reload_active_locale() != prev_loc {
                window_geom::set_window_title(&conn, win.window, i18n::tr("App Installer"));
                need_redraw = true;
            }
            if theme_cache.refresh() {
                let ns = theme_cache.snapshot().clone();
                dark = ns.apps_mode != ThemeMode::Light;
                accent = theme::hex_to_rgb(&ns.accent).unwrap_or((0, 120, 215));
                pal = Palette::from_theme(dark, accent);
                text.set_mode(match ns.font_smoothing {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                });
                need_redraw = true;
            }
        }

        // Poll Unix IPC LineServer
        if let Some(ref mut srv) = ipc_server {
            srv.poll_once(|line, _pid| {
                let trimmed = line.trim();
                if trimmed == "QUIT" {
                    running = false;
                    return Some("OK".to_string());
                }
                if trimmed == "SHOW" {
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    need_redraw = true;
                    return Some("OK".to_string());
                }
                if let Some(p) = trimmed.strip_prefix("PAGE ") {
                    st.page = PageId::from_arg(p.trim());
                    if p.trim() == "gaming" {
                        st.active_cat = "gaming".to_string();
                        st.search_active = false;
                    }
                    if st.page == PageId::Updates {
                        st.ensure_updates_loaded();
                    }
                    st.scroll_y = 0;
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    need_redraw = true;
                    return Some("OK".to_string());
                }
                if let Some(q) = trimmed.strip_prefix("SEARCH\t") {
                    st.apply_search_query(q);
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    need_redraw = true;
                    return Some("OK".to_string());
                }
                if let Some(eid) = trimmed.strip_prefix("ENTRY\t") {
                    st.apply_entry_spec(eid);
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    need_redraw = true;
                    return Some("OK".to_string());
                }
                if let Some(pkg) = trimmed.strip_prefix("PACKAGE\t") {
                    st.apply_package_spec(pkg, !st.read_only_banner);
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    need_redraw = true;
                    return Some("OK".to_string());
                }
                if let Some(fpath) = trimmed.strip_prefix("OPEN\t") {
                    st.open_file(Path::new(fpath));
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    need_redraw = true;
                    return Some("OK".to_string());
                }
                let settings_snap = st.settings.clone();
                let status_snap = st.status_map();
                cli::serve_hook(
                    trimmed,
                    &opts.keys,
                    move || settings_snap.clone(),
                    |k, v| {
                        st.settings.insert(k.to_string(), v);
                        if let Ok(raw) = serde_json::to_string_pretty(&Value::Object(st.settings.clone())) {
                            let _ = config::atomic_write_text(&st.cfg_path, &raw);
                        }
                        need_redraw = true;
                        Ok(())
                    },
                    move || status_snap.clone(),
                )
            });
        }
        if !running || STOP.load(Ordering::SeqCst) {
            break;
        }

        // Drain X11 events
        loop {
            let next = match pending_ev.take() {
                Some(ev) => Ok(Some(ev)),
                None => conn.poll_for_event(),
            };
            let ev = match next {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(e) => {
                    // The X server went away: quit instead of spinning on a hung-up socket.
                    eprintln!("nfua-install-rs: X11 connection lost: {e}");
                    running = false;
                    break;
                }
            };
            match ev {
                Event::MappingNotify(m) if m.request != x11rb::protocol::xproto::Mapping::POINTER => {
                    // Layout reconfigured (setxkbmap, new keyboard): re-read both key tables.
                    pkeys = PhysicalKeys::from_connection(&conn);
                    tkeys = CoreKeymap::from_connection(&conn);
                    l3_mask = xkb::level3_mask(&conn, &tkeys);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    tkeys = CoreKeymap::from_connection(&conn);
                    l3_mask = xkb::level3_mask(&conn, &tkeys);
                }
                Event::Expose(ex) if ex.count == 0 => {
                    need_redraw = true;
                }
                Event::ConfigureNotify(cn) => {
                    let nw = (cn.width as u32).max(1);
                    let nh = (cn.height as u32).max(1);
                    if nw != surf.width() || nh != surf.height() {
                        surf.ensure_size(&conn, nw, nh);
                        need_redraw = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        if st.is_job_running() {
                            if let Some(ModalState {
                                kind: ModalKind::Progress { status_line, .. },
                                ..
                            }) = &mut st.modal
                            {
                                *status_line = "Wait for the current operation to finish, or click Cancel.".to_string();
                            }
                            need_redraw = true;
                            continue;
                        }
                        running = false;
                        break;
                    }
                    if let Some(ref mut xd) = xdnd {
                        if let XdndEvent::DropRequested = xd.handle_client_message(&conn, win.window, &cm) {
                            need_redraw = true;
                        }
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref cb) = clipboard {
                        cb.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(sc) => {
                    if let Some(ref mut cb) = clipboard {
                        cb.handle_selection_clear(&sc);
                    }
                }
                Event::SelectionNotify(sn) => {
                    if let Some(ref mut xd) = xdnd {
                        if let Some(paths) = xd.handle_selection_notify(&conn, win.window, &sn) {
                            if let Some(first) = paths.first() {
                                st.open_file(first);
                                need_redraw = true;
                            }
                        }
                    }
                }
                Event::LeaveNotify(_) => {
                    if st.scroll_drag.is_none() && !st.search_dragging && !st.path_prompt_is_dragging() {
                        st.mouse_x = -1;
                        st.mouse_y = -1;
                        let had_hover = st.hover_idx.take().is_some() || st.hover_scrollbar.take().is_some();
                        if had_hover {
                            cursors.set(&conn, win.window, CursorKind::Arrow);
                            need_redraw = true;
                        }
                    }
                }
                Event::MotionNotify(mn) => {
                    let (px, py) = (mn.event_x as i32, mn.event_y as i32);
                    st.mouse_x = px;
                    st.mouse_y = py;

                    if st.path_prompt_is_dragging() {
                        if !mn.state.contains(KeyButMask::BUTTON1) {
                            st.path_prompt_end_drag();
                            need_redraw = true;
                        } else if let Some((ptxt, vs, tr)) = st.path_prompt_hit_params() {
                            let rel_x = px - tr.x;
                            let ci = hit_test_char_index(&ptxt, vs, rel_x, |s| {
                                text.measure_width(s, pt(9.2), scale, FontRole::UiRegular)
                            });
                            if st.path_prompt_drag_to(ci) {
                                need_redraw = true;
                            }
                            cursors.set(&conn, win.window, CursorKind::Text);
                            continue;
                        }
                    }

                    if st.search_dragging {
                        if !mn.state.contains(KeyButMask::BUTTON1) {
                            st.search_dragging = false;
                            if st.search_sel_anchor == Some(st.search_cursor) {
                                st.search_sel_anchor = None;
                            }
                            need_redraw = true;
                        } else {
                            let rel_x = px - st.search_text_rect.x;
                            let ci = hit_test_char_index(&st.search_text, st.search_view_start, rel_x, |s| {
                                text.measure_width(s, pt(9.5), scale, FontRole::UiRegular)
                            });
                            if ci != st.search_cursor {
                                st.search_cursor = ci;
                                need_redraw = true;
                            }
                            cursors.set(&conn, win.window, CursorKind::Text);
                            continue;
                        }
                    }

                    if let Some(drag) = st.scroll_drag {
                        if !mn.state.contains(KeyButMask::BUTTON1) {
                            st.scroll_drag = None;
                            cursors.set(&conn, win.window, CursorKind::Arrow);
                            need_redraw = true;
                        } else {
                            let delta_y = py - drag.start_mouse_y;
                            let new_scroll = compute_drag_scroll(
                                drag.start_scroll_y,
                                delta_y,
                                drag.track_h,
                                drag.thumb_h,
                                drag.max_scroll,
                            );
                            if st.get_scroll(drag.target) != new_scroll {
                                st.set_scroll(drag.target, new_scroll);
                                need_redraw = true;
                            }
                            cursors.set(&conn, win.window, CursorKind::Grabbing);
                            continue;
                        }
                    }

                    let mut found_cur = CursorKind::Arrow;
                    let mut found_idx = None;
                    let mut found_sb: Option<(ScrollTarget, bool)> = None;
                    for sb in &st.scrollbars {
                        if sb.track_rect.contains(px, py) {
                            let on_thumb = sb.thumb_rect.contains(px, py);
                            found_sb = Some((sb.target, on_thumb));
                            found_cur = if on_thumb {
                                CursorKind::Grab
                            } else {
                                CursorKind::Pointer
                            };
                            break;
                        }
                    }
                    if found_sb.is_none() {
                        for (idx, hr) in hits.iter().enumerate() {
                            if hr.contains(px, py) {
                                found_cur = hr.cursor;
                                found_idx = Some(idx);
                                break;
                            }
                        }
                    }
                    cursors.set(&conn, win.window, found_cur);
                    if st.hover_idx != found_idx || st.hover_scrollbar != found_sb || st.pressed_action.is_some() {
                        st.hover_idx = found_idx;
                        st.hover_scrollbar = found_sb;
                        need_redraw = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    // Mouse wheel (unthrottled so global 3x scroll speed is preserved cleanly)
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        let step = ((48.0 * scale).round() as i32).max(24);
                        let delta = if dir > 0 { -step } else { step };
                        let (wx, wy) = (bp.event_x as i32, bp.event_y as i32);
                        let er = st.eula_rect;
                        let in_eula = er.w > 0 && wx >= er.x && wx < er.x + er.w && wy >= er.y && wy < er.y + er.h;
                        if let Some(p) = st.licence_prompt.as_mut() {
                            p.scroll = (p.scroll + delta).clamp(0, p.max_scroll);
                        } else if let Some(ref mut m) = st.modal {
                            match &mut m.kind {
                                ModalKind::Confirm { eula: Some(e), .. } if in_eula => {
                                    e.scroll = (e.scroll + delta).clamp(0, e.max_scroll);
                                }
                                ModalKind::Confirm { scroll, max_scroll, .. } => {
                                    *scroll = (*scroll + delta).clamp(0, *max_scroll);
                                }
                                ModalKind::Progress { log_scroll, max_log_scroll, .. } => {
                                    *log_scroll = (*log_scroll + delta).clamp(0, *max_log_scroll);
                                }
                                ModalKind::Rollback { scroll, max_scroll, .. } => {
                                    *scroll = (*scroll + delta).clamp(0, *max_scroll);
                                }
                                ModalKind::AutoUpdates { .. } | ModalKind::PathPrompt { .. } => {}
                            }
                        } else {
                            match st.page {
                                PageId::Browse => {
                                    let (dx, dy, dw, dh) = st.detail_rect;
                                    if dw > 0 && wx >= dx && wx < dx + dw && wy >= dy && wy < dy + dh {
                                        st.detail_scroll_y = (st.detail_scroll_y + delta).clamp(0, st.detail_max_scroll_y);
                                    } else {
                                        st.scroll_y = (st.scroll_y + delta).clamp(0, st.max_scroll_y);
                                    }
                                }
                                PageId::Updates => {
                                    st.updates_scroll_y = (st.updates_scroll_y + delta).clamp(0, st.updates_max_scroll_y);
                                }
                                PageId::Extras => {
                                    st.extras_scroll_y = (st.extras_scroll_y + delta).clamp(0, st.extras_max_scroll_y);
                                }
                                PageId::Sources => {
                                    st.sources_scroll_y = (st.sources_scroll_y + delta).clamp(0, st.sources_max_scroll_y);
                                }
                                _ => {}
                            }
                        }
                        need_redraw = true;
                        continue;
                    }

                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);

                    // Right-click context menu via nfua_common_rs::context_menu::show_context_menu_with_expose!
                    if bp.detail == 3 && st.modal.is_none() && st.licence_prompt.is_none() {
                        let card_key = hits.iter().find(|hr| hr.contains(px, py)).and_then(|hr| match &hr.action {
                            HitAction::SelectCard(k) | HitAction::ActionCard(k) => Some(k.clone()),
                            _ => None,
                        });
                        let mut items = Vec::new();
                        if let Some(ref k) = card_key {
                            if let Some(it) = st.catalog.get(k) {
                                items.push(MenuItem::action("details", format!("Show {} details", it.title)));
                                if !it.installed {
                                    items.push(MenuItem::action("install", "Install"));
                                } else {
                                    items.push(MenuItem::action("open", "Open"));
                                    items.push(MenuItem::action("remove", "Remove").with_danger());
                                }
                                items.push(MenuItem::Separator);
                                items.push(MenuItem::action("copy_pkg", "Copy package name"));
                            }
                        } else {
                            items.push(MenuItem::action("refresh_view", "Reload catalog").with_shortcut("F5"));
                            items.push(MenuItem::action("toggle_view", "Toggle Cards / List"));
                            items.push(MenuItem::Separator);
                            items.push(MenuItem::action("about", "About App Installer").with_shortcut("F1"));
                        }
                        let mut repaint = || {
                            let _ = surf.present(&conn, win.window, win.gc, screen.root_depth);
                            let _ = conn.flush();
                        };
                        let outcome = show_context_menu_with_expose(
                            &conn,
                            screen_num,
                            &mut text,
                            &mut menu_icons,
                            &items,
                            bp.root_x as i32,
                            bp.root_y as i32,
                            scale,
                            None,
                            Some(!dark),
                            Some(&mut repaint),
                        );
                        if let Some(act_id) = outcome {
                            match act_id.as_str() {
                                "details" => {
                                    st.selected_key = card_key;
                                }
                                "install" => {
                                    if let Some(k) = card_key {
                                        if let Some(it) = st.catalog.get(&k).cloned() {
                                            st.selected_key = Some(k);
                                            st.install_catalog_item(it);
                                        }
                                    }
                                }
                                "remove" => {
                                    if let Some(k) = card_key {
                                        st.handle_detail_remove_click(&k);
                                    }
                                }
                                "open" => {
                                    if let Some(k) = card_key {
                                        if let Some(it) = st.catalog.get(&k).cloned() {
                                            st.launch_app(&it);
                                        }
                                    }
                                }
                                "copy_pkg" => {
                                    if let Some(k) = card_key {
                                        if let Some(it) = st.catalog.get(&k) {
                                            if let Some(ref mut cb) = clipboard {
                                                cb.set_text(&conn, win.window, it.pkg_id.clone());
                                                st.status_note = format!("Copied \u{201c}{}\u{201d}.", it.pkg_id);
                                            }
                                        }
                                    }
                                }
                                "refresh_view" => {
                                    st.inst = dpkg::installed_packages();
                                    st.catalog = CatalogStore::load(&st.inst);
                                }
                                "toggle_view" => {
                                    st.view_mode = if st.view_mode == ViewMode::Cards {
                                        ViewMode::Table
                                    } else {
                                        ViewMode::Cards
                                    };
                                }
                                "about" => {
                                    show_about(&conn, screen_num, win.window, win.gc, screen.root_depth, &mut surf, &mut text, scale, !dark);
                                }
                                _ => {}
                            }
                            need_redraw = true;
                        }
                        continue;
                    }

                    if bp.detail != 1 {
                        continue;
                    }

                    // Interactive scrollbar thumb drag & track jump-and-drag (checked before regular hits)
                    if let Some(sb) = st.scrollbars.iter().copied().find(|sb| sb.track_rect.contains(px, py)) {
                        st.search_focused = false;
                        st.search_dragging = false;
                        st.search_sel_anchor = None;
                        if sb.thumb_rect.contains(px, py) {
                            let cur_scroll = st.get_scroll(sb.target);
                            st.scroll_drag = Some(ScrollDragState {
                                target: sb.target,
                                start_mouse_y: py,
                                start_scroll_y: cur_scroll,
                                track_h: sb.track_rect.h,
                                thumb_h: sb.thumb_rect.h,
                                max_scroll: sb.max_scroll,
                            });
                        } else {
                            let new_scroll = compute_track_click_scroll(
                                py,
                                sb.track_rect.y,
                                sb.track_rect.h,
                                sb.thumb_rect.h,
                                sb.max_scroll,
                            );
                            st.set_scroll(sb.target, new_scroll);
                            st.scroll_drag = Some(ScrollDragState {
                                target: sb.target,
                                start_mouse_y: py,
                                start_scroll_y: new_scroll,
                                track_h: sb.track_rect.h,
                                thumb_h: sb.thumb_rect.h,
                                max_scroll: sb.max_scroll,
                            });
                        }
                        st.hover_scrollbar = Some((sb.target, true));
                        cursors.set(&conn, win.window, CursorKind::Grabbing);
                        need_redraw = true;
                        continue;
                    }

                    let clicked = hits.iter().find(|hr| hr.contains(px, py)).map(|hr| hr.action.clone());
                    if matches!(clicked, Some(HitAction::ModalPathInput)) {
                        if let Some((ptxt, vs, tr)) = st.path_prompt_hit_params() {
                            let rel_x = px - tr.x;
                            let ci = hit_test_char_index(&ptxt, vs, rel_x, |s| {
                                text.measure_width(s, pt(9.2), scale, FontRole::UiRegular)
                            });
                            let shift = bp.state.contains(KeyButMask::SHIFT);
                            let max_dist = ((6.0 * scale).round() as i32).max(4);
                            st.path_prompt_mouse_press(ci, px, py, shift, Instant::now(), max_dist);
                        }
                        st.pressed_action = None;
                    } else if matches!(clicked, Some(HitAction::SearchBox)) {
                        let rel_x = px - st.search_text_rect.x;
                        let ci = hit_test_char_index(&st.search_text, st.search_view_start, rel_x, |s| {
                            text.measure_width(s, pt(9.5), scale, FontRole::UiRegular)
                        });
                        let shift = bp.state.contains(KeyButMask::SHIFT);
                        let max_dist = ((6.0 * scale).round() as i32).max(4);
                        st.search_mouse_press(ci, px, py, shift, Instant::now(), max_dist);
                        st.pressed_action = None;
                    } else {
                        st.search_focused = false;
                        st.search_dragging = false;
                        st.search_sel_anchor = None;
                        st.pressed_action = clicked;
                    }
                    need_redraw = true;
                }
                Event::ButtonRelease(br) => {
                    if br.detail == 1 {
                        let (px, py) = (br.event_x as i32, br.event_y as i32);
                        st.mouse_x = px;
                        st.mouse_y = py;
                        if st.path_prompt_end_drag() {
                            need_redraw = true;
                        } else if st.search_dragging {
                            st.search_dragging = false;
                            if st.search_sel_anchor == Some(st.search_cursor) {
                                st.search_sel_anchor = None;
                            }
                            need_redraw = true;
                        } else if st.scroll_drag.take().is_some() {
                            st.pressed_action = None;
                            let mut found_cur = CursorKind::Arrow;
                            let mut found_sb: Option<(ScrollTarget, bool)> = None;
                            for sb in &st.scrollbars {
                                if sb.track_rect.contains(px, py) {
                                    let on_thumb = sb.thumb_rect.contains(px, py);
                                    found_sb = Some((sb.target, on_thumb));
                                    found_cur = if on_thumb {
                                        CursorKind::Grab
                                    } else {
                                        CursorKind::Pointer
                                    };
                                    break;
                                }
                            }
                            if found_sb.is_none() {
                                for hr in &hits {
                                    if hr.contains(px, py) {
                                        found_cur = hr.cursor;
                                        break;
                                    }
                                }
                            }
                            st.hover_scrollbar = found_sb;
                            cursors.set(&conn, win.window, found_cur);
                            need_redraw = true;
                        } else if let Some(pressed) = st.pressed_action.take() {
                            let released = hits.iter().find(|hr| hr.contains(px, py)).map(|hr| hr.action.clone());
                            if released.as_ref() == Some(&pressed) {
                                st.dispatch_hit_action(pressed);
                            }
                            need_redraw = true;
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let alt = kp.state.contains(KeyButMask::MOD1);
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let base_ks = pkeys.group0_keysym(kp.detail);
                    let raw_ks = tkeys.lookup_with_level3(kp.detail, u16::from(kp.state), l3_mask);
                    // Layout-aware printable character (US, Ukrainian, Caps Lock, AltGr, NumPad).
                    let typed = if ctrl || alt {
                        None
                    } else {
                        typed_char(&tkeys, l3_mask, kp.detail, u16::from(kp.state))
                    };

                    // A package waits for its licence answer: Escape declines, Enter accepts once ticked.
                    if st.licence_prompt.is_some() {
                        match base_ks {
                            XK_ESCAPE => st.answer_licence_prompt(false),
                            XK_RETURN | XK_KP_ENTER if st.licence_prompt.as_ref().is_some_and(|p| p.ticked) => {
                                st.answer_licence_prompt(true)
                            }
                            _ => {}
                        }
                        need_redraw = true;
                        continue;
                    }

                    if st.modal.is_some() {
                        if matches!(
                            st.modal.as_ref().map(|m| &m.kind),
                            Some(ModalKind::PathPrompt { .. })
                        ) {
                            if ctrl {
                                match base_ks {
                                    0x61 | 0x41 => {
                                        st.path_prompt_select_all();
                                        need_redraw = true;
                                    }
                                    0x63 | 0x43 => {
                                        if let Some(ref mut cb) = clipboard {
                                            let to_copy = st
                                                .path_prompt_selected_text()
                                                .or_else(|| st.path_prompt_text().filter(|s| !s.is_empty()));
                                            if let Some(text_copy) = to_copy {
                                                cb.set_text(&conn, win.window, text_copy);
                                            }
                                        }
                                    }
                                    0x78 | 0x58 => {
                                        if let Some(sel) = st.path_prompt_selected_text() {
                                            if let Some(ref mut cb) = clipboard {
                                                cb.set_text(&conn, win.window, sel);
                                            }
                                            st.path_prompt_delete_selection();
                                            need_redraw = true;
                                        }
                                    }
                                    0x76 | 0x56 => {
                                        if let Some(ref mut cb) = clipboard {
                                            if let Some(pasted) = cb.read_text(&conn, win.window, false, Duration::from_millis(120)) {
                                                st.path_prompt_insert_str(pasted.trim());
                                                need_redraw = true;
                                            }
                                        }
                                    }
                                    XK_LEFT => {
                                        st.path_prompt_move_word(-1, shift);
                                        need_redraw = true;
                                    }
                                    XK_RIGHT => {
                                        st.path_prompt_move_word(1, shift);
                                        need_redraw = true;
                                    }
                                    XK_BACKSPACE => {
                                        if st.path_prompt_backspace_word() {
                                            need_redraw = true;
                                        }
                                    }
                                    XK_DELETE => {
                                        if st.path_prompt_delete_word() {
                                            need_redraw = true;
                                        }
                                    }
                                    _ if typed.is_none() && raw_ks == XK_KP_LEFT => {
                                        st.path_prompt_move_word(-1, shift);
                                        need_redraw = true;
                                    }
                                    _ if typed.is_none() && raw_ks == XK_KP_RIGHT => {
                                        st.path_prompt_move_word(1, shift);
                                        need_redraw = true;
                                    }
                                    _ if typed.is_none() && raw_ks == XK_KP_DELETE => {
                                        // Consumed either way: a false result must not fall through.
                                        need_redraw |= st.path_prompt_delete_word();
                                    }
                                    _ => {}
                                }
                                continue;
                            }
                            match base_ks {
                                XK_ESCAPE => {
                                    st.cancel_or_close_modal();
                                    need_redraw = true;
                                }
                                XK_RETURN | XK_KP_ENTER => {
                                    st.submit_path_prompt();
                                    need_redraw = true;
                                }
                                XK_BACKSPACE => {
                                    if st.path_prompt_backspace() {
                                        need_redraw = true;
                                    }
                                }
                                XK_DELETE => {
                                    if st.path_prompt_delete_forward() {
                                        need_redraw = true;
                                    }
                                }
                                XK_LEFT => {
                                    st.path_prompt_move_left(shift);
                                    need_redraw = true;
                                }
                                XK_RIGHT => {
                                    st.path_prompt_move_right(shift);
                                    need_redraw = true;
                                }
                                XK_HOME => {
                                    st.path_prompt_move_cursor(0, shift);
                                    need_redraw = true;
                                }
                                XK_END => {
                                    st.path_prompt_move_cursor(usize::MAX, shift);
                                    need_redraw = true;
                                }
                                _ if typed.is_none() && raw_ks == XK_KP_LEFT => {
                                    st.path_prompt_move_left(shift);
                                    need_redraw = true;
                                }
                                _ if typed.is_none() && raw_ks == XK_KP_RIGHT => {
                                    st.path_prompt_move_right(shift);
                                    need_redraw = true;
                                }
                                _ if typed.is_none() && raw_ks == XK_KP_HOME => {
                                    st.path_prompt_move_cursor(0, shift);
                                    need_redraw = true;
                                }
                                _ if typed.is_none() && raw_ks == XK_KP_END => {
                                    st.path_prompt_move_cursor(usize::MAX, shift);
                                    need_redraw = true;
                                }
                                _ if typed.is_none() && raw_ks == XK_KP_DELETE => {
                                    if st.path_prompt_delete_forward() {
                                        need_redraw = true;
                                    }
                                }
                                _ if typed.is_some() => {
                                    if let Some(ch) = typed {
                                        st.path_prompt_insert_char(ch);
                                        need_redraw = true;
                                    }
                                }
                                _ => {}
                            }
                            continue;
                        }
                        match base_ks {
                            XK_ESCAPE => {
                                if st.is_job_running() {
                                    // Never cancel/close an in-flight install on Escape; disarm confirm_cancel if armed.
                                    if let Some(ModalState {
                                        kind: ModalKind::Progress { confirm_cancel, .. },
                                        ..
                                    }) = &mut st.modal
                                    {
                                        if *confirm_cancel {
                                            *confirm_cancel = false;
                                            need_redraw = true;
                                        }
                                    }
                                } else {
                                    st.cancel_or_close_modal();
                                    need_redraw = true;
                                }
                            }
                            XK_RETURN | XK_KP_ENTER => {
                                match st.modal.as_ref().map(|m| &m.kind) {
                                    Some(ModalKind::Confirm {
                                        is_error_only: false,
                                        confirm_label,
                                        followup,
                                        ..
                                    }) if matches!(
                                        followup,
                                        PendingFollowup::FlatpakRemove { .. }
                                            | PendingFollowup::AptRemove { .. }
                                            | PendingFollowup::AppImageRemove { .. }
                                    ) || confirm_label.eq_ignore_ascii_case("Remove") =>
                                    {
                                        // Safe Cancel default on destructive removal confirmation modals.
                                        st.cancel_or_close_modal();
                                    }
                                    Some(ModalKind::Confirm { .. }) => {
                                        st.execute_confirmed_modal();
                                    }
                                    Some(ModalKind::Progress { finished: true, .. }) => {
                                        st.modal = None;
                                    }
                                    Some(ModalKind::AutoUpdates { .. }) => {
                                        st.save_auto_updates_modal();
                                    }
                                    Some(ModalKind::Rollback { .. }) => {
                                        st.execute_rollback_selected();
                                    }
                                    _ => {}
                                }
                                need_redraw = true;
                            }
                            XK_UP => {
                                if let Some(ModalState {
                                    kind: ModalKind::Rollback { selected, .. },
                                    ..
                                }) = &mut st.modal
                                {
                                    *selected = selected.saturating_sub(1);
                                    need_redraw = true;
                                }
                            }
                            XK_DOWN => {
                                if let Some(ModalState {
                                    kind: ModalKind::Rollback { sets, apt_history, selected, .. },
                                    ..
                                }) = &mut st.modal
                                {
                                    let max_idx = (sets.len() + apt_history.len()).saturating_sub(1);
                                    *selected = (*selected + 1).min(max_idx);
                                    need_redraw = true;
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }

                    if base_ks == XK_F1 {
                        show_about(&conn, screen_num, win.window, win.gc, screen.root_depth, &mut surf, &mut text, scale, !dark);
                        need_redraw = true;
                        continue;
                    }
                    if base_ks == XK_F5 {
                        st.inst = dpkg::installed_packages();
                        st.catalog = CatalogStore::load(&st.inst);
                        need_redraw = true;
                        continue;
                    }
                    if ctrl {
                        match base_ks {
                            0x71 | 0x51 | 0x77 | 0x57 => {
                                if !st.is_job_running() {
                                    running = false;
                                    break;
                                }
                            }
                            0x66 | 0x46 | 0x6c | 0x4c => {
                                st.page = PageId::Browse;
                                st.search_focused = true;
                                st.search_select_all();
                                need_redraw = true;
                            }
                            0x61 | 0x41 if st.page == PageId::Browse && (st.search_focused || !st.search_text.is_empty()) => {
                                st.search_focused = true;
                                st.search_select_all();
                                need_redraw = true;
                            }
                            0x76 | 0x56 if st.search_focused => {
                                if let Some(ref mut cb) = clipboard {
                                    if let Some(pasted) = cb.read_text(&conn, win.window, false, Duration::from_millis(120)) {
                                        st.search_insert_str(pasted.trim());
                                        st.run_live_filter();
                                        need_redraw = true;
                                    }
                                }
                            }
                            0x63 | 0x43 if st.search_focused && !st.search_text.is_empty() => {
                                if let Some(ref mut cb) = clipboard {
                                    let to_copy = st
                                        .search_selected_text()
                                        .unwrap_or_else(|| st.search_text.clone());
                                    cb.set_text(&conn, win.window, to_copy);
                                }
                            }
                            0x78 | 0x58 if st.search_focused && !st.search_text.is_empty() => {
                                if let Some(sel) = st.search_selected_text() {
                                    if let Some(ref mut cb) = clipboard {
                                        cb.set_text(&conn, win.window, sel);
                                    }
                                    st.search_delete_selection();
                                    st.run_live_filter();
                                    need_redraw = true;
                                }
                            }
                            XK_LEFT if st.page == PageId::Browse && st.search_focused => {
                                st.search_move_word(-1, shift);
                                need_redraw = true;
                            }
                            XK_RIGHT if st.page == PageId::Browse && st.search_focused => {
                                st.search_move_word(1, shift);
                                need_redraw = true;
                            }
                            XK_BACKSPACE if st.page == PageId::Browse && st.search_focused => {
                                if st.search_backspace_word() {
                                    st.run_live_filter();
                                    need_redraw = true;
                                }
                            }
                            XK_DELETE if st.page == PageId::Browse && st.search_focused => {
                                if st.search_delete_word() {
                                    st.run_live_filter();
                                    need_redraw = true;
                                }
                            }
                            _ if st.page == PageId::Browse && st.search_focused && typed.is_none() && raw_ks == XK_KP_LEFT => {
                                st.search_move_word(-1, shift);
                                need_redraw = true;
                            }
                            _ if st.page == PageId::Browse && st.search_focused && typed.is_none() && raw_ks == XK_KP_RIGHT => {
                                st.search_move_word(1, shift);
                                need_redraw = true;
                            }
                            _ if st.page == PageId::Browse && st.search_focused && typed.is_none() && raw_ks == XK_KP_DELETE => {
                                // Consumed either way: a false result must not fall through.
                                let deleted = st.search_delete_word();
                                if deleted {
                                    st.run_live_filter();
                                }
                                need_redraw |= deleted;
                            }
                            _ => {}
                        }
                        continue;
                    }

                    match base_ks {
                        XK_ESCAPE => {
                            if st.selected_key.is_some() {
                                st.selected_key = None;
                                need_redraw = true;
                            } else if st.search_focused {
                                st.search_focused = false;
                                st.search_sel_anchor = None;
                                st.search_dragging = false;
                                need_redraw = true;
                            } else if !st.search_text.is_empty() || st.search_active {
                                st.search_clear_text();
                                st.search_active = false;
                                st.search_keys.clear();
                                st.search_apt_rows.clear();
                                st.status_note.clear();
                                st.scroll_y = 0;
                                need_redraw = true;
                            } else if st.active_cat != "all" || st.source_filter != SourceFilter::All {
                                st.active_cat = "all".to_string();
                                st.source_filter = SourceFilter::All;
                                st.status_note.clear();
                                st.scroll_y = 0;
                                need_redraw = true;
                            }
                        }
                        XK_RETURN | XK_KP_ENTER => {
                            if st.page == PageId::Browse {
                                st.run_search();
                                need_redraw = true;
                            }
                        }
                        XK_BACKSPACE => {
                            if st.page == PageId::Browse && (st.search_focused || !st.search_text.is_empty()) {
                                st.search_focused = true;
                                if st.search_backspace() {
                                    st.run_live_filter();
                                }
                                need_redraw = true;
                            }
                        }
                        XK_DELETE => {
                            if st.page == PageId::Browse && st.search_focused {
                                if st.search_delete_forward() {
                                    st.run_live_filter();
                                }
                                need_redraw = true;
                            }
                        }
                        XK_DOWN | XK_PAGE_DOWN => {
                            let delta = if base_ks == XK_PAGE_DOWN { 260 } else { 70 };
                            st.scroll_active_page((delta as f32 * scale).round() as i32);
                            need_redraw = true;
                        }
                        XK_UP | XK_PAGE_UP => {
                            let delta = if base_ks == XK_PAGE_UP { 260 } else { 70 };
                            st.scroll_active_page(-((delta as f32 * scale).round() as i32));
                            need_redraw = true;
                        }
                        XK_HOME => {
                            if st.page == PageId::Browse && st.search_focused {
                                st.search_move_cursor(0, shift);
                            } else {
                                st.scroll_active_page_to_edge(false);
                            }
                            need_redraw = true;
                        }
                        XK_END => {
                            if st.page == PageId::Browse && st.search_focused {
                                let end = char_len(&st.search_text);
                                st.search_move_cursor(end, shift);
                            } else {
                                st.scroll_active_page_to_edge(true);
                            }
                            need_redraw = true;
                        }
                        XK_TAB => {
                            st.page = match st.page {
                                PageId::Browse => PageId::Updates,
                                PageId::Updates => PageId::Extras,
                                PageId::Extras => PageId::Sources,
                                _ => PageId::Browse,
                            };
                            if st.page == PageId::Updates {
                                st.ensure_updates_loaded();
                            }
                            st.scroll_y = 0;
                            need_redraw = true;
                        }
                        XK_LEFT => {
                            if st.page == PageId::Browse && st.search_focused {
                                st.search_move_left(shift);
                                need_redraw = true;
                            }
                        }
                        XK_RIGHT => {
                            if st.page == PageId::Browse && st.search_focused {
                                st.search_move_right(shift);
                                need_redraw = true;
                            }
                        }
                        _ if st.page == PageId::Browse && st.search_focused && typed.is_none() && raw_ks == XK_KP_LEFT => {
                            st.search_move_left(shift);
                            need_redraw = true;
                        }
                        _ if st.page == PageId::Browse && st.search_focused && typed.is_none() && raw_ks == XK_KP_RIGHT => {
                            st.search_move_right(shift);
                            need_redraw = true;
                        }
                        _ if st.page == PageId::Browse && st.search_focused && typed.is_none() && raw_ks == XK_KP_HOME => {
                            st.search_move_cursor(0, shift);
                            need_redraw = true;
                        }
                        _ if st.page == PageId::Browse && st.search_focused && typed.is_none() && raw_ks == XK_KP_END => {
                            let end = char_len(&st.search_text);
                            st.search_move_cursor(end, shift);
                            need_redraw = true;
                        }
                        _ if st.page == PageId::Browse && st.search_focused && typed.is_none() && raw_ks == XK_KP_DELETE => {
                            if st.search_delete_forward() {
                                st.run_live_filter();
                            }
                            need_redraw = true;
                        }
                        _ => {
                            if let (PageId::Browse, Some(ch)) = (st.page, typed) {
                                st.search_focused = true;
                                st.search_insert_char(ch);
                                st.run_live_filter();
                                need_redraw = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if need_redraw && running {
            hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, scale);
            let _ = surf.present(&conn, win.window, win.gc, screen.root_depth);
            let _ = conn.flush();
        }
        if !running || STOP.load(Ordering::SeqCst) {
            break;
        }

        // Sleep until something happens: X11 events, the background wake pipe, the theme
        // inotify fd, or the IPC listener / clients. The only timed wakeups left are the progress
        // animation (16 ms) and, without inotify, the theme fallback poll: idle CPU stays at 0.
        let mut pfds: Vec<libc::pollfd> = vec![libc::pollfd { fd: xfd, events: libc::POLLIN, revents: 0 }];
        if wake_fd >= 0 {
            pfds.push(libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 });
        }
        let watch_idx = theme_watcher.as_ref().map(|w| {
            pfds.push(libc::pollfd { fd: w.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            pfds.len() - 1
        });
        let mut ipc_clients = false;
        if let Some(ref srv) = ipc_server {
            pfds.push(libc::pollfd { fd: srv.listener_fd(), events: libc::POLLIN, revents: 0 });
            for cfd in srv.client_fds() {
                ipc_clients = true;
                pfds.push(libc::pollfd { fd: cfd, events: libc::POLLIN, revents: 0 });
            }
        }
        // X11 events already read into x11rb's queue never make the socket readable again.
        let timeout_ms = if !running {
            0
        } else if let Ok(Some(ev)) = conn.poll_for_event() {
            pending_ev = Some(ev);
            0
        } else {
            idle_poll_timeout_ms(st.is_progress_animating(), theme_watcher.is_none(), ipc_clients)
        };
        // SAFETY: `pfds` is a live array of `pfds.len()` initialised pollfd entries.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc > 0 {
            if let (Some(i), Some(w)) = (watch_idx, theme_watcher.as_mut()) {
                if pfds[i].revents != 0 && !w.drain_changes().is_empty() {
                    theme_dirty = true;
                }
            }
        }
    }

    // Persist outer window geometry cleanly on close
    if !opts.standalone && opts.shot.is_none() {
        if let Some(ref gs) = geom_store {
            if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window) {
                let _ = gs.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
            }
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    0
}

#[allow(clippy::too_many_arguments)]
fn show_about(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
) {
    let mut repaint = || {
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };
    dialogs::show_about_dialog(
        conn,
        screen_num,
        win,
        text,
        scale,
        light,
        &AboutInfo {
            app_name: "App Installer",
            version: "0.2.0 (Rust Native)",
            summary: "Instant native NFUA OS App Store & Package Installer with zero-copy dpkg/APT parsing, curated catalog, Flatpak, .deb/AppImage, and R39 APT 3.0 solver3 auto-refresh.",
            bullets: &[
                "Sub-20 ms cold open via zero-copy mmap /var/lib/dpkg/status",
                "ArtCraft Early Alpha, WinBoat (R7), DaVinci Resolve (R8), Gaming & Essentials",
                "R39 APT 3.0 solver3 auto-update retry + un-truncated conflict diagnostics",
                "Drag-and-drop .deb & .AppImage inspection with SHA-256 verification",
            ],
            shortcuts: &[
                ("Ctrl+F", "Focus search box"),
                ("F5", "Reload installed package state"),
                ("Tab", "Switch sidebar page"),
                ("Esc", "Close details / clear search / quit"),
                ("F1", "Show this About dialog"),
            ],
            footer: "NFUA OS — Native Rust Desktop",
        },
        &mut repaint,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- Batch-2 manual-QA regressions -------------------------------------------------

    /// Two keycodes (min 10), 4 columns: [us lower, us upper, ua lower, ua upper], like `us,ua`.
    fn us_ua_keymap() -> CoreKeymap {
        CoreKeymap::from_parts(
            10,
            4,
            vec![
                0x0061, 0x0041, 0x06c6, 0x06e6, // a A ф Ф
                0x0020, 0x0020, 0x0020, 0x0020, // space
            ],
        )
    }

    #[test]
    fn qa_ukrainian_letters_reach_the_search_box() {
        // Before: only ASCII keysyms 0x20..=0x7e were accepted, so the Ukrainian layout typed
        // nothing at all into the search box or the path prompt.
        let km = us_ua_keymap();
        let ua = 1u16 << 13;
        assert_eq!(typed_char(&km, xkb::DEFAULT_LEVEL3_MASK, 10, 0), Some('a'));
        assert_eq!(typed_char(&km, xkb::DEFAULT_LEVEL3_MASK, 10, 1), Some('A'));
        assert_eq!(typed_char(&km, xkb::DEFAULT_LEVEL3_MASK, 10, ua), Some('ф'));
        assert_eq!(typed_char(&km, xkb::DEFAULT_LEVEL3_MASK, 10, ua | 1), Some('Ф'));
        assert_eq!(typed_char(&km, xkb::DEFAULT_LEVEL3_MASK, 10, ua | 2), Some('Ф'), "Caps Lock");
        assert_eq!(typed_char(&km, xkb::DEFAULT_LEVEL3_MASK, 11, ua), Some(' '));
        // Single Ukrainian layout with Unicode keysyms (ґ, ї) as some keymaps ship them.
        let single = CoreKeymap::from_parts(10, 2, vec![0x0100_0491, 0x0100_0490, 0x06a7, 0x06b7]);
        assert_eq!(typed_char(&single, xkb::DEFAULT_LEVEL3_MASK, 10, 0), Some('ґ'));
        assert_eq!(typed_char(&single, xkb::DEFAULT_LEVEL3_MASK, 10, 1), Some('Ґ'));
        assert_eq!(typed_char(&single, xkb::DEFAULT_LEVEL3_MASK, 11, 0), Some('ї'));
        assert_eq!(typed_char(&single, xkb::DEFAULT_LEVEL3_MASK, 11, 1), Some('Ї'));
        // Function keys never become text.
        let fkeys = CoreKeymap::from_parts(10, 1, vec![0xff0d, 0xff08, 0xff1b]);
        for kc in 10..13 {
            assert_eq!(typed_char(&fkeys, xkb::DEFAULT_LEVEL3_MASK, kc, 0), None);
        }
        // Backspace removes a whole Cyrillic char, not a byte.
        let mut q = String::from("Відео");
        q.pop();
        assert_eq!(q, "Віде");
    }

    #[test]
    fn qa_long_tokens_wrap_instead_of_being_clipped() {
        // 10 px per char, 200 px line = 20 chars.
        let measure = |t: &str| t.chars().count() as i32 * 10;
        let host = "launcher-public-service-prod06.ol.example.com";
        let parts = break_long_word(host, 200, measure);
        assert!(parts.len() >= 3, "{parts:?}");
        assert_eq!(parts.concat(), host, "no character may be lost");
        for p in &parts {
            assert!(measure(p) <= 200, "{p:?} overflows");
        }
        // Breaks after a separator in the second half of a piece when one is there.
        assert!(parts[0].ends_with('-') || parts[0].ends_with('.'), "{parts:?}");
        // No separators at all: hard break by width, still lossless.
        let blob = "x".repeat(55);
        let parts = break_long_word(&blob, 200, measure);
        assert_eq!(parts.iter().map(String::len).collect::<Vec<_>>(), vec![20, 20, 15]);
        // Narrower than one char: one char per piece, the loop still ends.
        let parts = break_long_word("abc", 5, measure);
        assert_eq!(parts, vec!["a", "b", "c"]);
        // Fits already: untouched.
        assert_eq!(break_long_word("short", 200, measure), vec!["short"]);
    }

    #[test]
    fn qa_search_footer_counts_only_rows_the_source_filter_shows() {
        // Before: Flathub filter + Enter search for "lutris" showed 1 row under "2 results".
        assert_eq!(
            search_status_text("lutris", true, 1, 1, SourceFilter::Flathub),
            "1 result for \u{201c}lutris\u{201d} (1 more hidden by the Flathub filter)."
        );
        assert_eq!(
            search_status_text("lutris", true, 2, 0, SourceFilter::All),
            "2 results for \u{201c}lutris\u{201d}."
        );
        assert_eq!(
            search_status_text("zzz", true, 0, 0, SourceFilter::All),
            "Nothing found for \u{201c}zzz\u{201d}."
        );
        assert!(search_status_text("obs", false, 1, 0, SourceFilter::All).starts_with("1 app matching"));
        assert!(search_status_text("obs", false, 0, 1, SourceFilter::Official)
            .starts_with("0 apps matching \u{201c}obs\u{201d} (1 more hidden by the Official filter)"));
        // Archive packages from a full search only belong under All / Archive.
        assert!(SourceFilter::All.shows_archive_packages());
        assert!(SourceFilter::Archive.shows_archive_packages());
        assert!(!SourceFilter::Official.shows_archive_packages());
        assert!(!SourceFilter::Flathub.shows_archive_packages());
        assert_eq!(plural(1, "app", "apps"), "1 app");
        assert_eq!(plural(0, "app", "apps"), "0 apps");
    }

    #[test]
    fn qa_search_state_respects_the_source_filter() {
        let opts = LaunchOpts {
            page: PageId::Browse,
            initial_category: None,
            initial_entry: None,
            initial_package: None,
            initial_search: None,
            initial_select: Vec::new(),
            initial_file: None,
            install_ge_proton: false,
            shot: None,
            shot_demo: None,
            standalone: true,
            cfg_path: std::env::temp_dir().join("nfua-install-qa-filter-cfg.json"),
            sock_path: std::env::temp_dir().join("nfua-install-qa-filter.sock"),
            keys: crate::build_key_table(),
        };
        let mut st = AppState::new(&opts, 2.0);
        st.search_text = "lutris".to_string();
        st.run_live_filter();
        st.search_full = true;
        st.search_apt_rows = vec![("lutris".into(), "game manager".into(), None)];
        st.refresh_search_status();
        let all_shown = st.visible_search_keys().len() + st.visible_apt_row_count();
        assert!(all_shown >= 2, "curated Lutris + archive row: {all_shown}");
        assert!(!st.status_note.contains("hidden"), "{}", st.status_note);

        st.source_filter = SourceFilter::Flathub;
        st.refresh_search_status();
        assert_eq!(st.visible_apt_row_count(), 0);
        for k in st.visible_search_keys() {
            assert!(st.catalog.get(&k).is_some_and(|it| SourceFilter::Flathub.matches(it)), "{k}");
        }
        assert!(st.status_note.contains("hidden by the Flathub filter"), "{}", st.status_note);
        // Host catalogs differ (some add Flathub hits), so compare with what is really visible.
        let shown = st.visible_search_keys().len();
        let expect = format!("{} for", plural(shown, "result", "results"));
        assert!(st.status_note.starts_with(&expect), "{} vs {expect}", st.status_note);
    }

    #[test]
    fn qa_home_paths_are_shown_with_a_tilde() {
        let home = Path::new("/home/someone");
        assert_eq!(display_path_with_home(Path::new("/home/someone/Applications"), home), "~/Applications");
        assert_eq!(display_path_with_home(Path::new("/home/someone"), home), "~");
        assert_eq!(
            display_path_with_home(Path::new("/home/someone2/Applications"), home),
            "/home/someone2/Applications",
            "a sibling account with a common prefix is not the home folder"
        );
        assert_eq!(display_path_with_home(Path::new("/opt/x"), home), "/opt/x");
        assert_eq!(display_path_with_home(Path::new("/opt/x"), Path::new("/")), "/opt/x");
        // The live helper never prints the real home folder.
        let real = paths::home_dir().join("Applications");
        assert_eq!(display_path(&real), "~/Applications");
    }

    #[test]
    fn extreme_accents_keep_controls_visible() {
        let accents = [
            (0xff, 0xff, 0xff),
            (0x00, 0x00, 0x00),
            (0xff, 0xff, 0x00),
            (0x00, 0x00, 0x80),
            (0x80, 0x80, 0x80),
            (0x00, 0x78, 0xd7),
        ];
        for dark in [false, true] {
            for accent in accents {
                let pal = Palette::from_theme(dark, accent);
                for bg in [pal.card, pal.canvas, pal.sidebar, pal.field, pal.icon_tile] {
                    let c = theme::contrast_ratio_rgb(pal.accent, bg);
                    assert!(c >= 3.5, "dark={dark} accent={accent:?} on {bg:?}: {c:.2}");
                }
                for fill in [pal.accent, pal.accent_hover] {
                    let c = theme::contrast_ratio_rgb(theme::contrast_ink(fill), fill);
                    assert!(c >= 4.0, "label on {fill:?}: {c:.2}");
                }
                // The label must not switch between black and white while hovering.
                assert_eq!(
                    theme::contrast_ink(pal.accent),
                    theme::contrast_ink(pal.accent_hover)
                );
                assert!(theme::contrast_ratio_rgb(pal.accent_hover, pal.card) >= 3.0);
                let (bg, fg) = source_badge_colors(&pal, "Official");
                assert!(theme::contrast_ratio_rgb(fg, bg) >= 4.5, "Official badge {accent:?}");
            }
        }
    }

    #[test]
    fn white_on_light_and_black_on_dark_are_replaced_but_default_accent_is_kept() {
        assert_ne!(Palette::from_theme(false, (255, 255, 255)).accent, (255, 255, 255));
        assert_ne!(Palette::from_theme(true, (0, 0, 0)).accent, (0, 0, 0));
        for dark in [false, true] {
            assert_eq!(Palette::from_theme(dark, (0, 0x78, 0xd7)).accent, (0, 0x78, 0xd7));
        }
    }

    // ---- Wave 2 diamond regressions ----------------------------------------------------

    #[test]
    fn diamond_idle_loop_sleeps_until_an_fd_fires() {
        // Before: the main loop woke every 40 ms even with nothing to do.
        assert_eq!(idle_poll_timeout_ms(false, false, false), -1, "idle = block in poll(2)");
        assert_eq!(idle_poll_timeout_ms(true, false, false), 16, "progress / spinner animation");
        assert_eq!(idle_poll_timeout_ms(true, true, true), 16, "animation wins");
        assert_eq!(idle_poll_timeout_ms(false, false, true), 100, "IPC client idle expiry");
        assert_eq!(idle_poll_timeout_ms(false, true, false), 400, "theme poll without inotify");
    }

    #[test]
    fn diamond_shared_xkb_keymap_types_altgr_and_custom_level3_modifier() {
        // `us,ua` with group 2's third level packed into columns 4/5: AltGr+г = ґ.
        let km = CoreKeymap::from_parts(10, 6, vec![0x75, 0x55, 0x06c7, 0x06e7, 0x06ad, 0x06bd]);
        let ua = 1u16 << 13;
        let mod5 = xkb::DEFAULT_LEVEL3_MASK;
        assert_eq!(typed_char(&km, mod5, 10, ua | mod5), Some('ґ'));
        assert_eq!(typed_char(&km, mod5, 10, ua | mod5 | 1), Some('Ґ'));
        assert_eq!(typed_char(&km, mod5, 10, ua), Some('г'));
        assert_eq!(typed_char(&km, mod5, 10, 0), Some('u'));
        // AltGr bound to Mod3 by the modifier map: Mod5 alone no longer selects level 3.
        let mod3 = 1u16 << 5;
        assert_eq!(typed_char(&km, mod3, 10, ua | mod3), Some('ґ'));
        assert_eq!(typed_char(&km, mod3, 10, ua | mod5), Some('г'));
        // Unknown / out-of-range keycodes never panic and never type.
        assert_eq!(typed_char(&km, mod5, 0, 0), None);
        assert_eq!(typed_char(&km, mod5, 255, 0), None);
        assert_eq!(typed_char(&CoreKeymap::default(), mod5, 10, 0), None);
    }

    #[test]
    fn diamond_safety_gate_survives_non_utf8_environment() {
        use std::os::unix::ffi::OsStrExt;
        // `env::vars()` panicked on a non-UTF-8 value; the gate must still answer (and stay on).
        std::env::set_var("NFUA_DIAMOND_INSTALL_BYTES", std::ffi::OsStr::from_bytes(b"\xff\xfe"));
        std::env::set_var(std::ffi::OsStr::from_bytes(b"CLAUDE_DIAMOND_\xff"), "1");
        assert!(aptplan::is_automation_session());
        std::env::remove_var("NFUA_DIAMOND_INSTALL_BYTES");
        std::env::remove_var(std::ffi::OsStr::from_bytes(b"CLAUDE_DIAMOND_\xff"));
    }

    #[test]
    fn diamond_fire_and_forget_helpers_are_reaped_or_fail_cleanly() {
        assert!(!spawn_reaped(Command::new("/nonexistent/nfua-diamond-helper").stdin(Stdio::null())));
        assert!(spawn_reaped(
            Command::new("true").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        ));
    }

    fn entry(security: bool) -> PlanEntry {
        PlanEntry {
            name: "pkg".into(),
            from: None,
            version: "1".into(),
            arch: "amd64".into(),
            origin: String::new(),
            security,
            purge: false,
        }
    }

    fn upgrade(name: &str, origin: &str, security: bool) -> PlanEntry {
        PlanEntry {
            name: name.into(),
            from: Some("2.41.3-3ubuntu2.2".into()),
            version: "2.41.3-3ubuntu2.4".into(),
            arch: "amd64".into(),
            origin: origin.into(),
            security,
            purge: false,
        }
    }

    /// What an old package list really prints: upgrade names, then APT gives up on a version
    /// that no configured source offers any more.
    const STALE_SIM: &str = "NOTE: This is only a simulation!\n\
        Reading package lists...\nBuilding dependency tree...\nCalculating upgrade...\n\
        The following packages will be upgraded:\n  eject fdisk\n\
        2 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.\n\
        E: Can't find a source to download version '2.41.3-3ubuntu2.4' of 'eject:amd64'\n";

    #[test]
    fn stale_package_list_is_a_calm_check_prompt_not_an_error() {
        let plan = aptplan::parse_simulation(STALE_SIM, 100);
        assert!(!plan.ok && plan.stale_cache);
        let view = updates_view(Some(&plan), Some(1_700_000_000));
        assert_eq!(view, UpdatesView::NeedsCheck);
        let (head, detail) = updates_hero_text(&view, "2026-12-02 09:00");
        assert_eq!(head, "Check for NFUA OS & system updates");
        assert!(detail.starts_with("Package list is out of date"), "{detail}");
        assert!(detail.contains("Last checked: 2026-12-02 09:00"));
        assert!(!detail.contains("Can't find a source"), "no raw APT text: {detail}");
        // The badge stays empty: nothing is known to be waiting yet.
        assert_eq!(plan.updates_waiting(), 0);

        // A real failure is still explained, in one calm line.
        let lock = aptplan::parse_simulation("E: Could not get lock /var/lib/dpkg/lock-frontend.\n", 100);
        assert!(!lock.stale_cache);
        let view = updates_view(Some(&lock), None);
        assert!(matches!(&view, UpdatesView::Failed(w) if w.starts_with("Could not get lock")));
        assert_eq!(updates_hero_text(&view, "never").0, "Couldn't read the package list");
    }

    #[test]
    fn updates_hero_covers_every_state_and_matches_the_badge() {
        assert_eq!(updates_view(None, None), UpdatesView::Loading);
        let mut plan = AptPlan { ok: true, ..AptPlan::default() };
        // Lists never fetched: invite a check rather than claim "up to date".
        assert_eq!(updates_view(Some(&plan), None), UpdatesView::NeedsCheck);
        let view = updates_view(Some(&plan), Some(1));
        assert_eq!(view, UpdatesView::UpToDate);
        assert_eq!(updates_hero_text(&view, "2026-12-05 10:00"), ("You're up to date".to_string(), "Last checked: 2026-12-05 10:00".to_string()));

        plan.upgrade = vec![entry(false); 42];
        plan.install = vec![entry(false); 4];
        plan.upgrade[0].security = true;
        plan.upgrade[1].name = "nfua-desktop".into();
        let view = updates_view(Some(&plan), Some(1));
        assert_eq!(view, UpdatesView::Available { total: plan.updates_waiting(), nfua: 1, security: 1, new: 4 });
        let (head, detail) = updates_hero_text(&view, "x");
        assert_eq!(head, "46 updates available");
        assert_eq!(detail, "1 update for NFUA OS \u{00b7} 1 security \u{00b7} 4 new packages \u{00b7} Last checked: x");
        // New packages alone still count, exactly like the badge.
        plan.upgrade.clear();
        plan.install.truncate(1);
        assert_eq!(updates_hero_text(&updates_view(Some(&plan), Some(1)), "x").0, "1 update available");
    }

    #[test]
    fn nfua_os_updates_are_grouped_first() {
        let plan = AptPlan {
            ok: true,
            upgrade: vec![
                upgrade("eject", "Ubuntu:26.04/resolute-updates", false),
                upgrade("nfua-wm", "NFUA:stable", false),
                upgrade("fdisk", "Ubuntu:26.04/resolute-security", true),
                upgrade("libnfua-shell", "NFUA OS:stable", false),
            ],
            ..AptPlan::default()
        };
        assert_eq!(
            update_rows(&plan),
            vec![
                UpdateRow::Heading(true, 2),
                UpdateRow::Item(1),
                UpdateRow::Item(3),
                UpdateRow::Heading(false, 2),
                UpdateRow::Item(0),
                UpdateRow::Item(2),
            ]
        );
        let only_system = AptPlan { upgrade: vec![upgrade("eject", "", false)], ..AptPlan::default() };
        assert_eq!(update_rows(&only_system), vec![UpdateRow::Heading(false, 1), UpdateRow::Item(0)]);
    }

    #[test]
    fn automatic_updates_summary_is_short() {
        let mut cfg = AutoConfig { enabled: false, ..Default::default() };
        assert_eq!(auto_updates_short(&cfg), "Automatic updates: Off");
        cfg.enabled = true;
        cfg.schedule = "daily".into();
        cfg.time = "03:00".into();
        cfg.what = "all".into();
        assert_eq!(auto_updates_short(&cfg), "Automatic updates: Daily at 03:00");
        cfg.what = "security".into();
        assert!(auto_updates_short(&cfg).ends_with(", security only"));
    }

    fn count(hits: &[HitRect], f: impl Fn(&HitAction) -> bool) -> usize {
        hits.iter().filter(|h| f(&h.action)).count()
    }

    /// Every Updates control is inside the page and no two of them overlap.
    fn assert_updates_controls_fit(hits: &[HitRect], left: i32, w: i32, h: i32, ctx: &str) {
        let page: Vec<&HitRect> = hits.iter().filter(|h| format!("{:?}", h.action).starts_with("Updates")).collect();
        for r in &page {
            assert!(r.x >= left && r.y >= 0 && r.x + r.w <= w && r.y + r.h <= h, "{ctx}: {:?} off page", r.action);
        }
        for (i, a) in page.iter().enumerate() {
            for b in &page[i + 1..] {
                let overlap = a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
                assert!(!overlap, "{ctx}: {:?} overlaps {:?}", a.action, b.action);
            }
        }
    }

    #[test]
    fn updates_page_states_render_cleanly_at_every_scale_and_theme() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut icons = AppIcons::new();
        let many: Vec<PlanEntry> = (0..30)
            .map(|i| {
                if i % 7 == 0 {
                    upgrade(&format!("nfua-module-{i}"), "NFUA:stable", false)
                } else {
                    upgrade(&format!("system-package-with-a-long-name-{i}"), "Ubuntu:26.04/resolute-updates", i % 5 == 0)
                }
            })
            .collect();
        let states: Vec<(&str, Option<AptPlan>, Option<u64>)> = vec![
            ("loading", None, Some(1)),
            ("stale", Some(aptplan::parse_simulation(STALE_SIM, 100)), Some(1)),
            ("up-to-date", Some(AptPlan { ok: true, ..AptPlan::default() }), Some(1)),
            ("available", Some(AptPlan { ok: true, upgrade: many, ..AptPlan::default() }), Some(1)),
        ];
        for dark in [true, false] {
            let pal = Palette::from_theme(dark, (0x00, 0x78, 0xd7));
            for scale in [1.0f32, 1.25, 1.5, 2.0] {
                for (win_w, win_h) in [(MIN_W, MIN_H), (DEFAULT_W, 692)] {
                    let tag = format!("upd{}{}{}", dark as u8, (scale * 100.0) as i32, win_w);
                    let mut st = AppState::new(&eula_opts(&tag), scale);
                    st.page = PageId::Updates;
                    st.updates_loaded = true;
                    st.rollback_sets.clear();
                    st.apt_history.clear();
                    st.mouse_x = -1;
                    st.mouse_y = -1;
                    let (sw, sh) = ((win_w as f32 * scale).round() as u32, (win_h as f32 * scale).round() as u32);
                    let mut surf = ShmSurface::new_offscreen(sw, sh);
                    for (name, plan, checked) in &states {
                        let ctx = format!("{name} dark={dark} scale={scale} win={win_w}x{win_h}");
                        st.updates_ticked = vec![true; plan.as_ref().map_or(0, |p| p.upgrade.len())];
                        st.updates_plan = plan.clone();
                        st.updates_checked_secs = *checked;
                        st.updates_scroll_y = 0;
                        let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, scale);

                        // Always: patch notes, gaming card, automatic updates, clean cache. No undo on a fresh system.
                        for a in [HitAction::UpdatesPatchNotes, HitAction::UpdatesGeProton, HitAction::UpdatesAuto, HitAction::UpdatesClean] {
                            assert!(has(&hits, a.clone()), "{ctx}: {a:?}");
                        }
                        assert!(!has(&hits, HitAction::UpdatesRollback), "{ctx}: undo hidden without history");
                        assert!(!has(&hits, HitAction::UpdatesSelected), "{ctx}: nothing unticked yet");
                        let rows = count(&hits, |a| matches!(a, HitAction::UpdatesTogglePkg(_)));
                        if *name == "available" {
                            assert!(has(&hits, HitAction::UpdatesAll), "{ctx}");
                            assert_eq!(count(&hits, |a| matches!(a, HitAction::UpdatesCheck)), 1, "{ctx}: one Re-check");
                            assert!(rows >= 2, "{ctx}: list shows rows ({rows})");
                            assert!(st.updates_max_scroll_y > 0, "{ctx}: 30 updates scroll");
                        } else {
                            // Idle: no table, no install button, one Check button (not while loading).
                            assert_eq!(rows, 0, "{ctx}: no empty spreadsheet");
                            assert!(!has(&hits, HitAction::UpdatesAll), "{ctx}");
                            assert_eq!(has(&hits, HitAction::UpdatesCheck), *name != "loading", "{ctx}");
                            assert_eq!(st.updates_max_scroll_y, 0);
                        }

                        let side = (SIDEBAR_W as f32 * scale).round() as i32;
                        assert_updates_controls_fit(&hits, side, sw as i32, sh as i32, &ctx);

                        // No red anywhere on the page, even for the stale package list.
                        let pix = surf.pixels();
                        let stride = sw as usize * 4;
                        let mut red = 0;
                        for y in 0..sh as usize {
                            for x in side as usize..sw as usize {
                                let o = y * stride + x * 4;
                                if (pix[o + 2], pix[o + 1], pix[o]) == pal.critical {
                                    red += 1;
                                }
                            }
                        }
                        assert_eq!(red, 0, "{ctx}: no red on the Updates page");

                        if *name == "available" {
                            // Untick one: the secondary "Update selected" appears beside the list.
                            st.updates_ticked[0] = false;
                            let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, scale);
                            assert!(has(&hits, HitAction::UpdatesSelected), "{ctx}: partial selection");
                            st.updates_ticked.iter_mut().for_each(|t| *t = false);
                            let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, scale);
                            assert!(!has(&hits, HitAction::UpdatesSelected), "{ctx}: nothing to update selectively");
                            assert!(has(&hits, HitAction::UpdatesAll));
                        }
                        // With history, Undo joins the bottom bar without overlapping anything.
                        st.apt_history = vec![rollback::AptHistoryEntry {
                            start_date: "2026-12-01  10:00:00".into(),
                            end_date: "2026-12-01  10:01:00".into(),
                            commandline: "apt-get upgrade".into(),
                            requested_by: String::new(),
                            install: Vec::new(),
                            upgrade: Vec::new(),
                            downgrade: Vec::new(),
                            remove: Vec::new(),
                            purge: Vec::new(),
                            error: None,
                        }];
                        let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, scale);
                        assert!(has(&hits, HitAction::UpdatesRollback), "{ctx}: undo offered");
                        assert_updates_controls_fit(&hits, side, sw as i32, sh as i32, &ctx);
                        st.apt_history.clear();
                    }
                }
            }
        }
    }

    // ---- Publisher licence (EULA) reader -----------------------------------------------

    fn eula_opts(tag: &str) -> LaunchOpts {
        LaunchOpts {
            page: PageId::Browse,
            initial_category: None,
            initial_entry: None,
            initial_package: None,
            initial_search: None,
            initial_select: Vec::new(),
            initial_file: None,
            install_ge_proton: false,
            shot: None,
            shot_demo: None,
            standalone: true,
            cfg_path: std::env::temp_dir().join(format!("nfua-install-eula-{tag}-cfg.json")),
            sock_path: std::env::temp_dir().join(format!("nfua-install-eula-{tag}.sock")),
            keys: crate::build_key_table(),
        }
    }

    /// A long, plain licence in debconf form (no real publisher's wording).
    fn sample_doc() -> licence::EulaDoc {
        let mut text = String::new();
        for i in 1..=24 {
            text.push_str(&format!(
                "{i}. SECTION {i}. The publisher grants you a licence to use the example fonts on this \
                 computer. You may not sell them on their own. This paragraph is long enough to wrap.\n\n"
            ));
        }
        licence::EulaDoc {
            package: "ttf-mscorefonts-installer".into(),
            title: "EXAMPLE FONTS END-USER LICENSE AGREEMENT".into(),
            text,
            source: "a test".into(),
        }
    }

    fn licence_modal(state: EulaState) -> ModalState {
        ModalState {
            title: "Confirm changes".into(),
            heading: "These changes will be made to this PC:".into(),
            kind: ModalKind::Confirm {
                lines: vec![
                    ModalLine::header("Will be installed (1):", false),
                    ModalLine::pkg("ttf-mscorefonts-installer", "3.8", false),
                    ModalLine::header("Publisher licence:", false),
                    ModalLine::plain("Read the End-User License Agreement below.", false),
                ],
                needs_red_tick: true,
                red_ticked: false,
                is_error_only: false,
                confirm_label: "Continue".into(),
                pending_req: Some(Box::new(PlanRequest {
                    op: "install".into(),
                    packages: vec!["ttf-mscorefonts-installer".into()],
                    licence_accepted: true,
                    ..Default::default()
                })),
                app_label: "Classic web fonts".into(),
                cleanup_dir: None,
                followup: PendingFollowup::None,
                scroll: 0,
                max_scroll: 0,
                eula: Some(Box::new(EulaView { package: "ttf-mscorefonts-installer".into(), state, scroll: 0, max_scroll: 0 })),
            },
        }
    }

    fn has(hits: &[HitRect], a: HitAction) -> bool {
        hits.iter().any(|h| format!("{:?}", h.action) == format!("{a:?}"))
    }

    #[test]
    fn eula_text_is_shown_scrollable_and_gates_the_tick() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut icons = AppIcons::new();
        for (scale, dark) in [(1.0f32, true), (2.0, false)] {
            let pal = Palette::from_theme(dark, (0x00, 0x78, 0xd7));
            let mut st = AppState::new(&eula_opts(&format!("gate{scale}")), scale);
            let (sw, sh) = ((1280.0 * scale) as u32, (860.0 * scale) as u32);
            let mut surf = ShmSurface::new_offscreen(sw, sh);

            // Loading: nothing to read yet, so the box cannot be ticked and Continue is off.
            st.modal = Some(licence_modal(EulaState::Loading));
            let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, scale);
            assert!(!has(&hits, HitAction::ModalRedTick), "no tick while the text is loading");
            assert!(!has(&hits, HitAction::ModalConfirm));
            if let Some(ModalState { kind: ModalKind::Confirm { lines, pending_req, eula, .. }, .. }) = &st.modal {
                assert_eq!(tick_label(pending_req.as_deref(), lines, eula.as_deref()), licence::TICK_TEXT_LOADING);
            }

            // The text arrives: shown in its own scrollable reader, tick enabled.
            st.bg_tx.send(BgEvent::EulaLoaded { package: "ttf-mscorefonts-installer".into(), result: Ok(sample_doc()) }).unwrap();
            assert!(st.poll_bg_events());
            let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, scale);
            assert!(has(&hits, HitAction::ModalRedTick), "tick once the text is there");
            let er = st.eula_rect;
            assert!(er.w > (400.0 * scale) as i32 && er.h > (200.0 * scale) as i32, "a roomy reader: {er:?}");
            assert!(er.y + er.h <= sh as i32 && er.x + er.w <= sw as i32);
            assert!(st.scrollbars.iter().any(|g| g.target == ScrollTarget::ModalEula), "the long text scrolls");
            let Some(ModalState { kind: ModalKind::Confirm { lines, pending_req, eula: Some(e), .. }, .. }) = &st.modal else {
                panic!("confirm modal")
            };
            assert!(e.max_scroll > 0);
            assert_eq!(tick_label(pending_req.as_deref(), lines, Some(e)), licence::TICK_TEXT);
            // Calm reader: text drawn, but no glaring red inside it.
            let pix = surf.pixels();
            let stride = sw as usize * 4;
            let (mut inked, mut red) = (0, 0);
            for y in er.y + 4..er.y + er.h - 4 {
                for x in er.x + 4..er.x + er.w - 24 {
                    let o = y as usize * stride + x as usize * 4;
                    let c = (pix[o + 2], pix[o + 1], pix[o]);
                    if c != pal.field {
                        inked += 1;
                    }
                    if c == pal.critical {
                        red += 1;
                    }
                }
            }
            assert!(inked > 2000, "licence text is drawn ({inked} px)");
            assert_eq!(red, 0, "no red text in the licence reader");
            // Wheel over the reader scrolls the reader (set_scroll clamps to its range).
            st.set_scroll(ScrollTarget::ModalEula, 10_000);
            let max = st.get_scroll(ScrollTarget::ModalEula);
            assert!(max > 0);
            st.set_scroll(ScrollTarget::ModalEula, -5);
            assert_eq!(st.get_scroll(ScrollTarget::ModalEula), 0);

            // Could not be read before set-up: the tick means "ask me when the package shows it".
            st.modal = Some(licence_modal(EulaState::Loading));
            st.bg_tx.send(BgEvent::EulaLoaded { package: "ttf-mscorefonts-installer".into(), result: Err("no source".into()) }).unwrap();
            st.poll_bg_events();
            let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, scale);
            assert!(has(&hits, HitAction::ModalRedTick));
            let Some(ModalState { kind: ModalKind::Confirm { lines, pending_req, eula: Some(e), .. }, .. }) = &st.modal else {
                panic!("confirm modal")
            };
            assert_eq!(tick_label(pending_req.as_deref(), lines, Some(e)), licence::TICK_TEXT_ASK_LIVE);
            let mut req = (**pending_req.as_ref().unwrap()).clone();
            licence::apply_tick(&mut req, licence_tick_state(e));
            assert!(req.licence_ask_live && !req.licence_accepted, "nothing accepted unseen");
            assert_eq!(licence::LicenceMode::of(&req), licence::LicenceMode::AskWhenShown);
            assert!(licence::wants_debconf(&req));
        }
    }

    #[test]
    fn eula_for_another_package_does_not_replace_the_text() {
        let mut st = AppState::new(&eula_opts("other"), 1.0);
        st.modal = Some(licence_modal(EulaState::Loading));
        st.bg_tx.send(BgEvent::EulaLoaded { package: "other-package".into(), result: Ok(sample_doc()) }).unwrap();
        st.poll_bg_events();
        let Some(ModalState { kind: ModalKind::Confirm { eula: Some(e), .. }, .. }) = &st.modal else {
            panic!("confirm modal");
        };
        assert!(matches!(e.state, EulaState::Loading));
    }

    #[test]
    fn active_job_keeps_cancel_through_dpkg_and_can_retry_failed_cancel() {
        let mut st = AppState::new(&eula_opts("mirror"), 1.0);
        let job_id = st.alloc_job_id();
        st.bg_tx.send(BgEvent::AttachJob { job_id, token: "active".into() }).unwrap();
        for phase in ["download", "install", "done", "install"] {
            st.bg_tx.send(BgEvent::Progress {
                job_id, phase: phase.into(), pct: Some(45.0), status: "Setting up".into(),
            }).unwrap();
            st.poll_bg_events();
            assert!(matches!(&st.modal, Some(ModalState { kind: ModalKind::Progress {
                cancellable: true, cancel_token: Some(t), ..
            }, .. }) if t == "active"));
        }
        st.cancel_or_close_modal();
        let Some(ModalState { kind: ModalKind::Progress { confirm_cancel: true, cancellable, .. }, .. }) =
            &mut st.modal else { panic!("no cancel confirmation") };
        *cancellable = false;
        st.bg_tx.send(BgEvent::CancelFailed { job_id, token: "active".into() }).unwrap();
        st.poll_bg_events();
        assert!(matches!(st.modal, Some(ModalState { kind: ModalKind::Progress { cancellable: true, .. }, .. })));
    }

    #[test]
    fn live_licence_prompt_needs_the_tick_and_answers_the_job() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut icons = AppIcons::new();
        let pal = Palette::from_theme(true, (0x00, 0x78, 0xd7));
        let mut st = AppState::new(&eula_opts("live"), 2.0);
        let mut surf = ShmSurface::new_offscreen(2560, 1720);
        let (tx, rx) = mpsc::channel();
        st.active_job_id = 7;
        st.bg_tx.send(BgEvent::LicencePrompt { job_id: 7, doc: sample_doc(), reply: tx }).unwrap();
        st.poll_bg_events();
        assert!(st.licence_prompt.is_some());
        let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, 2.0);
        assert!(has(&hits, HitAction::LicenceTick) && has(&hits, HitAction::LicenceDecline));
        assert!(!has(&hits, HitAction::LicenceAccept), "Accept only after the tick");
        assert!(st.scrollbars.iter().any(|g| g.target == ScrollTarget::LicencePrompt));
        assert!(hits.iter().all(|h| matches!(
            h.action,
            HitAction::LicenceTick | HitAction::LicenceAccept | HitAction::LicenceDecline
        )), "nothing under the prompt can be clicked");
        st.licence_prompt.as_mut().unwrap().ticked = true;
        let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, 2.0);
        assert!(has(&hits, HitAction::LicenceAccept));
        st.answer_licence_prompt(true);
        assert!(rx.recv().unwrap());
        assert!(st.licence_prompt.is_none());

        // Declined, or accepted without the tick, answers false; a finished job drops the prompt.
        for ticked in [false, true] {
            let (tx, rx) = mpsc::channel();
            st.licence_prompt = Some(LicencePrompt { job_id: 7, doc: sample_doc(), ticked, scroll: 0, max_scroll: 0, reply: tx });
            st.answer_licence_prompt(!ticked);
            assert!(!rx.recv().unwrap());
        }
        let (tx, rx) = mpsc::channel();
        st.licence_prompt = Some(LicencePrompt { job_id: 7, doc: sample_doc(), ticked: true, scroll: 0, max_scroll: 0, reply: tx });
        st.licence_prompt = None;
        assert!(rx.recv().is_err(), "a dropped prompt reads as declined in the job");
        // A prompt for a job that is no longer the active one is declined at once.
        let (tx, rx) = mpsc::channel();
        st.bg_tx.send(BgEvent::LicencePrompt { job_id: 99, doc: sample_doc(), reply: tx }).unwrap();
        st.poll_bg_events();
        assert!(st.licence_prompt.is_none() && rx.recv().is_err());
    }

    #[test]
    fn uk_hidpi_sidebar_buttons_and_extras_pills_never_clip() {
        struct LocaleGuard(String);
        impl Drop for LocaleGuard {
            fn drop(&mut self) {
                let _ = i18n::set_active_locale(&self.0);
            }
        }
        let _guard = LocaleGuard(i18n::active_locale());
        let _ = i18n::set_active_locale("uk");
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut icons = AppIcons::new();
        let pal = Palette::from_theme(true, (0x00, 0x78, 0xd7));

        for scale in [1.0_f32, 2.0_f32] {
            let s = |v: i32| ((v as f32) * scale).round() as i32;
            // P0 #3: Sidebar title "Установник програм" fits without elision
            let sb_w = s(SIDEBAR_W);
            let title_x = s(12) + s(22) + s(9);
            let title_max_w = sb_w - title_x - s(8);
            let app_title = i18n::tr("App Installer");
            assert_eq!(
                elide_text(&mut text, app_title, pt(11.0), scale, FontRole::UiBold, title_max_w),
                app_title,
                "sidebar title must not clip or elide at {scale}x (avail={title_max_w})"
            );

            // P0 #2: Browse card action pill buttons ("Установлено" / "Встановити" / "Налаштувати") fit without truncation
            let cw = s(376);
            for (raw_lbl, kind) in [
                ("Installed", PillKind::Installed),
                ("Install", PillKind::Primary),
                ("Set up", PillKind::Secondary),
            ] {
                let tr_lbl = strings::tr_dyn(raw_lbl);
                let check_extra = if matches!(kind, PillKind::Installed | PillKind::Working) { s(18) } else { 0 };
                let btn_tw = text.measure_width(&tr_lbl, pt(8.5), scale, FontRole::UiBold);
                let btn_w = (btn_tw + check_extra + s(24))
                    .clamp(s(74), s(140))
                    .min((cw * 2 / 5).max(s(66)));
                let icon_sz = if kind == PillKind::Installed { s(12) } else { 0 };
                let icon_gap = if icon_sz > 0 { s(5) } else { 0 };
                let max_lbl_w = (btn_w - icon_sz - icon_gap - s(12)).max(s(24));
                assert_eq!(
                    elide_text(&mut text, &tr_lbl, pt(8.5), scale, FontRole::UiBold, max_lbl_w),
                    tr_lbl.as_ref(),
                    "Browse card button {tr_lbl:?} truncated at {scale}x (btn_w={btn_w}, max_lbl_w={max_lbl_w})"
                );
            }

            // P0 #1: Extras state pill ("встановлено") measured on translated label stays inside card right border
            let card_w = s(400);
            let state_tr = strings::tr_dyn("installed");
            let sw = text.measure_width(&state_tr, pt(7.8), scale, FontRole::UiBold) + s(14);
            let sx = card_w - sw - s(10);
            assert!(sx + sw <= card_w - s(10), "Extras pill overflows card right edge at {scale}x");

            // Full offscreen render of all pages in UK stays within surface bounds
            let w = (DEFAULT_W as f32 * scale).round() as u32;
            let h = (DEFAULT_H as f32 * scale).round() as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            let mut st = AppState::new(&eula_opts("uk-hidpi"), scale);
            for page in [PageId::Browse, PageId::Updates, PageId::Extras, PageId::Sources] {
                st.page = page;
                let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, scale);
                for hr in &hits {
                    assert!(
                        hr.x >= 0 && hr.x + hr.w <= w as i32 && hr.y >= 0 && hr.y + hr.h <= h as i32,
                        "hit {:?} out of bounds on {:?} @ {scale}x: {hr:?}",
                        hr.action,
                        page
                    );
                }
            }
        }
    }

    #[test]
    fn ux_bundle_store_safety_confirmations_and_layout() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut icons = AppIcons::new();
        let pal = Palette::from_theme(true, (0x00, 0x78, 0xd7));
        let mut st = AppState::new(&eula_opts("ux-bundle"), 1.0);
        let mut surf = ShmSurface::new_offscreen(1024, 720);

        // 1. Progress modal: [Cancel] sits on the RIGHT (matching Confirm's [Cancel]),
        //    1st cancel arms confirm_cancel, 2nd actually cancels, and completed install offers Open.
        st.modal = Some(ModalState::progress("Installing Test", "Installing...", "Working...", None));
        assert!(st.is_job_running());
        let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, 1.0);
        let cancel_hr = hits.iter().find(|h| h.action == HitAction::ModalCancel).expect("Cancel hit");
        let details_hr = hits.iter().find(|h| h.action == HitAction::ModalToggleDetails).expect("Details hit");
        assert!(cancel_hr.x > details_hr.x + 200, "Cancel must be right-aligned");
        // 1st click arms confirmation without closing
        st.cancel_or_close_modal();
        assert!(st.is_job_running(), "1st Cancel click must arm confirmation, not kill job");
        assert!(matches!(
            st.modal,
            Some(ModalState { kind: ModalKind::Progress { confirm_cancel: true, .. }, .. })
        ));
        // 2nd click cancels
        st.cancel_or_close_modal();
        assert!(!st.is_job_running());

        // Completed install modal with open_app_key renders Open button
        st.modal = Some(ModalState {
            title: "Installing App".into(),
            heading: "Finished successfully.".into(),
            kind: ModalKind::Progress {
                status_line: "Done!".into(),
                progress_pct: Some(100.0),
                started_at: Instant::now(),
                cancellable: false,
                confirm_cancel: false,
                cancel_token: None,
                cancel_flag: None,
                finished: true,
                finished_ok: true,
                open_app_key: Some("entry:firefox".into()),
                show_details: false,
                log_lines: Vec::new(),
                log_scroll: 0,
                max_log_scroll: 0,
            },
        });
        let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, 1.0);
        assert!(has(&hits, HitAction::ModalOpenApp("entry:firefox".into())));
        assert!(has(&hits, HitAction::ModalCancel));
        st.modal = None;

        // 2. AppImage removal opens Confirm modal instead of deleting directly
        st.appimages = (0..6)
            .map(|i| dpkg::AppImageEntry {
                id: format!("ai-{i}"),
                name: format!("Tool {i}"),
                version: "1.0".into(),
                file: format!("/tmp/tool-{i}.AppImage"),
                update: None,
                icon: None,
                present: true,
            })
            .collect();
        st.page = PageId::Sources;
        st.sources_scroll_y = 200;
        let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, 1.0);
        let ai_hits = count(&hits, |a| matches!(a, HitAction::SourcesSelectAppImage(_)));
        assert!(ai_hits >= 5, "all 6 AppImages must render without .take(4) cap (got {ai_hits})");
        st.selected_appimage = Some(0);
        st.handle_appimage_remove();
        assert!(matches!(
            st.modal,
            Some(ModalState {
                kind: ModalKind::Confirm {
                    followup: PendingFollowup::AppImageRemove { .. },
                    ..
                },
                ..
            })
        ));
        st.modal = None;

        // 3. Narrow Browse width keeps Source Filter visible AND wraps all category chips onto 2nd row
        let mut narrow = ShmSurface::new_offscreen(620, 720);
        st.page = PageId::Browse;
        st.scroll_y = 320;
        st.max_scroll_y = 600;
        let hits = render_all(&mut narrow, &mut text, &mut icons, &mut st, &pal, 1.0);
        assert!(has(&hits, HitAction::SourceFilter(SourceFilter::All)), "Source filter must stay visible on narrow widths");
        let cat_hits: Vec<&HitRect> = hits.iter().filter(|h| matches!(h.action, HitAction::Category(_))).collect();
        assert_eq!(cat_hits.len(), BROWSE_CATS.len(), "all category chips must wrap, none dropped");
        assert!(cat_hits.iter().map(|h| h.y).collect::<std::collections::HashSet<_>>().len() >= 2, "chips must wrap onto >= 2 rows");
        assert!(has(&hits, HitAction::ScrollToTop), "Back to top pill must appear when scrolled down");

        // 4. Active-page keyboard scroll routes to Sources/Updates/Extras
        st.page = PageId::Sources;
        st.sources_scroll_y = 0;
        st.sources_max_scroll_y = 400;
        st.scroll_active_page(120);
        assert_eq!(st.sources_scroll_y, 120);
        st.scroll_active_page_to_edge(true);
        assert_eq!(st.sources_scroll_y, 400);
        st.scroll_active_page_to_edge(false);
        assert_eq!(st.sources_scroll_y, 0);
    }

    #[test]
    fn store_search_box_full_mouse_and_keyboard_editing() {
        let mut st = AppState::new(&eula_opts("search-edit"), 2.0);
        st.page = PageId::Browse;
        st.search_set_text("hello world".to_string());
        assert_eq!(st.search_cursor, 11);
        assert_eq!(st.search_selection(), None);

        // Hit-testing prefix widths (10px per char)
        let measure = |s: &str| s.chars().count() as i32 * 10;
        assert_eq!(hit_test_char_index(&st.search_text, 0, -4, measure), 0);
        assert_eq!(hit_test_char_index(&st.search_text, 0, 22, measure), 2);
        assert_eq!(hit_test_char_index(&st.search_text, 0, 27, measure), 3);
        assert_eq!(hit_test_char_index(&st.search_text, 0, 200, measure), 11);

        // Single click places caret, drag highlights range, double-click selects word, triple-click selects all
        let t0 = Instant::now();
        st.search_mouse_press(2, 100, 40, false, t0, 8);
        assert_eq!(st.search_cursor, 2);
        assert!(st.search_dragging);
        // Drag to char 5 -> selects "llo"
        st.search_cursor = 5;
        assert_eq!(st.search_selection(), Some((2, 5)));
        assert_eq!(st.search_selected_text().as_deref(), Some("llo"));
        st.search_dragging = false;

        // Double click at index 1 -> selects "hello"
        st.search_mouse_press(1, 101, 40, false, t0 + Duration::from_millis(120), 8);
        assert_eq!(st.search_selection(), Some((0, 5)));
        assert_eq!(st.search_selected_text().as_deref(), Some("hello"));

        // Triple click -> selects all
        st.search_mouse_press(1, 101, 40, false, t0 + Duration::from_millis(240), 8);
        assert_eq!(st.search_selection(), Some((0, 11)));
        assert_eq!(st.search_selected_text().as_deref(), Some("hello world"));

        // Typing replaces selection
        st.search_insert_str("photo");
        assert_eq!(st.search_text, "photo");
        assert_eq!(st.search_cursor, 5);
        assert_eq!(st.search_selection(), None);

        // Left/Right/Home/End with Shift selection + Delete/Backspace
        st.search_move_left(true);
        st.search_move_left(true);
        assert_eq!(st.search_selected_text().as_deref(), Some("to"));
        st.search_insert_char('s');
        assert_eq!(st.search_text, "phos");
        assert_eq!(st.search_cursor, 4);

        st.search_move_cursor(0, false); // Home
        assert_eq!(st.search_cursor, 0);
        st.search_move_right(true);
        st.search_move_right(true);
        assert_eq!(st.search_selected_text().as_deref(), Some("ph"));
        assert!(st.search_delete_forward());
        assert_eq!(st.search_text, "os");
        assert_eq!(st.search_cursor, 0);

        // Ctrl+A + Backspace clears cleanly
        st.search_select_all();
        assert_eq!(st.search_selected_text().as_deref(), Some("os"));
        assert!(st.search_backspace());
        assert!(st.search_text.is_empty());
        assert_eq!(st.search_cursor, 0);

        // Render with selection highlight at 200% HiDPI without panic
        if let Some(mut text) = TextEngine::new(None) {
            let mut icons = AppIcons::new();
            let pal = Palette::from_theme(true, (0x00, 0x78, 0xd7));
            let mut surf = ShmSurface::new_offscreen(1400, 900);
            st.search_set_text("photoshop".to_string());
            st.search_focused = true;
            st.search_select_all();
            let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, 2.0);
            assert!(has(&hits, HitAction::SearchBox));
            assert!(has(&hits, HitAction::ClearSearch));
        }
    }

    #[test]
    fn alternative_cards_have_real_descriptions_and_zero_dangling_dashes() {
        let st = AppState::new(&eula_opts("alt-cards"), 2.0);

        for query in ["photoshop", "word"] {
            let card = st
                .catalog
                .match_alternatives(query)
                .unwrap_or_else(|| panic!("expected alternative card for {query:?}"));
            assert!(!card.items.is_empty(), "alternative card for {query:?} must have items");
            for item in &card.items {
                assert!(
                    !item.title.trim().is_empty(),
                    "alternative title must be non-empty for {query:?}: {item:?}"
                );
                assert!(
                    !item.about.trim().is_empty(),
                    "alternative description must be non-empty for {query:?} -> {} ({})",
                    item.title,
                    item.id
                );
                let line = format_alternative_row_text(&item.title, &item.about);
                assert!(
                    !line.trim_end().ends_with('\u{2014}'),
                    "dangling em-dash in alternative row for {query:?}: {line:?}"
                );
                assert!(line.contains('\u{2014}'), "expected title — description: {line:?}");
            }
        }

        // Verify GIMP and Krita use proper capitalized display titles, not raw lowercase package ids
        let ps = st.catalog.match_alternatives("photoshop").unwrap();
        let gimp = ps.items.iter().find(|i| i.id == "gimp").expect("gimp alternative");
        assert_eq!(gimp.title, "GIMP");
        let krita = ps.items.iter().find(|i| i.id == "krita").expect("krita alternative");
        assert_eq!(krita.title, "Krita");

        // Verify formatter never emits a dangling separator even if description is empty
        assert_eq!(format_alternative_row_text("SomeApp", ""), "SomeApp");
        assert_eq!(format_alternative_row_text("SomeApp", "   "), "SomeApp");
        assert_eq!(
            format_alternative_row_text("GIMP", "Raster image editor"),
            "GIMP \u{2014} Raster image editor"
        );
    }

    #[test]
    fn clicking_installed_pill_opens_remove_confirm_modal_never_reinstalls() {
        let mut st = AppState::new(&eula_opts("installed-uninstall"), 2.0);
        st.page = PageId::Browse;

        // Pick a removable APT catalog entry (e.g. gimp or vlc) and mark it installed
        let key = st
            .catalog
            .items
            .iter()
            .find(|it| it.via != "flathub" && it.via != "geproton" && !it.pkg_id.is_empty() && aptplan::critical_packages([it.pkg_id.as_str()]).is_empty())
            .expect("catalog should contain at least one removable APT app")
            .key
            .clone();
        let expected_title = {
            let idx = *st.catalog.by_key.get(&key).unwrap();
            st.catalog.items[idx].installed = true;
            st.catalog.items[idx].installed_version = Some("1.0".to_string());
            st.catalog.items[idx].title.clone()
        };

        assert!(st.modal.is_none());
        st.dispatch_hit_action(HitAction::ActionCard(key.clone()));

        // Must NEVER start a duplicate install (`active_install_key` stays None)
        assert_eq!(st.active_install_key, None, "must not start a duplicate install");
        let Some(ref modal) = st.modal else {
            panic!("clicking Installed pill must open remove confirmation modal");
        };
        assert_eq!(modal.heading, format!("Remove {expected_title}?"));
        assert!(matches!(
            modal.kind,
            ModalKind::Confirm {
                is_error_only: false,
                followup: PendingFollowup::AptRemove { .. },
                ..
            }
        ));

        // Verify modal renders cleanly with both Remove and Cancel buttons
        if let Some(mut text) = TextEngine::new(None) {
            let mut icons = AppIcons::new();
            let pal = Palette::from_theme(true, (0x00, 0x78, 0xd7));
            let mut surf = ShmSurface::new_offscreen(1400, 900);
            let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, 2.0);
            assert!(has(&hits, HitAction::ModalConfirm));
            assert!(has(&hits, HitAction::ModalCancel));
        }
    }

    #[test]
    fn path_prompt_full_editing_mouse_selection_and_numpad() {
        let mut st = AppState::new(&eula_opts("path-prompt-edit"), 2.0);
        st.open_path_prompt_modal(PathPromptKind::AppImage);

        // Insert path text + Ukrainian folder name + NumPad digits/operators
        st.path_prompt_insert_str("~/Downloads/програма-");
        let kp = CoreKeymap::from_parts(
            80,
            2,
            vec![
                0xff9c, 0xffb1, // 80: KP_End / KP_1
                0xff99, 0xffb2, // 81: KP_Down / KP_2
                0xff9f, 0xffae, // 82: KP_Delete / KP_Decimal
                0xff9e, 0xffb0, // 83: KP_Insert / KP_0
                0xffad, 0,      // 84: KP_Subtract
            ],
        );
        for (kc, st_bits) in [
            (80, xkb::STATE_MOD2),
            (82, xkb::STATE_MOD2),
            (81, xkb::STATE_MOD2),
            (83, xkb::STATE_MOD2),
        ] {
            let ch = typed_char(&kp, xkb::DEFAULT_LEVEL3_MASK, kc, st_bits)
                .expect("NumPad key must decode cleanly");
            st.path_prompt_insert_char(ch);
        }
        st.path_prompt_insert_str(".AppImage");
        assert_eq!(
            st.path_prompt_text().as_deref(),
            Some("~/Downloads/програма-1.20.AppImage")
        );

        // Also verify NumPad digits work in main Store search box
        st.search_clear_text();
        for (kc, st_bits) in [(80, xkb::STATE_MOD2), (83, xkb::STATE_MOD2), (84, xkb::STATE_MOD2), (81, xkb::STATE_MOD2)] {
            let ch = typed_char(&kp, xkb::DEFAULT_LEVEL3_MASK, kc, st_bits).unwrap();
            st.search_insert_char(ch);
        }
        assert_eq!(st.search_text, "10-2");
        assert_eq!(typed_char(&kp, xkb::DEFAULT_LEVEL3_MASK, 80, 0), None);
        assert_eq!(kp.lookup_with_level3(80, 0, xkb::DEFAULT_LEVEL3_MASK), XK_KP_END);

        // Shift+Left / Ctrl+Shift+Left / Ctrl+A / Cut / Paste on PathPrompt
        st.path_prompt_move_word(-1, true);
        assert_eq!(st.path_prompt_selected_text().as_deref(), Some("AppImage"));
        // Cut selection
        let cut = st.path_prompt_selected_text().unwrap();
        assert_eq!(cut, "AppImage");
        assert!(st.path_prompt_delete_selection());
        assert_eq!(
            st.path_prompt_text().as_deref(),
            Some("~/Downloads/програма-1.20.")
        );
        // Paste back
        st.path_prompt_insert_str("appimage");
        assert_eq!(
            st.path_prompt_text().as_deref(),
            Some("~/Downloads/програма-1.20.appimage")
        );

        // Mouse click caret, drag select, double-click word, triple-click select-all
        let t0 = Instant::now();
        st.path_prompt_mouse_press(2, 120, 300, false, t0, 8);
        assert!(st.path_prompt_is_dragging());
        assert!(st.path_prompt_drag_to(11));
        assert_eq!(st.path_prompt_selected_text().as_deref(), Some("Downloads"));
        assert!(st.path_prompt_end_drag());
        assert!(!st.path_prompt_is_dragging());

        // Double click inside "програма-1" (hyphenated token treated as one word)
        st.path_prompt_mouse_press(15, 121, 300, false, t0 + Duration::from_millis(120), 8);
        assert_eq!(st.path_prompt_selected_text().as_deref(), Some("програма-1"));

        // Triple click selects entire path
        st.path_prompt_mouse_press(15, 121, 300, false, t0 + Duration::from_millis(240), 8);
        assert_eq!(
            st.path_prompt_selected_text().as_deref(),
            Some("~/Downloads/програма-1.20.appimage")
        );

        // Render PathPrompt modal offscreen and verify ModalPathInput hit rect & text_rect recorded
        if let Some(mut text) = TextEngine::new(None) {
            let mut icons = AppIcons::new();
            let pal = Palette::from_theme(true, (0x00, 0x78, 0xd7));
            let mut surf = ShmSurface::new_offscreen(1400, 900);
            let hits = render_all(&mut surf, &mut text, &mut icons, &mut st, &pal, 2.0);
            assert!(has(&hits, HitAction::ModalPathInput));
            assert!(has(&hits, HitAction::ModalPathSubmit));
            assert!(has(&hits, HitAction::ModalCancel));
            let (_, _, tr) = st.path_prompt_hit_params().expect("PathPrompt hit params");
            assert!(tr.w > 100 && tr.h > 20, "text_rect must be populated on render: {tr:?}");
        }
    }
}
