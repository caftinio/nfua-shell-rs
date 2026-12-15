//! Full interactive native X11 Welcome Wizard using `nfua-common-rs`
//! (`ShmSurface`, `TextEngine`, `window_geom`, `CursorManager`, `WheelCoalescer`, `dialogs`).

use crate::draw::{
    blit_image_cover, draw_calm_card, draw_line, draw_mode_tile, draw_modern_card,
    draw_showcase_backdrop, draw_showcase_card, draw_step_hero_icon, draw_style_preset_tile,
    draw_text_clipped, draw_theme_preset_card, draw_toggle_row, fill_rect_clipped,
    fill_round_rect, is_fully_inside, optical_center_xy, optical_center_y, wrap_lines,
    DecodedImage, Palette, Rect, Rgb, WallpaperCache,
};
use crate::extras::{self, ExtrasState};
use crate::finish::{self, Choice};
use crate::gpu::{self, GpuStatus};
use crate::lang;
use crate::layout::{self, FooterSpec, HeaderSpec, PillLabel};
use crate::marker;
use crate::network::{self, NetworkState};
use crate::os_update::{self, OsUpdateChoice, UpdateCheck};
use crate::restore::{self, RestoreState};
use crate::safety::{self, APP, DISPLAY_NAME};
use crate::starter::{self, BrowserChoice, StarterState};
use crate::studio::{self, LookChoice, LookState, ShowcaseWallpaperKind, WallpaperInfo};
use crate::system_setup::{self, DisplayChoice, PowerChoice, SystemChoice, SystemState};

use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::dialogs::{self, ConfirmOpts};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, fill_rounded_rect_alpha, mix_rgb, stroke_rounded_rect,
    ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget, UiStyle};
use nfua_common_rs::themes_gallery::{self, ThemePreset, WallpaperPresetHint};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xkb;

use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_BACKSPACE: u32 = 0xff08;
const XK_HOME: u32 = 0xff50;
const XK_LEFT: u32 = 0xff51;
const XK_RIGHT: u32 = 0xff53;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_END: u32 = 0xff57;
const XK_DELETE: u32 = 0xffff;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_ISO_LEFT_TAB: u32 = 0xfe20;
const MOD_CONTROL: u16 = 1 << 2;
const MOD_ALT: u16 = 1 << 3;
const MOD_SUPER: u16 = 1 << 6;

/// Wizard pages with a header pill. Language and keyboard layouts are set by the installer (and
/// stay one click away in Settings), so Welcome opens straight on Display & Power. The Internet
/// page only shows up when the PC is offline (it is skipped by itself otherwise), so an online
/// PC sees exactly three steps.
const STEPS: &[(&str, &str)] = &[
    ("network", "Internet"),
    ("system", "Display & Power"),
    ("look", "Look & Style"),
    ("extras", "Apps"),
];
const IDX_NET: usize = 0;
const IDX_SYS: usize = 1;
const IDX_LOOK: usize = 2;
const IDX_EXTRAS: usize = 3;
const IDX_WORKING: usize = 4;
const IDX_DONE: usize = 5;
/// What `--step` accepts (shown when it gets something else).
pub(crate) const STEP_ARG_HELP: &str = "--step must be 0..5 or network|system|look|extras|working|done";

/// The page `--step` opens on: its index or its name.
pub(crate) fn step_from_arg(v: &str) -> Option<usize> {
    match v.trim().to_ascii_lowercase().as_str() {
        "network" | "internet" => Some(IDX_NET),
        "system" | "display" => Some(IDX_SYS),
        "look" => Some(IDX_LOOK),
        "extras" | "apps" => Some(IDX_EXTRAS),
        "working" => Some(IDX_WORKING),
        "done" => Some(IDX_DONE),
        n => n.parse::<usize>().ok().filter(|&n| n <= IDX_DONE),
    }
}

/// Pages incl. Working and Done (per-page scroll offsets).
const PAGES: usize = IDX_DONE + 1;

struct FlagshipTool {
    id: &'static str,
    title: &'static str,
    bin: &'static str,
    fallback_bin: Option<&'static str>,
    args: &'static [&'static str],
    badge: &'static str,
    desc: &'static str,
}

const FLAGSHIP_TOOLS: &[FlagshipTool] = &[
    FlagshipTool {
        id: "store",
        title: "NFUA Store",
        bin: "nfua-install",
        fallback_bin: None,
        args: &[],
        badge: "Apps",
        desc: "Browse apps, gaming packs, codecs & extras.",
    },
    FlagshipTool {
        id: "studio",
        title: "NFUA Studio",
        bin: "nfua-studio",
        fallback_bin: None,
        args: &[],
        badge: "Themes",
        desc: "Full desktop presets, themes & instant Roll back.",
    },
    FlagshipTool {
        id: "backup",
        title: "Backup & Restore",
        bin: "nfua-backup",
        fallback_bin: None,
        args: &[],
        badge: "Safety",
        desc: "Encrypted backups & fast recovery snapshots.",
    },
    FlagshipTool {
        id: "sound",
        title: "Audio Center",
        bin: "nfua-sound",
        fallback_bin: None,
        args: &[],
        badge: "Audio",
        desc: "Per-app mixer, devices & desktop sound cues.",
    },
    FlagshipTool {
        id: "overlay",
        title: "Overlay Panel",
        bin: "nfua-overlay",
        fallback_bin: None,
        args: &[],
        badge: "Alt+Z",
        desc: "FPS HUD, instant replay & screen capture.",
    },
    FlagshipTool {
        id: "power",
        title: "Power Options",
        bin: "nfua-power",
        fallback_bin: None,
        args: &[],
        badge: "Max Perf",
        desc: "Balanced, High & Maximum Performance plans.",
    },
    FlagshipTool {
        id: "security",
        title: "NFUA Security",
        bin: "nfua-security",
        fallback_bin: Some("nfua-firewall"),
        args: &[],
        badge: "Firewall",
        desc: "Firewall rules, updates & system protection.",
    },
    FlagshipTool {
        id: "calendar",
        title: "Clock & Calendar",
        bin: "nfua-settings",
        fallback_bin: None,
        args: &["--page", "time"],
        badge: "Agenda",
        desc: "Click the taskbar clock for your calendar agenda.",
    },
];

static SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_term_signal(_sig: libc::c_int) {
    let fd = SIGNAL_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let b: u8 = 1;
        unsafe {
            libc::write(fd, &b as *const u8 as *const libc::c_void, 1);
        }
    }
}

/// Background-worker sender that also wakes the event loop through a pipe, so the loop can
/// block in `poll()` with no timeout while idle (0 wakeups) and still see results at once.
#[derive(Clone)]
struct BgTx {
    tx: Sender<BgMsg>,
    /// Write end of the wake pipe; shared so it stays open (and its number is never reused)
    /// while any worker thread still holds a sender.
    wake: Option<std::sync::Arc<std::os::fd::OwnedFd>>,
}

impl BgTx {
    fn send(&self, msg: BgMsg) -> Result<(), Box<mpsc::SendError<BgMsg>>> {
        let r = self.tx.send(msg).map_err(Box::new);
        if let Some(ref fd) = self.wake {
            let b: u8 = 1;
            // Non-blocking: a full pipe already guarantees a pending wakeup.
            unsafe {
                libc::write(fd.as_raw_fd(), &b as *const u8 as *const libc::c_void, 1);
            }
        }
        r
    }
}

/// Non-blocking, close-on-exec pipe; `None` when the system refuses one.
fn wake_pipe() -> Option<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::FromRawFd;
    let mut fds = [-1i32; 2];
    let ok = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } == 0;
    if !ok {
        return None;
    }
    // SAFETY: both fds were just created by pipe2 and are owned by nobody else.
    unsafe {
        Some((
            std::os::fd::OwnedFd::from_raw_fd(fds[0]),
            std::os::fd::OwnedFd::from_raw_fd(fds[1]),
        ))
    }
}

/// Event-loop poll timeout: block forever when idle, tick only while something animates
/// (busy progress bar) or a `--shot` capture waits for its 4 s deadline.
fn loop_timeout_ms(busy: bool, shot_pending: bool, have_wake_pipe: bool) -> i32 {
    if busy || shot_pending || !have_wake_pipe {
        20
    } else {
        -1
    }
}

pub struct UiOptions {
    pub first_sign_in: bool,
    pub standalone: bool,
    pub initial_step: Option<usize>,
    pub theme_override: Option<bool>,
    pub scale_override: Option<f32>,
    pub shot_path: Option<PathBuf>,
}

enum BgMsg {
    NetLoaded(NetworkState),
    NetRefreshed(NetworkState),
    NetConnected(Value, Option<NetworkState>),
    LookLoaded(LookState),
    ExtrasLoaded(ExtrasState, StarterState),
    RestoreLoaded(RestoreState),
    RestoreCreated(Value),
    GpuLoaded(GpuStatus),
    SysLoaded(SystemState),
    UpdChecked(UpdateCheck),
    PlanReady(Vec<String>),
    WorkNote(String),
    Finished(Value),
    WallpaperDecoded(String, u32, DecodedImage),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FocusField {
    None,
    NetPass,
    LangSearch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HitAction {
    StepPill(usize),
    SkipSetup,
    PickLocale(String),
    OpenLangModal,
    LangModalSearch,
    LangModalClearSearch,
    LangModalClose,
    LangModalScrollbar,
    PickThemePreset(String),
    PickShowcaseWallpaper(String),
    GpuOpenDevmgr,
    GpuShowGuide,
    NetRow(usize),
    NetPassInput,
    NetTogglePassVis,
    NetConnect,
    NetRefresh,
    NetOpenSettings,
    LookMode(String),
    LookStylePreset(String),
    LookLiveToggle(bool),
    LookOpenSettings,
    ExOpenWifi,
    ExPickBrowser(String),
    ExBrowserDefaultPin,
    ExOpenStore,
    ExToggleStoreOnFinish,
    SysPickMaxRate,
    SysCombo(SysCombo),
    SysComboItem(usize),
    SysScale(u32),
    SysPreset(String),
    SysTestSound,
    UpdToggle,
    DoneOpenEntry(String, String),
    DoneOpenAllEntries(Vec<String>),
    DoneOpenTool(String),
    DoneCreateRestore,
    ShowPlan,
    ShowAtStartupCheck,
    Back,
    SkipStep,
    Next,
    ModalClose,
    BodyScrollbar,
    ModalScrollbar,
}

/// Dropdowns of the Display & Power page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SysCombo {
    Rate,
    Sink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollDrag {
    Body(i32),
    Modal(i32),
    LangModal(i32),
    NetList(i32),
}

#[derive(Debug, Clone)]
struct HitRegion {
    rect: Rect,
    action: HitAction,
    cursor: CursorKind,
    enabled: bool,
}

struct ModalViewer {
    title: String,
    lines: Vec<String>,
    scroll_y: i32,
    max_scroll: i32,
    is_plan: bool,
}

#[derive(Debug, Clone, Default)]
struct LineEditState {
    cursor: usize,
    anchor: Option<usize>,
    dragging: bool,
    last_click: Option<(Instant, i32, u8)>,
}

impl LineEditState {
    fn reset(&mut self) {
        self.cursor = 0;
        self.anchor = None;
        self.dragging = false;
        self.last_click = None;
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

    fn display_text(value: &str, masked: bool) -> String {
        if masked {
            "\u{2022}".repeat(value.chars().count())
        } else {
            value.to_string()
        }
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
        masked: bool,
        rel_x: i32,
        max_w: i32,
        eng: &mut TextEngine,
        scale: f32,
        shift: bool,
        now: Instant,
    ) {
        let shown = Self::display_text(value, masked);
        let sx = Self::scroll_x(&shown, self.cursor, max_w, eng, scale);
        let idx = Self::char_index_at_x(&shown, rel_x, sx, eng, scale);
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
                    // Masked password fields never reveal word boundaries on double-click.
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
        value: &str,
        masked: bool,
        rel_x: i32,
        max_w: i32,
        eng: &mut TextEngine,
        scale: f32,
    ) -> bool {
        if !self.dragging {
            return false;
        }
        let shown = Self::display_text(value, masked);
        let sx = Self::scroll_x(&shown, self.cursor, max_w, eng, scale);
        let idx = Self::char_index_at_x(&shown, rel_x, sx, eng, scale);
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

struct LangModalState {
    search: String,
    search_edit: LineEditState,
    search_rect: Rect,
    scroll_y: i32,
    max_scroll: i32,
    scrollbar: Option<VScrollbar>,
}

struct WizardState {
    first_sign_in: bool,
    standalone: bool,
    gate_text: Option<String>,
    scale: f32,
    light: bool,
    step: usize,
    skipped: HashSet<String>,
    painted: bool,
    busy: bool,

    // Startup checkbox (true = show at next sign-in, i.e., marker absent or user wants reset)
    show_at_startup: bool,

    // Network
    net_state: Option<NetworkState>,
    net_auto_skipped: bool,
    net_user_opened: bool,
    net_checked_once: bool,
    net_busy: bool,
    net_selected_idx: Option<usize>,
    net_pass: String,
    net_pass_edit: LineEditState,
    net_pass_rect: Rect,
    net_pass_visible: bool,
    dragging_text: Option<FocusField>,
    net_list_scroll: i32,
    net_list_max_scroll: i32,
    net_list_rect: Rect,
    net_list_scrollbar: Option<VScrollbar>,
    net_note: Option<(String, String)>, // (text, kind: "dim"|"good"|"warn")
    net_last: Option<Value>,
    net_open_last: Option<Value>,

    // Display & Power (`None` = left as it is / not touched yet)
    sys_state: Option<SystemState>,
    sys_rate: Option<f64>,
    sys_scale: Option<u32>,
    /// Preset id; `None` until the state is loaded (then the auto preset for this PC).
    sys_preset: Option<String>,
    sys_screen_off: u32,
    sys_sleep: u32,
    sys_lock: String,
    sys_sink: Option<String>,
    sys_combo: Option<SysCombo>,
    sys_combo_rect: Rect,
    sys_note: Option<(String, String)>,

    // NFUA OS update card
    upd_check: Option<UpdateCheck>,
    /// Start a check at the next loop pass (set when the network comes up).
    upd_request: bool,
    upd_enabled: bool,

    // Look & Style
    look_state: Option<LookState>,
    chosen_ui_style: Option<String>,
    /// Result of the last Look & Style click (text, `good` / `warn` / `dim`).
    look_note: Option<(String, String)>,
    chosen_taskbar_alignment: Option<String>,
    chosen_startmenu_layout: Option<String>,
    chosen_mode: Option<String>,
    chosen_accent: Option<String>,
    chosen_accent_surfaces: bool,
    chosen_corner_radius: Option<i32>,
    chosen_wallpaper: Option<String>,
    chosen_live_wallpaper: Option<String>,
    chosen_live_color: Option<String>,
    active_preset_id: Option<String>,
    active_preset: Option<ThemePreset>,
    showcase_note: Option<(String, String)>,
    offline_backdrop: bool,
    window_radius: i32,
    backdrop_path: Option<String>,
    backdrop_live_scene: Option<(String, String)>,
    backdrop_solid: Option<Rgb>,
    wp_list: Vec<WallpaperInfo>,
    wp_cache: WallpaperCache,

    // Language (50 global locales)
    active_locale: String,
    locale_note: Option<(String, String)>,
    lang_modal: Option<LangModalState>,
    /// True once any live theme, layout, wallpaper, or language write succeeded on disk.
    live_changes_written: bool,

    // Apps & Browser
    extras_state: Option<ExtrasState>,
    starter_state: Option<StarterState>,
    chosen_browser: Option<String>,
    browser_default_pin: bool,
    open_store_on_finish: bool,
    store_note: Option<(String, String)>,
    store_last: Option<Value>,
    entry_last: Option<Value>,

    // GPU
    gpu_state: Option<GpuStatus>,
    gpu_note: Option<(String, String)>,
    gpu_devmgr_last: Option<Value>,

    // Restore
    restore_state: Option<RestoreState>,
    restore_busy: bool,
    restore_created_id: Option<String>,
    restore_note: Option<(String, String)>,
    restore_last: Option<Value>,

    // Working / Done
    work_text: String,
    work_tick: u32,
    result: Option<Value>,
    done_apps_note: Option<(String, String)>,
    done_tool_note: Option<(String, String)>,
    done_tool_last: Option<Value>,

    // Readiness
    ready_net: bool,
    ready_look: bool,
    ready_extras: bool,
    ready_gpu: bool,
    ready_sys: bool,

    // Scroll & interaction
    body_scroll: [i32; PAGES],
    body_max_scroll: [i32; PAGES],
    body_clip: Rect,
    body_scrollbar: Option<VScrollbar>,
    modal_scrollbar: Option<VScrollbar>,
    dragging_sb: Option<ScrollDrag>,
    focus: FocusField,
    hovered: Option<HitAction>,
    last_click_time: Instant,
    last_click_action: Option<HitAction>,
    hits: Vec<HitRegion>,
    /// Control under the left button since its press: it acts on the release over the same control.
    pressed: Option<HitAction>,
    /// Last known pointer position inside the window (hover is re-checked after every repaint).
    pointer: Option<(i32, i32)>,
    /// Scroll the body to its end at the next paint (shows a note added below the fold).
    reveal_body_end: bool,
    modal: Option<ModalViewer>,
    should_quit: bool,
}

impl WizardState {
    fn new(opts: &UiOptions, scale: f32) -> Self {
        let th = theme::current_theme();
        let initial_preset = if opts.theme_override.is_none() {
            studio::active_theme_preset_id()
                .as_deref()
                .and_then(themes_gallery::find_theme)
                .copied()
        } else {
            None
        };
        let light = opts.theme_override.unwrap_or_else(|| {
            initial_preset
                .map(|p| !p.dark_mode)
                .unwrap_or_else(|| th.mode(ThemeTarget::Apps) == ThemeMode::Light)
        });
        let gate_text = safety::gate();
        let wp_list = studio::wallpapers();
        let mut backdrop_path = studio::default_wallpaper_path();
        let mut backdrop_live_scene: Option<(String, String)> = None;
        let mut backdrop_solid: Option<Rgb> = None;
        let mut chosen_live_color: Option<String> = None;
        if let Some(p) = initial_preset {
            match p.wallpaper_hint {
                WallpaperPresetHint::StaticAsset(asset) => {
                    let stem = asset
                        .trim_end_matches(".jpg")
                        .trim_end_matches(".jpeg")
                        .trim_end_matches(".png");
                    if let Some(found) = wp_list.iter().find(|w| w.id == stem) {
                        backdrop_path = Some(found.path.clone());
                    } else {
                        backdrop_path = Some(themes_gallery::resolve_static_wallpaper_path(asset));
                    }
                }
                WallpaperPresetHint::LiveScene { scene, color } => {
                    backdrop_live_scene = Some((scene.to_string(), color.to_string()));
                    chosen_live_color = Some(color.to_string());
                }
                WallpaperPresetHint::SolidColor(rgb) => {
                    backdrop_solid = Some(rgb);
                }
            }
        } else if opts.theme_override.is_none() {
            let mode = studio::current_wallpaper_mode();
            let lw = studio::current_live_wallpaper();
            if mode == "live" && lw != "off" {
                let lc = studio::current_live_color();
                backdrop_live_scene = Some((lw, lc.clone()));
                chosen_live_color = Some(lc);
            }
        }
        let active_locale = lang::preview_locale(&i18n::active_locale())
            .map(|m| m.code.to_string())
            .unwrap_or_else(|| "en".to_string());
        let show_at_startup = !marker::exists();
        Self {
            first_sign_in: opts.first_sign_in,
            standalone: opts.standalone,
            gate_text,
            scale,
            light,
            step: opts.initial_step.unwrap_or(0).min(IDX_DONE),
            skipped: HashSet::new(),
            painted: false,
            busy: false,
            show_at_startup,

            net_state: None,
            net_auto_skipped: opts.initial_step.map(|s| s >= 1).unwrap_or(false),
            net_user_opened: opts.initial_step == Some(0),
            net_checked_once: false,
            net_busy: false,
            net_selected_idx: None,
            net_pass: String::new(),
            net_pass_edit: LineEditState::default(),
            net_pass_rect: Rect::default(),
            net_pass_visible: false,
            dragging_text: None,
            net_list_scroll: 0,
            net_list_max_scroll: 0,
            net_list_rect: Rect::default(),
            net_list_scrollbar: None,
            net_note: None,
            net_last: None,
            net_open_last: None,


            sys_state: None,
            sys_rate: None,
            sys_scale: None,
            sys_preset: None,
            sys_screen_off: 10,
            sys_sleep: 30,
            sys_lock: "sleep".to_string(),
            sys_sink: None,
            sys_combo: None,
            sys_combo_rect: Rect::default(),
            sys_note: None,

            upd_check: None,
            upd_request: false,
            upd_enabled: true,

            look_state: None,
            chosen_ui_style: None,
            look_note: None,
            chosen_taskbar_alignment: None,
            chosen_startmenu_layout: None,
            chosen_mode: None,
            chosen_accent: None,
            chosen_accent_surfaces: false,
            chosen_corner_radius: None,
            chosen_wallpaper: None,
            chosen_live_wallpaper: None,
            chosen_live_color,
            active_preset_id: initial_preset.map(|p| p.id.to_string()),
            active_preset: initial_preset,
            showcase_note: None,
            offline_backdrop: opts.shot_path.is_some(),
            window_radius: 0,
            backdrop_path,
            backdrop_live_scene,
            backdrop_solid,
            wp_list,
            wp_cache: WallpaperCache::default(),

            active_locale,
            locale_note: None,
            lang_modal: None,
            live_changes_written: false,

            extras_state: None,
            starter_state: None,
            chosen_browser: None,
            browser_default_pin: false,
            open_store_on_finish: false,
            store_note: None,
            store_last: None,
            entry_last: None,

            gpu_state: None,
            gpu_note: None,
            gpu_devmgr_last: None,

            restore_state: None,
            restore_busy: false,
            restore_created_id: None,
            restore_note: None,
            restore_last: None,

            work_text: String::new(),
            work_tick: 0,
            result: None,
            done_apps_note: None,
            done_tool_note: None,
            done_tool_last: None,

            ready_net: false,
            ready_look: false,
            ready_extras: false,
            ready_gpu: false,
            ready_sys: false,

            body_scroll: [0; PAGES],
            body_max_scroll: [0; PAGES],
            body_clip: Rect::default(),
            body_scrollbar: None,
            modal_scrollbar: None,
            dragging_sb: None,
            focus: FocusField::None,
            hovered: None,
            last_click_time: Instant::now(),
            last_click_action: None,
            hits: Vec::new(),
            pressed: None,
            pointer: None,
            reveal_body_end: false,
            modal: None,
            should_quit: false,
        }
    }

    fn all_ready(&self) -> bool {
        self.ready_net && self.ready_look && self.ready_extras && self.ready_gpu && self.ready_sys
    }

    /// Close every dropdown (a click elsewhere, Esc, Tab, a scrollbar press).
    fn close_combos(&mut self) {
        self.sys_combo = None;
    }

    fn sys_preset_id(&self) -> &str {
        if let Some(ref p) = self.sys_preset {
            return p.as_str();
        }
        system_setup::auto_preset(self.sys_state.as_ref().is_some_and(|s| s.laptop))
    }

    fn sys_power_choice(&self) -> PowerChoice {
        let mut pc = PowerChoice::preset(self.sys_preset_id());
        if pc.preset == "custom" {
            pc.screen_off = self.sys_screen_off;
            pc.sleep = self.sys_sleep;
            pc.lock = self.sys_lock.clone();
        }
        pc
    }

    fn sys_scale_now(&self) -> u32 {
        self.sys_scale
            .or_else(|| self.sys_state.as_ref().map(|s| s.scale_percent))
            .unwrap_or(100)
    }

    fn sys_sink_now(&self) -> Option<String> {
        self.sys_sink
            .clone()
            .or_else(|| self.sys_state.as_ref().and_then(|s| s.default_sink.clone()))
    }

    /// Display & Power: only what differs from the machine now (power always: the Day-1 preset).
    fn system_choice(&self) -> Option<SystemChoice> {
        if self.skipped.contains("system") {
            return None;
        }
        let st = self.sys_state.as_ref()?;
        let mut c = SystemChoice::default();
        if let (Some(r), Some(d)) = (self.sys_rate, st.display.as_ref()) {
            if (r - d.rate).abs() > 0.01 {
                c.display = Some(DisplayChoice {
                    output: d.output.clone(),
                    width: d.width,
                    height: d.height,
                    rate: r,
                });
            }
        }
        c.scale = self.sys_scale.filter(|s| *s != st.scale_percent);
        c.power = Some(self.sys_power_choice());
        c.audio_sink = self
            .sys_sink
            .clone()
            .filter(|s| st.default_sink.as_deref() != Some(s.as_str()));
        Some(c)
    }

    fn os_update_choice(&self) -> Option<OsUpdateChoice> {
        if self.skipped.contains("extras") || !self.upd_enabled {
            return None;
        }
        match self.upd_check {
            Some(UpdateCheck::Available { ref items, .. }) => Some(OsUpdateChoice {
                packages: items.iter().map(|i| i.package.clone()).collect(),
            }),
            _ => None,
        }
    }

    fn palette(&self) -> Palette {
        if let Some(ref preset) = self.active_preset {
            return Palette::for_preset(preset, self.chosen_accent.as_deref());
        }
        Palette::for_mode(self.light, self.chosen_accent.as_deref())
    }

    fn current_showcase_wallpaper_id(&self) -> Option<&'static str> {
        if let Some((ref scene, ref color)) = self.backdrop_live_scene {
            return studio::detect_showcase_id("live", scene, color, "");
        }
        if self.backdrop_solid.is_some() {
            return None;
        }
        let lw = self.current_live_wallpaper_id();
        let lc = self.chosen_live_color.as_deref().unwrap_or("default");
        if lw != "off" {
            return studio::detect_showcase_id("live", &lw, lc, "");
        }
        let wp = self
            .chosen_wallpaper
            .as_deref()
            .or(self.backdrop_path.as_deref())
            .unwrap_or_else(|| self.current_wallpaper_id());
        studio::detect_showcase_id("picture", "off", "default", wp)
    }

    fn current_ui_style_id(&self) -> String {
        if let Some(ref u) = self.chosen_ui_style {
            return u.clone();
        }
        if let Some(ref st) = self.look_state {
            if !st.ui_style.is_empty() {
                return st.ui_style.clone();
            }
        }
        studio::current_ui_style().as_str().to_string()
    }

    fn current_live_wallpaper_id(&self) -> String {
        if let Some(ref lw) = self.chosen_live_wallpaper {
            return lw.clone();
        }
        if let Some(ref st) = self.look_state {
            if !st.live_wallpaper.is_empty() {
                return st.live_wallpaper.clone();
            }
        }
        studio::current_live_wallpaper()
    }

    #[cfg(test)]
    fn current_taskbar_alignment(&self) -> String {
        if let Some(ref a) = self.chosen_taskbar_alignment {
            return a.clone();
        }
        if let Some(ref st) = self.look_state {
            if !st.taskbar_alignment.is_empty() {
                return st.taskbar_alignment.clone();
            }
        }
        studio::current_taskbar_alignment()
    }

    #[cfg(test)]
    fn current_startmenu_layout(&self) -> String {
        if let Some(ref l) = self.chosen_startmenu_layout {
            return l.clone();
        }
        if let Some(ref st) = self.look_state {
            if !st.startmenu_layout.is_empty() {
                return st.startmenu_layout.clone();
            }
        }
        studio::current_startmenu_layout()
    }

    #[cfg(test)]
    fn current_corner_radius(&self) -> i32 {
        if let Some(r) = self.chosen_corner_radius {
            return r;
        }
        self.look_state.as_ref().map(|s| s.corner_radius).unwrap_or(0)
    }

    fn current_wallpaper_id(&self) -> &str {
        if let Some(ref wp_path) = self.chosen_wallpaper {
            if let Some(w) = self.wp_list.iter().find(|x| &x.path == wp_path) {
                return w.id.as_str();
            }
        }
        studio::DEFAULT_WALLPAPER_ID
    }

    fn current_style_preset_id(&self) -> &'static str {
        if self.current_ui_style_id() == "modern" {
            "modern"
        } else {
            "classic"
        }
    }

    fn look_choice(&self) -> Option<LookChoice> {
        if self.skipped.contains("look") {
            return None;
        }
        let st = self.look_state.as_ref();
        let studio_ok = st.map(|s| s.available && s.error.is_none()).unwrap_or(false);
        let mut c = LookChoice::default();
        if studio_ok {
            let st_ref = st.unwrap();
            if let Some(ref m) = self.chosen_mode {
                if m != &st_ref.mode {
                    c.mode = Some(m.clone());
                }
            }
            if let Some(ref a) = self.chosen_accent {
                if !a.eq_ignore_ascii_case(&st_ref.accent) {
                    c.accent = Some(a.clone());
                }
            }
            if self.chosen_accent_surfaces != st_ref.accent_surfaces {
                c.accent_surfaces = Some(self.chosen_accent_surfaces);
            }
        }
        // The picture is written straight into the desktop config: no NFUA Studio needed.
        if let Some(ref wp) = self.chosen_wallpaper {
            c.wallpaper = Some(wp.clone());
        }
        if let Some(ref us) = self.chosen_ui_style {
            let cur_us = st
                .map(|s| s.ui_style.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("classic");
            if cur_us != us.as_str() {
                c.ui_style = Some(us.clone());
            }
        }
        if let Some(ref lw) = self.chosen_live_wallpaper {
            let cur_lw = st
                .map(|s| s.live_wallpaper.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("off");
            if cur_lw != lw.as_str() {
                c.live_wallpaper = Some(lw.clone());
            }
        }
        if let Some(ref a) = self.chosen_taskbar_alignment {
            if st.map(|s| s.taskbar_alignment != *a).unwrap_or(true) {
                c.taskbar_alignment = Some(a.clone());
            }
        }
        if let Some(ref l) = self.chosen_startmenu_layout {
            if st.map(|s| s.startmenu_layout != *l).unwrap_or(true) {
                c.startmenu_layout = Some(l.clone());
            }
        }
        if let Some(cr) = self.chosen_corner_radius {
            if st
                .map(|s| s.corner_radius_available && s.corner_radius != cr)
                .unwrap_or(false)
            {
                c.corner_radius = Some(cr);
            }
        }
        if studio::is_empty(&c) {
            None
        } else {
            Some(c)
        }
    }

    fn browser_choice(&self) -> Option<BrowserChoice> {
        if self.skipped.contains("extras") {
            return None;
        }
        let bid = self.chosen_browser.as_ref()?;
        Some(BrowserChoice {
            id: bid.clone(),
            set_default: self.browser_default_pin,
            pin: self.browser_default_pin,
        })
    }

    fn choice(&self) -> Choice {
        Choice {
            look: self.look_choice(),
            extras: None,
            apps: None,
            browser: self.browser_choice(),
            system: self.system_choice(),
            open_store: !self.skipped.contains("extras") && self.open_store_on_finish,
            os_update: self.os_update_choice(),
        }
    }

    fn visible_steps(&self) -> Vec<usize> {
        (0..STEPS.len())
            .filter(|&j| !(j == 0 && self.net_auto_skipped))
            .collect()
    }

    fn first_step_idx(&self) -> usize {
        if self.net_auto_skipped { IDX_SYS } else { IDX_NET }
    }

    fn status_json(&self) -> Value {
        let step_name = if self.step < STEPS.len() {
            STEPS[self.step].0
        } else if self.step == IDX_WORKING {
            "working"
        } else {
            "done"
        };
        let mut skipped: Vec<String> = self.skipped.iter().cloned().collect();
        skipped.sort();
        let offline_banner = self
            .net_state
            .as_ref()
            .and_then(|n| n.online)
            == Some(false);
        let gpu_warn = self.gpu_state.as_ref().map(|g| g.warning).unwrap_or(false);
        let restore_offer = self
            .restore_state
            .as_ref()
            .map(|r| r.offer)
            .unwrap_or(false);
        json!({
            "visible": true,
            "step": step_name,
            "painted": self.painted,
            "gate": self.gate_text,
            "busy": self.busy,
            "ready": {
                "network": self.ready_net,
                "look": self.ready_look,
                "extras": self.ready_extras,
                "gpu": self.ready_gpu,
                "system": self.ready_sys,
            },
            "skipped": skipped,
            "marker": marker::read(),
            "first_sign_in": self.first_sign_in,
            "standalone": self.standalone,
            "show_at_startup": self.show_at_startup,
            "result_ok": self.result.as_ref().and_then(|r| r.get("ok")).cloned().unwrap_or(Value::Null),
            "network": {
                "online": self.net_state.as_ref().and_then(|n| n.online),
                "auto_skipped": self.net_auto_skipped,
                "polling": false,
                "offline_banner": offline_banner,
                "last": self.net_last,
                "settings_last": self.net_open_last,
            },
            "import": {
                "shown": false,
                "last": Value::Null,
            },
            "starter": {
                "apps": Vec::<String>::new(),
                "browser": self.chosen_browser,
                "entry_last": self.entry_last,
                "open_store_on_finish": self.open_store_on_finish,
                "store_last": self.store_last,
            },
            "gpu": {
                "warning": gpu_warn,
                "banner_shown": gpu_warn,
                "drivers": self.gpu_state.as_ref().map(|g| g.drivers.clone()).unwrap_or_default(),
                "devmgr_last": self.gpu_devmgr_last,
            },
            "restore": {
                "shown": restore_offer || self.restore_created_id.is_some(),
                "offer": restore_offer,
                "created": self.restore_created_id,
                "last": self.restore_last,
            },
            "mode": if self.light { "light" } else { "dark" },
            "accent": self.chosen_accent.as_deref().unwrap_or("#2563eb"),
            "ui_style": self.current_ui_style_id(),
            "live_wallpaper": self.current_live_wallpaper_id(),
            "locale": self.active_locale,
            "theme_preset": self.active_preset_id,
            "showcase_wallpaper": self.current_showcase_wallpaper_id(),
            "tool_last": self.done_tool_last,
            "system": {
                "laptop": self.sys_state.as_ref().map(|s| s.laptop),
                "display": self.sys_state.as_ref().and_then(|s| s.display.as_ref()).map(system_setup::display_line),
                "preset": self.sys_preset_id(),
                "choice": self.system_choice(),
            },
            "os_update": {
                "check": self.upd_check,
                "enabled": self.upd_enabled,
                "choice": self.os_update_choice(),
            },
        })
    }

    fn apply_bg_msg(&mut self, msg: BgMsg) {
        match msg {
            BgMsg::NetLoaded(st) => {
                let online = st.online;
                let avail = st.available;
                if !st.networks.is_empty() && self.net_selected_idx.is_none() {
                    self.net_selected_idx = Some(0);
                }
                self.net_state = Some(st);
                self.ready_net = true;
                // The update check needs the network: start it unless known offline.
                if online != Some(false) && self.upd_check.is_none() {
                    self.upd_request = true;
                }
                if !self.net_checked_once {
                    self.net_checked_once = true;
                    if !self.net_user_opened && (online == Some(true) || !avail) {
                        self.net_auto_skipped = true;
                        self.skipped.insert("network".to_string());
                        if self.step == IDX_NET {
                            self.step = IDX_SYS;
                        }
                    }
                }
            }
            BgMsg::NetRefreshed(st) => {
                self.net_busy = false;
                self.net_note = None;
                // The list (and its selection) starts over: drop a password typed for the old pick.
                self.net_pass.clear();
                self.net_pass_edit.reset();
                if self.focus == FocusField::NetPass {
                    self.focus = FocusField::None;
                }
                self.net_selected_idx = if st.networks.is_empty() { None } else { Some(0) };
                self.net_state = Some(st);
            }
            BgMsg::NetConnected(conn, st_opt) => {
                self.net_busy = false;
                self.net_pass.clear();
                self.net_pass_edit.reset();
                let ok = conn.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                let settled = matches!(
                    self.upd_check,
                    Some(UpdateCheck::Checking | UpdateCheck::Available { .. } | UpdateCheck::UpToDate { .. } | UpdateCheck::NotInstalled)
                );
                if ok && !settled {
                    self.upd_request = true;
                }
                if ok {
                    let ssid = conn.get("ssid").and_then(|v| v.as_str()).unwrap_or("");
                    self.net_note = Some((format!("Connected to {ssid}."), "good".into()));
                } else {
                    let err = conn
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Could not connect.");
                    self.net_note = Some((err.to_string(), "warn".into()));
                }
                self.net_last = Some(conn);
                if let Some(st) = st_opt {
                    self.net_state = Some(st);
                }
            }
            BgMsg::LookLoaded(st) => {
                self.chosen_accent_surfaces = st.accent_surfaces;
                self.look_state = Some(st);
                self.ready_look = true;
            }
            BgMsg::ExtrasLoaded(ex, st) => {
                self.extras_state = Some(ex);
                self.starter_state = Some(st);
                self.ready_extras = true;
            }
            BgMsg::RestoreLoaded(st) => {
                self.restore_state = Some(st);
            }
            BgMsg::RestoreCreated(res) => {
                self.restore_busy = false;
                let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                if ok {
                    let rid = res
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| "created".to_string());
                    let suffix = if rid == "created" {
                        String::new()
                    } else {
                        format!(" ({rid})")
                    };
                    self.restore_created_id = Some(rid);
                    self.restore_note = Some((
                        format!("Initial restore point created{suffix}."),
                        "good".into(),
                    ));
                } else {
                    let err = res
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Could not create restore point.");
                    self.restore_note = Some((err.to_string(), "warn".into()));
                }
                self.restore_last = Some(res);
            }
            BgMsg::GpuLoaded(st) => {
                self.gpu_state = Some(st);
                self.ready_gpu = true;
            }
            BgMsg::SysLoaded(st) => {
                if self.sys_lock.is_empty() {
                    self.sys_lock = "sleep".into();
                }
                self.sys_state = Some(st);
                self.ready_sys = true;
            }
            BgMsg::UpdChecked(chk) => {
                self.upd_check = Some(chk);
            }
            BgMsg::PlanReady(lines) => {
                if let Some(ref mut m) = self.modal {
                    if m.is_plan {
                        m.lines = lines;
                    }
                }
            }
            BgMsg::WorkNote(note) => {
                self.work_text = note;
            }
            BgMsg::Finished(res) => {
                self.busy = false;
                self.result = Some(res);
                self.show_at_startup = !marker::exists();
                self.step = IDX_DONE;
                self.body_scroll[IDX_DONE] = 0;
            }
            BgMsg::WallpaperDecoded(path, max_side, img) => {
                self.wp_cache.insert(path, max_side, img);
            }
        }
    }
}

use crate::draw::THUMB_SIDE;

/// Footer labels: (full, shortened for a narrow card).
const PLAN_LABEL: (&str, &str) = ("What Finish will do...", "Plan...");
const SIGN_IN_LABEL: (&str, &str) = ("Show on next sign-in", "Next sign-in");
const SKIP_STEP_LABEL: (&str, &str) = ("Skip this step", "Skip");

/// Logical size limits of the centred wizard card.
const CARD_MAX_W: f32 = 920.0;
/// Balanced calm window height so every page fits with zero scrollbar on 1080p/4K and
/// leaves generous breathing margin above the taskbar so the footer is never clipped.
const CARD_MAX_H: f32 = 820.0;

/// The centred wizard card for a `sw × sh` device-pixel surface at scale `s`: up to
/// `CARD_MAX_W × CARD_MAX_H` logical px, keeping a margin on screens that are smaller
/// (1366×768, 1080p at 150 %, 4K at 200 % all get a card that fits the screen).
pub(crate) fn wizard_card_rect(sw: i32, sh: i32, s: f32) -> Rect {
    let px = |v: f32| (v * s).round() as i32;
    let card_w = px(CARD_MAX_W).min((sw - px(40.0)).max(px(520.0))).min(sw);
    let card_h = px(CARD_MAX_H).min((sh - px(32.0)).max(px(420.0))).min(sh);
    Rect::new((sw - card_w) / 2, (sh - card_h) / 2, card_w, card_h)
}

/// Flow `widths` left to right from `x`, wrapping to a new row before anything would cross
/// `x + w`. Returns each item's `(dx, row)`; an item wider than `w` gets a row of its own.
#[cfg(test)]
pub(crate) fn flow_rows(widths: &[i32], w: i32, gap: i32) -> Vec<(i32, i32)> {
    let mut out = Vec::with_capacity(widths.len());
    let mut cx = 0;
    let mut row = 0;
    for &bw in widths {
        if cx > 0 && cx + bw > w {
            cx = 0;
            row += 1;
        }
        out.push((cx, row));
        cx += bw + gap;
    }
    out
}

fn spawn_initial_loads(tx: &BgTx, wp_list: &[WallpaperInfo], backdrop_path: Option<&str>, backdrop_side: u32) {
    if let Some(bp) = backdrop_path {
        let bp = bp.to_string();
        let tx = tx.clone();
        std::thread::spawn(move || {
            if let Some(img) = DecodedImage::decode_file(&bp, backdrop_side) {
                let _ = tx.send(BgMsg::WallpaperDecoded(bp, backdrop_side, img));
            }
        });
    }
    // One thread per thumbnail: a 4K JPEG / PNG takes a moment each, and the strip should
    // fill in together rather than one card at a time.
    for w in wp_list {
        let p = w.path.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            if let Some(img) = DecodedImage::decode_file(&p, THUMB_SIDE) {
                let _ = tx.send(BgMsg::WallpaperDecoded(p, THUMB_SIDE, img));
            }
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(BgMsg::NetLoaded(network::now(false)));
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(BgMsg::LookLoaded(studio::now()));
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let ex = extras::now();
            let mut st = starter::now();
            if st.browsers.is_empty() {
                st.browsers = starter::detect_featured_browsers();
            }
            let _ = tx.send(BgMsg::ExtrasLoaded(ex, st));
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(BgMsg::RestoreLoaded(restore::now()));
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(BgMsg::GpuLoaded(gpu::nvidia_driver_status(None)));
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(BgMsg::SysLoaded(system_setup::now()));
        });
    }
}

/// Start the read-only NFUA OS update check on a worker thread (never blocks the UI).
fn start_update_check(st: &mut WizardState, tx: &BgTx) {
    st.upd_request = false;
    if matches!(st.upd_check, Some(UpdateCheck::Checking)) {
        return;
    }
    st.upd_check = Some(UpdateCheck::Checking);
    let tx = tx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(BgMsg::UpdChecked(os_update::check()));
    });
}

