//! Full interactive native X11 Welcome Wizard using `nfua-common-rs`
//! (`ShmSurface`, `TextEngine`, `window_geom`, `CursorManager`, `WheelCoalescer`, `dialogs`).

use crate::draw::{
    blit_image_cover, draw_checkbox, draw_folder_style_tile, draw_line, draw_mode_tile,
    draw_modern_card, draw_showcase_backdrop, draw_step_hero_icon, draw_swatch, draw_text_clipped,
    draw_theme_chip, draw_theme_preset_card, draw_toggle_row, draw_wallpaper_card,
    fill_rect_clipped, fill_round_rect, is_fully_inside, measure_theme_chip_width, wrap_lines,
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
use crate::safety::{self, APP, DISPLAY_NAME, OS_NAME};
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
    ("extras", "Apps & Updates"),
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
    JumpToStep(usize),
    PickShowcaseWallpaper(String),
    GpuOpenDevmgr,
    GpuShowGuide,
    NetRow(usize),
    NetPassInput,
    NetTogglePassVis,
    NetConnect,
    NetRefresh,
    NetOpenSettings,
    /// Layout & Style control 1: taskbar `alignment` (`left` / `center`).
    LookTaskbarAlign(String),
    /// Layout & Style control 2: window `corner_radius` (0 / 4 / 8 / 12).
    LookCorner(i32),
    /// Layout & Style control 3: shell `ui_style` (`classic` / `modern`).
    LookUiStyle(String),
    /// Layout & Style control 4: Start menu `layout` (`classic` / `modern`).
    LookStartMenu(String),
    LookMode(String),
    LookAccent(String),
    LookAccentSurfaces,
    LookFolder(String),
    LookWallpaper(String),
    LookLiveWallpaper(String),
    ExOpenWifi,
    ExOpenNetSettings,
    ExTogglePack(String),
    ExPickBrowser(String),
    ExBrowserDefaultPin,
    ExToggleApp(String),
    ExToggleExtra(String),
    ExOpenImport,
    SysPickMaxRate,
    SysCombo(SysCombo),
    SysComboItem(usize),
    SysScale(u32),
    SysPreset(String),
    SysScroll(u32),
    SysCursor(u32),
    SysNumlock,
    /// Opens the Keyboard layouts page of Settings (layouts come from the installer).
    SysKeyboardLayouts,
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
    ScreenOff,
    Sleep,
    Lock,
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
    sys_scroll: Option<u32>,
    sys_cursor: Option<u32>,
    sys_numlock: Option<bool>,
    sys_sink: Option<String>,
    sys_combo: Option<SysCombo>,
    sys_combo_rect: Rect,
    sys_kb_note: Option<(String, String)>,
    sys_note: Option<(String, String)>,

    // NFUA OS update card
    upd_check: Option<UpdateCheck>,
    /// Start a check at the next loop pass (set when the network comes up).
    upd_request: bool,
    upd_enabled: bool,

    // Look & Style
    look_state: Option<LookState>,
    chosen_ui_style: Option<String>,
    /// Result of the last Layout & Style click (text, `good` / `warn` / `dim`).
    look_note: Option<(String, String)>,
    chosen_taskbar_alignment: Option<String>,
    chosen_startmenu_layout: Option<String>,
    chosen_mode: Option<String>,
    chosen_accent: Option<String>,
    chosen_accent_surfaces: bool,
    chosen_folder_icons: Option<String>,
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

    // Apps & Extras
    extras_state: Option<ExtrasState>,
    starter_state: Option<StarterState>,
    checked_extras: HashSet<String>,
    checked_apps: HashSet<String>,
    chosen_browser: Option<String>,
    browser_default_pin: bool,
    import_available: bool,
    import_note: Option<String>,
    import_last: Option<Value>,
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
            sys_scroll: None,
            sys_cursor: None,
            sys_numlock: None,
            sys_sink: None,
            sys_combo: None,
            sys_combo_rect: Rect::default(),
            sys_kb_note: None,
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
            chosen_folder_icons: None,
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
            checked_extras: HashSet::new(),
            checked_apps: HashSet::new(),
            chosen_browser: None,
            browser_default_pin: false,
            import_available: extras::import_available(),
            import_note: None,
            import_last: None,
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

    /// The cursor size (24/32/48) shown as picked: the user's pick, else the saved one.
    fn sys_cursor_now(&self) -> Option<u32> {
        self.sys_cursor.or_else(|| {
            let st = self.sys_state.as_ref()?;
            system_setup::cursor_logical_from(st.cursor_size, st.scale_percent)
        })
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
        c.scroll_lines = self.sys_scroll.filter(|n| *n != st.scroll_lines);
        c.cursor_size = self.sys_cursor.filter(|n| {
            system_setup::cursor_logical_from(st.cursor_size, st.scale_percent) != Some(*n)
        });
        // A scale change moves the pixel size of the pointer too: keep the picked size.
        if c.cursor_size.is_none() && c.scale.is_some() {
            c.cursor_size = system_setup::cursor_logical_from(st.cursor_size, st.scale_percent);
        }
        c.numlock = self.sys_numlock.filter(|n| *n != st.numlock);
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

    fn current_folder_id(&self) -> &str {
        if let Some(ref f) = self.chosen_folder_icons {
            return f.as_str();
        }
        if let Some(ref st) = self.look_state {
            if st.folder_icons_available && !st.folder_icons.is_empty() {
                return st.folder_icons.as_str();
            }
            if st.icon_style_available {
                return if st.icon_style == "sharp" {
                    "esports"
                } else {
                    "classic"
                };
            }
        }
        "esports"
    }

    fn current_corner_radius(&self) -> i32 {
        if let Some(r) = self.chosen_corner_radius {
            return r;
        }
        self.look_state.as_ref().map(|s| s.corner_radius).unwrap_or(0)
    }

    fn current_accent_hex(&self) -> String {
        if let Some(ref a) = self.chosen_accent {
            return a.clone();
        }
        if let Some(ref st) = self.look_state {
            if !st.accent.is_empty() {
                return st.accent.to_ascii_lowercase();
            }
        }
        theme::current_theme().accent.to_ascii_lowercase()
    }

    fn current_wallpaper_id(&self) -> &str {
        if let Some(ref wp_path) = self.chosen_wallpaper {
            if let Some(w) = self.wp_list.iter().find(|x| &x.path == wp_path) {
                return w.id.as_str();
            }
        }
        studio::DEFAULT_WALLPAPER_ID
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
        if let Some(ref fid) = self.chosen_folder_icons {
            let want_is = studio::icon_style_for_folder_style(fid);
            let fi_diff = st
                .map(|s| s.folder_icons_available && s.folder_icons != *fid)
                .unwrap_or(false);
            let is_diff = st
                .map(|s| s.icon_style_available && want_is != Some(s.icon_style.as_str()))
                .unwrap_or(false);
            if fi_diff || is_diff {
                c.folder_icons = Some(fid.clone());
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

    fn ex_choice(&self) -> Option<Vec<String>> {
        if self.skipped.contains("extras") || self.checked_extras.is_empty() {
            return None;
        }
        let mut ids: Vec<String> = self.checked_extras.iter().cloned().collect();
        ids.sort();
        Some(ids)
    }

    fn apps_choice(&self) -> Option<Vec<String>> {
        if self.skipped.contains("extras") || self.checked_apps.is_empty() {
            return None;
        }
        let mut ids: Vec<String> = self.checked_apps.iter().cloned().collect();
        ids.sort();
        Some(ids)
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
            extras: self.ex_choice(),
            apps: self.apps_choice(),
            browser: self.browser_choice(),
            system: self.system_choice(),
            os_update: self.os_update_choice(),
        }
    }

    fn is_pack_active(&self, pack_id: &str) -> bool {
        let Some(st) = self.starter_state.as_ref() else {
            return false;
        };
        let Some(pack) = st.packs.iter().find(|p| p.id == pack_id) else {
            return false;
        };
        let targets: Vec<&str> = pack
            .apps
            .iter()
            .filter(|aid| {
                st.categories.iter().any(|c| {
                    c.items
                        .iter()
                        .any(|it| it.id == **aid && !it.installed)
                })
            })
            .map(String::as_str)
            .collect();
        !targets.is_empty() && targets.iter().all(|aid| self.checked_apps.contains(*aid))
    }

    fn toggle_pack(&mut self, pack_id: &str) {
        let Some(st) = self.starter_state.as_ref() else {
            return;
        };
        let Some(pack) = st.packs.iter().find(|p| p.id == pack_id) else {
            return;
        };
        let targets: Vec<String> = pack
            .apps
            .iter()
            .filter(|aid| {
                st.categories
                    .iter()
                    .any(|c| c.items.iter().any(|it| it.id == **aid && !it.installed))
            })
            .cloned()
            .collect();
        let all_on = !targets.is_empty() && targets.iter().all(|a| self.checked_apps.contains(a));
        for aid in targets {
            if all_on {
                self.checked_apps.remove(&aid);
            } else {
                self.checked_apps.insert(aid);
            }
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
                "shown": self.import_available,
                "last": self.import_last,
            },
            "starter": {
                "apps": self.apps_choice().unwrap_or_default(),
                "browser": self.chosen_browser,
                "entry_last": self.entry_last,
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
            "accent": self.current_accent_hex(),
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
/// Tall enough that the Look & Style page (the longest one) fits without scrolling on a
/// 1080-logical-px screen (1080p at 100 %, 4K at 200 %); smaller screens scroll the body.
const CARD_MAX_H: f32 = 1000.0;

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
            let st = starter::now();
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

fn localized_step_title(locale: &str, idx: usize) -> String {
    if locale == "en" {
        return STEPS.get(idx).map(|s| s.1).unwrap_or("").to_string();
    }
    match idx {
        IDX_NET => lang::tr(locale, MsgKey::Network).to_string(),
        IDX_SYS => lang::tr(locale, MsgKey::System).to_string(),
        IDX_LOOK => lang::tr(locale, MsgKey::Themes).to_string(),
        IDX_EXTRAS => format!(
            "{} & {}",
            i18n::tr_locale(locale, "Apps"),
            lang::tr(locale, MsgKey::Updates)
        ),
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
    fill_rounded_rect(surf, card.x, card.y, card.w, card.h, r_win_px, pal.card);
    stroke_rounded_rect(surf, card.x, card.y, card.w, card.h, r_win_px, bw_1, pal.panel_line);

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
        let (_, _, h0_lh) = text.line_metrics(13.0, s, FontRole::UiBold);
        draw_text_clipped(
            surf,
            text,
            hello_str,
            hello_x,
            header.y + (header.h - h0_lh) / 2,
            13.0,
            s,
            FontRole::UiBold,
            pal.heading,
            None,
        );
    }

    if let Some(sr) = hl.skip {
        let (_, _, slh) = text.line_metrics(11.5, s, FontRole::UiRegular);
        if st.hovered == Some(HitAction::SkipSetup) {
            let r_p = ModernTokens::radius_px(pal.tok.r_pill, sr.w, sr.h, s);
            fill_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, r_p, pal.tok.hover);
            stroke_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, r_p, bw_1, pal.tok.border_strong);
        }
        draw_text_clipped(
            surf,
            text,
            skip_lbl,
            sr.x + px(9.0),
            sr.y + (sr.h - slh) / 2,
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
                Some(if is_hov { pal.good } else { pal.pill_border }),
                FontRole::UiBold,
            )
        } else {
            (
                if is_hov { pal.tok.hover } else { pal.pill_bg },
                if is_hov { pal.text } else { pal.step_off },
                Some(if is_hov { pal.tok.border_strong } else { pal.pill_border }),
                FontRole::UiRegular,
            )
        };
        let pr_rad = ModernTokens::radius_px(pal.tok.r_pill, pr.w, pr.h, s);
        fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, pr_rad, bg);
        if let Some(bc) = border {
            stroke_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, pr_rad, bw_1, bc);
        }
        let (_, _, lh) = text.line_metrics(pill_font, s, role);
        draw_text_clipped(
            surf,
            text,
            &lbl,
            pr.x + hl.pad_x,
            pr.y + (pr.h - lh) / 2,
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

    // 5. Card Footer
    let footer_h = px(56.0);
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
        let ty = pr.y + (pr.h - plh) / 2;
        draw_text_clipped(surf, text, &pick(PLAN_LABEL), pr.x, ty, 11.5, s, FontRole::UiRegular, pal.link, None);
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
            "Set up during install \u{2014} fine-tune scale, refresh rate, power, themes and language in one click.",
            pal.accent,
        ),
        IDX_LOOK => (
            "look",
            if loc == "en" { "Look & Style" } else { lang::tr(loc, MsgKey::Themes) },
            "Curated 1-click themes, layout, colours, icons and live 4K wallpaper.",
            pal.accent,
        ),
        IDX_EXTRAS => (
            "extras",
            if loc == "en" { "Apps & Updates" } else { lang::tr(loc, MsgKey::Updates) },
            "Keep NFUA OS current, then pick a starter pack, browser, or apps; NFUA Store confirms first.",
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
        draw_seg_button(
            surf,
            text,
            lang_pill_r,
            &lang_pill_lbl,
            st.lang_modal.is_some(),
            true,
            st.hovered == Some(HitAction::OpenLangModal),
            &pal,
            s,
            None,
        );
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

    let content_top = (y + h1_lh + sub_lh + px(8.0)).max(icon_r.bottom() + px(8.0));
    let content_bottom = footer.y - px(8.0);
    let scroll_clip = Rect::new(body_x, content_top, body_w, (content_bottom - content_top).max(40));
    st.body_clip = scroll_clip;

    let sb_w = px(12.0);
    let inner_w = body_w - sb_w - px(8.0);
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
    let min_hit_w = px(14.0).max(14);
    st.body_scrollbar = if max_sc > 0 {
        VScrollbar::compute(
            scroll_clip.right() - sb_w,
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
    let bw = (1.0 * s).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, s);
    let (bg, fg, bcol, role) = if primary {
        if !enabled {
            (pal.button, pal.text_disabled, pal.panel_line, FontRole::UiBold)
        } else if hovered {
            (pal.accent_hover, pal.accent_fg, pal.accent_hover, FontRole::UiBold)
        } else {
            (pal.accent, pal.accent_fg, pal.accent, FontRole::UiBold)
        }
    } else if !enabled {
        (pal.panel, pal.text_disabled, pal.panel_line, FontRole::UiRegular)
    } else if hovered {
        (pal.button_hover, pal.heading, pal.accent, FontRole::UiRegular)
    } else {
        (pal.button, pal.text, pal.button_border, FontRole::UiRegular)
    };
    if is_fully_inside(r, clip) {
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bcol);
    } else {
        fill_round_rect(surf, r, rad as f32, bg, Some((bcol, bw as f32)), clip);
    }
    let elided = text.elide_right(label, (r.w - (16.0 * s) as i32).max(10), 12.0, s, role);
    let tw = text.measure_width(&elided, 12.0, s, role);
    let (_, _, lh) = text.line_metrics(12.0, s, role);
    draw_text_clipped(
        surf,
        text,
        &elided,
        r.x + (r.w - tw) / 2,
        r.y + (r.h - lh) / 2,
        12.0,
        s,
        role,
        fg,
        clip,
    );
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
    let bw = (1.0 * s).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, s);
    let (bg, fg, bcol, role) = if !enabled {
        (pal.pill_bg, pal.text_disabled, pal.panel_line, FontRole::UiRegular)
    } else if checked {
        (pal.accent, pal.accent_fg, pal.accent, FontRole::UiBold)
    } else if hovered {
        (pal.tok.hover, pal.heading, pal.accent, FontRole::UiRegular)
    } else {
        (pal.pill_bg, pal.text, pal.tok.border_strong, FontRole::UiRegular)
    };
    if is_fully_inside(r, clip) {
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bcol);
    } else {
        fill_round_rect(surf, r, rad as f32, bg, Some((bcol, bw as f32)), clip);
    }
    let elided = text.elide_right(label, (r.w - (14.0 * s) as i32).max(10), 11.5, s, role);
    let tw = text.measure_width(&elided, 11.5, s, role);
    let (_, _, lh) = text.line_metrics(11.5, s, role);
    draw_text_clipped(
        surf,
        text,
        &elided,
        r.x + (r.w - tw) / 2,
        r.y + (r.h - lh) / 2,
        11.5,
        s,
        role,
        fg,
        clip,
    );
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
    let bw_px = (1.0 * s).round().max(1.0) as i32;
    let role = if bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let tw = text.measure_width(label, 10.5, s, role);
    let (_, _, lh) = text.line_metrics(10.5, s, role);
    let bw = tw + px(16.0);
    let bh = lh + px(5.0);
    let r = Rect::new(right_x - bw, center_y - bh / 2, bw, bh);
    let rad = ModernTokens::radius_px(999, r.w, r.h, s);
    if is_fully_inside(r, clip) {
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        if let Some(bc) = border {
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw_px, bc);
        }
    } else {
        fill_round_rect(
            surf,
            r,
            rad as f32,
            bg,
            border.map(|c| (c, bw_px as f32)),
            clip,
        );
    }
    draw_text_clipped(
        surf,
        text,
        label,
        r.x + px(8.0),
        r.y + (r.h - lh) / 2,
        10.5,
        s,
        role,
        fg,
        clip,
    );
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
        SysCombo::ScreenOff => (
            system_setup::SCREEN_OFF_TIMES.iter().map(|m| system_setup::minutes_label(*m)).collect(),
            system_setup::SCREEN_OFF_TIMES.iter().position(|m| *m == st.sys_screen_off),
        ),
        SysCombo::Sleep => (
            system_setup::SLEEP_TIMES.iter().map(|m| system_setup::minutes_label(*m)).collect(),
            system_setup::SLEEP_TIMES.iter().position(|m| *m == st.sys_sleep),
        ),
        SysCombo::Lock => (
            system_setup::LOCK_MODES.iter().map(|(_, l)| l.to_string()).collect(),
            system_setup::LOCK_MODES.iter().position(|(k, _)| *k == st.sys_lock),
        ),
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
        SysCombo::ScreenOff => {
            if let Some(m) = system_setup::SCREEN_OFF_TIMES.get(idx) {
                st.sys_screen_off = *m;
            }
        }
        SysCombo::Sleep => {
            if let Some(m) = system_setup::SLEEP_TIMES.get(idx) {
                st.sys_sleep = *m;
            }
        }
        SysCombo::Lock => {
            if let Some((k, _)) = system_setup::LOCK_MODES.get(idx) {
                st.sys_lock = (*k).to_string();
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
    let bw = px(1.0).max(1);
    let rad = ModernTokens::radius_px(pal.tok.r_input, r.w, r.h, s);
    let bcol = if !enabled {
        pal.panel_line
    } else if open || hovered {
        pal.accent
    } else {
        pal.field_border
    };
    fill_round_rect(surf, r, rad as f32, if enabled { pal.field } else { pal.panel }, Some((bcol, bw as f32)), clip);
    let (_, _, lh) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let elided = text.elide_right(label, (r.w - px(36.0)).max(10), 12.0, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        &elided,
        r.x + px(10.0),
        r.y + (r.h - lh) / 2,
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

fn measure_showcase_pill_w(text: &mut TextEngine, title: &str, s: f32) -> i32 {
    let px = |v: f32| (v * s).round() as i32;
    let tw = text.measure_width(title, 11.0, s, FontRole::UiBold);
    px(10.0) + px(7.0) + px(6.0) + tw + px(10.0)
}

#[allow(clippy::too_many_arguments)]
fn draw_showcase_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    spec: &studio::ShowcaseWallpaperSpec,
    checked: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let bw = (1.0 * s).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, s);
    let (bg, fg, bcol, role) = if checked {
        (pal.accent, pal.accent_fg, pal.accent, FontRole::UiBold)
    } else if hovered {
        (pal.tok.hover, pal.heading, pal.accent, FontRole::UiRegular)
    } else {
        (pal.pill_bg, pal.text, pal.tok.border_strong, FontRole::UiRegular)
    };
    if is_fully_inside(r, clip) {
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bcol);
    } else {
        fill_round_rect(surf, r, rad as f32, bg, Some((bcol, bw as f32)), clip);
    }
    let dot_sz = px(7.0).max(4);
    let dx = r.x + px(9.0);
    let dy = r.y + (r.h - dot_sz) / 2;
    let dot_col = if checked { pal.accent_fg } else { spec.badge_rgb };
    fill_round_rect(surf, Rect::new(dx, dy, dot_sz, dot_sz), (dot_sz / 2) as f32, dot_col, None, clip);

    let tx = dx + dot_sz + px(6.0);
    let max_tw = (r.right() - tx - px(8.0)).max(10);
    let el = text.elide_right(spec.short_title, max_tw, 11.0, s, role);
    let (_, _, lh) = text.line_metrics(11.0, s, role);
    draw_text_clipped(surf, text, &el, tx, r.y + (r.h - lh) / 2, 11.0, s, role, fg, clip);
}

#[allow(clippy::too_many_arguments)]
fn render_showcase_wallpaper_row(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    bx: i32,
    y: i32,
    avail_w: i32,
    row_h: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let seg_gap = px(6.0);
    let cur_id = st.current_showcase_wallpaper_id();
    let widths: Vec<i32> = studio::SHOWCASE_WALLPAPERS
        .iter()
        .map(|spec| measure_showcase_pill_w(text, spec.short_title, s).min(avail_w))
        .collect();
    let flow = flow_rows(&widths, avail_w, seg_gap);
    let rows = flow.iter().map(|(_, r)| *r).max().unwrap_or(0) + 1;
    for ((spec, bw), (dx, row)) in studio::SHOWCASE_WALLPAPERS.iter().zip(widths).zip(flow) {
        let r = Rect::new(bx + dx, y + row * (row_h + seg_gap), bw, row_h);
        let act = HitAction::PickShowcaseWallpaper(spec.id.to_string());
        let checked = cur_id == Some(spec.id);
        let hovered = st.hovered.as_ref() == Some(&act);
        draw_showcase_pill(surf, text, r, spec, checked, hovered, pal, s, Some(clip));
        push_hit(st, r, clip, act, true);
    }
    rows * (row_h + seg_gap) - seg_gap
}

/// Title of the quick setup card. No release number: a hard-coded one goes stale with the next
/// release (Beta 9.0 showed "NFUA OS 5.0").
fn quick_card_title(preset: Option<&str>, themes_label: &str) -> String {
    format!("{OS_NAME} \u{b7} {}", preset.unwrap_or(themes_label))
}

/// Quick Setup Showcase Card at the top of the opening Display & Power page:
/// exposes the 50-language switcher, 6 flagship 1-click theme presets, and 5 live 4K wallpapers.
#[allow(clippy::too_many_arguments)]
fn render_quick_setup_card(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let bw_1 = px(1.0).max(1);
    let cl = Some(clip);
    let pad = px(14.0);
    let seg_gap = px(6.0);
    let row_h = px(26.0);
    let (_, _, lh13) = text.line_metrics(13.5, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let (_, _, lh11) = text.line_metrics(11.0, s, FontRole::UiRegular);

    let loc_owned = st.active_locale.clone();
    let loc = loc_owned.as_str();
    let lbl_lang = lang::tr(loc, MsgKey::Language);
    let lbl_themes = lang::tr(loc, MsgKey::Themes);
    let lbl_live = lang::tr(loc, MsgKey::LiveWallpaper);
    let q_lbl_w = ([lbl_lang, lbl_themes, lbl_live]
        .iter()
        .map(|l| text.measure_width(l, 11.5, s, FontRole::UiBold))
        .max()
        .unwrap_or(0)
        + px(14.0))
    .min(px(150.0));
    let avail = (w - pad * 2 - q_lbl_w).max(px(120.0));

    // Precompute flowing row layouts so Card 0 sizes cleanly around its wrapped pills
    let quick_langs = lang::quick_locales();
    let all50_label = nfua_common_rs::i18n::tr_locale(loc, "All {count} languages…")
        .replace("{count}", &lang::all_locales().len().to_string());
    let mut lang_widths: Vec<i32> = quick_langs
        .iter()
        .map(|m| language_pill_width(text, m.native_name, s).min(avail))
        .collect();
    lang_widths.push(language_pill_width(text, &all50_label, s).min(avail));
    let lang_flow = flow_rows(&lang_widths, avail, seg_gap);
    let lang_rows = lang_flow.iter().map(|(_, r)| *r).max().unwrap_or(0) + 1;
    let lang_block_h = lang_rows * (row_h + seg_gap) - seg_gap;

    let flagships = studio::flagship_themes();
    let theme_widths: Vec<i32> = flagships
        .iter()
        .map(|p| measure_theme_chip_width(text, p.name, s).min(avail))
        .collect();
    let theme_flow = flow_rows(&theme_widths, avail, seg_gap);
    let theme_rows = theme_flow.iter().map(|(_, r)| *r).max().unwrap_or(0) + 1;
    let theme_block_h = theme_rows * (row_h + seg_gap) - seg_gap;

    let wp_widths: Vec<i32> = studio::SHOWCASE_WALLPAPERS
        .iter()
        .map(|spec| measure_showcase_pill_w(text, spec.short_title, s).min(avail))
        .collect();
    let wp_flow = flow_rows(&wp_widths, avail, seg_gap);
    let wp_rows = wp_flow.iter().map(|(_, r)| *r).max().unwrap_or(0) + 1;
    let wp_block_h = wp_rows * (row_h + seg_gap) - seg_gap;

    let note_pair = st.showcase_note.clone().or_else(|| st.locale_note.clone());
    let note_h = if note_pair.is_some() { px(6.0) + lh11 } else { 0 };
    let card_h = px(10.0)
        + lh13
        + px(8.0)
        + lang_block_h
        + px(8.0)
        + theme_block_h
        + px(8.0)
        + wp_block_h
        + note_h
        + px(12.0);
    let cr = Rect::new(x, y, w, card_h);
    draw_modern_card(surf, cr, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, cl);

    // Header line: "NFUA OS · Themes" (or the active preset) + right link "All 10 themes ->"
    let all10_lbl = nfua_common_rs::i18n::tr_locale(loc, "All 10 themes →");
    let all10_w = text.measure_width(all10_lbl, 11.5, s, FontRole::UiBold);
    let title_str = quick_card_title(st.active_preset.as_ref().map(|p| p.name), lbl_themes);
    let max_title_w = (cr.w - pad * 2 - all10_w - px(16.0)).max(px(120.0));
    let title_el = text.elide_right(&title_str, max_title_w, 13.5, s, FontRole::UiBold);
    draw_text_clipped(surf, text, &title_el, cr.x + pad, cr.y + px(10.0), 13.5, s, FontRole::UiBold, pal.heading, cl);

    let all10_x = cr.right() - pad - all10_w;
    let all10_y = cr.y + px(10.0) + (lh13 - lh11) / 2;
    if all10_x > cr.x + pad + px(140.0) {
        draw_text_clipped(surf, text, all10_lbl, all10_x, all10_y, 11.5, s, FontRole::UiBold, pal.link, cl);
        if st.hovered == Some(HitAction::JumpToStep(IDX_LOOK)) {
            fill_rect_clipped(surf, Rect::new(all10_x, all10_y + lh11, all10_w, bw_1), pal.link, cl);
        }
        push_hit(
            st,
            Rect::new(all10_x - px(4.0), cr.y + px(8.0), all10_w + px(8.0), lh13 + px(4.0)),
            clip,
            HitAction::JumpToStep(IDX_LOOK),
            true,
        );
    }

    let mut ly = cr.y + px(10.0) + lh13 + px(8.0);
    let bx = cr.x + pad + q_lbl_w;

    let max_q_lbl_w = (q_lbl_w - px(10.0)).max(px(40.0));
    let lbl_lang_el = text.elide_right(lbl_lang, max_q_lbl_w, 11.5, s, FontRole::UiBold);
    let lbl_themes_el = text.elide_right(lbl_themes, max_q_lbl_w, 11.5, s, FontRole::UiBold);
    let lbl_live_el = text.elide_right(lbl_live, max_q_lbl_w, 11.5, s, FontRole::UiBold);

    // Row 1: Quick top-7 languages + "All N languages..."
    draw_text_clipped(surf, text, &lbl_lang_el, cr.x + pad, ly + (row_h - lh12) / 2, 11.5, s, FontRole::UiBold, pal.text_dim, cl);
    for (i, &bw) in lang_widths.iter().enumerate() {
        let (dx, row) = lang_flow[i];
        let r = Rect::new(bx + dx, ly + row * (row_h + seg_gap), bw, row_h);
        if let Some(meta) = quick_langs.get(i) {
            let act = HitAction::PickLocale(meta.code.to_string());
            let checked = st.active_locale == meta.code;
            draw_seg_button(surf, text, r, meta.native_name, checked, true, st.hovered.as_ref() == Some(&act), pal, s, cl);
            push_hit(st, r, clip, act, true);
        } else {
            let act = HitAction::OpenLangModal;
            let other_active = !quick_langs.iter().any(|m| m.code == st.active_locale);
            draw_seg_button(surf, text, r, &all50_label, other_active || st.lang_modal.is_some(), true, st.hovered.as_ref() == Some(&act), pal, s, cl);
            push_hit(st, r, clip, act, true);
        }
    }
    ly += lang_block_h + px(8.0);

    // Row 2: 6 curated 1-click flagship theme chips
    draw_text_clipped(surf, text, &lbl_themes_el, cr.x + pad, ly + (row_h - lh12) / 2, 11.5, s, FontRole::UiBold, pal.text_dim, cl);
    for (i, preset) in flagships.iter().enumerate() {
        let (dx, row) = theme_flow[i];
        let r = Rect::new(bx + dx, ly + row * (row_h + seg_gap), theme_widths[i], row_h);
        let act = HitAction::PickThemePreset(preset.id.to_string());
        let active = st.active_preset_id.as_deref() == Some(preset.id);
        draw_theme_chip(surf, text, r, preset, active, st.hovered.as_ref() == Some(&act), pal, s, cl);
        push_hit(st, r, clip, act, true);
    }
    ly += theme_block_h + px(8.0);

    // Row 3: 5 Live 4K Wallpapers quick-toggle pills
    draw_text_clipped(surf, text, &lbl_live_el, cr.x + pad, ly + (row_h - lh12) / 2, 11.5, s, FontRole::UiBold, pal.text_dim, cl);
    render_showcase_wallpaper_row(st, surf, text, pal, bx, ly, avail, row_h, clip);
    ly += wp_block_h;

    if let Some((ref ntxt, ref nkind)) = note_pair {
        let col = match nkind.as_str() {
            "good" => pal.good,
            "warn" => pal.warn,
            _ => pal.text_dim,
        };
        let el = text.elide_right(ntxt, cr.w - pad * 2, 11.0, s, FontRole::UiRegular);
        draw_text_clipped(surf, text, &el, cr.x + pad, ly + px(6.0), 11.0, s, FontRole::UiRegular, col, cl);
    }

    cr.bottom() + px(10.0)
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
    let bw_1 = px(1.0).max(1);
    let mut y = start_y;
    let (_, _, lh13) = text.line_metrics(13.5, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let (_, _, lh11) = text.line_metrics(11.0, s, FontRole::UiRegular);
    let (_, _, lh105) = text.line_metrics(10.5, s, FontRole::UiBold);
    let cl = Some(clip);
    let loc_owned = st.active_locale.clone();
    let loc = loc_owned.as_str();

    // ---- Card 0: Quick Setup (50 Languages, Flagship Themes & Live 4K Wallpapers)
    y = render_quick_setup_card(st, surf, text, pal, x, y, w, clip);

    let Some(mut sys) = st.sys_state.clone() else {
        draw_text_clipped(surf, text, i18n::tr_locale(loc, "Reading your display, power, mouse and sound settings..."), x, y, 12.0, s, FontRole::UiRegular, pal.text_dim, cl);
        return y + lh12 + px(10.0);
    };
    let pad = px(14.0);
    let row_h = px(28.0);
    let seg_gap = px(6.0);
    // One label column for every row, wide enough for the longest label, so all the controls
    // line up.
    let label_w = ["Refresh rate", "Display scale", "Wheel scroll speed", "Cursor size"]
        .iter()
        .map(|l| text.measure_width(i18n::tr_locale(loc, l), 12.0, s, FontRole::UiRegular))
        .max()
        .unwrap_or(0)
        .max(px(112.0))
        + px(18.0);

    // ---- Card 1: Display (as the installer set it up) ------------------------------------
    {
        let card_h = px(10.0) + lh13 + px(4.0) + lh12 + px(10.0) + row_h + px(8.0) + row_h + px(12.0);
        let cr = Rect::new(x, y, w, card_h);
        draw_modern_card(surf, cr, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, cl);
        draw_text_clipped(surf, text, lang::tr(&st.active_locale, MsgKey::Display), cr.x + pad, cr.y + px(10.0), 13.5, s, FontRole::UiBold, pal.heading, cl);
        // Accent hint pill: one click picks the highest rate.
        let hint = sys.display.as_ref().and_then(system_setup::max_rate_hint);
        if let Some((max, ref label)) = hint {
            let picked_max = st.sys_rate.is_some_and(|r| (r - max).abs() < 0.005);
            let lbl = if picked_max { format!("{} \u{2713}", system_setup::rate_label(max)) } else { label.clone() };
            let tw = text.measure_width(&lbl, 10.5, s, FontRole::UiBold) + px(16.0);
            let bh = lh105 + px(5.0);
            let cy = cr.y + px(10.0) + lh13 / 2;
            let hovered = st.hovered == Some(HitAction::SysPickMaxRate);
            let bg = if hovered { pal.accent_hover } else { pal.accent };
            draw_badge(surf, text, cr.right() - pad, cy, &lbl, bg, pal.accent_fg, None, true, s, cl);
            push_hit(st, Rect::new(cr.right() - pad - tw, cy - bh / 2, tw, bh), clip, HitAction::SysPickMaxRate, true);
        }
        let mut ly = cr.y + px(10.0) + lh13 + px(4.0);
        // Use the pending selection for both labels, keeping the probed rate
        // intact for change detection when the wizard applies the settings.
        if let (Some(d), Some(rate)) = (&mut sys.display, st.sys_rate) {
            d.rate = rate;
        }
        let line = match (&sys.display, &sys.display_error) {
            (Some(d), _) => format!("{} \u{b7} {}% scale", system_setup::display_line(d), sys.scale_percent),
            (None, Some(e)) => format!("Refresh rate cannot be changed here: {e}"),
            (None, None) => "No monitor information.".to_string(),
        };
        draw_text_clipped(surf, text, &line, cr.x + pad, ly, 12.0, s, FontRole::UiRegular, pal.text_dim, cl);
        ly += lh12 + px(10.0);

        // Refresh rate dropdown
        draw_text_clipped(surf, text, i18n::tr_locale(loc, "Refresh rate"), cr.x + pad, ly + (row_h - lh12) / 2, 12.0, s, FontRole::UiRegular, pal.text, cl);
        let dd = Rect::new(cr.x + pad + label_w, ly, px(170.0), row_h);
        let cur_rate = sys.display.as_ref().map(|d| d.rate);
        let rate_lbl = cur_rate.map(system_setup::rate_label).unwrap_or_else(|| "\u{2014}".into());
        let en = sys.display.as_ref().is_some_and(|d| d.rates.len() > 1);
        let open = st.sys_combo == Some(SysCombo::Rate);
        draw_dropdown(surf, text, dd, &rate_lbl, open, st.hovered == Some(HitAction::SysCombo(SysCombo::Rate)), en, pal, s, cl);
        if open {
            st.sys_combo_rect = dd;
        }
        push_hit(st, dd, clip, HitAction::SysCombo(SysCombo::Rate), en);
        ly += row_h + px(8.0);

        // Display scale pills
        draw_text_clipped(surf, text, i18n::tr_locale(loc, "Display scale"), cr.x + pad, ly + (row_h - lh12) / 2, 12.0, s, FontRole::UiRegular, pal.text, cl);
        let cur_scale = st.sys_scale_now();
        let mut sx = cr.x + pad + label_w;
        // Narrow cards share the row out evenly instead of running past the card edge.
        let n_sc = system_setup::SCALES.len() as i32;
        let pw = px(62.0).min((cr.right() - pad - sx - seg_gap * (n_sc - 1)) / n_sc.max(1)).max(px(40.0));
        for &pct in system_setup::SCALES {
            let lbl = format!("{pct}%");
            let r = Rect::new(sx, ly, pw, row_h);
            let act = HitAction::SysScale(pct);
            draw_seg_button(surf, text, r, &lbl, pct == cur_scale, true, st.hovered.as_ref() == Some(&act), pal, s, cl);
            push_hit(st, r, clip, act, true);
            sx += pw + seg_gap;
        }
        let later = "next sign-in";
        let later_fits = sx + px(4.0) + text.measure_width(later, 11.0, s, FontRole::UiRegular) <= cr.right() - pad;
        if later_fits && st.sys_scale.is_some_and(|p| p != sys.scale_percent) {
            draw_text_clipped(surf, text, later, sx + px(4.0), ly + (row_h - lh11) / 2, 11.0, s, FontRole::UiRegular, pal.text_dim, cl);
        }
        y = cr.bottom() + px(10.0);
    }

    // ---- Card 2: Screen off, sleep & lock -------------------------------------------------
    {
        let preset = st.sys_preset_id().to_string();
        let custom = preset == "custom";
        let values = system_setup::power_values(&st.sys_power_choice()).ok();
        let card_h = px(10.0) + lh13 + px(8.0) + row_h + px(8.0) + lh11
            + if custom { px(10.0) + lh11 + px(4.0) + row_h } else { 0 }
            + px(12.0);
        let cr = Rect::new(x, y, w, card_h);
        draw_modern_card(surf, cr, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, cl);
        draw_text_clipped(surf, text, i18n::tr_locale(loc, "Screen off, sleep & lock"), cr.x + pad, cr.y + px(10.0), 13.5, s, FontRole::UiBold, pal.heading, cl);
        let det = if sys.laptop { "Detected: laptop" } else { "Detected: desktop PC" };
        let dw = text.measure_width(det, 11.0, s, FontRole::UiRegular);
        draw_text_clipped(surf, text, det, cr.right() - pad - dw, cr.y + px(10.0) + (lh13 - lh11) / 2, 11.0, s, FontRole::UiRegular, pal.text_dim, cl);
        let mut ly = cr.y + px(10.0) + lh13 + px(8.0);
        let mut sx = cr.x + pad;
        for (id, label) in system_setup::POWER_PRESETS {
            let pw = text.measure_width(label, 11.5, s, FontRole::UiBold) + px(28.0);
            let r = Rect::new(sx, ly, pw, row_h);
            let act = HitAction::SysPreset((*id).to_string());
            draw_seg_button(surf, text, r, label, preset == *id, true, st.hovered.as_ref() == Some(&act), pal, s, cl);
            push_hit(st, r, clip, act, true);
            sx += pw + seg_gap;
        }
        ly += row_h + px(8.0);
        let summary = values.as_ref().map(system_setup::power_summary).unwrap_or_default();
        draw_text_clipped(surf, text, &summary, cr.x + pad, ly, 11.0, s, FontRole::UiRegular, pal.text_dim, cl);
        ly += lh11;
        if custom {
            ly += px(10.0);
            let gap = px(10.0);
            let col_w = (cr.w - pad * 2 - gap * 2) / 3;
            let cols = [
                ("Turn off screen", SysCombo::ScreenOff, system_setup::minutes_label(st.sys_screen_off)),
                ("Put PC to sleep", SysCombo::Sleep, system_setup::minutes_label(st.sys_sleep)),
                ("Lock screen", SysCombo::Lock, system_setup::lock_label(&st.sys_lock).to_string()),
            ];
            for (i, (title, which, value)) in cols.into_iter().enumerate() {
                let cx = cr.x + pad + (i as i32) * (col_w + gap);
                draw_text_clipped(surf, text, title, cx, ly, 11.0, s, FontRole::UiRegular, pal.text_dim, cl);
                let dd = Rect::new(cx, ly + lh11 + px(4.0), col_w, row_h);
                let open = st.sys_combo == Some(which);
                draw_dropdown(surf, text, dd, &value, open, st.hovered == Some(HitAction::SysCombo(which)), true, pal, s, cl);
                if open {
                    st.sys_combo_rect = dd;
                }
                push_hit(st, dd, clip, HitAction::SysCombo(which), true);
            }
        }
        y = cr.bottom() + px(10.0);
    }

    // ---- Card 3: Mouse & keyboard ---------------------------------------------------------
    {
        let kb_note_h = if st.sys_kb_note.is_some() { px(6.0) + lh11 } else { 0 };
        let card_h = px(10.0) + lh13 + px(8.0) + row_h + px(8.0) + row_h + px(8.0) + px(26.0) + kb_note_h + px(10.0);
        let cr = Rect::new(x, y, w, card_h);
        draw_modern_card(surf, cr, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, cl);
        draw_text_clipped(surf, text, i18n::tr_locale(loc, "Mouse & keyboard"), cr.x + pad, cr.y + px(10.0), 13.5, s, FontRole::UiBold, pal.heading, cl);
        let acc = "Pointer acceleration stays flat (raw)";
        let aw = text.measure_width(acc, 11.0, s, FontRole::UiRegular);
        draw_text_clipped(surf, text, acc, cr.right() - pad - aw, cr.y + px(10.0) + (lh13 - lh11) / 2, 11.0, s, FontRole::UiRegular, pal.text_dim, cl);
        let mut ly = cr.y + px(10.0) + lh13 + px(8.0);

        draw_text_clipped(surf, text, i18n::tr_locale(loc, "Wheel scroll speed"), cr.x + pad, ly + (row_h - lh12) / 2, 12.0, s, FontRole::UiRegular, pal.text, cl);
        let cur_lines = st.sys_scroll.unwrap_or(sys.scroll_lines);
        let mut sx = cr.x + pad + label_w;
        for (n, label) in system_setup::SCROLL_LINES {
            let pw = text.measure_width(label, 11.5, s, FontRole::UiBold) + px(26.0);
            let r = Rect::new(sx, ly, pw, row_h);
            let act = HitAction::SysScroll(*n);
            draw_seg_button(surf, text, r, label, *n == cur_lines, true, st.hovered.as_ref() == Some(&act), pal, s, cl);
            push_hit(st, r, clip, act, true);
            sx += pw + seg_gap;
        }
        ly += row_h + px(8.0);

        draw_text_clipped(surf, text, i18n::tr_locale(loc, "Cursor size"), cr.x + pad, ly + (row_h - lh12) / 2, 12.0, s, FontRole::UiRegular, pal.text, cl);
        let cur_cursor = st.sys_cursor_now();
        let mut sx = cr.x + pad + label_w;
        for (n, label) in system_setup::CURSOR_SIZES {
            let pw = text.measure_width(label, 11.5, s, FontRole::UiBold) + px(26.0);
            let r = Rect::new(sx, ly, pw, row_h);
            let act = HitAction::SysCursor(*n);
            draw_seg_button(surf, text, r, label, cur_cursor == Some(*n), true, st.hovered.as_ref() == Some(&act), pal, s, cl);
            push_hit(st, r, clip, act, true);
            sx += pw + seg_gap;
        }
        ly += row_h + px(8.0);

        let nl = "NumLock on at sign-in";
        let tr = Rect::new(cr.x + pad, ly, px(48.0) + text.measure_width(nl, 12.0, s, FontRole::UiRegular), px(26.0));
        let on = st.sys_numlock.unwrap_or(sys.numlock);
        draw_toggle_row(surf, text, tr, nl, on, true, st.hovered == Some(HitAction::SysNumlock), pal, s, cl);
        push_hit(st, tr, clip, HitAction::SysNumlock, true);

        // Layouts and the switch key come from the installer; this is a quiet way to change them.
        let kl = "Keyboard layouts\u{2026}";
        let kw = text.measure_width(kl, 11.5, s, FontRole::UiRegular);
        let ky = ly + (px(26.0) - lh11) / 2;
        let kx = cr.right() - pad - kw;
        if kx > tr.right() + px(16.0) {
            draw_text_clipped(surf, text, kl, kx, ky, 11.5, s, FontRole::UiRegular, pal.link, cl);
            if st.hovered == Some(HitAction::SysKeyboardLayouts) {
                fill_rect_clipped(surf, Rect::new(kx, ky + lh11, kw, bw_1), pal.link, cl);
            }
            push_hit(st, Rect::new(kx - px(4.0), ly, kw + px(8.0), px(26.0)), clip, HitAction::SysKeyboardLayouts, true);
        }
        if let Some((ref msg, ref kind)) = st.sys_kb_note {
            let col = if kind == "warn" { pal.warn } else { pal.text_dim };
            draw_text_clipped(surf, text, msg, cr.x + pad, ly + px(26.0) + px(6.0), 11.0, s, FontRole::UiRegular, col, cl);
        }
        y = cr.bottom() + px(10.0);
    }

    // ---- Card 4: Sound output ---------------------------------------------------------------
    {
        let note_h = if st.sys_note.is_some() { px(6.0) + lh11 } else { 0 };
        let card_h = px(10.0) + lh13 + px(8.0) + row_h + note_h + px(12.0);
        let cr = Rect::new(x, y, w, card_h);
        draw_modern_card(surf, cr, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, cl);
        draw_text_clipped(surf, text, i18n::tr_locale(loc, "Sound output"), cr.x + pad, cr.y + px(10.0), 13.5, s, FontRole::UiBold, pal.heading, cl);
        let ly = cr.y + px(10.0) + lh13 + px(8.0);
        if sys.sinks.is_empty() {
            draw_text_clipped(surf, text, i18n::tr_locale(loc, "No speakers or headphones were found (you can pick them later in Sound settings)."), cr.x + pad, ly + (row_h - lh12) / 2, 12.0, s, FontRole::UiRegular, pal.text_dim, cl);
        } else {
            let test_w = px(90.0);
            let dd_w = (cr.w - pad * 2 - test_w - px(10.0)).min(px(460.0));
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
            draw_text_clipped(surf, text, msg, cr.x + pad, ly + row_h + px(6.0), 11.0, s, FontRole::UiRegular, col, cl);
        }
        y = cr.bottom() + px(10.0);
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
    let mut y = start_y;

    let (_, _, lh14) = text.line_metrics(14.0, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let loc_owned = st.active_locale.clone();
    let loc = loc_owned.as_str();

    // 0. Curated 1-Click Themes Gallery (`themes_gallery::all_themes()`, 5×2 on desktop)
    let th_heading = lang::tr(loc, MsgKey::Themes);
    let thw = draw_text_clipped(
        surf,
        text,
        th_heading,
        x,
        y,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    let th_hint = text.elide_right(
        "(1-click presets \u{2014} cozy warm, soft pastel, esports dark & classic)",
        (w - thw - px(10.0)).max(px(80.0)),
        11.0,
        s,
        FontRole::UiRegular,
    );
    draw_text_clipped(
        surf,
        text,
        &th_hint,
        x + thw + px(8.0),
        y + (lh14 - lh12) / 2,
        11.0,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        Some(clip),
    );
    y += lh14 + px(5.0);

    let presets = studio::curated_themes();
    let th_cols = if w >= px(680.0) { 5 } else if w >= px(460.0) { 3 } else { 2 };
    let th_gap = px(6.0);
    let th_card_w = (w - th_gap * (th_cols - 1)) / th_cols;
    let th_card_h = px(56.0);
    let th_rows = (presets.len() as i32 + th_cols - 1) / th_cols;
    for (idx, preset) in presets.iter().enumerate() {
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
        draw_theme_preset_card(
            surf,
            text,
            r,
            preset,
            active,
            st.hovered.as_ref() == Some(&act),
            pal,
            s,
            Some(clip),
        );
        push_hit(st, r, clip, act, true);
    }
    y += th_rows * (th_card_h + th_gap) - th_gap + px(8.0);

    // 1. Layout & Style: four independent, live-applying rows (same order and wording as
    //    Desktop Personalize). Each row writes only its own key, so any mix works.
    let ls_heading = if loc == "en" {
        "Layout & Style"
    } else {
        lang::tr(loc, MsgKey::LayoutAndStyle)
    };
    let hw = draw_text_clipped(
        surf,
        text,
        ls_heading,
        x,
        y,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    let ls_hint = text.elide_right(
        "(each choice applies at once and changes nothing else)",
        (w - hw - px(10.0)).max(px(80.0)),
        11.5,
        s,
        FontRole::UiRegular,
    );
    draw_text_clipped(
        surf,
        text,
        &ls_hint,
        x + hw + px(8.0),
        y + (lh14 - lh12) / 2,
        11.5,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        Some(clip),
    );
    y += lh14 + px(6.0);

    let cur_align = st.current_taskbar_alignment();
    let cur_cr = st.current_corner_radius();
    let cur_ui_style = st.current_ui_style_id();
    let cur_sm = st.current_startmenu_layout();
    let rows: [Vec<(HitAction, &str, bool)>; 4] = [
        studio::TASKBAR_ALIGNMENTS
            .iter()
            .map(|(id, t)| (HitAction::LookTaskbarAlign((*id).to_string()), *t, cur_align == *id))
            .collect(),
        studio::CORNER_RADII
            .iter()
            .map(|c| (HitAction::LookCorner(c.value), c.title, cur_cr == c.value))
            .collect(),
        studio::UI_STYLES
            .iter()
            .map(|u| (HitAction::LookUiStyle(u.id.to_string()), u.title, cur_ui_style == u.id))
            .collect(),
        studio::START_MENU_LAYOUTS
            .iter()
            .map(|(id, t)| (HitAction::LookStartMenu((*id).to_string()), *t, cur_sm == *id))
            .collect(),
    ];
    let (_, _, lh_lbl) = text.line_metrics(12.0, s, FontRole::UiBold);
    let lbl_col = LAYOUT_ROW_TITLES
        .iter()
        .map(|t| text.measure_width(t, 12.0, s, FontRole::UiBold))
        .max()
        .unwrap_or(0)
        + px(16.0);
    let seg_h = px(30.0);
    let seg_gap = px(6.0);
    let row_widths: Vec<Vec<i32>> = rows
        .iter()
        .map(|items| {
            items
                .iter()
                .map(|(_, t, _)| (text.measure_width(t, 11.5, s, FontRole::UiBold) + px(24.0)).max(px(72.0)))
                .collect()
        })
        .collect();
    // Label column beside the buttons when every row fits on one line there; else each label on
    // its own line above full-width buttons (which still wrap rather than clip if need be).
    let side_labels = row_widths
        .iter()
        .all(|ws| ws.iter().sum::<i32>() + seg_gap * (ws.len() as i32 - 1) <= w - lbl_col);
    for ((title, items), widths) in LAYOUT_ROW_TITLES.iter().zip(rows).zip(row_widths) {
        let (bx, avail) = if side_labels {
            draw_text_clipped(
                surf,
                text,
                title,
                x,
                y + (seg_h - lh_lbl) / 2,
                12.0,
                s,
                FontRole::UiBold,
                pal.text,
                Some(clip),
            );
            (x + lbl_col, w - lbl_col)
        } else {
            draw_text_clipped(surf, text, title, x, y, 12.0, s, FontRole::UiBold, pal.text, Some(clip));
            y += lh_lbl + px(4.0);
            (x, w)
        };
        let flow = flow_rows(&widths, avail, seg_gap);
        let nrows = flow.iter().map(|(_, r)| *r).max().unwrap_or(0) + 1;
        for (((act, lbl, active), bw), (dx, row)) in items.into_iter().zip(widths).zip(flow) {
            let r = Rect::new(bx + dx, y + row * (seg_h + seg_gap), bw.min(avail), seg_h);
            draw_seg_button(
                surf,
                text,
                r,
                lbl,
                active,
                true,
                st.hovered.as_ref() == Some(&act),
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
        y += nrows * (seg_h + seg_gap) - seg_gap + px(4.0);
    }

    if let Some((ref ntxt, ref nkind)) = st.look_note {
        let col = match nkind.as_str() {
            "good" => pal.good,
            "warn" => pal.warn,
            _ => pal.text_dim,
        };
        let el = text.elide_right(ntxt, w, 11.5, s, FontRole::UiRegular);
        draw_text_clipped(surf, text, &el, x, y, 11.5, s, FontRole::UiRegular, col, Some(clip));
    }
    // Always reserve a constant 1-line slot so setting/clearing look_note never shifts
    // controls below it under the cursor.
    y += lh12 + px(4.0);

    // 3. Appearance (left) + Accent colour (right; below Appearance when the card is narrow)
    let tile_w = px(124.0).min((w - px(24.0)) / 4).max(px(96.0)).min((w - px(8.0)) / 2);
    let tile_h = px(78.0);
    let sw_sz = px(28.0);
    let sw_gap = px(4.0);
    let grid8_w = 8 * sw_sz + 7 * sw_gap;
    let acc_beside = tile_w * 2 + px(24.0) + grid8_w <= w;
    let app_lbl = lang::tr(loc, MsgKey::Appearance);
    let acc_lbl = if loc == "en" { "Accent colour" } else { lang::tr(loc, MsgKey::AccentColor) };
    draw_text_clipped(surf, text, app_lbl, x, y, 14.0, s, FontRole::UiBold, pal.heading, Some(clip));
    let (acc_x, acc_y) = if acc_beside {
        let ax = x + tile_w * 2 + px(24.0);
        draw_text_clipped(surf, text, acc_lbl, ax, y, 14.0, s, FontRole::UiBold, pal.heading, Some(clip));
        (ax, y + lh14 + px(5.0))
    } else {
        let hy = y + lh14 + px(5.0) + tile_h + px(8.0);
        draw_text_clipped(surf, text, acc_lbl, x, hy, 14.0, s, FontRole::UiBold, pal.heading, Some(clip));
        (x, hy + lh14 + px(5.0))
    };
    let acc_w = x + w - acc_x;
    let acc_cols = ((acc_w + sw_gap) / (sw_sz + sw_gap)).clamp(1, 8);
    let acc_rows = (studio::ACCENTS.len() as i32 + acc_cols - 1) / acc_cols;
    y += lh14 + px(5.0);

    for (i, (m, lbl, is_light)) in [
        ("dark", lang::tr(loc, MsgKey::Dark), false),
        ("light", lang::tr(loc, MsgKey::Light), true),
    ]
    .iter()
    .enumerate()
    {
        let r = Rect::new(x + (i as i32) * (tile_w + px(8.0)), y, tile_w, tile_h);
        let act = HitAction::LookMode((*m).to_string());
        let checked = st.light == *is_light;
        draw_mode_tile(
            surf,
            text,
            r,
            *is_light,
            lbl,
            checked,
            st.hovered.as_ref() == Some(&act),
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

    let cur_acc = st.current_accent_hex();
    for (i, &col_hex) in studio::ACCENTS.iter().enumerate() {
        let row = i as i32 / acc_cols;
        let col = i as i32 % acc_cols;
        let r = Rect::new(
            acc_x + col * (sw_sz + sw_gap),
            acc_y + row * (sw_sz + sw_gap),
            sw_sz,
            sw_sz,
        );
        let act = HitAction::LookAccent(col_hex.to_string());
        draw_swatch(
            surf,
            r,
            col_hex,
            cur_acc == col_hex,
            st.hovered.as_ref() == Some(&act),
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
    let surf_cb_r = Rect::new(acc_x, acc_y + acc_rows * (sw_sz + sw_gap) + px(4.0), acc_w, px(24.0));
    draw_toggle_row(
        surf,
        text,
        surf_cb_r,
        "Accent colour on taskbar and title bars",
        st.chosen_accent_surfaces,
        true,
        st.hovered == Some(HitAction::LookAccentSurfaces),
        pal,
        s,
        Some(clip),
    );
    if let Some(hr) = surf_cb_r.intersect(clip) {
        st.hits.push(HitRegion {
            rect: hr,
            action: HitAction::LookAccentSurfaces,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }
    y = (y + tile_h).max(surf_cb_r.bottom()) + px(8.0);

    // 4. Icon & folder style
    let cur_fi = st.current_folder_id().to_string();
    let ft_h = px(44.0);
    draw_text_clipped(
        surf,
        text,
        if loc == "en" { "Icon & folder style" } else { lang::tr(loc, MsgKey::DesktopAndIcons) },
        x,
        y,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    y += lh14 + px(5.0);
    let folder_widths: Vec<i32> = studio::FOLDER_STYLES
        .iter()
        .map(|spec| {
            let tw = text.measure_width(spec.title, 11.0, s, FontRole::UiBold);
            (px(42.0) + tw + px(16.0)).max(px(116.0)).min(w)
        })
        .collect();
    let folder_flow = flow_rows(&folder_widths, w, px(8.0));
    let folder_rows = folder_flow.iter().map(|(_, r)| *r).max().unwrap_or(0) + 1;
    for (idx, spec) in studio::FOLDER_STYLES.iter().enumerate() {
        let (dx, row) = folder_flow[idx];
        let r = Rect::new(x + dx, y + row * (ft_h + px(8.0)), folder_widths[idx], ft_h);
        let act = HitAction::LookFolder(spec.id.to_string());
        draw_folder_style_tile(
            surf,
            text,
            r,
            spec.id,
            spec.title,
            cur_fi == spec.id,
            st.hovered.as_ref() == Some(&act),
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
    y += folder_rows * (ft_h + px(8.0)) - px(8.0) + px(8.0);

    // 5. Wallpaper & Live Wallpaper (Off + all 12 shipped live scenes)
    let cur_lw = st.current_live_wallpaper_id();
    let lw_h = px(28.0);
    let mut lw_specs = Vec::new();
    let mut total_lw_w = 0;
    for spec in studio::LIVE_WALLPAPERS {
        let bw = text.measure_width(spec.title, 11.5, s, FontRole::UiBold) + px(22.0);
        lw_specs.push((spec.id, spec.title, bw));
        total_lw_w += bw;
    }
    if lw_specs.len() > 1 {
        total_lw_w += px(6.0) * (lw_specs.len() as i32 - 1);
    }
    let lw_lbl_buf = format!("{}:", lang::tr(loc, MsgKey::LiveWallpaper));
    let lw_lbl = lw_lbl_buf.as_str();
    let lw_lbl_w = text.measure_width(lw_lbl, 12.0, s, FontRole::UiBold);
    let inline_lw = w >= px(150.0) + lw_lbl_w + total_lw_w + px(20.0);

    draw_text_clipped(
        surf,
        text,
        if loc == "en" { "Wallpaper" } else { lang::tr(loc, MsgKey::Background) },
        x,
        y + (lw_h - lh14) / 2,
        14.0,
        s,
        FontRole::UiBold,
        pal.heading,
        Some(clip),
    );
    if inline_lw {
        let mut lwx = x + w - total_lw_w;
        draw_text_clipped(
            surf,
            text,
            lw_lbl,
            lwx - lw_lbl_w - px(8.0),
            y + (lw_h - lh12) / 2,
            12.0,
            s,
            FontRole::UiBold,
            pal.text_dim,
            Some(clip),
        );
        for (lwid, lwtitle, bw) in lw_specs {
            let r = Rect::new(lwx, y, bw, lw_h);
            let act = HitAction::LookLiveWallpaper(lwid.to_string());
            draw_seg_button(
                surf,
                text,
                r,
                lwtitle,
                cur_lw == lwid,
                true,
                st.hovered.as_ref() == Some(&act),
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
            lwx += bw + px(6.0);
        }
        y += lw_h + px(6.0);
    } else {
        // Narrow: "Live Wallpaper:" under the heading, then the buttons, wrapping as needed so
        // none of them is cut off at the right edge.
        y += lh14 + px(5.0);
        let lbl_inline = lw_lbl_w + px(8.0) + total_lw_w <= w;
        draw_text_clipped(
            surf,
            text,
            lw_lbl,
            x,
            y + (lw_h - lh12) / 2,
            12.0,
            s,
            FontRole::UiBold,
            pal.text_dim,
            Some(clip),
        );
        let (bx, bw_avail) = if lbl_inline {
            (x + lw_lbl_w + px(8.0), w - lw_lbl_w - px(8.0))
        } else {
            y += lw_h + px(4.0);
            (x, w)
        };
        let widths: Vec<i32> = lw_specs.iter().map(|(_, _, bw)| *bw).collect();
        let flow = flow_rows(&widths, bw_avail, px(6.0));
        let rows = flow.iter().map(|(_, r)| *r).max().unwrap_or(0) + 1;
        for ((lwid, lwtitle, bw), (dx, row)) in lw_specs.into_iter().zip(flow) {
            let r = Rect::new(bx + dx, y + row * (lw_h + px(6.0)), bw, lw_h);
            let act = HitAction::LookLiveWallpaper(lwid.to_string());
            draw_seg_button(
                surf,
                text,
                r,
                lwtitle,
                cur_lw == lwid,
                true,
                st.hovered.as_ref() == Some(&act),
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
        y += rows * (lw_h + px(6.0)) + px(2.0);
    }

    // 4K Live Wallpaper quick-toggle showcase pills
    {
        let sc_lbl = "4K Showcase:";
        let sc_lbl_w = text.measure_width(sc_lbl, 11.5, s, FontRole::UiBold);
        let sc_h = px(25.0);
        let sc_avail = w - sc_lbl_w - px(8.0);
        let sc_widths: Vec<i32> = studio::SHOWCASE_WALLPAPERS
            .iter()
            .map(|spec| measure_showcase_pill_w(text, spec.short_title, s).min(w))
            .collect();
        let total_sc_w: i32 = sc_widths.iter().sum::<i32>() + px(6.0) * (sc_widths.len().saturating_sub(1) as i32);
        let (sc_bx, sc_avail_w) = if total_sc_w <= sc_avail {
            draw_text_clipped(
                surf,
                text,
                sc_lbl,
                x,
                y + (sc_h - lh12) / 2,
                11.5,
                s,
                FontRole::UiBold,
                pal.text_dim,
                Some(clip),
            );
            (x + sc_lbl_w + px(8.0), sc_avail)
        } else {
            draw_text_clipped(surf, text, sc_lbl, x, y, 11.5, s, FontRole::UiBold, pal.text_dim, Some(clip));
            y += lh12 + px(4.0);
            (x, w)
        };
        let used_h = render_showcase_wallpaper_row(st, surf, text, pal, sc_bx, y, sc_avail_w, sc_h, clip);
        y += used_h + px(6.0);
    }

    if !st.wp_list.is_empty() {
        let wp_gap = px(8.0);
        let count = st.wp_list.len().max(1) as i32;
        let wp_w = ((w - (count - 1) * wp_gap) / count).clamp(px(108.0), px(158.0)).min(w);
        let wp_h = px(80.0);
        let cur_wp = st.current_wallpaper_id().to_string();
        let wps = st.wp_list.clone();
        // Wrap onto a second row on a narrow card instead of running past the right edge.
        let flow = flow_rows(&vec![wp_w; wps.len()], w, wp_gap);
        let rows = flow.iter().map(|(_, r)| *r).max().unwrap_or(0) + 1;
        for (i, wp) in wps.iter().enumerate() {
            let (dx, row) = flow[i];
            let r = Rect::new(x + dx, y + row * (wp_h + wp_gap), wp_w, wp_h);
            let act = HitAction::LookWallpaper(wp.id.clone());
            draw_wallpaper_card(
                surf,
                text,
                &mut st.wp_cache,
                r,
                &wp.path,
                &wp.title,
                cur_wp == wp.id,
                st.hovered.as_ref() == Some(&act),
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
        y += rows * (wp_h + wp_gap) - wp_gap + px(10.0);
    }

    if let Some(ref ls) = st.look_state {
        if !ls.available || ls.error.is_some() {
            let msg = format!(
                "{} The look stays as it is; you can change it later in NFUA Studio.",
                ls.error.as_deref().unwrap_or("NFUA Studio did not answer.")
            );
            for line in wrap_lines(text, &msg, 11.5, s, FontRole::UiRegular, w) {
                draw_text_clipped(surf, text, &line, x, y, 11.5, s, FontRole::UiRegular, pal.text_dim, Some(clip));
                y += lh12;
            }
            y += px(6.0);
        }
    }

    y
}

// ---------------------------------------------------------------------------
// Page 3: Apps & Updates
// ---------------------------------------------------------------------------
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
    let bw_1 = px(1.0).max(1);
    let mut y = start_y;

    let (_, _, lh14) = text.line_metrics(14.0, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let (_, _, lh11) = text.line_metrics(11.0, s, FontRole::UiRegular);
    let loc_owned = st.active_locale.clone();
    let loc = loc_owned.as_str();

    // NFUA OS System Update card (read-only check started once online)
    y = render_update_card(st, surf, text, pal, x, y, w, clip);

    // Offline banner if offline
    if st.net_state.as_ref().and_then(|n| n.online) == Some(false) {
        let msg = "Offline \u{2014} Connect to Wi-Fi. An internet connection is needed to download and install components.";
        let lines = wrap_lines(text, msg, 12.0, s, FontRole::UiRegular, w - px(24.0));
        let bh = px(18.0) + (lines.len() as i32) * lh12 + px(34.0);
        let br = Rect::new(x, y, w, bh);
        draw_modern_card(surf, br, Some(pal.panel), Some((pal.warn, bw_1)), pal, s, Some(clip));
        let mut by = br.y + px(10.0);
        for l in &lines {
            draw_text_clipped(surf, text, l, br.x + px(12.0), by, 12.0, s, FontRole::UiRegular, pal.warn, Some(clip));
            by += lh12;
        }
        by += px(6.0);
        let wbtn = Rect::new(br.x + px(12.0), by, px(134.0), px(28.0));
        draw_button(
            surf,
            text,
            wbtn,
            i18n::tr_locale(loc, "Connect to Wi-Fi"),
            false,
            true,
            st.hovered == Some(HitAction::ExOpenWifi),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = wbtn.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: HitAction::ExOpenWifi,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
        let nbtn = Rect::new(wbtn.right() + px(8.0), by, px(140.0), px(28.0));
        draw_button(
            surf,
            text,
            nbtn,
            i18n::tr_locale(loc, "Network Settings..."),
            false,
            true,
            st.hovered == Some(HitAction::ExOpenNetSettings),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = nbtn.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: HitAction::ExOpenNetSettings,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
        y = br.bottom() + px(10.0);
    }

    // Compact "Included in NFUA OS" flagship highlight card
    {
        let inc_msg = "NFUA Studio, Backup & Restore, Audio Center, Overlay Panel (Alt+Z), High & Maximum Performance Power Options, Taskbar Calendar & NFUA Security are already built in.";
        let inc_lines = wrap_lines(text, inc_msg, 11.0, s, FontRole::UiRegular, w - px(28.0));
        let inc_h = px(32.0) + (inc_lines.len() as i32) * lh11 + px(10.0);
        let inc_r = Rect::new(x, y, w, inc_h);
        draw_modern_card(surf, inc_r, Some(pal.tok.accent_soft), Some((pal.accent, bw_1)), pal, s, Some(clip));
        draw_text_clipped(
            surf,
            text,
            i18n::tr_locale(loc, "Built-in Pure-Rust NFUA OS Tools"),
            inc_r.x + px(14.0),
            inc_r.y + px(9.0),
            12.5,
            s,
            FontRole::UiBold,
            pal.heading,
            Some(clip),
        );
        draw_badge(
            surf,
            text,
            inc_r.right() - px(12.0),
            inc_r.y + px(17.0),
            "Ready now",
            pal.accent,
            pal.accent_fg,
            None,
            true,
            s,
            Some(clip),
        );
        let mut iy = inc_r.y + px(30.0);
        for l in &inc_lines {
            draw_text_clipped(surf, text, l, inc_r.x + px(14.0), iy, 11.0, s, FontRole::UiRegular, pal.text_dim, Some(clip));
            iy += lh11;
        }
        y = inc_r.bottom() + px(10.0);
    }

    let ex_avail = st
        .extras_state
        .as_ref()
        .map(|e| e.available && e.error.is_none())
        .unwrap_or(false);

    if !st.ready_extras {
        draw_text_clipped(
            surf,
            text,
            i18n::tr_locale(loc, "Asking NFUA Store what is available..."),
            x,
            y,
            12.0,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            Some(clip),
        );
        y += lh12 + px(10.0);
    } else if !ex_avail {
        let err = st
            .extras_state
            .as_ref()
            .and_then(|e| e.error.as_deref())
            .unwrap_or("NFUA Store did not answer.");
        let msg = format!("{err} Nothing to add here now; NFUA Store can add components later.");
        for l in wrap_lines(text, &msg, 12.0, s, FontRole::UiRegular, w) {
            draw_text_clipped(surf, text, &l, x, y, 12.0, s, FontRole::UiRegular, pal.text_dim, Some(clip));
            y += lh12;
        }
        y += px(10.0);
    } else {
        let st_cat = st.starter_state.clone().unwrap_or_default();
        let ex_cat = st.extras_state.clone().unwrap_or_default();

        // 1. Quick Starter Packs
        if !st_cat.packs.is_empty() {
            let pw = draw_text_clipped(
                surf,
                text,
                i18n::tr_locale(loc, "Quick Starter Packs"),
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
                i18n::tr_locale(loc, "(1-click select \u{2014} adjust any app below)"),
                x + pw + px(8.0),
                y + (lh14 - lh11) / 2,
                11.0,
                s,
                FontRole::UiRegular,
                pal.text_dim,
                Some(clip),
            );
            y += lh14 + px(6.0);

            let gap = px(10.0);
            let card_w = (w - gap) / 2;
            let card_h = px(90.0);
            for (i, pack) in st_cat.packs.iter().enumerate() {
                let r = Rect::new(x + (i as i32) * (card_w + gap), y, card_w, card_h);
                let active = st.is_pack_active(&pack.id);
                let bg = if active { pal.tok.accent_soft } else { pal.panel };
                let bcol = if active { pal.accent } else { pal.panel_line };
                let bw = if active { px(2.0).max(2) } else { bw_1 };
                draw_modern_card(surf, r, Some(bg), Some((bcol, bw)), pal, s, Some(clip));
                draw_text_clipped(
                    surf,
                    text,
                    &pack.title,
                    r.x + px(14.0),
                    r.y + px(10.0),
                    13.5,
                    s,
                    FontRole::UiBold,
                    pal.heading,
                    Some(clip),
                );
                let sub_lines = wrap_lines(
                    text,
                    &pack.subtitle,
                    11.0,
                    s,
                    FontRole::UiRegular,
                    r.w - px(28.0),
                );
                let mut sy = r.y + px(30.0);
                for sl in sub_lines.iter().take(2) {
                    draw_text_clipped(
                        surf,
                        text,
                        sl,
                        r.x + px(14.0),
                        sy,
                        11.0,
                        s,
                        FontRole::UiRegular,
                        pal.text_dim,
                        Some(clip),
                    );
                    sy += lh11;
                }
                let act = HitAction::ExTogglePack(pack.id.clone());
                let btn_lbl = if active { "Selected \u{2713}" } else { "Select pack" };
                let btn_w = text.measure_width(btn_lbl, 11.5, s, FontRole::UiBold) + px(26.0);
                let br = Rect::new(r.x + px(14.0), r.bottom() - px(35.0), btn_w, px(26.0));
                draw_seg_button(
                    surf,
                    text,
                    br,
                    btn_lbl,
                    active,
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
            y += card_h + px(10.0);
        }

        // 2. Web browser picker
        if !st_cat.browsers.is_empty() {
            draw_text_clipped(
                surf,
                text,
                i18n::tr_locale(loc, "Web browser"),
                x,
                y,
                14.0,
                s,
                FontRole::UiBold,
                pal.heading,
                Some(clip),
            );
            y += lh14 + px(6.0);

            let rows_n = st_cat.browsers.len().div_ceil(3) as i32;
            let btn_h = px(28.0);
            let bgap = px(6.0);
            let card_h = px(20.0) + rows_n * (btn_h + bgap) + px(28.0) + lh12 + px(8.0);
            let bcard = Rect::new(x, y, w, card_h);
            draw_modern_card(surf, bcard, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, Some(clip));
            let col_w = (bcard.w - px(28.0) - 2 * bgap) / 3;
            for (idx, b) in st_cat.browsers.iter().enumerate() {
                let r_i = (idx / 3) as i32;
                let c_i = (idx % 3) as i32;
                let br = Rect::new(
                    bcard.x + px(14.0) + c_i * (col_w + bgap),
                    bcard.y + px(12.0) + r_i * (btn_h + bgap),
                    col_w,
                    btn_h,
                );
                let txt = if b.installed {
                    format!("{} (installed)", b.title)
                } else {
                    b.title.clone()
                };
                let act = HitAction::ExPickBrowser(b.id.clone());
                let checked = st.chosen_browser.as_deref() == Some(b.id.as_str());
                draw_seg_button(
                    surf,
                    text,
                    br,
                    &txt,
                    checked,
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
            let dp_y = bcard.y + px(12.0) + rows_n * (btn_h + bgap) + px(4.0);
            let dp_r = Rect::new(bcard.x + px(14.0), dp_y, bcard.w - px(28.0), px(24.0));
            let dp_en = st.chosen_browser.is_some();
            draw_toggle_row(
                surf,
                text,
                dp_r,
                "Set chosen browser as default and pin to taskbar",
                st.browser_default_pin,
                dp_en,
                st.hovered == Some(HitAction::ExBrowserDefaultPin),
                pal,
                s,
                Some(clip),
            );
            if let Some(hr) = dp_r.intersect(clip) {
                st.hits.push(HitRegion {
                    rect: hr,
                    action: HitAction::ExBrowserDefaultPin,
                    cursor: if dp_en { CursorKind::Pointer } else { CursorKind::Arrow },
                    enabled: dp_en,
                });
            }
            let bnote = match &st.chosen_browser {
                None => "Optional \u{2014} pick a browser to install or set as default.".to_string(),
                Some(bid) => {
                    let b = st_cat.browsers.iter().find(|x| &x.id == bid);
                    let title = b.map(|x| x.title.as_str()).unwrap_or(bid.as_str());
                    let inst = b.map(|x| x.installed).unwrap_or(false);
                    if inst {
                        if st.browser_default_pin {
                            format!("{title} is installed \u{2014} will be set as default and pinned on Finish.")
                        } else {
                            format!("{title} is already installed.")
                        }
                    } else if st.browser_default_pin {
                        format!("{title} will open in NFUA Store on Finish (set default & pin from Start after install).")
                    } else {
                        format!("{title} will open in NFUA Store on Finish.")
                    }
                }
            };
            let bnote_el = text.elide_right(&bnote, bcard.w - px(28.0), 11.5, s, FontRole::UiRegular);
            draw_text_clipped(
                surf,
                text,
                &bnote_el,
                bcard.x + px(14.0),
                dp_r.bottom() + px(4.0),
                11.5,
                s,
                FontRole::UiRegular,
                pal.text_dim,
                Some(clip),
            );
            y = bcard.bottom() + px(10.0);
        }

        // 3. Curated Categories
        let voice_comp = ex_cat.components.iter().find(|c| c.id == "voice").cloned();
        let mut used_comp_ids = HashSet::new();
        for cat in &st_cat.categories {
            draw_text_clipped(surf, text, &cat.title, x, y, 14.0, s, FontRole::UiBold, pal.heading, Some(clip));
            y += lh14 + px(6.0);

            for it in cat.items.iter().filter(|i| i.prominent) {
                let h = render_app_card(st, surf, text, pal, Rect::new(x, y, w, px(56.0)), it, clip);
                y += h + px(8.0);
            }

            let mut grid_cards: Vec<Result<&starter::AppItem, &extras::ExtraComponent>> = cat
                .items
                .iter()
                .filter(|i| !i.prominent)
                .map(Ok)
                .collect();
            if cat.id == "work" {
                if let Some(ref vc) = voice_comp {
                    used_comp_ids.insert("voice".to_string());
                    grid_cards.push(Err(vc));
                }
            }
            let gap = px(8.0);
            let col_w = (w - gap) / 2;
            let row_card_h = px(58.0);
            for chunk in grid_cards.chunks(2) {
                for (ci, item) in chunk.iter().enumerate() {
                    let r = Rect::new(x + (ci as i32) * (col_w + gap), y, col_w, row_card_h);
                    match item {
                        Ok(app_it) => {
                            render_app_card(st, surf, text, pal, r, app_it, clip);
                        }
                        Err(comp) => {
                            render_extra_card(
                                st,
                                surf,
                                text,
                                pal,
                                r,
                                &comp.id,
                                &comp.name,
                                &comp.detail,
                                &comp.state,
                                Some("NFUA tool"),
                                clip,
                            );
                        }
                    }
                }
                y += row_card_h + gap;
            }
            y += px(6.0);
        }

        // 4. Bundles & remaining single components
        if !ex_cat.bundles.is_empty() {
            draw_text_clipped(surf, text, i18n::tr_locale(loc, "Ready-made sets"), x, y, 14.0, s, FontRole::UiBold, pal.heading, Some(clip));
            y += lh14 + px(6.0);
            for b in &ex_cat.bundles {
                let parts: Vec<String> = b
                    .parts
                    .iter()
                    .map(|p| {
                        if let Some(rest) = p.strip_prefix("apt:") {
                            rest.to_string()
                        } else {
                            ex_cat
                                .components
                                .iter()
                                .find(|c| c.id == *p)
                                .map(|c| c.name.clone())
                                .unwrap_or_else(|| p.clone())
                        }
                    })
                    .collect();
                let r = Rect::new(x, y, w, px(54.0));
                render_extra_card(st, surf, text, pal, r, &b.id, &b.name, &parts.join(", "), "", None, clip);
                y += r.h + px(8.0);
            }
            y += px(4.0);
        }

        let rem_comps: Vec<&extras::ExtraComponent> = ex_cat
            .components
            .iter()
            .filter(|c| !used_comp_ids.contains(&c.id))
            .collect();
        if !rem_comps.is_empty() {
            draw_text_clipped(surf, text, i18n::tr_locale(loc, "Single components"), x, y, 14.0, s, FontRole::UiBold, pal.heading, Some(clip));
            y += lh14 + px(6.0);
            for c in rem_comps {
                let r = Rect::new(x, y, w, px(54.0));
                render_extra_card(st, surf, text, pal, r, &c.id, &c.name, &c.detail, &c.state, None, clip);
                y += r.h + px(8.0);
            }
        }

        draw_text_clipped(
            surf,
            text,
            i18n::tr_locale(loc, "NFUA Store opens after Finish with your picks and confirms before installing."),
            x,
            y + px(2.0),
            11.5,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            Some(clip),
        );
        y += lh12 + px(10.0);
    }

    // Photos and videos import card (when nfua-import is installed)
    if st.import_available {
        let bh = px(66.0) + if st.import_note.is_some() { lh11 + px(4.0) } else { 0 };
        let r = Rect::new(x, y, w, bh);
        draw_modern_card(surf, r, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, Some(clip));
        draw_text_clipped(
            surf,
            text,
            i18n::tr_locale(loc, "Photos and videos"),
            r.x + px(14.0),
            r.y + px(10.0),
            13.5,
            s,
            FontRole::UiBold,
            pal.heading,
            Some(clip),
        );
        let imp_sub = text.elide_right(
            "Copy new photos and videos from a phone, camera or card into Pictures & Videos.",
            (r.w - px(214.0)).max(px(120.0)),
            11.0,
            s,
            FontRole::UiRegular,
        );
        draw_text_clipped(
            surf,
            text,
            &imp_sub,
            r.x + px(14.0),
            r.y + px(31.0),
            11.0,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            Some(clip),
        );
        if let Some(ref note) = st.import_note {
            draw_text_clipped(
                surf,
                text,
                note,
                r.x + px(14.0),
                r.y + px(47.0),
                11.0,
                s,
                FontRole::UiRegular,
                pal.text_dim,
                Some(clip),
            );
        }
        let btn_w = px(184.0);
        let br = Rect::new(r.right() - btn_w - px(14.0), r.y + (r.h - px(30.0)) / 2, btn_w, px(30.0));
        draw_button(
            surf,
            text,
            br,
            i18n::tr_locale(loc, "Import photos & videos..."),
            false,
            true,
            st.hovered == Some(HitAction::ExOpenImport),
            pal,
            s,
            Some(clip),
        );
        if let Some(hr) = br.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: HitAction::ExOpenImport,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
        y = r.bottom() + px(8.0);
    }

    y
}

/// The live "NFUA OS System Update" card at the top of the Apps & Updates page.
#[allow(clippy::too_many_arguments)]
fn render_update_card(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    y: i32,
    w: i32,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let bw_1 = px(1.0).max(1);
    let cl = Some(clip);
    let pad = px(14.0);
    let (_, _, lh13) = text.line_metrics(13.0, s, FontRole::UiBold);
    let (_, _, lh12) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let (_, _, lh11) = text.line_metrics(11.0, s, FontRole::UiRegular);
    let chk = st.upd_check.clone().unwrap_or(UpdateCheck::Checking);
    let title = "NFUA OS System Update";
    match chk {
        UpdateCheck::Available { ref items, size } => {
            let card_h = px(10.0) + lh13 + px(6.0) + lh12 + px(4.0) + (items.len() as i32) * lh11 + px(10.0) + px(26.0) + px(12.0);
            let cr = Rect::new(x, y, w, card_h);
            draw_modern_card(surf, cr, Some(pal.tok.accent_soft), Some((pal.accent, px(2.0).max(2))), pal, s, cl);
            draw_text_clipped(surf, text, title, cr.x + pad, cr.y + px(10.0), 13.0, s, FontRole::UiBold, pal.heading, cl);
            draw_badge(surf, text, cr.right() - pad, cr.y + px(10.0) + lh13 / 2, &os_update::format_size(size), pal.accent, pal.accent_fg, None, true, s, cl);
            let mut ly = cr.y + px(10.0) + lh13 + px(6.0);
            let headline_col = nfua_common_rs::theme::ensure_visible_on_bg(pal.accent, pal.tok.accent_soft, 4.5);
            draw_text_clipped(surf, text, &chk.headline(), cr.x + pad, ly, 12.0, s, FontRole::UiBold, headline_col, cl);
            ly += lh12 + px(4.0);
            for it in items {
                let line = format!("{}: {} \u{2192} {}", it.package, it.installed, it.latest);
                draw_text_clipped(surf, text, &line, cr.x + pad, ly, 11.0, s, FontRole::UiRegular, pal.text_dim, cl);
                ly += lh11;
            }
            ly += px(10.0);
            let lbl = "Update NFUA OS to the latest build on Finish (recommended)";
            let tr = Rect::new(cr.x + pad, ly, px(48.0) + text.measure_width(lbl, 12.0, s, FontRole::UiRegular), px(26.0));
            draw_toggle_row(surf, text, tr, lbl, st.upd_enabled, true, st.hovered == Some(HitAction::UpdToggle), pal, s, cl);
            push_hit(st, tr, clip, HitAction::UpdToggle, true);
            cr.bottom() + px(10.0)
        }
        UpdateCheck::UpToDate { .. } => {
            let card_h = px(10.0) + lh13 + px(12.0);
            let cr = Rect::new(x, y, w, card_h);
            draw_modern_card(surf, cr, Some(pal.panel), Some((pal.good, bw_1)), pal, s, cl);
            draw_text_clipped(surf, text, title, cr.x + pad, cr.y + px(10.0), 13.0, s, FontRole::UiBold, pal.heading, cl);
            draw_badge(surf, text, cr.right() - pad, cr.y + px(10.0) + lh13 / 2, &format!("\u{2713} {}", chk.headline()), pal.good, nfua_common_rs::theme::contrast_ink(pal.good), None, true, s, cl);
            cr.bottom() + px(10.0)
        }
        other => {
            let card_h = px(10.0) + lh13 + px(4.0) + lh12 + px(12.0);
            let cr = Rect::new(x, y, w, card_h);
            draw_modern_card(surf, cr, Some(pal.panel), Some((pal.panel_line, bw_1)), pal, s, cl);
            draw_text_clipped(surf, text, title, cr.x + pad, cr.y + px(10.0), 13.0, s, FontRole::UiBold, pal.heading, cl);
            draw_text_clipped(surf, text, &other.headline(), cr.x + pad, cr.y + px(10.0) + lh13 + px(4.0), 12.0, s, FontRole::UiRegular, pal.text_dim, cl);
            cr.bottom() + px(10.0)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_app_card(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    r: Rect,
    item: &starter::AppItem,
    clip: Rect,
) -> i32 {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let bw_1 = px(1.0).max(1);
    let checked = item.installed || st.checked_apps.contains(&item.id);
    let act = HitAction::ExToggleApp(item.id.clone());
    let hov = !item.installed && st.hovered.as_ref() == Some(&act);
    let bg = if checked && !item.installed {
        pal.tok.accent_soft
    } else if hov {
        pal.tok.hover
    } else {
        pal.panel
    };
    let bcol = if (item.prominent && !item.installed) || (checked && !item.installed) {
        pal.accent
    } else if hov {
        pal.tok.border_strong
    } else {
        pal.panel_line
    };
    draw_modern_card(surf, r, Some(bg), Some((bcol, bw_1)), pal, s, Some(clip));
    let badge_w = if item.installed {
        draw_badge(
            surf,
            text,
            r.right() - px(12.0),
            r.y + px(19.0),
            "Installed",
            pal.pill_bg,
            pal.good,
            Some(pal.pill_border),
            true,
            s,
            Some(clip),
        )
    } else if item.prominent {
        draw_badge(
            surf,
            text,
            r.right() - px(12.0),
            r.y + px(19.0),
            "Recommended",
            pal.accent,
            pal.accent_fg,
            None,
            true,
            s,
            Some(clip),
        )
    } else {
        draw_badge(
            surf,
            text,
            r.right() - px(12.0),
            r.y + px(19.0),
            &item.source,
            pal.pill_bg,
            pal.text_dim,
            Some(pal.pill_border),
            false,
            s,
            Some(clip),
        )
    };

    let cb_r = Rect::new(
        r.x + px(12.0),
        r.y + px(8.0),
        (r.w - px(28.0) - badge_w).max(px(60.0)),
        px(22.0),
    );
    draw_checkbox(
        surf,
        text,
        cb_r,
        &item.title,
        checked,
        !item.installed,
        hov,
        pal,
        s,
        Some(clip),
    );
    if !item.installed {
        if let Some(hr) = r.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: act,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }

    let sub = text.elide_right(&item.summary, r.w - px(44.0), 10.5, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        &sub,
        r.x + px(34.0),
        r.y + px(32.0),
        10.5,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        Some(clip),
    );
    r.h
}

#[allow(clippy::too_many_arguments)]
fn render_extra_card(
    st: &mut WizardState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    r: Rect,
    eid: &str,
    title: &str,
    subtitle: &str,
    state: &str,
    badge: Option<&str>,
    clip: Rect,
) {
    let s = st.scale;
    let px = |v: f32| (v * s).round() as i32;
    let bw_1 = px(1.0).max(1);
    let enabled = state != "installed" && state != "not available";
    let checked = state == "installed" || st.checked_extras.contains(eid);
    let act = HitAction::ExToggleExtra(eid.to_string());
    let hov = enabled && st.hovered.as_ref() == Some(&act);
    let bg = if checked && enabled {
        pal.tok.accent_soft
    } else if hov {
        pal.tok.hover
    } else {
        pal.panel
    };
    let bcol = if checked && enabled {
        pal.accent
    } else if hov {
        pal.tok.border_strong
    } else {
        pal.panel_line
    };
    draw_modern_card(surf, r, Some(bg), Some((bcol, bw_1)), pal, s, Some(clip));
    let lbl = if state == "installed" {
        format!("{title} (installed)")
    } else if state == "not available" {
        format!("{title} (not available: {})", if subtitle.is_empty() { "not now" } else { subtitle })
    } else {
        title.to_string()
    };
    let bw = if enabled {
        if let Some(b) = badge {
            draw_badge(
                surf,
                text,
                r.right() - px(12.0),
                r.y + px(19.0),
                b,
                pal.pill_bg,
                pal.text_dim,
                Some(pal.pill_border),
                false,
                s,
                Some(clip),
            )
        } else {
            0
        }
    } else {
        0
    };
    let cb_r = Rect::new(
        r.x + px(12.0),
        r.y + px(8.0),
        (r.w - px(28.0) - bw).max(px(60.0)),
        px(22.0),
    );
    draw_checkbox(
        surf,
        text,
        cb_r,
        &lbl,
        checked,
        enabled,
        hov,
        pal,
        s,
        Some(clip),
    );
    if enabled {
        if let Some(hr) = r.intersect(clip) {
            st.hits.push(HitRegion {
                rect: hr,
                action: act,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }
    if !subtitle.is_empty() && state != "not available" {
        let sub = text.elide_right(subtitle, r.w - px(44.0), 10.5, s, FontRole::UiRegular);
        draw_text_clipped(
            surf,
            text,
            &sub,
            r.x + px(34.0),
            r.y + px(32.0),
            10.5,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            Some(clip),
        );
    }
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
        ("extras", "Apps & Extras"),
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

    // Explore NFUA OS — Flagship Pure-Rust Quick Launchers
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
        i18n::tr_locale(loc, "(flagship Pure-Rust tools ready now)"),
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

/// One of the four independent Layout & Style controls.
#[derive(Debug, Clone, PartialEq)]
enum LayoutControl {
    TaskbarAlign(String),
    Corners(i32),
    ShellUi(String),
    StartMenu(String),
}

/// The four Layout & Style rows, top to bottom (same wording as Desktop Personalize).
const LAYOUT_ROW_TITLES: [&str; 4] = ["Taskbar alignment", "Corners", "Shell UI style", "Start menu style"];

/// Apply one Layout & Style control live. It records and writes only its own setting (its own
/// key in its own file), so the other three stay exactly as they are. In read-only mode it only
/// previews the choice.
fn apply_layout_control(st: &mut WizardState, ctl: LayoutControl) {
    let (title, label): (&str, String) = match &ctl {
        LayoutControl::TaskbarAlign(a) => {
            let Some(a) = studio::parse_taskbar_alignment(a) else { return };
            st.chosen_taskbar_alignment = Some(a.to_string());
            let lbl = studio::TASKBAR_ALIGNMENTS.iter().find(|(id, _)| *id == a).map(|(_, t)| *t);
            (LAYOUT_ROW_TITLES[0], lbl.unwrap_or(a).to_string())
        }
        LayoutControl::Corners(r) => {
            let Some(spec) = studio::CORNER_RADII.iter().find(|c| c.value == *r) else { return };
            st.chosen_corner_radius = Some(*r);
            (LAYOUT_ROW_TITLES[1], spec.title.to_string())
        }
        LayoutControl::ShellUi(us) => {
            let Some(parsed) = UiStyle::from_str_opt(us) else { return };
            st.chosen_ui_style = Some(parsed.as_str().to_string());
            let lbl = studio::UI_STYLES.iter().find(|u| u.id == parsed.as_str()).map(|u| u.title);
            (LAYOUT_ROW_TITLES[2], lbl.unwrap_or(parsed.as_str()).to_string())
        }
        LayoutControl::StartMenu(l) => {
            let Some(l) = studio::parse_startmenu_layout(l) else { return };
            st.chosen_startmenu_layout = Some(l.to_string());
            let lbl = studio::START_MENU_LAYOUTS.iter().find(|(id, _)| *id == l).map(|(_, t)| *t);
            (LAYOUT_ROW_TITLES[3], lbl.unwrap_or(l).to_string())
        }
    };
    if st.gate_text.is_some() {
        st.look_note = Some((
            format!("Preview: {title} \u{2192} {label} (nothing written in read-only mode)."),
            "dim".into(),
        ));
        return;
    }
    let res = match &ctl {
        LayoutControl::TaskbarAlign(_) => {
            let a = st.chosen_taskbar_alignment.clone().unwrap_or_default();
            studio::write_taskbar_alignment(&a).map(|()| {
                if let Some(ref mut ls) = st.look_state {
                    ls.taskbar_alignment = a;
                }
            })
        }
        LayoutControl::Corners(r) => studio::write_corner_radius(*r).map(|()| {
            if let Some(ref mut ls) = st.look_state {
                ls.corner_radius = *r;
            }
        }),
        LayoutControl::ShellUi(us) => match UiStyle::from_str_opt(us) {
            Some(parsed) => studio::write_ui_style(parsed).map(|()| {
                if let Some(ref mut ls) = st.look_state {
                    ls.ui_style = parsed.as_str().to_string();
                }
            }),
            None => Ok(()),
        },
        LayoutControl::StartMenu(_) => {
            let l = st.chosen_startmenu_layout.clone().unwrap_or_default();
            studio::write_startmenu_layout(&l).map(|()| {
                if let Some(ref mut ls) = st.look_state {
                    ls.startmenu_layout = l;
                }
            })
        }
    };
    st.look_note = Some(match res {
        Ok(()) => {
            st.live_changes_written = true;
            (format!("{title}: {label} \u{2014} applied live."), "good".into())
        }
        Err(e) => (format!("{title}: {}", e.0), "warn".into()),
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
        HitAction::JumpToStep(idx) => {
            if !st.busy && idx < STEPS.len() {
                st.step = idx;
                st.focus = FocusField::None;
            }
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
        HitAction::NetOpenSettings | HitAction::ExOpenNetSettings => {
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
        HitAction::LookTaskbarAlign(a) => apply_layout_control(st, LayoutControl::TaskbarAlign(a)),
        HitAction::LookCorner(r) => apply_layout_control(st, LayoutControl::Corners(r)),
        HitAction::LookUiStyle(us) => apply_layout_control(st, LayoutControl::ShellUi(us)),
        HitAction::LookStartMenu(l) => apply_layout_control(st, LayoutControl::StartMenu(l)),
        HitAction::LookMode(m) => {
            st.light = m == "light";
            st.chosen_mode = Some(m);
            if st.active_preset.is_some_and(|p| p.dark_mode != !st.light) {
                st.active_preset = None;
                st.active_preset_id = None;
            }
        }
        HitAction::LookAccent(hex) => {
            st.chosen_accent = Some(hex);
        }
        HitAction::LookAccentSurfaces => {
            st.chosen_accent_surfaces = !st.chosen_accent_surfaces;
        }
        HitAction::LookFolder(fid) => {
            st.chosen_folder_icons = Some(fid);
        }
        HitAction::LookLiveWallpaper(lwid) => {
            if lwid == "off" {
                st.backdrop_live_scene = None;
            } else {
                let col = st.chosen_live_color.clone().unwrap_or_else(|| "default".to_string());
                st.backdrop_live_scene = Some((lwid.clone(), col));
                st.backdrop_solid = None;
            }
            st.chosen_live_wallpaper = Some(lwid);
        }
        HitAction::LookWallpaper(wid) => {
            if let Some(wp) = st.wp_list.iter().find(|w| w.id == wid) {
                let path = wp.path.clone();
                st.chosen_wallpaper = Some(path.clone());
                st.backdrop_path = Some(path.clone());
                st.backdrop_live_scene = None;
                st.backdrop_solid = None;
                let target_side = (surf.width().max(surf.height())).clamp(640, 1920);
                if st.wp_cache.get_cached(&path, target_side).is_none() {
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        if let Some(img) = DecodedImage::decode_file(&path, target_side) {
                            let _ = tx.send(BgMsg::WallpaperDecoded(path, target_side, img));
                        }
                    });
                }
            }
        }
        HitAction::ExOpenWifi => {
            st.net_user_opened = true;
            st.net_auto_skipped = false;
            st.step = IDX_NET;
        }
        HitAction::ExTogglePack(pid) => {
            st.toggle_pack(&pid);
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
        HitAction::ExToggleApp(aid) => {
            if !st.checked_apps.remove(&aid) {
                st.checked_apps.insert(aid);
            }
        }
        HitAction::ExToggleExtra(eid) => {
            if !st.checked_extras.remove(&eid) {
                st.checked_extras.insert(eid);
            }
        }
        HitAction::ExOpenImport => {
            let r = extras::open_import();
            let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            st.import_note = Some(if ok {
                "Import photos and videos is open.".to_string()
            } else {
                r.get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Import photos and videos did not start.")
                    .to_string()
            });
            st.import_last = Some(r);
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
        HitAction::SysScroll(n) => {
            st.sys_scroll = Some(n);
        }
        HitAction::SysCursor(n) => {
            st.sys_cursor = Some(n);
        }
        HitAction::SysNumlock => {
            let now = st
                .sys_numlock
                .unwrap_or_else(|| st.sys_state.as_ref().map(|s| s.numlock).unwrap_or(true));
            st.sys_numlock = Some(!now);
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
        HitAction::SysKeyboardLayouts => {
            let r = extras::open_tool("nfua-settings", None, &["keyboard-layouts"], "Settings");
            st.sys_kb_note = Some(if r.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                ("Opened Keyboard layouts in Settings.".to_string(), "dim".to_string())
            } else {
                let err = r.get("error").and_then(Value::as_str).unwrap_or("Settings did not start.");
                (err.to_string(), "warn".to_string())
            });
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
    fn quick_card_title_carries_no_stale_release_number() {
        assert_eq!(quick_card_title(None, "Themes"), "NFUA OS \u{b7} Themes");
        assert_eq!(quick_card_title(Some("Obsidian"), "Themes"), "NFUA OS \u{b7} Obsidian");
        assert_eq!(quick_card_title(None, "Теми"), "NFUA OS \u{b7} Теми");
        let src = include_str!("ui.rs");
        assert!(!src.contains(&format!("{} 5.0", "{OS_NAME}")), "no hard-coded release number");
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
        st.hits = vec![hit(100, 100, 50, 50, HitAction::LookAccent("#b146c2".into()), true)];
        st.pointer = Some((120, 120));
        st.hovered = None;
        assert_eq!(refresh_hover(&mut st), Some(CursorKind::Pointer));
        assert_eq!(st.hovered, Some(HitAction::LookAccent("#b146c2".into())));

        // Wheel scroll: the swatch moved away, the pointer did not -> hover is dropped
        st.hits = vec![hit(100, 400, 50, 50, HitAction::LookAccent("#b146c2".into()), true)];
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

    /// Render the Look & Style page on an offscreen surface with real JPEG thumbnails and
    /// check its geometry: nothing clipped, nothing past the right edge, no overlap.
    fn check_look_layout(sw: u32, sh: u32, s: f32, expect_no_scroll: bool) {
        let Some(mut text) = TextEngine::new(None) else {
            eprintln!("no fonts: layout check skipped");
            return;
        };
        let (dir, list) = look_fixture(&format!("{sw}x{sh}"));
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
        // Scroll through the page; keep each control's largest visible rect in page coordinates
        // (a control cut by the scroll clip at one offset is whole at another).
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
        let right_edge = clip.right() - px(12.0);
        // The four Layout & Style rows: Taskbar alignment, Corners, Shell UI style, Start menu style.
        let rows = [
            hits(&|a| matches!(a, HitAction::LookTaskbarAlign(_))),
            hits(&|a| matches!(a, HitAction::LookCorner(_))),
            hits(&|a| matches!(a, HitAction::LookUiStyle(_))),
            hits(&|a| matches!(a, HitAction::LookStartMenu(_))),
        ];
        assert_eq!(rows.iter().map(Vec::len).collect::<Vec<_>>(), vec![2, 4, 2, 2], "{sw}x{sh}@{s}");
        for (i, row) in rows.iter().enumerate() {
            for r in row {
                assert_eq!(r.h, px(30.0), "{sw}x{sh}@{s}: {} button {r:?} clipped", LAYOUT_ROW_TITLES[i]);
                assert!(r.x >= clip.x && r.right() <= right_edge, "{sw}x{sh}@{s}: {r:?} past the edge");
            }
            if i + 1 < rows.len() {
                let bottom = row.iter().map(|r| r.bottom()).max().unwrap();
                let next_top = rows[i + 1].iter().map(|r| r.y).min().unwrap();
                assert!(bottom < next_top, "{sw}x{sh}@{s}: {} sits above {}", LAYOUT_ROW_TITLES[i], LAYOUT_ROW_TITLES[i + 1]);
            }
        }
        let modes = hits(&|a| matches!(a, HitAction::LookMode(_)));
        let layout_bottom = rows[3].iter().map(|r| r.bottom()).max().unwrap();
        assert!(modes.iter().all(|m| m.y > layout_bottom), "Appearance sits below the four controls");
        for r in hits(&|a| matches!(a, HitAction::LookMode(_) | HitAction::LookAccent(_) | HitAction::LookFolder(_))) {
            assert!(r.x >= clip.x && r.right() <= right_edge, "{sw}x{sh}@{s}: {r:?} past the edge");
        }
        let live = hits(&|a| matches!(a, HitAction::LookLiveWallpaper(_)));
        assert_eq!(
            live.len(),
            studio::LIVE_WALLPAPERS.len(),
            "{sw}x{sh}@{s}: Off + all 12 shipped live wallpapers shown"
        );
        for r in &live {
            assert!(r.right() <= right_edge, "{sw}x{sh}@{s}: live wallpaper pill {r:?} past {right_edge}");
            assert!(r.w > px(30.0) && r.h == px(28.0), "pill not clipped: {r:?}");
        }
        let wps = hits(&|a| matches!(a, HitAction::LookWallpaper(_)));
        assert_eq!(wps.len(), list.len());
        for r in &wps {
            assert!(r.right() <= right_edge && r.h == px(80.0), "{sw}x{sh}@{s}: wallpaper card {r:?}");
        }
        // No two clickable things on the page overlap.
        let page: Vec<Rect> = best
            .iter()
            .filter(|(a, _)| {
                matches!(
                    a,
                    HitAction::LookTaskbarAlign(_)
                        | HitAction::LookCorner(_)
                        | HitAction::LookUiStyle(_)
                        | HitAction::LookStartMenu(_)
                        | HitAction::LookMode(_)
                        | HitAction::LookAccent(_)
                        | HitAction::LookFolder(_)
                        | HitAction::LookAccentSurfaces
                        | HitAction::LookLiveWallpaper(_)
                        | HitAction::LookWallpaper(_)
                )
            })
            .map(|(_, r)| *r)
            .collect();
        for (i, a) in page.iter().enumerate() {
            for b in &page[i + 1..] {
                assert!(a.intersect(*b).is_none(), "{sw}x{sh}@{s}: {a:?} overlaps {b:?}");
            }
        }
        // The thumbnails show the JPEG's colours (not an empty / black card).
        let pix = surf.pixels();
        let stride = sw as usize * 4;
        let r0 = wps[0];
        let (cx, cy) = ((r0.x + r0.w / 2) as usize, (r0.y - sc + px(28.0)) as usize);
        let o = cy * stride + cx * 4;
        let (b, g, r) = (pix[o], pix[o + 1], pix[o + 2]);
        assert!(r > 150 && g < 90 && b < 110, "{sw}x{sh}@{s}: crimson thumbnail pixel is ({r},{g},{b})");
        let r1 = wps[3];
        let o = (r1.y - sc + px(28.0)) as usize * stride + (r1.x + r1.w / 2) as usize * 4;
        assert!(pix[o + 1] > 120 && pix[o + 2] < 100, "emerald thumbnail is green");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn look_page_layout_fits_at_100_and_200_percent() {
        check_look_layout(1920, 1080, 1.0, true);
        check_look_layout(3840, 2160, 2.0, true);
        // Small screens scroll, but still never clip a card or push a pill off the edge.
        check_look_layout(1366, 768, 1.0, false);
        check_look_layout(1280, 800, 1.5, false);
    }

    #[test]
    fn look_page_layout_has_no_overlap_or_clipping_from_100_to_200_percent() {
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            // The window's own minimum size at this scale, then common screens.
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
    fn layout_controls_are_four_rows_in_order() {
        assert_eq!(LAYOUT_ROW_TITLES, ["Taskbar alignment", "Corners", "Shell UI style", "Start menu style"]);
        fn lbl(v: &[(&'static str, &'static str)]) -> Vec<&'static str> {
            v.iter().map(|(_, t)| *t).collect()
        }
        assert_eq!(lbl(studio::TASKBAR_ALIGNMENTS), ["Left", "Centered"]);
        assert_eq!(
            studio::CORNER_RADII.iter().map(|c| (c.value, c.title)).collect::<Vec<_>>(),
            [(0, "Sharp (Square)"), (4, "Small"), (8, "Medium"), (12, "Large")]
        );
        assert_eq!(studio::UI_STYLES.iter().map(|u| u.title).collect::<Vec<_>>(), ["Classic", "Titanium Neon"]);
        assert_eq!(lbl(studio::START_MENU_LAYOUTS), ["Classic (2-column)", "Modern (Grid)"]);
    }

    #[test]
    fn each_layout_control_changes_only_its_own_setting() {
        let mut st = dummy_wizard(IDX_LOOK);
        st.gate_text = Some("read-only test".into()); // preview only: nothing is written
        st.look_state = Some(look_state_fixture());
        let base = layout_snapshot(&st);
        assert_eq!(base, ("left".to_string(), 0, "classic".to_string(), "classic".to_string()));

        apply_layout_control(&mut st, LayoutControl::TaskbarAlign("center".into()));
        assert_eq!(layout_snapshot(&st), ("center".into(), 0, "classic".into(), "classic".into()));
        apply_layout_control(&mut st, LayoutControl::Corners(0));
        apply_layout_control(&mut st, LayoutControl::Corners(8));
        assert_eq!(layout_snapshot(&st), ("center".into(), 8, "classic".into(), "classic".into()));
        apply_layout_control(&mut st, LayoutControl::ShellUi("modern".into()));
        assert_eq!(layout_snapshot(&st), ("center".into(), 8, "modern".into(), "classic".into()));
        apply_layout_control(&mut st, LayoutControl::StartMenu("modern".into()));
        assert_eq!(layout_snapshot(&st), ("center".into(), 8, "modern".into(), "modern".into()));
        assert!(st.look_note.as_ref().is_some_and(|(t, k)| t.contains("Start menu style") && k == "dim"));

        // Unknown values are ignored and change nothing.
        apply_layout_control(&mut st, LayoutControl::TaskbarAlign("right".into()));
        apply_layout_control(&mut st, LayoutControl::Corners(5));
        apply_layout_control(&mut st, LayoutControl::ShellUi("neon".into()));
        apply_layout_control(&mut st, LayoutControl::StartMenu("tiles".into()));
        assert_eq!(layout_snapshot(&st), ("center".into(), 8, "modern".into(), "modern".into()));

        // Every one of the 32 combinations is reachable, one click per control, and each click
        // leaves the other three exactly as they were.
        for a in studio::TASKBAR_ALIGNMENTS {
            for c in studio::CORNER_RADII {
                for u in studio::UI_STYLES {
                    for m in studio::START_MENU_LAYOUTS {
                        let before = layout_snapshot(&st);
                        apply_layout_control(&mut st, LayoutControl::TaskbarAlign(a.0.into()));
                        let s1 = layout_snapshot(&st);
                        assert_eq!((s1.1, &s1.2, &s1.3), (before.1, &before.2, &before.3));
                        apply_layout_control(&mut st, LayoutControl::Corners(c.value));
                        let s2 = layout_snapshot(&st);
                        assert_eq!((&s2.0, &s2.2, &s2.3), (&s1.0, &s1.2, &s1.3));
                        apply_layout_control(&mut st, LayoutControl::ShellUi(u.id.into()));
                        let s3 = layout_snapshot(&st);
                        assert_eq!((&s3.0, s3.1, &s3.3), (&s2.0, s2.1, &s2.3));
                        apply_layout_control(&mut st, LayoutControl::StartMenu(m.0.into()));
                        let s4 = layout_snapshot(&st);
                        assert_eq!((&s4.0, s4.1, &s4.2), (&s3.0, s3.1, &s3.2));
                        assert_eq!(s4, (a.0.to_string(), c.value, u.id.to_string(), m.0.to_string()));
                    }
                }
            }
        }
    }

    #[test]
    fn finish_choice_carries_only_the_changed_layout_control() {
        let fresh = || {
            let mut st = dummy_wizard(IDX_LOOK);
            st.gate_text = Some("read-only test".into());
            st.look_state = Some(look_state_fixture());
            st
        };
        let mut st = fresh();
        apply_layout_control(&mut st, LayoutControl::TaskbarAlign("center".into()));
        let c = st.look_choice().expect("a change");
        assert_eq!(c.taskbar_alignment.as_deref(), Some("center"));
        assert!(c.corner_radius.is_none() && c.ui_style.is_none() && c.startmenu_layout.is_none());

        let mut st = fresh();
        apply_layout_control(&mut st, LayoutControl::Corners(12));
        let c = st.look_choice().expect("a change");
        assert_eq!(c.corner_radius, Some(12));
        assert!(c.taskbar_alignment.is_none() && c.ui_style.is_none() && c.startmenu_layout.is_none());

        let mut st = fresh();
        apply_layout_control(&mut st, LayoutControl::ShellUi("modern".into()));
        let c = st.look_choice().expect("a change");
        assert_eq!(c.ui_style.as_deref(), Some("modern"));
        assert!(c.taskbar_alignment.is_none() && c.corner_radius.is_none() && c.startmenu_layout.is_none());

        let mut st = fresh();
        apply_layout_control(&mut st, LayoutControl::StartMenu("modern".into()));
        let c = st.look_choice().expect("a change");
        assert_eq!(c.startmenu_layout.as_deref(), Some("modern"));
        assert!(c.taskbar_alignment.is_none() && c.corner_radius.is_none() && c.ui_style.is_none());

        // Picking the value that is already set is no change at all.
        let mut st = fresh();
        apply_layout_control(&mut st, LayoutControl::TaskbarAlign("left".into()));
        apply_layout_control(&mut st, LayoutControl::StartMenu("classic".into()));
        assert!(st.look_choice().is_none());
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
        assert_eq!(names, ["Display & Power", "Look & Style", "Apps & Updates"]);
        assert_eq!(st.first_step_idx(), IDX_SYS, "Welcome opens on Display & Power");
        assert!(STEPS.iter().all(|(id, title)| !id.contains("keyboard") && !title.contains("Keyboard")));
        // Indices line up with the table: the last step is Apps & Updates (Finish), then the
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
    fn display_page_shows_the_detected_display_and_a_keyboard_layouts_link() {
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
            // Scroll through the page and collect every control at its largest visible size.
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
            assert!(seen.iter().any(|(a, _)| *a == HitAction::SysKeyboardLayouts), "{what}: Keyboard layouts link");
            let right = st.body_clip.right();
            for (a, r) in &seen {
                assert!(r.right() <= right, "{what}: {a:?} {r:?} runs past the page edge {right}");
            }
            // Controls on the same row never overlap.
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
        let mut st = online_wizard(IDX_SYS);
        st.gate_text = Some("read-only test".into());
        st.sys_state = Some(SystemState {
            scale_percent: 100,
            ..Default::default()
        });
        st.ready_sys = true;

        let mut surf = ShmSurface::new_offscreen(1920, 1080);
        render_wizard(&mut st, &mut surf, &mut text);

        // Quick Setup Card exposes 7 quick languages, All-languages button, 6 flagship themes, and 5 showcase wallpapers
        assert_eq!(
            st.hits.iter().filter(|h| matches!(h.action, HitAction::PickLocale(_))).count(),
            7
        );
        assert!(st.hits.iter().any(|h| h.action == HitAction::OpenLangModal));
        assert_eq!(
            st.hits.iter().filter(|h| matches!(h.action, HitAction::PickThemePreset(_))).count(),
            6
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
    fn look_page_renders_all_10_curated_themes_and_5_showcase_wallpapers() {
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
            assert_eq!(themes.len(), 10, "{sw}x{sh}@{s}: expected all 10 curated themes");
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

        // 1. Non-English Apps & Updates step title + zero Skip setup vs Skip this step collision
        for loc in ["en", "uk", "de", "fr", "es", "ja", "ar"] {
            let step_lbl = localized_step_title(loc, IDX_EXTRAS);
            assert!(step_lbl.contains('&'), "{loc}: IDX_EXTRAS title must include Apps & Updates, got {step_lbl:?}");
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

        // 4. Keyboard layouts status note lives in Card 3 (sys_kb_note), separate from Sound output (sys_note)
        let mut st_sys = dummy_wizard(IDX_SYS);
        st_sys.scale = 1.0;
        st_sys.sys_kb_note = Some(("Opened Keyboard layouts in Settings.".into(), "dim".into()));
        st_sys.sys_note = None;
        render_wizard(&mut st_sys, &mut surf, &mut text);
        assert!(st_sys.sys_kb_note.is_some() && st_sys.sys_note.is_none());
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
}
