//! 1:1 Pixel-Perfect & Behavior-Perfect Esports NFUA Games Hub X11 GUI.
//!
//! Uses `nfua_common_rs::{window_geom, xcursor, wheel, clipboard, dialogs, context_menu,
//! shm_surface, text, icon_loader, ipc, cli, theme}` with MIT-SHM atomic zero-flicker
//! presentation, async cover decoding, live IPC socket, and full keyboard/mouse interaction.

use std::collections::{HashMap, HashSet};
use std::env;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::{cli, i18n};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME,
    XK_LEFT, XK_RETURN, XK_RIGHT, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xkb;
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::covers::{CoverLoader, CoverMode};
use crate::enforce::{self, LaunchStatus};
use crate::library::{self, Game, LaunchPlan, LibraryScan, LinksSnapshot};
use crate::pe;
use crate::recipes;
use crate::setup;
use crate::store::{
    self, GameProfile, PickCandidate, PickEntry, Settings, APP, CPU_MODES, DISPLAY_NAME, FPS_AUTO,
    FPS_MAX, HUD_MODES, SHORT, SORTS, TILE_VIEWS, VERSION, VIEWS,
};
use crate::webapi;
use crate::theme_esports::{
    blit_chamfer_image, blit_image_clipped, blend_chamfer_radial_glow, blend_chamfer_rect,
    blend_chamfer_shade_v, draw_caret_tri, draw_chamfer_top_highlight, draw_checkbox, draw_chip,
    draw_esports_card, draw_filled_circle_aa, draw_gold_corner_tick, draw_spaced_text,
    draw_tile_glow, draw_ui_icon, extract_ambient_color, fill_carbon_weave, fill_chamfer_grad_v,
    fill_chamfer_left_stripe, fill_chamfer_rect, initials, lerp_rgb, measure_spaced_text,
    stroke_chamfer_rect, wrap_lines, ChamferCorners, ClipRect, EsportsPalette, UiIcon,
};

/// Cached check (1 s TTL) for whether `nfua-sched` is actively loaded via `sched_ext`.
fn is_nfua_sched_active() -> bool {
    static CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    if let Ok(guard) = CACHE.lock() {
        if let Some((at, val)) = *guard {
            if at.elapsed() < Duration::from_secs(1) {
                return val;
            }
        }
    }
    let active = std::fs::read_to_string("/sys/kernel/sched_ext/state")
        .map(|s| s.trim() == "enabled")
        .unwrap_or(false)
        && std::fs::read_to_string("/sys/kernel/sched_ext/root/ops")
            .map(|s| s.trim() == "nfua_sched")
            .unwrap_or(false);
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some((Instant::now(), active));
    }
    active
}

/// Display label for Row 2 `CPUs for the game` (combo box and dropdown menu).
/// When `nfua-sched` is active and the mode is `"default"` (with auto/unset global mode) or
/// `"auto"`, display `"Auto (NFUA Scheduler)"` instead of `"Leave as it is (auto)"`.
fn cpu_mode_display_label(
    mode: &str,
    linked_cpu_mode: Option<&str>,
    nfua_sched_active: bool,
) -> String {
    if mode == "default" {
        if nfua_sched_active && matches!(linked_cpu_mode, None | Some("auto")) {
            return i18n::tr("Auto (NFUA Scheduler)").to_string();
        }
        return match linked_cpu_mode {
            Some(c) => format!("{} ({c})", i18n::tr("Leave as it is")),
            None => i18n::tr("Leave as it is").into(),
        };
    }
    if mode == "auto" && nfua_sched_active {
        return i18n::tr("Auto (NFUA Scheduler)").to_string();
    }
    CPU_MODES
        .iter()
        .find(|(k, _)| *k == mode)
        .map(|(_, t)| i18n::tr(t).to_string())
        .unwrap_or_else(|| mode.to_string())
}

const DEFAULT_W: i32 = 1480;
const DEFAULT_H: i32 = 920;
const MIN_W: i32 = 900;
const MIN_H: i32 = 560;
const NAV_W: i32 = 236;
const PANEL_W: i32 = 500;
const SCROLLBAR_W: i32 = 14;

const XK_BACKSPACE: u32 = 0xff08;
const XK_DELETE: u32 = 0xffff;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const XK_MENU: u32 = 0xff67;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_KP_ENTER: u32 = 0xff8d;

static STOP: AtomicBool = AtomicBool::new(false);

/// Sorts one `poll_for_event()` result: `(event, lost)`. An `Err` means the X server is
/// gone (logout, crash): its socket stays readable forever, so a loop that treated the
/// error as "no events" would spin at 100% CPU in state R instead of exiting.
fn sort_x_poll<E>(r: Result<Option<Event>, E>) -> (Option<Event>, bool) {
    match r {
        Ok(ev) => (ev, false),
        Err(_) => (None, true),
    }
}

/// Next queued X event; on a dead X connection raises `STOP`, which every window and
/// dialog loop checks, so the app exits cleanly instead of spinning.
fn next_x_event(conn: &RustConnection) -> Option<Event> {
    let (ev, lost) = sort_x_poll(conn.poll_for_event());
    if lost && !STOP.swap(true, Ordering::SeqCst) {
        eprintln!("nfua-games: X connection lost, exiting");
    }
    ev
}

/// Write end of the signal self-pipe (`-1` until `run_window` creates it).
static SIG_WAKE_WR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    // Async-signal-safe wakeup: the signal may land on a worker thread, so the main
    // thread's blocking `poll(2)` is woken through the pipe, not by EINTR.
    let fd = SIG_WAKE_WR.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = 1u8;
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

/// Read end of the signal self-pipe (`-1` until `run_window` creates it).
static SIG_WAKE_RD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Modal dialog wait: returns a queued event at once, otherwise blocks in `poll(2)` on the
/// X11 fd (+ the signal pipe) with no timeout, so an idle dialog causes zero wakeups.
fn wait_x_or_signal(conn: &RustConnection, xfd: i32) -> Option<Event> {
    if let Some(ev) = next_x_event(conn) {
        return Some(ev);
    }
    let mut pfds = [
        libc::pollfd { fd: xfd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: SIG_WAKE_RD.load(Ordering::SeqCst), events: libc::POLLIN, revents: 0 },
    ];
    // A negative fd is ignored by poll(2) (no signal pipe in --shot / tests).
    unsafe {
        libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1);
    }
    None
}

/// Non-blocking, close-on-exec self-pipe `(read, write)` for signal wakeups.
fn sig_wake_pipe() -> Option<(i32, i32)> {
    let mut fds = [-1i32; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    (rc == 0).then_some((fds[0], fds[1]))
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub initial_game: Option<String>,
    pub standalone: bool,
    pub shot: Option<PathBuf>,
    pub show_picks: bool,
    pub pending_demo: bool,
    pub force_layout: Option<String>,
    pub force_theme: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusField {
    Grid,
    Search,
    Env,
}

#[derive(Debug, Clone)]
enum HitAction {
    SearchBox,
    SearchClear,
    ShowSeg(String),
    SortCombo(i32, i32),
    TilesCombo(i32, i32),
    WhatToPlay,
    AddGame(i32, i32),
    OpenSettings,
    Refresh,
    NavItem(String),
    SteamSetupBtn,
    SteamUndoBtn,
    ConnectSteamBtn,
    SetupCardYes,
    SetupCardNo,
    PickCover(String),
    PickPlay(String),
    PickSnooze(String),
    PickToggleNotInstalled,
    PickShuffle,
    PickClose,
    GridTile(String),
    ListHeader(String),
    ListRow(String),
    GridScrollbar(VScrollbar),
    PanelScrollbar(VScrollbar),
    PlayBtn,
    FavToggle,
    PendingApplyBtn,
    GmSeg(String),
    CpuCombo(i32, i32),
    FpsUp,
    FpsDown,
    FpsField,
    HudCombo(i32, i32),
    PresetCombo(i32, i32),
    RestoreToggle,
    SteamOptToggle,
    AdvToggle,
    CopyWrapBtn,
    EnvField,
    ToolBtn(String),
    Wow64Toggle,
    ChooseCoverBtn,
    HideToggle,
    UninstallBtn,
    /// `[ Easy ] [ Advanced ]` pill in the PERFORMANCE header.
    UiModeSeg(String),
    /// One of the Easy profile cards (competitive / smooth / standard).
    EasyProfile(String),
    /// The Easy "FPS Overlay" row (off / minimal / detailed).
    EasyHud(String),
    /// Advanced V-Sync row (default / on / off).
    VsyncSeg(String),
}

impl HitAction {
    /// Buttons, pills and cards fire on MouseUp inside the same target (drag off = cancel);
    /// fields, combos, tiles and scrollbars still act on press.
    fn on_release(&self) -> bool {
        matches!(
            self,
            HitAction::SearchClear
                | HitAction::ShowSeg(_)
                | HitAction::WhatToPlay
                | HitAction::OpenSettings
                | HitAction::Refresh
                | HitAction::SteamSetupBtn
                | HitAction::SteamUndoBtn
                | HitAction::ConnectSteamBtn
                | HitAction::SetupCardYes
                | HitAction::SetupCardNo
                | HitAction::PickPlay(_)
                | HitAction::PickSnooze(_)
                | HitAction::PickToggleNotInstalled
                | HitAction::PickShuffle
                | HitAction::PickClose
                | HitAction::PlayBtn
                | HitAction::FavToggle
                | HitAction::PendingApplyBtn
                | HitAction::GmSeg(_)
                | HitAction::FpsUp
                | HitAction::FpsDown
                | HitAction::FpsField
                | HitAction::RestoreToggle
                | HitAction::SteamOptToggle
                | HitAction::AdvToggle
                | HitAction::CopyWrapBtn
                | HitAction::ToolBtn(_)
                | HitAction::Wow64Toggle
                | HitAction::ChooseCoverBtn
                | HitAction::HideToggle
                | HitAction::UninstallBtn
                | HitAction::UiModeSeg(_)
                | HitAction::EasyProfile(_)
                | HitAction::EasyHud(_)
                | HitAction::VsyncSeg(_)
        )
    }
}

#[derive(Debug, Clone)]
struct HitRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    cursor: CursorKind,
    action: HitAction,
}

impl HitRect {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HoverTarget {
    None,
    EasyProfile(String),
    UninstallBtn,
    HideToggle,
    ChooseCoverBtn,
    ToolBtn(String),
    Refresh,
    AddGame,
    WhatToPlay,
    OpenSettings,
    ConnectSteamBtn,
    SteamUndoBtn,
    SteamSetupBtn,
    FavToggle,
    PendingApplyBtn,
    SearchClear,
}

fn hover_target_for_action(action: &HitAction) -> HoverTarget {
    match action {
        HitAction::EasyProfile(id) => HoverTarget::EasyProfile(id.clone()),
        HitAction::UninstallBtn => HoverTarget::UninstallBtn,
        HitAction::HideToggle => HoverTarget::HideToggle,
        HitAction::ChooseCoverBtn => HoverTarget::ChooseCoverBtn,
        HitAction::ToolBtn(t) => HoverTarget::ToolBtn(t.clone()),
        HitAction::Refresh => HoverTarget::Refresh,
        HitAction::AddGame(_, _) => HoverTarget::AddGame,
        HitAction::WhatToPlay => HoverTarget::WhatToPlay,
        HitAction::OpenSettings => HoverTarget::OpenSettings,
        HitAction::ConnectSteamBtn => HoverTarget::ConnectSteamBtn,
        HitAction::SteamUndoBtn => HoverTarget::SteamUndoBtn,
        HitAction::SteamSetupBtn => HoverTarget::SteamSetupBtn,
        HitAction::FavToggle => HoverTarget::FavToggle,
        HitAction::PendingApplyBtn => HoverTarget::PendingApplyBtn,
        HitAction::SearchClear => HoverTarget::SearchClear,
        _ => HoverTarget::None,
    }
}

struct ToastState {
    text: String,
    warn: bool,
    until: Instant,
}

#[derive(Debug, Clone, Default)]
struct LineEditState {
    cursor: usize,
    anchor: Option<usize>,
    dragging: bool,
    last_click: Option<(Instant, i32, u8)>,
}

impl LineEditState {
    fn at_end(text: &str) -> Self {
        Self {
            cursor: text.chars().count(),
            anchor: None,
            dragging: false,
            last_click: None,
        }
    }

    fn reset(&mut self) {
        self.cursor = 0;
        self.anchor = None;
        self.dragging = false;
        self.last_click = None;
    }

    fn sync_end(&mut self, text: &str) {
        self.cursor = text.chars().count();
        self.anchor = None;
        self.dragging = false;
    }

    fn byte_idx(s: &str, char_idx: usize) -> usize {
        s.char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(s.len())
    }

    fn sel_range(&self, text: &str) -> Option<(usize, usize)> {
        let len = text.chars().count();
        let a = self.anchor?.min(len);
        let c = self.cursor.min(len);
        if a == c {
            None
        } else {
            Some((a.min(c), a.max(c)))
        }
    }

    fn selected_text(&self, text: &str) -> Option<String> {
        let (s, e) = self.sel_range(text)?;
        Some(text[Self::byte_idx(text, s)..Self::byte_idx(text, e)].to_string())
    }

    fn select_all(&mut self, text: &str) {
        let len = text.chars().count();
        self.anchor = if len > 0 { Some(0) } else { None };
        self.cursor = len;
    }

    fn delete_selection(&mut self, text: &mut String) -> bool {
        if let Some((s, e)) = self.sel_range(text) {
            let bs = Self::byte_idx(text, s);
            let be = Self::byte_idx(text, e);
            text.replace_range(bs..be, "");
            self.cursor = s;
            self.anchor = None;
            true
        } else {
            self.anchor = None;
            false
        }
    }

    fn insert_str(&mut self, text: &mut String, ins: &str) -> bool {
        let clean: String = ins.chars().filter(|c| !c.is_control()).collect();
        let had_sel = self.delete_selection(text);
        if clean.is_empty() {
            return had_sel;
        }
        let len = text.chars().count();
        let pos = self.cursor.min(len);
        let b = Self::byte_idx(text, pos);
        text.insert_str(b, &clean);
        self.cursor = pos + clean.chars().count();
        self.anchor = None;
        true
    }

    fn insert_hex_capped(&mut self, text: &mut String, ins: &str, cap: usize) -> bool {
        let hex: String = ins.chars().filter(char::is_ascii_hexdigit).collect();
        if hex.is_empty() {
            return false;
        }
        let had_sel = self.delete_selection(text);
        let len = text.chars().count();
        let room = cap.saturating_sub(len);
        let take: String = hex.chars().take(room).collect();
        if take.is_empty() {
            return had_sel;
        }
        let pos = self.cursor.min(len);
        let b = Self::byte_idx(text, pos);
        text.insert_str(b, &take);
        self.cursor = pos + take.chars().count();
        self.anchor = None;
        true
    }

    fn backspace(&mut self, text: &mut String) -> bool {
        if self.delete_selection(text) {
            return true;
        }
        let len = text.chars().count();
        let pos = self.cursor.min(len);
        if pos > 0 {
            let bs = Self::byte_idx(text, pos - 1);
            let be = Self::byte_idx(text, pos);
            text.replace_range(bs..be, "");
            self.cursor = pos - 1;
            self.anchor = None;
            true
        } else {
            false
        }
    }

    fn delete_forward(&mut self, text: &mut String) -> bool {
        if self.delete_selection(text) {
            return true;
        }
        let len = text.chars().count();
        let pos = self.cursor.min(len);
        if pos < len {
            let bs = Self::byte_idx(text, pos);
            let be = Self::byte_idx(text, pos + 1);
            text.replace_range(bs..be, "");
            self.anchor = None;
            true
        } else {
            false
        }
    }

    fn move_cursor(&mut self, text: &str, next: usize, shift: bool) {
        let len = text.chars().count();
        let cur = self.cursor.min(len);
        if shift {
            if self.anchor.is_none() {
                self.anchor = Some(cur);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = next.min(len);
    }

    fn move_left(&mut self, text: &str, shift: bool) {
        if !shift {
            if let Some((s, _)) = self.sel_range(text) {
                self.cursor = s;
                self.anchor = None;
                return;
            }
        }
        let cur = self.cursor.min(text.chars().count());
        self.move_cursor(text, cur.saturating_sub(1), shift);
    }

    fn move_right(&mut self, text: &str, shift: bool) {
        if !shift {
            if let Some((_, e)) = self.sel_range(text) {
                self.cursor = e;
                self.anchor = None;
                return;
            }
        }
        let cur = self.cursor.min(text.chars().count());
        self.move_cursor(text, cur + 1, shift);
    }

    fn move_home(&mut self, text: &str, shift: bool) {
        self.move_cursor(text, 0, shift);
    }

    fn move_end(&mut self, text: &str, shift: bool) {
        let len = text.chars().count();
        self.move_cursor(text, len, shift);
    }

    fn word_bounds_at(text: &str, idx: usize) -> (usize, usize) {
        let chars: Vec<char> = text.chars().collect();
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

    fn scroll_x(
        shown: &str,
        cursor: usize,
        max_w: i32,
        eng: &mut TextEngine,
        scale: f32,
    ) -> i32 {
        let len = shown.chars().count();
        let cur = cursor.min(len);
        let cw = eng.measure_width(
            &shown[..Self::byte_idx(shown, cur)],
            12.0,
            scale,
            FontRole::UiRegular,
        );
        let avail = (max_w - (4.0 * scale).round() as i32).max(8);
        if cw > avail {
            cw - avail
        } else {
            0
        }
    }

    fn char_index_at_x(
        shown: &str,
        rel_x: i32,
        scroll_x: i32,
        eng: &mut TextEngine,
        scale: f32,
    ) -> usize {
        let target_x = rel_x + scroll_x;
        let len = shown.chars().count();
        let mut best = 0usize;
        let mut best_dist = target_x.abs();
        for i in 1..=len {
            let prefix = &shown[..Self::byte_idx(shown, i)];
            let w = eng.measure_width(prefix, 12.0, scale, FontRole::UiRegular);
            let d = (target_x - w).abs();
            if d <= best_dist {
                best_dist = d;
                best = i;
            }
        }
        best
    }

    #[allow(clippy::too_many_arguments)]
    fn mouse_press_x(
        &mut self,
        value: &str,
        shown: &str,
        masked: bool,
        rel_x: i32,
        max_w: i32,
        eng: &mut TextEngine,
        scale: f32,
        shift: bool,
        now: Instant,
    ) {
        let sx = Self::scroll_x(shown, self.cursor, max_w, eng, scale);
        let idx = Self::char_index_at_x(shown, rel_x, sx, eng, scale);
        let len = value.chars().count();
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
            self.move_cursor(value, idx, true);
            self.dragging = true;
            return;
        }
        match count {
            2 if !value.is_empty() => {
                if masked {
                    self.select_all(value);
                } else {
                    let (s, e) = Self::word_bounds_at(value, idx);
                    self.anchor = Some(s);
                    self.cursor = e;
                }
                self.dragging = false;
            }
            3 if !value.is_empty() => {
                self.select_all(value);
                self.dragging = false;
            }
            _ => {
                self.cursor = idx.min(len);
                self.anchor = Some(self.cursor);
                self.dragging = true;
            }
        }
    }

    fn mouse_drag_x(
        &mut self,
        shown: &str,
        rel_x: i32,
        max_w: i32,
        eng: &mut TextEngine,
        scale: f32,
    ) -> bool {
        if !self.dragging {
            return false;
        }
        let sx = Self::scroll_x(shown, self.cursor, max_w, eng, scale);
        let idx = Self::char_index_at_x(shown, rel_x, sx, eng, scale);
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

struct AppState {
    settings: Settings,
    scan: LibraryScan,
    profiles: HashMap<String, GameProfile>,
    steam_records: HashMap<String, store::SteamOptionRecord>,
    pending_steam: HashSet<String>,
    links: LinksSnapshot,
    view: String,
    show_value: String,
    search_text: String,
    search_edit: LineEditState,
    search_rect: (i32, i32, i32, i32),
    selected_id: Option<String>,
    hover_tile: Option<String>,
    hover_nav: Option<String>,
    hover_play: bool,
    hover_target: HoverTarget,
    focus: FocusField,
    dragging_text: Option<FocusField>,
    advanced_open: bool,
    env_edit_text: String,
    env_edit: LineEditState,
    env_rect: (i32, i32, i32, i32),
    env_edit_gid: Option<String>,
    env_select_all: bool,
    picks_open: bool,
    picks: Vec<PickEntry>,
    picks_sub: String,
    grid_scroll: i32,
    grid_max_scroll: i32,
    grid_view_h: i32,
    grid_row_stride: i32,
    grid_row_h: i32,
    grid_top_margin: i32,
    panel_scroll: i32,
    panel_max_scroll: i32,
    list_sort_col: String,
    list_sort_desc: bool,
    toast: Option<ToastState>,
    last_click_gid: Option<String>,
    last_click_time: Instant,
    sync_covers: bool,
    pending_demo: bool,
    force_theme: Option<String>,
    // Scrollbar dragging
    drag_grid_sb: Option<(VScrollbar, i32)>,
    drag_panel_sb: Option<(VScrollbar, i32)>,
    // Regions for wheel routing
    mid_rect: (i32, i32, i32, i32),
    panel_rect: (i32, i32, i32, i32),
    fps_rect: (i32, i32, i32, i32),
    visible_cache: Vec<usize>,
    visible_cols: i32,
    /// The button / card under a held left button (fires on release inside it).
    pressed: Option<HitRect>,
    /// Primary screen refresh rate (for the Hz - 3 cap shown in the panel).
    refresh_hz: Option<u32>,
    /// What the last start of each game applied / failed (`launch-status.json`).
    launch_status: HashMap<String, LaunchStatus>,
    launch_status_mtime: Option<std::time::SystemTime>,
    /// A GE-Proton is installed in Steam's compatibilitytools.d (Overwatch's prebake line).
    ge_installed: bool,
    /// Re-read the launch status every second for a while after a start.
    status_watch_until: Option<Instant>,
}

impl AppState {
    fn new(opts: &RunOptions) -> Self {
        let mut settings = Settings::load();
        if let Some(ref lay) = opts.force_layout {
            settings.layout = lay.clone();
        }
        let mut scan = library::scan(true);
        if opts.pending_demo {
            scan.steam.running = true;
            settings.steam_options_all = true;
            settings.steam_setup_asked = true;
        }
        let profiles = store::load_all_profiles();
        let steam_records = store::load_steam_records();
        let pending_steam = library::pending_steam_appids(&scan.games, &settings, &profiles);
        let view = settings.start_view.clone();
        let show_value = settings.show.clone();
        let list_sort_col = settings.list_sort.clone();
        let list_sort_desc = settings.list_sort_desc;

        let mut st = Self {
            settings,
            scan,
            profiles,
            steam_records,
            pending_steam,
            links: LinksSnapshot::default(),
            view,
            show_value,
            search_text: String::new(),
            search_edit: LineEditState::default(),
            search_rect: (0, 0, 0, 0),
            selected_id: opts.initial_game.clone(),
            hover_tile: None,
            hover_nav: None,
            hover_play: false,
            hover_target: HoverTarget::None,
            focus: FocusField::Grid,
            dragging_text: None,
            advanced_open: false,
            env_edit_text: String::new(),
            env_edit: LineEditState::default(),
            env_rect: (0, 0, 0, 0),
            env_edit_gid: None,
            env_select_all: false,
            picks_open: false,
            picks: Vec::new(),
            picks_sub: String::new(),
            grid_scroll: 0,
            grid_max_scroll: 0,
            grid_view_h: 0,
            grid_row_stride: 0,
            grid_row_h: 0,
            grid_top_margin: 0,
            panel_scroll: 0,
            panel_max_scroll: 0,
            list_sort_col,
            list_sort_desc,
            toast: None,
            last_click_gid: None,
            last_click_time: Instant::now() - Duration::from_secs(10),
            sync_covers: opts.shot.is_some(),
            pending_demo: opts.pending_demo,
            force_theme: opts.force_theme.clone(),
            drag_grid_sb: None,
            drag_panel_sb: None,
            mid_rect: (0, 0, 0, 0),
            panel_rect: (0, 0, 0, 0),
            fps_rect: (0, 0, 0, 0),
            visible_cache: Vec::new(),
            visible_cols: 3,
            pressed: None,
            refresh_hz: env::var("NFUA_GAMES_REFRESH").ok().and_then(|_| enforce::refresh_hz()),
            launch_status: HashMap::new(),
            launch_status_mtime: None,
            ge_installed: ge_proton_installed(),
            status_watch_until: None,
        };
        st.reload_launch_status();
        st.rebuild_visible();
        // First-fill empty filter fallback (matches Python window.py lines 512-519)
        if st.visible_cache.is_empty() && !st.scan.games.is_empty() && (st.show_value != "all" || st.view != "all") {
            st.show_value = "all".into();
            st.view = "all".into();
            st.rebuild_visible();
        }
        if let Some(ref want) = opts.initial_game {
            if let Some(g) = st.scan.find(want).cloned() {
                st.select_game(&g.id);
            }
        }
        if st.selected_id.is_none() {
            if let Some(&first_idx) = st.visible_cache.first() {
                st.selected_id = Some(st.scan.games[first_idx].id.clone());
            }
        }
        st.sync_env_field();
        if opts.show_picks {
            st.run_what_to_play(false, &[]);
        }
        st
    }

    /// Re-reads `launch-status.json` when it changed. Returns true when it did.
    fn reload_launch_status(&mut self) -> bool {
        let mtime = std::fs::metadata(enforce::status_path()).and_then(|m| m.modified()).ok();
        if mtime == self.launch_status_mtime {
            return false;
        }
        self.launch_status_mtime = mtime;
        self.launch_status = enforce::load_statuses();
        true
    }

    fn is_easy(&self) -> bool {
        self.settings.ui_mode != "advanced"
    }

    /// Applies an Easy profile to a game. A Steam game also gets the Game Library's launch
    /// option switched on, so the profile reaches it (APPLY & PLAY writes it).
    fn set_easy_profile(&mut self, gid: &str, id: &str) {
        let Some(g) = self.scan.games.iter().find(|g| g.id == gid).cloned() else {
            return;
        };
        let all = self.settings.steam_options_all;
        let title_raw = enforce::EASY_PROFILES
            .iter()
            .find(|(k, _, _)| *k == id)
            .map(|(_, t, _)| *t)
            .unwrap_or(id);
        let title = i18n::tr_dyn(title_raw);
        let mut changed = false;
        self.update_profile(gid, |p| {
            changed = enforce::apply_easy_profile(p, id);
            if changed && g.source == "steam" && p.steam_option == "default" && !all && !library::has_wrapper(&g) {
                p.steam_option = "on".into();
            }
        });
        if changed && library::automation_gate().is_none() {
            self.say_toast(format!("{title} — {}", g.name), 2500, false);
        }
    }

    fn effective_dark(&self) -> bool {
        if let Some(ref ft) = self.force_theme {
            return ft != "light";
        }
        match self.settings.theme.as_str() {
            "light" => false,
            "dark" => true,
            _ => theme::current_theme().apps_mode != ThemeMode::Light,
        }
    }

    fn palette(&self) -> EsportsPalette {
        let th = theme::current_theme();
        let dark = self.effective_dark();
        let bg = if dark { (0x0a, 0x0e, 0x15) } else { (0xe9, 0xed, 0xf3) };
        let raw_accent = theme::hex_to_rgb(&th.accent).unwrap_or((0x00, 0x78, 0xd7));
        let accent = theme::ensure_visible_on_bg(raw_accent, bg, 3.5);
        EsportsPalette::for_mode(dark, accent)
    }

    fn say_toast(&mut self, text: impl Into<String>, ms: u64, warn: bool) {
        self.toast = Some(ToastState {
            text: text.into(),
            warn,
            until: Instant::now() + Duration::from_millis(ms),
        });
    }

    fn selected_game(&self) -> Option<&Game> {
        let id = self.selected_id.as_deref()?;
        self.scan.games.iter().find(|g| g.id == id)
    }

    fn profile_of(&self, gid: &str) -> GameProfile {
        self.profiles.get(gid).cloned().unwrap_or_default()
    }

    fn is_pressed(&self, pred: impl Fn(&HitAction) -> bool) -> bool {
        self.pressed.as_ref().is_some_and(|h| pred(&h.action))
    }

    fn sync_env_field(&mut self) {
        let gid = self.selected_id.clone();
        if gid != self.env_edit_gid {
            self.env_edit_text = gid
                .as_deref()
                .map(|id| self.profile_of(id).env)
                .unwrap_or_default();
            self.env_edit.sync_end(&self.env_edit_text);
            self.env_edit_gid = gid;
            self.env_select_all = false;
        }
    }

    /// Cleanly close a running Steam client (`steam -shutdown` + wait) before writing
    /// `localconfig.vdf` so Steam does not overwrite our launch options on exit.
    fn close_steam_and_apply_options(&mut self) -> Result<usize, String> {
        if library::steam_running() {
            crate::shutdown_steam_and_wait()?;
        }
        library::apply_steam_options_to_disk(&self.scan, &self.settings, &self.profiles, false)
    }

    fn reload_library(&mut self) {
        let mut sc = library::scan(true);
        if self.pending_demo {
            sc.steam.running = true;
        }
        self.scan = sc;
        self.ge_installed = ge_proton_installed();
        self.profiles = store::load_all_profiles();
        self.steam_records = store::load_steam_records();
        self.pending_steam =
            library::pending_steam_appids(&self.scan.games, &self.settings, &self.profiles);
        self.rebuild_visible();
        self.sync_env_field();
    }

    fn rebuild_visible(&mut self) {
        let mut indices: Vec<usize> = self
            .scan
            .games
            .iter()
            .enumerate()
            .filter(|(_, g)| library::matches_filter(g, &self.view, &self.search_text, &self.show_value))
            .map(|(i, _)| i)
            .collect();

        if self.settings.layout == "list" && self.list_sort_col != "none" {
            let col = self.list_sort_col.as_str();
            let desc = self.list_sort_desc;
            indices.sort_by(|&a, &b| {
                let ga = &self.scan.games[a];
                let gb = &self.scan.games[b];
                let ord = match col {
                    "name" => ga.sort_name.cmp(&gb.sort_name),
                    "source" => i18n::tr_dyn(ga.source_list_label()).cmp(&i18n::tr_dyn(gb.source_list_label())),
                    "state" => i18n::tr_dyn(ga.state_list_label()).cmp(&i18n::tr_dyn(gb.state_list_label())),
                    "size" => ga.size.cmp(&gb.size),
                    "last" => ga.last_played.cmp(&gb.last_played),
                    "time" => ga.playtime.cmp(&gb.playtime),
                    _ => ga.sort_name.cmp(&gb.sort_name),
                };
                if desc { ord.reverse() } else { ord }
            });
        } else {
            let sort = if self.view == "recent" {
                "recent"
            } else {
                self.settings.sort.as_str()
            };
            indices.sort_by(|&a, &b| {
                let ga = &self.scan.games[a];
                let gb = &self.scan.games[b];
                let inst_ord = gb.is_installed().cmp(&ga.is_installed());
                if inst_ord != std::cmp::Ordering::Equal {
                    return inst_ord;
                }
                match sort {
                    "name" => ga.sort_name.cmp(&gb.sort_name),
                    "playtime" => gb.playtime.cmp(&ga.playtime).then_with(|| ga.sort_name.cmp(&gb.sort_name)),
                    _ => gb.last_played.cmp(&ga.last_played).then_with(|| ga.sort_name.cmp(&gb.sort_name)),
                }
            });
        }

        self.visible_cache = indices;
        let cur_ok = self
            .selected_id
            .as_deref()
            .is_some_and(|id| self.visible_cache.iter().any(|&i| self.scan.games[i].id == id));
        if !cur_ok {
            self.selected_id = self.visible_cache.first().map(|&i| self.scan.games[i].id.clone());
            self.panel_scroll = 0;
        }
        self.sync_env_field();
    }

    fn select_game(&mut self, gid: &str) {
        if let Some(g) = self.scan.games.iter().find(|g| g.id == gid).cloned() {
            if !library::matches_filter(&g, &self.view, &self.search_text, &self.show_value) {
                if !library::matches_filter(
                    &g,
                    if g.hidden { "hidden" } else { "all" },
                    "",
                    &self.show_value,
                ) {
                    self.show_value = "all".into();
                }
                self.search_text.clear();
                self.view = if g.hidden { "hidden" } else { "all" }.into();
                self.rebuild_visible();
            }
            if self.selected_id.as_deref() != Some(gid) {
                self.selected_id = Some(gid.to_string());
                self.panel_scroll = 0;
                self.sync_env_field();
            }
        }
    }

    fn run_what_to_play(&mut self, again: bool, keep: &[String]) {
        let pick_all = self.settings.pick_not_installed;
        let show = if pick_all && self.show_value == "installed" {
            "all"
        } else {
            self.show_value.as_str()
        };
        let pool_games: Vec<&Game> = self
            .scan
            .games
            .iter()
            .filter(|g| library::matches_filter(g, &self.view, &self.search_text, show))
            .collect();
        let cands: Vec<PickCandidate<'_>> = pool_games
            .iter()
            .map(|g| PickCandidate {
                id: &g.id,
                name: &g.name,
                playtime: g.playtime,
                last_played: g.last_played,
                installed: g.is_installed(),
                available: g.available,
                hidden: g.hidden,
                running: g.running,
            })
            .collect();
        let exclude: Vec<String> = if again || !keep.is_empty() {
            self.picks.iter().map(|p| p.id.clone()).collect()
        } else {
            Vec::new()
        };
        let cap = 3usize;
        let got = if !keep.is_empty() {
            let mut kept: Vec<PickEntry> = self
                .picks
                .iter()
                .filter(|p| keep.iter().any(|k| k == &p.id))
                .cloned()
                .collect();
            let fresh = store::pick_games(&cands, cap, pick_all, &exclude, None, None);
            for f in fresh {
                if kept.len() >= cap {
                    break;
                }
                if !kept.iter().any(|k| k.id == f.id) {
                    kept.push(f);
                }
            }
            kept
        } else {
            store::pick_games(&cands, cap, pick_all, &exclude, None, None)
        };
        let n_pool = pool_games
            .iter()
            .filter(|g| pick_all || g.is_installed())
            .count();
        self.picks_sub = format!("{n_pool} {}", i18n::tr("Games"));
        self.picks = got;
        self.picks_open = true;
    }

    fn update_profile<F>(&mut self, gid: &str, f: F)
    where
        F: FnOnce(&mut GameProfile),
    {
        if let Some(why) = library::automation_gate() {
            self.say_toast(i18n::tr_dyn(&why).into_owned(), 6000, true);
            return;
        }
        let mut prof = self.profile_of(gid);
        f(&mut prof);
        if let Err(e) = store::save_profile(gid, &prof) {
            self.say_toast(i18n::tr_dyn(&e).into_owned(), 5000, true);
            return;
        }
        self.profiles.insert(gid.to_string(), prof.clone());
        if let Some(g) = self.scan.games.iter_mut().find(|g| g.id == gid) {
            g.favourite = prof.favourite;
            g.hidden = prof.hidden;
        }
        self.pending_steam =
            library::pending_steam_appids(&self.scan.games, &self.settings, &self.profiles);
        self.rebuild_visible();
    }

    fn trigger_play(
        &mut self,
        gid: &str,
        x11: (&RustConnection, usize, u32),
        text: &mut TextEngine,
        scale: f32,
        repaint: &mut dyn FnMut(),
    ) {
        let (conn, screen_num, win) = x11;
        let Some(g) = self.scan.games.iter().find(|g| g.id == gid).cloned() else {
            return;
        };
        if g.running {
            self.say_toast(format!("{}: {}", g.name, i18n::tr("Playing now")), 4000, false);
            return;
        }
        if g.installing {
            self.say_toast(format!("{}: {}", g.name, i18n::tr("Installing")), 4000, false);
            return;
        }
        if !g.installed && g.source == "steam" {
            self.trigger_steam_action(gid, "install");
            return;
        }
        if let Some(why) = library::automation_gate() {
            self.say_toast(i18n::tr_dyn(&why).into_owned(), 6000, true);
            return;
        }
        if self.settings.confirm_play {
            let light = !self.effective_dark();
            let title = format!("{} — {}", i18n::tr("Start"), g.name);
            let heading = format!("{} {}?", i18n::tr("Start"), g.name);
            let body_txt = i18n::tr("You asked to be asked before a game starts (Settings: Ask before starting a game).");
            let ok_lbl = i18n::tr("Start");
            let cancel_lbl = i18n::tr("Cancel");
            let ok = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win,
                text,
                scale,
                light,
                &ConfirmOpts {
                    title: &title,
                    heading: &heading,
                    body: body_txt,
                    confirm_label: ok_lbl,
                    cancel_label: cancel_lbl,
                    danger: false,
                },
                repaint,
            );
            if !ok {
                self.say_toast(format!("{} — {}", g.name, i18n::tr("Cancel")), 3000, false);
                return;
            }
        }
        // R23: 1-Click Apply & Play when a Steam game has pending launch options!
        let is_pending = g.source == "steam" && !g.appid.is_empty() && self.pending_steam.contains(&g.appid);
        if is_pending {
            let res = self.close_steam_and_apply_options();
            match res {
                Ok(n) => {
                    self.pending_steam.remove(&g.appid);
                    self.reload_library();
                    self.say_toast(
                        format!("{n} — {} ({})", i18n::tr("Apply & Play"), g.name),
                        5000,
                        false,
                    );
                }
                Err(e) => {
                    self.say_toast(i18n::tr_dyn(&e).into_owned(), 6000, true);
                    return;
                }
            }
        } else {
            self.say_toast(format!("{}: {}", i18n::tr("Start"), g.name), 4000, false);
        }

        // Never launch real games in test/dry-run mode
        if env::var("NFUA_GAMES_DRYRUN").is_ok_and(|v| !v.is_empty())
            || env::var("NFUA_GAMES_FENCE").is_ok_and(|v| !v.is_empty())
        {
            return;
        }
        // Steam's own games get the settings through Steam's launch option; say plainly when
        // that is switched off, instead of starting with the settings silently ignored.
        if g.source == "steam" && !library::has_wrapper(&g) && !self.pending_steam.contains(&g.appid) {
            let prof = self.profile_of(&g.id);
            let pl = enforce::plan_launch(
                &prof,
                &enforce::EnforceCtx {
                    refresh_hz: self.refresh_hz,
                    has_gamemode: true,
                    has_presets: true,
                    ..Default::default()
                },
            );
            if !pl.items.is_empty() {
                let items_joined: Vec<String> = pl.items.iter().map(|it| tr_plan_item(it)).collect();
                self.say_toast(
                    format!(
                        "{}: {} ({})",
                        g.name,
                        i18n::tr("Steam starts this game: switch on “Use Game Library settings for this game” so the overlay (Alt+R), Game Mode and its settings reach it."),
                        items_joined.join(", ")
                    ),
                    9000,
                    true,
                );
            }
        }
        // Overwatch on Steam: started through `--play`, which writes the per-game GE-Proton
        // mapping first (closing Steam for a moment when it runs without it: Steam rewrites
        // config.vdf on exit) and pre-bakes DirectX 12. Opening steam://rungameid directly
        // without that mapping makes Steam hang on "Invalid platform".
        let argv = if g.source == "steam" && !g.appid.is_empty() && recipes::is_overwatch_game(&g) {
            let t = recipes::target_for_game(&g, library::find_steam_root(), false);
            if recipes::plan_play_step(&t, library::steam_running()) == recipes::PlayStep::ShutdownWriteLaunch {
                self.say_toast(
                    i18n::tr(
                        "Starting {name}: Steam closes for a moment (up to {secs} s) to set GE-Proton for this game, then starts it.",
                    )
                    .replace("{name}", &g.name)
                    .replace("{secs}", &recipes::SHUTDOWN_WAIT.as_secs().to_string()),
                    9000,
                    false,
                );
            }
            let mut a = nfua_common_rs::paths::self_exec_argv(APP);
            a.extend(["--play".to_string(), g.id.clone()]);
            a
        } else {
            setup::play_argv(&g, &nfua_common_rs::paths::self_exec_argv(APP))
        };
        self.status_watch_until = Some(Instant::now() + Duration::from_secs(30));
        if let Some(prog) = argv.first() {
            let mut cmd = Command::new(prog);
            cmd.args(&argv[1..])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            // Reaped by a waiter thread: an exited game never lingers as a zombie.
            if let Err(e) = nfua_common_rs::paths::spawn_reaped(&mut cmd) {
                self.say_toast(
                    i18n::tr("Could not start {name}: {error}")
                        .replace("{name}", &g.name)
                        .replace("{error}", &e.to_string()),
                    6000,
                    true,
                );
            }
        }
    }

    fn trigger_steam_action(&mut self, gid: &str, which: &str) {
        let Some(g) = self.scan.games.iter().find(|g| g.id == gid).cloned() else {
            return;
        };
        if let Some(why) = library::automation_gate() {
            self.say_toast(why, 6000, true);
            return;
        }
        if g.source == "steam" && !g.appid.is_empty() {
            let act_lbl = if which == "install" {
                i18n::tr("Install")
            } else {
                i18n::tr("Uninstall")
            };
            self.say_toast(
                format!("Steam ({act_lbl}) — {}", g.name),
                4000,
                false,
            );
            if env::var("NFUA_GAMES_DRYRUN").is_err() && env::var("NFUA_GAMES_FENCE").is_err() {
                let uri = format!("steam://{which}/{}", g.appid);
                let mut cmd = Command::new("steam");
                cmd.arg(uri)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
            }
        } else {
            self.say_toast(format!("{}: {}", i18n::tr("Uninstall"), g.name), 4000, false);
        }
    }

    fn trigger_tool(&mut self, gid: &str, tool: &str) {
        let Some(g) = self.scan.games.iter().find(|g| g.id == gid).cloned() else {
            return;
        };
        if let Some(why) = library::automation_gate() {
            self.say_toast(i18n::tr_dyn(&why).into_owned(), 6000, true);
            return;
        }
        let target = match tool {
            "folder" => g.folder.clone(),
            "prefix" => g.prefix.clone(),
            "logs" => store::state_dir().join("logs").to_string_lossy().into_owned(),
            _ => g.prefix.clone(),
        };
        let tool_lbl = match tool {
            "folder" => i18n::tr("Game folder"),
            "prefix" => i18n::tr("Open prefix"),
            "logs" => i18n::tr("Logs"),
            _ => i18n::tr("Wine settings"),
        };
        let valid_dir = match setup::validate_open_dir(&target) {
            Ok(p) => p,
            Err(_) => {
                self.say_toast(
                    format!("{tool_lbl} — {} ({})", g.name, i18n::tr("Not available")),
                    3500,
                    true,
                );
                return;
            }
        };
        self.say_toast(format!("{tool_lbl}: {}", valid_dir.display()), 3500, false);
        if env::var("NFUA_GAMES_DRYRUN").is_err() && env::var("NFUA_GAMES_FENCE").is_err() {
            let mut cmd = Command::new("xdg-open");
            cmd.arg(&valid_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
        }
    }

    fn apply_all_steam_setup(&mut self) {
        if let Some(why) = library::automation_gate() {
            self.say_toast(i18n::tr_dyn(&why).into_owned(), 6000, true);
            return;
        }
        let _ = self.settings.save_key("steam_options_all", json!(true));
        let _ = self.settings.save_key("steam_setup_asked", json!(true));
        match library::apply_steam_options_to_disk(&self.scan, &self.settings, &self.profiles, false) {
            Ok(n) => {
                self.reload_library();
                if n > 0 {
                    self.say_toast(
                        format!("{} ({n})", i18n::tr("Your Steam games are set up.")),
                        4000,
                        false,
                    );
                } else {
                    self.say_toast(i18n::tr("Your Steam games are set up."), 4000, false);
                }
            }
            Err(e) => self.say_toast(i18n::tr_dyn(&e).into_owned(), 6000, true),
        }
    }

    fn undo_all_steam_setup(&mut self) {
        if let Some(why) = library::automation_gate() {
            self.say_toast(i18n::tr_dyn(&why).into_owned(), 6000, true);
            return;
        }
        let _ = self.settings.save_key("steam_options_all", json!(false));
        for g in &self.scan.games {
            if g.source == "steam" {
                let mut p = self.profile_of(&g.id);
                if p.steam_option != "default" {
                    p.steam_option = "default".into();
                    let _ = store::save_profile(&g.id, &p);
                }
            }
        }
        self.profiles = store::load_all_profiles();
        match library::apply_steam_options_to_disk(&self.scan, &self.settings, &self.profiles, false) {
            Ok(_) => {
                self.reload_library();
                self.say_toast(i18n::tr("Steam launch options restored."), 4000, false);
            }
            Err(e) => self.say_toast(i18n::tr_dyn(&e).into_owned(), 6000, true),
        }
    }

    fn status_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("visible".into(), json!(true));
        m.insert("view".into(), json!(self.view));
        m.insert("games".into(), json!(self.scan.games.len()));
        m.insert("shown".into(), json!(self.visible_cache.len()));
        m.insert("selected".into(), json!(self.selected_id));
        m.insert("search".into(), json!(self.search_text));
        m.insert("layout".into(), json!(self.settings.layout));
        m.insert("show".into(), json!(self.show_value));
        m.insert("picks_open".into(), json!(self.picks_open));
        m.insert("pending_steam".into(), json!(self.pending_steam.len()));
        m.insert("online_covers".into(), json!(self.settings.online_covers));
        m.insert(
            "steam_shader_precaching".into(),
            json!(self.settings.steam_shader_precaching),
        );
        m
    }
}

// ---------------------------------------------------------------------------
// Localized UI Helpers (display-only; preserves all IDs, paths & JSON fields)
// ---------------------------------------------------------------------------

fn fit_font_size(
    text: &mut TextEngine,
    s_txt: &str,
    max_w: i32,
    start_sz: f32,
    min_sz: f32,
    scale: f32,
    role: FontRole,
) -> f32 {
    let mut sz = start_sz;
    while sz > min_sz && text.measure_width(s_txt, sz, scale, role) > max_w {
        sz = (sz - 0.5).max(min_sz);
    }
    sz
}

fn tr_plan_item(item: &str) -> String {
    let tr = i18n::tr_dyn(item);
    if tr.as_ref() != item {
        return tr.into_owned();
    }
    if let Some(n) = item.strip_suffix(" FPS Cap") {
        let cap_tmpl = i18n::tr("{n} FPS Cap");
        if cap_tmpl != "{n} FPS Cap" {
            return cap_tmpl.replace("{n}", n);
        }
        let tmpl = i18n::tr("Hz - 3 FPS Cap");
        if tmpl.contains("Hz - 3") {
            return tmpl.replacen("Hz - 3", n, 1);
        }
        if tmpl.contains("Гц − 3") {
            return tmpl.replacen("Гц − 3", n, 1);
        }
        if tmpl.contains("Гц - 3") {
            return tmpl.replacen("Гц - 3", n, 1);
        }
    }
    if let Some(p) = item.strip_suffix(" preset") {
        let lp = i18n::tr_dyn(p);
        let pre = i18n::tr("Presets");
        return format!("{pre}: {lp}");
    }
    item.to_string()
}

fn tr_pick_why(why: &str) -> String {
    let suffix_raw = " · not installed";
    let (core, has_ni) = match why.strip_suffix(suffix_raw) {
        Some(c) => (c, true),
        None => (why, false),
    };
    let tr_core = i18n::tr_dyn(core);
    let mut out = tr_core.into_owned();
    if has_ni {
        out.push_str(i18n::tr(" · not installed"));
    }
    out
}

fn tr_last_played(g: &Game, now: i64) -> String {
    let raw = g.last_played_subtitle(now);
    let tr = i18n::tr_dyn(&raw);
    if tr.as_ref() != raw {
        return tr.into_owned();
    }
    if let Some(pct) = raw.strip_prefix("Installing ") {
        return format!("{} {pct}", i18n::tr("Installing"));
    }
    if g.last_played > 0 && (now - g.last_played) / 86400 >= 14 {
        return store::fmt_date(g.last_played);
    }
    raw
}

fn tr_steam_summary(info: &library::SteamInfo) -> String {
    let raw = library::steam_summary_text(info);
    let tr = i18n::tr_dyn(&raw);
    if tr.as_ref() != raw {
        return tr.into_owned();
    }
    if info.root.is_some() {
        let libs = info.libraries.len();
        let st_lbl = if info.running {
            i18n::tr("Running")
        } else {
            i18n::tr("Off")
        };
        return format!("Steam: {st_lbl} · {libs}");
    }
    raw
}

fn tr_empty_library(info: &library::SteamInfo, games_dir: &std::path::Path) -> String {
    let raw = library::empty_library_text(info, games_dir);
    if i18n::current_locale() == "en" {
        return raw;
    }
    if info.root.is_none() && info.program_installed {
        format!(
            "{} {}",
            i18n::tr("No games here."),
            i18n::tr("Steam is installed — start it once to finish setup")
        )
    } else {
        i18n::tr("No games here.").to_string()
    }
}

// ---------------------------------------------------------------------------
// Rendering Engine (100% 1:1 with Python `window.py` + `grid.py` + `gamelist.py` + `panel.py` + `picks_card.py`)
// ---------------------------------------------------------------------------

/// Render the full window and re-render once if any scrollbar offset was clamped (for example
/// after resize-grow shrinks max scroll), so stale scroll offsets are never presented.
fn render_all_and_clamp(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    covers: &mut CoverLoader,
    st: &mut AppState,
    scale: f32,
) -> Vec<HitRect> {
    let prev_grid = st.grid_scroll;
    let prev_panel = st.panel_scroll;
    let mut hits = render_all(surf, text, covers, st, scale);
    if st.grid_scroll != prev_grid || st.panel_scroll != prev_panel {
        hits = render_all(surf, text, covers, st, scale);
    }
    hits
}

#[allow(clippy::too_many_arguments)]
fn render_all(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    covers: &mut CoverLoader,
    st: &mut AppState,
    scale: f32,
) -> Vec<HitRect> {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let pal = st.palette();
    let full_clip = ClipRect::full(surf);
    let mut hits = Vec::with_capacity(128);

    surf.clear(pal.window);

    // 1. TopBar (carbon weave + 2px gold bottom border)
    let top_h = render_topbar(surf, text, st, &pal, scale, w, &mut hits);

    // 2. Body columns: Left Nav (236) | Center Library (flex) | Right Panel (500)
    let nav_w = s(NAV_W);
    let panel_w = s(PANEL_W).min((w - nav_w - s(240)).max(s(360)));
    let mid_x = nav_w;
    let mid_w = (w - nav_w - panel_w).max(s(200));
    let panel_x = mid_x + mid_w;
    let body_y = top_h;
    let body_h = (h - top_h).max(1);

    st.mid_rect = (mid_x, body_y, mid_w, body_h);
    st.panel_rect = (panel_x, body_y, panel_w, body_h);

    render_sidebar(surf, text, st, &pal, scale, 0, body_y, nav_w, body_h, &mut hits);
    render_center(
        surf,
        text,
        covers,
        st,
        &pal,
        scale,
        mid_x,
        body_y,
        mid_w,
        body_h,
        &mut hits,
    );
    render_panel(
        surf,
        text,
        covers,
        st,
        &pal,
        scale,
        panel_x,
        body_y,
        panel_w,
        body_h,
        &mut hits,
    );

    // 3. Toast overlay (bottom center)
    if let Some(ref toast) = st.toast {
        if Instant::now() < toast.until {
            let max_tw = (w - s(40)).min(s(560)).max(s(220));
            let lines = wrap_lines(text, &toast.text, max_tw - s(28), 12.0, scale, FontRole::UiRegular, 3);
            let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let th = s(16) + (lines.len() as i32) * (lh + s(2));
            let tx = (w - max_tw) / 2;
            let ty = h - th - s(20);
            surf.fill_rect(tx, ty, max_tw, th, pal.card);
            surf.stroke_rect(
                tx,
                ty,
                max_tw,
                th,
                s(1).max(1),
                if toast.warn { pal.danger } else { pal.accent },
            );
            for (i, ln) in lines.iter().enumerate() {
                surf.draw_text(
                    text,
                    tx + s(14),
                    ty + s(8) + (i as i32) * (lh + s(2)) + asc,
                    tx + max_tw - s(14),
                    ln,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        }
    }

    let _ = full_clip;
    hits
}

#[allow(clippy::too_many_arguments)]
fn render_topbar(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &EsportsPalette,
    scale: f32,
    w: i32,
    hits: &mut Vec<HitRect>,
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pad_l = s(20);
    let pad_r = s(16);
    let pad_t = s(12);
    let pad_b = s(13);
    let sp = s(9);
    let ctrl_h = s(32);

    // Measure every fixed control with balanced breathing room
    let title_str = i18n::tr(DISPLAY_NAME).to_uppercase();
    let title_sp = s(2).max(1);
    let title_w = measure_spaced_text(text, &title_str, 17.0, scale, FontRole::UiBold, title_sp);

    let n_inst = st
        .scan
        .games
        .iter()
        .filter(|g| library::matches_filter(g, "all", "", "installed"))
        .count();
    let n_not = st
        .scan
        .games
        .iter()
        .filter(|g| library::matches_filter(g, "all", "", "not_installed"))
        .count();
    let n_all = st
        .scan
        .games
        .iter()
        .filter(|g| library::matches_filter(g, "all", "", "all"))
        .count();
    let seg_items = [
        ("installed", format!("{} ({n_inst})", i18n::tr("Installed"))),
        ("not_installed", format!("{} ({n_not})", i18n::tr("Not installed"))),
        ("all", format!("{} ({n_all})", i18n::tr("All"))),
    ];
    let mut seg_ws: Vec<i32> = seg_items
        .iter()
        .map(|(_, t)| text.measure_width(t, 12.0, scale, FontRole::UiBold) + s(24))
        .collect();
    let mut seg_w: i32 = seg_ws.iter().sum();

    let sort_lbl = i18n::tr(
        SORTS
            .iter()
            .find(|(k, _)| *k == st.settings.sort)
            .map(|(_, t)| *t)
            .unwrap_or("Last played"),
    );
    let mut sort_w = text.measure_width(sort_lbl, 12.0, scale, FontRole::UiRegular) + s(34);

    let view_key = if st.settings.layout == "list" {
        "list"
    } else {
        st.settings.tile_size.as_str()
    };
    let tiles_lbl = i18n::tr(
        TILE_VIEWS
            .iter()
            .find(|(k, _)| *k == view_key)
            .map(|(_, t)| *t)
            .unwrap_or("Large tiles"),
    );
    let mut tiles_w = text.measure_width(tiles_lbl, 12.0, scale, FontRole::UiRegular) + s(34);

    let pick_lbl = i18n::tr("What to play?");
    let add_lbl = i18n::tr("Add a game...");
    let set_lbl = i18n::tr("Settings...");
    let mut pick_w = text.measure_width(pick_lbl, 12.0, scale, FontRole::UiRegular) + s(24);
    let mut add_w = text.measure_width(add_lbl, 12.0, scale, FontRole::UiRegular) + s(40);
    let mut set_w = text.measure_width(set_lbl, 12.0, scale, FontRole::UiRegular) + s(24);
    let ref_w = ctrl_h;

    let fixed_1row = pad_l
        + pad_r
        + title_w
        + s(18)
        + seg_w
        + sort_w
        + tiles_w
        + pick_w
        + add_w
        + set_w
        + ref_w
        + sp * 7;
    let two_rows = (w - fixed_1row) < s(150);
    if two_rows {
        let r1_max_seg = (w - pad_l - pad_r - title_w - s(18) - s(90) - sp).max(s(120));
        if seg_w > r1_max_seg && seg_w > 0 {
            for sw in &mut seg_ws {
                *sw = (*sw as i64 * r1_max_seg as i64 / seg_w as i64) as i32;
            }
            seg_w = seg_ws.iter().sum();
        }
        let r2_avail = (w - pad_l - pad_r - ref_w - sp * 4).max(s(220));
        let r2_sum = sort_w + tiles_w + pick_w + add_w + set_w;
        if r2_sum > r2_avail && r2_sum > 0 {
            sort_w = (sort_w as i64 * r2_avail as i64 / r2_sum as i64) as i32;
            tiles_w = (tiles_w as i64 * r2_avail as i64 / r2_sum as i64) as i32;
            pick_w = (pick_w as i64 * r2_avail as i64 / r2_sum as i64) as i32;
            add_w = (add_w as i64 * r2_avail as i64 / r2_sum as i64) as i32;
            set_w = (r2_avail - sort_w - tiles_w - pick_w - add_w).max(s(40));
        }
    }
    let top_h = if two_rows {
        pad_t + ctrl_h + s(8) + ctrl_h + pad_b
    } else {
        pad_t + ctrl_h + pad_b
    };

    let clip = ClipRect::rect(0, 0, w, top_h);
    fill_carbon_weave(surf, (0, 0, w, top_h), scale, pal, clip);
    let gold_w = s(2).max(1);
    surf.fill_rect(0, top_h - gold_w, w, gold_w, pal.gold_line);

    // Row 1
    let r1_y = pad_t;
    let mut x = pad_l;
    let title_base = text.optical_baseline_y(r1_y, ctrl_h, 17.0, scale, FontRole::UiBold);
    draw_spaced_text(
        surf,
        text,
        x,
        title_base,
        x + title_w + s(8),
        &title_str,
        17.0,
        scale,
        FontRole::UiBold,
        title_sp,
        pal.text,
    );
    x += title_w + s(18);

    let search_avail = if two_rows {
        (w - pad_r - seg_w - sp - x).max(s(64))
    } else {
        (w - fixed_1row).clamp(s(150), s(320))
    };
    let search_w = search_avail.min(s(320));
    st.search_rect = (x, r1_y, search_w, ctrl_h);
    draw_text_input(
        surf,
        text,
        x,
        r1_y,
        search_w,
        ctrl_h,
        &st.search_text,
        Some(&st.search_edit),
        i18n::tr("Search games"),
        st.focus == FocusField::Search,
        true,
        pal,
        scale,
        clip,
    );
    hits.push(HitRect {
        x,
        y: r1_y,
        w: search_w - if st.search_text.is_empty() { 0 } else { s(26) },
        h: ctrl_h,
        cursor: CursorKind::Text,
        action: HitAction::SearchBox,
    });
    if !st.search_text.is_empty() {
        let cx = x + search_w - s(24);
        let clear_pressed = st.is_pressed(|a| matches!(a, HitAction::SearchClear));
        let clear_hov = st.hover_target == HoverTarget::SearchClear;
        if clear_pressed {
            surf.fill_rect(cx + s(2), r1_y + s(4), s(20), ctrl_h - s(8), pal.hover_tile);
        } else if clear_hov {
            surf.fill_rect(cx + s(2), r1_y + s(4), s(20), ctrl_h - s(8), pal.card_top);
        }
        surf.draw_x_mark(
            cx,
            r1_y + s(7),
            s(18),
            s(18),
            s(4),
            s(1).max(1),
            if clear_pressed || clear_hov { pal.text } else { pal.text_dim },
        );
        hits.push(HitRect {
            x: cx,
            y: r1_y,
            w: s(24),
            h: ctrl_h,
            cursor: CursorKind::Pointer,
            action: HitAction::SearchClear,
        });
    }

    // Right-aligned controls on Row 1 (or split to Row 2)
    let seg_x = if two_rows {
        w - pad_r - seg_w
    } else {
        w - pad_r - (seg_w + sort_w + tiles_w + pick_w + add_w + set_w + ref_w + sp * 6)
    };
    let seg_pairs: Vec<(&str, &str)> = seg_items.iter().map(|(k, v)| (*k, v.as_str())).collect();
    draw_segmented(
        surf,
        text,
        seg_x,
        r1_y,
        &seg_ws,
        ctrl_h,
        &seg_pairs,
        &st.show_value,
        true,
        pal,
        scale,
        clip,
        |val, rx, ry, rw, rh| {
            hits.push(HitRect {
                x: rx,
                y: ry,
                w: rw,
                h: rh,
                cursor: CursorKind::Pointer,
                action: HitAction::ShowSeg(val.to_string()),
            });
        },
    );

    let (mut cx, cy) = if two_rows {
        (pad_l, r1_y + ctrl_h + s(8))
    } else {
        (seg_x + seg_w + sp, r1_y)
    };

    // Sort combo
    draw_combo_box(surf, text, cx, cy, sort_w, ctrl_h, sort_lbl, true, pal, scale, clip);
    hits.push(HitRect {
        x: cx,
        y: cy,
        w: sort_w,
        h: ctrl_h,
        cursor: CursorKind::Pointer,
        action: HitAction::SortCombo(cx, cy + ctrl_h),
    });
    cx += sort_w + sp;

    // Tiles/List combo
    draw_combo_box(surf, text, cx, cy, tiles_w, ctrl_h, tiles_lbl, true, pal, scale, clip);
    hits.push(HitRect {
        x: cx,
        y: cy,
        w: tiles_w,
        h: ctrl_h,
        cursor: CursorKind::Pointer,
        action: HitAction::TilesCombo(cx, cy + ctrl_h),
    });
    cx += tiles_w + sp;

    if two_rows {
        let right_group = pick_w + add_w + set_w + ref_w + sp * 3;
        cx = (w - pad_r - right_group).max(cx);
    }

    // What to play?
    draw_styled_button(
        surf,
        text,
        cx,
        cy,
        pick_w,
        ctrl_h,
        pick_lbl,
        ButtonVisual {
            checked: st.picks_open,
            enabled: true,
            hovered: st.hover_target == HoverTarget::WhatToPlay,
            pressed: st.is_pressed(|a| matches!(a, HitAction::WhatToPlay)),
            ..Default::default()
        },
        pal,
        scale,
        clip,
    );
    hits.push(HitRect {
        x: cx,
        y: cy,
        w: pick_w,
        h: ctrl_h,
        cursor: CursorKind::Pointer,
        action: HitAction::WhatToPlay,
    });
    cx += pick_w + sp;

    // Add a game... (clean dedicated dropdown button with zero chevron overlap)
    draw_dropdown_button(
        surf,
        text,
        cx,
        cy,
        add_w,
        ctrl_h,
        add_lbl,
        true,
        st.hover_target == HoverTarget::AddGame,
        pal,
        scale,
        clip,
    );
    hits.push(HitRect {
        x: cx,
        y: cy,
        w: add_w,
        h: ctrl_h,
        cursor: CursorKind::Pointer,
        action: HitAction::AddGame(cx, cy + ctrl_h),
    });
    cx += add_w + sp;

    // Settings...
    draw_styled_button(
        surf,
        text,
        cx,
        cy,
        set_w,
        ctrl_h,
        set_lbl,
        ButtonVisual {
            enabled: true,
            hovered: st.hover_target == HoverTarget::OpenSettings,
            pressed: st.is_pressed(|a| matches!(a, HitAction::OpenSettings)),
            ..Default::default()
        },
        pal,
        scale,
        clip,
    );
    hits.push(HitRect {
        x: cx,
        y: cy,
        w: set_w,
        h: ctrl_h,
        cursor: CursorKind::Pointer,
        action: HitAction::OpenSettings,
    });
    cx += set_w + sp;

    // Refresh icon button (crisp matching elevated button container)
    let ref_pressed = st.is_pressed(|a| matches!(a, HitAction::Refresh));
    draw_styled_button(
        surf,
        text,
        cx,
        cy,
        ref_w,
        ctrl_h,
        "",
        ButtonVisual {
            enabled: true,
            hovered: st.hover_target == HoverTarget::Refresh,
            pressed: ref_pressed,
            ..Default::default()
        },
        pal,
        scale,
        clip,
    );
    let ic_sz = s(18);
    draw_ui_icon(
        surf,
        UiIcon::Refresh,
        cx + (ref_w - ic_sz) / 2,
        cy + (ctrl_h - ic_sz) / 2,
        ic_sz,
        if ref_pressed || st.hover_target == HoverTarget::Refresh { pal.text } else { pal.text_dim },
        scale,
        clip,
    );
    hits.push(HitRect {
        x: cx,
        y: cy,
        w: ref_w,
        h: ctrl_h,
        cursor: CursorKind::Pointer,
        action: HitAction::Refresh,
    });

    top_h
}

#[allow(clippy::too_many_arguments)]
fn render_sidebar(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &AppState,
    pal: &EsportsPalette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let clip = ClipRect::rect(x, y, w, h);
    surf.fill_rect(x, y, w, h, pal.nav);

    // 7 NavList rows
    let row_h = s(40);
    let nav_y0 = y + s(14);
    let nav_icons = [
        UiIcon::NavAll,
        UiIcon::NavRecent,
        UiIcon::NavFavourites,
        UiIcon::NavSteam,
        UiIcon::NavLocal,
        UiIcon::NavRunning,
        UiIcon::NavHidden,
    ];

    for (idx, &(key, title)) in VIEWS.iter().enumerate() {
        let ry = nav_y0 + (idx as i32) * row_h;
        let on = st.view == key;
        let hov = st.hover_nav.as_deref() == Some(key);
        if on {
            blend_chamfer_rect(
                surf,
                x + s(8),
                ry + s(3),
                w - s(16),
                row_h - s(6),
                s(7).max(2),
                ChamferCorners::TL_BR,
                pal.accent,
                56,
                clip,
            );
            surf.fill_rect(x + s(8), ry + s(8), s(3), row_h - s(16), pal.accent);
        } else if hov {
            fill_chamfer_rect(
                surf,
                x + s(8),
                ry + s(3),
                w - s(16),
                row_h - s(6),
                s(7).max(2),
                ChamferCorners::TL_BR,
                pal.nav_hover,
                clip,
            );
        }
        let ic_sz = s(20);
        draw_ui_icon(
            surf,
            nav_icons[idx],
            x + s(22),
            ry + (row_h - ic_sz) / 2,
            ic_sz,
            if on { pal.glow } else { pal.text_dim },
            scale,
            clip,
        );
        let cnt = st
            .scan
            .games
            .iter()
            .filter(|g| library::matches_filter(g, key, "", &st.show_value))
            .count();
        let cnt_s = cnt.to_string();
        let cw = text.measure_width(&cnt_s, 11.0, scale, FontRole::UiBold);
        let nav_lbl = i18n::tr(title);
        let nav_role = if on { FontRole::UiBold } else { FontRole::UiRegular };
        let nav_max_x = x + w - s(26) - cw;
        let nav_fs = fit_font_size(text, nav_lbl, (nav_max_x - (x + s(54))).max(30), 13.0, 10.5, scale, nav_role);
        let nav_el = text.elide_right(nav_lbl, (nav_max_x - (x + s(54))).max(30), nav_fs, scale, nav_role);
        let nav_base = text.optical_baseline_y(ry, row_h, nav_fs, scale, nav_role);
        surf.draw_text(
            text,
            x + s(54),
            nav_base,
            nav_max_x,
            &nav_el,
            nav_fs,
            scale,
            nav_role,
            if on { pal.text } else { pal.text_dim },
        );
        let cnt_base = text.optical_baseline_y(ry, row_h, 11.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            x + w - s(20) - cw,
            cnt_base,
            x + w - s(6),
            &cnt_s,
            11.0,
            scale,
            FontRole::UiBold,
            if on { pal.gold } else { pal.text_faint },
        );
        hits.push(HitRect {
            x,
            y: ry,
            w,
            h: row_h,
            cursor: CursorKind::Pointer,
            action: HitAction::NavItem(key.to_string()),
        });
    }

    // Compact elevated Bottom-Left Status & Steam Footer Card
    let card_x = x + s(12);
    let card_w = w - s(24);
    let pad_x = s(12);
    let pad_t = s(11);
    let pad_b = s(10);
    let inner_w = card_w - pad_x * 2;
    let card_cut = s(9).max(2);

    let has_steam_root = st.scan.steam.root.is_some();
    let has_steam_games = has_steam_root && st.scan.games.iter().any(|g| g.source == "steam");
    let steam_all = st.settings.steam_options_all;
    let has_recs = !st.steam_records.is_empty();

    let (k_asc, _, k_lh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
    let (v_asc, _, _) = text.line_metrics(11.0, scale, FontRole::UiBold);
    let (s_asc, _, s_lh) = text.line_metrics(10.5, scale, FontRole::UiRegular);
    let kv_step = k_lh + s(4);

    let mut kv_rows: Vec<(&str, String, (u8, u8, u8))> = Vec::new();
    if st.links.has_gamemode {
        let on = st.links.gamemode_on;
        kv_rows.push((
            i18n::tr("Game Mode"),
            if on { i18n::tr("On").into() } else { i18n::tr("Off").into() },
            if on { pal.running } else { pal.text_dim },
        ));
    }
    if st.links.has_presets {
        kv_rows.push((i18n::tr("Presets"), st.links.presets.len().to_string(), pal.text));
    }
    if st.links.has_overlay {
        let hud_val = st
            .links
            .hud
            .as_deref()
            .map(|h| i18n::tr_dyn(h).into_owned())
            .unwrap_or_else(|| i18n::tr("None").to_string());
        kv_rows.push((i18n::tr("Overlay HUD"), hud_val, pal.text));
    }
    if has_steam_games {
        let (lbl, col) = if steam_all {
            (i18n::tr("Auto ✓"), lerp_rgb(pal.running, pal.text, 0.25))
        } else if has_recs {
            (i18n::tr("Partial"), pal.note)
        } else {
            (i18n::tr("Off"), pal.text_faint)
        };
        kv_rows.push((i18n::tr("Steam setup"), lbl.into(), col));
    }

    let fallback_lines = if kv_rows.is_empty() {
        wrap_lines(
            text,
            i18n::tr("Game Mode, Presets and the overlay are not installed"),
            inner_w,
            10.5,
            scale,
            FontRole::UiRegular,
            3,
        )
    } else {
        Vec::new()
    };
    let kv_h = if kv_rows.is_empty() {
        (fallback_lines.len() as i32) * (s_lh + s(2))
    } else {
        (kv_rows.len() as i32) * kv_step - s(3)
    };

    let show_setup_btn = has_steam_games && !steam_all;
    let show_undo_btn = has_steam_games && (steam_all || has_recs);
    let show_connect_btn = has_steam_root;
    let btn_count = (show_setup_btn as i32) + (show_undo_btn as i32) + (show_connect_btn as i32);
    let btn_h = s(28);
    let btn_gap = s(6);
    let btns_h = if btn_count > 0 {
        btn_count * btn_h + (btn_count - 1) * btn_gap
    } else {
        0
    };

    let steam_summary = tr_steam_summary(&st.scan.steam);
    let sum_lines = wrap_lines(text, &steam_summary, inner_w, 10.5, scale, FontRole::UiRegular, 2);
    let sum_h = (sum_lines.len() as i32) * (s_lh + s(2));
    let has_bottom = btn_count > 0 || !sum_lines.is_empty();
    let div_h = if has_bottom { s(6) + s(1).max(1) + s(7) } else { 0 };
    let sum_gap = if btn_count > 0 && !sum_lines.is_empty() { s(7) } else { 0 };

    let card_h = pad_t + kv_h + div_h + btns_h + sum_gap + sum_h + pad_b;
    let min_card_y = nav_y0 + (VIEWS.len() as i32) * row_h + s(8);
    let card_y = (y + h - s(12) - card_h).max(min_card_y);

    fill_chamfer_grad_v(
        surf,
        card_x,
        card_y,
        card_w,
        card_h,
        card_cut,
        ChamferCorners::TL_BR,
        pal.card_top,
        pal.card,
        clip,
    );
    stroke_chamfer_rect(
        surf,
        card_x,
        card_y,
        card_w,
        card_h,
        card_cut,
        ChamferCorners::TL_BR,
        s(1).max(1),
        pal.card_border,
        255,
        clip,
    );
    draw_chamfer_top_highlight(
        surf,
        card_x,
        card_y,
        card_w,
        card_h,
        card_cut,
        ChamferCorners::TL_BR,
        s(1).max(1),
        s(1).max(1),
        (255, 255, 255),
        if pal.dark { 18 } else { 90 },
        clip,
    );

    let ix = card_x + pad_x;
    let mut fy = card_y + pad_t;

    if kv_rows.is_empty() {
        for ln in &fallback_lines {
            if fy >= clip.y0 && fy + s_lh <= clip.y1 {
                surf.draw_text(
                    text,
                    ix,
                    fy + s_asc,
                    ix + inner_w,
                    ln,
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
            fy += s_lh + s(2);
        }
    } else {
        for (idx, (klbl, val, vcol)) in kv_rows.iter().enumerate() {
            if fy >= clip.y0 && fy + k_lh <= clip.y1 {
                let vw = text.measure_width(val, 11.0, scale, FontRole::UiBold);
                let klbl_el = text.elide_right(klbl, (inner_w - vw - s(8)).max(24), 11.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    ix,
                    fy + k_asc,
                    ix + inner_w - vw - s(6),
                    &klbl_el,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                surf.draw_text(
                    text,
                    ix + inner_w - vw,
                    fy + v_asc,
                    ix + inner_w,
                    val,
                    11.0,
                    scale,
                    FontRole::UiBold,
                    *vcol,
                );
            }
            fy += if idx + 1 < kv_rows.len() { kv_step } else { k_lh };
        }
    }

    if has_bottom {
        fy += s(6);
        if fy >= clip.y0 && fy + s(1) <= clip.y1 {
            surf.fill_rect(ix, fy, inner_w, s(1).max(1), pal.line);
        }
        fy += s(1).max(1) + s(7);
    }

    if show_setup_btn {
        draw_styled_button_sized(
            surf,
            text,
            ix,
            fy,
            inner_w,
            btn_h,
            i18n::tr("Set up Steam games"),
            11.5,
            ButtonVisual {
                enabled: true,
                hovered: st.hover_target == HoverTarget::SteamSetupBtn,
                pressed: st.is_pressed(|a| matches!(a, HitAction::SteamSetupBtn)),
                ..Default::default()
            },
            pal,
            scale,
            clip,
        );
        hits.push(HitRect {
            x: ix,
            y: fy,
            w: inner_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::SteamSetupBtn,
        });
        fy += btn_h + btn_gap;
    }

    if show_undo_btn {
        draw_styled_button_sized(
            surf,
            text,
            ix,
            fy,
            inner_w,
            btn_h,
            i18n::tr("Undo Steam setup"),
            11.5,
            ButtonVisual {
                enabled: true,
                hovered: st.hover_target == HoverTarget::SteamUndoBtn,
                pressed: st.is_pressed(|a| matches!(a, HitAction::SteamUndoBtn)),
                ..Default::default()
            },
            pal,
            scale,
            clip,
        );
        hits.push(HitRect {
            x: ix,
            y: fy,
            w: inner_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::SteamUndoBtn,
        });
        fy += btn_h + btn_gap;
    }

    if show_connect_btn {
        let hov = st.hover_target == HoverTarget::ConnectSteamBtn;
        let prs = st.is_pressed(|a| matches!(a, HitAction::ConnectSteamBtn));
        let online = st.settings.steam_online;
        let bcut = s(4).max(2);
        let (bg_t, bg_b, brd) = if prs {
            (
                lerp_rgb(pal.card, pal.accent, 0.24),
                lerp_rgb(pal.card, pal.accent, 0.14),
                pal.accent,
            )
        } else if online {
            (
                lerp_rgb(pal.card_top, pal.running, if hov { 0.14 } else { 0.08 }),
                lerp_rgb(pal.card, pal.running, if hov { 0.09 } else { 0.04 }),
                lerp_rgb(pal.card_border, pal.running, if hov { 0.68 } else { 0.44 }),
            )
        } else {
            (
                if hov { lerp_rgb(pal.card_top, pal.hover_tile, 0.12) } else { pal.card_top },
                pal.card,
                if hov { lerp_rgb(pal.card_border, pal.hover_tile, 0.65) } else { pal.card_border },
            )
        };
        fill_chamfer_grad_v(surf, ix, fy, inner_w, btn_h, bcut, ChamferCorners::TL_BR, bg_t, bg_b, clip);
        stroke_chamfer_rect(surf, ix, fy, inner_w, btn_h, bcut, ChamferCorners::TL_BR, s(1).max(1), brd, 255, clip);
        draw_chamfer_top_highlight(
            surf,
            ix,
            fy,
            inner_w,
            btn_h,
            bcut,
            ChamferCorners::TL_BR,
            s(1).max(1),
            s(1).max(1),
            (255, 255, 255),
            if pal.dark { 18 } else { 90 },
            clip,
        );

        let dot_x = ix + s(12);
        let dot_y = fy + btn_h / 2;
        let lbl = if online {
            i18n::tr("Steam library: connected ✓")
        } else {
            i18n::tr("Connect Steam library...")
        };
        if online {
            draw_filled_circle_aa(surf, dot_x, dot_y, (5.2 * scale).max(3.0), pal.running, 56, clip);
            draw_filled_circle_aa(surf, dot_x, dot_y, (3.0 * scale).max(2.0), pal.running, 255, clip);
        } else {
            draw_filled_circle_aa(surf, dot_x, dot_y, (2.6 * scale).max(2.0), pal.text_faint, 220, clip);
        }
        let role = if online { FontRole::UiBold } else { FontRole::UiRegular };
        let tw = text.measure_width(lbl, 11.5, scale, role);
        let tx_area_x = ix + s(20);
        let tx_area_w = (inner_w - s(24)).max(20);
        let tx = tx_area_x + ((tx_area_w - tw).max(0)) / 2;
        if fy >= clip.y0 && fy + btn_h <= clip.y1 {
            let el = text.elide_right(lbl, tx_area_w, 11.5, scale, role);
            let conn_base = text.optical_baseline_y(fy, btn_h, 11.5, scale, role);
            surf.draw_text(
                text,
                tx,
                conn_base,
                ix + inner_w - s(5),
                &el,
                11.5,
                scale,
                role,
                pal.text,
            );
        }
        hits.push(HitRect {
            x: ix,
            y: fy,
            w: inner_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::ConnectSteamBtn,
        });
        fy += btn_h;
    }

    if !sum_lines.is_empty() {
        fy += sum_gap;
        let sum_col = lerp_rgb(pal.text_faint, pal.text_dim, 0.45);
        for ln in &sum_lines {
            if fy >= clip.y0 && fy + s_lh <= clip.y1 {
                let lw = text.measure_width(ln, 10.5, scale, FontRole::UiRegular);
                let tx = ix + ((inner_w - lw).max(0)) / 2;
                surf.draw_text(
                    text,
                    tx,
                    fy + s_asc,
                    ix + inner_w,
                    ln,
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    sum_col,
                );
            }
            fy += s_lh + s(2);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_center(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    covers: &mut CoverLoader,
    st: &mut AppState,
    pal: &EsportsPalette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let mut cy = y;

    // 1. Optional "SET UP YOUR STEAM GAMES" card
    let has_steam = st.scan.steam.root.is_some() && st.scan.games.iter().any(|g| g.source == "steam");
    let show_setup_card = has_steam && !st.settings.steam_options_all && !st.settings.steam_setup_asked;
    if show_setup_card {
        let card_x = x + s(22);
        let card_w = w - s(44);
        let head_txt = i18n::tr("SET UP YOUR STEAM GAMES");
        let body = i18n::tr("Steam starts this game: switch on “Use Game Library settings for this game” so the overlay (Alt+R), Game Mode and its settings reach it.");
        let body_lines = wrap_lines(text, body, card_w - s(40), 12.0, scale, FontRole::UiRegular, 5);
        let (h_asc, _, h_lh) = text.line_metrics(14.0, scale, FontRole::UiBold);
        let (b_asc, _, b_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let btn_h = s(30);
        let card_h = s(16) + h_lh + s(8) + (body_lines.len() as i32) * (b_lh + s(2)) + s(10) + btn_h + s(16);
        let card_y = cy + s(18);
        let card_clip = ClipRect::rect(x, y, w, h);
        draw_esports_card(surf, card_x, card_y, card_w, card_h, scale, pal, true, card_clip);

        draw_spaced_text(
            surf,
            text,
            card_x + s(20),
            card_y + s(16) + h_asc,
            card_x + card_w - s(20),
            head_txt,
            14.0,
            scale,
            FontRole::UiBold,
            s(2),
            pal.text,
        );
        let mut ty = card_y + s(16) + h_lh + s(8);
        for ln in &body_lines {
            surf.draw_text(
                text,
                card_x + s(20),
                ty + b_asc,
                card_x + card_w - s(20),
                ln,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            ty += b_lh + s(2);
        }
        let by = ty + s(10);
        let yes_lbl = i18n::tr("Set up all games");
        let no_lbl = i18n::tr("Not now");
        let yes_w = text.measure_width(yes_lbl, 12.0, scale, FontRole::UiBold) + s(28);
        let no_w = text.measure_width(no_lbl, 12.0, scale, FontRole::UiRegular) + s(28);
        draw_styled_button(
            surf,
            text,
            card_x + s(20),
            by,
            yes_w,
            btn_h,
            yes_lbl,
            ButtonVisual {
                primary: true,
                enabled: true,
                pressed: st.is_pressed(|a| matches!(a, HitAction::SetupCardYes)),
                ..Default::default()
            },
            pal,
            scale,
            card_clip,
        );
        hits.push(HitRect {
            x: card_x + s(20),
            y: by,
            w: yes_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::SetupCardYes,
        });
        draw_styled_button(
            surf,
            text,
            card_x + s(20) + yes_w + s(8),
            by,
            no_w,
            btn_h,
            no_lbl,
            ButtonVisual {
                enabled: true,
                pressed: st.is_pressed(|a| matches!(a, HitAction::SetupCardNo)),
                ..Default::default()
            },
            pal,
            scale,
            card_clip,
        );
        hits.push(HitRect {
            x: card_x + s(20) + yes_w + s(8),
            y: by,
            w: no_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::SetupCardNo,
        });
        cy = card_y + card_h + s(4);
    }

    // 2. Optional "WHAT TO PLAY?" card (R22!)
    if st.picks_open {
        let card_x = x + s(22);
        let card_w = w - s(44);
        let card_y = cy + s(14);
        let card_clip = ClipRect::rect(x, y, w, h);
        let (h_asc, _, h_lh) = text.line_metrics(14.0, scale, FontRole::UiBold);
        let (b_asc, _, b_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let (s_asc, _, s_lh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        let btn_h = s(28);
        let content_h = if st.picks.is_empty() { s(40) } else { s(134) };
        let card_h = s(14) + h_lh + s(10) + content_h + s(10) + btn_h + s(14);
        draw_esports_card(surf, card_x, card_y, card_w, card_h, scale, pal, true, card_clip);

        // Header
        let head_str = i18n::tr("WHAT TO PLAY?");
        let hw = measure_spaced_text(text, head_str, 14.0, scale, FontRole::UiBold, s(2));
        draw_spaced_text(
            surf,
            text,
            card_x + s(20),
            card_y + s(14) + h_asc,
            card_x + card_w - s(20),
            head_str,
            14.0,
            scale,
            FontRole::UiBold,
            s(2),
            pal.text,
        );
        surf.draw_text(
            text,
            card_x + s(20) + hw + s(12),
            card_y + s(14) + (h_lh - b_lh) / 2 + b_asc,
            card_x + card_w - s(20),
            &st.picks_sub,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );

        let row_y = card_y + s(14) + h_lh + s(10);
        if st.picks.is_empty() {
            let empty_lines = wrap_lines(
                text,
                i18n::tr("Nothing to pick from here: change the filter, tick the box for games that are not installed, or play something new."),
                card_w - s(36),
                12.0,
                scale,
                FontRole::UiRegular,
                2,
            );
            for (i, ln) in empty_lines.iter().enumerate() {
                surf.draw_text(
                    text,
                    card_x + s(20),
                    row_y + (i as i32) * (b_lh + s(2)) + b_asc,
                    card_x + card_w - s(16),
                    ln,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
        } else {
            let inner_w = card_w - s(36);
            let gap = s(14);
            let cap = ((inner_w + gap) / (s(200) + gap)).clamp(1, 5) as usize;
            let count = st.picks.len().min(cap);
            let tile_w = (inner_w - gap * (count as i32 - 1)) / count.max(1) as i32;
            let cov_w = s(56);
            let cov_h = s(84);
            let picks_snapshot = st.picks.clone();

            for (i, pk) in picks_snapshot.iter().take(count).enumerate() {
                let tx = card_x + s(20) + (i as i32) * (tile_w + gap);
                let g_opt = st.scan.games.iter().find(|g| g.id == pk.id);
                // Small chamfered cover
                let cut = s(8).max(2);
                fill_chamfer_rect(surf, tx, row_y, cov_w, cov_h, cut, ChamferCorners::TL_BR, pal.tile_a, card_clip);
                let mut drawn = false;
                if let Some(g) = g_opt {
                    if let Some(ref p) = g.covers.portrait {
                        if let Some(im) = covers.get(p, cov_w as u32, cov_h as u32, CoverMode::Crop, st.sync_covers) {
                            blit_chamfer_image(
                                surf,
                                im,
                                tx,
                                row_y,
                                tx,
                                row_y,
                                cov_w,
                                cov_h,
                                cut,
                                ChamferCorners::TL_BR,
                                card_clip,
                            );
                            drawn = true;
                        }
                    }
                }
                if !drawn {
                    let ini = initials(&pk.name);
                    let iw = measure_spaced_text(text, &ini, 13.0, scale, FontRole::UiBold, s(1));
                    let (ia, _, ilh) = text.line_metrics(13.0, scale, FontRole::UiBold);
                    draw_spaced_text(
                        surf,
                        text,
                        tx + (cov_w - iw) / 2,
                        row_y + (cov_h - ilh) / 2 + ia,
                        tx + cov_w,
                        &ini,
                        13.0,
                        scale,
                        FontRole::UiBold,
                        s(1),
                        pal.chip_text,
                    );
                }
                hits.push(HitRect {
                    x: tx,
                    y: row_y,
                    w: cov_w,
                    h: cov_h,
                    cursor: CursorKind::Pointer,
                    action: HitAction::PickCover(pk.id.clone()),
                });

                // Text & buttons column
                let col_x = tx + cov_w + s(10);
                let col_w = (tile_w - cov_w - s(10)).max(s(80));
                let name_lines = wrap_lines(text, &pk.name, col_w, 12.0, scale, FontRole::UiBold, 2);
                let mut py_t = row_y;
                for ln in &name_lines {
                    surf.draw_text(
                        text,
                        col_x,
                        py_t + b_asc,
                        col_x + col_w,
                        ln,
                        12.0,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    py_t += b_lh + s(1);
                }
                let why_tr = tr_pick_why(&pk.why);
                let why_lines = wrap_lines(text, &why_tr, col_w, 11.0, scale, FontRole::UiRegular, 2);
                for ln in &why_lines {
                    surf.draw_text(
                        text,
                        col_x,
                        py_t + s_asc,
                        col_x + col_w,
                        ln,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    py_t += s_lh + s(1);
                }
                let p_lbl = if pk.installed { i18n::tr("Start") } else { i18n::tr("Install") };
                let sn_lbl = i18n::tr("Not this one");
                let pb_w = (text.measure_width(p_lbl, 12.0, scale, FontRole::UiBold) + s(22))
                    .max(s(88))
                    .min(col_w);
                let sb_w = (text.measure_width(sn_lbl, 12.0, scale, FontRole::UiRegular) + s(22))
                    .max(s(98))
                    .min(col_w);
                let pb_y = row_y + content_h - btn_h * 2 - s(4);
                let sb_y = row_y + content_h - btn_h;
                let pk_play_pressed = st.is_pressed(|a| matches!(a, HitAction::PickPlay(id) if id == &pk.id));
                let pk_sn_pressed = st.is_pressed(|a| matches!(a, HitAction::PickSnooze(id) if id == &pk.id));
                draw_styled_button(
                    surf,
                    text,
                    col_x,
                    pb_y,
                    pb_w,
                    btn_h,
                    p_lbl,
                    ButtonVisual {
                        primary: true,
                        enabled: true,
                        pressed: pk_play_pressed,
                        ..Default::default()
                    },
                    pal,
                    scale,
                    card_clip,
                );
                hits.push(HitRect {
                    x: col_x,
                    y: pb_y,
                    w: pb_w,
                    h: btn_h,
                    cursor: CursorKind::Pointer,
                    action: HitAction::PickPlay(pk.id.clone()),
                });
                draw_styled_button(
                    surf,
                    text,
                    col_x,
                    sb_y,
                    sb_w,
                    btn_h,
                    sn_lbl,
                    ButtonVisual {
                        enabled: true,
                        pressed: pk_sn_pressed,
                        ..Default::default()
                    },
                    pal,
                    scale,
                    card_clip,
                );
                hits.push(HitRect {
                    x: col_x,
                    y: sb_y,
                    w: sb_w,
                    h: btn_h,
                    cursor: CursorKind::Pointer,
                    action: HitAction::PickSnooze(pk.id.clone()),
                });
            }
        }

        // Bottom bar: R22 checkbox + Shuffle again + Close
        let bot_y = card_y + card_h - s(14) - btn_h;
        let cb_sz = s(16);
        let cb_y = bot_y + (btn_h - cb_sz) / 2;
        draw_checkbox(surf, card_x + s(20), cb_y, cb_sz, st.settings.pick_not_installed, pal, scale, card_clip);
        let cb_lbl = i18n::tr("Also games that are not installed");
        let sh_lbl = i18n::tr("Shuffle again");
        let cl_lbl = i18n::tr("Close");
        let cl_w = text.measure_width(cl_lbl, 12.0, scale, FontRole::UiRegular) + s(28);
        let sh_w = text.measure_width(sh_lbl, 12.0, scale, FontRole::UiRegular) + s(28);
        let cl_x = card_x + card_w - s(16) - cl_w;
        let sh_x = cl_x - s(8) - sh_w;
        let cb_max_x = (sh_x - s(10)).max(card_x + s(20) + cb_sz + s(60));
        let cb_el = text.elide_right(cb_lbl, (cb_max_x - (card_x + s(20) + cb_sz + s(8))).max(40), 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            card_x + s(20) + cb_sz + s(8),
            bot_y + (btn_h - b_lh) / 2 + b_asc,
            cb_max_x,
            &cb_el,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        let cb_w = cb_sz + s(12) + text.measure_width(&cb_el, 12.0, scale, FontRole::UiRegular);
        hits.push(HitRect {
            x: card_x + s(20),
            y: bot_y,
            w: cb_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::PickToggleNotInstalled,
        });

        draw_styled_button(
            surf,
            text,
            sh_x,
            bot_y,
            sh_w,
            btn_h,
            sh_lbl,
            ButtonVisual {
                enabled: true,
                pressed: st.is_pressed(|a| matches!(a, HitAction::PickShuffle)),
                ..Default::default()
            },
            pal,
            scale,
            card_clip,
        );
        hits.push(HitRect {
            x: sh_x,
            y: bot_y,
            w: sh_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::PickShuffle,
        });
        draw_styled_button(
            surf,
            text,
            cl_x,
            bot_y,
            cl_w,
            btn_h,
            cl_lbl,
            ButtonVisual {
                enabled: true,
                pressed: st.is_pressed(|a| matches!(a, HitAction::PickClose)),
                ..Default::default()
            },
            pal,
            scale,
            card_clip,
        );
        hits.push(HitRect {
            x: cl_x,
            y: bot_y,
            w: cl_w,
            h: btn_h,
            cursor: CursorKind::Pointer,
            action: HitAction::PickClose,
        });
        cy = card_y + card_h + s(4);
    }

    // 3. Optional owned hint
    if st.show_value != "installed" && !st.settings.steam_online && st.scan.steam.root.is_some() {
        let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let hint = i18n::tr("Steam games used on this PC. Connect your Steam library (bottom left) for the full list.");
        let el_hint = text.elide_right(hint, (w - s(44)).max(100), 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x + s(22),
            cy + s(10) + asc,
            x + w - s(22),
            &el_hint,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        cy += lh + s(14);
    }

    // 4. Main Games View (Tile Grid OR Dense List View)
    let view_y = cy;
    let view_h = (y + h - view_y).max(1);
    if st.settings.layout == "list" {
        render_game_list(surf, text, covers, st, pal, scale, x, view_y, w, view_h, hits);
    } else {
        render_game_grid(surf, text, covers, st, pal, scale, x, view_y, w, view_h, hits);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_game_grid(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    covers: &mut CoverLoader,
    st: &mut AppState,
    pal: &EsportsPalette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let sb_w = s(SCROLLBAR_W);
    let inner_w = (w - sb_w).max(1);
    let clip = ClipRect::rect(x, y, inner_w, h);

    if st.visible_cache.is_empty() {
        st.grid_max_scroll = 0;
        st.grid_scroll = 0;
        let msg = if !st.search_text.is_empty() {
            format!("{} “{}”", i18n::tr("No games here."), st.search_text)
        } else if st.show_value == "not_installed" {
            i18n::tr("Every Steam game this PC knows is installed.").into()
        } else if st.view == "all" {
            tr_empty_library(&st.scan.steam, &st.scan.games_dir)
        } else {
            format!("{} ({})", i18n::tr("No games here."), i18n::tr(store::view_title(&st.view)))
        };
        let lines = wrap_lines(text, &msg, inner_w - s(40), 14.0, scale, FontRole::UiRegular, 4);
        let (asc, _, lh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
        for (i, ln) in lines.iter().enumerate() {
            let lw = text.measure_width(ln, 14.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                x + (inner_w - lw) / 2,
                y + s(40) + (i as i32) * (lh + s(4)) + asc,
                x + inner_w - s(20),
                ln,
                14.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }
        return;
    }

    let (tw_l, th_l) = match st.settings.tile_size.as_str() {
        "small" => (124, 186),
        "medium" => (154, 231),
        _ => (184, 276),
    };
    let tw = s(tw_l);
    let th = s(th_l);
    let gap = s(18);
    let margin = s(22);
    let label_h = s(46);
    let cols = ((inner_w - 2 * margin + gap) / (tw + gap)).max(1);
    st.visible_cols = cols;
    let rows = ((st.visible_cache.len() as i32) + cols - 1) / cols;
    let total_h = 2 * margin + rows * (th + label_h + gap);
    st.grid_max_scroll = (total_h - h).max(0);
    st.grid_scroll = st.grid_scroll.clamp(0, st.grid_max_scroll);
    st.grid_view_h = h;
    st.grid_row_stride = th + label_h + gap;
    st.grid_row_h = th + label_h;
    st.grid_top_margin = margin;

    let cut = s(14).max(2);
    let now = store::now_unix();
    let (n_asc, _, n_lh) = text.line_metrics(13.0, scale, FontRole::UiBold);
    let (sub_asc, _, _) = text.line_metrics(11.0, scale, FontRole::UiRegular);
    let (pt_asc, _, _) = text.line_metrics(11.0, scale, FontRole::UiBold);
    let (ini_asc, _, ini_lh) = text.line_metrics(34.0, scale, FontRole::UiBold);
    let (fb_asc, _, fb_lh) = text.line_metrics(12.5, scale, FontRole::UiBold);

    for (slot, &gi) in st.visible_cache.iter().enumerate() {
        let row = (slot as i32) / cols;
        let col = (slot as i32) % cols;
        let tx = x + margin + col * (tw + gap);
        let ty = y + margin + row * (th + label_h + gap) - st.grid_scroll;
        if ty + th + label_h + s(8) < y || ty - s(8) > y + h {
            continue;
        }
        let g = &st.scan.games[gi];
        let sel = st.selected_id.as_deref() == Some(g.id.as_str());
        let hov = st.hover_tile.as_deref() == Some(g.id.as_str());

        if sel {
            draw_tile_glow(surf, tx, ty, tw, th, cut, scale, pal.glow, clip);
        }

        // Tile cover art or luxury ambient radial backdrop fallback
        let mut drew_art = false;
        if let Some(ref p) = g.covers.portrait {
            if let Some(im) = covers.get(p, tw as u32, th as u32, CoverMode::Crop, st.sync_covers) {
                blit_chamfer_image(surf, im, tx, ty, tx, ty, tw, th, cut, ChamferCorners::TL_BR, clip);
                drew_art = true;
            }
        }
        if !drew_art {
            fill_chamfer_grad_v(surf, tx, ty, tw, th, cut, ChamferCorners::TL_BR, pal.tile_a, pal.tile_b, clip);
            draw_chamfer_top_highlight(
                surf,
                tx,
                ty,
                tw,
                th,
                cut,
                ChamferCorners::TL_BR,
                s(1).max(1),
                s(1).max(1),
                (255, 255, 255),
                if pal.dark { 20 } else { 90 },
                clip,
            );
            let wide = g.covers.header.as_ref().or(g.covers.hero.as_ref());
            let mut drew_wide = false;
            if let Some(wp) = wide {
                let wh = ((tw as f32) * 0.47).round() as u32;
                if let Some(wim) = covers.get(wp, tw as u32, wh, CoverMode::Crop, st.sync_covers) {
                    let ambient = extract_ambient_color(wim, pal.glow);
                    blend_chamfer_radial_glow(
                        surf,
                        tx,
                        ty,
                        tw,
                        th,
                        cut,
                        ChamferCorners::TL_BR,
                        tx + tw / 2,
                        ty + th / 2,
                        ((tw as f32) * 0.85).round() as i32,
                        ambient,
                        if pal.dark { 64 } else { 36 },
                        clip,
                    );
                    let wy = ty + (th - wim.h as i32) / 2;
                    blit_chamfer_image(surf, wim, tx, wy, tx, ty, tw, th, cut, ChamferCorners::TL_BR, clip);
                    let line_col = lerp_rgb(pal.card_border, ambient, 0.55);
                    fill_clipped(surf, tx + s(1), wy - s(1).max(1), tw - s(2), s(1).max(1), line_col, clip);
                    fill_clipped(surf, tx + s(1), wy + wim.h as i32, tw - s(2), s(1).max(1), line_col, clip);
                    drew_wide = true;
                }
            }
            if !drew_wide {
                let icon_cx = tx + tw / 2;
                let icon_cy = ty + ((th as f32) * 0.35).round() as i32;
                let mut ambient = lerp_rgb(pal.tile_a, pal.glow, 0.35);
                let mut drew_icon = false;
                if let Some(ref ip) = g.covers.icon {
                    let side = ((tw as f32) * 0.43).round() as u32;
                    if let Some(iim) = covers.get(ip, side, side, CoverMode::Fit, st.sync_covers) {
                        ambient = extract_ambient_color(iim, pal.glow);
                        // Soft wide ambient wash + tighter studio spotlight behind centered icon
                        blend_chamfer_radial_glow(
                            surf,
                            tx,
                            ty,
                            tw,
                            th,
                            cut,
                            ChamferCorners::TL_BR,
                            icon_cx,
                            icon_cy,
                            ((tw as f32) * 0.90).round() as i32,
                            ambient,
                            if pal.dark { 104 } else { 52 },
                            clip,
                        );
                        blend_chamfer_radial_glow(
                            surf,
                            tx,
                            ty,
                            tw,
                            th,
                            cut,
                            ChamferCorners::TL_BR,
                            icon_cx,
                            icon_cy,
                            ((tw as f32) * 0.45).round() as i32,
                            lerp_rgb(ambient, (255, 255, 255), 0.22),
                            if pal.dark { 68 } else { 32 },
                            clip,
                        );
                        let ix = icon_cx - (iim.w as i32) / 2;
                        let iy = icon_cy - (iim.h as i32) / 2;
                        if !iim.has_alpha {
                            // Subtle elevation shadow + crisp 1px edge framing for opaque square icons
                            let sh_clip = clip.intersect(ClipRect::rect(tx, ty, tw, th));
                            let pad = s(2).max(1);
                            let sh_x0 = (ix - pad).max(sh_clip.x0);
                            let sh_y0 = (iy + pad).max(sh_clip.y0);
                            let sh_x1 = (ix + iim.w as i32 + pad).min(sh_clip.x1);
                            let sh_y1 = (iy + iim.h as i32 + pad).min(sh_clip.y1);
                            if sh_x0 < sh_x1 && sh_y0 < sh_y1 {
                                surf.blend_rect(sh_x0, sh_y0, sh_x1 - sh_x0, sh_y1 - sh_y0, (0, 0, 0), 80);
                            }
                        }
                        blit_chamfer_image(surf, iim, ix, iy, tx, ty, tw, th, cut, ChamferCorners::TL_BR, clip);
                        if !iim.has_alpha {
                            let frame_col = lerp_rgb(pal.card_border, ambient, 0.45);
                            let b = s(1).max(1);
                            if ix >= clip.x0 && iy >= clip.y0 && ix + iim.w as i32 <= clip.x1 && iy + iim.h as i32 <= clip.y1 {
                                surf.stroke_rect(ix - b, iy - b, iim.w as i32 + b * 2, iim.h as i32 + b * 2, b, frame_col);
                            }
                        }
                        drew_icon = true;
                    }
                }
                if !drew_icon {
                    ambient = lerp_rgb(pal.tile_a, pal.gold, 0.28);
                    blend_chamfer_radial_glow(
                        surf,
                        tx,
                        ty,
                        tw,
                        th,
                        cut,
                        ChamferCorners::TL_BR,
                        icon_cx,
                        icon_cy,
                        ((tw as f32) * 0.72).round() as i32,
                        ambient,
                        if pal.dark { 58 } else { 32 },
                        clip,
                    );
                    let ini = initials(&g.name);
                    let iw = measure_spaced_text(text, &ini, 34.0, scale, FontRole::UiBold, s(3));
                    let box_h = ((th as f32) * 0.56).round() as i32;
                    let iy = ty + (box_h - ini_lh) / 2 + ini_asc;
                    if iy - ini_asc >= clip.y0 && iy <= clip.y1 {
                        draw_spaced_text(
                            surf,
                            text,
                            tx + (tw - iw) / 2,
                            iy,
                            tx + tw - s(4),
                            &ini,
                            34.0,
                            scale,
                            FontRole::UiBold,
                            s(3),
                            pal.tile_gold,
                        );
                    }
                }

                // Subtle centered accent divider between icon and refined title
                let div_y = ty + ((th as f32) * 0.585).round() as i32;
                let div_w = ((tw as f32) * 0.36).round() as i32;
                let div_x = tx + (tw - div_w) / 2;
                let div_h = s(1).max(1);
                let div_col = lerp_rgb(pal.card_border, ambient, 0.45);
                let tick_w = (div_w / 3).max(s(10));
                let tick_x = tx + (tw - tick_w) / 2;
                let tick_col = lerp_rgb(ambient, (255, 255, 255), 0.30);
                fill_clipped(surf, div_x, div_y, div_w, div_h, div_col, clip);
                fill_clipped(surf, tick_x, div_y, tick_w, div_h, tick_col, clip);

                // Refined typographic title cleanly balanced below the divider
                let fb_lines = wrap_lines(text, &g.name, tw - s(24), 12.5, scale, FontRole::UiBold, 3);
                let mut fy = div_y + s(13);
                for ln in &fb_lines {
                    let lw = text.measure_width(ln, 12.5, scale, FontRole::UiBold);
                    if fy >= clip.y0 && fy + fb_lh <= clip.y1 {
                        surf.draw_text(
                            text,
                            tx + (tw - lw) / 2,
                            fy + fb_asc,
                            tx + tw - s(10),
                            ln,
                            12.5,
                            scale,
                            FontRole::UiBold,
                            (0xe4, 0xeb, 0xf5),
                        );
                    }
                    fy += fb_lh + s(2);
                }
            }
        }

        // Not installed: dimmed 55%
        if !g.installed && !g.installing {
            blend_chamfer_rect(surf, tx, ty, tw, th, cut, ChamferCorners::TL_BR, pal.window, 140, clip);
        }

        // Bottom dark shade for playtime / star
        blend_chamfer_shade_v(
            surf,
            tx,
            ty,
            tw,
            th,
            cut,
            ChamferCorners::TL_BR,
            th - s(60),
            0,
            150,
            clip,
        );

        // Badges
        let bx = tx + s(8);
        let by = ty + s(8);
        let src_badge = i18n::tr_dyn(g.source_badge());
        if !src_badge.is_empty() {
            draw_chip(
                surf,
                text,
                bx,
                by,
                &src_badge,
                pal.chip_text,
                pal.chip,
                Some((0x2a, 0x38, 0x50)),
                scale,
                clip,
            );
        }
        if g.running {
            let run_lbl = i18n::tr("Running").to_uppercase();
            let bw = measure_spaced_text(text, &run_lbl, 9.0, scale, FontRole::UiBold, s(1)) + s(10);
            draw_chip(
                surf,
                text,
                tx + tw - s(8) - bw,
                by,
                &run_lbl,
                (0x06, 0x14, 0x0c),
                pal.running,
                None,
                scale,
                clip,
            );
        } else if g.installing {
            let lbl = match g.progress {
                Some(pr) => format!("{} {}%", i18n::tr("Installing").to_uppercase(), (pr * 100.0) as i32),
                None => i18n::tr("Installing").to_uppercase(),
            };
            let bw = measure_spaced_text(text, &lbl, 9.0, scale, FontRole::UiBold, s(1)) + s(10);
            draw_chip(
                surf,
                text,
                tx + tw - s(8) - bw,
                by,
                &lbl,
                (255, 255, 255),
                pal.accent_text_bg,
                None,
                scale,
                clip,
            );
        } else if g.installed && !g.available {
            let off_lbl = i18n::tr("Offline").to_uppercase();
            let bw = measure_spaced_text(text, &off_lbl, 9.0, scale, FontRole::UiBold, s(1)) + s(10);
            draw_chip(
                surf,
                text,
                tx + tw - s(8) - bw,
                by,
                &off_lbl,
                (255, 255, 255),
                pal.danger,
                None,
                scale,
                clip,
            );
        }

        if g.favourite {
            let st_sz = s(20);
            draw_ui_icon(
                surf,
                UiIcon::StarFilled,
                tx + tw - st_sz - s(10),
                ty + th - st_sz - s(10),
                st_sz,
                pal.tile_gold,
                scale,
                clip,
            );
        }
        if g.playtime > 0 {
            let pt_s = store::fmt_playtime_short(g.playtime);
            let py_b = text.optical_baseline_y(ty + th - s(28), s(22), 11.0, scale, FontRole::UiBold);
            if py_b - pt_asc >= clip.y0 && py_b <= clip.y1 {
                surf.draw_text(
                    text,
                    tx + s(10),
                    py_b,
                    tx + tw - s(32),
                    &pt_s,
                    11.0,
                    scale,
                    FontRole::UiBold,
                    (255, 255, 255),
                );
            }
        }

        // Tile border + selected gold corner tick
        if sel {
            stroke_chamfer_rect(surf, tx, ty, tw, th, cut, ChamferCorners::TL_BR, s(3), pal.accent, 255, clip);
            draw_gold_corner_tick(surf, tx, ty, tw, th, cut, scale, pal.gold, clip);
        } else if hov {
            stroke_chamfer_rect(surf, tx, ty, tw, th, cut, ChamferCorners::TL_BR, s(2), pal.hover_tile, 255, clip);
        } else {
            stroke_chamfer_rect(
                surf,
                tx,
                ty,
                tw,
                th,
                cut,
                ChamferCorners::TL_BR,
                s(1).max(1),
                pal.card_border,
                255,
                clip,
            );
        }

        // Name & last played below tile
        let name_y = ty + th + s(6);
        if name_y >= clip.y0 && name_y + n_lh <= clip.y1 {
            let el = text.elide_right(&g.name, tw, 13.0, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                tx,
                name_y + n_asc,
                tx + tw,
                &el,
                13.0,
                scale,
                FontRole::UiBold,
                if sel || hov { pal.text } else { pal.text_dim },
            );
        }
        let sub_y = name_y + n_lh + s(2);
        if sub_y >= clip.y0 && sub_y + s(16) <= clip.y1 {
            let sub = tr_last_played(g, now);
            let el = text.elide_right(&sub, tw, 11.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                tx,
                sub_y + sub_asc,
                tx + tw,
                &el,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_faint,
            );
        }

        // Register clickable area clipped to viewport
        let hy0 = ty.max(y);
        let hy1 = (ty + th + label_h).min(y + h);
        if hy0 < hy1 {
            hits.push(HitRect {
                x: tx,
                y: hy0,
                w: tw,
                h: hy1 - hy0,
                cursor: CursorKind::Pointer,
                action: HitAction::GridTile(g.id.clone()),
            });
        }
    }

    // Vertical scrollbar
    draw_scrollbar(
        surf,
        x + w - sb_w,
        y,
        sb_w,
        h,
        st.grid_scroll,
        st.grid_max_scroll,
        total_h,
        pal,
        scale,
        hits,
        true,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_game_list(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    covers: &mut CoverLoader,
    st: &mut AppState,
    pal: &EsportsPalette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let sb_w = s(SCROLLBAR_W);
    let inner_w = (w - sb_w).max(1);
    let hdr_h = s(28);
    let row_h = s(30);

    // Column widths sized dynamically to fit localized header labels
    let hdr_specs = [
        ("source", i18n::tr("Source"), s(112), false),
        ("state", i18n::tr("Status"), s(134), false),
        ("size", i18n::tr("Size"), s(82), true),
        ("last", i18n::tr("Last played"), s(106), false),
        ("time", i18n::tr("Play time"), s(96), true),
    ];
    let mut fixed_cols: Vec<(&str, &str, i32, bool)> = hdr_specs
        .iter()
        .map(|&(k, lbl, min_w, ralign)| {
            let need = text.measure_width(&format!("{lbl} ▾"), 11.5, scale, FontRole::UiBold) + s(16);
            (k, lbl, min_w.max(need), ralign)
        })
        .collect();
    let min_name_w = s(96).min(inner_w / 3);
    let max_fixed_sum = (inner_w - min_name_w).max(0);
    let raw_fixed_sum: i32 = fixed_cols.iter().map(|c| c.2).sum();
    if raw_fixed_sum > max_fixed_sum && raw_fixed_sum > 0 {
        for c in &mut fixed_cols {
            c.2 = (c.2 as i64 * max_fixed_sum as i64 / raw_fixed_sum as i64) as i32;
        }
    }
    let fixed_sum: i32 = fixed_cols.iter().map(|c| c.2).sum();
    let name_w = (inner_w - fixed_sum).max(0);

    // Header row
    surf.fill_rect(x, y, inner_w, hdr_h, pal.nav);
    surf.fill_rect(x, y + hdr_h - s(1).max(1), inner_w, s(1).max(1), pal.gold_line);
    let hdr_base_y = text.optical_baseline_y(y, hdr_h, 11.5, scale, FontRole::UiBold);
    let cols_all: Vec<(&str, &str, i32, bool)> = std::iter::once(("name", i18n::tr("Name"), name_w, false))
        .chain(fixed_cols.iter().copied())
        .collect();
    let mut cx = x;
    for &(ckey, clbl, cw, right_align) in &cols_all {
        let mut lbl = clbl.to_string();
        if st.list_sort_col == ckey {
            lbl.push_str(if st.list_sort_desc { " ▾" } else { " ▴" });
        }
        let el_lbl = text.elide_right(&lbl, (cw - s(10)).max(12), 11.5, scale, FontRole::UiBold);
        let tw = text.measure_width(&el_lbl, 11.5, scale, FontRole::UiBold);
        let tx = if right_align {
            (cx + cw - s(8) - tw).max(cx + s(4))
        } else {
            cx + s(8)
        };
        surf.draw_text(
            text,
            tx,
            hdr_base_y,
            cx + cw - s(4),
            &el_lbl,
            11.5,
            scale,
            FontRole::UiBold,
            pal.text_dim,
        );
        surf.fill_rect(cx + cw - 1, y, 1, hdr_h - 1, pal.line);
        hits.push(HitRect {
            x: cx,
            y,
            w: cw,
            h: hdr_h,
            cursor: CursorKind::Pointer,
            action: HitAction::ListHeader(ckey.to_string()),
        });
        cx += cw;
    }

    let body_y = y + hdr_h;
    let body_h = (h - hdr_h).max(1);
    let clip = ClipRect::rect(x, body_y, inner_w, body_h);
    let total_h = (st.visible_cache.len() as i32) * row_h;
    st.grid_max_scroll = (total_h - body_h).max(0);
    st.grid_scroll = st.grid_scroll.clamp(0, st.grid_max_scroll);
    st.grid_view_h = body_h;
    st.grid_row_stride = row_h;
    st.grid_row_h = row_h;
    st.grid_top_margin = 0;

    if st.visible_cache.is_empty() {
        let (asc, _, _) = text.line_metrics(14.0, scale, FontRole::UiRegular);
        let msg = i18n::tr("No games here.");
        let lw = text.measure_width(msg, 14.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x + (inner_w - lw) / 2,
            body_y + s(40) + asc,
            x + inner_w - s(20),
            msg,
            14.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        return;
    }

    let (r_asc, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let ic_px = s(20);

    let first_row = (st.grid_scroll / row_h).max(0) as usize;
    let max_rows = (body_h / row_h + 2) as usize;

    for row_idx in first_row..(first_row + max_rows).min(st.visible_cache.len()) {
        let gi = st.visible_cache[row_idx];
        let g = &st.scan.games[gi];
        let ry = body_y + (row_idx as i32) * row_h - st.grid_scroll;
        if ry + row_h <= body_y || ry >= body_y + body_h {
            continue;
        }
        let sel = st.selected_id.as_deref() == Some(g.id.as_str());
        let hov = st.hover_tile.as_deref() == Some(g.id.as_str());
        let bg = if sel {
            pal.accent
        } else if hov {
            pal.nav_hover
        } else if row_idx % 2 == 1 {
            pal.panel
        } else {
            pal.window
        };
        let fill_y0 = ry.max(body_y);
        let fill_y1 = (ry + row_h).min(body_y + body_h);
        surf.fill_rect(x, fill_y0, inner_w, fill_y1 - fill_y0, bg);

        let name_fg = if sel {
            (255, 255, 255)
        } else if !g.installed || !g.available {
            pal.text_faint
        } else {
            pal.text
        };
        let dim_fg = if sel {
            (255, 255, 255)
        } else if !g.installed || !g.available {
            pal.text_faint
        } else {
            pal.text_dim
        };
        let state_fg = if sel {
            (255, 255, 255)
        } else if g.running {
            pal.running
        } else {
            name_fg
        };

        // Small 20x20 icon or initials square
        let ix = x + s(6);
        let iy = ry + (row_h - ic_px) / 2;
        let mut drew_ic = false;
        if let Some(p) = g.covers.icon.as_ref().or(g.covers.portrait.as_ref()) {
            let mode = if g.covers.icon.is_some() {
                CoverMode::Fit
            } else {
                CoverMode::Crop
            };
            if let Some(im) = covers.get(p, ic_px as u32, ic_px as u32, mode, st.sync_covers) {
                blit_image_clipped(
                    surf,
                    im,
                    ix + (ic_px - im.w as i32) / 2,
                    iy + (ic_px - im.h as i32) / 2,
                    clip,
                );
                drew_ic = true;
            }
        }
        if !drew_ic && iy >= body_y && iy + ic_px <= body_y + body_h {
            surf.fill_rect(ix, iy, ic_px, ic_px, pal.tile_a);
            let ini = initials(&g.name);
            let iw = text.measure_width(&ini, 8.5, scale, FontRole::UiBold);
            let ini_base = text.optical_baseline_y(iy, ic_px, 8.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                ix + (ic_px - iw) / 2,
                ini_base,
                ix + ic_px,
                &ini,
                8.5,
                scale,
                FontRole::UiBold,
                (255, 255, 255),
            );
        }

        let base_y = text.optical_baseline_y(ry, row_h, 12.0, scale, FontRole::UiRegular);
        if base_y - r_asc >= body_y && base_y <= body_y + body_h {
            let name_max_x = x + name_w - s(4);
            let name_tx = ix + ic_px + s(8);
            if name_max_x - name_tx > s(8) {
                let el_name = text.elide_right(&g.name, (name_max_x - name_tx).max(0), 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    name_tx,
                    base_y,
                    name_max_x,
                    &el_name,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    name_fg,
                );
            }
            let mut ccx = x + name_w;
            let vals = [
                (i18n::tr_dyn(g.source_list_label()).into_owned(), dim_fg, false, fixed_cols[0].2),
                (i18n::tr_dyn(g.state_list_label()).into_owned(), state_fg, false, fixed_cols[1].2),
                (store::fmt_size(g.size), dim_fg, true, fixed_cols[2].2),
                (
                    if g.last_played > 0 {
                        store::fmt_date(g.last_played)
                    } else if g.is_installed() {
                        i18n::tr("Never").to_lowercase()
                    } else {
                        String::new()
                    },
                    dim_fg,
                    false,
                    fixed_cols[3].2,
                ),
                (store::fmt_playtime_list(g.playtime), dim_fg, true, fixed_cols[4].2),
            ];
            for (val, col_fg, ralign, cw) in vals {
                let el_val = text.elide_right(&val, (cw - s(10)).max(12), 12.0, scale, FontRole::UiRegular);
                let tw = text.measure_width(&el_val, 12.0, scale, FontRole::UiRegular);
                let tx = if ralign {
                    (ccx + cw - s(8) - tw).max(ccx + s(4))
                } else {
                    ccx + s(8)
                };
                surf.draw_text(
                    text,
                    tx,
                    base_y,
                    ccx + cw - s(4),
                    &el_val,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    col_fg,
                );
                ccx += cw;
            }
        }

        hits.push(HitRect {
            x,
            y: fill_y0,
            w: inner_w,
            h: fill_y1 - fill_y0,
            cursor: CursorKind::Pointer,
            action: HitAction::ListRow(g.id.clone()),
        });
    }

    draw_scrollbar(
        surf,
        x + w - sb_w,
        body_y,
        sb_w,
        body_h,
        st.grid_scroll,
        st.grid_max_scroll,
        total_h,
        pal,
        scale,
        hits,
        true,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_panel(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    covers: &mut CoverLoader,
    st: &mut AppState,
    pal: &EsportsPalette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let sb_w = s(SCROLLBAR_W);
    let inner_w_area = (w - sb_w).max(1);
    surf.fill_rect(x, y, w, h, pal.panel);
    let clip = ClipRect::rect(x, y, inner_w_area, h);

    let Some(g) = st.selected_game().cloned() else {
        st.panel_max_scroll = 0;
        st.panel_scroll = 0;
        return;
    };
    let prof = st.profile_of(&g.id);
    let plan: LaunchPlan = library::build_plan(&g, &prof, &st.links);
    let pending_apply = g.source == "steam" && !g.appid.is_empty() && st.pending_steam.contains(&g.appid);

    let pad = s(18);
    let cx = x + pad;
    let cw = inner_w_area - pad * 2;
    let mut py = y + pad - st.panel_scroll;
    let start_y = py;

    // 1. Hero Banner (210px tall, BR 18px chamfer, gold bottom line)
    let hero_h = s(210);
    let hero_cut = s(18).max(2);
    let hero_src = g
        .covers
        .hero
        .as_ref()
        .or(g.covers.header.as_ref())
        .or(g.covers.portrait.as_ref());
    let mut drew_hero = false;
    if let Some(hp) = hero_src {
        if let Some(him) = covers.get(hp, cw as u32, hero_h as u32, CoverMode::Crop, st.sync_covers) {
            blit_chamfer_image(surf, him, cx, py, cx, py, cw, hero_h, hero_cut, ChamferCorners::BR, clip);
            drew_hero = true;
        }
    }
    if !drew_hero {
        fill_carbon_weave(surf, (cx, py, cw, hero_h), scale, pal, clip.intersect(ClipRect::rect(cx, py, cw, hero_h)));
        // Cut BR triangle with panel background
        for yr in (hero_h - hero_cut)..hero_h {
            let cut_w = hero_cut - (hero_h - 1 - yr);
            let gy = py + yr;
            if gy >= clip.y0 && gy < clip.y1 {
                surf.fill_rect(cx + cw - cut_w, gy, cut_w, 1, pal.panel);
            }
        }
    }
    blend_chamfer_shade_v(surf, cx, py, cw, hero_h, hero_cut, ChamferCorners::BR, 0, 10, 200, clip);

    // Logo or uppercase bold title on Hero
    let mut drew_logo = false;
    if let Some(ref lp) = g.covers.logo {
        let lw = ((cw as f32) * 0.6).round() as u32;
        let lh = s(80) as u32;
        if let Some(lim) = covers.get(lp, lw, lh, CoverMode::Fit, st.sync_covers) {
            let lx = cx + s(18);
            let ly = py + hero_h - s(16) - lim.h as i32;
            blit_chamfer_image(surf, lim, lx, ly, cx, py, cw, hero_h, hero_cut, ChamferCorners::BR, clip);
            drew_logo = true;
        }
    }
    if !drew_logo {
        let up = g.name.to_uppercase();
        let (asc, _, lh) = text.line_metrics(22.0, scale, FontRole::UiBold);
        let el = text.elide_right(&up, cw - s(36), 22.0, scale, FontRole::UiBold);
        let ty = py + hero_h - s(16) - lh + asc;
        if ty - asc >= clip.y0 && ty <= clip.y1 {
            draw_spaced_text(
                surf,
                text,
                cx + s(18),
                ty,
                cx + cw - s(18),
                &el,
                22.0,
                scale,
                FontRole::UiBold,
                s(2),
                (255, 255, 255),
            );
        }
    }
    // Gold line along hero bottom
    let gl_h = s(2).max(1);
    let gl_y = py + hero_h - gl_h;
    if gl_y >= clip.y0 && gl_y + gl_h <= clip.y1 {
        surf.fill_rect(cx, gl_y, cw - hero_cut, gl_h, pal.gold_line);
    }
    py += hero_h + s(14);

    // 2. Big Gold PLAY / APPLY & PLAY / INSTALL button + Favourite button
    let play_h = s(52);
    let fav_lbl = i18n::tr("Favourite");
    let fav_w = (text.measure_width(fav_lbl, 12.0, scale, FontRole::UiRegular) + s(24))
        .clamp(s(84), cw / 3);
    let play_w = cw - fav_w - s(10);
    let (play_mode, play_label) = if g.running {
        ("running", i18n::tr("Running").to_uppercase())
    } else if g.installing {
        let l = match g.progress {
            Some(pr) => format!("{} {} %", i18n::tr("Installing").to_uppercase(), (pr * 100.0) as i32),
            None => i18n::tr("Installing").to_uppercase(),
        };
        ("off", l)
    } else if !g.installed && g.source == "steam" {
        ("install", i18n::tr("Install").to_uppercase())
    } else if g.needs_setup {
        ("setup", i18n::tr("SET UP").to_string())
    } else if !g.available {
        ("off", i18n::tr("NOT AVAILABLE").to_string())
    } else if pending_apply {
        ("play", i18n::tr("APPLY & PLAY").to_string())
    } else {
        ("play", i18n::tr("Play").to_uppercase())
    };
    let play_cut = s(14).max(2);
    let play_fg = match play_mode {
        "running" => {
            fill_chamfer_rect(surf, cx, py, play_w, play_h, play_cut, ChamferCorners::TL_BR, pal.running, clip);
            (0x06, 0x14, 0x0c)
        }
        "off" => {
            fill_chamfer_rect(surf, cx, py, play_w, play_h, play_cut, ChamferCorners::TL_BR, pal.line, clip);
            pal.text_faint
        }
        _ => {
            let top = if st.hover_play { pal.play_hover } else { pal.play_top };
            fill_chamfer_grad_v(surf, cx, py, play_w, play_h, play_cut, ChamferCorners::TL_BR, top, pal.play_bottom, clip);
            pal.gold_text
        }
    };
    let show_icon = matches!(play_mode, "play" | "running");
    let p_ic_sz = s(24);
    let p_iw = if show_icon { p_ic_sz + s(10) } else { 0 };
    let avail_pw = (play_w - p_iw - s(20)).max(s(60));
    let mut p_fs = 17.0f32;
    let mut p_sp = s(2).max(1);
    let mut p_tw = measure_spaced_text(text, &play_label, p_fs, scale, FontRole::UiBold, p_sp);
    if p_tw > avail_pw {
        p_sp = s(1).max(1);
        p_tw = measure_spaced_text(text, &play_label, p_fs, scale, FontRole::UiBold, p_sp);
    }
    while p_fs > 11.5 && p_tw > avail_pw {
        p_fs -= 0.5;
        p_tw = measure_spaced_text(text, &play_label, p_fs, scale, FontRole::UiBold, p_sp);
    }
    if p_tw > avail_pw {
        p_sp = 0;
        p_tw = measure_spaced_text(text, &play_label, p_fs, scale, FontRole::UiBold, p_sp);
    }
    let (p_asc, _, _) = text.line_metrics(p_fs, scale, FontRole::UiBold);
    let px_start = cx + ((play_w - p_tw - p_iw) / 2).max(s(8));
    if show_icon {
        draw_ui_icon(
            surf,
            UiIcon::Play,
            px_start,
            py + (play_h - p_ic_sz) / 2,
            p_ic_sz,
            play_fg,
            scale,
            clip,
        );
    }
    let p_base = text.optical_baseline_y(py, play_h, p_fs, scale, FontRole::UiBold);
    if p_base - p_asc >= clip.y0 && p_base <= clip.y1 {
        draw_spaced_text(
            surf,
            text,
            px_start + p_iw,
            p_base,
            cx + play_w - s(8),
            &play_label,
            p_fs,
            scale,
            FontRole::UiBold,
            p_sp,
            play_fg,
        );
    }
    if py + play_h > y && py < y + h {
        hits.push(HitRect {
            x: cx,
            y: py.max(y),
            w: play_w,
            h: (py + play_h).min(y + h) - py.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::PlayBtn,
        });
    }

    let fav_h = s(32);
    let fav_y = py + (play_h - fav_h) / 2;
    let fav_x = cx + play_w + s(10);
    draw_styled_button(
        surf,
        text,
        fav_x,
        fav_y,
        fav_w,
        fav_h,
        fav_lbl,
        ButtonVisual {
            checked: prof.favourite,
            enabled: true,
            hovered: st.hover_target == HoverTarget::FavToggle,
            pressed: st.is_pressed(|a| matches!(a, HitAction::FavToggle)),
            ..Default::default()
        },
        pal,
        scale,
        clip,
    );
    if fav_y + fav_h > y && fav_y < y + h {
        hits.push(HitRect {
            x: fav_x,
            y: fav_y.max(y),
            w: fav_w,
            h: (fav_y + fav_h).min(y + h) - fav_y.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::FavToggle,
        });
    }
    py += play_h + s(12);

    // 3. Play note (amber)
    let mut notes = plan.notes.clone();
    if pending_apply {
        notes.retain(|n| !n.contains("Use Game Library settings for this game"));
    }
    let (n_asc, _, n_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    if !notes.is_empty() {
        let joined = notes
            .iter()
            .map(|n| i18n::tr_dyn(n).into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        let nlines = wrap_lines(text, &joined, cw, 12.0, scale, FontRole::UiRegular, 4);
        for ln in &nlines {
            if py >= clip.y0 && py + n_lh <= clip.y1 {
                surf.draw_text(text, cx, py + n_asc, cx + cw, ln, 12.0, scale, FontRole::UiRegular, pal.note);
            }
            py += n_lh + s(2);
        }
        py += s(8);
    }

    // 4. R23 Pending Steam notice + "Close Steam and apply" button
    if pending_apply && st.scan.steam.running {
        let btn_lbl = i18n::tr("Close Steam and apply");
        let bw = (text.measure_width(btn_lbl, 12.0, scale, FontRole::UiRegular) + s(24)).min(cw / 2);
        let bh = s(30);
        let msg = i18n::tr("The performance overlay and per-game settings apply after Steam is closed once.");
        let mlines = wrap_lines(text, msg, (cw - bw - s(10)).max(s(120)), 12.0, scale, FontRole::UiRegular, 3);
        let mh = ((mlines.len() as i32) * (n_lh + s(2))).max(bh);
        for (i, ln) in mlines.iter().enumerate() {
            let ly = py + (i as i32) * (n_lh + s(2));
            if ly >= clip.y0 && ly + n_lh <= clip.y1 {
                surf.draw_text(text, cx, ly + n_asc, cx + cw - bw - s(8), ln, 12.0, scale, FontRole::UiRegular, pal.note);
            }
        }
        let bx = cx + cw - bw;
        draw_styled_button(
            surf,
            text,
            bx,
            py,
            bw,
            bh,
            btn_lbl,
            ButtonVisual {
                enabled: true,
                hovered: st.hover_target == HoverTarget::PendingApplyBtn,
                pressed: st.is_pressed(|a| matches!(a, HitAction::PendingApplyBtn)),
                ..Default::default()
            },
            pal,
            scale,
            clip,
        );
        if py + bh > y && py < y + h {
            hits.push(HitRect {
                x: bx,
                y: py.max(y),
                w: bw,
                h: (py + bh).min(y + h) - py.max(y),
                cursor: CursorKind::Pointer,
                action: HitAction::PendingApplyBtn,
            });
        }
        py += mh + s(12);
    }

    // 4b. What the last start applied, and what failed (never silently swallowed).
    py = draw_launch_status(surf, text, st, &g.id, pal, scale, cx, cw, py, clip);

    // Easy mode: three profile cards, the overlay row and the "Will apply on Play" bar.
    if st.is_easy() {
        py = draw_easy_performance(surf, text, st, &g, &prof, pal, scale, cx, cw, py, clip, (y, h), hits);
        py = draw_stats_row(surf, text, &g, pal, scale, cx, cw, py, clip);
        py = draw_easy_utilities(
            surf,
            text,
            &g,
            &prof,
            pal,
            scale,
            cx,
            cw,
            py,
            clip,
            (y, h),
            &st.hover_target,
            hits,
        );
        finish_panel(surf, st, pal, scale, x, y, w, h, sb_w, py + pad, start_y, hits);
        return;
    }

    // Overwatch: the automatic prebake (Advanced has no chip bar: one line instead).
    py = draw_prebake_line(surf, text, st, &g, pal, scale, cx, cw, py, clip);

    // 5. Stats Row: PLAY TIME | LAST PLAYED | TWO WEEKS (Steam) | SIZE
    py = draw_stats_row(surf, text, &g, pal, scale, cx, cw, py, clip);

    // 6. Card 1 — PERFORMANCE
    let perf_lbls = [
        i18n::tr("Game Mode"),
        i18n::tr("CPUs for the game"),
        i18n::tr("Frame cap"),
        "V-Sync",
        i18n::tr("Performance overlay"),
        i18n::tr("Preset at start"),
    ];
    let max_plbl = perf_lbls
        .iter()
        .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let lbl_col_w = (max_plbl + s(16)).clamp(s(134), (cw - s(170)).max(s(134)));
    let val_x = cx + s(16) + lbl_col_w;
    let val_w = cw - s(32) - lbl_col_w;
    let row_h = s(29);
    let row_sp = s(8);
    let (_, _, h12_lh) = text.line_metrics(12.0, scale, FontRole::UiBold);
    let (r12_asc, _, r12_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    let head_h = mode_head_h(text, scale);
    let perf_card_h = s(12) + head_h + s(10) + 6 * (row_h + row_sp) + s(22) + s(12);
    draw_esports_card(surf, cx, py, cw, perf_card_h, scale, pal, true, clip);

    let mut cy_c = py + s(12);
    let perf_head = i18n::tr("Performance").to_uppercase();
    draw_section_heading(surf, text, cx + s(16), cy_c, UiIcon::Gauge, &perf_head, pal, scale, clip);
    draw_mode_pill(surf, text, &st.settings.ui_mode, cx + cw - s(16), cy_c, pal, scale, clip, (y, h), hits);
    cy_c += head_h + s(10);

    // Row 1: Game Mode segmented (Default | On | Off)
    if cy_c >= clip.y0 && cy_c + row_h <= clip.y1 {
        let gm_el = text.elide_right(perf_lbls[0], (val_x - cx - s(24)).max(40), 12.0, scale, FontRole::UiRegular);
        let row_base = text.optical_baseline_y(cy_c, row_h, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            cx + s(16),
            row_base,
            val_x - s(8),
            &gm_el,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    let gm_w3 = val_w / 3;
    let gm_ws = [gm_w3, gm_w3, val_w - gm_w3 * 2];
    let gm_items = [
        ("default", i18n::tr("Default")),
        ("on", i18n::tr("On")),
        ("off", i18n::tr("Off")),
    ];
    draw_segmented(
        surf,
        text,
        val_x,
        cy_c,
        &gm_ws,
        row_h,
        &gm_items,
        &prof.game_mode,
        true,
        pal,
        scale,
        clip,
        |v, rx, ry, rw, rh| {
            if ry + rh > y && ry < y + h {
                hits.push(HitRect {
                    x: rx,
                    y: ry.max(y),
                    w: rw,
                    h: (ry + rh).min(y + h) - ry.max(y),
                    cursor: CursorKind::Pointer,
                    action: HitAction::GmSeg(v.to_string()),
                });
            }
        },
    );
    cy_c += row_h + row_sp;

    // Row 2: CPUs for the game
    if cy_c >= clip.y0 && cy_c + row_h <= clip.y1 {
        let cpu_l_el = text.elide_right(perf_lbls[1], (val_x - cx - s(24)).max(40), 12.0, scale, FontRole::UiRegular);
        let row_base = text.optical_baseline_y(cy_c, row_h, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            cx + s(16),
            row_base,
            val_x - s(8),
            &cpu_l_el,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    let cpu_lbl = cpu_mode_display_label(
        &prof.cpu_mode,
        st.links.cpu_mode.as_deref(),
        is_nfua_sched_active(),
    );
    draw_combo_box(surf, text, val_x, cy_c, val_w, row_h, &cpu_lbl, true, pal, scale, clip);
    if cy_c + row_h > y && cy_c < y + h {
        hits.push(HitRect {
            x: val_x,
            y: cy_c.max(y),
            w: val_w,
            h: (cy_c + row_h).min(y + h) - cy_c.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::CpuCombo(val_x, cy_c + row_h),
        });
    }
    cy_c += row_h + row_sp;

    // Row 3: Frame cap spinbox
    if cy_c >= clip.y0 && cy_c + row_h <= clip.y1 {
        let fc_el = text.elide_right(perf_lbls[2], (val_x - cx - s(24)).max(40), 12.0, scale, FontRole::UiRegular);
        let row_base = text.optical_baseline_y(cy_c, row_h, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            cx + s(16),
            row_base,
            val_x - s(8),
            &fc_el,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    let fps_txt = if prof.fps_cap == FPS_AUTO {
        match st.refresh_hz {
            Some(hz) => format!("{} ({} FPS)", i18n::tr("Hz - 3"), enforce::auto_cap(hz)),
            None => i18n::tr("Hz - 3").into(),
        }
    } else if prof.fps_cap <= 0 {
        i18n::tr("No cap").into()
    } else {
        format!("{} FPS", prof.fps_cap)
    };
    let spin_btn_w = s(22);
    st.fps_rect = (val_x, cy_c, val_w, row_h);
    draw_spinbox(surf, text, val_x, cy_c, val_w, row_h, spin_btn_w, &fps_txt, pal, scale, clip);
    if cy_c + row_h > y && cy_c < y + h {
        let half_h = row_h / 2;
        hits.push(HitRect {
            x: val_x + val_w - spin_btn_w,
            y: cy_c.max(y),
            w: spin_btn_w,
            h: (cy_c + half_h).min(y + h) - cy_c.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::FpsUp,
        });
        hits.push(HitRect {
            x: val_x + val_w - spin_btn_w,
            y: (cy_c + half_h).max(y),
            w: spin_btn_w,
            h: (cy_c + row_h).min(y + h) - (cy_c + half_h).max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::FpsDown,
        });
        hits.push(HitRect {
            x: val_x,
            y: cy_c.max(y),
            w: val_w - spin_btn_w,
            h: (cy_c + row_h).min(y + h) - cy_c.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::FpsField,
        });
    }
    cy_c += row_h + row_sp;

    // Row 3b: V-Sync segmented (Default | On | Off)
    if cy_c >= clip.y0 && cy_c + row_h <= clip.y1 {
        let row_base = text.optical_baseline_y(cy_c, row_h, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            cx + s(16),
            row_base,
            val_x - s(8),
            i18n::tr("V-Sync"),
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    let vs_w3 = val_w / 3;
    let vs_ws = [vs_w3, vs_w3, val_w - vs_w3 * 2];
    draw_segmented(
        surf,
        text,
        val_x,
        cy_c,
        &vs_ws,
        row_h,
        &gm_items,
        &prof.vsync,
        true,
        pal,
        scale,
        clip,
        |v, rx, ry, rw, rh| push_hit(hits, rx, ry, rw, rh, (y, h), HitAction::VsyncSeg(v.to_string())),
    );
    cy_c += row_h + row_sp;

    // Row 4: Performance overlay
    if cy_c >= clip.y0 && cy_c + row_h <= clip.y1 {
        let po_el = text.elide_right(perf_lbls[4], (val_x - cx - s(24)).max(40), 12.0, scale, FontRole::UiRegular);
        let row_base = text.optical_baseline_y(cy_c, row_h, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            cx + s(16),
            row_base,
            val_x - s(8),
            &po_el,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    let hud_lbl = if prof.hud == "default" {
        match st.links.hud.as_deref() {
            Some(hname) => format!("{} ({})", i18n::tr("Leave as it is"), i18n::tr_dyn(hname)),
            None => i18n::tr("Leave as it is").into(),
        }
    } else {
        HUD_MODES
            .iter()
            .find(|(k, _)| *k == prof.hud)
            .map(|(_, t)| i18n::tr(t).to_string())
            .unwrap_or_else(|| prof.hud.clone())
    };
    draw_combo_box(surf, text, val_x, cy_c, val_w, row_h, &hud_lbl, true, pal, scale, clip);
    if cy_c + row_h > y && cy_c < y + h {
        hits.push(HitRect {
            x: val_x,
            y: cy_c.max(y),
            w: val_w,
            h: (cy_c + row_h).min(y + h) - cy_c.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::HudCombo(val_x, cy_c + row_h),
        });
    }
    cy_c += row_h + row_sp;

    // Row 5: Preset at start
    if cy_c >= clip.y0 && cy_c + row_h <= clip.y1 {
        let ps_el = text.elide_right(perf_lbls[5], (val_x - cx - s(24)).max(40), 12.0, scale, FontRole::UiRegular);
        let row_base = text.optical_baseline_y(cy_c, row_h, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            cx + s(16),
            row_base,
            val_x - s(8),
            &ps_el,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    let preset_lbl = if prof.preset.is_empty() {
        i18n::tr("None").into()
    } else {
        st.links
            .presets
            .iter()
            .find(|p| p.id == prof.preset)
            .map(|p| i18n::tr_dyn(&p.name).into_owned())
            .unwrap_or_else(|| i18n::tr_dyn(&prof.preset).into_owned())
    };
    draw_combo_box(surf, text, val_x, cy_c, val_w, row_h, &preset_lbl, true, pal, scale, clip);
    if cy_c + row_h > y && cy_c < y + h {
        hits.push(HitRect {
            x: val_x,
            y: cy_c.max(y),
            w: val_w,
            h: (cy_c + row_h).min(y + h) - cy_c.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::PresetCombo(val_x, cy_c + row_h),
        });
    }
    cy_c += row_h + row_sp;

    // Row 6: Restore checkbox
    let cb_sz = s(16);
    draw_checkbox(surf, cx + s(16), cy_c + s(2), cb_sz, prof.restore_after, pal, scale, clip);
    if cy_c >= clip.y0 && cy_c + s(22) <= clip.y1 {
        let res_lbl = i18n::tr("Put everything back when the game quits");
        let res_el = text.elide_right(res_lbl, (cw - s(40) - cb_sz).max(60), 12.0, scale, FontRole::UiRegular);
        let cb_base = text.optical_baseline_y(cy_c + s(2), cb_sz, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            cx + s(16) + cb_sz + s(8),
            cb_base,
            cx + cw - s(16),
            &res_el,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    if cy_c + s(24) > y && cy_c < y + h {
        hits.push(HitRect {
            x: cx + s(16),
            y: cy_c.max(y),
            w: cw - s(32),
            h: (cy_c + s(24)).min(y + h) - cy_c.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::RestoreToggle,
        });
    }
    py += perf_card_h + s(14);

    // 7. Card 2 — LAUNCH
    let is_steam = g.source == "steam";
    let adv_h = if st.advanced_open {
        let mut ah = s(10) + s(24) + s(8);
        if g.source == "steam" || g.source == "shortcut" {
            ah += row_h + s(8);
        }
        if plan.launch_option.is_some() {
            ah += row_h + s(46);
        }
        ah += row_h + s(8);
        ah
    } else {
        0
    };
    let launch_card_h = s(14)
        + h12_lh
        + s(10)
        + r12_lh
        + s(10)
        + if is_steam { s(24) + s(8) + r12_lh + s(10) } else { 0 }
        + s(24)
        + adv_h
        + s(16);
    draw_esports_card(surf, cx, py, cw, launch_card_h, scale, pal, true, clip);

    let mut ly = py + s(14);
    let launch_head = i18n::tr("Launch").to_uppercase();
    draw_section_heading(surf, text, cx + s(16), ly, UiIcon::Rocket, &launch_head, pal, scale, clip);
    ly += h12_lh + s(10);

    let starts_with = if g.source == "steam" || g.source == "shortcut" {
        "Steam".to_string()
    } else if !g.launcher.is_empty() {
        std::path::Path::new(&g.launcher)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&g.launcher)
            .to_string()
    } else if !g.exe.is_empty() {
        std::path::Path::new(&g.exe)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&g.exe)
            .to_string()
    } else {
        i18n::tr("Not set up yet").into()
    };
    let sw_lbl = i18n::tr("Starts with");
    let sw_w = text.measure_width(sw_lbl, 12.0, scale, FontRole::UiRegular);
    let sw_val_x = (cx + s(16) + sw_w + s(12)).max(cx + s(96));
    if ly >= clip.y0 && ly + r12_lh <= clip.y1 {
        surf.draw_text(text, cx + s(16), ly + r12_asc, sw_val_x - s(6), sw_lbl, 12.0, scale, FontRole::UiRegular, pal.text);
        let el = text.elide_right(&starts_with, (cx + cw - s(16) - sw_val_x).max(40), 12.0, scale, FontRole::UiRegular);
        surf.draw_text(text, sw_val_x, ly + r12_asc, cx + cw - s(16), &el, 12.0, scale, FontRole::UiRegular, pal.text);
    }
    ly += r12_lh + s(10);

    if is_steam {
        let on = prof.steam_option == "on"
            || (prof.steam_option == "default"
                && (st.settings.steam_options_all || library::has_wrapper(&g)));
        draw_checkbox(surf, cx + s(16), ly + s(2), cb_sz, on, pal, scale, clip);
        if ly >= clip.y0 && ly + s(22) <= clip.y1 {
            let use_lbl = i18n::tr("Use Game Library settings for this game");
            let use_el = text.elide_right(use_lbl, (cw - s(40) - cb_sz).max(60), 12.0, scale, FontRole::UiRegular);
            let cb_base = text.optical_baseline_y(ly + s(2), cb_sz, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                cx + s(16) + cb_sz + s(6),
                cb_base,
                cx + cw - s(16),
                &use_el,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }
        if ly + s(24) > y && ly < y + h {
            hits.push(HitRect {
                x: cx + s(16),
                y: ly.max(y),
                w: cw - s(32),
                h: (ly + s(24)).min(y + h) - ly.max(y),
                cursor: CursorKind::Pointer,
                action: HitAction::SteamOptToggle,
            });
        }
        ly += s(24) + s(8);

        let kept = st
            .steam_records
            .iter()
            .any(|(k, r)| r.old.as_deref().is_some_and(|o| !o.is_empty()) && k.ends_with(&format!(":{}", g.appid)));
        let st_line = if library::has_wrapper(&g) {
            if kept {
                i18n::tr("Steam: set up ✓ · your own options kept")
            } else {
                i18n::tr("Steam: set up ✓")
            }
        } else if on && st.scan.steam.running {
            i18n::tr("Steam: set up as soon as Steam closes")
        } else if on {
            i18n::tr("Steam: being set up")
        } else if !g.launch_options.is_empty() {
            i18n::tr("Steam: not set up · its own options are used")
        } else {
            i18n::tr("Steam: not set up")
        };
        if ly >= clip.y0 && ly + r12_lh <= clip.y1 {
            let st_el = text.elide_right(st_line, cw - s(32), 12.0, scale, FontRole::UiRegular);
            surf.draw_text(text, cx + s(16), ly + r12_asc, cx + cw - s(16), &st_el, 12.0, scale, FontRole::UiRegular, pal.text_dim);
        }
        ly += r12_lh + s(10);
    }

    // ▸ Advanced toggle
    let adv_lbl = if st.advanced_open {
        i18n::tr("▾ Advanced")
    } else {
        i18n::tr("▸ Advanced")
    };
    let adv_w = text.measure_width(adv_lbl, 12.0, scale, FontRole::UiRegular) + s(16);
    if ly >= clip.y0 && ly + s(22) <= clip.y1 {
        surf.draw_text(text, cx + s(16), ly + r12_asc, cx + s(16) + adv_w, adv_lbl, 12.0, scale, FontRole::UiRegular, pal.text);
    }
    if ly + s(24) > y && ly < y + h {
        hits.push(HitRect {
            x: cx + s(14),
            y: ly.max(y),
            w: adv_w.max(s(110)),
            h: (ly + s(24)).min(y + h) - ly.max(y),
            cursor: CursorKind::Pointer,
            action: HitAction::AdvToggle,
        });
    }
    ly += s(24);

    if st.advanced_open {
        ly += s(8);
        let prog_txt = if g.source == "steam" || g.source == "shortcut" {
            g.launch.get(1).cloned().unwrap_or_else(|| "steam".into())
        } else if !g.launcher.is_empty() {
            g.launcher.clone()
        } else {
            g.exe.clone()
        };
        if ly >= clip.y0 && ly + r12_lh <= clip.y1 {
            let pr_lbl = i18n::tr("Program");
            let pr_el = text.elide_right(pr_lbl, (val_x - cx - s(24)).max(40), 12.0, scale, FontRole::UiRegular);
            surf.draw_text(text, cx + s(16), ly + r12_asc, val_x - s(8), &pr_el, 12.0, scale, FontRole::UiRegular, pal.text);
            let el = text.elide_right(&prog_txt, val_w, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(text, val_x, ly + r12_asc, cx + cw - s(16), &el, 11.5, scale, FontRole::UiRegular, pal.text_dim);
        }
        ly += s(24) + s(8);

        if g.source == "steam" || g.source == "shortcut" {
            if ly >= clip.y0 && ly + row_h <= clip.y1 {
                let slo_lbl = i18n::tr("Steam launch options");
                let slo_el = text.elide_right(slo_lbl, (val_x - cx - s(24)).max(40), 12.0, scale, FontRole::UiRegular);
                let row_base = text.optical_baseline_y(ly, row_h, 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    cx + s(16),
                    row_base,
                    val_x - s(8),
                    &slo_el,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            draw_text_input(
                surf,
                text,
                val_x,
                ly,
                val_w,
                row_h,
                &g.launch_options,
                None,
                i18n::tr("none"),
                false,
                false,
                pal,
                scale,
                clip,
            );
            ly += row_h + s(8);
        }
        if let Some(ref lo) = plan.launch_option {
            if ly >= clip.y0 && ly + row_h <= clip.y1 {
                let wg_lbl = i18n::tr("With the Game Library");
                let wg_el = text.elide_right(wg_lbl, (val_x - cx - s(24)).max(40), 12.0, scale, FontRole::UiRegular);
                let row_base = text.optical_baseline_y(ly, row_h, 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    cx + s(16),
                    row_base,
                    val_x - s(8),
                    &wg_el,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            let copy_lbl = i18n::tr("Copy");
            let copy_w = (text.measure_width(copy_lbl, 11.5, scale, FontRole::UiRegular) + s(32))
                .max(s(78))
                .min((val_w - s(48)).max(s(40)));
            let field_w = (val_w - copy_w - s(6)).max(s(24));
            draw_text_input(surf, text, val_x, ly, field_w, row_h, lo, None, "", false, false, pal, scale, clip);
            draw_icon_button(
                surf,
                text,
                val_x + field_w + s(6),
                ly,
                copy_w,
                row_h,
                UiIcon::Copy,
                copy_lbl,
                true,
                pal,
                scale,
                clip,
            );
            if ly + row_h > y && ly < y + h {
                hits.push(HitRect {
                    x: val_x + field_w + s(6),
                    y: ly.max(y),
                    w: copy_w,
                    h: (ly + row_h).min(y + h) - ly.max(y),
                    cursor: CursorKind::Pointer,
                    action: HitAction::CopyWrapBtn,
                });
            }
            ly += row_h + s(6);
            let note_lines = wrap_lines(
                text,
                i18n::tr("Steam starts its games itself: this line in a game's Steam launch options lets the Game Library's settings reach it."),
                cw - s(32),
                11.0,
                scale,
                FontRole::UiRegular,
                2,
            );
            let (sasc, _, slh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
            for ln in &note_lines {
                if ly >= clip.y0 && ly + slh <= clip.y1 {
                    surf.draw_text(text, cx + s(16), ly + sasc, cx + cw - s(16), ln, 11.0, scale, FontRole::UiRegular, pal.text_dim);
                }
                ly += slh + s(2);
            }
            ly += s(8);
        }

        // Extra environment editable field
        if ly >= clip.y0 && ly + row_h <= clip.y1 {
            let env_lbl = i18n::tr("Extra environment");
            let env_el = text.elide_right(env_lbl, (val_x - cx - s(24)).max(40), 12.0, scale, FontRole::UiRegular);
            let row_base = text.optical_baseline_y(ly, row_h, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                cx + s(16),
                row_base,
                val_x - s(8),
                &env_el,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }
        st.env_rect = (val_x, ly, val_w, row_h);
        draw_text_input(
            surf,
            text,
            val_x,
            ly,
            val_w,
            row_h,
            &st.env_edit_text,
            Some(&st.env_edit),
            i18n::tr("NAME=value NAME2=value"),
            st.focus == FocusField::Env,
            false,
            pal,
            scale,
            clip,
        );
        if ly + row_h > y && ly < y + h {
            hits.push(HitRect {
                x: val_x,
                y: ly.max(y),
                w: val_w,
                h: (ly + row_h).min(y + h) - ly.max(y),
                cursor: CursorKind::Text,
                action: HitAction::EnvField,
            });
        }
    }
    py += launch_card_h + s(14);

    // 8. Card 3 — PROTON AND PREFIX
    let is32 = g.arch.as_deref() == Some("32-bit");
    let has_fixes = !g.fixes.is_empty() || g.sandboxed;
    // 4 Tool buttons: Game folder | Open prefix | Wine settings | Logs (balanced wrap)
    let avail_w = (cw - s(32)).max(s(40));
    let tool_specs = [
        ("folder", i18n::tr("Game folder"), UiIcon::Folder, !g.folder.is_empty() && g.available),
        ("prefix", i18n::tr("Open prefix"), UiIcon::Folder, !g.prefix.is_empty()),
        ("winecfg", i18n::tr("Wine settings"), UiIcon::Wrench, !g.prefix.is_empty() && !g.compat.is_empty()),
        ("logs", i18n::tr("Logs"), UiIcon::Document, true),
    ];
    let tb_h = s(28);
    let tb_gap = s(6);
    let min_ws: Vec<i32> = tool_specs
        .iter()
        .map(|(_, tlbl, _, _)| (text.measure_width(tlbl, 11.5, scale, FontRole::UiRegular) + s(34)).min(avail_w))
        .collect();
    let one_row_need: i32 = min_ws.iter().sum::<i32>() + tb_gap * (tool_specs.len() as i32 - 1);
    let balanced_2_fits = min_ws[0] + min_ws[1] + tb_gap <= avail_w
        && min_ws[2] + min_ws[3] + tb_gap <= avail_w;
    let tool_row_ranges: Vec<Vec<(usize, i32)>> = if one_row_need <= avail_w {
        let extra = (avail_w - one_row_need).max(0);
        let n = tool_specs.len() as i32;
        vec![(0..4)
            .map(|i| (i, min_ws[i] + extra / n + if i == 0 { extra % n } else { 0 }))
            .collect()]
    } else if balanced_2_fits {
        let mut rows = Vec::with_capacity(2);
        for pair in [[0usize, 1usize], [2usize, 3usize]] {
            let row_min = min_ws[pair[0]] + min_ws[pair[1]] + tb_gap;
            let extra = (avail_w - row_min).max(0);
            rows.push(vec![
                (pair[0], min_ws[pair[0]] + extra / 2 + extra % 2),
                (pair[1], min_ws[pair[1]] + extra / 2),
            ]);
        }
        rows
    } else {
        let mut rows: Vec<Vec<(usize, i32)>> = vec![Vec::new()];
        let mut rx = 0i32;
        for (idx, &bw) in min_ws.iter().enumerate() {
            if rx > 0 && rx + bw > avail_w {
                rows.push(Vec::new());
                rx = 0;
            }
            rows.last_mut().unwrap().push((idx, bw));
            rx += bw + tb_gap;
        }
        rows
    };
    let tool_rows = tool_row_ranges.len().max(1) as i32;
    let tools_h = tool_rows * tb_h + (tool_rows - 1) * tb_gap + s(10);
    let pfx_card_h = s(14)
        + h12_lh
        + s(12)
        + s(24)
        + s(24)
        + if has_fixes { s(24) } else { 0 }
        + tools_h
        + if is32 { s(48) } else { 0 }
        + s(16);
    draw_esports_card(surf, cx, py, cw, pfx_card_h, scale, pal, true, clip);

    let mut ry = py + s(14);
    draw_section_heading(surf, text, cx + s(16), ry, UiIcon::Wrench, i18n::tr("PROTON AND PREFIX"), pal, scale, clip);
    ry += h12_lh + s(12);

    let pfx_lbls = ["Proton", i18n::tr("Prefix"), i18n::tr("Fixes")];
    let pfx_col_w = pfx_lbls
        .iter()
        .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let pfx_val_x = cx + s(16) + pfx_col_w.max(s(58)) + s(12);
    let pfx_val_w = (cx + cw - s(16) - pfx_val_x).max(60);

    let tool_disp = {
        let base = if !g.tool.is_empty() {
            g.tool.clone()
        } else if g.tool_why == "native" {
            i18n::tr("Native (Linux)").into()
        } else {
            i18n::tr("Not known yet").into()
        };
        if !g.tool_why.is_empty() && g.tool_why != "native" {
            format!("{base} · {}", i18n::tr_dyn(&g.tool_why))
        } else {
            base
        }
    };
    if ry >= clip.y0 && ry + r12_lh <= clip.y1 {
        surf.draw_text(text, cx + s(16), ry + r12_asc, pfx_val_x - s(6), "Proton", 12.0, scale, FontRole::UiRegular, pal.text);
        let el = text.elide_right(&tool_disp, pfx_val_w, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(text, pfx_val_x, ry + r12_asc, cx + cw - s(16), &el, 12.0, scale, FontRole::UiRegular, pal.text);
    }
    ry += s(24);

    let pfx_disp = if g.prefix.is_empty() { i18n::tr("None") } else { g.prefix.as_str() };
    if ry >= clip.y0 && ry + r12_lh <= clip.y1 {
        surf.draw_text(text, cx + s(16), ry + r12_asc, pfx_val_x - s(6), pfx_lbls[1], 12.0, scale, FontRole::UiRegular, pal.text);
        let el = text.elide_right(pfx_disp, pfx_val_w, 11.5, scale, FontRole::UiRegular);
        surf.draw_text(text, pfx_val_x, ry + r12_asc, cx + cw - s(16), &el, 11.5, scale, FontRole::UiRegular, pal.text_dim);
    }
    ry += s(24);

    if has_fixes {
        let mut ftxt = g.fixes.join(", ");
        if g.sandboxed {
            if !ftxt.is_empty() {
                ftxt.push_str(" · ");
            }
            ftxt.push_str(i18n::tr("runs in a sandbox (bwrap)"));
        }
        if ry >= clip.y0 && ry + r12_lh <= clip.y1 {
            surf.draw_text(text, cx + s(16), ry + r12_asc, pfx_val_x - s(6), pfx_lbls[2], 12.0, scale, FontRole::UiRegular, pal.text);
            let el = text.elide_right(&ftxt, pfx_val_w, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(text, pfx_val_x, ry + r12_asc, cx + cw - s(16), &el, 11.5, scale, FontRole::UiRegular, pal.text_dim);
        }
        ry += s(24);
    }

    // 4 Tool buttons: Game folder | Open prefix | Wine settings | Logs (balanced wrap)
    for (r_idx, row) in tool_row_ranges.iter().enumerate() {
        if r_idx > 0 {
            ry += tb_h + tb_gap;
        }
        let mut bx = cx + s(16);
        for &(idx, bw) in row {
            let (tkey, tlbl, tic, enabled) = tool_specs[idx];
            draw_icon_button(surf, text, bx, ry, bw, tb_h, tic, tlbl, enabled, pal, scale, clip);
            if enabled && ry + tb_h > y && ry < y + h {
                hits.push(HitRect {
                    x: bx,
                    y: ry.max(y),
                    w: bw,
                    h: (ry + tb_h).min(y + h) - ry.max(y),
                    cursor: CursorKind::Pointer,
                    action: HitAction::ToolBtn(tkey.to_string()),
                });
            }
            bx += bw + tb_gap;
        }
    }
    ry += tb_h + s(10);

    if is32 {
        let checked = plan.wow64_set || prof.wow64 == "on";
        draw_checkbox(surf, cx + s(16), ry, cb_sz, checked, pal, scale, clip);
        if ry >= clip.y0 && ry + s(22) <= clip.y1 {
            let w64_lbl = i18n::tr("Run in 64-bit mode (so the overlay works)");
            let w64_el = text.elide_right(w64_lbl, (cw - s(40) - cb_sz).max(60), 12.0, scale, FontRole::UiRegular);
            let cb_base = text.optical_baseline_y(ry, cb_sz, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                cx + s(16) + cb_sz + s(6),
                cb_base,
                cx + cw - s(16),
                &w64_el,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }
        if ry + s(22) > y && ry < y + h {
            hits.push(HitRect {
                x: cx + s(16),
                y: ry.max(y),
                w: cw - s(32),
                h: (ry + s(22)).min(y + h) - ry.max(y),
                cursor: CursorKind::Pointer,
                action: HitAction::Wow64Toggle,
            });
        }
        ry += s(22);
        let wn = if plan.wow64_set {
            i18n::tr("32-bit game: runs in 64-bit mode so the overlay works.").into()
        } else if plan.wow64_why.is_empty() {
            i18n::tr("runs as it is").into()
        } else {
            i18n::tr_dyn(&plan.wow64_why).into_owned()
        };
        let (sasc, _, slh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        if ry >= clip.y0 && ry + slh <= clip.y1 {
            let wn_el = text.elide_right(&wn, cw - s(32), 11.0, scale, FontRole::UiRegular);
            surf.draw_text(text, cx + s(16), ry + sasc, cx + cw - s(16), &wn_el, 11.0, scale, FontRole::UiRegular, pal.text_dim);
        }
    }
    py += pfx_card_h + s(14);

    // 9. Bottom utility row: Choose cover… | Hide | Uninstall…
    let bh = s(30);
    let hide_lbl = if prof.hidden { i18n::tr("Unhide") } else { i18n::tr("Hide") };
    let can_uninst = (g.source == "steam" && g.installed && g.available) || g.source == "local";
    let mut specs: Vec<(&str, bool, bool, bool, HitAction)> = vec![
        (i18n::tr("Choose cover…"), false, true, st.hover_target == HoverTarget::ChooseCoverBtn, HitAction::ChooseCoverBtn),
        (hide_lbl, prof.hidden, true, st.hover_target == HoverTarget::HideToggle, HitAction::HideToggle),
    ];
    if can_uninst {
        specs.push((i18n::tr("Uninstall…"), false, true, st.hover_target == HoverTarget::UninstallBtn, HitAction::UninstallBtn));
    }
    let gap = s(8);
    let min_ws: Vec<i32> = specs
        .iter()
        .map(|(l, _, _, _, _)| text.measure_width(l, 12.0, scale, FontRole::UiRegular) + s(26))
        .collect();
    let total_min: i32 = min_ws.iter().sum::<i32>() + gap * (specs.len() as i32 - 1).max(0);
    let extra_each = if total_min < cw { (cw - total_min) / specs.len() as i32 } else { 0 };
    let rem = if total_min < cw { (cw - total_min) % specs.len() as i32 } else { 0 };
    let mut btx = cx;
    for (idx, ((lbl, checked, enabled, hovered, action), &mw)) in specs.into_iter().zip(min_ws.iter()).enumerate() {
        let bw = mw + extra_each + if idx == 0 { rem } else { 0 };
        let is_danger = matches!(action, HitAction::UninstallBtn);
        draw_styled_button(
            surf,
            text,
            btx,
            py,
            bw,
            bh,
            lbl,
            ButtonVisual {
                checked,
                enabled,
                hovered,
                danger: is_danger,
                ..Default::default()
            },
            pal,
            scale,
            clip,
        );
        push_hit(hits, btx, py, bw, bh, (y, h), action);
        btx += bw + gap;
    }
    py += bh + pad;
    finish_panel(surf, st, pal, scale, x, y, w, h, sb_w, py, start_y, hits);
}

/// Scroll range + the panel's scrollbar. `end_y` is the y below the last widget (with padding).
#[allow(clippy::too_many_arguments)]
fn finish_panel(
    surf: &mut ShmSurface,
    st: &mut AppState,
    pal: &EsportsPalette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    sb_w: i32,
    end_y: i32,
    start_y: i32,
    hits: &mut Vec<HitRect>,
) {
    let pad = ((18.0 * scale).round()) as i32;
    let total_panel_h = (end_y - start_y) + pad;
    st.panel_max_scroll = (total_panel_h - h).max(0);
    st.panel_scroll = st.panel_scroll.clamp(0, st.panel_max_scroll);

    draw_scrollbar(
        surf,
        x + w - sb_w,
        y,
        sb_w,
        h,
        st.panel_scroll,
        st.panel_max_scroll,
        total_panel_h,
        pal,
        scale,
        hits,
        false,
    );
}

/// Crisp elevated N-cell summary bar: PLAY TIME | LAST PLAYED | TWO WEEKS (Steam) | SIZE.
#[allow(clippy::too_many_arguments)]
fn draw_stats_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    g: &Game,
    pal: &EsportsPalette,
    scale: f32,
    cx: i32,
    cw: i32,
    mut py: i32,
    clip: ClipRect,
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let (sl_asc, _, sl_lh) = text.line_metrics(8.5, scale, FontRole::UiBold);
    let (sv_asc, _, sv_lh) = text.line_metrics(13.5, scale, FontRole::UiBold);
    let mut stat_items: Vec<(String, String)> = vec![
        (i18n::tr("PLAY TIME").to_string(), store::fmt_playtime_full(g.playtime)),
        (
            i18n::tr("LAST PLAYED").to_string(),
            if g.last_played > 0 {
                store::fmt_date(g.last_played)
            } else {
                i18n::tr("Never").into()
            },
        ),
    ];
    if g.source == "steam" {
        stat_items.push((i18n::tr("TWO WEEKS").to_string(), store::fmt_playtime_2wks(g.playtime_2wks)));
    }
    stat_items.push((
        i18n::tr("Size").to_uppercase(),
        if g.size > 0 {
            store::fmt_size(g.size)
        } else {
            "-".into()
        },
    ));

    let bar_h = s(56);
    let cut = s(8).max(2);
    fill_chamfer_grad_v(
        surf,
        cx,
        py,
        cw,
        bar_h,
        cut,
        ChamferCorners::TL_BR,
        pal.card_top,
        pal.card,
        clip,
    );
    stroke_chamfer_rect(
        surf,
        cx,
        py,
        cw,
        bar_h,
        cut,
        ChamferCorners::TL_BR,
        s(1).max(1),
        pal.card_border,
        255,
        clip,
    );
    draw_chamfer_top_highlight(
        surf,
        cx,
        py,
        cw,
        bar_h,
        cut,
        ChamferCorners::TL_BR,
        s(1).max(1),
        s(1).max(1),
        (255, 255, 255),
        if pal.dark { 18 } else { 90 },
        clip,
    );

    // Proportional cell widths so long values (e.g. "11841 h 58 min") fit comfortably without elision
    let need_ws: Vec<i32> = stat_items
        .iter()
        .map(|(lbl, val)| {
            let lw = measure_spaced_text(text, lbl, 8.5, scale, FontRole::UiBold, s(1));
            let vw = text.measure_width(val, 13.5, scale, FontRole::UiBold);
            lw.max(vw) + s(22)
        })
        .collect();
    let need_sum: i32 = need_ws.iter().sum();
    let n = stat_items.len().max(1) as i32;
    let mut cell_ws: Vec<i32> = if need_sum <= cw {
        let extra = cw - need_sum;
        let each = extra / n;
        let rem = extra % n;
        need_ws
            .iter()
            .enumerate()
            .map(|(i, &w)| w + each + if i == 0 { rem } else { 0 })
            .collect()
    } else {
        let mut ws = Vec::with_capacity(stat_items.len());
        let mut used = 0;
        for (i, &nw) in need_ws.iter().enumerate() {
            let w = if i + 1 == stat_items.len() {
                (cw - used).max(s(40))
            } else {
                ((nw as i64 * cw as i64) / need_sum.max(1) as i64) as i32
            };
            ws.push(w);
            used += w;
        }
        ws
    };
    let len = cell_ws.len();
    if len > 0 {
        let sum_prev: i32 = cell_ws[..len - 1].iter().sum();
        cell_ws[len - 1] = (cw - sum_prev).max(s(40));
    }

    let block_h = sl_lh + s(4) + sv_lh;
    let ty = py + (bar_h - block_h) / 2;
    let div_pad = s(10);
    let mut sx = cx;
    for (idx, ((lbl, val), &cell_w)) in stat_items.iter().zip(cell_ws.iter()).enumerate() {
        if idx > 0 {
            fill_clipped(
                surf,
                sx,
                py + div_pad,
                s(1).max(1),
                (bar_h - div_pad * 2).max(4),
                pal.line,
                clip,
            );
        }
        let tx = sx + s(12);
        let max_tx = sx + cell_w - s(8);
        if ty >= clip.y0 && ty + block_h <= clip.y1 {
            draw_spaced_text(
                surf,
                text,
                tx,
                ty + sl_asc,
                max_tx,
                lbl,
                8.5,
                scale,
                FontRole::UiBold,
                s(1),
                pal.text_dim,
            );
            let el = text.elide_right(val, (max_tx - tx).max(20), 13.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                tx,
                ty + sl_lh + s(4) + sv_asc,
                max_tx,
                &el,
                13.5,
                scale,
                FontRole::UiBold,
                pal.text,
            );
        }
        sx += cell_w;
    }
    py += bar_h + s(14);
    py
}

/// A hit rect clipped to the panel's visible band `(top, height)`; nothing when scrolled away.
fn push_hit(hits: &mut Vec<HitRect>, x: i32, y: i32, w: i32, h: i32, band: (i32, i32), action: HitAction) {
    let (by, bh) = band;
    if y + h > by && y < by + bh && w > 0 {
        let y0 = y.max(by);
        hits.push(HitRect {
            x,
            y: y0,
            w,
            h: (y + h).min(by + bh) - y0,
            cursor: CursorKind::Pointer,
            action,
        });
    }
}

/// A solid rectangle cut to `clip`.
fn fill_clipped(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, rgb: (u8, u8, u8), clip: ClipRect) {
    let cl = clip.intersect(ClipRect::full(surf));
    let (x0, y0) = (x.max(cl.x0), y.max(cl.y0));
    let (x1, y1) = ((x + w).min(cl.x1), (y + h).min(cl.y1));
    if x0 < x1 && y0 < y1 {
        surf.fill_rect(x0, y0, x1 - x0, y1 - y0, rgb);
    }
}

/// The `[ Easy ] [ Advanced ]` pill, right-aligned at `right`, vertically centred on a
/// section heading drawn at `head_y`.
#[allow(clippy::too_many_arguments)]
fn draw_mode_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    mode: &str,
    right: i32,
    head_y: i32,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
    band: (i32, i32),
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let ph = s(24);
    let items = [("easy", i18n::tr("Easy")), ("advanced", i18n::tr("Advanced"))];
    let ws: Vec<i32> = items
        .iter()
        .map(|(_, l)| text.measure_width(l, 12.0, scale, FontRole::UiBold) + s(26))
        .collect();
    let total: i32 = ws.iter().sum();
    let py = head_y + (s(18) - ph) / 2;
    let cur = if mode == "advanced" { "advanced" } else { "easy" };
    draw_segmented(surf, text, right - total, py, &ws, ph, &items, cur, true, pal, scale, clip, |v, rx, ry, rw, rh| {
        push_hit(hits, rx, ry, rw, rh, band, HitAction::UiModeSeg(v.to_string()));
    });
}

/// Row height of a section heading that carries the mode pill.
fn mode_head_h(text: &mut TextEngine, scale: f32) -> i32 {
    let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiBold);
    lh.max(((21.0 * scale).round()) as i32)
}

/// Lays chips out in rows of `max_w`: `(x offset, row)` per item, the row count and chip height.
fn layout_chips(text: &mut TextEngine, items: &[String], max_w: i32, scale: f32) -> (Vec<(i32, i32)>, i32, i32) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pad = s(5).max(3);
    let sp = s(1).max(1);
    let gap = s(6);
    let (_, _, lh) = text.line_metrics(9.0, scale, FontRole::UiBold);
    let ch = lh + s(2).max(2);
    let mut out = Vec::with_capacity(items.len());
    let (mut x, mut row) = (0, 0);
    for it in items {
        let w = measure_spaced_text(text, it, 9.0, scale, FontRole::UiBold, sp) + pad * 2;
        if x > 0 && x + w > max_w {
            x = 0;
            row += 1;
        }
        out.push((x, row));
        x += w + gap;
    }
    let rows = if items.is_empty() { 0 } else { row + 1 };
    (out, rows, ch)
}

/// The last start's result for this game: a red-edged warning box when a setting was not
/// applied, otherwise one quiet line with what was applied.
#[allow(clippy::too_many_arguments)]
fn draw_launch_status(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &AppState,
    gid: &str,
    pal: &EsportsPalette,
    scale: f32,
    cx: i32,
    cw: i32,
    mut py: i32,
    clip: ClipRect,
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let Some(ls) = st.launch_status.get(gid) else {
        return py;
    };
    let (a11, _, l11) = text.line_metrics(11.0, scale, FontRole::UiRegular);
    if ls.warnings.is_empty() {
        if ls.applied.is_empty() {
            return py;
        }
        let applied_tr: Vec<String> = ls.applied.iter().map(|it| tr_plan_item(it)).collect();
        let line = format!("{}: {}", i18n::tr("Last start: not every setting was applied").split(':').next().unwrap_or("Last start"), applied_tr.join(" · "));
        let el = text.elide_right(&line, cw, 11.0, scale, FontRole::UiRegular);
        if py >= clip.y0 && py + l11 <= clip.y1 {
            surf.draw_text(text, cx, py + a11, cx + cw, &el, 11.0, scale, FontRole::UiRegular, pal.text_dim);
        }
        return py + l11 + s(12);
    }
    let (ab, _, lb) = text.line_metrics(12.0, scale, FontRole::UiBold);
    let inner = cw - s(28);
    let mut lines: Vec<String> = Vec::new();
    for w in &ls.warnings {
        let wt = i18n::tr_dyn(w);
        lines.extend(wrap_lines(text, &wt, inner, 11.0, scale, FontRole::UiRegular, 3));
    }
    lines.truncate(8);
    let box_h = s(10) + lb + s(4) + (lines.len() as i32) * (l11 + s(2)) + s(10);
    let cut = s(8).max(2);
    let b = s(1).max(1);
    fill_chamfer_rect(surf, cx, py, cw, box_h, cut, ChamferCorners::TL_BR, pal.card, clip);
    stroke_chamfer_rect(surf, cx, py, cw, box_h, cut, ChamferCorners::TL_BR, b, pal.danger, 255, clip);
    fill_clipped(surf, cx + b, py + cut, s(4).max(2), box_h - cut * 2, pal.danger, clip);
    let tx = cx + s(16);
    let mut ly = py + s(10);
    if ly >= clip.y0 && ly + lb <= clip.y1 {
        let warn_hdr = i18n::tr("Last start: not every setting was applied");
        let wh_el = text.elide_right(warn_hdr, (cw - s(24)).max(60), 12.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            tx,
            ly + ab,
            cx + cw - s(8),
            &wh_el,
            12.0,
            scale,
            FontRole::UiBold,
            pal.danger,
        );
    }
    ly += lb + s(4);
    for ln in &lines {
        if ly >= clip.y0 && ly + l11 <= clip.y1 {
            surf.draw_text(text, tx, ly + a11, cx + cw - s(8), ln, 11.0, scale, FontRole::UiRegular, pal.text);
        }
        ly += l11 + s(2);
    }
    py += box_h + s(12);
    py
}

/// Easy mode's PERFORMANCE card: mode pill, three profile cards, the overlay row and the
/// read-only "Will apply on Play" checklist. Returns the y below the card.
#[allow(clippy::too_many_arguments)]
fn draw_easy_performance(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &AppState,
    g: &Game,
    prof: &GameProfile,
    pal: &EsportsPalette,
    scale: f32,
    cx: i32,
    cw: i32,
    py: i32,
    clip: ClipRect,
    band: (i32, i32),
    hits: &mut Vec<HitRect>,
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let head_h = mode_head_h(text, scale);
    let ix = cx + s(16);
    let iw = cw - s(32);
    let card_h = s(58);
    let card_gap = s(8);
    let row_h = s(29);
    let (b14, _, l14) = text.line_metrics(14.0, scale, FontRole::UiBold);
    let (a11, _, l11) = text.line_metrics(11.0, scale, FontRole::UiRegular);
    let (a12, _, l12) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let (a9, _, l9) = text.line_metrics(9.0, scale, FontRole::UiBold);

    let chosen = enforce::easy_profile_of(prof);
    let raw_items = enforce::checklist(prof, st.refresh_hz);
    let mut items: Vec<String> = raw_items.iter().map(|it| tr_plan_item(it)).collect();
    // Overwatch's automatic prebake leads the bar: green, or amber when GE-Proton is missing.
    let prebake = recipes::play_item(g, st.ge_installed);
    if let Some((it, _)) = prebake {
        items.insert(0, tr_plan_item(it));
    }
    let (chip_pos, chip_rows, chip_h) = layout_chips(text, &items, iw, scale);
    let perf_default = {
        let d = GameProfile::default();
        prof.game_mode == d.game_mode
            && prof.cpu_mode == d.cpu_mode
            && prof.fps_cap == d.fps_cap
            && prof.vsync == d.vsync
            && prof.preset == d.preset
    };
    let custom_note = if chosen.is_none() && !perf_default {
        wrap_lines(
            text,
            i18n::tr("Custom settings from Advanced mode are in use. Pick a profile to replace them."),
            iw,
            11.0,
            scale,
            FontRole::UiRegular,
            2,
        )
    } else if chosen.is_none() {
        wrap_lines(text, i18n::tr("Pick a profile: one click sets everything for this game."), iw, 11.0, scale, FontRole::UiRegular, 2)
    } else {
        Vec::new()
    };
    let note_h = if custom_note.is_empty() { 0 } else { (custom_note.len() as i32) * (l11 + s(2)) + s(6) };
    let bar_body_h = if chip_rows == 0 { l11 } else { chip_rows * (chip_h + s(6)) - s(6) };
    let total_h = s(14)
        + head_h
        + s(12)
        + note_h
        + 3 * card_h
        + 2 * card_gap
        + s(14)
        + row_h
        + s(14)
        + l9
        + s(8)
        + bar_body_h
        + s(16);
    draw_esports_card(surf, cx, py, cw, total_h, scale, pal, true, clip);

    let mut cy = py + s(14);
    let perf_head = i18n::tr("Performance").to_uppercase();
    draw_section_heading(surf, text, ix, cy, UiIcon::Gauge, &perf_head, pal, scale, clip);
    draw_mode_pill(surf, text, &st.settings.ui_mode, cx + cw - s(16), cy, pal, scale, clip, band, hits);
    cy += head_h + s(12);

    // Profile cards with crisp active clarity: left accent stripe + tinted surface + ACTIVE micro-pill.
    let held = match &st.pressed {
        Some(HitRect { action: HitAction::EasyProfile(id), .. }) => Some(id.as_str()),
        _ => None,
    };
    let cut = s(8).max(2);
    for &(id, title, sub) in enforce::EASY_PROFILES {
        let sel = chosen == Some(id);
        let hov = st.hover_target == HoverTarget::EasyProfile(id.to_string());
        let bw = if sel { s(2).max(2) } else { s(1).max(1) };

        if held == Some(id) {
            fill_chamfer_rect(surf, ix, cy, iw, card_h, cut, ChamferCorners::TL_BR, pal.hover_tile, clip);
        } else if sel {
            let tint_top = lerp_rgb(pal.card_top, pal.accent, if pal.dark { 0.22 } else { 0.14 });
            let tint_bot = lerp_rgb(pal.card, pal.accent, if pal.dark { 0.10 } else { 0.08 });
            fill_chamfer_grad_v(surf, ix, cy, iw, card_h, cut, ChamferCorners::TL_BR, tint_top, tint_bot, clip);
            draw_chamfer_top_highlight(
                surf,
                ix,
                cy,
                iw,
                card_h,
                cut,
                ChamferCorners::TL_BR,
                bw,
                s(1).max(1),
                (255, 255, 255),
                if pal.dark { 28 } else { 110 },
                clip,
            );
        } else if hov {
            fill_chamfer_grad_v(
                surf,
                ix,
                cy,
                iw,
                card_h,
                cut,
                ChamferCorners::TL_BR,
                pal.card_top,
                pal.card,
                clip,
            );
        } else {
            fill_chamfer_rect(surf, ix, cy, iw, card_h, cut, ChamferCorners::TL_BR, pal.field, clip);
        }

        let border_col = if sel {
            pal.glow
        } else if hov {
            lerp_rgb(pal.card_border, pal.hover_tile, 0.65)
        } else {
            pal.card_border
        };
        stroke_chamfer_rect(
            surf,
            ix,
            cy,
            iw,
            card_h,
            cut,
            ChamferCorners::TL_BR,
            bw,
            border_col,
            255,
            clip,
        );
        if sel {
            fill_chamfer_left_stripe(
                surf,
                ix,
                cy,
                iw,
                card_h,
                cut,
                ChamferCorners::TL_BR,
                bw,
                s(4).max(3),
                pal.glow,
                clip,
            );
        }

        // Right column: crisp ACTIVE micro-pill on the chosen card.
        let mut right = ix + iw - s(12);
        if sel {
            let lbl = i18n::tr("ACTIVE");
            let dot_r = (2.4 * scale).max(2.0);
            let pill_pad_x = s(8);
            let pill_pad_y = s(4);
            let sp_px = s(1).max(1);
            let tw = measure_spaced_text(text, lbl, 9.0, scale, FontRole::UiBold, sp_px);
            let dot_zone = s(10);
            let pw = pill_pad_x * 2 + dot_zone + tw;
            let ph = l9 + pill_pad_y * 2;
            let px = right - pw;
            let p_y = cy + (card_h - ph) / 2;
            let p_cut = s(4).max(2);
            let p_top = lerp_rgb(pal.accent_text_bg, (255, 255, 255), 0.10);
            let p_bot = lerp_rgb(pal.accent_text_bg, (0, 0, 0), 0.12);
            let p_brd = lerp_rgb(pal.accent_text_bg, pal.glow, 0.55);
            fill_chamfer_grad_v(surf, px, p_y, pw, ph, p_cut, ChamferCorners::TL_BR, p_top, p_bot, clip);
            stroke_chamfer_rect(surf, px, p_y, pw, ph, p_cut, ChamferCorners::TL_BR, s(1).max(1), p_brd, 255, clip);
            draw_filled_circle_aa(surf, px + pill_pad_x + s(3), p_y + ph / 2, dot_r, pal.running, 255, clip);
            if p_y >= clip.y0 && p_y + ph <= clip.y1 {
                let cap_base = text.optical_baseline_y(p_y, ph, 9.0, scale, FontRole::UiBold);
                draw_spaced_text(
                    surf,
                    text,
                    px + pill_pad_x + dot_zone,
                    cap_base,
                    px + pw - pill_pad_x + s(2),
                    lbl,
                    9.0,
                    scale,
                    FontRole::UiBold,
                    sp_px,
                    pal.seg_on_text,
                );
            }
            right = px - s(10);
        }
        let tx = ix + s(16);
        let tr_title = i18n::tr(title);
        let tr_sub = i18n::tr(sub);
        let block = l14 + s(3) + l11;
        let ty = cy + (card_h - block) / 2;
        if ty >= clip.y0 && ty + block <= clip.y1 {
            surf.draw_text(
                text,
                tx,
                ty + b14,
                right,
                tr_title,
                14.0,
                scale,
                FontRole::UiBold,
                if sel || hov { pal.text } else { lerp_rgb(pal.text, pal.text_dim, 0.12) },
            );
            // Smooth shows its live cap: the refresh rate minus 3.
            if id == "smooth" {
                if let Some(hz) = st.refresh_hz {
                    let tw = text.measure_width(tr_title, 14.0, scale, FontRole::UiBold);
                    let live = format!("{} FPS · {hz} Hz", enforce::auto_cap(hz));
                    let live_x = tx + tw + s(10);
                    if live_x + s(30) < right {
                        let live_el = text.elide_right(&live, right - live_x, 12.0, scale, FontRole::UiBold);
                        surf.draw_text(
                            text,
                            live_x,
                            ty + b14,
                            right,
                            &live_el,
                            12.0,
                            scale,
                            FontRole::UiBold,
                            if sel { pal.glow } else { pal.accent },
                        );
                    }
                }
            }
            let el = text.elide_right(tr_sub, (right - tx).max(40), 11.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                tx,
                ty + l14 + s(3) + a11,
                right,
                &el,
                11.0,
                scale,
                FontRole::UiRegular,
                if sel { lerp_rgb(pal.text, pal.text_dim, 0.25) } else { pal.text_dim },
            );
        }
        push_hit(hits, ix, cy, iw, card_h, band, HitAction::EasyProfile(id.to_string()));
        cy += card_h + card_gap;
    }
    cy -= card_gap;
    // Render custom_note BELOW the 3 Easy-mode profile cards so clicking a card never
    // yanks the cards upward out from under the cursor.
    if !custom_note.is_empty() {
        cy += s(6);
        for ln in &custom_note {
            if cy >= clip.y0 && cy + l11 <= clip.y1 {
                surf.draw_text(text, ix, cy + a11, ix + iw, ln, 11.0, scale, FontRole::UiRegular, pal.note);
            }
            cy += l11 + s(2);
        }
    }
    cy += s(14);

    // FPS Overlay: Off | Minimal | Full.
    let fps_ov_lbl = i18n::tr("FPS Overlay");
    let lbl_w = (text.measure_width(fps_ov_lbl, 12.0, scale, FontRole::UiRegular) + s(14))
        .clamp(s(110), iw / 2);
    if cy >= clip.y0 && cy + row_h <= clip.y1 {
        let lbl_el = text.elide_right(fps_ov_lbl, (lbl_w - s(8)).max(40), 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            ix,
            cy + (row_h - l12) / 2 + a12,
            ix + lbl_w - s(8),
            &lbl_el,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    let sw = iw - lbl_w;
    let w3 = sw / 3;
    let ws = [w3, w3, sw - w3 * 2];
    let hud_pairs: Vec<(&str, &str)> = enforce::EASY_HUD
        .iter()
        .map(|&(v, lbl)| (v, i18n::tr(lbl)))
        .collect();
    draw_segmented(surf, text, ix + lbl_w, cy, &ws, row_h, &hud_pairs, &prof.hud, true, pal, scale, clip, |v, rx, ry, rw, rh| {
        push_hit(hits, rx, ry, rw, rh, band, HitAction::EasyHud(v.to_string()));
    });
    cy += row_h + s(14);

    // Live enforcement bar.
    if cy >= clip.y0 && cy + l9 <= clip.y1 {
        draw_spaced_text(
            surf,
            text,
            ix,
            cy + a9,
            ix + iw,
            i18n::tr("WILL APPLY ON PLAY"),
            9.0,
            scale,
            FontRole::UiBold,
            s(1).max(1),
            pal.text_dim,
        );
    }
    cy += l9 + s(8);
    if items.is_empty() {
        if cy >= clip.y0 && cy + l11 <= clip.y1 {
            let nothing_lbl = i18n::tr("Nothing extra: the game starts with its own settings.");
            let nothing_el = text.elide_right(nothing_lbl, iw, 11.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                ix,
                cy + a11,
                ix + iw,
                &nothing_el,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }
    } else {
        let steam_off = g.source == "steam"
            && !library::has_wrapper(g)
            && prof.steam_option == "off";
        for (i, (it, &(ox, row))) in items.iter().zip(chip_pos.iter()).enumerate() {
            let (fg, bg, border) = if let Some((_, missing)) = prebake.filter(|_| i == 0) {
                let c = if missing { pal.note } else { pal.running };
                (c, pal.card, Some(c))
            } else if steam_off {
                (pal.text_faint, pal.card, Some(pal.line))
            } else {
                (pal.chip_text, pal.chip, Some(pal.card_border))
            };
            draw_chip(surf, text, ix + ox, cy + row * (chip_h + s(6)), it, fg, bg, border, scale, clip);
        }
    }
    py + total_h + s(14)
}

/// A GE-Proton in Steam's compatibilitytools.d (read once per library scan).
fn ge_proton_installed() -> bool {
    library::find_steam_root().is_some_and(|r| recipes::newest_ge_proton(&r).is_some())
}

/// Advanced mode: Overwatch's automatic prebake as one "Will apply on Play" line, green, or
/// amber with the reason when GE-Proton is not installed. Other games: nothing drawn.
#[allow(clippy::too_many_arguments)]
fn draw_prebake_line(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &AppState,
    g: &Game,
    pal: &EsportsPalette,
    scale: f32,
    cx: i32,
    cw: i32,
    py: i32,
    clip: ClipRect,
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let Some((item, missing)) = recipes::play_item(g, st.ge_installed) else {
        return py;
    };
    let (a11, _, l11) = text.line_metrics(11.0, scale, FontRole::UiBold);
    let mut line = format!("{}: {}", i18n::tr("WILL APPLY ON PLAY"), tr_plan_item(item));
    if missing {
        line.push_str(&format!(" — {}", i18n::tr(recipes::GE_MISSING)));
    }
    let col = if missing { pal.note } else { pal.running };
    let lines = wrap_lines(text, &line, cw, 11.0, scale, FontRole::UiBold, 3);
    let mut y = py;
    for ln in &lines {
        if y >= clip.y0 && y + l11 <= clip.y1 {
            surf.draw_text(text, cx, y + a11, cx + cw, ln, 11.0, scale, FontRole::UiBold, col);
        }
        y += l11 + s(2);
    }
    y + s(10)
}

struct UtilSpec<'a> {
    lbl: &'a str,
    icon: Option<UiIcon>,
    enabled: bool,
    checked: bool,
    hovered: bool,
    action: HitAction,
}

/// Easy mode's balanced utility strip (fits all 5 buttons cleanly on one row at normal widths,
/// and splits evenly without an orphan button when resized very narrow).
#[allow(clippy::too_many_arguments)]
fn draw_easy_utilities(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    g: &Game,
    prof: &GameProfile,
    pal: &EsportsPalette,
    scale: f32,
    cx: i32,
    cw: i32,
    py: i32,
    clip: ClipRect,
    band: (i32, i32),
    hover: &HoverTarget,
    hits: &mut Vec<HitRect>,
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let bh = s(30);
    let gap = s(6);
    let hide_lbl = if prof.hidden { i18n::tr("Unhide") } else { i18n::tr("Hide") };
    let mut specs = vec![
        UtilSpec {
            lbl: i18n::tr("Game folder"),
            icon: Some(UiIcon::Folder),
            enabled: !g.folder.is_empty() && g.available,
            checked: false,
            hovered: *hover == HoverTarget::ToolBtn("folder".into()),
            action: HitAction::ToolBtn("folder".into()),
        },
        UtilSpec {
            lbl: i18n::tr("Logs"),
            icon: Some(UiIcon::Document),
            enabled: true,
            checked: false,
            hovered: *hover == HoverTarget::ToolBtn("logs".into()),
            action: HitAction::ToolBtn("logs".into()),
        },
        UtilSpec {
            lbl: i18n::tr("Choose cover…"),
            icon: None,
            enabled: true,
            checked: false,
            hovered: *hover == HoverTarget::ChooseCoverBtn,
            action: HitAction::ChooseCoverBtn,
        },
        UtilSpec {
            lbl: hide_lbl,
            icon: None,
            enabled: true,
            checked: prof.hidden,
            hovered: *hover == HoverTarget::HideToggle,
            action: HitAction::HideToggle,
        },
    ];
    if (g.source == "steam" && g.installed && g.available) || g.source == "local" {
        specs.push(UtilSpec {
            lbl: i18n::tr("Uninstall…"),
            icon: None,
            enabled: true,
            checked: false,
            hovered: *hover == HoverTarget::UninstallBtn,
            action: HitAction::UninstallBtn,
        });
    }

    let min_ws: Vec<i32> = specs
        .iter()
        .map(|sp| {
            if sp.icon.is_some() {
                text.measure_width(sp.lbl, 11.5, scale, FontRole::UiRegular) + s(32)
            } else {
                text.measure_width(sp.lbl, 11.5, scale, FontRole::UiRegular) + s(20)
            }
        })
        .collect();
    let total_min: i32 = min_ws.iter().sum::<i32>() + gap * (specs.len() as i32 - 1).max(0);

    // Split into balanced rows only if single-row cannot fit
    let two_rows = total_min > cw;
    let split = specs.len().div_ceil(2);
    let mut row_ranges: [std::ops::Range<usize>; 2] = if two_rows {
        [0..split, split..specs.len()]
    } else {
        [0..specs.len(), specs.len()..specs.len()]
    };

    let mut cur_y = py;
    for range in row_ranges.iter_mut() {
        if range.start >= range.end {
            continue;
        }
        let row_cnt = range.len() as i32;
        let row_min: i32 = min_ws[range.clone()].iter().sum::<i32>() + gap * (row_cnt - 1).max(0);
        let extra = (cw - row_min).max(0);
        let add_each = extra / row_cnt.max(1);
        let rem = extra % row_cnt.max(1);
        let mut bx = cx;
        for (idx_in_row, idx) in range.clone().enumerate() {
            let sp = &specs[idx];
            let bw = min_ws[idx] + add_each + if idx_in_row == 0 { rem } else { 0 };
            let is_danger = matches!(sp.action, HitAction::UninstallBtn);
            match sp.icon {
                Some(ic) => draw_icon_button_ex(surf, text, bx, cur_y, bw, bh, ic, sp.lbl, sp.enabled, sp.hovered, pal, scale, clip),
                None => draw_styled_button_sized(
                    surf,
                    text,
                    bx,
                    cur_y,
                    bw,
                    bh,
                    sp.lbl,
                    11.5,
                    ButtonVisual {
                        checked: sp.checked,
                        enabled: sp.enabled,
                        hovered: sp.hovered,
                        danger: is_danger,
                        ..Default::default()
                    },
                    pal,
                    scale,
                    clip,
                ),
            }
            if sp.enabled {
                push_hit(hits, bx, cur_y, bw, bh, band, sp.action.clone());
            }
            bx += bw + gap;
        }
        cur_y += bh + gap;
    }
    cur_y - gap
}


// ---------------------------------------------------------------------------
// Reusable Widget Painters (1:1 Esports look)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_section_heading(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    icon: UiIcon,
    title: &str,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let ic = s(18);
    draw_ui_icon(surf, icon, x, y, ic, pal.gold, scale, clip);
    let (asc, _, lh) = text.line_metrics(12.0, scale, FontRole::UiBold);
    let _ = lh;
    let base = text.optical_baseline_y(y, ic, 12.0, scale, FontRole::UiBold);
    if base - asc >= clip.y0 && base <= clip.y1 {
        draw_spaced_text(
            surf,
            text,
            x + ic + s(8),
            base,
            clip.x1 - s(8),
            title,
            12.0,
            scale,
            FontRole::UiBold,
            s(2),
            pal.text,
        );
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ButtonVisual {
    primary: bool,
    checked: bool,
    enabled: bool,
    hovered: bool,
    pressed: bool,
    danger: bool,
}

#[allow(clippy::too_many_arguments)]
fn draw_icon_button_ex(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    icon: UiIcon,
    label: &str,
    enabled: bool,
    hovered: bool,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let cl = clip.intersect(ClipRect::full(surf));
    let x0 = x.max(cl.x0);
    let y0 = y.max(cl.y0);
    let x1 = (x + w).min(cl.x1);
    let y1 = (y + h).min(cl.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let b = s(1).max(1);
    let (bg_top, bg_bot, border, fg) = if !enabled {
        (pal.card, pal.card, pal.line, pal.text_faint)
    } else if hovered {
        (
            lerp_rgb(pal.card_top, pal.hover_tile, 0.12),
            pal.card,
            lerp_rgb(pal.card_border, pal.hover_tile, 0.65),
            pal.text,
        )
    } else {
        (pal.card_top, pal.card, pal.card_border, pal.text)
    };
    fill_chamfer_grad_v(surf, x, y, w, h, 0, ChamferCorners::NONE, bg_top, bg_bot, cl);
    if x >= cl.x0 && y >= cl.y0 && x + w <= cl.x1 && y + h <= cl.y1 {
        surf.stroke_rect(x, y, w, h, b, border);
    }
    if enabled {
        let sheen_y = y + b;
        let sx0 = (x + b).max(cl.x0);
        let sx1 = (x + w - b).min(cl.x1);
        if sx0 < sx1 && sheen_y >= cl.y0 && sheen_y + b <= cl.y1 {
            surf.blend_rect(sx0, sheen_y, sx1 - sx0, b, (255, 255, 255), if pal.dark { 18 } else { 90 });
        }
    }
    let ic = s(14).min((w - s(8)).max(6)).min((h - s(4)).max(6));
    let (asc, _, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let tw = text.measure_width(label, 11.5, scale, FontRole::UiRegular);
    let btn_clip = cl.intersect(ClipRect::rect(
        x + b,
        y + b,
        (w - 2 * b).max(0),
        (h - 2 * b).max(0),
    ));
    let inner_w = (w - s(12)).max(ic);
    let total = ic + s(5) + tw;
    let sx = if total <= inner_w {
        x + (w - total) / 2
    } else {
        x + s(6)
    };
    draw_ui_icon(surf, icon, sx, y + (h - ic) / 2, ic, fg, scale, btn_clip);
    let base = text.optical_baseline_y(y, h, 11.5, scale, FontRole::UiRegular);
    let text_x = sx + ic + s(5);
    let text_max_x = x + w - s(5);
    if base - asc >= btn_clip.y0 && base <= btn_clip.y1 && text_max_x - text_x >= s(8) {
        let el = text.elide_right(label, text_max_x - text_x, 11.5, scale, FontRole::UiRegular);
        surf.draw_text(text, text_x, base, text_max_x, &el, 11.5, scale, FontRole::UiRegular, fg);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_icon_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    icon: UiIcon,
    label: &str,
    enabled: bool,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    draw_icon_button_ex(surf, text, x, y, w, h, icon, label, enabled, false, pal, scale, clip);
}

#[allow(clippy::too_many_arguments)]
fn draw_styled_button_sized(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    font_size: f32,
    vis: ButtonVisual,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let cl = clip.intersect(ClipRect::full(surf));
    let x0 = x.max(cl.x0);
    let y0 = y.max(cl.y0);
    let x1 = (x + w).min(cl.x1);
    let y1 = (y + h).min(cl.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let b = (1.0 * scale).round().max(1.0) as i32;
    let (bg_top, bg_bot, border, fg, role) = if vis.primary && vis.enabled {
        if vis.pressed {
            (
                lerp_rgb(pal.play_bottom, (0, 0, 0), 0.14),
                lerp_rgb(pal.play_top, (0, 0, 0), 0.18),
                pal.accent,
                pal.gold_text,
                FontRole::UiBold,
            )
        } else {
            (
                if vis.hovered { pal.play_hover } else { pal.play_top },
                pal.play_bottom,
                pal.play_bottom,
                pal.gold_text,
                FontRole::UiBold,
            )
        }
    } else if !vis.enabled {
        (pal.card, pal.card, pal.line, pal.text_faint, FontRole::UiRegular)
    } else if vis.danger {
        if vis.pressed {
            (
                lerp_rgb(pal.card, pal.danger, if pal.dark { 0.36 } else { 0.24 }),
                lerp_rgb(pal.card_top, pal.danger, if pal.dark { 0.28 } else { 0.18 }),
                pal.danger,
                if pal.dark { (0xff, 0xd8, 0xde) } else { pal.danger },
                FontRole::UiBold,
            )
        } else if vis.hovered {
            (
                lerp_rgb(pal.card_top, pal.danger, if pal.dark { 0.28 } else { 0.16 }),
                lerp_rgb(pal.card, pal.danger, if pal.dark { 0.18 } else { 0.10 }),
                pal.danger,
                if pal.dark { (0xff, 0xc8, 0xcf) } else { pal.danger },
                FontRole::UiRegular,
            )
        } else {
            (
                pal.card_top,
                pal.card,
                lerp_rgb(pal.card_border, pal.danger, 0.20),
                lerp_rgb(pal.text, pal.danger, 0.14),
                FontRole::UiRegular,
            )
        }
    } else if vis.pressed {
        (
            lerp_rgb(pal.card, pal.accent, if pal.dark { 0.24 } else { 0.16 }),
            lerp_rgb(pal.card, pal.accent, if pal.dark { 0.14 } else { 0.10 }),
            pal.accent,
            pal.text,
            if vis.checked { FontRole::UiBold } else { FontRole::UiRegular },
        )
    } else if vis.checked {
        (
            lerp_rgb(pal.card_top, pal.accent, 0.20),
            pal.card,
            pal.accent,
            pal.text,
            FontRole::UiBold,
        )
    } else if vis.hovered {
        (
            lerp_rgb(pal.card_top, pal.hover_tile, 0.12),
            pal.card,
            lerp_rgb(pal.card_border, pal.hover_tile, 0.65),
            pal.text,
            FontRole::UiRegular,
        )
    } else {
        (pal.card_top, pal.card, pal.card_border, pal.text, FontRole::UiRegular)
    };
    fill_chamfer_grad_v(surf, x, y, w, h, 0, ChamferCorners::NONE, bg_top, bg_bot, cl);
    if x >= cl.x0 && y >= cl.y0 && x + w <= cl.x1 && y + h <= cl.y1 {
        surf.stroke_rect(x, y, w, h, b, border);
    }
    if vis.enabled && !vis.pressed {
        let sheen_y = y + b;
        let sx0 = (x + b).max(cl.x0);
        let sx1 = (x + w - b).min(cl.x1);
        if sx0 < sx1 && sheen_y >= cl.y0 && sheen_y + b <= cl.y1 {
            let alpha = if vis.primary { 34 } else if pal.dark { 18 } else { 90 };
            surf.blend_rect(sx0, sheen_y, sx1 - sx0, b, (255, 255, 255), alpha);
        }
    }
    if !label.is_empty() {
        let max_tw = (w - 10).max(16);
        let fitted = fit_font_size(text, label, max_tw, font_size, (font_size - 2.5).max(8.5), scale, role);
        let (asc, _, _) = text.line_metrics(fitted, scale, role);
        let el = text.elide_right(label, max_tw, fitted, scale, role);
        let tw = text.measure_width(&el, fitted, scale, role);
        let base = text.optical_baseline_y(y, h, fitted, scale, role);
        if base - asc >= cl.y0 && base <= cl.y1 {
            surf.draw_text(
                text,
                (x + (w - tw) / 2).max(x + 4),
                base,
                x + w - 4,
                &el,
                fitted,
                scale,
                role,
                fg,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_styled_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    vis: ButtonVisual,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    draw_styled_button_sized(surf, text, x, y, w, h, label, 12.0, vis, pal, scale, clip);
}

/// Elevated toolbar dropdown button (`Add a game...`) with dedicated caret zone & zero overlap.
#[allow(clippy::too_many_arguments)]
fn draw_dropdown_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    enabled: bool,
    hovered: bool,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let cl = clip.intersect(ClipRect::full(surf));
    draw_styled_button(
        surf,
        text,
        x,
        y,
        w,
        h,
        "",
        ButtonVisual {
            enabled,
            hovered,
            ..Default::default()
        },
        pal,
        scale,
        clip,
    );
    let caret_zone = s(22);
    let div_x = x + w - caret_zone;
    let div_pad = s(7);
    let b = s(1).max(1);
    fill_clipped(surf, div_x, y + div_pad, b, (h - div_pad * 2).max(2), pal.line, cl);

    let (asc, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let text_area_w = (w - caret_zone - s(6)).max(16);
    let el = text.elide_right(label, text_area_w, 12.0, scale, FontRole::UiRegular);
    let tw = text.measure_width(&el, 12.0, scale, FontRole::UiRegular);
    let tx = x + ((w - caret_zone - tw).max(s(8))) / 2;
    let base = text.optical_baseline_y(y, h, 12.0, scale, FontRole::UiRegular);
    if base - asc >= cl.y0 && base <= cl.y1 {
        surf.draw_text(
            text,
            tx,
            base,
            div_x - s(4),
            &el,
            12.0,
            scale,
            FontRole::UiRegular,
            if enabled { pal.text } else { pal.text_faint },
        );
    }
    draw_caret_tri(
        surf,
        x + w - caret_zone / 2,
        y + h / 2,
        s(3),
        false,
        if enabled { pal.text_dim } else { pal.text_faint },
        cl,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_combo_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    enabled: bool,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let cl = clip.intersect(ClipRect::full(surf));
    let x0 = x.max(cl.x0);
    let y0 = y.max(cl.y0);
    let x1 = (x + w).min(cl.x1);
    let y1 = (y + h).min(cl.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let b = s(1).max(1);
    let bg_top = lerp_rgb(pal.field, pal.card_top, 0.48);
    fill_chamfer_grad_v(surf, x, y, w, h, 0, ChamferCorners::NONE, bg_top, pal.field, cl);
    if x >= cl.x0 && y >= cl.y0 && x + w <= cl.x1 && y + h <= cl.y1 {
        surf.stroke_rect(x, y, w, h, b, pal.field_border);
    }
    if enabled {
        let sheen_y = y + b;
        let sx0 = (x + b).max(cl.x0);
        let sx1 = (x + w - b).min(cl.x1);
        if sx0 < sx1 && sheen_y >= cl.y0 && sheen_y + b <= cl.y1 {
            surf.blend_rect(sx0, sheen_y, sx1 - sx0, b, (255, 255, 255), if pal.dark { 14 } else { 70 });
        }
    }
    let (asc, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let base = text.optical_baseline_y(y, h, 12.0, scale, FontRole::UiRegular);
    if base - asc >= cl.y0 && base <= cl.y1 {
        let el = text.elide_right(label, (w - s(30)).max(12), 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x + s(10),
            base,
            x + w - s(22),
            &el,
            12.0,
            scale,
            FontRole::UiRegular,
            if enabled { pal.field_text } else { pal.text_faint },
        );
    }
    draw_caret_tri(
        surf,
        x + w - s(12),
        y + h / 2,
        s(3),
        false,
        if enabled { pal.text_dim } else { pal.text_faint },
        cl,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_spinbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    btn_w: i32,
    label: &str,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let cl = clip.intersect(ClipRect::full(surf));
    let x0 = x.max(cl.x0);
    let y0 = y.max(cl.y0);
    let x1 = (x + w).min(cl.x1);
    let y1 = (y + h).min(cl.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let b = s(1).max(1);
    surf.fill_rect(x0, y0, x1 - x0, y1 - y0, pal.field);
    let bx = x + w - btn_w;
    if bx < cl.x1 && x + w > cl.x0 {
        surf.fill_rect(bx.max(cl.x0), y0, (x + w).min(cl.x1) - bx.max(cl.x0), y1 - y0, pal.card);
    }
    if x >= cl.x0 && y >= cl.y0 && x + w <= cl.x1 && y + h <= cl.y1 {
        surf.stroke_rect(x, y, w, h, b, pal.field_border);
        surf.fill_rect(bx, y, b, h, pal.field_border);
        surf.fill_rect(bx, y + h / 2, btn_w, b, pal.field_border);
    }
    let (asc, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let base = text.optical_baseline_y(y, h, 12.0, scale, FontRole::UiRegular);
    if base - asc >= cl.y0 && base <= cl.y1 {
        surf.draw_text(
            text,
            x + s(8),
            base,
            bx - s(4),
            label,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.field_text,
        );
    }
    draw_caret_tri(surf, bx + btn_w / 2, y + h / 4, s(4), true, pal.text_dim, cl);
    draw_caret_tri(surf, bx + btn_w / 2, y + (h * 3) / 4, s(4), false, pal.text_dim, cl);
}

#[allow(clippy::too_many_arguments)]
fn draw_text_input(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    value: &str,
    edit: Option<&LineEditState>,
    placeholder: &str,
    focused: bool,
    with_search_icon: bool,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let cl = clip.intersect(ClipRect::full(surf));
    let x0 = x.max(cl.x0);
    let y0 = y.max(cl.y0);
    let x1 = (x + w).min(cl.x1);
    let y1 = (y + h).min(cl.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let b = s(1).max(1);
    surf.fill_rect(x0, y0, x1 - x0, y1 - y0, pal.field);
    if pal.dark {
        let sh_y = y + b;
        let sx0 = (x + b).max(cl.x0);
        let sx1 = (x + w - b).min(cl.x1);
        if sx0 < sx1 && sh_y >= cl.y0 && sh_y + b <= cl.y1 {
            surf.blend_rect(sx0, sh_y, sx1 - sx0, b, (0, 0, 0), 42);
        }
    }
    if x >= cl.x0 && y >= cl.y0 && x + w <= cl.x1 && y + h <= cl.y1 {
        surf.stroke_rect(
            x,
            y,
            w,
            h,
            b,
            if focused { pal.field_border_focus } else { pal.field_border },
        );
    }
    let mut tx = x + s(8);
    if with_search_icon {
        let ic = s(16);
        draw_ui_icon(surf, UiIcon::Search, tx, y + (h - ic) / 2, ic, pal.text_dim, scale, cl);
        tx += ic + s(6);
    }
    let (asc, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let base = text.optical_baseline_y(y, h, 12.0, scale, FontRole::UiRegular);
    let max_x = x + w - if with_search_icon && !value.is_empty() { s(26) } else { s(8) };
    let max_w = (max_x - tx).max(16);
    if base - asc >= cl.y0 && base <= cl.y1 {
        if value.is_empty() {
            surf.draw_text(text, tx, base, max_x, placeholder, 12.0, scale, FontRole::UiRegular, pal.text_dim);
            if focused {
                let caret_x = tx.min(max_x);
                surf.fill_rect(caret_x, y + s(6), s(1).max(1), (h - s(12)).max(2), pal.field_text);
            }
            return;
        }
        let len = value.chars().count();
        let cur = edit.map(|e| e.cursor.min(len)).unwrap_or(len);
        let sel = if focused {
            edit.and_then(|e| e.sel_range(value))
        } else {
            None
        };
        let sx = LineEditState::scroll_x(value, cur, max_w, text, scale);
        // Find the first char visible after sx so left-clipped text never bleeds into padding/icon
        let mut vis_start = 0usize;
        let mut vis_offset = 0i32;
        if sx > 0 {
            for i in 0..len {
                let w_i = text.measure_width(
                    &value[..LineEditState::byte_idx(value, i)],
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                if w_i >= sx {
                    vis_start = i;
                    vis_offset = w_i;
                    break;
                }
            }
        }
        let vis_b = LineEditState::byte_idx(value, vis_start);
        let vis_str = &value[vis_b..];
        if let Some((sel_s, sel_e)) = sel {
            let ss = sel_s.max(vis_start);
            let se = sel_e.max(vis_start);
            let bs = LineEditState::byte_idx(value, ss);
            let be = LineEditState::byte_idx(value, se);
            let pre = &value[vis_b..bs];
            let mid = &value[bs..be];
            let post = &value[be..];
            let w_pre = text.measure_width(pre, 12.0, scale, FontRole::UiRegular);
            let w_mid = text.measure_width(mid, 12.0, scale, FontRole::UiRegular);
            let sel_x0 = (tx + w_pre).min(max_x);
            let sel_w = w_mid.min((max_x - sel_x0).max(0));
            if sel_w > 0 {
                surf.fill_rect(sel_x0, y + s(4), sel_w, (h - s(8)).max(2), pal.accent);
            }
            if !pre.is_empty() {
                surf.draw_text(text, tx, base, max_x, pre, 12.0, scale, FontRole::UiRegular, pal.field_text);
            }
            if !mid.is_empty() && sel_x0 < max_x {
                surf.draw_text(text, sel_x0, base, max_x, mid, 12.0, scale, FontRole::UiRegular, pal.seg_on_text);
            }
            if !post.is_empty() && sel_x0 + w_mid < max_x {
                surf.draw_text(text, sel_x0 + w_mid, base, max_x, post, 12.0, scale, FontRole::UiRegular, pal.field_text);
            }
        } else {
            surf.draw_text(text, tx, base, max_x, vis_str, 12.0, scale, FontRole::UiRegular, pal.field_text);
        }
        if focused {
            let cw = text.measure_width(
                &value[..LineEditState::byte_idx(value, cur)],
                12.0,
                scale,
                FontRole::UiRegular,
            ) - vis_offset;
            let caret_w = s(1).max(1);
            let caret_x = (tx + cw.max(0)).min((max_x - caret_w).max(tx));
            surf.fill_rect(caret_x, y + s(6), caret_w, (h - s(12)).max(2), pal.field_text);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_segmented<F>(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    widths: &[i32],
    h: i32,
    items: &[(&str, &str)],
    current: &str,
    enabled: bool,
    pal: &EsportsPalette,
    scale: f32,
    clip: ClipRect,
    mut on_rect: F,
) where
    F: FnMut(&str, i32, i32, i32, i32),
{
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let total_w: i32 = widths.iter().sum();
    let outer_cut = s(7).max(2);
    let inner_cut = s(5).max(2);
    let b = s(1).max(1);

    fill_chamfer_rect(surf, x, y, total_w, h, outer_cut, ChamferCorners::TL_BR, pal.seg, clip);
    stroke_chamfer_rect(surf, x, y, total_w, h, outer_cut, ChamferCorners::TL_BR, b, pal.field_border, 255, clip);

    let mut sx = x;
    for (idx, (&(val, lbl), &sw)) in items.iter().zip(widths.iter()).enumerate() {
        let on = val == current;
        let prev_on = idx > 0 && items[idx - 1].0 == current;
        if idx > 0 && !on && !prev_on {
            let div_pad = s(7);
            fill_clipped(surf, sx, y + div_pad, b, (h - div_pad * 2).max(2), pal.line, clip);
        }
        if on {
            let corners = ChamferCorners {
                tl: idx == 0,
                tr: false,
                br: idx + 1 == items.len(),
                bl: false,
            };
            let pad = s(2);
            let fill_base = if enabled { pal.accent_text_bg } else { pal.line };
            let fill_top = if enabled { lerp_rgb(fill_base, (255, 255, 255), 0.10) } else { fill_base };
            let fill_bot = if enabled { lerp_rgb(fill_base, (0, 0, 0), 0.12) } else { fill_base };
            fill_chamfer_grad_v(
                surf,
                sx + pad,
                y + pad,
                sw - pad * 2,
                h - pad * 2,
                inner_cut,
                corners,
                fill_top,
                fill_bot,
                clip,
            );
            if enabled {
                draw_chamfer_top_highlight(
                    surf,
                    sx + pad,
                    y + pad,
                    sw - pad * 2,
                    h - pad * 2,
                    inner_cut,
                    corners,
                    0,
                    b,
                    (255, 255, 255),
                    36,
                    clip,
                );
            }
        }
        let fg = if on {
            if enabled { pal.seg_on_text } else { pal.text_faint }
        } else if enabled {
            pal.text_dim
        } else {
            pal.text_faint
        };
        let max_seg_w = (sw - 6).max(12);
        let seg_fs = fit_font_size(text, lbl, max_seg_w, 12.0, 9.0, scale, FontRole::UiBold);
        let (s_asc, _, _) = text.line_metrics(seg_fs, scale, FontRole::UiBold);
        let el_lbl = text.elide_right(lbl, max_seg_w, seg_fs, scale, FontRole::UiBold);
        let tw = text.measure_width(&el_lbl, seg_fs, scale, FontRole::UiBold);
        let base = text.optical_baseline_y(y, h, seg_fs, scale, FontRole::UiBold);
        if base - s_asc >= clip.y0 && base <= clip.y1 {
            surf.draw_text(
                text,
                (sx + (sw - tw) / 2).max(sx + 2),
                base,
                sx + sw - 2,
                &el_lbl,
                seg_fs,
                scale,
                FontRole::UiBold,
                fg,
            );
        }
        on_rect(val, sx, y, sw, h);
        sx += sw;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_scrollbar(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scroll: i32,
    max_scroll: i32,
    content_h: i32,
    pal: &EsportsPalette,
    scale: f32,
    hits: &mut Vec<HitRect>,
    is_grid: bool,
) {
    if max_scroll <= 0 || content_h <= h {
        return;
    }
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let min_thumb = VScrollbar::min_thumb_px(w, h).max(s(32).min(h.max(1)));
    let min_hit_w = (16.0 * scale).round().max(16.0) as i32;
    let Some(sb) = VScrollbar::compute(x, y, w, h, h, content_h, scroll, min_thumb, min_hit_w) else {
        return;
    };
    let track = if pal.dark { pal.nav } else { pal.line };
    let thumb_col = if pal.dark { (0x4b, 0x55, 0x63) } else { (0x9c, 0xa3, 0xaf) };
    surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, track);
    let pad = s(2);
    surf.fill_rect(
        sb.track_x + pad,
        sb.thumb_y + pad,
        (sb.track_w - pad * 2).max(2),
        (sb.thumb_h - pad * 2).max(8),
        thumb_col,
    );
    hits.push(HitRect {
        x: sb.hit_x,
        y: sb.track_y,
        w: sb.hit_w,
        h: sb.track_h,
        cursor: CursorKind::Pointer,
        action: if is_grid {
            HitAction::GridScrollbar(sb)
        } else {
            HitAction::PanelScrollbar(sb)
        },
    });
}

// ---------------------------------------------------------------------------
// Native Settings Modal Dialog (matches `installer.py::SettingsDialog`)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn show_settings_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: u32,
    text: &mut TextEngine,
    st: &mut AppState,
    scale: f32,
    repaint_host: &mut dyn FnMut(),
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let forget_lbl = i18n::tr("Forget snoozed picks");
    let close_lbl = i18n::tr("Close");
    let fb_w = (text.measure_width(forget_lbl, 12.0, scale, FontRole::UiRegular) + s(28)).max(s(220));
    let cl_w = (text.measure_width(close_lbl, 12.0, scale, FontRole::UiBold) + s(32)).max(s(96));
    let lbls = [
        i18n::tr("Ask for my password before installing or running programs"),
        i18n::tr("Ask before starting a game"),
        i18n::tr("What to play?: also pick games that are not installed"),
    ];
    let max_lbl_w = lbls
        .iter()
        .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let dw = (s(72) + max_lbl_w).clamp(s(560), s(740)) as u32;
    let dh = s(328) as u32;
    let screen = &conn.setup().roots[screen_num];
    let dx = (screen.width_in_pixels as i32 - dw as i32) / 2;
    let dy = (screen.height_in_pixels as i32 - dh as i32) / 2;
    let (dx, dy, dw, dh) = window_geom::clamp_client_to_workarea(
        conn, screen_num, dx, dy, dw, dh, dw, dh,
    );

    let Ok(win_h) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        dx,
        dy,
        dw,
        dh,
        dw,
        dh,
        Some((dw, dh)),
        EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
    ) else {
        return;
    };
    window_geom::set_window_title(conn, win_h.window, i18n::tr("Game Library settings"));
    window_geom::set_wm_class(conn, win_h.window, APP, APP);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, dw, dh);
    let mut note = String::new();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SettingsHit {
        AskPass,
        ConfirmPlay,
        PickNotInst,
        ForgetSnoozed,
        Close,
    }
    let hit_test = |px: i32, py: i32, w: i32, h: i32, text: &mut TextEngine| -> Option<SettingsHit> {
        let (_, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
        let y0 = s(18) + hlh + s(16);
        let bh = s(30);
        if py >= y0 - s(4) && py < y0 + s(24) {
            Some(SettingsHit::AskPass)
        } else if py >= y0 + s(30) && py < y0 + s(58) {
            Some(SettingsHit::ConfirmPlay)
        } else if py >= y0 + s(64) && py < y0 + s(92) {
            Some(SettingsHit::PickNotInst)
        } else if px >= s(20) && px < s(20) + fb_w && py >= y0 + s(100) && py < y0 + s(100) + bh {
            Some(SettingsHit::ForgetSnoozed)
        } else if px >= w - s(20) - cl_w && px < w - s(20) && py >= h - s(18) - bh && py < h - s(18) {
            Some(SettingsHit::Close)
        } else {
            None
        }
    };
    let mut pressed: Option<SettingsHit> = None;

    let render_dlg = |surf: &mut ShmSurface,
                      text: &mut TextEngine,
                      st: &AppState,
                      note: &str,
                      pressed: Option<SettingsHit>| {
        let pal = st.palette();
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let clip = ClipRect::full(surf);
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, s(1).max(1), pal.card_border);

        let (ha, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
        let (ra, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let mut y = s(18);
        let dlg_head = i18n::tr("Settings").to_uppercase();
        draw_spaced_text(surf, text, s(20), y + ha, w - s(20), &dlg_head, 15.0, scale, FontRole::UiBold, s(2), pal.text);
        y += hlh + s(16);

        let cb = s(16);
        let tx_max = (w - s(48) - cb).max(120);
        // 1. Ask for password
        draw_checkbox(surf, s(20), y, cb, st.settings.ask_password, &pal, scale, clip);
        let l1 = text.elide_right(lbls[0], tx_max, 12.0, scale, FontRole::UiRegular);
        let b1 = text.optical_baseline_y(y, cb, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(text, s(20) + cb + s(8), b1, w - s(20), &l1, 12.0, scale, FontRole::UiRegular, pal.text);
        y += s(34);

        // 2. Ask before starting a game
        draw_checkbox(surf, s(20), y, cb, st.settings.confirm_play, &pal, scale, clip);
        let l2 = text.elide_right(lbls[1], tx_max, 12.0, scale, FontRole::UiRegular);
        let b2 = text.optical_baseline_y(y, cb, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(text, s(20) + cb + s(8), b2, w - s(20), &l2, 12.0, scale, FontRole::UiRegular, pal.text);
        y += s(34);

        // 3. Also pick not-installed games (R22)
        draw_checkbox(surf, s(20), y, cb, st.settings.pick_not_installed, &pal, scale, clip);
        let l3 = text.elide_right(lbls[2], tx_max, 12.0, scale, FontRole::UiRegular);
        let b3 = text.optical_baseline_y(y, cb, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(text, s(20) + cb + s(8), b3, w - s(20), &l3, 12.0, scale, FontRole::UiRegular, pal.text);
        y += s(34);

        // 4. Forget snoozed picks button
        let bh = s(30);
        draw_styled_button(
            surf,
            text,
            s(20),
            y,
            fb_w,
            bh,
            forget_lbl,
            ButtonVisual {
                enabled: true,
                pressed: pressed == Some(SettingsHit::ForgetSnoozed),
                ..Default::default()
            },
            &pal,
            scale,
            clip,
        );
        y += bh + s(14);

        if !note.is_empty() {
            surf.draw_text(text, s(20), y + ra, w - s(20), note, 12.0, scale, FontRole::UiRegular, pal.note);
        }

        // Close button
        draw_styled_button(
            surf,
            text,
            w - s(20) - cl_w,
            h - s(18) - bh,
            cl_w,
            bh,
            close_lbl,
            ButtonVisual {
                primary: true,
                enabled: true,
                pressed: pressed == Some(SettingsHit::Close),
                ..Default::default()
            },
            &pal,
            scale,
            clip,
        );
    };

    render_dlg(&mut surf, text, st, &note, pressed);
    let _ = conn.map_window(win_h.window);
    let _ = surf.present(conn, win_h.window, win_h.gc, screen.root_depth);
    let _ = conn.flush();

    let xfd = conn.stream().as_raw_fd();
    let mut stash: Option<Event> = None;
    let mut open = true;
    while open && !STOP.load(Ordering::SeqCst) {
        let mut dirty = false;
        while let Some(ev) = stash.take().or_else(|| next_x_event(conn)) {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win_h.window {
                        dirty = true;
                    } else if ex.window == parent {
                        repaint_host();
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == win_h.window && cm.data.as_data32()[0] == win_h.wm_delete_window {
                        open = false;
                    }
                }
                Event::KeyPress(kp) => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    if sym == XK_ESCAPE || sym == XK_RETURN || sym == XK_KP_ENTER {
                        open = false;
                    }
                }
                Event::ButtonPress(bp) if bp.event == win_h.window && bp.detail == 1 => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    let w = surf.width() as i32;
                    let h = surf.height() as i32;
                    let next = hit_test(px, py, w, h, text);
                    if next != pressed {
                        pressed = next;
                        dirty = true;
                    }
                }
                Event::ButtonRelease(br) if br.event == win_h.window && br.detail == 1 => {
                    if let Some(armed) = pressed.take() {
                        let (px, py) = (br.event_x as i32, br.event_y as i32);
                        let w = surf.width() as i32;
                        let h = surf.height() as i32;
                        if hit_test(px, py, w, h, text) == Some(armed) {
                            match armed {
                                SettingsHit::AskPass => {
                                    let next = !st.settings.ask_password;
                                    let _ = st.settings.save_key("ask_password", json!(next));
                                }
                                SettingsHit::ConfirmPlay => {
                                    let next = !st.settings.confirm_play;
                                    let _ = st.settings.save_key("confirm_play", json!(next));
                                }
                                SettingsHit::PickNotInst => {
                                    let next = !st.settings.pick_not_installed;
                                    let _ = st.settings.save_key("pick_not_installed", json!(next));
                                }
                                SettingsHit::ForgetSnoozed => {
                                    store::forget_snoozed();
                                    note = i18n::tr("Snoozed picks cleared.").into();
                                }
                                SettingsHit::Close => {
                                    open = false;
                                }
                            }
                        }
                        dirty = true;
                    }
                }
                _ => {}
            }
        }
        if !open || STOP.load(Ordering::SeqCst) {
            break;
        }
        if dirty {
            render_dlg(&mut surf, text, st, &note, pressed);
            let _ = surf.present(conn, win_h.window, win_h.gc, screen.root_depth);
            let _ = conn.flush();
        }
        stash = wait_x_or_signal(conn, xfd);
    }
    surf.release(conn);
    let _ = conn.unmap_window(win_h.window);
    let _ = conn.free_gc(win_h.gc);
    let _ = conn.destroy_window(win_h.window);
    let _ = conn.sync();
    repaint_host();
}

fn pick_via_filedialog(folder_mode: bool, title: &str, filter: Option<&str>) -> Option<PathBuf> {
    let exe = setup::find_exe("nfua-filedialog")
        .or_else(|| setup::find_exe("nfua-filedialog-rs"))?;
    let mut cmd = Command::new(exe);
    if folder_mode {
        cmd.arg("--folder");
    } else {
        cmd.arg("--open");
    }
    cmd.args(["--title", title]);
    if let Some(f) = filter {
        cmd.args(["--filter", f]);
    }
    let out = cmd.stdin(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if line.is_empty() {
        None
    } else {
        Some(PathBuf::from(line))
    }
}

/// Native C6 **Add Game / Installer Wizard** modal (PE32/PE64/MSI/ELF inspector + bwrap sandbox).
#[allow(clippy::too_many_arguments)]
fn show_installer_wizard_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: u32,
    text: &mut TextEngine,
    st: &mut AppState,
    initial_path: Option<PathBuf>,
    initial_mode: Option<&str>,
    scale: f32,
    repaint_host: &mut dyn FnMut(),
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let browse_lbl = i18n::tr("Browse...");
    let cancel_lbl = i18n::tr("Cancel");
    let browse_w = (text.measure_width(browse_lbl, 12.0, scale, FontRole::UiRegular) + s(24)).max(s(96));
    let cancel_w = (text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + s(24)).max(s(96));
    let mode_lbls = [
        ("install", i18n::tr("Install setup")),
        ("add", i18n::tr("Add unpacked")),
        ("run-once", i18n::tr("Run once")),
    ];
    let seg_w = [
        (text.measure_width(mode_lbls[0].1, 12.0, scale, FontRole::UiBold) + s(22)).max(s(120)),
        (text.measure_width(mode_lbls[1].1, 12.0, scale, FontRole::UiBold) + s(22)).max(s(140)),
        (text.measure_width(mode_lbls[2].1, 12.0, scale, FontRole::UiBold) + s(22)).max(s(120)),
    ];
    let seg_sum: i32 = seg_w.iter().sum();
    let go_lbls = [i18n::tr("Install Game"), i18n::tr("Add Game"), i18n::tr("Run Once")];
    let go_w = go_lbls
        .iter()
        .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiBold) + s(28))
        .max()
        .unwrap_or(0)
        .max(s(150));
    let sb_lbl = i18n::tr("Run inside bwrap sandbox (isolated $HOME, PID/IPC, read-only system)");
    let sb_w = text.measure_width(sb_lbl, 12.0, scale, FontRole::UiRegular);
    let dw = (s(80) + sb_w)
        .max(s(40) + seg_sum + s(190))
        .clamp(s(640), s(780)) as u32;
    let dh = s(468) as u32;
    let screen = &conn.setup().roots[screen_num];
    let dx = (screen.width_in_pixels as i32 - dw as i32) / 2;
    let dy = (screen.height_in_pixels as i32 - dh as i32) / 2;
    let (dx, dy, dw, dh) = window_geom::clamp_client_to_workarea(
        conn, screen_num, dx, dy, dw, dh, dw, dh,
    );

    let Ok(win_h) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        dx,
        dy,
        dw,
        dh,
        dw,
        dh,
        Some((dw, dh)),
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    ) else {
        return;
    };
    window_geom::set_window_title(conn, win_h.window, i18n::tr("Add Game / Installer Wizard"));
    window_geom::set_wm_class(conn, win_h.window, APP, APP);
    let mut pkeys = PhysicalKeys::from_connection(conn);
    let xkb_event = xkb::enable_xkb_text_input(conn);
    let mut keymap = xkb::CoreKeymap::from_connection(conn);
    let mut level3 = xkb::level3_mask(conn, &keymap);
    let mut modal_clip = ClipboardManager::new(conn).ok();
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, dw, dh);

    let mut path_str = initial_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut path_edit = LineEditState::at_end(&path_str);
    let mut facts: Option<pe::InspectResult> = if !path_str.is_empty() {
        Some(pe::inspect(std::path::Path::new(&path_str)))
    } else {
        None
    };
    let mut game_name = facts
        .as_ref()
        .map(|f| f.suggested_name.clone())
        .unwrap_or_default();
    let mut name_edit = LineEditState::at_end(&game_name);
    let mut drag_field: Option<usize> = None;
    let mut mode = initial_mode
        .map(String::from)
        .or_else(|| {
            facts
                .as_ref()
                .map(|f| if f.is_setup { "install".into() } else { "add".into() })
        })
        .unwrap_or_else(|| "install".into());
    let mut sandbox_on = setup::find_exe("bwrap").is_some();
    let mut network_on = false;
    let mut focus_idx: usize = 0; // 0 = path, 1 = name
    let mut status_msg = String::new();
    let mut status_err = false;
    let tools = setup::discover_tools();
    let mut tool_idx: usize = 0;

    // Set once the user types into the name field: from then on a path change keeps their name.
    let mut name_user_set = false;
    let refresh_inspect = |p: &str,
                           facts: &mut Option<pe::InspectResult>,
                           name: &mut String,
                           mode: &mut String,
                           user_named: bool| {
        if p.trim().is_empty() {
            *facts = None;
            if !user_named {
                name.clear();
            }
            return;
        }
        let res = pe::inspect(std::path::Path::new(p.trim()));
        *name = wizard_name_after_path(name, &res.suggested_name, user_named);
        if res.error.is_empty() {
            *mode = if res.is_setup {
                "install".into()
            } else {
                "add".into()
            };
        }
        *facts = Some(res);
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum WizardHit {
        Browse,
        ModeInstall,
        ModeAdd,
        ModeRunOnce,
        ToolCycle,
        Sandbox,
        Network,
        Cancel,
        Go,
    }
    let hit_test_wiz = |px: i32, py: i32, w: i32, h: i32, text: &mut TextEngine, can_go: bool| -> Option<WizardHit> {
        let pad = s(20);
        let (_, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
        let (_, _, rlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let fld_h = s(30);
        let fld_w = w - pad * 2 - browse_w - s(8);
        let y_path = s(18) + hlh + s(14) + rlh + s(6);
        let y_name = y_path + fld_h + s(10) + s(44) + s(12) + rlh + s(6);
        let y_mode = y_name + fld_h + s(14);
        let y_sb = y_mode + s(40);
        let y_net = y_sb + s(28);
        let bh = s(32);
        let by = h - s(18) - bh;
        if py >= y_path && py < y_path + fld_h && px >= pad + fld_w + s(8) && px < w - pad {
            Some(WizardHit::Browse)
        } else if py >= y_mode && py < y_mode + s(28) {
            if px >= pad && px < pad + seg_w[0] {
                Some(WizardHit::ModeInstall)
            } else if px >= pad + seg_w[0] && px < pad + seg_w[0] + seg_w[1] {
                Some(WizardHit::ModeAdd)
            } else if px >= pad + seg_w[0] + seg_w[1] && px < pad + seg_sum {
                Some(WizardHit::ModeRunOnce)
            } else if px >= pad + seg_sum + s(12) && !tools.is_empty() {
                Some(WizardHit::ToolCycle)
            } else {
                None
            }
        } else if py >= y_sb - s(4) && py < y_sb + s(22) {
            Some(WizardHit::Sandbox)
        } else if py >= y_net - s(4) && py < y_net + s(22) {
            Some(WizardHit::Network)
        } else if py >= by && py < by + bh {
            if px >= w - pad - cancel_w && px < w - pad {
                Some(WizardHit::Cancel)
            } else if px >= w - pad - cancel_w - s(10) - go_w
                && px < w - pad - cancel_w - s(10)
                && can_go
            {
                Some(WizardHit::Go)
            } else {
                None
            }
        } else {
            None
        }
    };
    let mut pressed: Option<WizardHit> = None;

    let render_dlg = |surf: &mut ShmSurface,
                      text: &mut TextEngine,
                      pal: &EsportsPalette,
                      path_str: &str,
                      path_edit: &LineEditState,
                      game_name: &str,
                      name_edit: &LineEditState,
                      facts: Option<&pe::InspectResult>,
                      mode: &str,
                      sandbox_on: bool,
                      network_on: bool,
                      tool_label: &str,
                      focus_idx: usize,
                      status_msg: &str,
                      status_err: bool,
                      pressed: Option<WizardHit>| {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let clip = ClipRect::full(surf);
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, s(1).max(1), pal.card_border);

        let (ha, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
        let (ra, _, rlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let pad = s(20);
        let mut y = s(18);
        draw_spaced_text(
            surf,
            text,
            pad,
            y + ha,
            w - pad,
            i18n::tr("ADD GAME / INSTALLER WIZARD"),
            15.0,
            scale,
            FontRole::UiBold,
            s(2),
            pal.text,
        );
        y += hlh + s(14);

        // 1. Setup file / executable path + Browse
        let setup_prompt = i18n::tr("Setup file or game program (.exe, .msi, or Linux binary)");
        let setup_el = text.elide_right(setup_prompt, w - pad * 2, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(text, pad, y + ra, w - pad, &setup_el, 12.0, scale, FontRole::UiRegular, pal.note);
        y += rlh + s(6);
        let fld_h = s(30);
        let fld_w = w - pad * 2 - browse_w - s(8);
        draw_text_input(
            surf,
            text,
            pad,
            y,
            fld_w,
            fld_h,
            path_str,
            Some(path_edit),
            "/path/to/setup.exe ...",
            focus_idx == 0,
            false,
            pal,
            scale,
            clip,
        );
        draw_styled_button(
            surf,
            text,
            pad + fld_w + s(8),
            y,
            browse_w,
            fld_h,
            browse_lbl,
            ButtonVisual {
                enabled: true,
                pressed: pressed == Some(WizardHit::Browse),
                ..Default::default()
            },
            pal,
            scale,
            clip,
        );
        y += fld_h + s(10);

        // Live PE/MSI/ELF inspection strip
        let insp_h = s(44);
        surf.fill_rect(pad, y, w - pad * 2, insp_h, pal.card);
        surf.stroke_rect(pad, y, w - pad * 2, insp_h, s(1).max(1), pal.card_border);
        let summary = match facts {
            Some(f) if !f.error.is_empty() => format!("{}", i18n::tr_dyn(&f.error)),
            Some(f) => {
                let arch = f.arch.as_deref().unwrap_or(i18n::tr("Unknown"));
                let sub = match f.gui {
                    Some(true) => "GUI",
                    Some(false) => i18n::tr("Console"),
                    None => i18n::tr("Native"),
                };
                let eng = f
                    .engine
                    .as_deref()
                    .map(|e| format!(" · {}: {e}", i18n::tr("Engine")))
                    .unwrap_or_default();
                let co = f
                    .info
                    .get("CompanyName")
                    .map(|c| format!(" · {c}"))
                    .unwrap_or_default();
                format!("{} · {arch} {sub}{eng}{co}", i18n::tr_dyn(&f.kind_label))
            }
            None => i18n::tr("Pick or enter a file to inspect PE32/PE64/MSI headers & installer hints.").into(),
        };
        let summary_el = text.elide_right(&summary, w - pad * 2 - s(20), 11.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad + s(10),
            y + (insp_h - rlh) / 2 + ra,
            w - pad - s(10),
            &summary_el,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        y += insp_h + s(12);

        // 2. Game Name
        surf.draw_text(text, pad, y + ra, w - pad, i18n::tr("Game name (creates ~/Games/<Name>)"), 12.0, scale, FontRole::UiRegular, pal.note);
        y += rlh + s(6);
        draw_text_input(
            surf,
            text,
            pad,
            y,
            w - pad * 2,
            fld_h,
            game_name,
            Some(name_edit),
            i18n::tr("Game title..."),
            focus_idx == 1,
            false,
            pal,
            scale,
            clip,
        );
        y += fld_h + s(14);

        // 3. Mode segmented selector
        draw_segmented(
            surf,
            text,
            pad,
            y,
            &seg_w,
            s(28),
            &mode_lbls,
            mode,
            true,
            pal,
            scale,
            clip,
            |_, _, _, _, _| {},
        );
        let tool_x = pad + seg_sum + s(16);
        let tool_el = text.elide_right(tool_label, (w - pad - tool_x).max(40), 11.5, scale, FontRole::UiRegular);
        surf.draw_text(
            surf_text_bypass(text),
            tool_x,
            y + (s(28) - rlh) / 2 + ra,
            w - pad,
            &tool_el,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.note,
        );
        y += s(40);

        // 4. bwrap Sandbox + Network checkboxes
        let cb = s(16);
        draw_checkbox(surf, pad, y, cb, sandbox_on, pal, scale, clip);
        let sb_el = text.elide_right(sb_lbl, w - pad * 2 - cb - s(8), 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad + cb + s(8),
            y + (cb - rlh) / 2 + ra,
            w - pad,
            &sb_el,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        y += s(28);
        draw_checkbox(surf, pad, y, cb, network_on, pal, scale, clip);
        let net_lbl = i18n::tr("Allow network access inside sandbox");
        let net_el = text.elide_right(net_lbl, w - pad * 2 - cb - s(8), 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad + cb + s(8),
            y + (cb - rlh) / 2 + ra,
            w - pad,
            &net_el,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        y += s(30);

        if !status_msg.is_empty() {
            let st_el = text.elide_right(status_msg, w - pad * 2, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                pad,
                y + ra,
                w - pad,
                &st_el,
                11.5,
                scale,
                FontRole::UiRegular,
                if status_err { pal.danger } else { pal.accent },
            );
        }

        // Bottom buttons: Install / Add Game + Cancel
        let bh = s(32);
        let by = h - s(18) - bh;
        let primary_lbl = match mode {
            "install" => go_lbls[0],
            "add" => go_lbls[1],
            _ => go_lbls[2],
        };
        draw_styled_button(
            surf,
            text,
            w - pad - cancel_w,
            by,
            cancel_w,
            bh,
            cancel_lbl,
            ButtonVisual {
                enabled: true,
                pressed: pressed == Some(WizardHit::Cancel),
                ..Default::default()
            },
            pal,
            scale,
            clip,
        );
        draw_styled_button(
            surf,
            text,
            w - pad - cancel_w - s(10) - go_w,
            by,
            go_w,
            bh,
            primary_lbl,
            ButtonVisual {
                primary: true,
                enabled: !path_str.trim().is_empty(),
                pressed: pressed == Some(WizardHit::Go),
                ..Default::default()
            },
            pal,
            scale,
            clip,
        );
    };

    let tool_label = |idx: usize| -> String {
        tools
            .get(idx)
            .map(|t| t.name.clone())
            .unwrap_or_else(|| i18n::tr("Tool: Native / Auto").into())
    };

    let pal = st.palette();
    render_dlg(
        &mut surf,
        text,
        &pal,
        &path_str,
        &path_edit,
        &game_name,
        &name_edit,
        facts.as_ref(),
        &mode,
        sandbox_on,
        network_on,
        &tool_label(tool_idx),
        focus_idx,
        &status_msg,
        status_err,
        pressed,
    );
    let _ = conn.map_window(win_h.window);
    let _ = surf.present(conn, win_h.window, win_h.gc, screen.root_depth);
    let _ = conn.flush();

    let xfd = conn.stream().as_raw_fd();
    let mut stash: Option<Event> = None;
    let mut open = true;
    while open && !STOP.load(Ordering::SeqCst) {
        let mut dirty = false;
        while let Some(ev) = stash.take().or_else(|| next_x_event(conn)) {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win_h.window {
                        dirty = true;
                    } else if ex.window == parent {
                        repaint_host();
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == win_h.window && cm.data.as_data32()[0] == win_h.wm_delete_window {
                        open = false;
                    }
                }
                Event::MappingNotify(_) => {
                    pkeys = PhysicalKeys::from_connection(conn);
                    keymap = xkb::CoreKeymap::from_connection(conn);
                    level3 = xkb::level3_mask(conn, &keymap);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    pkeys = PhysicalKeys::from_connection(conn);
                    keymap = xkb::CoreKeymap::from_connection(conn);
                    level3 = xkb::level3_mask(conn, &keymap);
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref clip) = modal_clip {
                        clip.handle_selection_request(conn, &req);
                    }
                }
                Event::SelectionClear(sc) => {
                    if let Some(ref mut clip) = modal_clip {
                        clip.handle_selection_clear(&sc);
                    }
                }
                Event::MotionNotify(mn) if mn.event == win_h.window => {
                    if let Some(df) = drag_field {
                        let px = mn.event_x as i32;
                        let w = surf.width() as i32;
                        let pad = s(20);
                        let fld_w = w - pad * 2 - browse_w - s(8);
                        let changed = if df == 0 {
                            path_edit.mouse_drag_x(
                                &path_str,
                                px - (pad + s(8)),
                                (fld_w - s(16)).max(16),
                                text,
                                scale,
                            )
                        } else {
                            name_edit.mouse_drag_x(
                                &game_name,
                                px - (pad + s(8)),
                                (w - pad * 2 - s(16)).max(16),
                                text,
                                scale,
                            )
                        };
                        if changed {
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    let mods: u16 = kp.state.into();
                    let ctrl = mods & u16::from(KeyButMask::CONTROL) != 0;
                    let shift = mods & u16::from(KeyButMask::SHIFT) != 0;
                    if sym == XK_ESCAPE {
                        open = false;
                    } else if sym == XK_TAB {
                        focus_idx = (focus_idx + 1) % 2;
                        dirty = true;
                    } else if ctrl {
                        let (val, ed) = if focus_idx == 0 {
                            (&mut path_str, &mut path_edit)
                        } else {
                            (&mut game_name, &mut name_edit)
                        };
                        if sym == b'a' as u32 || sym == b'A' as u32 {
                            ed.select_all(val);
                            dirty = true;
                        } else if sym == b'c' as u32 || sym == b'C' as u32 {
                            if let (Some(sel), Some(cb)) = (ed.selected_text(val), modal_clip.as_mut()) {
                                cb.set_text(conn, win_h.window, sel);
                            }
                        } else if sym == b'x' as u32 || sym == b'X' as u32 {
                            if let Some(sel) = ed.selected_text(val) {
                                if let Some(ref mut cb) = modal_clip {
                                    cb.set_text(conn, win_h.window, sel);
                                }
                                ed.delete_selection(val);
                                if focus_idx == 0 {
                                    refresh_inspect(&path_str, &mut facts, &mut game_name, &mut mode, name_user_set);
                                    if !name_user_set {
                                        name_edit.sync_end(&game_name);
                                    }
                                } else {
                                    name_user_set = !game_name.is_empty();
                                }
                                dirty = true;
                            }
                        } else if sym == b'v' as u32 || sym == b'V' as u32 {
                            if let Some(t) = modal_clip
                                .as_mut()
                                .and_then(|c| c.read_text(conn, win_h.window, false, Duration::from_millis(150)))
                                .map(|s| paste_line(&s))
                                .filter(|s| !s.is_empty())
                                .or_else(|| paste_from_clipboard(conn, win_h.window))
                            {
                                if ed.insert_str(val, &t) {
                                    if focus_idx == 0 {
                                        refresh_inspect(&path_str, &mut facts, &mut game_name, &mut mode, name_user_set);
                                        if !name_user_set {
                                            name_edit.sync_end(&game_name);
                                        }
                                    } else {
                                        name_user_set = true;
                                    }
                                    dirty = true;
                                }
                            }
                        }
                    } else if sym == XK_LEFT {
                        if focus_idx == 0 {
                            path_edit.move_left(&path_str, shift);
                        } else {
                            name_edit.move_left(&game_name, shift);
                        }
                        dirty = true;
                    } else if sym == XK_RIGHT {
                        if focus_idx == 0 {
                            path_edit.move_right(&path_str, shift);
                        } else {
                            name_edit.move_right(&game_name, shift);
                        }
                        dirty = true;
                    } else if sym == XK_HOME {
                        if focus_idx == 0 {
                            path_edit.move_home(&path_str, shift);
                        } else {
                            name_edit.move_home(&game_name, shift);
                        }
                        dirty = true;
                    } else if sym == XK_END {
                        if focus_idx == 0 {
                            path_edit.move_end(&path_str, shift);
                        } else {
                            name_edit.move_end(&game_name, shift);
                        }
                        dirty = true;
                    } else if sym == XK_BACKSPACE {
                        if focus_idx == 0 {
                            if path_edit.backspace(&mut path_str) {
                                refresh_inspect(&path_str, &mut facts, &mut game_name, &mut mode, name_user_set);
                                if !name_user_set {
                                    name_edit.sync_end(&game_name);
                                }
                                dirty = true;
                            }
                        } else if name_edit.backspace(&mut game_name) {
                            name_user_set = !game_name.is_empty();
                            dirty = true;
                        }
                    } else if sym == XK_DELETE {
                        if focus_idx == 0 {
                            if path_edit.delete_forward(&mut path_str) {
                                refresh_inspect(&path_str, &mut facts, &mut game_name, &mut mode, name_user_set);
                                if !name_user_set {
                                    name_edit.sync_end(&game_name);
                                }
                                dirty = true;
                            }
                        } else if name_edit.delete_forward(&mut game_name) {
                            name_user_set = !game_name.is_empty();
                            dirty = true;
                        }
                    } else if let Some(ch) = typed_char_keymap(&keymap, level3, kp.detail, mods) {
                        let mut buf = [0u8; 4];
                        let s_ch = ch.encode_utf8(&mut buf);
                        if focus_idx == 0 {
                            if path_edit.insert_str(&mut path_str, s_ch) {
                                refresh_inspect(&path_str, &mut facts, &mut game_name, &mut mode, name_user_set);
                                if !name_user_set {
                                    name_edit.sync_end(&game_name);
                                }
                                dirty = true;
                            }
                        } else if name_edit.insert_str(&mut game_name, s_ch) {
                            name_user_set = true;
                            dirty = true;
                        }
                    }
                }
                Event::ButtonPress(bp) if bp.event == win_h.window && bp.detail == 1 => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    let shift = bp.state.contains(KeyButMask::SHIFT);
                    let w = surf.width() as i32;
                    let h = surf.height() as i32;
                    let pad = s(20);
                    let (_, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
                    let (_, _, rlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
                    let fld_h = s(30);
                    let fld_w = w - pad * 2 - browse_w - s(8);
                    let y_path = s(18) + hlh + s(14) + rlh + s(6);
                    let y_name = y_path + fld_h + s(10) + s(44) + s(12) + rlh + s(6);

                    if py >= y_path && py < y_path + fld_h && px >= pad && px < pad + fld_w {
                        focus_idx = 0;
                        path_edit.mouse_press_x(
                            &path_str,
                            &path_str,
                            false,
                            px - (pad + s(8)),
                            (fld_w - s(16)).max(16),
                            text,
                            scale,
                            shift,
                            Instant::now(),
                        );
                        drag_field = path_edit.dragging.then_some(0);
                        pressed = None;
                        dirty = true;
                    } else if py >= y_name && py < y_name + fld_h && px >= pad && px < w - pad {
                        focus_idx = 1;
                        name_edit.mouse_press_x(
                            &game_name,
                            &game_name,
                            false,
                            px - (pad + s(8)),
                            (w - pad * 2 - s(16)).max(16),
                            text,
                            scale,
                            shift,
                            Instant::now(),
                        );
                        drag_field = name_edit.dragging.then_some(1);
                        pressed = None;
                        dirty = true;
                    } else {
                        drag_field = None;
                        let next = hit_test_wiz(px, py, w, h, text, !path_str.trim().is_empty());
                        if next != pressed {
                            pressed = next;
                            dirty = true;
                        }
                    }
                }
                Event::ButtonRelease(br) if br.event == win_h.window && br.detail == 1 => {
                    if let Some(df) = drag_field.take() {
                        if df == 0 {
                            path_edit.mouse_release();
                        } else {
                            name_edit.mouse_release();
                        }
                        dirty = true;
                        continue;
                    }
                    if let Some(armed) = pressed.take() {
                        let (px, py) = (br.event_x as i32, br.event_y as i32);
                        let w = surf.width() as i32;
                        let h = surf.height() as i32;
                        if hit_test_wiz(px, py, w, h, text, !path_str.trim().is_empty()) == Some(armed) {
                            match armed {
                                WizardHit::Browse => {
                                    if let Some(picked) = pick_via_filedialog(
                                        false,
                                        i18n::tr("Select Setup File or Game Program"),
                                        Some("Programs & Setups|*.exe;*.msi;*.sh;*.AppImage"),
                                    ) {
                                        path_str = picked.to_string_lossy().into_owned();
                                        path_edit.sync_end(&path_str);
                                        refresh_inspect(&path_str, &mut facts, &mut game_name, &mut mode, name_user_set);
                                        if !name_user_set {
                                            name_edit.sync_end(&game_name);
                                        }
                                    }
                                }
                                WizardHit::ModeInstall => mode = "install".into(),
                                WizardHit::ModeAdd => mode = "add".into(),
                                WizardHit::ModeRunOnce => mode = "run-once".into(),
                                WizardHit::ToolCycle => {
                                    if !tools.is_empty() {
                                        tool_idx = (tool_idx + 1) % tools.len();
                                    }
                                }
                                WizardHit::Sandbox => sandbox_on = !sandbox_on,
                                WizardHit::Network => network_on = !network_on,
                                WizardHit::Cancel => open = false,
                                WizardHit::Go => {
                                    let req = setup::SetupRequest {
                                        path: PathBuf::from(path_str.trim()),
                                        mode: Some(mode.clone()),
                                        name: Some(game_name.trim().to_string()).filter(|n| !n.is_empty()),
                                        tool: tools.get(tool_idx).map(|t| t.name.clone()),
                                        sandbox: Some(sandbox_on),
                                        network: network_on,
                                        ..Default::default()
                                    };
                                    match setup::run_setup(&req) {
                                        Ok(_) => {
                                            st.reload_library();
                                            st.say_toast(
                                                format!("{} — {}", i18n::tr("Add Game"), game_name.trim()),
                                                4000,
                                                false,
                                            );
                                            open = false;
                                        }
                                        Err(e) => {
                                            status_msg = i18n::tr_dyn(&e).into_owned();
                                            status_err = true;
                                        }
                                    }
                                }
                            }
                        }
                        dirty = true;
                    }
                }
                _ => {}
            }
        }
        if !open || STOP.load(Ordering::SeqCst) {
            break;
        }
        if dirty {
            render_dlg(
                &mut surf,
                text,
                &pal,
                &path_str,
                &path_edit,
                &game_name,
                &name_edit,
                facts.as_ref(),
                &mode,
                sandbox_on,
                network_on,
                &tool_label(tool_idx),
                focus_idx,
                &status_msg,
                status_err,
                pressed,
            );
            let _ = surf.present(conn, win_h.window, win_h.gc, screen.root_depth);
            let _ = conn.flush();
        }
        stash = wait_x_or_signal(conn, xfd);
    }
    surf.release(conn);
    let _ = conn.unmap_window(win_h.window);
    let _ = conn.free_gc(win_h.gc);
    let _ = conn.destroy_window(win_h.window);
    let _ = conn.sync();
    repaint_host();
}

fn surf_text_bypass(t: &mut TextEngine) -> &mut TextEngine {
    t
}

/// Native C6 **Connect Steam Library** modal (SteamID64 / Vanity URL + masked Web API key).
#[allow(clippy::too_many_arguments)]
fn show_connect_steam_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: u32,
    text: &mut TextEngine,
    st: &mut AppState,
    scale: f32,
    repaint_host: &mut dyn FnMut(),
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let forget_lbl = i18n::tr("Forget Key");
    let close_lbl = i18n::tr("Close");
    let save_lbl = format!("{} & Steam", i18n::tr("Save"));
    let forget_w = (text.measure_width(forget_lbl, 12.0, scale, FontRole::UiRegular) + s(24)).max(s(116));
    let close_w = (text.measure_width(close_lbl, 12.0, scale, FontRole::UiRegular) + s(24)).max(s(90));
    let save_w = (text.measure_width(&save_lbl, 12.0, scale, FontRole::UiBold) + s(28)).max(s(140));
    let dw = (s(80) + forget_w + save_w + close_w).clamp(s(580), s(740)) as u32;
    let dh = s(360) as u32;
    let screen = &conn.setup().roots[screen_num];
    let dx = (screen.width_in_pixels as i32 - dw as i32) / 2;
    let dy = (screen.height_in_pixels as i32 - dh as i32) / 2;
    let (dx, dy, dw, dh) = window_geom::clamp_client_to_workarea(
        conn, screen_num, dx, dy, dw, dh, dw, dh,
    );

    let Ok(win_h) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        dx,
        dy,
        dw,
        dh,
        dw,
        dh,
        Some((dw, dh)),
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    ) else {
        return;
    };
    window_geom::set_window_title(conn, win_h.window, i18n::tr("Connect Steam Library"));
    window_geom::set_wm_class(conn, win_h.window, APP, APP);
    let mut pkeys = PhysicalKeys::from_connection(conn);
    let xkb_event = xkb::enable_xkb_text_input(conn);
    let mut keymap = xkb::CoreKeymap::from_connection(conn);
    let mut level3 = xkb::level3_mask(conn, &keymap);
    let mut modal_clip = ClipboardManager::new(conn).ok();
    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, dw, dh);

    let mut account_str = webapi::saved_account()
        .or_else(|| webapi::detect_steamid64(None))
        .unwrap_or_default();
    let mut acc_edit = LineEditState::at_end(&account_str);
    let mut api_key_str = String::new();
    let mut key_edit = LineEditState::default();
    let mut drag_field: Option<usize> = None;
    let mut focus_idx: usize = if account_str.is_empty() { 0 } else { 1 };
    let mut has_saved_key = webapi::has_key();
    let mut status_msg = if has_saved_key {
        i18n::tr("A Steam Web API key is already stored securely in your keyring.").to_string()
    } else {
        webapi::KEY_PAGE.to_string()
    };
    let mut status_err = false;
    let pal = st.palette();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ConnectHit {
        ForgetKey,
        Close,
        Save,
    }
    let hit_test_conn = |px: i32, py: i32, w: i32, h: i32, has_saved_key: bool, can_save: bool| -> Option<ConnectHit> {
        let pad = s(20);
        let bh = s(32);
        let by = h - s(18) - bh;
        if py >= by && py < by + bh {
            if px >= pad && px < pad + forget_w && has_saved_key {
                Some(ConnectHit::ForgetKey)
            } else if px >= w - pad - close_w && px < w - pad {
                Some(ConnectHit::Close)
            } else if px >= w - pad - close_w - s(10) - save_w
                && px < w - pad - close_w - s(10)
                && can_save
            {
                Some(ConnectHit::Save)
            } else {
                None
            }
        } else {
            None
        }
    };
    let mut pressed: Option<ConnectHit> = None;

    let render_dlg = |surf: &mut ShmSurface,
                      text: &mut TextEngine,
                      pal: &EsportsPalette,
                      account_str: &str,
                      acc_edit: &LineEditState,
                      api_key_str: &str,
                      key_edit: &LineEditState,
                      has_saved_key: bool,
                      focus_idx: usize,
                      status_msg: &str,
                      status_err: bool,
                      pressed: Option<ConnectHit>| {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let clip = ClipRect::full(surf);
        surf.clear(pal.window);
        surf.stroke_rect(0, 0, w, h, s(1).max(1), pal.card_border);

        let (ha, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
        let (ra, _, rlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let pad = s(20);
        let fld_h = s(30);
        let mut y = s(18);
        draw_spaced_text(
            surf,
            text,
            pad,
            y + ha,
            w - pad,
            i18n::tr("CONNECT STEAM LIBRARY"),
            15.0,
            scale,
            FontRole::UiBold,
            s(2),
            pal.text,
        );
        y += hlh + s(10);
        let fetch_lbl = i18n::tr("Fetch all owned Steam games & playtime via IPlayerService/GetOwnedGames.");
        let fetch_el = text.elide_right(fetch_lbl, w - pad * 2, 11.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad,
            y + ra,
            w - pad,
            &fetch_el,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.note,
        );
        y += rlh + s(16);

        // 1. SteamID64 or Vanity URL
        surf.draw_text(
            text,
            pad,
            y + ra,
            w - pad,
            i18n::tr("SteamID64 or Vanity URL name"),
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        y += rlh + s(6);
        draw_text_input(
            surf,
            text,
            pad,
            y,
            w - pad * 2,
            fld_h,
            account_str,
            Some(acc_edit),
            i18n::tr("76561198... or custom URL name"),
            focus_idx == 0,
            false,
            pal,
            scale,
            clip,
        );
        y += fld_h + s(14);

        // 2. Steam Web API key (masked)
        let key_lbl = i18n::tr("Steam Web API key (32 hex chars; stored in keyring, never logged)");
        let key_el = text.elide_right(key_lbl, w - pad * 2, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad,
            y + ra,
            w - pad,
            &key_el,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        y += rlh + s(6);
        let masked: String = "•".repeat(api_key_str.chars().count());
        let placeholder = if has_saved_key {
            i18n::tr("(saved in keyring — enter new key to replace)")
        } else {
            i18n::tr("Paste 32-character Steam Web API key...")
        };
        draw_text_input(
            surf,
            text,
            pad,
            y,
            w - pad * 2,
            fld_h,
            &masked,
            Some(key_edit),
            placeholder,
            focus_idx == 1,
            false,
            pal,
            scale,
            clip,
        );
        y += fld_h + s(14);

        if !status_msg.is_empty() {
            let st_el = text.elide_right(status_msg, w - pad * 2, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                pad,
                y + ra,
                w - pad,
                &st_el,
                11.5,
                scale,
                FontRole::UiRegular,
                if status_err { pal.danger } else { pal.note },
            );
        }

        // Bottom buttons
        let bh = s(32);
        let by = h - s(18) - bh;
        draw_styled_button(
            surf,
            text,
            pad,
            by,
            forget_w,
            bh,
            forget_lbl,
            ButtonVisual {
                enabled: has_saved_key,
                danger: true,
                pressed: pressed == Some(ConnectHit::ForgetKey),
                ..Default::default()
            },
            pal,
            scale,
            clip,
        );
        draw_styled_button(
            surf,
            text,
            w - pad - close_w,
            by,
            close_w,
            bh,
            close_lbl,
            ButtonVisual {
                enabled: true,
                pressed: pressed == Some(ConnectHit::Close),
                ..Default::default()
            },
            pal,
            scale,
            clip,
        );
        draw_styled_button(
            surf,
            text,
            w - pad - close_w - s(10) - save_w,
            by,
            save_w,
            bh,
            &save_lbl,
            ButtonVisual {
                primary: true,
                enabled: has_saved_key || !api_key_str.trim().is_empty(),
                pressed: pressed == Some(ConnectHit::Save),
                ..Default::default()
            },
            pal,
            scale,
            clip,
        );
    };

    render_dlg(
        &mut surf,
        text,
        &pal,
        &account_str,
        &acc_edit,
        &api_key_str,
        &key_edit,
        has_saved_key,
        focus_idx,
        &status_msg,
        status_err,
        pressed,
    );
    let _ = conn.map_window(win_h.window);
    let _ = surf.present(conn, win_h.window, win_h.gc, screen.root_depth);
    let _ = conn.flush();

    let xfd = conn.stream().as_raw_fd();
    let mut stash: Option<Event> = None;
    let mut open = true;
    while open && !STOP.load(Ordering::SeqCst) {
        let mut dirty = false;
        while let Some(ev) = stash.take().or_else(|| next_x_event(conn)) {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win_h.window {
                        dirty = true;
                    } else if ex.window == parent {
                        repaint_host();
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == win_h.window && cm.data.as_data32()[0] == win_h.wm_delete_window {
                        open = false;
                    }
                }
                Event::MappingNotify(_) => {
                    pkeys = PhysicalKeys::from_connection(conn);
                    keymap = xkb::CoreKeymap::from_connection(conn);
                    level3 = xkb::level3_mask(conn, &keymap);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    pkeys = PhysicalKeys::from_connection(conn);
                    keymap = xkb::CoreKeymap::from_connection(conn);
                    level3 = xkb::level3_mask(conn, &keymap);
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref clip) = modal_clip {
                        clip.handle_selection_request(conn, &req);
                    }
                }
                Event::SelectionClear(sc) => {
                    if let Some(ref mut clip) = modal_clip {
                        clip.handle_selection_clear(&sc);
                    }
                }
                Event::MotionNotify(mn) if mn.event == win_h.window => {
                    if let Some(df) = drag_field {
                        let px = mn.event_x as i32;
                        let w = surf.width() as i32;
                        let pad = s(20);
                        let max_w = (w - pad * 2 - s(16)).max(16);
                        let changed = if df == 0 {
                            acc_edit.mouse_drag_x(&account_str, px - (pad + s(8)), max_w, text, scale)
                        } else {
                            let masked: String = "•".repeat(api_key_str.chars().count());
                            key_edit.mouse_drag_x(&masked, px - (pad + s(8)), max_w, text, scale)
                        };
                        if changed {
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    let mods: u16 = kp.state.into();
                    let ctrl = mods & u16::from(KeyButMask::CONTROL) != 0;
                    let shift = mods & u16::from(KeyButMask::SHIFT) != 0;
                    if sym == XK_ESCAPE {
                        open = false;
                    } else if sym == XK_TAB {
                        focus_idx = (focus_idx + 1) % 2;
                        dirty = true;
                    } else if ctrl {
                        if sym == b'a' as u32 || sym == b'A' as u32 {
                            if focus_idx == 0 {
                                acc_edit.select_all(&account_str);
                            } else {
                                key_edit.select_all(&api_key_str);
                            }
                            dirty = true;
                        } else if sym == b'c' as u32 || sym == b'C' as u32 {
                            // Never copy masked API key bullets; allow copying visible account field.
                            if focus_idx == 0 {
                                if let (Some(sel), Some(cb)) =
                                    (acc_edit.selected_text(&account_str), modal_clip.as_mut())
                                {
                                    cb.set_text(conn, win_h.window, sel);
                                }
                            }
                        } else if sym == b'x' as u32 || sym == b'X' as u32 {
                            if focus_idx == 0 {
                                if let Some(sel) = acc_edit.selected_text(&account_str) {
                                    if let Some(ref mut cb) = modal_clip {
                                        cb.set_text(conn, win_h.window, sel);
                                    }
                                    acc_edit.delete_selection(&mut account_str);
                                    dirty = true;
                                }
                            }
                        } else if sym == b'v' as u32 || sym == b'V' as u32 {
                            if let Some(t) = modal_clip
                                .as_mut()
                                .and_then(|c| c.read_text(conn, win_h.window, false, Duration::from_millis(150)))
                                .map(|s| paste_line(&s))
                                .filter(|s| !s.is_empty())
                                .or_else(|| paste_from_clipboard(conn, win_h.window))
                            {
                                let changed = if focus_idx == 0 {
                                    acc_edit.insert_str(&mut account_str, &t)
                                } else {
                                    key_edit.insert_hex_capped(&mut api_key_str, &t, 40)
                                };
                                if changed {
                                    dirty = true;
                                }
                            }
                        }
                    } else if sym == XK_LEFT {
                        if focus_idx == 0 {
                            acc_edit.move_left(&account_str, shift);
                        } else {
                            key_edit.move_left(&api_key_str, shift);
                        }
                        dirty = true;
                    } else if sym == XK_RIGHT {
                        if focus_idx == 0 {
                            acc_edit.move_right(&account_str, shift);
                        } else {
                            key_edit.move_right(&api_key_str, shift);
                        }
                        dirty = true;
                    } else if sym == XK_HOME {
                        if focus_idx == 0 {
                            acc_edit.move_home(&account_str, shift);
                        } else {
                            key_edit.move_home(&api_key_str, shift);
                        }
                        dirty = true;
                    } else if sym == XK_END {
                        if focus_idx == 0 {
                            acc_edit.move_end(&account_str, shift);
                        } else {
                            key_edit.move_end(&api_key_str, shift);
                        }
                        dirty = true;
                    } else if sym == XK_BACKSPACE {
                        let changed = if focus_idx == 0 {
                            acc_edit.backspace(&mut account_str)
                        } else {
                            key_edit.backspace(&mut api_key_str)
                        };
                        if changed {
                            dirty = true;
                        }
                    } else if sym == XK_DELETE {
                        let changed = if focus_idx == 0 {
                            acc_edit.delete_forward(&mut account_str)
                        } else {
                            key_edit.delete_forward(&mut api_key_str)
                        };
                        if changed {
                            dirty = true;
                        }
                    } else if let Some(ch) = typed_char_keymap(&keymap, level3, kp.detail, mods) {
                        let mut buf = [0u8; 4];
                        let s_ch = ch.encode_utf8(&mut buf);
                        let changed = if focus_idx == 0 {
                            acc_edit.insert_str(&mut account_str, s_ch)
                        } else {
                            key_edit.insert_hex_capped(&mut api_key_str, s_ch, 40)
                        };
                        if changed {
                            dirty = true;
                        }
                    }
                }
                Event::ButtonPress(bp) if bp.event == win_h.window && bp.detail == 1 => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    let shift = bp.state.contains(KeyButMask::SHIFT);
                    let w = surf.width() as i32;
                    let h = surf.height() as i32;
                    let pad = s(20);
                    let max_w = (w - pad * 2 - s(16)).max(16);
                    let (_, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
                    let (_, _, rlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
                    let fld_h = s(30);
                    let y_acc = s(18) + hlh + s(10) + rlh + s(16) + rlh + s(6);
                    let y_key = y_acc + fld_h + s(14) + rlh + s(6);

                    if py >= y_acc && py < y_acc + fld_h && px >= pad && px < w - pad {
                        focus_idx = 0;
                        acc_edit.mouse_press_x(
                            &account_str,
                            &account_str,
                            false,
                            px - (pad + s(8)),
                            max_w,
                            text,
                            scale,
                            shift,
                            Instant::now(),
                        );
                        drag_field = acc_edit.dragging.then_some(0);
                        pressed = None;
                        dirty = true;
                    } else if py >= y_key && py < y_key + fld_h && px >= pad && px < w - pad {
                        focus_idx = 1;
                        let masked: String = "•".repeat(api_key_str.chars().count());
                        key_edit.mouse_press_x(
                            &api_key_str,
                            &masked,
                            true,
                            px - (pad + s(8)),
                            max_w,
                            text,
                            scale,
                            shift,
                            Instant::now(),
                        );
                        drag_field = key_edit.dragging.then_some(1);
                        pressed = None;
                        dirty = true;
                    } else {
                        drag_field = None;
                        let can_save = has_saved_key || !api_key_str.trim().is_empty();
                        let next = hit_test_conn(px, py, w, h, has_saved_key, can_save);
                        if next != pressed {
                            pressed = next;
                            dirty = true;
                        }
                    }
                }
                Event::ButtonRelease(br) if br.event == win_h.window && br.detail == 1 => {
                    if let Some(df) = drag_field.take() {
                        if df == 0 {
                            acc_edit.mouse_release();
                        } else {
                            key_edit.mouse_release();
                        }
                        dirty = true;
                        continue;
                    }
                    if let Some(armed) = pressed.take() {
                        let (px, py) = (br.event_x as i32, br.event_y as i32);
                        let w = surf.width() as i32;
                        let h = surf.height() as i32;
                        let can_save = has_saved_key || !api_key_str.trim().is_empty();
                        if hit_test_conn(px, py, w, h, has_saved_key, can_save) == Some(armed) {
                            match armed {
                                ConnectHit::ForgetKey => {
                                    let light = !st.effective_dark();
                                    let depth = screen.root_depth;
                                    let mut repaint_dlg = || {
                                        let _ = surf.present(conn, win_h.window, win_h.gc, depth);
                                        let _ = conn.flush();
                                    };
                                    let ok = dialogs::show_confirm_dialog(
                                        conn,
                                        screen_num,
                                        win_h.window,
                                        text,
                                        scale,
                                        light,
                                        &ConfirmOpts {
                                            title: i18n::tr("Forget Key"),
                                            heading: i18n::tr("Forget your Steam Web API key?"),
                                            body: i18n::tr("This removes the saved Steam Web API key from your keyring and clears the cached owned games list."),
                                            confirm_label: i18n::tr("Forget Key"),
                                            cancel_label: i18n::tr("Cancel"),
                                            danger: true,
                                        },
                                        &mut repaint_dlg,
                                    );
                                    if ok {
                                        match webapi::forget_key() {
                                            Ok(()) => {
                                                has_saved_key = false;
                                                api_key_str.clear();
                                                key_edit.reset();
                                                status_msg = i18n::tr("Key removed and owned cache cleared.").into();
                                                status_err = false;
                                                st.reload_library();
                                            }
                                            Err(e) => {
                                                status_msg = i18n::tr_dyn(&e).into_owned();
                                                status_err = true;
                                            }
                                        }
                                    }
                                }
                                ConnectHit::Close => {
                                    open = false;
                                }
                                ConnectHit::Save => {
                                    let mut ok = true;
                                    if !account_str.trim().is_empty() {
                                        if let Err(e) = webapi::save_account(&account_str) {
                                            status_msg = i18n::tr_dyn(&e).into_owned();
                                            status_err = true;
                                            ok = false;
                                        }
                                    }
                                    if ok && !api_key_str.trim().is_empty() {
                                        if let Err(e) = webapi::save_key(&api_key_str) {
                                            status_msg = i18n::tr_dyn(&e).into_owned();
                                            status_err = true;
                                            ok = false;
                                        } else {
                                            has_saved_key = true;
                                            api_key_str.clear();
                                            key_edit.reset();
                                        }
                                    }
                                    if ok {
                                        match webapi::refresh(true, Some(account_str.as_str())) {
                                            Ok(v) => {
                                                let cnt = v["games"].as_array().map(Vec::len).unwrap_or(0);
                                                st.reload_library();
                                                st.say_toast(
                                                    format!("{} ({cnt})", i18n::tr("Steam library: connected ✓")),
                                                    4500,
                                                    false,
                                                );
                                                open = false;
                                            }
                                            Err(e) => {
                                                status_msg = i18n::tr_dyn(&e).into_owned();
                                                status_err = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        dirty = true;
                    }
                }
                _ => {}
            }
        }
        if !open || STOP.load(Ordering::SeqCst) {
            break;
        }
        if dirty {
            render_dlg(
                &mut surf,
                text,
                &pal,
                &account_str,
                &acc_edit,
                &api_key_str,
                &key_edit,
                has_saved_key,
                focus_idx,
                &status_msg,
                status_err,
                pressed,
            );
            let _ = surf.present(conn, win_h.window, win_h.gc, screen.root_depth);
            let _ = conn.flush();
        }
        stash = wait_x_or_signal(conn, xfd);
    }
    surf.release(conn);
    let _ = conn.unmap_window(win_h.window);
    let _ = conn.free_gc(win_h.gc);
    let _ = conn.destroy_window(win_h.window);
    let _ = conn.sync();
    repaint_host();
}

// ---------------------------------------------------------------------------
// Main X11 Window + Event Loop
// ---------------------------------------------------------------------------

pub fn run_window(opts: RunOptions) -> i32 {
    let t0 = Instant::now();
    i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    let sig_pipe = sig_wake_pipe();
    if let Some((rd, wr)) = sig_pipe {
        SIG_WAKE_RD.store(rd, Ordering::SeqCst);
        SIG_WAKE_WR.store(wr, Ordering::SeqCst);
    }
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as usize as libc::sighandler_t);
    }

    let sock_path = ipc::socket_path(APP, false);
    let mut _inst_lock: Option<InstanceLock> = None;
    let mut ipc_server: Option<LineServer> = None;

    if !opts.standalone && opts.shot.is_none() {
        match InstanceLock::acquire_app(APP) {
            Ok(Some(lk)) => {
                _inst_lock = Some(lk);
                ipc_server = LineServer::bind(&sock_path).ok().flatten();
            }
            Ok(None) => {
                let cmd = format!("SHOW\t{}", opts.initial_game.as_deref().unwrap_or(""));
                if let ipc::AskResult::Reply(_) = ipc::ask(&sock_path, &cmd, Duration::from_secs(3)) {
                    return 0;
                }
            }
            Err(_) => {}
        }
    }

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: X11 error: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut pkeys = PhysicalKeys::from_connection(&conn);
    let mut keymap = xkb::CoreKeymap::from_connection(&conn);
    let mut level3 = xkb::level3_mask(&conn, &keymap);
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("{APP}: no usable font found");
        return 1;
    };
    text.set_mode(match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });
    let mut icons = IconLoader::new();
    let mut covers = CoverLoader::new();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut wheel = WheelCoalescer::new();
    let mut clipboard = ClipboardManager::new(&conn).ok();

    let mut st = AppState::new(&opts);
    if st.refresh_hz.is_none() && env::var_os("NFUA_GAMES_REFRESH").is_none() {
        st.refresh_hz = enforce::refresh_hz_on(&conn, screen_num);
    }
    // Probe links (`nfua-gamemode`, `nfua-presets`, `nfua-overlay`) off the main thread!
    let (links_tx, links_rx): (mpsc::Sender<LinksSnapshot>, Receiver<LinksSnapshot>) = mpsc::channel();
    if opts.shot.is_some() {
        st.links = library::probe_links_snapshot();
    } else {
        let _ = thread::Builder::new()
            .name("nfua-games-links".into())
            .spawn(move || {
                let _ = links_tx.send(library::probe_links_snapshot());
            });
    }

    // Drift-free window geometry save/restore via WindowGeomStore (~/.config/nfua/games/windows.json)
    let geom_store = WindowGeomStore::for_app(SHORT).ok();
    let def_pw = ((DEFAULT_W as f32) * scale).round() as u32;
    let def_ph = ((DEFAULT_H as f32) * scale).round() as u32;
    let min_pw = ((MIN_W as f32) * scale).round() as u32;
    let min_ph = ((MIN_H as f32) * scale).round() as u32;
    let saved = if opts.shot.is_some() {
        SavedGeom::new(0, 0, def_pw, def_ph, false, scale)
    } else {
        geom_store
            .as_ref()
            .and_then(|gs| gs.load("main", scale))
            .unwrap_or_else(|| {
                let cx = ((screen.width_in_pixels as i32 - def_pw as i32) / 2).max(0);
                let cy = ((screen.height_in_pixels as i32 - def_ph as i32) / 2).max(0);
                SavedGeom::new(cx, cy, def_pw, def_ph, false, scale)
            })
    };
    let (wx, wy, ww, wh) = window_geom::clamp_client_to_workarea(
        &conn,
        screen_num,
        saved.x,
        saved.y,
        saved.w,
        saved.h,
        min_pw,
        min_ph,
    );

    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let Ok(win_h) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_pw,
        min_ph,
        None,
        ev_mask,
    ) else {
        eprintln!("{APP}: failed to create window");
        return 1;
    };
    window_geom::set_window_title(&conn, win_h.window, i18n::tr(DISPLAY_NAME));
    window_geom::set_wm_class(&conn, win_h.window, APP, APP);

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let mut hits = render_all_and_clamp(&mut surf, &mut text, &mut covers, &mut st, scale);
    let _ = conn.map_window(win_h.window);
    let _ = surf.present(&conn, win_h.window, win_h.gc, screen.root_depth);
    let _ = conn.flush();

    let open_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;

    if let Some(ref shot_path) = opts.shot {
        let _ = surf.save_png(shot_path);
        println!(
            "{}",
            json!({
                "open_ms": open_ms,
                "scan_ms": st.scan.scan_ms,
                "games": st.scan.games.len(),
                "shown": st.visible_cache.len(),
                "width": ww,
                "height": wh,
                "shot": shot_path,
            })
        );
        cursors.release(&conn);
        surf.release(&conn);
        return 0;
    }

    let xfd = conn.stream().as_raw_fd();
    let mut stash: Option<Event> = None;
    let cover_fd = covers.wake_fd();
    let mut running = true;
    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut last_geom_save = Instant::now();
    let mut key_table = store::key_table();
    let mut locale_watcher = FileWatcher::new(&[i18n::locale_file()]).ok();
    // The links probe thread has no wakeup fd; poll for it only until it reports.
    let mut links_pending = opts.shot.is_none();

    while running && !STOP.load(Ordering::SeqCst) {
        let mut dirty = false;

        if locale_watcher.as_mut().is_some_and(|w| !w.drain_changes().is_empty()) {
            i18n::reload_active_locale();
            key_table = store::key_table();
            window_geom::set_window_title(&conn, win_h.window, i18n::tr(DISPLAY_NAME));
            dirty = true;
        }

        // Background links snapshot ready?
        if links_pending {
            match links_rx.try_recv() {
                Ok(snap) => {
                    st.links = snap;
                    links_pending = false;
                    dirty = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => links_pending = false,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        // Background covers decoded?
        if covers.poll_completed() {
            dirty = true;
        }
        // A start wrote what it applied / what failed?
        if st.reload_launch_status() {
            dirty = true;
        }
        if st.status_watch_until.is_some_and(|t| Instant::now() >= t) {
            st.status_watch_until = None;
        }
        // Toast expiration?
        if let Some(ref toast) = st.toast {
            if Instant::now() >= toast.until {
                st.toast = None;
                dirty = true;
            }
        }

        // Poll Unix IPC socket (`PING`, `SHOW`, `QUIT`, `STATUS`, `GET`, `SET`, `SETMANY`)
        if let Some(ref mut srv) = ipc_server {
            let mut want_quit = false;
            let mut want_show: Option<String> = None;
            let mut want_reload_settings = false;
            let status_snap = st.status_map();
            srv.poll_once(|line, _pid| {
                if let Some(reply) = cli::serve_hook(
                    line,
                    &key_table,
                    || nfua_common_rs::config::read(&store::settings_path()),
                    |k, v| {
                        st.settings.save_key(k, v)?;
                        want_reload_settings = true;
                        Ok(())
                    },
                    || status_snap.clone(),
                ) {
                    return Some(reply);
                }
                if line == "PING" {
                    return Some("PONG".into());
                }
                if line == "QUIT" {
                    want_quit = true;
                    return Some("OK".into());
                }
                if let Some(rest) = line.strip_prefix("SHOW") {
                    let g = rest.strip_prefix('\t').unwrap_or("").trim().to_string();
                    want_show = Some(g);
                    return Some("OK".into());
                }
                None
            });
            if want_reload_settings {
                st.view = st.settings.start_view.clone();
                st.show_value = st.settings.show.clone();
                st.rebuild_visible();
                dirty = true;
            }
            if let Some(g) = want_show {
                window_geom::raise_and_activate(&conn, win_h.root, win_h.window);
                if !g.is_empty() {
                    if let Some(found) = st.scan.find(&g).cloned() {
                        st.select_game(&found.id);
                    }
                }
                dirty = true;
            }
            if want_quit {
                running = false;
            }
        }

        // Coalesce MotionNotify to eliminate uncomposited hover flicker
        let mut last_motion: Option<(i32, i32, u16)> = None;

        while let Some(ev) = stash.take().or_else(|| next_x_event(&conn)) {
            match ev {
                Event::Expose(ex) if ex.window == win_h.window => {
                    dirty = true;
                }
                Event::ConfigureNotify(cn) if cn.window == win_h.window => {
                    let nw = (cn.width as u32).max(1);
                    let nh = (cn.height as u32).max(1);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        surf.ensure_size(&conn, nw, nh);
                        dirty = true;
                    }
                    if last_geom_save.elapsed() > Duration::from_millis(500) {
                        if let (Some(ref gs), Some((ox, oy, ow, oh))) =
                            (&geom_store, window_geom::query_outer_geometry(&conn, win_h.root, win_h.window))
                        {
                            let _ = gs.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
                            last_geom_save = Instant::now();
                        }
                    }
                }
                Event::ClientMessage(cm) if cm.window == win_h.window => {
                    if cm.data.as_data32()[0] == win_h.wm_delete_window {
                        running = false;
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
                Event::SelectionRequest(req) => {
                    if let Some(ref clip) = clipboard {
                        clip.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(sc) => {
                    if let Some(ref mut clip) = clipboard {
                        clip.handle_selection_clear(&sc);
                    }
                }
                Event::LeaveNotify(_) => {
                    if st.hover_tile.is_some()
                        || st.hover_nav.is_some()
                        || st.hover_play
                        || st.hover_target != HoverTarget::None
                    {
                        st.hover_tile = None;
                        st.hover_nav = None;
                        st.hover_play = false;
                        st.hover_target = HoverTarget::None;
                        cursors.set(&conn, win_h.window, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::MotionNotify(mn) if mn.event == win_h.window => {
                    last_motion = Some((mn.event_x as i32, mn.event_y as i32, mn.state.into()));
                }
                Event::ButtonRelease(br) if br.event == win_h.window => {
                    if br.detail == 1 {
                        st.drag_grid_sb = None;
                        st.drag_panel_sb = None;
                        if let Some(df) = st.dragging_text.take() {
                            match df {
                                FocusField::Search => st.search_edit.mouse_release(),
                                FocusField::Env => st.env_edit.mouse_release(),
                                FocusField::Grid => {}
                            }
                            dirty = true;
                        }
                        if let Some(held) = st.pressed.take() {
                            let (px, py) = (br.event_x as i32, br.event_y as i32);
                            // Released outside the button / card it was pressed on: cancelled.
                            if held.contains(px, py) {
                                handle_click_action(
                                    held.action,
                                    py,
                                    br.root_x as i32,
                                    br.root_y as i32,
                                    &conn,
                                    screen_num,
                                    win_h.window,
                                    win_h.gc,
                                    &mut surf,
                                    &mut text,
                                    &mut icons,
                                    &mut clipboard,
                                    &mut st,
                                    scale,
                                );
                            }
                            dirty = true;
                        }
                    }
                }
                Event::ButtonPress(bp) if bp.event == win_h.window => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    let (rx, ry) = (bp.root_x as i32, bp.root_y as i32);

                    // Mouse wheel (Button 4 / 5)
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        let (fx, fy, fw, fh) = st.fps_rect;
                        if px >= fx && px < fx + fw && py >= fy && py < fy + fh {
                            if wheel.accept(dir, bp.time) {
                                if let Some(gid) = st.selected_id.clone() {
                                    let delta = if dir > 0 { 10 } else { -10 };
                                    st.update_profile(&gid, |p| {
                                        p.fps_cap = step_fps(p.fps_cap, delta);
                                    });
                                    dirty = true;
                                }
                            }
                            continue;
                        }
                        let step = ((56.0 * scale).round() as i32) * if dir > 0 { -1 } else { 1 };
                        let (mx, my, mw, mh) = st.mid_rect;
                        let (pxr, pyr, pwr, phr) = st.panel_rect;
                        if px >= mx && px < mx + mw && py >= my && py < my + mh {
                            st.grid_scroll = (st.grid_scroll + step).clamp(0, st.grid_max_scroll);
                            dirty = true;
                        } else if px >= pxr && px < pxr + pwr && py >= pyr && py < pyr + phr {
                            st.panel_scroll = (st.panel_scroll + step).clamp(0, st.panel_max_scroll);
                            dirty = true;
                        }
                        continue;
                    }

                    // Right-click (Button 3) -> native context menu via `show_context_menu_with_expose`
                    if bp.detail == 3 {
                        if let Some(hit) = hits.iter().rev().find(|h| h.contains(px, py)) {
                            let gid_opt = match &hit.action {
                                HitAction::GridTile(id) | HitAction::ListRow(id) => Some(id.clone()),
                                _ => None,
                            };
                            if let Some(gid) = gid_opt {
                                st.select_game(&gid);
                                hits = render_all_and_clamp(&mut surf, &mut text, &mut covers, &mut st, scale);
                                let _ = surf.present(&conn, win_h.window, win_h.gc, screen.root_depth);
                                let _ = conn.flush();
                                open_game_context_menu(
                                    &conn,
                                    screen_num,
                                    win_h.window,
                                    win_h.gc,
                                    &mut surf,
                                    &mut text,
                                    &mut icons,
                                    &mut clipboard,
                                    &mut st,
                                    &gid,
                                    rx,
                                    ry,
                                    scale,
                                );
                                dirty = true;
                            }
                        }
                        continue;
                    }

                    // Left-click (Button 1)
                    if bp.detail == 1 {
                        // Commit env edit if clicking away from Env field
                        let prev_focus = st.focus;
                        let shift = bp.state.contains(KeyButMask::SHIFT);
                        let s_px = |v: i32| ((v as f32) * scale).round() as i32;
                        let hit_rect = hits.iter().rev().find(|h| h.contains(px, py)).cloned();
                        let hit_clone = hit_rect.as_ref().map(|h| h.action.clone());
                        let is_env_hit = matches!(hit_clone, Some(HitAction::EnvField));
                        if prev_focus == FocusField::Env && !is_env_hit {
                            st.env_select_all = false;
                            commit_env_edit(&mut st);
                        }
                        st.focus = match hit_clone {
                            Some(HitAction::SearchBox) => FocusField::Search,
                            Some(HitAction::EnvField) => FocusField::Env,
                            _ => FocusField::Grid,
                        };
                        st.dragging_text = None;
                        if matches!(hit_clone, Some(HitAction::SearchBox)) {
                            let (sx, _, sw, _) = st.search_rect;
                            let tx = sx + s_px(8) + s_px(16) + s_px(6);
                            let right_pad = if st.search_text.is_empty() { s_px(8) } else { s_px(26) };
                            let max_w = (sx + sw - right_pad - tx).max(16);
                            st.search_edit.mouse_press_x(
                                &st.search_text,
                                &st.search_text,
                                false,
                                px - tx,
                                max_w,
                                &mut text,
                                scale,
                                shift,
                                Instant::now(),
                            );
                            st.dragging_text = st.search_edit.dragging.then_some(FocusField::Search);
                            st.pressed = None;
                            dirty = true;
                            continue;
                        }
                        if matches!(hit_clone, Some(HitAction::EnvField)) {
                            let (ex, _, ew, _) = st.env_rect;
                            let tx = ex + s_px(8);
                            let max_w = (ew - s_px(16)).max(16);
                            st.env_edit.mouse_press_x(
                                &st.env_edit_text,
                                &st.env_edit_text,
                                false,
                                px - tx,
                                max_w,
                                &mut text,
                                scale,
                                shift,
                                Instant::now(),
                            );
                            st.dragging_text = st.env_edit.dragging.then_some(FocusField::Env);
                            st.env_select_all = false;
                            st.pressed = None;
                            dirty = true;
                            continue;
                        }
                        st.pressed = None;
                        if let Some(held) = hit_rect.filter(|h| h.action.on_release()) {
                            st.pressed = Some(held);
                        } else if let Some(action) = hit_clone {
                            handle_click_action(
                                action,
                                py,
                                rx,
                                ry,
                                &conn,
                                screen_num,
                                win_h.window,
                                win_h.gc,
                                &mut surf,
                                &mut text,
                                &mut icons,
                                &mut clipboard,
                                &mut st,
                                scale,
                            );
                        }
                        dirty = true;
                    }
                }
                Event::KeyPress(kp) if kp.event == win_h.window => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    let mods: u16 = kp.state.into();
                    let ctrl = (mods & u16::from(KeyButMask::CONTROL)) != 0;
                    let shift = (mods & u16::from(KeyButMask::SHIFT)) != 0;

                    if sym == XK_F1 {
                        let light = !st.effective_dark();
                        let depth = screen.root_depth;
                        let mut repaint = || {
                            let _ = surf.present(&conn, win_h.window, win_h.gc, depth);
                            let _ = conn.flush();
                        };
                        dialogs::show_about_dialog(
                            &conn,
                            screen_num,
                            win_h.window,
                            &mut text,
                            scale,
                            light,
                            &AboutInfo {
                                app_name: i18n::tr(DISPLAY_NAME),
                                version: VERSION,
                                summary: i18n::tr("One launcher for Steam, Heroic, Lutris, and local games with per-game Game Mode, overlay, Proton, and 1-click Apply & Play."),
                                bullets: &[
                                    i18n::tr("Native Steam VDF/ACF + appinfo + Heroic + Lutris scanner"),
                                    i18n::tr("What to play? weighted picker, optionally with not-installed games"),
                                    i18n::tr("1-click Apply & Play for pending Steam launch options"),
                                    i18n::tr("200% HiDPI Esports look with async cover art loading"),
                                ],
                                shortcuts: &[
                                    (i18n::tr("Ctrl+F"), i18n::tr("Focus search box")),
                                    ("Enter", i18n::tr("Play / Apply & Play selected game")),
                                    (i18n::tr("Arrows / Home / End"), i18n::tr("Navigate game grid or list")),
                                    (i18n::tr("Menu / Right-click"), i18n::tr("Open game context menu")),
                                    (i18n::tr("F5 / Ctrl+R"), i18n::tr("Reload libraries")),
                                    ("Esc", i18n::tr("Clear search")),
                                    ("F1", i18n::tr("About Game Library")),
                                ],
                                footer: i18n::tr("NFUA OS — Native Rust Game Library"),
                            },
                            &mut repaint,
                        );
                        dirty = true;
                        continue;
                    }
                    if ctrl && (sym == b'f' as u32 || sym == b'F' as u32) {
                        st.focus = FocusField::Search;
                        st.search_edit.select_all(&st.search_text);
                        dirty = true;
                        continue;
                    }
                    if sym == XK_F5 || (ctrl && (sym == b'r' as u32 || sym == b'R' as u32)) {
                        covers.clear();
                        st.reload_library();
                        dirty = true;
                        continue;
                    }
                    if ctrl && (sym == b'q' as u32 || sym == b'Q' as u32) {
                        running = false;
                        continue;
                    }

                    match st.focus {
                        FocusField::Search => {
                            if sym == XK_ESCAPE {
                                if !st.search_text.is_empty() {
                                    st.search_text.clear();
                                    st.search_edit.reset();
                                    st.rebuild_visible();
                                }
                                st.focus = FocusField::Grid;
                                dirty = true;
                            } else if sym == XK_RETURN || sym == XK_KP_ENTER || sym == XK_TAB {
                                st.focus = FocusField::Grid;
                                dirty = true;
                            } else if ctrl {
                                if sym == b'a' as u32 || sym == b'A' as u32 {
                                    st.search_edit.select_all(&st.search_text);
                                    dirty = true;
                                } else if sym == b'c' as u32 || sym == b'C' as u32 {
                                    if let (Some(sel), Some(clip)) = (
                                        st.search_edit.selected_text(&st.search_text),
                                        clipboard.as_mut(),
                                    ) {
                                        clip.set_text(&conn, win_h.window, sel);
                                    }
                                } else if sym == b'x' as u32 || sym == b'X' as u32 {
                                    if let Some(sel) = st.search_edit.selected_text(&st.search_text) {
                                        if let Some(ref mut clip) = clipboard {
                                            clip.set_text(&conn, win_h.window, sel);
                                        }
                                        st.search_edit.delete_selection(&mut st.search_text);
                                        st.rebuild_visible();
                                        dirty = true;
                                    }
                                } else if sym == b'v' as u32 || sym == b'V' as u32 {
                                    if let Some(ref mut clip) = clipboard {
                                        if let Some(pasted) = clip.read_text(
                                            &conn,
                                            win_h.window,
                                            false,
                                            Duration::from_millis(120),
                                        ) {
                                            if st.search_edit.insert_str(
                                                &mut st.search_text,
                                                &paste_line(&pasted),
                                            ) {
                                                st.rebuild_visible();
                                                dirty = true;
                                            }
                                        }
                                    }
                                }
                            } else if sym == XK_LEFT {
                                st.search_edit.move_left(&st.search_text, shift);
                                dirty = true;
                            } else if sym == XK_RIGHT {
                                st.search_edit.move_right(&st.search_text, shift);
                                dirty = true;
                            } else if sym == XK_HOME {
                                st.search_edit.move_home(&st.search_text, shift);
                                dirty = true;
                            } else if sym == XK_END {
                                st.search_edit.move_end(&st.search_text, shift);
                                dirty = true;
                            } else if sym == XK_BACKSPACE {
                                if st.search_edit.backspace(&mut st.search_text) {
                                    st.rebuild_visible();
                                    dirty = true;
                                }
                            } else if sym == XK_DELETE {
                                if st.search_edit.delete_forward(&mut st.search_text) {
                                    st.rebuild_visible();
                                    dirty = true;
                                }
                            } else if let Some(ch) = typed_char_keymap(&keymap, level3, kp.detail, mods) {
                                let mut buf = [0u8; 4];
                                if st.search_edit.insert_str(
                                    &mut st.search_text,
                                    ch.encode_utf8(&mut buf),
                                ) {
                                    st.rebuild_visible();
                                    dirty = true;
                                }
                            }
                        }
                        FocusField::Env => {
                            if sym == XK_ESCAPE {
                                st.env_edit_gid = None;
                                st.sync_env_field();
                                st.env_select_all = false;
                                st.focus = FocusField::Grid;
                                dirty = true;
                            } else if sym == XK_RETURN || sym == XK_KP_ENTER || sym == XK_TAB {
                                st.env_select_all = false;
                                commit_env_edit(&mut st);
                                st.focus = FocusField::Grid;
                                dirty = true;
                            } else if ctrl {
                                if sym == b'a' as u32 || sym == b'A' as u32 {
                                    st.env_edit.select_all(&st.env_edit_text);
                                    st.env_select_all = st.env_edit.sel_range(&st.env_edit_text).is_some();
                                    dirty = true;
                                } else if sym == b'u' as u32 || sym == b'U' as u32 {
                                    st.env_edit_text.clear();
                                    st.env_edit.reset();
                                    st.env_select_all = false;
                                    dirty = true;
                                } else if sym == b'c' as u32 || sym == b'C' as u32 {
                                    if let (Some(sel), Some(clip)) = (
                                        st.env_edit.selected_text(&st.env_edit_text),
                                        clipboard.as_mut(),
                                    ) {
                                        clip.set_text(&conn, win_h.window, sel);
                                    }
                                } else if sym == b'x' as u32 || sym == b'X' as u32 {
                                    if let Some(sel) = st.env_edit.selected_text(&st.env_edit_text) {
                                        if let Some(ref mut clip) = clipboard {
                                            clip.set_text(&conn, win_h.window, sel);
                                        }
                                        st.env_edit.delete_selection(&mut st.env_edit_text);
                                        st.env_select_all = false;
                                        dirty = true;
                                    }
                                } else if sym == b'v' as u32 || sym == b'V' as u32 {
                                    if let Some(ref mut clip) = clipboard {
                                        if let Some(pasted) = clip.read_text(
                                            &conn,
                                            win_h.window,
                                            false,
                                            Duration::from_millis(120),
                                        ) {
                                            if st.env_edit.insert_str(
                                                &mut st.env_edit_text,
                                                &paste_line(&pasted),
                                            ) {
                                                st.env_select_all = false;
                                                dirty = true;
                                            }
                                        }
                                    }
                                }
                            } else if sym == XK_LEFT {
                                st.env_edit.move_left(&st.env_edit_text, shift);
                                st.env_select_all = false;
                                dirty = true;
                            } else if sym == XK_RIGHT {
                                st.env_edit.move_right(&st.env_edit_text, shift);
                                st.env_select_all = false;
                                dirty = true;
                            } else if sym == XK_HOME {
                                st.env_edit.move_home(&st.env_edit_text, shift);
                                st.env_select_all = false;
                                dirty = true;
                            } else if sym == XK_END {
                                st.env_edit.move_end(&st.env_edit_text, shift);
                                st.env_select_all = false;
                                dirty = true;
                            } else if sym == XK_BACKSPACE {
                                if st.env_edit.backspace(&mut st.env_edit_text) {
                                    st.env_select_all = false;
                                    dirty = true;
                                }
                            } else if sym == XK_DELETE {
                                if st.env_edit.delete_forward(&mut st.env_edit_text) {
                                    st.env_select_all = false;
                                    dirty = true;
                                }
                            } else if let Some(ch) = typed_char_keymap(&keymap, level3, kp.detail, mods) {
                                let mut buf = [0u8; 4];
                                if st.env_edit.insert_str(
                                    &mut st.env_edit_text,
                                    ch.encode_utf8(&mut buf),
                                ) {
                                    st.env_select_all = false;
                                    dirty = true;
                                }
                            }
                        }
                        FocusField::Grid => {
                            if sym == XK_ESCAPE {
                                if !st.search_text.is_empty() {
                                    st.search_text.clear();
                                    st.search_edit.reset();
                                    st.rebuild_visible();
                                    dirty = true;
                                } else if st.picks_open {
                                    st.picks_open = false;
                                    dirty = true;
                                }
                            } else if sym == XK_RETURN || sym == XK_KP_ENTER {
                                if let Some(gid) = st.selected_id.clone() {
                                    let depth = screen.root_depth;
                                    let mut repaint = || {
                                        let _ = surf.present(&conn, win_h.window, win_h.gc, depth);
                                        let _ = conn.flush();
                                    };
                                    st.trigger_play(&gid, (&conn, screen_num, win_h.window), &mut text, scale, &mut repaint);
                                    dirty = true;
                                }
                            } else if sym == XK_MENU {
                                if let Some(gid) = st.selected_id.clone() {
                                    let (mx, my, _, _) = st.mid_rect;
                                    let (ox, oy, _, _) = window_geom::query_outer_geometry(&conn, win_h.root, win_h.window)
                                        .unwrap_or((wx, wy, cur_w, cur_h));
                                    open_game_context_menu(
                                        &conn,
                                        screen_num,
                                        win_h.window,
                                        win_h.gc,
                                        &mut surf,
                                        &mut text,
                                        &mut icons,
                                        &mut clipboard,
                                        &mut st,
                                        &gid,
                                        ox + mx + 80,
                                        oy + my + 80,
                                        scale,
                                    );
                                    dirty = true;
                                }
                            } else if navigate_grid_key(&mut st, sym) {
                                dirty = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Process coalesced MotionNotify once per frame
        if let Some((mx, my, state_bits)) = last_motion {
            let left_down = (state_bits & u16::from(KeyButMask::BUTTON1)) != 0;
            if left_down {
                if let Some(df) = st.dragging_text {
                    let s_px = |v: i32| ((v as f32) * scale).round() as i32;
                    let changed = match df {
                        FocusField::Search => {
                            let (sx, _, sw, _) = st.search_rect;
                            let tx = sx + s_px(8) + s_px(16) + s_px(6);
                            let right_pad = if st.search_text.is_empty() { s_px(8) } else { s_px(26) };
                            let max_w = (sx + sw - right_pad - tx).max(16);
                            st.search_edit.mouse_drag_x(&st.search_text, mx - tx, max_w, &mut text, scale)
                        }
                        FocusField::Env => {
                            let (ex, _, ew, _) = st.env_rect;
                            let tx = ex + s_px(8);
                            let max_w = (ew - s_px(16)).max(16);
                            st.env_edit.mouse_drag_x(&st.env_edit_text, mx - tx, max_w, &mut text, scale)
                        }
                        FocusField::Grid => false,
                    };
                    if changed {
                        dirty = true;
                    }
                    cursors.set(&conn, win_h.window, CursorKind::Text);
                } else if let Some((sb, grab)) = st.drag_grid_sb {
                    st.grid_scroll = sb.drag_scroll(my, grab);
                    dirty = true;
                } else if let Some((sb, grab)) = st.drag_panel_sb {
                    st.panel_scroll = sb.drag_scroll(my, grab);
                    dirty = true;
                }
            }
            let hit = hits.iter().rev().find(|h| h.contains(mx, my));
            let cur_kind = hit.map(|h| h.cursor).unwrap_or(CursorKind::Arrow);
            cursors.set(&conn, win_h.window, cur_kind);
            let new_hov_tile = hit.and_then(|h| match &h.action {
                HitAction::GridTile(id) | HitAction::ListRow(id) => Some(id.clone()),
                _ => None,
            });
            let new_hov_nav = hit.and_then(|h| match &h.action {
                HitAction::NavItem(k) => Some(k.clone()),
                _ => None,
            });
            let new_hov_play = hit.is_some_and(|h| matches!(h.action, HitAction::PlayBtn));
            let new_hov_target = hit
                .map(|h| hover_target_for_action(&h.action))
                .unwrap_or(HoverTarget::None);
            if new_hov_tile != st.hover_tile
                || new_hov_nav != st.hover_nav
                || new_hov_play != st.hover_play
                || new_hov_target != st.hover_target
            {
                st.hover_tile = new_hov_tile;
                st.hover_nav = new_hov_nav;
                st.hover_play = new_hov_play;
                st.hover_target = new_hov_target;
                dirty = true;
            }
        }

        if !running || STOP.load(Ordering::SeqCst) {
            break;
        }

        if dirty {
            hits = render_all_and_clamp(&mut surf, &mut text, &mut covers, &mut st, scale);
            let _ = surf.present(&conn, win_h.window, win_h.gc, screen.root_depth);
            let _ = conn.flush();
        }

        if !running || STOP.load(Ordering::SeqCst) {
            break;
        }

        // Wait cleanly in `poll(2)` on X11 fd + cover wakeup fd + IPC socket fd
        let mut pfds = Vec::with_capacity(6);
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        if cover_fd >= 0 {
            pfds.push(libc::pollfd {
                fd: cover_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some((rd, _)) = sig_pipe {
            pfds.push(libc::pollfd {
                fd: rd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref lw) = locale_watcher {
            pfds.push(libc::pollfd {
                fd: lw.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = ipc_server {
            pfds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                pfds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        // An event already queued inside x11rb (read while waiting for a reply) leaves the
        // socket unreadable: take it now and skip the wait instead of sleeping on it.
        stash = next_x_event(&conn);
        if stash.is_some() {
            continue;
        }
        let has_ipc_clients = ipc_server.as_ref().is_some_and(|srv| !srv.client_fds().is_empty());
        let mut timeout_ms = main_loop_timeout_ms(
            st.toast.as_ref().map(|t| t.until),
            links_pending,
            has_ipc_clients,
            Instant::now(),
        );
        if st.status_watch_until.is_some() {
            timeout_ms = if timeout_ms < 0 { 1000 } else { timeout_ms.min(1000) };
        }
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
    }

    // Persist outer geometry cleanly on exit
    if let (Some(ref gs), Some((ox, oy, ow, oh))) =
        (&geom_store, window_geom::query_outer_geometry(&conn, win_h.root, win_h.window))
    {
        let _ = gs.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
    }
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.free_gc(win_h.gc);
    let _ = conn.destroy_window(win_h.window);
    let _ = conn.flush();
    0
}

/// `poll(2)` timeout for the main loop: block forever (`-1`, 0 idle wakeups) unless a
/// toast must expire, the links probe is still running, or an IPC client is connected
/// (the server drops idle clients on its own clock).
fn main_loop_timeout_ms(
    toast_until: Option<Instant>,
    links_pending: bool,
    has_ipc_clients: bool,
    now: Instant,
) -> i32 {
    let mut t: i32 = -1;
    let mut take = |ms: i32| {
        t = if t < 0 { ms } else { t.min(ms) };
    };
    if let Some(until) = toast_until {
        let left = until.saturating_duration_since(now).as_millis();
        take((left.min(60_000) as i32).saturating_add(1));
    }
    if links_pending {
        take(100);
    }
    if has_ipc_clients {
        take(250);
    }
    t
}

#[allow(clippy::too_many_arguments)]
fn handle_click_action(
    action: HitAction,
    py: i32,
    rx: i32,
    ry: i32,
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    clipboard: &mut Option<ClipboardManager>,
    st: &mut AppState,
    scale: f32,
) {
    let depth = conn.setup().roots[screen_num].root_depth;
    let light = !st.effective_dark();
    let (win_ox, win_oy) = window_geom::query_outer_geometry(conn, conn.setup().roots[screen_num].root, win)
        .map(|(x, y, _, _)| (x, y))
        .unwrap_or((rx, ry));

    match action {
        HitAction::SearchBox => {
            st.focus = FocusField::Search;
        }
        HitAction::SearchClear => {
            st.search_text.clear();
            st.search_edit.reset();
            st.rebuild_visible();
        }
        HitAction::ShowSeg(v) => {
            st.show_value = v.clone();
            let _ = st.settings.save_key("show", json!(v));
            st.grid_scroll = 0;
            st.rebuild_visible();
        }
        HitAction::SortCombo(ax, ay) => {
            let items: Vec<MenuItem> = SORTS
                .iter()
                .map(|&(k, lbl)| {
                    MenuItem::action(k, i18n::tr(lbl)).with_mark(if st.settings.sort == k {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    })
                })
                .collect();
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            if let Some(picked) = context_menu::show_context_menu_with_expose(
                conn,
                screen_num,
                text,
                icons,
                &items,
                win_ox + ax,
                win_oy + ay,
                scale,
                None,
                Some(light),
                Some(&mut repaint),
            ) {
                let _ = st.settings.save_key("sort", json!(picked));
                st.list_sort_col = "none".into();
                let _ = st.settings.save_key("list_sort", json!("none"));
                st.rebuild_visible();
            }
        }
        HitAction::TilesCombo(ax, ay) => {
            let cur = if st.settings.layout == "list" {
                "list"
            } else {
                st.settings.tile_size.as_str()
            };
            let items: Vec<MenuItem> = TILE_VIEWS
                .iter()
                .map(|&(k, lbl)| {
                    MenuItem::action(k, i18n::tr(lbl)).with_mark(if cur == k {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    })
                })
                .collect();
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            if let Some(picked) = context_menu::show_context_menu_with_expose(
                conn,
                screen_num,
                text,
                icons,
                &items,
                win_ox + ax,
                win_oy + ay,
                scale,
                None,
                Some(light),
                Some(&mut repaint),
            ) {
                if picked == "list" {
                    let _ = st.settings.save_key("layout", json!("list"));
                } else {
                    let _ = st.settings.save_key("layout", json!("tiles"));
                    let _ = st.settings.save_key("tile_size", json!(picked));
                }
                st.grid_scroll = 0;
                st.rebuild_visible();
            }
        }
        HitAction::WhatToPlay => {
            let again = st.picks_open;
            st.run_what_to_play(again, &[]);
        }
        HitAction::AddGame(ax, ay) => {
            let items = vec![
                MenuItem::action("file", i18n::tr("From a setup file or program...")),
                MenuItem::action("folder", i18n::tr("From an unpacked game folder...")),
            ];
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            if let Some(picked) = context_menu::show_context_menu_with_expose(
                conn,
                screen_num,
                text,
                icons,
                &items,
                win_ox + ax,
                win_oy + ay,
                scale,
                None,
                Some(light),
                Some(&mut repaint),
            ) {
                if picked == "file" {
                    let chosen = pick_via_filedialog(
                        false,
                        i18n::tr("Select Setup File or Game Program"),
                        Some("Programs & Setups|*.exe;*.msi;*.sh;*.AppImage"),
                    );
                    show_installer_wizard_dialog(
                        conn,
                        screen_num,
                        win,
                        text,
                        st,
                        chosen,
                        None,
                        scale,
                        &mut repaint,
                    );
                } else {
                    let chosen_dir = pick_via_filedialog(true, i18n::tr("Select Unpacked Game Folder"), None);
                    let exe_in_dir = chosen_dir
                        .as_deref()
                        .and_then(|d| setup::find_exe_candidates(d).into_iter().next())
                        .or(chosen_dir);
                    show_installer_wizard_dialog(
                        conn,
                        screen_num,
                        win,
                        text,
                        st,
                        exe_in_dir,
                        Some("add"),
                        scale,
                        &mut repaint,
                    );
                }
            }
        }
        HitAction::OpenSettings => {
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            show_settings_dialog(conn, screen_num, win, text, st, scale, &mut repaint);
        }
        HitAction::Refresh => {
            st.reload_library();
            st.say_toast(
                format!(
                    "{}: {} ({} {})",
                    i18n::tr("Games"),
                    st.scan.games.len(),
                    st.scan.scan_ms,
                    i18n::tr("ms")
                ),
                2500,
                false,
            );
        }
        HitAction::NavItem(view) => {
            st.view = view.clone();
            if view != "hidden" {
                let _ = st.settings.save_key("start_view", json!(view));
            }
            st.grid_scroll = 0;
            st.rebuild_visible();
        }
        HitAction::SteamSetupBtn | HitAction::SetupCardYes => {
            st.apply_all_steam_setup();
        }
        HitAction::SteamUndoBtn => {
            st.undo_all_steam_setup();
        }
        HitAction::SetupCardNo => {
            let _ = st.settings.save_key("steam_setup_asked", json!(true));
            st.say_toast(i18n::tr("You can set up your Steam games later at the bottom left."), 4000, false);
        }
        HitAction::ConnectSteamBtn => {
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            show_connect_steam_dialog(conn, screen_num, win, text, st, scale, &mut repaint);
        }
        HitAction::PickCover(gid) => {
            st.select_game(&gid);
        }
        HitAction::PickPlay(gid) => {
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            st.trigger_play(&gid, (conn, screen_num, win), text, scale, &mut repaint);
        }
        HitAction::PickSnooze(gid) => {
            let _ = store::snooze_game(&gid);
            let name = st
                .scan
                .games
                .iter()
                .find(|g| g.id == gid)
                .map(|g| g.name.clone())
                .unwrap_or_else(|| gid.clone());
            st.say_toast(format!("{name} — {}", i18n::tr("Not this one")), 3000, false);
            let keep: Vec<String> = st
                .picks
                .iter()
                .filter(|p| p.id != gid)
                .map(|p| p.id.clone())
                .collect();
            st.run_what_to_play(false, &keep);
        }
        HitAction::PickToggleNotInstalled => {
            let next = !st.settings.pick_not_installed;
            let _ = st.settings.save_key("pick_not_installed", json!(next));
            st.run_what_to_play(false, &[]);
        }
        HitAction::PickShuffle => {
            st.run_what_to_play(true, &[]);
        }
        HitAction::PickClose => {
            st.picks_open = false;
        }
        HitAction::GridTile(gid) | HitAction::ListRow(gid) => {
            let is_dbl = st.last_click_gid.as_deref() == Some(gid.as_str())
                && st.last_click_time.elapsed() < Duration::from_millis(400);
            st.last_click_gid = Some(gid.clone());
            st.last_click_time = Instant::now();
            st.select_game(&gid);
            if is_dbl {
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                st.trigger_play(&gid, (conn, screen_num, win), text, scale, &mut repaint);
            }
        }
        HitAction::ListHeader(col) => {
            if st.list_sort_col == col {
                st.list_sort_desc = !st.list_sort_desc;
            } else {
                st.list_sort_col = col.clone();
                st.list_sort_desc = false;
            }
            let _ = st.settings.save_key("list_sort", json!(st.list_sort_col));
            let _ = st.settings.save_key("list_sort_desc", json!(st.list_sort_desc));
            st.rebuild_visible();
        }
        HitAction::GridScrollbar(sb) => {
            if let Some((grab, jump)) = sb.on_press(sb.track_x, py) {
                if let Some(ns) = jump {
                    st.grid_scroll = ns;
                }
                st.drag_grid_sb = Some((sb, grab));
            }
        }
        HitAction::PanelScrollbar(sb) => {
            if let Some((grab, jump)) = sb.on_press(sb.track_x, py) {
                if let Some(ns) = jump {
                    st.panel_scroll = ns;
                }
                st.drag_panel_sb = Some((sb, grab));
            }
        }
        HitAction::PlayBtn => {
            if let Some(gid) = st.selected_id.clone() {
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                st.trigger_play(&gid, (conn, screen_num, win), text, scale, &mut repaint);
            }
        }
        HitAction::FavToggle => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.favourite = !p.favourite);
            }
        }
        HitAction::PendingApplyBtn => {
            match st.close_steam_and_apply_options() {
                Ok(n) => {
                    st.reload_library();
                    st.say_toast(
                        format!("{} ({n})", i18n::tr("Your Steam games are set up.")),
                        4000,
                        false,
                    );
                }
                Err(e) => st.say_toast(i18n::tr_dyn(&e).into_owned(), 6000, true),
            }
        }
        HitAction::GmSeg(val) => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.game_mode = val);
            }
        }
        HitAction::CpuCombo(ax, ay) => {
            if let Some(gid) = st.selected_id.clone() {
                let cur = st.profile_of(&gid).cpu_mode;
                let sched_active = is_nfua_sched_active();
                let items: Vec<MenuItem> = CPU_MODES
                    .iter()
                    .map(|&(k, _lbl)| {
                        let txt = cpu_mode_display_label(k, st.links.cpu_mode.as_deref(), sched_active);
                        MenuItem::action(k, txt).with_mark(if cur == k {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        })
                    })
                    .collect();
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(picked) = context_menu::show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text,
                    icons,
                    &items,
                    win_ox + ax,
                    win_oy + ay,
                    scale,
                    None,
                    Some(light),
                    Some(&mut repaint),
                ) {
                    st.update_profile(&gid, |p| p.cpu_mode = picked);
                }
            }
        }
        HitAction::FpsUp => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.fps_cap = step_fps(p.fps_cap, 10));
            }
        }
        HitAction::FpsDown => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.fps_cap = step_fps(p.fps_cap, -10));
            }
        }
        HitAction::FpsField => {
            if let Some(gid) = st.selected_id.clone() {
                // Quick cycle: none -> 60 -> 120 -> 144 -> 160 -> 240 -> Hz - 3 -> none
                let next = match st.profile_of(&gid).fps_cap {
                    0 => 60,
                    1..=60 => 120,
                    61..=120 => 144,
                    121..=144 => 160,
                    145..=160 => 240,
                    161.. => FPS_AUTO,
                    _ => 0,
                };
                st.update_profile(&gid, |p| p.fps_cap = next);
            }
        }
        HitAction::HudCombo(ax, ay) => {
            if let Some(gid) = st.selected_id.clone() {
                let cur = st.profile_of(&gid).hud;
                let items: Vec<MenuItem> = HUD_MODES
                    .iter()
                    .map(|&(k, lbl)| {
                        let txt = if k == "default" {
                            match st.links.hud.as_deref() {
                                Some(h) => format!("{} ({})", i18n::tr("Leave as it is"), i18n::tr_dyn(h)),
                                None => i18n::tr(lbl).to_string(),
                            }
                        } else {
                            i18n::tr(lbl).to_string()
                        };
                        MenuItem::action(k, txt).with_mark(if cur == k {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        })
                    })
                    .collect();
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(picked) = context_menu::show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text,
                    icons,
                    &items,
                    win_ox + ax,
                    win_oy + ay,
                    scale,
                    None,
                    Some(light),
                    Some(&mut repaint),
                ) {
                    st.update_profile(&gid, |p| p.hud = picked);
                }
            }
        }
        HitAction::PresetCombo(ax, ay) => {
            if let Some(gid) = st.selected_id.clone() {
                let cur = st.profile_of(&gid).preset;
                let mut items = vec![MenuItem::action("", i18n::tr("None")).with_mark(if cur.is_empty() {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                })];
                for p in &st.links.presets {
                    items.push(MenuItem::action(&p.id, i18n::tr_dyn(&p.name)).with_mark(if cur == p.id {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    }));
                }
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(picked) = context_menu::show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text,
                    icons,
                    &items,
                    win_ox + ax,
                    win_oy + ay,
                    scale,
                    None,
                    Some(light),
                    Some(&mut repaint),
                ) {
                    st.update_profile(&gid, |p| p.preset = picked);
                }
            }
        }
        HitAction::RestoreToggle => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.restore_after = !p.restore_after);
            }
        }
        HitAction::SteamOptToggle => {
            if let Some(gid) = st.selected_id.clone() {
                let cur_on = {
                    let p = st.profile_of(&gid);
                    let g_has = st
                        .selected_game()
                        .is_some_and(library::has_wrapper);
                    p.steam_option == "on"
                        || (p.steam_option == "default" && (st.settings.steam_options_all || g_has))
                };
                st.update_profile(&gid, |p| {
                    p.steam_option = if cur_on { "off".into() } else { "on".into() };
                });
            }
        }
        HitAction::AdvToggle => {
            st.advanced_open = !st.advanced_open;
        }
        HitAction::UiModeSeg(mode) => {
            if st.settings.ui_mode != mode {
                if let Err(e) = st.settings.save_key("ui_mode", json!(mode)) {
                    // A read-only config still switches the view for this window.
                    st.settings.ui_mode = mode;
                    st.say_toast(i18n::tr_dyn(&e).into_owned(), 4000, true);
                }
                st.panel_scroll = 0;
            }
        }
        HitAction::EasyProfile(id) => {
            if let Some(gid) = st.selected_id.clone() {
                st.set_easy_profile(&gid, &id);
            }
        }
        HitAction::EasyHud(v) => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.hud = v);
            }
        }
        HitAction::VsyncSeg(v) => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.vsync = v);
            }
        }
        HitAction::CopyWrapBtn => {
            if let Some(g) = st.selected_game() {
                let lo = library::compose_launch_option(Some(g));
                if let Some(ref mut clip) = clipboard {
                    clip.set_text(conn, win, lo.clone());
                }
                st.say_toast(format!("{}: {lo}", i18n::tr("Copied")), 3000, false);
            }
        }
        HitAction::EnvField => {
            st.focus = FocusField::Env;
        }
        HitAction::ToolBtn(tool) => {
            if let Some(gid) = st.selected_id.clone() {
                st.trigger_tool(&gid, &tool);
            }
        }
        HitAction::Wow64Toggle => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| {
                    p.wow64 = if p.wow64 == "off" { "on".into() } else { "off".into() };
                });
            }
        }
        HitAction::ChooseCoverBtn => {
            if let Some(gid) = st.selected_id.clone() {
                if let Some(src) = pick_via_filedialog(
                    false,
                    i18n::tr("Choose Cover Image"),
                    Some("Images|*.png;*.jpg;*.jpeg;*.webp;*.bmp;*.gif"),
                ) {
                    let ext = src
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_ascii_lowercase())
                        .filter(|e| matches!(e.as_str(), "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif"))
                        .unwrap_or_else(|| "png".into());
                    let safe_id: String = gid
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                        .collect();
                    let dest_dir = store::cache_dir().join("custom-covers");
                    let dest = dest_dir.join(format!("{safe_id}.{ext}"));
                    let copy_res = std::fs::create_dir_all(&dest_dir)
                        .and_then(|_| std::fs::copy(&src, &dest));
                    match copy_res {
                        Ok(_) => {
                            let dest_str = dest.to_string_lossy().into_owned();
                            st.update_profile(&gid, |p| p.cover = dest_str.clone());
                            st.reload_library();
                            st.say_toast(i18n::tr("Custom cover updated."), 3000, false);
                        }
                        Err(e) => {
                            st.say_toast(format!("{}: {e}", i18n::tr("Choose Cover Image")), 4500, true);
                        }
                    }
                }
            }
        }
        HitAction::HideToggle => {
            if let Some(gid) = st.selected_id.clone() {
                st.update_profile(&gid, |p| p.hidden = !p.hidden);
            }
        }
        HitAction::UninstallBtn => {
            if let Some(gid) = st.selected_id.clone() {
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                trigger_uninstall(st, &gid, (conn, screen_num, win), text, scale, &mut repaint);
            }
        }
    }
}

/// Shared uninstall path used by both the detail panel's Uninstall button and the right-click
/// context menu. Steam games open `steam://uninstall/<appid>`; local/non-Steam games show
/// a local confirmation dialog with the exact trash & untouched paths.
fn trigger_uninstall(
    st: &mut AppState,
    gid: &str,
    xwin: (&RustConnection, usize, u32),
    text: &mut TextEngine,
    scale: f32,
    repaint: &mut dyn FnMut(),
) {
    let (conn, screen_num, win) = xwin;
    let light = !st.effective_dark();
    let Some(g) = st.scan.games.iter().find(|g| g.id == gid).cloned() else {
        return;
    };
    if g.source == "steam" {
        st.trigger_steam_action(gid, "uninstall");
        return;
    }
    if let Some(why) = library::automation_gate() {
        st.say_toast(i18n::tr_dyn(&why).into_owned(), 6000, true);
        return;
    }
    match setup::uninstall_plan(&g) {
        Ok(plan) => {
            let title = format!("{} — {}", i18n::tr("Uninstall"), g.name);
            let heading = format!("{} — {}?", i18n::tr("Uninstall"), g.name);
            let mut body = plan
                .trash
                .iter()
                .map(|p| format!("• {}", p.to_string_lossy()))
                .collect::<Vec<_>>()
                .join("\n");
            if !plan.keeps.is_empty() {
                body.push_str(i18n::tr("\n\nKept untouched:\n• "));
                body.push_str(
                    &plan
                        .keeps
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("\n• "),
                );
            }
            let ok = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win,
                text,
                scale,
                light,
                &ConfirmOpts {
                    title: &title,
                    heading: &heading,
                    body: &body,
                    confirm_label: i18n::tr("Uninstall"),
                    cancel_label: i18n::tr("Cancel"),
                    danger: true,
                },
                repaint,
            );
            if ok {
                match setup::run_uninstall(&plan) {
                    Ok(_) => {
                        st.reload_library();
                        st.say_toast(
                            format!("{} — {}", g.name, i18n::tr("Uninstall")),
                            4000,
                            false,
                        );
                    }
                    Err(e) => st.say_toast(i18n::tr_dyn(&e).into_owned(), 5000, true),
                }
            }
        }
        Err(e) => st.say_toast(i18n::tr_dyn(&e).into_owned(), 5000, true),
    }
}

#[allow(clippy::too_many_arguments)]
fn open_game_context_menu(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    clipboard: &mut Option<ClipboardManager>,
    st: &mut AppState,
    gid: &str,
    root_x: i32,
    root_y: i32,
    scale: f32,
) {
    let Some(g) = st.scan.games.iter().find(|g| g.id == gid).cloned() else {
        return;
    };
    let prof = st.profile_of(gid);
    let pending = g.source == "steam" && !g.appid.is_empty() && st.pending_steam.contains(&g.appid);
    let mut items = Vec::new();
    if !g.installed && g.source == "steam" {
        items.push(MenuItem::action("install", i18n::tr("Install...")).with_enabled(!g.installing));
    } else {
        items.push(
            MenuItem::action(
                "play",
                if pending { i18n::tr("Apply & Play") } else { i18n::tr("Play") },
            )
            .with_enabled(!g.running),
        );
    }
    items.push(MenuItem::Separator);
    items.push(MenuItem::action(
        "fav",
        if prof.favourite {
            i18n::tr("Remove from Favourites")
        } else {
            i18n::tr("Add to Favourites")
        },
    ));
    items.push(MenuItem::action(
        "hide",
        if prof.hidden { i18n::tr("Show in the library") } else { i18n::tr("Hide") },
    ));
    items.push(MenuItem::Separator);
    items.push(MenuItem::action("tool:folder", i18n::tr("Open game folder")).with_enabled(!g.folder.is_empty() && g.available));
    items.push(MenuItem::action("tool:prefix", i18n::tr("Open prefix")).with_enabled(!g.prefix.is_empty()));
    items.push(MenuItem::action("tool:winecfg", i18n::tr("Wine settings")).with_enabled(!g.prefix.is_empty() && !g.compat.is_empty()));
    items.push(MenuItem::action("tool:logs", i18n::tr("Logs")));
    if (g.source == "steam" && g.installed && g.available) || g.source == "local" {
        items.push(MenuItem::action("uninstall", i18n::tr("Uninstall...")));
    }
    if g.source == "steam" || g.source == "shortcut" {
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("copy_lo", i18n::tr("Copy the launch option")));
    }

    let depth = conn.setup().roots[screen_num].root_depth;
    let light = !st.effective_dark();
    let mut repaint = || {
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };
    let Some(picked) = context_menu::show_context_menu_with_expose(
        conn,
        screen_num,
        text,
        icons,
        &items,
        root_x,
        root_y,
        scale,
        None,
        Some(light),
        Some(&mut repaint),
    ) else {
        return;
    };

    match picked.as_str() {
        "play" => {
            let mut rp = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            st.trigger_play(gid, (conn, screen_num, win), text, scale, &mut rp);
        }
        "install" => st.trigger_steam_action(gid, "install"),
        "uninstall" => {
            let mut rp = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            trigger_uninstall(st, gid, (conn, screen_num, win), text, scale, &mut rp);
        }
        "fav" => st.update_profile(gid, |p| p.favourite = !p.favourite),
        "hide" => st.update_profile(gid, |p| p.hidden = !p.hidden),
        "copy_lo" => {
            let lo = library::compose_launch_option(Some(&g));
            if let Some(ref mut clip) = clipboard {
                clip.set_text(conn, win, lo.clone());
            }
            st.say_toast(format!("{}: {lo}", i18n::tr("Copied")), 3000, false);
        }
        other if other.starts_with("tool:") => {
            st.trigger_tool(gid, &other[5..]);
        }
        _ => {}
    }
}

fn commit_env_edit(st: &mut AppState) {
    let Some(gid) = st.selected_id.clone() else { return };
    let val = st.env_edit_text.trim().to_string();
    match store::parse_env_pairs(&val) {
        Ok(_) => {
            if val != st.profile_of(&gid).env {
                st.update_profile(&gid, |p| p.env = val);
            }
        }
        Err(e) => {
            st.say_toast(e, 5000, true);
        }
    }
}

fn step_fps(cur: i32, delta: i32) -> i32 {
    if cur < 0 {
        // From "Hz - 3": up starts the numbers at 60, down switches the cap off.
        return if delta > 0 { 60 } else { 0 };
    }
    if delta > 0 {
        if cur == 0 {
            60
        } else {
            (cur + delta).min(FPS_MAX)
        }
    } else if cur <= 10 {
        0
    } else {
        (cur + delta).max(0)
    }
}

fn navigate_grid_key(st: &mut AppState, sym: u32) -> bool {
    if st.visible_cache.is_empty() {
        return false;
    }
    let cur_pos = st
        .selected_id
        .as_deref()
        .and_then(|id| st.visible_cache.iter().position(|&gi| st.scan.games[gi].id == id))
        .unwrap_or(0) as i32;
    let cols = if st.settings.layout == "list" { 1 } else { st.visible_cols.max(1) };
    let n = st.visible_cache.len() as i32;
    let next = match sym {
        XK_LEFT => (cur_pos - 1).max(0),
        XK_RIGHT => (cur_pos + 1).min(n - 1),
        XK_UP => (cur_pos - cols).max(0),
        XK_DOWN => (cur_pos + cols).min(n - 1),
        XK_PAGE_UP => (cur_pos - cols * 3).max(0),
        XK_PAGE_DOWN => (cur_pos + cols * 3).min(n - 1),
        XK_HOME => 0,
        XK_END => n - 1,
        _ => return false,
    };
    if next != cur_pos {
        let gid = st.scan.games[st.visible_cache[next as usize]].id.clone();
        st.selected_id = Some(gid);
        st.panel_scroll = 0;
        st.sync_env_field();
        if st.grid_view_h > 0 && st.grid_row_stride > 0 {
            let row = next / cols;
            let item_top = st.grid_top_margin + row * st.grid_row_stride;
            let item_bot = item_top + st.grid_row_h;
            if item_top < st.grid_scroll {
                st.grid_scroll = (item_top - st.grid_top_margin).max(0);
            } else if item_bot > st.grid_scroll + st.grid_view_h {
                st.grid_scroll = (item_bot + st.grid_top_margin - st.grid_view_h)
                    .clamp(0, st.grid_max_scroll);
            }
        }
        return true;
    }
    false
}

// ---------------------------------------------------------------------------
// Typed text: layout-aware key decoding (US + Ukrainian layouts, Shift, Caps Lock)
// ---------------------------------------------------------------------------

// The character an X11 keysym types (None for function / modifier keys). Shared with the
// other shell apps: Latin-1, direct Unicode keysyms, NumPad, and the Ukrainian alphabet only.
#[cfg(test)]
use nfua_common_rs::xkb::keysym_to_char;

/// The character typed by a key through `nfua_common_rs::xkb::CoreKeymap` (honoring active
/// XKB layout group bits 13-14, AltGr level 3/4, Shift, CapsLock, and NumLock keypad).
fn typed_char_keymap(
    keymap: &xkb::CoreKeymap,
    level3: u16,
    keycode: u8,
    state: u16,
) -> Option<char> {
    if state & (xkb::STATE_CONTROL | xkb::STATE_MOD1) != 0 {
        return None;
    }
    xkb::keysym_to_char(keymap.lookup_with_level3(keycode, state, level3))
}

/// The character typed by a key whose core keymap row is `syms`, with modifier `state`,
/// decoded via `nfua_common_rs::xkb::CoreKeymap` (honoring active layout group, AltGr,
/// Shift, CapsLock, and NumLock keypad).
#[cfg(test)]
fn char_from_keysyms(syms: &[u32], state: u16) -> Option<char> {
    if syms.is_empty() || state & (xkb::STATE_CONTROL | xkb::STATE_MOD1) != 0 {
        return None;
    }
    let eff_state = if xkb::active_group(state) == 0
        && (state & xkb::STATE_MOD5) != 0
        && syms.len() <= 4
    {
        (state & !xkb::STATE_MOD5) | (1 << 13)
    } else {
        state
    };
    let map = xkb::CoreKeymap::from_parts(8, syms.len(), syms.to_vec());
    xkb::keysym_to_char(map.lookup(8, eff_state))
}

/// Clipboard text for a one-line field: first line only, trimmed.
fn paste_line(raw: &str) -> String {
    raw.trim().lines().next().unwrap_or("").trim().to_string()
}

/// Read the clipboard into a dialog's one-line field (Ctrl+V).
fn paste_from_clipboard(conn: &RustConnection, win: u32) -> Option<String> {
    let clip = ClipboardManager::new(conn).ok()?;
    clip.read_text(conn, win, false, Duration::from_millis(150))
        .map(|t| paste_line(&t))
        .filter(|t| !t.is_empty())
}

/// The Steam Web API key field after typing or pasting `added`: keys are 32 hex digits, so
/// spaces, dashes and other stray characters from a pasted line are dropped (case is kept)
/// and the field stops at 40 characters.
#[cfg(test)]
fn api_key_field_append(current: &str, added: &str) -> String {
    let mut out = current.to_string();
    for ch in added.chars().filter(char::is_ascii_hexdigit) {
        if out.chars().count() >= 40 {
            break;
        }
        out.push(ch);
    }
    out
}

/// What the Add Game wizard's name field shows after the path changes: follows the path's
/// suggested name until the user has typed a name of their own.
fn wizard_name_after_path(current: &str, suggested: &str, user_named: bool) -> String {
    if user_named && !current.trim().is_empty() {
        current.to_string()
    } else {
        suggested.to_string()
    }
}

#[cfg(test)]
mod typed_text_tests {
    use super::*;
    use std::sync::Mutex;

    static TEST_I18N_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn lost_x_connection_is_reported_not_swallowed() {
        // An Err from poll_for_event() (X server gone) must be flagged as lost so the
        // loops exit, instead of reading as "no events" and spinning on a dead socket.
        let lost: Result<Option<Event>, x11rb::errors::ConnectionError> =
            Err(x11rb::errors::ConnectionError::UnknownError);
        assert!(matches!(sort_x_poll(lost), (None, true)));
        let idle: Result<Option<Event>, ()> = Ok(None);
        assert!(matches!(sort_x_poll(idle), (None, false)));
    }

    const SHIFT: u16 = 1;
    const LOCK: u16 = 2;
    const CTRL: u16 = 4;
    const ALT: u16 = 8;
    const GROUP2: u16 = 1 << 13;

    // Core keymap rows (G1L1 G1L2 G2L1 G2L2) as an X server reports them for US + Ukrainian.
    const KEY_E: [u32; 4] = [0x65, 0x45, 0x6d5, 0x6f5]; // e E / у У
    const KEY_QUOTE: [u32; 4] = [0x27, 0x22, 0x6a4, 0x6b4]; // ' " / є Є
    const KEY_RBRACKET: [u32; 4] = [0x5d, 0x7d, 0x6a7, 0x6b7]; // ] } / ї Ї
    const KEY_SLASH: [u32; 4] = [0x2f, 0x3f, 0x2e, 0x2c]; // / ? / . ,

    #[test]
    fn latin_honours_shift_and_caps() {
        assert_eq!(char_from_keysyms(&KEY_E, 0), Some('e'));
        assert_eq!(char_from_keysyms(&KEY_E, SHIFT), Some('E'));
        assert_eq!(char_from_keysyms(&KEY_E, LOCK), Some('E'));
        assert_eq!(char_from_keysyms(&KEY_E, LOCK | SHIFT), Some('e'));
        // Caps Lock never changes punctuation.
        assert_eq!(char_from_keysyms(&KEY_SLASH, LOCK), Some('/'));
        assert_eq!(char_from_keysyms(&KEY_SLASH, SHIFT), Some('?'));
    }

    #[test]
    fn ukrainian_layout_group_types_cyrillic() {
        assert_eq!(char_from_keysyms(&KEY_E, GROUP2), Some('у'));
        assert_eq!(char_from_keysyms(&KEY_E, GROUP2 | SHIFT), Some('У'));
        assert_eq!(char_from_keysyms(&KEY_QUOTE, GROUP2), Some('є'));
        assert_eq!(char_from_keysyms(&KEY_QUOTE, GROUP2 | SHIFT), Some('Є'));
        assert_eq!(char_from_keysyms(&KEY_RBRACKET, GROUP2), Some('ї'));
        assert_eq!(char_from_keysyms(&KEY_RBRACKET, GROUP2 | LOCK), Some('Ї'));
        assert_eq!(char_from_keysyms(&KEY_SLASH, GROUP2), Some('.'));
    }

    #[test]
    fn core_client_group_modifier_selects_second_layout() {
        // What the X server actually sends this (non-XKB) client with the Ukrainian
        // layout active: state 0x80 (Mod5), 0x81 with Shift.
        const MOD5: u16 = 0x80;
        assert_eq!(char_from_keysyms(&KEY_E, MOD5), Some('у'));
        assert_eq!(char_from_keysyms(&KEY_E, MOD5 | SHIFT), Some('У'));
        assert_eq!(char_from_keysyms(&KEY_RBRACKET, MOD5), Some('ї'));
        assert_eq!(char_from_keysyms(&KEY_E, 0), Some('e'));
    }

    #[test]
    fn shortcuts_never_type_letters() {
        assert_eq!(char_from_keysyms(&KEY_E, CTRL), None);
        assert_eq!(char_from_keysyms(&KEY_E, ALT), None);
        assert_eq!(char_from_keysyms(&KEY_E, CTRL | GROUP2), None);
    }

    #[test]
    fn single_column_and_remapped_keys() {
        // A key with only one keysym (no shifted column) types it; CoreKeymap synthesizes uppercase on Shift.
        assert_eq!(char_from_keysyms(&[0x6c4], 0), Some('д'));
        assert_eq!(char_from_keysyms(&[0x6c4], SHIFT), Some('Д'));
        // Group 2 requested on a key with no group-2 keysyms falls back to group 1.
        assert_eq!(char_from_keysyms(&[0x31, 0x21, 0, 0], GROUP2), Some('1'));
        // Direct Unicode keysym (as on-the-fly remapping tools install them).
        assert_eq!(char_from_keysyms(&[0x0100_0491, 0x0100_0490], 0), Some('ґ'));
        assert_eq!(char_from_keysyms(&[0x0100_0491, 0x0100_0490], SHIFT), Some('Ґ'));
    }

    #[test]
    fn keysym_table_covers_ukrainian_alphabet() {
        let lower = "абвгґдеєжзиіїйклмнопрстуфхцчшщьюя";
        let mut typed = String::new();
        for sym in 0x6a0u32..=0x6ff {
            if let Some(c) = keysym_to_char(sym) {
                typed.push(c);
            }
        }
        for c in lower.chars() {
            assert!(typed.contains(c), "keysym table misses '{c}'");
            let up = c.to_uppercase().next().unwrap();
            assert!(typed.contains(up), "keysym table misses '{up}'");
        }
        // Function keys and control characters type nothing.
        assert_eq!(keysym_to_char(0xff0d), None); // Return
        assert_eq!(keysym_to_char(0xff08), None); // BackSpace
        assert_eq!(keysym_to_char(0x0100_0007), None); // U+0007 bell
    }

    #[test]
    fn paste_takes_first_trimmed_line() {
        assert_eq!(paste_line("  /home/user/Games/Setup.exe \n"), "/home/user/Games/Setup.exe");
        assert_eq!(paste_line("\n first\nsecond"), "first");
        assert_eq!(paste_line("   "), "");
    }

    #[test]
    fn api_key_field_keeps_hex_and_case() {
        let key = "ABCDEF0123456789ABCDEF0123456789";
        assert_eq!(api_key_field_append("", &format!(" {key}\t")), key);
        assert_eq!(api_key_field_append("AB", "cd-ef gh"), "ABcdef");
        let long = "F".repeat(60);
        assert_eq!(api_key_field_append("", &long).len(), 40);
    }

    #[test]
    fn wizard_name_follows_path_until_user_types() {
        // Typing a path letter by letter: the suggestion keeps up (it used to freeze at "t").
        let mut name = String::new();
        for suggested in ["t", "tm", "tmp", "Epsilon"] {
            name = wizard_name_after_path(&name, suggested, false);
        }
        assert_eq!(name, "Epsilon");
        // Once the user named the game, a new path keeps that name.
        assert_eq!(wizard_name_after_path("My Game", "Setup", true), "My Game");
        // ...unless they cleared the field again.
        assert_eq!(wizard_name_after_path("", "Setup", true), "Setup");
    }

    #[test]
    fn buttons_pills_and_cards_fire_on_release_fields_on_press() {
        for a in [
            HitAction::PlayBtn,
            HitAction::PickPlay("steam:1".into()),
            HitAction::SteamSetupBtn,
            HitAction::SteamUndoBtn,
            HitAction::ConnectSteamBtn,
            HitAction::SearchClear,
            HitAction::ShowSeg("installed".into()),
            HitAction::WhatToPlay,
            HitAction::Refresh,
            HitAction::OpenSettings,
            HitAction::PendingApplyBtn,
            HitAction::SetupCardYes,
            HitAction::SetupCardNo,
            HitAction::PickSnooze("steam:1".into()),
            HitAction::PickToggleNotInstalled,
            HitAction::PickShuffle,
            HitAction::PickClose,
            HitAction::UiModeSeg("easy".into()),
            HitAction::EasyProfile("smooth".into()),
            HitAction::EasyHud("off".into()),
            HitAction::VsyncSeg("on".into()),
            HitAction::GmSeg("on".into()),
            HitAction::ToolBtn("logs".into()),
            HitAction::HideToggle,
            HitAction::ChooseCoverBtn,
        ] {
            assert!(a.on_release(), "{a:?}");
        }
        for a in [
            HitAction::SearchBox,
            HitAction::EnvField,
            HitAction::GridTile("x".into()),
            HitAction::CpuCombo(0, 0),
            HitAction::HudCombo(0, 0),
        ] {
            assert!(!a.on_release(), "{a:?}");
        }
        let r = HitRect {
            x: 10,
            y: 10,
            w: 20,
            h: 10,
            cursor: CursorKind::Pointer,
            action: HitAction::PlayBtn,
        };
        // Dragged off before release: cancelled.
        assert!(r.contains(15, 15) && !r.contains(31, 15) && !r.contains(15, 20));
    }

    #[test]
    fn fps_steps_leave_the_refresh_rate_cap_cleanly() {
        assert_eq!(step_fps(FPS_AUTO, 10), 60);
        assert_eq!(step_fps(FPS_AUTO, -10), 0);
        assert_eq!(step_fps(0, 10), 60);
        assert_eq!(step_fps(60, -10), 50);
        assert_eq!(step_fps(10, -10), 0);
    }

    #[test]
    fn ui_mode_defaults_to_easy() {
        assert_eq!(Settings::default().ui_mode, "easy");
        assert_eq!(Settings::from_map(&Map::new()).ui_mode, "easy");
        let mut m = Map::new();
        m.insert("ui_mode".into(), json!("advanced"));
        assert_eq!(Settings::from_map(&m).ui_mode, "advanced");
        assert!(store::key_table().parse("ui_mode", &json!("expert")).is_err());
    }

    #[test]
    fn idle_main_loop_blocks_without_timeout() {
        let now = Instant::now();
        assert_eq!(main_loop_timeout_ms(None, false, false, now), -1);
        assert_eq!(main_loop_timeout_ms(None, true, false, now), 100);
        assert_eq!(main_loop_timeout_ms(None, false, true, now), 250);
        // A toast wakes exactly when it expires (+1 ms), never in a busy loop.
        let t = main_loop_timeout_ms(Some(now + Duration::from_millis(1500)), false, false, now);
        assert_eq!(t, 1501);
        assert_eq!(main_loop_timeout_ms(Some(now), false, false, now + Duration::from_secs(5)), 1);
        assert_eq!(main_loop_timeout_ms(Some(now + Duration::from_secs(3)), true, true, now), 100);
        assert_eq!(main_loop_timeout_ms(Some(now + Duration::from_secs(9999)), false, false, now), 60_001);
    }

    #[test]
    fn letters_outside_the_ukrainian_alphabet_are_not_typed() {
        // Legacy X11 Cyrillic keysyms 0x6d9 / 0x6dc / 0x6df and their capitals are not in
        // the Ukrainian alphabet: the shared decoder never produces them.
        for ks in [0x6d9u32, 0x6dc, 0x6df, 0x6f9, 0x6fc, 0x6ff] {
            assert_eq!(char_from_keysyms(&[ks], 0), None, "{ks:#x}");
        }
    }

    /// Convert a `ShmSurface` BGRA buffer into an RGBA PNG image (preserving alpha if requested).
    fn save_bgra_png(path: &std::path::Path, w: u32, h: u32, bgra: &[u8]) {
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        for (s, d) in bgra.as_chunks::<4>().0.iter().zip(rgba.as_chunks_mut::<4>().0.iter_mut()) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
        let img = image::RgbaImage::from_raw(w, h, rgba).expect("valid rgba buffer");
        img.save(path).expect("save sample artwork png");
    }

    struct SamplePortraitStyle<'a> {
        top_rgb: (u8, u8, u8),
        bot_rgb: (u8, u8, u8),
        glow_rgb: (u8, u8, u8),
        accent_rgb: (u8, u8, u8),
        title: &'a str,
        sub: &'a str,
    }

    fn build_sample_portrait(path: &std::path::Path, text: &mut TextEngine, st: SamplePortraitStyle<'_>) {
        let (w, h) = (368u32, 552u32);
        let mut surf = ShmSurface::new_offscreen(w, h);
        let clip = ClipRect::full(&surf);
        fill_chamfer_grad_v(&mut surf, 0, 0, w as i32, h as i32, 0, ChamferCorners::NONE, st.top_rgb, st.bot_rgb, clip);
        blend_chamfer_radial_glow(
            &mut surf,
            0,
            0,
            w as i32,
            h as i32,
            0,
            ChamferCorners::NONE,
            (w as i32) / 2,
            (h as i32) * 35 / 100,
            190,
            st.glow_rgb,
            165,
            clip,
        );
        blend_chamfer_radial_glow(
            &mut surf,
            0,
            0,
            w as i32,
            h as i32,
            0,
            ChamferCorners::NONE,
            (w as i32) * 72 / 100,
            (h as i32) * 24 / 100,
            120,
            st.accent_rgb,
            110,
            clip,
        );
        // Geometric esports diamond crest
        let cx = (w as i32) / 2;
        let cy = (h as i32) * 35 / 100;
        for dy in -64i32..=64 {
            let span = 64 - dy.abs();
            surf.blend_rect(cx - span, cy + dy, span * 2, 1, st.accent_rgb, 140);
        }
        for dy in -42i32..=42 {
            let span = 42 - dy.abs();
            surf.blend_rect(cx - span, cy + dy, span * 2, 1, (16, 22, 34), 210);
        }
        for dy in -22i32..=22 {
            let span = 22 - dy.abs();
            surf.blend_rect(cx - span, cy + dy, span * 2, 1, st.glow_rgb, 230);
        }
        surf.blend_rect(0, (h as i32) - 188, w as i32, 188, (8, 12, 18), 185);
        let (s_asc, _, _) = text.line_metrics(11.0, 2.0, FontRole::UiBold);
        let sw = measure_spaced_text(text, st.sub, 11.0, 2.0, FontRole::UiBold, 3);
        draw_spaced_text(
            &mut surf,
            text,
            (w as i32 - sw) / 2,
            h as i32 - 144 + s_asc,
            w as i32 - 16,
            st.sub,
            11.0,
            2.0,
            FontRole::UiBold,
            3,
            st.accent_rgb,
        );
        let (t_asc, _, _) = text.line_metrics(20.0, 2.0, FontRole::UiBold);
        let tw = measure_spaced_text(text, st.title, 20.0, 2.0, FontRole::UiBold, 3);
        draw_spaced_text(
            &mut surf,
            text,
            (w as i32 - tw) / 2,
            h as i32 - 110 + t_asc,
            w as i32 - 16,
            st.title,
            20.0,
            2.0,
            FontRole::UiBold,
            3,
            (242, 246, 252),
        );
        let _ = surf.save_png(path);
    }

    fn build_sample_hero_and_logo(hero_path: &std::path::Path, logo_path: &std::path::Path, text: &mut TextEngine) {
        let (hw, hh) = (928u32, 420u32);
        let mut surf = ShmSurface::new_offscreen(hw, hh);
        let clip = ClipRect::full(&surf);
        fill_chamfer_grad_v(&mut surf, 0, 0, hw as i32, hh as i32, 0, ChamferCorners::NONE, (14, 34, 48), (10, 14, 24), clip);
        blend_chamfer_radial_glow(&mut surf, 0, 0, hw as i32, hh as i32, 0, ChamferCorners::NONE, 270, 190, 320, (42, 168, 196), 130, clip);
        blend_chamfer_radial_glow(&mut surf, 0, 0, hw as i32, hh as i32, 0, ChamferCorners::NONE, 680, 160, 290, (224, 92, 54), 145, clip);
        blend_chamfer_radial_glow(&mut surf, 0, 0, hw as i32, hh as i32, 0, ChamferCorners::NONE, 490, 240, 200, (128, 224, 96), 75, clip);
        // Subtle geometric horizon silhouette
        for i in 0..8 {
            let rx = 80 + i * 110;
            let rh = 70 + ((i * 37) % 60);
            surf.blend_rect(rx, hh as i32 - rh, 74, rh, (10, 16, 28), 120);
        }
        let _ = surf.save_png(hero_path);

        // Transparent RGBA logo with crimson emblem + bold spaced wordmark
        let (lw, lh) = (760u32, 132u32);
        let mut lbuf = vec![0u8; (lw as usize) * (lh as usize) * 4];
        // Draw crimson square emblem with diagonal slash (transparent around it)
        for y in 20..112usize {
            for x in 12..104usize {
                let on_diag = (x as i32 - y as i32 - 8).abs() < 8;
                let off = (y * lw as usize + x) * 4;
                if !on_diag {
                    lbuf[off] = 36;
                    lbuf[off + 1] = 74;
                    lbuf[off + 2] = 228;
                    lbuf[off + 3] = 255;
                } else {
                    lbuf[off] = 48;
                    lbuf[off + 1] = 191;
                    lbuf[off + 2] = 251;
                    lbuf[off + 3] = 255;
                }
            }
        }
        // Rasterize title onto an offscreen dark buffer then extract white glyph pixels into RGBA
        let mut txt_surf = ShmSurface::new_offscreen(lw, lh);
        txt_surf.clear((0, 0, 0));
        let (asc, _, line_h) = text.line_metrics(25.0, 2.0, FontRole::UiBold);
        draw_spaced_text(
            &mut txt_surf,
            text,
            132,
            (lh as i32 - line_h) / 2 + asc,
            lw as i32 - 12,
            "AETHER REALMS",
            25.0,
            2.0,
            FontRole::UiBold,
            4,
            (255, 255, 255),
        );
        let tpx = txt_surf.pixels();
        for i in 0..((lw as usize) * (lh as usize)) {
            let off = i * 4;
            let lum = tpx[off + 2];
            if lum > 10 {
                lbuf[off] = 238;
                lbuf[off + 1] = 244;
                lbuf[off + 2] = 252;
                lbuf[off + 3] = lum;
            }
        }
        save_bgra_png(logo_path, lw, lh, &lbuf);
    }

    fn build_sample_icons(
        sky_icon_path: &std::path::Path,
        mono_icon_path: &std::path::Path,
        text: &mut TextEngine,
    ) {
        // 1. Chromatic opaque sky-blue + golden badge icon (tests colorful ambient radial glow)
        let sz = 160u32;
        let mut sky = ShmSurface::new_offscreen(sz, sz);
        let clip = ClipRect::full(&sky);
        fill_chamfer_grad_v(&mut sky, 0, 0, sz as i32, sz as i32, 0, ChamferCorners::NONE, (38, 152, 238), (22, 86, 178), clip);
        blend_chamfer_radial_glow(&mut sky, 0, 0, sz as i32, sz as i32, 0, ChamferCorners::NONE, 80, 56, 78, (140, 222, 255), 140, clip);
        // Bottom golden banner inside the square icon
        sky.fill_rect(0, 108, sz as i32, 52, (242, 186, 36));
        sky.fill_rect(0, 106, sz as i32, 2, (255, 232, 130));
        let (asc, _, lh) = text.line_metrics(14.0, 2.0, FontRole::UiBold);
        let tw = measure_spaced_text(text, "HORIZON", 14.0, 2.0, FontRole::UiBold, 2);
        draw_spaced_text(
            &mut sky,
            text,
            (sz as i32 - tw) / 2,
            108 + (52 - lh) / 2 + asc,
            sz as i32 - 6,
            "HORIZON",
            14.0,
            2.0,
            FontRole::UiBold,
            2,
            (20, 18, 12),
        );
        let _ = sky.save_png(sky_icon_path);

        // 2. Monochrome transparent white-on-alpha "IV" emblem (tests studio spotlight glow)
        let mut mono_surf = ShmSurface::new_offscreen(sz, sz);
        mono_surf.clear((0, 0, 0));
        mono_surf.stroke_rect(26, 26, 108, 108, 4, (255, 255, 255));
        let (ia, _, ilh) = text.line_metrics(34.0, 2.0, FontRole::UiBold);
        let iw = measure_spaced_text(text, "IV", 34.0, 2.0, FontRole::UiBold, 2);
        draw_spaced_text(
            &mut mono_surf,
            text,
            (sz as i32 - iw) / 2,
            (sz as i32 - ilh) / 2 + ia,
            sz as i32 - 8,
            "IV",
            34.0,
            2.0,
            FontRole::UiBold,
            2,
            (255, 255, 255),
        );
        let px = mono_surf.pixels();
        let mut rgba_bgra = vec![0u8; (sz as usize) * (sz as usize) * 4];
        for i in 0..((sz as usize) * (sz as usize)) {
            let off = i * 4;
            let lum = px[off + 2];
            if lum > 8 {
                rgba_bgra[off] = 246;
                rgba_bgra[off + 1] = 248;
                rgba_bgra[off + 2] = 252;
                rgba_bgra[off + 3] = lum;
            }
        }
        save_bgra_png(mono_icon_path, sz, sz, &rgba_bgra);
    }

    #[test]
    fn render_200_preview_and_verify_layout() {
        let _locale_g = TEST_I18N_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_loc = i18n::current_locale();
        struct LocaleReset(&'static str);
        impl Drop for LocaleReset {
            fn drop(&mut self) {
                let _ = i18n::set_active_locale(self.0);
            }
        }
        let _reset = LocaleReset(prev_loc);
        let _ = i18n::set_active_locale("en");

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        text.set_mode(TextMode::HardPixel);

        let dir = std::env::temp_dir().join(format!("nfua-games-ui-preview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p1_port = dir.join("g1_portrait.png");
        let p1_hero = dir.join("g1_hero.png");
        let p1_logo = dir.join("g1_logo.png");
        let p2_port = dir.join("g2_portrait.png");
        let p3_icon = dir.join("g3_icon.png");
        let p4_icon = dir.join("g4_icon.png");

        build_sample_portrait(
            &p1_port,
            &mut text,
            SamplePortraitStyle {
                top_rgb: (16, 46, 62),
                bot_rgb: (10, 14, 24),
                glow_rgb: (48, 178, 212),
                accent_rgb: (224, 88, 52),
                title: "AETHER",
                sub: "SEASON FINALE",
            },
        );
        build_sample_hero_and_logo(&p1_hero, &p1_logo, &mut text);
        build_sample_portrait(
            &p2_port,
            &mut text,
            SamplePortraitStyle {
                top_rgb: (68, 22, 32),
                bot_rgb: (14, 12, 20),
                glow_rgb: (218, 62, 74),
                accent_rgb: (245, 184, 52),
                title: "VANGUARD",
                sub: "CHAPTER 5",
            },
        );
        build_sample_icons(&p3_icon, &p4_icon, &mut text);

        let now = store::now_unix();
        let mut g1 = Game::for_tests("steam", vec!["nfua-games".into()]);
        g1.id = "steam:1001".into();
        g1.appid = "1001".into();
        g1.name = "Aether Realms".into();
        g1.sort_name = "aether realms".into();
        g1.folder = "/tmp/sample/aether".into();
        g1.available = true;
        g1.installed = true;
        g1.size = 81_282_260_992; // ~75.7 GB
        g1.playtime = 11841 * 60 + 58;
        g1.playtime_2wks = 210;
        g1.last_played = now;
        g1.launch_options = "nfua-games --run %command%".into();
        g1.covers = library::Covers {
            portrait: Some(p1_port),
            hero: Some(p1_hero),
            logo: Some(p1_logo),
            ..Default::default()
        };

        let mut g2 = Game::for_tests("steam", vec!["nfua-games".into()]);
        g2.id = "steam:1002".into();
        g2.appid = "1002".into();
        g2.name = "Vanguard Zero".into();
        g2.sort_name = "vanguard zero".into();
        g2.folder = "/tmp/sample/vanguard".into();
        g2.available = true;
        g2.installed = true;
        g2.size = 45_000_000_000;
        g2.playtime = 150 * 60;
        g2.last_played = now;
        g2.covers = library::Covers {
            portrait: Some(p2_port),
            ..Default::default()
        };

        let mut g3 = Game::for_tests("epic", vec!["heroic://launch/horizon".into()]);
        g3.id = "epic:horizon".into();
        g3.name = "Horizon Drop".into();
        g3.sort_name = "horizon drop".into();
        g3.folder = "/tmp/sample/horizon".into();
        g3.available = true;
        g3.installed = true;
        g3.last_played = now - 86400;
        g3.covers = library::Covers {
            icon: Some(p3_icon),
            ..Default::default()
        };

        let mut g4 = Game::for_tests("local", vec!["/tmp/sample/sector4".into()]);
        g4.id = "local:sector4".into();
        g4.name = "Sector IV".into();
        g4.sort_name = "sector iv".into();
        g4.folder = "/tmp/sample/sector4".into();
        g4.available = true;
        g4.installed = true;
        g4.playtime = 22;
        g4.last_played = now - 3 * 86400;
        g4.covers = library::Covers {
            icon: Some(p4_icon),
            ..Default::default()
        };

        let mut games = vec![g1, g2, g3, g4];
        for i in 0..95 {
            let mut ni = Game::for_tests("steam", Vec::new());
            ni.id = format!("steam:{}", 2000 + i);
            ni.appid = format!("{}", 2000 + i);
            ni.name = format!("Sample Archive {i}");
            ni.sort_name = format!("sample archive {i:02}");
            ni.installed = false;
            ni.available = true;
            games.push(ni);
        }

        let settings = Settings {
            show: "installed".into(),
            steam_options_all: true,
            steam_setup_asked: true,
            steam_online: true,
            ui_mode: "easy".into(),
            theme: "dark".into(),
            ..Default::default()
        };

        let mut profiles = HashMap::new();
        let mut p1 = GameProfile::default();
        enforce::apply_easy_profile(&mut p1, "smooth");
        p1.hud = "minimal".into();
        profiles.insert("steam:1001".to_string(), p1);

        let scan = LibraryScan {
            games,
            steam: library::SteamInfo {
                root: Some(dir.clone()),
                running: false,
                libraries: vec![
                    library::SteamLibraryFolder {
                        path: dir.join("lib1"),
                        label: "Main".into(),
                        available: true,
                        apps: Vec::new(),
                    },
                    library::SteamLibraryFolder {
                        path: dir.join("lib2"),
                        label: "Drive 2".into(),
                        available: true,
                        apps: Vec::new(),
                    },
                ],
                tools: Vec::new(),
                program_installed: true,
            },
            counts: library::LibraryCounts::default(),
            games_dir: dir.clone(),
            scan_ms: 8,
        };

        let mut st = AppState {
            settings,
            scan,
            profiles,
            steam_records: HashMap::new(),
            pending_steam: HashSet::new(),
            links: LinksSnapshot {
                has_gamemode: true,
                has_presets: true,
                has_overlay: true,
                gamemode_on: false,
                cpu_mode: Some("auto".into()),
                hud: Some("custom".into()),
                presets: vec![
                    library::PresetItem { id: "max-fps".into(), name: "Max FPS".into() },
                    library::PresetItem { id: "smooth".into(), name: "Smooth".into() },
                    library::PresetItem { id: "normal".into(), name: "Normal".into() },
                ],
            },
            view: "all".into(),
            show_value: "installed".into(),
            search_text: String::new(),
            search_edit: LineEditState::default(),
            search_rect: (0, 0, 0, 0),
            selected_id: Some("steam:1001".into()),
            hover_tile: None,
            hover_nav: None,
            hover_play: false,
            hover_target: HoverTarget::None,
            focus: FocusField::Grid,
            dragging_text: None,
            advanced_open: false,
            env_edit_text: String::new(),
            env_edit: LineEditState::default(),
            env_rect: (0, 0, 0, 0),
            env_edit_gid: None,
            env_select_all: false,
            picks_open: false,
            picks: Vec::new(),
            picks_sub: String::new(),
            grid_scroll: 0,
            grid_max_scroll: 0,
            grid_view_h: 0,
            grid_row_stride: 0,
            grid_row_h: 0,
            grid_top_margin: 0,
            panel_scroll: 0,
            panel_max_scroll: 0,
            list_sort_col: "none".into(),
            list_sort_desc: false,
            toast: None,
            last_click_gid: None,
            last_click_time: Instant::now() - Duration::from_secs(10),
            sync_covers: true,
            pending_demo: false,
            force_theme: Some("dark".into()),
            drag_grid_sb: None,
            drag_panel_sb: None,
            mid_rect: (0, 0, 0, 0),
            panel_rect: (0, 0, 0, 0),
            fps_rect: (0, 0, 0, 0),
            visible_cache: Vec::new(),
            visible_cols: 3,
            pressed: None,
            refresh_hz: Some(144),
            launch_status: HashMap::new(),
            launch_status_mtime: None,
            ge_installed: true,
            status_watch_until: None,
        };
        st.rebuild_visible();

        let scale = 2.0f32;
        let w = ((DEFAULT_W as f32) * scale).round() as u32;
        let h = ((DEFAULT_H as f32) * scale).round() as u32;
        let mut surf = ShmSurface::new_offscreen(w, h);
        let mut covers = CoverLoader::new();
        let hits = render_all(&mut surf, &mut text, &mut covers, &mut st, scale);

        // 1. Topbar: AddGame, Settings, Refresh all on row 1 with clean spacing & zero overlap
        let add_hit = hits.iter().find(|r| matches!(r.action, HitAction::AddGame(_, _))).unwrap();
        let set_hit = hits.iter().find(|r| matches!(r.action, HitAction::OpenSettings)).unwrap();
        let ref_hit = hits.iter().find(|r| matches!(r.action, HitAction::Refresh)).unwrap();
        assert_eq!(add_hit.y, set_hit.y);
        assert_eq!(set_hit.y, ref_hit.y);
        assert!(add_hit.x + add_hit.w < set_hit.x);
        assert!(set_hit.x + set_hit.w < ref_hit.x);
        assert!(add_hit.w > text.measure_width("Add a game...", 12.0, scale, FontRole::UiRegular) + 70);

        // 2. Active Smooth profile & all 3 profile cards rendered cleanly
        let prof_hits: Vec<&HitRect> = hits.iter().filter(|r| matches!(r.action, HitAction::EasyProfile(_))).collect();
        assert_eq!(prof_hits.len(), 3);
        assert_eq!(prof_hits[1].h, 116);

        // 3. Bottom utility buttons: all 5 on ONE balanced single row (zero orphan row 2!)
        let util_hits: Vec<&HitRect> = hits
            .iter()
            .filter(|r| {
                matches!(
                    r.action,
                    HitAction::ToolBtn(_) | HitAction::ChooseCoverBtn | HitAction::HideToggle | HitAction::UninstallBtn
                )
            })
            .collect();
        assert_eq!(util_hits.len(), 5);
        for u in &util_hits[1..] {
            assert_eq!(u.y, util_hits[0].y, "all 5 utility buttons must share one single balanced row");
        }

        // 4. Bottom-left footer buttons cleanly below all nav rows
        let max_nav_bottom = hits
            .iter()
            .filter(|r| matches!(r.action, HitAction::NavItem(_)))
            .map(|r| r.y + r.h)
            .max()
            .unwrap();
        let conn_hit = hits.iter().find(|r| matches!(r.action, HitAction::ConnectSteamBtn)).unwrap();
        let undo_hit = hits.iter().find(|r| matches!(r.action, HitAction::SteamUndoBtn)).unwrap();
        assert!(undo_hit.y > max_nav_bottom);
        assert_eq!(undo_hit.x, conn_hit.x);
        assert_eq!(undo_hit.w, conn_hit.w);

        // 5. Ambient radial glow check on Horizon Drop (sky-blue tile 3) and Sector IV (tile 4)
        let tile_hits: Vec<&HitRect> = hits.iter().filter(|r| matches!(r.action, HitAction::GridTile(_))).collect();
        assert_eq!(tile_hits.len(), 4);
        let h_tile = tile_hits[2];
        let px = surf.pixels();
        // Sample inside the upper-center aura just outside the icon square (ambient glow must brighten blue channel)
        let gx = h_tile.x + h_tile.w / 2;
        let gy = h_tile.y + 42;
        let off = ((gy as usize) * (w as usize) + gx as usize) * 4;
        assert!(px[off] > 0x26, "expected ambient sky-blue glow in icon cover backdrop, got b={}", px[off]);

        if let Ok(out_path) = env::var("NFUA_GAMES_PREVIEW_PNG") {
            if !out_path.trim().is_empty() {
                let p = std::path::PathBuf::from(out_path.trim());
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                surf.save_png(&p).expect("save preview png");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn i18n_uk_and_de_render_layout_no_overlap() {
        let _locale_g = TEST_I18N_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_loc = i18n::current_locale();
        struct LocaleReset(&'static str);
        impl Drop for LocaleReset {
            fn drop(&mut self) {
                let _ = i18n::set_active_locale(self.0);
            }
        }
        let _reset = LocaleReset(prev_loc);

        let _ = i18n::set_active_locale("uk");
        assert_eq!(i18n::tr(DISPLAY_NAME), "Бібліотека ігор");
        assert_eq!(i18n::tr("What to play?"), "У що пограти?");
        assert_eq!(tr_plan_item("Game Mode ON"), "Ігровий режим УВІМК.");
        assert_eq!(tr_plan_item("157 FPS Cap"), "Обмеження FPS: 157");

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        text.set_mode(TextMode::HardPixel);

        let dir = std::env::temp_dir().join(format!("nfua-games-i18n-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut g1 = Game::for_tests("steam", vec!["nfua-games".into()]);
        g1.id = "steam:1001".into();
        g1.appid = "1001".into();
        g1.name = "Aether Realms".into();
        g1.sort_name = "aether realms".into();
        g1.folder = "/tmp/sample/aether".into();
        g1.prefix = "/tmp/sample/pfx".into();
        g1.compat = "proton".into();
        g1.available = true;
        g1.installed = true;
        g1.arch = Some("32-bit".into());
        g1.sandboxed = true;
        g1.playtime = 640;

        let mut profiles = HashMap::new();
        let mut p1 = GameProfile::default();
        enforce::apply_easy_profile(&mut p1, "smooth");
        p1.hud = "minimal".into();
        profiles.insert("steam:1001".to_string(), p1);

        let mut pending_steam = HashSet::new();
        pending_steam.insert("1001".to_string());

        let mut st = AppState {
            settings: Settings {
                show: "all".into(),
                steam_options_all: false,
                steam_setup_asked: false,
                ui_mode: "easy".into(),
                theme: "dark".into(),
                ..Default::default()
            },
            scan: LibraryScan {
                games: vec![g1],
                steam: library::SteamInfo {
                    root: Some(dir.clone()),
                    running: true,
                    program_installed: true,
                    ..Default::default()
                },
                counts: library::LibraryCounts::default(),
                games_dir: dir.clone(),
                scan_ms: 4,
            },
            profiles,
            steam_records: HashMap::new(),
            pending_steam,
            links: LinksSnapshot {
                has_gamemode: true,
                has_presets: true,
                has_overlay: true,
                gamemode_on: true,
                cpu_mode: Some("auto".into()),
                hud: Some("custom".into()),
                presets: vec![library::PresetItem {
                    id: "smooth".into(),
                    name: "Smooth".into(),
                }],
            },
            view: "all".into(),
            show_value: "all".into(),
            search_text: String::new(),
            search_edit: LineEditState::default(),
            search_rect: (0, 0, 0, 0),
            selected_id: Some("steam:1001".into()),
            hover_tile: None,
            hover_nav: None,
            hover_play: false,
            hover_target: HoverTarget::None,
            focus: FocusField::Grid,
            dragging_text: None,
            advanced_open: true,
            env_edit_text: String::new(),
            env_edit: LineEditState::default(),
            env_rect: (0, 0, 0, 0),
            env_edit_gid: None,
            env_select_all: false,
            picks_open: true,
            picks: vec![PickEntry {
                id: "steam:1001".into(),
                name: "Aether Realms".into(),
                why: "Never played".into(),
                installed: true,
            }],
            picks_sub: "1".into(),
            grid_scroll: 0,
            grid_max_scroll: 0,
            grid_view_h: 0,
            grid_row_stride: 0,
            grid_row_h: 0,
            grid_top_margin: 0,
            panel_scroll: 0,
            panel_max_scroll: 0,
            list_sort_col: "name".into(),
            list_sort_desc: false,
            toast: Some(ToastState {
                text: i18n::tr("Steam launch options restored.").into(),
                warn: false,
                until: Instant::now() + Duration::from_secs(10),
            }),
            last_click_gid: None,
            last_click_time: Instant::now(),
            sync_covers: true,
            pending_demo: false,
            force_theme: Some("dark".into()),
            drag_grid_sb: None,
            drag_panel_sb: None,
            mid_rect: (0, 0, 0, 0),
            panel_rect: (0, 0, 0, 0),
            fps_rect: (0, 0, 0, 0),
            visible_cache: Vec::new(),
            visible_cols: 3,
            pressed: None,
            refresh_hz: Some(160),
            launch_status: HashMap::new(),
            launch_status_mtime: None,
            ge_installed: true,
            status_watch_until: None,
        };
        st.rebuild_visible();

        let scale = 2.0f32;
        for loc in ["uk", "de"] {
            let _ = i18n::set_active_locale(loc);
            for (lw, lh) in [(DEFAULT_W, DEFAULT_H), (MIN_W, MIN_H)] {
                for layout in ["tiles", "list"] {
                    st.settings.layout = layout.into();
                    st.settings.ui_mode = if layout == "tiles" { "easy" } else { "advanced" }.into();
                    let w = ((lw as f32) * scale).round() as u32;
                    let h = ((lh as f32) * scale).round() as u32;
                    let mut surf = ShmSurface::new_offscreen(w, h);
                    let mut covers = CoverLoader::new();
                    let hits = render_all(&mut surf, &mut text, &mut covers, &mut st, scale);
                    let ref_hit = hits.iter().find(|r| matches!(r.action, HitAction::Refresh)).unwrap();
                    assert!(
                        ref_hit.x + ref_hit.w <= w as i32,
                        "{loc} {lw}x{lh} {layout}: Refresh clipped at right ({} > {w})",
                        ref_hit.x + ref_hit.w
                    );
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cpu_mode_label_reflects_nfua_scheduler_when_active() {
        let _locale_g = TEST_I18N_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_loc = i18n::current_locale();
        struct LocaleReset(&'static str);
        impl Drop for LocaleReset {
            fn drop(&mut self) {
                let _ = i18n::set_active_locale(self.0);
            }
        }
        let _reset = LocaleReset(prev_loc);
        let _ = i18n::set_active_locale("en");
        assert_eq!(
            cpu_mode_display_label("default", Some("auto"), true),
            "Auto (NFUA Scheduler)"
        );
        assert_eq!(
            cpu_mode_display_label("default", None, true),
            "Auto (NFUA Scheduler)"
        );
        assert_eq!(
            cpu_mode_display_label("auto", Some("auto"), true),
            "Auto (NFUA Scheduler)"
        );
        // Manual and Off remain untouched even when nfua-sched is active
        assert_eq!(
            cpu_mode_display_label("manual", Some("auto"), true),
            "Manual (your CPU map)"
        );
        assert_eq!(cpu_mode_display_label("off", Some("auto"), true), "No split");
        // When nfua-sched is NOT active, original labels are preserved
        assert_eq!(
            cpu_mode_display_label("default", Some("auto"), false),
            "Leave as it is (auto)"
        );
        assert_eq!(
            cpu_mode_display_label("auto", Some("auto"), false),
            "Auto (by the CPU's layout)"
        );
    }

    #[test]
    fn easy_profile_cards_do_not_jump_when_custom_note_disappears() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("nfua-games-easy-jump-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut g1 = Game::for_tests("steam", Vec::new());
        g1.id = "steam:570".into();
        g1.appid = "570".into();
        g1.name = "Demo Arena".into();
        g1.sort_name = "demo arena".into();
        g1.available = true;
        g1.installed = true;

        // Custom profile where custom_note is shown
        let mut profiles = HashMap::new();
        let custom = GameProfile { fps_cap: 144, ..GameProfile::default() };
        profiles.insert("steam:570".to_string(), custom);

        let mut st = AppState {
            settings: Settings {
                show: "all".into(),
                ui_mode: "easy".into(),
                theme: "dark".into(),
                ..Default::default()
            },
            scan: LibraryScan {
                games: vec![g1],
                steam: library::SteamInfo {
                    root: Some(dir.clone()),
                    running: true,
                    program_installed: true,
                    ..Default::default()
                },
                counts: library::LibraryCounts::default(),
                games_dir: dir.clone(),
                scan_ms: 1,
            },
            profiles,
            steam_records: HashMap::new(),
            pending_steam: HashSet::new(),
            links: LinksSnapshot {
                has_gamemode: true,
                has_presets: true,
                has_overlay: true,
                gamemode_on: true,
                cpu_mode: Some("auto".into()),
                hud: Some("custom".into()),
                presets: Vec::new(),
            },
            view: "all".into(),
            show_value: "all".into(),
            search_text: String::new(),
            search_edit: LineEditState::default(),
            search_rect: (0, 0, 0, 0),
            selected_id: Some("steam:570".into()),
            hover_tile: None,
            hover_nav: None,
            hover_play: false,
            hover_target: HoverTarget::None,
            focus: FocusField::Grid,
            dragging_text: None,
            advanced_open: false,
            env_edit_text: String::new(),
            env_edit: LineEditState::default(),
            env_rect: (0, 0, 0, 0),
            env_edit_gid: None,
            env_select_all: false,
            picks_open: false,
            picks: Vec::new(),
            picks_sub: String::new(),
            grid_scroll: 0,
            grid_max_scroll: 0,
            grid_view_h: 0,
            grid_row_stride: 0,
            grid_row_h: 0,
            grid_top_margin: 0,
            panel_scroll: 0,
            panel_max_scroll: 0,
            list_sort_col: "name".into(),
            list_sort_desc: false,
            toast: None,
            last_click_gid: None,
            last_click_time: Instant::now(),
            sync_covers: false,
            pending_demo: false,
            force_theme: Some("dark".into()),
            drag_grid_sb: None,
            drag_panel_sb: None,
            mid_rect: (0, 0, 0, 0),
            panel_rect: (0, 0, 0, 0),
            fps_rect: (0, 0, 0, 0),
            visible_cache: Vec::new(),
            visible_cols: 3,
            pressed: None,
            refresh_hz: Some(160),
            launch_status: HashMap::new(),
            launch_status_mtime: None,
            ge_installed: true,
            status_watch_until: None,
        };
        st.rebuild_visible();

        let scale = 1.0f32;
        let w = DEFAULT_W as u32;
        let h = DEFAULT_H as u32;
        let mut surf = ShmSurface::new_offscreen(w, h);
        let mut covers = CoverLoader::new();
        let hits_before = render_all(&mut surf, &mut text, &mut covers, &mut st, scale);
        let ys_before: Vec<(String, i32)> = hits_before
            .iter()
            .filter_map(|r| match &r.action {
                HitAction::EasyProfile(id) => Some((id.clone(), r.y)),
                _ => None,
            })
            .collect();
        assert_eq!(ys_before.len(), 3, "expected 3 Easy profile cards");

        // Now apply an Easy profile ("max-fps") so custom_note disappears
        let prof = st.profiles.entry("steam:570".into()).or_default();
        enforce::apply_easy_profile(prof, "max-fps");
        let hits_after = render_all(&mut surf, &mut text, &mut covers, &mut st, scale);
        let ys_after: Vec<(String, i32)> = hits_after
            .iter()
            .filter_map(|r| match &r.action {
                HitAction::EasyProfile(id) => Some((id.clone(), r.y)),
                _ => None,
            })
            .collect();
        assert_eq!(
            ys_before, ys_after,
            "clicking an Easy profile card must not shift any profile card vertically"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_games_line_edit_mouse_drag_clicks_api_key_hex_and_xkb_numpad() {
        let mut eng = TextEngine::new(None).expect("UI font");
        let t0 = Instant::now();

        // 1. Search / Env box: click, drag, Shift+click, 2x word (Ukrainian), 3x all, replace
        let mut env_s = String::from("ПРОТОН_1 DXVK_HUD=fps");
        let mut ed = LineEditState::at_end(&env_s);
        let x9 = eng.measure_width(&env_s[..LineEditState::byte_idx(&env_s, 9)], 12.0, 2.0, FontRole::UiRegular);
        let x17 = eng.measure_width(&env_s[..LineEditState::byte_idx(&env_s, 17)], 12.0, 2.0, FontRole::UiRegular);
        ed.mouse_press_x(&env_s, &env_s, false, x9, 600, &mut eng, 2.0, false, t0);
        assert_eq!(ed.cursor, 9);
        assert!(ed.mouse_drag_x(&env_s, x17, 600, &mut eng, 2.0));
        assert_eq!(ed.selected_text(&env_s).as_deref(), Some("DXVK_HUD"));
        ed.mouse_release();

        // Shift+click extends to end
        let x_end = eng.measure_width(&env_s, 12.0, 2.0, FontRole::UiRegular);
        ed.mouse_press_x(&env_s, &env_s, false, x_end, 600, &mut eng, 2.0, true, t0 + Duration::from_millis(600));
        assert_eq!(ed.selected_text(&env_s).as_deref(), Some("DXVK_HUD=fps"));
        ed.mouse_release();

        // Double-click selects Ukrainian word "ПРОТОН_1"
        let t1 = t0 + Duration::from_millis(1200);
        let x2 = eng.measure_width(&env_s[..LineEditState::byte_idx(&env_s, 2)], 12.0, 2.0, FontRole::UiRegular);
        ed.mouse_press_x(&env_s, &env_s, false, x2, 600, &mut eng, 2.0, false, t1);
        ed.mouse_press_x(&env_s, &env_s, false, x2, 600, &mut eng, 2.0, false, t1 + Duration::from_millis(100));
        assert_eq!(ed.selected_text(&env_s).as_deref(), Some("ПРОТОН_1"));

        // Triple-click selects all, typing replaces selection
        ed.mouse_press_x(&env_s, &env_s, false, x2, 600, &mut eng, 2.0, false, t1 + Duration::from_millis(200));
        assert_eq!(ed.selected_text(&env_s).as_deref(), Some("ПРОТОН_1 DXVK_HUD=fps"));
        assert!(ed.insert_str(&mut env_s, "VKD3D=1"));
        assert_eq!(env_s, "VKD3D=1");

        // 2. Steam API key masked field: hex filtering + selection replacement + 40-char cap
        let mut api = String::from("AABBCC");
        let mut ked = LineEditState::at_end(&api);
        ked.move_left(&api, true);
        ked.move_left(&api, true);
        assert_eq!(ked.selected_text(&api).as_deref(), Some("CC"));
        assert!(ked.insert_hex_capped(&mut api, " -12ZZ34 ", 40));
        assert_eq!(api, "AABB1234");

        // 3. CoreKeymap Ukrainian + AltGr + NumPad NumLock
        let km = xkb::CoreKeymap::from_parts(
            87,
            6,
            vec![
                0xff9c, 0xffb1, 0, 0, 0, 0, // kc 87: KP_End / KP_1
                0x0067, 0x0047, 0x06d0, 0x06f0, 0x06ad, 0x06bd, // kc 88: g G п П ґ Ґ
            ],
        );
        assert_eq!(typed_char_keymap(&km, xkb::DEFAULT_LEVEL3_MASK, 87, 0), None);
        assert_eq!(
            typed_char_keymap(&km, xkb::DEFAULT_LEVEL3_MASK, 87, xkb::STATE_MOD2),
            Some('1')
        );
        let g1 = 1u16 << 13;
        assert_eq!(typed_char_keymap(&km, xkb::DEFAULT_LEVEL3_MASK, 88, g1), Some('п'));
        assert_eq!(
            typed_char_keymap(&km, xkb::DEFAULT_LEVEL3_MASK, 88, g1 | xkb::DEFAULT_LEVEL3_MASK),
            Some('ґ')
        );
    }

    #[test]
    fn w4_games_optical_scrollbar_and_narrow_list_bounds() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        text.set_mode(TextMode::HardPixel);

        // 1. Optical baseline centers glyphs across fractional & integer scales.
        for &scale in &[1.0_f32, 1.25, 1.5, 1.75, 2.0] {
            let h = (30.0 * scale).round() as i32;
            let base = text.optical_baseline_y(100, h, 12.0, scale, FontRole::UiRegular);
            assert!(base > 100 && base < 100 + h);
        }

        // 2. Render panel in scrolled state, then resize-grow and narrow list render without overflow.
        let mut games = Vec::new();
        for i in 0..20 {
            let mut g = Game::for_tests("local", vec!["test".into()]);
            g.id = format!("local:{i}");
            g.name = format!("Game Title Number {i}");
            g.installed = true;
            g.available = true;
            games.push(g);
        }
        let mut st = AppState {
            settings: Settings {
                show: "all".into(),
                ui_mode: "easy".into(),
                theme: "dark".into(),
                ..Default::default()
            },
            scan: LibraryScan {
                games,
                steam: library::SteamInfo::default(),
                counts: library::LibraryCounts::default(),
                games_dir: std::env::temp_dir(),
                scan_ms: 1,
            },
            profiles: HashMap::new(),
            steam_records: HashMap::new(),
            pending_steam: HashSet::new(),
            links: LinksSnapshot::default(),
            view: "all".into(),
            show_value: "all".into(),
            search_text: String::new(),
            search_edit: LineEditState::default(),
            search_rect: (0, 0, 0, 0),
            selected_id: Some("local:0".into()),
            hover_tile: None,
            hover_nav: None,
            hover_play: false,
            hover_target: HoverTarget::None,
            focus: FocusField::Grid,
            dragging_text: None,
            advanced_open: false,
            env_edit_text: String::new(),
            env_edit: LineEditState::default(),
            env_rect: (0, 0, 0, 0),
            env_edit_gid: None,
            env_select_all: false,
            picks_open: false,
            picks: Vec::new(),
            picks_sub: String::new(),
            grid_scroll: 0,
            grid_max_scroll: 0,
            grid_view_h: 0,
            grid_row_stride: 0,
            grid_row_h: 0,
            grid_top_margin: 0,
            panel_scroll: 0,
            panel_max_scroll: 0,
            list_sort_col: "name".into(),
            list_sort_desc: false,
            toast: None,
            last_click_gid: None,
            last_click_time: Instant::now(),
            sync_covers: false,
            pending_demo: false,
            force_theme: Some("dark".into()),
            drag_grid_sb: None,
            drag_panel_sb: None,
            mid_rect: (0, 0, 0, 0),
            panel_rect: (0, 0, 0, 0),
            fps_rect: (0, 0, 0, 0),
            visible_cache: Vec::new(),
            visible_cols: 3,
            pressed: None,
            refresh_hz: Some(144),
            launch_status: HashMap::new(),
            launch_status_mtime: None,
            ge_installed: false,
            status_watch_until: None,
        };
        st.rebuild_visible();

        let mut surf = ShmSurface::new_offscreen(1020, 460);
        let mut covers = CoverLoader::new();

        // Compact height forces grid/panel scrolling; scroll to max then grow height cleanly.
        let hits_small = render_all_and_clamp(&mut surf, &mut text, &mut covers, &mut st, 1.0);
        let sb = hits_small
            .iter()
            .find_map(|hr| match hr.action {
                HitAction::PanelScrollbar(sb) => {
                    assert!(hr.w >= 16, "panel scrollbar hit_w={} < 16", hr.w);
                    assert!(sb.thumb_h >= VScrollbar::MIN_THUMB_PX);
                    Some(sb)
                }
                _ => None,
            })
            .expect("compact viewport should yield interactive panel scrollbar");
        let (grab, _) = sb.on_press(sb.track_x, sb.thumb_y + sb.thumb_h / 2).expect("thumb press");
        st.panel_scroll = sb.drag_scroll(sb.track_y + sb.track_h, grab);
        assert!(st.panel_scroll > 0);

        // Tall resize shrinks max_scroll; pre-present render_all_and_clamp clamps before returning hits.
        let mut surf_tall = ShmSurface::new_offscreen(1020, 1800);
        let _ = render_all_and_clamp(&mut surf_tall, &mut text, &mut covers, &mut st, 1.0);
        assert!(st.panel_scroll <= st.panel_max_scroll);

        // Narrow list mode: header columns stay strictly within panel bounds.
        st.settings.layout = "list".into();
        let mut surf_narrow = ShmSurface::new_offscreen(680, 600);
        let list_hits = render_all_and_clamp(&mut surf_narrow, &mut text, &mut covers, &mut st, 1.0);
        let hdr_right: i32 = list_hits
            .iter()
            .filter(|hr| matches!(hr.action, HitAction::ListHeader(_)))
            .map(|hr| hr.x + hr.w)
            .max()
            .unwrap_or(0);
        assert!(
            hdr_right <= st.mid_rect.0 + st.mid_rect.2,
            "narrow list header right={hdr_right} overflowed mid_rect={:?}",
            st.mid_rect
        );
    }
}
