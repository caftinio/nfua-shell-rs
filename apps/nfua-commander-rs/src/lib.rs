//! NFUA Commander (`nfua-commander-rs`) — Native 200% HiDPI X11 Dual-Pane File Manager.
//!
//! 1:1 visual & behavioral drop-in for `nfua-commander` (`Alt+E`):
//! - Zero-flicker MIT-SHM rendering (`ShmSurface` + dual-mode `CommanderFontEngine` with custom system fonts)
//! - Dark & Light palettes + live shell theme/font-smoothing sync
//! - Independent navigable Left & Right panes with tabs, drive quick-bars, sortable columns,
//!   classic yellow folder icons, inline rename, quick-search/filter, command line, and F3..F8 bar
//! - Non-blocking directory listing & async background Copy/Move/Trash/Delete worker
//! - Drift-free `WindowGeomStore`, `CursorManager`, `ClipboardManager`,
//!   `XdndTarget`, `show_menubar_menu_with_expose`, and strict 90° sharp NFUA 3×3 logo About dialog.

mod archive;
mod dialogs;
mod dialogs_tools;
mod fonts;
mod fs_model;
mod icons;
mod keytext;
mod menus;
mod settings;
mod tools;
mod ui;

use std::collections::HashSet;
use std::env;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering as AtomicOrdering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, OK, REFUSED, USAGE};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuItem, MenuOutcome,
};
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xdnd::{XdndEvent, XdndTarget};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, KeyButMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::archive::{
    extract_member_to_temp, is_browsable_archive, stage_members_for_copy, ArchiveCache,
    ArchiveError, ArchiveVfs,
};
use crate::fonts::CommanderFontEngine;
use crate::fs_model::{
    expand_tilde, is_archive, is_inside, normalize_path, shell_quote, spawn_file_op,
    spawn_file_op_interactive, split_shell_words, DirSizeResult, FileOpKind, FileOpProgress,
    FolderTab, InlineEdit, ListingResult, PanelState, RegionFormat, Side,
};
use crate::icons::CommanderIcons;
use crate::settings::{config_path, find_in_path, key_specs, CommanderSettings, APP_ID, APP_NAME, APP_VERSION};
use crate::tools::MultiRenameItem;
use crate::ui::{
    compute_layout, hit_test, render, CmdLineState, ComputedLayout, HitTarget, RenderState,
    FKEY_LABELS, TOOLBAR_ITEMS,
};

const XK_BACKSPACE: u32 = 0xff08;
const XK_DELETE: u32 = 0xffff;
const XK_INSERT: u32 = 0xff63;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_KP_MULTIPLY: u32 = 0xffaa;
const XK_KP_ADD: u32 = 0xffab;
const XK_KP_SUBTRACT: u32 = 0xffad;

/// Re-read interval of the theme / smoothing / region files when inotify is unavailable.
const LOOK_POLL_FALLBACK: Duration = Duration::from_millis(1200);
/// Progress / busy-cursor refresh while a file operation or a slow folder load runs.
const BUSY_POLL_MS: i32 = 25;

/// Set by SIGTERM / SIGINT while the main loop sleeps in `poll(2)`.
static QUIT_SIGNAL: AtomicBool = AtomicBool::new(false);
/// True only while the main loop sleeps; a signal outside it (a modal dialog is open, or a
/// frame is being drawn) keeps the default "terminate now" behaviour.
static IN_IDLE_WAIT: AtomicBool = AtomicBool::new(false);
static SIG_WAKE_RX: AtomicI32 = AtomicI32::new(-1);
static SIG_WAKE_TX: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_quit_signal(sig: libc::c_int) {
    if !IN_IDLE_WAIT.load(AtomicOrdering::SeqCst) {
        // SAFETY: signal(2) and raise(3) are async-signal-safe.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
        return;
    }
    QUIT_SIGNAL.store(true, AtomicOrdering::SeqCst);
    let fd = SIG_WAKE_TX.load(AtomicOrdering::SeqCst);
    if fd >= 0 {
        let b = 1u8;
        // SAFETY: write(2) is async-signal-safe; a full non-blocking pipe just drops the byte.
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

/// SIGTERM / SIGINT while idle end the main loop cleanly (window geometry + settings saved).
fn install_quit_signals() {
    let mut fds = [-1i32; 2];
    // SAFETY: `fds` is a valid 2-element array; the handler only touches atomics + write(2).
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) == 0 {
            SIG_WAKE_RX.store(fds[0], AtomicOrdering::SeqCst);
            SIG_WAKE_TX.store(fds[1], AtomicOrdering::SeqCst);
        }
        let h = on_quit_signal as *const () as usize as libc::sighandler_t;
        libc::signal(libc::SIGTERM, h);
        libc::signal(libc::SIGINT, h);
    }
}

fn quit_signal_fd() -> i32 {
    SIG_WAKE_RX.load(AtomicOrdering::SeqCst)
}

fn stop_requested() -> bool {
    QUIT_SIGNAL.load(AtomicOrdering::SeqCst)
}

/// Files whose changes restyle the window: shell theme, shell fonts, shell locale, region, user fontconfig.
fn look_watch_paths() -> Vec<PathBuf> {
    vec![
        nfua_common_rs::theme::theme_file(),
        nfua_common_rs::theme::fonts_file(),
        nfua_common_rs::i18n::locale_file(),
        RegionFormat::config_file(),
        nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Config)
            .join("fontconfig")
            .join("fonts.conf"),
    ]
}

/// `poll(2)` timeout of the main loop: 0 with a buffered X event, a short tick while work runs
/// in the background, the time left until the fallback re-read without inotify, else forever.
fn idle_timeout_ms(event_buffered: bool, busy: bool, fallback_left: Option<Duration>) -> i32 {
    if event_buffered {
        return 0;
    }
    if busy {
        return BUSY_POLL_MS;
    }
    match fallback_left {
        Some(left) => (left.as_millis().min(i32::MAX as u128) as i32).max(1),
        None => -1,
    }
}
const XK_KP_DIVIDE: u32 = 0xffaf;
const XK_F1: u32 = 0xffbe;
const XK_F2: u32 = 0xffbf;
const XK_F3: u32 = 0xffc0;
const XK_F4: u32 = 0xffc1;
const XK_F5: u32 = 0xffc2;
const XK_F6: u32 = 0xffc3;
const XK_F7: u32 = 0xffc4;
const XK_F8: u32 = 0xffc5;
const XK_F9: u32 = 0xffc6;
const XK_F10: u32 = 0xffc7;
const XK_F12: u32 = 0xffc9;
const XK_ISO_LEFT_TAB: u32 = 0xfe20;

const HELP_TEXT: &str = "\
usage: nfua-commander [FOLDER_OR_FILE [FOLDER]]   open a dual-pane window
       nfua-commander --status                    JSON status of running window
       nfua-commander --get KEY                   read setting value
       nfua-commander --set KEY VALUE             update setting value
       nfua-commander --keys [--json]             list setting keys
       nfua-commander --copy PATH... | --cut PATH...
       nfua-commander --paste FOLDER
       nfua-commander --quit                      close running instance
       nfua-commander --standalone                run isolated (no single-instance IPC)
       nfua-commander --shot PNG                  render first frame to PNG and exit
       nfua-commander --theme dark|light|follow   override color scheme
       nfua-commander --help                      show this help
Exit codes: 0 ok, 1 refused, 2 bad usage, 3 no running window.";

struct CliArgs {
    paths: Vec<String>,
    standalone: bool,
    shot: Option<PathBuf>,
    theme_override: Option<String>,
}

fn parse_cli(argv: &[String]) -> Result<Option<CliArgs>, i32> {
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        println!("{HELP_TEXT}");
        return Err(OK);
    }
    if let Some(first) = argv.first().map(|s| s.as_str()) {
        match first {
            "--status" => return Err(run_cli_status()),
            "--get" => return Err(run_cli_get(&argv[1..])),
            "--set" => return Err(run_cli_set(&argv[1..])),
            "--keys" => return Err(run_cli_keys(&argv[1..])),
            "--quit" => return Err(run_cli_quit()),
            "--copy" | "--cut" | "--paste" => return Err(run_cli_hook(&first[2..], &argv[1..])),
            _ => {}
        }
    }

    let mut out = CliArgs {
        paths: Vec::new(),
        standalone: false,
        shot: None,
        theme_override: None,
    };
    let mut i = 0;
    while i < argv.len() {
        let a = &argv[i];
        match a.as_str() {
            "--standalone" => out.standalone = true,
            "--shot" => {
                i += 1;
                let Some(p) = argv.get(i) else {
                    eprintln!("nfua-commander: --shot requires a file path");
                    return Err(USAGE);
                };
                out.shot = Some(PathBuf::from(p));
            }
            "--theme" => {
                i += 1;
                let Some(t) = argv.get(i) else {
                    eprintln!("nfua-commander: --theme requires dark|light|follow");
                    return Err(USAGE);
                };
                if !matches!(t.as_str(), "dark" | "light" | "follow") {
                    eprintln!("nfua-commander: invalid --theme {t:?}");
                    return Err(USAGE);
                }
                out.theme_override = Some(t.clone());
            }
            s if s.starts_with('-') && s != "-" => {
                eprintln!("nfua-commander: unknown option {s:?} (use --help)");
                return Err(USAGE);
            }
            path => {
                let p = path.strip_prefix("file://").unwrap_or(path);
                out.paths.push(p.to_string());
            }
        }
        i += 1;
    }
    Ok(Some(out))
}

fn run_cli_status() -> i32 {
    let settings = CommanderSettings::load();
    let cfg = config_path();
    let sock = ipc::socket_path(APP_ID, false);
    let req = json!({"cmd": "status"}).to_string();
    match ipc::ask(&sock, &req, Duration::from_millis(700)) {
        AskResult::Reply(r) => {
            if let Ok(mut v) = serde_json::from_str::<Value>(&r) {
                if let Some(obj) = v.as_object_mut() {
                    obj.remove("ok");
                    obj.insert("version".into(), json!(APP_VERSION));
                    obj.insert("config".into(), json!(cfg.display().to_string()));
                }
                println!("{v}");
                return OK;
            }
        }
        AskResult::NoServer | AskResult::NoReply => {}
    }
    let out = json!({
        "running": false,
        "socket": APP_ID,
        "version": APP_VERSION,
        "config": cfg.display().to_string(),
        "theme": settings.resolved_theme_name(None),
        "theme_setting": settings.theme_mode,
        "font_family": settings.font_family,
        "font_size": settings.font_size,
        "font_bold": settings.font_bold,
        "viewer_font_family": settings.viewer_font_family,
        "viewer_font_size": settings.viewer_font_size,
        "left": settings.left_path,
        "right": settings.right_path,
        "active": settings.active,
    });
    println!("{out}");
    OK
}

fn run_cli_get(rest: &[String]) -> i32 {
    let Some(key) = rest.first() else {
        eprintln!("nfua-commander: --get requires KEY");
        return USAGE;
    };
    let sock = ipc::socket_path(APP_ID, false);
    let req = format!("GET {key}");
    if let AskResult::Reply(r) = ipc::ask(&sock, &req, Duration::from_millis(500)) {
        if let Ok(v) = serde_json::from_str::<Value>(&r) {
            if v.get("ok").and_then(|x| x.as_bool()) == Some(true) {
                if let Some(val) = v.get("value") {
                    println!("{}", format_json_scalar(val));
                    return OK;
                }
            } else if let Some(err) = v.get("error").and_then(|x| x.as_str()) {
                eprintln!("nfua-commander: {err}");
                return REFUSED;
            }
        }
    }
    let settings = CommanderSettings::load();
    match settings.get_key(key) {
        Some(val) => {
            println!("{}", format_json_scalar(&val));
            OK
        }
        None => {
            eprintln!("nfua-commander: unknown key {key:?}");
            REFUSED
        }
    }
}

fn run_cli_set(rest: &[String]) -> i32 {
    if rest.is_empty() {
        eprintln!("nfua-commander: --set requires KEY VALUE or KEY=VALUE");
        return USAGE;
    }
    let pairs: Vec<(String, String)> = if rest.len() == 2 && !rest[0].contains('=') {
        vec![(rest[0].clone(), rest[1].clone())]
    } else {
        let mut out = Vec::new();
        for item in rest {
            let Some((k, v)) = item.split_once('=') else {
                eprintln!("nfua-commander: invalid --set argument {item:?}");
                return USAGE;
            };
            out.push((k.to_string(), v.to_string()));
        }
        out
    };

    let mut settings = CommanderSettings::load();
    for (k, v) in &pairs {
        if let Err(e) = settings.set_key(k, v) {
            eprintln!("nfua-commander: {e}");
            return REFUSED;
        }
    }
    if let Err(e) = settings.save() {
        eprintln!("nfua-commander: cannot save settings: {e}");
        return REFUSED;
    }
    // Notify running instance if any
    let sock = ipc::socket_path(APP_ID, false);
    for (k, v) in &pairs {
        let _ = ipc::ask(&sock, &format!("SET {k} {v}"), Duration::from_millis(400));
    }
    OK
}

fn run_cli_keys(rest: &[String]) -> i32 {
    let specs = key_specs();
    if rest.iter().any(|a| a == "--json") {
        let mut map = serde_json::Map::new();
        for (k, spec) in &specs {
            map.insert(
                k.clone(),
                json!({
                    "kind": spec.kind_name(),
                    "help": spec.help_text(),
                }),
            );
        }
        println!("{}", Value::Object(map));
    } else {
        println!("| Key | Type | Description |");
        println!("|---|---|---|");
        for (k, spec) in &specs {
            println!("| `{k}` | {} | {} |", spec.kind_name(), spec.help_text());
        }
    }
    let _ = cli::OK;
    OK
}

fn run_cli_quit() -> i32 {
    let sock = ipc::socket_path(APP_ID, false);
    match ipc::ask(&sock, "QUIT", Duration::from_millis(800)) {
        AskResult::Reply(_) => OK,
        _ => OK,
    }
}

fn run_cli_hook(cmd: &str, rest: &[String]) -> i32 {
    let abs: Vec<String> = rest
        .iter()
        .map(|p| {
            let pb = PathBuf::from(p);
            let full = if pb.is_absolute() {
                pb
            } else {
                env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(pb)
            };
            normalize_path(&full).display().to_string()
        })
        .collect();
    let sock = ipc::socket_path(APP_ID, false);
    let req = json!({"cmd": cmd, "paths": abs}).to_string();
    match ipc::ask(&sock, &req, Duration::from_secs(5)) {
        AskResult::Reply(r) => match serde_json::from_str::<Value>(&r) {
            Ok(v) if v.get("ok").and_then(|x| x.as_bool()) == Some(true) => OK,
            Ok(v) => {
                eprintln!(
                    "nfua-commander: {}",
                    v.get("error").and_then(|x| x.as_str()).unwrap_or("failed")
                );
                REFUSED
            }
            Err(_) => {
                eprintln!("nfua-commander: invalid response from running instance");
                3
            }
        },
        AskResult::NoServer | AskResult::NoReply => {
            eprintln!("nfua-commander: no running window answers on {APP_ID}");
            3
        }
    }
}

fn format_json_scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Application State & Event Loop
// ---------------------------------------------------------------------------

struct RenderFonts {
    ui: TextEngine,
    panel: CommanderFontEngine,
    ui_family: Option<String>,
}

impl RenderFonts {
    fn new(settings: &CommanderSettings) -> Option<Self> {
        let fam = settings.effective_font_family();
        let mut ui = TextEngine::new(fam).or_else(|| TextEngine::new(None))?;
        if let Some(smooth) = settings.smooth_fonts {
            ui.set_mode(if smooth {
                TextMode::Smooth
            } else {
                TextMode::HardPixel
            });
        }
        let panel = CommanderFontEngine::new(
            fam,
            settings.effective_viewer_font_family(),
            ui.mode(),
        )?;
        Some(Self {
            ui,
            panel,
            ui_family: fam.map(String::from),
        })
    }

    fn refresh_ui_font(&mut self, family: Option<&str>) {
        let want = family.map(String::from);
        if self.ui_family == want {
            return;
        }
        let mode = self.ui.mode();
        if let Some(mut next) = TextEngine::new(family).or_else(|| TextEngine::new(None)) {
            next.set_mode(mode);
            self.ui = next;
            self.ui_family = want;
        }
    }

    fn apply_from_settings(&mut self, settings: &CommanderSettings) {
        let fam = settings.effective_font_family();
        self.panel.set_panel_font(fam);
        self.panel
            .set_viewer_font(settings.effective_viewer_font_family());
        self.refresh_ui_font(fam);
    }

    fn reload_smoothing(&mut self) -> bool {
        let prev = self.ui.mode();
        self.ui.reload_smoothing();
        let cur = self.ui.mode();
        self.panel.set_mode(cur);
        cur != prev
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragMode {
    None,
    Splitter,
    ColDivider { side: Side, col: usize, start_x: i32, orig_widths: [i32; 3] },
    Scrollbar { side: Side, grab_offset: i32 },
}

struct CommanderApp {
    settings: CommanderSettings,
    theme_override: Option<String>,
    light: bool,
    region: RegionFormat,
    scale: f32,
    width: i32,
    height: i32,
    left: PanelState,
    right: PanelState,
    cmd: CmdLineState,
    hover: HitTarget,
    active_menu: Option<usize>,
    drag: DragMode,
    layout: ComputedLayout,
    dirty: bool,
    quit: bool,
    last_click: Option<(Instant, HitTarget)>,
    last_mask: String,
    clipboard_paths: Vec<PathBuf>,
    clipboard_cut: bool,
    load_tx: mpsc::Sender<ListingResult>,
    load_rx: mpsc::Receiver<ListingResult>,
    size_tx: mpsc::Sender<DirSizeResult>,
    size_rx: mpsc::Receiver<DirSizeResult>,
    active_op: Option<Arc<FileOpProgress>>,
    archive_cache: ArchiveCache,
    last_theme_check: Instant,
    last_locale: String,
}

impl CommanderApp {
    fn new(settings: CommanderSettings, theme_override: Option<String>, scale: f32, w: i32, h: i32) -> Self {
        let light = settings.is_light(theme_override.as_deref());
        let region = RegionFormat::detect();
        let (load_tx, load_rx) = mpsc::channel();
        let (size_tx, size_rx) = mpsc::channel();

        let mut left = PanelState::new(
            Side::Left,
            settings.show_hidden,
            settings.natural_sort,
            settings.dir_in_ext,
        );
        let mut right = PanelState::new(
            Side::Right,
            settings.show_hidden,
            settings.natural_sort,
            settings.dir_in_ext,
        );
        left.sort_col = settings.left_sort_col;
        left.sort_desc = settings.left_sort_desc;
        left.col_widths = settings.left_col_widths;
        right.sort_col = settings.right_sort_col;
        right.sort_desc = settings.right_sort_desc;
        right.col_widths = settings.right_col_widths;

        let active_right = settings.active == "right";
        left.is_active = !active_right;
        right.is_active = active_right;

        // Restore saved tabs if > 1
        if settings.left_tabs.len() > 1 {
            left.tabs = settings
                .left_tabs
                .iter()
                .map(|p| FolderTab::new(PathBuf::from(p), left.sort_col, left.sort_desc))
                .collect();
            left.cur_tab = settings.left_tab.min(left.tabs.len() - 1);
        }
        if settings.right_tabs.len() > 1 {
            right.tabs = settings
                .right_tabs
                .iter()
                .map(|p| FolderTab::new(PathBuf::from(p), right.sort_col, right.sort_desc))
                .collect();
            right.cur_tab = settings.right_tab.min(right.tabs.len() - 1);
        }

        Self {
            settings,
            theme_override,
            light,
            region,
            scale,
            width: w,
            height: h,
            left,
            right,
            cmd: CmdLineState::default(),
            hover: HitTarget::None,
            active_menu: None,
            drag: DragMode::None,
            layout: ComputedLayout::default(),
            dirty: true,
            quit: false,
            last_click: None,
            last_mask: "*.*".to_string(),
            clipboard_paths: Vec::new(),
            clipboard_cut: false,
            load_tx,
            load_rx,
            size_tx,
            size_rx,
            active_op: None,
            archive_cache: ArchiveCache::default(),
            last_theme_check: Instant::now(),
            last_locale: i18n::active_locale().to_string(),
        }
    }

    fn format_viewer_label(&self) -> String {
        let fam = if crate::fonts::is_system_default_font(&self.settings.viewer_font_family) {
            i18n::tr(crate::fonts::SYSTEM_DEFAULT_FONT)
        } else {
            self.settings.viewer_font_family.as_str()
        };
        format!("{fam} {} {}", self.settings.viewer_font_size, i18n::tr("pt"))
    }

    fn active_side(&self) -> Side {
        if self.left.is_active {
            Side::Left
        } else {
            Side::Right
        }
    }

    fn panel(&self, side: Side) -> &PanelState {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }

    fn panel_mut(&mut self, side: Side) -> &mut PanelState {
        match side {
            Side::Left => &mut self.left,
            Side::Right => &mut self.right,
        }
    }

    fn active_panel(&self) -> &PanelState {
        self.panel(self.active_side())
    }

    fn set_active(&mut self, side: Side) {
        let changed = self.active_side() != side;
        self.left.is_active = side == Side::Left;
        self.right.is_active = side == Side::Right;
        if changed {
            self.dirty = true;
        }
    }

    fn visible_rows(&self, side: Side) -> usize {
        let r = match side {
            Side::Left => self.layout.left.visible_rows,
            Side::Right => self.layout.right.visible_rows,
        };
        r.max(10)
    }

    fn navigate(&mut self, side: Side, target: PathBuf, select: Option<String>, add_history: bool) {
        let tx = self.load_tx.clone();
        let vis = self.visible_rows(side);
        let fast = self
            .panel_mut(side)
            .start_load(target, select, add_history, false, tx);
        if let Some(res) = fast {
            self.panel_mut(side).apply_listing(res, vis);
        }
        self.dirty = true;
    }

    fn navigate_to_item(&mut self, side: Side, raw: &str) {
        let p = expand_tilde(raw);
        let full = if p.is_absolute() {
            p
        } else {
            self.panel(side).path.join(p)
        };
        let norm = normalize_path(&full);
        if norm.is_dir() {
            self.navigate(side, norm, None, true);
        } else if norm.exists() {
            let parent = norm
                .parent()
                .unwrap_or_else(|| Path::new("/"))
                .to_path_buf();
            let name = norm
                .file_name()
                .map(|s| s.to_string_lossy().into_owned());
            self.navigate(side, parent, name, true);
        } else {
            self.navigate(side, norm, None, true);
        }
    }

    fn reload_panel(&mut self, side: Side, select: Option<String>) {
        if let Some(vfs) = self.panel(side).archive_vfs.clone() {
            self.archive_cache.invalidate(&vfs.archive_path);
            let show_hidden = self.panel(side).show_hidden;
            let vis = self.visible_rows(side);
            if let Ok(idx) = self.archive_cache.load(&vfs.archive_path) {
                let entries = idx.list_entries(&vfs.inner_dir, show_hidden);
                self.panel_mut(side)
                    .apply_archive_listing(vfs, entries, select.as_deref(), vis);
                self.dirty = true;
                return;
            }
        }
        let path = self.panel(side).path.clone();
        let tx = self.load_tx.clone();
        let vis = self.visible_rows(side);
        let fast = self.panel_mut(side).start_load(path, select, false, true, tx);
        if let Some(res) = fast {
            self.panel_mut(side).apply_listing(res, vis);
        }
        self.dirty = true;
    }

    fn go_up(&mut self, side: Side) {
        if let Some(vfs) = self.panel(side).archive_vfs.clone() {
            let show_hidden = self.panel(side).show_hidden;
            let vis = self.visible_rows(side);
            if let Some((parent_vfs, exited_dir)) = vfs.parent_vfs() {
                if let Ok(idx) = self.archive_cache.load(&parent_vfs.archive_path) {
                    let entries = idx.list_entries(&parent_vfs.inner_dir, show_hidden);
                    self.panel_mut(side).apply_archive_listing(
                        parent_vfs,
                        entries,
                        Some(&exited_dir),
                        vis,
                    );
                    self.dirty = true;
                    return;
                }
            }
            // Exit archive root back out to real filesystem folder containing the archive
            let arc_name = vfs
                .archive_path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned());
            let parent_dir = vfs
                .archive_path
                .parent()
                .unwrap_or_else(|| Path::new("/"))
                .to_path_buf();
            self.navigate(side, parent_dir, arc_name, true);
            return;
        }
        let p = self.panel(side).path.clone();
        if p != Path::new("/") {
            let sel = p.file_name().map(|s| s.to_string_lossy().into_owned());
            let parent = p.parent().unwrap_or_else(|| Path::new("/")).to_path_buf();
            self.navigate(side, parent, sel, true);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn enter_archive_vfs(
        &mut self,
        side: Side,
        vfs: ArchiveVfs,
        select: Option<&str>,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        fonts: &mut RenderFonts,
        repaint: &mut dyn FnMut(),
    ) {
        let show_hidden = self.panel(side).show_hidden;
        let vis = self.visible_rows(side);
        let arc_name = vfs
            .archive_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| vfs.archive_path.display().to_string());
        loop {
            match self.archive_cache.load(&vfs.archive_path) {
                Ok(idx) => {
                    let entries = idx.list_entries(&vfs.inner_dir, show_hidden);
                    self.panel_mut(side)
                        .apply_archive_listing(vfs, entries, select, vis);
                    self.dirty = true;
                    return;
                }
                Err(ArchiveError::NeedPassword { wrong }) => {
                    if let Some(pw) = dialogs_tools::show_password_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        self.scale,
                        self.light,
                        &arc_name,
                        wrong,
                        repaint,
                    ) {
                        self.archive_cache.set_password(&vfs.archive_path, pw);
                    } else {
                        return;
                    }
                }
                Err(ArchiveError::Message(msg)) => {
                    dialogs::show_message_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        self.scale,
                        self.light,
                        i18n::tr(APP_NAME),
                        &format!("{}: \"{arc_name}\"\n{msg}", i18n::tr("Cannot read archive")),
                        repaint,
                    );
                    return;
                }
            }
        }
    }