fn to_x11_rect(r: Rect) -> nfua_common_rs::x11::Rect {
    nfua_common_rs::x11::Rect { x: r.x, y: r.y, width: r.w, height: r.h }
}

/// The monitor Welcome opens on: the one under the pointer, else RandR's primary output, else
/// the whole X screen (`fallback`).
fn active_monitor(conn: &RustConnection, root: Window, fallback: Rect) -> Rect {
    use x11rb::protocol::randr::ConnectionExt as _;
    let pointer = conn.query_pointer(root).ok().and_then(|c| c.reply().ok()).map(|p| (i32::from(p.root_x), i32::from(p.root_y)));
    if let (Some((px_, py_)), Some(res)) = (
        pointer,
        conn.randr_get_screen_resources_current(root).ok().and_then(|c| c.reply().ok()),
    ) {
        for crtc in res.crtcs {
            let Some(ci) = conn.randr_get_crtc_info(crtc, res.config_timestamp).ok().and_then(|c| c.reply().ok()) else {
                continue;
            };
            let r = Rect::new(i32::from(ci.x), i32::from(ci.y), i32::from(ci.width), i32::from(ci.height));
            if ci.mode != 0 && r.w > 0 && r.h > 0 && r.contains(px_, py_) {
                return r;
            }
        }
    }
    let (m, _) = nfua_common_rs::x11::primary_monitor(conn, root, to_x11_rect(fallback));
    Rect::new(m.x, m.y, m.width, m.height)
}

fn clip_wizard(conn: &RustConnection, win: Window, w: u32, h: u32, radius: i32) {
    use x11rb::protocol::{shape, xproto::ClipOrdering};
    let rows = nfua_ui::shape::mask_rects_squircle(w, h, radius, nfua_ui::math_ui::WINDOW_N);
    let _ = shape::rectangles(conn, shape::SO::SET, shape::SK::BOUNDING, ClipOrdering::YX_BANDED, win, 0, 0, &rows);
}

fn set_frameless(conn: &RustConnection, win: Window) {
    // _MOTIF_WM_HINTS: flags=2 (decorations), decorations=0
    if let Ok(cookie) = conn.intern_atom(false, b"_MOTIF_WM_HINTS") {
        if let Ok(rep) = cookie.reply() {
            let hints: [u32; 5] = [2, 0, 0, 0, 0];
            let _ = conn.change_property32(
                PropMode::REPLACE,
                win,
                rep.atom,
                rep.atom,
                &hints,
            );
        }
    }
}

fn step3_tr(loc: &str, en: &'static str, uk: &'static str) -> &'static str {
    if loc == "uk" {
        uk
    } else if loc == "en" {
        en
    } else {
        i18n::tr_locale(loc, en)
    }
}

fn localized_step_title(locale: &str, idx: usize) -> String {
    if locale == "en" {
        return STEPS.get(idx).map(|s| s.1).unwrap_or("").to_string();
    }
    match idx {
        IDX_NET => lang::tr(locale, MsgKey::Network).to_string(),
        IDX_SYS => lang::tr(locale, MsgKey::System).to_string(),
        IDX_LOOK => lang::tr(locale, MsgKey::Themes).to_string(),
        IDX_EXTRAS => i18n::tr_locale(locale, "Apps").to_string(),
        _ => STEPS.get(idx).map(|s| s.1).unwrap_or("").to_string(),
    }
}

/// Distinct header label for skipping the entire Welcome wizard (never collides with footer "Skip this step").
fn localized_skip_setup(locale: &str) -> String {
    match locale {
        "en" => "Skip setup".to_string(),
        "uk" => "Пропустити налаштування".to_string(),
        "de" => "Einrichtung überspringen".to_string(),
        "fr" => "Ignorer la configuration".to_string(),
        "es" => "Omitir configuración".to_string(),
        "pl" => "Pomiń konfigurację".to_string(),
        "pt" | "pt-BR" => "Pular configuração".to_string(),
        "it" => "Salta configurazione".to_string(),
        "nl" => "Instellen overslaan".to_string(),
        "tr" => "Kurulumu atla".to_string(),
        "ja" => "セットアップをスキップ".to_string(),
        "ko" => "설정 건너뛰기".to_string(),
        "zh-Hans" => "跳过设置".to_string(),
        "zh-Hant" => "略過設定".to_string(),
        _ => format!("{} \u{b7} {}", lang::tr(locale, MsgKey::Skip), lang::tr(locale, MsgKey::Close)),
    }
}

/// Footer skip label pair `(full, compact)` — on the final step makes clear it skips apps and finishes.
fn localized_skip_step_pair(locale: &str, is_final_step: bool) -> (String, String) {
    if is_final_step {
        if locale == "en" {
            ("Skip apps & Finish".to_string(), "Skip & Finish".to_string())
        } else {
            let s = format!("{} & {}", lang::tr(locale, MsgKey::Skip), lang::tr(locale, MsgKey::Finish));
            (s.clone(), s)
        }
    } else if locale == "en" {
        (SKIP_STEP_LABEL.0.to_string(), SKIP_STEP_LABEL.1.to_string())
    } else {
        let s = lang::tr(locale, MsgKey::Skip).to_string();
        (s.clone(), s)
    }
}

/// Honest confirmation copy for "Skip setup" based on whether live theme/layout/language writes already happened.
fn skip_setup_body(live_written: bool) -> &'static str {
    if live_written {
        "Theme, layout, or language changes you already applied live are kept. Remaining steps will be skipped. You can run Welcome again from Settings."
    } else {
        "Nothing is changed. You can run Welcome again from Settings."
    }
}

