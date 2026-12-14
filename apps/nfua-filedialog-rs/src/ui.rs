//! Native 200% HiDPI X11 File Dialog UI (1:1 visual & behavioral parity with `nfua-filedialog`).
//!
//! Renders completely into an offscreen MIT-SHM 24-bit TrueColor `ShmSurface` and presents
//! atomically (`BackPixmap::NONE`, `NorthWestGravity`, coalesced `MotionNotify`).

use std::cell::Cell;
use std::collections::HashSet;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config::{self, FileSig};
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, ConfirmOpts};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::LineServer;
use nfua_common_rs::modern_ui::{self, mix_rgb as modern_mix, ModernPaletteId, ModernTokens};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths;

use crate::wake::Wake;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::xkb;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME,
    XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode, UiStyle};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::json;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, EventMask, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::fdcore::{
    self, change_ext, format_names, interpret, is_pattern, is_writable_dir, is_writable_file,
    save_files_targets, DialogMode, DialogRequest, DialogResult, DialogSettings, FileFilter,
    InterpretAction, APP_NAME, DEFAULT_H, MIN_H, MIN_W,
};
use crate::file_jobs::{self, JobWaker};
use crate::fs_data::{
    build_breadcrumbs, create_new_folder, format_bytes_compact, list_directory, SortOrder,
    list_drives, list_recent_files, list_trash_entries, move_to_trash, populate_drive_stats,
    qa_fallback_icon, qa_icon_key, search_directory_recursive, sort_entries, AssetIcons,
    DirEntryItem, DriveInfo, ExplorerPrefs, Location, SortCol, ViewMode,
    explorer_folder_pref, explorer_folders_file, folder_pref_in, FolderViewPref,
};

const XK_BACKSPACE: u32 = 0xff08;
const XK_DELETE: u32 = 0xffff;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_F2: u32 = 0xffbf;
const XK_F5: u32 = 0xffc2;
const XK_KP_ENTER: u32 = 0xff8d;

const PT_TO_PX: f32 = 96.0 / 72.0;
const UI_LPX: f32 = 9.0 * PT_TO_PX; // Exact 9pt UI font matching Explorer/chooser.py

const CHROME_H: i32 = 37;
const CMDBAR_H: i32 = 34;
const ROW_H: i32 = 22;
const HEADER_H: i32 = 25;
const NAV_ROW_H: i32 = 22;
const SCROLL_W: i32 = 17;
/// Smallest list scrollbar thumb (logical px). With 24 px a 2,000-item folder showed only a
/// tiny nub in the top corner that read as "no scrollbar at all".
const LIST_MIN_THUMB: i32 = 40;

#[derive(Default)]
pub struct RunOptions {
    pub theme_override: Option<bool>, // Some(true)=light, Some(false)=dark
    pub shot: Option<PathBuf>,
    pub test_sock: Option<PathBuf>,
    pub cancel_flag: Option<Arc<AtomicBool>>,
    pub stop_flag: Option<Arc<AtomicBool>>,
    /// Notified by whoever sets `cancel_flag` / `stop_flag`, so the idle loop can block.
    pub cancel_wake: Option<Wake>,
}

// ---------------------------------------------------------------------------
// Palette (NFUA 5.0 Titanium Neon Dark / Clean Light + Cozy Warm / Pastel overrides)
// ---------------------------------------------------------------------------

type Rgb = (u8, u8, u8);

#[cfg(test)]
fn relative_luminance(rgb: Rgb) -> f64 {
    theme::relative_luminance_rgb(rgb)
}

fn channel_diff(a: Rgb, b: Rgb) -> i32 {
    (i32::from(a.0) - i32::from(b.0))
        .abs()
        .max((i32::from(a.1) - i32::from(b.1)).abs())
        .max((i32::from(a.2) - i32::from(b.2)).abs())
}

fn ensure_channel_diff(col: Rgb, bg: Rgb, towards: Rgb, min_diff: i32) -> Rgb {
    if channel_diff(col, bg) >= min_diff {
        return col;
    }
    for step in 1..=20 {
        let cand = modern_mix(col, towards, step as f32 / 20.0);
        if channel_diff(cand, bg) >= min_diff {
            return cand;
        }
    }
    towards
}

fn build_modern_tokens(
    light: bool,
    accent: Rgb,
    palette_id: ModernPaletteId,
    overrides: &serde_json::Map<String, serde_json::Value>,
) -> ModernTokens {
    let accent_hex = format!("#{:02x}{:02x}{:02x}", accent.0, accent.1, accent.2);
    let mut tok = ModernTokens::for_palette(palette_id, light, &accent_hex);
    tok.apply_overrides(overrides);
    tok
}

#[derive(Debug, Clone, Copy)]
struct Palette {
    rounded: bool,
    chrome: Rgb,
    chrome_line: Rgb,
    nav: Rgb,
    bg: Rgb,
    fd_bar: Rgb,
    fd_bar_line: Rgb,
    fd_bar_hover: Rgb,
    fd_bottom: Rgb,
    fd_bottom_line: Rgb,
    fd_field: Rgb,
    fd_field_border: Rgb,
    fd_field_hover: Rgb,
    card2: Rgb,
    text: Rgb,
    dim: Rgb,
    disabled: Rgb,
    placeholder: Rgb,
    border: Rgb,
    field_focus: Rgb,
    hover: Rgb,
    selfocus: Rgb,
    sel: Rgb,
    accent: Rgb,
    on_accent: Rgb,
    link: Rgb,
    arrow_hover: Rgb,
    crumb_hover: Rgb,
    crumb_near: Rgb,
    search_glyph: Rgb,
    nav_hover: Rgb,
    nav_current: Rgb,
    head_text: Rgb,
    head_line: Rgb,
    head_hover: Rgb,
    scroll_track: Rgb,
    /// 1 px line on the track's inner edge: the track stays visible even with a tiny thumb.
    scroll_edge: Rgb,
    scroll_handle: Rgb,
    scroll_handle_hover: Rgb,
    button: Rgb,
    button_hover: Rgb,
    button_pressed: Rgb,
    button_border: Rgb,
    button_border_hover: Rgb,
    bar_fill: Rgb,
    bar_full: Rgb,
    progress_track: Rgb,
    progress_border: Rgb,
    pin_tint: Rgb,
}

impl Palette {
    #[cfg(test)]
    fn for_mode(light: bool, accent: Rgb) -> Self {
        Self::for_theme(
            light,
            accent,
            UiStyle::Modern,
            ModernPaletteId::TitaniumNeon,
            &serde_json::Map::new(),
        )
    }

    fn for_theme(
        light: bool,
        accent: Rgb,
        style: UiStyle,
        palette_id: ModernPaletteId,
        overrides: &serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        let tok = build_modern_tokens(light, accent, palette_id, overrides);
        let bg = tok.card;
        let fd_bottom = tok.canvas;
        let mut eff_accent = theme::ensure_visible_on_bg(tok.accent, fd_bottom, 3.5);
        eff_accent = theme::ensure_visible_on_bg(eff_accent, bg, 3.5);
        let on_accent = theme::contrast_ink(eff_accent);
        let accent_soft = modern_mix(bg, eff_accent, if light { 0.14 } else { 0.24 });

        let text = theme::ensure_visible_on_bg(tok.text, bg, 4.5);
        let dim = theme::ensure_visible_on_bg(tok.muted, bg, 3.5);
        let scroll_track = ensure_channel_diff(tok.card2, bg, text, 14);
        let scroll_edge = ensure_channel_diff(tok.border, bg, text, 24);
        let scroll_handle = ensure_channel_diff(tok.border_strong, bg, text, 56);
        let scroll_handle_hover = modern_mix(scroll_handle, text, 0.25);

        Self {
            rounded: style.is_modern(),
            chrome: tok.canvas,
            chrome_line: tok.border,
            nav: tok.sidebar,
            bg,
            fd_bar: tok.card2,
            fd_bar_line: tok.border,
            fd_bar_hover: tok.hover,
            fd_bottom,
            fd_bottom_line: tok.border,
            fd_field: if light { tok.card } else { tok.sidebar },
            fd_field_border: tok.border_strong,
            fd_field_hover: modern_mix(tok.border_strong, text, 0.30),
            card2: tok.card2,
            text,
            dim,
            disabled: modern_mix(tok.muted, bg, 0.45),
            placeholder: theme::ensure_visible_on_bg(tok.muted, bg, 3.2),
            border: tok.border,
            field_focus: eff_accent,
            hover: tok.hover,
            selfocus: modern_mix(bg, eff_accent, if light { 0.22 } else { 0.28 }),
            sel: modern_mix(bg, tok.border_strong, if light { 0.32 } else { 0.42 }),
            accent: eff_accent,
            on_accent,
            link: eff_accent,
            arrow_hover: eff_accent,
            crumb_hover: accent_soft,
            crumb_near: tok.hover,
            search_glyph: tok.muted,
            nav_hover: tok.hover,
            nav_current: modern_mix(tok.sidebar, eff_accent, if light { 0.16 } else { 0.24 }),
            head_text: tok.muted,
            head_line: tok.border,
            head_hover: tok.hover,
            scroll_track,
            scroll_edge,
            scroll_handle,
            scroll_handle_hover,
            button: tok.card2,
            button_hover: tok.hover,
            button_pressed: modern_mix(tok.hover, eff_accent, if light { 0.22 } else { 0.30 }),
            button_border: tok.border_strong,
            button_border_hover: eff_accent,
            bar_fill: eff_accent,
            bar_full: tok.danger,
            progress_track: tok.card2,
            progress_border: tok.border_strong,
            pin_tint: eff_accent,
        }
    }