    /// Unpack (Alt+F9): extract the whole archive into `dest` the same way F5 copies out
    /// of a browsed archive, so existing files raise the File Exists dialog instead of
    /// being replaced, and errors are shown.
    #[allow(clippy::too_many_arguments)]
    fn unpack_archive(
        &mut self,
        archive: &Path,
        dest: PathBuf,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        fonts: &mut RenderFonts,
        repaint: &mut dyn FnMut(),
    ) {
        let arc_name = archive
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| archive.display().to_string());
        let fail = |app: &mut Self, fonts: &mut RenderFonts, repaint: &mut dyn FnMut(), msg: String| {
            dialogs::show_message_dialog(
                conn,
                screen_num,
                win,
                &mut fonts.ui,
                app.scale,
                app.light,
                i18n::tr(APP_NAME),
                &msg,
                repaint,
            );
        };
        if !is_browsable_archive(&arc_name) {
            fail(self, fonts, repaint, format!("{}: \"{arc_name}\"", i18n::tr("Unsupported")));
            return;
        }
        let top: Vec<String> = loop {
            match self.archive_cache.load(archive) {
                Ok(idx) => break archive_top_level(idx),
                Err(ArchiveError::NeedPassword { wrong }) => {
                    let Some(pw) = dialogs_tools::show_password_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        self.scale,
                        self.light,
                        &arc_name,
                        wrong,
                        repaint,
                    ) else {
                        return;
                    };
                    self.archive_cache.set_password(archive, pw);
                }
                Err(ArchiveError::Message(msg)) => {
                    fail(
                        self,
                        fonts,
                        repaint,
                        format!("{}: \"{arc_name}\"\n{msg}", i18n::tr("Cannot read archive")),
                    );
                    return;
                }
            }
        };
        if top.is_empty() {
            fail(
                self,
                fonts,
                repaint,
                format!("\"{arc_name}\": {}", i18n::tr("archive is empty")),
            );
            return;
        }
        // "Unpack multi-item archives into subfolder": loose files of a multi-item archive
        // land in `<target>/<archive name>/` instead of being spread over the target.
        let dest = if self.settings.unpack_subfolder && top.len() > 1 {
            dest.join(unpack_subfolder_name(&arc_name))
        } else {
            dest
        };
        if fs::symlink_metadata(&dest)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            fail(
                self,
                fonts,
                repaint,
                format!(
                    "{}: \"{}\"",
                    i18n::tr("Refusing to unpack through symlink"),
                    dest.display()
                ),
            );
            return;
        }
        if let Err(e) = fs::create_dir_all(&dest) {
            fail(
                self,
                fonts,
                repaint,
                format!("{}: \"{}\"\n{e}", i18n::tr("Failed"), dest.display()),
            );
            return;
        }
        if let Some((tmp_root, staged)) =
            self.stage_members_with_pw(archive, &top, "", conn, screen_num, win, fonts, repaint)
        {
            let op = spawn_file_op_interactive(FileOpKind::Copy, staged, Some(dest), None, false, Some(tmp_root));
            self.run_file_op_modal(op, conn, screen_num, win, fonts, repaint);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn extract_member_with_pw(
        &mut self,
        archive_path: &Path,
        inner_path: &str,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        fonts: &mut RenderFonts,
        repaint: &mut dyn FnMut(),
    ) -> Option<(PathBuf, PathBuf)> {
        let arc_name = archive_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| archive_path.display().to_string());
        loop {
            let pw = self.archive_cache.get_password(archive_path).map(str::to_string);
            match extract_member_to_temp(archive_path, inner_path, pw.as_deref()) {
                Ok(pair) => return Some(pair),
                Err(ArchiveError::NeedPassword { wrong }) => {
                    let new_pw = dialogs_tools::show_password_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        self.scale,
                        self.light,
                        &arc_name,
                        wrong,
                        repaint,
                    )?;
                    self.archive_cache.set_password(archive_path, new_pw);
                }
                Err(ArchiveError::Message(msg)) => {
                    dialogs::show_message_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        self.scale,
                        self.light,
                        i18n::tr(APP_NAME),
                        &format!("{}: \"{arc_name}\"\n{msg}", i18n::tr("Archive extraction failed")),
                        repaint,
                    );
                    return None;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_members_with_pw(
        &mut self,
        archive_path: &Path,
        inner_paths: &[String],
        base_inner_dir: &str,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        fonts: &mut RenderFonts,
        repaint: &mut dyn FnMut(),
    ) -> Option<(PathBuf, Vec<PathBuf>)> {
        let arc_name = archive_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| archive_path.display().to_string());
        loop {
            let pw = self.archive_cache.get_password(archive_path).map(str::to_string);
            match stage_members_for_copy(archive_path, inner_paths, base_inner_dir, pw.as_deref()) {
                Ok(pair) => return Some(pair),
                Err(ArchiveError::NeedPassword { wrong }) => {
                    let new_pw = dialogs_tools::show_password_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        self.scale,
                        self.light,
                        &arc_name,
                        wrong,
                        repaint,
                    )?;
                    self.archive_cache.set_password(archive_path, new_pw);
                }
                Err(ArchiveError::Message(msg)) => {
                    dialogs::show_message_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        self.scale,
                        self.light,
                        i18n::tr(APP_NAME),
                        &format!("{}: \"{arc_name}\"\n{msg}", i18n::tr("Archive extraction failed")),
                        repaint,
                    );
                    return None;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_file_op_modal(
        &mut self,
        op: Arc<FileOpProgress>,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        fonts: &mut RenderFonts,
        repaint: &mut dyn FnMut(),
    ) {
        let bg = dialogs_tools::show_file_op_progress_modal(
            conn,
            screen_num,
            win,
            &mut fonts.ui,
            self.scale,
            self.light,
            &op,
            &self.region,
            repaint,
        );
        if bg {
            self.active_op = Some(op);
            self.dirty = true;
            return;
        }
        let done_set: HashSet<PathBuf> = op
            .done_sources
            .lock()
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default();
        for s in [Side::Left, Side::Right] {
            let p = self.panel_mut(s);
            if !p.marked.is_empty() {
                p.saved_marks = p.marked.clone();
                let done_names: HashSet<String> = p
                    .all_entries
                    .iter()
                    .filter(|e| done_set.contains(&e.path))
                    .map(|e| e.name.clone())
                    .collect();
                p.marked.retain(|n| !done_names.contains(n));
            }
        }
        let errs: Vec<String> = op
            .errors
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default();
        if !errs.is_empty() {
            let body = if errs.len() == 1 {
                errs[0].clone()
            } else {
                format!(
                    "{}\n{}",
                    i18n::tr("One or more items could not be processed:"),
                    errs.iter().take(6).cloned().collect::<Vec<_>>().join("\n")
                )
            };
            dialogs::show_message_dialog(
                conn,
                screen_num,
                win,
                &mut fonts.ui,
                self.scale,
                self.light,
                i18n::tr(APP_NAME),
                &body,
                repaint,
            );
        }
        self.reload_panel(Side::Left, None);
        self.reload_panel(Side::Right, None);
        self.dirty = true;
    }

    fn go_back(&mut self, side: Side) {
        let next = {
            let p = self.panel_mut(side);
            if let Some(prev) = p.back.pop() {
                p.fwd.push(p.path.clone());
                let sel = p.positions.get(&prev).cloned();
                Some((prev, sel))
            } else {
                None
            }
        };
        if let Some((path, sel)) = next {
            self.navigate(side, path, sel, false);
        }
    }

    fn go_forward(&mut self, side: Side) {
        let next = {
            let p = self.panel_mut(side);
            if let Some(nxt) = p.fwd.pop() {
                p.back.push(p.path.clone());
                let sel = p.positions.get(&nxt).cloned();
                Some((nxt, sel))
            } else {
                None
            }
        };
        if let Some((path, sel)) = next {
            self.navigate(side, path, sel, false);
        }
    }

    fn swap_panels(&mut self) {
        let lp = self.left.path.clone();
        let rp = self.right.path.clone();
        let lc = self.left.current_entry().filter(|e| !e.up).map(|e| e.name.clone());
        let rc = self.right.current_entry().filter(|e| !e.up).map(|e| e.name.clone());
        self.navigate(Side::Left, rp, rc, true);
        self.navigate(Side::Right, lp, lc, true);
        let other = self.active_side().other();
        self.set_active(other);
    }

    fn switch_tab(&mut self, side: Side, idx: usize) {
        if let Some((path, sel)) = self.panel_mut(side).switch_tab_state(idx) {
            self.navigate(side, path, sel, false);
        }
        self.dirty = true;
    }

    fn new_tab(&mut self, side: Side, path: Option<PathBuf>) {
        let idx = self.panel_mut(side).new_tab(path);
        self.switch_tab(side, idx);
    }

    fn close_tab(&mut self, side: Side, idx: Option<usize>) {
        let target = idx.unwrap_or(self.panel(side).cur_tab);
        if let Some(new_cur) = self.panel_mut(side).close_tab(target) {
            let t = self.panel(side).tabs[new_cur].clone();
            self.navigate(side, t.path, t.cursor, false);
        }
        self.dirty = true;
    }

    fn poll_background(&mut self) {
        while let Ok(res) = self.load_rx.try_recv() {
            let side = res.side;
            let vis = self.visible_rows(side);
            self.panel_mut(side).apply_listing(res, vis);
            self.dirty = true;
        }
        while let Ok(res) = self.size_rx.try_recv() {
            let side = res.side;
            let vis = self.visible_rows(side);
            self.panel_mut(side).apply_dir_size(res, vis);
            self.dirty = true;
        }
        if let Some(op) = self.active_op.clone() {
            self.dirty = true;
            if op.done.load(AtomicOrdering::Acquire) {
                let done_set: HashSet<PathBuf> = op
                    .done_sources
                    .lock()
                    .map(|v| v.iter().cloned().collect())
                    .unwrap_or_default();
                for side in [Side::Left, Side::Right] {
                    let p = self.panel_mut(side);
                    if !p.marked.is_empty() {
                        p.saved_marks = p.marked.clone();
                        let done_names: HashSet<String> = p
                            .all_entries
                            .iter()
                            .filter(|e| done_set.contains(&e.path))
                            .map(|e| e.name.clone())
                            .collect();
                        p.marked.retain(|n| !done_names.contains(n));
                    }
                }
                self.active_op = None;
                self.reload_panel(Side::Left, None);
                self.reload_panel(Side::Right, None);
            }
        }
    }

    fn sync_settings_from_state(&mut self) {
        self.settings.show_hidden = self.left.show_hidden;
        self.settings.dir_in_ext = self.left.dir_in_ext;
        self.settings.natural_sort = self.left.natural_sort;
        self.settings.active = self.active_side().as_str().to_string();
        self.settings.left_path = self.left.path.display().to_string();
        self.settings.right_path = self.right.path.display().to_string();
        self.settings.left_cursor = self
            .left
            .current_entry()
            .filter(|e| !e.up)
            .map(|e| e.name.clone())
            .unwrap_or_default();
        self.settings.right_cursor = self
            .right
            .current_entry()
            .filter(|e| !e.up)
            .map(|e| e.name.clone())
            .unwrap_or_default();
        self.settings.left_sort_col = self.left.sort_col;
        self.settings.left_sort_desc = self.left.sort_desc;
        self.settings.right_sort_col = self.right.sort_col;
        self.settings.right_sort_desc = self.right.sort_desc;
        self.settings.left_col_widths = self.left.col_widths;
        self.settings.right_col_widths = self.right.col_widths;
        self.settings.left_tabs = if self.left.tabs.len() > 1 {
            self.left
                .tabs
                .iter()
                .map(|t| t.path.display().to_string())
                .collect()
        } else {
            Vec::new()
        };
        self.settings.left_tab = self.left.cur_tab;
        self.settings.right_tabs = if self.right.tabs.len() > 1 {
            self.right
                .tabs
                .iter()
                .map(|t| t.path.display().to_string())
                .collect()
        } else {
            Vec::new()
        };
        self.settings.right_tab = self.right.cur_tab;
    }

    fn status_json(&self) -> Value {
        let jobs = usize::from(self.active_op.is_some());
        json!({
            "ok": true,
            "running": true,
            "pid": process::id(),
            "socket": APP_ID,
            "active": self.active_side().as_str(),
            "left": self.left.path.display().to_string(),
            "right": self.right.path.display().to_string(),
            "left_count": self.left.entries.len(),
            "right_count": self.right.entries.len(),
            "left_cursor": self.left.cursor_row,
            "right_cursor": self.right.cursor_row,
            "left_marked": self.left.marked.len(),
            "right_marked": self.right.marked.len(),
            "tabs_left": self.left.tabs.len(),
            "tabs_right": self.right.tabs.len(),
            "file_jobs": jobs,
            "clipboard_files": self.clipboard_paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "theme": if self.light { "light" } else { "dark" },
            "theme_setting": self.settings.theme_mode,
            "font_family": self.settings.font_family,
            "font_size": self.settings.font_size,
            "font_bold": self.settings.font_bold,
            "viewer_font_family": self.settings.viewer_font_family,
            "viewer_font_size": self.settings.viewer_font_size,
            "version": APP_VERSION,
            "config": config_path().display().to_string(),
        })
    }

    fn relayout(&mut self, text: &mut CommanderFontEngine) {
        self.layout = compute_layout(
            self.width,
            self.height,
            self.scale,
            self.settings.logical_font_px(),
            self.settings.panel_bold,
            self.settings.split_ratio,
            &self.left,
            &self.right,
            text,
        );
    }

    fn relayout_and_clamp(&mut self, text: &mut CommanderFontEngine) {
        self.relayout(text);
        let prev_l = self.left.scroll_row;
        let prev_r = self.right.scroll_row;
        let mut ls = self.left.scroll_row as i32;
        let mut rs = self.right.scroll_row as i32;
        VScrollbar::clamp_to_optional(&mut ls, self.layout.left.vscroll.as_ref());
        VScrollbar::clamp_to_optional(&mut rs, self.layout.right.vscroll.as_ref());
        self.left.scroll_row = ls.max(0) as usize;
        self.right.scroll_row = rs.max(0) as usize;
        if self.left.scroll_row != prev_l || self.right.scroll_row != prev_r {
            self.relayout(text);
        }
    }

    fn apply_scale_change(
        &mut self,
        new_scale: f32,
        text: &mut CommanderFontEngine,
        icons: &mut CommanderIcons,
    ) {
        self.scale = new_scale;
        icons.clear();
        self.hover = HitTarget::None;
        self.active_menu = None;
        self.drag = DragMode::None;
        self.left.drop_hover_row = None;
        self.right.drop_hover_row = None;
        self.relayout(text);
        self.dirty = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn render_and_present(
        &mut self,
        conn: &RustConnection,
        win: Window,
        gc: u32,
        depth: u8,
        surf: &mut ShmSurface,
        text: &mut CommanderFontEngine,
        icons: &mut CommanderIcons,
    ) {
        surf.ensure_size(conn, self.width.max(1) as u32, self.height.max(1) as u32);
        self.relayout_and_clamp(text);
        let rs = RenderState {
            left: &self.left,
            right: &self.right,
            settings: &self.settings,
            cmd: &self.cmd,
            light: self.light,
            region: &self.region,
            hover: self.hover,
            active_menu: self.active_menu,
            active_op: self.active_op.as_deref(),
        };
        render(surf, &self.layout, &rs, text, icons);
        let _ = surf.present(conn, win, gc, depth);
        self.dirty = false;
    }

    fn spawn_detached(args: &[String], cwd: &Path) {
        if args.is_empty() {
            return;
        }
        let mut cmd = Command::new(&args[0]);
        cmd.args(&args[1..])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, _) in env::vars_os() {
            let k = k.to_string_lossy();
            if k.starts_with("TWINCMD_") || k.starts_with("TW_") {
                cmd.env_remove(k.as_ref());
            }
        }
        // A reaper thread waits for the child, so finished programs never stay zombies.
        let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
    }

    fn open_terminal(&self, argv: Option<&[String]>) {
        let cwd = &self.active_panel().path;
        let args: Vec<String> = if find_in_path("xfce4-terminal").is_some() {
            let mut v = vec![
                "xfce4-terminal".into(),
                format!("--working-directory={}", cwd.display()),
            ];
            if let Some(a) = argv {
                v.push("--hold".into());
                v.push("-x".into());
                v.extend(a.iter().cloned());
            }
            v
        } else {
            let term = find_in_path("x-terminal-emulator")
                .map(|_| "x-terminal-emulator")
                .unwrap_or("xterm");
            let mut v = vec![term.into()];
            if let Some(a) = argv {
                if term == "xterm" {
                    v.push("-hold".into());
                }
                v.push("-e".into());
                v.extend(a.iter().cloned());
            }
            v
        };
        Self::spawn_detached(&args, cwd);
    }
}

fn has_desktop_trusted_xattr(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut buf = [0u8; 16];
    let n = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c"user.nfua.desktop.trusted".as_ptr().cast(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n <= 0 {
        return false;
    }
    let val = String::from_utf8_lossy(&buf[..n as usize]);
    matches!(val.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
}

fn is_exec_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn is_untrusted_desktop_file(path: &Path) -> bool {
    let is_desktop = path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("desktop"));
    if !is_desktop {
        return false;
    }
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = resolved.to_string_lossy();
    if ["/run/media/", "/media/", "/mnt/", "/tmp/"]
        .iter()
        .any(|p| s.starts_with(p))
    {
        return true;
    }
    let home = nfua_common_rs::paths::home_dir();
    let trusted_dirs = [
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
        home.join(".local/share/applications"),
    ];
    let in_trusted = trusted_dirs.iter().any(|d| {
        let dc = fs::canonicalize(d).unwrap_or_else(|_| d.clone());
        resolved.starts_with(&dc)
    });
    !(in_trusted || (has_desktop_trusted_xattr(&resolved) && is_exec_file(&resolved)))
}

fn is_untrusted_appimage(path: &Path) -> bool {
    let is_appimage = path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("appimage"));
    if !is_appimage {
        return false;
    }
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let home = nfua_common_rs::paths::home_dir();
    let trusted = [home.join(".local/bin"), home.join("Applications")];
    let in_trusted = trusted.iter().any(|d| {
        let dc = fs::canonicalize(d).unwrap_or_else(|_| d.clone());
        resolved.starts_with(&dc)
    });
    !(in_trusted && is_exec_file(&resolved))
}

fn format_clipboard_uri_list(paths: &[PathBuf]) -> String {
    nfua_common_rs::xdnd::format_uri_list(paths)
        .trim_end_matches(&['\r', '\n'][..])
        .to_string()
}

impl CommanderApp {
    fn open_file(&self, path: &Path) {
        if is_untrusted_desktop_file(path) || is_untrusted_appimage(path) {
            return;
        }
        let dir = path.parent().unwrap_or_else(|| Path::new("/"));
        let args = vec!["xdg-open".to_string(), path.display().to_string()];
        Self::spawn_detached(&args, dir);
    }

    #[allow(clippy::too_many_arguments)]
    fn open_file_confirmed(
        &self,
        path: &Path,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        fonts: &mut RenderFonts,
        repaint: &mut dyn FnMut(),
    ) {
        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        if is_untrusted_desktop_file(path) {
            let heading = format!("Run untrusted launcher \"{fname}\"?");
            let opts = nfua_common_rs::dialogs::ConfirmOpts {
                title: i18n::tr(APP_NAME),
                heading: &heading,
                body: "This .desktop launcher is outside trusted application folders. Only run it if you trust its source.",
                confirm_label: i18n::tr("Run"),
                cancel_label: i18n::tr("Cancel"),
                danger: true,
            };
            if !nfua_common_rs::dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win,
                &mut fonts.ui,
                self.scale,
                self.light,
                &opts,
                repaint,
            ) {
                return;
            }
            let dir = path.parent().unwrap_or_else(|| Path::new("/"));
            let args = vec!["xdg-open".to_string(), path.display().to_string()];
            Self::spawn_detached(&args, dir);
            return;
        }
        if is_untrusted_appimage(path) {
            // Hand off to nfua-install if available; otherwise prompt explicitly before running.
            let install_bin = nfua_common_rs::paths::resolve_applet_bin("nfua-install");
            if install_bin.is_file()
                && install_bin
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.starts_with("nfua-install"))
            {
                let dir = path.parent().unwrap_or_else(|| Path::new("/"));
                let args = vec![
                    install_bin.display().to_string(),
                    path.display().to_string(),
                ];
                Self::spawn_detached(&args, dir);
                return;
            }
            let heading = format!("Run AppImage \"{fname}\"?");
            let opts = nfua_common_rs::dialogs::ConfirmOpts {
                title: i18n::tr(APP_NAME),
                heading: &heading,
                body: "This AppImage is outside ~/.local/bin and ~/Applications. Only run it if you trust its source.",
                confirm_label: i18n::tr("Run"),
                cancel_label: i18n::tr("Cancel"),
                danger: true,
            };
            if !nfua_common_rs::dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win,
                &mut fonts.ui,
                self.scale,
                self.light,
                &opts,
                repaint,
            ) {
                return;
            }
            let dir = path.parent().unwrap_or_else(|| Path::new("/"));
            let args = vec![path.display().to_string()];
            Self::spawn_detached(&args, dir);
            return;
        }
        self.open_file(path);
    }

    fn open_editor(&self, paths: &[PathBuf]) {
        let mut args = split_shell_words(&self.settings.editor);
        if args.is_empty() {
            args.push("xdg-open".into());
        }
        for p in paths {
            args.push(p.display().to_string());
        }
        let cwd = paths
            .first()
            .and_then(|p| p.parent())
            .unwrap_or(&self.active_panel().path);
        Self::spawn_detached(&args, cwd);
    }

    fn append_to_cmdline(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        if !self.cmd.text.is_empty() && !self.cmd.text.ends_with(' ') {
            self.cmd.text.push(' ');
        }
        self.cmd.text.push_str(s);
        self.cmd.text.push(' ');
        self.cmd.cursor = self.cmd.text.chars().count();
        self.dirty = true;
    }

    fn run_cmdline(&mut self, in_terminal: bool) {
        let cmd = self.cmd.text.trim().to_string();
        if cmd.is_empty() {
            return;
        }
        self.settings.cmd_history.retain(|x| x != &cmd);
        self.settings.cmd_history.insert(0, cmd.clone());
        self.settings.cmd_history.truncate(50);
        self.cmd.text.clear();
        self.cmd.cursor = 0;
        self.cmd.focused = false;
        self.dirty = true;

        let side = self.active_side();
        if cmd == "cd" || cmd.starts_with("cd ") {
            let rest = cmd[2..].trim();
            let args = split_shell_words(rest);
            let target = args.first().map(|s| s.as_str()).unwrap_or("~");
            if target == "-" {
                self.go_back(side);
            } else {
                self.navigate_to_item(side, target);
            }
            return;
        }
        let cwd = self.active_panel().path.clone();
        if in_terminal {
            let argv = vec!["bash".into(), "-c".into(), cmd];
            self.open_terminal(Some(&argv));
        } else {
            let argv = vec!["bash".into(), "-c".into(), cmd];
            Self::spawn_detached(&argv, &cwd);
        }
    }

    fn set_clipboard_files(
        &mut self,
        conn: &RustConnection,
        win: Window,
        clip: &mut ClipboardManager,
        paths: Vec<PathBuf>,
        cut: bool,
    ) {
        let uri_list = format_clipboard_uri_list(&paths);
        clip.set_uri_list(conn, win, uri_list);
        self.clipboard_paths = paths;
        self.clipboard_cut = cut;
    }

    fn paste_files_into(&mut self, dest_dir: PathBuf) -> bool {
        if self.clipboard_paths.is_empty() || !dest_dir.is_dir() {
            return false;
        }
        let srcs = self.clipboard_paths.clone();
        let cut = self.clipboard_cut;
        let same_dir = srcs
            .iter()
            .all(|s| s.parent().map(|p| p == dest_dir).unwrap_or(false));
        if cut && same_dir {
            return false;
        }
        let kind = if cut { FileOpKind::Move } else { FileOpKind::Copy };
        self.active_op = Some(spawn_transfer_op(kind, srcs, dest_dir, same_dir && !cut));
        if cut {
            self.clipboard_paths.clear();
            self.clipboard_cut = false;
        }
        self.dirty = true;
        true
    }

    fn compare_dirs(&mut self) -> bool {
        let lf: std::collections::HashMap<String, (u64, i64)> = self
            .left
            .entries
            .iter()
            .filter(|e| !e.is_dir && !e.up)
            .map(|e| (e.name.clone(), (e.size, e.mtime)))
            .collect();
        let rf: std::collections::HashMap<String, (u64, i64)> = self
            .right
            .entries
            .iter()
            .filter(|e| !e.is_dir && !e.up)
            .map(|e| (e.name.clone(), (e.size, e.mtime)))
            .collect();
        self.left.marked.clear();
        self.right.marked.clear();
        for (n, &(lsz, lmt)) in &lf {
            match rf.get(n) {
                None => {
                    self.left.marked.insert(n.clone());
                }
                Some(&(rsz, rmt)) => {
                    if (lmt - rmt).abs() > 2 {
                        if lmt > rmt {
                            self.left.marked.insert(n.clone());
                        } else {
                            self.right.marked.insert(n.clone());
                        }
                    } else if lsz != rsz {
                        self.left.marked.insert(n.clone());
                        self.right.marked.insert(n.clone());
                    }
                }
            }
        }
        for n in rf.keys() {
            if !lf.contains_key(n) {
                self.right.marked.insert(n.clone());
            }
        }
        self.dirty = true;
        self.left.marked.is_empty() && self.right.marked.is_empty()
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_ipc_line(
        &mut self,
        line: &str,
        conn: &RustConnection,
        root: Window,
        win: Window,
        clip: &mut ClipboardManager,
        icons: &mut CommanderIcons,
        fonts: &mut RenderFonts,
    ) -> String {
        let trimmed = line.trim();
        if trimmed == "PING" {
            return "PONG".to_string();
        }
        if trimmed == "QUIT" {
            self.quit = true;
            return "OK".to_string();
        }
        if trimmed == "STATUS" {
            return self.status_json().to_string();
        }
        if let Some(key) = trimmed.strip_prefix("GET ") {
            return match self.settings.get_key(key.trim()) {
                Some(v) => json!({"ok": true, "value": v}).to_string(),
                None => json!({"ok": false, "error": format!("unknown key {:?}", key.trim())}).to_string(),
            };
        }
        if let Some(rest) = trimmed.strip_prefix("SET ") {
            if let Some((k, v)) = rest.split_once(' ') {
                return match self.settings.set_key(k.trim(), v.trim()) {
                    Ok(val) => {
                        self.apply_settings_live(icons, fonts);
                        let _ = self.settings.save();
                        json!({"ok": true, "value": val}).to_string()
                    }
                    Err(e) => json!({"ok": false, "error": e}).to_string(),
                };
            }
            return json!({"ok": false, "error": "SET needs KEY VALUE"}).to_string();
        }

        if let Ok(req) = serde_json::from_str::<Value>(trimmed) {
            if let Some(cmd) = req.get("cmd").and_then(|x| x.as_str()) {
                if cmd == "status" {
                    return self.status_json().to_string();
                }
                let paths: Vec<PathBuf> = req
                    .get("paths")
                    .and_then(|x| x.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(PathBuf::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let hook_root = env::var("TWINCMD_HOOK_ROOT").ok().map(PathBuf::from);
                for p in &paths {
                    if !p.is_absolute() {
                        return json!({"ok": false, "error": "paths must be absolute"}).to_string();
                    }
                    if let Some(ref hr) = hook_root {
                        if !is_inside(p, hr) {
                            return json!({"ok": false, "error": "path outside TWINCMD_HOOK_ROOT"}).to_string();
                        }
                    }
                }
                match cmd {
                    "copy" | "cut" => {
                        if paths.is_empty() || paths.iter().any(|p| fs::symlink_metadata(p).is_err()) {
                            return json!({"ok": false, "error": "no such file"}).to_string();
                        }
                        self.set_clipboard_files(conn, win, clip, paths, cmd == "cut");
                        return json!({
                            "ok": true,
                            "clipboard_files": self.clipboard_paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>()
                        })
                        .to_string();
                    }
                    "paste" => {
                        if paths.len() != 1 || !paths[0].is_dir() {
                            return json!({"ok": false, "error": "paste needs one existing folder"}).to_string();
                        }
                        if self.clipboard_paths.is_empty() {
                            return json!({"ok": false, "error": "the clipboard holds no files"}).to_string();
                        }
                        let ok = self.paste_files_into(paths[0].clone());
                        return json!({"ok": ok}).to_string();
                    }
                    _ => return json!({"ok": false, "error": format!("unknown cmd {cmd:?}")}).to_string(),
                }
            }
            if let Some(args) = req.get("args").and_then(|x| x.as_array()) {
                let strs: Vec<String> = args
                    .iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect();
                let active = self.active_side();
                if let Some(a0) = strs.first() {
                    self.navigate_to_item(active, a0);
                }
                if let Some(a1) = strs.get(1) {
                    self.navigate_to_item(active.other(), a1);
                }
                window_geom::raise_and_activate(conn, root, win);
                return "OK".to_string();
            }
        }
        "PONG".to_string()
    }

    fn apply_settings_live(&mut self, icons: &mut CommanderIcons, fonts: &mut RenderFonts) {
        self.light = self.settings.is_light(self.theme_override.as_deref());
        let sh = self.settings.show_hidden;
        let nat = self.settings.natural_sort;
        let die = self.settings.dir_in_ext;
        let mut need_reload = false;
        for p in [&mut self.left, &mut self.right] {
            if p.show_hidden != sh {
                p.show_hidden = sh;
                need_reload = true;
            }
            p.natural_sort = nat;
            p.dir_in_ext = die;
            p.rebuild();
        }
        fonts.apply_from_settings(&self.settings);
        icons.clear();
        if need_reload {
            self.reload_panel(Side::Left, None);
            self.reload_panel(Side::Right, None);
        }
        self.dirty = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_action(
        &mut self,
        id: &str,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        gc: u32,
        depth: u8,
        surf: &mut ShmSurface,
        fonts: &mut RenderFonts,
        icons: &mut CommanderIcons,
        clip: &mut ClipboardManager,
    ) {
        let side = self.active_side();
        let other = side.other();
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
        };

        if let Some(idx_s) = id.strip_prefix("start:") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                if let Some(line) = self.settings.start_menu.get(idx) {
                    if let Some((_, raw_cmd)) = line.split_once('=') {
                        let cwd = self.active_panel().path.clone();
                        let cur = self
                            .active_panel()
                            .current_entry()
                            .filter(|e| !e.up)
                            .map(|e| shell_quote(&e.name))
                            .unwrap_or_default();
                        let tgt = shell_quote(&self.panel(other).path.display().to_string());
                        let cwd_q = shell_quote(&cwd.display().to_string());
                        let expanded = expand_start_menu_cmd(raw_cmd, &cwd_q, &cur, &tgt);
                        Self::spawn_detached(&["bash".into(), "-c".into(), expanded], &cwd);
                    }
                }
            }
            return;
        }

        if let Some(idx_s) = id.strip_prefix("hot_go:") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                if let Some(p) = self.settings.hotlist.get(idx).cloned() {
                    self.navigate(side, PathBuf::from(p), None, true);
                }
            }
            return;
        }

        if let Some(idx_s) = id.strip_prefix("cmdhist:") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                if let Some(cmd) = self.settings.cmd_history.get(idx).cloned() {
                    self.cmd.text = cmd;
                    self.cmd.cursor = self.cmd.text.chars().count();
                    self.cmd.focused = true;
                    self.dirty = true;
                }
            }
            return;
        }

        if let Some(idx_s) = id.strip_prefix("tab_close:") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                self.close_tab(side, Some(idx));
            }
            return;
        }
        if let Some(idx_s) = id.strip_prefix("tab_close_others:") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                self.switch_tab(side, idx);
                self.panel_mut(side).close_other_tabs();
                self.dirty = true;
            }
            return;
        }

        match id {
            "open" => {
                self.open_current_with_ui(side, conn, screen_num, win, fonts, &mut repaint);
            }
            "enter_archive" => {
                if !self.panel(side).in_archive() {
                    if let Some(e) = self.panel(side).current_entry().cloned() {
                        if !e.up && !e.is_dir && is_archive(&e.name) {
                            self.enter_archive_vfs(
                                side,
                                ArchiveVfs::root(e.path),
                                None,
                                conn,
                                screen_num,
                                win,
                                fonts,
                                &mut repaint,
                            );
                        }
                    }
                }
            }
            "view" => {
                if let Some(e) = self.active_panel().current_entry().cloned() {
                    if e.is_dir || e.up {
                        self.open_current_with_ui(side, conn, screen_num, win, fonts, &mut repaint);
                    } else if let Some(vfs) = self.active_panel().archive_vfs.clone() {
                        if let Some(inner) = e.archive_inner.as_deref() {
                            if let Some((tmp_dir, extracted)) = self.extract_member_with_pw(
                                &vfs.archive_path,
                                inner,
                                conn,
                                screen_num,
                                win,
                                fonts,
                                &mut repaint,
                            ) {
                                let viewer_label = self.format_viewer_label();
                                dialogs::show_lister_dialog(
                                    conn,
                                    screen_num,
                                    win,
                                    &mut fonts.ui,
                                    &mut fonts.panel,
                                    self.settings.viewer_logical_font_px(),
                                    &viewer_label,
                                    self.scale,
                                    self.light,
                                    &extracted,
                                    &mut repaint,
                                );
                                let _ = fs::remove_dir_all(&tmp_dir);
                                self.dirty = true;
                            }
                        }
                    } else {
                        let viewer_label = self.format_viewer_label();
                        dialogs::show_lister_dialog(
                            conn,
                            screen_num,
                            win,
                            &mut fonts.ui,
                            &mut fonts.panel,
                            self.settings.viewer_logical_font_px(),
                            &viewer_label,
                            self.scale,
                            self.light,
                            &e.path,
                            &mut repaint,
                        );
                        self.dirty = true;
                    }
                }
            }
            "open_with" => {
                if !self.active_panel().in_archive() {
                    if let Some(e) = self.active_panel().current_entry().filter(|x| !x.up && !x.is_dir).cloned() {
                        if let Some(argv) = dialogs_tools::show_open_with_dialog(
                            conn,
                            screen_num,
                            win,
                            &mut fonts.ui,
                            self.scale,
                            self.light,
                            &e.path,
                            &mut repaint,
                        ) {
                            let cwd = self.active_panel().path.clone();
                            Self::spawn_detached(&argv, &cwd);
                        }
                        self.dirty = true;
                    }
                }
            }
            "multi_rename" => {
                if self.active_panel().in_archive() {
                    dialogs::show_message_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        self.scale,
                        self.light,
                        i18n::tr(APP_NAME),
                        i18n::tr("Multi-Rename Tool is only available on real filesystem folders."),
                        &mut repaint,
                    );
                    return;
                }
                let p = self.active_panel();
                let ents: Vec<_> = if !p.marked.is_empty() {
                    p.entries
                        .iter()
                        .filter(|e| !e.up && p.marked.contains(&e.name))
                        .cloned()
                        .collect()
                } else {
                    p.entries
                        .iter()
                        .filter(|e| !e.up && !e.is_dir)
                        .cloned()
                        .collect()
                };
                if ents.is_empty() {
                    return;
                }
                let items: Vec<MultiRenameItem> = ents
                    .into_iter()
                    .map(|e| MultiRenameItem {
                        folder: e
                            .path
                            .parent()
                            .unwrap_or_else(|| Path::new("/"))
                            .to_path_buf(),
                        old_name: e.name,
                        is_dir: e.is_dir,
                        mtime: e.mtime,
                    })
                    .collect();
                if dialogs_tools::show_multi_rename_dialog(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    items,
                    &mut repaint,
                ) {
                    self.reload_panel(Side::Left, None);
                    self.reload_panel(Side::Right, None);
                }
                self.dirty = true;
            }
            "compare_content" => {
                let src = self.panel(side);
                let dst = self.panel(other);
                let sel_files: Vec<_> = src
                    .selected_entries()
                    .into_iter()
                    .filter(|e| !e.is_dir && e.archive_inner.is_none())
                    .collect();
                let pair = if sel_files.len() == 2 && src.marked.len() == 2 {
                    Some((sel_files[0].path.clone(), sel_files[1].path.clone()))
                } else {
                    match src.current_entry().filter(|e| !e.up && !e.is_dir && e.archive_inner.is_none()) {
                        None => {
                            dialogs::show_message_dialog(
                                conn,
                                screen_num,
                                win,
                                &mut fonts.ui,
                                self.scale,
                                self.light,
                                i18n::tr(APP_NAME),
                                i18n::tr("Put the cursor on a file (or mark two files) to compare by content."),
                                &mut repaint,
                            );
                            None
                        }
                        Some(e) => {
                            let other_ent = dst
                                .entries
                                .iter()
                                .find(|o| !o.up && !o.is_dir && o.archive_inner.is_none() && o.name == e.name)
                                .or_else(|| {
                                    dst.current_entry()
                                        .filter(|o| !o.up && !o.is_dir && o.archive_inner.is_none())
                                });
                            match other_ent {
                                Some(o) if o.path != e.path => {
                                    if side == Side::Right {
                                        Some((o.path.clone(), e.path.clone()))
                                    } else {
                                        Some((e.path.clone(), o.path.clone()))
                                    }
                                }
                                _ => {
                                    dialogs::show_message_dialog(
                                        conn,
                                        screen_num,
                                        win,
                                        &mut fonts.ui,
                                        self.scale,
                                        self.light,
                                        i18n::tr(APP_NAME),
                                        i18n::tr("No second file found in the opposite panel.\nPlace its cursor on the second file, or mark two files in this panel."),
                                        &mut repaint,
                                    );
                                    None
                                }
                            }
                        }
                    }
                };
                if let Some((a, b)) = pair {
                    dialogs_tools::show_compare_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        &mut fonts.panel,
                        self.settings.viewer_logical_font_px(),
                        self.scale,
                        self.light,
                        &a,
                        &b,
                        &mut repaint,
                    );
                    self.dirty = true;
                }
            }
            "chmod" => {
                if self.active_panel().in_archive() {
                    return;
                }
                let paths: Vec<PathBuf> = self
                    .active_panel()
                    .selected_entries()
                    .into_iter()
                    .map(|e| e.path)
                    .collect();
                if paths.is_empty() {
                    return;
                }
                if dialogs_tools::show_chmod_dialog(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    &paths,
                    &mut repaint,
                ) {
                    self.reload_panel(Side::Left, None);
                    self.reload_panel(Side::Right, None);
                }
                self.dirty = true;
            }
            "edit" => {
                let paths: Vec<PathBuf> = self
                    .active_panel()
                    .selected_entries()
                    .into_iter()
                    .filter(|e| !e.is_dir)
                    .map(|e| e.path)
                    .collect();
                if !paths.is_empty() {
                    self.open_editor(&paths);
                }
            }
            "new_file" => {
                if let Some(name) = dialogs::show_text_input_dialog(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    i18n::tr("Edit new file"),
                    i18n::tr("New file name:"),
                    "new.txt",
                    true,
                    &mut repaint,
                ) {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        let p = self.active_panel().path.join(trimmed);
                        if !p.exists() {
                            if let Some(par) = p.parent() {
                                let _ = fs::create_dir_all(par);
                            }
                            let _ = fs::OpenOptions::new().create(true).append(true).open(&p);
                        }
                        self.reload_panel(side, Some(trimmed.to_string()));
                        self.open_editor(&[p]);
                    }
                }
            }
            "copy" | "copy_same" | "move" => {
                let is_move = id == "move";
                let same_dir = id == "copy_same";
                let ents = self.active_panel().selected_entries();
                if ents.is_empty() {
                    return;
                }
                if let Some(vfs) = self.active_panel().archive_vfs.clone() {
                    if is_move {
                        dialogs::show_message_dialog(
                            conn,
                            screen_num,
                            win,
                            &mut fonts.ui,
                            self.scale,
                            self.light,
                            i18n::tr(APP_NAME),
                            i18n::tr("Moving directly out of an archive is read-only. Use F5 Copy to extract."),
                            &mut repaint,
                        );
                        return;
                    }
                    let dst_dir = self.panel(other).path.clone();
                    let prompt = if ents.len() == 1 {
                        format!("{} \"{}\":", i18n::tr("Extract"), ents[0].name)
                    } else {
                        format!("{} ({}):", i18n::tr("Extract"), ents.len())
                    };
                    let initial = format!("{}/", dst_dir.display().to_string().trim_end_matches('/'));
                    if let Some(target_raw) = dialogs::show_text_input_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        self.scale,
                        self.light,
                        i18n::tr("Extract from Archive"),
                        &prompt,
                        &initial,
                        false,
                        &mut repaint,
                    ) {
                        let trimmed = target_raw.trim();
                        if trimmed.is_empty() {
                            return;
                        }
                        let expanded = expand_tilde(trimmed);
                        let abs = if expanded.is_absolute() {
                            expanded
                        } else {
                            self.panel(other).path.join(expanded)
                        };
                        let dest = normalize_path(&abs);
                        if fs::symlink_metadata(&dest)
                            .map(|m| m.file_type().is_symlink())
                            .unwrap_or(false)
                        {
                            dialogs::show_message_dialog(
                                conn,
                                screen_num,
                                win,
                                &mut fonts.ui,
                                self.scale,
                                self.light,
                                i18n::tr(APP_NAME),
                                &format!(
                                    "{}: \"{}\"",
                                    i18n::tr("Refusing to unpack through symlink"),
                                    dest.display()
                                ),
                                &mut repaint,
                            );
                            return;
                        }
                        if let Err(e) = fs::create_dir_all(&dest) {
                            dialogs::show_message_dialog(
                                conn,
                                screen_num,
                                win,
                                &mut fonts.ui,
                                self.scale,
                                self.light,
                                i18n::tr(APP_NAME),
                                &format!("{}: \"{}\"\n{e}", i18n::tr("Failed"), dest.display()),
                                &mut repaint,
                            );
                            return;
                        }
                        let inner_paths: Vec<String> = ents
                            .iter()
                            .filter_map(|e| e.archive_inner.clone())
                            .collect();
                        if let Some((tmp_root, staged)) = self.stage_members_with_pw(
                            &vfs.archive_path,
                            &inner_paths,
                            &vfs.inner_dir,
                            conn,
                            screen_num,
                            win,
                            fonts,
                            &mut repaint,
                        ) {
                            let op = spawn_file_op_interactive(
                                FileOpKind::Copy,
                                staged,
                                Some(dest),
                                None,
                                false,
                                Some(tmp_root),
                            );
                            self.run_file_op_modal(op, conn, screen_num, win, fonts, &mut repaint);
                        }
                    }
                    return;
                }

                let dst_dir = if same_dir {
                    self.active_panel().path.clone()
                } else {
                    self.panel(other).path.clone()
                };
                let verb = if is_move { i18n::tr("Move") } else { i18n::tr("Copy") };
                let (prompt, initial) = if ents.len() == 1 {
                    let p = format!("{verb} \"{}\":", ents[0].name);
                    let init = if same_dir || (is_move && dst_dir == self.active_panel().path) {
                        dst_dir.join(&ents[0].name).display().to_string()
                    } else {
                        format!("{}/", dst_dir.display().to_string().trim_end_matches('/'))
                    };
                    (p, init)
                } else {
                    (
                        format!("{verb} ({}):", ents.len()),
                        format!("{}/", dst_dir.display().to_string().trim_end_matches('/')),
                    )
                };
                if let Some(target_raw) = dialogs::show_text_input_dialog(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    i18n::tr(APP_NAME),
                    &prompt,
                    &initial,
                    same_dir,
                    &mut repaint,
                ) {
                    let trimmed = target_raw.trim();
                    if trimmed.is_empty() {
                        return;
                    }
                    let expanded = expand_tilde(trimmed);
                    let abs = if expanded.is_absolute() {
                        expanded
                    } else {
                        self.active_panel().path.join(expanded)
                    };
                    let (dest, rename_to) =
                        if trimmed.ends_with('/') || abs.is_dir() || ents.len() != 1 {
                            (normalize_path(&abs), None)
                        } else {
                            let norm = normalize_path(&abs);
                            let par = norm
                                .parent()
                                .unwrap_or_else(|| Path::new("/"))
                                .to_path_buf();
                            let nm = norm
                                .file_name()
                                .map(|s| s.to_string_lossy().into_owned());
                            (par, nm)
                        };
                    if let Err(e) = fs::create_dir_all(&dest) {
                        dialogs::show_message_dialog(
                            conn,
                            screen_num,
                            win,
                            &mut fonts.ui,
                            self.scale,
                            self.light,
                            i18n::tr(APP_NAME),
                            &format!("{}: \"{}\"\n{e}", i18n::tr("Failed"), dest.display()),
                            &mut repaint,
                        );
                        return;
                    }
                    let srcs: Vec<PathBuf> = ents.into_iter().map(|e| e.path).collect();
                    let kind = if is_move {
                        FileOpKind::Move
                    } else {
                        FileOpKind::Copy
                    };
                    let op = spawn_file_op_interactive(kind, srcs, Some(dest), rename_to, same_dir, None);
                    self.run_file_op_modal(op, conn, screen_num, win, fonts, &mut repaint);
                }
            }
            "rename" => self.start_inline_rename(side),
            "mkdir" => {
                let default = self
                    .active_panel()
                    .current_entry()
                    .filter(|e| !e.up)
                    .map(|e| if e.is_dir { e.name.clone() } else { e.base.clone() })
                    .unwrap_or_default();
                if let Some(name) = dialogs::show_text_input_dialog(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    i18n::tr("New folder"),
                    i18n::tr("New folder (directory):"),
                    &default,
                    false,
                    &mut repaint,
                ) {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        let target = self.active_panel().path.join(trimmed);
                        match fs::create_dir_all(&target) {
                            Ok(()) => {
                                let top = trimmed.split('/').next().unwrap_or(trimmed).to_string();
                                self.reload_panel(side, Some(top));
                            }
                            Err(e) => {
                                dialogs::show_message_dialog(
                                    conn,
                                    screen_num,
                                    win,
                                    &mut fonts.ui,
                                    self.scale,
                                    self.light,
                                    i18n::tr(APP_NAME),
                                    &format!("{}:\n{e}", i18n::tr("Failed")),
                                    &mut repaint,
                                );
                            }
                        }
                    }
                }
            }
            "symlink" => {
                if let Some(e) = self.active_panel().current_entry().filter(|x| !x.up).cloned() {
                    let def = self.panel(other).path.join(&e.name).display().to_string();
                    let prompt = format!("{} \"{}\":", i18n::tr("Create link"), e.name);
                    if let Some(target_raw) = dialogs::show_text_input_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        self.scale,
                        self.light,
                        i18n::tr("Create link"),
                        &prompt,
                        &def,
                        false,
                        &mut repaint,
                    ) {
                        let trimmed = target_raw.trim();
                        if !trimmed.is_empty() {
                            let mut dst = expand_tilde(trimmed);
                            if !dst.is_absolute() {
                                dst = self.active_panel().path.join(dst);
                            }
                            if dst.is_dir() && !dst.is_symlink() {
                                dst = dst.join(&e.name);
                            }
                            if let Err(ex) = std::os::unix::fs::symlink(&e.path, &dst) {
                                dialogs::show_message_dialog(
                                    conn,
                                    screen_num,
                                    win,
                                    &mut fonts.ui,
                                    self.scale,
                                    self.light,
                                    i18n::tr(APP_NAME),
                                    &format!("{}:\n{ex}", i18n::tr("Failed")),
                                    &mut repaint,
                                );
                            } else {
                                self.reload_panel(Side::Left, None);
                                self.reload_panel(Side::Right, None);
                            }
                        }
                    }
                }
            }
            "delete_trash" | "delete" | "delete_perm" => {
                let permanent = id == "delete_perm";
                let ents = self.active_panel().selected_entries();
                if ents.is_empty() {
                    return;
                }
                let what = if ents.len() == 1 {
                    format!("\"{}\"", ents[0].name)
                } else {
                    format!("{} ({})", i18n::tr("Items:").trim_end_matches(':'), ents.len())
                };
                if dialogs::show_delete_confirm(
                    (conn, screen_num, win),
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    &what,
                    permanent,
                    &mut repaint,
                ) {
                    let srcs: Vec<PathBuf> = ents.into_iter().map(|e| e.path).collect();
                    let kind = if permanent {
                        FileOpKind::Delete
                    } else {
                        FileOpKind::Trash
                    };
                    self.active_op = Some(spawn_file_op(kind, srcs, None, None, false));
                    self.dirty = true;
                }
            }
            "pack" => {
                let ents = self.active_panel().selected_entries();
                if ents.is_empty() {
                    return;
                }
                let base = if ents.len() == 1 {
                    if ents[0].is_dir {
                        ents[0].name.clone()
                    } else {
                        ents[0].base.clone()
                    }
                } else {
                    self.active_panel()
                        .path
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "archive".into())
                };
                let def = self
                    .panel(other)
                    .path
                    .join(format!("{base}.zip"))
                    .display()
                    .to_string();
                if let Some(target) = dialogs::show_text_input_dialog(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    i18n::tr("Pack files"),
                    &format!("{} ({}) (.zip, .tar.gz, .7z):", i18n::tr("Pack files"), ents.len()),
                    &def,
                    false,
                    &mut repaint,
                ) {
                    let t = target.trim();
                    if !t.is_empty() {
                        let cwd = self.active_panel().path.clone();
                        let names: Vec<String> = ents.into_iter().map(|e| e.name).collect();
                        let expanded = expand_tilde(t);
                        let abs = normalize_path(&if expanded.is_absolute() { expanded } else { cwd.join(expanded) });
                        let abs_s = abs.display().to_string();
                        let (mut cmd, appends) = pack_command(&abs_s, names);
                        // zip / 7z add to an existing archive; tar would replace it.
                        if !appends
                            && fs::symlink_metadata(&abs).is_ok()
                            && !dialogs::show_replace_confirm(
                                conn,
                                screen_num,
                                win,
                                &mut fonts.ui,
                                self.scale,
                                self.light,
                                &abs_s,
                                &mut repaint,
                            )
                        {
                            return;
                        }
                        let prog = cmd.remove(0);
                        let failure = match Command::new(&prog)
                            .args(&cmd)
                            .current_dir(&cwd)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::piped())
                            .output()
                        {
                            Ok(out) if out.status.success() => None,
                            Ok(out) => {
                                // The archiver's first lines carry the reason; the path is shown above.
                                let short = abs.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                let err = String::from_utf8_lossy(&out.stderr).replace(&abs_s, &short);
                                let tail: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).take(2).collect();
                                let code = out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into());
                                Some(format!("{}: {code}\n{abs_s}\n\n{}", i18n::tr("Failed"), tail.join("\n")))
                            }
                            Err(e) => Some(format!("{}: \"{prog}\" → {abs_s}\n\n{e}", i18n::tr("Failed"))),
                        };
                        self.reload_panel(Side::Left, None);
                        self.reload_panel(Side::Right, None);
                        if let Some(msg) = failure {
                            dialogs::show_message_dialog(
                                conn,
                                screen_num,
                                win,
                                &mut fonts.ui,
                                self.scale,
                                self.light,
                                i18n::tr(APP_NAME),
                                msg.trim_end(),
                                &mut repaint,
                            );
                        }
                    }
                }
            }
            "unpack" => {
                if let Some(e) = self.active_panel().current_entry().filter(|x| !x.is_dir).cloned() {
                    let def = format!(
                        "{}/",
                        self.panel(other).path.display().to_string().trim_end_matches('/')
                    );
                    if let Some(target) = dialogs::show_text_input_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        self.scale,
                        self.light,
                        i18n::tr("Unpack files"),
                        &format!("{} \"{}\":", i18n::tr("Unpack files"), e.name),
                        &def,
                        false,
                        &mut repaint,
                    ) {
                        let t = target.trim();
                        if !t.is_empty() {
                            let expanded = expand_tilde(t);
                            let cwd = self.active_panel().path.clone();
                            let dest = normalize_path(&if expanded.is_absolute() { expanded } else { cwd.join(expanded) });
                            self.unpack_archive(&e.path, dest, conn, screen_num, win, fonts, &mut repaint);
                        }
                    }
                }
            }
            "calc_space" => {
                let tx = self.size_tx.clone();
                let p = self.panel_mut(side);
                let marked_dirs: Vec<String> = p
                    .entries
                    .iter()
                    .filter(|e| e.is_dir && !e.up && p.marked.contains(&e.name))
                    .map(|e| e.name.clone())
                    .collect();
                let targets = if !marked_dirs.is_empty() {
                    marked_dirs
                } else {
                    p.entries
                        .iter()
                        .filter(|e| e.is_dir && !e.up)
                        .map(|e| e.name.clone())
                        .collect()
                };
                for name in targets {
                    p.spawn_dir_size(&name, tx.clone());
                }
                self.dirty = true;
            }
            "calc_cur_size" => {
                let tx = self.size_tx.clone();
                if let Some(name) = self
                    .active_panel()
                    .current_entry()
                    .filter(|e| e.is_dir && !e.up)
                    .map(|e| e.name.clone())
                {
                    self.panel_mut(side).spawn_dir_size(&name, tx);
                    self.dirty = true;
                }
            }
            "copy_names" | "copy_paths" => {
                let full = id == "copy_paths";
                let joined = self
                    .active_panel()
                    .selected_entries()
                    .into_iter()
                    .map(|e| {
                        if full {
                            e.path.display().to_string()
                        } else {
                            e.name
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                clip.set_text(conn, win, joined);
            }
            "clip_copy" | "clip_cut" => {
                let paths: Vec<PathBuf> = self
                    .active_panel()
                    .selected_entries()
                    .into_iter()
                    .map(|e| e.path)
                    .collect();
                if !paths.is_empty() {
                    self.set_clipboard_files(conn, win, clip, paths, id == "clip_cut");
                }
            }
            "clip_paste" => {
                let dst = self.active_panel().path.clone();
                self.paste_files_into(dst);
            }
            "mark_group" | "unmark_group" => {
                let on = id == "mark_group";
                let mask_init = self.last_mask.clone();
                if let Some(mask) = dialogs::show_text_input_dialog(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    if on {
                        i18n::tr("Select files")
                    } else {
                        i18n::tr("Unselect files")
                    },
                    i18n::tr("Mask (separate with ;). End with / to include directories:"),
                    &mask_init,
                    false,
                    &mut repaint,
                ) {
                    if !mask.trim().is_empty() {
                        self.last_mask = mask.clone();
                        self.panel_mut(side).mark_group(&mask, on);
                        self.dirty = true;
                    }
                }
            }
            "mark_all" => {
                self.panel_mut(side).mark_all(true);
                self.dirty = true;
            }
            "unmark_all" => {
                self.panel_mut(side).mark_all(false);
                self.dirty = true;
            }
            "invert_marks" | "invert" => {
                self.panel_mut(side).invert_marks();
                self.dirty = true;
            }
            "mark_same_ext" => {
                self.panel_mut(side).mark_same_ext(true);
                self.dirty = true;
            }
            "restore_marks" => {
                self.panel_mut(side).restore_marks();
                self.dirty = true;
            }
            "compare_dirs" => {
                if self.compare_dirs() {
                    dialogs::show_message_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        self.scale,
                        self.light,
                        i18n::tr(APP_NAME),
                        i18n::tr("The directories contain the same files."),
                        &mut repaint,
                    );
                }
            }
            "find" => {
                let start_dir = self.active_panel().path.clone();
                if let Some(found) = dialogs::show_search_dialog(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    &start_dir,
                    &mut repaint,
                ) {
                    let s = found.display().to_string();
                    self.navigate_to_item(side, &s);
                }
                self.dirty = true;
            }
            "hotlist" => {
                let r = if side == Side::Left {
                    self.layout.left.btn_hot
                } else {
                    self.layout.right.btn_hot
                };
                self.open_hotlist_popup(side, r, conn, screen_num, win, gc, depth, surf, &mut fonts.ui, icons);
            }
            "hot_add" => {
                let here = self.active_panel().path.display().to_string();
                if !self.settings.hotlist.contains(&here) {
                    self.settings.hotlist.push(here);
                    let _ = self.settings.save();
                }
            }
            "hot_remove" => {
                let here = self.active_panel().path.display().to_string();
                self.settings.hotlist.retain(|x| x != &here);
                let _ = self.settings.save();
            }
            "history" => {
                let r = if side == Side::Left {
                    self.layout.left.btn_hist
                } else {
                    self.layout.right.btn_hist
                };
                self.open_history_popup(side, r, conn, screen_num, win, gc, depth, surf, &mut fonts.ui, icons);
            }
            "back" => self.go_back(side),
            "forward" => self.go_forward(side),
            "go_up" => self.go_up(side),
            "go_root" => self.navigate(side, PathBuf::from("/"), None, true),
            "go_home" => {
                let home = env::var("HOME").unwrap_or_else(|_| "/".into());
                self.navigate(side, PathBuf::from(home), None, true);
            }
            "open_left" | "open_right" => {
                let dst = if id == "open_left" { Side::Left } else { Side::Right };
                let path = match self.active_panel().current_entry() {
                    Some(e) if e.up => self
                        .active_panel()
                        .path
                        .parent()
                        .unwrap_or_else(|| Path::new("/"))
                        .to_path_buf(),
                    Some(e) if e.is_dir => e.path.clone(),
                    _ => self.active_panel().path.clone(),
                };
                self.navigate(dst, path, None, true);
            }
            "swap" => self.swap_panels(),
            "target_eq_src" => {
                let p = self.active_panel().path.clone();
                self.navigate(other, p, None, true);
            }
            "new_tab" | "tab_new" => self.new_tab(side, None),
            "open_new_tab" => {
                let dir = self
                    .active_panel()
                    .current_entry()
                    .filter(|e| !e.up && e.is_dir)
                    .map(|e| e.path.clone());
                self.new_tab(side, dir);
            }
            "close_tab" => self.close_tab(side, None),
            "next_tab" => {
                let n = self.panel(side).tabs.len();
                if n > 1 {
                    let nxt = (self.panel(side).cur_tab + 1) % n;
                    self.switch_tab(side, nxt);
                }
            }
            "prev_tab" => {
                let n = self.panel(side).tabs.len();
                if n > 1 {
                    let prv = (self.panel(side).cur_tab + n - 1) % n;
                    self.switch_tab(side, prv);
                }
            }
            "terminal" => self.open_terminal(None),
            "editor" => {
                let args = split_shell_words(&self.settings.editor);
                Self::spawn_detached(&args, &self.active_panel().path);
            }
            "open_explorer" => {
                let p = self.active_panel().path.display().to_string();
                let prog = find_in_path("nfua-explorer")
                    .map(|_| "nfua-explorer")
                    .or_else(|| find_in_path("thunar").map(|_| "thunar"))
                    .unwrap_or("xdg-open");
                Self::spawn_detached(&[prog.into(), p], &self.active_panel().path);
            }
            "cmd_copy_path" => {
                let p = shell_quote(&self.active_panel().path.display().to_string());
                self.append_to_cmdline(&p);
            }
            "cmd_history" => {
                let r = self.layout.cmd_input;
                self.open_cmd_history_popup(r, conn, screen_num, win, gc, depth, surf, &mut fonts.ui, icons);
            }
            "drive_left" => {
                let r = self.layout.left.drive_combo;
                self.open_drive_popup(Side::Left, r, conn, screen_num, win, gc, depth, surf, &mut fonts.ui, icons);
            }
            "drive_right" => {
                let r = self.layout.right.drive_combo;
                self.open_drive_popup(Side::Right, r, conn, screen_num, win, gc, depth, surf, &mut fonts.ui, icons);
            }
            "net_shares" => {
                let s = self.settings.network_shares.clone();
                if !s.trim().is_empty() {
                    self.navigate(side, expand_tilde(&s), None, true);
                }
            }
            "net_connect" => {
                if let Some(url) = dialogs::show_text_input_dialog(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    i18n::tr("Connect to server"),
                    i18n::tr("URL (sftp://user@host/path, smb://host/share, ftp://…):"),
                    "sftp://",
                    false,
                    &mut repaint,
                ) {
                    if url.contains("://") {
                        Self::spawn_detached(&["xdg-open".into(), url.trim().into()], &self.active_panel().path);
                    }
                }
            }
            "net_gvfs" => {
                let uid = unsafe { libc::getuid() };
                let gvfs = PathBuf::from(format!("/run/user/{uid}/gvfs"));
                let target = if gvfs.is_dir() {
                    gvfs
                } else {
                    PathBuf::from("/mnt")
                };
                self.navigate(side, target, None, true);
            }
            "toggle_hidden" | "hidden" => {
                self.settings.show_hidden = !self.settings.show_hidden;
                self.apply_settings_live(icons, fonts);
            }
            "filter" => {
                let vis = self.visible_rows(side);
                self.panel_mut(side).start_quick_search("", true, vis);
                self.dirty = true;
            }
            "show_all" => {
                let vis = self.visible_rows(side);
                self.panel_mut(side).set_filter("", vis);
                self.dirty = true;
            }
            "sort_name" => {
                let vis = self.visible_rows(side);
                self.panel_mut(side).sort_by(0, Some(false), vis);
                self.dirty = true;
            }
            "sort_ext" => {
                let vis = self.visible_rows(side);
                self.panel_mut(side).sort_by(1, Some(false), vis);
                self.dirty = true;
            }
            "sort_size" => {
                let vis = self.visible_rows(side);
                self.panel_mut(side).sort_by(2, Some(true), vis);
                self.dirty = true;
            }
            "sort_date" => {
                let vis = self.visible_rows(side);
                self.panel_mut(side).sort_by(3, Some(true), vis);
                self.dirty = true;
            }
            "reverse_sort" => {
                let vis = self.visible_rows(side);
                let col = self.panel(side).sort_col;
                let desc = !self.panel(side).sort_desc;
                self.panel_mut(side).sort_by(col, Some(desc), vis);
                self.dirty = true;
            }
            "toggle_natural" => {
                self.settings.natural_sort = !self.settings.natural_sort;
                self.apply_settings_live(icons, fonts);
            }
            "reload" => self.reload_panel(side, None),
            "theme_follow" => {
                self.theme_override = None;
                self.settings.theme_mode = "follow".into();
                self.apply_settings_live(icons, fonts);
                let _ = self.settings.save();
            }
            "theme_dark" => {
                self.theme_override = None;
                self.settings.theme_mode = "dark".into();
                self.apply_settings_live(icons, fonts);
                let _ = self.settings.save();
            }
            "theme_light" => {
                self.theme_override = None;
                self.settings.theme_mode = "light".into();
                self.apply_settings_live(icons, fonts);
                let _ = self.settings.save();
            }
            "toggle_dir_ext" => {
                self.settings.dir_in_ext = !self.settings.dir_in_ext;
                self.apply_settings_live(icons, fonts);
            }
            "reset_col_this" => {
                self.panel_mut(side).col_widths = None;
                self.dirty = true;
            }
            "reset_columns" => {
                self.left.col_widths = None;
                self.right.col_widths = None;
                self.dirty = true;
            }
            "toggle_yellow" => {
                self.settings.yellow_folders = !self.settings.yellow_folders;
                self.apply_settings_live(icons, fonts);
            }
            "toggle_panel_bold" => {
                let next = !self.settings.panel_bold;
                self.settings.set_font_bold(next);
                self.dirty = true;
                let _ = self.settings.save();
            }
            "choose_font" => {
                let initial = dialogs::FontPickerSelection {
                    font_family: self.settings.font_family.clone(),
                    font_size: self.settings.font_size,
                    font_bold: self.settings.panel_bold,
                    viewer_font_family: self.settings.viewer_font_family.clone(),
                    viewer_font_size: self.settings.viewer_font_size,
                };
                let scale = self.scale;
                let light = self.light;
                let ui_text = &mut fonts.ui;
                let panel_fonts = &mut fonts.panel;
                let mut applied_any = false;
                {
                    let mut on_evt = |evt: dialogs::FontDialogEvent<'_>| match evt {
                        dialogs::FontDialogEvent::HostExpose => {
                            let _ = surf.present(conn, win, gc, depth);
                        }
                        dialogs::FontDialogEvent::Apply(sel) => {
                            applied_any = true;
                            self.settings.font_family = sel.font_family.clone();
                            self.settings.set_font_size_pt(sel.font_size);
                            self.settings.set_font_bold(sel.font_bold);
                            self.settings.viewer_font_family = sel.viewer_font_family.clone();
                            self.settings.viewer_font_size = sel.viewer_font_size;
                            self.settings.sanitize();
                            panel_fonts.set_panel_font(self.settings.effective_font_family());
                            panel_fonts
                                .set_viewer_font(self.settings.effective_viewer_font_family());
                            let _ = self.settings.save();
                            self.render_and_present(
                                conn,
                                win,
                                gc,
                                depth,
                                surf,
                                panel_fonts,
                                icons,
                            );
                        }
                    };
                    let _ = dialogs::show_font_dialog(
                        conn,
                        screen_num,
                        win,
                        ui_text,
                        scale,
                        light,
                        &initial,
                        &mut on_evt,
                    );
                }
                if applied_any {
                    fonts.refresh_ui_font(self.settings.effective_font_family());
                }
                self.dirty = true;
            }
            "ficons_classic" | "ficons_esports" | "ficons_quick-access" | "ficons_explorer" => {
                self.settings.folder_icons = id.trim_start_matches("ficons_").to_string();
                self.apply_settings_live(icons, fonts);
                let _ = self.settings.save();
            }
            "toggle_archives" => {
                self.settings.browse_archives = !self.settings.browse_archives;
                self.dirty = true;
            }
            "toggle_single" => {
                self.settings.single_instance = !self.settings.single_instance;
                let _ = self.settings.save();
            }
            "choose_editor" => {
                let cur = self.settings.editor.clone();
                if let Some(ed) = dialogs::show_text_input_dialog(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    i18n::tr("Editor"),
                    i18n::tr("Editor command used by F4:"),
                    &cur,
                    false,
                    &mut repaint,
                ) {
                    if !ed.trim().is_empty() {
                        self.settings.editor = ed.trim().to_string();
                        let _ = self.settings.save();
                    }
                }
            }
            "save_settings" => {
                self.sync_settings_from_state();
                let _ = self.settings.save();
            }
            "shortcuts" => {
                dialogs::show_commander_shortcuts(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    &mut repaint,
                );
                self.dirty = true;
            }
            "about" => {
                dialogs::show_commander_about(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    &mut repaint,
                );
                self.dirty = true;
            }
            "quit" => self.quit = true,
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_current_with_ui(
        &mut self,
        side: Side,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        fonts: &mut RenderFonts,
        repaint: &mut dyn FnMut(),
    ) {
        let Some(e) = self.panel(side).current_entry().cloned() else {
            return;
        };
        if e.up {
            self.go_up(side);
            return;
        }
        if let Some(vfs) = self.panel(side).archive_vfs.clone() {
            if e.is_dir {
                if let Some(inner) = e.archive_inner {
                    let sub_vfs = vfs.join_dir(&inner);
                    self.enter_archive_vfs(side, sub_vfs, None, conn, screen_num, win, fonts, repaint);
                }
            } else if let Some(inner) = e.archive_inner.as_deref() {
                if let Some((tmp_dir, extracted)) = self.extract_member_with_pw(
                    &vfs.archive_path,
                    inner,
                    conn,
                    screen_num,
                    win,
                    fonts,
                    repaint,
                ) {
                    let viewer_label = self.format_viewer_label();
                    dialogs::show_lister_dialog(
                        conn,
                        screen_num,
                        win,
                        &mut fonts.ui,
                        &mut fonts.panel,
                        self.settings.viewer_logical_font_px(),
                        &viewer_label,
                        self.scale,
                        self.light,
                        &extracted,
                        repaint,
                    );
                    let _ = fs::remove_dir_all(&tmp_dir);
                    self.dirty = true;
                }
            }
            return;
        }
        if e.is_dir {
            self.navigate(side, e.path, None, true);
        } else if self.settings.browse_archives && is_browsable_archive(&e.name) {
            self.enter_archive_vfs(
                side,
                ArchiveVfs::root(e.path),
                None,
                conn,
                screen_num,
                win,
                fonts,
                repaint,
            );
        } else {
            self.open_file_confirmed(&e.path, conn, screen_num, win, fonts, repaint);
        }
    }

    fn start_inline_rename(&mut self, side: Side) {
        let Some(e) = self.panel(side).current_entry().filter(|x| !x.up).cloned() else {
            return;
        };
        self.panel_mut(side).inline_rename = Some(InlineEdit::new(&e.name, e.is_dir, e.path));
        self.dirty = true;
    }

    /// Finish the in-panel rename. Returns a message for the user when the rename was
    /// refused or failed (never replaces an existing file or folder).
    fn commit_inline_rename(&mut self, side: Side, save: bool) -> Option<String> {
        let ren = self.panel_mut(side).inline_rename.take()?;
        self.dirty = true;
        if !save {
            return None;
        }
        let new = ren.text.trim();
        if new.is_empty() || new == ren.original {
            return None;
        }
        if new.contains('/') || new == "." || new == ".." {
            return Some(format!("\"{new}\": {}", i18n::tr("not a valid name")));
        }
        let dst = ren
            .entry_path
            .parent()
            .unwrap_or_else(|| Path::new("/"))
            .join(new);
        if crate::fs_model::rename_would_replace(&ren.entry_path, &dst) {
            return Some(format!("\"{new}\": {}", i18n::tr("already exists")));
        }
        if let Err(e) = fs::rename(&ren.entry_path, &dst) {
            return Some(format!("{}: \"{}\" → \"{new}\"\n{e}", i18n::tr("Failed"), ren.original));
        }
        self.reload_panel(Side::Left, if side == Side::Left { Some(new.to_string()) } else { None });
        self.reload_panel(Side::Right, if side == Side::Right { Some(new.to_string()) } else { None });
        None
    }

    fn win_origin(conn: &RustConnection, root: Window, win: Window) -> (i32, i32) {
        conn.translate_coordinates(win, root, 0, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (r.dst_x as i32, r.dst_y as i32))
            .unwrap_or((0, 0))
    }

    #[allow(clippy::too_many_arguments)]
    fn open_menubar_cascade(
        &mut self,
        start_idx: usize,
        conn: &RustConnection,
        screen_num: usize,
        root: Window,
        win: Window,
        gc: u32,
        depth: u8,
        surf: &mut ShmSurface,
        fonts: &mut RenderFonts,
        icons: &mut CommanderIcons,
        clip: &mut ClipboardManager,
    ) {
        let mut idx = start_idx;
        let (ox, oy) = Self::win_origin(conn, root, win);
        let mb_rects: Vec<(i32, i32, i32, i32)> = self
            .layout
            .menubar_items
            .iter()
            .map(|r| (ox + r.x, oy + r.y, r.w, r.h))
            .collect();

        loop {
            if idx >= self.layout.menubar_items.len() {
                break;
            }
            self.active_menu = Some(idx);
            self.render_and_present(conn, win, gc, depth, surf, &mut fonts.panel, icons);

            let items = menus::build_menubar_menu(idx, &self.settings, self.active_panel());
            let r = self.layout.menubar_items[idx];
            let anchor_x = ox + r.x;
            let anchor_y = oy + r.y + r.h;
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
            };
            let outcome = show_menubar_menu_with_expose(
                conn,
                screen_num,
                &mut fonts.ui,
                &mut icons.loader,
                &items,
                anchor_x,
                anchor_y,
                self.scale,
                None,
                Some(self.light),
                Some(&mut repaint),
                &mb_rects,
                idx,
            );
            self.active_menu = None;
            self.dirty = true;
            match outcome {
                MenuOutcome::SwitchMenu(next) => {
                    idx = next;
                }
                MenuOutcome::Picked(action_id) => {
                    self.render_and_present(conn, win, gc, depth, surf, &mut fonts.panel, icons);
                    self.dispatch_action(
                        &action_id,
                        conn,
                        screen_num,
                        win,
                        gc,
                        depth,
                        surf,
                        fonts,
                        icons,
                        clip,
                    );
                    break;
                }
                MenuOutcome::Closed => break,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show_popup(
        &mut self,
        items: &[MenuItem],
        local_x: i32,
        local_y: i32,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        gc: u32,
        depth: u8,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut CommanderIcons,
    ) -> Option<String> {
        let root = conn.setup().roots[screen_num].root;
        let (ox, oy) = Self::win_origin(conn, root, win);
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
        };
        let picked = show_context_menu_with_expose(
            conn,
            screen_num,
            text,
            &mut icons.loader,
            items,
            ox + local_x,
            oy + local_y,
            self.scale,
            None,
            Some(self.light),
            Some(&mut repaint),
        );
        self.dirty = true;
        picked
    }

    #[allow(clippy::too_many_arguments)]
    fn open_drive_popup(
        &mut self,
        side: Side,
        anchor: ui::Rect,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        gc: u32,
        depth: u8,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut CommanderIcons,
    ) {
        let entries = menus::build_drive_menu(&self.panel(side).path);
        let items: Vec<MenuItem> = entries.iter().map(|(_, _, it)| it.clone()).collect();
        if let Some(picked) = self.show_popup(
            &items,
            anchor.x,
            anchor.y + anchor.h,
            conn,
            screen_num,
            win,
            gc,
            depth,
            surf,
            text,
            icons,
        ) {
            if let Some((_, root, _)) = entries.into_iter().find(|(id, _, _)| id == &picked) {
                self.set_active(side);
                self.navigate(side, root, None, true);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_history_popup(
        &mut self,
        side: Side,
        anchor: ui::Rect,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        gc: u32,
        depth: u8,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut CommanderIcons,
    ) {
        let entries = menus::build_history_menu(self.panel(side));
        let items: Vec<MenuItem> = entries.iter().map(|(_, _, it)| it.clone()).collect();
        if let Some(picked) = self.show_popup(
            &items,
            anchor.x,
            anchor.y + anchor.h,
            conn,
            screen_num,
            win,
            gc,
            depth,
            surf,
            text,
            icons,
        ) {
            if let Some((_, path, _)) = entries.into_iter().find(|(id, _, _)| id == &picked) {
                let sel = self.panel(side).positions.get(&path).cloned();
                self.set_active(side);
                self.navigate(side, path, sel, true);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_parents_popup(
        &mut self,
        side: Side,
        anchor: ui::Rect,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        gc: u32,
        depth: u8,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut CommanderIcons,
    ) {
        let entries = menus::build_parents_menu(&self.panel(side).path);
        let items: Vec<MenuItem> = entries.iter().map(|(_, _, it)| it.clone()).collect();
        if let Some(picked) = self.show_popup(
            &items,
            anchor.x,
            anchor.y + anchor.h,
            conn,
            screen_num,
            win,
            gc,
            depth,
            surf,
            text,
            icons,
        ) {
            if let Some((_, path, _)) = entries.into_iter().find(|(id, _, _)| id == &picked) {
                self.set_active(side);
                self.navigate(side, path, None, true);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_hotlist_popup(
        &mut self,
        side: Side,
        anchor: ui::Rect,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        gc: u32,
        depth: u8,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut CommanderIcons,
    ) {
        self.set_active(side);
        let items = menus::build_hotlist_menu(&self.settings, &self.panel(side).path);
        if let Some(picked) = self.show_popup(
            &items,
            anchor.x,
            anchor.y + anchor.h,
            conn,
            screen_num,
            win,
            gc,
            depth,
            surf,
            text,
            icons,
        ) {
            if let Some(idx_s) = picked.strip_prefix("hot_go:") {
                if let Ok(idx) = idx_s.parse::<usize>() {
                    if let Some(p) = self.settings.hotlist.get(idx).cloned() {
                        self.navigate(side, PathBuf::from(p), None, true);
                    }
                }
            } else if picked == "hot_add" {
                let here = self.panel(side).path.display().to_string();
                if !self.settings.hotlist.contains(&here) {
                    self.settings.hotlist.push(here);
                    let _ = self.settings.save();
                }
            } else if picked == "hot_remove" {
                let here = self.panel(side).path.display().to_string();
                self.settings.hotlist.retain(|x| x != &here);
                let _ = self.settings.save();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_cmd_history_popup(
        &mut self,
        anchor: ui::Rect,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        gc: u32,
        depth: u8,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut CommanderIcons,
    ) {
        let items = menus::build_cmd_history_menu(&self.settings);
        if items.is_empty() {
            return;
        }
        if let Some(picked) = self.show_popup(
            &items,
            anchor.x,
            anchor.y.saturating_sub(240),
            conn,
            screen_num,
            win,
            gc,
            depth,
            surf,
            text,
            icons,
        ) {
            if let Some(idx_s) = picked.strip_prefix("cmdhist:") {
                if let Ok(idx) = idx_s.parse::<usize>() {
                    if let Some(c) = self.settings.cmd_history.get(idx).cloned() {
                        self.cmd.text = c;
                        self.cmd.cursor = self.cmd.text.chars().count();
                        self.cmd.focused = true;
                        self.dirty = true;
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_key(
        &mut self,
        detail: u8,
        state: KeyButMask,
        pkeys: &PhysicalKeys,
        tkeys: &keytext::TextKeymap,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        gc: u32,
        depth: u8,
        surf: &mut ShmSurface,
        fonts: &mut RenderFonts,
        icons: &mut CommanderIcons,
        clip: &mut ClipboardManager,
    ) {
        let ctrl = state.contains(KeyButMask::CONTROL);
        let shift = state.contains(KeyButMask::SHIFT);
        let alt = state.contains(KeyButMask::MOD1);
        let ks = pkeys.group0_keysym(detail);
        let ch = tkeys.char_for(Some(conn), detail, state);
        let side = self.active_side();
        let vis = self.visible_rows(side);

        // 1. Inline rename active?
        if self.panel(side).inline_rename.is_some() {
            let mut notice = None;
            match ks {
                XK_ESCAPE => notice = self.commit_inline_rename(side, false),
                XK_RETURN | XK_KP_ENTER => notice = self.commit_inline_rename(side, true),
                XK_UP => {
                    notice = self.commit_inline_rename(side, true);
                    self.panel_mut(side).move_cursor(-1, vis);
                }
                XK_DOWN => {
                    notice = self.commit_inline_rename(side, true);
                    self.panel_mut(side).move_cursor(1, vis);
                }
                _ => {
                    if let Some(ren) = self.panel_mut(side).inline_rename.as_mut() {
                        match ks {
                            XK_BACKSPACE => ren.backspace(),
                            XK_DELETE => ren.delete(),
                            XK_LEFT => ren.left(),
                            XK_RIGHT => ren.right(),
                            XK_HOME => ren.home(),
                            XK_END => ren.end(),
                            _ if !ctrl && !alt => {
                                if let Some(c) = ch {
                                    ren.insert_char(c);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            if let Some(msg) = notice {
                self.dirty = true;
                self.render_and_present(conn, win, gc, depth, surf, &mut fonts.panel, icons);
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                };
                dialogs::show_message_dialog(
                    conn,
                    screen_num,
                    win,
                    &mut fonts.ui,
                    self.scale,
                    self.light,
                    i18n::tr(APP_NAME),
                    &msg,
                    &mut repaint,
                );
            }
            self.dirty = true;
            return;
        }

        // 2. Inline path editing active?
        if self.panel(side).path_editing.is_some() {
            match ks {
                XK_ESCAPE => {
                    self.panel_mut(side).path_editing = None;
                }
                XK_RETURN | XK_KP_ENTER => {
                    if let Some((txt, _, _)) = self.panel_mut(side).path_editing.take() {
                        if !txt.trim().is_empty() {
                            self.navigate_to_item(side, txt.trim());
                        }
                    }
                }
                XK_BACKSPACE => {
                    if let Some((ref mut txt, ref mut cur, ref mut sel)) =
                        self.panel_mut(side).path_editing
                    {
                        if *sel {
                            txt.clear();
                            *cur = 0;
                            *sel = false;
                        } else if *cur > 0 {
                            let mut chs: Vec<char> = txt.chars().collect();
                            chs.remove(*cur - 1);
                            *txt = chs.into_iter().collect();
                            *cur -= 1;
                        }
                    }
                }
                XK_LEFT => {
                    if let Some((_, ref mut cur, ref mut sel)) = self.panel_mut(side).path_editing {
                        *sel = false;
                        *cur = cur.saturating_sub(1);
                    }
                }
                XK_RIGHT => {
                    if let Some((ref txt, ref mut cur, ref mut sel)) =
                        self.panel_mut(side).path_editing
                    {
                        *sel = false;
                        *cur = (*cur + 1).min(txt.chars().count());
                    }
                }
                _ if !ctrl && !alt => {
                    if let Some(c) = ch {
                        if let Some((ref mut txt, ref mut cur, ref mut sel)) =
                            self.panel_mut(side).path_editing
                        {
                            if *sel {
                                txt.clear();
                                *cur = 0;
                                *sel = false;
                            }
                            let mut chs: Vec<char> = txt.chars().collect();
                            let pos = (*cur).min(chs.len());
                            chs.insert(pos, c);
                            *txt = chs.into_iter().collect();
                            *cur = pos + 1;
                        }
                    }
                }
                _ => {}
            }
            self.dirty = true;
            return;
        }

        // 3. Quick Search / Live Filter box active?
        if self.panel(side).quick.active {
            match ks {
                XK_ESCAPE => {
                    let fm = self.panel(side).quick.filter_mode;
                    self.panel_mut(side).quick.active = false;
                    if fm {
                        self.panel_mut(side).set_filter("", vis);
                    }
                }
                XK_RETURN | XK_KP_ENTER => {
                    let fm = self.panel(side).quick.filter_mode;
                    self.panel_mut(side).quick.active = false;
                    if !fm {
                        self.dispatch_action("open", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    }
                }
                XK_UP | XK_DOWN => {
                    let step = if ks == XK_DOWN { 1 } else { -1 };
                    if self.panel(side).quick.filter_mode {
                        self.panel_mut(side).move_cursor(step, vis);
                    } else {
                        self.panel_mut(side).quick_find(true, step, vis);
                    }
                }
                XK_BACKSPACE => {
                    let fm = self.panel(side).quick.filter_mode;
                    self.panel_mut(side).quick.text.pop();
                    let t = self.panel(side).quick.text.clone();
                    if fm {
                        self.panel_mut(side).set_filter(&t, vis);
                    } else {
                        self.panel_mut(side).quick_find(false, 1, vis);
                    }
                }
                _ if !ctrl && !alt => {
                    if let Some(c) = ch {
                        let fm = self.panel(side).quick.filter_mode;
                        self.panel_mut(side).quick.text.push(c);
                        let t = self.panel(side).quick.text.clone();
                        if fm {
                            self.panel_mut(side).set_filter(&t, vis);
                        } else {
                            self.panel_mut(side).quick_find(false, 1, vis);
                        }
                    }
                }
                _ => {}
            }
            self.dirty = true;
            return;
        }

        // 4. Global & Window Shortcuts
        if alt && ks == XK_F4 {
            self.quit = true;
            return;
        }
        if ctrl && !shift && (ks == b'q' as u32 || ks == b'Q' as u32) {
            self.quit = true;
            return;
        }
        if ks == XK_F1 && !ctrl && !alt && !shift {
            self.dispatch_action("shortcuts", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F2 && !ctrl && !alt && !shift {
            self.start_inline_rename(side);
            return;
        }
        if ks == XK_F2 && shift && !ctrl && !alt {
            self.dispatch_action("compare_dirs", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F2 && shift && ctrl && !alt {
            self.dispatch_action("compare_content", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F3 && !ctrl && !alt && !shift {
            self.dispatch_action("view", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F4 && !ctrl && !alt {
            let act = if shift { "new_file" } else { "edit" };
            self.dispatch_action(act, conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F5 && !ctrl && !alt {
            let act = if shift { "copy_same" } else { "copy" };
            self.dispatch_action(act, conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F5 && ctrl && shift && !alt {
            self.dispatch_action("symlink", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F5 && alt && !ctrl && !shift {
            self.dispatch_action("pack", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F6 && !ctrl && !alt {
            let act = if shift { "rename" } else { "move" };
            self.dispatch_action(act, conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F7 && !ctrl && !alt && !shift {
            self.dispatch_action("mkdir", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F7 && alt && !ctrl {
            self.dispatch_action("find", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if (ks == XK_F8 || ks == XK_DELETE) && !ctrl && !alt {
            let act = if shift { "delete_perm" } else { "delete_trash" };
            self.dispatch_action(act, conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F8 && alt && !ctrl {
            self.dispatch_action("cmd_history", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F9 && !ctrl && !alt && !shift {
            self.dispatch_action("terminal", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F9 && alt && !ctrl {
            self.dispatch_action("unpack", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F1 && alt && !ctrl {
            self.dispatch_action("drive_left", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }
        if ks == XK_F2 && alt && !ctrl {
            self.dispatch_action("drive_right", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            return;
        }

        // Tab switching & pane switching
        if ks == XK_TAB || ks == XK_ISO_LEFT_TAB {
            if ctrl {
                let act = if shift || ks == XK_ISO_LEFT_TAB {
                    "prev_tab"
                } else {
                    "next_tab"
                };
                self.dispatch_action(act, conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            } else {
                self.cmd.focused = false;
                self.set_active(side.other());
            }
            return;
        }

        // Ctrl+Function sort shortcuts
        if ctrl && !alt && !shift {
            match ks {
                XK_F3 => {
                    self.dispatch_action("sort_name", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                XK_F4 => {
                    self.dispatch_action("sort_ext", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                XK_F5 => {
                    self.dispatch_action("sort_date", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                XK_F6 => {
                    self.dispatch_action("sort_size", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                XK_F7 => {
                    self.dispatch_action("reverse_sort", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                XK_F10 => {
                    self.dispatch_action("show_all", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                XK_F12 => {
                    self.dispatch_action("filter", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                XK_PAGE_UP => {
                    self.go_up(side);
                    return;
                }
                XK_PAGE_DOWN => {
                    self.dispatch_action("enter_archive", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                XK_LEFT => {
                    self.dispatch_action("open_left", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                XK_RIGHT => {
                    self.dispatch_action("open_right", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                XK_UP => {
                    self.dispatch_action("open_new_tab", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'\\' as u32 => {
                    self.dispatch_action("go_root", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'`' as u32 => {
                    self.dispatch_action("go_home", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'a' as u32 || x == b'A' as u32 => {
                    self.dispatch_action("mark_all", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'c' as u32 || x == b'C' as u32 => {
                    self.dispatch_action("clip_copy", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'x' as u32 || x == b'X' as u32 => {
                    self.dispatch_action("clip_cut", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'v' as u32 || x == b'V' as u32 => {
                    self.dispatch_action("clip_paste", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'h' as u32 || x == b'H' as u32 => {
                    self.dispatch_action("toggle_hidden", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b's' as u32 || x == b'S' as u32 => {
                    self.dispatch_action("filter", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'r' as u32 || x == b'R' as u32 => {
                    self.dispatch_action("reload", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'u' as u32 || x == b'U' as u32 => {
                    self.dispatch_action("swap", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b't' as u32 || x == b'T' as u32 => {
                    self.dispatch_action("new_tab", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'w' as u32 || x == b'W' as u32 => {
                    self.dispatch_action("close_tab", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'd' as u32 || x == b'D' as u32 => {
                    self.dispatch_action("hotlist", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'm' as u32 || x == b'M' as u32 => {
                    self.dispatch_action("multi_rename", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'l' as u32 || x == b'L' as u32 => {
                    self.dispatch_action("calc_space", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'p' as u32 || x == b'P' as u32 => {
                    self.dispatch_action("cmd_copy_path", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                x if x == b'e' as u32 || x == b'E' as u32 => {
                    self.dispatch_action("cmd_history", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                _ => {}
            }
        }
        if ctrl && shift && !alt {
            if ks == b'a' as u32 || ks == b'A' as u32 {
                self.dispatch_action("unmark_all", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                return;
            }
            if ks == b'c' as u32 || ks == b'C' as u32 {
                self.dispatch_action("copy_paths", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                return;
            }
        }

        // Alt navigation shortcuts
        if alt && !ctrl {
            match ks {
                XK_LEFT => {
                    self.go_back(side);
                    return;
                }
                XK_RIGHT => {
                    self.go_forward(side);
                    return;
                }
                XK_DOWN => {
                    self.dispatch_action("history", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                XK_RETURN | XK_KP_ENTER if shift => {
                    self.dispatch_action("target_eq_src", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    return;
                }
                _ => {
                    if let Some(c) = ch {
                        if !c.is_whitespace() {
                            self.panel_mut(side).start_quick_search(&c.to_string(), false, vis);
                            self.dirty = true;
                            return;
                        }
                    }
                }
            }
        }

        // Enter / Return
        if ks == XK_RETURN || ks == XK_KP_ENTER {
            if ctrl && shift {
                let s = self
                    .active_panel()
                    .current_entry()
                    .filter(|e| !e.up)
                    .map(|e| shell_quote(&e.path.display().to_string()))
                    .unwrap_or_else(|| shell_quote(&self.active_panel().path.display().to_string()));
                self.append_to_cmdline(&s);
            } else if ctrl {
                if let Some(e) = self.active_panel().current_entry().filter(|x| !x.up) {
                    let s = shell_quote(&e.name);
                    self.append_to_cmdline(&s);
                }
            } else if !self.cmd.text.trim().is_empty() {
                self.run_cmdline(shift);
            } else if shift {
                self.open_terminal(None);
            } else {
                self.dispatch_action("open", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
            }
            return;
        }

        // Backspace
        if ks == XK_BACKSPACE && !ctrl && !alt {
            if !self.cmd.text.is_empty() {
                if self.cmd.cursor > 0 {
                    let mut chs: Vec<char> = self.cmd.text.chars().collect();
                    let pos = (self.cmd.cursor - 1).min(chs.len().saturating_sub(1));
                    chs.remove(pos);
                    self.cmd.text = chs.into_iter().collect();
                    self.cmd.cursor = pos;
                }
                self.dirty = true;
            } else {
                self.go_up(side);
            }
            return;
        }

        // Escape
        if ks == XK_ESCAPE {
            if !self.cmd.text.is_empty() {
                self.cmd.text.clear();
                self.cmd.cursor = 0;
                self.cmd.focused = false;
                self.dirty = true;
            } else if !self.panel(side).filter.is_empty() {
                self.panel_mut(side).set_filter("", vis);
                self.dirty = true;
            }
            return;
        }

        // Marking keys: Insert / Space / Keypad * + - /
        if ks == XK_INSERT && !ctrl && !shift && !alt {
            let p = self.panel_mut(side);
            let r = p.cursor_row;
            p.toggle_mark_row(r);
            p.move_cursor(1, vis);
            self.dirty = true;
            return;
        }
        if ks == XK_SPACE && !ctrl && !alt && self.cmd.text.is_empty() {
            let tx = self.size_tx.clone();
            let p = self.panel_mut(side);
            let r = p.cursor_row;
            if let Some(e) = p.entries.get(r).cloned() {
                if e.is_dir && !e.up && !p.marked.contains(&e.name) {
                    p.spawn_dir_size(&e.name, tx);
                }
            }
            p.toggle_mark_row(r);
            self.dirty = true;
            return;
        }
        if self.cmd.text.is_empty() {
            match ks {
                XK_KP_MULTIPLY => {
                    self.panel_mut(side).invert_marks();
                    self.dirty = true;
                    return;
                }
                XK_KP_DIVIDE => {
                    self.panel_mut(side).restore_marks();
                    self.dirty = true;
                    return;
                }
                XK_KP_ADD => {
                    if ctrl {
                        self.panel_mut(side).mark_all(true);
                        self.dirty = true;
                    } else if alt {
                        self.panel_mut(side).mark_same_ext(true);
                        self.dirty = true;
                    } else {
                        self.dispatch_action("mark_group", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    }
                    return;
                }
                XK_KP_SUBTRACT => {
                    if ctrl {
                        self.panel_mut(side).mark_all(false);
                        self.dirty = true;
                    } else if alt {
                        self.panel_mut(side).mark_same_ext(false);
                        self.dirty = true;
                    } else {
                        self.dispatch_action("unmark_group", conn, screen_num, win, gc, depth, surf, fonts, icons, clip);
                    }
                    return;
                }
                _ => {}
            }
        }

        // Cursor navigation (Up/Down/PageUp/PageDown/Home/End/Left/Right)
        let page = vis.saturating_sub(1).max(1) as isize;
        match ks {
            XK_UP => {
                self.cmd.focused = false;
                if shift {
                    let r = self.panel(side).cursor_row;
                    self.panel_mut(side).toggle_mark_row(r);
                }
                self.panel_mut(side).move_cursor(-1, vis);
                self.dirty = true;
                return;
            }
            XK_DOWN => {
                self.cmd.focused = false;
                if shift {
                    let r = self.panel(side).cursor_row;
                    self.panel_mut(side).toggle_mark_row(r);
                }
                self.panel_mut(side).move_cursor(1, vis);
                self.dirty = true;
                return;
            }
            XK_PAGE_UP => {
                let row = self.panel(side).cursor_row;
                let dest = row.saturating_sub(page as usize);
                if shift {
                    self.panel_mut(side).mark_rows(dest, row, true);
                }
                self.panel_mut(side).set_row(dest, vis);
                self.dirty = true;
                return;
            }
            XK_PAGE_DOWN => {
                let row = self.panel(side).cursor_row;
                let last = self.panel(side).entries.len().saturating_sub(1);
                let dest = (row + page as usize).min(last);
                if shift {
                    self.panel_mut(side).mark_rows(row, dest, true);
                }
                self.panel_mut(side).set_row(dest, vis);
                self.dirty = true;
                return;
            }
            XK_HOME => {
                if self.cmd.focused && !self.cmd.text.is_empty() {
                    self.cmd.cursor = 0;
                } else {
                    let row = self.panel(side).cursor_row;
                    if shift {
                        self.panel_mut(side).mark_rows(0, row, true);
                    }
                    self.panel_mut(side).set_row(0, vis);
                }
                self.dirty = true;
                return;
            }
            XK_END => {
                if self.cmd.focused && !self.cmd.text.is_empty() {
                    self.cmd.cursor = self.cmd.text.chars().count();
                } else {
                    let row = self.panel(side).cursor_row;
                    let last = self.panel(side).entries.len().saturating_sub(1);
                    if shift {
                        self.panel_mut(side).mark_rows(row, last, true);
                    }
                    self.panel_mut(side).set_row(last, vis);
                }
                self.dirty = true;
                return;
            }
            XK_LEFT => {
                if !self.cmd.text.is_empty() {
                    self.cmd.focused = true;
                    self.cmd.cursor = self.cmd.cursor.saturating_sub(1);
                } else {
                    self.panel_mut(side).move_cursor(-page, vis);
                }
                self.dirty = true;
                return;
            }
            XK_RIGHT => {
                if !self.cmd.text.is_empty() {
                    self.cmd.focused = true;
                    self.cmd.cursor = (self.cmd.cursor + 1).min(self.cmd.text.chars().count());
                } else {
                    self.panel_mut(side).move_cursor(page, vis);
                }
                self.dirty = true;
                return;
            }
            _ => {}
        }

        // Typing printable text feeds directly into the bottom command line (classic Twin Commander!)
        if !ctrl && !alt {
            if let Some(c) = ch {
                if c != ' ' || !self.cmd.text.is_empty() {
                    let mut chs: Vec<char> = self.cmd.text.chars().collect();
                    let pos = self.cmd.cursor.min(chs.len());
                    chs.insert(pos, c);
                    self.cmd.text = chs.into_iter().collect();
                    self.cmd.cursor = pos + 1;
                    self.dirty = true;
                }
            }
        }
    }
}


fn cursor_for_hit(hit: HitTarget) -> CursorKind {
    match hit {
        HitTarget::Splitter | HitTarget::ColDivider(_, _) => CursorKind::ResizeEW,
        HitTarget::CmdInput => CursorKind::Text,
        HitTarget::MenuBarItem(_)
        | HitTarget::ToolbarBtn(_)
        | HitTarget::FKeyBtn(_)
        | HitTarget::DriveCombo(_)
        | HitTarget::DriveBtnRoot(_)
        | HitTarget::DriveBtnHome(_)
        | HitTarget::DriveBtnUp(_)
        | HitTarget::Tab(_, _)
        | HitTarget::HistoryBtn(_)
        | HitTarget::HotlistBtn(_)
        | HitTarget::CrumbBtn(_)
        | HitTarget::ColHeader(_, _)
        | HitTarget::CmdDropBtn => CursorKind::Pointer,
        _ => CursorKind::Arrow,
    }
}

/// Inner paths of everything at the archive root (hidden names included): what
/// Unpack extracts.
/// Folder name for unpacking `arc_name` into a subfolder: the name without its archive
/// extension (`photos.tar.gz` → `photos`); never empty, `.` or `..`.
fn unpack_subfolder_name(arc_name: &str) -> String {
    const EXTS: [&str; 16] = [
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lz", ".tar.lzma", ".tgz", ".tbz2", ".tbz",
        ".txz", ".tar", ".zip", ".7z", ".rar", ".deb", ".iso",
    ];
    let low = arc_name.to_lowercase();
    let stem = EXTS
        .iter()
        .find(|e| low.ends_with(*e) && arc_name.to_ascii_lowercase().ends_with(*e))
        .and_then(|e| arc_name.get(..arc_name.len() - e.len()))
        .unwrap_or(arc_name);
    let stem = stem.trim();
    if stem.is_empty() || stem == "." || stem == ".." || stem.contains('/') {
        "archive".to_string()
    } else {
        stem.to_string()
    }
}

fn archive_top_level(idx: &crate::archive::ArchiveIndex) -> Vec<String> {
    idx.list_entries("", true).into_iter().filter_map(|m| m.archive_inner).collect()
}

/// Archiver command line for Pack (Alt+F5) and whether it adds to an existing
/// archive (zip, 7z) instead of replacing it (tar formats).
fn pack_command(target: &str, names: Vec<String>) -> (Vec<String>, bool) {
    let low = target.to_ascii_lowercase();
    let (mut v, appends): (Vec<String>, bool) = if low.ends_with(".zip") {
        (vec!["zip".into(), "-r".into(), "-y".into(), target.into(), "--".into()], true)
    } else if low.ends_with(".7z") {
        (vec!["7z".into(), "a".into(), "-y".into(), "-spd".into(), target.into(), "--".into()], true)
    } else {
        (vec!["tar".into(), "--force-local".into(), "-caf".into(), target.into(), "--".into()], false)
    };
    v.extend(names);
    (v, appends)
}

/// Copy / move for paste (Ctrl+V) and drag-and-drop drops: like F5 / F6 it asks
/// before replacing an existing file (the main loop serves the conflict prompt).
fn spawn_transfer_op(
    kind: FileOpKind,
    sources: Vec<PathBuf>,
    dest_dir: PathBuf,
    duplicate_on_same_dir: bool,
) -> Arc<FileOpProgress> {
    spawn_file_op_interactive(kind, sources, Some(dest_dir), None, duplicate_on_same_dir, None)
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let argv: Vec<String> = env::args().skip(1).collect();
    let cli_args = match parse_cli(&argv) {
        Ok(Some(a)) => a,
        Ok(None) => process::exit(OK),
        Err(code) => process::exit(code),
    };

    i18n::reload_active_locale();

    let t0 = Instant::now();
    let mut settings = CommanderSettings::load();
    let single = settings.single_instance && !cli_args.standalone && cli_args.shot.is_none();

    if single {
        let abs_paths: Vec<String> = cli_args
            .paths
            .iter()
            .map(|p| {
                let pb = PathBuf::from(p);
                let full = if pb.is_absolute() {
                    pb
                } else {
                    env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(pb)
                };
                normalize_path(&full).display().to_string()
            })
            .collect();
        let sock = ipc::socket_path(APP_ID, false);
        let req = json!({"args": abs_paths}).to_string();
        if let AskResult::Reply(_) = ipc::ask(&sock, &req, Duration::from_millis(500)) {
            process::exit(OK);
        }
    }

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-commander: cannot connect to X11: {e}");
            process::exit(1);
        }
    };
    let root = conn.setup().roots[screen_num].root;
    let geom_store = WindowGeomStore::for_app(APP_ID).ok();
    let fallback_scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let place_hint = if cli_args.shot.is_some() {
        None
    } else {
        geom_store
            .as_ref()
            .and_then(|s| s.load("main", fallback_scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2))
    };
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);

    // Match twincmd.py: classic TrueType bytecode interpreter (v35) in hard-pixel mode for razor-sharp stems
    let want_hard_pixel = settings.smooth_fonts == Some(false)
        || (settings.smooth_fonts.is_none()
            && nfua_common_rs::theme::font_smoothing() == nfua_common_rs::theme::FontSmoothing::Off);
    if want_hard_pixel && env::var_os("FREETYPE_PROPERTIES").is_none() {
        env::set_var("FREETYPE_PROPERTIES", "truetype:interpreter-version=35");
    }

    let mut fonts = match RenderFonts::new(&settings) {
        Some(f) => f,
        None => {
            eprintln!("nfua-commander: failed to initialize FreeType text engine");
            process::exit(1);
        }
    };
    let mut icons = CommanderIcons::new();

    // Window geometry restore (zero drift, clamped to workarea)
    let default_w = (1500.0 * scale).round() as u32;
    let default_h = (1000.0 * scale).round() as u32;
    let saved = if cli_args.shot.is_some() {
        SavedGeom::new(40, 40, default_w, default_h, false, scale)
    } else {
        geom_store
            .as_ref()
            .and_then(|s| s.load("main", scale))
            .unwrap_or_else(|| SavedGeom::new(60, 40, default_w, default_h, false, scale))
    };
    let min_w = (680.0 * scale).round() as u32;
    let min_h = (420.0 * scale).round() as u32;
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
        &conn,
        screen_num,
        saved.x,
        saved.y,
        saved.w,
        saved.h,
        min_w,
        min_h,
    );

    let win = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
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
            | EventMask::PROPERTY_CHANGE,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("nfua-commander: window creation failed: {e}");
            process::exit(1);
        }
    };

    let host = fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "localhost".into());
    let user = env::var("USER").unwrap_or_else(|_| "user".into());
    window_geom::set_window_title(
        &conn,
        win.window,
        &format!("{} - {user}@{host}", i18n::tr(APP_NAME)),
    );
    window_geom::set_wm_class(&conn, win.window, "nfua-commander", "NFUACommander");
    let mut win_scale = WindowScale::attach(&conn, root, win.window, scale);

    // Override initial left/right paths from CLI args
    if let Some(p0) = cli_args.paths.first() {
        settings.left_path = p0.clone();
        settings.active = "left".into();
    }
    if let Some(p1) = cli_args.paths.get(1) {
        settings.right_path = p1.clone();
    }

    let mut app = CommanderApp::new(settings, cli_args.theme_override, scale, ww as i32, wh as i32);
    app.relayout(&mut fonts.panel);

    let init_left = app.settings.left_path.clone();
    let init_right = app.settings.right_path.clone();
    let init_lcur = if app.settings.left_cursor.is_empty() {
        None
    } else {
        Some(app.settings.left_cursor.clone())
    };
    let init_rcur = if app.settings.right_cursor.is_empty() {
        None
    } else {
        Some(app.settings.right_cursor.clone())
    };
    app.navigate(Side::Left, PathBuf::from(&init_left), init_lcur, false);
    app.navigate(Side::Right, PathBuf::from(&init_right), init_rcur, false);

    // Zero-flicker first paint BEFORE mapping
    let mut surf = ShmSurface::new(&conn);
    app.render_and_present(&conn, win.window, win.gc, win.depth, &mut surf, &mut fonts.panel, &mut icons);
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    let _ = conn.flush();
    let open_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // `--shot` deterministic capture mode
    if let Some(shot_path) = cli_args.shot {
        // Wait up to 300ms if async dir load still pending
        let dl = Instant::now() + Duration::from_millis(300);
        while (app.left.loading_path.is_some() || app.right.loading_path.is_some())
            && Instant::now() < dl
        {
            app.poll_background();
            std::thread::sleep(Duration::from_millis(5));
        }
        app.render_and_present(&conn, win.window, win.gc, win.depth, &mut surf, &mut fonts.panel, &mut icons);
        if let Err(e) = surf.save_png(&shot_path) {
            eprintln!("nfua-commander: save_png failed: {e}");
            process::exit(1);
        }
        let info = json!({
            "ok": true,
            "open_ms": (open_ms * 100.0).round() / 100.0,
            "width": app.width,
            "height": app.height,
            "scale": app.scale,
            "theme": if app.light { "light" } else { "dark" },
            "left": app.left.path.display().to_string(),
            "right": app.right.path.display().to_string(),
            "left_entries": app.left.entries.len(),
            "right_entries": app.right.entries.len(),
        });
        println!("{info}");
        surf.release(&conn);
        let _ = conn.free_gc(win.gc);
        let _ = conn.destroy_window(win.window);
        let _ = conn.flush();
        process::exit(OK);
    }

    // IPC single-instance server (skipped in --standalone)
    let mut server = if !cli_args.standalone {
        LineServer::bind(&ipc::socket_path(APP_ID, false))
            .ok()
            .flatten()
    } else {
        None
    };

    let mut pkeys = PhysicalKeys::from_connection(&conn);
    let mut tkeys = keytext::TextKeymap::from_connection(&conn);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = ClipboardManager::new(&conn).expect("clipboard atoms");
    let mut xdnd = XdndTarget::new(&conn).expect("xdnd atoms");
    let _ = xdnd.advertise(&conn, win.window);

    let x11_fd = conn.stream().as_raw_fd();
    let wake_fd = fs_model::init_main_loop_wake();
    install_quit_signals();
    // Theme / font smoothing / region files are watched through inotify, so an idle window
    // sleeps in poll(2) without a timeout; the 1.2 s re-read is only the no-inotify fallback.
    let mut look_watch = FileWatcher::new(&look_watch_paths()).ok();

    // An event x11rb buffered while rendering (reply requests read the socket) never makes the
    // fd readable again: it is fetched before sleeping and handled first in the next round.
    let mut pending_ev: Option<Event> = None;

    // Main poll() event loop
    while !app.quit && !stop_requested() {
        app.poll_background();
        if let Some(op) = app.active_op.clone() {
            if let Some((prompt, reply_tx)) = op.take_pending_conflict() {
                let mut repaint = || {
                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                };
                let choice = dialogs_tools::show_conflict_dialog(
                    &conn,
                    screen_num,
                    win.window,
                    &mut fonts.ui,
                    app.scale,
                    app.light,
                    &prompt,
                    &app.region,
                    &mut repaint,
                );
                let _ = reply_tx.send(choice);
                app.dirty = true;
            }
        }

        // Live shell theme / smoothing / region reload (inotify, or every 1.2 s as a fallback)
        let look_changed = match look_watch.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => app.last_theme_check.elapsed() >= LOOK_POLL_FALLBACK,
        };
        if look_changed {
            app.last_theme_check = Instant::now();
            if app.settings.theme_mode == "follow" && app.theme_override.is_none() {
                let want_light = app.settings.is_light(None);
                if want_light != app.light {
                    app.light = want_light;
                    icons.clear();
                    app.dirty = true;
                }
            }
            if app.settings.smooth_fonts.is_none() && fonts.reload_smoothing() {
                app.dirty = true;
            }
            let new_region = RegionFormat::detect();
            if new_region != app.region {
                app.region = new_region;
                app.dirty = true;
            }
            let new_locale = i18n::reload_active_locale();
            if new_locale != app.last_locale {
                app.last_locale = new_locale;
                window_geom::set_window_title(
                    &conn,
                    win.window,
                    &format!("{} - {user}@{host}", i18n::tr(APP_NAME)),
                );
                app.dirty = true;
            }
        }

        // Update busy cursor while loading slow directory
        if app.left.loading_path.is_some() || app.right.loading_path.is_some() {
            cursors.set(&conn, win.window, CursorKind::Wait);
        }

        if app.quit || stop_requested() {
            break;
        }

        if app.dirty {
            app.render_and_present(&conn, win.window, win.gc, win.depth, &mut surf, &mut fonts.panel, &mut icons);
        }

        if app.quit || stop_requested() {
            break;
        }

        if pending_ev.is_none() {
            match conn.poll_for_event() {
                Ok(Some(ev)) => pending_ev = Some(ev),
                Ok(None) => {}
                Err(_) => break, // X connection lost: save and leave instead of spinning
            }
        }

        // Sleep until X11 / IPC / a worker result / a quit signal / a watched look file.
        // Unused slots carry fd -1, which poll(2) ignores.
        let mut fds = vec![
            libc::pollfd { fd: x11_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: quit_signal_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd {
                fd: look_watch.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if let Some(ref srv) = server {
            fds.push(libc::pollfd { fd: srv.listener_fd(), events: libc::POLLIN, revents: 0 });
            for cfd in srv.client_fds() {
                fds.push(libc::pollfd { fd: cfd, events: libc::POLLIN, revents: 0 });
            }
        }
        let timeout_ms = idle_timeout_ms(
            pending_ev.is_some(),
            app.active_op.is_some() || app.left.loading_path.is_some() || app.right.loading_path.is_some(),
            look_watch.is_none().then(|| LOOK_POLL_FALLBACK.saturating_sub(app.last_theme_check.elapsed())),
        );
        IN_IDLE_WAIT.store(true, AtomicOrdering::SeqCst);
        if !stop_requested() {
            // SAFETY: `fds` is a valid array of pollfd structs.
            unsafe {
                libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms);
            }
        }
        IN_IDLE_WAIT.store(false, AtomicOrdering::SeqCst);
        if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 && pending_ev.is_none() {
            break; // X server gone
        }
        if fds[1].revents != 0 {
            fs_model::drain_main_loop_wake();
        }
        if stop_requested() {
            break;
        }

        // Service IPC clients
        if let Some(ref mut srv) = server {
            let _ = srv.poll_once(|line, _pid| {
                Some(app.handle_ipc_line(
                    line,
                    &conn,
                    root,
                    win.window,
                    &mut clip,
                    &mut icons,
                    &mut fonts,
                ))
            });
        }

        // Drain all queued X11 events (coalescing MotionNotify to eliminate flicker!)
        let mut last_motion: Option<(i32, i32)> = None;
        while let Some(ev) = pending_ev.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                scale = ch.new;
                app.apply_scale_change(scale, &mut fonts.panel, &mut icons);
                let mut hints = [0u32; 18];
                hints[0] = 1 << 4; // PMinSize
                hints[5] = (680.0 * scale).round() as u32;
                hints[6] = (420.0 * scale).round() as u32;
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    win.window,
                    AtomEnum::WM_NORMAL_HINTS,
                    AtomEnum::WM_SIZE_HINTS,
                    &hints,
                );
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
            }
            match ev {
                Event::MotionNotify(m) if m.event == win.window => {
                    last_motion = Some((m.event_x as i32, m.event_y as i32));
                }
                Event::Expose(e) if e.window == win.window && e.count == 0 => {
                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                }
                Event::ConfigureNotify(c) if c.window == win.window => {
                    let nw = (c.width as i32).max(200);
                    let nh = (c.height as i32).max(160);
                    if nw != app.width || nh != app.height {
                        app.width = nw;
                        app.height = nh;
                        app.dirty = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.type_ == win.wm_protocols
                        && cm.data.as_data32()[0] == win.wm_delete_window
                    {
                        app.quit = true;
                        break;
                    }
                    match xdnd.handle_client_message(&conn, win.window, &cm) {
                        XdndEvent::Hover { root_x, root_y } => {
                            let (ox, oy) = CommanderApp::win_origin(&conn, root, win.window);
                            let lx = root_x - ox;
                            let ly = root_y - oy;
                            app.left.drop_hover_row = None;
                            app.right.drop_hover_row = None;
                            if let HitTarget::ListRow(side, row) =
                                hit_test(&app.layout, &app.left, &app.right, lx, ly)
                            {
                                if app.panel(side).entries.get(row).map(|e| e.is_dir).unwrap_or(false) {
                                    app.panel_mut(side).drop_hover_row = Some(row);
                                }
                            }
                            app.dirty = true;
                        }
                        XdndEvent::Leave => {
                            app.left.drop_hover_row = None;
                            app.right.drop_hover_row = None;
                            app.dirty = true;
                        }
                        _ => {}
                    }
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(ev) => {
                    clip.handle_selection_clear(&ev);
                }
                Event::SelectionNotify(sn) => {
                    if let Some(paths) = xdnd.handle_selection_notify(&conn, win.window, &sn) {
                        app.left.drop_hover_row = None;
                        app.right.drop_hover_row = None;
                        if !paths.is_empty() {
                            let target = app.active_panel().path.clone();
                            app.active_op = Some(spawn_transfer_op(FileOpKind::Copy, paths, target, false));
                            app.dirty = true;
                        }
                    }
                }
                Event::MappingNotify(_) => {
                    // Layout / keymap changed after launch (setxkbmap, layout switcher).
                    pkeys = PhysicalKeys::from_connection(&conn);
                    tkeys = keytext::TextKeymap::from_connection(&conn);
                }
                Event::LeaveNotify(_) => {
                    if app.hover != HitTarget::None {
                        app.hover = HitTarget::None;
                        app.dirty = true;
                    }
                }
                Event::KeyPress(kp) if kp.event == win.window => {
                    app.handle_key(
                        kp.detail,
                        kp.state,
                        &pkeys,
                        &tkeys,
                        &conn,
                        screen_num,
                        win.window,
                        win.gc,
                        win.depth,
                        &mut surf,
                        &mut fonts,
                        &mut icons,
                        &mut clip,
                    );
                }
                Event::ButtonPress(bp) if bp.event == win.window => {
                    let px = bp.event_x as i32;
                    let py = bp.event_y as i32;
                    let hit = hit_test(&app.layout, &app.left, &app.right, px, py);

                    // Mouse wheel: 1 row per event (the 3x wheel driver sends 3 events per notch)
                    if matches!(bp.detail, 4..=7) {
                        if bp.detail <= 5 {
                            let side = if app.layout.right.bounds.contains(px, py) {
                                Side::Right
                            } else {
                                Side::Left
                            };
                            let vis = app.visible_rows(side);
                            let delta = if bp.detail == 4 { -1 } else { 1 };
                            app.panel_mut(side).scroll_by(delta, vis);
                            app.dirty = true;
                        }
                        continue;
                    }

                    // Mouse Back/Forward buttons (8/9)
                    if bp.detail == 8 || bp.detail == 9 {
                        let side = if app.layout.right.bounds.contains(px, py) {
                            Side::Right
                        } else {
                            Side::Left
                        };
                        app.set_active(side);
                        if bp.detail == 8 {
                            app.go_back(side);
                        } else {
                            app.go_forward(side);
                        }
                        continue;
                    }

                    // Middle-click: toggle mark on row, or close tab on tabbar
                    if bp.detail == 2 {
                        match hit {
                            HitTarget::ListRow(side, row) => {
                                app.set_active(side);
                                app.panel_mut(side).toggle_mark_row(row);
                                app.dirty = true;
                            }
                            HitTarget::Tab(side, idx) => {
                                app.close_tab(side, Some(idx));
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Right-click context menus
                    if bp.detail == 3 {
                        match hit {
                            HitTarget::ListRow(side, row) => {
                                app.set_active(side);
                                let vis = app.visible_rows(side);
                                app.panel_mut(side).set_row(row, vis);
                                app.render_and_present(
                                    &conn, win.window, win.gc, win.depth, &mut surf, &mut fonts.panel, &mut icons,
                                );
                                let items = menus::build_item_context_menu(app.panel(side), true);
                                if let Some(act) = app.show_popup(
                                    &items, px, py, &conn, screen_num, win.window, win.gc, win.depth,
                                    &mut surf, &mut fonts.ui, &mut icons,
                                ) {
                                    app.dispatch_action(
                                        &act, &conn, screen_num, win.window, win.gc, win.depth,
                                        &mut surf, &mut fonts, &mut icons, &mut clip,
                                    );
                                }
                            }
                            HitTarget::ListEmpty(side) => {
                                app.set_active(side);
                                let items = menus::build_item_context_menu(app.panel(side), false);
                                if let Some(act) = app.show_popup(
                                    &items, px, py, &conn, screen_num, win.window, win.gc, win.depth,
                                    &mut surf, &mut fonts.ui, &mut icons,
                                ) {
                                    app.dispatch_action(
                                        &act, &conn, screen_num, win.window, win.gc, win.depth,
                                        &mut surf, &mut fonts, &mut icons, &mut clip,
                                    );
                                }
                            }
                            HitTarget::ColHeader(side, _) => {
                                app.set_active(side);
                                let items = menus::build_col_header_menu(&app.settings);
                                if let Some(act) = app.show_popup(
                                    &items, px, py, &conn, screen_num, win.window, win.gc, win.depth,
                                    &mut surf, &mut fonts.ui, &mut icons,
                                ) {
                                    app.dispatch_action(
                                        &act, &conn, screen_num, win.window, win.gc, win.depth,
                                        &mut surf, &mut fonts, &mut icons, &mut clip,
                                    );
                                }
                            }
                            HitTarget::Tab(side, idx) => {
                                app.set_active(side);
                                let items = menus::build_tab_menu(Some(idx));
                                if let Some(act) = app.show_popup(
                                    &items, px, py, &conn, screen_num, win.window, win.gc, win.depth,
                                    &mut surf, &mut fonts.ui, &mut icons,
                                ) {
                                    app.dispatch_action(
                                        &act, &conn, screen_num, win.window, win.gc, win.depth,
                                        &mut surf, &mut fonts, &mut icons, &mut clip,
                                    );
                                }
                            }
                            HitTarget::TabBarEmpty(side) => {
                                app.set_active(side);
                                let items = menus::build_tab_menu(None);
                                if let Some(act) = app.show_popup(
                                    &items, px, py, &conn, screen_num, win.window, win.gc, win.depth,
                                    &mut surf, &mut fonts.ui, &mut icons,
                                ) {
                                    app.dispatch_action(
                                        &act, &conn, screen_num, win.window, win.gc, win.depth,
                                        &mut surf, &mut fonts, &mut icons, &mut clip,
                                    );
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Left-click
                    if bp.detail != 1 {
                        continue;
                    }
                    let is_dbl = app
                        .last_click
                        .map(|(t, prev)| prev == hit && t.elapsed() <= Duration::from_millis(400))
                        .unwrap_or(false);
                    app.last_click = if is_dbl { None } else { Some((Instant::now(), hit)) };

                    // Clicking outside commits inline editors
                    let mut rename_notice = None;
                    if app.left.inline_rename.is_some() {
                        rename_notice = app.commit_inline_rename(Side::Left, true);
                    }
                    if app.right.inline_rename.is_some() {
                        rename_notice = rename_notice.or(app.commit_inline_rename(Side::Right, true));
                    }
                    if let Some(msg) = rename_notice {
                        app.render_and_present(&conn, win.window, win.gc, win.depth, &mut surf, &mut fonts.panel, &mut icons);
                        let mut repaint = || {
                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                        };
                        dialogs::show_message_dialog(
                            &conn,
                            screen_num,
                            win.window,
                            &mut fonts.ui,
                            app.scale,
                            app.light,
                            i18n::tr(APP_NAME),
                            &msg,
                            &mut repaint,
                        );
                        continue;
                    }
                    if !matches!(hit, HitTarget::PathLabel(_)) {
                        app.left.path_editing = None;
                        app.right.path_editing = None;
                    }
                    app.cmd.focused = matches!(hit, HitTarget::CmdInput);

                    match hit {
                        HitTarget::MenuBarItem(idx) => {
                            app.open_menubar_cascade(
                                idx, &conn, screen_num, root, win.window, win.gc, win.depth,
                                &mut surf, &mut fonts, &mut icons, &mut clip,
                            );
                        }
                        HitTarget::ToolbarBtn(idx) => {
                            if let Some(spec) = TOOLBAR_ITEMS.get(idx) {
                                app.dispatch_action(
                                    spec.id, &conn, screen_num, win.window, win.gc, win.depth,
                                    &mut surf, &mut fonts, &mut icons, &mut clip,
                                );
                            }
                        }
                        HitTarget::FKeyBtn(idx) => {
                            if let Some(&(id, _)) = FKEY_LABELS.get(idx) {
                                app.dispatch_action(
                                    id, &conn, screen_num, win.window, win.gc, win.depth,
                                    &mut surf, &mut fonts, &mut icons, &mut clip,
                                );
                            }
                        }
                        HitTarget::Splitter => {
                            app.drag = DragMode::Splitter;
                        }
                        HitTarget::ColDivider(side, col) => {
                            let pl = if side == Side::Left {
                                &app.layout.left
                            } else {
                                &app.layout.right
                            };
                            let orig = [
                                (pl.col_rects[1].w as f32 / app.scale).round() as i32,
                                (pl.col_rects[2].w as f32 / app.scale).round() as i32,
                                (pl.col_rects[3].w as f32 / app.scale).round() as i32,
                            ];
                            app.drag = DragMode::ColDivider {
                                side,
                                col,
                                start_x: px,
                                orig_widths: orig,
                            };
                        }
                        HitTarget::ColHeader(side, col) => {
                            app.set_active(side);
                            let vis = app.visible_rows(side);
                            app.panel_mut(side).sort_by(col, None, vis);
                            app.dirty = true;
                        }
                        HitTarget::DriveCombo(side) => {
                            let r = if side == Side::Left {
                                app.layout.left.drive_combo
                            } else {
                                app.layout.right.drive_combo
                            };
                            app.open_drive_popup(
                                side, r, &conn, screen_num, win.window, win.gc, win.depth,
                                &mut surf, &mut fonts.ui, &mut icons,
                            );
                        }
                        HitTarget::DriveBtnRoot(side) => {
                            app.set_active(side);
                            app.navigate(side, PathBuf::from("/"), None, true);
                        }
                        HitTarget::DriveBtnHome(side) => {
                            app.set_active(side);
                            let home = env::var("HOME").unwrap_or_else(|_| "/".into());
                            app.navigate(side, PathBuf::from(home), None, true);
                        }
                        HitTarget::DriveBtnUp(side) => {
                            app.set_active(side);
                            app.go_up(side);
                        }
                        HitTarget::Tab(side, idx) => {
                            app.set_active(side);
                            app.switch_tab(side, idx);
                        }
                        HitTarget::TabBarEmpty(side) if is_dbl => {
                            app.set_active(side);
                            app.new_tab(side, None);
                        }
                        HitTarget::HistoryBtn(side) => {
                            let r = if side == Side::Left {
                                app.layout.left.btn_hist
                            } else {
                                app.layout.right.btn_hist
                            };
                            app.open_history_popup(
                                side, r, &conn, screen_num, win.window, win.gc, win.depth,
                                &mut surf, &mut fonts.ui, &mut icons,
                            );
                        }
                        HitTarget::HotlistBtn(side) => {
                            let r = if side == Side::Left {
                                app.layout.left.btn_hot
                            } else {
                                app.layout.right.btn_hot
                            };
                            app.open_hotlist_popup(
                                side, r, &conn, screen_num, win.window, win.gc, win.depth,
                                &mut surf, &mut fonts.ui, &mut icons,
                            );
                        }
                        HitTarget::CrumbBtn(side) => {
                            let r = if side == Side::Left {
                                app.layout.left.btn_crumb
                            } else {
                                app.layout.right.btn_crumb
                            };
                            app.open_parents_popup(
                                side, r, &conn, screen_num, win.window, win.gc, win.depth,
                                &mut surf, &mut fonts.ui, &mut icons,
                            );
                        }
                        HitTarget::PathLabel(side) => {
                            app.set_active(side);
                            if is_dbl {
                                let txt = app.panel(side).path.display().to_string();
                                let len = txt.chars().count();
                                app.panel_mut(side).path_editing = Some((txt, len, true));
                                app.dirty = true;
                            }
                        }
                        HitTarget::ListRow(side, row) => {
                            app.set_active(side);
                            let vis = app.visible_rows(side);
                            let ctrl = bp.state.contains(KeyButMask::CONTROL);
                            let shift = bp.state.contains(KeyButMask::SHIFT);
                            app.panel_mut(side).set_row(row, vis);
                            if ctrl {
                                app.panel_mut(side).toggle_mark_row(row);
                            } else if shift {
                                let anchor = app.panel(side).anchor_row;
                                let (lo, hi) = if anchor <= row {
                                    (anchor, row)
                                } else {
                                    (row, anchor)
                                };
                                app.panel_mut(side).mark_rows(lo, hi, true);
                            } else {
                                app.panel_mut(side).anchor_row = row;
                                if is_dbl {
                                    app.dispatch_action(
                                        "open", &conn, screen_num, win.window, win.gc, win.depth,
                                        &mut surf, &mut fonts, &mut icons, &mut clip,
                                    );
                                }
                            }
                            app.dirty = true;
                        }
                        HitTarget::ListEmpty(side) => {
                            app.set_active(side);
                            app.dirty = true;
                        }
                        HitTarget::ScrollbarThumb(side) | HitTarget::ScrollbarTrack(side) => {
                            let sb = if side == Side::Left {
                                app.layout.left.vscroll
                            } else {
                                app.layout.right.vscroll
                            };
                            if let Some(sb) = sb {
                                if let Some((grab_offset, jumped)) = sb.on_press(px, py) {
                                    app.drag = DragMode::Scrollbar { side, grab_offset };
                                    if let Some(new_scroll) = jumped {
                                        app.panel_mut(side).scroll_row = new_scroll.max(0) as usize;
                                    }
                                    app.dirty = true;
                                }
                            }
                        }
                        HitTarget::CmdDropBtn => {
                            let r = app.layout.cmd_input;
                            app.open_cmd_history_popup(
                                r, &conn, screen_num, win.window, win.gc, win.depth,
                                &mut surf, &mut fonts.ui, &mut icons,
                            );
                        }
                        HitTarget::CmdInput => {
                            app.cmd.cursor = app.cmd.text.chars().count();
                            app.dirty = true;
                        }
                        _ => {}
                    }
                }
                Event::ButtonRelease(br)
                    if br.event == win.window && br.detail == 1 && app.drag != DragMode::None =>
                {
                    app.drag = DragMode::None;
                }
                _ => {}
            }
        }

        // Apply coalesced MotionNotify once per frame
        if let Some((mx, my)) = last_motion {
            match app.drag {
                DragMode::Splitter => {
                    let ratio = (mx as f32 / app.width.max(1) as f32).clamp(0.15, 0.85);
                    if (ratio - app.settings.split_ratio).abs() > 0.001 {
                        app.settings.split_ratio = ratio;
                        app.dirty = true;
                    }
                }
                DragMode::ColDivider {
                    side,
                    col,
                    start_x,
                    orig_widths,
                } => {
                    let dx_log = ((mx - start_x) as f32 / app.scale).round() as i32;
                    let mut w = orig_widths;
                    match col {
                        0 => {
                            w[0] = (orig_widths[0] - dx_log).clamp(36, 400);
                        }
                        1 => {
                            w[0] = (orig_widths[0] + dx_log).clamp(36, 400);
                            w[1] = (orig_widths[1] - dx_log).clamp(36, 400);
                        }
                        2 => {
                            w[1] = (orig_widths[1] + dx_log).clamp(36, 400);
                            w[2] = (orig_widths[2] - dx_log).clamp(36, 400);
                        }
                        _ => {}
                    }
                    app.panel_mut(side).col_widths = Some(w);
                    app.dirty = true;
                }
                DragMode::Scrollbar { side, grab_offset } => {
                    let sb = if side == Side::Left {
                        app.layout.left.vscroll
                    } else {
                        app.layout.right.vscroll
                    };
                    if let Some(sb) = sb {
                        let new_scroll = sb.drag_scroll(my, grab_offset).max(0) as usize;
                        if app.panel(side).scroll_row != new_scroll {
                            app.panel_mut(side).scroll_row = new_scroll;
                            app.dirty = true;
                        }
                    }
                }
                DragMode::None => {
                    let hit = hit_test(&app.layout, &app.left, &app.right, mx, my);
                    cursors.set(&conn, win.window, cursor_for_hit(hit));
                    if hit != app.hover {
                        app.hover = hit;
                        app.dirty = true;
                    }
                }
            }
        }
    }

    // Save outer window geometry & settings cleanly on exit
    if let Some(ref store) = geom_store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, root, win.window) {
            let maxd = window_geom::is_maximized(&conn, win.window);
            let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, maxd, scale));
        }
    }
    app.sync_settings_from_state();
    let _ = app.settings.save();
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.free_gc(win.gc);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
}

// ---------------------------------------------------------------------------
// Comprehensive Unit Tests (strictly fenced in /tmp/nfua-commander-test-*)
// ---------------------------------------------------------------------------

/// Expand `%P`, `%N`, and `%T` tokens in a Start-menu command template in a single pass
/// so token sequences inside substituted paths/filenames can never be re-expanded.
pub(crate) fn expand_start_menu_cmd(raw_cmd: &str, p: &str, n: &str, t: &str) -> String {
    let src = raw_cmd.trim();
    let mut out = String::with_capacity(src.len() + 32);
    let mut i = 0usize;
    let b = src.as_bytes();
    while i < b.len() {
        if b[i] == b'%' && i + 1 < b.len() {
            match b[i + 1] {
                b'P' => {
                    out.push_str(p);
                    i += 2;
                    continue;
                }
                b'N' => {
                    out.push_str(n);
                    i += 2;
                    continue;
                }
                b'T' => {
                    out.push_str(t);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_model::{cmp_names, fmt_bytes, fmt_k, glob_match, scan_dir, Entry};
    use std::cmp::Ordering;

    fn mk_temp_dir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(format!(
            "/tmp/nfua-commander-test-{tag}-{}-{}",
            process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mk_temp_dir");
        dir
    }

    #[test]
    fn natural_and_cyrillic_sorting() {
        assert_eq!(cmp_names("file2.txt", "file10.txt", true), Ordering::Less);
        assert_eq!(cmp_names("file10.txt", "file2.txt", false), Ordering::Less);
        assert_eq!(cmp_names("газета", "ґрунт", true), Ordering::Less);
        assert_eq!(cmp_names("ґрунт", "дім", true), Ordering::Less);
        assert_eq!(cmp_names("еней", "єнот", true), Ordering::Less);
        assert_eq!(cmp_names("єнот", "жаба", true), Ordering::Less);
        assert_eq!(cmp_names("ирій", "історія", true), Ordering::Less);
        assert_eq!(cmp_names("історія", "їжак", true), Ordering::Less);
        assert_eq!(cmp_names("їжак", "йод", true), Ordering::Less);
    }

    #[test]
    fn glob_and_filter_matching() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(glob_match("*.RS", "main.rs"));
        assert!(!glob_match("*.rs", "main.py"));
        assert!(glob_match("note?.txt", "notes.txt"));
        assert!(glob_match("*report*", "annual_report_2026.pdf"));
    }

    #[test]
    fn start_menu_template_expands_in_single_pass() {
        // Folder named `pics%N` + file named `$(touch /tmp/pwn)` must NOT re-expand `%N` inside `%P`!
        let out = expand_start_menu_cmd(
            "echo %P %N %T",
            "'/tmp/pics%N'",
            "'$(touch /tmp/pwn)'",
            "'/tmp/dst%P'",
        );
        assert_eq!(out, "echo '/tmp/pics%N' '$(touch /tmp/pwn)' '/tmp/dst%P'");
    }

    #[test]
    fn panel_sorting_marking_and_tabs() {
        let mut p = PanelState::new(Side::Left, false, true, true);
        p.path = PathBuf::from("/tmp/demo");
        p.up_entry = Some(Entry::new("..".into(), PathBuf::from("/tmp"), true, false, 0, 0, (false, true, false)));
        p.all_entries = vec![
            Entry::new("file10.txt".into(), PathBuf::from("/tmp/demo/file10.txt"), false, false, 2048, 100, (false, false, false)),
            Entry::new("file2.txt".into(), PathBuf::from("/tmp/demo/file2.txt"), false, false, 512, 200, (false, false, false)),
            Entry::new("Alpha".into(), PathBuf::from("/tmp/demo/Alpha"), true, false, 0, 50, (false, false, false)),
            Entry::new("notes.md".into(), PathBuf::from("/tmp/demo/notes.md"), false, false, 1024, 300, (false, false, false)),
        ];
        p.rebuild();

        // Row 0 = [..], Row 1 = [Alpha], Row 2 = file2.txt, Row 3 = file10.txt, Row 4 = notes.md
        assert_eq!(p.entries.len(), 5);
        assert!(p.entries[0].up);
        assert_eq!(p.entries[1].name, "Alpha");
        assert_eq!(p.entries[2].name, "file2.txt");
        assert_eq!(p.entries[3].name, "file10.txt");
        assert_eq!(p.entries[4].name, "notes.md");

        // Sort by size descending
        p.sort_by(2, Some(true), 20);
        assert_eq!(p.entries[1].name, "Alpha"); // dirs stay first
        assert_eq!(p.entries[2].name, "file10.txt"); // 2048
        assert_eq!(p.entries[3].name, "notes.md"); // 1024
        assert_eq!(p.entries[4].name, "file2.txt"); // 512

        // Mark & invert
        p.toggle_mark_row(2);
        assert!(p.marked.contains("file10.txt"));
        p.invert_marks();
        assert!(!p.marked.contains("file10.txt"));
        assert!(p.marked.contains("notes.md"));
        assert!(p.marked.contains("file2.txt"));
        assert!(!p.marked.contains("Alpha")); // invert skips dirs like twincmd.py

        // Filter hides non-matching files, keeps dirs
        p.set_filter("*.md", 20);
        assert_eq!(p.entries.len(), 3); // [..], Alpha, notes.md
        p.set_filter("", 20);
        assert_eq!(p.entries.len(), 5);

        // Tabs
        assert_eq!(p.tabs.len(), 1);
        let idx = p.new_tab(Some(PathBuf::from("/etc")));
        assert_eq!(idx, 1);
        assert_eq!(p.tabs.len(), 2);
        assert!(p.close_tab(1).is_some());
        assert_eq!(p.tabs.len(), 1);
    }

    #[test]
    fn fenced_async_copy_move_mkdir_delete() {
        let root = mk_temp_dir("ops");
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        let f1 = src_dir.join("hello.txt");
        fs::write(&f1, b"hello commander").unwrap();

        // Scan dir
        let scanned = scan_dir(&src_dir, false).unwrap();
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].name, "hello.txt");

        // Async Copy
        let op = spawn_file_op(FileOpKind::Copy, vec![f1.clone()], Some(dst_dir.clone()), None, false);
        let dl = Instant::now() + Duration::from_secs(3);
        while !op.done.load(AtomicOrdering::Acquire) && Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(op.done.load(AtomicOrdering::Acquire));
        assert!(dst_dir.join("hello.txt").is_file());
        assert_eq!(fs::read(dst_dir.join("hello.txt")).unwrap(), b"hello commander");

        // Async Move with rename
        let op2 = spawn_file_op(
            FileOpKind::Move,
            vec![dst_dir.join("hello.txt")],
            Some(dst_dir.clone()),
            Some("renamed.txt".into()),
            false,
        );
        while !op2.done.load(AtomicOrdering::Acquire) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!dst_dir.join("hello.txt").exists());
        assert!(dst_dir.join("renamed.txt").is_file());

        // Async Permanent Delete
        let op3 = spawn_file_op(
            FileOpKind::Delete,
            vec![dst_dir.join("renamed.txt")],
            None,
            None,
            false,
        );
        while !op3.done.load(AtomicOrdering::Acquire) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!dst_dir.join("renamed.txt").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn paste_and_drop_ask_before_replacing_existing_file() {
        let root = mk_temp_dir("paste-conflict");
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        fs::write(src_dir.join("a.txt"), b"NEW").unwrap();
        fs::write(dst_dir.join("a.txt"), b"OLD").unwrap();

        let op = super::spawn_transfer_op(FileOpKind::Copy, vec![src_dir.join("a.txt")], dst_dir.clone(), false);
        let dl = Instant::now() + Duration::from_secs(3);
        let mut asked = None;
        while asked.is_none() && Instant::now() < dl {
            asked = op.take_pending_conflict();
            std::thread::sleep(Duration::from_millis(5));
        }
        let (_prompt, reply) = asked.expect("existing file must trigger a conflict prompt");
        assert_eq!(fs::read(dst_dir.join("a.txt")).unwrap(), b"OLD");
        reply.send(crate::fs_model::ConflictResolution::Skip).unwrap();
        while !op.done.load(AtomicOrdering::Acquire) && Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(op.done.load(AtomicOrdering::Acquire));
        assert_eq!(fs::read(dst_dir.join("a.txt")).unwrap(), b"OLD", "Skip keeps the existing file");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pack_command_knows_which_formats_replace() {
        let (cmd, appends) = super::pack_command("/t/a.tar.gz", vec!["x".into()]);
        assert_eq!(cmd[0], "tar");
        assert!(!appends, "tar replaces an existing archive, so Pack must ask first");
        assert_eq!(cmd.last().unwrap(), "x");
        let (cmd, appends) = super::pack_command("/t/A.ZIP", vec!["-dash".into()]);
        assert_eq!(cmd[0], "zip");
        assert!(appends);
        assert_eq!(&cmd[cmd.len() - 2..], ["--", "-dash"], "names after -- so they are never options");
        let (cmd, appends) = super::pack_command("/t/a.7z", vec![]);
        assert_eq!((cmd[0].as_str(), appends), ("7z", true));
    }

    #[test]
    fn settings_get_set_and_formatters() {
        let mut s = CommanderSettings::default();
        assert_eq!(s.get_key("theme_mode"), Some(json!("follow")));
        assert!(s.set_key("theme_mode", "dark").is_ok());
        assert_eq!(s.get_key("theme_mode"), Some(json!("dark")));
        assert!(s.set_key("theme_mode", "neon").is_err());
        assert!(s.set_key("show_hidden", "true").is_ok());
        assert!(s.show_hidden);
        assert_eq!(fmt_k(0), "0");
        assert_eq!(fmt_k(1), "1");
        assert_eq!(fmt_k(2048), "2");
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(2048), "2.0 KB");
        // Verify 1:1 Ukrainian / European regional formatting (space grouping + DD.MM.YYYY HH:MM)
        let ua = RegionFormat::uk_ua();
        assert_eq!(ua.fmt_num(2_024_384_466), "2 024 384 466");
        assert_eq!(ua.fmt_k(20_537_900_032), "20 056 543");
        assert_eq!(ua.fmt_bytes(1_869_169_767_219), "1,7 TB");
        let dt = ua.fmt_date(1_776_300_180);
        assert!(dt.contains(".2026 ") && dt.len() == 16, "unexpected ua date: {dt}");
        // Verify US regional formatting (comma grouping + MM/DD/YYYY)
        let us = RegionFormat::en_us();
        assert_eq!(us.fmt_num(2_024_384_466), "2,024,384,466");
        assert_eq!(us.fmt_bytes(1_869_169_767_219), "1.7 TB");
        let dt_us = us.fmt_date(1_776_300_180);
        assert!(dt_us.contains("/2026 "), "unexpected us date: {dt_us}");
        // Verify default panel_bold
        assert!(s.panel_bold);
        assert_eq!(s.get_key("panel_bold"), Some(json!(true)));
        assert!(s.set_key("panel_bold", "false").is_ok());
        assert!(!s.panel_bold);
    }

    #[test]
    fn shell_quoting_and_splitting() {
        assert_eq!(shell_quote("simple.txt"), "simple.txt");
        assert_eq!(shell_quote("my file.txt"), "'my file.txt'");
        assert_eq!(
            split_shell_words("echo 'hello world' \"foo bar\" baz"),
            vec!["echo", "hello world", "foo bar", "baz"]
        );
    }

    #[test]
    fn custom_font_config_roundtrip_and_cli_keys() {
        let mut s = CommanderSettings::default();
        assert_eq!(s.font_family, fonts::SYSTEM_DEFAULT_FONT);
        assert_eq!(s.font_size, settings::DEFAULT_FONT_PT);
        assert!(s.font_bold);
        assert_eq!(s.viewer_font_family, fonts::SYSTEM_DEFAULT_FONT);
        assert_eq!(s.viewer_font_size, settings::DEFAULT_FONT_PT);
        assert_eq!(s.effective_font_family(), None);
        assert_eq!(s.effective_viewer_font_family(), None);

        // Set arbitrary custom font families & sizes via CLI key API
        assert!(s.set_key("font_family", "JetBrains Mono").is_ok());
        assert!(s.set_key("font_size", "12").is_ok());
        assert!(s.set_key("font_bold", "false").is_ok());
        assert!(s.set_key("viewer_font_family", "Fira Code").is_ok());
        assert!(s.set_key("viewer_font_size", "14").is_ok());

        assert_eq!(s.effective_font_family(), Some("JetBrains Mono"));
        assert_eq!(s.effective_viewer_font_family(), Some("Fira Code"));
        assert_eq!(s.font_size, 12);
        assert_eq!(s.font_px, 32); // 12 pt -> 16 logical px -> 32 px at 200%
        assert!(!s.font_bold);
        assert!(!s.panel_bold);

        // Full JSON round-trip preserves arbitrary custom font names
        let encoded = serde_json::to_string_pretty(&s).expect("serialize settings");
        let decoded = CommanderSettings::from_json_str(&encoded).expect("deserialize settings");
        assert_eq!(decoded.font_family, "JetBrains Mono");
        assert_eq!(decoded.font_size, 12);
        assert_eq!(decoded.font_px, 32);
        assert!(!decoded.font_bold);
        assert!(!decoded.panel_bold);
        assert_eq!(decoded.viewer_font_family, "Fira Code");
        assert_eq!(decoded.viewer_font_size, 14);

        // Bounds validation on font_size / viewer_font_size
        assert!(s.set_key("font_size", "7").is_err());
        assert!(s.set_key("font_size", "25").is_err());
        assert!(s.set_key("viewer_font_size", "4").is_err());
        assert!(s.set_key("viewer_font_size", "30").is_err());

        // Resetting via empty / "default" / "system" normalizes cleanly to System default
        assert!(s.set_key("font_family", "default").is_ok());
        assert_eq!(s.font_family, fonts::SYSTEM_DEFAULT_FONT);
        assert_eq!(s.effective_font_family(), None);
        assert!(s.set_key("viewer_font_family", "").is_ok());
        assert_eq!(s.viewer_font_family, fonts::SYSTEM_DEFAULT_FONT);
        assert_eq!(s.effective_viewer_font_family(), None);

        // Key schema advertises the new font keys
        let specs = key_specs();
        for k in [
            "font_family",
            "font_size",
            "font_bold",
            "viewer_font_family",
            "viewer_font_size",
            "panel_bold",
            "font_px",
        ] {
            assert!(specs.contains_key(k), "missing key spec for {k}");
        }
    }

    #[test]
    fn legacy_font_config_backward_compatibility() {
        // Legacy settings.json containing only font_px and panel_bold (no font_family/font_size/font_bold)
        let legacy_json = r#"{"font_px": 32, "panel_bold": false, "theme_mode": "dark"}"#;
        let s = CommanderSettings::from_json_str(legacy_json).expect("parse legacy json");
        assert_eq!(s.font_family, fonts::SYSTEM_DEFAULT_FONT);
        assert_eq!(s.font_px, 32);
        assert_eq!(s.font_size, 12);
        assert!(!s.panel_bold);
        assert!(!s.font_bold);

        // Modern minimal JSON containing only font_family, font_size, font_bold (no font_px/panel_bold)
        let modern_json = r#"{"font_family": "Liberation Mono", "font_size": 16, "font_bold": false}"#;
        let s2 = CommanderSettings::from_json_str(modern_json).expect("parse modern json");
        assert_eq!(s2.font_family, "Liberation Mono");
        assert_eq!(s2.font_size, 16);
        assert_eq!(s2.font_px, settings::pt_to_px200(16));
        assert!(!s2.font_bold);
        assert!(!s2.panel_bold);

        // Point <-> px200 round-trip across the entire supported 8..=24 pt range
        for pt in settings::MIN_FONT_PT..=settings::MAX_FONT_PT {
            let px200 = settings::pt_to_px200(pt);
            assert_eq!(settings::px200_to_pt(px200), pt, "round-trip failed for {pt} pt");
        }
    }

    #[test]
    fn layout_and_hit_testing() {
        let Some(mut text) = CommanderFontEngine::new(None, None, TextMode::HardPixel) else {
            return;
        };
        let mut left = PanelState::new(Side::Left, false, true, true);
        let mut right = PanelState::new(Side::Right, false, true, true);
        left.all_entries = vec![Entry::new(
            "notes.txt".into(),
            PathBuf::from("/tmp/notes.txt"),
            false,
            false,
            100,
            0,
            (false, false, false),
        )];
        left.rebuild();
        right.rebuild();
        let lay = compute_layout(3000, 2000, 2.0, 12.0, true, 0.5, &left, &right, &mut text);
        assert_eq!(lay.menubar_items.len(), 8);
        assert_eq!(lay.toolbar_btns.len(), TOOLBAR_ITEMS.len());
        assert_eq!(lay.fkey_btns.len(), 7);
        assert_eq!(
            hit_test(&lay, &left, &right, lay.menubar_items[0].x + 5, lay.menubar_items[0].y + 5),
            HitTarget::MenuBarItem(0)
        );
        assert_eq!(
            hit_test(&lay, &left, &right, lay.fkey_btns[4].x + 10, lay.fkey_btns[4].y + 10),
            HitTarget::FKeyBtn(4)
        );
        assert_eq!(
            hit_test(
                &lay,
                &left,
                &right,
                lay.left.list_viewport.x + 20,
                lay.left.list_viewport.y + 5
            ),
            HitTarget::ListRow(Side::Left, 0)
        );
    }

    #[test]
    fn interactive_conflict_resolution_skip_autorename_and_overwrite() {
        use crate::fs_model::ConflictResolution;
        let tmp = mk_temp_dir("conflicts");
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();

        fs::write(src.join("a.txt"), "new-a").unwrap();
        fs::write(src.join("b.txt"), "new-b").unwrap();
        fs::write(src.join("c.txt"), "new-c").unwrap();
        fs::write(dst.join("a.txt"), "old-a").unwrap();
        fs::write(dst.join("b.txt"), "old-b").unwrap();
        fs::write(dst.join("c.txt"), "old-c").unwrap();

        let op = spawn_file_op_interactive(
            FileOpKind::Copy,
            vec![src.join("a.txt"), src.join("b.txt"), src.join("c.txt")],
            Some(dst.clone()),
            None,
            false,
            None,
        );

        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !op.done.load(AtomicOrdering::Acquire) && Instant::now() < deadline {
            if let Some((prompt, tx)) = op.take_pending_conflict() {
                let nm = prompt.dst.file_name().unwrap().to_string_lossy().into_owned();
                seen.push(nm.clone());
                let ans = match nm.as_str() {
                    "a.txt" => ConflictResolution::Skip,
                    "b.txt" => ConflictResolution::AutoRename,
                    _ => ConflictResolution::OverwriteAll,
                };
                let _ = tx.send(ans);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(op.done.load(AtomicOrdering::Acquire));
        assert_eq!(seen, vec!["a.txt", "b.txt", "c.txt"]);
        // a.txt skipped -> still old-a
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "old-a");
        // b.txt auto-renamed -> old-b untouched + b (2).txt has new-b
        assert_eq!(fs::read_to_string(dst.join("b.txt")).unwrap(), "old-b");
        assert_eq!(fs::read_to_string(dst.join("b (2).txt")).unwrap(), "new-b");
        // c.txt overwritten -> new-c
        assert_eq!(fs::read_to_string(dst.join("c.txt")).unwrap(), "new-c");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn unpack_asks_before_replacing_existing_files() {
        let tmp = mk_temp_dir("unpack_conflict");
        let src_dir = tmp.join("src");
        fs::create_dir_all(src_dir.join("arc")).unwrap();
        fs::write(src_dir.join("arc/one.txt"), "from-archive").unwrap();
        fs::write(src_dir.join(".hidden"), "h").unwrap();
        let zip_path = tmp.join("pack.zip");
        let st = Command::new("zip")
            .args(["-r", "-q"])
            .arg(&zip_path)
            .args(["arc", ".hidden"])
            .current_dir(&src_dir)
            .status()
            .unwrap();
        assert!(st.success());
        let dest = tmp.join("dest");
        fs::create_dir_all(dest.join("arc")).unwrap();
        fs::write(dest.join("arc/one.txt"), "MINE").unwrap();

        let mut cache = ArchiveCache::default();
        let mut top = super::archive_top_level(cache.load(&zip_path).unwrap());
        top.sort();
        assert_eq!(top, vec![".hidden".to_string(), "arc".to_string()]);
        let (tmp_root, staged) = stage_members_for_copy(&zip_path, &top, "", None).unwrap();
        let op = spawn_file_op_interactive(FileOpKind::Copy, staged, Some(dest.clone()), None, false, Some(tmp_root));
        let dl = Instant::now() + Duration::from_secs(5);
        let mut asked = None;
        while asked.is_none() && !op.done.load(AtomicOrdering::Acquire) && Instant::now() < dl {
            asked = op.take_pending_conflict();
            std::thread::sleep(Duration::from_millis(5));
        }
        let (_prompt, reply) = asked.expect("existing arc/one.txt must raise the File Exists prompt");
        reply.send(crate::fs_model::ConflictResolution::Skip).unwrap();
        while !op.done.load(AtomicOrdering::Acquire) && Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(fs::read_to_string(dest.join("arc/one.txt")).unwrap(), "MINE");
        assert_eq!(fs::read_to_string(dest.join(".hidden")).unwrap(), "h");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn panel_archive_vfs_navigation_header_and_exit() {
        let tmp = mk_temp_dir("panel_vfs");
        let src_dir = tmp.join("src");
        fs::create_dir_all(src_dir.join("sub")).unwrap();
        fs::write(src_dir.join("sub/doc.txt"), "hello").unwrap();
        let zip_path = tmp.join("pack.zip");
        let st = Command::new("zip")
            .args(["-r", "-q"])
            .arg(&zip_path)
            .arg("sub")
            .current_dir(&src_dir)
            .status()
            .unwrap();
        assert!(st.success());

        let mut cache = ArchiveCache::default();
        let idx = cache.load(&zip_path).unwrap();
        let mut p = PanelState::new(Side::Left, false, true, true);
        let root_vfs = ArchiveVfs::root(zip_path.clone());
        p.apply_archive_listing(root_vfs.clone(), idx.list_entries("", false), None, 20);
        assert!(p.in_archive());
        assert!(p.path_header_text().contains("pack.zip/*"));
        assert!(p.entries.iter().any(|e| e.up));
        assert!(p.entries.iter().any(|e| e.name == "sub" && e.is_dir));

        let sub_vfs = root_vfs.join_dir("sub");
        p.apply_archive_listing(sub_vfs.clone(), idx.list_entries("sub", false), None, 20);
        assert!(p.path_header_text().contains("pack.zip/sub/*"));
        assert!(p.entries.iter().any(|e| e.name == "doc.txt" && !e.is_dir));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn w2_idle_loop_sleeps_without_timeout_when_nothing_is_pending() {
        // Idle with inotify: no wakeups at all.
        assert_eq!(idle_timeout_ms(false, false, None), -1);
        // A buffered X event must be handled before sleeping.
        assert_eq!(idle_timeout_ms(true, false, None), 0);
        assert_eq!(idle_timeout_ms(true, true, Some(Duration::from_secs(1))), 0);
        // Background work (copy progress, slow folder load) ticks.
        assert_eq!(idle_timeout_ms(false, true, None), BUSY_POLL_MS);
        // No inotify: sleep only until the fallback re-read is due, never 0 / negative.
        assert_eq!(idle_timeout_ms(false, false, Some(Duration::from_millis(700))), 700);
        assert_eq!(idle_timeout_ms(false, false, Some(Duration::ZERO)), 1);
        let paths = look_watch_paths();
        assert!(paths.contains(&nfua_common_rs::theme::theme_file()));
        assert!(paths.contains(&nfua_common_rs::theme::fonts_file()));
        assert!(paths.contains(&nfua_common_rs::i18n::locale_file()));
        assert!(paths.contains(&RegionFormat::config_file()));
    }

    #[test]
    fn w2_worker_threads_wake_the_main_loop() {
        let rx = fs_model::init_main_loop_wake();
        assert!(rx >= 0);
        assert_eq!(fs_model::init_main_loop_wake(), rx, "one pipe per process");
        let readable = || {
            let mut p = [libc::pollfd { fd: rx, events: libc::POLLIN, revents: 0 }];
            // SAFETY: valid single pollfd, zero timeout.
            unsafe { libc::poll(p.as_mut_ptr(), 1, 0) > 0 }
        };
        fs_model::wake_main_loop();
        assert!(readable());
        fs_model::drain_main_loop_wake();
        // Another test may wake concurrently; draining twice must still leave it empty or
        // readable only because of a fresh wake, never block.
        fs_model::drain_main_loop_wake();
    }

    #[test]
    fn w2_tiny_window_scrollbar_thumb_stays_inside_track() {
        let Some(mut text) = CommanderFontEngine::new(None, None, TextMode::HardPixel) else {
            return;
        };
        let mut left = PanelState::new(Side::Left, false, true, true);
        let right = PanelState::new(Side::Right, false, true, true);
        left.all_entries = (0..500)
            .map(|i| {
                Entry::new(
                    format!("f{i:03}.txt"),
                    PathBuf::from(format!("/tmp/f{i:03}.txt")),
                    false, false, 1, 0, (false, false, false),
                )
            })
            .collect();
        left.rebuild();
        for (w, h, lpx) in [(200, 160, 12.0), (240, 170, 8.0), (200, 160, 8.0), (400, 220, 8.0)] {
            let lay = compute_layout(w, h, 2.0, lpx, true, 0.5, &left, &right, &mut text);
            let sb = lay.left.scrollbar;
            let th = lay.left.scrollbar_thumb;
            if sb.h > 0 {
                assert!(th.h <= sb.h, "{w}x{h}: thumb {} taller than track {}", th.h, sb.h);
                assert!(th.y >= sb.y && th.y + th.h <= sb.y + sb.h, "{w}x{h}: thumb outside track");
            }
        }
    }

    #[test]
    fn w2_settings_survive_one_mistyped_key() {
        // One wrong type no longer discards every other setting (the next save would overwrite them).
        let raw = r#"{"show_hidden": "yes", "font_family": "Liberation Mono", "theme_mode": "light",
                      "left_col_widths": [-50, 99999, 80], "split_ratio": 0.6}"#;
        let s = CommanderSettings::from_json_str(raw).expect("lenient parse");
        assert_eq!(s.font_family, "Liberation Mono");
        assert_eq!(s.theme_mode, "light");
        assert!((s.split_ratio - 0.6).abs() < 1e-6);
        assert!(!s.show_hidden, "mistyped key falls back to its default");
        assert_eq!(s.left_col_widths, Some([36, 400, 80]), "column widths clamped like a header drag");
        // Garbage documents are still errors (load() then uses the defaults).
        for bad in ["", "{", "[1,2]", "null", "42", "\"x\"", "{\"a\":"] {
            assert!(CommanderSettings::from_json_str(bad).is_err(), "{bad:?}");
        }
        // Unknown keys and an empty object are fine.
        assert!(CommanderSettings::from_json_str(r#"{"future_key": {"x": 1}}"#).is_ok());
        assert!(CommanderSettings::from_json_str("{}").is_ok());
        // Clean naming: no third-party product names in the default start menu.
        for line in settings::default_start_menu() {
            assert!(!line.to_ascii_lowercase().contains("notepad="), "{line}");
        }
    }

    #[test]
    fn w2_unpack_subfolder_name_strips_archive_extensions() {
        assert_eq!(unpack_subfolder_name("photos.tar.gz"), "photos");
        assert_eq!(unpack_subfolder_name("Документи.ZIP"), "Документи");
        assert_eq!(unpack_subfolder_name("backup.2026.7z"), "backup.2026");
        assert_eq!(unpack_subfolder_name("plain"), "plain");
        assert_eq!(unpack_subfolder_name(".zip"), "archive");
        assert_eq!(unpack_subfolder_name("...zip"), "archive");
        assert_eq!(unpack_subfolder_name(" .tar"), "archive");
    }

    fn test_locale_guard(lang: &str) -> std::sync::MutexGuard<'static, ()> {
        static LOCALE_MTX: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCALE_MTX.lock().unwrap_or_else(|e| e.into_inner());
        let _ = i18n::set_active_locale(lang);
        guard
    }

    #[test]
    fn test_i18n_uk_commander_labels() {
        let _lg = test_locale_guard("uk");
        assert_eq!(i18n::tr("Files"), "Файли");
        assert_eq!(i18n::tr("Mark"), "Позначити");
        assert_eq!(i18n::tr("Commands"), "Команди");
        assert_eq!(i18n::tr("F6 Move"), "F6 Перемістити");
        assert_eq!(i18n::tr("Alt+F4 Exit"), "Alt+F4 — вихід");
        assert_eq!(i18n::tr("Hide"), "Приховати");
        assert_eq!(i18n::tr("Overwrite all"), "Перезаписати всі");
        assert_eq!(i18n::tr("Auto-rename all"), "Автоматично перейменувати все");
        assert_eq!(i18n::tr("Reset to default"), "Скинути до типового");
        assert_eq!(i18n::tr("Batch Rename"), "Групове перейменування");

        // Verify F-key buttons and menubar fit cleanly with Ukrainian labels even at min width
        if let Some(mut text) = CommanderFontEngine::new(None, None, TextMode::HardPixel) {
            let left = PanelState::new(Side::Left, false, true, true);
            let right = PanelState::new(Side::Right, false, true, true);
            let lay = compute_layout(1360, 840, 2.0, 12.0, true, 0.5, &left, &right, &mut text);
            assert_eq!(lay.menubar_items.len(), 8);
            assert_eq!(lay.fkey_btns.len(), 7);
            for w in lay.menubar_items.windows(2) {
                assert!(w[0].x + w[0].w <= w[1].x, "menubar overlap: {:?} vs {:?}", w[0], w[1]);
            }
            for w in lay.fkey_btns.windows(2) {
                assert!(w[0].x + w[0].w <= w[1].x, "fkey overlap: {:?} vs {:?}", w[0], w[1]);
            }
        }
        let _ = i18n::set_active_locale("en");
    }

    #[test]
    fn test_clipboard_uri_percent_encoding_pack_flags_and_trust_guards() {
        let uris = format_clipboard_uri_list(&[
            PathBuf::from("/tmp/a\nb file.txt"),
            PathBuf::from("/tmp/c%20d.txt"),
        ]);
        assert_eq!(uris, "file:///tmp/a%0Ab%20file.txt\r\nfile:///tmp/c%2520d.txt");
        assert!(!uris.lines().any(|l| !l.starts_with("file://")));

        let (tar_cmd, _) = pack_command("out.tar.gz", vec!["a.txt".into()]);
        assert!(tar_cmd.iter().any(|a| a == "--force-local"));
        let (z7_cmd, _) = pack_command("out.7z", vec!["a.txt".into()]);
        assert!(z7_cmd.iter().any(|a| a == "-spd"));

        assert!(is_untrusted_desktop_file(Path::new("/tmp/Invoice.desktop")));
        assert!(is_untrusted_appimage(Path::new("/tmp/Tool.AppImage")));
        assert!(!is_untrusted_desktop_file(Path::new("/tmp/notes.txt")));
    }

    #[test]
    fn test_window_scale_change_preserves_panes_and_rebuilds_layout() {
        use nfua_common_rs::monitor_scale::WindowScaleValue;
        let Some(mut font) = CommanderFontEngine::new(None, None, TextMode::HardPixel) else {
            return;
        };
        let mut icons = CommanderIcons::new();
        let mut app = CommanderApp::new(CommanderSettings::default(), None, 2.0, 1500, 1000);
        app.left.path = PathBuf::from("/tmp");
        app.right.path = PathBuf::from("/etc");
        app.hover = HitTarget::Splitter;
        app.drag = DragMode::Splitter;

        let mut ws = WindowScale::detached(15, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws.apply(WindowScaleValue { pct, gen: 1, monitor: 1 }).expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            app.width = (1000.0 * ch.new).round() as i32;
            app.height = (680.0 * ch.new).round() as i32;
            app.apply_scale_change(ch.new, &mut font, &mut icons);
            assert!((app.scale - ch.new).abs() < 1e-4);
            assert_eq!(app.hover, HitTarget::None);
            assert_eq!(app.drag, DragMode::None);
            assert_eq!(app.left.path, PathBuf::from("/tmp"));
            assert_eq!(app.right.path, PathBuf::from("/etc"));
            assert!(app.layout.left.bounds.w > 0 && app.layout.right.bounds.w > 0);
        }
        let src = include_str!("lib.rs");
        let code = src.split("\n#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, root, win.window, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
    }

    #[test]
    fn w4_optical_baseline_centers_ink_box() {
        use nfua_common_rs::text::FontRole;
        let Some(mut font) = CommanderFontEngine::new(None, None, TextMode::HardPixel) else {
            return;
        };
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let box_top = 100;
            let box_h = (28.0 * scale).round() as i32;
            let by = font.optical_baseline_y(box_top, box_h, 11.5, scale, FontRole::UiRegular);
            assert!(by > box_top && by < box_top + box_h, "baseline {by} out of box at {scale}");
        }
    }

    #[test]
    fn w4_vscrollbar_thumb_drag_and_resize_grow_clamp() {
        let Some(mut font) = CommanderFontEngine::new(None, None, TextMode::HardPixel) else {
            return;
        };
        let mut app = CommanderApp::new(CommanderSettings::default(), None, 1.0, 900, 320);
        app.left.all_entries = (0..120)
            .map(|i| {
                Entry::new(
                    format!("item{i:03}.txt"),
                    PathBuf::from(format!("/tmp/item{i:03}.txt")),
                    false, false, 10, 0, (false, false, false),
                )
            })
            .collect();
        app.left.rebuild();
        app.relayout_and_clamp(&mut font);

        let sb = app.layout.left.vscroll.expect("scrollbar expected at 320px height");
        assert!(sb.hit_w >= 16, "hit width {} < 16", sb.hit_w);
        assert!(sb.thumb_h >= VScrollbar::min_thumb_px(sb.track_w, sb.track_h));

        let (grab, jumped) = sb.on_press(sb.hit_x + 1, sb.thumb_y + sb.thumb_h / 2).expect("thumb press");
        assert!(jumped.is_none());
        let s_end = sb.drag_scroll(sb.track_y + sb.track_h + 400, grab);
        assert_eq!(s_end, sb.max_scroll);

        app.left.scroll_row = sb.max_scroll as usize;
        app.height = 3200;
        app.relayout_and_clamp(&mut font);
        assert!(app.layout.left.vscroll.is_none());
        assert_eq!(app.left.scroll_row, 0);
    }

    #[test]
    fn w4_narrow_pane_columns_do_not_overflow_or_overlap() {
        let Some(mut font) = CommanderFontEngine::new(None, None, TextMode::HardPixel) else {
            return;
        };
        let left = PanelState::new(Side::Left, false, true, true);
        let right = PanelState::new(Side::Right, false, true, true);
        for w in [240, 360, 480] {
            let lay = compute_layout(w, 500, 1.0, 11.0, false, 0.5, &left, &right, &mut font);
            for pl in [&lay.left, &lay.right] {
                let vp_right = pl.list_viewport.x + pl.list_viewport.w;
                let mut prev_right = pl.list_viewport.x;
                for c in pl.col_rects {
                    assert!(c.x >= prev_right, "column overlap at width {w}: {:?}", pl.col_rects);
                    assert!(c.x + c.w <= vp_right, "column overflow at width {w}: {:?} > {vp_right}", c);
                    prev_right = c.x + c.w;
                }
            }
        }
    }
}