/// Draw the full Wizard UI into `surf` and populate `st.hits` for interactive hit-testing.
fn render_wizard(st: &mut WizardState, surf: &mut ShmSurface, text: &mut TextEngine) {
    st.hits.clear();
    st.body_scrollbar = None;
    st.modal_scrollbar = None;
    st.net_list_scrollbar = None;
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let pal = st.palette();

    // Only offline PNGs need a simulated desktop. On X11 the desktop paints
    // the live scene outside our window, even without a compositor.
    let full_rect = Rect::new(0, 0, sw, sh);
    if !st.offline_backdrop {
        surf.clear(pal.card);
    } else if let Some((ref scene, ref color)) = st.backdrop_live_scene {
        draw_showcase_backdrop(
            surf,
            Some((scene.as_str(), color.as_str())),
            None,
            pal.accent,
            pal.scrim,
        );
    } else if let Some(rgb) = st.backdrop_solid {
        draw_showcase_backdrop(surf, None, Some(rgb), pal.accent, pal.scrim);
    } else if let Some(ref wp_path) = st.backdrop_path {
        let target_side = (sw.max(sh) as u32).clamp(640, 1920);
        if let Some(img) = st.wp_cache.get_cached(wp_path, target_side) {
            blit_image_cover(surf, img, full_rect, 0.0, Some(pal.scrim), None);
        } else {
            surf.clear(pal.stage);
        }
    } else {
        surf.clear(pal.stage);
    }

    // 2. Centered elevated Code C rounded window card (responsive across 1366x768, 1080p@150%, 4K@200%)
    let card = if st.offline_backdrop { wizard_card_rect(sw, sh, s) } else { full_rect };
    let bw_1 = px(1.0).max(1);
    let r_win_px = if st.offline_backdrop {
        ModernTokens::radius_px(pal.tok.r_window, card.w, card.h, s)
    } else {
        // Live corners are clipped by XShape. Paint through the outer edge.
        0
    };
    draw_calm_card(surf, card, r_win_px as f32, pal.card, Some((pal.panel_line, bw_1 as f32)), None);

    let mut cur_y = card.y + bw_1;

    // 3. Optional Preview Banner (automation / read-only mode)
    if let Some(ref gtext) = st.gate_text.clone() {
        let msg = format!("Preview only. {gtext}");
        let lines = wrap_lines(text, &msg, 11.5, s, FontRole::UiRegular, card.w - px(48.0));
        let (_, _, lh) = text.line_metrics(11.5, s, FontRole::UiRegular);
        let bh = (lines.len() as i32) * lh + px(12.0);
        let br = Rect::new(card.x + px(16.0), cur_y + px(8.0), card.w - px(32.0), bh);
        let r_ban = ModernTokens::radius_px(pal.tok.r_input, br.w, br.h, s);
        fill_rounded_rect(surf, br.x, br.y, br.w, br.h, r_ban, pal.banner);
        let mut ly = br.y + px(6.0);
        for line in &lines {
            draw_text_clipped(
                surf,
                text,
                line,
                br.x + px(12.0),
                ly,
                11.5,
                s,
                FontRole::UiRegular,
                pal.banner_text,
                None,
            );
            ly += lh;
        }
        cur_y = br.bottom() + px(4.0);
    }

    // 4. Card Header
    let header_h = px(54.0);
    let header = Rect::new(card.x + bw_1, cur_y, card.w - bw_1 * 2, header_h);
    // Header bottom divider
    fill_rect_clipped(
        surf,
        Rect::new(card.x + bw_1, header.bottom(), card.w - bw_1 * 2, bw_1),
        pal.panel_line,
        None,
    );

    // Sharp 90° 3×3 NFUA emblem (Rule #1: strict rx=0!) + "Welcome to NFUA OS", the step pills
    // and "Skip setup", laid out by `layout::header_layout` so nothing clips on a laptop panel.
    let vis = st.visible_steps();
    let on_step = st.step < STEPS.len();
    let cur_step = st.step;
    let pill_font = 11.5;
    let loc_owned = st.active_locale.clone();
    let loc = loc_owned.as_str();
    let hello_str = lang::tr(loc, MsgKey::WelcomeToNfua);
    let skip_lbl_owned = localized_skip_setup(loc);
    let skip_lbl = skip_lbl_owned.as_str();
    let pill_text = |num: usize, j: usize, label: PillLabel| -> (String, FontRole) {
        let is_done = (on_step && j < cur_step) || cur_step == IDX_DONE;
        let role = if (on_step && j == cur_step) || is_done { FontRole::UiBold } else { FontRole::UiRegular };
        let title = localized_step_title(loc, j);
        let lbl = match (label, is_done) {
            (PillLabel::Full, true) => format!("\u{2713} {title}"),
            (PillLabel::Full, false) => format!("{}  {title}", num + 1),
            (PillLabel::Number, true) => "\u{2713}".to_string(),
            (PillLabel::Number, false) => format!("{}", num + 1),
        };
        (lbl, role)
    };
    let hspec = HeaderSpec {
        header,
        logo_w: px(18.0),
        title_w: text.measure_width(hello_str, 13.0, s, FontRole::UiBold),
        skip_text_w: on_step.then(|| text.measure_width(skip_lbl, 11.5, s, FontRole::UiRegular)),
        pills: vis
            .iter()
            .enumerate()
            .map(|(num, &j)| {
                let (full, rf) = pill_text(num, j, PillLabel::Full);
                let (short, rs) = pill_text(num, j, PillLabel::Number);
                (text.measure_width(&full, pill_font, s, rf), text.measure_width(&short, pill_font, s, rs))
            })
            .collect(),
        active: vis.iter().position(|&j| on_step && j == cur_step),
    };
    let hl = layout::header_layout(&hspec, s);
    dialogs::draw_nfua_logo_3x3(surf, hl.logo.x, hl.logo.y, hl.logo.w);
    if let Some(hello_x) = hl.title_x {
        let ty = optical_center_y(text, header, hello_str, 13.0, s, FontRole::UiBold);
        draw_text_clipped(
            surf,
            text,
            hello_str,
            hello_x,
            ty,
            13.0,
            s,
            FontRole::UiBold,
            pal.heading,
            None,
        );
    }

    if let Some(sr) = hl.skip {
        if st.hovered == Some(HitAction::SkipSetup) {
            let r_p = ModernTokens::radius_px(pal.tok.r_pill, sr.w, sr.h, s) as f32;
            fill_round_rect(
                surf,
                sr,
                r_p,
                pal.tok.hover,
                Some((pal.tok.border_strong, bw_1 as f32)),
                None,
            );
        }
        let (stx, sty) = optical_center_xy(text, sr, skip_lbl, 11.5, s, FontRole::UiRegular);
        draw_text_clipped(
            surf,
            text,
            skip_lbl,
            stx,
            sty,
            11.5,
            s,
            FontRole::UiRegular,
            pal.link,
            None,
        );
        st.hits.push(HitRegion {
            rect: sr,
            action: HitAction::SkipSetup,
            cursor: CursorKind::Pointer,
            enabled: !st.busy,
        });
    }

    for (num, (&j, (&pr, &plabel))) in vis.iter().zip(hl.pills.iter().zip(hl.labels.iter())).enumerate() {
        let (lbl, _) = pill_text(num, j, plabel);
        let is_active = on_step && j == st.step;
        let is_done = (on_step && j < st.step) || st.step == IDX_DONE;
        let is_hov = st.hovered == Some(HitAction::StepPill(j));
        let (bg, fg, border, role) = if is_active {
            (pal.accent, pal.accent_fg, None, FontRole::UiBold)
        } else if is_done {
            (
                if is_hov { pal.tok.hover } else { pal.pill_bg },
                pal.good,
                Some((if is_hov { pal.good } else { pal.panel_line }, bw_1 as f32)),
                FontRole::UiBold,
            )
        } else {
            (
                if is_hov { pal.tok.hover } else { pal.pill_bg },
                if is_hov { pal.heading } else { pal.step_off },
                Some((if is_hov { pal.tok.border_strong } else { pal.panel_line }, bw_1 as f32)),
                FontRole::UiRegular,
            )
        };
        let pr_rad = ModernTokens::radius_px(pal.tok.r_pill, pr.w, pr.h, s) as f32;
        fill_round_rect(surf, pr, pr_rad, bg, border, None);
        let (ptx, pty) = optical_center_xy(text, pr, &lbl, pill_font, s, role);
        draw_text_clipped(
            surf,
            text,
            &lbl,
            ptx,
            pty,
            pill_font,
            s,
            role,
            fg,
            None,
        );
        if on_step && !st.busy {
            st.hits.push(HitRegion {
                rect: pr,
                action: HitAction::StepPill(j),
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }

    // 5. Card Footer (60 lpx tall -> 13 lpx breathing room around 34 lpx footer buttons)
    let footer_h = px(60.0);
    let footer = Rect::new(card.x + bw_1, card.bottom() - footer_h - bw_1, card.w - bw_1 * 2, footer_h);
    fill_round_rect(surf, footer, (r_win_px - bw_1).max(0) as f32, pal.card_footer, None, Some(footer));
    if !st.offline_backdrop {
        nfua_ui::math_ui::paint_csd_corners(surf, st.window_radius, bw_1, pal.panel_line);
    }
    // Square off top corners of footer
    fill_rect_clipped(
        surf,
        Rect::new(footer.x, footer.y, footer.w, px(16.0)),
        pal.card_footer,
        None,
    );
    fill_rect_clipped(
        surf,
        Rect::new(footer.x, footer.y, footer.w, bw_1),
        pal.panel_line,
        None,
    );

    // Footer: "What Finish will do..." + "Show on next sign-in" on the left; Back, Skip this
    // step and Next / Finish on the right (`layout::footer_layout` shortens labels before
    // anything can touch or clip).
    let next_lbl = if !on_step {
        if st.step == IDX_DONE {
            if loc == "en" { "Get started" } else { lang::tr(loc, MsgKey::Continue) }
        } else {
            lang::tr(loc, MsgKey::Next)
        }
    } else if st.step == STEPS.len() - 1 {
        if st.gate_text.is_some() {
            if loc == "en" { "Close preview" } else { lang::tr(loc, MsgKey::Close) }
        } else {
            lang::tr(loc, MsgKey::Finish)
        }
    } else {
        lang::tr(loc, MsgKey::Next)
    };
    let back_lbl = lang::tr(loc, MsgKey::Back);
    let is_final_step = on_step && st.step == STEPS.len() - 1;
    let skip_step_owned = localized_skip_step_pair(loc, is_final_step);
    let skip_step_pair = (skip_step_owned.0.as_str(), skip_step_owned.1.as_str());
    let fspec = FooterSpec {
        footer,
        on_step,
        plan_w: (
            text.measure_width(PLAN_LABEL.0, 11.5, s, FontRole::UiRegular),
            text.measure_width(PLAN_LABEL.1, 11.5, s, FontRole::UiRegular),
        ),
        toggle_w: (
            text.measure_width(SIGN_IN_LABEL.0, 12.0, s, FontRole::UiRegular),
            text.measure_width(SIGN_IN_LABEL.1, 12.0, s, FontRole::UiRegular),
        ),
        skip_w: (
            text.measure_width(skip_step_pair.0, 12.0, s, FontRole::UiRegular),
            text.measure_width(skip_step_pair.1, 12.0, s, FontRole::UiRegular),
        ),
        next_w: text.measure_width(next_lbl, 12.0, s, FontRole::UiBold),
        back_w: text.measure_width(back_lbl, 12.0, s, FontRole::UiRegular),
    };
    let fl = layout::footer_layout(&fspec, s);
    let pick = |p: (&str, &str)| if fl.compact { p.1.to_string() } else { p.0.to_string() };

    if let Some(pr) = fl.plan {
        let (_, _, plh) = text.line_metrics(11.5, s, FontRole::UiRegular);
        let plan_str = pick(PLAN_LABEL);
        let ty = optical_center_y(text, pr, &plan_str, 11.5, s, FontRole::UiRegular);
        draw_text_clipped(surf, text, &plan_str, pr.x, ty, 11.5, s, FontRole::UiRegular, pal.link, None);
        if st.hovered == Some(HitAction::ShowPlan) {
            fill_rect_clipped(surf, Rect::new(pr.x, ty + plh - px(1.0), pr.w, bw_1), pal.link, None);
        }
        st.hits.push(HitRegion {
            rect: Rect::new(pr.x - px(4.0), pr.y, pr.w + px(8.0), pr.h),
            action: HitAction::ShowPlan,
            cursor: CursorKind::Pointer,
            enabled: !st.busy,
        });
    }

    // "Show on next sign-in" full-pill toggle switch (`draw_toggle_switch` via `draw_toggle_row`)
    {
        let cb_lbl_owned = if fl.toggle_label { pick(SIGN_IN_LABEL) } else { String::new() };
        let cb_lbl = cb_lbl_owned.as_str();
        let hov = st.hovered == Some(HitAction::ShowAtStartupCheck);
        let en = !st.busy && st.gate_text.is_none();
        draw_toggle_row(surf, text, fl.toggle, cb_lbl, st.show_at_startup, en, hov, &pal, s, None);
        st.hits.push(HitRegion {
            rect: fl.toggle,
            action: HitAction::ShowAtStartupCheck,
            cursor: if en { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: en,
        });
    }

    let next_enabled = on_step || st.step == IDX_DONE;
    draw_button(surf, text, fl.next, next_lbl, true, next_enabled, st.hovered == Some(HitAction::Next), &pal, s, None);
    st.hits.push(HitRegion {
        rect: fl.next,
        action: HitAction::Next,
        cursor: if next_enabled { CursorKind::Pointer } else { CursorKind::Arrow },
        enabled: next_enabled,
    });
    if let Some(skip_r) = fl.skip {
        let en = !st.busy;
        draw_button(surf, text, skip_r, &pick(skip_step_pair), false, en, st.hovered == Some(HitAction::SkipStep), &pal, s, None);
        st.hits.push(HitRegion { rect: skip_r, action: HitAction::SkipStep, cursor: CursorKind::Pointer, enabled: en });
    }
    if let Some(back_r) = fl.back {
        let back_en = !st.busy && st.step > st.first_step_idx();
        draw_button(surf, text, back_r, back_lbl, false, back_en, st.hovered == Some(HitAction::Back), &pal, s, None);
        st.hits.push(HitRegion {
            rect: back_r,
            action: HitAction::Back,
            cursor: if back_en { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: back_en,
        });
    }

    // 6. Card Body Area
    let body_x = card.x + px(40.0);
    let body_w = (card.w - px(80.0)).max(px(400.0));
    let mut y = header.bottom() + px(14.0);

    // Optional GPU warning banner (fixed above hero)
    if st.gpu_state.as_ref().map(|g| g.warning).unwrap_or(false) {
        let g = st.gpu_state.as_ref().unwrap().clone();
        let msg = gpu::banner_message(&g);
        let lines = wrap_lines(text, &msg, 11.5, s, FontRole::UiRegular, body_w - px(24.0));
        let (_, _, lh) = text.line_metrics(11.5, s, FontRole::UiRegular);
        let note_h = if st.gpu_note.is_some() { lh + px(4.0) } else { 0 };
        let bh = px(16.0) + lh + px(4.0) + (lines.len() as i32) * lh + px(34.0) + note_h;
        let br = Rect::new(body_x, y, body_w, bh);
        draw_modern_card(surf, br, Some(pal.panel), Some((pal.warn, bw_1)), &pal, s, None);
        let mut gy = br.y + px(8.0);
        draw_text_clipped(
            surf,
            text,
            i18n::tr_locale(loc, "NVIDIA graphics driver is not active"),
            br.x + px(12.0),
            gy,
            12.0,
            s,
            FontRole::UiBold,
            pal.warn,
            None,
        );
        gy += lh + px(4.0);
        for line in &lines {
            draw_text_clipped(
                surf,
                text,
                line,
                br.x + px(12.0),
                gy,
                11.5,
                s,
                FontRole::UiRegular,
                pal.text,
                None,
            );
            gy += lh;
        }
        gy += px(6.0);
        let dm_r = Rect::new(br.x + px(12.0), gy, px(170.0), px(26.0));
        draw_button(
            surf,
            text,
            dm_r,
            i18n::tr_locale(loc, "Open Device Manager..."),
            false,
            g.devmgr_app,
            st.hovered == Some(HitAction::GpuOpenDevmgr),
            &pal,
            s,
            None,
        );
        st.hits.push(HitRegion {
            rect: dm_r,
            action: HitAction::GpuOpenDevmgr,
            cursor: if g.devmgr_app { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: g.devmgr_app,
        });
        let gd_r = Rect::new(dm_r.right() + px(8.0), gy, px(160.0), px(26.0));
        draw_button(
            surf,
            text,
            gd_r,
            i18n::tr_locale(loc, "Driver setup guide..."),
            false,
            true,
            st.hovered == Some(HitAction::GpuShowGuide),
            &pal,
            s,
            None,
        );
        st.hits.push(HitRegion {
            rect: gd_r,
            action: HitAction::GpuShowGuide,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        if let Some((ref ntxt, ref nkind)) = st.gpu_note {
            let col = if nkind == "warn" { pal.warn } else { pal.text_dim };
            draw_text_clipped(
                surf,
                text,
                ntxt,
                br.x + px(12.0),
                dm_r.bottom() + px(4.0),
                11.0,
                s,
                FontRole::UiRegular,
                col,
                None,
            );
        }
        y = br.bottom() + px(10.0);
    }

    // Hero Row (40×40 icon + H1 + subtitle + top-right 50-language quick pill)
    let (hero_icon, hero_title, hero_sub, hero_icon_col) = match st.step {
        IDX_NET => (
            "network",
            if loc == "en" { "Let's get you connected" } else { lang::tr(loc, MsgKey::Network) },
            "Pick a Wi-Fi network or open Network Settings. You can also skip this step.",
            pal.accent,
        ),
        IDX_SYS => (
            "system",
            if loc == "en" { "Display & Power" } else { lang::tr(loc, MsgKey::Display) },
            "Fine-tune display scale, refresh rate, power mode, and audio output.",
            pal.accent,
        ),
        IDX_LOOK => (
            "look",
            if loc == "en" { "Look & Style" } else { lang::tr(loc, MsgKey::Themes) },
            "Choose your appearance, desktop style, signature theme, and 4K wallpaper.",
            pal.accent,
        ),
        IDX_EXTRAS => (
            "extras",
            if loc == "en" {
                "You're Ready"
            } else if loc == "uk" {
                "Усе готово"
            } else {
                i18n::tr_locale(loc, "Apps")
            },
            step3_tr(
                loc,
                "Pick an optional browser, or open NFUA Store anytime for your apps.",
                "Оберіть браузер за бажанням або відкривайте NFUA Store для програм будь-коли.",
            ),
            pal.accent,
        ),
        IDX_WORKING => (
            "",
            "Setting things up...",
            "This takes a moment. Please keep this window open.",
            pal.accent,
        ),
        _ => {
            let ok = st
                .result
                .as_ref()
                .and_then(|r| r.get("ok"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if ok {
                (
                    "done",
                    "You're all set!",
                    "Your NFUA OS desktop is ready.",
                    pal.good,
                )
            } else {
                (
                    "done",
                    "Almost there",
                    "Some items need attention \u{2014} see the summary below.",
                    pal.warn,
                )
            }
        }
    };

    let icon_r = Rect::new(body_x, y, px(40.0), px(40.0));
    if !hero_icon.is_empty() {
        draw_step_hero_icon(surf, hero_icon, icon_r, hero_icon_col, s);
    }
    let tx = body_x + px(52.0);
    let (_, _, h1_lh) = text.line_metrics(24.0, s, FontRole::UiBold);
    let (_, _, sub_lh) = text.line_metrics(13.0, s, FontRole::UiRegular);

    // Top-right 50-language quick selector pill (never overlaps H1/sub)
    let active_lang_native = lang::preview_locale(loc)
        .map(|m| m.native_name)
        .unwrap_or("English");
    let lang_pill_lbl = format!("{active_lang_native} \u{b7} {} \u{25be}", lang::all_locales().len());
    let lang_pill_w = language_pill_width(text, &lang_pill_lbl, s)
        .min(px(190.0))
        .max(px(90.0));
    let lang_pill_h = px(26.0);
    let lang_pill_r = Rect::new(body_x + body_w - lang_pill_w, y + px(2.0), lang_pill_w, lang_pill_h);
    let h1_w = text.measure_width(hero_title, 24.0, s, FontRole::UiBold);
    let show_hero_lang = st.step < IDX_WORKING && tx + h1_w + px(12.0) <= lang_pill_r.x;

    let h1_max_w = if show_hero_lang {
        (lang_pill_r.x - tx - px(12.0)).max(px(80.0))
    } else {
        (body_x + body_w - tx).max(px(80.0))
    };
    let h1_elided = text.elide_right(hero_title, h1_max_w, 24.0, s, FontRole::UiBold);
    draw_text_clipped(
        surf,
        text,
        &h1_elided,
        tx,
        y - px(2.0),
        24.0,
        s,
        FontRole::UiBold,
        pal.heading,
        None,
    );
    if show_hero_lang {
        let open_lang = st.lang_modal.is_some();
        let hov_lang = st.hovered == Some(HitAction::OpenLangModal);
        let lrad = ModernTokens::radius_px(pal.tok.r_pill, lang_pill_r.w, lang_pill_r.h, s) as f32;
        let (lbg, lfg, lbd) = if open_lang {
            (pal.tok.accent_soft, pal.heading, (pal.ring, (1.5 * s).max(1.5)))
        } else if hov_lang {
            (pal.tok.hover, pal.heading, (pal.tok.border_strong, bw_1 as f32))
        } else {
            (pal.pill_bg, pal.text, (pal.panel_line, bw_1 as f32))
        };
        fill_round_rect(surf, lang_pill_r, lrad, lbg, Some(lbd), None);
        let role = if open_lang { FontRole::UiBold } else { FontRole::UiRegular };
        let lelided = text.elide_right(&lang_pill_lbl, (lang_pill_r.w - px(14.0)).max(10), 11.5, s, role);
        let (ltx, lty) = optical_center_xy(text, lang_pill_r, &lelided, 11.5, s, role);
        draw_text_clipped(surf, text, &lelided, ltx, lty, 11.5, s, role, lfg, None);
        st.hits.push(HitRegion {
            rect: lang_pill_r,
            action: HitAction::OpenLangModal,
            cursor: CursorKind::Pointer,
            enabled: !st.busy,
        });
    }
    // Elided to the card (or left of language pill) so a long subtitle never clips or overlaps.
    let sub_right = if show_hero_lang { lang_pill_r.x - px(12.0) } else { body_x + body_w };
    let hero_sub = text.elide_right(hero_sub, (sub_right - tx).max(px(40.0)), 13.0, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        &hero_sub,
        tx,
        y + h1_lh + px(2.0),
        13.0,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        None,
    );

    let content_top = (y + h1_lh + sub_lh + px(12.0)).max(icon_r.bottom() + px(12.0));
    let content_bottom = footer.y - px(10.0);
    let scroll_clip = Rect::new(body_x, content_top, body_w, (content_bottom - content_top).max(40));
    st.body_clip = scroll_clip;

    let sb_w = px(8.0);
    let inner_w = body_w;
    let scroll_y = st.body_scroll[st.step];
    let content_start_y = content_top - scroll_y;

    let content_end_y = match st.step {
        IDX_NET => render_page_network(st, surf, text, &pal, body_x, content_start_y, inner_w, scroll_clip),
        IDX_SYS => render_page_system(st, surf, text, &pal, body_x, content_start_y, inner_w, scroll_clip),
        IDX_LOOK => render_page_look(st, surf, text, &pal, body_x, content_start_y, inner_w, scroll_clip),
        IDX_EXTRAS => render_page_extras(st, surf, text, &pal, body_x, content_start_y, inner_w, scroll_clip),
        IDX_WORKING => render_page_working(st, surf, text, &pal, body_x, content_start_y, inner_w, scroll_clip),
        _ => render_page_done(st, surf, text, &pal, body_x, content_start_y, inner_w, scroll_clip),
    };

    let content_h = (content_end_y - content_start_y).max(0);
    let max_sc = (content_h - scroll_clip.h).max(0);
    st.body_max_scroll[st.step] = max_sc;
    if st.reveal_body_end {
        st.reveal_body_end = false;
        if st.body_scroll[st.step] != max_sc {
            // The page was painted at the old scroll offset: paint it again at its end.
            st.body_scroll[st.step] = max_sc;
            render_wizard(st, surf, text);
            return;
        }
    }
    if st.body_scroll[st.step] > max_sc {
        st.body_scroll[st.step] = max_sc;
    }

    // Draw vertical scrollbar if scrollable (draggable thumb + track click-jump + generous hit strip)
    let min_hit_w = px(16.0).max(16);
    st.body_scrollbar = if max_sc > 0 {
        VScrollbar::compute(
            card.right() - bw_1 - px(22.0),
            scroll_clip.y,
            sb_w,
            scroll_clip.h,
            scroll_clip.h,
            content_h,
            st.body_scroll[st.step],
            px(24.0),
            min_hit_w,
        )
    } else {
        None
    };
    if let Some(sb) = st.body_scrollbar {
        let track = Rect::new(sb.track_x, sb.track_y, sb.track_w, sb.track_h);
        fill_rect_clipped(surf, track, pal.card_footer, None);
        let active = st.hovered == Some(HitAction::BodyScrollbar)
            || matches!(st.dragging_sb, Some(ScrollDrag::Body(_)));
        let thumb_col = if active {
            mix_rgb(pal.field_border, pal.text, 0.35)
        } else {
            pal.field_border
        };
        fill_round_rect(
            surf,
            Rect::new(sb.track_x + px(1.0), sb.thumb_y, sb.track_w - px(2.0), sb.thumb_h),
            pxf(3.0),
            thumb_col,
            None,
            None,
        );
        st.hits.push(HitRegion {
            rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
            action: HitAction::BodyScrollbar,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }

    // Floating dropdown of the Display & Power page
    if st.step == IDX_SYS {
        if let Some(which) = st.sys_combo {
            render_sys_combo(st, surf, text, &pal, which, card);
        }
    }

    // Modal viewer overlay (What Finish will do / NVIDIA driver setup guide)
    if let Some(ref mut modal) = st.modal {
        surf.blend_rect(0, 0, sw, sh, (0, 0, 0), 150);
        let mw = px(680.0).min(sw - px(48.0));
        let mh = px(460.0).min(sh - px(48.0));
        let mr = Rect::new((sw - mw) / 2, (sh - mh) / 2, mw, mh);
        draw_card(surf, mr.x, mr.y, mr.w, mr.h, s, &pal.tok);
        draw_text_clipped(
            surf,
            text,
            &modal.title,
            mr.x + px(22.0),
            mr.y + px(16.0),
            15.0,
            s,
            FontRole::UiBold,
            pal.heading,
            None,
        );
        let box_r = Rect::new(
            mr.x + px(22.0),
            mr.y + px(48.0),
            mr.w - px(44.0),
            mr.h - px(108.0),
        );
        let r_box = ModernTokens::radius_px(pal.tok.r_input, box_r.w, box_r.h, s);
        fill_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, r_box, pal.field);
        stroke_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, r_box, bw_1, pal.panel_line);
        let (_, _, lh) = text.line_metrics(12.0, s, FontRole::UiRegular);
        let msb_w = px(10.0);
        let mut wrapped = Vec::new();
        for l in &modal.lines {
            wrapped.extend(wrap_lines(
                text,
                l,
                12.0,
                s,
                FontRole::UiRegular,
                box_r.w - px(28.0) - msb_w,
            ));
        }
        let total_h = (wrapped.len() as i32) * (lh + px(2.0)) + px(16.0);
        modal.max_scroll = (total_h - box_r.h).max(0);
        modal.scroll_y = modal.scroll_y.clamp(0, modal.max_scroll);
        let mut ly = box_r.y + px(10.0) - modal.scroll_y;
        let inner_clip = Rect::new(box_r.x + 2, box_r.y + 2, box_r.w - msb_w - 6, box_r.h - 4);
        for l in &wrapped {
            let col = if l.trim_start().starts_with('!') {
                pal.warn
            } else {
                pal.text
            };
            draw_text_clipped(
                surf,
                text,
                l,
                box_r.x + px(12.0),
                ly,
                12.0,
                s,
                FontRole::UiRegular,
                col,
                Some(inner_clip),
            );
            ly += lh + px(2.0);
        }
        let modal_sb = if modal.max_scroll > 0 {
            VScrollbar::compute(
                box_r.right() - msb_w - px(3.0),
                box_r.y + px(4.0),
                msb_w + px(3.0),
                box_r.h - px(8.0),
                box_r.h,
                total_h,
                modal.scroll_y,
                px(24.0),
                min_hit_w,
            )
        } else {
            None
        };
        if let Some(sb) = modal_sb {
            let active = st.hovered == Some(HitAction::ModalScrollbar)
                || matches!(st.dragging_sb, Some(ScrollDrag::Modal(_)));
            let thumb_col = if active {
                mix_rgb(pal.field_border, pal.text, 0.35)
            } else {
                pal.field_border
            };
            fill_rect_clipped(
                surf,
                Rect::new(sb.track_x, sb.track_y, msb_w, sb.track_h),
                pal.card_footer,
                None,
            );
            fill_round_rect(
                surf,
                Rect::new(sb.track_x + px(1.0), sb.thumb_y, msb_w - px(2.0), sb.thumb_h),
                pxf(3.0),
                thumb_col,
                None,
                None,
            );
        }
        st.modal_scrollbar = modal_sb;
        let close_r = Rect::new(mr.right() - px(116.0), mr.bottom() - px(46.0), px(96.0), px(32.0));
        draw_button(
            surf,
            text,
            close_r,
            lang::tr(&st.active_locale, MsgKey::Close),
            true,
            true,
            st.hovered == Some(HitAction::ModalClose),
            &pal,
            s,
            None,
        );
        // Replace hits so modal captures all clicks cleanly
        st.hits.clear();
        if let Some(sb) = st.modal_scrollbar {
            st.hits.push(HitRegion {
                rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                action: HitAction::ModalScrollbar,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
        st.hits.push(HitRegion {
            rect: close_r,
            action: HitAction::ModalClose,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    } else if st.lang_modal.is_some() {
        render_lang_modal(st, surf, text, &pal);
    }

    // Visual pressed highlight on whichever enabled control is currently held down under the cursor
    if let Some(ref pressed_act) = st.pressed {
        if st.hovered.as_ref() == Some(pressed_act) {
            if let Some(hr) = st.hits.iter().rev().find(|h| h.enabled && &h.action == pressed_act) {
                let r_p = ModernTokens::radius_px(pal.tok.r_input, hr.rect.w, hr.rect.h, s);
                let shade = if st.light { (15, 23, 42) } else { (0, 0, 0) };
                fill_rounded_rect_alpha(surf, hr.rect.x, hr.rect.y, hr.rect.w, hr.rect.h, r_p, shade, 0.20);
                stroke_rounded_rect(surf, hr.rect.x, hr.rect.y, hr.rect.w, hr.rect.h, r_p, bw_1, pal.accent);
            }
        }
    }

    st.painted = true;
}

/// Searchable 50-language global picker modal overlay.
fn render_lang_modal(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
) {
    let Some(mut lm) = st.lang_modal.take() else {
        return;
    };
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let bw_1 = px(1.0).max(1);
    let min_hit_w = px(14.0).max(14);
    let loc_owned = st.active_locale.clone();
    let loc = loc_owned.as_str();

    surf.blend_rect(0, 0, sw, sh, (0, 0, 0), 150);
    let mw = px(720.0).min(sw - px(48.0));
    let mh = px(540.0).min(sh - px(48.0));
    let mr = Rect::new((sw - mw) / 2, (sh - mh) / 2, mw, mh);
    draw_card(surf, mr.x, mr.y, mr.w, mr.h, s, &pal.tok);

    let title = format!("{} \u{b7} {}", lang::tr(loc, MsgKey::Language), lang::all_locales().len());
    draw_text_clipped(
        surf,
        text,
        &title,
        mr.x + px(22.0),
        mr.y + px(16.0),
        15.0,
        s,
        FontRole::UiBold,
        pal.heading,
        None,
    );
    let extra_langs = lang::all_locales().len().saturating_sub(2);
    let sub = nfua_common_rs::i18n::tr_locale(loc, "Ukrainian, English & {count} global languages")
        .replace("{count}", &extra_langs.to_string());
    let title_w = text.measure_width(&title, 15.0, s, FontRole::UiBold);
    let (_, _, lh15) = text.line_metrics(15.0, s, FontRole::UiBold);
    let (_, _, lh115) = text.line_metrics(11.5, s, FontRole::UiRegular);
    let sub_x = mr.x + px(22.0) + title_w + px(10.0);
    if sub_x + px(80.0) < mr.right() - px(22.0) {
        let sub_el = text.elide_right(&sub, mr.right() - px(22.0) - sub_x, 11.5, s, FontRole::UiRegular);
        draw_text_clipped(
            surf,
            text,
            &sub_el,
            sub_x,
            mr.y + px(16.0) + (lh15 - lh115) / 2,
            11.5,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            None,
        );
    }

    // Search row
    let search_y = mr.y + px(48.0);
    let search_h = px(32.0);
    let clear_w = if lm.search.is_empty() { 0 } else { px(68.0) };
    let clear_gap = if lm.search.is_empty() { 0 } else { px(8.0) };
    let search_r = Rect::new(
        mr.x + px(22.0),
        search_y,
        mr.w - px(44.0) - clear_w - clear_gap,
        search_h,
    );
    lm.search_rect = search_r;
    draw_line_edit(
        surf,
        text,
        search_r,
        &lm.search,
        Some(&lm.search_edit),
        "Search language, native name, or code (e.g. uk, Deutsch, 日本語)...",
        false,
        st.focus == FocusField::LangSearch,
        true,
        pal,
        s,
        None,
    );

    let clear_r = (!lm.search.is_empty()).then(|| {
        let r = Rect::new(search_r.right() + px(8.0), search_y, clear_w, search_h);
        draw_button(
            surf,
            text,
            r,
            i18n::tr_locale(loc, "Clear"),
            false,
            true,
            st.hovered == Some(HitAction::LangModalClearSearch),
            pal,
            s,
            None,
        );
        r
    });

    // Scrollable 50-language grid box
    let box_r = Rect::new(
        mr.x + px(22.0),
        search_r.bottom() + px(10.0),
        mr.w - px(44.0),
        (mr.bottom() - px(58.0) - (search_r.bottom() + px(10.0))).max(px(120.0)),
    );
    let r_box = ModernTokens::radius_px(pal.tok.r_input, box_r.w, box_r.h, s);
    fill_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, r_box, pal.field);
    stroke_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, r_box, bw_1, pal.panel_line);

    let filtered = lang::filter_locales(&lm.search);
    let msb_w = px(10.0);
    let pad = px(10.0);
    let inner_w = box_r.w - pad * 2 - msb_w - px(4.0);
    let cols = if inner_w >= px(440.0) { 2 } else { 1 };
    let col_gap = px(8.0);
    let row_gap = px(6.0);
    let tile_w = ((inner_w - col_gap * (cols - 1)) / cols).max(px(160.0));
    let tile_h = px(40.0);
    let rows = if filtered.is_empty() {
        1
    } else {
        (filtered.len() as i32 + cols - 1) / cols
    };
    let total_h = rows * (tile_h + row_gap) - row_gap + pad * 2;
    lm.max_scroll = (total_h - box_r.h).max(0);
    lm.scroll_y = lm.scroll_y.clamp(0, lm.max_scroll);

    let inner_clip = Rect::new(
        box_r.x + 2,
        box_r.y + 2,
        box_r.w - msb_w - px(6.0),
        box_r.h - 4,
    );
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiBold);
    let (_, _, lh10) = text.line_metrics(10.0, s, FontRole::UiRegular);

    // Replace background hits so modal captures all clicks cleanly
    st.hits.clear();
    st.hits.push(HitRegion {
        rect: search_r,
        action: HitAction::LangModalSearch,
        cursor: CursorKind::Text,
        enabled: true,
    });
    if let Some(cr) = clear_r {
        st.hits.push(HitRegion {
            rect: cr,
            action: HitAction::LangModalClearSearch,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }

    if filtered.is_empty() {
        draw_text_clipped(
            surf,
            text,
            i18n::tr_locale(loc, "No matching languages found."),
            box_r.x + pad,
            box_r.y + pad,
            12.0,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            Some(inner_clip),
        );
    } else {
        for (idx, meta) in filtered.iter().enumerate() {
            let row = (idx as i32) / cols;
            let col = (idx as i32) % cols;
            let tr = Rect::new(
                box_r.x + pad + col * (tile_w + col_gap),
                box_r.y + pad + row * (tile_h + row_gap) - lm.scroll_y,
                tile_w,
                tile_h,
            );
            if tr.bottom() < inner_clip.y || tr.y > inner_clip.bottom() {
                continue;
            }
            let act = HitAction::PickLocale(meta.code.to_string());
            let is_active = st.active_locale == meta.code;
            let is_hov = st.hovered.as_ref() == Some(&act);
            let bg = if is_active {
                pal.tok.accent_soft
            } else if is_hov {
                pal.tok.hover
            } else {
                pal.panel
            };
            let bcol = if is_active {
                pal.accent
            } else if is_hov {
                pal.tok.border_strong
            } else {
                pal.panel_line
            };
            let bw = if is_active { px(2.0).max(2) } else { bw_1 };
            draw_modern_card(surf, tr, Some(bg), Some((bcol, bw)), pal, s, Some(inner_clip));

            // Right badges (code + optional RTL)
            let code_w = draw_badge(
                surf,
                text,
                tr.right() - px(8.0),
                tr.y + tr.h / 2,
                meta.code,
                if is_active { pal.accent } else { pal.card_footer },
                if is_active { pal.accent_fg } else { pal.text_dim },
                None,
                is_active,
                s,
                Some(inner_clip),
            );
            let mut badges_w = code_w + px(8.0);
            if meta.rtl {
                let rtl_w = draw_badge(
                    surf,
                    text,
                    tr.right() - px(8.0) - code_w - px(4.0),
                    tr.y + tr.h / 2,
                    "RTL",
                    pal.banner,
                    pal.banner_text,
                    None,
                    true,
                    s,
                    Some(inner_clip),
                );
                badges_w += rtl_w + px(4.0);
            }

            let text_max = (tr.w - badges_w - px(18.0)).max(px(40.0));
            let nat = text.elide_right(meta.native_name, text_max, 12.0, s, FontRole::UiBold);
            let show_eng = meta.english_name != meta.native_name;
            if show_eng {
                draw_text_clipped(
                    surf,
                    text,
                    &nat,
                    tr.x + px(10.0),
                    tr.y + px(5.0),
                    12.0,
                    s,
                    FontRole::UiBold,
                    if is_active { pal.heading } else { pal.text },
                    Some(inner_clip),
                );
                let eng = text.elide_right(meta.english_name, text_max, 10.0, s, FontRole::UiRegular);
                draw_text_clipped(
                    surf,
                    text,
                    &eng,
                    tr.x + px(10.0),
                    tr.y + px(5.0) + lh12 + px(1.0),
                    10.0,
                    s,
                    FontRole::UiRegular,
                    pal.text_dim,
                    Some(inner_clip),
                );
                let _ = lh10;
            } else {
                draw_text_clipped(
                    surf,
                    text,
                    &nat,
                    tr.x + px(10.0),
                    tr.y + (tr.h - lh12) / 2,
                    12.0,
                    s,
                    FontRole::UiBold,
                    if is_active { pal.heading } else { pal.text },
                    Some(inner_clip),
                );
            }

            if let Some(hr) = tr.intersect(inner_clip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: act,
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
        }
    }

    let modal_sb = if lm.max_scroll > 0 {
        VScrollbar::compute(
            box_r.right() - msb_w - px(3.0),
            box_r.y + px(4.0),
            msb_w + px(3.0),
            box_r.h - px(8.0),
            box_r.h,
            total_h,
            lm.scroll_y,
            px(24.0),
            min_hit_w,
        )
    } else {
        None
    };
    if let Some(sb) = modal_sb {
        let active = st.hovered == Some(HitAction::LangModalScrollbar)
            || matches!(st.dragging_sb, Some(ScrollDrag::LangModal(_)));
        let thumb_col = if active {
            mix_rgb(pal.field_border, pal.text, 0.35)
        } else {
            pal.field_border
        };
        fill_rect_clipped(
            surf,
            Rect::new(sb.track_x, sb.track_y, msb_w, sb.track_h),
            pal.card_footer,
            None,
        );
        fill_round_rect(
            surf,
            Rect::new(sb.track_x + px(1.0), sb.thumb_y, msb_w - px(2.0), sb.thumb_h),
            pxf(3.0),
            thumb_col,
            None,
            None,
        );
        st.hits.push(HitRegion {
            rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
            action: HitAction::LangModalScrollbar,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }
    lm.scrollbar = modal_sb;

    // Active status + Close button at modal bottom
    let active_meta = lang::preview_locale(loc);
    let foot_txt = match active_meta {
        Some(m) => format!("Active: {} ({})", m.native_name, m.code),
        None => format!("Active: {loc}"),
    };
    draw_text_clipped(
        surf,
        text,
        &foot_txt,
        mr.x + px(22.0),
        mr.bottom() - px(38.0),
        11.5,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        None,
    );
    let close_r = Rect::new(mr.right() - px(116.0), mr.bottom() - px(46.0), px(96.0), px(32.0));
    draw_button(
        surf,
        text,
        close_r,
        lang::tr(loc, MsgKey::Close),
        true,
        true,
        st.hovered == Some(HitAction::LangModalClose),
        pal,
        s,
        None,
    );
    st.hits.push(HitRegion {
        rect: close_r,
        action: HitAction::LangModalClose,
        cursor: CursorKind::Pointer,
        enabled: true,
    });

    st.lang_modal = Some(lm);
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    primary: bool,
    enabled: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let bw = (1.0 * s).round().max(1.0);
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, s) as f32;
    let (bg, fg, border, role) = if primary {
        if !enabled {
            (pal.button, pal.text_disabled, Some((pal.panel_line, bw)), FontRole::UiBold)
        } else if hovered {
            (pal.accent_hover, pal.accent_fg, None, FontRole::UiBold)
        } else {
            (pal.accent, pal.accent_fg, None, FontRole::UiBold)
        }
    } else if !enabled {
        (pal.panel, pal.text_disabled, Some((pal.panel_line, bw)), FontRole::UiRegular)
    } else if hovered {
        (pal.button_hover, pal.heading, Some((pal.tok.border_strong, bw)), FontRole::UiRegular)
    } else {
        (pal.button, pal.text, Some((pal.button_border, bw)), FontRole::UiRegular)
    };
    fill_round_rect(surf, r, rad, bg, border, clip);
    let elided = text.elide_right(label, (r.w - (16.0 * s) as i32).max(10), 12.0, s, role);
    let (tx, ty) = optical_center_xy(text, r, &elided, 12.0, s, role);
    draw_text_clipped(surf, text, &elided, tx, ty, 12.0, s, role, fg, clip);
}

fn language_pill_width(text: &mut TextEngine, label: &str, s: f32) -> i32 {
    let regular = text.measure_width(label, 11.5, s, FontRole::UiRegular);
    let bold = text.measure_width(label, 11.5, s, FontRole::UiBold);
    regular.max(bold) + (24.0 * s).round() as i32
}

#[allow(clippy::too_many_arguments)]
fn draw_seg_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    checked: bool,
    enabled: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let bw = (1.0 * s).round().max(1.0);
    let ring_w = (1.5 * s).max(1.5);
    let rad = ModernTokens::radius_px(pal.tok.r_input, r.w, r.h, s) as f32;
    let (bg, fg, border, role) = if !enabled {
        (pal.pill_bg, pal.text_disabled, (pal.panel_line, bw), FontRole::UiRegular)
    } else if checked {
        (pal.tok.accent_soft, pal.heading, (pal.ring, ring_w), FontRole::UiBold)
    } else if hovered {
        (pal.tok.hover, pal.heading, (pal.tok.border_strong, bw), FontRole::UiRegular)
    } else {
        (pal.pill_bg, pal.text, (pal.panel_line, bw), FontRole::UiRegular)
    };
    fill_round_rect(surf, r, rad, bg, Some(border), clip);
    let elided = text.elide_right(label, (r.w - (14.0 * s) as i32).max(10), 11.5, s, role);
    let (tx, ty) = optical_center_xy(text, r, &elided, 11.5, s, role);
    draw_text_clipped(surf, text, &elided, tx, ty, 11.5, s, role, fg, clip);
}

#[allow(clippy::too_many_arguments)]
fn draw_line_edit(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    value: &str,
    edit: Option<&LineEditState>,
    placeholder: &str,
    masked: bool,
    focused: bool,
    enabled: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let bw = (1.0 * s).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_input, r.w, r.h, s);
    let bcol = if !enabled {
        pal.panel_line
    } else if focused {
        pal.accent
    } else {
        pal.field_border
    };
    let bg = if enabled { pal.field } else { pal.panel };
    if is_fully_inside(r, clip) {
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bcol);
    } else {
        fill_round_rect(surf, r, rad as f32, bg, Some((bcol, bw as f32)), clip);
    }
    let (_, _, lh) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let ty = r.y + (r.h - lh) / 2;
    let tx = r.x + px(12.0);
    let max_w = (r.w - px(24.0)).max(20);
    let inner_rect = Rect::new(tx, r.y + bw, max_w, (r.h - 2 * bw).max(1));
    let text_clip = match clip {
        Some(c) => inner_rect.intersect(c),
        None => Some(inner_rect),
    };

    if value.is_empty() {
        let col = if !enabled { pal.text_disabled } else { pal.text_dim };
        let elided = text.elide_right(placeholder, max_w, 12.0, s, FontRole::UiRegular);
        draw_text_clipped(
            surf,
            text,
            &elided,
            tx,
            ty,
            12.0,
            s,
            FontRole::UiRegular,
            col,
            text_clip,
        );
        if focused && enabled {
            fill_rect_clipped(surf, Rect::new(tx, ty, px(1.5).max(1), lh), pal.text, text_clip);
        }
        return;
    }

    let shown = LineEditState::display_text(value, masked);
    let len = value.chars().count();
    let cur = edit.map(|e| e.cursor.min(len)).unwrap_or(len);
    let sel = if focused && enabled {
        edit.and_then(|e| e.sel_range(value))
    } else {
        None
    };
    let sx = LineEditState::scroll_x(&shown, cur, max_w, text, s);
    let draw_x = tx - sx;
    let fg = if !enabled { pal.text_disabled } else { pal.text };

    if let Some((sel_s, sel_e)) = sel {
        let bs = LineEditState::byte_idx(&shown, sel_s);
        let be = LineEditState::byte_idx(&shown, sel_e);
        let pre = &shown[..bs];
        let mid = &shown[bs..be];
        let post = &shown[be..];
        let w_pre = text.measure_width(pre, 12.0, s, FontRole::UiRegular);
        let w_mid = text.measure_width(mid, 12.0, s, FontRole::UiRegular);
        let sel_r = Rect::new(draw_x + w_pre, ty - px(1.0), w_mid.max(1), lh + px(2.0));
        fill_rect_clipped(surf, sel_r, pal.accent, text_clip);
        if !pre.is_empty() {
            draw_text_clipped(surf, text, pre, draw_x, ty, 12.0, s, FontRole::UiRegular, fg, text_clip);
        }
        if !mid.is_empty() {
            draw_text_clipped(
                surf,
                text,
                mid,
                draw_x + w_pre,
                ty,
                12.0,
                s,
                FontRole::UiRegular,
                pal.tok.accent_ink,
                text_clip,
            );
        }
        if !post.is_empty() {
            draw_text_clipped(
                surf,
                text,
                post,
                draw_x + w_pre + w_mid,
                ty,
                12.0,
                s,
                FontRole::UiRegular,
                fg,
                text_clip,
            );
        }
    } else {
        draw_text_clipped(
            surf,
            text,
            &shown,
            draw_x,
            ty,
            12.0,
            s,
            FontRole::UiRegular,
            fg,
            text_clip,
        );
    }

    if focused && enabled {
        let cw = text.measure_width(
            &shown[..LineEditState::byte_idx(&shown, cur)],
            12.0,
            s,
            FontRole::UiRegular,
        );
        let caret_w = px(1.5).max(1);
        let caret_x = (draw_x + cw).clamp(tx, (tx + max_w - caret_w).max(tx));
        fill_rect_clipped(surf, Rect::new(caret_x, ty, caret_w, lh), pal.text, text_clip);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    right_x: i32,
    center_y: i32,
    label: &str,
    bg: Rgb,
    fg: Rgb,
    border: Option<Rgb>,
    bold: bool,
    s: f32,
    clip: Option<Rect>,
) -> i32 {
    if label.is_empty() {
        return 0;
    }
    let px = |v: f32| (v * s).round() as i32;
    let bw_px = (1.0 * s).round().max(1.0);
    let role = if bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let tw = text.measure_width(label, 10.5, s, role);
    let (_, _, lh) = text.line_metrics(10.5, s, role);
    let bw = tw + px(18.0);
    let bh = lh + px(6.0);
    let r = Rect::new(right_x - bw, center_y - bh / 2, bw, bh);
    let rad = ModernTokens::radius_px(999, r.w, r.h, s) as f32;
    fill_round_rect(surf, r, rad, bg, border.map(|c| (c, bw_px)), clip);
    let (tx, ty) = optical_center_xy(text, r, label, 10.5, s, role);
    draw_text_clipped(surf, text, label, tx, ty, 10.5, s, role, fg, clip);
    bw
}

// ---------------------------------------------------------------------------
// Page 1: Display & Power
// ---------------------------------------------------------------------------

/// Labels of a Display & Power dropdown and the index shown as picked.
fn sys_combo_items(st: &WizardState, which: SysCombo) -> (Vec<String>, Option<usize>) {
    match which {
        SysCombo::Rate => {
            let Some(d) = st.sys_state.as_ref().and_then(|s| s.display.as_ref()) else {
                return (Vec::new(), None);
            };
            let cur = st.sys_rate.unwrap_or(d.rate);
            let sel = d.rates.iter().position(|r| (r - cur).abs() < 0.005);
            (d.rates.iter().map(|r| system_setup::rate_label(*r)).collect(), sel)
        }
        SysCombo::Sink => {
            let Some(s) = st.sys_state.as_ref() else {
                return (Vec::new(), None);
            };
            let cur = st.sys_sink_now();
            let sel = s.sinks.iter().position(|k| Some(&k.name) == cur.as_ref());
            (s.sinks.iter().map(|k| k.description.clone()).collect(), sel)
        }
    }
}

/// Take the picked item of an open Display & Power dropdown.
fn pick_sys_combo_item(st: &mut WizardState, which: SysCombo, idx: usize) {
    match which {
        SysCombo::Rate => {
            if let Some(r) = st
                .sys_state
                .as_ref()
                .and_then(|s| s.display.as_ref())
                .and_then(|d| d.rates.get(idx).copied())
            {
                st.sys_rate = Some(r);
            }
        }
        SysCombo::Sink => {
            if let Some(name) = st
                .sys_state
                .as_ref()
                .and_then(|s| s.sinks.get(idx))
                .map(|k| k.name.clone())
            {
                st.sys_sink = Some(name);
                st.sys_note = None;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_dropdown(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    open: bool,
    hovered: bool,
    enabled: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let bw = (1.0 * s).round().max(1.0);
    let rad = ModernTokens::radius_px(pal.tok.r_input, r.w, r.h, s) as f32;
    let (bcol, bwf) = if !enabled {
        (pal.panel_line, bw)
    } else if open {
        (pal.ring, (1.5 * s).max(1.5))
    } else if hovered {
        (pal.tok.border_strong, bw)
    } else {
        (pal.panel_line, bw)
    };
    fill_round_rect(surf, r, rad, if enabled { pal.field } else { pal.panel }, Some((bcol, bwf)), clip);
    let elided = text.elide_right(label, (r.w - px(36.0)).max(10), 12.0, s, FontRole::UiRegular);
    let ty = optical_center_y(text, r, &elided, 12.0, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        &elided,
        r.x + px(12.0),
        ty,
        12.0,
        s,
        FontRole::UiRegular,
        if enabled { pal.text } else { pal.text_disabled },
        clip,
    );
    // Chevron
    let cx = (r.right() - px(16.0)) as f32;
    let cy = (r.y + r.h / 2) as f32;
    let a = 4.0 * s;
    let (y0, y1) = if open { (cy + a * 0.5, cy - a * 0.5) } else { (cy - a * 0.5, cy + a * 0.5) };
    let col = if enabled { pal.text_dim } else { pal.text_disabled };
    draw_line(surf, (cx - a, y0), (cx, y1), (1.5 * s).max(1.0), col, clip);
    draw_line(surf, (cx, y1), (cx + a, y0), (1.5 * s).max(1.0), col, clip);
}

/// The open Display & Power dropdown list, drawn over the page.
fn render_sys_combo(st: &mut WizardState, surf: &mut ShmSurface, text: &mut TextEngine, pal: &Palette, which: SysCombo, card: Rect) {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let (items, sel) = sys_combo_items(st, which);
    if items.is_empty() {
        return;
    }
    let row_h = px(28.0);
    let menu_h = (items.len() as i32) * row_h + px(6.0);
    let anchor = st.sys_combo_rect;
    let mut my = anchor.bottom() + px(2.0);
    if my + menu_h > card.bottom() - px(8.0) {
        my = (anchor.y - menu_h - px(2.0)).max(card.y + px(8.0));
    }
    let mr = Rect::new(anchor.x, my, anchor.w.max(px(180.0)), menu_h);
    fill_round_rect(surf, mr, 6.0 * s, pal.field, Some((pal.accent, s.max(1.0))), None);
    let (_, _, lh) = text.line_metrics(12.0, s, FontRole::UiRegular);
    for (idx, lbl) in items.iter().enumerate() {
        let rr = Rect::new(mr.x + px(3.0), mr.y + px(3.0) + (idx as i32) * row_h, mr.w - px(6.0), row_h);
        let is_sel = Some(idx) == sel;
        if is_sel {
            fill_round_rect(surf, rr, 4.0 * s, pal.accent, None, None);
        } else if st.hovered == Some(HitAction::SysComboItem(idx)) {
            fill_round_rect(surf, rr, 4.0 * s, pal.hover_list, None, None);
        }
        let elided = text.elide_right(lbl, rr.w - px(16.0), 12.0, s, FontRole::UiRegular);
        draw_text_clipped(
            surf,
            text,
            &elided,
            rr.x + px(8.0),
            rr.y + (rr.h - lh) / 2,
            12.0,
            s,
            FontRole::UiRegular,
            if is_sel { pal.accent_fg } else { pal.text },
            None,
        );
        st.hits.push(HitRegion {
            rect: rr,
            action: HitAction::SysComboItem(idx),
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }
}

/// Push a hit region clipped to the page.
fn push_hit(st: &mut WizardState, r: Rect, clip: Rect, action: HitAction, enabled: bool) {
    if let Some(hr) = r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action,
            cursor: if enabled { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn render_page_system(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    start_y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let mut y = start_y;
    let (_, _, lh13) = text.line_metrics(13.5, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let (_, _, lh11) = text.line_metrics(11.0, s, FontRole::UiRegular);
    let (_, _, lh105) = text.line_metrics(10.5, s, FontRole::UiRegular);
    let cl = Some(clip);
    let loc_owned = st.active_locale.clone();
    let loc = loc_owned.as_str();

    let Some(mut sys) = st.sys_state.clone() else {
        draw_text_clipped(
            surf,
            text,
            i18n::tr_locale(loc, "Reading your display, power and sound settings..."),
            x,
            y,
            12.0,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            cl,
        );
        return y + lh12 + px(10.0);
    };

    let pad = px(18.0);
    let card_gap = px(14.0);
    let row_h = px(32.0);
    let seg_gap = px(6.0);
    let label_w = ["Refresh rate", "Display scale"]
        .iter()
        .map(|l| text.measure_width(i18n::tr_locale(loc, l), 12.0, s, FontRole::UiRegular))
        .max()
        .unwrap_or(0)
        .max(px(108.0))
        + px(18.0);

    // ---- Card 1: Display ---------------------------------------------------------------
    {
        let card_h = px(14.0) + lh13 + px(5.0) + lh12 + px(14.0) + row_h + px(10.0) + row_h + px(16.0);
        let cr = Rect::new(x, y, w, card_h);
        draw_calm_card(surf, cr, pxf(12.0), pal.panel, Some((pal.panel_line, 1.0)), cl);
        draw_text_clipped(
            surf,
            text,
            lang::tr(loc, MsgKey::Display),
            cr.x + pad,
            cr.y + px(14.0),
            13.5,
            s,
            FontRole::UiBold,
            pal.heading,
            cl,
        );
        // Subtle calm Max-Hz hint pill on top right (never shouting neon)
        let hint = sys.display.as_ref().and_then(system_setup::max_rate_hint);
        if let Some((max, ref label)) = hint {
            let picked_max = st.sys_rate.is_some_and(|r| (r - max).abs() < 0.005);
            let lbl = if picked_max {
                format!("{} \u{2713}", system_setup::rate_label(max))
            } else {
                label.clone()
            };
            let tw = text.measure_width(&lbl, 10.5, s, FontRole::UiRegular) + px(18.0);
            let bh = lh105 + px(6.0);
            let cy = cr.y + px(14.0) + lh13 / 2;
            let hovered = st.hovered == Some(HitAction::SysPickMaxRate);
            let (bg, fg, bcol) = if picked_max {
                (pal.tok.accent_soft, pal.heading, pal.ring)
            } else if hovered {
                (pal.tok.hover, pal.heading, pal.tok.border_strong)
            } else {
                (pal.pill_bg, pal.text_dim, pal.panel_line)
            };
            draw_badge(surf, text, cr.right() - pad, cy, &lbl, bg, fg, Some(bcol), false, s, cl);
            push_hit(st, Rect::new(cr.right() - pad - tw, cy - bh / 2, tw, bh), clip, HitAction::SysPickMaxRate, true);
        }

        let mut ly = cr.y + px(14.0) + lh13 + px(5.0);
        if let (Some(d), Some(rate)) = (&mut sys.display, st.sys_rate) {
            d.rate = rate;
        }
        let line = match (&sys.display, &sys.display_error) {
            (Some(d), _) => format!("{} \u{b7} {}% scale", system_setup::display_line(d), sys.scale_percent),
            (None, Some(e)) => format!("Refresh rate cannot be changed here: {e}"),
            (None, None) => "No monitor information.".to_string(),
        };
        draw_text_clipped(surf, text, &line, cr.x + pad, ly, 12.0, s, FontRole::UiRegular, pal.text_dim, cl);
        ly += lh12 + px(14.0);

        // Refresh rate dropdown
        let rr_row = Rect::new(cr.x + pad, ly, label_w, row_h);
        let rr_ty = optical_center_y(text, rr_row, i18n::tr_locale(loc, "Refresh rate"), 12.0, s, FontRole::UiRegular);
        draw_text_clipped(surf, text, i18n::tr_locale(loc, "Refresh rate"), cr.x + pad, rr_ty, 12.0, s, FontRole::UiRegular, pal.text, cl);
        let dd = Rect::new(cr.x + pad + label_w, ly, px(200.0).min((cr.w - pad * 2 - label_w).max(px(100.0))), row_h);
        let cur_rate = sys.display.as_ref().map(|d| d.rate);
        let rate_lbl = cur_rate.map(system_setup::rate_label).unwrap_or_else(|| "\u{2014}".into());
        let en = sys.display.as_ref().is_some_and(|d| d.rates.len() > 1);
        let open = st.sys_combo == Some(SysCombo::Rate);
        draw_dropdown(surf, text, dd, &rate_lbl, open, st.hovered == Some(HitAction::SysCombo(SysCombo::Rate)), en, pal, s, cl);
        if open {
            st.sys_combo_rect = dd;
        }
        push_hit(st, dd, clip, HitAction::SysCombo(SysCombo::Rate), en);
        ly += row_h + px(10.0);

        // Display scale segmented control (100% | 125% | 150% | 175% | 200%)
        let sc_row = Rect::new(cr.x + pad, ly, label_w, row_h);
        let sc_ty = optical_center_y(text, sc_row, i18n::tr_locale(loc, "Display scale"), 12.0, s, FontRole::UiRegular);
        draw_text_clipped(surf, text, i18n::tr_locale(loc, "Display scale"), cr.x + pad, sc_ty, 12.0, s, FontRole::UiRegular, pal.text, cl);
        let cur_scale = st.sys_scale_now();
        let mut sx = cr.x + pad + label_w;
        let n_sc = system_setup::SCALES.len() as i32;
        let pw = px(68.0).min((cr.right() - pad - sx - seg_gap * (n_sc - 1)) / n_sc.max(1)).max(px(42.0));
        for &pct in system_setup::SCALES {
            let lbl = format!("{pct}%");
            let r = Rect::new(sx, ly, pw, row_h);
            let act = HitAction::SysScale(pct);
            draw_seg_button(surf, text, r, &lbl, pct == cur_scale, true, st.hovered.as_ref() == Some(&act), pal, s, cl);
            push_hit(st, r, clip, act, true);
            sx += pw + seg_gap;
        }
        let later = "next sign-in";
        let later_fits = sx + px(8.0) + text.measure_width(later, 11.0, s, FontRole::UiRegular) <= cr.right() - pad;
        if later_fits && st.sys_scale.is_some_and(|p| p != sys.scale_percent) {
            let l_r = Rect::new(sx + px(8.0), ly, cr.right() - pad - sx - px(8.0), row_h);
            let l_ty = optical_center_y(text, l_r, later, 11.0, s, FontRole::UiRegular);
            draw_text_clipped(surf, text, later, sx + px(8.0), l_ty, 11.0, s, FontRole::UiRegular, pal.text_dim, cl);
        }
        y = cr.bottom() + card_gap;
    }

    // ---- Card 2: Power (2-option segmented bar; Custom lives in Settings) ---------------
    {
        let preset = st.sys_preset_id().to_string();
        let values = system_setup::power_values(&st.sys_power_choice()).ok();
        let card_h = px(14.0) + lh13 + px(12.0) + row_h + px(10.0) + lh11 + px(16.0);
        let cr = Rect::new(x, y, w, card_h);
        draw_calm_card(surf, cr, pxf(12.0), pal.panel, Some((pal.panel_line, 1.0)), cl);
        draw_text_clipped(surf, text, i18n::tr_locale(loc, "Power"), cr.x + pad, cr.y + px(14.0), 13.5, s, FontRole::UiBold, pal.heading, cl);
        let det = if sys.laptop { "Laptop" } else { "Desktop" };
        let dw = text.measure_width(det, 11.0, s, FontRole::UiRegular);
        draw_text_clipped(surf, text, det, cr.right() - pad - dw, cr.y + px(14.0) + (lh13 - lh11) / 2, 11.0, s, FontRole::UiRegular, pal.text_dim, cl);

        let mut ly = cr.y + px(14.0) + lh13 + px(12.0);
        let presets: Vec<(&str, &str)> = system_setup::POWER_PRESETS.iter().take(2).copied().collect();
        let avail_bar_w = (cr.w - pad * 2).max(px(160.0));
        let seg_w = ((avail_bar_w - seg_gap) / 2).min(px(230.0));
        let mut sx = cr.x + pad;
        for (id, label) in presets {
            let r = Rect::new(sx, ly, seg_w, row_h);
            let act = HitAction::SysPreset(id.to_string());
            draw_seg_button(surf, text, r, label, preset == id, true, st.hovered.as_ref() == Some(&act), pal, s, cl);
            push_hit(st, r, clip, act, true);
            sx += seg_w + seg_gap;
        }
        ly += row_h + px(10.0);
        let summary = values.as_ref().map(system_setup::power_summary).unwrap_or_default();
        let sum_el = text.elide_right(&summary, (cr.w - pad * 2).max(px(120.0)), 11.0, s, FontRole::UiRegular);
        draw_text_clipped(surf, text, &sum_el, cr.x + pad, ly, 11.0, s, FontRole::UiRegular, pal.text_dim, cl);
        y = cr.bottom() + card_gap;
    }

    // ---- Card 3: Audio -----------------------------------------------------------------
    {
        let note_h = if st.sys_note.is_some() { px(8.0) + lh11 } else { 0 };
        let card_h = px(14.0) + lh13 + px(12.0) + row_h + note_h + px(16.0);
        let cr = Rect::new(x, y, w, card_h);
        draw_calm_card(surf, cr, pxf(12.0), pal.panel, Some((pal.panel_line, 1.0)), cl);
        draw_text_clipped(surf, text, i18n::tr_locale(loc, "Sound output"), cr.x + pad, cr.y + px(14.0), 13.5, s, FontRole::UiBold, pal.heading, cl);
        let ly = cr.y + px(14.0) + lh13 + px(12.0);
        if sys.sinks.is_empty() {
            let empty_msg = i18n::tr_locale(loc, "No speakers or headphones were found (you can pick them later in Sound settings).");
            let empty_el = text.elide_right(empty_msg, (cr.w - pad * 2).max(px(120.0)), 12.0, s, FontRole::UiRegular);
            let empty_ty = optical_center_y(text, Rect::new(cr.x + pad, ly, cr.w - pad * 2, row_h), &empty_el, 12.0, s, FontRole::UiRegular);
            draw_text_clipped(surf, text, &empty_el, cr.x + pad, empty_ty, 12.0, s, FontRole::UiRegular, pal.text_dim, cl);
        } else {
            let test_w = px(94.0);
            let dd_w = (cr.w - pad * 2 - test_w - px(10.0)).min(px(500.0));
            let dd = Rect::new(cr.x + pad, ly, dd_w, row_h);
            let cur = st.sys_sink_now();
            let label = sys
                .sinks
                .iter()
                .find(|k| Some(&k.name) == cur.as_ref())
                .map(|k| k.description.clone())
                .unwrap_or_else(|| "Choose speakers or headphones".into());
            let open = st.sys_combo == Some(SysCombo::Sink);
            draw_dropdown(surf, text, dd, &label, open, st.hovered == Some(HitAction::SysCombo(SysCombo::Sink)), true, pal, s, cl);
            if open {
                st.sys_combo_rect = dd;
            }
            push_hit(st, dd, clip, HitAction::SysCombo(SysCombo::Sink), true);
            let tb = Rect::new(dd.right() + px(10.0), ly, test_w, row_h);
            let ten = cur.is_some();
            draw_button(surf, text, tb, i18n::tr_locale(loc, "Test"), false, ten, st.hovered == Some(HitAction::SysTestSound), pal, s, cl);
            push_hit(st, tb, clip, HitAction::SysTestSound, ten);
        }
        if let Some((ref msg, ref kind)) = st.sys_note {
            let col = if kind == "warn" { pal.warn } else { pal.text_dim };
            draw_text_clipped(surf, text, msg, cr.x + pad, ly + row_h + px(8.0), 11.0, s, FontRole::UiRegular, col, cl);
        }
        y = cr.bottom() + px(8.0);
    }
    y
}

// ---------------------------------------------------------------------------
// Page 0: Internet / Wi-Fi
// ---------------------------------------------------------------------------
#[allow(clippy::too_many_arguments)]
fn render_page_network(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    start_y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let mut y = start_y;
    let loc_owned = st.active_locale.clone();
    let loc = loc_owned.as_str();

    let (status_str, status_col) = match &st.net_state {
        None => ("Checking your internet connection...".to_string(), pal.text_dim),
        Some(ns) => match ns.online {
            Some(true) => ("Connected to the Internet.".to_string(), pal.good),
            Some(false) => {
                if !ns.wifi_available {
                    (
                        "You are offline. Check your network cable or open Network Settings."
                            .to_string(),
                        pal.warn,
                    )
                } else if !ns.wifi_enabled {
                    (
                        "You are offline. Wi-Fi is turned off \u{2014} open Network Settings to turn it on."
                            .to_string(),
                        pal.warn,
                    )
                } else if ns.networks.is_empty() {
                    (
                        "No Wi-Fi networks were found yet. Try Refresh or open Network Settings."
                            .to_string(),
                        pal.text_dim,
                    )
                } else {
                    (
                        "You are offline. Pick a Wi-Fi network below or open Network Settings."
                            .to_string(),
                        pal.warn,
                    )
                }
            }
            None => (
                ns.error
                    .clone()
                    .unwrap_or_else(|| "NetworkManager is not running.".to_string()),
                pal.text_dim,
            ),
        },
    };
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let (_, _, lh14) = text.line_metrics(14.0, s, FontRole::UiBold);
    draw_text_clipped(
        surf,
        text,
        &status_str,
        x,
        y,
        12.0,
        s,
        FontRole::UiRegular,
        status_col,
        Some(clip),
    );
    y += lh12 + px(10.0);

    draw_text_clipped(
        surf,
        text,
        i18n::tr_locale(loc, "Wi-Fi networks:"),
        x,
        y,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    y += lh14 + px(6.0);

    let list_r = Rect::new(x, y, w, px(140.0));
    st.net_list_rect = list_r;
    fill_round_rect(
        surf,
        list_r,
        ModernTokens::radius_px(pal.tok.r_input, list_r.w, list_r.h, s) as f32,
        pal.field,
        Some((pal.panel_line, pxf(1.0).max(1.0))),
        Some(clip),
    );
    let nets = st
        .net_state
        .as_ref()
        .map(|n| n.networks.clone())
        .unwrap_or_default();
    let row_h = px(32.0);
    let total_net_h = (nets.len() as i32) * row_h + px(8.0);
    st.net_list_max_scroll = (total_net_h - list_r.h).max(0);
    st.net_list_scroll = st.net_list_scroll.clamp(0, st.net_list_max_scroll);
    let net_sb_w = if st.net_list_max_scroll > 0 { px(8.0) } else { 0 };
    if let Some(lclip) = list_r.intersect(clip) {
        let row_w = list_r.w - px(8.0) - net_sb_w;
        for (idx, net) in nets.iter().enumerate() {
            let rr = Rect::new(
                list_r.x + px(4.0),
                list_r.y + px(4.0) + (idx as i32) * row_h - st.net_list_scroll,
                row_w,
                row_h,
            );
            if rr.bottom() < lclip.y || rr.y > lclip.bottom() {
                continue;
            }
            let sel = st.net_selected_idx == Some(idx);
            let hov = st.hovered == Some(HitAction::NetRow(idx));
            if sel {
                fill_round_rect(surf, rr, pxf(4.0), pal.accent, None, Some(lclip));
            } else if hov {
                fill_round_rect(surf, rr, pxf(4.0), pal.hover_list, None, Some(lclip));
            }
            let tag = if net.in_use {
                "Connected".to_string()
            } else {
                format!("{}, {}%", net.security, net.signal)
            };
            let txt = format!("{}  ({tag})", net.ssid);
            draw_text_clipped(
                surf,
                text,
                &txt,
                rr.x + px(10.0),
                rr.y + (rr.h - lh12) / 2,
                12.0,
                s,
                FontRole::UiRegular,
                if sel { pal.accent_fg } else { pal.text },
                Some(lclip),
            );
            if let Some(hr) = rr.intersect(lclip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: HitAction::NetRow(idx),
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
        }
        if st.net_list_max_scroll > 0 {
            let track_y = list_r.y + px(4.0);
            let track_h = (list_r.h - px(8.0)).max(px(24.0));
            let track_w = px(4.0).max(2);
            let sb = VScrollbar::compute(
                list_r.right() - px(6.0),
                track_y,
                track_w,
                track_h,
                list_r.h,
                total_net_h,
                st.net_list_scroll,
                px(20.0),
                px(14.0).max(track_w),
            );
            st.net_list_scrollbar = sb;
            if let Some(sb) = sb {
                let thumb_r = Rect::new(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h);
                let col = if matches!(st.dragging_sb, Some(ScrollDrag::NetList(_))) {
                    pal.accent
                } else {
                    pal.field_border
                };
                fill_round_rect(surf, thumb_r, pxf(2.0), col, None, Some(lclip));
            }
        } else {
            st.net_list_scrollbar = None;
        }
    }
    y = list_r.bottom() + px(10.0);

    // Password row (with Show / Hide toggle)
    let sel_net = st.net_selected_idx.and_then(|i| nets.get(i));
    let can_pass = sel_net
        .map(|n| !n.in_use && network::is_secured_security(&n.security) && !st.net_busy)
        .unwrap_or(false);
    let can_connect = sel_net.map(|n| !n.in_use && !st.net_busy).unwrap_or(false);

    let pass_h = px(32.0);
    let pass_lbl = i18n::tr_locale(loc, "Password:");
    let lbl_w = text.measure_width(pass_lbl, 12.0, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        pass_lbl,
        x,
        y + (pass_h - lh12) / 2,
        12.0,
        s,
        FontRole::UiRegular,
        if can_pass { pal.text } else { pal.text_disabled },
        Some(clip),
    );
    let vis_lbl = if st.net_pass_visible {
        i18n::tr_locale(loc, "Hide")
    } else {
        i18n::tr_locale(loc, "Show")
    };
    let vis_w = (text.measure_width(vis_lbl, 11.5, s, FontRole::UiRegular) + px(24.0)).max(px(64.0));
    let pass_x = x + lbl_w + px(10.0);
    let pass_w = (w - lbl_w - px(10.0) - vis_w - px(8.0)).max(px(120.0));
    let pass_r = Rect::new(pass_x, y, pass_w, pass_h);
    st.net_pass_rect = pass_r;
    draw_line_edit(
        surf,
        text,
        pass_r,
        &st.net_pass,
        Some(&st.net_pass_edit),
        "Enter Wi-Fi password",
        !st.net_pass_visible,
        st.focus == FocusField::NetPass,
        can_pass,
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = pass_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::NetPassInput,
            cursor: if can_pass { CursorKind::Text } else { CursorKind::Arrow },
            enabled: can_pass,
        });
    }
    let vis_r = Rect::new(pass_r.right() + px(8.0), y, vis_w, pass_h);
    draw_button(
        surf,
        text,
        vis_r,
        vis_lbl,
        false,
        can_pass,
        can_pass && st.hovered == Some(HitAction::NetTogglePassVis),
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = vis_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::NetTogglePassVis,
            cursor: if can_pass { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: can_pass,
        });
    }
    y = pass_r.bottom() + px(10.0);

    // Buttons row
    let bh = px(32.0);
    let conn_r = Rect::new(x, y, px(106.0), bh);
    draw_button(
        surf,
        text,
        conn_r,
        i18n::tr_locale(loc, "Connect"),
        true,
        can_connect,
        st.hovered == Some(HitAction::NetConnect),
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = conn_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::NetConnect,
            cursor: if can_connect { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: can_connect,
        });
    }

    let ref_r = Rect::new(conn_r.right() + px(8.0), y, px(96.0), bh);
    draw_button(
        surf,
        text,
        ref_r,
        i18n::tr_locale(loc, "Refresh"),
        false,
        !st.net_busy,
        st.hovered == Some(HitAction::NetRefresh),
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = ref_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::NetRefresh,
            cursor: CursorKind::Pointer,
            enabled: !st.net_busy,
        });
    }

    let open_en = st.net_state.as_ref().map(|n| n.network_app).unwrap_or(true);
    let open_w = px(188.0);
    let open_r = Rect::new(x + w - open_w, y, open_w, bh);
    draw_button(
        surf,
        text,
        open_r,
        i18n::tr_locale(loc, "Open Network Settings..."),
        false,
        open_en,
        st.hovered == Some(HitAction::NetOpenSettings),
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = open_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::NetOpenSettings,
            cursor: if open_en { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: open_en,
        });
    }
    y = open_r.bottom() + px(10.0);

    if let Some((ref txt, ref kind)) = st.net_note {
        let col = match kind.as_str() {
            "good" => pal.good,
            "warn" => pal.warn,
            _ => pal.text_dim,
        };
        draw_text_clipped(surf, text, txt, x, y, 12.0, s, FontRole::UiRegular, col, Some(clip));
        y += lh12 + px(6.0);
    }

    y
}

// ---------------------------------------------------------------------------
// Page 2: Look & Style
// ---------------------------------------------------------------------------
#[allow(clippy::too_many_arguments)]
fn render_page_look(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    start_y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let cl = Some(clip);
    let mut y = start_y;

    let (_, _, lh13) = text.line_metrics(13.5, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let loc_owned = st.active_locale.clone();
    let loc = loc_owned.as_str();

    let sig_themes = studio::signature_themes();
    let side_by_side = w >= px(520.0);
    let th_cols = if w >= px(600.0) { 5 } else if w >= px(420.0) { 3 } else { 2 };
    let sc_cols = if w >= px(600.0) { 5 } else if w >= px(420.0) { 3 } else { 2 };
    let th_rows = (sig_themes.len() as i32 + th_cols - 1) / th_cols;
    let sc_rows = (studio::SHOWCASE_WALLPAPERS.len() as i32 + sc_cols - 1) / sc_cols;
    let tog_h = px(28.0);

    // Responsive vertical sizing: fill the Look & Style viewport cleanly (116-124 / 102-112 / 116-128 lpx)
    // with zero dead void on 1080p/4K and zero accidental overflow across 100%-200% scales.
    let (tile_h, th_card_h, sc_h, sec_gap, lbl_gap) = if side_by_side && th_rows == 1 && sc_rows == 1 {
        let avail_lpx = (clip.h as f32) / s;
        let fixed_lpx = ((lh13 * 2 + tog_h + lh12) as f32 / s) + 16.0;
        if avail_lpx >= 575.0 {
            (px(124.0), px(112.0), px(128.0), px(28.0), px(10.0))
        } else if avail_lpx >= 544.0 {
            (px(122.0), px(110.0), px(126.0), px(25.0), px(9.0))
        } else {
            let t = ((avail_lpx - 420.0) / (544.0 - 420.0)).clamp(0.0, 1.0);
            let sg_lpx = 14.0 + 11.0 * t;
            let lg_lpx = 6.0 + 3.0 * t;
            let budget = (avail_lpx - fixed_lpx - 2.0 * sg_lpx - 3.0 * lg_lpx).max(264.0);
            let k = (budget / 358.0).min(1.0);
            (
                px((122.0 * k).max(88.0)),
                px((110.0 * k).max(82.0)),
                px((126.0 * k).max(94.0)),
                px(sg_lpx),
                px(lg_lpx),
            )
        }
    } else {
        (px(108.0), px(98.0), px(110.0), px(20.0), px(8.0))
    };

    // ---- Row 1: Appearance (Dark / Light) + Style Preset (Classic / Modern) -------------
    let col_gap = px(18.0);
    let tile_gap = px(10.0);
    let group_w = if side_by_side { (w - col_gap) / 2 } else { w };
    let tile_w = (group_w - tile_gap) / 2;

    let app_lbl = lang::tr(loc, MsgKey::Appearance);
    let style_lbl = if loc == "uk" { "Стиль робочого столу" } else { "Style Preset" };
    draw_text_clipped(surf, text, app_lbl, x, y, 13.5, s, FontRole::UiBold, pal.heading, cl);
    let style_x = if side_by_side { x + group_w + col_gap } else { x };
    let style_y = if side_by_side {
        y
    } else {
        y + lh13 + lbl_gap + tile_h + px(16.0)
    };
    draw_text_clipped(surf, text, style_lbl, style_x, style_y, 13.5, s, FontRole::UiBold, pal.heading, cl);

    let app_row_y = y + lh13 + lbl_gap;
    for (i, (m, lbl, is_light)) in [
        ("dark", lang::tr(loc, MsgKey::Dark), false),
        ("light", lang::tr(loc, MsgKey::Light), true),
    ]
    .iter()
    .enumerate()
    {
        let r = Rect::new(x + (i as i32) * (tile_w + tile_gap), app_row_y, tile_w, tile_h);
        let act = HitAction::LookMode((*m).to_string());
        let checked = st.light == *is_light;
        draw_mode_tile(surf, text, r, *is_light, lbl, checked, st.hovered.as_ref() == Some(&act), pal, s, cl);
        push_hit(st, r, clip, act, true);
    }

    let style_row_y = style_y + lh13 + lbl_gap;
    let cur_style = st.current_style_preset_id();
    for (i, (id, lbl, is_modern)) in [
        ("classic", if loc == "uk" { "Класичний" } else { "Classic" }, false),
        ("modern", if loc == "uk" { "Сучасний" } else { "Modern" }, true),
    ]
    .iter()
    .enumerate()
    {
        let r = Rect::new(style_x + (i as i32) * (tile_w + tile_gap), style_row_y, tile_w, tile_h);
        let act = HitAction::LookStylePreset((*id).to_string());
        let checked = cur_style == *id;
        draw_style_preset_tile(surf, text, r, *is_modern, lbl, checked, st.hovered.as_ref() == Some(&act), pal, s, cl);
        push_hit(st, r, clip, act, true);
    }
    y = style_row_y + tile_h + sec_gap;

    // ---- Row 2: Signature Themes (5 curated cards + quiet Settings link) ---------------
    let th_title = if loc == "uk" { "Фірмові теми" } else { "Signature Themes" };
    draw_text_clipped(surf, text, th_title, x, y, 13.5, s, FontRole::UiBold, pal.heading, cl);
    let more_lbl = if loc == "uk" {
        "Більше тем і акцентів у Налаштуваннях \u{2192}"
    } else {
        "More themes & accent colours in Settings \u{2192}"
    };
    let mw = text.measure_width(more_lbl, 11.5, s, FontRole::UiRegular);
    let mx = x + w - mw;
    if mx > x + text.measure_width(th_title, 13.5, s, FontRole::UiBold) + px(16.0) {
        let my = y + (lh13 - lh12) / 2;
        draw_text_clipped(surf, text, more_lbl, mx, my, 11.5, s, FontRole::UiRegular, pal.link, cl);
        if st.hovered == Some(HitAction::LookOpenSettings) {
            fill_rect_clipped(surf, Rect::new(mx, my + lh12 - px(1.0), mw, px(1.0).max(1)), pal.link, cl);
        }
        push_hit(
            st,
            Rect::new(mx - px(4.0), y - px(2.0), mw + px(8.0), lh13 + px(6.0)),
            clip,
            HitAction::LookOpenSettings,
            true,
        );
    }
    y += lh13 + lbl_gap;

    let th_gap = px(10.0);
    let th_card_w = (w - th_gap * (th_cols - 1)) / th_cols;
    for (idx, preset) in sig_themes.iter().enumerate() {
        let row = (idx as i32) / th_cols;
        let col = (idx as i32) % th_cols;
        let r = Rect::new(
            x + col * (th_card_w + th_gap),
            y + row * (th_card_h + th_gap),
            th_card_w,
            th_card_h,
        );
        let act = HitAction::PickThemePreset(preset.id.to_string());
        let active = st.active_preset_id.as_deref() == Some(preset.id);
        draw_theme_preset_card(surf, text, r, preset, active, st.hovered.as_ref() == Some(&act), pal, s, cl);
        push_hit(st, r, clip, act, true);
    }
    y += th_rows * (th_card_h + th_gap) - th_gap + sec_gap;

    // ---- Row 3: Wallpaper (5 curated 4K Showcase cards + clean Off / Live toggle) ------
    let wp_heading = if loc == "en" { "Wallpaper" } else { lang::tr(loc, MsgKey::Background) };
    let tog_seg_w = px(56.0);
    let tog_gap = px(6.0);
    let live_on = st.current_live_wallpaper_id() != "off";
    let heading_y = y + (tog_h - lh13) / 2;
    draw_text_clipped(surf, text, wp_heading, x, heading_y, 13.5, s, FontRole::UiBold, pal.heading, cl);

    let off_r = Rect::new(x + w - tog_seg_w * 2 - tog_gap, y, tog_seg_w, tog_h);
    let live_r = Rect::new(x + w - tog_seg_w, y, tog_seg_w, tog_h);
    let off_lbl = if loc == "uk" { "Вимк" } else { "Off" };
    let live_lbl = if loc == "uk" { "Живі" } else { "Live" };
    draw_seg_button(surf, text, off_r, off_lbl, !live_on, true, st.hovered == Some(HitAction::LookLiveToggle(false)), pal, s, cl);
    push_hit(st, off_r, clip, HitAction::LookLiveToggle(false), true);
    draw_seg_button(surf, text, live_r, live_lbl, live_on, true, st.hovered == Some(HitAction::LookLiveToggle(true)), pal, s, cl);
    push_hit(st, live_r, clip, HitAction::LookLiveToggle(true), true);
    y += tog_h + lbl_gap;

    let sc_gap = px(10.0);
    let sc_w = (w - sc_gap * (sc_cols - 1)) / sc_cols;
    let cur_sc = st.current_showcase_wallpaper_id();
    for (idx, spec) in studio::SHOWCASE_WALLPAPERS.iter().enumerate() {
        let row = (idx as i32) / sc_cols;
        let col = (idx as i32) % sc_cols;
        let r = Rect::new(
            x + col * (sc_w + sc_gap),
            y + row * (sc_h + sc_gap),
            sc_w,
            sc_h,
        );
        let (wp_path, is_live) = match spec.kind {
            ShowcaseWallpaperKind::StaticAsset(stem) => {
                let p = st
                    .wp_list
                    .iter()
                    .find(|w| w.id == stem)
                    .map(|w| w.path.clone())
                    .or_else(|| studio::resolve_wallpaper(stem));
                (p, false)
            }
            ShowcaseWallpaperKind::LiveScene { .. } => (None, true),
        };
        let act = HitAction::PickShowcaseWallpaper(spec.id.to_string());
        let checked = cur_sc == Some(spec.id);
        draw_showcase_card(
            surf,
            text,
            &mut st.wp_cache,
            r,
            spec.id,
            wp_path.as_deref(),
            spec.short_title,
            spec.badge_rgb,
            is_live,
            checked,
            st.hovered.as_ref() == Some(&act),
            pal,
            s,
            cl,
        );
        push_hit(st, r, clip, act, true);
    }
    y += sc_rows * (sc_h + sc_gap) - sc_gap + px(10.0);

    // ---- Constant 1-line status slot ---------------------------------------------------
    if let Some((ref ntxt, ref nkind)) = st.look_note {
        let col = match nkind.as_str() {
            "good" => pal.good,
            "warn" => pal.warn,
            _ => pal.text_dim,
        };
        let el = text.elide_right(ntxt, w, 11.5, s, FontRole::UiRegular);
        draw_text_clipped(surf, text, &el, x, y, 11.5, s, FontRole::UiRegular, col, cl);
    } else if let Some(ref ls) = st.look_state {
        if !ls.available || ls.error.is_some() {
            let msg = ls.error.as_deref().unwrap_or("NFUA Studio did not answer.");
            let el = text.elide_right(msg, w, 11.5, s, FontRole::UiRegular);
            draw_text_clipped(surf, text, &el, x, y, 11.5, s, FontRole::UiRegular, pal.text_dim, cl);
        }
    }
    y + lh12 + px(6.0)
}

// ---------------------------------------------------------------------------
// Page 3: You're Ready / Apps (Apple-minimal: 2 calm cards, zero scrollbar)
// ---------------------------------------------------------------------------
const FEATURED_BROWSERS: [(&str, &str, &str); 3] = [
    ("chrome", "Fast, familiar browser", "Швидкий звичний браузер"),
    ("firefox", "Private, open-source", "Приватний і відкритий"),
    ("brave", "Built-in ad blocker", "Вбудований блокувальник"),
];

fn featured_browser_rows(st: &WizardState) -> Vec<(starter::BrowserRow, &'static str, &'static str)> {
    let defaults = starter::default_browsers();
    let loaded = st.starter_state.as_ref().map(|s| s.browsers.as_slice()).unwrap_or(&[]);
    FEATURED_BROWSERS
        .iter()
        .filter_map(|&(id, sub_en, sub_uk)| {
            let row = loaded
                .iter()
                .find(|b| b.id == id)
                .or_else(|| defaults.iter().find(|b| b.id == id))
                .cloned()?;
            Some((row, sub_en, sub_uk))
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_page_extras(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    start_y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let bw_1 = px(1.0).max(1);
    let cl = Some(clip);
    let pad = px(18.0);
    let mut y = start_y;

    let (_, _, lh13) = text.line_metrics(13.5, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let (_, _, lh11) = text.line_metrics(11.0, s, FontRole::UiRegular);
    let loc_owned = st.active_locale.clone();
    let loc = loc_owned.as_str();

    // ---- Card A: Optional Web Browser ----------------------------------------------------
    {
        let browsers = featured_browser_rows(st);
        let ready_browser = browsers.iter().find(|(b, _, _)| b.installed).map(|(b, _, _)| b);
        let bcard_h = px(50.0);
        let toggle_h = px(24.0);
        let card_a_h = px(12.0) + lh13 + px(10.0) + bcard_h + px(10.0) + toggle_h + px(12.0);
        let card_a = Rect::new(x, y, w, card_a_h);
        draw_calm_card(surf, card_a, pxf(12.0), pal.panel, Some((pal.panel_line, 1.0)), cl);

        let a_title = step3_tr(loc, "Optional Web Browser", "Веббраузер (за бажанням)");
        draw_text_clipped(
            surf,
            text,
            a_title,
            card_a.x + pad,
            card_a.y + px(12.0),
            13.5,
            s,
            FontRole::UiBold,
            pal.heading,
            cl,
        );
        if let Some(inst_b) = ready_browser {
            let ready_word = step3_tr(loc, "Ready", "Готово");
            let badge_lbl = format!("{} \u{b7} {ready_word}", inst_b.title);
            draw_badge(
                surf,
                text,
                card_a.right() - pad,
                card_a.y + px(12.0) + lh13 / 2,
                &badge_lbl,
                pal.pill_bg,
                pal.good,
                Some(pal.panel_line),
                true,
                s,
                cl,
            );
        } else {
            let opt_lbl = step3_tr(loc, "Optional", "За бажанням");
            let ow = text.measure_width(opt_lbl, 11.0, s, FontRole::UiRegular);
            draw_text_clipped(
                surf,
                text,
                opt_lbl,
                card_a.right() - pad - ow,
                card_a.y + px(12.0) + (lh13 - lh11) / 2,
                11.0,
                s,
                FontRole::UiRegular,
                pal.text_dim,
                cl,
            );
        }

        let row_x = card_a.x + pad;
        let row_w = (card_a.w - 2 * pad).max(px(180.0));
        let row_y = card_a.y + px(12.0) + lh13 + px(10.0);
        let gap = px(10.0);
        let avail_w = (row_w - 2 * gap).max(3);
        let col_edges = [
            (0, avail_w / 3),
            (avail_w / 3 + gap, (avail_w * 2) / 3 + gap),
            ((avail_w * 2) / 3 + 2 * gap, row_w),
        ];

        for ((b, sub_en, sub_uk), (x0, x1)) in browsers.iter().zip(col_edges.iter()) {
            let br = Rect::new(row_x + *x0, row_y, (*x1 - *x0).max(px(40.0)), bcard_h);
            let checked = st.chosen_browser.as_deref() == Some(b.id.as_str());
            let act = HitAction::ExPickBrowser(b.id.clone());
            let hov = st.hovered.as_ref() == Some(&act);
            let bg = if checked {
                pal.tok.accent_soft
            } else if hov {
                pal.tok.hover
            } else {
                pal.field
            };
            let border = if checked {
                (pal.ring, (1.5 * s).max(1.5))
            } else if hov {
                (pal.tok.border_strong, 1.0)
            } else {
                (pal.panel_line, 1.0)
            };
            draw_calm_card(surf, br, pxf(10.0), bg, Some(border), cl);

            let (status_txt, status_col) = if b.installed {
                (format!("\u{2713} {}", step3_tr(loc, "Ready", "Готово")), pal.good)
            } else if checked {
                ("\u{2713}".to_string(), pal.accent)
            } else {
                (String::new(), pal.text_dim)
            };
            let status_w = if status_txt.is_empty() {
                0
            } else {
                let sw = text.measure_width(&status_txt, 10.5, s, FontRole::UiBold);
                draw_text_clipped(
                    surf,
                    text,
                    &status_txt,
                    br.right() - px(10.0) - sw,
                    br.y + px(10.0),
                    10.5,
                    s,
                    FontRole::UiBold,
                    status_col,
                    cl,
                );
                sw + px(6.0)
            };
            let title_max_w = (br.w - px(22.0) - status_w).max(px(40.0));
            let title_el = text.elide_right(&b.title, title_max_w, 12.5, s, FontRole::UiBold);
            draw_text_clipped(
                surf,
                text,
                &title_el,
                br.x + px(11.0),
                br.y + px(9.0),
                12.5,
                s,
                FontRole::UiBold,
                pal.heading,
                cl,
            );
            let sub_raw = if b.installed {
                step3_tr(loc, "Installed", "Встановлено")
            } else {
                step3_tr(loc, sub_en, sub_uk)
            };
            let sub_el = text.elide_right(sub_raw, (br.w - px(22.0)).max(px(40.0)), 11.0, s, FontRole::UiRegular);
            draw_text_clipped(
                surf,
                text,
                &sub_el,
                br.x + px(11.0),
                br.y + px(30.0),
                11.0,
                s,
                FontRole::UiRegular,
                pal.text_dim,
                cl,
            );
            push_hit(st, br, clip, act, true);
        }

        let dp_y = row_y + bcard_h + px(10.0);
        let dp_en = st.chosen_browser.is_some();
        let dp_lbl = step3_tr(
            loc,
            "Set as default browser and pin to taskbar",
            "Зробити типовим і закріпити на панелі",
        );
        let dp_w = (px(48.0) + text.measure_width(dp_lbl, 12.0, s, FontRole::UiRegular)).min(row_w);
        let dp_r = Rect::new(row_x, dp_y, dp_w, toggle_h);
        draw_toggle_row(
            surf,
            text,
            dp_r,
            dp_lbl,
            st.browser_default_pin,
            dp_en,
            st.hovered == Some(HitAction::ExBrowserDefaultPin),
            pal,
            s,
            cl,
        );
        push_hit(st, dp_r, clip, HitAction::ExBrowserDefaultPin, dp_en);

        y = card_a.bottom() + px(8.0);
    }

    // ---- Card B: Get Apps in NFUA Store --------------------------------------------------
    {
        let btn_lbl = step3_tr(loc, "Open NFUA Store", "Відкрити NFUA Store");
        let btn_w = (text.measure_width(btn_lbl, 12.0, s, FontRole::UiBold) + px(30.0))
            .max(px(148.0))
            .min((w - 2 * pad) / 2);
        let btn_h = px(32.0);
        let sub_raw = step3_tr(
            loc,
            "Steam, Discord, OBS, VLC, and more \u{2014} install anytime in one click",
            "Steam, Discord, OBS, VLC та інші \u{2014} встановлюйте в один клік будь-коли",
        );
        let text_avail_w = (w - 2 * pad - btn_w - px(18.0)).max(px(160.0));
        let sub_lines = wrap_lines(text, sub_raw, 12.0, s, FontRole::UiRegular, text_avail_w);
        let sub_h = (sub_lines.len().max(1) as i32) * lh12;
        let top_block_h = (lh13 + px(5.0) + sub_h).max(btn_h);
        let toggle_h = px(24.0);
        let note_h = if st.store_note.is_some() { lh11 + px(5.0) } else { 0 };
        let card_b_h = px(12.0) + top_block_h + px(10.0) + toggle_h + note_h + px(12.0);
        let card_b = Rect::new(x, y, w, card_b_h);
        draw_calm_card(surf, card_b, pxf(12.0), pal.panel, Some((pal.panel_line, 1.0)), cl);

        let b_title = step3_tr(loc, "Get Apps in NFUA Store", "Програми в NFUA Store");
        draw_text_clipped(
            surf,
            text,
            b_title,
            card_b.x + pad,
            card_b.y + px(12.0),
            13.5,
            s,
            FontRole::UiBold,
            pal.heading,
            cl,
        );
        let mut sy = card_b.y + px(12.0) + lh13 + px(5.0);
        for line in &sub_lines {
            draw_text_clipped(
                surf,
                text,
                line,
                card_b.x + pad,
                sy,
                12.0,
                s,
                FontRole::UiRegular,
                pal.text_dim,
                cl,
            );
            sy += lh12;
        }

        let btn_r = Rect::new(
            card_b.right() - pad - btn_w,
            card_b.y + px(12.0) + (top_block_h - btn_h) / 2,
            btn_w,
            btn_h,
        );
        draw_button(
            surf,
            text,
            btn_r,
            btn_lbl,
            true,
            true,
            st.hovered == Some(HitAction::ExOpenStore),
            pal,
            s,
            cl,
        );
        push_hit(st, btn_r, clip, HitAction::ExOpenStore, true);

        let tog_y = card_b.y + px(12.0) + top_block_h + px(10.0);
        let tog_lbl = step3_tr(
            loc,
            "Open NFUA Store after Finish",
            "Відкрити NFUA Store після завершення",
        );
        let tog_w = (px(48.0) + text.measure_width(tog_lbl, 12.0, s, FontRole::UiRegular))
            .min(card_b.w - 2 * pad);
        let tog_r = Rect::new(card_b.x + pad, tog_y, tog_w, toggle_h);
        draw_toggle_row(
            surf,
            text,
            tog_r,
            tog_lbl,
            st.open_store_on_finish,
            true,
            st.hovered == Some(HitAction::ExToggleStoreOnFinish),
            pal,
            s,
            cl,
        );
        push_hit(st, tog_r, clip, HitAction::ExToggleStoreOnFinish, true);

        if let Some((ref ntxt, ref nkind)) = st.store_note {
            let col = match nkind.as_str() {
                "good" => pal.good,
                "warn" => pal.warn,
                _ => pal.text_dim,
            };
            let nel = text.elide_right(ntxt, (card_b.w - 2 * pad).max(px(80.0)), 11.0, s, FontRole::UiRegular);
            draw_text_clipped(
                surf,
                text,
                &nel,
                card_b.x + pad,
                tog_r.bottom() + px(5.0),
                11.0,
                s,
                FontRole::UiRegular,
                col,
                cl,
            );
        }

        y = card_b.bottom() + px(6.0);
    }

    // ---- Calm single-line status (only when relevant) ------------------------------------
    if st.net_state.as_ref().and_then(|n| n.online) == Some(false) {
        let msg = step3_tr(
            loc,
            "Offline \u{2014} connect to Wi-Fi to install a browser or apps.",
            "Офлайн \u{2014} підключіться до Wi-Fi для встановлення браузера чи програм.",
        );
        let link_lbl = i18n::tr_locale(loc, "Connect to Wi-Fi");
        let link_w = text.measure_width(link_lbl, 11.5, s, FontRole::UiRegular);
        let msg_max_w = (w - link_w - px(20.0)).max(px(140.0));
        let msg_el = text.elide_right(msg, msg_max_w, 11.5, s, FontRole::UiRegular);
        let mw = draw_text_clipped(surf, text, &msg_el, x, y, 11.5, s, FontRole::UiRegular, pal.warn, cl);
        let lx = x + mw + px(10.0);
        if lx + link_w <= x + w {
            draw_text_clipped(surf, text, link_lbl, lx, y, 11.5, s, FontRole::UiRegular, pal.link, cl);
            if st.hovered == Some(HitAction::ExOpenWifi) {
                fill_rect_clipped(surf, Rect::new(lx, y + lh12, link_w, bw_1), pal.link, cl);
            }
            push_hit(st, Rect::new(lx - px(4.0), y - px(2.0), link_w + px(8.0), lh12 + px(4.0)), clip, HitAction::ExOpenWifi, true);
        }
        y += lh12 + px(4.0);
    } else if let Some(ref chk) = st.upd_check {
        match chk {
            UpdateCheck::Available { size, .. } => {
                let sz = os_update::format_size(*size);
                let lbl = if loc == "uk" {
                    format!("Доступне оновлення системи ({sz}) \u{2014} встановити після завершення")
                } else {
                    format!("System update available ({sz}) \u{2014} install on Finish")
                };
                let tr_w = (px(48.0) + text.measure_width(&lbl, 11.5, s, FontRole::UiRegular)).min(w);
                let tr = Rect::new(x, y, tr_w, px(24.0));
                draw_toggle_row(
                    surf,
                    text,
                    tr,
                    &lbl,
                    st.upd_enabled,
                    true,
                    st.hovered == Some(HitAction::UpdToggle),
                    pal,
                    s,
                    cl,
                );
                push_hit(st, tr, clip, HitAction::UpdToggle, true);
                y += px(24.0) + px(4.0);
            }
            UpdateCheck::UpToDate { .. } => {
                let cw = draw_text_clipped(surf, text, "\u{2713}", x, y, 11.5, s, FontRole::UiBold, pal.good, cl);
                let msg = step3_tr(loc, "NFUA OS is up to date", "NFUA OS оновлено");
                draw_text_clipped(surf, text, msg, x + cw + px(6.0), y, 11.5, s, FontRole::UiRegular, pal.text_dim, cl);
                y += lh12 + px(4.0);
            }
            UpdateCheck::Checking | UpdateCheck::Offline { .. } | UpdateCheck::NotInstalled => {}
        }
    }

    y
}

// ---------------------------------------------------------------------------
// Page 4: Working
// ---------------------------------------------------------------------------
#[allow(clippy::too_many_arguments)]
fn render_page_working(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    start_y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let y = start_y + px(12.0);
    let bar = Rect::new(x, y, w, px(6.0));
    fill_round_rect(surf, bar, pxf(3.0), pal.panel_line, None, Some(clip));
    let chunk_w = (w / 3).max(px(40.0));
    let span = (w + chunk_w).max(1);
    let off = ((st.work_tick as i32 * px(8.0)) % span) - chunk_w;
    let chunk = Rect::new(bar.x + off, bar.y, chunk_w, bar.h);
    if let Some(clipped) = chunk.intersect(bar) {
        fill_round_rect(surf, clipped, pxf(3.0), pal.accent, None, Some(clip));
    }
    draw_text_clipped(
        surf,
        text,
        &st.work_text,
        x,
        bar.bottom() + px(14.0),
        13.0,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        Some(clip),
    );
    bar.bottom() + px(48.0)
}

// ---------------------------------------------------------------------------
// Page 5: Done ("You're all set!")
// ---------------------------------------------------------------------------
#[allow(clippy::too_many_arguments)]
fn draw_done_summary_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    w: i32,
    s: f32,
    clip: Rect,
    title: &str,
    status: &str,
    col: Rgb,
    y_cur: &mut i32,
) {
    let px = |v: f32| (v * s).round() as i32;
    let bw_1 = px(1.0).max(1);
    let (_, _, lh14) = text.line_metrics(14.0, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let row_h = px(44.0);
    let r = Rect::new(x, *y_cur, w, row_h);
    draw_modern_card(surf, r, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, Some(clip));
    draw_text_clipped(
        surf,
        text,
        title,
        r.x + px(14.0),
        r.y + (r.h - lh14) / 2,
        13.5,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    let max_sw = (w / 2).max(px(160.0));
    let elided = text.elide_right(status, max_sw, 12.0, s, FontRole::UiRegular);
    let sw = text.measure_width(&elided, 12.0, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        &elided,
        r.right() - px(14.0) - sw,
        r.y + (r.h - lh12) / 2,
        12.0,
        s,
        FontRole::UiRegular,
        col,
        Some(clip),
    );
    *y_cur = r.bottom() + px(8.0);
}

#[allow(clippy::too_many_arguments)]
fn render_page_done(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    start_y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let bw_1 = px(1.0).max(1);
    let mut y = start_y;
    let (_, _, lh14) = text.line_metrics(14.0, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let (_, _, lh11) = text.line_metrics(11.0, s, FontRole::UiRegular);
    let loc_owned = st.active_locale.clone();
    let loc = loc_owned.as_str();

    let res = st.result.clone().unwrap_or_else(|| json!({ "ok": true, "parts": {} }));
    let empty = json!({});
    let parts = res.get("parts").unwrap_or(&empty);

    for (key, name) in [
        ("system", "Display & Power"),
        ("look", "Look & Style"),
        ("extras", "Apps"),
        ("os_update", "NFUA OS update"),
    ] {
        if key == "os_update" && parts.get(key).is_none() {
            continue;
        }
        let Some(p) = parts.get(key) else {
            draw_done_summary_row(surf, text, pal, x, w, s, clip, name, "Left as it was", pal.text_dim, &mut y);
            continue;
        };
        let ok = p.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        match key {
            "system" | "os_update" => {
                let first_err = p
                    .get("failed")
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.first())
                    .and_then(|f| f.get("error"))
                    .or_else(|| p.get("error"))
                    .and_then(|v| v.as_str());
                if ok {
                    let msg = if key == "system" {
                        let n = p.get("done").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
                        if n == 1 { "1 setting applied".to_string() } else { format!("{n} settings applied") }
                    } else {
                        "Updated to the latest build".to_string()
                    };
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, &msg, pal.good, &mut y);
                } else {
                    let err = first_err.unwrap_or("Did not apply");
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, err, pal.warn, &mut y);
                }
            }
            "look" => {
                if ok {
                    let msg = if p.get("file").is_some() {
                        "Applied via NFUA Studio (Roll back available)"
                    } else {
                        "Look & Style applied"
                    };
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, msg, pal.good, &mut y);
                } else {
                    let err = p.get("error").and_then(|v| v.as_str()).unwrap_or("Did not apply");
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, err, pal.warn, &mut y);
                }
            }
            _ => {
                if !ok {
                    let err = p
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("NFUA Store did not open");
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, err, pal.warn, &mut y);
                } else if p.get("ids").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false) {
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, "NFUA Store opened with your picks", pal.good, &mut y);
                } else if p.get("launched_entries").and_then(|v| v.as_array()).map(|a| a.len() >= 2).unwrap_or(false) {
                    let cnt = p.get("launched_entries").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
                    draw_done_summary_row(
                        surf,
                        text,
                        pal,
                        x,
                        w,
                        s,
                        clip,
                        name,
                        &format!("NFUA Store opened with all {cnt} selected apps"),
                        pal.good,
                        &mut y,
                    );
                } else if let Some(le) = p.get("launched_entry").and_then(|v| v.as_str()) {
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, &format!("NFUA Store opened on {le}"), pal.good, &mut y);
                } else if p.get("open_store").and_then(|v| v.as_bool()) == Some(true) {
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, "NFUA Store opened", pal.good, &mut y);
                } else {
                    draw_done_summary_row(surf, text, pal, x, w, s, clip, name, "Selected apps are ready", pal.good, &mut y);
                }
                // Selected apps card: single clear batch CTA when 2+ starter apps are queued
                if let Some(apps_arr) = p.get("apps").and_then(|v| v.as_array()) {
                    if !apps_arr.is_empty() {
                        let is_batch = apps_arr.len() >= 2;
                        let row_h = if is_batch { px(26.0) } else { px(34.0) };
                        let batch_cta_h = if is_batch { px(42.0) } else { 0 };
                        let card_h = px(46.0) + (apps_arr.len() as i32) * row_h + batch_cta_h
                            + if st.done_apps_note.is_some() { lh12 + px(6.0) } else { 0 };
                        let cr = Rect::new(x, y, w, card_h);
                        draw_modern_card(surf, cr, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, Some(clip));
                        draw_text_clipped(
                            surf,
                            text,
                            i18n::tr_locale(loc, "Selected apps for NFUA Store"),
                            cr.x + px(14.0),
                            cr.y + px(10.0),
                            13.5,
                            s,
                            FontRole::UiBold,
                            pal.heading,
                            Some(clip),
                        );
                        let mut ry = cr.y + px(36.0);
                        let mut all_ids = Vec::new();
                        for app in apps_arr {
                            let aid = app.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            let title = app.get("title").and_then(|v| v.as_str()).unwrap_or(aid);
                            let source = app.get("source").and_then(|v| v.as_str()).unwrap_or("");
                            if !aid.is_empty() {
                                all_ids.push(aid.to_string());
                            }
                            let display_line = if is_batch && !source.is_empty() {
                                format!("\u{2022} {title}  ({source})")
                            } else if is_batch {
                                format!("\u{2022} {title}")
                            } else {
                                title.to_string()
                            };
                            draw_text_clipped(
                                surf,
                                text,
                                &display_line,
                                cr.x + px(14.0),
                                ry + (row_h - lh12) / 2,
                                12.0,
                                s,
                                FontRole::UiRegular,
                                pal.text,
                                Some(clip),
                            );
                            if !is_batch {
                                let act = HitAction::DoneOpenEntry(aid.to_string(), title.to_string());
                                let br = Rect::new(cr.right() - px(164.0), ry + px(3.0), px(150.0), px(28.0));
                                draw_button(
                                    surf,
                                    text,
                                    br,
                                    i18n::tr_locale(loc, "Open in NFUA Store..."),
                                    true,
                                    true,
                                    st.hovered.as_ref() == Some(&act),
                                    pal,
                                    s,
                                    Some(clip),
                                );
                                if let Some(hr) = br.intersect(clip) {
                                    st.hits.push(HitRegion {
                                        rect: hr,
                                        action: act,
                                        cursor: CursorKind::Pointer,
                                        enabled: true,
                                    });
                                }
                            }
                            ry += row_h;
                        }
                        if is_batch && !all_ids.is_empty() {
                            let cta_lbl = format!("Open all {} apps in NFUA Store...", all_ids.len());
                            let cta_w = (text.measure_width(&cta_lbl, 12.0, s, FontRole::UiBold) + px(32.0))
                                .min(cr.w - px(28.0))
                                .max(px(210.0));
                            let act = HitAction::DoneOpenAllEntries(all_ids);
                            let br = Rect::new(cr.x + px(14.0), ry + px(6.0), cta_w, px(30.0));
                            draw_button(
                                surf,
                                text,
                                br,
                                &cta_lbl,
                                true,
                                true,
                                st.hovered.as_ref() == Some(&act),
                                pal,
                                s,
                                Some(clip),
                            );
                            if let Some(hr) = br.intersect(clip) {
                                st.hits.push(HitRegion {
                                    rect: hr,
                                    action: act,
                                    cursor: CursorKind::Pointer,
                                    enabled: true,
                                });
                            }
                            ry += batch_cta_h;
                        }
                        if let Some((ref ntxt, ref nkind)) = st.done_apps_note {
                            let col = if nkind == "warn" { pal.warn } else { pal.text_dim };
                            draw_text_clipped(
                                surf,
                                text,
                                ntxt,
                                cr.x + px(14.0),
                                ry + px(2.0),
                                11.5,
                                s,
                                FontRole::UiRegular,
                                col,
                                Some(clip),
                            );
                        }
                        y = cr.bottom() + px(8.0);
                    }
                }
            }
        }
    }

    // Initial restore point card
    let show_restore = st
        .restore_state
        .as_ref()
        .map(|r| r.offer)
        .unwrap_or(false)
        || st.restore_created_id.is_some();
    if show_restore {
        let enabled_prot = st.restore_state.as_ref().map(|r| r.enabled).unwrap_or(false);
        let sub = if enabled_prot {
            "No restore points exist yet. Create your first restore point now (asks for your administrator password)."
        } else {
            "No restore points exist yet. Turns on system protection and creates your first restore point (asks for your administrator password)."
        };
        let bh = px(74.0) + if st.restore_note.is_some() { lh12 + px(6.0) } else { 0 };
        let r = Rect::new(x, y, w, bh);
        draw_modern_card(surf, r, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, Some(clip));
        draw_text_clipped(
            surf,
            text,
            i18n::tr_locale(loc, "Initial restore point"),
            r.x + px(14.0),
            r.y + px(10.0),
            13.5,
            s,
            FontRole::UiBold,
            pal.heading,
            Some(clip),
        );
        let sub_lines = wrap_lines(text, sub, 11.0, s, FontRole::UiRegular, r.w - px(200.0));
        let mut sy = r.y + px(30.0);
        for l in sub_lines.iter().take(2) {
            draw_text_clipped(surf, text, l, r.x + px(14.0), sy, 11.0, s, FontRole::UiRegular, pal.text_dim, Some(clip));
            sy += lh12;
        }
        if let Some((ref nt, ref nk)) = st.restore_note {
            let col = match nk.as_str() {
                "good" => pal.good,
                "warn" => pal.warn,
                _ => pal.text_dim,
            };
            draw_text_clipped(surf, text, nt, r.x + px(14.0), sy + px(2.0), 11.5, s, FontRole::UiRegular, col, Some(clip));
        }
        let btn_lbl = if st.restore_created_id.is_some() {
            "Created"
        } else if st.restore_busy {
            "Creating..."
        } else {
            "Create restore point"
        };
        let btn_en = !st.restore_busy && st.restore_created_id.is_none();
        let br = Rect::new(r.right() - px(168.0), r.y + (r.h - px(30.0)) / 2, px(154.0), px(30.0));
        draw_button(
            surf,
            text,
            br,
            btn_lbl,
            false,
            btn_en,
            st.hovered == Some(HitAction::DoneCreateRestore),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = br.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: HitAction::DoneCreateRestore,
                cursor: if btn_en { CursorKind::Pointer } else { CursorKind::Arrow },
                enabled: btn_en,
            });
        }
        y = r.bottom() + px(10.0);
    }

    // Explore NFUA OS — Built-in Quick Launchers
    y += px(4.0);
    let ew = draw_text_clipped(
        surf,
        text,
        i18n::tr_locale(loc, "Explore NFUA OS"),
        x,
        y,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    draw_text_clipped(
        surf,
        text,
        step3_tr(loc, "(built-in tools ready now)", "(вбудовані інструменти готові)"),
        x + ew + px(8.0),
        y + (lh14 - lh11) / 2,
        11.0,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        Some(clip),
    );
    y += lh14 + px(8.0);

    let gap = px(8.0);
    let col_w = (w - gap) / 2;
    let card_h = px(68.0);
    let open_w = px(66.0);
    let open_h = px(26.0);
    for chunk in FLAGSHIP_TOOLS.chunks(2) {
        for (ci, tool) in chunk.iter().enumerate() {
            let r = Rect::new(x + (ci as i32) * (col_w + gap), y, col_w, card_h);
            let act = HitAction::DoneOpenTool(tool.id.to_string());
            let hov = st.hovered.as_ref() == Some(&act);
            let bg = if hov { pal.tok.hover } else { pal.panel };
            let bcol = if hov { pal.tok.border_strong } else { pal.panel_line };
            draw_modern_card(surf, r, Some(bg), Some((bcol, bw_1)), pal, s, Some(clip));

            // Title + pill badge
            let title_w = draw_text_clipped(
                surf,
                text,
                tool.title,
                r.x + px(12.0),
                r.y + px(10.0),
                12.5,
                s,
                FontRole::UiBold,
                pal.heading,
                Some(clip),
            );
            let badge_right = (r.x + px(12.0) + title_w + px(8.0)
                + text.measure_width(tool.badge, 10.5, s, FontRole::UiBold)
                + px(16.0))
                .min(r.right() - open_w - px(18.0));
            if badge_right > r.x + px(12.0) + title_w + px(28.0) {
                draw_badge(
                    surf,
                    text,
                    badge_right,
                    r.y + px(17.0),
                    tool.badge,
                    pal.tok.accent_soft,
                    pal.link,
                    Some(pal.panel_line),
                    true,
                    s,
                    Some(clip),
                );
            }

            let desc_el = text.elide_right(
                tool.desc,
                (r.w - open_w - px(32.0)).max(px(80.0)),
                10.5,
                s,
                FontRole::UiRegular,
            );
            draw_text_clipped(
                surf,
                text,
                &desc_el,
                r.x + px(12.0),
                r.y + px(36.0),
                10.5,
                s,
                FontRole::UiRegular,
                pal.text_dim,
                Some(clip),
            );

            let br = Rect::new(
                r.right() - open_w - px(12.0),
                r.y + (r.h - open_h) / 2,
                open_w,
                open_h,
            );
            draw_button(
                surf,
                text,
                br,
                i18n::tr_locale(loc, "Open"),
                false,
                true,
                hov,
                pal,
                s,
                Some(clip),
            );
            if let Some(hr) = r.intersect(clip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: act,
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
        }
        y += card_h + gap;
    }

    if let Some((ref nt, ref nk)) = st.done_tool_note {
        let col = match nk.as_str() {
            "good" => pal.good,
            "warn" => pal.warn,
            _ => pal.text_dim,
        };
        draw_text_clipped(surf, text, nt, x, y + px(2.0), 11.5, s, FontRole::UiRegular, col, Some(clip));
        y += lh12 + px(6.0);
    }

    y
}

fn try_press_scrollbar(st: &mut WizardState, mx: i32, my: i32) -> bool {
    if let Some(ref mut lm) = st.lang_modal {
        if let Some(sb) = lm.scrollbar {
            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                if let Some(ns) = jumped {
                    lm.scroll_y = ns.clamp(0, lm.max_scroll);
                }
                st.dragging_sb = Some(ScrollDrag::LangModal(grab));
                return true;
            }
        }
        return false;
    }
    if st.modal.is_some() {
        if let Some(sb) = st.modal_scrollbar {
            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                if let Some(ns) = jumped {
                    if let Some(ref mut m) = st.modal {
                        m.scroll_y = ns.clamp(0, m.max_scroll);
                    }
                }
                st.dragging_sb = Some(ScrollDrag::Modal(grab));
                return true;
            }
        }
        return false;
    }
    if st.sys_combo.is_none() {
        if st.step == IDX_NET {
            if let Some(sb) = st.net_list_scrollbar {
                if let Some((grab, jumped)) = sb.on_press(mx, my) {
                    if let Some(ns) = jumped {
                        st.net_list_scroll = ns.clamp(0, st.net_list_max_scroll);
                    }
                    st.dragging_sb = Some(ScrollDrag::NetList(grab));
                    return true;
                }
            }
        }
        if let Some(sb) = st.body_scrollbar {
            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                if let Some(ns) = jumped {
                    let max_sc = st.body_max_scroll[st.step];
                    st.body_scroll[st.step] = ns.clamp(0, max_sc);
                }
                st.dragging_sb = Some(ScrollDrag::Body(grab));
                return true;
            }
        }
    }
    false
}

fn apply_scrollbar_drag(st: &mut WizardState, my: i32) -> bool {
    let Some(drag) = st.dragging_sb else {
        return false;
    };
    match drag {
        ScrollDrag::Body(grab) => {
            if let Some(sb) = st.body_scrollbar {
                let max_sc = st.body_max_scroll[st.step];
                let ns = sb.drag_scroll(my, grab).clamp(0, max_sc);
                if ns != st.body_scroll[st.step] {
                    st.body_scroll[st.step] = ns;
                    return true;
                }
            }
        }
        ScrollDrag::Modal(grab) => {
            if let (Some(sb), Some(ref mut m)) = (st.modal_scrollbar, st.modal.as_mut()) {
                let ns = sb.drag_scroll(my, grab).clamp(0, m.max_scroll);
                if ns != m.scroll_y {
                    m.scroll_y = ns;
                    return true;
                }
            }
        }
        ScrollDrag::LangModal(grab) => {
            if let Some(ref mut lm) = st.lang_modal {
                if let Some(sb) = lm.scrollbar {
                    let ns = sb.drag_scroll(my, grab).clamp(0, lm.max_scroll);
                    if ns != lm.scroll_y {
                        lm.scroll_y = ns;
                        return true;
                    }
                }
            }
        }
        ScrollDrag::NetList(grab) => {
            if let Some(sb) = st.net_list_scrollbar {
                let ns = sb.drag_scroll(my, grab).clamp(0, st.net_list_max_scroll);
                if ns != st.net_list_scroll {
                    st.net_list_scroll = ns;
                    return true;
                }
            }
        }
    }
    false
}

fn hit_test(st: &WizardState, mx: i32, my: i32) -> Option<(HitAction, CursorKind)> {
    // Search in reverse so overlays (combo / modal) win over underlying controls.
    // A disabled control answers nothing (no hover, no click) but still covers what lies under it.
    let h = st.hits.iter().rev().find(|h| h.rect.contains(mx, my))?;
    h.enabled.then(|| (h.action.clone(), h.cursor))
}

/// Re-check the hover after a repaint that moved controls under a still pointer (wheel scroll,
/// page change, a chip removed...). Returns the new cursor when the hovered control changed.
fn refresh_hover(st: &mut WizardState) -> Option<CursorKind> {
    if st.dragging_sb.is_some() {
        return None;
    }
    let hit = st.pointer.and_then(|(x, y)| hit_test(st, x, y));
    let new_hov = hit.as_ref().map(|(a, _)| a.clone());
    if new_hov == st.hovered {
        return None;
    }
    st.hovered = new_hov;
    Some(hit.map(|(_, c)| c).unwrap_or(CursorKind::Arrow))
}

/// Left button released at (mx, my): the control pressed earlier acts only when the button
/// comes up over that same control (moving off it before letting go cancels the click).
fn release_target(st: &mut WizardState, mx: i32, my: i32) -> Option<HitAction> {
    let pressed = st.pressed.take()?;
    let (act, _) = hit_test(st, mx, my)?;
    (act == pressed).then_some(act)
}

/// Where Tab (or Shift+Tab when `back`) moves the keyboard focus on the current page: through
/// the page's text fields and then out of them (so Enter goes back to Next).
fn next_focus(st: &WizardState, back: bool) -> FocusField {
    if st.lang_modal.is_some() {
        return FocusField::LangSearch;
    }
    let mut order: Vec<FocusField> = Vec::new();
    if st.step == IDX_NET {
        let secured = st
            .net_selected_idx
            .and_then(|i| st.net_state.as_ref().and_then(|n| n.networks.get(i)))
            .map(|n| !n.in_use && network::is_secured_security(&n.security))
            .unwrap_or(false);
        if secured && !st.net_busy {
            order.push(FocusField::NetPass);
        }
    }
    order.push(FocusField::None);
    let n = order.len();
    let cur = order.iter().position(|f| *f == st.focus).unwrap_or(n - 1);
    let idx = if back { (cur + n - 1) % n } else { (cur + 1) % n };
    order[idx].clone()
}

/// Apply a curated desktop style preset ("classic" or "modern") setting balanced defaults.
/// In read-only mode it only previews the choice.
fn apply_style_preset(st: &mut WizardState, style_id: &str) {
    let is_modern = style_id == "modern";
    let (ui_str, cr, align, sm, label) = if is_modern {
        ("modern", 12, "center", "modern", "Modern")
    } else {
        ("classic", 0, "left", "classic", "Classic")
    };
    st.chosen_ui_style = Some(ui_str.to_string());
    st.chosen_corner_radius = Some(cr);
    st.chosen_taskbar_alignment = Some(align.to_string());
    st.chosen_startmenu_layout = Some(sm.to_string());

    if st.gate_text.is_some() {
        st.look_note = Some((
            format!("Preview: Style \u{2192} {label} (nothing written in read-only mode)."),
            "dim".into(),
        ));
        return;
    }
    let ui_enum = if is_modern { UiStyle::Modern } else { UiStyle::Classic };
    let res = studio::write_ui_style(ui_enum)
        .and_then(|()| studio::write_corner_radius(cr))
        .and_then(|()| studio::write_taskbar_alignment(align))
        .and_then(|()| studio::write_startmenu_layout(sm));
    st.look_note = Some(match res {
        Ok(()) => {
            st.live_changes_written = true;
            if let Some(ref mut ls) = st.look_state {
                ls.ui_style = ui_str.to_string();
                ls.corner_radius = cr;
                ls.taskbar_alignment = align.to_string();
                ls.startmenu_layout = sm.to_string();
            }
            (format!("Style preset: {label} \u{2014} applied live."), "good".into())
        }
        Err(e) => (format!("Style preset: {}", e.0), "warn".into()),
    });
}

/// Apply a chosen locale code from the 111-language picker (with agent-session gate & fence).
fn apply_pick_locale(st: &mut WizardState, code: &str) {
    let Some(meta) = lang::preview_locale(code) else {
        return;
    };
    st.active_locale = meta.code.to_string();
    st.lang_modal = None;
    if st.focus == FocusField::LangSearch {
        st.focus = FocusField::None;
    }
    if st.gate_text.is_some() {
        st.locale_note = Some((
            format!(
                "Preview: Language \u{2192} {} ({}) (nothing written in read-only mode).",
                meta.native_name, meta.code
            ),
            "dim".into(),
        ));
        return;
    }
    st.locale_note = Some(match lang::persist_locale(meta.code) {
        Ok(m) => {
            st.live_changes_written = true;
            (
                format!("Language: {} ({}) \u{2014} saved.", m.native_name, m.code),
                "good".into(),
            )
        }
        Err(e) => (format!("Language: {}", e.0), "warn".into()),
    });
}

/// Apply a curated [`ThemePreset`] (by slug id) and immediately switch Welcome's surfaces & palette.
fn apply_pick_theme_preset(
    st: &mut WizardState,
    preset_id: &str,
    decode_side: Option<u32>,
    tx: Option<&BgTx>,
) {
    let Some(preset) = themes_gallery::find_theme(preset_id) else {
        return;
    };
    st.active_preset = Some(*preset);
    st.active_preset_id = Some(preset.id.to_string());
    st.light = !preset.dark_mode;
    st.chosen_mode = Some(if preset.dark_mode { "dark" } else { "light" }.to_string());
    st.chosen_accent = Some(preset.accent_hex.to_string());
    st.chosen_accent_surfaces = preset.accent_on_bars;
    st.chosen_ui_style = Some(preset.ui_style().as_str().to_string());
    st.chosen_corner_radius = Some(preset.corner_radius());

    match preset.wallpaper_hint {
        WallpaperPresetHint::StaticAsset(asset) => {
            let stem = asset
                .trim_end_matches(".jpg")
                .trim_end_matches(".jpeg")
                .trim_end_matches(".png");
            let path = st
                .wp_list
                .iter()
                .find(|w| w.id == stem)
                .map(|w| w.path.clone())
                .or_else(|| studio::resolve_wallpaper(stem))
                .unwrap_or_else(|| themes_gallery::resolve_static_wallpaper_path(asset));
            st.chosen_wallpaper = Some(path.clone());
            st.backdrop_path = Some(path.clone());
            st.backdrop_live_scene = None;
            st.backdrop_solid = None;
            st.chosen_live_wallpaper = Some("off".to_string());
            st.chosen_live_color = Some("default".to_string());
            if let (Some(side), Some(tx_ref)) = (decode_side, tx) {
                if st.wp_cache.get_cached(&path, side).is_none() {
                    let tx_bg = tx_ref.clone();
                    std::thread::spawn(move || {
                        if let Some(img) = DecodedImage::decode_file(&path, side) {
                            let _ = tx_bg.send(BgMsg::WallpaperDecoded(path, side, img));
                        }
                    });
                }
            }
        }
        WallpaperPresetHint::LiveScene { scene, color } => {
            st.chosen_live_wallpaper = Some(scene.to_string());
            st.chosen_live_color = Some(color.to_string());
            st.backdrop_live_scene = Some((scene.to_string(), color.to_string()));
            st.backdrop_solid = None;
        }
        WallpaperPresetHint::SolidColor(rgb) => {
            st.chosen_live_wallpaper = Some("off".to_string());
            st.chosen_live_color = Some("default".to_string());
            st.backdrop_live_scene = None;
            st.backdrop_solid = Some(rgb);
        }
    }

    let note = if st.gate_text.is_some() {
        (
            format!("Preview: Theme \u{2192} {} (nothing written in read-only mode).", preset.name),
            "dim".into(),
        )
    } else {
        match studio::apply_theme_preset(preset) {
            Ok(()) => {
                st.live_changes_written = true;
                if let Some(ref mut ls) = st.look_state {
                    ls.mode = if preset.dark_mode { "dark" } else { "light" }.to_string();
                    ls.accent = preset.accent_hex.to_string();
                    ls.accent_surfaces = preset.accent_on_bars;
                    ls.ui_style = preset.ui_style().as_str().to_string();
                    ls.corner_radius = preset.corner_radius();
                    if let Some(ref lw) = st.chosen_live_wallpaper {
                        ls.live_wallpaper = lw.clone();
                    }
                }
                (format!("Theme: {} \u{2014} applied live.", preset.name), "good".into())
            }
            Err(e) => (format!("Theme: {}", e.0), "warn".into()),
        }
    };
    st.look_note = Some(note.clone());
    st.showcase_note = Some(note);
}

/// Apply one of the 5 curated 4K static / live-wallpaper showcase quick-toggles.
fn apply_pick_showcase_wallpaper(
    st: &mut WizardState,
    spec_id: &str,
    decode_side: Option<u32>,
    tx: Option<&BgTx>,
) {
    let Some(spec) = studio::find_showcase_wallpaper(spec_id) else {
        return;
    };
    match spec.kind {
        ShowcaseWallpaperKind::StaticAsset(stem) => {
            let path = st
                .wp_list
                .iter()
                .find(|w| w.id == stem)
                .map(|w| w.path.clone())
                .or_else(|| studio::resolve_wallpaper(stem))
                .unwrap_or_else(|| themes_gallery::resolve_static_wallpaper_path(&format!("{stem}.jpg")));
            st.chosen_wallpaper = Some(path.clone());
            st.backdrop_path = Some(path.clone());
            st.backdrop_live_scene = None;
            st.backdrop_solid = None;
            st.chosen_live_wallpaper = Some("off".to_string());
            st.chosen_live_color = Some("default".to_string());
            if let (Some(side), Some(tx_ref)) = (decode_side, tx) {
                if st.wp_cache.get_cached(&path, side).is_none() {
                    let tx_bg = tx_ref.clone();
                    std::thread::spawn(move || {
                        if let Some(img) = DecodedImage::decode_file(&path, side) {
                            let _ = tx_bg.send(BgMsg::WallpaperDecoded(path, side, img));
                        }
                    });
                }
            }
        }
        ShowcaseWallpaperKind::LiveScene { scene, color } => {
            st.chosen_live_wallpaper = Some(scene.to_string());
            st.chosen_live_color = Some(color.to_string());
            st.backdrop_live_scene = Some((scene.to_string(), color.to_string()));
            st.backdrop_solid = None;
        }
    }

    let note = if st.gate_text.is_some() {
        (
            format!(
                "Preview: Wallpaper \u{2192} {} (nothing written in read-only mode).",
                spec.title
            ),
            "dim".into(),
        )
    } else {
        match studio::write_showcase_wallpaper(spec.id) {
            Ok((_, resolved)) => {
                st.live_changes_written = true;
                if let Some(p) = resolved {
                    st.chosen_wallpaper = Some(p.clone());
                    st.backdrop_path = Some(p);
                }
                if let Some(ref mut ls) = st.look_state {
                    if let Some(ref lw) = st.chosen_live_wallpaper {
                        ls.live_wallpaper = lw.clone();
                    }
                }
                (format!("Wallpaper: {} \u{2014} applied live.", spec.title), "good".into())
            }
            Err(e) => (format!("Wallpaper: {}", e.0), "warn".into()),
        }
    };
    st.showcase_note = Some(note.clone());
    st.look_note = Some(note);
}

struct UiHost<'a> {
    conn: &'a RustConnection,
    screen_num: usize,
    win: Window,
    text: &'a mut TextEngine,
    surf: &'a mut ShmSurface,
    gc: u32,
    depth: u8,
}

fn handle_action(
    st: &mut WizardState,
    action: HitAction,
    double_click: bool,
    tx: &BgTx,
    host: UiHost<'_>,
) {
    let UiHost {
        conn,
        screen_num,
        win,
        text,
        surf,
        gc,
        depth,
    } = host;
    // Close the dropdowns on any click outside their own items
    if !matches!(action, HitAction::SysCombo(_) | HitAction::SysComboItem(_)) {
        st.sys_combo = None;
    }

    match action {
        HitAction::BodyScrollbar | HitAction::ModalScrollbar | HitAction::LangModalScrollbar => {}
        HitAction::ModalClose => {
            st.modal = None;
            st.dragging_sb = None;
        }
        HitAction::OpenLangModal => {
            if !st.busy {
                st.modal = None;
                st.dragging_sb = None;
                st.lang_modal = Some(LangModalState {
                    search: String::new(),
                    search_edit: LineEditState::default(),
                    search_rect: Rect::default(),
                    scroll_y: 0,
                    max_scroll: 0,
                    scrollbar: None,
                });
                st.focus = FocusField::LangSearch;
            }
        }
        HitAction::LangModalSearch => {
            st.focus = FocusField::LangSearch;
        }
        HitAction::LangModalClearSearch => {
            if let Some(ref mut lm) = st.lang_modal {
                lm.search.clear();
                lm.search_edit.reset();
                lm.scroll_y = 0;
            }
            st.focus = FocusField::LangSearch;
        }
        HitAction::LangModalClose => {
            st.lang_modal = None;
            st.dragging_sb = None;
            if st.focus == FocusField::LangSearch {
                st.focus = FocusField::None;
            }
        }
        HitAction::PickLocale(code) => {
            apply_pick_locale(st, &code);
        }
        HitAction::PickThemePreset(id) => {
            let side = (surf.width().max(surf.height())).clamp(640, 1920);
            apply_pick_theme_preset(st, &id, Some(side), Some(tx));
        }
        HitAction::PickShowcaseWallpaper(id) => {
            let side = (surf.width().max(surf.height())).clamp(640, 1920);
            apply_pick_showcase_wallpaper(st, &id, Some(side), Some(tx));
        }
        HitAction::StepPill(j) => {
            if !st.busy && j < STEPS.len() {
                st.step = j;
                st.focus = FocusField::None;
            }
        }
        HitAction::SkipSetup => {
            if st.busy {
                return;
            }
            if st.gate_text.is_some() {
                st.should_quit = true;
                return;
            }
            let light = st.light;
            let scale = st.scale;
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
            };
            let confirmed = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win,
                text,
                scale,
                light,
                &ConfirmOpts {
                    title: DISPLAY_NAME,
                    heading: "Skip the setup?",
                    body: skip_setup_body(st.live_changes_written),
                    confirm_label: "Yes",
                    cancel_label: "No",
                    danger: false,
                },
                &mut repaint,
            );
            if confirmed {
                let _ = finish::skip_all();
                st.should_quit = true;
            }
        }
        HitAction::GpuOpenDevmgr => {
            if let Some(ref g) = st.gate_text {
                st.gpu_note = Some((g.clone(), "warn".into()));
                return;
            }
            let r = gpu::open_devmgr();
            let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let msg = if ok {
                "Device Manager is open.".to_string()
            } else {
                r.get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Device Manager did not start.")
                    .to_string()
            };
            st.gpu_note = Some((msg, if ok { "dim".into() } else { "warn".into() }));
            st.gpu_devmgr_last = Some(r);
        }
        HitAction::GpuShowGuide => {
            let txt = gpu::guide_text(st.gpu_state.as_ref());
            st.modal = Some(ModalViewer {
                title: "NVIDIA driver setup guide".to_string(),
                lines: txt.lines().map(str::to_string).collect(),
                scroll_y: 0,
                max_scroll: 0,
                is_plan: false,
            });
        }
        HitAction::NetRow(idx) => {
            select_net_row(st, idx);
            if double_click {
                trigger_net_connect(st, tx);
            }
        }
        HitAction::NetPassInput => {
            st.focus = FocusField::NetPass;
        }
        HitAction::NetTogglePassVis => {
            st.net_pass_visible = !st.net_pass_visible;
        }
        HitAction::NetConnect => {
            trigger_net_connect(st, tx);
        }
        HitAction::NetRefresh => {
            if st.net_busy {
                return;
            }
            st.net_busy = true;
            st.net_note = Some(("Scanning for Wi-Fi networks...".into(), "dim".into()));
            let tx = tx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(BgMsg::NetRefreshed(network::now(true)));
            });
        }
        HitAction::NetOpenSettings => {
            let r = network::open_settings();
            let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let msg = if ok {
                "Network Settings is open.".to_string()
            } else {
                r.get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Network Settings did not start.")
                    .to_string()
            };
            st.net_note = Some((msg, if ok { "dim".into() } else { "warn".into() }));
            st.net_open_last = Some(r);
        }
        HitAction::LookMode(m) => {
            st.light = m == "light";
            st.chosen_mode = Some(m);
            if st.active_preset.is_some_and(|p| p.dark_mode != !st.light) {
                st.active_preset = None;
                st.active_preset_id = None;
            }
        }
        HitAction::LookStylePreset(id) => apply_style_preset(st, &id),
        HitAction::LookLiveToggle(on) => {
            let side = (surf.width().max(surf.height())).clamp(640, 1920);
            if on {
                if st.current_live_wallpaper_id() == "off" {
                    apply_pick_showcase_wallpaper(st, "aurora-borealis", Some(side), Some(tx));
                }
            } else {
                apply_pick_showcase_wallpaper(st, "crimson-chevron", Some(side), Some(tx));
            }
        }
        HitAction::LookOpenSettings => {
            let r = extras::open_tool("nfua-settings", None, &["appearance"], "Settings");
            st.look_note = Some(if r.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                ("Opened Appearance settings.".to_string(), "dim".to_string())
            } else {
                let err = r.get("error").and_then(Value::as_str).unwrap_or("Settings did not start.");
                (err.to_string(), "warn".to_string())
            });
        }
        HitAction::ExOpenWifi => {
            st.net_user_opened = true;
            st.net_auto_skipped = false;
            st.step = IDX_NET;
        }
        HitAction::ExPickBrowser(bid) => {
            if st.chosen_browser.as_deref() == Some(bid.as_str()) {
                st.chosen_browser = None;
            } else {
                st.chosen_browser = Some(bid);
            }
        }
        HitAction::ExBrowserDefaultPin => {
            if st.chosen_browser.is_some() {
                st.browser_default_pin = !st.browser_default_pin;
            }
        }
        HitAction::ExOpenStore => {
            let r = extras::open_tool("nfua-install", None, &[], "NFUA Store");
            let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            st.store_note = Some(if ok {
                (
                    step3_tr(&st.active_locale, "NFUA Store is open.", "NFUA Store відкрито.").to_string(),
                    "good".into(),
                )
            } else {
                (
                    r.get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("NFUA Store did not start.")
                        .to_string(),
                    "warn".into(),
                )
            });
            st.store_last = Some(r);
        }
        HitAction::ExToggleStoreOnFinish => {
            st.open_store_on_finish = !st.open_store_on_finish;
        }
        HitAction::SysPickMaxRate => {
            if let Some((max, _)) = st
                .sys_state
                .as_ref()
                .and_then(|s| s.display.as_ref())
                .and_then(system_setup::max_rate_hint)
            {
                st.sys_rate = Some(max);
            }
        }
        HitAction::SysCombo(which) => {
            st.sys_combo = if st.sys_combo == Some(which) { None } else { Some(which) };
        }
        HitAction::SysComboItem(idx) => {
            if let Some(which) = st.sys_combo.take() {
                pick_sys_combo_item(st, which, idx);
            }
        }
        HitAction::SysScale(pct) => {
            st.sys_scale = Some(pct);
        }
        HitAction::SysPreset(id) => {
            st.sys_preset = Some(id);
        }
        HitAction::SysTestSound => {
            let Some(sink) = st.sys_sink_now() else {
                return;
            };
            st.sys_note = Some(if let Some(ref g) = st.gate_text {
                (format!("Preview: no sound is played. {g}"), "dim".into())
            } else {
                match system_setup::play_test(&sink) {
                    Ok(m) => (m, "dim".into()),
                    Err(e) => (e, "warn".into()),
                }
            });
        }
        HitAction::UpdToggle => {
            st.upd_enabled = !st.upd_enabled;
        }
        HitAction::DoneOpenEntry(eid, title) => {
            let r = match starter::launch_entry(&eid) {
                Ok(v) => v,
                Err(e) => json!({ "ok": false, "error": e.0 }),
            };
            let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            st.done_apps_note = Some(if ok {
                (format!("NFUA Store opened on {title}."), "dim".into())
            } else {
                (
                    r.get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("NFUA Store did not start.")
                        .to_string(),
                    "warn".into(),
                )
            });
            st.entry_last = Some(r);
        }
        HitAction::DoneOpenAllEntries(ids) => {
            let cnt = ids.len();
            let r = match starter::launch_entries(&ids) {
                Ok(v) => v,
                Err(e) => json!({ "ok": false, "error": e.0 }),
            };
            let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            st.done_apps_note = Some(if ok {
                (format!("NFUA Store opened with all {cnt} selected apps."), "dim".into())
            } else {
                (
                    r.get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("NFUA Store did not start.")
                        .to_string(),
                    "warn".into(),
                )
            });
            st.entry_last = Some(r);
        }
        HitAction::DoneOpenTool(tid) => {
            if let Some(tool) = FLAGSHIP_TOOLS.iter().find(|t| t.id == tid) {
                let r = extras::open_tool(tool.bin, tool.fallback_bin, tool.args, tool.title);
                note_tool_result(st, tool.title, r);
            }
        }
        HitAction::DoneCreateRestore => {
            if st.restore_busy || st.restore_created_id.is_some() {
                return;
            }
            if let Some(ref g) = st.gate_text {
                st.restore_note = Some((g.clone(), "warn".into()));
                return;
            }
            st.restore_busy = true;
            st.restore_note = Some(("Creating initial restore point...".into(), "dim".into()));
            let tx = tx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(BgMsg::RestoreCreated(restore::create("Initial setup")));
            });
        }
        HitAction::ShowPlan => {
            st.modal = Some(ModalViewer {
                title: "What Finish will do".to_string(),
                lines: vec!["Working it out...".to_string()],
                scroll_y: 0,
                max_scroll: 0,
                is_plan: true,
            });
            let c = st.choice();
            let gate = st.gate_text.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let lines = match finish::plan(&c) {
                    Ok(p) => {
                        let mut l = finish::text(&p);
                        if let Some(g) = gate {
                            l.insert(0, String::new());
                            l.insert(0, g);
                        }
                        l
                    }
                    Err(e) => vec![e],
                };
                let _ = tx.send(BgMsg::PlanReady(lines));
            });
        }
        HitAction::ShowAtStartupCheck => {
            if st.gate_text.is_some() || st.busy {
                return;
            }
            st.show_at_startup = !st.show_at_startup;
            if st.show_at_startup {
                let _ = marker::reset();
            } else {
                let _ = marker::write("shown", None);
            }
        }
        HitAction::Back => {
            let first = st.first_step_idx();
            if st.step > first && st.step < STEPS.len() {
                st.step -= 1;
                st.focus = FocusField::None;
            }
        }
        HitAction::SkipStep => {
            if st.step < STEPS.len() {
                st.skipped.insert(STEPS[st.step].0.to_string());
                advance_step(st, tx);
            }
        }
        HitAction::Next => {
            if st.step == IDX_DONE {
                st.should_quit = true;
                return;
            }
            if st.step < STEPS.len() {
                st.skipped.remove(STEPS[st.step].0);
                advance_step(st, tx);
            }
        }
    }
}

/// Show what an "Open" on the Done page did. The note sits under the tool grid, below the fold
/// on a normal window, so the page scrolls to it at the next paint.
fn note_tool_result(st: &mut WizardState, title: &str, r: Value) {
    let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    st.done_tool_note = Some(if ok {
        (format!("{title} is open."), "good".into())
    } else {
        (
            r.get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Could not open application.")
                .to_string(),
            "warn".into(),
        )
    });
    st.done_tool_last = Some(r);
    st.reveal_body_end = true;
}

/// Pick another Wi-Fi network: the password typed for the previous one is forgotten, so it is
/// never sent to a different network.
fn select_net_row(st: &mut WizardState, idx: usize) {
    if st.net_selected_idx != Some(idx) {
        st.net_pass.clear();
        st.net_pass_edit.reset();
        st.net_pass_visible = false;
        if st.focus == FocusField::NetPass {
            st.focus = FocusField::None;
        }
    }
    st.net_selected_idx = Some(idx);
}

fn trigger_net_connect(st: &mut WizardState, tx: &BgTx) {
    if st.net_busy {
        return;
    }
    let Some(idx) = st.net_selected_idx else {
        return;
    };
    let Some(net) = st.net_state.as_ref().and_then(|n| n.networks.get(idx)).cloned() else {
        return;
    };
    if net.in_use {
        return;
    }
    let secured = network::is_secured_security(&net.security);
    if secured && st.net_pass.is_empty() {
        st.net_note = Some((
            format!("Please enter the Wi-Fi password for {}.", net.ssid),
            "warn".into(),
        ));
        st.focus = FocusField::NetPass;
        return;
    }
    if let Some(ref g) = st.gate_text {
        st.net_note = Some((g.clone(), "warn".into()));
        return;
    }
    st.net_busy = true;
    st.net_note = Some((format!("Connecting to {}...", net.ssid), "dim".into()));
    let ssid = net.ssid;
    let pw = if secured { Some(st.net_pass.clone()) } else { None };
    let tx = tx.clone();
    std::thread::spawn(move || {
        let conn = match network::connect(&ssid, pw.as_deref()) {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "error": e }),
        };
        let refreshed = if conn.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            Some(network::now(false))
        } else {
            None
        };
        let _ = tx.send(BgMsg::NetConnected(conn, refreshed));
    });
}