    fn radius(&self, lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.rounded {
            ModernTokens::radius_px(lpx, w, h, scale)
        } else {
            0
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_box(
        &self,
        surf: &mut ShmSurface,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r_lpx: i32,
        scale: f32,
        col: Rgb,
    ) {
        let r = self.radius(r_lpx, w, h, scale);
        modern_ui::fill_rounded_rect(surf, x, y, w, h, r, col);
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_box(
        &self,
        surf: &mut ShmSurface,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r_lpx: i32,
        thickness: i32,
        scale: f32,
        col: Rgb,
    ) {
        let r = self.radius(r_lpx, w, h, scale);
        modern_ui::stroke_rounded_rect(surf, x, y, w, h, r, thickness, col);
    }
}

// ---------------------------------------------------------------------------
// Text Input Widget (Caret + Selection + Clipboard)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct TextInput {
    text: String,
    cursor: usize, // char index
    anchor: Option<usize>,
    dragging: bool,
    last_click: Option<(Instant, i32, u8)>,
}

impl TextInput {
    fn new(s: impl Into<String>) -> Self {
        let text = s.into();
        let cursor = text.chars().count();
        Self {
            text,
            cursor,
            anchor: None,
            dragging: false,
            last_click: None,
        }
    }

    fn set_text(&mut self, s: impl Into<String>) {
        self.text = s.into();
        self.cursor = self.text.chars().count();
        self.anchor = None;
        self.dragging = false;
    }

    fn select_all(&mut self) {
        let len = self.text.chars().count();
        self.anchor = Some(0);
        self.cursor = len;
    }

    fn select_stem(&mut self) {
        let chars: Vec<char> = self.text.chars().collect();
        let trimmed = self.text.trim_start_matches('.');
        let stem_chars = if let Some(dot_byte) = trimmed.rfind('.') {
            let leading_dots = self.text.len() - trimmed.len();
            self.text[..leading_dots + dot_byte].chars().count()
        } else {
            chars.len()
        };
        if stem_chars > 0 {
            self.anchor = Some(0);
            self.cursor = stem_chars;
        } else {
            self.anchor = None;
            self.cursor = chars.len();
        }
    }

    fn sel_range(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        if a == self.cursor {
            None
        } else {
            Some((a.min(self.cursor), a.max(self.cursor)))
        }
    }

    fn byte_idx(&self, char_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    fn selected_text(&self) -> Option<String> {
        let (s, e) = self.sel_range()?;
        Some(self.text[self.byte_idx(s)..self.byte_idx(e)].to_string())
    }

    fn delete_selection(&mut self) -> bool {
        if let Some((s, e)) = self.sel_range() {
            let bs = self.byte_idx(s);
            let be = self.byte_idx(e);
            self.text.replace_range(bs..be, "");
            self.cursor = s;
            self.anchor = None;
            true
        } else {
            false
        }
    }

    fn insert_str(&mut self, s: &str) {
        self.delete_selection();
        let b = self.byte_idx(self.cursor);
        self.text.insert_str(b, s);
        self.cursor += s.chars().count();
    }

    fn backspace(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor > 0 {
            let start = self.byte_idx(self.cursor - 1);
            let end = self.byte_idx(self.cursor);
            self.text.replace_range(start..end, "");
            self.cursor -= 1;
            return true;
        }
        false
    }

    fn delete_forward(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        let len = self.text.chars().count();
        if self.cursor < len {
            let start = self.byte_idx(self.cursor);
            let end = self.byte_idx(self.cursor + 1);
            self.text.replace_range(start..end, "");
            return true;
        }
        false
    }

    fn move_cursor(&mut self, next: usize, shift: bool) {
        let clamped = next.min(self.text.chars().count());
        if shift {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = clamped;
    }

    fn char_index_at_x(&self, rel_x: i32, text_eng: &mut TextEngine, scale: f32) -> usize {
        let len = self.text.chars().count();
        let mut best = 0usize;
        let mut best_dist = rel_x.abs();
        for i in 1..=len {
            let prefix = &self.text[..self.byte_idx(i)];
            let w = text_eng.measure_width(prefix, UI_LPX, scale, FontRole::UiRegular);
            let d = (rel_x - w).abs();
            if d <= best_dist {
                best_dist = d;
                best = i;
            }
        }
        best
    }

    fn word_bounds_at(&self, idx: usize) -> (usize, usize) {
        let chars: Vec<char> = self.text.chars().collect();
        let n = chars.len();
        if n == 0 {
            return (0, 0);
        }
        let pos = idx.min(n - 1);
        let cls_of = |c: char| -> u8 {
            if c.is_alphanumeric() || c == '_' {
                0
            } else if c.is_whitespace() {
                1
            } else {
                2
            }
        };
        let cls = cls_of(chars[pos]);
        let mut start = pos;
        while start > 0 && cls_of(chars[start - 1]) == cls {
            start -= 1;
        }
        let mut end = pos + 1;
        while end < n && cls_of(chars[end]) == cls {
            end += 1;
        }
        (start, end)
    }

    fn mouse_press_at(&mut self, idx: usize, rel_x: i32, scale: f32, shift: bool, now: Instant) {
        let len = self.text.chars().count();
        let idx = idx.min(len);
        let slop = (8.0 * scale).round().max(4.0) as i32;
        let count = if !shift {
            match self.last_click {
                Some((t, prev_x, prev_count))
                    if now.saturating_duration_since(t) <= Duration::from_millis(400)
                        && (rel_x - prev_x).abs() <= slop =>
                {
                    (prev_count % 3) + 1
                }
                _ => 1,
            }
        } else {
            1
        };
        self.last_click = Some((now, rel_x, count));

        if shift {
            self.move_cursor(idx, true);
            self.dragging = true;
            return;
        }
        match count {
            2 if !self.text.is_empty() => {
                let (s, e) = self.word_bounds_at(idx);
                self.anchor = Some(s);
                self.cursor = e;
                self.dragging = false;
            }
            3 if !self.text.is_empty() => {
                self.select_all();
                self.dragging = false;
            }
            _ => {
                self.cursor = idx;
                self.anchor = Some(idx);
                self.dragging = true;
            }
        }
    }

    fn mouse_press_x(
        &mut self,
        rel_x: i32,
        text_eng: &mut TextEngine,
        scale: f32,
        shift: bool,
        now: Instant,
    ) {
        let idx = self.char_index_at_x(rel_x, text_eng, scale);
        self.mouse_press_at(idx, rel_x, scale, shift, now);
    }

    fn mouse_drag_x(&mut self, rel_x: i32, text_eng: &mut TextEngine, scale: f32) -> bool {
        if !self.dragging {
            return false;
        }
        let idx = self.char_index_at_x(rel_x, text_eng, scale);
        if idx != self.cursor {
            self.cursor = idx;
            true
        } else {
            false
        }
    }

    fn mouse_release(&mut self) {
        self.dragging = false;
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Focus, Navigation Tree, Hit Targets
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusTarget {
    FileList,
    FileName,
    AddressEdit,
    SearchBox,
    InlineRename,
}

#[derive(Debug, Clone)]
enum NavKind {
    QuickAccessHeader,
    PinnedDir(PathBuf),
    Recent,
    Spacer,
    ThisPcHeader,
    Drive(PathBuf),
    Network,
    Trash,
}

#[derive(Debug, Clone)]
struct NavItem {
    kind: NavKind,
    label: String,
    icon_key: String,
    fallback_icon: &'static str,
    indent: i32,
    pinned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HitId {
    Back,
    Forward,
    RecentLocs,
    Up,
    Crumb(usize),
    AddrEmpty,
    AddrDrop,
    Refresh,
    SearchBox,
    SearchClear,
    Organize,
    NewFolder,
    ViewCycle,
    ViewDrop,
    NavRow(usize),
    Splitter,
    ColHeader(SortCol),
    FileRow(usize),
    FileListBg,
    DriveCard(usize),
    NameInput,
    NameDrop,
    FilterDrop,
    ChoiceCheck(usize),
    ChoiceCombo(usize),
    HideFolders,
    Accept,
    Cancel,
    NavScrollbar,
    ListScrollbar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollDrag {
    Nav(i32),
    List(i32),
}

#[derive(Debug, Clone)]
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

#[derive(Debug, Clone)]
struct HitBox {
    rect: Rect,
    id: HitId,
}

#[derive(Debug, Clone)]
struct FileClipboard {
    paths: Vec<PathBuf>,
    cut: bool,
}

// ---------------------------------------------------------------------------
// Vector Drawing Primitives (Crisp HiDPI Strokes)
// ---------------------------------------------------------------------------

fn draw_line(surf: &mut ShmSurface, x0: i32, y0: i32, x1: i32, y1: i32, thick: i32, rgb: (u8, u8, u8)) {
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    let mut cx = x0;
    let mut cy = y0;
    let t = thick.max(1);
    let half = t / 2;
    loop {
        surf.fill_rect(cx - half, cy - half, t, t, rgb);
        if cx == x1 && cy == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            cx += sx;
        }
        if e2 <= dx {
            err += dx;
            cy += sy;
        }
    }
}

fn draw_chevron(surf: &mut ShmSurface, cx: i32, cy: i32, dir: char, arm: i32, thick: i32, rgb: (u8, u8, u8)) {
    let half = (arm / 2).max(1);
    match dir {
        'r' => {
            draw_line(surf, cx - half, cy - arm, cx + half, cy, thick, rgb);
            draw_line(surf, cx + half, cy, cx - half, cy + arm, thick, rgb);
        }
        'l' => {
            draw_line(surf, cx + half, cy - arm, cx - half, cy, thick, rgb);
            draw_line(surf, cx - half, cy, cx + half, cy + arm, thick, rgb);
        }
        'd' => {
            draw_line(surf, cx - arm, cy - half, cx, cy + half, thick, rgb);
            draw_line(surf, cx, cy + half, cx + arm, cy - half, thick, rgb);
        }
        _ => {
            draw_line(surf, cx - arm, cy + half, cx, cy - half, thick, rgb);
            draw_line(surf, cx, cy - half, cx + arm, cy + half, thick, rgb);
        }
    }
}

fn draw_nav_arrow(surf: &mut ShmSurface, cx: i32, cy: i32, dir: char, scale: f32, rgb: (u8, u8, u8)) {
    let s = |v: f32| (v * scale).round() as i32;
    let t = (1.2 * scale).round().max(1.0) as i32;
    match dir {
        'l' => {
            let len = s(6.0);
            let head = s(4.5);
            draw_line(surf, cx - len, cy, cx + len, cy, t, rgb);
            draw_line(surf, cx - len + head, cy - head, cx - len, cy, t, rgb);
            draw_line(surf, cx - len, cy, cx - len + head, cy + head, t, rgb);
        }
        'r' => {
            let len = s(6.0);
            let head = s(4.5);
            draw_line(surf, cx - len, cy, cx + len, cy, t, rgb);
            draw_line(surf, cx + len - head, cy - head, cx + len, cy, t, rgb);
            draw_line(surf, cx + len, cy, cx + len - head, cy + head, t, rgb);
        }
        _ => {
            let len = s(6.0);
            let head = s(4.5);
            draw_line(surf, cx, cy - len, cx, cy + len, t, rgb);
            draw_line(surf, cx - head, cy - len + head, cx, cy - len, t, rgb);
            draw_line(surf, cx, cy - len, cx + head, cy - len + head, t, rgb);
        }
    }
}

fn draw_refresh_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, rgb: (u8, u8, u8)) {
    let r = (4.3 * scale).round().max(3.0);
    let t = (1.0 * scale).round().max(1.0) as i32;
    let steps = 28;
    let mut prev: Option<(i32, i32)> = None;
    for i in 0..=steps {
        let deg = -50.0 + (i as f32 / steps as f32) * 280.0;
        let rad = deg.to_radians();
        let px = cx + (rad.cos() * r).round() as i32;
        let py = cy + (rad.sin() * r).round() as i32;
        if let Some((ox, oy)) = prev {
            draw_line(surf, ox, oy, px, py, t, rgb);
        }
        prev = Some((px, py));
    }
    let ax = cx + (0.64 * r).round() as i32;
    let ay = cy - (0.76 * r).round() as i32;
    let hs = (2.2 * scale).round().max(2.0) as i32;
    draw_line(surf, ax - hs, ay, ax, ay, t, rgb);
    draw_line(surf, ax, ay - hs, ax, ay, t, rgb);
}

fn draw_search_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, rgb: (u8, u8, u8)) {
    let r = (3.6 * scale).round().max(3.0);
    let t = (1.2 * scale).round().max(1.0) as i32;
    let ccx = cx + (1.5 * scale).round() as i32;
    let ccy = cy - (1.5 * scale).round() as i32;
    let steps = 24;
    let mut prev: Option<(i32, i32)> = None;
    for i in 0..=steps {
        let rad = (i as f32 / steps as f32) * std::f32::consts::TAU;
        let px = ccx + (rad.cos() * r).round() as i32;
        let py = ccy + (rad.sin() * r).round() as i32;
        if let Some((ox, oy)) = prev {
            draw_line(surf, ox, oy, px, py, t, rgb);
        }
        prev = Some((px, py));
    }
    let hx0 = ccx - (r * 0.72).round() as i32;
    let hy0 = ccy + (r * 0.72).round() as i32;
    let hx1 = cx - (4.8 * scale).round() as i32;
    let hy1 = cy + (4.8 * scale).round() as i32;
    draw_line(surf, hx0, hy0, hx1, hy1, t, rgb);
}

fn draw_sort_triangle(surf: &mut ShmSurface, cx: i32, cy: i32, asc: bool, scale: f32, rgb: (u8, u8, u8)) {
    let h = (3.5 * scale).round().max(3.0) as i32;
    for row in 0..h {
        let half = if asc { row } else { h - 1 - row };
        let y = cy - h / 2 + row;
        surf.fill_rect(cx - half, y, half * 2 + 1, 1, rgb);
    }
}

fn draw_pin_glyph(surf: &mut ShmSurface, x: i32, y: i32, scale: f32, rgb: (u8, u8, u8)) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let t = (1.0 * scale).round().max(1.0) as i32;
    // Small classic pushpin outline matching Quick Access pins
    surf.fill_rect(x + s(2), y + s(1), s(5), t, rgb);
    surf.fill_rect(x + s(3), y + s(2), t, s(4), rgb);
    surf.fill_rect(x + s(5), y + s(2), t, s(4), rgb);
    surf.fill_rect(x + s(1), y + s(6), s(7), t, rgb);
    surf.fill_rect(x + s(4), y + s(7), t, s(4), rgb);
}

struct TextInputStyle<'a> {
    focused: bool,
    placeholder: Option<&'a str>,
    right_pad: i32,
}

fn draw_text_input(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    rect: &Rect,
    inp: &TextInput,
    style: TextInputStyle<'_>,
    scale: f32,
    pal: &Palette,
) {
    let TextInputStyle { focused, placeholder, right_pad } = style;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pad_l = s(6);
    let tx = rect.x + pad_l;
    let max_x = rect.x + rect.w - right_pad;
    let (asc, _, lh) = text_eng.line_metrics(UI_LPX, scale, FontRole::UiRegular);
    let ty = rect.y + (rect.h - lh) / 2 + asc;

    if inp.text.is_empty() {
        if let Some(ph) = placeholder {
            surf.draw_text(
                text_eng,
                tx,
                ty,
                max_x,
                ph,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.placeholder,
            );
        }
    } else {
        if focused {
            if let Some((sel_s, sel_e)) = inp.sel_range() {
                let bs = inp.byte_idx(sel_s);
                let be = inp.byte_idx(sel_e);
                let pre = &inp.text[..bs];
                let mid = &inp.text[bs..be];
                let post = &inp.text[be..];
                let w_pre = text_eng.measure_width(pre, UI_LPX, scale, FontRole::UiRegular);
                let w_mid = text_eng.measure_width(mid, UI_LPX, scale, FontRole::UiRegular);
                let sel_x = tx + w_pre;
                let sel_w = w_mid.min((max_x - sel_x).max(0));
                if sel_w > 0 {
                    surf.fill_rect(
                        sel_x,
                        rect.y + s(3),
                        sel_w,
                        (rect.h - s(6)).max(1),
                        pal.accent,
                    );
                }
                if !pre.is_empty() {
                    surf.draw_text(
                        text_eng,
                        tx,
                        ty,
                        max_x,
                        pre,
                        UI_LPX,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                }
                if !mid.is_empty() && sel_x < max_x {
                    surf.draw_text(
                        text_eng,
                        sel_x,
                        ty,
                        max_x,
                        mid,
                        UI_LPX,
                        scale,
                        FontRole::UiRegular,
                        pal.on_accent,
                    );
                }
                if !post.is_empty() && sel_x + w_mid < max_x {
                    surf.draw_text(
                        text_eng,
                        sel_x + w_mid,
                        ty,
                        max_x,
                        post,
                        UI_LPX,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                }
            } else {
                surf.draw_text(
                    text_eng,
                    tx,
                    ty,
                    max_x,
                    &inp.text,
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        } else {
            surf.draw_text(
                text_eng,
                tx,
                ty,
                max_x,
                &inp.text,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }
    }

    // Draw vertical caret when focused and no selection
    if focused && inp.sel_range().is_none() {
        let prefix = &inp.text[..inp.byte_idx(inp.cursor)];
        let cw = text_eng.measure_width(prefix, UI_LPX, scale, FontRole::UiRegular);
        let cx = (tx + cw).min(max_x - 1);
        let caret_w = (1.0 * scale).round().max(1.0) as i32;
        surf.fill_rect(cx, rect.y + s(4), caret_w, (rect.h - s(8)).max(2), pal.text);
    }
}

// ---------------------------------------------------------------------------
// Dialog State Machine
// ---------------------------------------------------------------------------

struct ChooserState {
    req: DialogRequest,
    settings: DialogSettings,
    prefs: ExplorerPrefs,
    drives: Vec<DriveInfo>,
    loc: Location,
    back_stack: Vec<Location>,
    fwd_stack: Vec<Location>,
    addr_history: Vec<Location>,
    entries: Vec<DirEntryItem>,
    selected: HashSet<usize>,
    last_clicked: Option<usize>,
    last_click_time: Instant,
    last_click_row: Option<usize>,
    sort_col: SortCol,
    sort_asc: bool,
    view_mode: ViewMode,
    /// View for folders without a remembered one (the dialog's global `view` setting).
    default_view: ViewMode,
    /// Explorer's per-folder memory (`folders.json`): read-only, never written here.
    explorer_folders: PathBuf,
    nav_visible: bool,
    nav_width_log: i32,
    nav_scroll: usize,
    list_scroll: usize,
    /// (items per grid row, items that fit in the visible list area) from the last render:
    /// (1, rows) in Details, (columns, columns * rows) in the icon / list grids.
    list_geom: Cell<(usize, usize)>,
    collapsed: bool,
    expanded_h_px: u32,
    typed_patterns: Option<Vec<String>>,
    filter_index: usize,
    name_input: TextInput,
    name_edited: bool,
    from_selection: bool,
    addr_input: TextInput,
    search_input: TextInput,
    search_recursive: bool,
    rename_row: Option<usize>,
    rename_input: TextInput,
    focus: FocusTarget,
    list_has_focus_ring: bool,
    hover: Option<HitId>,
    pressed: Option<HitId>,
    dragging_splitter: bool,
    dragging_sb: Option<ScrollDrag>,
    dragging_text: Option<FocusTarget>,
    file_clip: Option<FileClipboard>,
    col_widths_log: [i32; 4], // Name, Date modified, Type, Size
    light: bool,
    accent: (u8, u8, u8),
    ui_style: UiStyle,
    palette_id: ModernPaletteId,
    custom_colors: serde_json::Map<String, serde_json::Value>,
    jobs: JobWaker,
    mapped_at: Instant,
}

const XK_ISO_LEFT_TAB: u32 = 0xfe20;

const SUBMIT_ARM_DELAY: Duration = Duration::from_millis(400);

fn effective_window_title(req: &DialogRequest) -> String {
    if req.app_id.is_empty() || req.title.contains(&req.app_id) {
        req.title.clone()
    } else {
        format!("{} — {}", req.title, req.app_id)
    }
}

impl ChooserState {
    fn new(req: DialogRequest, settings: DialogSettings, light: bool, accent: (u8, u8, u8)) -> Self {
        let prefs = ExplorerPrefs::load_readonly();
        let drives = list_drives(&prefs);
        let start_dir = req.start_folder(&settings);
        let loc = Location::Dir(start_dir.clone());
        let view_mode = ViewMode::from_str(&settings.view());
        let filter_index = if req.filters.is_empty() {
            0
        } else {
            req.filter_index.min(req.filters.len() - 1)
        };
        let mut name_input = TextInput::default();
        // Never pre-fill name_input from untrusted current_name in Open mode.
        if !req.current_name.is_empty() && req.mode == DialogMode::Save {
            name_input.set_text(&req.current_name);
            name_input.select_stem();
        }
        let focus = if req.mode == DialogMode::Save {
            FocusTarget::FileName
        } else {
            FocusTarget::FileList
        };
        let mut st = Self {
            req,
            settings,
            prefs,
            drives,
            loc: loc.clone(),
            back_stack: Vec::new(),
            fwd_stack: Vec::new(),
            addr_history: vec![loc],
            entries: Vec::new(),
            selected: HashSet::new(),
            last_clicked: None,
            last_click_time: Instant::now() - Duration::from_secs(10),
            last_click_row: None,
            sort_col: SortCol::Name,
            sort_asc: true,
            view_mode,
            default_view: view_mode,
            explorer_folders: explorer_folders_file(&nfua_common_rs::paths::xdg_base(
                nfua_common_rs::paths::XdgKind::Config,
            )),
            nav_visible: true,
            nav_width_log: 200,
            nav_scroll: 0,
            list_scroll: 0,
            list_geom: Cell::new((1, 14)),
            collapsed: false,
            expanded_h_px: 0,
            typed_patterns: None,
            filter_index,
            name_input,
            name_edited: false,
            from_selection: false,
            addr_input: TextInput::default(),
            search_input: TextInput::default(),
            search_recursive: false,
            rename_row: None,
            rename_input: TextInput::default(),
            focus,
            list_has_focus_ring: false,
            hover: None,
            pressed: None,
            dragging_splitter: false,
            dragging_sb: None,
            dragging_text: None,
            file_clip: None,
            col_widths_log: [330, 130, 150, 90],
            light,
            accent,
            ui_style: UiStyle::Modern,
            palette_id: ModernPaletteId::TitaniumNeon,
            custom_colors: serde_json::Map::new(),
            jobs: JobWaker::new(),
            mapped_at: Instant::now(),
        };
        // Nothing is selected when the dialog opens: the first arrow key selects the first item.
        // (An implicit selection made "Select Folder" return the first subfolder instead of the
        // folder on screen, and Enter in Open dive into it.)
        st.apply_folder_prefs();
        st.reload();
        st
    }

    fn sync_theme_from_files(&mut self, theme_override: Option<bool>) {
        let th = theme::current_theme();
        self.light = theme_override.unwrap_or(th.apps_mode == ThemeMode::Light);
        self.accent = theme::hex_to_rgb(&th.accent).unwrap_or((0, 120, 215));
        self.ui_style = theme::effective_ui_style("filedialog");
        self.palette_id = modern_ui::current_palette_id();
        self.custom_colors = modern_ui::current_custom_colors();
    }

    fn palette(&self) -> Palette {
        Palette::for_theme(
            self.light,
            self.accent,
            self.ui_style,
            self.palette_id,
            &self.custom_colors,
        )
    }

    /// Sort / view for the folder on screen: a choice made earlier in this dialog for that
    /// folder, else Explorer's per-folder setting, else Name A-Z and the default view.
    fn folder_pref(&self) -> Option<FolderViewPref> {
        let Location::Dir(dir) = &self.loc else {
            return None;
        };
        let explorer = explorer_folder_pref(&self.explorer_folders, dir);
        let own = folder_pref_in(&self.settings.folder_entries(), dir);
        match (explorer, own) {
            (None, None) => None,
            (e, o) => Some(e.unwrap_or_default().overlay(o.unwrap_or_default())),
        }
    }

    /// Apply [`Self::folder_pref`] on entering a folder (before listing it).
    fn apply_folder_prefs(&mut self) {
        if !matches!(self.loc, Location::Dir(_)) {
            return;
        }
        let pref = self.folder_pref().unwrap_or_default();
        (self.sort_col, self.sort_asc) = pref.sort.unwrap_or((SortCol::Name, true));
        self.view_mode = pref.view.unwrap_or(self.default_view);
    }

    fn current_filter(&self) -> Option<&FileFilter> {
        self.req.filters.get(self.filter_index)
    }

    fn reload(&mut self) {
        let dirs_only = matches!(self.req.mode, DialogMode::Folder | DialogMode::SaveFiles);
        let flt = self.current_filter().cloned();
        let typed = self.typed_patterns.clone();
        let q = self.search_input.text.clone();
        self.entries = match &self.loc {
            Location::Dir(dir) => {
                if self.search_recursive && !q.trim().is_empty() {
                    search_directory_recursive(
                        dir,
                        self.prefs.show_hidden,
                        dirs_only,
                        flt.as_ref(),
                        typed.as_deref(),
                        &q,
                        self.sort_col,
                        self.sort_asc,
                    )
                } else {
                    list_directory(
                        dir,
                        self.prefs.show_hidden,
                        dirs_only,
                        flt.as_ref(),
                        typed.as_deref(),
                        &q,
                        SortOrder { col: self.sort_col, asc: self.sort_asc },
                    )
                }
            }
            Location::Recent => list_recent_files(dirs_only, flt.as_ref(), &q),
            Location::Trash => list_trash_entries(&q),
            Location::ThisPc | Location::Network => {
                self.drives = list_drives(&self.prefs);
                populate_drive_stats(&mut self.drives);
                Vec::new()
            }
        };
        self.selected.retain(|&i| i < self.entries.len());
        if self.list_scroll >= self.entries.len() {
            self.list_scroll = self.entries.len().saturating_sub(1);
        }
    }

    /// Refresh after background work. Rows are remembered by path, not by index: new files must
    /// not shift the selection (or a running rename) onto another file.
    fn reload_keep_rows(&mut self) {
        let path_of = |st: &Self, i: usize| st.entries.get(i).map(|e| e.path.clone());
        let selected: HashSet<PathBuf> =
            self.selected.iter().filter_map(|&i| path_of(self, i)).collect();
        let clicked = self.last_clicked.and_then(|i| path_of(self, i));
        let renaming = self.rename_row.and_then(|i| path_of(self, i));
        self.reload();
        let row_of = |st: &Self, p: Option<PathBuf>| {
            p.and_then(|p| st.entries.iter().position(|e| e.path == p))
        };
        self.selected = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| selected.contains(&e.path))
            .map(|(i, _)| i)
            .collect();
        self.last_clicked = row_of(self, clicked);
        self.last_click_row = None;
        if renaming.is_some() {
            self.rename_row = row_of(self, renaming);
            if self.rename_row.is_none() && self.focus == FocusTarget::InlineRename {
                self.focus = FocusTarget::FileList;
            }
        }
    }

    fn navigate(&mut self, dest: Location, record: bool) {
        if dest == self.loc {
            self.reload();
            return;
        }
        if record {
            self.back_stack.push(self.loc.clone());
            self.fwd_stack.clear();
        }
        self.loc = dest.clone();
        if !self.addr_history.contains(&dest) {
            self.addr_history.insert(0, dest);
            self.addr_history.truncate(16);
        }
        self.search_input.set_text("");
        self.search_recursive = false;
        self.rename_row = None;
        self.selected.clear();
        self.last_clicked = None;
        self.list_scroll = 0;
        self.apply_folder_prefs();

        // Clear File name box on navigation in Open/Folder unless holding a typed glob pattern
        if self.req.mode != DialogMode::Save {
            let t = self.name_input.text.trim();
            let keep_pat = self.typed_patterns.is_some() && is_pattern(t) && !t.starts_with('"');
            if !keep_pat && !t.is_empty() {
                self.name_input.set_text("");
                self.name_edited = false;
                self.from_selection = false;
            }
        }
        self.reload();
    }

    fn go_back(&mut self) {
        if let Some(prev) = self.back_stack.pop() {
            self.fwd_stack.push(self.loc.clone());
            self.navigate(prev, false);
        }
    }

    fn go_forward(&mut self) {
        if let Some(next) = self.fwd_stack.pop() {
            self.back_stack.push(self.loc.clone());
            self.navigate(next, false);
        }
    }

    fn go_up(&mut self) {
        match &self.loc {
            Location::Dir(p) => {
                if let Some(par) = p.parent() {
                    if par != p.as_path() {
                        self.navigate(Location::Dir(par.to_path_buf()), true);
                    } else {
                        self.navigate(Location::ThisPc, true);
                    }
                } else {
                    self.navigate(Location::ThisPc, true);
                }
            }
            Location::Recent | Location::Network | Location::Trash => {
                self.navigate(Location::ThisPc, true);
            }
            Location::ThisPc => {}
        }
    }

    fn nav_items(&self) -> Vec<NavItem> {
        let mut out = Vec::new();
        out.push(NavItem {
            kind: NavKind::QuickAccessHeader,
            label: i18n::tr("Fast Access").into(),
            icon_key: "quick_access".into(),
            fallback_icon: "starred",
            indent: 0,
            pinned: false,
        });
        for p in &self.prefs.pins {
            let label = localized_pin_label(p);
            out.push(NavItem {
                kind: NavKind::PinnedDir(p.clone()),
                label,
                icon_key: qa_icon_key(p).to_string(),
                fallback_icon: qa_fallback_icon(p),
                indent: 1,
                pinned: true,
            });
        }
        out.push(NavItem {
            kind: NavKind::Recent,
            label: i18n::tr("Recent files").into(),
            icon_key: "qa_recent".into(),
            fallback_icon: "document-open-recent",
            indent: 0,
            pinned: false,
        });
        out.push(NavItem {
            kind: NavKind::Spacer,
            label: String::new(),
            icon_key: String::new(),
            fallback_icon: "",
            indent: 0,
            pinned: false,
        });
        out.push(NavItem {
            kind: NavKind::ThisPcHeader,
            label: i18n::tr("My PC").into(),
            icon_key: "this_pc".into(),
            fallback_icon: "computer",
            indent: 0,
            pinned: false,
        });
        for d in &self.drives {
            out.push(NavItem {
                kind: NavKind::Drive(d.mount_point.clone()),
                label: d.display_name(),
                icon_key: d.icon_key().to_string(),
                fallback_icon: if d.is_network {
                    "network-server"
                } else {
                    "drive-harddisk"
                },
                indent: 1,
                pinned: false,
            });
        }
        out.push(NavItem {
            kind: NavKind::Network,
            label: i18n::t(MsgKey::Network).into(),
            icon_key: "network".into(),
            fallback_icon: "network-workgroup",
            indent: 0,
            pinned: false,
        });
        out.push(NavItem {
            kind: NavKind::Trash,
            label: i18n::tr("Recycle Bin").into(),
            icon_key: "trash_empty".into(),
            fallback_icon: "user-trash",
            indent: 0,
            pinned: false,
        });
        out
    }

    fn selected_entries(&self) -> Vec<&DirEntryItem> {
        let mut idx: Vec<usize> = self.selected.iter().copied().collect();
        idx.sort_unstable();
        idx.into_iter().filter_map(|i| self.entries.get(i)).collect()
    }

    fn sync_selection_to_name(&mut self) {
        if self.focus == FocusTarget::FileName || self.loc == Location::Trash {
            return;
        }
        let entries: Vec<DirEntryItem> = self.selected_entries().into_iter().cloned().collect();
        match self.req.mode {
            DialogMode::Folder | DialogMode::SaveFiles => {
                let dirs: Vec<&DirEntryItem> = entries.iter().filter(|e| e.is_dir).collect();
                if dirs.len() == 1 {
                    self.name_input.set_text(&dirs[0].name);
                    self.name_edited = false;
                    self.from_selection = true;
                } else if self.from_selection {
                    self.name_input.set_text("");
                    self.name_edited = false;
                    self.from_selection = false;
                }
            }
            DialogMode::Save => {
                if let Some(file) = entries.iter().find(|e| !e.is_dir) {
                    self.name_input.set_text(&file.name);
                    self.name_edited = false;
                    self.from_selection = true;
                }
            }
            DialogMode::Open => {
                let files: Vec<&DirEntryItem> = entries.iter().filter(|e| !e.is_dir).collect();
                if files.is_empty() {
                    if self.from_selection && self.typed_patterns.is_none() {
                        self.name_input.set_text("");
                        self.name_edited = false;
                        self.from_selection = false;
                    }
                    return;
                }
                if files.len() == 1 || !self.req.multiple {
                    self.name_input.set_text(&files[0].name);
                } else {
                    let names: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
                    self.name_input.set_text(format_names(&names));
                }
                self.name_edited = false;
                self.from_selection = true;
            }
        }
    }

    fn set_filter_index(&mut self, next: usize) {
        if next >= self.req.filters.len() {
            return;
        }
        let old = self.req.filters.get(self.filter_index).cloned();
        let new = self.req.filters.get(next).cloned();
        self.filter_index = next;
        self.typed_patterns = None;
        if self.req.mode == DialogMode::Save {
            let cur = self.name_input.text.clone();
            let updated = change_ext(&cur, old.as_ref(), new.as_ref());
            if updated != cur {
                self.name_input.set_text(updated);
            }
        }
        self.reload();
    }

    fn toggle_sort(&mut self, col: SortCol) {
        if self.sort_col == col {
            self.sort_asc = !self.sort_asc;
        } else {
            self.sort_col = col;
            self.sort_asc = true;
        }
        sort_entries(&mut self.entries, self.sort_col, self.sort_asc);
        // Remembered in the dialog's own config (Explorer's folders.json stays untouched)
        if let Location::Dir(dir) = &self.loc {
            self.settings
                .remember_folder(dir, Some((self.sort_col.as_key(), !self.sort_asc)), None);
        }
    }

    fn set_view_mode(&mut self, v: ViewMode) {
        self.view_mode = v;
        self.default_view = v;
        self.settings.set_value("view", json!(v.as_str()));
        if let Location::Dir(dir) = &self.loc {
            self.settings.remember_folder(dir, None, Some(v.as_str()));
        }
    }

    fn bottom_panel_height_log(&self) -> i32 {
        let rows = if self.req.mode == DialogMode::Save
            || (self.req.mode == DialogMode::SaveFiles && !self.req.files.is_empty())
        {
            3
        } else {
            2
        };
        9 + 11 + rows * 23 + (rows - 1) * 7
    }

    fn build_answer(&self, paths: Vec<PathBuf>) -> DialogResult {
        let folder = paths
            .first()
            .and_then(|p| {
                if self.req.mode == DialogMode::Folder {
                    Some(p.as_path())
                } else {
                    p.parent()
                }
            });
        let name = if paths.len() == 1 && matches!(self.req.mode, DialogMode::Open | DialogMode::Save) {
            paths[0].file_name().and_then(|s| s.to_str())
        } else {
            None
        };
        self.settings.remember(&self.req.app_id, folder, name);
        let choices = self
            .req
            .choices
            .iter()
            .map(|c| (c.id.clone(), c.value.clone()))
            .collect();
        DialogResult {
            code: 0,
            paths,
            filter_index: if self.req.filters.is_empty() {
                None
            } else {
                Some(self.filter_index)
            },
            choices,
        }
    }

    fn state_json(&self) -> serde_json::Value {
        let rows: Vec<&str> = self.entries.iter().map(|e| e.name.as_str()).collect();
        json!({
            "mode": self.req.mode.as_str(),
            "title": self.req.title,
            "folder": self.loc.current_dir().map(|p| p.display().to_string()),
            "view": self.view_mode.as_str(),
            "name": self.name_input.text,
            "filter": self.current_filter().map(FileFilter::label),
            "rows": rows,
            "collapsed": self.collapsed,
            "theme": if self.light { "light" } else { "dark" },
            "nav_visible": self.nav_visible,
            "search": self.search_input.text,
            "search_recursive": self.search_recursive,
        })
    }
}

// ---------------------------------------------------------------------------
// Frame Renderer
// ---------------------------------------------------------------------------

struct RenderOut {
    hits: Vec<HitBox>,
    nav_rect: Rect,
    list_rect: Rect,
    nav_scrollbar: Option<VScrollbar>,
    list_scrollbar: Option<VScrollbar>,
    name_rect: Rect,
    addr_rect: Rect,
    search_rect: Rect,
    organize_rect: Rect,
    view_rect: Rect,
    filter_rect: Rect,
}

fn localized_pin_label(p: &Path) -> String {
    let home = paths::home_dir();
    if p == home {
        return i18n::t(MsgKey::Home).to_string();
    }
    if p == home.join("Desktop") {
        return i18n::t(MsgKey::Desktop).to_string();
    }
    if p == home.join("Documents") {
        return i18n::t(MsgKey::Documents).to_string();
    }
    if p == home.join("Downloads") {
        return i18n::t(MsgKey::Downloads).to_string();
    }
    if p == home.join("Pictures") {
        return i18n::t(MsgKey::Pictures).to_string();
    }
    if p == home.join("Music") {
        return i18n::t(MsgKey::Music).to_string();
    }
    if p == home.join("Videos") {
        return i18n::t(MsgKey::Videos).to_string();
    }
    p.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_else(|| i18n::tr("Folder"))
        .to_string()
}

fn localized_type_label(raw: &str) -> std::borrow::Cow<'_, str> {
    if i18n::current_locale() == "en" {
        return std::borrow::Cow::Borrowed(raw);
    }
    let exact = i18n::tr_dyn(raw);
    if exact.as_ref() != raw {
        return exact;
    }
    if let Some(ext) = raw.strip_suffix(" File") {
        return std::borrow::Cow::Owned(format!("{} {ext}", i18n::tr("File")));
    }
    if let Some(ext) = raw.strip_suffix(" Audio") {
        return std::borrow::Cow::Owned(format!("{} {ext}", i18n::tr("Audio")));
    }
    std::borrow::Cow::Borrowed(raw)
}

fn render_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut AssetIcons,
    st: &ChooserState,
    scale: f32,
) -> RenderOut {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let pal = st.palette();
    let mut hits = Vec::with_capacity(96);
    // Thumbnail priority: drop queued decodes of another folder or of items no longer drawn,
    // so what this frame shows is decoded first.
    icons.set_thumb_scope(match &st.loc {
        Location::Dir(d) => Some(d.as_path()),
        _ => None,
    });
    icons.begin_thumb_frame();

    surf.clear(pal.bg);
    let (asc, _, lh) = text.line_metrics(UI_LPX, scale, FontRole::UiRegular);
    let px1 = (1.0 * scale).round().max(1.0) as i32;
    let px2 = (2.0 * scale).round().max(2.0) as i32;

    // -----------------------------------------------------------------------
    // 1. Top Chrome Bar (37 logical px: Back/Fwd/Recent/Up + Address + Search)
    // -----------------------------------------------------------------------
    let chrome_h = s(CHROME_H);
    surf.fill_rect(0, 0, pw, chrome_h, pal.chrome);
    surf.fill_rect(0, chrome_h - px1, pw, px1, pal.chrome_line);

    let mut cx = s(5);
    let nav_specs = [
        (HitId::Back, 'l', 29, !st.back_stack.is_empty()),
        (HitId::Forward, 'r', 29, !st.fwd_stack.is_empty()),
        (HitId::RecentLocs, 'd', 16, !st.addr_history.is_empty()),
        (HitId::Up, 'u', 25, st.loc != Location::ThisPc),
    ];
    for (hid, dir, w_log, enabled) in nav_specs {
        let bw = s(w_log);
        let r = Rect::new(cx, 0, bw, chrome_h);
        let col = if !enabled {
            pal.disabled
        } else if st.hover.as_ref() == Some(&hid) {
            pal.arrow_hover
        } else {
            pal.text
        };
        let mid_x = r.x + r.w / 2;
        let mid_y = r.y + r.h / 2;
        if dir == 'd' {
            draw_chevron(surf, mid_x, mid_y, 'd', s(3), px1, col);
        } else {
            draw_nav_arrow(surf, mid_x, mid_y, dir, scale, col);
        }
        hits.push(HitBox { rect: r, id: hid });
        cx += bw;
    }
    cx += s(1);

    let right_margin = s(12);
    let gap = s(12);
    let avail_w = (pw - cx - right_margin - gap).max(s(220));
    let search_w = (avail_w / 5).clamp(s(120), s(330));
    let addr_w = (avail_w - search_w).max(s(100));
    let field_h = s(22);
    let field_y = (chrome_h - field_h) / 2;

    // Address bar
    let addr_rect = Rect::new(cx, field_y, addr_w, field_h);
    pal.fill_box(surf, addr_rect.x, addr_rect.y, addr_rect.w, addr_rect.h, 6, scale, pal.nav);
    let addr_bdr = if st.focus == FocusTarget::AddressEdit {
        pal.field_focus
    } else {
        pal.border
    };
    pal.stroke_box(surf, addr_rect.x, addr_rect.y, addr_rect.w, addr_rect.h, 6, px1, scale, addr_bdr);

    // Location icon inside address bar
    let loc_icon = match st.loc {
        Location::ThisPc => ("this_pc", "computer"),
        Location::Recent => ("qa_recent", "document-open-recent"),
        Location::Network => ("network", "network-workgroup"),
        Location::Trash => ("trash_empty", "user-trash"),
        Location::Dir(_) => ("folder", "folder"),
    };
    if let Some(ic) = icons.load(loc_icon.0, loc_icon.1, s(16) as u32) {
        surf.blit_icon(addr_rect.x + s(4), addr_rect.y + s(3), ic);
    }

    let refresh_w = s(21);
    let drop_w = s(18);
    let refresh_rect = Rect::new(
        addr_rect.x + addr_rect.w - refresh_w - px1,
        addr_rect.y + px1,
        refresh_w,
        addr_rect.h - px1 * 2,
    );
    let drop_rect = Rect::new(
        refresh_rect.x - px1 - drop_w,
        addr_rect.y + px1,
        drop_w,
        addr_rect.h - px1 * 2,
    );
    surf.fill_rect(refresh_rect.x - px1, addr_rect.y, px1, addr_rect.h, pal.border);

    if st.focus == FocusTarget::AddressEdit {
        let edit_r = Rect::new(
            addr_rect.x + s(22),
            addr_rect.y,
            (drop_rect.x - (addr_rect.x + s(22))).max(s(20)),
            addr_rect.h,
        );
        draw_text_input(
            surf,
            text,
            &edit_r,
            &st.addr_input,
            TextInputStyle { focused: true, placeholder: None, right_pad: s(4) },
            scale,
            &pal,
        );
        hits.push(HitBox {
            rect: edit_r,
            id: HitId::AddrEmpty,
        });
    } else {
        let crumbs = build_breadcrumbs(&st.loc, &st.drives);
        let chev_w = s(15);
        let crumbs_left = addr_rect.x + s(24);
        let crumbs_right = drop_rect.x - s(2);
        let items_w: Vec<(usize, i32)> = crumbs
            .iter()
            .enumerate()
            .map(|(i, (lbl, _))| {
                (
                    i,
                    text.measure_width(lbl, UI_LPX, scale, FontRole::UiRegular) + s(8),
                )
            })
            .collect();
        let mut start_idx = 0usize;
        let max_span = (crumbs_right - crumbs_left - chev_w).max(s(40));
        while items_w.len() - start_idx > 1 {
            let total: i32 = items_w[start_idx..].iter().map(|(_, w)| w + chev_w).sum();
            if total <= max_span {
                break;
            }
            start_idx += 1;
        }
        let mut bx = crumbs_left;
        // Leading chevron (or « when truncated)
        if start_idx > 0 {
            let ty = addr_rect.y + (addr_rect.h - lh) / 2 + asc;
            surf.draw_text(text, bx + s(3), ty, bx + chev_w, "«", UI_LPX, scale, FontRole::UiRegular, pal.text);
        } else {
            draw_chevron(surf, bx + chev_w / 2, addr_rect.y + addr_rect.h / 2, 'r', s(3), px1, pal.text);
        }
        bx += chev_w;
        for &(ci, cw) in &items_w[start_idx..] {
            if bx + cw > crumbs_right {
                break;
            }
            let cr = Rect::new(bx, addr_rect.y + px1, cw, addr_rect.h - px1 * 2);
            let hid = HitId::Crumb(ci);
            if st.hover.as_ref() == Some(&hid) {
                surf.fill_rect(cr.x, cr.y, cr.w, cr.h, pal.crumb_hover);
            }
            let ty = cr.y + (cr.h - lh) / 2 + asc;
            surf.draw_text(
                text,
                cr.x + s(4),
                ty,
                cr.x + cr.w - s(2),
                &crumbs[ci].0,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            hits.push(HitBox { rect: cr, id: hid });
            bx += cw;
            if bx + chev_w <= crumbs_right {
                draw_chevron(
                    surf,
                    bx + chev_w / 2,
                    addr_rect.y + addr_rect.h / 2,
                    'r',
                    s(3),
                    px1,
                    pal.text,
                );
                bx += chev_w;
            }
        }
        if bx < crumbs_right {
            hits.push(HitBox {
                rect: Rect::new(bx, addr_rect.y, crumbs_right - bx, addr_rect.h),
                id: HitId::AddrEmpty,
            });
        }
        // Keep items_w used cleanly
        let _ = items_w.len();
    }

    if st.hover.as_ref() == Some(&HitId::AddrDrop) {
        surf.fill_rect(drop_rect.x, drop_rect.y, drop_rect.w, drop_rect.h, pal.crumb_near);
    }
    draw_chevron(
        surf,
        drop_rect.x + drop_rect.w / 2,
        drop_rect.y + drop_rect.h / 2,
        'd',
        s(3),
        px1,
        pal.text,
    );
    hits.push(HitBox {
        rect: drop_rect,
        id: HitId::AddrDrop,
    });

    if st.hover.as_ref() == Some(&HitId::Refresh) {
        surf.fill_rect(refresh_rect.x, refresh_rect.y, refresh_rect.w, refresh_rect.h, pal.crumb_near);
    }
    draw_refresh_icon(
        surf,
        refresh_rect.x + refresh_rect.w / 2,
        refresh_rect.y + refresh_rect.h / 2,
        scale,
        pal.text,
    );
    hits.push(HitBox {
        rect: refresh_rect,
        id: HitId::Refresh,
    });

    // Search box
    let search_rect = Rect::new(addr_rect.x + addr_rect.w + gap, field_y, search_w, field_h);
    pal.fill_box(surf, search_rect.x, search_rect.y, search_rect.w, search_rect.h, 6, scale, pal.nav);
    let search_bdr = if st.focus == FocusTarget::SearchBox {
        pal.field_focus
    } else {
        pal.border
    };
    pal.stroke_box(surf, search_rect.x, search_rect.y, search_rect.w, search_rect.h, 6, px1, scale, search_bdr);
    let ph_text = format!("{} {}", i18n::t(MsgKey::Search), st.loc.label());
    draw_text_input(
        surf,
        text,
        &search_rect,
        &st.search_input,
        TextInputStyle {
            focused: st.focus == FocusTarget::SearchBox,
            placeholder: Some(&ph_text),
            right_pad: s(24),
        },
        scale,
        &pal,
    );
    let clear_rect = Rect::new(
        search_rect.x + search_rect.w - s(22),
        search_rect.y,
        s(22),
        search_rect.h,
    );
    if !st.search_input.text.is_empty() {
        let gx = clear_rect.x + clear_rect.w / 2;
        let gy = clear_rect.y + clear_rect.h / 2;
        let arm = s(4);
        draw_line(surf, gx - arm, gy - arm, gx + arm, gy + arm, px1, pal.text);
        draw_line(surf, gx + arm, gy - arm, gx - arm, gy + arm, px1, pal.text);
        hits.push(HitBox {
            rect: clear_rect,
            id: HitId::SearchClear,
        });
    } else {
        draw_search_icon(
            surf,
            search_rect.x + search_rect.w - s(13),
            search_rect.y + search_rect.h / 2,
            scale,
            pal.search_glyph,
        );
    }
    hits.push(HitBox {
        rect: search_rect.clone(),
        id: HitId::SearchBox,
    });

    // -----------------------------------------------------------------------
    // 2. Command Bar & Body Split (hidden when Save dialog is collapsed)
    // -----------------------------------------------------------------------
    let bottom_h = s(st.bottom_panel_height_log());
    let bottom_y = (ph - bottom_h).max(chrome_h);

    let mut nav_rect = Rect::new(0, 0, 0, 0);
    let mut list_rect = Rect::new(0, 0, 0, 0);
    let mut nav_scrollbar: Option<VScrollbar> = None;
    let mut list_scrollbar: Option<VScrollbar> = None;
    let mut organize_rect = Rect::new(0, 0, 0, 0);
    let mut view_rect = Rect::new(0, 0, 0, 0);

    if !st.collapsed && bottom_y > chrome_h + s(CMDBAR_H) {
        let cmd_y = chrome_h;
        let cmd_h = s(CMDBAR_H);
        surf.fill_rect(0, cmd_y, pw, cmd_h, pal.fd_bar);
        surf.fill_rect(0, cmd_y + cmd_h - px1, pw, px1, pal.fd_bar_line);

        // Organize button
        let org_lbl = i18n::tr("Organize");
        let org_tw = text.measure_width(org_lbl, UI_LPX, scale, FontRole::UiRegular);
        let org_w = org_tw + s(30);
        let btn_h = s(26);
        let btn_y = cmd_y + (cmd_h - btn_h) / 2;
        organize_rect = Rect::new(s(6), btn_y, org_w, btn_h);
        if st.hover.as_ref() == Some(&HitId::Organize) {
            pal.fill_box(
                surf,
                organize_rect.x,
                organize_rect.y,
                organize_rect.w,
                organize_rect.h,
                6,
                scale,
                pal.fd_bar_hover,
            );
        }
        let ty = organize_rect.y + (organize_rect.h - lh) / 2 + asc;
        surf.draw_text(
            text,
            organize_rect.x + s(8),
            ty,
            organize_rect.x + organize_rect.w - s(16),
            org_lbl,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        draw_chevron(
            surf,
            organize_rect.x + organize_rect.w - s(11),
            organize_rect.y + organize_rect.h / 2 + s(1),
            'd',
            s(3),
            px1,
            pal.text,
        );
        hits.push(HitBox {
            rect: organize_rect.clone(),
            id: HitId::Organize,
        });

        // New folder button
        let nf_enabled = st.loc.current_dir().is_some();
        let nf_lbl = i18n::t(MsgKey::NewFolder);
        let nf_tw = text.measure_width(nf_lbl, UI_LPX, scale, FontRole::UiRegular);
        let nf_rect = Rect::new(organize_rect.x + organize_rect.w + s(4), btn_y, nf_tw + s(18), btn_h);
        if nf_enabled && st.hover.as_ref() == Some(&HitId::NewFolder) {
            pal.fill_box(surf, nf_rect.x, nf_rect.y, nf_rect.w, nf_rect.h, 6, scale, pal.fd_bar_hover);
        }
        surf.draw_text(
            text,
            nf_rect.x + s(9),
            ty,
            nf_rect.x + nf_rect.w - s(4),
            nf_lbl,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            if nf_enabled { pal.text } else { pal.disabled },
        );
        hits.push(HitBox {
            rect: nf_rect,
            id: HitId::NewFolder,
        });

        // Views button at right end (42 x 26: left cycle + right chevron)
        let vw = s(42);
        view_rect = Rect::new(pw - s(8) - vw, btn_y, vw, btn_h);
        let v_drop_w = s(14);
        let v_cycle_rect = Rect::new(view_rect.x, view_rect.y, vw - v_drop_w, btn_h);
        let v_drop_rect = Rect::new(view_rect.x + vw - v_drop_w, view_rect.y, v_drop_w, btn_h);
        if st.hover.as_ref() == Some(&HitId::ViewCycle) {
            pal.fill_box(surf, v_cycle_rect.x, v_cycle_rect.y, v_cycle_rect.w, v_cycle_rect.h, 6, scale, pal.fd_bar_hover);
        }
        if st.hover.as_ref() == Some(&HitId::ViewDrop) {
            pal.fill_box(surf, v_drop_rect.x, v_drop_rect.y, v_drop_rect.w, v_drop_rect.h, 6, scale, pal.fd_bar_hover);
        }
        // Classic 3-dot + 3-bar details sheet icon
        let gx = view_rect.x + s(8);
        let gy = view_rect.y + s(7);
        for i in 0..3 {
            let row_y = gy + s(i * 4);
            surf.fill_rect(gx, row_y, s(2), s(2), pal.text);
            surf.fill_rect(gx + s(4), row_y, s(10), s(2), pal.text);
        }
        draw_chevron(
            surf,
            view_rect.x + vw - s(7),
            view_rect.y + btn_h / 2 + s(1),
            'd',
            s(3),
            px1,
            pal.text,
        );
        hits.push(HitBox {
            rect: v_cycle_rect,
            id: HitId::ViewCycle,
        });
        hits.push(HitBox {
            rect: v_drop_rect,
            id: HitId::ViewDrop,
        });

        // -------------------------------------------------------------------
        // Body Split Pane
        // -------------------------------------------------------------------
        let body_y = cmd_y + cmd_h;
        let body_h = (bottom_y - body_y).max(0);
        let split_w = s(3);
        let nav_w = if st.nav_visible {
            s(st.nav_width_log).clamp(s(120), (pw / 2).max(s(140)))
        } else {
            0
        };

        // Left Navigation Pane
        if st.nav_visible && body_h > 0 {
            nav_rect = Rect::new(0, body_y, nav_w, body_h);
            surf.fill_rect(nav_rect.x, nav_rect.y, nav_rect.w, nav_rect.h, pal.nav);

            let nav_items = st.nav_items();
            let row_h = s(NAV_ROW_H);
            let total_h: i32 = nav_items
                .iter()
                .map(|it| if matches!(it.kind, NavKind::Spacer) { s(12) } else { row_h })
                .sum();
            let need_sb = total_h > body_h;
            let sb_w = if need_sb { s(SCROLL_W) } else { 0 };
            let content_w = nav_w - sb_w;

            let mut ny = body_y + s(2);
            for (idx, it) in nav_items.iter().enumerate().skip(st.nav_scroll) {
                let ih = if matches!(it.kind, NavKind::Spacer) {
                    s(12)
                } else {
                    row_h
                };
                if ny + ih > body_y + body_h {
                    // Draw partially visible row cleanly clipped by bottom_y if it fits > 50%
                    if ny >= body_y + body_h - s(6) {
                        break;
                    }
                }
                if !matches!(it.kind, NavKind::Spacer) {
                    let clip_h = ih.min((body_y + body_h - ny).max(0));
                    let rr = Rect::new(0, ny, content_w, clip_h);
                    let is_active = match (&it.kind, &st.loc) {
                        (NavKind::PinnedDir(p), Location::Dir(cur)) => p == cur,
                        (NavKind::Drive(p), Location::Dir(cur)) => p == cur,
                        (NavKind::ThisPcHeader, Location::ThisPc) => true,
                        (NavKind::Recent, Location::Recent) => true,
                        (NavKind::Network, Location::Network) => true,
                        (NavKind::Trash, Location::Trash) => true,
                        _ => false,
                    };
                    let hid = HitId::NavRow(idx);
                    if is_active {
                        if pal.rounded {
                            let pill_x = rr.x + s(4);
                            let pill_w = (rr.w - s(8)).max(1);
                            pal.fill_box(surf, pill_x, rr.y + px1, pill_w, (rr.h - px1 * 2).max(1), 6, scale, pal.nav_current);
                            let ind_h = (rr.h - s(8)).max(s(8));
                            let ind_y = rr.y + (rr.h - ind_h) / 2;
                            pal.fill_box(surf, pill_x + s(2), ind_y, s(3).max(2), ind_h, 2, scale, pal.accent);
                        } else {
                            surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.nav_current);
                        }
                    } else if st.hover.as_ref() == Some(&hid) {
                        if pal.rounded {
                            pal.fill_box(surf, rr.x + s(4), rr.y + px1, (rr.w - s(8)).max(1), (rr.h - px1 * 2).max(1), 6, scale, pal.nav_hover);
                        } else {
                            surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.nav_hover);
                        }
                    }
                    let ix = s(14) + it.indent * s(12);
                    let iy = ny + (ih - s(16)) / 2;
                    if iy + s(16) <= body_y + body_h {
                        if let Some(ic) = icons.load(&it.icon_key, it.fallback_icon, s(16) as u32) {
                            surf.blit_icon(ix, iy, ic);
                        }
                    }
                    let tx = ix + s(20);
                    let max_tx = if it.pinned {
                        content_w - s(22)
                    } else {
                        content_w - s(6)
                    };
                    let ity = ny + (ih - lh) / 2 + asc;
                    if ity <= body_y + body_h {
                        surf.draw_text(
                            text,
                            tx,
                            ity,
                            max_tx,
                            &it.label,
                            UI_LPX,
                            scale,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    }
                    if it.pinned && ny + s(16) <= body_y + body_h {
                        draw_pin_glyph(surf, content_w - s(18), ny + s(6), scale, pal.pin_tint);
                    }
                    hits.push(HitBox { rect: rr, id: hid });
                }
                ny += ih;
            }

            // Nav scrollbar (17px track matching Explorer, draggable thumb + click-to-jump)
            if need_sb {
                let sbx = nav_w - sb_w;
                let visible_rows = (body_h / row_h.max(1)).max(1) as usize;
                let total_rows = nav_items.len().max(1);
                if let Some(sb) = VScrollbar::from_counts(
                    sbx,
                    body_y,
                    sb_w,
                    body_h,
                    visible_rows as i32,
                    total_rows as i32,
                    st.nav_scroll as i32,
                    s(24),
                    s(14).max(14),
                ) {
                    let active = st.hover.as_ref() == Some(&HitId::NavScrollbar)
                        || matches!(st.dragging_sb, Some(ScrollDrag::Nav(_)));
                    draw_vscrollbar(surf, &sb, active, &pal, px1, scale);
                    hits.push(HitBox {
                        rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                        id: HitId::NavScrollbar,
                    });
                    nav_scrollbar = Some(sb);
                }
            }

            // Splitter handle
            surf.fill_rect(nav_w, body_y, split_w, body_h, pal.nav);
            hits.push(HitBox {
                rect: Rect::new(nav_w - s(2), body_y, split_w + s(4), body_h),
                id: HitId::Splitter,
            });
        }

        // Right File List Pane
        let lx = if st.nav_visible { nav_w + split_w } else { 0 };
        let lw = (pw - lx).max(0);
        list_rect = Rect::new(lx, body_y, lw, body_h);
        surf.fill_rect(lx, body_y, lw, body_h, pal.bg);

        if st.loc == Location::ThisPc {
            render_this_pc_pane(surf, text, icons, st, &list_rect, scale, &pal, &mut hits);
        } else if st.view_mode == ViewMode::Details {
            list_scrollbar =
                render_details_pane(surf, text, icons, st, &list_rect, scale, &pal, &mut hits);
        } else {
            list_scrollbar =
                render_icons_pane(surf, text, icons, st, &list_rect, scale, &pal, &mut hits);
        }

        hits.push(HitBox {
            rect: list_rect.clone(),
            id: HitId::FileListBg,
        });
    }

    // -----------------------------------------------------------------------
    // 3. Bottom Panel (fd_bottom bg, File name, Save as type / Filter, Buttons)
    // -----------------------------------------------------------------------
    surf.fill_rect(0, bottom_y, pw, ph - bottom_y, pal.fd_bottom);
    surf.fill_rect(0, bottom_y, pw, px1, pal.fd_bottom_line);

    let pad_l = s(12);
    let pad_r = s(12);
    let pad_t = s(9);
    let row_gap = s(7);
    let field_box_h = s(23);
    let col_gap = s(8);

    // Row 1: File name / Folder box (+ inline filter dropdown in Open mode!)
    let r1_y = bottom_y + pad_t;
    let name_lbl = if matches!(st.req.mode, DialogMode::Folder | DialogMode::SaveFiles) {
        i18n::tr("Folder:")
    } else {
        i18n::tr("File name:")
    };
    let nlw = text.measure_width(name_lbl, UI_LPX, scale, FontRole::UiRegular);
    let save_type_lbl = i18n::tr("Save as type:");
    let tlw = if st.req.mode == DialogMode::Save {
        text.measure_width(save_type_lbl, UI_LPX, scale, FontRole::UiRegular)
    } else {
        0
    };
    let lab_w = s(86).max(nlw + s(4)).max(tlw + s(4)).min(s(160));
    let r1_ty = r1_y + (field_box_h - lh) / 2 + asc;
    surf.draw_text(
        text,
        pad_l + lab_w - nlw,
        r1_ty,
        pad_l + lab_w,
        name_lbl,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    let name_x = pad_l + lab_w + col_gap;
    let show_open_filter = st.req.mode == DialogMode::Open && !st.req.filters.is_empty();
    let row_avail = (pw - pad_r - name_x).max(s(120));
    let open_filter_w = if show_open_filter {
        let max_fit = (row_avail - col_gap - s(80)).max(s(64));
        let prop = (row_avail * 38 / 100).max(s(64));
        s(230).min(max_fit).min(prop.max(s(120).min(max_fit)))
    } else {
        0
    };
    let name_w = (row_avail - if show_open_filter { open_filter_w + col_gap } else { 0 })
        .max(s(64));
    let name_rect = Rect::new(name_x, r1_y, name_w, field_box_h);
    let name_bdr = if st.focus == FocusTarget::FileName {
        pal.accent
    } else if st.hover.as_ref() == Some(&HitId::NameInput)
        || st.hover.as_ref() == Some(&HitId::NameDrop)
    {
        pal.fd_field_hover
    } else {
        pal.fd_field_border
    };
    pal.fill_box(surf, name_rect.x, name_rect.y, name_rect.w, name_rect.h, 6, scale, pal.fd_field);
    pal.stroke_box(surf, name_rect.x, name_rect.y, name_rect.w, name_rect.h, 6, px1, scale, name_bdr);
    draw_text_input(
        surf,
        text,
        &name_rect,
        &st.name_input,
        TextInputStyle {
            focused: st.focus == FocusTarget::FileName,
            placeholder: None,
            right_pad: s(20),
        },
        scale,
        &pal,
    );
    let name_drop_rect = Rect::new(
        name_rect.x + name_rect.w - s(20),
        name_rect.y,
        s(20),
        name_rect.h,
    );
    draw_chevron(
        surf,
        name_rect.x + name_rect.w - s(11),
        name_rect.y + name_rect.h / 2 + s(1),
        'd',
        s(3),
        px1,
        pal.text,
    );
    hits.push(HitBox {
        rect: name_drop_rect,
        id: HitId::NameDrop,
    });
    hits.push(HitBox {
        rect: name_rect.clone(),
        id: HitId::NameInput,
    });

    let mut filter_rect = Rect::new(0, 0, 0, 0);
    if show_open_filter {
        let fx = name_rect.x + name_rect.w + col_gap;
        filter_rect = Rect::new(fx, r1_y, open_filter_w, field_box_h);
        draw_filter_combo(surf, text, &filter_rect, st, true, scale, &pal);
        hits.push(HitBox {
            rect: filter_rect.clone(),
            id: HitId::FilterDrop,
        });
    }

    // Row 2 (Save As only): Save as type: [dropdown]
    let mut btn_row_y = r1_y + field_box_h + row_gap;
    if st.req.mode == DialogMode::Save {
        let r2_y = btn_row_y;
        let t_lbl = save_type_lbl;
        let r2_ty = r2_y + (field_box_h - lh) / 2 + asc;
        surf.draw_text(
            text,
            pad_l + lab_w - tlw,
            r2_ty,
            pad_l + lab_w,
            t_lbl,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        filter_rect = Rect::new(name_x, r2_y, (pw - pad_r - name_x).max(s(80)), field_box_h);
        draw_filter_combo(
            surf,
            text,
            &filter_rect,
            st,
            !st.req.filters.is_empty(),
            scale,
            &pal,
        );
        if !st.req.filters.is_empty() {
            hits.push(HitBox {
                rect: filter_rect.clone(),
                id: HitId::FilterDrop,
            });
        }
        btn_row_y = r2_y + field_box_h + row_gap;
    } else if st.req.mode == DialogMode::SaveFiles && !st.req.files.is_empty() {
        let r2_y = btn_row_y;
        let files_lbl = i18n::tr("Files:");
        let flw = text.measure_width(files_lbl, UI_LPX, scale, FontRole::UiRegular);
        let r2_ty = r2_y + (field_box_h - lh) / 2 + asc;
        surf.draw_text(
            text,
            pad_l + lab_w - flw,
            r2_ty,
            pad_l + lab_w,
            files_lbl,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        let list_r = Rect::new(name_x, r2_y, (pw - pad_r - name_x).max(s(80)), field_box_h);
        pal.fill_box(surf, list_r.x, list_r.y, list_r.w, list_r.h, 6, scale, pal.fd_field);
        pal.stroke_box(surf, list_r.x, list_r.y, list_r.w, list_r.h, 6, px1, scale, pal.fd_field_border);
        let preview = format!("({}) {}", st.req.files.len(), st.req.files.join(", "));
        let elided = text.elide_right(
            &preview,
            (list_r.w - s(12)).max(s(40)),
            UI_LPX,
            scale,
            FontRole::UiRegular,
        );
        surf.draw_text(
            text,
            list_r.x + s(6),
            r2_ty,
            list_r.x + list_r.w - s(6),
            &elided,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        btn_row_y = r2_y + field_box_h + row_gap;
    }

    // Action Row: Hide Folders (Save) + Portal Choices + Open/Save + Cancel
    let act_h = s(23);
    let act_ty = btn_row_y + (act_h - lh) / 2 + asc;
    let mut choices_min_x = pad_l + s(130);

    if st.req.mode == DialogMode::Save {
        let hide_lbl = if st.collapsed {
            i18n::tr("Browse Folders")
        } else {
            i18n::tr("Hide Folders")
        };
        let hw = text.measure_width(hide_lbl, UI_LPX, scale, FontRole::UiRegular) + s(24);
        let hr = Rect::new(pad_l, btn_row_y, hw, act_h);
        choices_min_x = choices_min_x.max(hr.x + hr.w + s(8));
        let h_col = if st.hover.as_ref() == Some(&HitId::HideFolders) {
            pal.link
        } else {
            pal.text
        };
        draw_chevron(
            surf,
            hr.x + s(9),
            hr.y + hr.h / 2,
            if st.collapsed { 'd' } else { 'u' },
            s(3),
            px1,
            h_col,
        );
        surf.draw_text(
            text,
            hr.x + s(20),
            act_ty,
            hr.x + hr.w,
            hide_lbl,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            h_col,
        );
        hits.push(HitBox {
            rect: hr,
            id: HitId::HideFolders,
        });
    }

    // Always display requesting app_id visibly in dialog chrome when provided.
    let app_badge_x = if st.req.mode == DialogMode::Save {
        choices_min_x
    } else {
        pad_l
    };

    // Cancel & Accept buttons at right end
    let cancel_lbl = i18n::t(MsgKey::Cancel);
    let can_tw = text.measure_width(cancel_lbl, UI_LPX, scale, FontRole::UiRegular);
    let cancel_w = (can_tw + s(28)).max(s(88));
    let accept_tw = text.measure_width(&st.req.accept_label, UI_LPX, scale, FontRole::UiRegular);
    let accept_w = (accept_tw + s(32)).max(s(88));
    let cancel_rect = Rect::new(pw - pad_r - cancel_w, btn_row_y, cancel_w, act_h);
    let accept_rect = Rect::new(cancel_rect.x - col_gap - accept_w, btn_row_y, accept_w, act_h);

    if !st.req.app_id.is_empty() {
        let app_max_w = (accept_rect.x - app_badge_x - s(16)).max(0);
        if app_max_w > s(48) {
            let badge_txt = format!("{}: {}", i18n::tr("App"), st.req.app_id);
            let elided = text.elide_right(&badge_txt, app_max_w, UI_LPX, scale, FontRole::UiRegular);
            let bw = text.measure_width(&elided, UI_LPX, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                app_badge_x,
                act_ty,
                app_badge_x + app_max_w,
                &elided,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
            choices_min_x = choices_min_x.max(app_badge_x + bw + s(10));
        }
    }

    // Portal choices (left of Accept button)
    let mut ch_x = accept_rect.x - s(14);
    for (ci, ch) in st.req.choices.iter().enumerate().rev() {
        if ch.is_check() {
            let cw = text.measure_width(&ch.label, UI_LPX, scale, FontRole::UiRegular) + s(22);
            ch_x -= cw;
            if ch_x > choices_min_x {
                let cr = Rect::new(ch_x, btn_row_y, cw, act_h);
                let box_sz = s(13);
                let by = cr.y + (cr.h - box_sz) / 2;
                let checked = ch.value == "true";
                if checked {
                    pal.fill_box(surf, cr.x, by, box_sz, box_sz, 3, scale, pal.accent);
                    // Crisp tick in the ink that reads on the accent
                    draw_line(
                        surf,
                        cr.x + s(3),
                        by + s(7),
                        cr.x + s(5),
                        by + s(10),
                        px1,
                        pal.on_accent,
                    );
                    draw_line(
                        surf,
                        cr.x + s(5),
                        by + s(10),
                        cr.x + s(10),
                        by + s(4),
                        px1,
                        pal.on_accent,
                    );
                } else {
                    pal.fill_box(surf, cr.x, by, box_sz, box_sz, 3, scale, pal.fd_field);
                    pal.stroke_box(surf, cr.x, by, box_sz, box_sz, 3, px1, scale, pal.fd_field_border);
                }
                surf.draw_text(
                    text,
                    cr.x + box_sz + s(6),
                    act_ty,
                    cr.x + cr.w,
                    &ch.label,
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                hits.push(HitBox {
                    rect: cr,
                    id: HitId::ChoiceCheck(ci),
                });
            }
            ch_x -= s(10);
        } else {
            let cur_lbl = ch
                .values
                .iter()
                .find(|(id, _)| id == &ch.value)
                .map(|(_, l)| l.as_str())
                .unwrap_or("");
            let combo_w = (text.measure_width(cur_lbl, UI_LPX, scale, FontRole::UiRegular) + s(28))
                .clamp(s(90), s(160));
            let lbl_txt = if ch.label.ends_with(':') {
                ch.label.clone()
            } else {
                format!("{}:", ch.label)
            };
            let lw_txt = text.measure_width(&lbl_txt, UI_LPX, scale, FontRole::UiRegular);
            let total_w = lw_txt + s(6) + combo_w;
            ch_x -= total_w;
            if ch_x > choices_min_x {
                surf.draw_text(
                    text,
                    ch_x,
                    act_ty,
                    ch_x + lw_txt + s(4),
                    &lbl_txt,
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                let cb_r = Rect::new(ch_x + lw_txt + s(6), btn_row_y, combo_w, act_h);
                pal.fill_box(surf, cb_r.x, cb_r.y, cb_r.w, cb_r.h, 6, scale, pal.fd_field);
                pal.stroke_box(surf, cb_r.x, cb_r.y, cb_r.w, cb_r.h, 6, px1, scale, pal.fd_field_border);
                surf.draw_text(
                    text,
                    cb_r.x + s(6),
                    act_ty,
                    cb_r.x + cb_r.w - s(18),
                    cur_lbl,
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                draw_chevron(
                    surf,
                    cb_r.x + cb_r.w - s(10),
                    cb_r.y + cb_r.h / 2,
                    'd',
                    s(3),
                    px1,
                    pal.text,
                );
                hits.push(HitBox {
                    rect: cb_r,
                    id: HitId::ChoiceCombo(ci),
                });
            }
            ch_x -= s(10);
        }
    }

    // Default Accept button (button fill + 2px accent border, rounded or sharp per UiStyle)
    let acc_hov = st.hover.as_ref() == Some(&HitId::Accept);
    let acc_prs = st.pressed.as_ref() == Some(&HitId::Accept) && acc_hov;
    pal.fill_box(
        surf,
        accept_rect.x,
        accept_rect.y,
        accept_rect.w,
        accept_rect.h,
        6,
        scale,
        if acc_prs {
            pal.button_pressed
        } else if acc_hov {
            pal.button_hover
        } else {
            pal.button
        },
    );
    pal.stroke_box(
        surf,
        accept_rect.x,
        accept_rect.y,
        accept_rect.w,
        accept_rect.h,
        6,
        px2,
        scale,
        pal.accent,
    );
    surf.draw_text(
        text,
        accept_rect.x + (accept_rect.w - accept_tw) / 2,
        act_ty + if acc_prs { px1 } else { 0 },
        accept_rect.x + accept_rect.w - s(4),
        &st.req.accept_label,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    hits.push(HitBox {
        rect: accept_rect,
        id: HitId::Accept,
    });

    // Cancel button
    let can_hov = st.hover.as_ref() == Some(&HitId::Cancel);
    let can_prs = st.pressed.as_ref() == Some(&HitId::Cancel) && can_hov;
    pal.fill_box(
        surf,
        cancel_rect.x,
        cancel_rect.y,
        cancel_rect.w,
        cancel_rect.h,
        6,
        scale,
        if can_prs {
            pal.button_pressed
        } else if can_hov {
            pal.button_hover
        } else {
            pal.button
        },
    );
    pal.stroke_box(
        surf,
        cancel_rect.x,
        cancel_rect.y,
        cancel_rect.w,
        cancel_rect.h,
        6,
        px1,
        scale,
        if can_prs || can_hov {
            pal.button_border_hover
        } else {
            pal.button_border
        },
    );
    surf.draw_text(
        text,
        cancel_rect.x + (cancel_rect.w - can_tw) / 2,
        act_ty + if can_prs { px1 } else { 0 },
        cancel_rect.x + cancel_rect.w - s(4),
        cancel_lbl,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    hits.push(HitBox {
        rect: cancel_rect,
        id: HitId::Cancel,
    });

    RenderOut {
        hits,
        nav_rect,
        list_rect,
        nav_scrollbar,
        list_scrollbar,
        name_rect,
        addr_rect,
        search_rect,
        organize_rect,
        view_rect,
        filter_rect,
    }
}

fn draw_filter_combo(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: &Rect,
    st: &ChooserState,
    enabled: bool,
    scale: f32,
    pal: &Palette,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let px1 = (1.0 * scale).round().max(1.0) as i32;
    let bdr = if enabled && st.hover.as_ref() == Some(&HitId::FilterDrop) {
        pal.fd_field_hover
    } else {
        pal.fd_field_border
    };
    pal.fill_box(surf, rect.x, rect.y, rect.w, rect.h, 6, scale, pal.fd_field);
    pal.stroke_box(surf, rect.x, rect.y, rect.w, rect.h, 6, px1, scale, bdr);
    let lbl = st
        .current_filter()
        .map(FileFilter::label)
        .unwrap_or_else(|| i18n::tr("All files (*.*)").to_string());
    let (asc, _, lh) = text.line_metrics(UI_LPX, scale, FontRole::UiRegular);
    let ty = rect.y + (rect.h - lh) / 2 + asc;
    let avail = (rect.w - s(26)).max(s(24));
    let elided = text.elide_right(&lbl, avail, UI_LPX, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        rect.x + s(6),
        ty,
        rect.x + s(6) + avail,
        &elided,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        if enabled { pal.text } else { pal.disabled },
    );
    draw_chevron(
        surf,
        rect.x + rect.w - s(11),
        rect.y + rect.h / 2 + s(1),
        'd',
        s(3),
        px1,
        if enabled { pal.text } else { pal.disabled },
    );
}

#[allow(clippy::too_many_arguments)]
fn render_details_pane(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut AssetIcons,
    st: &ChooserState,
    area: &Rect,
    scale: f32,
    pal: &Palette,
    hits: &mut Vec<HitBox>,
) -> Option<VScrollbar> {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let px1 = (1.0 * scale).round().max(1.0) as i32;
    let hdr_h = s(HEADER_H);
    let row_h = s(ROW_H);
    let (asc, _, lh) = text.line_metrics(UI_LPX, scale, FontRole::UiRegular);

    let list_h = (area.h - hdr_h).max(0);
    let visible_rows = (list_h / row_h.max(1)).max(1) as usize;
    st.list_geom.set((1, visible_rows));
    let need_sb = st.entries.len() > visible_rows;
    let sb_w = if need_sb { s(SCROLL_W) } else { 0 };
    let content_w = (area.w - sb_w).max(0);

    // Column headers (Name, Date modified, Type, Size)
    let cols = [
        (SortCol::Name, i18n::t(MsgKey::Name), s(st.col_widths_log[0])),
        (SortCol::Date, i18n::t(MsgKey::DateModified), s(st.col_widths_log[1])),
        (SortCol::Type, i18n::tr("Type"), s(st.col_widths_log[2])),
        (SortCol::Size, i18n::tr("Size"), s(st.col_widths_log[3])),
    ];
    let mut cx = area.x;
    let mut col_rects = Vec::with_capacity(4);
    for (col, label, cw) in cols {
        let clamped_w = cw.min((area.x + content_w - cx).max(0));
        let cr = Rect::new(cx, area.y, clamped_w, hdr_h);
        let hid = HitId::ColHeader(col);
        if st.hover.as_ref() == Some(&hid) {
            surf.fill_rect(cr.x, cr.y, cr.w, cr.h, pal.head_hover);
        }
        let ty = cr.y + (cr.h - lh) / 2 + asc;
        if cr.w > s(12) {
            surf.draw_text(
                text,
                cr.x + s(6),
                ty,
                cr.x + cr.w - s(16),
                label,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.head_text,
            );
            if st.sort_col == col {
                draw_sort_triangle(
                    surf,
                    cr.x + cr.w - s(10),
                    cr.y + cr.h / 2,
                    !st.sort_asc,
                    scale,
                    pal.head_text,
                );
            }
            surf.fill_rect(cr.x + cr.w - px1, cr.y, px1, cr.h, pal.head_line);
        }
        hits.push(HitBox {
            rect: cr.clone(),
            id: hid,
        });
        col_rects.push(cr);
        cx += clamped_w;
    }
    let total_cols_w = (cx - area.x).min(content_w);
    surf.fill_rect(area.x, area.y + hdr_h - px1, total_cols_w, px1, pal.head_line);

    if st.entries.is_empty() {
        let msg = if !st.search_input.text.is_empty() {
            i18n::tr("No items match your search.")
        } else {
            i18n::tr("This folder is empty.")
        };
        let mw = text.measure_width(msg, UI_LPX, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            area.x + (content_w - mw) / 2,
            area.y + hdr_h + s(24) + asc,
            area.x + content_w - s(8),
            msg,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.placeholder,
        );
        return None;
    }

    // Rows
    let mut ry = area.y + hdr_h + px1;
    let list_focused = st.focus == FocusTarget::FileList && st.list_has_focus_ring;
    for (idx, ent) in st.entries.iter().enumerate().skip(st.list_scroll) {
        if ry + row_h > area.y + area.h {
            break;
        }
        let rr = Rect::new(area.x, ry, total_cols_w.max(content_w), row_h);
        let is_sel = st.selected.contains(&idx);
        let hid = HitId::FileRow(idx);
        if is_sel {
            let bg = if list_focused { pal.selfocus } else { pal.sel };
            if pal.rounded {
                pal.fill_box(surf, area.x + s(4), ry + px1, (total_cols_w - s(8)).max(1), (row_h - px1 * 2).max(1), 6, scale, bg);
            } else {
                surf.fill_rect(area.x, ry, total_cols_w, row_h, bg);
            }
        } else if st.hover.as_ref() == Some(&hid) {
            if pal.rounded {
                pal.fill_box(surf, area.x + s(4), ry + px1, (total_cols_w - s(8)).max(1), (row_h - px1 * 2).max(1), 6, scale, pal.hover);
            } else {
                surf.fill_rect(area.x, ry, total_cols_w, row_h, pal.hover);
            }
        }

        // Col 0: Icon + Name (or Inline Rename box)
        let c0 = &col_rects[0];
        if let Some(ic) = icons.load(&ent.icon_key, ent.fallback_icon, s(16) as u32) {
            surf.blit_icon(c0.x + s(6), ry + (row_h - s(16)) / 2, ic);
        }
        let ty = ry + (row_h - lh) / 2 + asc;
        if st.rename_row == Some(idx) && st.focus == FocusTarget::InlineRename {
            let ren_r = Rect::new(c0.x + s(24), ry + px1, (c0.w - s(28)).max(s(40)), row_h - px1 * 2);
            pal.fill_box(surf, ren_r.x, ren_r.y, ren_r.w, ren_r.h, 4, scale, pal.fd_field);
            pal.stroke_box(surf, ren_r.x, ren_r.y, ren_r.w, ren_r.h, 4, px1, scale, pal.accent);
            draw_text_input(
                surf,
                text,
                &ren_r,
                &st.rename_input,
                TextInputStyle { focused: true, placeholder: None, right_pad: s(4) },
                scale,
                pal,
            );
        } else {
            surf.draw_text(
                text,
                c0.x + s(27),
                ty,
                c0.x + c0.w - s(4),
                &ent.name,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }

        // Col 1: Date modified
        if col_rects[1].w > s(10) {
            surf.draw_text(
                text,
                col_rects[1].x + s(6),
                ty,
                col_rects[1].x + col_rects[1].w - s(4),
                &ent.mtime_text,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }

        // Col 2: Type
        if col_rects[2].w > s(10) {
            let disp_type = localized_type_label(&ent.type_label);
            surf.draw_text(
                text,
                col_rects[2].x + s(6),
                ty,
                col_rects[2].x + col_rects[2].w - s(4),
                disp_type.as_ref(),
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }

        // Col 3: Size (right-aligned)
        if col_rects[3].w > s(10) && !ent.size_text.is_empty() {
            let sw = text.measure_width(&ent.size_text, UI_LPX, scale, FontRole::UiRegular);
            let sx = (col_rects[3].x + col_rects[3].w - s(6) - sw).max(col_rects[3].x + s(4));
            surf.draw_text(
                text,
                sx,
                ty,
                col_rects[3].x + col_rects[3].w - s(4),
                &ent.size_text,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }

        hits.push(HitBox { rect: rr, id: hid });
        ry += row_h;
    }

    // Vertical scrollbar (draggable thumb + track click-jump)
    if need_sb {
        let sbx = area.x + content_w;
        let sby = area.y + hdr_h;
        let sbh = list_h;
        let total = st.entries.len().max(1);
        if let Some(sb) = VScrollbar::from_counts(
            sbx,
            sby,
            sb_w,
            sbh,
            visible_rows as i32,
            total as i32,
            st.list_scroll as i32,
            s(LIST_MIN_THUMB),
            s(14).max(14),
        ) {
            let active = st.hover.as_ref() == Some(&HitId::ListScrollbar)
                || matches!(st.dragging_sb, Some(ScrollDrag::List(_)));
            draw_vscrollbar(surf, &sb, active, pal, px1, scale);
            hits.push(HitBox {
                rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                id: HitId::ListScrollbar,
            });
            return Some(sb);
        }
    }
    None
}

/// Wrap an icon-grid label onto at most 2 lines that each fit `max_w` (as reported by
/// `measure`). Breaks after a space, `_`, `-` or `.` when that keeps a reasonable first line,
/// otherwise mid-word; the ellipsis (`…`) only ever ends line 2.
fn wrap_label_2(name: &str, max_w: i32, measure: &mut dyn FnMut(&str) -> i32) -> Vec<String> {
    const ELL: &str = "\u{2026}";
    if name.is_empty() || measure(name) <= max_w {
        return vec![name.to_string()];
    }
    let chars: Vec<char> = name.chars().collect();
    let prefix = |n: usize| chars[..n].iter().collect::<String>();
    // Longest prefix that fits (width grows with length: binary search).
    let fit = |measure: &mut dyn FnMut(&str) -> i32, src: &[char], suffix: &str| -> usize {
        let (mut lo, mut hi) = (0usize, src.len());
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let cand: String = src[..mid].iter().collect::<String>() + suffix;
            if measure(&cand) <= max_w {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    };
    let k = fit(measure, &chars, "").max(1);
    let mut brk = k;
    if let Some(j) = (1..k).rev().find(|&j| matches!(chars[j - 1], ' ' | '_' | '-' | '.')) {
        if j * 2 >= k {
            brk = j;
        }
    }
    let line1 = prefix(brk).trim_end().to_string();
    let rest: Vec<char> = chars[brk..]
        .iter()
        .copied()
        .skip_while(|c| *c == ' ')
        .collect();
    if rest.is_empty() {
        return vec![line1];
    }
    let rest_s: String = rest.iter().collect();
    if measure(&rest_s) <= max_w {
        return vec![line1, rest_s];
    }
    let m = fit(measure, &rest, ELL);
    let line2: String = rest[..m].iter().collect::<String>().trim_end().to_string() + ELL;
    vec![line1, line2]
}

/// Paint a vertical scrollbar: track, inner edge line, thumb.
fn draw_vscrollbar(surf: &mut ShmSurface, sb: &VScrollbar, active: bool, pal: &Palette, px1: i32, scale: f32) {
    surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
    surf.fill_rect(sb.track_x, sb.track_y, px1, sb.track_h, pal.scroll_edge);
    let thumb = if active { pal.scroll_handle_hover } else { pal.scroll_handle };
    pal.fill_box(
        surf,
        sb.track_x + px1 * 2,
        sb.thumb_y,
        (sb.track_w - px1 * 3).max(px1),
        sb.thumb_h,
        4,
        scale,
        thumb,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_icons_pane(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut AssetIcons,
    st: &ChooserState,
    area: &Rect,
    scale: f32,
    pal: &Palette,
    hits: &mut Vec<HitBox>,
) -> Option<VScrollbar> {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let px1 = (1.0 * scale).round().max(1.0) as i32;
    let (asc, _, lh) = text.line_metrics(UI_LPX, scale, FontRole::UiRegular);
    let (ico_log, cell_w_log, cell_h_log) = match st.view_mode {
        ViewMode::Small => (16, 170, 24),
        ViewMode::List => (16, 200, 22),
        // Cell height = 6 top + icon + 4 gap + 2 label lines (16 each) + bottom padding
        ViewMode::Medium => (48, 92, 96),
        ViewMode::Large => (64, 112, 112),
        ViewMode::XLarge => (96, 144, 144),
        ViewMode::Details => (16, 200, 22),
    };
    let ico_px = s(ico_log);
    let cell_w = s(cell_w_log);
    let cell_h = s(cell_h_log);
    let pad = s(8);
    let cols_full = ((area.w - pad * 2) / cell_w.max(1)).max(1) as usize;
    let vis_rows = ((area.h - pad) / cell_h.max(1)).max(1) as usize;
    let need_sb = st.entries.len() > cols_full * vis_rows;
    let sb_w = if need_sb { s(SCROLL_W) } else { 0 };
    let content_w = (area.w - sb_w).max(0);
    let cols = ((content_w - pad * 2) / cell_w.max(1)).max(1) as usize;
    let vis_items = (cols * vis_rows).max(1);
    st.list_geom.set((cols, vis_items));
    // The grid always starts on a whole row, so scrolling never re-flows items sideways
    let first = st.list_scroll / cols * cols;
    let list_focused = st.focus == FocusTarget::FileList;
    let compact = matches!(st.view_mode, ViewMode::Small | ViewMode::List);

    for (vis_idx, (idx, ent)) in st.entries.iter().enumerate().skip(first).enumerate() {
        let col = vis_idx % cols;
        let row = vis_idx / cols;
        let rx = area.x + pad + (col as i32) * cell_w;
        let ry = area.y + pad + (row as i32) * cell_h;
        if ry + cell_h > area.y + area.h {
            break;
        }
        let rr = Rect::new(rx, ry, cell_w - s(4), cell_h - s(4));
        let hid = HitId::FileRow(idx);
        if st.selected.contains(&idx) {
            pal.fill_box(
                surf,
                rr.x,
                rr.y,
                rr.w,
                rr.h,
                6,
                scale,
                if list_focused { pal.selfocus } else { pal.sel },
            );
        } else if st.hover.as_ref() == Some(&hid) {
            pal.fill_box(surf, rr.x, rr.y, rr.w, rr.h, 6, scale, pal.hover);
        }
        if compact {
            if let Some(ic) = icons.load(&ent.icon_key, ent.fallback_icon, ico_px as u32) {
                surf.blit_icon(rr.x + s(4), rr.y + (rr.h - ico_px) / 2, ic);
            }
            surf.draw_text(
                text,
                rr.x + ico_px + s(8),
                rr.y + (rr.h - lh) / 2 + asc,
                rr.x + rr.w - s(4),
                &ent.name,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        } else {
            let mut drew_thumb = false;
            if !ent.is_dir && AssetIcons::is_thumb_ext(&ent.path) {
                if let Some(th) = icons.get_thumbnail(&ent.path, ico_px as u32) {
                    let tw_i = th.w as i32;
                    let th_i = th.h as i32;
                    let bx = rr.x + (rr.w - tw_i) / 2;
                    let by = rr.y + s(6) + (ico_px - th_i).max(0) / 2;
                    surf.blit_icon(bx, by, th);
                    surf.stroke_rect(bx - px1, by - px1, tw_i + px1 * 2, th_i + px1 * 2, px1, pal.border);
                    drew_thumb = true;
                }
            }
            if !drew_thumb {
                if let Some(ic) = icons.load(&ent.icon_key, ent.fallback_icon, ico_px as u32) {
                    surf.blit_icon(rr.x + (rr.w - ico_px) / 2, rr.y + s(6), ic);
                }
            }
            // Up to 2 centred lines; only line 2 is ellipsized (was a hard cut at ~13 chars).
            let lbl_max_w = (rr.w - s(8)).max(s(24));
            let lines = wrap_label_2(&ent.name, lbl_max_w, &mut |t: &str| {
                text.measure_width(t, UI_LPX, scale, FontRole::UiRegular)
            });
            let line_h = s(16);
            for (li, line) in lines.iter().enumerate() {
                let tw = text.measure_width(line, UI_LPX, scale, FontRole::UiRegular);
                let tx = (rr.x + (rr.w - tw) / 2).max(rr.x + s(4));
                surf.draw_text(
                    text,
                    tx,
                    rr.y + ico_px + s(10) + asc + (li as i32) * line_h,
                    rr.x + rr.w - s(4),
                    line,
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        }
        hits.push(HitBox { rect: rr, id: hid });
    }

    if need_sb {
        let sbx = area.x + content_w;
        if let Some(sb) = VScrollbar::from_counts(
            sbx,
            area.y,
            sb_w,
            area.h,
            vis_rows as i32,
            st.entries.len().div_ceil(cols) as i32,
            (first / cols) as i32,
            s(LIST_MIN_THUMB),
            s(14).max(14),
        ) {
            let active = st.hover.as_ref() == Some(&HitId::ListScrollbar)
                || matches!(st.dragging_sb, Some(ScrollDrag::List(_)));
            draw_vscrollbar(surf, &sb, active, pal, px1, scale);
            hits.push(HitBox {
                rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                id: HitId::ListScrollbar,
            });
            return Some(sb);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn render_this_pc_pane(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut AssetIcons,
    st: &ChooserState,
    area: &Rect,
    scale: f32,
    pal: &Palette,
    hits: &mut Vec<HitBox>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let px1 = (1.0 * scale).round().max(1.0) as i32;
    let (asc, _, lh) = text.line_metrics(UI_LPX, scale, FontRole::UiRegular);

    let hdr = format!("{} ({})", i18n::tr("Devices and drives"), st.drives.len());
    surf.draw_text(
        text,
        area.x + s(18),
        area.y + s(12) + asc,
        area.x + area.w - s(16),
        &hdr,
        UI_LPX,
        scale,
        FontRole::UiBold,
        pal.head_text,
    );
    let hw = text.measure_width(&hdr, UI_LPX, scale, FontRole::UiBold);
    surf.fill_rect(
        area.x + s(26) + hw,
        area.y + s(12) + lh / 2,
        (area.w - s(44) - hw).max(0),
        px1,
        pal.head_line,
    );

    let card_w = s(238);
    let card_h = s(56);
    let gap_x = s(10);
    let gap_y = s(10);
    let cols = ((area.w - s(24)) / (card_w + gap_x)).max(1) as usize;

    for (di, drv) in st.drives.iter().enumerate() {
        let col = di % cols;
        let row = di / cols;
        let cx = area.x + s(18) + (col as i32) * (card_w + gap_x);
        let cy = area.y + s(38) + (row as i32) * (card_h + gap_y);
        if cy + card_h > area.y + area.h {
            break;
        }
        let cr = Rect::new(cx, cy, card_w, card_h);
        let hid = HitId::DriveCard(di);
        if st.hover.as_ref() == Some(&hid) {
            pal.fill_box(surf, cr.x, cr.y, cr.w, cr.h, 8, scale, pal.hover);
        } else if pal.rounded {
            pal.fill_box(surf, cr.x, cr.y, cr.w, cr.h, 8, scale, pal.card2);
            pal.stroke_box(surf, cr.x, cr.y, cr.w, cr.h, 8, px1, scale, pal.border);
        }
        let fallback = if drv.is_network {
            "network-server"
        } else {
            "drive-harddisk"
        };
        if let Some(ic) = icons.load(drv.icon_key(), fallback, s(40) as u32) {
            surf.blit_icon(cr.x + s(6), cr.y + s(8), ic);
        }
        let tx = cr.x + s(54);
        surf.draw_text(
            text,
            tx,
            cr.y + s(6) + asc,
            cr.x + cr.w - s(6),
            &drv.display_name(),
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        if drv.total_bytes > 0 {
            let bar_w = (cr.w - s(62)).max(s(40));
            let bar_h = s(13);
            let by = cr.y + s(23);
            pal.fill_box(surf, tx, by, bar_w, bar_h, 4, scale, pal.progress_track);
            let frac = drv.used_frac();
            let fill_w = ((bar_w as f32) * frac).round() as i32;
            let bar_col = if frac >= 0.90 {
                pal.bar_full
            } else {
                pal.bar_fill
            };
            if fill_w > 0 {
                pal.fill_box(surf, tx, by, fill_w, bar_h, 4, scale, bar_col);
            }
            pal.stroke_box(surf, tx, by, bar_w, bar_h, 4, px1, scale, pal.progress_border);
            let cap_str = if i18n::current_locale() == "en" {
                format!(
                    "{} free of {}",
                    format_bytes_compact(drv.avail_bytes),
                    format_bytes_compact(drv.total_bytes)
                )
            } else {
                format!(
                    "{} {} / {}",
                    i18n::tr("Free space:"),
                    format_bytes_compact(drv.avail_bytes),
                    format_bytes_compact(drv.total_bytes)
                )
            };
            surf.draw_text(
                text,
                tx,
                by + bar_h + s(3) + asc,
                cr.x + cr.w - s(4),
                &cap_str,
                UI_LPX * 0.92,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
        }
        hits.push(HitBox { rect: cr, id: hid });
    }
}

// ---------------------------------------------------------------------------
// Main X11 Event Loop
// ---------------------------------------------------------------------------

pub fn run_chooser_ui(req: DialogRequest, opts: RunOptions) -> DialogResult {
    let t0 = Instant::now();
    shm_surface::configure_glibc_allocator();
    let Some(mut text) = TextEngine::new(None) else {
        return DialogResult {
            code: 2,
            paths: Vec::new(),
            filter_index: None,
            choices: Vec::new(),
        };
    };
    let mut icons = AssetIcons::new();
    run_chooser_ui_with_cache(req, opts, &mut text, &mut icons, t0)
}

pub fn run_chooser_ui_with_cache(
    req: DialogRequest,
    opts: RunOptions,
    text: &mut TextEngine,
    icons: &mut AssetIcons,
    t0: Instant,
) -> DialogResult {
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return DialogResult {
            code: 2,
            paths: Vec::new(),
            filter_index: None,
            choices: Vec::new(),
        };
    };

    let fallback_scale = detect_scale_strict(Some(&conn), screen_num);
    let _ = i18n::reload_active_locale();
    // XKB-aware connection: core key states then carry the active layout group, so typed text
    // follows the US / Ukrainian switch (AltGr, Caps Lock) via the shared `xkb` decoder.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut pkeys = PhysicalKeys::from_connection(&conn);
    let mut keymap = xkb::CoreKeymap::from_connection(&conn);
    let mut level3 = xkb::level3_mask(&conn, &keymap);
    let th = theme::current_theme();
    let light = opts
        .theme_override
        .unwrap_or(th.apps_mode == ThemeMode::Light);
    let accent = theme::hex_to_rgb(&th.accent).unwrap_or((0, 120, 215));

    text.set_mode(match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });

    let settings = DialogSettings::open();
    let mut st = ChooserState::new(req, settings.clone(), light, accent);
    st.sync_theme_from_files(opts.theme_override);
    let theme_path = theme::theme_file();
    let fonts_path = theme::fonts_file();
    let locale_path = i18n::locale_file();
    let mut theme_sig: Option<FileSig> = config::signature(&theme_path);
    let mut fonts_sig: Option<FileSig> = config::signature(&fonts_path);
    let mut locale_sig: Option<FileSig> = config::signature(&locale_path);
    let mut theme_watch = FileWatcher::new(&[
        theme_path.clone(),
        fonts_path.clone(),
        locale_path.clone(),
    ])
    .ok();

    // Geometry: WindowGeomStore + saved size fallback + transient centering
    let geom_store = WindowGeomStore::for_app(APP_NAME).ok();
    let root_win = conn.setup().roots[screen_num].root;
    let parent_xid = crate::placement::parse_parent_xid(&st.req.parent_window);
    let parent_rect =
        parent_xid.and_then(|xid| crate::placement::live_parent_rect(&conn, root_win, xid));
    let place_hint = parent_rect
        .map(|p| (p.x + p.w / 2, p.y + p.h / 2))
        .or_else(|| {
            geom_store
                .as_ref()
                .and_then(|s| s.load("main", fallback_scale))
                .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2))
        });
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);
    let (def_w_log, def_h_log) = settings.saved_size();
    let def_w = ((def_w_log as f32) * scale).round() as u32;
    let def_h = ((def_h_log as f32) * scale).round() as u32;
    let min_w = ((MIN_W as f32) * scale).round() as u32;
    let min_h = ((MIN_H as f32) * scale).round() as u32;

    // Placement: centred over a live caller window, else the saved spot when it is still on a
    // monitor, else centred on the primary monitor. Never off-screen, never 0x0 (monitor layout
    // and HiDPI scale may have changed since the size was saved).
    let saved = geom_store.as_ref().and_then(|s| s.load("main", scale));
    let (want_w, want_h, saved_pos) = match saved {
        Some(g) if g.w > 0 && g.h > 0 => (g.w, g.h, Some((g.x, g.y))),
        _ => (def_w, def_h, None),
    };
    let (init_x, init_y, init_w, init_h) = {
        let scr = &conn.setup().roots[screen_num];
        let full = nfua_common_rs::x11::Rect {
            x: 0,
            y: 0,
            width: i32::from(scr.width_in_pixels),
            height: i32::from(scr.height_in_pixels),
        };
        let wa = nfua_common_rs::x11::workarea(&conn, root_win, full);
        crate::placement::place_dialog(
            want_w,
            want_h,
            min_w,
            min_h,
            saved_pos,
            parent_rect,
            &crate::placement::monitors(&conn, root_win),
            crate::placement::ScreenRect::new(wa.x, wa.y, wa.width, wa.height),
        )
    };
    st.expanded_h_px = init_h;

    // Optional Save-mode collapsed startup
    let start_collapsed = st.req.mode == DialogMode::Save && settings.save_collapsed();
    let actual_h = if start_collapsed {
        st.collapsed = true;
        (((CHROME_H + st.bottom_panel_height_log()) as f32) * scale).round() as u32
    } else {
        init_h
    };

    let Ok(win_obj) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        init_x,
        init_y,
        init_w,
        actual_h,
        min_w,
        if st.collapsed { actual_h } else { min_h },
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE,
    ) else {
        return DialogResult {
            code: 2,
            paths: Vec::new(),
            filter_index: None,
            choices: Vec::new(),
        };
    };

    let win = win_obj.window;
    let gc = win_obj.gc;
    let depth = win_obj.depth;
    let root = win_obj.root;
    let mut win_scale = WindowScale::attach(&conn, root, win, scale);

    let win_title = effective_window_title(&st.req);
    window_geom::set_window_title(&conn, win, &win_title);
    window_geom::set_wm_class(&conn, win, APP_NAME, APP_NAME);
    set_dialog_window_type(&conn, win);

    // WM_TRANSIENT_FOR only for a parent that exists and is mapped: a stale or bogus XID can
    // make a window manager hide or mis-stack the dialog behind its caller.
    let transient_parent = parent_xid.filter(|_| parent_rect.is_some());
    if let Some(parent) = transient_parent {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[parent],
        );
    }

    let mut surf = ShmSurface::new_double_buffered(&conn);
    surf.ensure_size(&conn, init_w, actual_h);
    let mut layout = render_dialog(&mut surf, text, icons, &st, scale);
    if opts.shot.is_some() {
        // Save the rendered slot before swapping so `surf.pixels()` reads the freshly drawn frame.
        if let Some(ref shot_path) = opts.shot {
            let _ = surf.save_png(shot_path);
        }
    }

    // Zero-flicker: map after initial frame is rendered into SHM, wait until the WM really
    // mapped it, then raise + activate so it always shows up above the calling app.
    let mut pending_events: std::collections::VecDeque<Event> = std::collections::VecDeque::new();
    let _ = conn.map_window(win);
    let _ = conn.flush();
    let mapped = crate::placement::wait_until_mapped(
        &conn,
        win,
        Duration::from_millis(800),
        &mut pending_events,
    );
    let _ = surf.present_and_swap(&conn, win, gc, depth);
    crate::placement::raise_and_activate(&conn, root, win, transient_parent, mapped);
    st.mapped_at = Instant::now();
    let open_ms = (t0.elapsed().as_secs_f64() * 100_000.0).round() / 100.0;

    if let Ok(marks_path) = std::env::var("NFUA_FILEDIALOG_MARKS") {
        if !marks_path.is_empty() {
            if let Ok(mut f) = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(marks_path)
            {
                use std::io::Write;
                let _ = writeln!(
                    f,
                    "{}",
                    json!({"ev": "painted", "dt_ms": open_ms, "wid": win})
                );
            }
        }
    }

    if let Some(ref shot_path) = opts.shot {
        println!(
            "{}",
            json!({
                "open_ms": open_ms,
                "mode": st.req.mode.as_str(),
                "entries": st.entries.len(),
                "width": surf.width(),
                "height": surf.height(),
                "shot": shot_path,
            })
        );
        surf.release(&conn);
        let _ = conn.destroy_window(win);
        let _ = conn.flush();
        shm_surface::trim_heap();
        return DialogResult {
            code: 0,
            paths: vec![st.loc.current_dir().unwrap_or_else(|| Path::new("/")).to_path_buf()],
            filter_index: None,
            choices: Vec::new(),
        };
    }

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clipboard = ClipboardManager::new(&conn).ok();
    let mut test_server = opts
        .test_sock
        .as_deref()
        .and_then(|p| LineServer::bind(p).ok().flatten());

    let xfd = conn.stream().as_raw_fd();
    let mut result: Option<DialogResult> = None;
    // Action button (Save / Open, Cancel, Hide Folders) pressed with the left button: it fires
    // on the ButtonRelease over the same button (mouse-up); dragging off cancels the click.
    let mut pressed_btn: Option<HitId> = None;
    // Set when the X connection broke: the dialog can never be answered, so end it.
    let x_lost = Cell::new(false);
    // A flag someone can set without a wake fd (or a missing eventfd) needs a short poll timer.
    let flags_need_timer = (opts.cancel_flag.is_some() || opts.stop_flag.is_some())
        && !opts.cancel_wake.as_ref().is_some_and(Wake::is_live);
    let idle_timeout_ms = if flags_need_timer
        || !st.jobs.wake().is_live()
        || !icons.thumb_wake().is_live()
        || crate::wake::signal_fd() < 0
    {
        crate::wake::FALLBACK_POLL_MS
    } else {
        -1
    };

    while result.is_none() {
        if opts
            .cancel_flag
            .as_ref()
            .is_some_and(|f| f.load(Ordering::SeqCst))
        {
            result = Some(DialogResult {
                code: 2,
                paths: Vec::new(),
                filter_index: None,
                choices: Vec::new(),
            });
            break;
        }
        if crate::wake::stop_requested()
            || opts
                .stop_flag
                .as_ref()
                .is_some_and(|f| f.load(Ordering::SeqCst))
        {
            result = Some(DialogResult {
                code: 1,
                paths: Vec::new(),
                filter_index: None,
                choices: Vec::new(),
            });
            break;
        }

        let mut need_redraw = false;
        let mut last_motion: Option<(i32, i32)> = None;

        // Background paste / delete finished: show the new folder contents
        if st.jobs.take_finished() {
            st.reload_keep_rows();
            need_redraw = true;
        }
        // Async image thumbnails ready in Large/Medium/XLarge icon view
        if icons.poll_thumbs() {
            need_redraw = true;
        }

        // Live reload shell/theme.json, fonts.json & locale.json updates via inotify (zero polling)
        if let Some(ref mut w) = theme_watch {
            let changed = w.drain_changes();
            if !changed.is_empty() {
                let nts = config::signature(&theme_path);
                let nfs = config::signature(&fonts_path);
                let nls = config::signature(&locale_path);
                if nts != theme_sig {
                    theme_sig = nts;
                    st.sync_theme_from_files(opts.theme_override);
                    need_redraw = true;
                }
                if nfs != fonts_sig {
                    fonts_sig = nfs;
                    text.set_mode(match theme::font_smoothing() {
                        FontSmoothing::Off => TextMode::HardPixel,
                        FontSmoothing::On => TextMode::Smooth,
                    });
                    need_redraw = true;
                }
                if nls != locale_sig {
                    locale_sig = nls;
                    let prev_loc = i18n::current_locale();
                    let new_loc = i18n::reload_active_locale();
                    if prev_loc != new_loc {
                        let prev_def_title = match st.req.mode {
                            DialogMode::Open => i18n::t_for(prev_loc, MsgKey::Open),
                            DialogMode::Save => i18n::tr_locale(prev_loc, "Save As"),
                            DialogMode::SaveFiles | DialogMode::Folder => {
                                i18n::tr_locale(prev_loc, "Select Folder")
                            }
                        };
                        if st.req.title == prev_def_title {
                            st.req.title = st.req.mode.default_title().to_string();
                            let win_title = effective_window_title(&st.req);
    window_geom::set_window_title(&conn, win, &win_title);
                        }
                        let prev_def_accept = match st.req.mode {
                            DialogMode::Open => i18n::t_for(prev_loc, MsgKey::Open),
                            DialogMode::Save | DialogMode::SaveFiles => {
                                i18n::t_for(prev_loc, MsgKey::Save)
                            }
                            DialogMode::Folder => i18n::tr_locale(prev_loc, "Select Folder"),
                        };
                        if st.req.accept_label == prev_def_accept {
                            st.req.accept_label = st.req.mode.default_accept_label().to_string();
                        }
                        need_redraw = true;
                    }
                }
            }
        }

        while let Some(ev) = pending_events.pop_front().or_else(|| match conn.poll_for_event() {
            Ok(ev) => ev,
            Err(_) => {
                x_lost.set(true);
                None
            }
        }) {
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                let old_scale = scale.max(0.5);
                scale = ch.new;
                st.expanded_h_px = ((st.expanded_h_px as f32) * (scale / old_scale))
                    .round()
                    .max(((MIN_H as f32) * scale).round()) as u32;
                let new_min_w = ((MIN_W as f32) * scale).round() as u32;
                let new_min_h = if st.collapsed {
                    (((CHROME_H + st.bottom_panel_height_log()) as f32) * scale).round() as u32
                } else {
                    ((MIN_H as f32) * scale).round() as u32
                };
                let mut hints = [0u32; 18];
                hints[0] = 1 << 4; // PMinSize
                hints[5] = new_min_w;
                hints[6] = new_min_h;
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    win,
                    AtomEnum::WM_NORMAL_HINTS,
                    AtomEnum::WM_SIZE_HINTS,
                    &hints,
                );
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                st.hover = None;
                st.dragging_splitter = false;
                st.dragging_sb = None;
                st.dragging_text = None;
                st.addr_input.mouse_release();
                st.search_input.mouse_release();
                st.name_input.mouse_release();
                pressed_btn = None;
                need_redraw = true;
            }
            match ev {
                Event::Expose(ex) => {
                    if surf.uses_shm() {
                        if ex.width > 0 && ex.height > 0 {
                            let _ = surf.present_rect(
                                &conn,
                                win,
                                gc,
                                depth,
                                i32::from(ex.x),
                                i32::from(ex.y),
                                i32::from(ex.width),
                                i32::from(ex.height),
                            );
                        }
                        if ex.count == 0 {
                            let _ = conn.flush();
                        }
                    } else if ex.count == 0 {
                        let _ = surf.present_rect(
                            &conn,
                            win,
                            gc,
                            depth,
                            0,
                            0,
                            surf.width() as i32,
                            surf.height() as i32,
                        );
                        let _ = conn.flush();
                    }
                }
                Event::ConfigureNotify(cfg) => {
                    let nw = (cfg.width as u32).max(1);
                    let nh = (cfg.height as u32).max(1);
                    if nw != surf.width() || nh != surf.height() {
                        surf.ensure_size(&conn, nw, nh);
                        if !st.collapsed {
                            st.expanded_h_px = nh;
                        }
                        need_redraw = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == win_obj.wm_protocols
                        && cm.data.as_data32()[0] == win_obj.wm_delete_window
                    {
                        result = Some(DialogResult {
                            code: 1,
                            paths: Vec::new(),
                            filter_index: None,
                            choices: Vec::new(),
                        });
                    }
                }
                Event::SelectionRequest(req_ev) => {
                    if let Some(ref mut cb) = clipboard {
                        cb.handle_selection_request(&conn, &req_ev);
                    }
                }
                Event::SelectionClear(clr_ev) => {
                    if let Some(ref mut cb) = clipboard {
                        cb.handle_selection_clear(&clr_ev);
                    }
                }
                Event::LeaveNotify(_) => {
                    if st.hover.take().is_some() {
                        need_redraw = true;
                    }
                    cursors.set(&conn, win, CursorKind::Arrow);
                }
                Event::MotionNotify(mn) => {
                    last_motion = Some((mn.event_x as i32, mn.event_y as i32));
                }
                Event::ButtonRelease(br) => {
                    if br.detail == 1 {
                        st.dragging_splitter = false;
                        if let Some(target) = st.dragging_text.take() {
                            match target {
                                FocusTarget::AddressEdit => st.addr_input.mouse_release(),
                                FocusTarget::SearchBox => st.search_input.mouse_release(),
                                FocusTarget::FileName => st.name_input.mouse_release(),
                                FocusTarget::InlineRename => st.rename_input.mouse_release(),
                                FocusTarget::FileList => {}
                            }
                        }
                        if st.dragging_sb.take().is_some() {
                            need_redraw = true;
                        }
                        if let Some(btn) = pressed_btn.take() {
                            st.pressed = None;
                            need_redraw = true;
                            let over = hit_test(&layout.hits, br.event_x as i32, br.event_y as i32);
                            if !button_click_completes(&btn, over.as_ref()) {
                                continue;
                            }
                            match btn {
                                HitId::Back => st.go_back(),
                                HitId::Forward => st.go_forward(),
                                HitId::Up => st.go_up(),
                                HitId::Refresh => st.reload(),
                                HitId::SearchClear => {
                                    st.search_input.set_text("");
                                    st.search_recursive = false;
                                    st.reload();
                                }
                                HitId::NewFolder => {
                                    trigger_new_folder(
                                        &conn,
                                        screen_num,
                                        win,
                                        gc,
                                        depth,
                                        &mut surf,
                                        text,
                                        &mut st,
                                        scale,
                                    );
                                }
                                HitId::ViewCycle => {
                                    let next = st.view_mode.next_cycle();
                                    st.set_view_mode(next);
                                }
                                HitId::HideFolders => {
                                    toggle_collapse(&conn, win, &mut surf, &mut st, scale);
                                }
                                HitId::Accept => {
                                    if let Some(res) = try_accept(
                                        &conn,
                                        screen_num,
                                        win,
                                        gc,
                                        depth,
                                        &mut surf,
                                        text,
                                        &mut st,
                                        scale,
                                    ) {
                                        result = Some(res);
                                    }
                                }
                                HitId::Cancel => {
                                    result = Some(DialogResult {
                                        code: 1,
                                        paths: Vec::new(),
                                        filter_index: None,
                                        choices: Vec::new(),
                                    });
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Event::ButtonPress(bp) => {
                    let px = bp.event_x as i32;
                    let py = bp.event_y as i32;

                    // Scroll wheel: 1 row per event (the 3x wheel driver sends 3 events per notch)
                    if matches!(bp.detail, 4..=7) {
                        if layout.nav_rect.contains(px, py) {
                            let max_s = layout
                                .nav_scrollbar
                                .map(|sb| sb.max_scroll.max(0) as usize)
                                .unwrap_or(0);
                            let ns = wheel_scrolled(st.nav_scroll, max_s, bp.detail);
                            if ns != st.nav_scroll {
                                st.nav_scroll = ns;
                                need_redraw = true;
                            }
                        } else if layout.list_rect.contains(px, py) {
                            let max_s = layout
                                .list_scrollbar
                                .map(|sb| sb.max_scroll.max(0) as usize)
                                .unwrap_or(0);
                            let cols = st.list_geom.get().0.max(1);
                            let ns = wheel_scrolled(st.list_scroll / cols, max_s, bp.detail) * cols;
                            if ns != st.list_scroll {
                                st.list_scroll = ns;
                                need_redraw = true;
                            }
                        }
                        continue;
                    }

                    // Right-click context menu in File List
                    if bp.detail == 3 && layout.list_rect.contains(px, py) {
                        if let Some(HitId::FileRow(idx)) = hit_test(&layout.hits, px, py) {
                            if !st.selected.contains(&idx) {
                                st.selected.clear();
                                st.selected.insert(idx);
                                st.last_clicked = Some(idx);
                                st.sync_selection_to_name();
                                let _ = surf.sync_before_draw(&conn);
                                layout = render_dialog(&mut surf, text, icons, &st, scale);
                                let _ = surf.present_and_swap(&conn, win, gc, depth);
                            }
                        }
                        let has_sel = !st.selected.is_empty();
                        let in_dir = st.loc.current_dir().is_some();
                        let has_clip = st.file_clip.is_some();
                        let items = build_list_context_menu(&st, has_sel, in_dir, has_clip);
                        let (rx, ry) = window_to_root(&conn, win, px, py);
                        let mut repaint = || {
                            let _ = surf.present_rect(
                                &conn,
                                win,
                                gc,
                                depth,
                                0,
                                0,
                                surf.width() as i32,
                                surf.height() as i32,
                            );
                            let _ = conn.flush();
                        };
                        if let Some(act) = show_context_menu_with_expose(
                            &conn,
                            screen_num,
                            text,
                            &mut icons.loader,
                            &items,
                            rx,
                            ry,
                            scale,
                            None,
                            Some(st.light),
                            Some(&mut repaint),
                        ) {
                            if let Some(res) = handle_menu_action(
                                &act,
                                &conn,
                                screen_num,
                                win,
                                gc,
                                depth,
                                &mut surf,
                                text,
                                &mut st,
                                scale,
                            ) {
                                result = Some(res);
                            }
                            need_redraw = true;
                        }
                        continue;
                    }

                    if bp.detail != 1 {
                        continue;
                    }
                    pressed_btn = None;
                    st.pressed = None;

                    let shift = bp.state.contains(KeyButMask::SHIFT);
                    let ctrl = bp.state.contains(KeyButMask::CONTROL);

                    // Commit inline rename if clicking outside
                    if st.focus == FocusTarget::InlineRename {
                        commit_inline_rename(&mut st);
                        need_redraw = true;
                    }
                    // Exit address edit if clicking outside address bar
                    if st.focus == FocusTarget::AddressEdit && !layout.addr_rect.contains(px, py) {
                        st.focus = FocusTarget::FileList;
                        need_redraw = true;
                    }

                    if let Some(sb) = layout.nav_scrollbar {
                        if let Some((grab, jumped)) = sb.on_press(px, py) {
                            if let Some(ns) = jumped {
                                st.nav_scroll = ns.clamp(0, sb.max_scroll) as usize;
                            }
                            st.dragging_sb = Some(ScrollDrag::Nav(grab));
                            need_redraw = true;
                            continue;
                        }
                    }
                    if let Some(sb) = layout.list_scrollbar {
                        if let Some((grab, jumped)) = sb.on_press(px, py) {
                            if let Some(ns) = jumped {
                                st.list_scroll =
                                    ns.clamp(0, sb.max_scroll) as usize * st.list_geom.get().0.max(1);
                            }
                            st.dragging_sb = Some(ScrollDrag::List(grab));
                            need_redraw = true;
                            continue;
                        }
                    }

                    if let Some(hid) = hit_test(&layout.hits, px, py) {
                        match hid {
                            btn @ (HitId::Back
                            | HitId::Forward
                            | HitId::Up
                            | HitId::Refresh
                            | HitId::SearchClear
                            | HitId::NewFolder
                            | HitId::ViewCycle
                            | HitId::HideFolders
                            | HitId::Accept
                            | HitId::Cancel) => {
                                // Arm toolbar & action buttons on press; fire strictly on matching release.
                                pressed_btn = Some(btn.clone());
                                st.pressed = Some(btn);
                                need_redraw = true;
                            }
                            HitId::RecentLocs | HitId::AddrDrop => {
                                let items: Vec<MenuItem> = st
                                    .addr_history
                                    .iter()
                                    .enumerate()
                                    .map(|(i, loc)| {
                                        let lbl = match loc {
                                            Location::Dir(p) => p.display().to_string(),
                                            other => other.label(),
                                        };
                                        MenuItem::action(format!("hist:{i}"), lbl)
                                    })
                                    .collect();
                                if !items.is_empty() {
                                    let (rx, ry) = window_to_root(
                                        &conn,
                                        win,
                                        layout.addr_rect.x,
                                        layout.addr_rect.y + layout.addr_rect.h,
                                    );
                                    let mut repaint = || {
                                        let _ = surf.present_rect(
                                            &conn,
                                            win,
                                            gc,
                                            depth,
                                            0,
                                            0,
                                            surf.width() as i32,
                                            surf.height() as i32,
                                        );
                                        let _ = conn.flush();
                                    };
                                    if let Some(pick) = show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        text,
                                        &mut icons.loader,
                                        &items,
                                        rx,
                                        ry,
                                        scale,
                                        None,
                                        Some(st.light),
                                        Some(&mut repaint),
                                    ) {
                                        if let Some(idx) = pick
                                            .strip_prefix("hist:")
                                            .and_then(|s| s.parse::<usize>().ok())
                                        {
                                            if let Some(loc) = st.addr_history.get(idx).cloned() {
                                                st.navigate(loc, true);
                                                need_redraw = true;
                                            }
                                        }
                                    }
                                }
                            }
                            HitId::Crumb(ci) => {
                                let crumbs = build_breadcrumbs(&st.loc, &st.drives);
                                if let Some((_, loc)) = crumbs.get(ci) {
                                    st.navigate(loc.clone(), true);
                                    need_redraw = true;
                                }
                            }
                            HitId::AddrEmpty => {
                                if st.focus == FocusTarget::AddressEdit {
                                    let rel = px - (layout.addr_rect.x + ((22.0 + 6.0) * scale).round() as i32);
                                    st.addr_input.mouse_press_x(rel, text, scale, shift, Instant::now());
                                    st.dragging_text = st.addr_input.dragging.then_some(FocusTarget::AddressEdit);
                                } else {
                                    let edit_s = match &st.loc {
                                        Location::Dir(p) => p.display().to_string(),
                                        other => other.label(),
                                    };
                                    st.addr_input.set_text(edit_s);
                                    st.addr_input.select_all();
                                    st.focus = FocusTarget::AddressEdit;
                                    st.dragging_text = None;
                                }
                                need_redraw = true;
                            }
                            HitId::SearchBox => {
                                st.focus = FocusTarget::SearchBox;
                                let rel = px - (layout.search_rect.x + ((6.0 * scale).round() as i32));
                                st.search_input.mouse_press_x(rel, text, scale, shift, Instant::now());
                                st.dragging_text = st.search_input.dragging.then_some(FocusTarget::SearchBox);
                                need_redraw = true;
                            }
                            HitId::Organize => {
                                let items = build_organize_menu(&st);
                                let (rx, ry) = window_to_root(
                                    &conn,
                                    win,
                                    layout.organize_rect.x,
                                    layout.organize_rect.y + layout.organize_rect.h,
                                );
                                let mut repaint = || {
                                    let _ = surf.present_rect(
                                        &conn,
                                        win,
                                        gc,
                                        depth,
                                        0,
                                        0,
                                        surf.width() as i32,
                                        surf.height() as i32,
                                    );
                                    let _ = conn.flush();
                                };
                                if let Some(act) = show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    text,
                                    &mut icons.loader,
                                    &items,
                                    rx,
                                    ry,
                                    scale,
                                    None,
                                    Some(st.light),
                                    Some(&mut repaint),
                                ) {
                                    if let Some(res) = handle_menu_action(
                                        &act,
                                        &conn,
                                        screen_num,
                                        win,
                                        gc,
                                        depth,
                                        &mut surf,
                                        text,
                                        &mut st,
                                        scale,
                                    ) {
                                        result = Some(res);
                                    }
                                    need_redraw = true;
                                }
                            }
                            HitId::ViewDrop => {
                                let items = build_view_menu(st.view_mode);
                                let (rx, ry) = window_to_root(
                                    &conn,
                                    win,
                                    layout.view_rect.x,
                                    layout.view_rect.y + layout.view_rect.h,
                                );
                                let mut repaint = || {
                                    let _ = surf.present_rect(
                                        &conn,
                                        win,
                                        gc,
                                        depth,
                                        0,
                                        0,
                                        surf.width() as i32,
                                        surf.height() as i32,
                                    );
                                    let _ = conn.flush();
                                };
                                if let Some(act) = show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    text,
                                    &mut icons.loader,
                                    &items,
                                    rx,
                                    ry,
                                    scale,
                                    None,
                                    Some(st.light),
                                    Some(&mut repaint),
                                ) {
                                    if let Some(v) = act.strip_prefix("view:") {
                                        st.set_view_mode(ViewMode::from_str(v));
                                        need_redraw = true;
                                    }
                                }
                            }
                            HitId::Splitter => {
                                st.dragging_splitter = true;
                            }
                            HitId::NavRow(idx) => {
                                let nav = st.nav_items();
                                if let Some(it) = nav.get(idx) {
                                    match &it.kind {
                                        NavKind::PinnedDir(p) | NavKind::Drive(p) => {
                                            st.navigate(Location::Dir(p.clone()), true);
                                        }
                                        NavKind::ThisPcHeader | NavKind::QuickAccessHeader => {
                                            st.navigate(Location::ThisPc, true);
                                        }
                                        NavKind::Recent => st.navigate(Location::Recent, true),
                                        NavKind::Network => st.navigate(Location::Network, true),
                                        NavKind::Trash => st.navigate(Location::Trash, true),
                                        NavKind::Spacer => {}
                                    }
                                    st.focus = if st.req.mode == DialogMode::Save {
                                        FocusTarget::FileName
                                    } else {
                                        FocusTarget::FileList
                                    };
                                    need_redraw = true;
                                }
                            }
                            HitId::ColHeader(col) => {
                                st.toggle_sort(col);
                                need_redraw = true;
                            }
                            HitId::DriveCard(di) => {
                                if let Some(drv) = st.drives.get(di) {
                                    st.navigate(Location::Dir(drv.mount_point.clone()), true);
                                    st.focus = if st.req.mode == DialogMode::Save {
                                        FocusTarget::FileName
                                    } else {
                                        FocusTarget::FileList
                                    };
                                    need_redraw = true;
                                }
                            }
                            HitId::FileRow(idx) => {
                                st.focus = FocusTarget::FileList;
                                st.list_has_focus_ring = true;
                                let is_dbl = st.last_click_row == Some(idx)
                                    && st.last_click_time.elapsed() < Duration::from_millis(420);
                                st.last_click_row = Some(idx);
                                st.last_click_time = Instant::now();

                                if is_dbl {
                                    if let Some(res) = activate_entry(
                                        idx,
                                        &conn,
                                        screen_num,
                                        win,
                                        gc,
                                        depth,
                                        &mut surf,
                                        text,
                                        &mut st,
                                        scale,
                                    ) {
                                        result = Some(res);
                                    }
                                    need_redraw = true;
                                } else {
                                    if st.req.multiple && shift {
                                        let anchor = st.last_clicked.unwrap_or(idx);
                                        let lo = anchor.min(idx);
                                        let hi = anchor.max(idx);
                                        st.selected.clear();
                                        for i in lo..=hi {
                                            st.selected.insert(i);
                                        }
                                    } else if st.req.multiple && ctrl {
                                        if st.selected.contains(&idx) {
                                            st.selected.remove(&idx);
                                        } else {
                                            st.selected.insert(idx);
                                        }
                                        st.last_clicked = Some(idx);
                                    } else {
                                        st.selected.clear();
                                        st.selected.insert(idx);
                                        st.last_clicked = Some(idx);
                                    }
                                    st.sync_selection_to_name();
                                    need_redraw = true;
                                }
                            }
                            HitId::FileListBg => {
                                st.focus = FocusTarget::FileList;
                                st.selected.clear();
                                st.sync_selection_to_name();
                                need_redraw = true;
                            }
                            HitId::NameInput => {
                                st.focus = FocusTarget::FileName;
                                let rel = px - (layout.name_rect.x + ((6.0 * scale).round() as i32));
                                st.name_input.mouse_press_x(rel, text, scale, shift, Instant::now());
                                st.dragging_text = st.name_input.dragging.then_some(FocusTarget::FileName);
                                need_redraw = true;
                            }
                            HitId::NameDrop => {
                                let recent = st.settings.recent_names_for(&st.req.app_id);
                                if !recent.is_empty() {
                                    let items: Vec<MenuItem> = recent
                                        .iter()
                                        .enumerate()
                                        .map(|(i, n)| MenuItem::action(format!("nm:{i}"), n))
                                        .collect();
                                    let (rx, ry) = window_to_root(
                                        &conn,
                                        win,
                                        layout.name_rect.x,
                                        layout.name_rect.y + layout.name_rect.h,
                                    );
                                    let mut repaint = || {
                                        let _ = surf.present_rect(
                                            &conn,
                                            win,
                                            gc,
                                            depth,
                                            0,
                                            0,
                                            surf.width() as i32,
                                            surf.height() as i32,
                                        );
                                        let _ = conn.flush();
                                    };
                                    if let Some(pick) = show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        text,
                                        &mut icons.loader,
                                        &items,
                                        rx,
                                        ry,
                                        scale,
                                        None,
                                        Some(st.light),
                                        Some(&mut repaint),
                                    ) {
                                        if let Some(idx) = pick
                                            .strip_prefix("nm:")
                                            .and_then(|s| s.parse::<usize>().ok())
                                        {
                                            if let Some(nm) = recent.get(idx) {
                                                st.name_input.set_text(nm);
                                                st.name_edited = true;
                                                st.from_selection = false;
                                                st.focus = FocusTarget::FileName;
                                                need_redraw = true;
                                            }
                                        }
                                    }
                                }
                            }
                            HitId::FilterDrop => {
                                let items: Vec<MenuItem> = st
                                    .req
                                    .filters
                                    .iter()
                                    .enumerate()
                                    .map(|(i, f)| {
                                        MenuItem::action(format!("flt:{i}"), f.label()).with_mark(
                                            if i == st.filter_index {
                                                MenuMark::Radio
                                            } else {
                                                MenuMark::None
                                            },
                                        )
                                    })
                                    .collect();
                                if !items.is_empty() {
                                    let (rx, ry) = window_to_root(
                                        &conn,
                                        win,
                                        layout.filter_rect.x,
                                        layout.filter_rect.y + layout.filter_rect.h,
                                    );
                                    let mut repaint = || {
                                        let _ = surf.present_rect(
                                            &conn,
                                            win,
                                            gc,
                                            depth,
                                            0,
                                            0,
                                            surf.width() as i32,
                                            surf.height() as i32,
                                        );
                                        let _ = conn.flush();
                                    };
                                    if let Some(pick) = show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        text,
                                        &mut icons.loader,
                                        &items,
                                        rx,
                                        ry,
                                        scale,
                                        None,
                                        Some(st.light),
                                        Some(&mut repaint),
                                    ) {
                                        if let Some(idx) = pick
                                            .strip_prefix("flt:")
                                            .and_then(|s| s.parse::<usize>().ok())
                                        {
                                            st.set_filter_index(idx);
                                            need_redraw = true;
                                        }
                                    }
                                }
                            }
                            HitId::ChoiceCheck(ci) => {
                                if let Some(ch) = st.req.choices.get_mut(ci) {
                                    ch.value = if ch.value == "true" {
                                        "false".to_string()
                                    } else {
                                        "true".to_string()
                                    };
                                    need_redraw = true;
                                }
                            }
                            HitId::ChoiceCombo(ci) => {
                                if let Some(ch) = st.req.choices.get(ci).cloned() {
                                    let items: Vec<MenuItem> = ch
                                        .values
                                        .iter()
                                        .enumerate()
                                        .map(|(i, (vid, vlbl))| {
                                            MenuItem::action(format!("ch:{i}"), vlbl).with_mark(
                                                if vid == &ch.value {
                                                    MenuMark::Radio
                                                } else {
                                                    MenuMark::None
                                                },
                                            )
                                        })
                                        .collect();
                                    let (ax, ay) = layout
                                        .hits
                                        .iter()
                                        .find(|hb| hb.id == HitId::ChoiceCombo(ci))
                                        .map(|hb| (hb.rect.x, hb.rect.y + hb.rect.h))
                                        .unwrap_or((px, py));
                                    let (rx, ry) = window_to_root(&conn, win, ax, ay);
                                    let mut repaint = || {
                                        let _ = surf.present_rect(
                                            &conn,
                                            win,
                                            gc,
                                            depth,
                                            0,
                                            0,
                                            surf.width() as i32,
                                            surf.height() as i32,
                                        );
                                        let _ = conn.flush();
                                    };
                                    if let Some(pick) = show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        text,
                                        &mut icons.loader,
                                        &items,
                                        rx,
                                        ry,
                                        scale,
                                        None,
                                        Some(st.light),
                                        Some(&mut repaint),
                                    ) {
                                        if let Some(vi) = pick
                                            .strip_prefix("ch:")
                                            .and_then(|s| s.parse::<usize>().ok())
                                        {
                                            if let Some((vid, _)) = ch.values.get(vi) {
                                                if let Some(c) = st.req.choices.get_mut(ci) {
                                                    c.value = vid.clone();
                                                    need_redraw = true;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            HitId::NavScrollbar | HitId::ListScrollbar => {}
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let alt = kp.state.contains(KeyButMask::MOD1);
                    let ks0 = pkeys.group0_keysym(kp.detail);
                    let ks = text_keysym(&keymap, level3, &pkeys, kp.detail, u16::from(kp.state), shift);

                    if handle_key_event(
                        ks0,
                        ks,
                        shift,
                        ctrl,
                        alt,
                        &conn,
                        screen_num,
                        win,
                        gc,
                        depth,
                        &mut surf,
                        text,
                        &mut clipboard,
                        &mut st,
                        scale,
                        &mut result,
                    ) {
                        need_redraw = true;
                    }
                }
                Event::MappingNotify(_) => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    keymap = xkb::CoreKeymap::from_connection(&conn);
                    level3 = xkb::level3_mask(&conn, &keymap);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    keymap = xkb::CoreKeymap::from_connection(&conn);
                    level3 = xkb::level3_mask(&conn, &keymap);
                }
                _ => {}
            }
        }

        // Coalesced pointer motion handling (zero drag/hover flicker!)
        if let Some((mx, my)) = last_motion {
            if let Some(drag) = st.dragging_sb {
                match drag {
                    ScrollDrag::Nav(grab) => {
                        if let Some(sb) = layout.nav_scrollbar {
                            let ns = sb.drag_scroll(my, grab).clamp(0, sb.max_scroll) as usize;
                            if ns != st.nav_scroll {
                                st.nav_scroll = ns;
                                need_redraw = true;
                            }
                        }
                    }
                    ScrollDrag::List(grab) => {
                        if let Some(sb) = layout.list_scrollbar {
                            let ns = sb.drag_scroll(my, grab).clamp(0, sb.max_scroll) as usize
                                * st.list_geom.get().0.max(1);
                            if ns != st.list_scroll {
                                st.list_scroll = ns;
                                need_redraw = true;
                            }
                        }
                    }
                }
                cursors.set(&conn, win, CursorKind::Pointer);
            } else if let Some(target) = st.dragging_text {
                let changed = match target {
                    FocusTarget::AddressEdit => {
                        let rel = mx - (layout.addr_rect.x + ((22.0 + 6.0) * scale).round() as i32);
                        st.addr_input.mouse_drag_x(rel, text, scale)
                    }
                    FocusTarget::SearchBox => {
                        let rel = mx - (layout.search_rect.x + ((6.0 * scale).round() as i32));
                        st.search_input.mouse_drag_x(rel, text, scale)
                    }
                    FocusTarget::FileName => {
                        let rel = mx - (layout.name_rect.x + ((6.0 * scale).round() as i32));
                        st.name_input.mouse_drag_x(rel, text, scale)
                    }
                    _ => false,
                };
                if changed {
                    need_redraw = true;
                }
                cursors.set(&conn, win, CursorKind::Text);
            } else if st.dragging_splitter {
                let new_log = ((mx as f32) / scale).round() as i32;
                let clamped = new_log.clamp(120, ((surf.width() as f32 / scale) as i32 / 2).max(140));
                if clamped != st.nav_width_log {
                    st.nav_width_log = clamped;
                    need_redraw = true;
                }
                cursors.set(&conn, win, CursorKind::ResizeEW);
            } else {
                let nh = hit_test(&layout.hits, mx, my);
                if nh != st.hover {
                    st.hover = nh.clone();
                    need_redraw = true;
                }
                let kind = match nh {
                    Some(HitId::NameInput) | Some(HitId::SearchBox) => CursorKind::Text,
                    Some(HitId::AddrEmpty) if st.focus == FocusTarget::AddressEdit => CursorKind::Text,
                    Some(HitId::Splitter) => CursorKind::ResizeEW,
                    Some(HitId::HideFolders | HitId::NavScrollbar | HitId::ListScrollbar) => {
                        CursorKind::Pointer
                    }
                    _ => CursorKind::Arrow,
                };
                cursors.set(&conn, win, kind);
            }
        }

        // Handle optional --test-sock remote commands for automated tests & A/B benchmarks
        if let Some(ref mut srv) = test_server {
            srv.poll_once(|line, _pid| {
                if line == "PING" {
                    return None;
                }
                if line == "STATE" {
                    return Some(st.state_json().to_string());
                }
                if let Some(path) = line.strip_prefix("SHOT ") {
                    let _ = surf.sync_before_draw(&conn);
                    layout = render_dialog(&mut surf, text, icons, &st, scale);
                    let save_res = surf.save_png(Path::new(path.trim()));
                    let _ = surf.present_and_swap(&conn, win, gc, depth);
                    return Some(match save_res {
                        Ok(()) => "OK".to_string(),
                        Err(e) => format!("ERR {e}"),
                    });
                }
                if let Some(mode) = line.strip_prefix("THEME ") {
                    st.light = mode.trim() == "light";
                    need_redraw = true;
                    return Some("OK".to_string());
                }
                if let Some(m) = line.strip_prefix("MODE ") {
                    let nm = match m.trim() {
                        "save" => DialogMode::Save,
                        "folder" => DialogMode::Folder,
                        _ => DialogMode::Open,
                    };
                    st.req.mode = nm;
                    st.req.title = nm.default_title().to_string();
                    st.req.accept_label = nm.default_accept_label().to_string();
                    let win_title = effective_window_title(&st.req);
    window_geom::set_window_title(&conn, win, &win_title);
                    if nm == DialogMode::Save && st.name_input.text.is_empty() {
                        st.name_input.set_text("report.txt");
                        st.name_input.select_stem();
                        st.focus = FocusTarget::FileName;
                    }
                    st.reload();
                    need_redraw = true;
                    return Some("OK".to_string());
                }
                if line == "QUIT" {
                    result = Some(DialogResult {
                        code: 1,
                        paths: Vec::new(),
                        filter_index: None,
                        choices: Vec::new(),
                    });
                    return Some("OK".to_string());
                }
                Some("ERR unknown".to_string())
            });
        }

        if x_lost.get() && result.is_none() {
            result = Some(DialogResult {
                code: 2,
                paths: Vec::new(),
                filter_index: None,
                choices: Vec::new(),
            });
        }

        if need_redraw && result.is_none() {
            let _ = surf.sync_before_draw(&conn);
            layout = render_dialog(&mut surf, text, icons, &st, scale);
            let _ = surf.present_and_swap(&conn, win, gc, depth);
        }

        if result.is_some() {
            break;
        }

        // Replies read while drawing can leave events in x11rb's queue, where poll() on the
        // socket would not see them: take one out first so the loop never stalls on it.
        match conn.poll_for_event() {
            Ok(Some(ev)) => {
                pending_events.push_back(ev);
                continue;
            }
            Ok(None) => {}
            Err(_) => {
                x_lost.set(true);
                continue;
            }
        }

        // Block until X, the test socket, a finished job / thumbnail, a portal Close or a
        // signal needs us: zero wake-ups while the dialog sits idle.
        let mut fds = vec![
            xfd,
            st.jobs.wake().fd(),
            icons.thumb_wake().fd(),
            crate::wake::signal_fd(),
        ];
        if let Some(w) = &opts.cancel_wake {
            fds.push(w.fd());
        }
        if let Some(ref tw) = theme_watch {
            fds.push(tw.as_raw_fd());
        }
        if let Some(ref srv) = test_server {
            fds.push(srv.listener_fd());
            fds.extend(srv.client_fds());
        }
        crate::wake::poll_in(&fds, idle_timeout_ms);
        if let Some(w) = &opts.cancel_wake {
            w.drain();
        }
    }

    // Query outer geometry while still mapped, then immediately unmap + flush BEFORE disk config save
    // so the dialog disappears instantaneously on accept/cancel.
    let saved_outer = if !st.collapsed {
        window_geom::query_outer_geometry(&conn, root, win)
    } else {
        None
    };
    let _ = conn.unmap_window(win);
    let _ = conn.flush();

    if !st.collapsed {
        if let Some((ox, oy, ow, oh)) = saved_outer {
            if let Some(ref store) = geom_store {
                let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
            }
        }
        let log_w = ((surf.width() as f32) / scale).round() as i32;
        let log_h = ((surf.height() as f32) / scale).round() as i32;
        if log_w >= MIN_W && log_h >= MIN_H {
            st.settings.set_value("size", json!([log_w, log_h]));
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    shm_surface::trim_heap();

    result.unwrap_or(DialogResult {
        code: 1,
        paths: Vec::new(),
        filter_index: None,
        choices: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// Input & Command Helpers
// ---------------------------------------------------------------------------

fn set_dialog_window_type(conn: &RustConnection, win: Window) {
    let Ok(wtype) = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE") else {
        return;
    };
    let Ok(dlg) = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DIALOG") else {
        return;
    };
    if let (Ok(wt), Ok(dl)) = (wtype.reply(), dlg.reply()) {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            wt.atom,
            AtomEnum::ATOM,
            &[dl.atom],
        );
    }
}

fn window_to_root(conn: &RustConnection, win: Window, x: i32, y: i32) -> (i32, i32) {
    let root = conn.setup().roots[0].root;
    if let Ok(c) = conn.translate_coordinates(win, root, x as i16, y as i16) {
        if let Ok(r) = c.reply() {
            return (r.dst_x as i32, r.dst_y as i32);
        }
    }
    (x, y)
}

/// A pressed action button fires only when the release lands on that same button.
fn button_click_completes(pressed: &HitId, released_over: Option<&HitId>) -> bool {
    released_over == Some(pressed)
}

fn hit_test(hits: &[HitBox], px: i32, py: i32) -> Option<HitId> {
    for hb in hits {
        if hb.rect.contains(px, py) {
            return Some(hb.id.clone());
        }
    }
    None
}

fn toggle_collapse(
    conn: &RustConnection,
    win: Window,
    surf: &mut ShmSurface,
    st: &mut ChooserState,
    scale: f32,
) {
    if st.req.mode != DialogMode::Save {
        return;
    }
    if !st.collapsed {
        st.expanded_h_px = surf.height();
        st.collapsed = true;
    } else {
        st.collapsed = false;
    }
    st.settings
        .set_value("save_collapsed", json!(st.collapsed));
    let new_h = if st.collapsed {
        (((CHROME_H + st.bottom_panel_height_log()) as f32) * scale).round() as u32
    } else {
        st.expanded_h_px
            .max(((DEFAULT_H as f32) * scale).round() as u32)
    };
    let w = surf.width();
    let _ = conn.configure_window(win, &ConfigureWindowAux::new().height(new_h));
    surf.ensure_size(conn, w, new_h);
    let _ = conn.flush();
}

#[allow(clippy::too_many_arguments)]
fn handle_key_event(
    ks0: u32,
    ks: u32,
    shift: bool,
    ctrl: bool,
    alt: bool,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    clipboard: &mut Option<ClipboardManager>,
    st: &mut ChooserState,
    scale: f32,
    result: &mut Option<DialogResult>,
) -> bool {
    // Global navigation shortcuts (Alt+Left, Alt+Right, Alt+Up, Alt+D, Alt+N, Ctrl+L, Ctrl+F, Ctrl+Shift+N, F5)
    if alt && ks0 == XK_LEFT {
        st.go_back();
        return true;
    }
    if alt && ks0 == XK_RIGHT {
        st.go_forward();
        return true;
    }
    if alt && ks0 == XK_UP {
        st.go_up();
        return true;
    }
    if (alt && is_ascii_key(ks0, b'd')) || (ctrl && is_ascii_key(ks0, b'l')) {
        let edit_s = match &st.loc {
            Location::Dir(p) => p.display().to_string(),
            other => other.label(),
        };
        st.addr_input.set_text(edit_s);
        st.addr_input.select_all();
        st.focus = FocusTarget::AddressEdit;
        return true;
    }
    if alt && is_ascii_key(ks0, b'n') {
        st.focus = FocusTarget::FileName;
        st.name_input.select_all();
        return true;
    }
    if ctrl && is_ascii_key(ks0, b'f') {
        st.focus = FocusTarget::SearchBox;
        st.search_input.select_all();
        return true;
    }
    if ctrl && shift && is_ascii_key(ks0, b'n') {
        trigger_new_folder(conn, screen_num, win, gc, depth, surf, text, st, scale);
        return true;
    }
    if ks0 == XK_F5 {
        st.reload();
        return true;
    }

    // Tab / Shift+Tab (XK_ISO_LEFT_TAB) cycles focus cleanly: FileList <-> FileName <-> SearchBox
    if (ks0 == XK_TAB || ks0 == XK_ISO_LEFT_TAB) && !ctrl && !alt {
        let backward = shift || ks0 == XK_ISO_LEFT_TAB;
        st.focus = if backward {
            match st.focus {
                FocusTarget::FileList => FocusTarget::SearchBox,
                FocusTarget::SearchBox => FocusTarget::FileName,
                _ => FocusTarget::FileList,
            }
        } else {
            match st.focus {
                FocusTarget::FileList => FocusTarget::FileName,
                FocusTarget::FileName => FocusTarget::SearchBox,
                _ => FocusTarget::FileList,
            }
        };
        if st.focus == FocusTarget::FileName {
            st.name_input.select_all();
        } else if st.focus == FocusTarget::SearchBox {
            st.search_input.select_all();
        }
        return true;
    }

    // Escape handling
    if ks0 == XK_ESCAPE {
        match st.focus {
            FocusTarget::AddressEdit => {
                st.focus = FocusTarget::FileList;
                return true;
            }
            FocusTarget::InlineRename => {
                st.rename_row = None;
                st.focus = FocusTarget::FileList;
                return true;
            }
            FocusTarget::SearchBox if !st.search_input.text.is_empty() || st.search_recursive => {
                st.search_input.set_text("");
                st.search_recursive = false;
                st.reload();
                return true;
            }
            _ => {
                *result = Some(DialogResult {
                    code: 1,
                    paths: Vec::new(),
                    filter_index: None,
                    choices: Vec::new(),
                });
                return false;
            }
        }
    }

    // Dispatch by active focus
    match st.focus {
        FocusTarget::AddressEdit => {
            if ks0 == XK_RETURN || ks0 == XK_KP_ENTER {
                let raw = st.addr_input.text.trim().to_string();
                st.focus = FocusTarget::FileList;
                if !raw.is_empty() {
                    let expanded = fdcore::expand_tilde(&raw);
                    let p = PathBuf::from(&expanded);
                    let raw_low = raw.to_lowercase();
                    if p.is_dir() {
                        st.navigate(Location::Dir(p), true);
                    } else if raw_low == "my pc"
                        || raw_low == "this pc"
                        || raw_low == i18n::tr("My PC").to_lowercase()
                        || raw_low == i18n::tr("This PC").to_lowercase()
                    {
                        st.navigate(Location::ThisPc, true);
                    } else {
                        let msg = if i18n::current_locale() == "en" {
                            format!("{raw}\nPath does not exist.\nCheck the path and try again.")
                        } else {
                            format!("{raw}\n{}", i18n::tr("Invalid source paths"))
                        };
                        show_error_dialog(
                            conn,
                            screen_num,
                            win,
                            gc,
                            depth,
                            surf,
                            text,
                            st.light,
                            scale,
                            &st.req.title,
                            &msg,
                        );
                    }
                }
                return true;
            }
            edit_text_input(&mut st.addr_input, ks0, ks, shift, ctrl, conn, win, clipboard)
        }
        FocusTarget::SearchBox => {
            if ks0 == XK_RETURN || ks0 == XK_KP_ENTER {
                st.search_recursive = !st.search_input.text.trim().is_empty();
                st.reload();
                return true;
            }
            let changed =
                edit_text_input(&mut st.search_input, ks0, ks, shift, ctrl, conn, win, clipboard);
            if changed {
                st.search_recursive = false;
                st.reload();
            }
            changed
        }
        FocusTarget::InlineRename => {
            if ks0 == XK_RETURN || ks0 == XK_KP_ENTER {
                commit_inline_rename(st);
                return true;
            }
            edit_text_input(&mut st.rename_input, ks0, ks, shift, ctrl, conn, win, clipboard)
        }
        FocusTarget::FileName => {
            if ks0 == XK_RETURN || ks0 == XK_KP_ENTER {
                if let Some(res) = try_accept(conn, screen_num, win, gc, depth, surf, text, st, scale) {
                    *result = Some(res);
                }
                return true;
            }
            let prev = st.name_input.text.clone();
            let changed =
                edit_text_input(&mut st.name_input, ks0, ks, shift, ctrl, conn, win, clipboard);
            if st.name_input.text != prev {
                st.name_edited = true;
                st.from_selection = false;
            }
            changed
        }
        FocusTarget::FileList => {
            if ks0 == XK_RETURN || ks0 == XK_KP_ENTER {
                let sel = st.selected_entries();
                if sel.len() == 1 && sel[0].is_dir {
                    let dir = sel[0].path.clone();
                    st.navigate(Location::Dir(dir), true);
                    return true;
                }
                if let Some(res) = try_accept(conn, screen_num, win, gc, depth, surf, text, st, scale) {
                    *result = Some(res);
                }
                return true;
            }
            if ks0 == XK_BACKSPACE {
                st.go_up();
                return true;
            }
            if ks0 == XK_F2 {
                start_inline_rename(st);
                return true;
            }
            if ks0 == XK_DELETE {
                delete_selected(conn, screen_num, win, gc, depth, surf, text, st, scale);
                return true;
            }
            if ctrl && is_ascii_key(ks0, b'a') {
                if st.req.multiple {
                    st.selected = (0..st.entries.len()).collect();
                    st.sync_selection_to_name();
                    return true;
                }
                return false;
            }
            if ctrl && is_ascii_key(ks0, b'c') {
                let paths: Vec<PathBuf> = st.selected_entries().iter().map(|e| e.path.clone()).collect();
                if !paths.is_empty() {
                    st.file_clip = Some(FileClipboard { paths, cut: false });
                }
                return false;
            }
            if ctrl && is_ascii_key(ks0, b'x') {
                let paths: Vec<PathBuf> = st.selected_entries().iter().map(|e| e.path.clone()).collect();
                if !paths.is_empty() {
                    st.file_clip = Some(FileClipboard { paths, cut: true });
                }
                return false;
            }
            if ctrl && is_ascii_key(ks0, b'v') {
                paste_files(st);
                return true;
            }
            if st.entries.is_empty() {
                return false;
            }
            let (cols, page) = st.list_geom.get();
            let grid = st.view_mode != ViewMode::Details;
            let next = list_key_target(
                ks0,
                st.last_clicked,
                st.selected.is_empty(),
                st.entries.len(),
                if grid { cols } else { 1 },
                page,
            );
            if let Some(n) = next {
                st.list_has_focus_ring = true;
                st.selected.clear();
                st.selected.insert(n);
                st.last_clicked = Some(n);
                st.list_scroll = scroll_to_show(n, st.list_scroll, cols, page);
                st.sync_selection_to_name();
                return true;
            }
            let cur = st.last_clicked.unwrap_or(0);
            // Jump-to-prefix letter in file list
            if let Some(ch) = xkb::keysym_to_char(ks)
                .filter(|c| !ctrl && !alt && !c.is_whitespace())
                .and_then(|c| c.to_lowercase().next())
            {
                let start = (cur + 1) % st.entries.len();
                for off in 0..st.entries.len() {
                    let i = (start + off) % st.entries.len();
                    if st.entries[i]
                        .name
                        .chars()
                        .next()
                        .is_some_and(|c| c.to_lowercase().next() == Some(ch))
                    {
                        st.selected.clear();
                        st.selected.insert(i);
                        st.last_clicked = Some(i);
                        let (cols, page) = st.list_geom.get();
                        st.list_scroll = scroll_to_show(i, st.list_scroll, cols, page);
                        st.sync_selection_to_name();
                        return true;
                    }
                }
            }
            false
        }
    }
}

fn is_ascii_key(ks: u32, lower: u8) -> bool {
    ks == u32::from(lower) || ks == u32::from(lower.to_ascii_uppercase())
}

#[allow(clippy::too_many_arguments)]
fn edit_text_input(
    inp: &mut TextInput,
    ks0: u32,
    ks: u32,
    shift: bool,
    ctrl: bool,
    conn: &RustConnection,
    win: Window,
    clipboard: &mut Option<ClipboardManager>,
) -> bool {
    if ctrl {
        if is_ascii_key(ks0, b'a') {
            inp.select_all();
            return true;
        }
        if is_ascii_key(ks0, b'c') {
            if let (Some(txt), Some(cb)) = (inp.selected_text(), clipboard.as_mut()) {
                cb.set_text(conn, win, txt);
            }
            return false;
        }
        if is_ascii_key(ks0, b'x') {
            if let (Some(txt), Some(cb)) = (inp.selected_text(), clipboard.as_mut()) {
                cb.set_text(conn, win, txt);
                inp.delete_selection();
                return true;
            }
            return false;
        }
        if is_ascii_key(ks0, b'v') {
            if let Some(cb) = clipboard.as_mut() {
                if let Some(txt) = cb.read_text(conn, win, false, Duration::from_millis(200)) {
                    let clean: String = txt.chars().filter(|&c| c != '\n' && c != '\r').collect();
                    if !clean.is_empty() {
                        inp.insert_str(&clean);
                        return true;
                    }
                }
            }
            return false;
        }
        return false;
    }

    match ks0 {
        XK_BACKSPACE => inp.backspace(),
        XK_DELETE => inp.delete_forward(),
        XK_LEFT => {
            inp.move_cursor(inp.cursor.saturating_sub(1), shift);
            true
        }
        XK_RIGHT => {
            inp.move_cursor(inp.cursor + 1, shift);
            true
        }
        XK_HOME => {
            inp.move_cursor(0, shift);
            true
        }
        XK_END => {
            let len = inp.text.chars().count();
            inp.move_cursor(len, shift);
            true
        }
        XK_SPACE => {
            inp.insert_str(" ");
            true
        }
        _ => {
            if let Some(ch) = xkb::keysym_to_char(ks) {
                let mut buf = [0u8; 4];
                inp.insert_str(ch.encode_utf8(&mut buf));
                true
            } else {
                false
            }
        }
    }
}

/// Keysym for typed text: the active layout group / AltGr / Caps Lock through the shared
/// `xkb` keymap, falling back to the group-0 table when the server gave no usable map.
fn text_keysym(
    keymap: &xkb::CoreKeymap,
    level3: u16,
    pkeys: &PhysicalKeys,
    keycode: u8,
    state: u16,
    shift: bool,
) -> u32 {
    let ks = if keymap.is_empty() {
        0
    } else {
        keymap.lookup_with_level3(keycode, state, level3)
    };
    if ks != 0 {
        ks
    } else {
        pkeys.shifted_keysym(keycode, shift)
    }
}

// ---------------------------------------------------------------------------
// Actions: Accept, Activate, New Folder, Rename, Delete, Menus
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn activate_entry(
    idx: usize,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut ChooserState,
    scale: f32,
) -> Option<DialogResult> {
    let ent = st.entries.get(idx)?.clone();
    if ent.is_dir {
        st.navigate(Location::Dir(ent.path), true);
        return None;
    }
    if matches!(st.req.mode, DialogMode::Folder | DialogMode::SaveFiles) {
        return None;
    }
    if st.req.mode == DialogMode::Open {
        return finish_paths(
            vec![ent.path],
            conn,
            screen_num,
            win,
            gc,
            depth,
            surf,
            text,
            st,
            scale,
        );
    }
    st.name_input.set_text(&ent.name);
    st.name_edited = false;
    try_accept(conn, screen_num, win, gc, depth, surf, text, st, scale)
}

#[allow(clippy::too_many_arguments)]
fn try_accept(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut ChooserState,
    scale: f32,
) -> Option<DialogResult> {
    if st.mapped_at.elapsed() < SUBMIT_ARM_DELAY {
        return None;
    }
    if st.loc == Location::Trash && !st.name_edited {
        return None;
    }
    let name_txt = st.name_input.text.trim().to_string();
    let folder = st.loc.current_dir().map(Path::to_path_buf);
    let selected: Vec<DirEntryItem> = st.selected_entries().into_iter().cloned().collect();

    if !st.name_edited && st.from_selection && !selected.is_empty() {
        if matches!(st.req.mode, DialogMode::Folder | DialogMode::SaveFiles) {
            let dirs: Vec<PathBuf> = selected
                .iter()
                .filter(|e| e.is_dir)
                .map(|e| e.path.clone())
                .collect();
            if dirs.len() == 1 {
                return finish_folder(
                    &dirs[0], conn, screen_num, win, gc, depth, surf, text, st, scale,
                );
            }
        } else if st.req.mode == DialogMode::Open {
            if selected.len() == 1 && selected[0].is_dir {
                st.navigate(Location::Dir(selected[0].path.clone()), true);
                return None;
            }
            let files: Vec<PathBuf> = selected
                .iter()
                .filter(|e| !e.is_dir)
                .map(|e| e.path.clone())
                .collect();
            if !files.is_empty() {
                let picked = if st.req.multiple {
                    files
                } else {
                    vec![files[0].clone()]
                };
                return finish_paths(
                    picked, conn, screen_num, win, gc, depth, surf, text, st, scale,
                );
            }
        }
    }

    if name_txt.is_empty() {
        if matches!(st.req.mode, DialogMode::Folder | DialogMode::SaveFiles) {
            let dirs: Vec<PathBuf> = selected
                .iter()
                .filter(|e| e.is_dir)
                .map(|e| e.path.clone())
                .collect();
            if dirs.len() == 1 {
                return finish_folder(
                    &dirs[0], conn, screen_num, win, gc, depth, surf, text, st, scale,
                );
            }
            if let Some(ref f) = folder {
                return finish_folder(f, conn, screen_num, win, gc, depth, surf, text, st, scale);
            }
            show_error_dialog(
                conn,
                screen_num,
                win,
                gc,
                depth,
                surf,
                text,
                st.light,
                scale,
                &st.req.title,
                i18n::tr("Choose a folder."),
            );
            return None;
        }
        if st.req.mode == DialogMode::Open {
            if selected.len() == 1 && selected[0].is_dir {
                st.navigate(Location::Dir(selected[0].path.clone()), true);
                return None;
            }
            let files: Vec<PathBuf> = selected
                .iter()
                .filter(|e| !e.is_dir)
                .map(|e| e.path.clone())
                .collect();
            if !files.is_empty() {
                let picked = if st.req.multiple {
                    files
                } else {
                    vec![files[0].clone()]
                };
                return finish_paths(
                    picked, conn, screen_num, win, gc, depth, surf, text, st, scale,
                );
            }
        }
        return None;
    }

    let Some(dir) = folder else {
        let is_pat = matches!(st.req.mode, DialogMode::Open | DialogMode::Save)
            && is_pattern(&name_txt)
            && !name_txt.starts_with('"');
        let expanded = fdcore::expand_tilde(&name_txt);
        let is_abs = st.name_edited
            && (Path::new(&expanded).is_absolute() || name_txt.starts_with("file://"));
        if !is_pat && !is_abs {
            let msg = if st.req.mode == DialogMode::Save {
                i18n::tr("You can't save here. Please choose another location.").to_string()
            } else if i18n::current_locale() == "en" {
                format!("{name_txt}\nFile not found.\nCheck the file name and try again.")
            } else {
                format!(
                    "{name_txt}\n{}",
                    i18n::tr("One or more items could not be processed:")
                )
            };
            show_error_dialog(
                conn,
                screen_num,
                win,
                gc,
                depth,
                surf,
                text,
                st.light,
                scale,
                &st.req.title,
                &msg,
            );
            return None;
        }
        let fallback_dir = PathBuf::from("/");
        return handle_interpret(
            interpret(
                &name_txt,
                &fallback_dir,
                st.req.mode,
                st.current_filter(),
                st.req.multiple,
                st.name_edited,
            ),
            conn,
            screen_num,
            win,
            gc,
            depth,
            surf,
            text,
            st,
            scale,
        );
    };

    let act = interpret(
        &name_txt,
        &dir,
        st.req.mode,
        st.current_filter(),
        st.req.multiple,
        st.name_edited,
    );
    handle_interpret(act, conn, screen_num, win, gc, depth, surf, text, st, scale)
}

#[allow(clippy::too_many_arguments)]
fn handle_interpret(
    act: InterpretAction,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut ChooserState,
    scale: f32,
) -> Option<DialogResult> {
    match act {
        InterpretAction::None => None,
        InterpretAction::Filter(pats) => {
            st.typed_patterns = Some(pats);
            st.reload();
            None
        }
        InterpretAction::Navigate(dir) => {
            st.name_input.set_text("");
            st.name_edited = false;
            st.navigate(Location::Dir(dir), true);
            None
        }
        InterpretAction::Error(msg) => {
            show_error_dialog(
                conn,
                screen_num,
                win,
                gc,
                depth,
                surf,
                text,
                st.light,
                scale,
                &st.req.title,
                &msg,
            );
            None
        }
        InterpretAction::Replace(path) => {
            let fname = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file");
            let mut repaint = || {
                let _ = surf.present_rect(
                    conn,
                    win,
                    gc,
                    depth,
                    0,
                    0,
                    surf.width() as i32,
                    surf.height() as i32,
                );
                let _ = conn.flush();
            };
            let heading = if i18n::current_locale() == "en" {
                format!("{fname} already exists.")
            } else {
                format!("{fname} — {}", i18n::tr("This name is already in use"))
            };
            let ok = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win,
                text,
                scale,
                st.light,
                &ConfirmOpts {
                    title: i18n::tr("Confirm Save As"),
                    heading: &heading,
                    body: i18n::tr("Do you want to replace it?"),
                    confirm_label: i18n::t(MsgKey::Yes),
                    cancel_label: i18n::t(MsgKey::No),
                    danger: true,
                },
                &mut repaint,
            );
            if ok {
                finish_paths(vec![path], conn, screen_num, win, gc, depth, surf, text, st, scale)
            } else {
                None
            }
        }
        InterpretAction::Accept(paths) => {
            if matches!(st.req.mode, DialogMode::Folder | DialogMode::SaveFiles) {
                finish_folder(&paths[0], conn, screen_num, win, gc, depth, surf, text, st, scale)
            } else {
                finish_paths(paths, conn, screen_num, win, gc, depth, surf, text, st, scale)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_folder(
    folder: &Path,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut ChooserState,
    scale: f32,
) -> Option<DialogResult> {
    if !folder.is_dir() {
        let msg = if i18n::current_locale() == "en" {
            format!(
                "{}\nPath does not exist.\nCheck the path and try again.",
                folder.display()
            )
        } else {
            format!("{}\n{}", folder.display(), i18n::tr("Invalid source paths"))
        };
        show_error_dialog(
            conn,
            screen_num,
            win,
            gc,
            depth,
            surf,
            text,
            st.light,
            scale,
            &st.req.title,
            &msg,
        );
        return None;
    }
    if st.req.mode == DialogMode::SaveFiles {
        if !is_writable_dir(folder) {
            show_error_dialog(
                conn,
                screen_num,
                win,
                gc,
                depth,
                surf,
                text,
                st.light,
                scale,
                &st.req.title,
                &format!(
                    "{}\n{}",
                    folder.display(),
                    i18n::tr("You can't save here. Please choose another location.")
                ),
            );
            return None;
        }
        let (targets, exist) = save_files_targets(folder, &st.req.files);
        if !exist.is_empty() {
            let heading = if exist.len() == 1 {
                let bn = exist[0]
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file");
                if i18n::current_locale() == "en" {
                    format!("{bn} already exists.")
                } else {
                    format!("{bn} — {}", i18n::tr("This name is already in use"))
                }
            } else if i18n::current_locale() == "en" {
                format!("{} files already exist in {}.", exist.len(), folder.display())
            } else {
                format!(
                    "{} — {}",
                    i18n::format_items_count(i18n::current_locale(), exist.len()),
                    i18n::tr("This name is already in use")
                )
            };
            let mut repaint = || {
                let _ = surf.present_rect(
                    conn,
                    win,
                    gc,
                    depth,
                    0,
                    0,
                    surf.width() as i32,
                    surf.height() as i32,
                );
                let _ = conn.flush();
            };
            let ok = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win,
                text,
                scale,
                st.light,
                &ConfirmOpts {
                    title: i18n::tr("Confirm Save As"),
                    heading: &heading,
                    body: i18n::tr("Do you want to replace them?"),
                    confirm_label: i18n::t(MsgKey::Yes),
                    cancel_label: i18n::t(MsgKey::No),
                    danger: true,
                },
                &mut repaint,
            );
            if !ok {
                return None;
            }
        }
        return Some(st.build_answer(targets));
    }
    if st.req.writable && !is_writable_dir(folder) {
        show_error_dialog(
            conn,
            screen_num,
            win,
            gc,
            depth,
            surf,
            text,
            st.light,
            scale,
            &st.req.title,
            &format!(
                "{}\n{}",
                folder.display(),
                i18n::tr("You can't save here. Please choose another location.")
            ),
        );
        return None;
    }
    Some(st.build_answer(vec![folder.to_path_buf()]))
}

#[allow(clippy::too_many_arguments)]
fn finish_paths(
    paths: Vec<PathBuf>,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut ChooserState,
    scale: f32,
) -> Option<DialogResult> {
    if st.req.mode == DialogMode::Open {
        for p in &paths {
            if !p.exists() {
                let bn = p.file_name().and_then(|s| s.to_str()).unwrap_or("file");
                let msg = if i18n::current_locale() == "en" {
                    format!("{bn}\nFile not found.\nCheck the file name and try again.")
                } else {
                    format!("{bn}\n{}", i18n::tr("One or more items could not be processed:"))
                };
                show_error_dialog(
                    conn,
                    screen_num,
                    win,
                    gc,
                    depth,
                    surf,
                    text,
                    st.light,
                    scale,
                    &st.req.title,
                    &msg,
                );
                return None;
            }
            if st.req.writable && !is_writable_file(p) {
                let bn = p.file_name().and_then(|s| s.to_str()).unwrap_or("file");
                let msg = if i18n::current_locale() == "en" {
                    format!("{bn}\nThis file is read-only. Please choose a writable file.")
                } else {
                    format!("{bn}\n{}", i18n::tr("Read-only"))
                };
                show_error_dialog(
                    conn,
                    screen_num,
                    win,
                    gc,
                    depth,
                    surf,
                    text,
                    st.light,
                    scale,
                    &st.req.title,
                    &msg,
                );
                return None;
            }
        }
    }
    Some(st.build_answer(paths))
}

#[allow(clippy::too_many_arguments)]
fn show_error_dialog(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    light: bool,
    scale: f32,
    title: &str,
    msg: &str,
) {
    let mut repaint = || {
        let _ = surf.present_rect(
            conn,
            win,
            gc,
            depth,
            0,
            0,
            surf.width() as i32,
            surf.height() as i32,
        );
        let _ = conn.flush();
    };
    let mut lines = msg.splitn(2, '\n');
    let heading = lines.next().unwrap_or(msg);
    let body = lines.next().unwrap_or("");
    let _ = dialogs::show_confirm_dialog(
        conn,
        screen_num,
        win,
        text,
        scale,
        light,
        &ConfirmOpts {
            title,
            heading,
            body,
            confirm_label: i18n::t(MsgKey::Ok),
            cancel_label: i18n::t(MsgKey::Close),
            danger: false,
        },
        &mut repaint,
    );
}

#[allow(clippy::too_many_arguments)]
fn trigger_new_folder(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut ChooserState,
    scale: f32,
) {
    let Some(dir) = st.loc.current_dir().map(Path::to_path_buf) else {
        show_error_dialog(
            conn,
            screen_num,
            win,
            gc,
            depth,
            surf,
            text,
            st.light,
            scale,
            &st.req.title,
            i18n::tr("You can't create a folder here. Open a folder or a drive first."),
        );
        return;
    };
    match create_new_folder(&dir) {
        Ok(created) => {
            st.reload();
            if let Some(idx) = st.entries.iter().position(|e| e.path == created) {
                st.selected.clear();
                st.selected.insert(idx);
                st.last_clicked = Some(idx);
                st.rename_row = Some(idx);
                st.rename_input = TextInput::new(&st.entries[idx].name);
                st.rename_input.select_all();
                st.focus = FocusTarget::InlineRename;
            }
        }
        Err(e) => {
            let msg = if i18n::current_locale() == "en" {
                format!("Could not create folder.\n{e}")
            } else {
                format!("{}\n{e}", i18n::tr("File Operation Error"))
            };
            show_error_dialog(
                conn,
                screen_num,
                win,
                gc,
                depth,
                surf,
                text,
                st.light,
                scale,
                &st.req.title,
                &msg,
            );
        }
    }
}

fn start_inline_rename(st: &mut ChooserState) {
    if st.loc.current_dir().is_none() {
        return;
    }
    if let Some(&idx) = st.selected.iter().next() {
        if let Some(ent) = st.entries.get(idx) {
            st.rename_row = Some(idx);
            st.rename_input = TextInput::new(&ent.name);
            if ent.is_dir {
                st.rename_input.select_all();
            } else {
                st.rename_input.select_stem();
            }
            st.focus = FocusTarget::InlineRename;
        }
    }
}

fn commit_inline_rename(st: &mut ChooserState) {
    let Some(idx) = st.rename_row.take() else {
        return;
    };
    st.focus = FocusTarget::FileList;
    let new_name = st.rename_input.text.trim().to_string();
    if new_name.is_empty() || new_name.contains('/') {
        return;
    }
    if let Some(ent) = st.entries.get(idx) {
        if new_name != ent.name {
            if let Some(par) = ent.path.parent() {
                let dest = par.join(&new_name);
                if fs::rename(&ent.path, &dest).is_ok() {
                    st.reload();
                    if let Some(ni) = st.entries.iter().position(|e| e.path == dest) {
                        st.selected.clear();
                        st.selected.insert(ni);
                        st.last_clicked = Some(ni);
                        // A File name box filled from the selection follows the new name
                        // (else Open / Save would go to the old, now missing, name)
                        if st.from_selection && !st.name_edited {
                            st.sync_selection_to_name();
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn delete_selected(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut ChooserState,
    scale: f32,
) {
    if st.loc.current_dir().is_none() {
        return;
    }
    let items: Vec<PathBuf> = st.selected_entries().iter().map(|e| e.path.clone()).collect();
    if items.is_empty() {
        return;
    }
    let heading = if items.len() == 1 {
        let bn = items[0].file_name().and_then(|s| s.to_str()).unwrap_or("item");
        if i18n::current_locale() == "en" {
            format!("Move '{bn}' to Recycle Bin?")
        } else {
            format!("{}: {bn}", i18n::tr("Move to Recycle Bin"))
        }
    } else if i18n::current_locale() == "en" {
        format!("Move {} items to Recycle Bin?", items.len())
    } else {
        format!(
            "{}: {}",
            i18n::tr("Move to Recycle Bin"),
            i18n::format_items_count(i18n::current_locale(), items.len())
        )
    };
    let mut repaint = || {
        let _ = surf.present_rect(
            conn,
            win,
            gc,
            depth,
            0,
            0,
            surf.width() as i32,
            surf.height() as i32,
        );
        let _ = conn.flush();
    };
    if dialogs::show_confirm_dialog(
        conn,
        screen_num,
        win,
        text,
        scale,
        st.light,
        &ConfirmOpts {
            title: i18n::t(MsgKey::Delete),
            heading: &heading,
            body: i18n::tr("Deleted items can be restored from the Recycle Bin."),
            confirm_label: i18n::t(MsgKey::Delete),
            cancel_label: i18n::t(MsgKey::Cancel),
            danger: true,
        },
        &mut repaint,
    ) {
        // A Recycle Bin on another drive means a full copy: never on the dialog thread.
        st.jobs.spawn(move || {
            for p in items {
                let _ = move_to_trash(&p);
            }
        });
    }
}

/// Item an arrow / Home / End / Page key moves to in the file list. `cols` is the number of
/// items per grid row (1 in Details). With nothing selected the first move lands on the current
/// item itself (the first one on a fresh folder) instead of skipping past it.
fn list_key_target(
    ks0: u32,
    cur: Option<usize>,
    none_selected: bool,
    len: usize,
    cols: usize,
    page: usize,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let last = len - 1;
    let cols = cols.max(1);
    let page_step = (page / cols).max(1) * cols;
    let cur_i = cur.unwrap_or(0).min(last);
    let moves = matches!(ks0, XK_UP | XK_DOWN) || (cols > 1 && matches!(ks0, XK_LEFT | XK_RIGHT));
    if none_selected && moves {
        return Some(cur_i);
    }
    match ks0 {
        XK_UP => Some(cur_i.checked_sub(cols).unwrap_or(cur_i)),
        XK_DOWN => Some(if cur_i + cols <= last { cur_i + cols } else { cur_i }),
        XK_LEFT if cols > 1 => Some(cur_i.saturating_sub(1)),
        XK_RIGHT if cols > 1 => Some((cur_i + 1).min(last)),
        XK_HOME => Some(0),
        XK_END => Some(last),
        XK_PAGE_UP => Some(cur_i.saturating_sub(page_step)),
        XK_PAGE_DOWN => Some((cur_i + page_step).min(last)),
        _ => None,
    }
}

/// Smallest change to the (row-aligned) scroll offset that keeps item `n` on screen.
fn scroll_to_show(n: usize, scroll: usize, cols: usize, page: usize) -> usize {
    let cols = cols.max(1);
    let page = (page / cols).max(1) * cols;
    let first = scroll / cols * cols;
    let row_start = n / cols * cols;
    if row_start < first {
        row_start
    } else if row_start >= first + page {
        row_start + cols - page
    } else {
        first
    }
}

/// New scroll row after one wheel event: button 4 = up, 5 = down, sideways buttons do nothing.
fn wheel_scrolled(row: usize, max_row: usize, button: u8) -> usize {
    match button {
        4 => row.saturating_sub(1),
        5 => (row + 1).min(max_row),
        _ => row,
    }
}

fn paste_files(st: &mut ChooserState) {
    let Some(dest_dir) = st.loc.current_dir().map(Path::to_path_buf) else {
        return;
    };
    let Some(clip) = st.file_clip.clone() else {
        return;
    };
    let cut = clip.cut;
    st.jobs
        .spawn(move || file_jobs::paste_into(&clip.paths, &dest_dir, cut));
    if cut {
        st.file_clip = None;
    }
}

fn build_organize_menu(st: &ChooserState) -> Vec<MenuItem> {
    let in_dir = st.loc.current_dir().is_some();
    let has_sel = in_dir && !st.selected.is_empty();
    let has_clip = in_dir && st.file_clip.is_some();
    vec![
        MenuItem::action("cut", i18n::t(MsgKey::Cut))
            .with_shortcut("Ctrl+X")
            .with_enabled(has_sel),
        MenuItem::action("copy", i18n::t(MsgKey::Copy))
            .with_shortcut("Ctrl+C")
            .with_enabled(has_sel),
        MenuItem::action("paste", i18n::t(MsgKey::Paste))
            .with_shortcut("Ctrl+V")
            .with_enabled(has_clip),
        MenuItem::action("select_all", i18n::t(MsgKey::SelectAll))
            .with_shortcut("Ctrl+A")
            .with_enabled(st.req.multiple),
        MenuItem::Separator,
        MenuItem::submenu(
            i18n::tr("Layout"),
            vec![
                MenuItem::action("toggle_nav", i18n::tr("Navigation pane")).with_mark(
                    if st.nav_visible {
                        MenuMark::Check
                    } else {
                        MenuMark::None
                    },
                ),
            ],
        ),
        MenuItem::Separator,
        MenuItem::action("delete", i18n::t(MsgKey::Delete))
            .with_enabled(has_sel)
            .with_danger(),
        MenuItem::action("rename", i18n::t(MsgKey::Rename))
            .with_shortcut("F2")
            .with_enabled(has_sel),
        MenuItem::Separator,
        MenuItem::action("close", i18n::t(MsgKey::Close)),
    ]
}

fn build_view_menu(cur: ViewMode) -> Vec<MenuItem> {
    let opts = [
        (ViewMode::XLarge, i18n::tr("Extra large icons")),
        (ViewMode::Large, i18n::tr("Large icons")),
        (ViewMode::Medium, i18n::tr("Medium icons")),
        (ViewMode::Small, i18n::tr("Small icons")),
        (ViewMode::List, i18n::tr("List")),
        (ViewMode::Details, i18n::tr("Details")),
    ];
    opts.into_iter()
        .map(|(m, lbl)| {
            MenuItem::action(format!("view:{}", m.as_str()), lbl).with_mark(if cur == m {
                MenuMark::Radio
            } else {
                MenuMark::None
            })
        })
        .collect()
}

fn build_list_context_menu(
    st: &ChooserState,
    has_sel: bool,
    in_dir: bool,
    has_clip: bool,
) -> Vec<MenuItem> {
    let mut items = Vec::new();
    if has_sel {
        items.push(MenuItem::action("open_sel", i18n::t(MsgKey::Open)).with_shortcut("Enter"));
        items.push(MenuItem::Separator);
        items.push(
            MenuItem::action("cut", i18n::t(MsgKey::Cut))
                .with_shortcut("Ctrl+X")
                .with_enabled(in_dir),
        );
        items.push(
            MenuItem::action("copy", i18n::t(MsgKey::Copy))
                .with_shortcut("Ctrl+C")
                .with_enabled(in_dir),
        );
        items.push(
            MenuItem::action("paste", i18n::t(MsgKey::Paste))
                .with_shortcut("Ctrl+V")
                .with_enabled(in_dir && has_clip),
        );
        items.push(MenuItem::Separator);
        items.push(
            MenuItem::action("rename", i18n::t(MsgKey::Rename))
                .with_shortcut("F2")
                .with_enabled(in_dir),
        );
        items.push(
            MenuItem::action("delete", i18n::t(MsgKey::Delete))
                .with_shortcut("Del")
                .with_enabled(in_dir)
                .with_danger(),
        );
    } else {
        items.push(MenuItem::submenu(i18n::t(MsgKey::View), build_view_menu(st.view_mode)));
        items.push(MenuItem::submenu(
            i18n::t(MsgKey::SortBy),
            vec![
                MenuItem::action("sort:name", i18n::t(MsgKey::Name)).with_mark(
                    if st.sort_col == SortCol::Name {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    },
                ),
                MenuItem::action("sort:date", i18n::t(MsgKey::DateModified)).with_mark(
                    if st.sort_col == SortCol::Date {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    },
                ),
                MenuItem::action("sort:type", i18n::tr("Type")).with_mark(if st.sort_col == SortCol::Type {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }),
                MenuItem::action("sort:size", i18n::tr("Size")).with_mark(if st.sort_col == SortCol::Size {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }),
            ],
        ));
        items.push(MenuItem::action("refresh", i18n::t(MsgKey::Refresh)).with_shortcut("F5"));
        items.push(MenuItem::Separator);
        items.push(
            MenuItem::action("new_folder", i18n::t(MsgKey::NewFolder))
                .with_shortcut("Ctrl+Shift+N")
                .with_enabled(in_dir),
        );
        items.push(
            MenuItem::action("paste", i18n::t(MsgKey::Paste))
                .with_shortcut("Ctrl+V")
                .with_enabled(in_dir && has_clip),
        );
    }
    items
}

#[allow(clippy::too_many_arguments)]
fn handle_menu_action(
    act: &str,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut ChooserState,
    scale: f32,
) -> Option<DialogResult> {
    if let Some(v) = act.strip_prefix("view:") {
        st.set_view_mode(ViewMode::from_str(v));
        return None;
    }
    match act {
        "open_sel" => {
            if let Some(&idx) = st.selected.iter().next() {
                return activate_entry(idx, conn, screen_num, win, gc, depth, surf, text, st, scale);
            }
        }
        "cut" => {
            let paths: Vec<PathBuf> = st.selected_entries().iter().map(|e| e.path.clone()).collect();
            if !paths.is_empty() {
                st.file_clip = Some(FileClipboard { paths, cut: true });
            }
        }
        "copy" => {
            let paths: Vec<PathBuf> = st.selected_entries().iter().map(|e| e.path.clone()).collect();
            if !paths.is_empty() {
                st.file_clip = Some(FileClipboard { paths, cut: false });
            }
        }
        "paste" => paste_files(st),
        "select_all" => {
            if st.req.multiple {
                st.selected = (0..st.entries.len()).collect();
                st.sync_selection_to_name();
            }
        }
        "toggle_nav" => st.nav_visible = !st.nav_visible,
        "delete" => delete_selected(conn, screen_num, win, gc, depth, surf, text, st, scale),
        "rename" => start_inline_rename(st),
        "new_folder" => trigger_new_folder(conn, screen_num, win, gc, depth, surf, text, st, scale),
        "refresh" => st.reload(),
        "sort:name" => st.toggle_sort(SortCol::Name),
        "sort:date" => st.toggle_sort(SortCol::Date),
        "sort:type" => st.toggle_sort(SortCol::Type),
        "sort:size" => st.toggle_sort(SortCol::Size),
        "close" => {
            return Some(DialogResult {
                code: 1,
                paths: Vec::new(),
                filter_index: None,
                choices: Vec::new(),
            });
        }
        _ => {}
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_buttons_fire_only_on_release_over_the_pressed_button() {
        assert!(button_click_completes(&HitId::Accept, Some(&HitId::Accept)));
        assert!(button_click_completes(&HitId::Cancel, Some(&HitId::Cancel)));
        assert!(button_click_completes(&HitId::HideFolders, Some(&HitId::HideFolders)));
        // Dragged off before releasing: no action.
        assert!(!button_click_completes(&HitId::Accept, None));
        assert!(!button_click_completes(&HitId::Accept, Some(&HitId::Cancel)));
        assert!(!button_click_completes(&HitId::Cancel, Some(&HitId::FileListBg)));
    }

    #[test]
    fn wheel_moves_one_row_per_event_in_the_right_direction() {
        assert_eq!(wheel_scrolled(5, 10, 4), 4);
        assert_eq!(wheel_scrolled(5, 10, 5), 6);
        assert_eq!(wheel_scrolled(0, 10, 4), 0);
        assert_eq!(wheel_scrolled(10, 10, 5), 10);
        assert_eq!(wheel_scrolled(5, 10, 6), 5);
    }

    #[test]
    fn nothing_is_preselected_on_open_or_after_navigating() {
        let _guard = crate::test_locale_guard("en");
        let root =
            std::env::temp_dir().join(format!("nfua-fd-nosel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("alpha/inner")).unwrap();
        fs::create_dir_all(root.join("beta")).unwrap();
        fs::write(root.join("note.txt"), b"x").unwrap();
        for mode in [DialogMode::Open, DialogMode::Folder] {
            let mut req = DialogRequest::new(mode);
            req.current_folder = Some(root.clone());
            let mut st = ChooserState::new(req, DialogSettings::open(), false, (0, 120, 215));
            assert!(!st.entries.is_empty());
            // "Select Folder" / Enter with nothing picked must mean the folder on screen,
            // not its first subfolder
            assert!(st.selected.is_empty(), "{mode:?}: row selected on open");
            assert!(st.selected_entries().is_empty());
            st.navigate(Location::Dir(root.join("alpha")), true);
            assert!(st.selected.is_empty(), "{mode:?}: row selected after navigate");
            st.go_back();
            assert!(st.selected.is_empty(), "{mode:?}: row selected after Back");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn inline_rename_updates_the_file_name_box_taken_from_the_selection() {
        let _guard = crate::test_locale_guard("en");
        let root =
            std::env::temp_dir().join(format!("nfua-fd-rename-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("old.txt"), b"x").unwrap();
        let mut req = DialogRequest::new(DialogMode::Open);
        req.current_folder = Some(root.clone());
        let mut st = ChooserState::new(req, DialogSettings::open(), false, (0, 120, 215));
        let idx = st.entries.iter().position(|e| e.name == "old.txt").unwrap();
        st.selected.insert(idx);
        st.last_clicked = Some(idx);
        st.sync_selection_to_name();
        assert_eq!(st.name_input.text, "old.txt");
        start_inline_rename(&mut st);
        st.rename_input.set_text("new.txt");
        commit_inline_rename(&mut st);
        assert!(root.join("new.txt").is_file());
        assert_eq!(st.name_input.text, "new.txt");

        // A name the user typed is left alone
        st.name_input.set_text("typed.txt");
        st.name_edited = true;
        st.from_selection = false;
        start_inline_rename(&mut st);
        st.rename_input.set_text("newer.txt");
        commit_inline_rename(&mut st);
        assert!(root.join("newer.txt").is_file());
        assert_eq!(st.name_input.text, "typed.txt");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn first_arrow_selects_the_first_item_instead_of_skipping_it() {
        // Fresh folder: nothing selected, no current item
        assert_eq!(list_key_target(XK_DOWN, None, true, 5, 1, 14), Some(0));
        assert_eq!(list_key_target(XK_UP, None, true, 5, 1, 14), Some(0));
        // Then Down walks on
        assert_eq!(list_key_target(XK_DOWN, Some(0), false, 5, 1, 14), Some(1));
        assert_eq!(list_key_target(XK_DOWN, Some(4), false, 5, 1, 14), Some(4));
        // Left / Right are not list moves in Details
        assert_eq!(list_key_target(XK_LEFT, None, true, 5, 1, 14), None);
        assert_eq!(list_key_target(XK_DOWN, None, true, 0, 1, 14), None);
    }

    #[test]
    fn arrows_move_by_whole_rows_in_icon_grids() {
        // 6 items per row, 3 rows visible
        assert_eq!(list_key_target(XK_DOWN, Some(2), false, 60, 6, 18), Some(8));
        assert_eq!(list_key_target(XK_UP, Some(8), false, 60, 6, 18), Some(2));
        assert_eq!(list_key_target(XK_UP, Some(2), false, 60, 6, 18), Some(2));
        assert_eq!(list_key_target(XK_RIGHT, Some(2), false, 60, 6, 18), Some(3));
        assert_eq!(list_key_target(XK_LEFT, Some(0), false, 60, 6, 18), Some(0));
        // No item below in a short last row: stay put
        assert_eq!(list_key_target(XK_DOWN, Some(56), false, 60, 6, 18), Some(56));
        assert_eq!(list_key_target(XK_PAGE_DOWN, Some(1), false, 60, 6, 18), Some(19));
    }

    #[test]
    fn scrolling_keeps_grid_rows_aligned_and_the_target_visible() {
        // Details: 10 visible rows
        assert_eq!(scroll_to_show(3, 0, 1, 10), 0);
        assert_eq!(scroll_to_show(10, 0, 1, 10), 1);
        assert_eq!(scroll_to_show(2, 5, 1, 10), 2);
        // Grid: 6 per row, 3 rows (18 items) visible
        assert_eq!(scroll_to_show(17, 0, 6, 18), 0);
        assert_eq!(scroll_to_show(18, 0, 6, 18), 6);
        assert_eq!(scroll_to_show(40, 0, 6, 18), 24);
        assert_eq!(scroll_to_show(1, 24, 6, 18), 0);
        // An unaligned old offset snaps to its row
        assert_eq!(scroll_to_show(9, 7, 6, 18), 6);
        for n in 0..60 {
            let sc = scroll_to_show(n, 0, 6, 18);
            assert_eq!(sc % 6, 0);
            assert!(sc <= n && n < sc + 18);
        }
    }

    #[test]
    fn palette_keeps_extreme_accents_readable() {
        for (light, accent) in [
            (false, (0, 0, 0)),
            (true, (255, 255, 255)),
            (false, (0, 120, 215)),
            (true, (0, 120, 215)),
        ] {
            let pal = Palette::for_mode(light, accent);
            assert!(theme::contrast_ratio_rgb(pal.accent, pal.fd_bottom) >= 3.5);
            assert_eq!(pal.on_accent, theme::contrast_ink(pal.accent));
            // Either ink is the better one of near-black / white, which never falls below 4.3
            assert!(theme::contrast_ratio_rgb(pal.on_accent, pal.accent) >= 4.3);
        }
    }

    #[test]
    fn typed_text_follows_the_active_layout_altgr_and_caps() {
        let g1: u16 = 1 << 13;
        // keycode 10: a A ф Ф (+ no level 3); keycode 11: u U г Г, AltGr in group 2 = ґ Ґ
        let km = xkb::CoreKeymap::from_parts(
            10,
            8,
            vec![
                0x61, 0x41, 0x6c6, 0x6e6, 0, 0, 0, 0, //
                0x75, 0x55, 0x6c7, 0x6e7, 0, 0, 0x6ad, 0x6bd,
            ],
        );
        let pk = PhysicalKeys::default();
        let ch = |kc: u8, state: u16| xkb::keysym_to_char(text_keysym(&km, xkb::DEFAULT_LEVEL3_MASK, &pk, kc, state, state & 1 != 0));
        assert_eq!(ch(10, 0), Some('a'));
        assert_eq!(ch(10, xkb::STATE_SHIFT), Some('A'));
        assert_eq!(ch(10, xkb::STATE_LOCK), Some('A'), "Caps Lock");
        assert_eq!(ch(10, g1), Some('ф'), "Ukrainian group");
        assert_eq!(ch(10, g1 | xkb::STATE_SHIFT), Some('Ф'));
        assert_eq!(ch(11, g1 | xkb::STATE_MOD5), Some('ґ'), "AltGr");
        assert_eq!(ch(11, g1 | xkb::STATE_MOD5 | xkb::STATE_SHIFT), Some('Ґ'));
        // Latin-1 keysyms are typed too (the old local decoder dropped them)
        assert_eq!(xkb::keysym_to_char(0xe9), Some('é'));
        // No server keymap: falls back to the group-0 table without panicking
        let empty = xkb::CoreKeymap::default();
        assert_eq!(text_keysym(&empty, 0, &pk, 10, g1, false), 0);
        assert_eq!(text_keysym(&km, 0, &pk, 255, 0, false), 0);
    }
}


#[cfg(test)]
mod render_tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-fd-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn px(surf: &ShmSurface, x: i32, y: i32) -> (u8, u8, u8) {
        let i = ((y as usize) * (surf.width() as usize) + x as usize) * 4;
        let p = surf.pixels();
        (p[i + 2], p[i + 1], p[i])
    }

    fn diff(a: (u8, u8, u8), b: (u8, u8, u8)) -> i32 {
        (a.0 as i32 - b.0 as i32)
            .abs()
            .max((a.1 as i32 - b.1 as i32).abs())
            .max((a.2 as i32 - b.2 as i32).abs())
    }

    #[test]
    fn large_folder_shows_a_visible_scrollbar_in_every_view() {
        let _guard = crate::test_locale_guard("en");
        // 2,029 screenshots: 7x4 Medium grid on a 960x560 @ 200% dialog, as seen live.
        let root = temp_dir("bigsb");
        for i in 0..2029 {
            fs::write(root.join(format!("Snip_20261204_{i:06}.png")), b"").unwrap();
        }
        let mut req = DialogRequest::new(DialogMode::Open);
        req.current_folder = Some(root.clone());
        let mut text = TextEngine::new(None).expect("UI font");
        let mut icons = AssetIcons::new();
        for light in [false, true] {
            let mut st = ChooserState::new(req.clone(), DialogSettings::open(), light, (0, 120, 215));
            assert_eq!(st.entries.len(), 2029);
            let pal = Palette::for_mode(light, (0, 120, 215));
            for (w, h, scale) in [(1920u32, 1120u32, 2.0f32), (960, 560, 1.0)] {
                for vm in [ViewMode::Medium, ViewMode::Large, ViewMode::XLarge, ViewMode::Details] {
                    for scroll in [0usize, 1000, 2028] {
                        st.view_mode = vm;
                        st.list_scroll = scroll;
                        let mut surf = ShmSurface::new_offscreen(w, h);
                        let out = render_dialog(&mut surf, &mut text, &mut icons, &st, scale);
                        let ctx = format!("{vm:?} light={light} {w}x{h}@{scale} scroll={scroll}");
                        let sb = out.list_scrollbar.unwrap_or_else(|| panic!("no scrollbar: {ctx}"));
                        let lr = &out.list_rect;
                        // Flush with the right edge of the list, inside the window
                        assert_eq!(sb.track_x + sb.track_w, lr.x + lr.w, "{ctx}");
                        assert!(sb.track_x + sb.track_w <= w as i32, "{ctx}");
                        assert!(sb.track_w >= (SCROLL_W as f32 * scale) as i32, "{ctx}");
                        let min_thumb = ((LIST_MIN_THUMB as f32) * scale).round() as i32;
                        assert!(sb.thumb_h >= min_thumb, "thumb {} < {min_thumb}: {ctx}", sb.thumb_h);
                        // Really painted, with contrast against the list background
                        let cx = sb.track_x + sb.track_w / 2;
                        let thumb_px = px(&surf, cx, sb.thumb_y + sb.thumb_h / 2);
                        assert!(diff(thumb_px, pal.bg) >= 50, "thumb invisible {thumb_px:?}: {ctx}");
                        let track_y = if sb.thumb_y - sb.track_y > 4 {
                            sb.track_y + 2
                        } else {
                            sb.thumb_y + sb.thumb_h + 2
                        };
                        let track_px = px(&surf, cx, track_y);
                        assert!(diff(track_px, pal.bg) >= 10, "track invisible {track_px:?}: {ctx}");
                        let edge_px = px(&surf, sb.track_x, track_y);
                        assert!(diff(edge_px, pal.bg) >= 20, "track edge invisible: {ctx}");
                        // Thumb tracks the scroll position
                        if scroll == 0 {
                            assert_eq!(sb.thumb_y, sb.track_y, "{ctx}");
                        } else if scroll == 2028 {
                            assert_eq!(sb.thumb_y + sb.thumb_h, sb.track_y + sb.track_h, "{ctx}");
                        }
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explorer_folder_sort_and_view_are_honored_read_only_and_dialog_choices_remembered() {
        let _guard = crate::test_locale_guard("en");
        let base = temp_dir("folderprefs");
        let xdg = base.join("xdg"); // fake XDG_CONFIG_HOME
        let shots = base.join("Screenshots");
        let plain = base.join("Plain");
        fs::create_dir_all(&shots).unwrap();
        fs::create_dir_all(&plain).unwrap();
        let now = std::time::SystemTime::now();
        for (name, age_days) in [("Alpha_old.png", 30u64), ("Beta_mid.png", 10), ("Zulu_new.png", 0)] {
            let p = shots.join(name);
            fs::write(&p, b"x").unwrap();
            let f = fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(now - Duration::from_secs(age_days * 86_400)).unwrap();
        }
        fs::write(plain.join("b.txt"), b"x").unwrap();
        fs::write(plain.join("a.txt"), b"x").unwrap();

        let folders = explorer_folders_file(&xdg);
        fs::create_dir_all(folders.parent().unwrap()).unwrap();
        let explorer_json = serde_json::to_string_pretty(&json!({
            fdcore::normalize_path(&shots).to_string_lossy(): {"sort": "date", "desc": true, "view": "large"}
        }))
        .unwrap();
        fs::write(&folders, &explorer_json).unwrap();
        let sig_before = nfua_common_rs::config::signature(&folders);

        let mut req = DialogRequest::new(DialogMode::Open);
        req.current_folder = Some(plain.clone());
        let mut st = ChooserState::new(req, DialogSettings::open(), false, (0, 120, 215));
        // Isolate from the real config: own settings + Explorer file in the temp tree
        st.settings = DialogSettings::at(base.join("filedialog.json"));
        st.explorer_folders = folders.clone();
        st.default_view = ViewMode::Details;

        st.navigate(Location::Dir(shots.clone()), true);
        assert_eq!((st.sort_col, st.sort_asc), (SortCol::Date, false));
        assert_eq!(st.view_mode, ViewMode::Large);
        let names: Vec<&str> = st.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["Zulu_new.png", "Beta_mid.png", "Alpha_old.png"], "newest first");

        // A folder Explorer knows nothing about: Name A-Z, default view
        st.navigate(Location::Dir(plain.clone()), true);
        assert_eq!((st.sort_col, st.sort_asc), (SortCol::Name, true));
        assert_eq!(st.view_mode, ViewMode::Details);
        assert_eq!(st.entries[0].name, "a.txt");

        // Symlinked / un-normalized path to the same folder still finds Explorer's entry
        let link = base.join("shots-link");
        std::os::unix::fs::symlink(&shots, &link).unwrap();
        st.navigate(Location::Dir(link.clone()), true);
        assert_eq!((st.sort_col, st.sort_asc, st.view_mode), (SortCol::Date, false, ViewMode::Large));
        st.navigate(Location::Dir(plain.join("..").join("Screenshots")), true);
        assert_eq!((st.sort_col, st.sort_asc), (SortCol::Date, false));

        // A sort picked in the dialog is remembered (in the dialog's own config) and wins
        st.navigate(Location::Dir(shots.clone()), true);
        st.toggle_sort(SortCol::Name);
        assert_eq!((st.sort_col, st.sort_asc), (SortCol::Name, true));
        st.navigate(Location::Dir(plain.clone()), true);
        st.navigate(Location::Dir(shots.clone()), true);
        assert_eq!((st.sort_col, st.sort_asc), (SortCol::Name, true));
        assert_eq!(st.view_mode, ViewMode::Large, "Explorer's view still applies");
        assert_eq!(st.entries[0].name, "Alpha_old.png");
        // ... and survives into a new dialog
        let mut req = DialogRequest::new(DialogMode::Open);
        req.current_folder = Some(plain.clone());
        let mut st2 = ChooserState::new(req, DialogSettings::open(), false, (0, 120, 215));
        st2.settings = DialogSettings::at(base.join("filedialog.json"));
        st2.explorer_folders = folders.clone();
        st2.navigate(Location::Dir(shots.clone()), true);
        assert_eq!((st2.sort_col, st2.sort_asc), (SortCol::Name, true));

        // Explorer's file was only ever read
        assert_eq!(fs::read_to_string(&folders).unwrap(), explorer_json);
        assert_eq!(nfua_common_rs::config::signature(&folders), sig_before);
        let explorer_dir: Vec<_> = fs::read_dir(folders.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(explorer_dir.len(), 1, "nothing created next to folders.json: {explorer_dir:?}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn grid_labels_wrap_onto_two_lines_with_ellipsis_only_on_line_two() {
        let mut m = |t: &str| t.chars().count() as i32 * 10;
        // Fits: one line, untouched
        assert_eq!(wrap_label_2("a.png", 100, &mut m), vec!["a.png"]);
        assert_eq!(wrap_label_2("", 100, &mut m), vec![""]);
        // Breaks after the underscore instead of mid-number
        let l = wrap_label_2("Snip_20261204_1732.png", 140, &mut m);
        assert_eq!(l, vec!["Snip_20261204_", "1732.png"]);
        // Too long for two lines: line 1 full, line 2 ellipsized, both fit
        let l = wrap_label_2("Snip_20261204_173243_59_converted_copy.png", 140, &mut m);
        assert_eq!(l.len(), 2);
        assert!(!l[0].contains('\u{2026}'));
        assert!(l[1].ends_with('\u{2026}'));
        assert!(l.iter().all(|x| m(x) <= 140), "{l:?}");
        assert!(l[0].starts_with("Snip_20261204_"));
        // No break characters: character wrap
        let l = wrap_label_2("abcdefghijklmnopqrstuvwxyz", 100, &mut m);
        assert_eq!(l[0], "abcdefghij");
        assert_eq!(l[1].chars().count(), 10);
        assert!(l[1].ends_with('\u{2026}'));
        // Space break drops the space
        assert_eq!(
            wrap_label_2("Holiday photos 2026.jpg", 160, &mut m),
            vec!["Holiday photos", "2026.jpg"]
        );
        // Multibyte names never split inside a char
        let l = wrap_label_2("Знімок_екрана_2026_12_04.png", 120, &mut m);
        assert!(l.len() == 2 && l.iter().all(|x| m(x) <= 120), "{l:?}");
        // Narrow column still makes progress
        let l = wrap_label_2("abc", 5, &mut m);
        assert_eq!(l[0], "a");
    }

    #[test]
    fn theme_tokens_honor_modern_vs_classic_and_warm_pastel_overrides() {
        // 1. Modern Rounded vs Classic Sharp radii
        let p_mod = Palette::for_theme(
            false,
            (0, 120, 215),
            UiStyle::Modern,
            ModernPaletteId::TitaniumNeon,
            &serde_json::Map::new(),
        );
        assert!(p_mod.rounded);
        assert!(p_mod.radius(6, 120, 24, 2.0) > 0);

        let p_cls = Palette::for_theme(
            false,
            (0, 120, 215),
            UiStyle::Classic,
            ModernPaletteId::TitaniumNeon,
            &serde_json::Map::new(),
        );
        assert!(!p_cls.rounded);
        assert_eq!(p_cls.radius(6, 120, 24, 2.0), 0);

        // 2. Cozy Warm light `modern_colors` overrides (Warm Cream)
        let warm_preset = nfua_common_rs::themes_gallery::find_theme("warm-cream").unwrap();
        let warm_map = warm_preset.modern_colors_map();
        let warm_pal = Palette::for_theme(
            true,
            (0xc8, 0x5a, 0x32),
            UiStyle::Modern,
            ModernPaletteId::TitaniumNeon,
            &warm_map,
        );
        assert_eq!(warm_pal.fd_bottom, warm_preset.surface_bg);
        assert_eq!(warm_pal.bg, warm_preset.card_bg);
        assert!(theme::contrast_ratio_rgb(warm_pal.text, warm_pal.bg) >= 4.5);
        assert!(theme::contrast_ratio_rgb(warm_pal.accent, warm_pal.fd_bottom) >= 3.5);
        assert!(channel_diff(warm_pal.scroll_handle, warm_pal.bg) >= 50);

        // 3. Polarity mismatch safety: light Cozy Warm map must NOT paint onto forced dark mode
        let dark_forced = Palette::for_theme(
            false,
            (0xc8, 0x5a, 0x32),
            UiStyle::Modern,
            ModernPaletteId::TitaniumNeon,
            &warm_map,
        );
        assert!(relative_luminance(dark_forced.bg) < 0.2);
        assert!(theme::contrast_ratio_rgb(dark_forced.text, dark_forced.bg) >= 4.5);

        // 4. Pastel soft preset (Sakura Pastel)
        let sakura = nfua_common_rs::themes_gallery::find_theme("sakura-pastel").unwrap();
        let sak_pal = Palette::for_theme(
            true,
            (0xd9, 0x6b, 0x90),
            UiStyle::Modern,
            ModernPaletteId::TitaniumNeon,
            &sakura.modern_colors_map(),
        );
        assert_eq!(sak_pal.fd_bottom, sakura.surface_bg);
        assert!(theme::contrast_ratio_rgb(sak_pal.accent, sak_pal.bg) >= 3.5);
    }

    #[test]
    fn i18n_standard_labels_and_double_buffer_offscreen_swap() {
        let _guard = crate::test_locale_guard("en");
        // Default English labels stay 100% compatible with tests
        assert_eq!(DialogMode::Open.default_title(), "Open");
        assert_eq!(DialogMode::Open.default_accept_label(), "Open");
        assert_eq!(DialogMode::Save.default_accept_label(), "Save");
        let home = paths::home_dir();
        assert_eq!(localized_pin_label(&home), i18n::t(MsgKey::Home));
        assert_eq!(localized_pin_label(&home.join("Desktop")), i18n::t(MsgKey::Desktop));
        assert_eq!(localized_pin_label(&home.join("Documents")), i18n::t(MsgKey::Documents));
        assert_eq!(localized_pin_label(&home.join("Downloads")), i18n::t(MsgKey::Downloads));
        assert_eq!(localized_pin_label(&home.join("Pictures")), i18n::t(MsgKey::Pictures));
        // Double-buffered offscreen SHM surface renders cleanly across ping-pong swaps
        let mut surf = ShmSurface::new_offscreen(960, 560);
        surf.enable_double_buffer_offscreen();
        let mut text = TextEngine::new(None).expect("UI font");
        let mut icons = AssetIcons::new();
        let req = DialogRequest::new(DialogMode::Open);
        let st = ChooserState::new(req, DialogSettings::open(), false, (0, 120, 215));
        let _out1 = render_dialog(&mut surf, &mut text, &mut icons, &st, 1.0);
        surf.swap_buffers();
        let _out2 = render_dialog(&mut surf, &mut text, &mut icons, &st, 1.0);
        assert!(surf.is_double_buffered());
    }

    #[test]
    fn ukrainian_dialog_buttons_labels_menus_and_widths_resolve_completely() {
        let _guard = crate::test_locale_guard("uk");

        // 1. Primary buttons, titles & bottom-bar labels resolve 100% to Ukrainian
        assert_eq!(DialogMode::Open.default_title(), "Відкрити");
        assert_eq!(DialogMode::Open.default_accept_label(), "Відкрити");
        assert_eq!(DialogMode::Save.default_title(), "Зберегти як");
        assert_eq!(DialogMode::Save.default_accept_label(), "Зберегти");
        assert_eq!(DialogMode::Folder.default_title(), "Виберіть теку");
        assert_eq!(DialogMode::Folder.default_accept_label(), "Виберіть теку");
        assert_eq!(i18n::t(MsgKey::Cancel), "Скасувати");
        assert_eq!(i18n::tr("File name:"), "Ім'я файлу:");
        assert_eq!(i18n::tr("Folder:"), "Тека:");
        assert_eq!(i18n::tr("Save as type:"), "Тип файлу:");
        assert_eq!(i18n::tr("All files"), "Усі файли");
        assert_eq!(i18n::tr("All files (*.*)"), "Усі файли (*.*)");
        assert_eq!(
            FileFilter::new("All Files", vec![(0, "*".into())]).label(),
            "Усі файли (*)"
        );

        let dir = temp_dir("uk-dialog");
        fs::write(dir.join("notes.txt"), b"uk").unwrap();
        let mut req = DialogRequest::new(DialogMode::Save);
        req.current_folder = Some(dir.clone());
        req.current_name = "notes.txt".into();
        let st = ChooserState::new(req, DialogSettings::open(), false, (0, 120, 215));

        // 2. Sidebar locations & breadcrumbs resolve cleanly
        let nav = st.nav_items();
        let nav_labels: Vec<&str> = nav.iter().map(|n| n.label.as_str()).collect();
        for expected in ["Швидкий доступ", "Нещодавні файли", "Мій ПК", "Мережа", "Кошик"] {
            assert!(
                nav_labels.contains(&expected),
                "sidebar missing '{expected}': {nav_labels:?}"
            );
        }
        assert_eq!(Location::ThisPc.label(), "Мій ПК");
        assert_eq!(Location::Recent.label(), "Нещодавні файли");
        assert_eq!(Location::Network.label(), "Мережа");
        assert_eq!(Location::Trash.label(), "Кошик");
        assert_eq!(
            DriveInfo {
                label: "Local Disk".into(),
                letter: Some("C".into()),
                mount_point: PathBuf::from("/"),
                is_network: false,
                is_os: true,
                total_bytes: 100,
                avail_bytes: 50,
            }
            .display_name(),
            "Локальний диск (C:)"
        );

        // 3. Organize, View, and Background context menus resolve without English leaks
        let collect_menu_labels = |items: &[MenuItem]| -> Vec<String> {
            fn walk(items: &[MenuItem], out: &mut Vec<String>) {
                for it in items {
                    match it {
                        MenuItem::Action { label, .. } => out.push(label.clone()),
                        MenuItem::Submenu { label, items, .. } => {
                            out.push(label.clone());
                            walk(items, out);
                        }
                        MenuItem::Separator => {}
                    }
                }
            }
            let mut out = Vec::new();
            walk(items, &mut out);
            out
        };
        let org_labels = collect_menu_labels(&build_organize_menu(&st));
        for expected in ["Вирізати", "Копіювати", "Вставити", "Макет", "Панель навігації", "Видалити", "Перейменувати", "Закрити"] {
            assert!(org_labels.iter().any(|l| l == expected), "Organize menu missing '{expected}': {org_labels:?}");
        }
        assert!(!org_labels.iter().any(|l| l == "Layout" || l == "Navigation pane"));

        let view_labels = collect_menu_labels(&build_view_menu(ViewMode::Details));
        for expected in ["Величезні значки", "Великі значки", "Середні значки", "Дрібні значки", "Список", "Деталі"] {
            assert!(view_labels.iter().any(|l| l == expected), "View menu missing '{expected}': {view_labels:?}");
        }
        let bg_labels = collect_menu_labels(&build_list_context_menu(&st, false, true, false));
        for expected in ["Вигляд", "Сортувати за", "Назва", "Дата змінення", "Тип", "Розмір", "Оновити", "Нова тека"] {
            assert!(bg_labels.iter().any(|l| l == expected), "Context menu missing '{expected}': {bg_labels:?}");
        }

        // 4. Offscreen 200% HiDPI render in Save + ThisPc modes succeeds cleanly
        let mut surf = ShmSurface::new_offscreen(1920, 1120);
        let mut text = TextEngine::new(None).expect("UI font");
        let mut icons = AssetIcons::new();
        let out_save = render_dialog(&mut surf, &mut text, &mut icons, &st, 2.0);
        assert!(out_save.name_rect.x > 0 && out_save.organize_rect.w > 0);
        assert_eq!(localized_type_label("Text Document"), "Текстовий документ");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_prefills_current_name_and_filter_combo_elides_long_labels() {
        let _guard = crate::test_locale_guard("en");
        let dir = temp_dir("open-prefill-elide");
        fs::write(dir.join("target.txt"), b"x").unwrap();

        let mut req = DialogRequest::new(DialogMode::Open);
        req.current_folder = Some(dir.clone());
        req.current_name = "target.txt".into();
        req.filters = vec![FileFilter::new(
            "Extremely Long Custom Application Document Filter Name",
            vec![
                (0, "*.txt".into()),
                (0, "*.md".into()),
                (0, "*.csv".into()),
                (0, "*.json".into()),
                (0, "*.yaml".into()),
                (0, "*.toml".into()),
            ],
        )];
        let st = ChooserState::new(req, DialogSettings::open(), false, (0, 120, 215));
        // Security: Open mode must NOT pre-fill name_input from untrusted current_name.
        assert_eq!(st.name_input.text, "");
        assert_eq!(st.focus, FocusTarget::FileList);

        let mut surf = ShmSurface::new_offscreen(720, 480);
        let mut text = TextEngine::new(None).expect("UI font");
        let mut icons = AssetIcons::new();
        let out = render_dialog(&mut surf, &mut text, &mut icons, &st, 1.0);
        let full_lbl = st.current_filter().unwrap().label();
        let avail = (out.filter_rect.w - 26).max(24);
        let elided = text.elide_right(&full_lbl, avail, UI_LPX, 1.0, FontRole::UiRegular);
        assert!(elided.ends_with('\u{2026}'), "expected ellipsis on long filter label: {elided}");
        assert!(text.measure_width(&elided, UI_LPX, 1.0, FontRole::UiRegular) <= avail);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_deselect_clears_stale_subfolder_and_narrow_filter_stays_in_bounds() {
        let _guard = crate::test_locale_guard("en");
        let dir = temp_dir("folder-deselect-clear");
        fs::create_dir_all(dir.join("SubFolderA")).unwrap();

        for mode in [DialogMode::Folder, DialogMode::SaveFiles] {
            let mut req = DialogRequest::new(mode);
            req.current_folder = Some(dir.clone());
            let mut st = ChooserState::new(req, DialogSettings::open(), false, (0, 120, 215));
            let sub_idx = st
                .entries
                .iter()
                .position(|e| e.is_dir && e.name == "SubFolderA")
                .expect("SubFolderA present");

            // Selecting subfolder fills name_input with its name.
            st.selected.clear();
            st.selected.insert(sub_idx);
            st.sync_selection_to_name();
            assert_eq!(st.name_input.text, "SubFolderA");
            assert!(st.from_selection);

            // Deselecting (e.g. clicking FileListBg) clears the stale subfolder name!
            st.selected.clear();
            st.sync_selection_to_name();
            assert_eq!(st.name_input.text, "", "deselect must clear stale subfolder in {mode:?}");
            assert!(!st.from_selection);
        }

        // Narrow Open window proportionally shrinks filter combo without overflowing right edge,
        // and active AddressEdit emits a clickable HitId::AddrEmpty box.
        let mut req = DialogRequest::new(DialogMode::Open);
        req.current_folder = Some(dir.clone());
        req.filters = vec![FileFilter::new("All files", vec![(0, "*".into())])];
        let mut st = ChooserState::new(req, DialogSettings::open(), false, (0, 120, 215));
        st.focus = FocusTarget::AddressEdit;
        let mut surf = ShmSurface::new_offscreen(380, 320);
        let mut text = TextEngine::new(None).expect("UI font");
        let mut icons = AssetIcons::new();
        let out = render_dialog(&mut surf, &mut text, &mut icons, &st, 1.0);
        assert!(
            out.filter_rect.x + out.filter_rect.w <= 380,
            "narrow filter combo must stay within window width: {:?}",
            out.filter_rect
        );
        assert!(
            out.hits.iter().any(|hb| hb.id == HitId::AddrEmpty),
            "active AddressEdit must emit clickable HitId::AddrEmpty"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_text_input_mouse_drag_shift_click_double_word_and_triple_all() {
        let mut eng = TextEngine::new(None).expect("UI font");
        let mut inp = TextInput::new("звіт_2026 report.txt");
        let scale = 2.0f32;
        let t0 = Instant::now();

        // Measure pixel x around char 12 ("rep|ort.txt")
        let x10 = eng.measure_width(&inp.text[..inp.byte_idx(10)], UI_LPX, scale, FontRole::UiRegular);
        let x16 = eng.measure_width(&inp.text[..inp.byte_idx(16)], UI_LPX, scale, FontRole::UiRegular);
        let x12 = eng.measure_width(&inp.text[..inp.byte_idx(12)], UI_LPX, scale, FontRole::UiRegular);

        // Click at char 10 and drag to char 16 -> selects "report"
        inp.mouse_press_x(x10, &mut eng, scale, false, t0);
        assert_eq!(inp.cursor, 10);
        assert!(inp.dragging);
        assert!(inp.mouse_drag_x(x16, &mut eng, scale));
        assert_eq!(inp.selected_text().as_deref(), Some("report"));
        inp.mouse_release();
        assert!(!inp.dragging);
        assert_eq!(inp.selected_text().as_deref(), Some("report"));

        // Shift+click at char 12 shrinks selection to 10..12 ("re")
        inp.mouse_press_x(x12, &mut eng, scale, true, t0 + Duration::from_millis(600));
        assert_eq!(inp.selected_text().as_deref(), Some("re"));
        inp.mouse_release();

        // Double-click on Ukrainian word "звіт_2026" selects chars 0..9
        let t1 = t0 + Duration::from_millis(1200);
        let x2 = eng.measure_width(&inp.text[..inp.byte_idx(2)], UI_LPX, scale, FontRole::UiRegular);
        inp.mouse_press_x(x2, &mut eng, scale, false, t1);
        inp.mouse_press_x(x2, &mut eng, scale, false, t1 + Duration::from_millis(100));
        assert_eq!(inp.selected_text().as_deref(), Some("звіт_2026"));

        // Triple-click selects all
        inp.mouse_press_x(x2, &mut eng, scale, false, t1 + Duration::from_millis(200));
        assert_eq!(inp.selected_text().as_deref(), Some("звіт_2026 report.txt"));
    }

    #[test]
    fn test_scale_change_rerenders_cleanly_and_preserves_directory_state() {
        use nfua_common_rs::monitor_scale::WindowScaleValue;
        let dir = std::env::temp_dir().join(format!("nfua-fd-scale-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("alpha.txt"), b"a").unwrap();

        let mut req = DialogRequest::new(DialogMode::Open);
        req.current_folder = Some(dir.clone());
        let mut st = ChooserState::new(req, DialogSettings::open(), false, (0, 120, 215));
        st.name_input.set_text("alpha.txt");
        let mut text = TextEngine::new(None).expect("UI font");
        let mut icons = AssetIcons::new();
        let mut ws = WindowScale::detached(7, 2.0);

        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws.apply(WindowScaleValue { pct, gen: 1, monitor: 1 }).expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            let w = (860.0 * ch.new).round() as u32;
            let h = (560.0 * ch.new).round() as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            let out = render_dialog(&mut surf, &mut text, &mut icons, &st, ch.new);
            assert!(out.list_rect.w > 0 && out.list_rect.h > 0);
            assert_eq!(st.loc.current_dir(), Some(dir.as_path()));
            assert_eq!(st.name_input.text, "alpha.txt");
        }
        let src = include_str!("ui.rs");
        let code = src.split("\n#[cfg(test)]\nmod tests").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, root, win, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
        let _ = fs::remove_dir_all(&dir);
    }
}