fn advance_step(st: &mut WizardState, tx: &BgTx) {
    if st.step + 1 < STEPS.len() {
        st.step += 1;
        st.focus = FocusField::None;
    } else {
        if st.gate_text.is_some() {
            st.should_quit = true;
            return;
        }
        let c = st.choice();
        st.busy = true;
        st.step = IDX_WORKING;
        st.work_text = "Starting setup...".to_string();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let res = match finish::run(&c, |_part, note| {
                let _ = tx.send(BgMsg::WorkNote(note.to_string()));
            }) {
                Ok(v) => v,
                Err(e) => json!({ "ok": false, "error": e.0 }),
            };
            let _ = tx.send(BgMsg::Finished(res));
        });
    }
}

/// Printable character of an X11 keysym via `nfua_common_rs::xkb::keysym_to_char`
/// (ASCII, Latin-1, Unicode, printable NumPad, and Ukrainian Cyrillic).
fn keysym_to_char(ks: u32) -> Option<char> {
    xkb::keysym_to_char(ks)
}

/// Multi-group XKB key decoder backed by `nfua_common_rs::xkb::CoreKeymap` so text fields
/// type Ukrainian, Latin, AltGr, CapsLock, and NumLock keypad digits cleanly.
struct TypedKeys {
    core: xkb::CoreKeymap,
    level3_mask: u16,
}

impl TypedKeys {
    fn from_connection(conn: &RustConnection) -> Self {
        let core = xkb::CoreKeymap::from_connection(conn);
        let level3_mask = xkb::level3_mask(conn, &core);
        Self { core, level3_mask }
    }

    #[cfg(test)]
    fn from_parts(min_kc: u8, per: usize, syms: Vec<u32>) -> Self {
        Self {
            core: xkb::CoreKeymap::from_parts(min_kc, per, syms),
            level3_mask: xkb::DEFAULT_LEVEL3_MASK,
        }
    }

    fn decode(&self, keycode: u8, state: u16) -> Option<char> {
        keysym_to_char(self.core.lookup_with_level3(keycode, state, self.level3_mask))
    }
}

pub fn run_gui(opts: UiOptions) -> i32 {
    shm_surface::configure_glibc_allocator();

    // Single-instance lock (skipped for --shot offline/proof captures so parallel captures never block)
    let sock = ipc::socket_path(APP, false);
    let _lock = if opts.shot_path.is_none() {
        match InstanceLock::acquire_app(APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) | Err(_) => {
                if ipc::hand_over(&sock, "SHOW", Duration::from_secs(8), Duration::from_secs(2))
                    .is_some()
                {
                    return 0;
                }
                return 1;
            }
        }
    } else {
        None
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: cannot connect to X11 display: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let screen_w = screen.width_in_pixels as i32;
    let screen_h = screen.height_in_pixels as i32;

    let scale = opts
        .scale_override
        .unwrap_or_else(|| shm_surface::detect_scale_strict(Some(&conn), screen_num));

    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("{APP}: failed to initialize FreeType/Fontconfig text engine");
        return 1;
    };

    // Signal wakeup pipe (SIGTERM / SIGINT / SIGHUP)
    let mut sig_fds = [-1i32; 2];
    unsafe {
        if libc::pipe(sig_fds.as_mut_ptr()) == 0 {
            libc::fcntl(sig_fds[0], libc::F_SETFL, libc::O_NONBLOCK);
            libc::fcntl(sig_fds[1], libc::F_SETFL, libc::O_NONBLOCK);
            SIGNAL_PIPE_WR.store(sig_fds[1], Ordering::Relaxed);
            libc::signal(libc::SIGTERM, handle_term_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, handle_term_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGHUP, handle_term_signal as *const () as libc::sighandler_t);
        }
    }

    // Window geometry: a centered card on the active monitor, or a standalone window
    // (size persisted with window_geom) that always fits that monitor's usable area. The X
    // screen spans every monitor, so it is never used as the window size directly.
    let geom_store = WindowGeomStore::for_app(APP).ok();
    let screen_r = Rect::new(0, 0, screen_w.max(1), screen_h.max(1));
    let monitor = active_monitor(&conn, root, screen_r);
    let wa = nfua_common_rs::x11::workarea(&conn, root, to_x11_rect(screen_r));
    let workarea = Rect::new(wa.x, wa.y, wa.width, wa.height);
    let saved = if opts.standalone {
        geom_store.as_ref().and_then(|s| s.load("main", scale)).map(|g| (g.x, g.y, g.w, g.h))
    } else {
        None
    };
    let (wx, wy, ww, wh, min_w, min_h) = if opts.shot_path.is_some() && !opts.standalone {
        (monitor.x, monitor.y, monitor.w as u32, monitor.h as u32, 1, 1)
    } else {
        layout::initial_window_rect(monitor, workarea, scale, opts.standalone, saved)
    };

    let event_mask = EventMask::EXPOSURE
        | EventMask::PROPERTY_CHANGE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let zwin = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        event_mask,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{APP}: create window failed: {e}");
            return 1;
        }
    };
    let win = zwin.window;
    window_geom::set_window_title(&conn, win, DISPLAY_NAME);
    window_geom::set_wm_class(&conn, win, APP, APP);
    if !opts.standalone {
        set_frameless(&conn, win);
    }

    let wm_protocols = conn.intern_atom(false, b"WM_PROTOCOLS").ok().and_then(|c| c.reply().ok()).map(|r| r.atom).unwrap_or(0);
    let wm_delete = conn.intern_atom(false, b"WM_DELETE_WINDOW").ok().and_then(|c| c.reply().ok()).map(|r| r.atom).unwrap_or(0);
    if wm_protocols != 0 && wm_delete != 0 {
        let _ = conn.change_property32(PropMode::REPLACE, win, wm_protocols, AtomEnum::ATOM, &[wm_delete]);
    }

    let gc = conn.generate_id().unwrap_or(0);
    let _ = conn.create_gc(gc, win, &Default::default());

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    // XKB-aware connection: the server then reports the active layout group in bits 13-14 of
    // every key event's state (a core-only client never sees it, and Ukrainian typed as Latin).
    // An XKB client gets no core MappingNotify: ask for XKB's own keymap events instead, so a
    // layout added during the session (e.g. "Use the layouts now") reaches the text fields.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut phys_keys = PhysicalKeys::from_connection(&conn);
    let mut typed_keys = TypedKeys::from_connection(&conn);
    let mut clipboard = ClipboardManager::new(&conn).ok();

    let mut st = WizardState::new(&opts, scale);
    let (raw_tx, rx): (Sender<BgMsg>, Receiver<BgMsg>) = mpsc::channel();
    let (wake_rd, wake_wr) = match wake_pipe() {
        Some((r, w)) => (Some(r), Some(std::sync::Arc::new(w))),
        None => (None, None),
    };
    let tx = BgTx {
        tx: raw_tx,
        wake: wake_wr,
    };
    let backdrop_side = (ww.max(wh)).clamp(640, 1920);
    let backdrop = if st.offline_backdrop { st.backdrop_path.as_deref() } else { None };
    spawn_initial_loads(&tx, &st.wp_list, backdrop, backdrop_side);

    // Mark "shown" once window first appears (non-gated & no marker yet)
    if st.gate_text.is_none() && opts.shot_path.is_none() && !marker::exists() {
        let _ = marker::write("shown", None);
        st.show_at_startup = false;
    }

    let radius_atom = nfua_ui::shape::wm_radius_atom(&conn, root);
    let local_clip = !opts.standalone && !st.offline_backdrop && radius_atom.is_none()
        && theme::ui_style() == UiStyle::Modern;
    if local_clip {
        st.window_radius = ModernTokens::radius_px(st.palette().tok.r_window, ww as i32, wh as i32, scale);
        clip_wizard(&conn, win, ww, wh, st.window_radius);
    }

    // Paint initial frame into SHM BEFORE mapping (zero flash!)
    render_wizard(&mut st, &mut surf, &mut text);
    let _ = conn.map_window(win);
    let _ = surf.present(&conn, win, gc, depth);
    window_geom::raise_and_activate(&conn, root, win);
    let _ = conn.flush();

    let mut server = if opts.shot_path.is_none() {
        LineServer::bind(&sock).ok().flatten()
    } else {
        None
    };

    let mut dirty = false;
    let mut shot_saved = false;
    let shot_start = Instant::now();
    let x_fd = conn.stream().as_raw_fd();
    let empty_keys = KeyTable::new();

    loop {
        // Drain background worker messages
        while let Ok(msg) = rx.try_recv() {
            st.apply_bg_msg(msg);
            dirty = true;
        }
        if st.upd_request {
            start_update_check(&mut st, &tx);
        }

        // Poll IPC Unix socket commands
        if let Some(ref mut srv) = server {
            let mut should_raise = false;
            let mut should_close = false;
            srv.poll_once(|line, _pid| {
                let status_map = st
                    .status_json()
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                if let Some(reply) = cli::serve_hook(
                    line,
                    &empty_keys,
                    Map::new,
                    |_k, _v| Ok(()),
                    || status_map.clone(),
                ) {
                    return Some(reply);
                }
                if line.starts_with("SHOW") {
                    should_raise = true;
                    return Some("OK".to_string());
                }
                if line == "PING" {
                    return Some("PONG".to_string());
                }
                if line == "QUIT" {
                    should_close = true;
                    return Some("OK".to_string());
                }
                Some("ERR unknown command".to_string())
            });
            if should_raise {
                window_geom::raise_and_activate(&conn, root, win);
            }
            if should_close {
                st.busy = false;
                st.should_quit = true;
            }
        }

        // Progress bar animation tick when busy
        if st.busy {
            st.work_tick = st.work_tick.wrapping_add(1);
            dirty = true;
        }

        if dirty {
            render_wizard(&mut st, &mut surf, &mut text);
            if let Some(cur) = refresh_hover(&mut st) {
                cursors.set(&conn, win, cur);
                render_wizard(&mut st, &mut surf, &mut text);
            }
            let _ = surf.present(&conn, win, gc, depth);
            let _ = conn.flush();
            dirty = false;
        }

        // Capture --shot PNG once ready (and backdrop decoded if available, or after 4s timeout)
        if let Some(ref sp) = opts.shot_path {
            let bp_ready = st
                .backdrop_path
                .as_deref()
                .map(|p| st.wp_cache.get_cached(p, backdrop_side).is_some())
                .unwrap_or(true);
            let thumbs_ready = st.step != IDX_LOOK
                || st.wp_list.iter().all(|w| st.wp_cache.get_cached(&w.path, THUMB_SIDE).is_some());
            if !shot_saved
                && ((st.all_ready() && bp_ready && thumbs_ready)
                    || shot_start.elapsed() >= Duration::from_secs(8))
            {
                render_wizard(&mut st, &mut surf, &mut text);
                let _ = surf.present(&conn, win, gc, depth);
                let _ = conn.flush();
                if let Err(e) = surf.save_png(sp) {
                    eprintln!("{APP}: failed saving screenshot: {e}");
                }
                shot_saved = true;
                st.should_quit = true;
            }
        }

        if st.should_quit {
            break;
        }

        // x11rb may already hold events read off the socket while it waited for a reply
        // (the fd then stays quiet): take one first so an infinite poll never sleeps on it.
        let mut first_ev = match conn.poll_for_event() {
            Ok(ev) => ev,
            Err(e) => {
                // The X server went away: quit instead of spinning on a dead socket.
                eprintln!("{APP}: X11 connection lost: {e}");
                break;
            }
        };

        // Wait on X11 fd + signal pipe + wake pipe + IPC listener/client fds. Idle = no timeout.
        let mut pfds = Vec::with_capacity(7);
        pfds.push(libc::pollfd {
            fd: x_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        let sig_idx = if sig_fds[0] >= 0 {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: sig_fds[0],
                events: libc::POLLIN,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };
        if let Some(ref fd) = wake_rd {
            pfds.push(libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = server {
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
        let timeout = if first_ev.is_some() {
            0
        } else {
            loop_timeout_ms(
                st.busy,
                opts.shot_path.is_some() && !shot_saved,
                wake_rd.is_some(),
            )
        };
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout);
        }
        if first_ev.is_none() && (pfds[0].revents & (libc::POLLHUP | libc::POLLERR)) != 0 {
            eprintln!("{APP}: X11 connection closed");
            break;
        }
        if let Some(ref fd) = wake_rd {
            // Drain the wakeup bytes; the messages themselves are read from `rx` at the top.
            let mut buf = [0u8; 64];
            while unsafe {
                libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len())
            } > 0
            {}
        }
        if let Some(idx) = sig_idx {
            if (pfds[idx].revents & libc::POLLIN) != 0 {
                let mut buf = [0u8; 32];
                unsafe {
                    libc::read(sig_fds[0], buf.as_mut_ptr() as *mut libc::c_void, buf.len());
                }
                st.busy = false;
                st.should_quit = true;
                break;
            }
        }

        // Process X11 events (coalescing MotionNotify to eliminate uncomposited flicker)
        let mut last_motion: Option<(i32, i32)> = None;
        while let Some(ev) = first_ev
            .take()
            .or_else(|| conn.poll_for_event().ok().flatten())
        {
            match ev {
                Event::Expose(e) => {
                    if e.count == 0 {
                        let _ = surf.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                    }
                }
                Event::PropertyNotify(e) if Some(e.atom) == radius_atom && e.window == win => {
                    if let Some(v) = nfua_common_rs::monitor_scale::read_cardinals(&conn, win, e.atom, 1) {
                        st.window_radius = v[0].min(surf.width().min(surf.height()) / 2) as i32;
                        dirty = true;
                    }
                }
                Event::ConfigureNotify(e) => {
                    let nw = (e.width as u32).max(1);
                    let nh = (e.height as u32).max(1);
                    if nw != surf.width() || nh != surf.height() {
                        surf.ensure_size(&conn, nw, nh);
                        if local_clip {
                            clip_wizard(&conn, win, nw, nh, st.window_radius);
                        }
                        dirty = true;
                    }
                }
                Event::MotionNotify(e) => {
                    last_motion = Some((e.event_x as i32, e.event_y as i32));
                    st.pointer = last_motion;
                }
                Event::MappingNotify(_) => {
                    // Keyboard layouts changed (e.g. a layout added in the session): reload the tables.
                    phys_keys = PhysicalKeys::from_connection(&conn);
                    typed_keys = TypedKeys::from_connection(&conn);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    phys_keys = PhysicalKeys::from_connection(&conn);
                    typed_keys = TypedKeys::from_connection(&conn);
                }
                Event::LeaveNotify(_) => {
                    st.pointer = None;
                    if st.hovered.is_some() {
                        st.hovered = None;
                        cursors.set(&conn, win, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::ButtonRelease(e) if e.detail == 1 => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    st.pointer = Some((mx, my));
                    let had_pressed = st.pressed.is_some();
                    if let Some(field) = st.dragging_text.take() {
                        match field {
                            FocusField::LangSearch => {
                                if let Some(ref mut lm) = st.lang_modal {
                                    lm.search_edit.mouse_release();
                                }
                            }
                            FocusField::NetPass => {
                                st.net_pass_edit.mouse_release();
                            }
                            FocusField::None => {}
                        }
                        st.pressed = None;
                        dirty = true;
                    } else if st.dragging_sb.take().is_some() {
                        st.pressed = None;
                        dirty = true;
                    } else if let Some(act) = release_target(&mut st, mx, my) {
                        let now = Instant::now();
                        let dbl = st.last_click_action.as_ref() == Some(&act)
                            && now.duration_since(st.last_click_time)
                                < Duration::from_millis(400);
                        st.last_click_action = Some(act.clone());
                        st.last_click_time = now;
                        handle_action(
                            &mut st,
                            act,
                            dbl,
                            &tx,
                            UiHost {
                                conn: &conn,
                                screen_num,
                                win,
                                text: &mut text,
                                surf: &mut surf,
                                gc,
                                depth,
                            },
                        );
                        dirty = true;
                    } else if had_pressed {
                        dirty = true;
                    }
                }
                Event::ButtonPress(e) => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    st.pointer = Some((mx, my));
                    if let Some(dir) = WheelCoalescer::dir_from_button(e.detail) {
                        let step_px = ((48.0 * scale).round() as i32).max(24);
                        let delta = if dir > 0 { -step_px } else { step_px };
                        if let Some(ref mut lm) = st.lang_modal {
                            let ns = (lm.scroll_y + delta).clamp(0, lm.max_scroll);
                            if ns != lm.scroll_y {
                                lm.scroll_y = ns;
                                dirty = true;
                            }
                        } else if let Some(ref mut m) = st.modal {
                            let ns = (m.scroll_y + delta).clamp(0, m.max_scroll);
                            if ns != m.scroll_y {
                                m.scroll_y = ns;
                                dirty = true;
                            }
                        } else if st.step == IDX_NET
                            && st.net_list_max_scroll > 0
                            && st.net_list_rect.contains(mx, my)
                        {
                            let ns = (st.net_list_scroll + delta).clamp(0, st.net_list_max_scroll);
                            if ns != st.net_list_scroll {
                                st.net_list_scroll = ns;
                                dirty = true;
                            }
                        } else if st.body_max_scroll[st.step] > 0 {
                            let max_sc = st.body_max_scroll[st.step];
                            let ns = (st.body_scroll[st.step] + delta).clamp(0, max_sc);
                            if ns != st.body_scroll[st.step] {
                                st.body_scroll[st.step] = ns;
                                dirty = true;
                            }
                        }
                    } else if e.detail == 1 {
                        if try_press_scrollbar(&mut st, mx, my) {
                            st.close_combos();
                            dirty = true;
                        } else if let Some((act, _)) = hit_test(&st, mx, my) {
                            let shift = (u16::from(e.state) & 1) != 0;
                            let pad12 = (12.0 * scale).round() as i32;
                            match act {
                                HitAction::LangModalSearch => {
                                    st.focus = FocusField::LangSearch;
                                    if let Some(ref mut lm) = st.lang_modal {
                                        let max_w = (lm.search_rect.w - 2 * pad12).max(20);
                                        lm.search_edit.mouse_press_x(
                                            &lm.search,
                                            false,
                                            mx - (lm.search_rect.x + pad12),
                                            max_w,
                                            &mut text,
                                            scale,
                                            shift,
                                            Instant::now(),
                                        );
                                        st.dragging_text = lm
                                            .search_edit
                                            .dragging
                                            .then_some(FocusField::LangSearch);
                                    }
                                    st.pressed = None;
                                    dirty = true;
                                }
                                HitAction::NetPassInput => {
                                    st.focus = FocusField::NetPass;
                                    let max_w = (st.net_pass_rect.w - 2 * pad12).max(20);
                                    st.net_pass_edit.mouse_press_x(
                                        &st.net_pass,
                                        !st.net_pass_visible,
                                        mx - (st.net_pass_rect.x + pad12),
                                        max_w,
                                        &mut text,
                                        scale,
                                        shift,
                                        Instant::now(),
                                    );
                                    st.dragging_text = st
                                        .net_pass_edit
                                        .dragging
                                        .then_some(FocusField::NetPass);
                                    st.pressed = None;
                                    dirty = true;
                                }
                                _ => {
                                    // Acts on the release over the same control (see ButtonRelease).
                                    st.pressed = Some(act);
                                    dirty = true;
                                }
                            }
                        } else {
                            st.pressed = None;
                            st.close_combos();
                            st.focus = FocusField::None;
                            dirty = true;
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
                Event::KeyPress(e) => {
                    let state = u16::from(e.state);
                    let shift = (state & 1) != 0;
                    let ctrl = (state & MOD_CONTROL) != 0;
                    let ks0 = phys_keys.shifted_keysym(e.detail, false);
                    let ks = phys_keys.shifted_keysym(e.detail, shift);
                    // The character this key types in the active layout (US, Ukrainian, ...);
                    // none while Ctrl / Alt / Super is held (shortcuts, layout switch keys).
                    let typed = if state & (MOD_CONTROL | MOD_ALT | MOD_SUPER) == 0 {
                        typed_keys.decode(e.detail, state)
                    } else {
                        None
                    };
                    if st.lang_modal.is_some() {
                        if ctrl {
                            if matches!(ks0, 0x61 | 0x41) {
                                if let Some(ref mut lm) = st.lang_modal {
                                    lm.search_edit.select_all(&lm.search);
                                    dirty = true;
                                }
                            } else if matches!(ks0, 0x63 | 0x43) {
                                if let (Some(ref lm), Some(ref mut cb)) =
                                    (&st.lang_modal, &mut clipboard)
                                {
                                    if let Some(txt) = lm.search_edit.selected_text(&lm.search) {
                                        cb.set_text(&conn, win, txt);
                                    }
                                }
                            } else if matches!(ks0, 0x78 | 0x58) {
                                if let Some(ref mut lm) = st.lang_modal {
                                    if let Some(txt) = lm.search_edit.selected_text(&lm.search) {
                                        if let Some(ref mut cb) = clipboard {
                                            cb.set_text(&conn, win, txt);
                                        }
                                        lm.search_edit.delete_selection(&mut lm.search);
                                        lm.scroll_y = 0;
                                        dirty = true;
                                    }
                                }
                            } else if matches!(ks0, 0x76 | 0x56) {
                                if let Some(ref mut cb) = clipboard {
                                    if let Some(pasted) =
                                        cb.read_text(&conn, win, false, Duration::from_millis(120))
                                    {
                                        if let Some(ref mut lm) = st.lang_modal {
                                            if lm.search_edit.insert_str(&mut lm.search, &pasted) {
                                                lm.scroll_y = 0;
                                                dirty = true;
                                            }
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                        match ks {
                            XK_ESCAPE => {
                                st.lang_modal = None;
                                st.focus = FocusField::None;
                                dirty = true;
                            }
                            XK_RETURN | XK_KP_ENTER => {
                                let picked = st.lang_modal.as_ref().and_then(|lm| {
                                    lang::filter_locales(&lm.search).first().map(|m| m.code.to_string())
                                });
                                if let Some(code) = picked {
                                    apply_pick_locale(&mut st, &code);
                                } else {
                                    st.lang_modal = None;
                                    st.focus = FocusField::None;
                                }
                                dirty = true;
                            }
                            XK_LEFT => {
                                if let Some(ref mut lm) = st.lang_modal {
                                    lm.search_edit.move_left(&lm.search, shift);
                                    dirty = true;
                                }
                            }
                            XK_RIGHT => {
                                if let Some(ref mut lm) = st.lang_modal {
                                    lm.search_edit.move_right(&lm.search, shift);
                                    dirty = true;
                                }
                            }
                            XK_HOME => {
                                if let Some(ref mut lm) = st.lang_modal {
                                    lm.search_edit.move_home(&lm.search, shift);
                                    dirty = true;
                                }
                            }
                            XK_END => {
                                if let Some(ref mut lm) = st.lang_modal {
                                    lm.search_edit.move_end(&lm.search, shift);
                                    dirty = true;
                                }
                            }
                            XK_BACKSPACE => {
                                if let Some(ref mut lm) = st.lang_modal {
                                    if lm.search_edit.backspace(&mut lm.search) {
                                        lm.scroll_y = 0;
                                        dirty = true;
                                    }
                                }
                            }
                            XK_DELETE => {
                                if let Some(ref mut lm) = st.lang_modal {
                                    if lm.search_edit.delete_forward(&mut lm.search) {
                                        lm.scroll_y = 0;
                                        dirty = true;
                                    }
                                }
                            }
                            XK_UP | XK_PAGE_UP => {
                                if let Some(ref mut lm) = st.lang_modal {
                                    let step_px = if ks == XK_PAGE_UP { 160.0 } else { 40.0 };
                                    lm.scroll_y = (lm.scroll_y - (step_px * scale).round() as i32).max(0);
                                    dirty = true;
                                }
                            }
                            XK_DOWN | XK_PAGE_DOWN => {
                                if let Some(ref mut lm) = st.lang_modal {
                                    let step_px = if ks == XK_PAGE_DOWN { 160.0 } else { 40.0 };
                                    lm.scroll_y =
                                        (lm.scroll_y + (step_px * scale).round() as i32).min(lm.max_scroll);
                                    dirty = true;
                                }
                            }
                            _ => {
                                if let Some(ch) = typed {
                                    if let Some(ref mut lm) = st.lang_modal {
                                        let mut buf = [0u8; 4];
                                        if lm.search_edit.insert_str(
                                            &mut lm.search,
                                            ch.encode_utf8(&mut buf),
                                        ) {
                                            lm.scroll_y = 0;
                                            dirty = true;
                                        }
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    if st.modal.is_some() {
                        match ks {
                            XK_ESCAPE | XK_RETURN | XK_KP_ENTER | XK_SPACE => {
                                st.modal = None;
                                dirty = true;
                            }
                            XK_UP | XK_PAGE_UP => {
                                if let Some(ref mut m) = st.modal {
                                    let step_px = if ks == XK_PAGE_UP { 160.0 } else { 32.0 };
                                    m.scroll_y = (m.scroll_y - (step_px * scale).round() as i32).max(0);
                                    dirty = true;
                                }
                            }
                            XK_DOWN | XK_PAGE_DOWN => {
                                if let Some(ref mut m) = st.modal {
                                    let step_px = if ks == XK_PAGE_DOWN { 160.0 } else { 32.0 };
                                    m.scroll_y =
                                        (m.scroll_y + (step_px * scale).round() as i32).min(m.max_scroll);
                                    dirty = true;
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }
                    // Esc NEVER closes Welcome (1:1 parity with Python keyPressEvent): it closes the
                    // dropdown, else leaves the text field (so Enter goes to Next again).
                    if ks == XK_ESCAPE {
                        if st.sys_combo.is_some() {
                            st.close_combos();
                            dirty = true;
                        } else if st.focus != FocusField::None {
                            st.focus = FocusField::None;
                            dirty = true;
                        }
                        continue;
                    }
                    // Tab / Shift+Tab move through the page's text fields and out of them.
                    if ks == XK_TAB || ks == XK_ISO_LEFT_TAB {
                        if !st.busy {
                            st.close_combos();
                            st.focus = next_focus(&st, shift || ks == XK_ISO_LEFT_TAB);
                            dirty = true;
                        }
                        continue;
                    }
                    match st.focus {
                        FocusField::NetPass => {
                            if ctrl {
                                if matches!(ks0, 0x61 | 0x41) {
                                    st.net_pass_edit.select_all(&st.net_pass);
                                    dirty = true;
                                } else if matches!(ks0, 0x63 | 0x43) {
                                    // Never copy hidden/masked password bullets; allow only when revealed.
                                    if st.net_pass_visible {
                                        if let (Some(txt), Some(cb)) = (
                                            st.net_pass_edit.selected_text(&st.net_pass),
                                            clipboard.as_mut(),
                                        ) {
                                            cb.set_secret_text(&conn, win, txt);
                                        }
                                    }
                                } else if matches!(ks0, 0x78 | 0x58) {
                                    // Never cut/copy hidden/masked password; allow only when revealed.
                                    if st.net_pass_visible {
                                        if let Some(txt) =
                                            st.net_pass_edit.selected_text(&st.net_pass)
                                        {
                                            if let Some(ref mut cb) = clipboard {
                                                cb.set_secret_text(&conn, win, txt);
                                            }
                                            st.net_pass_edit.delete_selection(&mut st.net_pass);
                                            dirty = true;
                                        }
                                    }
                                } else if matches!(ks0, 0x76 | 0x56) {
                                    if let Some(ref mut cb) = clipboard {
                                        if let Some(pasted) = cb.read_text(
                                            &conn,
                                            win,
                                            false,
                                            Duration::from_millis(120),
                                        ) {
                                            if st.net_pass_edit.insert_str(&mut st.net_pass, &pasted)
                                            {
                                                dirty = true;
                                            }
                                        }
                                    }
                                }
                            } else {
                                match ks {
                                    XK_LEFT => {
                                        st.net_pass_edit.move_left(&st.net_pass, shift);
                                        dirty = true;
                                    }
                                    XK_RIGHT => {
                                        st.net_pass_edit.move_right(&st.net_pass, shift);
                                        dirty = true;
                                    }
                                    XK_HOME => {
                                        st.net_pass_edit.move_home(&st.net_pass, shift);
                                        dirty = true;
                                    }
                                    XK_END => {
                                        st.net_pass_edit.move_end(&st.net_pass, shift);
                                        dirty = true;
                                    }
                                    XK_BACKSPACE => {
                                        if st.net_pass_edit.backspace(&mut st.net_pass) {
                                            dirty = true;
                                        }
                                    }
                                    XK_DELETE => {
                                        if st.net_pass_edit.delete_forward(&mut st.net_pass) {
                                            dirty = true;
                                        }
                                    }
                                    XK_RETURN | XK_KP_ENTER => {
                                        trigger_net_connect(&mut st, &tx);
                                        dirty = true;
                                    }
                                    _ => {
                                        if let Some(ch) = typed {
                                            let mut buf = [0u8; 4];
                                            if st.net_pass_edit.insert_str(
                                                &mut st.net_pass,
                                                ch.encode_utf8(&mut buf),
                                            ) {
                                                dirty = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        FocusField::None | FocusField::LangSearch => match ks {
                            XK_RETURN | XK_KP_ENTER => {
                                handle_action(
                                    &mut st,
                                    HitAction::Next,
                                    false,
                                    &tx,
                                    UiHost {
                                        conn: &conn,
                                        screen_num,
                                        win,
                                        text: &mut text,
                                        surf: &mut surf,
                                        gc,
                                        depth,
                                    },
                                );
                                dirty = true;
                            }
                            _ => {}
                        },
                    }
                }
                Event::ClientMessage(e)
                    if e.type_ == wm_protocols
                        && e.data.as_data32().first().copied() == Some(wm_delete)
                        && !st.busy =>
                {
                    st.should_quit = true;
                }
                _ => {}
            }
        }

        if let Some((mx, my)) = last_motion {
            if let Some(ref field) = st.dragging_text {
                let pad12 = (12.0 * scale).round() as i32;
                let changed = match field {
                    FocusField::LangSearch => st.lang_modal.as_mut().is_some_and(|lm| {
                        let max_w = (lm.search_rect.w - 2 * pad12).max(20);
                        lm.search_edit.mouse_drag_x(
                            &lm.search,
                            false,
                            mx - (lm.search_rect.x + pad12),
                            max_w,
                            &mut text,
                            scale,
                        )
                    }),
                    FocusField::NetPass => {
                        let max_w = (st.net_pass_rect.w - 2 * pad12).max(20);
                        st.net_pass_edit.mouse_drag_x(
                            &st.net_pass,
                            !st.net_pass_visible,
                            mx - (st.net_pass_rect.x + pad12),
                            max_w,
                            &mut text,
                            scale,
                        )
                    }
                    FocusField::None => false,
                };
                if changed {
                    dirty = true;
                }
                cursors.set(&conn, win, CursorKind::Text);
            } else if st.dragging_sb.is_some() {
                cursors.set(&conn, win, CursorKind::Pointer);
                if apply_scrollbar_drag(&mut st, my) {
                    dirty = true;
                }
            } else {
                let hit = hit_test(&st, mx, my);
                let new_hov = hit.as_ref().map(|(a, _)| a.clone());
                let new_cur = hit.map(|(_, c)| c).unwrap_or(CursorKind::Arrow);
                cursors.set(&conn, win, new_cur);
                if new_hov != st.hovered {
                    st.hovered = new_hov;
                    dirty = true;
                } else if st.pressed.is_some() {
                    dirty = true;
                }
            }
        }
    }

    // Persist standalone outer window geometry cleanly on exit
    if opts.standalone {
        if let Some(ref store) = geom_store {
            if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, root, win) {
                let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
            }
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    if sig_fds[0] >= 0 {
        // Unhook the handler's fd first so a late signal never writes into a reused fd number.
        SIGNAL_PIPE_WR.store(-1, Ordering::Relaxed);
        unsafe {
            libc::close(sig_fds[0]);
            libc::close(sig_fds[1]);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_stale_release_number_in_welcome_ui() {
        let src = include_str!("ui.rs");
        assert!(!src.contains(&format!("{} 5.0", "{OS_NAME}")), "no hard-coded release number");
        assert!(!src.contains(concat!("Pure", "-", "Rust")), "zero marketing hype");
    }

    #[test]
    fn english_pills_fit_checked_and_unchecked() {
        let Some(mut text) = TextEngine::new(None) else { return };
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for label in ["English", "English · 111 ▾"] {
                let available = language_pill_width(&mut text, label, scale) - (14.0 * scale) as i32;
                for role in [FontRole::UiRegular, FontRole::UiBold] {
                    assert_eq!(text.elide_right(label, available, 11.5, scale, role), label);
                }
            }
        }
    }

    fn dummy_wizard(step: usize) -> WizardState {
        let mut st = WizardState::new(
            &UiOptions {
                first_sign_in: false,
                standalone: true,
                initial_step: Some(step),
                theme_override: Some(false),
                scale_override: Some(1.0),
                shot_path: Some("offscreen.png".into()),
            },
            1.0,
        );
        st.active_locale = "en".to_string();
        st
    }

    #[test]
    fn test_body_scrollbar_drag_and_track_click() {
        let mut st = dummy_wizard(2); // Look & Style step
        st.body_max_scroll[2] = 600;
        let sb = VScrollbar::compute(880, 120, 12, 400, 400, 1000, 0, 24, 14).unwrap();
        st.body_scrollbar = Some(sb);
        assert!(sb.hit_w >= 14);

        // Press on thumb (within generous hit strip) begins drag without jumping
        assert!(try_press_scrollbar(&mut st, sb.hit_x + 1, sb.thumb_y + 15));
        assert_eq!(st.body_scroll[2], 0);
        assert!(matches!(st.dragging_sb, Some(ScrollDrag::Body(15))));

        // Dragging down scrolls smoothly to bottom
        assert!(apply_scrollbar_drag(&mut st, 520));
        assert_eq!(st.body_scroll[2], 600);

        // Release stops drag
        st.dragging_sb = None;
        assert!(!apply_scrollbar_drag(&mut st, 150));

        // Reset to top and click on track below thumb -> immediate jump + drag
        st.body_scroll[2] = 0;
        st.body_scrollbar = Some(sb);
        assert!(try_press_scrollbar(&mut st, 886, 460));
        assert!(st.body_scroll[2] > 300);
        assert!(matches!(st.dragging_sb, Some(ScrollDrag::Body(_))));
    }

    fn hit(x: i32, y: i32, w: i32, h: i32, action: HitAction, enabled: bool) -> HitRegion {
        HitRegion {
            rect: Rect::new(x, y, w, h),
            action,
            cursor: CursorKind::Pointer,
            enabled,
        }
    }

    #[test]
    fn test_disabled_controls_answer_nothing_but_cover_what_is_under_them() {
        let mut st = dummy_wizard(0);
        st.hits = vec![
            hit(0, 0, 200, 100, HitAction::NetConnect, true),
            // Greyed-out password field lying over the Connect area
            hit(0, 0, 200, 40, HitAction::NetPassInput, false),
        ];
        assert_eq!(hit_test(&st, 10, 10), None, "a disabled field must not take focus");
        assert_eq!(
            hit_test(&st, 10, 60).map(|(a, _)| a),
            Some(HitAction::NetConnect)
        );
    }

    #[test]
    fn test_hover_follows_controls_that_moved_under_a_still_pointer() {
        let mut st = dummy_wizard(2);
        st.hits = vec![hit(100, 100, 50, 50, HitAction::PickThemePreset("midnight-neon".into()), true)];
        st.pointer = Some((120, 120));
        st.hovered = None;
        assert_eq!(refresh_hover(&mut st), Some(CursorKind::Pointer));
        assert_eq!(st.hovered, Some(HitAction::PickThemePreset("midnight-neon".into())));

        // Wheel scroll: the card moved away, the pointer did not -> hover is dropped
        st.hits = vec![hit(100, 400, 50, 50, HitAction::PickThemePreset("midnight-neon".into()), true)];
        assert_eq!(refresh_hover(&mut st), Some(CursorKind::Arrow));
        assert_eq!(st.hovered, None);
        assert_eq!(refresh_hover(&mut st), None, "no change -> no extra repaint");

        // Pointer left the window: nothing is hovered
        st.hovered = Some(HitAction::Next);
        st.pointer = None;
        assert_eq!(refresh_hover(&mut st), Some(CursorKind::Arrow));
        assert_eq!(st.hovered, None);

        // While a scrollbar is dragged the hover is left alone
        st.hovered = Some(HitAction::BodyScrollbar);
        st.dragging_sb = Some(ScrollDrag::Body(3));
        assert_eq!(refresh_hover(&mut st), None);
        assert_eq!(st.hovered, Some(HitAction::BodyScrollbar));
    }

    #[test]
    fn test_click_acts_on_release_over_the_same_control_only() {
        let mut st = dummy_wizard(1);
        st.hits = vec![
            hit(0, 0, 100, 40, HitAction::Next, true),
            hit(200, 0, 100, 40, HitAction::Back, true),
        ];
        st.pressed = Some(HitAction::Next);
        assert_eq!(release_target(&mut st, 50, 20), Some(HitAction::Next));
        assert_eq!(st.pressed, None, "the press is used up by its release");

        // Pressed Next, dragged onto Back before letting go: nothing happens
        st.pressed = Some(HitAction::Next);
        assert_eq!(release_target(&mut st, 250, 20), None);
        // ... or onto empty space
        st.pressed = Some(HitAction::Next);
        assert_eq!(release_target(&mut st, 150, 300), None);
        // A release with no press (e.g. after a scrollbar drag) does nothing
        assert_eq!(release_target(&mut st, 50, 20), None);
    }

    #[test]
    fn test_tab_moves_through_text_fields_and_out_again() {
        // Display & Power has no text field: Tab keeps Enter on Next
        let mut st = dummy_wizard(IDX_SYS);
        st.focus = FocusField::None;
        st.focus = next_focus(&st, false);
        assert_eq!(st.focus, FocusField::None);
        st.focus = next_focus(&st, true);
        assert_eq!(st.focus, FocusField::None);

        // Internet page: only a secured, not connected network has a password field
        st.step = 0;
        st.focus = FocusField::None;
        st.net_state = Some(NetworkState {
            available: true,
            online: Some(false),
            state: "disconnected".into(),
            connectivity: "none".into(),
            wifi_available: true,
            wifi_enabled: true,
            networks: vec![
                network::WifiNetwork {
                    in_use: false,
                    ssid: "Home".into(),
                    signal: 90,
                    security: "WPA2".into(),
                },
                network::WifiNetwork {
                    in_use: false,
                    ssid: "Cafe".into(),
                    signal: 60,
                    security: "".into(),
                },
            ],
            network_app: false,
            error: None,
        });
        st.net_selected_idx = Some(0);
        assert_eq!(next_focus(&st, false), FocusField::NetPass);
        st.net_selected_idx = Some(1);
        assert_eq!(next_focus(&st, false), FocusField::None);

        // Pages without text fields keep the focus out of them
        st.step = 2;
        st.focus = FocusField::None;
        assert_eq!(next_focus(&st, false), FocusField::None);
    }

    #[test]
    fn test_wifi_password_is_not_carried_to_another_network() {
        let mut st = dummy_wizard(0);
        st.net_selected_idx = Some(0);
        st.net_pass = "home-secret".into();
        st.focus = FocusField::NetPass;
        select_net_row(&mut st, 0);
        assert_eq!(st.net_pass, "home-secret", "same network keeps what was typed");
        select_net_row(&mut st, 2);
        assert_eq!(st.net_selected_idx, Some(2));
        assert!(st.net_pass.is_empty(), "the password must never go to another network");
        assert_eq!(st.focus, FocusField::None);
    }

    #[test]
    fn test_keysyms_type_ukrainian_latin1_and_keypad() {
        assert_eq!(keysym_to_char(0x61), Some('a'));
        assert_eq!(keysym_to_char(0xe9), Some('é'));
        assert_eq!(keysym_to_char(0x06c1), Some('а'));
        assert_eq!(keysym_to_char(0x06e1), Some('А'));
        assert_eq!(keysym_to_char(0x06d7), Some('в'));
        assert_eq!(keysym_to_char(0x06a4), Some('є'));
        assert_eq!(keysym_to_char(0x06b4), Some('Є'));
        assert_eq!(keysym_to_char(0x06a6), Some('і'));
        assert_eq!(keysym_to_char(0x06a7), Some('ї'));
        assert_eq!(keysym_to_char(0x06ad), Some('ґ'));
        assert_eq!(keysym_to_char(0x06b0), Some('№'));
        assert_eq!(keysym_to_char(0x0100_02bc), Some('\u{2bc}'));
        assert_eq!(keysym_to_char(0xffb5), Some('5'));
        assert_eq!(keysym_to_char(0xff0d), None, "Return types nothing");
        assert_eq!(keysym_to_char(0xff08), None, "BackSpace types nothing");
        // Only the Ukrainian alphabet is mapped from the legacy Cyrillic block
        for ks in 0x06c0u32..=0x06ff {
            if let Some(c) = keysym_to_char(ks) {
                let lower = c.to_lowercase().next().unwrap();
                assert!(
                    "абвгґдеєжзиіїйклмнопрстуфхцчшщьюя".contains(lower),
                    "{ks:#x} -> {c} is not a Ukrainian letter"
                );
            }
        }
    }

    #[test]
    fn test_typed_keys_follow_the_active_layout_group() {
        // keycode 40: d D Cyrillic_ve Cyrillic_VE ; keycode 41: f F (no second group)
        let tk = TypedKeys::from_parts(
            40,
            4,
            vec![0x64, 0x44, 0x06d7, 0x06f7, 0x66, 0x46, 0, 0],
        );
        let g1: u16 = 1 << 13;
        assert_eq!(tk.decode(40, 0), Some('d'));
        assert_eq!(tk.decode(40, 1), Some('D'));
        assert_eq!(tk.decode(40, g1), Some('в'), "second layout (Ukrainian) types Cyrillic");
        assert_eq!(tk.decode(40, g1 | 1), Some('В'));
        assert_eq!(tk.decode(40, g1 | 2), Some('В'), "Caps Lock");
        assert_eq!(tk.decode(40, g1 | 2 | 1), Some('в'), "Shift + Caps Lock");
        assert_eq!(tk.decode(41, g1), Some('f'), "empty group falls back to the first one");
        assert_eq!(tk.decode(39, 0), None, "below the keymap");
        assert_eq!(tk.decode(60, 0), None, "past the keymap");
    }

    #[test]
    fn test_done_page_tool_note_is_scrolled_into_view() {
        let mut st = dummy_wizard(IDX_DONE);
        assert!(!st.reveal_body_end);
        note_tool_result(&mut st, "Audio Center", json!({ "ok": false, "error": "not installed" }));
        assert!(st.reveal_body_end);
        assert_eq!(
            st.done_tool_note,
            Some(("not installed".to_string(), "warn".to_string()))
        );
        note_tool_result(&mut st, "Audio Center", json!({ "ok": true }));
        assert_eq!(
            st.done_tool_note,
            Some(("Audio Center is open.".to_string(), "good".to_string()))
        );
    }

    #[test]
    fn test_flagship_tool_texts_carry_no_third_party_brand() {
        for t in FLAGSHIP_TOOLS {
            for txt in [t.title, t.badge, t.desc] {
                assert!(!txt.to_ascii_lowercase().contains("google"), "{txt}");
            }
        }
    }

    #[test]
    fn test_body_and_modal_scrollbar_drag() {
        let mut st = dummy_wizard(IDX_SYS);
        st.body_max_scroll[IDX_SYS] = 320;
        let body_sb = VScrollbar::compute(640, 220, 12, 94, 94, 414, 0, 18, 14).unwrap();
        st.body_scrollbar = Some(body_sb);

        assert!(try_press_scrollbar(&mut st, body_sb.hit_x + 2, 300));
        assert!(st.body_scroll[IDX_SYS] > 150);
        assert!(matches!(st.dragging_sb, Some(ScrollDrag::Body(_))));
        assert!(apply_scrollbar_drag(&mut st, 220));
        assert_eq!(st.body_scroll[IDX_SYS], 0);

        // When modal is open, modal scrollbar captures presses instead of the body
        st.dragging_sb = None;
        st.modal = Some(ModalViewer {
            title: "Plan".into(),
            lines: vec![],
            scroll_y: 0,
            max_scroll: 500,
            is_plan: false,
        });
        let m_sb = VScrollbar::compute(700, 160, 13, 300, 300, 800, 0, 24, 14).unwrap();
        st.modal_scrollbar = Some(m_sb);
        assert!(try_press_scrollbar(&mut st, m_sb.hit_x + 1, 420));
        assert!(st.modal.as_ref().unwrap().scroll_y > 250);
        assert!(matches!(st.dragging_sb, Some(ScrollDrag::Modal(_))));
    }

    #[test]
    fn test_idle_loop_blocks_without_timeout() {
        // Idle: block forever (0 wakeups / 0.00 % CPU).
        assert_eq!(loop_timeout_ms(false, false, true), -1);
        // Progress animation, a pending --shot deadline, or no wake pipe: keep the tick.
        assert_eq!(loop_timeout_ms(true, false, true), 20);
        assert_eq!(loop_timeout_ms(false, true, true), 20);
        assert_eq!(loop_timeout_ms(false, false, false), 20);
    }

    #[test]
    fn test_background_send_wakes_a_blocked_poll() {
        let (rd, wr) = wake_pipe().expect("pipe");
        let (raw_tx, rx) = mpsc::channel();
        let tx = BgTx {
            tx: raw_tx,
            wake: Some(std::sync::Arc::new(wr)),
        };
        let worker = tx.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            let _ = worker.send(BgMsg::WorkNote("done".into()));
        });
        let mut pfd = libc::pollfd {
            fd: rd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // Generous upper bound; the wake must arrive long before it.
        let n = unsafe { libc::poll(&mut pfd, 1, 5000) };
        assert_eq!(n, 1);
        assert!(pfd.revents & libc::POLLIN != 0);
        assert!(matches!(rx.try_recv(), Ok(BgMsg::WorkNote(ref s)) if s == "done"));
        h.join().unwrap();

        // Many sends with nobody draining: the non-blocking pipe fills up but send never blocks.
        for _ in 0..100_000 {
            let _ = tx.send(BgMsg::WorkNote(String::new()));
        }
        drop(rx);
        assert!(tx.send(BgMsg::WorkNote(String::new())).is_err());
    }

    /// A real JPEG (encoded by the `image` crate) of one solid-ish colour.
    fn jpeg_bytes(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, _| {
            let k = (x % 32) as u8;
            image::Rgb([rgb[0].saturating_add(k), rgb[1], rgb[2]])
        });
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90)
            .encode_image(&img)
            .unwrap();
        assert_eq!(&out[..3], &[0xFF, 0xD8, 0xFF], "JPEG SOI marker");
        out
    }

    fn look_fixture(tag: &str) -> (std::path::PathBuf, Vec<WallpaperInfo>) {
        let dir = std::env::temp_dir().join(format!("nfua-welcome-look-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cols = [
            ("nfua-crimson-chevron-4k", "Crimson Chevron", [200, 20, 40]),
            ("nfua-midnight-silk-4k", "Midnight Silk", [30, 40, 160]),
            ("nfua-ember-ridge-4k", "Ember Ridge", [220, 110, 20]),
            ("nfua-emerald-blade-4k", "Emerald Blade", [20, 170, 80]),
            ("nfua-amethyst-eclipse-4k", "Amethyst Eclipse", [140, 50, 190]),
        ];
        let list = cols
            .iter()
            .map(|(id, title, rgb)| {
                let p = dir.join(format!("{id}.jpg"));
                std::fs::write(&p, jpeg_bytes(640, 360, *rgb)).unwrap();
                WallpaperInfo {
                    id: id.to_string(),
                    title: title.to_string(),
                    subtitle: String::new(),
                    path: p.to_string_lossy().into_owned(),
                }
            })
            .collect();
        (dir, list)
    }

    #[test]
    fn jpeg_png_webp_wallpapers_decode_to_real_pixels() {
        let jpg = jpeg_bytes(1280, 720, [200, 30, 40]);
        let d = DecodedImage::decode_bytes(&jpg, THUMB_SIDE).expect("JPEG decodes");
        assert!(d.w <= THUMB_SIDE && d.h <= THUMB_SIDE && d.w > 0 && d.h > 0);
        assert_eq!((d.w, d.h), (260, 146), "thumbnail keeps the 16:9 aspect");
        let mid = ((d.h / 2 * d.w + d.w / 2) * 4) as usize;
        assert!(d.rgba[mid] > 150 && d.rgba[mid + 1] < 80 && d.rgba[mid + 3] == 255, "red, opaque");

        let rgb = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(64, 32, image::Rgb([10, 200, 90])));
        for fmt in [image::ImageFormat::Png, image::ImageFormat::WebP] {
            let mut buf = std::io::Cursor::new(Vec::new());
            rgb.write_to(&mut buf, fmt).unwrap();
            let d = DecodedImage::decode_bytes(buf.get_ref(), THUMB_SIDE).unwrap_or_else(|| panic!("{fmt:?} decodes"));
            assert_eq!((d.w, d.h), (64, 32), "small images are not upscaled");
            assert_eq!(&d.rgba[..4], &[10, 200, 90, 255], "{fmt:?} pixels");
        }

        // From disk, by extension and by content (a JPEG saved as .png still decodes).
        let dir = std::env::temp_dir().join(format!("nfua-welcome-jpg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["a.jpg", "b.jpeg", "c-mislabelled.png"] {
            let p = dir.join(name);
            std::fs::write(&p, &jpg).unwrap();
            assert!(DecodedImage::decode_file(p.to_str().unwrap(), 1920).is_some(), "{name}");
        }
        std::fs::write(dir.join("broken.jpg"), b"not an image").unwrap();
        assert!(DecodedImage::decode_file(dir.join("broken.jpg").to_str().unwrap(), 260).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flow_rows_wraps_before_the_right_edge() {
        assert_eq!(flow_rows(&[40, 40, 40], 200, 6), vec![(0, 0), (46, 0), (92, 0)]);
        assert_eq!(flow_rows(&[80, 80, 80], 170, 6), vec![(0, 0), (86, 0), (0, 1)]);
        assert_eq!(flow_rows(&[300, 20], 100, 6), vec![(0, 0), (0, 1)], "an over-wide item gets its own row");
        assert!(flow_rows(&[], 100, 6).is_empty());
    }

    /// Render the calm curated Look & Style page and verify zero overlap, zero clipping, and real JPEG thumbnails.
    fn check_look_layout(sw: u32, sh: u32, s: f32, expect_no_scroll: bool) {
        let Some(mut text) = TextEngine::new(None) else {
            eprintln!("no fonts: layout check skipped");
            return;
        };
        let (dir, mut list) = look_fixture(&format!("{sw}x{sh}"));
        if let Some(first) = list.first_mut() {
            first.id = "nfua-crimson-chevron-4k".into();
        }
        let mut st = dummy_wizard(IDX_LOOK);
        st.scale = s;
        st.step = IDX_LOOK;
        st.wp_list = list.clone();
        st.backdrop_path = Some(list[0].path.clone());
        for w in &list {
            let img = DecodedImage::decode_file(&w.path, THUMB_SIDE).expect("JPEG thumbnail");
            st.wp_cache.insert(w.path.clone(), THUMB_SIDE, img);
        }
        let bside = sw.max(sh).clamp(640, 1920);
        let bimg = DecodedImage::decode_file(&list[0].path, bside).unwrap();
        st.wp_cache.insert(list[0].path.clone(), bside, bimg);
        let mut surf = ShmSurface::new_offscreen(sw, sh);
        render_wizard(&mut st, &mut surf, &mut text);
        let px = |v: f32| (v * s).round() as i32;
        let clip = st.body_clip;
        let card = wizard_card_rect(sw as i32, sh as i32, s);
        assert!(card.x >= 0 && card.y >= 0 && card.right() <= sw as i32 && card.bottom() <= sh as i32);
        let max_sc = st.body_max_scroll[IDX_LOOK];
        if expect_no_scroll {
            assert_eq!(max_sc, 0, "{sw}x{sh}@{s}: the whole page fits without scrolling");
        }
        let mut best: Vec<(HitAction, Rect)> = Vec::new();
        let mut sc = 0;
        loop {
            st.body_scroll[IDX_LOOK] = sc;
            render_wizard(&mut st, &mut surf, &mut text);
            for h in &st.hits {
                let r = Rect::new(h.rect.x, h.rect.y + sc, h.rect.w, h.rect.h);
                match best.iter_mut().find(|(a, _)| *a == h.action) {
                    Some((_, old)) if old.w * old.h < r.w * r.h => *old = r,
                    Some(_) => {}
                    None => best.push((h.action.clone(), r)),
                }
            }
            if sc >= max_sc {
                break;
            }
            sc = (sc + px(40.0)).min(max_sc);
        }
        let hits = |f: &dyn Fn(&HitAction) -> bool| -> Vec<Rect> {
            best.iter().filter(|(a, _)| f(a)).map(|(_, r)| *r).collect()
        };
        let right_edge = clip.right();
        let modes = hits(&|a| matches!(a, HitAction::LookMode(_)));
        let styles = hits(&|a| matches!(a, HitAction::LookStylePreset(_)));
        let themes = hits(&|a| matches!(a, HitAction::PickThemePreset(_)));
        let live_tog = hits(&|a| matches!(a, HitAction::LookLiveToggle(_)));
        let showcase = hits(&|a| matches!(a, HitAction::PickShowcaseWallpaper(_)));
        let open_settings = hits(&|a| matches!(a, HitAction::LookOpenSettings));

        assert_eq!(modes.len(), 2, "{sw}x{sh}@{s}: Dark/Light mode cards");
        assert_eq!(styles.len(), 2, "{sw}x{sh}@{s}: Classic/Modern style cards");
        assert_eq!(themes.len(), studio::SIGNATURE_THEME_IDS.len(), "{sw}x{sh}@{s}: 5 signature themes");
        assert_eq!(live_tog.len(), 2, "{sw}x{sh}@{s}: Off/Live toggle");
        assert_eq!(showcase.len(), studio::SHOWCASE_WALLPAPERS.len(), "{sw}x{sh}@{s}: 5 showcase wallpapers");
        assert_eq!(open_settings.len(), 1, "{sw}x{sh}@{s}: More themes link");

        let page: Vec<Rect> = best
            .iter()
            .filter(|(a, _)| {
                matches!(
                    a,
                    HitAction::LookMode(_)
                        | HitAction::LookStylePreset(_)
                        | HitAction::PickThemePreset(_)
                        | HitAction::LookLiveToggle(_)
                        | HitAction::PickShowcaseWallpaper(_)
                        | HitAction::LookOpenSettings
                )
            })
            .map(|(_, r)| *r)
            .collect();
        for r in &page {
            assert!(r.x >= clip.x && r.right() <= right_edge, "{sw}x{sh}@{s}: {r:?} past the edge");
        }
        for (i, a) in page.iter().enumerate() {
            for b in &page[i + 1..] {
                assert!(a.intersect(*b).is_none(), "{sw}x{sh}@{s}: {a:?} overlaps {b:?}");
            }
        }
        // Static Crimson Chevron thumbnail shows the JPEG's crimson pixel.
        let r0 = showcase[0];
        let vis_sc = (r0.y - clip.y).clamp(0, max_sc);
        if vis_sc != sc {
            st.body_scroll[IDX_LOOK] = vis_sc;
            render_wizard(&mut st, &mut surf, &mut text);
        }
        let pix = surf.pixels();
        let stride = sw as usize * 4;
        let (cx, cy) = ((r0.x + r0.w / 2) as usize, (r0.y - vis_sc + px(24.0)) as usize);
        let o = cy * stride + cx * 4;
        let (b, g, r) = (pix[o], pix[o + 1], pix[o + 2]);
        assert!(r > 150 && g < 90 && b < 110, "{sw}x{sh}@{s}: crimson thumbnail pixel is ({r},{g},{b})");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn look_page_layout_fits_at_100_and_200_percent() {
        check_look_layout(1920, 1080, 1.0, true);
        check_look_layout(3840, 2160, 2.0, true);
        check_look_layout(1366, 768, 1.0, false);
        check_look_layout(1280, 800, 1.5, false);
    }

    #[test]
    fn look_page_layout_has_no_overlap_or_clipping_from_100_to_200_percent() {
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let min = ((560.0 * s).round() as u32, (440.0 * s).round() as u32);
            for (sw, sh) in [min, (1024, 768), (1600, 900)] {
                if sw < min.0 || sh < min.1 {
                    continue;
                }
                check_look_layout(sw, sh, s, false);
            }
        }
    }

    fn look_state_fixture() -> LookState {
        LookState {
            available: true,
            ui_style: "classic".into(),
            taskbar_alignment: "left".into(),
            startmenu_layout: "classic".into(),
            corner_radius: 0,
            corner_radius_available: true,
            ..Default::default()
        }
    }

    type LayoutSnapshot = (String, i32, String, String);

    fn layout_snapshot(st: &WizardState) -> LayoutSnapshot {
        (
            st.current_taskbar_alignment(),
            st.current_corner_radius(),
            st.current_ui_style_id(),
            st.current_startmenu_layout(),
        )
    }

    #[test]
    fn style_preset_controls_set_balanced_classic_and_modern_defaults() {
        let mut st = dummy_wizard(IDX_LOOK);
        st.gate_text = Some("read-only test".into());
        st.look_state = Some(look_state_fixture());
        assert_eq!(
            layout_snapshot(&st),
            ("left".to_string(), 0, "classic".to_string(), "classic".to_string())
        );
        assert_eq!(st.current_style_preset_id(), "classic");

        apply_style_preset(&mut st, "modern");
        assert_eq!(st.current_style_preset_id(), "modern");
        assert_eq!(
            layout_snapshot(&st),
            ("center".into(), 12, "modern".into(), "modern".into())
        );
        let c = st.look_choice().expect("modern choice recorded");
        assert_eq!(c.ui_style.as_deref(), Some("modern"));
        assert_eq!(c.corner_radius, Some(12));
        assert_eq!(c.taskbar_alignment.as_deref(), Some("center"));
        assert_eq!(c.startmenu_layout.as_deref(), Some("modern"));

        apply_style_preset(&mut st, "classic");
        assert_eq!(st.current_style_preset_id(), "classic");
        assert_eq!(
            layout_snapshot(&st),
            ("left".into(), 0, "classic".into(), "classic".into())
        );
        assert!(st.look_choice().is_none(), "returning to fixture baseline clears diff");
    }

    /// An online PC: the Internet page skipped itself, as it does at the first sign-in.
    fn online_wizard(step: usize) -> WizardState {
        let mut st = dummy_wizard(step);
        st.net_auto_skipped = true;
        st.skipped.insert("network".into());
        st
    }

    #[test]
    fn welcome_has_exactly_three_steps_and_no_keyboard_step() {
        let st = online_wizard(IDX_SYS);
        let names: Vec<&str> = st.visible_steps().iter().map(|&j| STEPS[j].1).collect();
        assert_eq!(names, ["Display & Power", "Look & Style", "Apps"]);
        assert_eq!(st.first_step_idx(), IDX_SYS, "Welcome opens on Display & Power");
        assert!(STEPS.iter().all(|(id, title)| !id.contains("keyboard") && !title.contains("Keyboard")));
        // Indices line up with the table: the last step is Apps (Finish), then the
        // Working and Done pages.
        assert_eq!(STEPS[IDX_SYS].0, "system");
        assert_eq!(STEPS[IDX_LOOK].0, "look");
        assert_eq!(STEPS[IDX_EXTRAS].0, "extras");
        assert_eq!(IDX_EXTRAS, STEPS.len() - 1);
        assert_eq!((IDX_WORKING, IDX_DONE, PAGES), (STEPS.len(), STEPS.len() + 1, STEPS.len() + 2));
        // Offline, the Internet page comes first and the rest keep their order.
        let off = dummy_wizard(IDX_NET);
        assert_eq!(off.visible_steps(), vec![IDX_NET, IDX_SYS, IDX_LOOK, IDX_EXTRAS]);
        assert_eq!(off.first_step_idx(), IDX_NET);
        // The status the session reads names the three steps only.
        let ready = online_wizard(IDX_SYS).status_json()["ready"].clone();
        assert!(ready.get("keyboard").is_none(), "{ready}");
    }

    #[test]
    fn step_flag_takes_the_new_indices_and_names() {
        assert_eq!(step_from_arg("1"), Some(IDX_SYS));
        assert_eq!(step_from_arg("look"), Some(IDX_LOOK));
        assert_eq!(step_from_arg("Apps"), Some(IDX_EXTRAS));
        assert_eq!(step_from_arg("5"), Some(IDX_DONE));
        assert_eq!(step_from_arg("6"), None, "there is no seventh page any more");
        assert_eq!(step_from_arg("keyboard"), None);
    }

    #[test]
    fn skipping_display_and_power_changes_nothing() {
        let mut st = online_wizard(IDX_SYS);
        st.sys_state = Some(SystemState { scale_percent: 100, ..Default::default() });
        st.sys_scale = Some(150);
        assert!(st.choice().system.is_some_and(|c| c.scale == Some(150)));
        st.skipped.insert(STEPS[IDX_SYS].0.to_string());
        assert!(st.choice().system.is_none(), "a skipped Display & Power step changes nothing");
    }

    /// Render a page offscreen and check the header pills and the footer buttons: inside the
    /// card, apart from each other, never clipped.
    fn check_chrome(sw: u32, sh: u32, s: f32, step: usize, online: bool) {
        let Some(mut text) = TextEngine::new(None) else {
            eprintln!("no fonts: chrome check skipped");
            return;
        };
        let mut st = if online { online_wizard(step) } else { dummy_wizard(step) };
        st.scale = s;
        let mut surf = ShmSurface::new_offscreen(sw, sh);
        render_wizard(&mut st, &mut surf, &mut text);
        let what = format!("{sw}x{sh}@{s} step {step} online={online}");
        let card = wizard_card_rect(sw as i32, sh as i32, s);
        assert!(card.x >= 0 && card.y >= 0 && card.right() <= sw as i32 && card.bottom() <= sh as i32, "{what}");
        let inside = |r: Rect| r.x >= card.x && r.y >= card.y && r.right() <= card.right() && r.bottom() <= card.bottom();
        let pick = |f: &dyn Fn(&HitAction) -> bool| -> Vec<Rect> {
            st.hits.iter().filter(|h| f(&h.action)).map(|h| h.rect).collect()
        };
        let mut pills = pick(&|a| matches!(a, HitAction::StepPill(_)));
        let on_step = step < STEPS.len();
        if on_step {
            assert_eq!(pills.len(), st.visible_steps().len(), "{what}: one pill per step");
            if online {
                assert_eq!(pills.len(), 3, "{what}");
            }
        }
        let skip_setup = pick(&|a| *a == HitAction::SkipSetup);
        pills.sort_by_key(|r| r.x);
        for (i, p) in pills.iter().enumerate() {
            assert!(inside(*p), "{what}: pill {i} {p:?} clipped by the card {card:?}");
            if let Some(n) = pills.get(i + 1) {
                assert!(p.right() < n.x, "{what}: pills {i} and {} overlap", i + 1);
            }
            for sk in &skip_setup {
                assert!(p.right() <= sk.x, "{what}: pill {i} runs into Skip setup");
            }
        }
        for sk in &skip_setup {
            assert!(inside(*sk), "{what}: Skip setup clipped");
        }
        let footer: Vec<(HitAction, Rect)> = st
            .hits
            .iter()
            .filter(|h| {
                matches!(
                    h.action,
                    HitAction::Back | HitAction::SkipStep | HitAction::Next | HitAction::ShowPlan | HitAction::ShowAtStartupCheck
                )
            })
            .map(|h| (h.action.clone(), h.rect))
            .collect();
        assert_eq!(footer.len(), if on_step { 5 } else { 2 }, "{what}: {footer:?}");
        for (i, (a, r)) in footer.iter().enumerate() {
            assert!(inside(*r), "{what}: {a:?} {r:?} clipped by the card {card:?}");
            for (b, q) in &footer[i + 1..] {
                assert!(r.intersect(*q).is_none(), "{what}: {a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn header_pills_and_footer_buttons_fit_laptops_and_4k() {
        for (sw, sh, s) in [(1366, 768, 1.0), (1920, 1080, 1.25), (1280, 800, 1.0), (3840, 2160, 2.0)] {
            for step in [IDX_SYS, IDX_LOOK, IDX_EXTRAS, IDX_DONE] {
                check_chrome(sw, sh, s, step, true);
            }
            // Offline: four pills (Internet first) still fit.
            check_chrome(sw, sh, s, IDX_NET, false);
        }
        // The smallest standalone window.
        for s in [1.0, 1.25, 2.0] {
            let (w, h) = ((layout::MIN_W * s).round() as u32, (layout::MIN_H * s).round() as u32);
            check_chrome(w, h, s, IDX_NET, false);
            check_chrome(w, h, s, IDX_EXTRAS, true);
        }
    }

    #[test]
    fn display_page_fits_three_calm_cards_without_clutter() {
        let Some(mut text) = TextEngine::new(None) else {
            eprintln!("no fonts: Display & Power check skipped");
            return;
        };
        for (sw, sh, s) in [(1366, 768, 1.0), (1920, 1080, 1.25), (1280, 800, 1.0), (3840, 2160, 2.0)] {
            let mut st = online_wizard(IDX_SYS);
            st.scale = s;
            st.sys_state = Some(SystemState {
                display: Some(system_setup::DisplayInfo {
                    output: "eDP-1".into(),
                    width: 1920,
                    height: 1080,
                    rate: 60.0,
                    rates: vec![144.0, 60.0],
                }),
                scale_percent: 125,
                laptop: true,
                scroll_lines: 3,
                sinks: vec![system_setup::AudioSink { name: "a".into(), description: "Speakers".into() }],
                ..Default::default()
            });
            st.ready_sys = true;
            let mut surf = ShmSurface::new_offscreen(sw, sh);
            let mut seen: Vec<(HitAction, Rect)> = Vec::new();
            let mut sc = 0;
            loop {
                st.body_scroll[IDX_SYS] = sc;
                render_wizard(&mut st, &mut surf, &mut text);
                for h in &st.hits {
                    if !st.body_clip.contains(h.rect.x, h.rect.y) {
                        continue;
                    }
                    let r = Rect::new(h.rect.x, h.rect.y + sc, h.rect.w, h.rect.h);
                    if !seen.iter().any(|(a, _)| *a == h.action) {
                        seen.push((h.action.clone(), r));
                    }
                }
                let max_sc = st.body_max_scroll[IDX_SYS];
                if sc >= max_sc {
                    break;
                }
                sc = (sc + (40.0 * s) as i32).min(max_sc);
            }
            let what = format!("{sw}x{sh}@{s}");
            assert_eq!(st.body_max_scroll[IDX_SYS], 0, "{what}: 3 calm cards fit cleanly without scrollbar");
            assert!(seen.iter().any(|(a, _)| *a == HitAction::SysCombo(SysCombo::Rate)), "{what}: Refresh rate dropdown");
            assert_eq!(seen.iter().filter(|(a, _)| matches!(a, HitAction::SysScale(_))).count(), 5, "{what}: 5 scale presets");
            assert_eq!(seen.iter().filter(|(a, _)| matches!(a, HitAction::SysPreset(_))).count(), 2, "{what}: Always On + Balanced presets only");
            assert!(seen.iter().any(|(a, _)| *a == HitAction::SysCombo(SysCombo::Sink)), "{what}: Sound output dropdown");
            assert!(!seen.iter().any(|(a, _)| matches!(a, HitAction::PickLocale(_))), "{what}: no duplicated language pills on Step 1");
            assert!(!seen.iter().any(|(a, _)| matches!(a, HitAction::PickThemePreset(_))), "{what}: no duplicated themes on Step 1");
            let right = st.body_clip.right();
            for (a, r) in &seen {
                assert!(r.right() <= right, "{what}: {a:?} {r:?} runs past the page edge {right}");
            }
            for (i, (a, r)) in seen.iter().enumerate() {
                for (b, q) in &seen[i + 1..] {
                    assert!(r.intersect(*q).is_none(), "{what}: {a:?} overlaps {b:?}");
                }
            }
        }
    }

    #[test]
    fn showcase_theme_presets_repaint_cozy_warm_and_dark_surfaces() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut st = online_wizard(IDX_LOOK);
        st.gate_text = Some("read-only test".into());
        st.ready_look = true;

        let mut surf = ShmSurface::new_offscreen(1920, 1080);
        render_wizard(&mut st, &mut surf, &mut text);

        // Hero keeps the single top-right language modal trigger; Step 2 has 5 Signature Themes and 5 Showcase wallpapers
        assert!(st.hits.iter().any(|h| h.action == HitAction::OpenLangModal));
        assert_eq!(
            st.hits.iter().filter(|h| matches!(h.action, HitAction::PickThemePreset(_))).count(),
            5
        );
        assert_eq!(
            st.hits.iter().filter(|h| matches!(h.action, HitAction::PickShowcaseWallpaper(_))).count(),
            5
        );

        // Click Warm Cream -> immediate Cozy Warm repaint with light cream paper card + backdrop
        apply_pick_theme_preset(&mut st, "warm-cream", None, None);
        assert!(st.light);
        assert_eq!(st.active_preset_id.as_deref(), Some("warm-cream"));
        let pal = st.palette();
        assert_eq!(pal.stage, (0xfa, 0xf5, 0xeb));
        assert_eq!(pal.card, (0xff, 0xfd, 0xf8));
        assert_eq!(pal.accent, (0xc8, 0x5a, 0x32));

        render_wizard(&mut st, &mut surf, &mut text);
        let card = wizard_card_rect(1920, 1080, 1.0);
        let pix = surf.pixels();
        // Sample right-margin interior pixel of card (should match Warm Cream #fffdf8, NOT white #ffffff)
        let cx = (card.right() - 12) as usize;
        let cy = (card.y + 120) as usize;
        let o = (cy * 1920 + cx) * 4;
        assert_eq!((pix[o + 2], pix[o + 1], pix[o]), (0xff, 0xfd, 0xf8), "rendered Cozy Warm card surface");

        // Click Sakura Pastel -> immediate Soft Pastel repaint (#fdf5f7 stage, #ffffff card)
        apply_pick_theme_preset(&mut st, "sakura-pastel", None, None);
        let pal_s = st.palette();
        assert_eq!(pal_s.stage, (0xfd, 0xf5, 0xf7));
        assert_eq!(st.current_showcase_wallpaper_id(), Some("sakura-night"));

        // Click Midnight Neon -> dark obsidian-indigo surfaces
        apply_pick_theme_preset(&mut st, "midnight-neon", None, None);
        assert!(!st.light);
        assert_eq!(st.palette().card, (0x13, 0x15, 0x28));
        assert_eq!(st.current_live_wallpaper_id(), "aurora-silk");
    }

    #[test]
    fn showcase_50_language_modal_displays_all_50_and_translates_ui() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut st = online_wizard(IDX_SYS);
        st.gate_text = Some("read-only test".into());
        st.lang_modal = Some(LangModalState {
            search: String::new(),
            search_edit: LineEditState::default(),
            search_rect: Rect::default(),
            scroll_y: 0,
            max_scroll: 0,
            scrollbar: None,
        });
        let mut surf = ShmSurface::new_offscreen(1920, 1080);

        let mut found_codes = std::collections::HashSet::new();
        let mut sc = 0;
        loop {
            st.lang_modal.as_mut().unwrap().scroll_y = sc;
            render_wizard(&mut st, &mut surf, &mut text);
            for h in &st.hits {
                if let HitAction::PickLocale(ref code) = h.action {
                    found_codes.insert(code.clone());
                }
            }
            let max_sc = st.lang_modal.as_ref().unwrap().max_scroll;
            if sc >= max_sc {
                break;
            }
            sc = (sc + 120).min(max_sc);
        }
        assert_eq!(found_codes.len(), 111, "modal must render all 111 global languages");
        assert!(found_codes.iter().all(|c| !c.to_ascii_lowercase().starts_with("ru")));

        // Search filter inside modal matches Ukrainian and rejects Russian
        st.lang_modal.as_mut().unwrap().search = "Українська".into();
        st.lang_modal.as_mut().unwrap().scroll_y = 0;
        render_wizard(&mut st, &mut surf, &mut text);
        let matches: Vec<String> = st
            .hits
            .iter()
            .filter_map(|h| match &h.action {
                HitAction::PickLocale(c) => Some(c.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(matches, vec!["uk".to_string()]);

        // Picking Ukrainian closes modal and immediately translates Welcome chrome cleanly
        apply_pick_locale(&mut st, "uk");
        assert!(st.lang_modal.is_none());
        assert_eq!(st.active_locale, "uk");
        assert_eq!(lang::tr(&st.active_locale, MsgKey::WelcomeToNfua), "Ласкаво просимо до NFUA OS");
        check_chrome(1920, 1080, 1.0, IDX_SYS, true);
    }

    #[test]
    fn look_page_renders_5_signature_themes_and_5_showcase_wallpapers() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        for (sw, sh, s) in [(1920, 1080, 1.0), (3840, 2160, 2.0), (1366, 768, 1.0)] {
            let mut st = dummy_wizard(IDX_LOOK);
            st.gate_text = Some("read-only test".into());
            st.scale = s;
            let mut surf = ShmSurface::new_offscreen(sw, sh);

            let mut seen: Vec<(HitAction, Rect)> = Vec::new();
            let mut sc = 0;
            loop {
                st.body_scroll[IDX_LOOK] = sc;
                render_wizard(&mut st, &mut surf, &mut text);
                for h in &st.hits {
                    if !st.body_clip.contains(h.rect.x, h.rect.y) {
                        continue;
                    }
                    let r = Rect::new(h.rect.x, h.rect.y + sc, h.rect.w, h.rect.h);
                    if !seen.iter().any(|(a, _)| *a == h.action) {
                        seen.push((h.action.clone(), r));
                    }
                }
                let max_sc = st.body_max_scroll[IDX_LOOK];
                if sc >= max_sc {
                    break;
                }
                sc = (sc + (40.0 * s) as i32).min(max_sc);
            }
            let themes: Vec<&Rect> = seen
                .iter()
                .filter_map(|(a, r)| matches!(a, HitAction::PickThemePreset(_)).then_some(r))
                .collect();
            let showcase: Vec<&Rect> = seen
                .iter()
                .filter_map(|(a, r)| matches!(a, HitAction::PickShowcaseWallpaper(_)).then_some(r))
                .collect();
            assert_eq!(themes.len(), 5, "{sw}x{sh}@{s}: expected 5 signature themes");
            assert_eq!(showcase.len(), 5, "{sw}x{sh}@{s}: expected all 5 showcase 4K wallpapers");

            let right = st.body_clip.right();
            for (i, (a, r)) in seen.iter().enumerate() {
                assert!(r.right() <= right, "{sw}x{sh}@{s}: {a:?} exceeds clip right");
                for (b, q) in &seen[i + 1..] {
                    assert!(r.intersect(*q).is_none(), "{sw}x{sh}@{s}: {a:?} overlaps {b:?}");
                }
            }
        }
    }

    #[test]
    fn showcase_wallpaper_pills_update_preview_state() {
        let mut st = online_wizard(IDX_LOOK);
        st.gate_text = Some("read-only test".into());
        for (id, expected_live) in [
            ("aurora-borealis", "aurora-silk"),
            ("twilight-comets", "twilight-comets"),
            ("midnight-rain", "midnight-rain"),
            ("sakura-night", "sakura-night"),
            ("crimson-chevron", "off"),
        ] {
            apply_pick_showcase_wallpaper(&mut st, id, None, None);
            assert_eq!(st.current_showcase_wallpaper_id(), Some(id));
            assert_eq!(st.current_live_wallpaper_id(), expected_live);
        }
    }

    #[test]
    fn look_note_reserves_constant_slot_without_shifting_controls() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut st = dummy_wizard(IDX_LOOK);
        st.gate_text = Some("read-only test".into());
        st.scale = 1.0;
        let mut surf = ShmSurface::new_offscreen(1400, 960);

        st.look_note = None;
        render_wizard(&mut st, &mut surf, &mut text);
        let y_before = st
            .hits
            .iter()
            .find(|h| h.action == HitAction::LookMode("dark".into()))
            .map(|h| h.rect.y)
            .expect("LookMode dark hit before note");

        st.look_note = Some(("Applied Aurora Borealis live wallpaper.".into(), "good".into()));
        render_wizard(&mut st, &mut surf, &mut text);
        let y_after = st
            .hits
            .iter()
            .find(|h| h.action == HitAction::LookMode("dark".into()))
            .map(|h| h.rect.y)
            .expect("LookMode dark hit after note");

        assert_eq!(
            y_before, y_after,
            "toggling look_note must not shift controls under the cursor"
        );
    }

    #[test]
    fn ux_bundle_welcome_batch_cta_wifi_scroll_labels_and_kb_note() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut surf = ShmSurface::new_offscreen(1400, 960);

        // 1. Non-English Apps step title + zero Skip setup vs Skip this step collision
        for loc in ["en", "uk", "de", "fr", "es", "ja", "ar"] {
            let step_lbl = localized_step_title(loc, IDX_EXTRAS);
            assert!(!step_lbl.is_empty(), "{loc}: IDX_EXTRAS title must not be empty");
            assert_eq!(step_lbl, i18n::tr_locale(loc, "Apps"));
            let skip_setup = localized_skip_setup(loc);
            let (skip_mid, _) = localized_skip_step_pair(loc, false);
            let (skip_final, _) = localized_skip_step_pair(loc, true);
            assert_ne!(skip_setup, skip_mid, "{loc}: Skip setup must not collide with Skip this step");
            assert_ne!(skip_setup, skip_final, "{loc}: Skip setup must not collide with final step skip");
        }
        assert_eq!(localized_skip_step_pair("en", true).0, "Skip apps & Finish");
        assert!(skip_setup_body(false).contains("Nothing is changed"));
        assert!(skip_setup_body(true).contains("already applied live are kept"));

        // 2. Wi-Fi network list scrolls beyond 4 networks & renders Show/Hide password toggle
        let mut st = dummy_wizard(IDX_NET);
        st.scale = 1.0;
        st.net_state = Some(NetworkState {
            available: true,
            online: Some(false),
            state: "disconnected".into(),
            connectivity: "none".into(),
            wifi_available: true,
            wifi_enabled: true,
            networks: (0..8)
                .map(|i| network::WifiNetwork {
                    ssid: format!("Network-{i}"),
                    security: "WPA2".into(),
                    signal: 90 - i * 5,
                    in_use: false,
                })
                .collect(),
            network_app: true,
            error: None,
        });
        st.net_selected_idx = Some(0);
        render_wizard(&mut st, &mut surf, &mut text);
        assert!(st.net_list_max_scroll > 0, "8 Wi-Fi networks must make list scrollable");
        assert!(
            st.hits.iter().any(|h| h.action == HitAction::NetTogglePassVis && h.enabled),
            "Show/Hide password toggle must be enabled for secured network"
        );
        // Interactive Wi-Fi list scrollbar: thumb drag (incl. off-track) + track click jump
        let net_sb = st.net_list_scrollbar.expect("Wi-Fi list VScrollbar populated");
        assert!(try_press_scrollbar(&mut st, net_sb.track_x + 1, net_sb.thumb_y + 2));
        assert!(matches!(st.dragging_sb, Some(ScrollDrag::NetList(_))));
        assert!(apply_scrollbar_drag(&mut st, net_sb.track_y + net_sb.track_h + 40));
        assert_eq!(st.net_list_scroll, st.net_list_max_scroll);
        assert!(apply_scrollbar_drag(&mut st, net_sb.track_y - 40));
        assert_eq!(st.net_list_scroll, 0);
        st.dragging_sb = None;
        // Track click below thumb jumps down directly
        assert!(try_press_scrollbar(&mut st, net_sb.hit_x + 1, net_sb.track_y + net_sb.track_h - 2));
        assert!(st.net_list_scroll > 0);
        st.dragging_sb = None;

        // Scrolling down reveals network #7
        st.net_list_scroll = st.net_list_max_scroll;
        render_wizard(&mut st, &mut surf, &mut text);
        assert!(st.hits.iter().any(|h| h.action == HitAction::NetRow(7)), "scrolled list must reach row 7");

        // 3. Done page with 3 queued starter apps renders a single batch CTA (no duplicate per-app buttons)
        let mut st_done = dummy_wizard(IDX_DONE);
        st_done.scale = 1.0;
        st_done.result = Some(json!({
            "parts": {
                "extras": {
                    "ok": true,
                    "launched_entry": "steam",
                    "launched_entries": ["steam", "discord", "classic-web-fonts"],
                    "apps": [
                        { "id": "steam", "title": "Steam", "source": "Archive" },
                        { "id": "discord", "title": "Discord", "source": "Official .deb" },
                        { "id": "classic-web-fonts", "title": "Classic Web Fonts", "source": "Recommended" }
                    ]
                }
            }
        }));
        render_wizard(&mut st_done, &mut surf, &mut text);
        let batch_hits: Vec<_> = st_done
            .hits
            .iter()
            .filter(|h| matches!(h.action, HitAction::DoneOpenAllEntries(_)))
            .collect();
        assert_eq!(batch_hits.len(), 1, "expected single batch CTA for 3 starter apps");
        assert!(
            !st_done.hits.iter().any(|h| matches!(h.action, HitAction::DoneOpenEntry(_, _))),
            "batch Done view should show one clear batch CTA instead of 3 duplicate buttons"
        );

        // 4. Optical vertical and horizontal centering in buttons & segmented pills (|top_gap - bot_gap| <= 1 px)
        for s in [1.0f32, 2.0f32] {
            let pal = Palette::for_mode(false, None);
            let mut bsurf = ShmSurface::new_offscreen((320.0 * s) as u32, (80.0 * s) as u32);
            let (bw, bh) = (bsurf.width() as i32, bsurf.height() as i32);
            fill_rect_clipped(&mut bsurf, Rect::new(0, 0, bw, bh), pal.card, None);
            let br = Rect::new((20.0 * s) as i32, (20.0 * s) as i32, (120.0 * s) as i32, (34.0 * s) as i32);
            draw_button(&mut bsurf, &mut text, br, "Next", true, true, false, &pal, s, None);
            let mut min_y = i32::MAX;
            let mut max_y = i32::MIN;
            let mut min_x = i32::MAX;
            let mut max_x = i32::MIN;
            let pix = bsurf.pixels();
            let stride = bsurf.width() as usize;
            for py in (br.y + 4)..(br.bottom() - 4) {
                for px_i in (br.x + 4)..(br.right() - 4) {
                    let o = (py as usize * stride + px_i as usize) * 4;
                    let (b, g, r) = (pix[o], pix[o + 1], pix[o + 2]);
                    if r.abs_diff(pal.accent.0) > 25 || g.abs_diff(pal.accent.1) > 25 || b.abs_diff(pal.accent.2) > 25 {
                        min_y = min_y.min(py);
                        max_y = max_y.max(py);
                        min_x = min_x.min(px_i);
                        max_x = max_x.max(px_i);
                    }
                }
            }
            assert!(min_y <= max_y, "rendered text glyph ink inside button at {s}x");
            let top_gap = min_y - br.y;
            let bot_gap = (br.bottom() - 1) - max_y;
            let left_gap = min_x - br.x;
            let right_gap = (br.right() - 1) - max_x;
            assert!((top_gap - bot_gap).abs() <= 1, "vertical optical center {s}x: top={top_gap} bot={bot_gap}");
            assert!((left_gap - right_gap).abs() <= 1, "horizontal optical center {s}x: left={left_gap} right={right_gap}");
        }
    }

    #[test]
    fn test_welcome_line_edit_mouse_masked_dots_and_numpad_ukrainian() {
        let mut eng = TextEngine::new(None).expect("UI font");
        let t0 = Instant::now();

        // 1. Visible language search: click, drag, Shift+click, 2x word (Ukrainian), 3x all
        let mut q = String::from("Українська uk");
        let mut ed = LineEditState::default();
        let x4 = eng.measure_width(&q[..LineEditState::byte_idx(&q, 4)], 12.0, 2.0, FontRole::UiRegular);
        let x10 = eng.measure_width(&q[..LineEditState::byte_idx(&q, 10)], 12.0, 2.0, FontRole::UiRegular);
        ed.mouse_press_x(&q, false, x4, 600, &mut eng, 2.0, false, t0);
        assert_eq!(ed.cursor, 4);
        assert!(ed.mouse_drag_x(&q, false, x10, 600, &mut eng, 2.0));
        assert_eq!(ed.selected_text(&q).as_deref(), Some("їнська"));
        ed.mouse_release();

        // Double-click selects Ukrainian word "Українська"
        let t1 = t0 + Duration::from_millis(600);
        ed.mouse_press_x(&q, false, x4, 600, &mut eng, 2.0, false, t1);
        ed.mouse_press_x(&q, false, x4, 600, &mut eng, 2.0, false, t1 + Duration::from_millis(100));
        assert_eq!(ed.selected_text(&q).as_deref(), Some("Українська"));

        // Triple-click selects all
        ed.mouse_press_x(&q, false, x4, 600, &mut eng, 2.0, false, t1 + Duration::from_millis(200));
        assert_eq!(ed.selected_text(&q).as_deref(), Some("Українська uk"));

        // Typing replaces selection
        assert!(ed.insert_str(&mut q, "Deutsch"));
        assert_eq!(q, "Deutsch");

        // 2. Masked password field measures bullet widths (•), NOT plaintext glyph widths
        let mut pw = String::from("iii WWW");
        let mut ped = LineEditState::default();
        let bullets = LineEditState::display_text(&pw, true);
        let bx3 = eng.measure_width(
            &bullets[..LineEditState::byte_idx(&bullets, 3)],
            12.0,
            2.0,
            FontRole::UiRegular,
        );
        let bx6 = eng.measure_width(
            &bullets[..LineEditState::byte_idx(&bullets, 6)],
            12.0,
            2.0,
            FontRole::UiRegular,
        );
        ped.mouse_press_x(&pw, true, bx3, 600, &mut eng, 2.0, false, t0);
        assert_eq!(ped.cursor, 3);
        assert!(ped.mouse_drag_x(&pw, true, bx6, 600, &mut eng, 2.0));
        assert_eq!(ped.selected_text(&pw).as_deref(), Some(" WW"));
        ped.mouse_release();

        // Double-click on masked password selects entire field (never reveals word boundaries)
        let t2 = t0 + Duration::from_millis(1200);
        ped.mouse_press_x(&pw, true, bx3, 600, &mut eng, 2.0, false, t2);
        ped.mouse_press_x(&pw, true, bx3, 600, &mut eng, 2.0, false, t2 + Duration::from_millis(100));
        assert_eq!(ped.selected_text(&pw).as_deref(), Some("iii WWW"));
        assert!(ped.backspace(&mut pw));
        assert!(pw.is_empty());

        // 3. NumLock keypad via CoreKeymap
        let tk = TypedKeys::from_parts(87, 4, vec![0xff9c, 0xffb1, 0, 0]);
        assert_eq!(tk.decode(87, 0), None);
        assert_eq!(tk.decode(87, xkb::STATE_MOD2), Some('1'));
    }

    #[test]
    fn step3_apple_minimal_two_cards_zero_scroll_and_clean_chrome() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut browsers = starter::default_browsers();
        for b in &mut browsers {
            b.installed = b.id == "chrome";
        }
        let starter_fixture = StarterState {
            available: true,
            packs: starter::default_packs(),
            browsers,
            categories: Vec::new(),
            can_set_default: true,
            can_pin: true,
            error: None,
        };

        for (sw, sh, s) in [
            (1366, 768, 1.0),
            (1280, 800, 1.0),
            (1280, 800, 1.5),
            (1920, 1080, 1.25),
            (1920, 1080, 1.5),
            (2560, 1440, 1.75),
            (3840, 2160, 2.0),
        ] {
            for loc in ["en", "uk"] {
                for upd in [
                    Some(UpdateCheck::NotInstalled),
                    Some(UpdateCheck::UpToDate {
                        installed: std::collections::BTreeMap::new(),
                    }),
                    Some(UpdateCheck::Available {
                        items: vec![os_update::UpdateItem {
                            package: "nfua-shell-rs".into(),
                            installed: "1.0".into(),
                            latest: "1.1".into(),
                            size: 12_500_000,
                        }],
                        size: 12_500_000,
                    }),
                ] {
                    let mut st = online_wizard(IDX_EXTRAS);
                    st.gate_text = Some("read-only test".into());
                    st.scale = s;
                    st.active_locale = loc.into();
                    st.starter_state = Some(starter_fixture.clone());
                    st.ready_extras = true;
                    st.upd_check = upd.clone();

                    let mut surf = ShmSurface::new_offscreen(sw, sh);
                    render_wizard(&mut st, &mut surf, &mut text);

                    let what = format!("{sw}x{sh}@{s} loc={loc} upd={:?}", upd.as_ref().map(UpdateCheck::headline));
                    assert_eq!(st.body_max_scroll[IDX_EXTRAS], 0, "{what}: Step 3 must fit without a scrollbar");
                    assert!(st.body_scrollbar.is_none(), "{what}: Step 3 must show zero scrollbar");

                    let browser_hits: Vec<String> = st
                        .hits
                        .iter()
                        .filter_map(|h| match &h.action {
                            HitAction::ExPickBrowser(id) => Some(id.clone()),
                            _ => None,
                        })
                        .collect();
                    assert_eq!(browser_hits, vec!["chrome", "firefox", "brave"], "{what}");

                    let pin_hit = st
                        .hits
                        .iter()
                        .find(|h| h.action == HitAction::ExBrowserDefaultPin)
                        .expect("ExBrowserDefaultPin hit");
                    assert!(!pin_hit.enabled, "{what}: toggle disabled until browser picked");

                    assert!(
                        st.hits.iter().any(|h| h.action == HitAction::ExOpenStore && h.enabled),
                        "{what}: Open NFUA Store CTA present"
                    );
                    assert!(
                        st.hits.iter().any(|h| h.action == HitAction::ExToggleStoreOnFinish && h.enabled),
                        "{what}: Open NFUA Store after Finish toggle present"
                    );

                    let has_upd_toggle = st.hits.iter().any(|h| h.action == HitAction::UpdToggle);
                    assert_eq!(
                        has_upd_toggle,
                        matches!(upd, Some(UpdateCheck::Available { .. })),
                        "{what}: UpdToggle shown only when update is available"
                    );

                    // No body hit extends outside body_clip or overlaps another body hit.
                    let body_hits: Vec<&HitRegion> = st
                        .hits
                        .iter()
                        .filter(|h| {
                            matches!(
                                h.action,
                                HitAction::ExPickBrowser(_)
                                    | HitAction::ExBrowserDefaultPin
                                    | HitAction::ExOpenStore
                                    | HitAction::ExToggleStoreOnFinish
                                    | HitAction::ExOpenWifi
                                    | HitAction::UpdToggle
                            )
                        })
                        .collect();
                    for (i, h) in body_hits.iter().enumerate() {
                        assert!(
                            h.rect.x >= st.body_clip.x
                                && h.rect.y >= st.body_clip.y
                                && h.rect.right() <= st.body_clip.right()
                                && h.rect.bottom() <= st.body_clip.bottom(),
                            "{what}: {:?} clipped by body_clip {:?}",
                            h.action,
                            st.body_clip
                        );
                        for other in &body_hits[i + 1..] {
                            assert!(
                                h.rect.intersect(other.rect).is_none(),
                                "{what}: {:?} overlaps {:?}",
                                h.action,
                                other.action
                            );
                        }
                    }
                }
            }
        }

        // Choosing a browser + toggling "Open NFUA Store after Finish" feeds into Choice and finish::plan/text.
        let mut st = online_wizard(IDX_EXTRAS);
        st.chosen_browser = Some("firefox".into());
        st.browser_default_pin = true;
        st.open_store_on_finish = true;
        let ch = st.choice();
        assert!(ch.extras.is_none());
        assert!(ch.apps.is_none());
        assert!(ch.open_store);
        assert_eq!(ch.browser.as_ref().map(|b| (b.id.as_str(), b.set_default, b.pin)), Some(("firefox", true, true)));
        let plan = finish::plan(&ch).unwrap();
        assert_eq!(plan["parts"]["extras"]["open_store"], json!(true));
        let lines = finish::text(&plan);
        assert!(lines.iter().any(|l| l.contains("NFUA Store")), "{lines:?}");
    }

    #[test]
    fn look_page_fills_viewport_without_dead_void_or_overflow() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        for (sw, sh, s) in [
            (1920, 1080, 1.0),
            (1920, 1080, 1.25),
            (3840, 2160, 2.0),
            (1366, 768, 1.0),
        ] {
            let mut st = online_wizard(IDX_LOOK);
            st.scale = s;
            st.offline_backdrop = true;
            st.ready_look = true;
            let mut surf = ShmSurface::new_offscreen(sw, sh);
            render_wizard(&mut st, &mut surf, &mut text);

            let what = format!("{sw}x{sh}@{s}");
            assert_eq!(st.body_max_scroll[IDX_LOOK], 0, "{what}: Look & Style must fit with zero scrollbar");
            assert!(st.body_scrollbar.is_none(), "{what}: no scrollbar");

            let max_bot = st
                .hits
                .iter()
                .filter(|h| matches!(h.action, HitAction::PickShowcaseWallpaper(_)))
                .map(|h| h.rect.bottom())
                .max()
                .expect("showcase hits");
            let used_h = max_bot - st.body_clip.y;
            let fill_pct = (used_h as f32 / st.body_clip.h.max(1) as f32) * 100.0;
            assert!(
                fill_pct >= 70.0 && used_h <= st.body_clip.h,
                "{what}: Look & Style fill {fill_pct:.1}% ({used_h}/{}) must be >= 70% with zero overflow",
                st.body_clip.h
            );

            let mode_h = st
                .hits
                .iter()
                .find(|h| matches!(h.action, HitAction::LookMode(_)))
                .map(|h| h.rect.h as f32 / s)
                .unwrap_or(0.0);
            let theme_h = st
                .hits
                .iter()
                .find(|h| matches!(h.action, HitAction::PickThemePreset(_)))
                .map(|h| h.rect.h as f32 / s)
                .unwrap_or(0.0);
            let sc_h = st
                .hits
                .iter()
                .find(|h| matches!(h.action, HitAction::PickShowcaseWallpaper(_)))
                .map(|h| h.rect.h as f32 / s)
                .unwrap_or(0.0);
            if sh >= 1080 {
                assert!(mode_h >= 116.0, "{what}: mode tile_h={mode_h} should not be squished");
                assert!(theme_h >= 102.0, "{what}: theme card_h={theme_h} should not be squished");
                assert!(sc_h >= 116.0, "{what}: showcase sc_h={sc_h} should not be squished");
            }
        }
    }

    #[test]
    fn showcase_wallpaper_thumbnails_have_rich_multi_tone_artwork() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let sw = 3840u32;
        let sh = 2160u32;
        let s = 2.0f32;
        let mut st = online_wizard(IDX_LOOK);
        st.scale = s;
        st.offline_backdrop = true;
        st.wp_list.clear();
        st.ready_look = true;
        let mut surf = ShmSurface::new_offscreen(sw, sh);
        render_wizard(&mut st, &mut surf, &mut text);

        let cards: Vec<(String, Rect)> = st
            .hits
            .iter()
            .filter_map(|h| match &h.action {
                HitAction::PickShowcaseWallpaper(id) => Some((id.clone(), h.rect)),
                _ => None,
            })
            .collect();
        assert_eq!(cards.len(), 5);

        let pix = surf.pixels();
        let stride = sw as usize * 4;
        for (id, r) in cards {
            let x0 = r.x + 18;
            let x1 = r.right() - 18;
            let y0 = r.y + 16;
            let y1 = r.bottom() - 56;
            let mut distinct = std::collections::HashSet::new();
            let mut min_luma = 255u8;
            let mut max_luma = 0u8;
            let mut max_red = 0u8;
            for py in (y0..y1).step_by(2) {
                for px in (x0..x1).step_by(2) {
                    let o = py as usize * stride + px as usize * 4;
                    let (b, g, red) = (pix[o], pix[o + 1], pix[o + 2]);
                    let q = ((red >> 3) as u16) << 10 | ((g >> 3) as u16) << 5 | (b >> 3) as u16;
                    distinct.insert(q);
                    let luma = ((red as u32 * 54 + g as u32 * 183 + b as u32 * 19) >> 8) as u8;
                    min_luma = min_luma.min(luma);
                    max_luma = max_luma.max(luma);
                    max_red = max_red.max(red);
                }
            }
            assert!(
                distinct.len() >= 18,
                "{id}: thumbnail looks flat/placeholder (only {} quantized tones)",
                distinct.len()
            );
            assert!(
                max_luma.saturating_sub(min_luma) >= 45,
                "{id}: thumbnail lacks tonal contrast (luma {min_luma}..{max_luma})"
            );
            if id == "crimson-chevron" {
                assert!(max_red >= 130, "crimson-chevron missing bright crimson rim (max_red={max_red})");
            }
        }
    }
}
