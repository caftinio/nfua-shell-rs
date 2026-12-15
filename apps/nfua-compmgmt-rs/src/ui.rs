//! Modern NFUA System Management Hub native X11 UI on MIT-SHM (`ShmSurface`).
//!
//! 2-pane responsive hub (224 lpx left navigation rail + generous scrollable right content pane)
//! preserving 100% of CLI hooks, IPC commands, XEmbed snap-in hosting, and keyboard navigation.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{
    self, show_menubar_menu_with_expose, MenuItem, MenuMark, MenuOutcome,
};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::LineServer;
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::table_cols::{allocate_table_cols_into, col_visible};
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{ThemeCache, ThemeMode, ThemeTarget, UiStyle};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, KeyButMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::dialogs_local::{self, AccountSubject, CustomizeState};
use crate::draw_modern;
use crate::embed::{EmbedEvent, FocusManager, HostState, SnapinHost, HOST_KEYS};
use crate::icons::MmcIcons;
use crate::perf::{self, PerfSampler};
use crate::shares::{SharesSnapshot, SHARE_TYPE};
use crate::snapins::{self, NodeKind};
use crate::theme_mmc::{MmcPalette, Rgb};
use crate::users::UsersSnapshot;
use crate::wake;

const XK_F5: u32 = 0xffc2;
const XK_F10: u32 = 0xffc7;
const XK_KP_ENTER: u32 = 0xff8d;
const SKIP_FILE: &[&str] = &["exit", "close", "quit"];
const SIDEBAR_DEFAULT_W: i32 = 224;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone)]
pub struct AppSettings {
    pub theme: String, // "follow" | "dark" | "light"
    pub actions_pane: bool,
    pub console_tree: bool,
    pub toolbar: bool,
    pub statusbar: bool,
}

impl AppSettings {
    pub fn load(path: &Path) -> Self {
        let map = config::read(path);
        let theme = map
            .get("theme")
            .and_then(Value::as_str)
            .filter(|s| matches!(*s, "follow" | "dark" | "light"))
            .unwrap_or("follow")
            .to_string();
        Self {
            theme,
            actions_pane: map
                .get("actions_pane")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            console_tree: map
                .get("console_tree")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            toolbar: map.get("toolbar").and_then(Value::as_bool).unwrap_or(true),
            statusbar: map
                .get("statusbar")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        }
    }

    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("theme".into(), json!(self.theme));
        m.insert("actions_pane".into(), json!(self.actions_pane));
        m.insert("console_tree".into(), json!(self.console_tree));
        m.insert("toolbar".into(), json!(self.toolbar));
        m.insert("statusbar".into(), json!(self.statusbar));
        m
    }
}

#[derive(Debug, Clone)]
pub struct TreeRow {
    pub key: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct ListRow {
    pub key: String,
    pub cols: Vec<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct ListPageState {
    pub columns: Vec<String>,
    pub sortable: bool,
    pub sort_col: usize,
    pub sort_asc: bool,
    pub rows: Vec<ListRow>,
    pub selected: Option<String>,
    pub scroll_y: usize,
}

impl ListPageState {
    pub fn new(columns: &[&str], sortable: bool) -> Self {
        Self {
            columns: columns.iter().map(|s| (*s).to_string()).collect(),
            sortable,
            sort_col: 0,
            sort_asc: true,
            rows: Vec::new(),
            selected: None,
            scroll_y: 0,
        }
    }

    pub fn set_rows(&mut self, mut rows: Vec<ListRow>, keep_sel: bool) {
        let prev = if keep_sel {
            self.selected.clone()
        } else {
            None
        };
        if self.sortable && rows.len() > 1 && rows.iter().all(|r| r.enabled) {
            let col = self.sort_col;
            let asc = self.sort_asc;
            rows.sort_by(|a, b| {
                let sa = a.cols.get(col).map(String::as_str).unwrap_or("");
                let sb = b.cols.get(col).map(String::as_str).unwrap_or("");
                let ord = sa.to_ascii_lowercase().cmp(&sb.to_ascii_lowercase());
                if asc {
                    ord
                } else {
                    ord.reverse()
                }
            });
        }
        self.rows = rows;
        if let Some(p) = prev {
            if self.rows.iter().any(|r| r.key == p && r.enabled) {
                self.selected = Some(p);
            } else {
                self.selected = None;
            }
        } else {
            self.selected = None;
        }
        if self.scroll_y >= self.rows.len() {
            self.scroll_y = 0;
        }
    }

    pub fn toggle_sort(&mut self, col: usize) {
        if !self.sortable || col >= self.columns.len() {
            return;
        }
        if self.sort_col == col {
            self.sort_asc = !self.sort_asc;
        } else {
            self.sort_col = col;
            self.sort_asc = true;
        }
        let rows = std::mem::take(&mut self.rows);
        self.set_rows(rows, true);
    }

    pub fn keys(&self) -> Vec<String> {
        self.rows.iter().map(|r| r.key.clone()).collect()
    }
}

#[derive(Debug, Clone)]
pub struct NoticeState {
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusPane {
    Sidebar,
    Content,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HitAction {
    NavBack,
    NavForward,
    NavRefresh,
    MenuButton,
    ExpandSidebar,
    ThemeToggle,
    AboutButton,
    SidebarItem(String),
    SelectNode(String),
    OpenTool(String),
    RestartHost(String),
    HostAction(String, i64),
    OpenTaskMgr,
    ManageSharing,
    ManageAccounts,
    OpenProperties,
    TableHeader(usize),
    TableRow { snap: String, key: String },
    PerfRow(usize),
}

struct NavEntry {
    id: &'static str,
    label: &'static str,
    icon: &'static str,
    section: Option<&'static str>,
}

const NAV_ENTRIES: &[NavEntry] = &[
    NavEntry {
        id: "compmgmt",
        label: "Overview",
        icon: "computer",
        section: Some("OVERVIEW"),
    },
    NavEntry {
        id: "taskschd",
        label: "Task Scheduler",
        icon: "taskschd",
        section: Some("SYSTEM TOOLS"),
    },
    NavEntry {
        id: "eventvwr",
        label: "Event Viewer",
        icon: "eventvwr",
        section: None,
    },
    NavEntry {
        id: "fsmgmt",
        label: "Shared Folders",
        icon: "fsmgmt",
        section: None,
    },
    NavEntry {
        id: "lusrmgr",
        label: "Local Users & Groups",
        icon: "lusrmgr",
        section: None,
    },
    NavEntry {
        id: "perfmon",
        label: "Performance",
        icon: "perfmon",
        section: None,
    },
    NavEntry {
        id: "devmgmt",
        label: "Device Manager",
        icon: "devmgmt",
        section: None,
    },
    NavEntry {
        id: "msinfo",
        label: "System Information",
        icon: "msinfo",
        section: None,
    },
    NavEntry {
        id: "diskmgmt",
        label: "Disk Management",
        icon: "diskmgmt",
        section: Some("STORAGE"),
    },
    NavEntry {
        id: "services",
        label: "Services",
        icon: "services",
        section: Some("SERVICES"),
    },
];

struct ToolCardSpec {
    id: &'static str,
    category: &'static str, // "systemtools" | "storage" | "servicesapps"
    title: &'static str,
    short_desc: &'static str,
    icon: &'static str,
    external_open: bool,
}

const TOOL_CARDS: &[ToolCardSpec] = &[
    ToolCardSpec {
        id: "taskschd",
        category: "systemtools",
        title: "Task Scheduler",
        short_desc: "Schedule automated tasks, timers, and startup jobs",
        icon: "taskschd",
        external_open: true,
    },
    ToolCardSpec {
        id: "eventvwr",
        category: "systemtools",
        title: "Event Viewer",
        short_desc: "Inspect system journal logs, warnings, and crashes",
        icon: "eventvwr",
        external_open: true,
    },
    ToolCardSpec {
        id: "fsmgmt",
        category: "systemtools",
        title: "Shared Folders",
        short_desc: "Browse network shares, active sessions, and open files",
        icon: "fsmgmt",
        external_open: false,
    },
    ToolCardSpec {
        id: "lusrmgr",
        category: "systemtools",
        title: "Local Users & Groups",
        short_desc: "Inspect local user accounts, admin roles, and groups",
        icon: "lusrmgr",
        external_open: false,
    },
    ToolCardSpec {
        id: "perfmon",
        category: "systemtools",
        title: "Performance",
        short_desc: "Live CPU, memory, disk, and network telemetry",
        icon: "perfmon",
        external_open: false,
    },
    ToolCardSpec {
        id: "devmgmt",
        category: "systemtools",
        title: "Device Manager",
        short_desc: "Inspect hardware devices, buses, and kernel drivers",
        icon: "devmgmt",
        external_open: true,
    },
    ToolCardSpec {
        id: "msinfo",
        category: "systemtools",
        title: "System Information",
        short_desc: "Live hardware, firmware, kernel, and software summary",
        icon: "msinfo",
        external_open: true,
    },
    ToolCardSpec {
        id: "diskmgmt",
        category: "storage",
        title: "Disk Management",
        short_desc: "Manage disks, partitions, filesystems, and mounts",
        icon: "diskmgmt",
        external_open: true,
    },
    ToolCardSpec {
        id: "services",
        category: "servicesapps",
        title: "Services",
        short_desc: "Start, stop, and configure system and user services",
        icon: "services",
        external_open: true,
    },
];

enum BgResult {
    Shares {
        snap: String,
        seq: u64,
        result: SharesSnapshot,
    },
    SettingsPage(String),
    OverviewSummary {
        active_services: Option<usize>,
        users: UsersSnapshot,
        shares_count: Option<usize>,
    },
}

pub fn plain_mnemonic(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\t' {
            break;
        }
        if c == '&' {
            if chars.peek() == Some(&'&') {
                chars.next();
                out.push('&');
            }
            continue;
        }
        out.push(c);
    }
    out.trim().to_string()
}

fn read_hostname() -> String {
    if let Ok(text) = fs::read_to_string("/etc/hostname") {
        let s = text.trim();
        if !s.is_empty() {
            return s.to_string();
        }
    }
    "local".to_string()
}

fn count_active_services() -> Option<usize> {
    let out = Command::new("systemctl")
        .args([
            "list-units",
            "--type=service",
            "--state=running",
            "--no-legend",
            "--no-pager",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let n = text.lines().filter(|l| !l.trim().is_empty()).count();
    Some(n)
}

fn display_nav_section(raw: &str) -> String {
    match raw {
        "OVERVIEW" => i18n::tr("Overview").to_uppercase(),
        "SYSTEM TOOLS" => i18n::tr("SYSTEM TOOLS").to_owned(),
        "STORAGE" => i18n::t(MsgKey::Storage).to_uppercase(),
        "SERVICES" => i18n::tr("Services").to_uppercase(),
        other => i18n::tr_dyn(other).into_owned(),
    }
}

fn display_count_noun(n: usize, one: &'static str, many: &'static str) -> String {
    if i18n::current_locale() == "en" {
        count_label(n, one, many)
    } else if one == "Share" {
        format!("{n} {}", i18n::tr(many))
    } else if n == 1 {
        format!("1 {}", i18n::tr(one))
    } else {
        format!("{n} {}", i18n::tr(many))
    }
}

fn display_loading_text(title: &str) -> String {
    if i18n::current_locale() == "en" {
        format!("Loading {title}...")
    } else {
        format!("{} — {}", i18n::tr_dyn(title), i18n::tr("Loading..."))
    }
}

fn display_open_tool_text(title: &str) -> String {
    if i18n::current_locale() == "en" {
        format!("Open {title}")
    } else {
        format!("{} {}", i18n::t(MsgKey::Open), i18n::tr_dyn(title))
    }
}

fn display_props_title(name: &str) -> String {
    if i18n::current_locale() == "en" {
        format!("{name} Properties")
    } else {
        format!("{name} — {}", i18n::t(MsgKey::Properties))
    }
}

fn tool_highlights(snap: &str) -> (&'static str, &'static [&'static str]) {
    match snap {
        "taskschd" => (
            "Create, inspect, and trigger systemd timers, cron jobs, and session startup tasks.",
            &[
                "Manage user and system scheduled timers with next-run previews",
                "Run tasks on demand or disable schedules safely",
                "Keeps automation-session read-only safeguards intact",
            ],
        ),
        "eventvwr" => (
            "Browse and filter structured systemd journal logs, kernel messages, and crash reports.",
            &[
                "Filter by severity (Critical, Error, Warning, Information)",
                "Search across system, user session, and kernel log channels",
                "Inspect full event details and copy entries cleanly",
            ],
        ),
        "devmgmt" => (
            "Explore PCI, USB, audio, network, and storage hardware along with their active drivers.",
            &[
                "Inspect vendor/device IDs, driver bindings, and bus topology",
                "Enable or disable non-critical devices with safety confirmations",
                "Automatic protection against disabling display GPU or system disk",
            ],
        ),
        "diskmgmt" => (
            "Inspect physical drives, partition tables, mount points, and filesystem capacity.",
            &[
                "View NVMe, SATA, and removable storage layouts at a glance",
                "Mount, unmount, and manage data volumes via udisks",
                "Three-tier safeguards protect the active OS disk and ESP",
            ],
        ),
        "services" => (
            "Control system and user-session systemd units, startup policies, and recovery options.",
            &[
                "Start, stop, restart, enable, or disable systemd services",
                "Inspect unit status, PID, memory usage, and recent logs",
                "Protected session-critical services cannot accidentally break login",
            ],
        ),
        "msinfo" => (
            "A live, read-only summary of this computer: hardware, firmware, kernel, drivers, and software environment.",
            &[
                "CPU, memory, GPU, storage, and motherboard/firmware details at a glance",
                "Kernel, session, and loaded-module overview for troubleshooting",
                "Secret-looking environment values are masked before they are shown",
            ],
        ),
        _ => (
            "Launch this native NFUA administration tool in its dedicated window.",
            &["Runs in its own isolated process with full native styling"],
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollKind {
    Sidebar,
    Content,
    Table,
}

pub struct CompMgmtApp {
    pub settings: AppSettings,
    pub settings_path: PathBuf,
    pub keys: KeyTable,
    pub scale: f32,
    pub theme_cache: ThemeCache,
    pub pal: MmcPalette,
    pub hostname: String,

    pub current_key: String,
    pub expanded: HashSet<String>,
    pub history: Vec<String>,
    pub hpos: usize,
    navigating: bool,
    syncing: bool,

    pub sidebar_w_logical: i32,
    pub sidebar_scroll: i32,
    pub sidebar_max_scroll: i32,
    pub content_scroll: i32,
    pub content_max_scroll: i32,
    focus_pane: FocusPane,

    pub list_pages: HashMap<String, ListPageState>,
    pub users_snap: Option<UsersSnapshot>,
    pub shares_snap: Option<SharesSnapshot>,
    pub shares_count_cached: Option<usize>,
    pub active_services_count: Option<usize>,
    pub share_seq: u64,
    pub share_want: HashMap<String, u64>,
    pub share_applied: u64,
    pub perf: PerfSampler,
    pub perf_selected: Option<usize>,
    pub last_perf_tick: Instant,

    pub hosts: HashMap<String, SnapinHost>,
    pub host_notices: HashMap<String, NoticeState>,
    pub embed_tx: Sender<EmbedEvent>,
    pub embed_rx: Receiver<EmbedEvent>,

    bg_tx: Sender<BgResult>,
    bg_rx: Receiver<BgResult>,
    pub bg_running: usize,
    pub settings_page: Option<String>,

    pub status_text: String,

    // Layout & hit regions (rebuilt every render)
    sidebar_rect: Rect,
    content_rect: Rect,
    embed_rect: Rect,
    table_body_rect: Rect,
    table_row_h: i32,
    table_snap_shown: Option<String>,
    menu_anchor_rect: Rect,
    hit_targets: Vec<(HitAction, Rect)>,

    sidebar_vscroll: Option<VScrollbar>,
    content_vscroll: Option<VScrollbar>,
    table_vscroll: Option<VScrollbar>,
    hover_scroll: Option<ScrollKind>,
    drag_scroll: Option<(ScrollKind, i32)>,

    hover_hit: Option<HitAction>,
    last_click_time: Instant,
    last_click_tag: String,
    active_dialog: Option<String>,
    isolated_mode: bool,
    pub quit_requested: bool,
}

impl CompMgmtApp {
    fn should_isolate_probes() -> bool {
        cfg!(test)
            || nfua_common_rs::paths::in_test()
            || std::env::var_os("NFUA_COMPMGMT_ISOLATED").is_some()
            || std::env::var_os("NFUA_COMPMGMT_BIN").is_some()
            || std::env::var_os("NFUA_COMPMGMT_USERS_FIXTURE").is_some()
    }

    pub fn new(
        settings_path: PathBuf,
        keys: KeyTable,
        scale: f32,
    ) -> Self {
        Self::init_internal(settings_path, keys, scale, Self::should_isolate_probes())
    }

    pub fn new_isolated(
        settings_path: PathBuf,
        keys: KeyTable,
        scale: f32,
    ) -> Self {
        Self::init_internal(settings_path, keys, scale, true)
    }

    fn init_internal(
        settings_path: PathBuf,
        keys: KeyTable,
        scale: f32,
        isolated_mode: bool,
    ) -> Self {
        let settings = AppSettings::load(&settings_path);
        let theme_cache = ThemeCache::new();
        let mode = effective_mode(
            &settings.theme,
            theme_cache.snapshot().mode(ThemeTarget::Apps),
        );
        let pal = MmcPalette::for_mode(mode, &theme_cache.snapshot().accent);

        let mut expanded = HashSet::new();
        expanded.insert("compmgmt".to_string());

        let (embed_tx, embed_rx) = mpsc::channel();
        let (bg_tx, bg_rx) = mpsc::channel();

        let mut perf = PerfSampler::default();
        perf.sample();

        let mut app = Self {
            settings,
            settings_path,
            keys,
            scale,
            theme_cache,
            pal,
            hostname: read_hostname(),
            current_key: "compmgmt".to_string(),
            expanded,
            history: vec!["compmgmt".to_string()],
            hpos: 0,
            navigating: false,
            syncing: false,
            sidebar_w_logical: SIDEBAR_DEFAULT_W,
            sidebar_scroll: 0,
            sidebar_max_scroll: 0,
            content_scroll: 0,
            content_max_scroll: 0,
            focus_pane: FocusPane::Sidebar,
            list_pages: HashMap::new(),
            users_snap: None,
            shares_snap: None,
            shares_count_cached: None,
            active_services_count: None,
            share_seq: 0,
            share_want: HashMap::new(),
            share_applied: 0,
            perf,
            perf_selected: None,
            last_perf_tick: Instant::now(),
            hosts: HashMap::new(),
            host_notices: HashMap::new(),
            embed_tx,
            embed_rx,
            bg_tx,
            bg_rx,
            bg_running: 0,
            settings_page: None,
            status_text: String::new(),
            sidebar_rect: Rect::default(),
            content_rect: Rect::default(),
            embed_rect: Rect::default(),
            table_body_rect: Rect::default(),
            table_row_h: 34,
            table_snap_shown: None,
            menu_anchor_rect: Rect::default(),
            hit_targets: Vec::new(),
            sidebar_vscroll: None,
            content_vscroll: None,
            table_vscroll: None,
            hover_scroll: None,
            drag_scroll: None,
            hover_hit: None,
            last_click_time: Instant::now() - Duration::from_secs(5),
            last_click_tag: String::new(),
            active_dialog: None,
            isolated_mode,
            quit_requested: false,
        };
        if !isolated_mode {
            app.kick_overview_summary();
        }
        app
    }

    pub fn px(&self, v: i32) -> i32 {
        ((v as f32) * self.scale).round() as i32
    }

    pub fn effective_theme_mode(&self) -> ThemeMode {
        effective_mode(
            &self.settings.theme,
            self.theme_cache.snapshot().mode(ThemeTarget::Apps),
        )
    }

    pub fn refresh_theme(&mut self, icons: &mut MmcIcons) -> bool {
        let changed = self.theme_cache.refresh();
        let mode = self.effective_theme_mode();
        let accent = self.theme_cache.snapshot().accent.clone();
        let new_pal = MmcPalette::for_mode(mode, &accent);
        if changed || new_pal != self.pal {
            self.pal = new_pal;
            icons.clear();
            return true;
        }
        false
    }

    pub fn split_key(key: &str) -> (&str, Option<&str>) {
        match key.split_once(':') {
            Some((s, p)) => (s, Some(p)),
            None => (key, None),
        }
    }

    pub fn current_host(&self) -> Option<&SnapinHost> {
        let (snap, _) = Self::split_key(&self.current_key);
        self.hosts
            .get(snap)
            .filter(|h| h.state == HostState::Ready)
    }

    pub fn actions_pane_visible(&self) -> bool {
        let own_pane = self
            .current_host()
            .map(|h| h.has_own_pane())
            .unwrap_or(false);
        self.settings.actions_pane && !own_pane
    }

    pub fn set_option(
        &mut self,
        key: &str,
        val: Value,
        save: bool,
        icons: &mut MmcIcons,
    ) -> Result<(), String> {
        match key {
            "theme" => {
                let s = val.as_str().unwrap_or("follow");
                let norm = if matches!(s, "follow" | "dark" | "light") {
                    s
                } else {
                    "follow"
                };
                self.settings.theme = norm.to_string();
                let mode = self.effective_theme_mode();
                self.pal = MmcPalette::for_mode(mode, &self.theme_cache.snapshot().accent);
                icons.clear();
            }
            "actions_pane" => {
                let b = val.as_bool().unwrap_or(true);
                self.settings.actions_pane = b;
                for h in self.hosts.values_mut() {
                    if h.state == HostState::Ready && h.has_own_pane() {
                        h.send(&format!("@PANE {}", if b { 1 } else { 0 }));
                    }
                }
            }
            "console_tree" => self.settings.console_tree = val.as_bool().unwrap_or(true),
            "toolbar" => self.settings.toolbar = val.as_bool().unwrap_or(true),
            "statusbar" => self.settings.statusbar = val.as_bool().unwrap_or(true),
            other => return Err(format!("unknown key {other:?}")),
        }
        if save {
            let mut patch = Map::new();
            patch.insert(
                key.to_string(),
                self.settings.to_map().remove(key).unwrap_or(val),
            );
            let _ = config::merge_write(&self.settings_path, &patch, &[], true);
        }
        Ok(())
    }

    fn visible_tree_rows(&self) -> Vec<TreeRow> {
        let mut out = Vec::new();
        let hosted_acc = snapins::accounts_hosted();
        self.push_tree_node("compmgmt", hosted_acc, &mut out);
        out
    }

    fn push_tree_node(&self, id: &str, hosted_acc: bool, out: &mut Vec<TreeRow>) {
        let Some(node) = snapins::node_by_id(id) else {
            return;
        };
        if hosted_acc && node.parent == Some("lusrmgr") {
            return;
        }
        out.push(TreeRow {
            key: id.to_string(),
            text: i18n::tr_dyn(node.name).into_owned(),
        });
        if self.expanded.contains(id) {
            for c in snapins::children_of(id) {
                if !(hosted_acc && c.parent == Some("lusrmgr")) {
                    self.push_tree_node(c.id, hosted_acc, out);
                }
            }
            if let Some(h) = self
                .hosts
                .get(id)
                .filter(|h| h.state == HostState::Ready && !h.tree.is_empty())
            {
                let hkids = if h.tree.len() == 1 {
                    h.tree[0]
                        .get("k")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    h.tree.clone()
                };
                for hk in &hkids {
                    self.push_hosted_tree_node(id, hk, out);
                }
            }
        }
    }

    fn push_hosted_tree_node(&self, snap: &str, node: &Value, out: &mut Vec<TreeRow>) {
        let path = node.get("p").and_then(Value::as_str).unwrap_or("0");
        let key = format!("{snap}:{path}");
        let text = node
            .get("t")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        out.push(TreeRow {
            key: key.clone(),
            text,
        });
        if self.expanded.contains(&key) {
            if let Some(kids) = node.get("k").and_then(Value::as_array) {
                for c in kids {
                    self.push_hosted_tree_node(snap, c, out);
                }
            }
        }
    }

    /// Select a node by key (`devmgmt`, `lusrmgr/users`, `taskschd:0/1`), preserving full IPC/history contract.
    pub fn select(
        &mut self,
        key: &str,
        conn: Option<&RustConnection>,
        screen_num: usize,
        top_win: Window,
    ) -> bool {
        let (snap, sub_path) = Self::split_key(key);
        let Some(node) = snapins::node_by_id(snap) else {
            return false;
        };
        if snapins::accounts_hosted() && node.parent == Some("lusrmgr") {
            return false;
        }
        let mut p = node.parent;
        while let Some(pid) = p {
            self.expanded.insert(pid.to_string());
            p = snapins::node_by_id(pid).and_then(|n| n.parent);
        }
        if sub_path.is_some() {
            self.expanded.insert(snap.to_string());
        }

        let key_str = key.to_string();
        if self.current_key != key_str {
            self.content_scroll = 0;
        }
        self.current_key = key_str.clone();
        if !self.navigating {
            if self.hpos + 1 < self.history.len() {
                self.history.truncate(self.hpos + 1);
            }
            if self.history.last().map(String::as_str) != Some(key_str.as_str()) {
                self.history.push(key_str);
            }
            self.hpos = self.history.len().saturating_sub(1);
        }

        self.ensure_page_ready(snap, conn, screen_num, top_win);

        if snapins::effective_kind(snap) == Some(NodeKind::Hosted) && !self.syncing {
            if let Some(host) = self.hosts.get_mut(snap) {
                if host.state == HostState::Ready {
                    if let Some(sp) = sub_path {
                        host.send(&format!("@TREESEL {sp}"));
                    } else if host.has_own_tree() && !host.tree.is_empty() {
                        host.send("@TREESEL 0");
                    }
                }
            }
        }

        self.update_status_text();
        if let Some(c) = conn {
            self.sync_host_slots(c);
        }
        true
    }

    fn ensure_page_ready(
        &mut self,
        snap: &str,
        conn: Option<&RustConnection>,
        screen_num: usize,
        top_win: Window,
    ) {
        let Some(kind) = snapins::effective_kind(snap) else {
            return;
        };
        match kind {
            NodeKind::Folder => {
                if !self.list_pages.contains_key(snap) {
                    let c_name = i18n::tr("Name");
                    let c_desc = i18n::tr("Description");
                    let mut lp = ListPageState::new(&[c_name, c_desc], false);
                    let hosted_acc = snapins::accounts_hosted();
                    let rows = snapins::children_of(snap)
                        .into_iter()
                        .filter(|c| !(hosted_acc && c.parent == Some("lusrmgr")))
                        .map(|c| ListRow {
                            key: c.id.to_string(),
                            cols: vec![
                                i18n::tr_dyn(c.name).into_owned(),
                                i18n::tr_dyn(c.desc).into_owned(),
                            ],
                            enabled: true,
                        })
                        .collect();
                    lp.set_rows(rows, false);
                    self.list_pages.insert(snap.to_string(), lp);
                }
            }
            NodeKind::Users => {
                self.kick_settings_probe();
                if !self.list_pages.contains_key("lusrmgr") {
                    let c_name = i18n::tr("Name");
                    let c_desc = i18n::tr("Description");
                    let mut lp = ListPageState::new(&[c_name, c_desc], false);
                    let rows = snapins::children_of("lusrmgr")
                        .into_iter()
                        .map(|c| ListRow {
                            key: c.id.to_string(),
                            cols: vec![
                                i18n::tr_dyn(c.name).into_owned(),
                                i18n::tr_dyn(c.desc).into_owned(),
                            ],
                            enabled: true,
                        })
                        .collect();
                    lp.set_rows(rows, false);
                    self.list_pages.insert("lusrmgr".to_string(), lp);
                }
                let target_tab = if snap == "lusrmgr/groups" {
                    "lusrmgr/groups"
                } else {
                    "lusrmgr/users"
                };
                if !self.list_pages.contains_key(target_tab) {
                    let lp = if target_tab == "lusrmgr/users" {
                        let c0 = i18n::tr("Account");
                        let c1 = i18n::tr("Full Name");
                        let c2 = i18n::tr("Role");
                        ListPageState::new(&[c0, c1, c2, "UID", "Shell"], true)
                    } else {
                        let c0 = i18n::tr("Group");
                        let c2 = i18n::tr("Members");
                        let c3 = i18n::tr("Description");
                        ListPageState::new(&[c0, "GID", c2, c3], true)
                    };
                    self.list_pages.insert(target_tab.to_string(), lp);
                    self.reload_users(target_tab);
                }
            }
            NodeKind::Shares => {
                if !snapins::sharing_installed() {
                    return;
                }
                if !self.list_pages.contains_key("fsmgmt") {
                    let c_name = i18n::tr("Name");
                    let c_desc = i18n::tr("Description");
                    let mut lp = ListPageState::new(&[c_name, c_desc], false);
                    let rows = snapins::children_of("fsmgmt")
                        .into_iter()
                        .map(|c| ListRow {
                            key: c.id.to_string(),
                            cols: vec![
                                i18n::tr_dyn(c.name).into_owned(),
                                i18n::tr_dyn(c.desc).into_owned(),
                            ],
                            enabled: true,
                        })
                        .collect();
                    lp.set_rows(rows, false);
                    self.list_pages.insert("fsmgmt".to_string(), lp);
                }
                let target_tab = match snap {
                    "fsmgmt/sessions" => "fsmgmt/sessions",
                    "fsmgmt/openfiles" => "fsmgmt/openfiles",
                    _ => "fsmgmt/shares",
                };
                if !self.list_pages.contains_key(target_tab) {
                    let lp = match target_tab {
                        "fsmgmt/shares" => {
                            let c0 = i18n::tr("Share Name");
                            let c1 = i18n::tr("Folder Path");
                            let c2 = i18n::tr("Type");
                            let c3 = i18n::tr("Clients");
                            let c4 = i18n::tr("Description");
                            ListPageState::new(&[c0, c1, c2, c3, c4], true)
                        }
                        "fsmgmt/sessions" => {
                            let c0 = i18n::tr("User");
                            let c1 = i18n::tr("Computer");
                            let c2 = i18n::tr("Protocol");
                            let c3 = i18n::tr("Open Files");
                            let c4 = i18n::tr("Guest");
                            ListPageState::new(&[c0, c1, c2, c3, c4], true)
                        }
                        _ => {
                            let c0 = i18n::tr("Open File");
                            let c1 = i18n::tr("Accessed By");
                            let c2 = i18n::tr("Mode");
                            let c3 = i18n::tr("Locks");
                            ListPageState::new(&[c0, c1, c2, c3], true)
                        }
                    };
                    self.list_pages.insert(target_tab.to_string(), lp);
                    self.kick_shares_reload(target_tab);
                }
            }
            NodeKind::Perf => {
                self.perf.sample();
                self.last_perf_tick = Instant::now();
            }
            NodeKind::Hosted => {
                let Some(info) = snapins::app_info(snap) else {
                    return;
                };
                if info.state == "embed" && !self.hosts.contains_key(snap) {
                    if let Some(c) = conn {
                        if let Ok(mut host) = SnapinHost::new(
                            c,
                            screen_num,
                            top_win,
                            snap,
                            info.title,
                            info.command.clone(),
                        ) {
                            let er = self.expected_embed_rect();
                            host.set_geometry(c, er.x, er.y, er.w as u32, er.h as u32, false);
                            let log_dir = paths::cache_dir(snapins::FILES_APP).ok();
                            host.start(top_win, log_dir.as_ref(), self.embed_tx.clone());
                            self.hosts.insert(snap.to_string(), host);
                            self.host_notices.insert(
                                snap.to_string(),
                                NoticeState {
                                    text: display_loading_text(info.title),
                                },
                            );
                        }
                    }
                }
            }
        }
    }

    fn kick_overview_summary(&mut self) {
        if self.isolated_mode || cfg!(test) || nfua_common_rs::paths::in_test() {
            return;
        }
        let tx = self.bg_tx.clone();
        let has_sharing = snapins::sharing_installed();
        thread::spawn(move || {
            let active_services = count_active_services();
            let users = UsersSnapshot::load();
            let shares_count = if has_sharing {
                Some(SharesSnapshot::load().shares.len())
            } else {
                None
            };
            let _ = tx.send(BgResult::OverviewSummary {
                active_services,
                users,
                shares_count,
            });
            crate::wake::notify();
        });
    }

    fn reload_users(&mut self, snap: &str) {
        let s = UsersSnapshot::load();
        self.populate_user_rows(&s, snap);
        self.users_snap = Some(s);
    }

    fn populate_user_rows(&mut self, s: &UsersSnapshot, snap: &str) {
        let rows = if snap == "lusrmgr/users" {
            s.accounts
                .iter()
                .map(|a| ListRow {
                    key: a.name.clone(),
                    cols: vec![
                        a.name.clone(),
                        a.full.clone(),
                        a.display_description(),
                        a.uid.to_string(),
                        a.shell.clone(),
                    ],
                    enabled: true,
                })
                .collect()
        } else {
            s.groups
                .iter()
                .map(|g| {
                    let count = g.all_members().len();
                    let members_lbl = if count == 0 {
                        i18n::tr("0 members").to_owned()
                    } else if count == 1 {
                        i18n::tr("1 member").to_owned()
                    } else if i18n::current_locale() == "en" {
                        format!("{count} members")
                    } else {
                        format!("{count} — {}", i18n::tr("Members"))
                    };
                    ListRow {
                        key: g.name.clone(),
                        cols: vec![
                            g.name.clone(),
                            g.gid.to_string(),
                            members_lbl,
                            g.display_description(),
                        ],
                        enabled: true,
                    }
                })
                .collect()
        };
        if let Some(lp) = self.list_pages.get_mut(snap) {
            lp.set_rows(rows, true);
        }
    }

    fn kick_settings_probe(&mut self) {
        if self.settings_page.is_some() {
            return;
        }
        self.settings_page = Some(String::new());
        self.bg_running += 1;
        let tx = self.bg_tx.clone();
        thread::spawn(move || {
            let page = snapins::probe_settings_accounts_page();
            let _ = tx.send(BgResult::SettingsPage(page));
            crate::wake::notify();
        });
    }

    fn kick_shares_reload(&mut self, snap: &str) {
        self.share_seq += 1;
        let seq = self.share_seq;
        self.share_want.insert(snap.to_string(), seq);
        if let Some(lp) = self.list_pages.get_mut(snap) {
            let empty_or_note =
                lp.rows.is_empty() || (lp.rows.len() == 1 && lp.rows[0].key.is_empty());
            if empty_or_note {
                lp.set_rows(
                    vec![ListRow {
                        key: String::new(),
                        cols: vec![i18n::tr("Reading shared folders...").to_owned()],
                        enabled: false,
                    }],
                    false,
                );
            }
        }
        self.bg_running += 1;
        let tx = self.bg_tx.clone();
        let snap_owned = snap.to_string();
        thread::spawn(move || {
            let result = SharesSnapshot::load();
            let _ = tx.send(BgResult::Shares {
                snap: snap_owned,
                seq,
                result,
            });
            crate::wake::notify();
        });
    }

    fn apply_shares_snapshot(&mut self, snap: &str, sh: &SharesSnapshot) {
        let mut rows: Vec<ListRow> = Vec::new();
        let note: String = match snap {
            "fsmgmt/shares" => {
                for x in &sh.shares {
                    rows.push(ListRow {
                        key: x.name.clone(),
                        cols: vec![
                            x.name.clone(),
                            x.path.clone(),
                            if x.is_printer {
                                i18n::tr("Printer").to_owned()
                            } else if x.user_share {
                                i18n::tr("User SMB").to_owned()
                            } else {
                                SHARE_TYPE.to_string()
                            },
                            x.connections
                                .map(|n| n.to_string())
                                .unwrap_or_else(|| "—".to_string()),
                            x.comment.clone(),
                        ],
                        enabled: true,
                    });
                }
                if sh.shares.is_empty() {
                    if !sh.usershares_note.is_empty() {
                        i18n::tr_dyn(&sh.usershares_note).into_owned()
                    } else if !sh.why.is_empty() {
                        i18n::tr_dyn(&sh.why).into_owned()
                    } else {
                        i18n::tr("No shared folders are configured.").to_owned()
                    }
                } else {
                    String::new()
                }
            }
            "fsmgmt/sessions" => {
                for s in &sh.sessions {
                    rows.push(ListRow {
                        key: if !s.id.is_empty() {
                            s.id.clone()
                        } else {
                            s.user.clone()
                        },
                        cols: vec![
                            s.user.clone(),
                            s.computer.clone(),
                            if s.connected.is_empty() {
                                s.kind.clone()
                            } else {
                                s.connected.clone()
                            },
                            s.open_files.to_string(),
                            i18n::tr_dyn(&s.guest).into_owned(),
                        ],
                        enabled: true,
                    });
                }
                if sh.sessions.is_empty() {
                    if !sh.why.is_empty() {
                        i18n::tr_dyn(&sh.why).into_owned()
                    } else {
                        i18n::tr("No active network sessions.").to_owned()
                    }
                } else {
                    String::new()
                }
            }
            _ => {
                for f in &sh.open_files {
                    rows.push(ListRow {
                        key: f.path.clone(),
                        cols: vec![
                            f.path.clone(),
                            f.by.clone(),
                            i18n::tr_dyn(&f.mode).into_owned(),
                            f.locks.to_string(),
                        ],
                        enabled: true,
                    });
                }
                if sh.open_files.is_empty() {
                    if !sh.why.is_empty() {
                        i18n::tr_dyn(&sh.why).into_owned()
                    } else {
                        i18n::tr("No files are currently opened over the network.").to_owned()
                    }
                } else {
                    String::new()
                }
            }
        };
        if rows.is_empty() && !note.is_empty() {
            rows.push(ListRow {
                key: String::new(),
                cols: vec![note],
                enabled: false,
            });
        }
        if let Some(lp) = self.list_pages.get_mut(snap) {
            lp.set_rows(rows, true);
        }
    }

    pub fn poll_background(&mut self) -> bool {
        let mut dirty = false;
        while let Ok(res) = self.bg_rx.try_recv() {
            match res {
                BgResult::Shares { snap, seq, result } => {
                    self.bg_running = self.bg_running.saturating_sub(1);
                    if self.share_want.get(&snap).copied() != Some(seq) {
                        continue;
                    }
                    if seq > self.share_applied {
                        self.share_applied = seq;
                        self.shares_snap = Some(result.clone());
                    }
                    self.apply_shares_snapshot(&snap, &result);
                    let cur_snap = Self::split_key(&self.current_key).0;
                    if cur_snap == snap || (cur_snap == "fsmgmt" && snap == "fsmgmt/shares") {
                        self.update_status_text();
                        dirty = true;
                    }
                }
                BgResult::SettingsPage(page) => {
                    self.bg_running = self.bg_running.saturating_sub(1);
                    self.settings_page = Some(page);
                }
                BgResult::OverviewSummary {
                    active_services,
                    users,
                    shares_count,
                } => {
                    self.active_services_count = active_services;
                    if self.users_snap.is_none() {
                        self.users_snap = Some(users);
                    }
                    self.shares_count_cached = shares_count;
                    dirty = true;
                }
            }
        }
        dirty
    }

    pub fn poll_embed_events(
        &mut self,
        conn: &RustConnection,
        focus_mgr: &mut FocusManager,
    ) -> (bool, Option<String>) {
        let mut dirty = false;
        let mut forwarded_key: Option<String> = None;

        while let Ok(ev) = self.embed_rx.try_recv() {
            match ev {
                EmbedEvent::Embed { snap, info } => {
                    let pane_val = self.settings.actions_pane;
                    if let Some(host) = self.hosts.get_mut(&snap) {
                        host.child_wid = info
                            .get("wid")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as Window;
                        host.info = info;
                        host.state = HostState::Ready;
                        host.ready_after = host.started_at.map(|s| s.elapsed().as_secs_f64());
                        host.fit_child(conn);
                        host.send(&format!("@KEYS {}", HOST_KEYS.join(" ")));
                        host.send("@MENUS 32");
                        if host
                            .info
                            .get("toolbar")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            host.send("@TOOLBAR 32");
                        }
                        if host
                            .info
                            .get("tree")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            host.send("@TREE 32");
                        }
                        if host.has_own_pane() && !pane_val {
                            host.send("@PANE 0");
                        }
                    }
                    self.sync_host_slots(conn);
                    self.update_status_text();
                    dirty = true;
                }
                EmbedEvent::Reply { snap, text } => {
                    if let Some(host) = self.hosts.get_mut(&snap) {
                        host.push_reply(text);
                    }
                }
                EmbedEvent::Menus { snap, menus } => {
                    if let Some(host) = self.hosts.get_mut(&snap) {
                        host.menus = menus;
                    }
                    dirty = true;
                }
                EmbedEvent::Toolbar { snap, toolbar } => {
                    if let Some(host) = self.hosts.get_mut(&snap) {
                        host.toolbar = toolbar;
                    }
                    dirty = true;
                }
                EmbedEvent::Tree { snap, tree } => {
                    let mut send_root = false;
                    if let Some(host) = self.hosts.get_mut(&snap) {
                        host.tree = tree;
                        if !host.tree_seen {
                            host.tree_seen = true;
                            if self.current_key == snap {
                                send_root = true;
                            }
                        }
                        if send_root {
                            host.send("@TREESEL 0");
                        }
                    }
                    dirty = true;
                }
                EmbedEvent::TreeSel { snap, path } => {
                    let key = if let Some(host) = self.hosts.get(&snap) {
                        if host.tree.len() == 1 && path == "0" {
                            snap.clone()
                        } else {
                            format!("{snap}:{path}")
                        }
                    } else {
                        format!("{snap}:{path}")
                    };
                    if self.current_key != key {
                        self.syncing = true;
                        self.current_key = key;
                        self.expanded.insert(snap);
                        self.syncing = false;
                        self.update_status_text();
                        dirty = true;
                    }
                }
                EmbedEvent::Key { key } => {
                    forwarded_key = Some(key);
                }
                EmbedEvent::Eof { snap, gen } => {
                    let reason = self.hosts.get_mut(&snap).and_then(|h| h.handle_eof(gen));
                    if let Some(r) = reason {
                        self.on_host_exited(&snap, &r, conn, focus_mgr);
                        dirty = true;
                    }
                }
            }
        }

        let snap_ids: Vec<String> = self.hosts.keys().cloned().collect();
        for snap in snap_ids {
            let reason = self
                .hosts
                .get_mut(&snap)
                .and_then(|h| h.check_timeout_and_exit());
            if let Some(r) = reason {
                self.on_host_exited(&snap, &r, conn, focus_mgr);
                dirty = true;
            }
        }

        (dirty, forwarded_key)
    }

    fn on_host_exited(
        &mut self,
        snap: &str,
        reason: &str,
        conn: &RustConnection,
        focus_mgr: &mut FocusManager,
    ) {
        if focus_mgr.owner.as_deref() == Some(snap) {
            focus_mgr.give_to_us(conn);
        }
        let text = if i18n::current_locale() == "en" {
            format!("{reason} Start it again, or open it in its own window.")
        } else {
            format!(
                "{} — {}",
                i18n::tr_dyn(reason),
                i18n::tr("Restart Embedded")
            )
        };
        self.host_notices.insert(
            snap.to_string(),
            NoticeState { text },
        );
        self.sync_host_slots(conn);
        self.update_status_text();
    }

    pub fn restart_host(&mut self, snap: &str, conn: &RustConnection, top_win: Window) {
        if let Some(host) = self.hosts.get_mut(snap) {
            let title = host.title.clone();
            let log_dir = paths::cache_dir(snapins::FILES_APP).ok();
            host.start(top_win, log_dir.as_ref(), self.embed_tx.clone());
            self.host_notices.insert(
                snap.to_string(),
                NoticeState {
                    text: display_loading_text(&title),
                },
            );
            self.sync_host_slots(conn);
        }
    }

    /// A window appeared in some host's slot: adopt it (plain XEmbed snap-ins), show it.
    pub fn adopt_plain_child(&mut self, conn: &RustConnection, parent: Window, wid: Window) -> bool {
        let Some(snap) = self
            .hosts
            .iter()
            .find(|(_, h)| h.slot_wid == parent)
            .map(|(k, _)| k.clone())
        else {
            return false;
        };
        let adopted = self
            .hosts
            .get_mut(&snap)
            .map(|h| h.adopt_plain_child(conn, parent, wid))
            .unwrap_or(false);
        if adopted {
            self.host_notices.remove(&snap);
            self.sync_host_slots(conn);
            self.update_status_text();
        }
        adopted
    }

    /// Where an embedded snap-in will be drawn: the content pane minus the snap-in header.
    /// Used to size the slot *before* the snap-in starts, so it never lays out at 100x100.
    pub fn expected_embed_rect(&self) -> Rect {
        expected_embed_rect(self.content_rect, self.px(46), self.px(900), self.px(640))
    }

    pub fn sync_host_slots(&mut self, conn: &RustConnection) {
        let (active_snap, _) = Self::split_key(&self.current_key);
        let active_snap = active_snap.to_string();
        let er = slot_rect_for_sync(self.embed_rect, self.expected_embed_rect());
        for (id, host) in &mut self.hosts {
            let show = *id == active_snap && host.state == HostState::Ready;
            host.set_geometry(
                conn,
                er.x,
                er.y,
                er.w.max(1) as u32,
                er.h.max(1) as u32,
                show,
            );
        }
    }

    pub fn current_account(&self) -> Option<String> {
        let (snap, _) = Self::split_key(&self.current_key);
        let effective_snap = match snap {
            "fsmgmt" => "fsmgmt/shares",
            "lusrmgr" => "lusrmgr/users",
            other => other,
        };
        if effective_snap == "fsmgmt/shares" {
            let lp = self.list_pages.get(effective_snap)?;
            let key = lp.selected.as_deref()?;
            let sh = self.shares_snap.as_ref()?;
            let s = sh.share(key)?;
            return if s.user_share {
                Some(key.to_string())
            } else {
                None
            };
        }
        if effective_snap == "lusrmgr/users" || effective_snap == "lusrmgr/groups" {
            return self
                .list_pages
                .get(effective_snap)
                .and_then(|lp| lp.selected.clone());
        }
        None
    }

    pub fn can_go_back(&self) -> bool {
        self.hpos > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.hpos + 1 < self.history.len()
    }

    pub fn can_go_up(&self) -> bool {
        let (snap, sub) = Self::split_key(&self.current_key);
        if sub.is_some() {
            return true;
        }
        snapins::node_by_id(snap)
            .and_then(|n| n.parent)
            .is_some()
    }

    pub fn properties_enabled(&self) -> bool {
        if self.current_account().is_some() {
            return true;
        }
        if let Some(host) = self.current_host() {
            return host.toolbar.iter().any(|it| {
                it.get("std").and_then(Value::as_str) == Some("properties")
                    && it.get("on").and_then(Value::as_bool).unwrap_or(false)
            });
        }
        false
    }

    pub fn go_back(&mut self, conn: Option<&RustConnection>, screen_num: usize, top: Window) {
        if self.hpos > 0 {
            self.hpos -= 1;
            let key = self.history[self.hpos].clone();
            self.navigating = true;
            self.select(&key, conn, screen_num, top);
            self.navigating = false;
        }
    }

    pub fn go_forward(&mut self, conn: Option<&RustConnection>, screen_num: usize, top: Window) {
        if self.hpos + 1 < self.history.len() {
            self.hpos += 1;
            let key = self.history[self.hpos].clone();
            self.navigating = true;
            self.select(&key, conn, screen_num, top);
            self.navigating = false;
        }
    }

    pub fn go_up(&mut self, conn: Option<&RustConnection>, screen_num: usize, top: Window) {
        let (snap, sub) = Self::split_key(&self.current_key);
        let target = if let Some(sp) = sub {
            if let Some((parent_p, _)) = sp.rsplit_once('/') {
                format!("{snap}:{parent_p}")
            } else {
                snap.to_string()
            }
        } else if let Some(p) = snapins::node_by_id(snap).and_then(|n| n.parent) {
            p.to_string()
        } else {
            return;
        };
        self.select(&target, conn, screen_num, top);
    }

    pub fn open_own_window(&mut self, snap: &str) -> bool {
        let Some(info) = snapins::app_info(snap) else {
            return false;
        };
        if matches!(info.state, "missing" | "not_installed") {
            return false;
        }
        let ok = snapins::start_detached(&info.command);
        let disp = i18n::tr_dyn(info.title);
        self.status_text = if ok {
            if i18n::current_locale() == "en" {
                format!("Opened {disp} in its own window.")
            } else {
                format!("{} {} ({})", i18n::tr("Opened"), disp, i18n::tr("Own Window"))
            }
        } else if i18n::current_locale() == "en" {
            format!("{disp} could not be started.")
        } else {
            format!("{disp}: {}", i18n::tr("Unavailable"))
        };
        ok
    }

    pub fn open_taskmgr(&mut self) -> bool {
        let ok = snapins::find_command("nfua-taskmgr")
            .map(|exe| {
                snapins::start_detached(&[
                    exe.to_string_lossy().into_owned(),
                    "--show".to_string(),
                    "performance".to_string(),
                ])
            })
            .unwrap_or(false);
        self.status_text = if ok {
            i18n::tr("Opened Task Manager's Performance tab.").to_owned()
        } else {
            i18n::tr("Task Manager is not installed.").to_owned()
        };
        ok
    }

    pub fn open_sharing_settings(&mut self) -> bool {
        let ok = snapins::find_command("nfua-sharing")
            .map(|exe| {
                snapins::start_detached(&[
                    exe.to_string_lossy().into_owned(),
                    "--advanced".to_string(),
                ])
            })
            .unwrap_or(false);
        self.status_text = if ok {
            i18n::tr("Opened Folder Sharing.").to_owned()
        } else {
            i18n::tr("Folder Sharing is not installed.").to_owned()
        };
        ok
    }

    pub fn open_manage_accounts(&mut self) -> bool {
        if let Some(exe) = snapins::find_command("nfua-accounts") {
            let ok = snapins::start_detached(&[exe.to_string_lossy().into_owned()]);
            self.status_text = if ok {
                i18n::tr("Opened User Accounts.").to_owned()
            } else {
                i18n::tr("User Accounts could not be started.").to_owned()
            };
            return ok;
        }
        if let Some(exe) = snapins::find_command("nfua-settings") {
            let page = self
                .settings_page
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("accounts");
            let ok = snapins::start_detached(&[
                exe.to_string_lossy().into_owned(),
                page.to_string(),
            ]);
            self.status_text = if ok {
                i18n::tr("Opened Settings > Accounts.").to_owned()
            } else {
                i18n::tr("Settings could not be started.").to_owned()
            };
            return ok;
        }
        self.status_text = i18n::tr("User Accounts is not installed.").to_owned();
        false
    }

    pub fn open_share_properties(&mut self, key: &str) -> bool {
        let Some(sh) = self.shares_snap.as_ref() else {
            return false;
        };
        let Some(x) = sh.share(key) else {
            return false;
        };
        if !x.user_share || !Path::new(&x.path).is_dir() {
            return false;
        }
        let path_owned = x.path.clone();
        let ok = snapins::find_command("nfua-sharing")
            .map(|exe| {
                snapins::start_detached(&[
                    exe.to_string_lossy().into_owned(),
                    "--properties".to_string(),
                    path_owned.clone(),
                ])
            })
            .unwrap_or(false);
        self.status_text = if ok {
            if i18n::current_locale() == "en" {
                format!("Opened the sharing properties of {path_owned}.")
            } else {
                format!("{}: {path_owned}", i18n::tr("Opened Folder Sharing."))
            }
        } else if i18n::current_locale() == "en" {
            format!("{path_owned}: folder sharing could not start.")
        } else {
            format!("{path_owned}: {}", i18n::tr("Folder Sharing is not installed."))
        };
        ok
    }

    pub fn trigger_hosted_std_action(&mut self, std_name: &str) -> bool {
        let (snap, _) = Self::split_key(&self.current_key);
        let snap = snap.to_string();
        if let Some(host) = self.hosts.get_mut(&snap) {
            if host.state == HostState::Ready {
                if let Some(id) = host.toolbar.iter().find_map(|it| {
                    if it.get("std").and_then(Value::as_str) == Some(std_name)
                        && it.get("on").and_then(Value::as_bool).unwrap_or(true)
                    {
                        it.get("id").and_then(Value::as_i64)
                    } else {
                        None
                    }
                }) {
                    host.send(&format!("@TRIGGER {id}"));
                    return true;
                }
            }
        }
        false
    }

    pub fn refresh_current(&mut self) {
        let (snap, _) = Self::split_key(&self.current_key);
        let snap = snap.to_string();
        let Some(kind) = snapins::effective_kind(&snap) else {
            return;
        };
        match kind {
            NodeKind::Folder => {
                self.perf.sample();
                self.last_perf_tick = Instant::now();
                self.kick_overview_summary();
            }
            NodeKind::Users => {
                let target = if snap == "lusrmgr/groups" {
                    "lusrmgr/groups"
                } else {
                    "lusrmgr/users"
                };
                self.reload_users(target);
                self.update_status_text();
            }
            NodeKind::Perf => {
                self.perf.sample();
                self.last_perf_tick = Instant::now();
            }
            NodeKind::Shares => {
                let target = match snap.as_str() {
                    "fsmgmt/sessions" => "fsmgmt/sessions",
                    "fsmgmt/openfiles" => "fsmgmt/openfiles",
                    _ => "fsmgmt/shares",
                };
                if snapins::sharing_installed() {
                    self.kick_shares_reload(target);
                    self.update_status_text();
                }
            }
            NodeKind::Hosted => {
                if self.trigger_hosted_std_action("refresh") {
                    return;
                }
                if let Some(host) = self.hosts.get_mut(&snap) {
                    if host.state == HostState::Ready {
                        let refresh_id = host.menus.iter().find_map(|m| {
                            m.get("items")
                                .and_then(Value::as_array)
                                .and_then(|arr| {
                                    arr.iter().find_map(|it| {
                                        let txt =
                                            it.get("text").and_then(Value::as_str).unwrap_or("");
                                        let pl = plain_mnemonic(txt);
                                        if pl.eq_ignore_ascii_case("refresh")
                                            || pl.eq_ignore_ascii_case(i18n::t(MsgKey::Refresh))
                                        {
                                            it.get("id").and_then(Value::as_i64)
                                        } else {
                                            None
                                        }
                                    })
                                })
                        });
                        if let Some(id) = refresh_id {
                            host.send(&format!("@TRIGGER {id}"));
                        }
                    }
                }
            }
        }
    }

    pub fn update_status_text(&mut self) {
        let (snap, _) = Self::split_key(&self.current_key);
        let Some(kind) = snapins::effective_kind(snap) else {
            self.status_text.clear();
            return;
        };
        let en = i18n::current_locale() == "en";
        let text = match kind {
            NodeKind::Users if snap != "lusrmgr" => {
                if let Some(ref s) = self.users_snap {
                    if snap == "lusrmgr/users" {
                        if en {
                            format!(
                                "{} accounts ({} people), read-only",
                                s.accounts.len(),
                                s.people_count()
                            )
                        } else {
                            format!(
                                "{}: {} ({}: {}), {}",
                                i18n::tr("Accounts"),
                                s.accounts.len(),
                                i18n::tr("People"),
                                s.people_count(),
                                i18n::tr("Read-only")
                            )
                        }
                    } else if en {
                        format!("{} groups, read-only", s.groups.len())
                    } else {
                        format!(
                            "{}: {}, {}",
                            i18n::tr("Groups"),
                            s.groups.len(),
                            i18n::tr("Read-only")
                        )
                    }
                } else {
                    String::new()
                }
            }
            NodeKind::Shares
                if matches!(
                    snap,
                    "fsmgmt/shares" | "fsmgmt/sessions" | "fsmgmt/openfiles"
                ) =>
            {
                if let Some(ref sh) = self.shares_snap {
                    let mut t = if en {
                        let (n, noun) = match snap {
                            "fsmgmt/shares" => (sh.shares.len(), "shares"),
                            "fsmgmt/sessions" => (sh.sessions.len(), "sessions"),
                            _ => (sh.open_files.len(), "open files"),
                        };
                        format!("{n} {noun}, read-only")
                    } else {
                        let (n, lbl) = match snap {
                            "fsmgmt/shares" => (sh.shares.len(), i18n::tr("Shares")),
                            "fsmgmt/sessions" => (sh.sessions.len(), i18n::tr("Sessions")),
                            _ => (sh.open_files.len(), i18n::tr("Open Files")),
                        };
                        format!("{lbl}: {n}, {}", i18n::tr("Read-only"))
                    };
                    if !sh.running {
                        if en {
                            t.push_str(" - the Server service (smbd) isn't running");
                        } else {
                            t.push_str(&format!(
                                " — {}",
                                i18n::tr("The Server service (smbd) isn't running.")
                            ));
                        }
                    }
                    t
                } else {
                    String::new()
                }
            }
            NodeKind::Hosted => {
                if let Some(h) = self.hosts.get(snap) {
                    if h.state == HostState::Ready {
                        if en {
                            format!("{} (process {})", h.title, h.pid())
                        } else {
                            format!(
                                "{} ({} {})",
                                i18n::tr_dyn(&h.title),
                                i18n::tr("Process"),
                                h.pid()
                            )
                        }
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                }
            }
            _ => String::new(),
        };
        self.status_text = text;
    }

    fn snap_menu_items<'a>(host: &'a SnapinHost, title: &str) -> Option<&'a [Value]> {
        for m in &host.menus {
            let t = m.get("title").and_then(Value::as_str).unwrap_or("");
            if plain_mnemonic(t).eq_ignore_ascii_case(title) {
                return m.get("items").and_then(Value::as_array).map(Vec::as_slice);
            }
        }
        None
    }

    fn convert_host_menu_items(items: &[Value], snap: &str, skip: &[&str]) -> Vec<MenuItem> {
        let mut out = Vec::new();
        let mut last_sep = true;
        for it in items {
            if it.get("sep").and_then(Value::as_bool).unwrap_or(false) {
                if !last_sep {
                    out.push(MenuItem::Separator);
                    last_sep = true;
                }
                continue;
            }
            let raw_text = it.get("text").and_then(Value::as_str).unwrap_or("");
            let label = plain_mnemonic(raw_text);
            if skip.iter().any(|s| label.eq_ignore_ascii_case(s)) {
                continue;
            }
            if let Some(sub) = it.get("sub").and_then(Value::as_array) {
                let sub_items = Self::convert_host_menu_items(sub, snap, &[]);
                out.push(MenuItem::submenu(i18n::tr_dyn(&label), sub_items));
            } else {
                let id = it.get("id").and_then(Value::as_i64).unwrap_or(0);
                let on = it.get("on").and_then(Value::as_bool).unwrap_or(true);
                let mut mi =
                    MenuItem::action(format!("host:{snap}:{id}"), i18n::tr_dyn(&label))
                        .with_enabled(on);
                if let Some(sc) = it
                    .get("key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    mi = mi.with_shortcut(sc);
                }
                if it.get("chk").and_then(Value::as_bool).unwrap_or(false)
                    && it.get("checked").and_then(Value::as_bool).unwrap_or(false)
                {
                    mi = mi.with_mark(MenuMark::Check);
                }
                out.push(mi);
            }
            last_sep = false;
        }
        while matches!(out.last(), Some(MenuItem::Separator)) {
            out.pop();
        }
        out
    }

    pub fn build_action_menu(&self) -> Vec<MenuItem> {
        let (snap, _) = Self::split_key(&self.current_key);
        let help_lbl = i18n::tr("Help Topics");
        let refresh_lbl = i18n::t(MsgKey::Refresh);
        let props_lbl = i18n::t(MsgKey::Properties);
        let Some(kind) = snapins::effective_kind(snap) else {
            return vec![MenuItem::action("help", help_lbl)];
        };
        if kind == NodeKind::Hosted {
            if let Some(host) = self.current_host() {
                if let Some(items) = Self::snap_menu_items(host, "Action") {
                    return Self::convert_host_menu_items(items, snap, &[]);
                }
                let mut combined = Vec::new();
                for m in &host.menus {
                    let t = plain_mnemonic(m.get("title").and_then(Value::as_str).unwrap_or(""));
                    if !matches!(t.to_ascii_lowercase().as_str(), "file" | "view" | "help") {
                        if let Some(arr) = m.get("items").and_then(Value::as_array) {
                            combined.extend(arr.iter().cloned());
                        }
                    }
                }
                return Self::convert_host_menu_items(&combined, snap, &[]);
            }
            if let Some(info) = snapins::app_info(snap) {
                let enabled = !matches!(info.state, "missing" | "not_installed");
                return vec![
                    MenuItem::action(format!("open:{snap}"), display_open_tool_text(info.title))
                        .with_enabled(enabled),
                    MenuItem::Separator,
                    MenuItem::action("help", help_lbl),
                ];
            }
        }
        match kind {
            NodeKind::Folder => vec![
                MenuItem::action("refresh", refresh_lbl).with_shortcut("F5"),
                MenuItem::Separator,
                MenuItem::action("help", help_lbl),
            ],
            NodeKind::Users => vec![
                MenuItem::action("manage_accounts", i18n::tr("Manage Accounts")),
                MenuItem::Separator,
                MenuItem::action("properties", props_lbl)
                    .with_shortcut("Alt+Enter")
                    .with_enabled(self.current_account().is_some()),
                MenuItem::Separator,
                MenuItem::action("refresh", refresh_lbl).with_shortcut("F5"),
                MenuItem::Separator,
                MenuItem::action("help", help_lbl),
            ],
            NodeKind::Shares => {
                let installed = snapins::sharing_installed();
                vec![
                    MenuItem::action("properties", props_lbl)
                        .with_shortcut("Alt+Enter")
                        .with_enabled(self.current_account().is_some()),
                    MenuItem::Separator,
                    MenuItem::action("sharing_advanced", i18n::tr("Manage Sharing..."))
                        .with_enabled(installed),
                    MenuItem::Separator,
                    MenuItem::action("refresh", refresh_lbl).with_shortcut("F5"),
                    MenuItem::Separator,
                    MenuItem::action("help", help_lbl),
                ]
            }
            NodeKind::Perf => vec![
                MenuItem::action("open_taskmgr", i18n::tr("Open Task Manager")),
                MenuItem::Separator,
                MenuItem::action("refresh", refresh_lbl).with_shortcut("F5"),
                MenuItem::Separator,
                MenuItem::action("help", help_lbl),
            ],
            _ => vec![MenuItem::action("help", help_lbl)],
        }
    }

    pub fn build_menubar_menu(&self, idx: usize) -> Vec<MenuItem> {
        let (snap, _) = Self::split_key(&self.current_key);
        let host = self.current_host();
        match idx {
            0 => {
                // File
                let mut items = Vec::new();
                if let Some(h) = host {
                    if let Some(hitems) = Self::snap_menu_items(h, "File") {
                        let conv = Self::convert_host_menu_items(hitems, snap, SKIP_FILE);
                        if !conv.is_empty() {
                            items.extend(conv);
                            items.push(MenuItem::Separator);
                        }
                    }
                }
                items.push(MenuItem::action("exit", i18n::tr("Exit")));
                items
            }
            1 => self.build_action_menu(),
            2 => {
                // View
                let mut items = vec![
                    MenuItem::action("customize", i18n::tr("Customize...")),
                    MenuItem::submenu(
                        i18n::tr("Theme"),
                        vec![
                            MenuItem::action("theme:follow", i18n::tr("Follow the shell")).with_mark(
                                if self.settings.theme == "follow" {
                                    MenuMark::Radio
                                } else {
                                    MenuMark::None
                                },
                            ),
                            MenuItem::action("theme:dark", i18n::t(MsgKey::Dark)).with_mark(
                                if self.settings.theme == "dark" {
                                    MenuMark::Radio
                                } else {
                                    MenuMark::None
                                },
                            ),
                            MenuItem::action("theme:light", i18n::t(MsgKey::Light)).with_mark(
                                if self.settings.theme == "light" {
                                    MenuMark::Radio
                                } else {
                                    MenuMark::None
                                },
                            ),
                        ],
                    ),
                ];
                if let Some(h) = host {
                    if let Some(hitems) = Self::snap_menu_items(h, "View") {
                        let conv = Self::convert_host_menu_items(hitems, snap, &[]);
                        if !conv.is_empty() {
                            items.push(MenuItem::Separator);
                            items.extend(conv);
                        }
                    }
                }
                items
            }
            _ => {
                // Help
                let mut items = vec![MenuItem::action("help", i18n::tr("Help Topics"))];
                if let Some(h) = host {
                    if let Some(hitems) = Self::snap_menu_items(h, "Help") {
                        let conv = Self::convert_host_menu_items(hitems, snap, &[]);
                        if !conv.is_empty() {
                            items.push(MenuItem::Separator);
                            items.extend(conv);
                        }
                    }
                }
                items.push(MenuItem::Separator);
                items.push(MenuItem::action("about", i18n::tr("About Computer Management")));
                items
            }
        }
    }

    pub fn build_quick_menu(&self) -> Vec<MenuItem> {
        let mut items = vec![
            MenuItem::action("refresh", i18n::t(MsgKey::Refresh)).with_shortcut("F5"),
            MenuItem::Separator,
            MenuItem::submenu(
                i18n::tr("Theme"),
                vec![
                    MenuItem::action("theme:follow", i18n::tr("Follow the shell")).with_mark(
                        if self.settings.theme == "follow" {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        },
                    ),
                    MenuItem::action("theme:dark", i18n::t(MsgKey::Dark)).with_mark(
                        if self.settings.theme == "dark" {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        },
                    ),
                    MenuItem::action("theme:light", i18n::t(MsgKey::Light)).with_mark(
                        if self.settings.theme == "light" {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        },
                    ),
                ],
            ),
            MenuItem::action("customize", i18n::tr("Customize View...")),
        ];
        if self.current_host().is_some() {
            items.push(MenuItem::Separator);
            items.push(MenuItem::submenu(i18n::tr("File"), self.build_menubar_menu(0)));
            items.push(MenuItem::submenu(i18n::tr("Action"), self.build_menubar_menu(1)));
            items.push(MenuItem::submenu(i18n::t(MsgKey::View), self.build_menubar_menu(2)));
        }
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("about", i18n::tr("About Computer Management")));
        items.push(MenuItem::action("exit", i18n::tr("Exit")));
        items
    }

    pub fn menu_json(&self, title: &str) -> Value {
        let items = match title {
            "File" => self.build_menubar_menu(0),
            "Action" | "More" => self.build_action_menu(),
            "View" => self.build_menubar_menu(2),
            "Help" => self.build_menubar_menu(3),
            _ => Vec::new(),
        };
        fn conv(items: &[MenuItem]) -> Vec<Value> {
            items
                .iter()
                .map(|it| match it {
                    MenuItem::Separator => json!("-"),
                    MenuItem::Action { label, enabled, .. } => {
                        json!({"text": label, "enabled": enabled})
                    }
                    MenuItem::Submenu { label, items, .. } => {
                        json!({"text": label, "sub": conv(items), "enabled": true})
                    }
                })
                .collect()
        }
        Value::Array(conv(&items))
    }

    pub fn tree_json(&self) -> Value {
        let hosted_acc = snapins::accounts_hosted();
        fn build_node(app: &CompMgmtApp, id: &str, hosted_acc: bool) -> Value {
            let Some(n) = snapins::node_by_id(id) else {
                return json!({});
            };
            let mut children: Vec<Value> = snapins::children_of(id)
                .into_iter()
                .filter(|c| !(hosted_acc && c.parent == Some("lusrmgr")))
                .map(|c| build_node(app, c.id, hosted_acc))
                .collect();
            if let Some(h) = app.hosts.get(id) {
                if h.state == HostState::Ready && !h.tree.is_empty() {
                    let hkids = if h.tree.len() == 1 {
                        h.tree[0]
                            .get("k")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        h.tree.clone()
                    };
                    for hk in &hkids {
                        children.push(build_hosted(app, id, hk));
                    }
                }
            }
            json!({
                "key": n.id,
                "text": n.name,
                "enabled": !snapins::is_node_greyed(n.id),
                "expanded": app.expanded.contains(n.id),
                "children": children,
            })
        }
        fn build_hosted(app: &CompMgmtApp, snap: &str, node: &Value) -> Value {
            let p = node.get("p").and_then(Value::as_str).unwrap_or("0");
            let key = format!("{snap}:{p}");
            let kids: Vec<Value> = node
                .get("k")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|c| build_hosted(app, snap, c)).collect())
                .unwrap_or_default();
            json!({
                "key": key,
                "text": node.get("t").and_then(Value::as_str).unwrap_or(""),
                "enabled": node.get("on").and_then(Value::as_bool).unwrap_or(true),
                "expanded": app.expanded.contains(&key),
                "children": kids,
            })
        }
        json!([build_node(self, "compmgmt", hosted_acc)])
    }

    pub fn status_map(&self, win_origin: (i32, i32), visible: bool) -> Map<String, Value> {
        let (snap, _) = Self::split_key(&self.current_key);
        let cur_title = self
            .visible_tree_rows()
            .into_iter()
            .find(|r| r.key == self.current_key)
            .map(|r| r.text)
            .or_else(|| {
                snapins::node_by_id(snap).map(|n| i18n::tr_dyn(n.name).into_owned())
            });
        let mut hosted = Map::new();
        for (k, h) in &self.hosts {
            hosted.insert(k.clone(), h.status_json(win_origin));
        }
        let snap_tb: Vec<String> = self
            .current_host()
            .map(|h| {
                h.toolbar
                    .iter()
                    .filter(|i| {
                        i.get("std").is_none()
                            && !i.get("sep").and_then(Value::as_bool).unwrap_or(false)
                    })
                    .filter_map(|i| i.get("text").and_then(Value::as_str).map(plain_mnemonic))
                    .collect()
            })
            .unwrap_or_default();
        let page_rows: Value = self
            .list_pages
            .get(snap)
            .map(|lp| json!(lp.keys()))
            .unwrap_or(Value::Null);
        let perf_val = if snap == "perfmon" || self.perf.mem_pct.is_some() {
            self.perf.as_json()
        } else {
            Value::Null
        };

        let mut st = Map::new();
        st.insert("visible".into(), json!(visible));
        st.insert("node".into(), json!(self.current_key));
        st.insert("title".into(), json!(cur_title));
        st.insert("hosted".into(), Value::Object(hosted));
        st.insert("actions_pane_visible".into(), json!(self.actions_pane_visible()));
        st.insert("console_tree".into(), json!(self.settings.console_tree));
        st.insert("toolbar_visible".into(), json!(self.settings.toolbar));
        st.insert("statusbar_visible".into(), json!(self.settings.statusbar));
        st.insert("status_text".into(), json!(self.status_text));
        st.insert("history".into(), json!(self.history.len()));
        st.insert("dialog".into(), json!(self.active_dialog));
        st.insert("snap_toolbar".into(), json!(snap_tb));
        st.insert(
            "enabled".into(),
            json!({
                "back": self.can_go_back(),
                "forward": self.can_go_forward(),
                "up": self.can_go_up(),
                "properties": self.properties_enabled(),
            }),
        );
        st.insert("page_rows".into(), page_rows);
        st.insert("reading".into(), json!(self.bg_running));
        st.insert("perf".into(), perf_val);
        st.insert(
            "theme".into(),
            json!(self.effective_theme_mode().as_str()),
        );
        st.insert("theme_which".into(), json!("apps"));
        st.insert("theme_setting".into(), json!(self.settings.theme));
        st.insert("ui_style".into(), json!(self.pal.ui_style.as_str()));
        st.insert("has_light".into(), json!(true));
        st
    }

    fn active_nav_id(&self) -> &'static str {
        let (snap, _) = Self::split_key(&self.current_key);
        match snap {
            "compmgmt" | "systemtools" | "storage" | "servicesapps" => "compmgmt",
            "taskschd" => "taskschd",
            "eventvwr" => "eventvwr",
            "fsmgmt" | "fsmgmt/shares" | "fsmgmt/sessions" | "fsmgmt/openfiles" => "fsmgmt",
            "lusrmgr" | "lusrmgr/users" | "lusrmgr/groups" => "lusrmgr",
            "perfmon" => "perfmon",
            "devmgmt" => "devmgmt",
            "msinfo" => "msinfo",
            "diskmgmt" => "diskmgmt",
            "services" => "services",
            _ => "",
        }
    }

    fn is_hovered(&self, act: &HitAction) -> bool {
        self.hover_hit.as_ref() == Some(act)
    }

    // =========================================================================
    // Modern 2-Pane Rendering
    // =========================================================================

    pub fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut MmcIcons,
    ) {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        if w <= 0 || h <= 0 {
            return;
        }
        let pal = self.pal;
        let line_px = self.px(1).max(1);

        surf.clear(pal.canvas);
        self.hit_targets.clear();
        self.table_body_rect = Rect::default();
        self.table_snap_shown = None;
        self.embed_rect = Rect::default();
        self.sidebar_vscroll = None;
        self.content_vscroll = None;
        self.table_vscroll = None;

        let show_sidebar = self.settings.console_tree;
        let sb_w = if show_sidebar {
            let max_nav_w = NAV_ENTRIES
                .iter()
                .map(|e| {
                    let lbl = i18n::tr_dyn(e.label);
                    text.measure_width(lbl.as_ref(), 12.0, self.scale, FontRole::UiBold)
                })
                .max()
                .unwrap_or(0);
            let hdr_w = text.measure_width(
                i18n::tr("System Management"),
                12.5,
                self.scale,
                FontRole::UiBold,
            );
            let needed = (max_nav_w + self.px(66)).max(hdr_w + self.px(74));
            let base = self.px(self.sidebar_w_logical).max(needed);
            base.clamp(self.px(180), ((w * 38) / 100).max(self.px(180)))
        } else {
            0
        };

        if show_sidebar {
            self.sidebar_rect = Rect::new(0, 0, sb_w, h);
            self.render_sidebar(surf, text, icons);
            surf.fill_rect(sb_w, 0, line_px, h, pal.hairline);
            self.content_rect = Rect::new(sb_w + line_px, 0, (w - sb_w - line_px).max(1), h);
        } else {
            self.sidebar_rect = Rect::default();
            self.content_rect = Rect::new(0, 0, w, h);
        }

        self.render_content_pane(surf, text, icons, !show_sidebar);
    }

    fn render_sidebar(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut MmcIcons,
    ) {
        let pal = self.pal;
        let scale = self.scale;
        let r = self.sidebar_rect;
        let line_px = self.px(1).max(1);
        let sharp = pal.ui_style == UiStyle::Classic;

        surf.fill_rect(r.x, r.y, r.w, r.h, pal.sidebar);

        // --- Row 1: NFUA 3x3 sharp logo + "System Management" + overflow menu ---
        let logo_sz = self.px(14).max(12);
        let logo_x = r.x + self.px(12);
        let logo_y = r.y + self.px(6);
        // Rule #1: strict 90-degree sharp corners directly on sidebar background, zero rounded wrapper!
        surf.draw_nfua_logo_3x3(logo_x, logo_y, logo_sz);

        let menu_sz = self.px(22);
        let menu_r = Rect::new(
            r.x + r.w - self.px(8) - menu_sz,
            r.y + self.px(3),
            menu_sz,
            self.px(20),
        );
        self.menu_anchor_rect = menu_r;
        if self.is_hovered(&HitAction::MenuButton) {
            draw_modern::fill_rounded_rect(
                surf,
                menu_r.x,
                menu_r.y,
                menu_r.w,
                menu_r.h,
                pal.rad(6, menu_r.w, menu_r.h, scale),
                pal.nav_hover,
            );
        }
        draw_modern::draw_more_dots(
            surf,
            menu_r.x + menu_r.w / 2,
            menu_r.y + menu_r.h / 2,
            scale,
            pal.text_dim,
        );
        self.hit_targets.push((HitAction::MenuButton, menu_r));

        let sys_mgmt_lbl = i18n::tr("System Management");
        surf.draw_text(
            text,
            logo_x + logo_sz + self.px(8),
            r.y + self.px(18),
            menu_r.x - self.px(4),
            sys_mgmt_lbl,
            12.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );

        // --- Row 2: Compact Nav controls (Back / Forward / Refresh) + Hostname Pill ---
        // NOTE: Back button at logical (6..32, 25..47) -> at 2x scale (12..64, 50..94),
        // squarely containing the live_xvfb XTest coordinate (30, 72)!
        let nav_y = r.y + self.px(25);
        let nav_h = self.px(22);
        let nav_w = self.px(26);
        let ic_sm = self.px(14).max(12) as u32;

        let nav_btns = [
            (HitAction::NavBack, "back", self.can_go_back(), self.px(6)),
            (
                HitAction::NavForward,
                "forward",
                self.can_go_forward(),
                self.px(34),
            ),
            (HitAction::NavRefresh, "refresh", true, self.px(62)),
        ];
        for (act, glyph, enabled, offset_x) in nav_btns {
            let br = Rect::new(r.x + offset_x, nav_y, nav_w, nav_h);
            if enabled && self.is_hovered(&act) {
                draw_modern::fill_rounded_rect(
                    surf,
                    br.x,
                    br.y,
                    br.w,
                    br.h,
                    pal.rad(6, br.w, br.h, scale),
                    pal.nav_hover,
                );
            }
            let pix = icons.get(glyph, ic_sm, &pal, !enabled);
            surf.blit_icon(
                br.x + (br.w - ic_sm as i32) / 2,
                br.y + (br.h - ic_sm as i32) / 2,
                pix,
            );
            if enabled {
                self.hit_targets.push((act, br));
            }
        }

        // Hostname pill on the right of Row 2
        let pill_x = r.x + self.px(94);
        let pill_w = (r.x + r.w - self.px(10) - pill_x).max(0);
        if pill_w >= self.px(44) {
            let pill_h = self.px(20);
            let pill_y = nav_y + (nav_h - pill_h) / 2;
            draw_modern::draw_pill(
                surf,
                pill_x,
                pill_y,
                pill_w,
                pill_h,
                pal.pill_rad(pill_w, pill_h, scale),
                pal.pill_bg,
                Some((pal.hairline, line_px)),
            );
            draw_modern::draw_dot_styled(
                surf,
                pill_x + self.px(9),
                pill_y + pill_h / 2,
                (2.5 * scale).max(2.0),
                pal.green,
                sharp,
            );
            let host_by = text.optical_baseline_y(pill_y, pill_h, 10.5, scale, FontRole::Mono);
            surf.draw_text(
                text,
                pill_x + self.px(16),
                host_by,
                pill_x + pill_w - self.px(6),
                &self.hostname,
                10.5,
                scale,
                FontRole::Mono,
                pal.text_dim,
            );
        }

        let header_bottom = r.y + self.px(54);
        surf.fill_rect(r.x, header_bottom, r.w, line_px, pal.divider);

        // --- Sidebar Footer bounds ---
        let footer_h = self.px(42);
        let footer_y = r.y + r.h - footer_h;

        // --- Elevated Left Navigation Tree Card ---
        let card_mx = self.px(8);
        let card_mt = self.px(8);
        let card_mb = self.px(8);
        let nav_card = Rect::new(
            r.x + card_mx,
            header_bottom + card_mt,
            (r.w - card_mx * 2).max(self.px(100)),
            (footer_y - header_bottom - card_mt - card_mb).max(self.px(64)),
        );
        let card_r = pal.card_rad(nav_card.w, nav_card.h, scale);
        pal.draw_elevated_card(
            surf,
            nav_card.x,
            nav_card.y,
            nav_card.w,
            nav_card.h,
            pal.tok.r_card,
            scale,
            pal.card,
            pal.hairline,
        );

        let card_hdr_h = self.px(28);
        let list_top = nav_card.y + card_hdr_h + self.px(4);
        let list_bottom = (nav_card.y + nav_card.h - self.px(6)).max(list_top + self.px(32));
        let view_h = list_bottom - list_top;

        let active_nav = self.active_nav_id();
        let pad_x = self.px(8);
        let item_w = (nav_card.w - pad_x * 2).max(self.px(80));
        let item_h = self.px(30);
        let item_gap = self.px(2);
        let sec_h = self.px(20);
        let sec_gap = self.px(6);
        let ic_sz = self.px(16).max(12) as u32;
        let rx = pal.rad(8, item_w, item_h, scale);

        // Precompute total height to clamp sidebar_scroll
        let mut total_h = 0;
        for (idx, entry) in NAV_ENTRIES.iter().enumerate() {
            if entry.section.is_some() {
                if idx > 0 {
                    total_h += sec_gap;
                }
                total_h += sec_h;
            }
            total_h += item_h + item_gap;
        }
        let max_s = (total_h - view_h).max(0);
        self.sidebar_max_scroll = max_s;
        self.sidebar_scroll = self.sidebar_scroll.clamp(0, max_s);

        let mut cy = list_top - self.sidebar_scroll;
        for (idx, entry) in NAV_ENTRIES.iter().enumerate() {
            if let Some(sec_raw) = entry.section {
                if idx > 0 {
                    cy += sec_gap;
                }
                if cy >= list_top && cy + sec_h <= list_bottom {
                    let sec_label = display_nav_section(sec_raw);
                    let sx = nav_card.x + pad_x + self.px(6);
                    let sw = text.measure_width(&sec_label, 9.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        sx,
                        cy + self.px(13),
                        nav_card.x + nav_card.w - pad_x,
                        &sec_label,
                        9.5,
                        scale,
                        FontRole::UiBold,
                        pal.text_muted,
                    );
                    let rule_x = sx + sw + self.px(8);
                    let rule_w = nav_card.x + nav_card.w - pad_x - self.px(4) - rule_x;
                    if rule_w > self.px(10) {
                        surf.fill_rect(rule_x, cy + self.px(9), rule_w, line_px, pal.divider);
                    }
                }
                cy += sec_h;
            }

            let ir = Rect::new(nav_card.x + pad_x, cy, item_w, item_h);
            let act = HitAction::SidebarItem(entry.id.to_string());
            if ir.y >= list_top - self.px(2) && ir.y + ir.h <= list_bottom + self.px(2) {
                let is_active = active_nav == entry.id;
                let is_hov = self.is_hovered(&act);
                let greyed = entry.id != "compmgmt"
                    && entry.id != "perfmon"
                    && entry.id != "lusrmgr"
                    && entry.id != "fsmgmt"
                    && snapins::is_node_greyed(entry.id);

                if is_active {
                    draw_modern::fill_rounded_rect(surf, ir.x, ir.y, ir.w, ir.h, rx, pal.nav_active);
                    draw_modern::stroke_rounded_rect(
                        surf,
                        ir.x,
                        ir.y,
                        ir.w,
                        ir.h,
                        rx,
                        line_px,
                        pal.accent_border,
                    );
                    // Signature NFUA 5.0 3-4px left accent indicator bar
                    let bar_w = self.px(pal.tok.accent_bar_w).max(3);
                    let bar_h = self.px(17).min(ir.h - self.px(8));
                    let bar_y = ir.y + (ir.h - bar_h) / 2;
                    let bar_r = if sharp { 0 } else { bar_w / 2 };
                    draw_modern::fill_rounded_rect(
                        surf,
                        ir.x + self.px(3),
                        bar_y,
                        bar_w,
                        bar_h,
                        bar_r,
                        pal.accent,
                    );
                } else if is_hov {
                    draw_modern::fill_rounded_rect(surf, ir.x, ir.y, ir.w, ir.h, rx, pal.nav_hover);
                }

                let ix = ir.x + self.px(12);
                let iy = ir.y + (ir.h - ic_sz as i32) / 2;
                let pix = icons.get(entry.icon, ic_sz, &pal, greyed);
                surf.blit_icon(ix, iy, pix);

                let fg = if greyed && !is_active {
                    pal.disabled_text
                } else {
                    pal.text
                };
                let role = if is_active {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                };
                let entry_lbl = i18n::tr_dyn(entry.label);
                let item_by = text.optical_baseline_y(ir.y, ir.h, 12.0, scale, role);
                surf.draw_text(
                    text,
                    ix + ic_sz as i32 + self.px(8),
                    item_by,
                    ir.x + ir.w - self.px(8),
                    entry_lbl.as_ref(),
                    12.0,
                    scale,
                    role,
                    fg,
                );

                let vis_top = ir.y.max(list_top);
                let vis_bot = (ir.y + ir.h).min(list_bottom);
                if vis_bot > vis_top {
                    self.hit_targets
                        .push((act, Rect::new(ir.x, vis_top, ir.w, vis_bot - vis_top)));
                }
            } else if ir.y + ir.h > list_top && ir.y < list_bottom {
                let vis_top = ir.y.max(list_top);
                let vis_bot = (ir.y + ir.h).min(list_bottom);
                if vis_bot > vis_top {
                    self.hit_targets
                        .push((act, Rect::new(ir.x, vis_top, ir.w, vis_bot - vis_top)));
                }
            }
            cy += item_h + item_gap;
        }

        if max_s > 0 && view_h >= self.px(40) {
            let bar_w = self.px(6).max(4);
            let track_h = (view_h - self.px(4)).max(1);
            let min_hit_w = self.px(16).max(bar_w);
            let sb = VScrollbar::compute(
                nav_card.x + nav_card.w - bar_w - self.px(3),
                list_top + self.px(2),
                bar_w,
                track_h,
                view_h,
                total_h,
                self.sidebar_scroll,
                VScrollbar::min_thumb_px(bar_w, track_h),
                min_hit_w,
            );
            VScrollbar::clamp_to_optional(&mut self.sidebar_scroll, sb.as_ref());
            if let Some(sb) = sb {
                self.sidebar_vscroll = Some(sb);
                let active = matches!(self.drag_scroll, Some((ScrollKind::Sidebar, _)))
                    || self.hover_scroll == Some(ScrollKind::Sidebar);
                draw_modern::fill_rounded_rect(
                    surf,
                    sb.track_x,
                    sb.thumb_y,
                    sb.track_w,
                    sb.thumb_h,
                    pal.pill_rad(sb.track_w, sb.thumb_h, scale),
                    self.scroll_thumb_color(active),
                );
            }
        } else {
            VScrollbar::clamp_to_optional(&mut self.sidebar_scroll, None);
        }

        // Elevated Console Tree card header strip + count badge (painted cleanly over top edge)
        let hdr_fill_h = (card_hdr_h + card_r).min(nav_card.h - line_px);
        draw_modern::fill_rounded_rect(
            surf,
            nav_card.x + line_px,
            nav_card.y + line_px,
            (nav_card.w - 2 * line_px).max(1),
            hdr_fill_h.max(1),
            (card_r - line_px).max(0),
            pal.table_head,
        );
        let below_hdr_y = nav_card.y + card_hdr_h;
        let restore_h = (nav_card.y + line_px + hdr_fill_h - below_hdr_y).max(0);
        if restore_h > 0 {
            surf.fill_rect(
                nav_card.x + line_px,
                below_hdr_y,
                (nav_card.w - 2 * line_px).max(1),
                restore_h.min(self.px(4)),
                pal.card,
            );
        }
        surf.fill_rect(
            nav_card.x + line_px,
            nav_card.y + card_hdr_h - line_px,
            (nav_card.w - 2 * line_px).max(1),
            line_px,
            pal.hairline,
        );
        let hdr_lbl = i18n::tr("CONSOLE TREE");
        let cnt_lbl = format!("{}", NAV_ENTRIES.len());
        let cnt_w = text.measure_width(&cnt_lbl, 9.5, scale, FontRole::UiBold) + self.px(12);
        let cnt_h = self.px(16);
        let cnt_x = nav_card.x + nav_card.w - self.px(10) - cnt_w;
        let cnt_y = nav_card.y + (card_hdr_h - cnt_h) / 2;
        let hdr_by = text.optical_baseline_y(nav_card.y, card_hdr_h, 9.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            nav_card.x + self.px(12),
            hdr_by,
            cnt_x - self.px(6),
            hdr_lbl,
            9.5,
            scale,
            FontRole::UiBold,
            pal.text_muted,
        );
        draw_modern::draw_pill(
            surf,
            cnt_x,
            cnt_y,
            cnt_w,
            cnt_h,
            pal.pill_rad(cnt_w, cnt_h, scale),
            pal.card,
            Some((pal.hairline, line_px)),
        );
        let ctw = text.measure_width(&cnt_lbl, 9.5, scale, FontRole::UiBold);
        let cnt_by = text.optical_baseline_y(cnt_y, cnt_h, 9.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            cnt_x + (cnt_w - ctw) / 2,
            cnt_by,
            cnt_x + cnt_w,
            &cnt_lbl,
            9.5,
            scale,
            FontRole::UiBold,
            pal.text_dim,
        );
        // Re-stroke card border crisply
        draw_modern::stroke_rounded_rect(
            surf,
            nav_card.x,
            nav_card.y,
            nav_card.w,
            nav_card.h,
            card_r,
            line_px,
            pal.hairline,
        );

        // Paint Footer over bottom edge (cleanly frames below elevated Console Tree card)
        surf.fill_rect(r.x, footer_y, r.w, footer_h, pal.sidebar);
        surf.fill_rect(r.x, footer_y, r.w, line_px, pal.divider);

        let theme_lbl = if pal.light {
            i18n::tr("Dark Mode")
        } else {
            i18n::tr("Light Mode")
        };
        let btn_h = self.px(26);
        let btn_y = footer_y + (footer_h - btn_h) / 2;
        let about_w = self.px(28);
        let about_r = Rect::new(r.x + r.w - self.px(10) - about_w, btn_y, about_w, btn_h);
        let theme_r = Rect::new(
            r.x + self.px(10),
            btn_y,
            (about_r.x - r.x - self.px(16)).max(self.px(80)),
            btn_h,
        );

        let th_bg = if self.is_hovered(&HitAction::ThemeToggle) {
            pal.nav_hover
        } else {
            pal.card
        };
        pal.draw_elevated_card(
            surf,
            theme_r.x,
            theme_r.y,
            theme_r.w,
            theme_r.h,
            pal.tok.r_tile,
            scale,
            th_bg,
            pal.hairline,
        );
        let tw = text.measure_width(theme_lbl, 11.5, scale, FontRole::UiRegular);
        let th_by = text.optical_baseline_y(theme_r.y, theme_r.h, 11.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            theme_r.x + (theme_r.w - tw) / 2,
            th_by,
            theme_r.x + theme_r.w - self.px(4),
            theme_lbl,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        self.hit_targets.push((HitAction::ThemeToggle, theme_r));

        let ab_bg = if self.is_hovered(&HitAction::AboutButton) {
            pal.nav_hover
        } else {
            pal.card
        };
        pal.draw_elevated_card(
            surf,
            about_r.x,
            about_r.y,
            about_r.w,
            about_r.h,
            pal.tok.r_tile,
            scale,
            ab_bg,
            pal.hairline,
        );
        let qw = text.measure_width("?", 12.0, scale, FontRole::UiBold);
        let ab_by = text.optical_baseline_y(about_r.y, about_r.h, 12.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            about_r.x + (about_r.w - qw) / 2,
            ab_by,
            about_r.x + about_r.w,
            "?",
            12.0,
            scale,
            FontRole::UiBold,
            pal.text_dim,
        );
        self.hit_targets.push((HitAction::AboutButton, about_r));
    }

    fn render_content_pane(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut MmcIcons,
        sidebar_hidden: bool,
    ) {
        let pal = self.pal;
        let line_px = self.px(1).max(1);
        let mut r = self.content_rect;

        // If sidebar was hidden via `console_tree=false`, show a slim top strip with Back/Forward/Sidebar button
        if sidebar_hidden {
            let strip_h = self.px(52);
            surf.fill_rect(r.x, r.y, r.w, strip_h, pal.sidebar);
            surf.fill_rect(r.x, r.y + strip_h - line_px, r.w, line_px, pal.hairline);
            let nav_y = r.y + self.px(25);
            let nav_h = self.px(22);
            let nav_w = self.px(26);
            let ic_sm = self.px(14).max(12) as u32;
            let btns = [
                (HitAction::NavBack, "back", self.can_go_back(), self.px(6)),
                (
                    HitAction::NavForward,
                    "forward",
                    self.can_go_forward(),
                    self.px(34),
                ),
                (HitAction::ExpandSidebar, "tree", true, self.px(62)),
            ];
            for (act, glyph, enabled, ox) in btns {
                let br = Rect::new(r.x + ox, nav_y, nav_w, nav_h);
                if enabled && self.is_hovered(&act) {
                    draw_modern::fill_rounded_rect(
                        surf,
                        br.x,
                        br.y,
                        br.w,
                        br.h,
                        pal.rad(6, br.w, br.h, self.scale),
                        pal.nav_hover,
                    );
                }
                let pix = icons.get(glyph, ic_sm, &pal, !enabled);
                surf.blit_icon(
                    br.x + (br.w - ic_sm as i32) / 2,
                    br.y + (br.h - ic_sm as i32) / 2,
                    pix,
                );
                if enabled {
                    self.hit_targets.push((act, br));
                }
            }
            self.menu_anchor_rect = Rect::new(r.x + self.px(10), r.y + self.px(4), self.px(22), self.px(20));
            r = Rect::new(r.x, r.y + strip_h, r.w, (r.h - strip_h).max(1));
        }

        let (snap, _) = Self::split_key(&self.current_key);
        let snap = snap.to_string();

        // Check if an embedded snap-in is active and ready
        if let Some(h) = self.hosts.get(&snap) {
            if h.state == HostState::Ready {
                self.render_embedded_header(surf, text, icons, r, &snap);
                return;
            }
        }

        match content_view_for(&snap, snapins::effective_kind(&snap)) {
            ContentView::Overview => self.render_overview(surf, text, icons, r, &snap),
            ContentView::Shares => self.render_shares_view(surf, text, icons, r, &snap),
            ContentView::Users => self.render_users_view(surf, text, icons, r, &snap),
            ContentView::Perf => self.render_perf_view(surf, text, icons, r),
            ContentView::HostedTool => {
                self.render_hosted_tool_view(surf, text, icons, r, &snap)
            }
        }
    }

    fn render_embedded_header(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut MmcIcons,
        r: Rect,
        snap: &str,
    ) {
        let pal = self.pal;
        let scale = self.scale;
        let line_px = self.px(1).max(1);
        let hdr_h = self.px(46);

        surf.fill_rect(r.x, r.y, r.w, hdr_h, pal.table_head);
        surf.fill_rect(r.x, r.y + hdr_h - line_px, r.w, line_px, pal.hairline);

        let icon_name = snapins::node_by_id(snap).map(|n| n.icon).unwrap_or("folder");
        let tile_sz = self.px(28);
        let tile_x = r.x + self.px(14);
        let tile_y = r.y + (hdr_h - tile_sz) / 2;
        draw_modern::draw_card(
            surf,
            tile_x,
            tile_y,
            tile_sz,
            tile_sz,
            pal.tile_rad(tile_sz, tile_sz, scale),
            pal.accent_soft,
            pal.accent_border,
            line_px,
        );
        let ic_sz = self.px(18).max(14) as u32;
        let pix = icons.get(icon_name, ic_sz, &pal, false);
        surf.blit_icon(
            tile_x + (tile_sz - ic_sz as i32) / 2,
            tile_y + (tile_sz - ic_sz as i32) / 2,
            pix,
        );

        let (raw_title, pid, dyn_items) = self
            .hosts
            .get(snap)
            .map(|h| {
                let items: Vec<(i64, String, String, bool)> = h
                    .toolbar
                    .iter()
                    .filter(|i| {
                        i.get("std").is_none()
                            && !i.get("sep").and_then(Value::as_bool).unwrap_or(false)
                    })
                    .map(|i| {
                        let raw_lbl = plain_mnemonic(
                            i.get("text").and_then(Value::as_str).unwrap_or(""),
                        );
                        (
                            i.get("id").and_then(Value::as_i64).unwrap_or(0),
                            i18n::tr_dyn(&raw_lbl).into_owned(),
                            i.get("icon")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            i.get("on").and_then(Value::as_bool).unwrap_or(true),
                        )
                    })
                    .collect();
                (h.title.clone(), h.pid(), items)
            })
            .unwrap_or_else(|| (snap.to_string(), 0, Vec::new()));
        let title = i18n::tr_dyn(&raw_title).into_owned();

        let tx = tile_x + tile_sz + self.px(10);
        let tw = text.measure_width(&title, 14.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            tx,
            r.y + (hdr_h + self.px(10)) / 2,
            r.x + r.w - self.px(160),
            &title,
            14.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );

        // Status pill
        let badge_txt = if i18n::current_locale() == "en" {
            format!("Embedded · PID {pid}")
        } else {
            format!("{} · PID {pid}", i18n::tr("Embedded Snap-In"))
        };
        let bw = text.measure_width(&badge_txt, 10.5, scale, FontRole::UiBold) + self.px(16);
        let bh = self.px(20);
        let bx = tx + tw + self.px(10);
        let by = r.y + (hdr_h - bh) / 2;
        if bx + bw < r.x + r.w - self.px(120) {
            draw_modern::draw_pill(
                surf,
                bx,
                by,
                bw,
                bh,
                pal.pill_rad(bw, bh, scale),
                pal.badge_ok_bg,
                None,
            );
            let b_by = text.optical_baseline_y(by, bh, 10.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                bx + self.px(8),
                b_by,
                bx + bw - self.px(6),
                &badge_txt,
                10.5,
                scale,
                FontRole::UiBold,
                pal.badge_ok_fg,
            );
        }

        // Dynamic hosted toolbar buttons on right
        let mut rx_cur = r.x + r.w - self.px(14);
        let btn_h = self.px(26);
        let btn_y = r.y + (hdr_h - btn_h) / 2;
        let dyn_ic = self.px(14).max(12) as u32;
        for (act_id, label, icon_b64, enabled) in dyn_items.into_iter().rev() {
            if label.is_empty() {
                continue;
            }
            let has_ic = !icon_b64.is_empty();
            let extra_ic = if has_ic { dyn_ic as i32 + self.px(5) } else { 0 };
            let lw =
                text.measure_width(&label, 11.5, scale, FontRole::UiRegular) + self.px(18) + extra_ic;
            let br = Rect::new(rx_cur - lw, btn_y, lw, btn_h);
            if br.x < bx + bw + self.px(8) {
                break;
            }
            let act = HitAction::HostAction(snap.to_string(), act_id);
            let bg = if enabled && self.is_hovered(&act) {
                pal.button_hover
            } else {
                pal.button
            };
            pal.draw_elevated_card(
                surf,
                br.x,
                br.y,
                br.w,
                br.h,
                pal.tok.r_tile,
                scale,
                bg,
                if enabled && self.is_hovered(&act) {
                    pal.border_strong
                } else {
                    pal.hairline
                },
            );
            let mut lx = br.x + self.px(9);
            if let Some(pix) = icons.decode_b64(&icon_b64, dyn_ic) {
                surf.blit_icon(lx, br.y + (br.h - dyn_ic as i32) / 2, pix);
                lx += dyn_ic as i32 + self.px(5);
            }
            let d_by = text.optical_baseline_y(br.y, br.h, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                lx,
                d_by,
                br.x + br.w - self.px(4),
                &label,
                11.5,
                scale,
                FontRole::UiRegular,
                if enabled { pal.text } else { pal.disabled_text },
            );
            if enabled {
                self.hit_targets.push((act, br));
            }
            rx_cur = br.x - self.px(8);
        }

        self.embed_rect = Rect::new(r.x, r.y + hdr_h, r.w, (r.h - hdr_h).max(1));
        self.content_max_scroll = 0;
        self.content_scroll = 0;
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_section_header(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        x: i32,
        y: i32,
        w: i32,
        title: &str,
        count: Option<usize>,
    ) -> i32 {
        let pal = self.pal;
        let scale = self.scale;
        let line_px = self.px(1).max(1);
        let h = self.px(26);

        surf.draw_text(
            text,
            x,
            y + self.px(16),
            x + w,
            title,
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let stw = text.measure_width(title, 13.0, scale, FontRole::UiBold);
        let mut rule_x = x + stw + self.px(10);

        if let Some(n) = count {
            let cnt_lbl = format!("{n}");
            let btw = text.measure_width(&cnt_lbl, 10.0, scale, FontRole::UiBold);
            let cw = btw + self.px(14);
            let ch = self.px(18);
            let cx = x + stw + self.px(8);
            let cy = y + self.px(2);
            draw_modern::draw_pill(
                surf,
                cx,
                cy,
                cw,
                ch,
                pal.pill_rad(cw, ch, scale),
                pal.pill_bg,
                Some((pal.hairline, line_px)),
            );
            let cnt_by = text.optical_baseline_y(cy, ch, 10.0, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                cx + (cw - btw) / 2,
                cnt_by,
                cx + cw,
                &cnt_lbl,
                10.0,
                scale,
                FontRole::UiBold,
                pal.text_dim,
            );
            rule_x = cx + cw + self.px(10);
        }

        let rule_w = x + w - rule_x;
        if rule_w > self.px(20) {
            surf.fill_rect(rule_x, y + self.px(11), rule_w, line_px, pal.divider);
        }
        y + h
    }

    // -------------------------------------------------------------------------
    // View A: Overview Dashboard
    // -------------------------------------------------------------------------
    fn render_overview(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut MmcIcons,
        r: Rect,
        filter_snap: &str,
    ) {
        let pal = self.pal;
        let scale = self.scale;
        let line_px = self.px(1).max(1);

        let pad_x = self.px(24);
        let pad_y = self.px(20);
        let sb_w = self.px(8);
        let inner_w = (r.w - pad_x * 2 - sb_w).max(self.px(240));
        let x0 = r.x + pad_x;

        let filtered_tools: Vec<&ToolCardSpec> = TOOL_CARDS
            .iter()
            .filter(|t| filter_snap == "compmgmt" || t.category == filter_snap)
            .collect();

        let cols = if inner_w >= self.px(520) { 2 } else { 1 };
        let card_gap = self.px(12);
        let card_h = self.px(86);
        let snap_h = self.px(82);
        let rows_count = filtered_tools.len().div_ceil(cols);

        // 1. Page Title + Subtitle
        let (heading_raw, subtitle_raw) = match filter_snap {
            "systemtools" => (
                "System Tools",
                "Scheduling, event logs, shared folders, accounts, performance, and devices.",
            ),
            "storage" => ("Storage", "Physical disks, partitions, filesystems, and data mounts."),
            "servicesapps" => (
                "Services & Applications",
                "Systemd services and background units running on this computer.",
            ),
            _ => (
                "System Management",
                "Monitor live system health and launch native NFUA administration tools.",
            ),
        };
        let heading = i18n::tr(heading_raw);
        let subtitle = i18n::tr(subtitle_raw);
        let sub_line_h = ((12.0 * 1.4) * scale).round() as i32;
        let sub_lines =
            if text.measure_width(subtitle, 12.0, scale, FontRole::UiRegular) > inner_w {
                2
            } else {
                1
            };
        let snap_cols = if inner_w >= self.px(480) { 3 } else { 1 };

        // Compute total scrollable height
        let header_block_h = self.px(52) + (sub_lines - 1) * sub_line_h;
        let snap_sec_h = self.px(26);
        let snap_strip_h = snapshot_strip_h(snap_cols, snap_h, self.px(20), self.px(32));
        let sec_hdr_h = self.px(28);
        let grid_h = if rows_count > 0 {
            (rows_count as i32) * card_h + ((rows_count as i32) - 1) * card_gap
        } else {
            0
        };
        let total_h = pad_y + header_block_h + snap_sec_h + snap_strip_h + sec_hdr_h + grid_h + pad_y;
        self.content_max_scroll = (total_h - r.h).max(0);
        self.content_scroll = self.content_scroll.clamp(0, self.content_max_scroll);

        let mut cy = r.y + pad_y - self.content_scroll;

        surf.draw_text(
            text,
            x0,
            cy + self.px(18),
            x0 + inner_w,
            heading,
            19.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        draw_wrapped_lines(
            surf,
            text,
            x0,
            cy + self.px(38) - (sub_line_h * 3 / 4),
            inner_w,
            subtitle,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
            2,
        );
        cy += header_block_h;

        // 2. Live System Snapshot Strip (section header + 3 sleek elevated cards)
        if cy + snap_sec_h > r.y && cy < r.y + r.h {
            let sec_snap_title = i18n::tr("System Snapshot");
            self.draw_section_header(
                surf,
                text,
                x0,
                cy,
                inner_w,
                sec_snap_title,
                None,
            );
        }
        cy += snap_sec_h;

        let snap_gap = self.px(12);
        let snap_card_w = (inner_w - snap_gap * (snap_cols - 1)) / snap_cols;

        let en = i18n::current_locale() == "en";
        let cpu_val = self.perf.cpu_pct.unwrap_or(0.0);
        let cpu_text = self
            .perf
            .cpu_pct
            .map(|v| format!("{v:.1}%"))
            .unwrap_or_else(|| "—".to_string());
        let cpu_sub = self
            .perf
            .procs
            .map(|p| {
                let n = perf::fmt_thousands(p as u64);
                if en {
                    format!("{n} processes")
                } else {
                    format!("{n} {}", i18n::tr("Processes").to_lowercase())
                }
            })
            .unwrap_or_else(|| i18n::tr("Sampling...").to_owned());

        let mem_val = self.perf.mem_pct.unwrap_or(0.0);
        let (mem_text, mem_sub) = if let Some((used, tot)) = self.perf.mem_used_gb() {
            let free = (tot - used).max(0.0);
            let used_w = if en {
                "used".to_string()
            } else {
                i18n::tr("Used").to_lowercase()
            };
            let free_w = if en {
                "free".to_string()
            } else {
                i18n::tr("Free").to_lowercase()
            };
            (
                format!("{used:.1} / {tot:.1} GB"),
                format!("{mem_val:.0}% {used_w} · {free:.1} GB {free_w}"),
            )
        } else {
            ("—".to_string(), i18n::tr("Reading memory...").to_owned())
        };

        let svc_str = self
            .active_services_count
            .map(|n| display_count_noun(n, "Service", "Services"))
            .unwrap_or_else(|| i18n::tr("Services").to_owned());
        let usr_str = self
            .users_snap
            .as_ref()
            .map(|u| display_count_noun(u.people_count(), "User", "Users"))
            .unwrap_or_else(|| i18n::tr("Users").to_owned());
        let sh_part = self
            .shares_snap
            .as_ref()
            .map(|s| s.shares.len())
            .or(self.shares_count_cached)
            .map(|n| format!(" · {}", display_count_noun(n, "Share", "Shares")))
            .unwrap_or_default();
        let sys_text = format!("{svc_str} · {usr_str}{sh_part}");
        let sys_sub = self
            .perf
            .uptime_s
            .map(|u| {
                let up = perf::fmt_uptime_human(u);
                if en {
                    format!("Uptime {up}")
                } else {
                    format!("{}: {up}", i18n::tr("Up time"))
                }
            })
            .unwrap_or_else(|| {
                if en {
                    format!("Host {}", self.hostname)
                } else {
                    self.hostname.clone()
                }
            });

        let lbl_proc = i18n::tr("Processor").to_uppercase();
        let lbl_mem = i18n::tr("Memory").to_uppercase();
        let lbl_snap = i18n::tr("SYSTEM SNAPSHOT").to_owned();
        let metric_cards = [
            (
                lbl_proc,
                cpu_text,
                cpu_sub,
                Some(cpu_val),
                load_color(cpu_val, &pal),
                "perfmon",
                "perfmon",
            ),
            (
                lbl_mem,
                mem_text,
                mem_sub,
                Some(mem_val),
                load_color(mem_val, &pal),
                "perfmon",
                "perfmon",
            ),
            (
                lbl_snap,
                sys_text,
                sys_sub,
                None,
                pal.green,
                "services",
                "services",
            ),
        ];

        for (i, (label, big, sub, pct, bar_col, ic, dest)) in metric_cards.into_iter().enumerate() {
            let cx = if snap_cols == 3 {
                x0 + (i as i32) * (snap_card_w + snap_gap)
            } else {
                x0
            };
            let card_y = if snap_cols == 3 {
                cy
            } else {
                cy + (i as i32) * (snap_h + self.px(8))
            };
            let cr = Rect::new(cx, card_y, snap_card_w, snap_h);
            let act = HitAction::SelectNode(dest.to_string());
            let hov = self.is_hovered(&act);

            if cr.y + cr.h > r.y && cr.y < r.y + r.h {
                pal.draw_elevated_card(
                    surf,
                    cr.x,
                    cr.y,
                    cr.w,
                    cr.h,
                    pal.tok.r_card,
                    scale,
                    if hov { pal.card_hover } else { pal.card },
                    if hov { pal.accent } else { pal.hairline },
                );
                let px_in = self.px(14);
                surf.draw_text(
                    text,
                    cr.x + px_in,
                    cr.y + self.px(20),
                    cr.x + cr.w - self.px(32),
                    &label,
                    9.5,
                    scale,
                    FontRole::UiBold,
                    pal.text_muted,
                );
                let ic_s = self.px(15).max(12) as u32;
                let pix = icons.get(ic, ic_s, &pal, false);
                surf.blit_icon(cr.x + cr.w - px_in - ic_s as i32, cr.y + self.px(10), pix);

                let big_size = if i == 2 { 13.5 } else { 17.0 };
                surf.draw_text(
                    text,
                    cr.x + px_in,
                    cr.y + self.px(44),
                    cr.x + cr.w - px_in,
                    &big,
                    big_size,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                surf.draw_text(
                    text,
                    cr.x + px_in,
                    cr.y + self.px(62),
                    cr.x + cr.w - px_in,
                    &sub,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                let pb_w = cr.w - px_in * 2;
                let pb_h = self.px(4).max(3);
                let pb_r = pal.pill_rad(pb_w, pb_h, scale);
                if let Some(p) = pct {
                    draw_modern::draw_progress_bar(
                        surf,
                        cr.x + px_in,
                        cr.y + cr.h - self.px(10),
                        pb_w,
                        pb_h,
                        pb_r,
                        p,
                        pal.track,
                        bar_col,
                    );
                } else {
                    // Subtle accent indicator bar for System Snapshot card
                    draw_modern::draw_progress_bar(
                        surf,
                        cr.x + px_in,
                        cr.y + cr.h - self.px(10),
                        pb_w,
                        pb_h,
                        pb_r,
                        100.0,
                        pal.track,
                        pal.accent_tint(pal.track, 0.55),
                    );
                }
                self.hit_targets.push((act, cr));
            }
        }
        cy += snap_strip_h;

        // 3. Section header + count pill + hairline divider
        if cy + sec_hdr_h > r.y && cy < r.y + r.h {
            let admin_tools_hdr = i18n::tr("Administration Tools");
            self.draw_section_header(
                surf,
                text,
                x0,
                cy,
                inner_w,
                admin_tools_hdr,
                Some(filtered_tools.len()),
            );
        }
        cy += sec_hdr_h;

        // 4. Modern 2-Column Tool Cards Grid (~86 lpx tall cards)
        let card_w = (inner_w - card_gap * (cols as i32 - 1)) / (cols as i32);
        let tile_sz = self.px(44);
        let ic_sz = self.px(26).max(18) as u32;
        let open_lbl = i18n::t(MsgKey::Open);
        let open_w =
            (text.measure_width(open_lbl, 11.5, scale, FontRole::UiBold) + self.px(22))
                .max(self.px(64));
        let open_h = self.px(28);

        for (idx, spec) in filtered_tools.iter().enumerate() {
            let col = (idx % cols) as i32;
            let row = (idx / cols) as i32;
            let cx = x0 + col * (card_w + card_gap);
            let card_y = cy + row * (card_h + card_gap);
            let cr = Rect::new(cx, card_y, card_w, card_h);

            if cr.y + cr.h <= r.y || cr.y >= r.y + r.h {
                continue;
            }

            let card_act = HitAction::SelectNode(spec.id.to_string());
            let btn_act = if spec.external_open {
                HitAction::OpenTool(spec.id.to_string())
            } else {
                HitAction::SelectNode(spec.id.to_string())
            };
            let btn_enabled = !spec.external_open
                || snapins::app_info(spec.id)
                    .map(|i| !matches!(i.state, "missing" | "not_installed"))
                    .unwrap_or(false);

            let card_hov = self.is_hovered(&card_act);
            let btn_hov = btn_enabled && self.is_hovered(&btn_act);

            pal.draw_elevated_card(
                surf,
                cr.x,
                cr.y,
                cr.w,
                cr.h,
                pal.tok.r_card,
                scale,
                if card_hov || btn_hov {
                    pal.card_hover
                } else {
                    pal.card
                },
                if card_hov || btn_hov {
                    pal.accent_border
                } else {
                    pal.hairline
                },
            );

            // Crisp icon tile on left
            let tile_x = cr.x + self.px(14);
            let tile_y = cr.y + (cr.h - tile_sz) / 2;
            draw_modern::draw_card(
                surf,
                tile_x,
                tile_y,
                tile_sz,
                tile_sz,
                pal.tile_rad(tile_sz, tile_sz, scale),
                pal.accent_soft,
                pal.accent_border,
                line_px,
            );
            let pix = icons.get(spec.icon, ic_sz, &pal, !btn_enabled);
            surf.blit_icon(
                tile_x + (tile_sz - ic_sz as i32) / 2,
                tile_y + (tile_sz - ic_sz as i32) / 2,
                pix,
            );

            // Sleek accent "Open" pill button on right
            let btn_r = Rect::new(
                cr.x + cr.w - self.px(14) - open_w,
                cr.y + (cr.h - open_h) / 2,
                open_w,
                open_h,
            );
            let btn_fill = if !btn_enabled {
                pal.pill_bg
            } else if btn_hov {
                pal.accent_hover()
            } else {
                pal.accent
            };
            let btn_fg = if btn_enabled {
                pal.ink_on(btn_fill)
            } else {
                pal.disabled_text
            };
            draw_modern::draw_pill(
                surf,
                btn_r.x,
                btn_r.y,
                btn_r.w,
                btn_r.h,
                pal.pill_rad(btn_r.w, btn_r.h, scale),
                btn_fill,
                None,
            );
            let otw = text.measure_width(open_lbl, 11.5, scale, FontRole::UiBold);
            let ob_by = text.optical_baseline_y(btn_r.y, btn_r.h, 11.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                btn_r.x + (btn_r.w - otw) / 2,
                ob_by,
                btn_r.x + btn_r.w - self.px(4),
                open_lbl,
                11.5,
                scale,
                FontRole::UiBold,
                btn_fg,
            );

            // Center title + wrapped 2-line description
            let tx = tile_x + tile_sz + self.px(12);
            let text_w = (btn_r.x - self.px(12) - tx).max(self.px(60));
            let card_title = i18n::tr_dyn(spec.title);
            let card_desc = i18n::tr_dyn(spec.short_desc);
            surf.draw_text(
                text,
                tx,
                cr.y + self.px(29),
                tx + text_w,
                card_title.as_ref(),
                13.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            draw_wrapped_lines(
                surf,
                text,
                tx,
                cr.y + self.px(36),
                text_w,
                card_desc.as_ref(),
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
                2,
            );

            // Register button BEFORE card so clicking Open triggers Open directly
            if btn_enabled {
                self.hit_targets.push((btn_act, btn_r));
            }
            self.hit_targets.push((card_act, cr));
        }

        self.render_content_scrollbar(surf, r, total_h);
    }

    // -------------------------------------------------------------------------
    // View B: Shared Folders (Pill Tab Switcher + Modern Table + Manage Sharing)
    // -------------------------------------------------------------------------
    fn render_shares_view(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut MmcIcons,
        r: Rect,
        snap: &str,
    ) {
        let pal = self.pal;
        let scale = self.scale;
        let pad_x = self.px(24);
        let pad_y = self.px(20);
        let x0 = r.x + pad_x;
        let inner_w = (r.w - pad_x * 2).max(self.px(240));
        let mut cy = r.y + pad_y;

        self.content_max_scroll = 0;
        self.content_scroll = 0;

        // Header row: Title + Status pill + Manage Sharing button
        let title = i18n::tr("Shared Folders");
        let title_w = text.measure_width(title, 19.0, scale, FontRole::UiBold);

        let installed = snapins::sharing_installed();
        let (st_lbl, st_bg, st_fg) = if !installed {
            (i18n::tr("Not installed"), pal.badge_muted_bg, pal.badge_muted_fg)
        } else if let Some(ref sh) = self.shares_snap {
            if sh.running {
                (i18n::tr("smbd active"), pal.badge_ok_bg, pal.badge_ok_fg)
            } else {
                (i18n::tr("smbd stopped"), pal.badge_warn_bg, pal.badge_warn_fg)
            }
        } else {
            (i18n::tr("Checking..."), pal.badge_info_bg, pal.badge_info_fg)
        };
        let sw = text.measure_width(st_lbl, 10.5, scale, FontRole::UiBold) + self.px(16);
        let sh_h = self.px(20);
        let btn_lbl = i18n::tr("Manage Sharing");
        let btn_w = text.measure_width(btn_lbl, 12.0, scale, FontRole::UiBold) + self.px(26);
        let btn_h = self.px(32);

        let left_end = x0 + title_w + self.px(12) + sw;
        let wrap_hdr = left_end + self.px(12) > x0 + inner_w - btn_w;

        surf.draw_text(
            text,
            x0,
            cy + self.px(18),
            x0 + inner_w,
            title,
            19.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let st_pill_y = cy + self.px(3);
        draw_modern::draw_pill(
            surf,
            x0 + title_w + self.px(12),
            st_pill_y,
            sw,
            sh_h,
            pal.pill_rad(sw, sh_h, scale),
            st_bg,
            None,
        );
        let st_by = text.optical_baseline_y(st_pill_y, sh_h, 10.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            x0 + title_w + self.px(20),
            st_by,
            x0 + inner_w,
            st_lbl,
            10.5,
            scale,
            FontRole::UiBold,
            st_fg,
        );

        let btn_y = if wrap_hdr { cy + self.px(34) } else { cy - self.px(2) };
        let btn_x = if wrap_hdr { x0 } else { x0 + inner_w - btn_w };
        let btn_r = Rect::new(btn_x, btn_y, btn_w, btn_h);
        let btn_hov = installed && self.is_hovered(&HitAction::ManageSharing);
        draw_modern::draw_pill(
            surf,
            btn_r.x,
            btn_r.y,
            btn_r.w,
            btn_r.h,
            pal.pill_rad(btn_r.w, btn_r.h, scale),
            if !installed {
                pal.pill_bg
            } else if btn_hov {
                pal.accent_hover()
            } else {
                pal.accent
            },
            None,
        );
        let blw = text.measure_width(btn_lbl, 12.0, scale, FontRole::UiBold);
        let btn_by = text.optical_baseline_y(btn_r.y, btn_r.h, 12.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            btn_r.x + (btn_r.w - blw) / 2,
            btn_by,
            btn_r.x + btn_r.w,
            btn_lbl,
            12.0,
            scale,
            FontRole::UiBold,
            if installed {
                pal.ink_on(if btn_hov { pal.accent_hover() } else { pal.accent })
            } else {
                pal.disabled_text
            },
        );
        if installed {
            self.hit_targets.push((HitAction::ManageSharing, btn_r));
        }

        cy += if wrap_hdr { self.px(78) } else { self.px(44) };

        if !installed {
            let ic_title = i18n::tr("Folder Sharing Is Not Installed");
            let ic_badge = i18n::tr("Not Installed");
            let ic_body = i18n::tr(
                "Shared Folders shows network shares, connected clients, and open files. Install nfua-sharing to enable folder sharing on this computer.",
            );
            self.render_info_card(
                surf,
                text,
                icons,
                Rect::new(x0, cy, inner_w.min(self.px(640)), self.px(164)),
                "fsmgmt",
                true,
                ic_title,
                ic_badge,
                pal.badge_muted_bg,
                pal.badge_muted_fg,
                ic_body,
            );
            return;
        }

        // Modern Pill Tab Switcher: Shares | Sessions | Open Files
        let active_tab = match snap {
            "fsmgmt/sessions" => "fsmgmt/sessions",
            "fsmgmt/openfiles" => "fsmgmt/openfiles",
            _ => "fsmgmt/shares",
        };
        let (n_sh, n_se, n_of) = self
            .shares_snap
            .as_ref()
            .map(|s| (s.shares.len(), s.sessions.len(), s.open_files.len()))
            .unwrap_or((0, 0, 0));

        let tabs = [
            ("fsmgmt/shares", format!("{} ({n_sh})", i18n::tr("Shares"))),
            ("fsmgmt/sessions", format!("{} ({n_se})", i18n::tr("Sessions"))),
            ("fsmgmt/openfiles", format!("{} ({n_of})", i18n::tr("Open Files"))),
        ];
        cy = self.render_pill_tabs(surf, text, x0, cy, &tabs, active_tab);
        cy += self.px(14);

        // Modern Data Table
        let table_h = (r.y + r.h - cy - pad_y).max(self.px(120));
        let table_r = Rect::new(x0, cy, inner_w, table_h);
        let weights: &[f32] = match active_tab {
            "fsmgmt/shares" => &[0.20, 0.34, 0.13, 0.10, 0.23],
            "fsmgmt/sessions" => &[0.22, 0.28, 0.18, 0.16, 0.16],
            _ => &[0.42, 0.24, 0.20, 0.14],
        };
        self.render_modern_table(surf, text, icons, table_r, active_tab, weights, false);
    }

    // -------------------------------------------------------------------------
    // View C: Local Users & Groups (Pill Tab Switcher + Badges + Manage Accounts)
    // -------------------------------------------------------------------------
    fn render_users_view(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut MmcIcons,
        r: Rect,
        snap: &str,
    ) {
        let pal = self.pal;
        let scale = self.scale;
        let line_px = self.px(1).max(1);
        let pad_x = self.px(24);
        let pad_y = self.px(20);
        let x0 = r.x + pad_x;
        let inner_w = (r.w - pad_x * 2).max(self.px(240));
        let mut cy = r.y + pad_y;

        self.content_max_scroll = 0;
        self.content_scroll = 0;

        // Header row
        let title = i18n::tr("Local Users & Groups");
        let title_w = text.measure_width(title, 19.0, scale, FontRole::UiBold);
        let ro_lbl = i18n::tr("Read-only");
        let row_w = text.measure_width(ro_lbl, 10.5, scale, FontRole::UiBold) + self.px(16);
        let ro_h = self.px(20);

        let btn_h = self.px(32);
        let mg_lbl = i18n::tr("Manage Accounts");
        let mg_w = text.measure_width(mg_lbl, 12.0, scale, FontRole::UiBold) + self.px(26);
        let props_on = self.current_account().is_some();
        let pr_lbl = i18n::t(MsgKey::Properties);
        let pr_w = if props_on {
            text.measure_width(pr_lbl, 12.0, scale, FontRole::UiRegular) + self.px(22)
        } else {
            0
        };
        let btns_total_w = mg_w + if props_on { pr_w + self.px(8) } else { 0 };
        let wrap_hdr = x0 + title_w + self.px(12) + row_w + self.px(12) > x0 + inner_w - btns_total_w;

        surf.draw_text(
            text,
            x0,
            cy + self.px(18),
            x0 + inner_w,
            title,
            19.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let ro_pill_y = cy + self.px(3);
        draw_modern::draw_pill(
            surf,
            x0 + title_w + self.px(12),
            ro_pill_y,
            row_w,
            ro_h,
            pal.pill_rad(row_w, ro_h, scale),
            pal.badge_muted_bg,
            None,
        );
        let ro_by = text.optical_baseline_y(ro_pill_y, ro_h, 10.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            x0 + title_w + self.px(20),
            ro_by,
            x0 + inner_w,
            ro_lbl,
            10.5,
            scale,
            FontRole::UiBold,
            pal.badge_muted_fg,
        );

        let btn_y = if wrap_hdr { cy + self.px(34) } else { cy - self.px(2) };
        let mg_x = if wrap_hdr {
            x0 + if props_on { pr_w + self.px(8) } else { 0 }
        } else {
            x0 + inner_w - mg_w
        };
        let mg_r = Rect::new(mg_x, btn_y, mg_w, btn_h);
        let mg_hov = self.is_hovered(&HitAction::ManageAccounts);
        draw_modern::draw_pill(
            surf,
            mg_r.x,
            mg_r.y,
            mg_r.w,
            mg_r.h,
            pal.pill_rad(mg_r.w, mg_r.h, scale),
            if mg_hov { pal.accent_hover() } else { pal.accent },
            None,
        );
        let mlw = text.measure_width(mg_lbl, 12.0, scale, FontRole::UiBold);
        let mg_by = text.optical_baseline_y(mg_r.y, mg_r.h, 12.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            mg_r.x + (mg_r.w - mlw) / 2,
            mg_by,
            mg_r.x + mg_r.w,
            mg_lbl,
            12.0,
            scale,
            FontRole::UiBold,
            pal.ink_on(if mg_hov { pal.accent_hover() } else { pal.accent }),
        );
        self.hit_targets.push((HitAction::ManageAccounts, mg_r));

        if props_on {
            let pr_x = if wrap_hdr { x0 } else { mg_r.x - self.px(8) - pr_w };
            let pr_r = Rect::new(pr_x, btn_y, pr_w, btn_h);
            let pr_hov = self.is_hovered(&HitAction::OpenProperties);
            draw_modern::draw_pill(
                surf,
                pr_r.x,
                pr_r.y,
                pr_r.w,
                pr_r.h,
                pal.pill_rad(pr_r.w, pr_r.h, scale),
                if pr_hov { pal.button_hover } else { pal.card },
                Some((pal.hairline, line_px)),
            );
            let plw = text.measure_width(pr_lbl, 12.0, scale, FontRole::UiRegular);
            let pr_by = text.optical_baseline_y(pr_r.y, pr_r.h, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                pr_r.x + (pr_r.w - plw) / 2,
                pr_by,
                pr_r.x + pr_r.w,
                pr_lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            self.hit_targets.push((HitAction::OpenProperties, pr_r));
        }

        cy += if wrap_hdr { self.px(78) } else { self.px(44) };

        let active_tab = if snap == "lusrmgr/groups" {
            "lusrmgr/groups"
        } else {
            "lusrmgr/users"
        };
        let (n_u, n_g) = self
            .users_snap
            .as_ref()
            .map(|u| (u.accounts.len(), u.groups.len()))
            .unwrap_or((0, 0));
        let tabs = [
            ("lusrmgr/users", format!("{} ({n_u})", i18n::tr("Users"))),
            ("lusrmgr/groups", format!("{} ({n_g})", i18n::tr("Groups"))),
        ];
        cy = self.render_pill_tabs(surf, text, x0, cy, &tabs, active_tab);
        cy += self.px(14);

        let table_h = (r.y + r.h - cy - pad_y).max(self.px(120));
        let table_r = Rect::new(x0, cy, inner_w, table_h);
        let weights: &[f32] = if active_tab == "lusrmgr/users" {
            &[0.20, 0.20, 0.30, 0.09, 0.21]
        } else {
            &[0.24, 0.10, 0.18, 0.48]
        };
        self.render_modern_table(
            surf,
            text,
            icons,
            table_r,
            active_tab,
            weights,
            active_tab == "lusrmgr/users",
        );
    }

    // -------------------------------------------------------------------------
    // View D: Performance Telemetry
    // -------------------------------------------------------------------------
    fn render_perf_view(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        _icons: &mut MmcIcons,
        r: Rect,
    ) {
        let pal = self.pal;
        let scale = self.scale;
        let line_px = self.px(1).max(1);
        let pad_x = self.px(24);
        let pad_y = self.px(20);
        let sb_w = self.px(8);
        let x0 = r.x + pad_x;
        let inner_w = (r.w - pad_x * 2 - sb_w).max(self.px(240));

        let en = i18n::current_locale() == "en";
        let cols = if inner_w >= self.px(520) { 2 } else { 1 };
        let gap = self.px(12);
        let tele_h = self.px(122);
        let tele_rows = if cols == 2 { 2 } else { 4 };
        let title = i18n::tr("Performance");
        let tw = text.measure_width(title, 19.0, scale, FontRole::UiBold);
        let up_pill = self.perf.uptime_s.map(|up| {
            let uh = perf::fmt_uptime_human(up);
            if en {
                format!("Up {uh}")
            } else {
                format!("{}: {uh}", i18n::tr("Up time"))
            }
        });
        let uw = up_pill
            .as_deref()
            .map(|s| text.measure_width(s, 10.5, scale, FontRole::UiBold) + self.px(16))
            .unwrap_or(0);
        let btn_lbl = i18n::tr("Open Task Manager");
        let btn_w = text.measure_width(btn_lbl, 12.0, scale, FontRole::UiBold) + self.px(26);
        let wrap_hdr = x0 + tw + (if uw > 0 { self.px(12) + uw } else { 0 }) + self.px(12)
            > x0 + inner_w - btn_w;

        let header_h = if wrap_hdr { self.px(82) } else { self.px(48) };
        let tele_block_h = tele_rows * tele_h + (tele_rows - 1) * gap + self.px(18);
        let counters_card_h = self.px(38) + 7 * self.px(32) + self.px(8);
        let total_h = pad_y + header_h + tele_block_h + counters_card_h + pad_y;

        self.content_max_scroll = (total_h - r.h).max(0);
        self.content_scroll = self.content_scroll.clamp(0, self.content_max_scroll);

        let mut cy = r.y + pad_y - self.content_scroll;

        // Header row: Performance + Uptime pill + Open Task Manager accent button
        surf.draw_text(
            text,
            x0,
            cy + self.px(18),
            x0 + inner_w,
            title,
            19.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        if let Some(ref up_lbl) = up_pill {
            let uh = self.px(20);
            let up_y = cy + self.px(3);
            draw_modern::draw_pill(
                surf,
                x0 + tw + self.px(12),
                up_y,
                uw,
                uh,
                pal.pill_rad(uw, uh, scale),
                pal.badge_info_bg,
                None,
            );
            let up_by = text.optical_baseline_y(up_y, uh, 10.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                x0 + tw + self.px(20),
                up_by,
                x0 + inner_w,
                up_lbl,
                10.5,
                scale,
                FontRole::UiBold,
                pal.badge_info_fg,
            );
        }

        let btn_h = self.px(32);
        let btn_y = if wrap_hdr { cy + self.px(34) } else { cy - self.px(2) };
        let btn_x = if wrap_hdr { x0 } else { x0 + inner_w - btn_w };
        let btn_r = Rect::new(btn_x, btn_y, btn_w, btn_h);
        let btn_hov = self.is_hovered(&HitAction::OpenTaskMgr);
        draw_modern::draw_pill(
            surf,
            btn_r.x,
            btn_r.y,
            btn_r.w,
            btn_r.h,
            pal.pill_rad(btn_r.w, btn_r.h, scale),
            if btn_hov { pal.accent_hover() } else { pal.accent },
            None,
        );
        let blw = text.measure_width(btn_lbl, 12.0, scale, FontRole::UiBold);
        let btn_by = text.optical_baseline_y(btn_r.y, btn_r.h, 12.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            btn_r.x + (btn_r.w - blw) / 2,
            btn_by,
            btn_r.x + btn_r.w,
            btn_lbl,
            12.0,
            scale,
            FontRole::UiBold,
            pal.ink_on(if btn_hov { pal.accent_hover() } else { pal.accent }),
        );
        self.hit_targets.push((HitAction::OpenTaskMgr, btn_r));

        cy += header_h;

        // 2x2 Telemetry Cards (CPU, Memory, Disk, Network & Swap)
        let cw = (inner_w - gap * (cols - 1)) / cols;
        let cpu_p = self.perf.cpu_pct.unwrap_or(0.0);
        let mem_p = self.perf.mem_pct.unwrap_or(0.0);
        let disk_p = self.perf.disk_pct.unwrap_or(0.0);
        let swap_p = self.perf.swap_pct.unwrap_or(0.0);

        let card_pos = |i: i32| -> Rect {
            let col = i % cols;
            let row = i / cols;
            Rect::new(x0 + col * (cw + gap), cy + row * (tele_h + gap), cw, tele_h)
        };

        // Card 0: Processor
        let c0 = card_pos(0);
        if c0.y + c0.h > r.y && c0.y < r.y + r.h {
            pal.draw_elevated_card(
                surf,
                c0.x,
                c0.y,
                c0.w,
                c0.h,
                pal.tok.r_card,
                scale,
                pal.card,
                pal.hairline,
            );
            let ix = c0.x + self.px(16);
            let iw = c0.w - self.px(32);
            let hdr_proc = i18n::tr("Processor").to_uppercase();
            surf.draw_text(
                text,
                ix,
                c0.y + self.px(22),
                ix + iw,
                &hdr_proc,
                10.0,
                scale,
                FontRole::UiBold,
                pal.text_muted,
            );
            let val_s = self
                .perf
                .cpu_pct
                .map(|v| format!("{v:.1}%"))
                .unwrap_or_else(|| "—".to_string());
            let col_cpu = load_color(cpu_p, &pal);
            surf.draw_text(
                text,
                ix,
                c0.y + self.px(50),
                ix + iw,
                &val_s,
                21.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let sub_s = self
                .perf
                .procs
                .map(|p| {
                    let n = perf::fmt_thousands(p as u64);
                    if en {
                        format!("{n} active processes")
                    } else {
                        format!("{n} {}", i18n::tr("Processes").to_lowercase())
                    }
                })
                .unwrap_or_default();
            surf.draw_text(
                text,
                ix,
                c0.y + self.px(69),
                ix + iw,
                &sub_s,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            if self.perf.cpu_history.len() >= 2 {
                let sp_w = (iw / 2).min(self.px(130));
                draw_modern::draw_sparkline(
                    surf,
                    ix + iw - sp_w,
                    c0.y + self.px(18),
                    sp_w,
                    self.px(48),
                    &self.perf.cpu_history,
                    100.0,
                    col_cpu,
                    0.16,
                    self.px(2).max(1),
                );
            }
            let pb_h = self.px(6).max(4);
            draw_modern::draw_progress_bar(
                surf,
                ix,
                c0.y + c0.h - self.px(18),
                iw,
                pb_h,
                pal.pill_rad(iw, pb_h, scale),
                cpu_p,
                pal.track,
                col_cpu,
            );
        }

        // Card 1: Memory
        let c1 = card_pos(1);
        if c1.y + c1.h > r.y && c1.y < r.y + r.h {
            pal.draw_elevated_card(
                surf,
                c1.x,
                c1.y,
                c1.w,
                c1.h,
                pal.tok.r_card,
                scale,
                pal.card,
                pal.hairline,
            );
            let ix = c1.x + self.px(16);
            let iw = c1.w - self.px(32);
            let hdr_mem = i18n::tr("Memory").to_uppercase();
            surf.draw_text(
                text,
                ix,
                c1.y + self.px(22),
                ix + iw,
                &hdr_mem,
                10.0,
                scale,
                FontRole::UiBold,
                pal.text_muted,
            );
            let col_mem = load_color(mem_p, &pal);
            let free_w = if en {
                "free".to_string()
            } else {
                i18n::tr("Free").to_lowercase()
            };
            let (m_big, m_sub) = if let Some((used, tot)) = self.perf.mem_used_gb() {
                (
                    format!("{mem_p:.1}%"),
                    format!("{used:.1} / {tot:.1} GB ({:.1} GB {free_w})", (tot - used).max(0.0)),
                )
            } else {
                ("—".to_string(), String::new())
            };
            surf.draw_text(
                text,
                ix,
                c1.y + self.px(50),
                ix + iw,
                &m_big,
                21.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            surf.draw_text(
                text,
                ix,
                c1.y + self.px(69),
                ix + iw,
                &m_sub,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            if self.perf.mem_history.len() >= 2 {
                let sp_w = (iw / 2).min(self.px(130));
                draw_modern::draw_sparkline(
                    surf,
                    ix + iw - sp_w,
                    c1.y + self.px(18),
                    sp_w,
                    self.px(48),
                    &self.perf.mem_history,
                    100.0,
                    col_mem,
                    0.16,
                    self.px(2).max(1),
                );
            }
            let pb_h = self.px(6).max(4);
            draw_modern::draw_progress_bar(
                surf,
                ix,
                c1.y + c1.h - self.px(18),
                iw,
                pb_h,
                pal.pill_rad(iw, pb_h, scale),
                mem_p,
                pal.track,
                col_mem,
            );
        }

        // Card 2: Disk & Storage
        let c2 = card_pos(2);
        if c2.y + c2.h > r.y && c2.y < r.y + r.h {
            pal.draw_elevated_card(
                surf,
                c2.x,
                c2.y,
                c2.w,
                c2.h,
                pal.tok.r_card,
                scale,
                pal.card,
                pal.hairline,
            );
            let ix = c2.x + self.px(16);
            let iw = c2.w - self.px(32);
            let hdr_disk = i18n::tr("STORAGE & DISK I/O");
            surf.draw_text(
                text,
                ix,
                c2.y + self.px(22),
                ix + iw,
                hdr_disk,
                10.0,
                scale,
                FontRole::UiBold,
                pal.text_muted,
            );
            let d_big = match (self.perf.disk_used_gb, self.perf.disk_total_gb) {
                (Some(u), Some(t)) => format!("{u:.0} / {t:.0} GB"),
                _ => "—".to_string(),
            };
            let d_io = match (self.perf.disk_read_kbs, self.perf.disk_write_kbs) {
                (Some(rd), Some(wr)) => {
                    if en {
                        format!(
                            "Root {disk_p:.0}% · R {} · W {}",
                            perf::fmt_rate_kbs(rd),
                            perf::fmt_rate_kbs(wr)
                        )
                    } else {
                        format!(
                            "/ {disk_p:.0}% · {} · {}",
                            perf::fmt_rate_kbs(rd),
                            perf::fmt_rate_kbs(wr)
                        )
                    }
                }
                _ => {
                    if en {
                        format!("Root filesystem {disk_p:.0}% used")
                    } else {
                        format!("/ — {disk_p:.0}% {}", i18n::tr("Used").to_lowercase())
                    }
                }
            };
            surf.draw_text(
                text,
                ix,
                c2.y + self.px(50),
                ix + iw,
                &d_big,
                19.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            surf.draw_text(
                text,
                ix,
                c2.y + self.px(70),
                ix + iw,
                &d_io,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            let pb_h = self.px(6).max(4);
            draw_modern::draw_progress_bar(
                surf,
                ix,
                c2.y + c2.h - self.px(18),
                iw,
                pb_h,
                pal.pill_rad(iw, pb_h, scale),
                disk_p,
                pal.track,
                load_color(disk_p, &pal),
            );
        }

        // Card 3: Network & Paging
        let c3 = card_pos(3);
        if c3.y + c3.h > r.y && c3.y < r.y + r.h {
            pal.draw_elevated_card(
                surf,
                c3.x,
                c3.y,
                c3.w,
                c3.h,
                pal.tok.r_card,
                scale,
                pal.card,
                pal.hairline,
            );
            let ix = c3.x + self.px(16);
            let iw = c3.w - self.px(32);
            let hdr_net = i18n::tr("NETWORK & PAGING");
            surf.draw_text(
                text,
                ix,
                c3.y + self.px(22),
                ix + iw,
                hdr_net,
                10.0,
                scale,
                FontRole::UiBold,
                pal.text_muted,
            );
            let net_big = match (self.perf.net_rx_kbs, self.perf.net_tx_kbs) {
                (Some(rx), Some(tx)) => {
                    format!("↓ {}  ↑ {}", perf::fmt_rate_kbs(rx), perf::fmt_rate_kbs(tx))
                }
                _ => i18n::tr("Sampling...").to_owned(),
            };
            let swap_sub = if en {
                format!("Swap / Paging usage: {swap_p:.1}%")
            } else {
                format!("{}: {swap_p:.1}%", i18n::tr("Swap"))
            };
            surf.draw_text(
                text,
                ix,
                c3.y + self.px(50),
                ix + iw,
                &net_big,
                16.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            surf.draw_text(
                text,
                ix,
                c3.y + self.px(70),
                ix + iw,
                &swap_sub,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            let pb_h = self.px(6).max(4);
            draw_modern::draw_progress_bar(
                surf,
                ix,
                c3.y + c3.h - self.px(18),
                iw,
                pb_h,
                pal.pill_rad(iw, pb_h, scale),
                swap_p,
                pal.track,
                pal.blue,
            );
        }

        cy += tele_block_h;

        // System Counters Table Card
        let cc_r = Rect::new(x0, cy, inner_w, counters_card_h);
        if cc_r.y + cc_r.h > r.y && cc_r.y < r.y + r.h {
            pal.draw_elevated_card(
                surf,
                cc_r.x,
                cc_r.y,
                cc_r.w,
                cc_r.h,
                pal.tok.r_card,
                scale,
                pal.card,
                pal.hairline,
            );
            let hdr_h = self.px(36);
            surf.fill_rect(cc_r.x + line_px, cc_r.y + hdr_h, cc_r.w - line_px * 2, line_px, pal.divider);
            let hdr_cnt = i18n::tr("System Counters");
            surf.draw_text(
                text,
                cc_r.x + self.px(16),
                cc_r.y + self.px(23),
                cc_r.x + cc_r.w - self.px(16),
                hdr_cnt,
                12.5,
                scale,
                FontRole::UiBold,
                pal.text,
            );

            let row_h = self.px(32);
            let mut ry = cc_r.y + hdr_h + self.px(2);
            for (i, (cname, cval)) in self.perf.rows().into_iter().enumerate() {
                let rr = Rect::new(cc_r.x + self.px(6), ry, cc_r.w - self.px(12), row_h);
                let act = HitAction::PerfRow(i);
                let sel = self.perf_selected == Some(i);
                let hov = self.is_hovered(&act);
                let rr_rad = pal.rad(6, rr.w, rr.h, scale);
                if sel {
                    draw_modern::fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, rr_rad, pal.nav_active);
                    let bar_w = self.px(3).max(2);
                    let bar_r = if pal.ui_style == UiStyle::Classic { 0 } else { bar_w / 2 };
                    draw_modern::fill_rounded_rect(
                        surf,
                        rr.x + self.px(2),
                        rr.y + self.px(5),
                        bar_w,
                        (rr.h - self.px(10)).max(4),
                        bar_r,
                        pal.accent,
                    );
                } else if hov {
                    draw_modern::fill_rounded_rect(
                        surf,
                        rr.x,
                        rr.y,
                        rr.w,
                        rr.h,
                        rr_rad,
                        pal.table_row_hover,
                    );
                } else if i % 2 == 1 {
                    draw_modern::fill_rounded_rect(
                        surf,
                        rr.x,
                        rr.y,
                        rr.w,
                        rr.h,
                        rr_rad,
                        pal.row_alt,
                    );
                }
                let by = rr.y + (rr.h + self.px(9)) / 2;
                let cname_loc = i18n::tr(cname);
                let vw = text.measure_width(&cval, 12.0, scale, FontRole::Mono);
                surf.draw_text(
                    text,
                    rr.x + self.px(10),
                    by,
                    (rr.x + rr.w - vw - self.px(22)).max(rr.x + self.px(80)),
                    cname_loc,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                surf.draw_text(
                    text,
                    (rr.x + rr.w - self.px(12) - vw).max(rr.x + self.px(10)),
                    by,
                    rr.x + rr.w - self.px(10),
                    &cval,
                    12.0,
                    scale,
                    FontRole::Mono,
                    pal.text_dim,
                );
                self.hit_targets.push((act, rr));
                ry += row_h;
            }
        }

        self.render_content_scrollbar(surf, r, total_h);
    }

    // -------------------------------------------------------------------------
    // View E: Hosted Tool Launch Card (Task Scheduler, Event Viewer, Device Mgr, System Info, Disk Mgmt, Services)
    // -------------------------------------------------------------------------
    fn render_hosted_tool_view(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut MmcIcons,
        r: Rect,
        snap: &str,
    ) {
        let pal = self.pal;
        let scale = self.scale;
        let line_px = self.px(1).max(1);
        let sharp = pal.ui_style == UiStyle::Classic;
        let pad_x = self.px(28);
        let pad_y = self.px(24);
        self.content_max_scroll = 0;
        self.content_scroll = 0;

        let en = i18n::current_locale() == "en";
        let node = snapins::node_by_id(snap);
        let icon_name = node.map(|n| n.icon).unwrap_or("folder");
        let title = node
            .map(|n| i18n::tr_dyn(n.name).into_owned())
            .unwrap_or_else(|| snap.to_string());
        let (summary_raw, bullets_raw) = tool_highlights(snap);
        let summary = i18n::tr_dyn(summary_raw);
        let bullets: Vec<String> = bullets_raw
            .iter()
            .map(|b| i18n::tr_dyn(b).into_owned())
            .collect();

        let info = snapins::app_info(snap);
        let host_st = self.hosts.get(snap).map(|h| h.state);

        let (status_lbl, mode_lbl, st_bg, st_fg, can_open, can_restart, disabled_icon, custom_msg) =
            if let Some(ref inf) = info {
                match inf.state {
                    "missing" => (
                        i18n::tr("Not Installed"),
                        i18n::tr("Missing Binary"),
                        pal.badge_muted_bg,
                        pal.badge_muted_fg,
                        false,
                        false,
                        true,
                        Some(if en {
                            format!(
                                "{} was not found on this system. Install the corresponding NFUA applet to launch it here.",
                                inf.title
                            )
                        } else {
                            format!(
                                "{}: {}",
                                i18n::tr_dyn(inf.title),
                                i18n::tr("Not found")
                            )
                        }),
                    ),
                    "embed" => match host_st {
                        Some(HostState::Starting) => (
                            i18n::tr("Starting..."),
                            i18n::tr("Embedded Snap-In"),
                            pal.badge_info_bg,
                            pal.badge_info_fg,
                            true,
                            false,
                            false,
                            self.host_notices.get(snap).map(|n| n.text.clone()),
                        ),
                        Some(HostState::Ended | HostState::Failed) => (
                            i18n::tr("Stopped"),
                            i18n::tr("Embedded Snap-In"),
                            pal.badge_warn_bg,
                            pal.badge_warn_fg,
                            true,
                            true,
                            false,
                            self.host_notices.get(snap).map(|n| n.text.clone()),
                        ),
                        _ => (
                            i18n::tr("Ready · Native App"),
                            i18n::tr("Embedded Snap-In"),
                            pal.badge_ok_bg,
                            pal.badge_ok_fg,
                            true,
                            false,
                            false,
                            None,
                        ),
                    },
                    _ => (
                        i18n::tr("Ready · Native App"),
                        i18n::tr("Own Window"),
                        pal.badge_ok_bg,
                        pal.badge_ok_fg,
                        true,
                        false,
                        false,
                        None,
                    ),
                }
            } else {
                (
                    i18n::tr("Unavailable"),
                    i18n::tr("Not Installed"),
                    pal.badge_muted_bg,
                    pal.badge_muted_fg,
                    false,
                    false,
                    true,
                    None,
                )
            };

        let card_w = (r.w - pad_x * 2).min(self.px(700)).max(self.px(280));
        let card_x = r.x + pad_x;
        let card_y = r.y + pad_y;
        let extra_notice = if custom_msg.is_some() { 34 } else { 0 };
        let card_h = self
            .px(324 + (bullets.len() as i32) * 26 + extra_notice)
            .min(r.h - pad_y * 2)
            .max(self.px(260));
        let cr = Rect::new(card_x, card_y, card_w, card_h);
        let card_r = pal.card_rad(cr.w, cr.h, scale);

        pal.draw_elevated_card(
            surf,
            cr.x,
            cr.y,
            cr.w,
            cr.h,
            pal.tok.r_card,
            scale,
            pal.card,
            pal.hairline,
        );

        // Elevated top header band inside the host/launch card
        let hdr_band_h = self.px(92).min(cr.h / 2);
        let band_fill_h = (hdr_band_h + card_r).min(cr.h - line_px);
        draw_modern::fill_rounded_rect(
            surf,
            cr.x + line_px,
            cr.y + line_px,
            (cr.w - line_px * 2).max(1),
            band_fill_h.max(1),
            (card_r - line_px).max(0),
            pal.table_head,
        );
        let below_band_y = cr.y + hdr_band_h;
        let restore_h = (cr.y + line_px + band_fill_h - below_band_y).max(0);
        if restore_h > 0 {
            surf.fill_rect(
                cr.x + line_px,
                below_band_y,
                (cr.w - line_px * 2).max(1),
                restore_h,
                pal.card,
            );
        }
        surf.fill_rect(
            cr.x + line_px,
            below_band_y - line_px,
            (cr.w - line_px * 2).max(1),
            line_px,
            pal.hairline,
        );

        let ix = cr.x + self.px(24);
        let iw = cr.w - self.px(48);

        // Header row: 56x56 accent-tinted icon tile + Title + Status pill + Mode pill
        let tile_sz = self.px(56);
        let tile_y = cr.y + (hdr_band_h - tile_sz) / 2;
        draw_modern::draw_card(
            surf,
            ix,
            tile_y,
            tile_sz,
            tile_sz,
            pal.tile_rad(tile_sz, tile_sz, scale),
            pal.accent_soft,
            pal.accent_border,
            line_px,
        );
        let ic_sz = self.px(32).max(22) as u32;
        let pix = icons.get(icon_name, ic_sz, &pal, disabled_icon);
        surf.blit_icon(
            ix + (tile_sz - ic_sz as i32) / 2,
            tile_y + (tile_sz - ic_sz as i32) / 2,
            pix,
        );

        let tx = ix + tile_sz + self.px(16);
        let tw_avail = (ix + iw - tx).max(self.px(80));
        surf.draw_text(
            text,
            tx,
            tile_y + self.px(22),
            tx + tw_avail,
            &title,
            19.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );

        let sw = text.measure_width(status_lbl, 10.5, scale, FontRole::UiBold) + self.px(16);
        let sh = self.px(20);
        let pill_y = tile_y + self.px(32);
        draw_modern::draw_pill(
            surf,
            tx,
            pill_y,
            sw,
            sh,
            pal.pill_rad(sw, sh, scale),
            st_bg,
            None,
        );
        let st_by = text.optical_baseline_y(pill_y, sh, 10.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            tx + self.px(8),
            st_by,
            tx + tw_avail,
            status_lbl,
            10.5,
            scale,
            FontRole::UiBold,
            st_fg,
        );

        let mw = text.measure_width(mode_lbl, 10.5, scale, FontRole::UiRegular) + self.px(14);
        let mx = tx + sw + self.px(8);
        if mx + mw <= ix + iw {
            draw_modern::draw_pill(
                surf,
                mx,
                pill_y,
                mw,
                sh,
                pal.pill_rad(mw, sh, scale),
                pal.card,
                Some((pal.hairline, line_px)),
            );
            let md_by = text.optical_baseline_y(pill_y, sh, 10.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                mx + self.px(7),
                md_by,
                ix + iw,
                mode_lbl,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }

        let mut cy = below_band_y + self.px(18);
        let footer_top = cr.y + cr.h - self.px(64);

        // Description summary
        cy = draw_wrapped_lines(
            surf,
            text,
            ix,
            cy,
            iw,
            summary.as_ref(),
            13.0,
            scale,
            FontRole::UiRegular,
            pal.text,
            3,
        );

        // Optional status / notice callout banner (Starting / Stopped / Missing)
        if let Some(ref msg) = custom_msg {
            cy += self.px(8);
            let note_h = self.px(32);
            if cy + note_h < footer_top - self.px(10) {
                draw_modern::draw_card(
                    surf,
                    ix,
                    cy,
                    iw,
                    note_h,
                    pal.tile_rad(iw, note_h, scale),
                    st_bg,
                    pal.hairline,
                    line_px,
                );
                surf.draw_text(
                    text,
                    ix + self.px(12),
                    cy + (note_h + self.px(8)) / 2,
                    ix + iw - self.px(10),
                    msg,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    st_fg,
                );
                cy += note_h;
            }
        }
        cy += self.px(14);

        // Modern "CAPABILITIES" section header + hairline rule
        if cy + self.px(24) < footer_top {
            let cap_lbl = if en {
                "CAPABILITIES".to_string()
            } else {
                i18n::tr("Details").to_uppercase()
            };
            let clw = text.measure_width(&cap_lbl, 9.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                ix,
                cy + self.px(11),
                ix + iw,
                &cap_lbl,
                9.5,
                scale,
                FontRole::UiBold,
                pal.text_muted,
            );
            let r_x = ix + clw + self.px(8);
            let r_w = ix + iw - r_x;
            if r_w > self.px(16) {
                surf.fill_rect(r_x, cy + self.px(7), r_w, line_px, pal.divider);
            }
            cy += self.px(18);
        }

        // Elevated inset capabilities panel
        let cap_avail = (footer_top - cy - self.px(10)).max(0);
        let cap_needed = (bullets.len() as i32) * self.px(24) + self.px(12);
        let cap_box_h = cap_needed.min(cap_avail);
        if cap_box_h >= self.px(32) {
            draw_modern::draw_card(
                surf,
                ix,
                cy,
                iw,
                cap_box_h,
                pal.tile_rad(iw, cap_box_h, scale),
                pal.tok.card2,
                pal.divider,
                line_px,
            );
            let mut by = cy + self.px(8);
            for b in &bullets {
                if by + self.px(22) > cy + cap_box_h {
                    break;
                }
                draw_modern::draw_dot_styled(
                    surf,
                    ix + self.px(14),
                    by + self.px(9),
                    (2.5 * scale).max(2.0),
                    pal.accent,
                    sharp,
                );
                surf.draw_text(
                    text,
                    ix + self.px(26),
                    by + self.px(13),
                    ix + iw - self.px(10),
                    b,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                by += self.px(24);
            }
        }

        // Bottom Footer Divider + Primary/Secondary Action Pill Buttons
        surf.fill_rect(
            cr.x + line_px,
            footer_top,
            (cr.w - line_px * 2).max(1),
            line_px,
            pal.divider,
        );
        let btn_h = self.px(34);
        let btn_y = footer_top + (cr.y + cr.h - footer_top - btn_h) / 2;
        let mut bx = ix;
        if can_open {
            let lbl = display_open_tool_text(node.map(|n| n.name).unwrap_or(snap));
            let bw = text.measure_width(&lbl, 12.5, scale, FontRole::UiBold) + self.px(32);
            let br = Rect::new(bx, btn_y, bw.min(iw), btn_h);
            let act = HitAction::OpenTool(snap.to_string());
            let hov = self.is_hovered(&act);
            let fill = if hov { pal.accent_hover() } else { pal.accent };
            draw_modern::draw_pill(
                surf,
                br.x,
                br.y,
                br.w,
                br.h,
                pal.pill_rad(br.w, br.h, scale),
                fill,
                None,
            );
            let lw = text.measure_width(&lbl, 12.5, scale, FontRole::UiBold);
            let br_by = text.optical_baseline_y(br.y, br.h, 12.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                br.x + (br.w - lw) / 2,
                br_by,
                br.x + br.w - self.px(8),
                &lbl,
                12.5,
                scale,
                FontRole::UiBold,
                pal.ink_on(fill),
            );
            self.hit_targets.push((act, br));
            bx += br.w + self.px(10);
        }

        if can_restart {
            let rlbl = i18n::tr("Restart Embedded");
            let rw = text.measure_width(rlbl, 12.0, scale, FontRole::UiRegular) + self.px(24);
            let rr = Rect::new(bx, btn_y, rw.min((ix + iw - bx).max(self.px(80))), btn_h);
            let ract = HitAction::RestartHost(snap.to_string());
            let rhov = self.is_hovered(&ract);
            draw_modern::draw_pill(
                surf,
                rr.x,
                rr.y,
                rr.w,
                rr.h,
                pal.pill_rad(rr.w, rr.h, scale),
                if rhov { pal.button_hover } else { pal.button },
                Some((if rhov { pal.border_strong } else { pal.hairline }, line_px)),
            );
            let lw = text.measure_width(rlbl, 12.0, scale, FontRole::UiRegular);
            let rr_by = text.optical_baseline_y(rr.y, rr.h, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                rr.x + (rr.w - lw) / 2,
                rr_by,
                rr.x + rr.w - self.px(6),
                rlbl,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            self.hit_targets.push((ract, rr));
        }
    }

    // -------------------------------------------------------------------------
    // Shared Modern Components: Pill Tabs, Modern Table, Info Card, Scrollbar
    // -------------------------------------------------------------------------
    fn render_pill_tabs(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        x0: i32,
        y0: i32,
        tabs: &[(&str, String)],
        active_id: &str,
    ) -> i32 {
        let pal = self.pal;
        let scale = self.scale;
        let line_px = self.px(1).max(1);
        let pad = self.px(3);
        let tab_h = self.px(28);
        let bar_h = tab_h + pad * 2;

        let mut tab_widths = Vec::with_capacity(tabs.len());
        let mut total_w = pad * 2;
        for (_, lbl) in tabs {
            let tw = text.measure_width(lbl, 12.0, scale, FontRole::UiBold) + self.px(24);
            tab_widths.push(tw);
            total_w += tw + self.px(2);
        }
        total_w = total_w.saturating_sub(self.px(2));

        draw_modern::fill_rounded_rect(
            surf,
            x0,
            y0,
            total_w,
            bar_h,
            pal.rad(10, total_w, bar_h, scale),
            pal.pill_bg,
        );
        let mut tx = x0 + pad;
        for ((id, lbl), tw) in tabs.iter().zip(tab_widths) {
            let tr = Rect::new(tx, y0 + pad, tw, tab_h);
            let act = HitAction::SelectNode((*id).to_string());
            let is_act = *id == active_id;
            let is_hov = self.is_hovered(&act);
            let tr_rad = pal.rad(8, tr.w, tr.h, scale);

            if is_act {
                draw_modern::draw_card(
                    surf,
                    tr.x,
                    tr.y,
                    tr.w,
                    tr.h,
                    tr_rad,
                    pal.card,
                    pal.hairline,
                    line_px,
                );
            } else if is_hov {
                draw_modern::fill_rounded_rect(
                    surf,
                    tr.x,
                    tr.y,
                    tr.w,
                    tr.h,
                    tr_rad,
                    pal.nav_hover,
                );
            }
            let role = if is_act {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let lw = text.measure_width(lbl, 12.0, scale, role);
            let tab_by = text.optical_baseline_y(tr.y, tr.h, 12.0, scale, role);
            surf.draw_text(
                text,
                tr.x + (tr.w - lw) / 2,
                tab_by,
                tr.x + tr.w - self.px(4),
                lbl,
                12.0,
                scale,
                role,
                if is_act { pal.text } else { pal.text_dim },
            );
            self.hit_targets.push((act, tr));
            tx += tw + self.px(2);
        }
        y0 + bar_h
    }

    #[allow(clippy::too_many_arguments)]
    fn render_modern_table(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        _icons: &mut MmcIcons,
        r: Rect,
        snap: &str,
        col_weights: &[f32],
        is_users_table: bool,
    ) {
        let pal = self.pal;
        let scale = self.scale;
        let line_px = self.px(1).max(1);
        let card_r = pal.card_rad(r.w, r.h, scale);

        pal.draw_elevated_card(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            pal.tok.r_card,
            scale,
            pal.card,
            pal.hairline,
        );

        let Some(lp) = self.list_pages.get(snap).cloned() else {
            return;
        };

        let head_h = self.px(34);
        let row_h = self.px(36).max(26);
        self.table_row_h = row_h;
        self.table_snap_shown = Some(snap.to_string());

        let body_h = (r.h - head_h - self.px(4)).max(1);
        let vis_rows = (body_h / row_h).max(1) as usize;
        let need_sb = lp.rows.len() > vis_rows;
        let sb_w = if need_sb { self.px(10) } else { 0 };
        let inner_w = (r.w - self.px(2) - sb_w).max(self.px(80));

        // Header strip with rounded/sharp top corners matching card_r
        let hdr_fill_h = (head_h + card_r).min(r.h - line_px);
        draw_modern::fill_rounded_rect(
            surf,
            r.x + line_px,
            r.y + line_px,
            (r.w - line_px * 2).max(1),
            hdr_fill_h.max(1),
            (card_r - line_px).max(0),
            pal.table_head,
        );
        let restore_h = (r.y + line_px + hdr_fill_h - (r.y + head_h)).max(0);
        if restore_h > 0 {
            surf.fill_rect(
                r.x + line_px,
                r.y + head_h,
                (r.w - line_px * 2).max(1),
                restore_h,
                pal.card,
            );
        }
        surf.fill_rect(
            r.x + line_px,
            r.y + head_h - line_px,
            (r.w - line_px * 2).max(1),
            line_px,
            pal.hairline,
        );

        // Compute clamped column pixel widths so columns/pills never bleed over scrollbars/borders
        let usable_w = (inner_w - self.px(24)).max(self.px(48));
        let col_ws = Self::compute_table_col_widths(usable_w, lp.columns.len(), col_weights, scale);
        let mut col_xs = Vec::with_capacity(lp.columns.len());
        let mut cx = r.x + self.px(12);
        for &cw in &col_ws {
            col_xs.push(cx);
            cx += cw;
        }

        let hdr_by = text.optical_baseline_y(r.y, head_h, 11.0, scale, FontRole::UiBold);
        for (i, col_name) in lp.columns.iter().enumerate() {
            if !col_visible(col_ws[i]) {
                continue;
            }
            let hr = Rect::new(col_xs[i], r.y, col_ws[i], head_h);
            let act = HitAction::TableHeader(i);
            let label = if lp.sortable && lp.sort_col == i {
                if lp.sort_asc {
                    format!("{col_name} ↑")
                } else {
                    format!("{col_name} ↓")
                }
            } else {
                col_name.clone()
            };
            let clip_max = (hr.x + hr.w - self.px(6)).max(hr.x + self.px(4));
            let el_lbl = text.elide_right(&label, (clip_max - hr.x - self.px(4)).max(0), 11.0, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                hr.x + self.px(4),
                hdr_by,
                clip_max,
                &el_lbl,
                11.0,
                scale,
                FontRole::UiBold,
                pal.text_muted,
            );
            if lp.sortable {
                self.hit_targets.push((act, hr));
            }
        }

        self.table_body_rect = Rect::new(r.x + line_px, r.y + head_h, inner_w, body_h);
        let scroll_y = lp.scroll_y.min(lp.rows.len().saturating_sub(vis_rows));
        if let Some(lp_mut) = self.list_pages.get_mut(snap) {
            lp_mut.scroll_y = scroll_y;
        }

        let users_ref = self.users_snap.clone();
        let sharp = pal.ui_style == UiStyle::Classic;

        for (vi, row) in lp.rows.iter().skip(scroll_y).take(vis_rows).enumerate() {
            let ry = r.y + head_h + (vi as i32) * row_h;
            let rr = Rect::new(r.x + self.px(4), ry + self.px(1), inner_w - self.px(8), row_h - self.px(2));
            let act = HitAction::TableRow {
                snap: snap.to_string(),
                key: row.key.clone(),
            };
            let is_sel = row.enabled && lp.selected.as_deref() == Some(row.key.as_str());
            let is_hov = row.enabled && self.is_hovered(&act);
            let row_rad = pal.rad(6, rr.w, rr.h, scale);

            if is_sel {
                draw_modern::fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, row_rad, pal.nav_active);
                let bar_w = self.px(3).max(2);
                let bar_r = if sharp { 0 } else { bar_w / 2 };
                draw_modern::fill_rounded_rect(
                    surf,
                    rr.x + self.px(2),
                    rr.y + self.px(5),
                    bar_w,
                    (rr.h - self.px(10)).max(4),
                    bar_r,
                    pal.accent,
                );
            } else if is_hov {
                draw_modern::fill_rounded_rect(
                    surf,
                    rr.x,
                    rr.y,
                    rr.w,
                    rr.h,
                    row_rad,
                    pal.table_row_hover,
                );
            } else if vi % 2 == 1 && row.enabled {
                draw_modern::fill_rounded_rect(
                    surf,
                    rr.x,
                    rr.y,
                    rr.w,
                    rr.h,
                    row_rad,
                    pal.row_alt,
                );
            }

            if vi > 0 {
                surf.fill_rect(
                    r.x + self.px(12),
                    ry,
                    inner_w - self.px(24),
                    line_px,
                    pal.divider,
                );
            }

            let by = ry + (row_h + self.px(9)) / 2;

            // Spanning empty/info note row
            if !row.enabled && row.cols.len() == 1 {
                surf.draw_text(
                    text,
                    r.x + self.px(16),
                    by,
                    r.x + inner_w - self.px(16),
                    &row.cols[0],
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                continue;
            }

            for (ci, cell) in row.cols.iter().enumerate() {
                let Some(&cell_x) = col_xs.get(ci) else {
                    break;
                };
                let cell_w = col_ws[ci];
                if !col_visible(cell_w) {
                    continue;
                }
                let clip_r = (cell_x + cell_w - self.px(8)).max(cell_x + self.px(4));

                // Special badge rendering for Users Role column (ci == 2)
                if is_users_table && ci == 2 {
                    let acct = users_ref.as_ref().and_then(|u| u.account(&row.key));
                    let (badge_txt, bg, fg): (std::borrow::Cow<'_, str>, _, _) =
                        if let Some(a) = acct {
                            if a.admin {
                                (
                                    std::borrow::Cow::Borrowed(i18n::tr("Admin")),
                                    pal.badge_info_bg,
                                    pal.badge_info_fg,
                                )
                            } else if a.kind == "user" {
                                (
                                    std::borrow::Cow::Borrowed(i18n::tr("Standard")),
                                    pal.badge_ok_bg,
                                    pal.badge_ok_fg,
                                )
                            } else {
                                (
                                    std::borrow::Cow::Borrowed(i18n::t(MsgKey::System)),
                                    pal.badge_muted_bg,
                                    pal.badge_muted_fg,
                                )
                            }
                        } else {
                            (
                                std::borrow::Cow::Borrowed(cell.as_str()),
                                pal.badge_muted_bg,
                                pal.badge_muted_fg,
                            )
                        };
                    let bw = text.measure_width(badge_txt.as_ref(), 10.5, scale, FontRole::UiBold)
                        + self.px(14);
                    let bh = self.px(20);
                    let py = ry + (row_h - bh) / 2;
                    let bx = cell_x + self.px(4);
                    if bx + bw <= clip_r {
                        draw_modern::draw_pill(
                            surf,
                            bx,
                            py,
                            bw,
                            bh,
                            pal.pill_rad(bw, bh, scale),
                            bg,
                            None,
                        );
                        let b_by = text.optical_baseline_y(py, bh, 10.5, scale, FontRole::UiBold);
                        surf.draw_text(
                            text,
                            bx + self.px(7),
                            b_by,
                            clip_r,
                            badge_txt.as_ref(),
                            10.5,
                            scale,
                            FontRole::UiBold,
                            fg,
                        );
                    }
                    // Secondary "No login" pill if applicable
                    if let Some(a) = acct {
                        if !a.can_sign_in() {
                            let nl = i18n::tr("No login");
                            let nw = text.measure_width(nl, 10.0, scale, FontRole::UiRegular)
                                + self.px(12);
                            let nx = bx + bw + self.px(6);
                            if nx + nw <= clip_r {
                                draw_modern::draw_pill(
                                    surf,
                                    nx,
                                    py,
                                    nw,
                                    bh,
                                    pal.pill_rad(nw, bh, scale),
                                    pal.badge_warn_bg,
                                    None,
                                );
                                let nl_by = text.optical_baseline_y(py, bh, 10.0, scale, FontRole::UiRegular);
                                surf.draw_text(
                                    text,
                                    nx + self.px(6),
                                    nl_by,
                                    clip_r,
                                    nl,
                                    10.0,
                                    scale,
                                    FontRole::UiRegular,
                                    pal.badge_warn_fg,
                                );
                            }
                        }
                    }
                    continue;
                }

                let role = if ci == 0 {
                    FontRole::UiBold
                } else if (is_users_table && (ci == 3 || ci == 4))
                    || (snap == "lusrmgr/groups" && ci == 1)
                {
                    FontRole::Mono
                } else {
                    FontRole::UiRegular
                };
                let fg = if ci == 0 { pal.text } else { pal.text_dim };
                let row_by = text.optical_baseline_y(ry, row_h, 12.0, scale, role);
                surf.draw_text(
                    text,
                    cell_x + self.px(4),
                    row_by,
                    clip_r,
                    cell,
                    12.0,
                    scale,
                    role,
                    fg,
                );
            }

            if row.enabled {
                self.hit_targets.push((act, rr));
            }
        }

        if need_sb {
            let track_x = r.x + r.w - sb_w + self.px(2);
            let track_y = r.y + head_h + self.px(4);
            let track_w = (sb_w - self.px(4)).max(4);
            let track_h = (body_h - self.px(8)).max(16);
            let min_hit_w = self.px(16).max(track_w);
            if let Some(sb) = VScrollbar::from_counts(
                track_x,
                track_y,
                track_w,
                track_h,
                vis_rows as i32,
                lp.rows.len() as i32,
                scroll_y as i32,
                VScrollbar::min_thumb_px(track_w, track_h),
                min_hit_w,
            ) {
                self.table_vscroll = Some(sb);
                let active = matches!(self.drag_scroll, Some((ScrollKind::Table, _)))
                    || self.hover_scroll == Some(ScrollKind::Table);
                draw_modern::fill_rounded_rect(
                    surf,
                    sb.track_x,
                    sb.thumb_y,
                    sb.track_w,
                    sb.thumb_h,
                    pal.pill_rad(sb.track_w, sb.thumb_h, scale),
                    self.scroll_thumb_color(active),
                );
            }
        }
    }

    fn compute_table_col_widths(
        usable_w: i32,
        ncols: usize,
        col_weights: &[f32],
        scale: f32,
    ) -> Vec<i32> {
        if ncols == 0 {
            return Vec::new();
        }
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let primary_min = s(64);
        let trail_min = s(44);
        let trailing: Vec<(i32, i32)> = (1..ncols)
            .map(|i| {
                let wt = col_weights.get(i).copied().unwrap_or(1.0 / ncols as f32);
                let pref = ((usable_w as f32) * wt).round() as i32;
                (trail_min, pref.max(trail_min))
            })
            .collect();
        let mut cols = vec![0i32; ncols];
        allocate_table_cols_into(usable_w, primary_min, &trailing, &mut cols);
        cols
    }

    #[allow(clippy::too_many_arguments)]
    fn render_info_card(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut MmcIcons,
        cr: Rect,
        icon: &str,
        disabled_icon: bool,
        title: &str,
        badge: &str,
        badge_bg: Rgb,
        badge_fg: Rgb,
        body: &str,
    ) {
        let pal = self.pal;
        let scale = self.scale;
        let line_px = self.px(1).max(1);

        pal.draw_elevated_card(
            surf,
            cr.x,
            cr.y,
            cr.w,
            cr.h,
            pal.tok.r_card,
            scale,
            pal.card,
            pal.hairline,
        );
        let tile_sz = self.px(44);
        let ix = cr.x + self.px(20);
        let iy = cr.y + self.px(20);
        draw_modern::draw_card(
            surf,
            ix,
            iy,
            tile_sz,
            tile_sz,
            pal.tile_rad(tile_sz, tile_sz, scale),
            pal.pill_bg,
            pal.hairline,
            line_px,
        );
        let ic_sz = self.px(24).max(16) as u32;
        let pix = icons.get(icon, ic_sz, &pal, disabled_icon);
        surf.blit_icon(
            ix + (tile_sz - ic_sz as i32) / 2,
            iy + (tile_sz - ic_sz as i32) / 2,
            pix,
        );
        let tx = ix + tile_sz + self.px(14);
        let tw = (cr.x + cr.w - self.px(20) - tx).max(self.px(80));
        surf.draw_text(
            text,
            tx,
            iy + self.px(18),
            tx + tw,
            title,
            15.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let bw = text.measure_width(badge, 10.5, scale, FontRole::UiBold) + self.px(14);
        let bh = self.px(18);
        let by = iy + self.px(26);
        draw_modern::draw_pill(
            surf,
            tx,
            by,
            bw,
            bh,
            pal.pill_rad(bw, bh, scale),
            badge_bg,
            None,
        );
        let b_by = text.optical_baseline_y(by, bh, 10.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            tx + self.px(7),
            b_by,
            tx + tw,
            badge,
            10.5,
            scale,
            FontRole::UiBold,
            badge_fg,
        );
        draw_wrapped_lines(
            surf,
            text,
            ix,
            iy + tile_sz + self.px(14),
            cr.w - self.px(40),
            body,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
            4,
        );
    }

    fn scroll_thumb_color(&self, active: bool) -> Rgb {
        if active {
            self.pal.text_dim
        } else {
            self.pal.scroll_handle
        }
    }

    fn render_content_scrollbar(&mut self, surf: &mut ShmSurface, r: Rect, total_h: i32) {
        if self.content_max_scroll <= 0 || r.h < self.px(40) {
            VScrollbar::clamp_to_optional(&mut self.content_scroll, None);
            return;
        }
        let bar_w = self.px(6).max(4);
        let track_x = r.x + r.w - bar_w - self.px(4);
        let track_y = r.y + self.px(8);
        let track_h = r.h - self.px(16);
        let min_hit_w = self.px(16).max(bar_w);
        let sb = VScrollbar::compute(
            track_x,
            track_y,
            bar_w,
            track_h,
            r.h,
            total_h,
            self.content_scroll,
            VScrollbar::min_thumb_px(bar_w, track_h).max(self.px(28).min(track_h)),
            min_hit_w,
        );
        VScrollbar::clamp_to_optional(&mut self.content_scroll, sb.as_ref());
        if let Some(sb) = sb {
            self.content_vscroll = Some(sb);
            let active = matches!(self.drag_scroll, Some((ScrollKind::Content, _)))
                || self.hover_scroll == Some(ScrollKind::Content);
            draw_modern::fill_rounded_rect(
                surf,
                sb.track_x,
                sb.thumb_y,
                sb.track_w,
                sb.thumb_h,
                self.pal.pill_rad(sb.track_w, sb.thumb_h, self.scale),
                self.scroll_thumb_color(active),
            );
        }
    }
}

/// The embed area for a content pane `content` with a snap-in header of `hdr_h`; falls back
/// to `fallback_w` x `fallback_h` before the first layout.
pub(crate) fn expected_embed_rect(content: Rect, hdr_h: i32, fallback_w: i32, fallback_h: i32) -> Rect {
    if content.w > 2 && content.h > hdr_h + 2 {
        Rect::new(content.x, content.y + hdr_h, content.w, content.h - hdr_h)
    } else {
        Rect::new(0, hdr_h, fallback_w.max(1), fallback_h.max(1))
    }
}

/// Geometry for every snap-in slot. `render()` resets `embed_rect` to empty on pages without an
/// embedded snap-in, and a sync can run before the next embedded frame; never shrink the slots
/// (and the snap-ins inside them) to 1x1 then: use the expected embed area instead.
pub(crate) fn slot_rect_for_sync(embed_rect: Rect, expected: Rect) -> Rect {
    if embed_rect.w > 2 && embed_rect.h > 2 {
        embed_rect
    } else {
        expected
    }
}

/// Height of the Overview's snapshot strip: one row of three cards, or three stacked cards on a
/// narrow pane. The scroll range and the layout must both use this, or the last tool cards
/// end up below the scroll limit.
pub(crate) fn snapshot_strip_h(snap_cols: i32, snap_h: i32, row_pad: i32, stack_pad: i32) -> i32 {
    if snap_cols >= 3 {
        snap_h + row_pad
    } else {
        3 * snap_h + stack_pad
    }
}

/// "1 User" / "3 Users": count with the right singular or plural noun.
pub(crate) fn count_label(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// Which built-in page draws the content pane for a (not yet embedded) node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentView {
    Overview,
    Shares,
    Users,
    Perf,
    HostedTool,
}

/// Pick the content page for `snap`. When User Accounts hosts Local Users and Groups
/// (`effective_kind` = Hosted), the node gets the hosted-tool page (Starting / Stopped notice,
/// Start again, Open in its own window) until the embedded app is ready; the built-in tables
/// are never filled in that mode, so drawing them would show an empty list.
pub(crate) fn content_view_for(snap: &str, kind: Option<NodeKind>) -> ContentView {
    match snap {
        "compmgmt" | "systemtools" | "storage" | "servicesapps" => ContentView::Overview,
        "fsmgmt" | "fsmgmt/shares" | "fsmgmt/sessions" | "fsmgmt/openfiles" => ContentView::Shares,
        "lusrmgr" if kind == Some(NodeKind::Hosted) => ContentView::HostedTool,
        "lusrmgr" | "lusrmgr/users" | "lusrmgr/groups" => ContentView::Users,
        "perfmon" => ContentView::Perf,
        _ => ContentView::HostedTool,
    }
}

fn load_color(pct: f64, pal: &MmcPalette) -> Rgb {
    if pct >= 85.0 {
        pal.red
    } else if pct >= 65.0 {
        pal.badge_warn_fg
    } else {
        pal.accent
    }
}

/// Pages whose live Performance counters tick once a second.
fn perf_page_active(key: &str) -> bool {
    matches!(key, "compmgmt" | "systemtools" | "storage" | "servicesapps" | "perfmon")
}

/// `poll(2)` timeout for the main loop: `-1` (sleep until X / IPC / wake pipe / inotify) unless
/// something time-based is pending.
fn idle_poll_timeout(app: &CompMgmtApp, have_wake_pipe: bool, have_watcher: bool, ipc_clients: bool) -> i32 {
    let perf = perf_page_active(&app.current_key)
        .then(|| 1000u64.saturating_sub(app.last_perf_tick.elapsed().as_millis() as u64));
    let hosts = app.hosts.values().filter_map(SnapinHost::next_check_ms).min();
    // Without the wake pipe, worker / snap-in results are only seen by polling the channels.
    let channels = (!have_wake_pipe).then_some(if app.bg_running > 0 { 25 } else { 100 });
    let theme = (!have_watcher).then_some(400);
    // Connected IPC clients are dropped after 5 s idle by the line server.
    let ipc = ipc_clients.then_some(1000);
    wake::poll_timeout(&[perf, hosts, channels, theme, ipc])
}

fn effective_mode(setting: &str, shell_apps_mode: ThemeMode) -> ThemeMode {
    match setting {
        "dark" => ThemeMode::Dark,
        "light" => ThemeMode::Light,
        _ => shell_apps_mode,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped_lines(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    s: &str,
    lpx: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
    max_lines: usize,
) -> i32 {
    let lh = ((lpx * 1.4) * scale).round() as i32;
    let mut cur = String::new();
    let mut cy = y;
    let mut drawn = 0usize;
    let words: Vec<&str> = s.split_whitespace().collect();
    for (idx, word) in words.iter().enumerate() {
        let cand = if cur.is_empty() {
            (*word).to_string()
        } else {
            format!("{cur} {word}")
        };
        if !cur.is_empty() && text.measure_width(&cand, lpx, scale, role) > max_w {
            if drawn + 1 >= max_lines {
                let elided = format!("{cur}...");
                surf.draw_text(
                    text,
                    x,
                    cy + (lh * 3 / 4),
                    x + max_w,
                    &elided,
                    lpx,
                    scale,
                    role,
                    col,
                );
                return cy + lh;
            }
            surf.draw_text(
                text,
                x,
                cy + (lh * 3 / 4),
                x + max_w,
                &cur,
                lpx,
                scale,
                role,
                col,
            );
            cy += lh;
            drawn += 1;
            cur = (*word).to_string();
        } else {
            cur = cand;
        }
        if idx + 1 == words.len() && !cur.is_empty() {
            surf.draw_text(
                text,
                x,
                cy + (lh * 3 / 4),
                x + max_w,
                &cur,
                lpx,
                scale,
                role,
                col,
            );
            cy += lh;
        }
    }
    cy
}

// =============================================================================
// Main X11 Event Loop
// =============================================================================

pub struct RunOptions {
    pub initial_node: Option<String>,
    pub standalone: bool,
    pub shot_path: Option<PathBuf>,
}

pub fn run_window(
    settings_path: PathBuf,
    _state_path: PathBuf,
    keys: KeyTable,
    mut server: Option<LineServer>,
    opts: RunOptions,
) -> i32 {
    let _ = i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();

    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("{}: cannot connect to X11 display", snapins::APP_NAME);
        return 1;
    };
    let geom_store = WindowGeomStore::for_app(snapins::FILES_APP).ok();
    let fallback_scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let place_hint = if !opts.standalone {
        geom_store
            .as_ref()
            .and_then(|s| s.load("main", fallback_scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2))
    } else {
        None
    };
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);
    let px = |v: i32| ((v as f32) * scale).round() as i32;

    let default_geom = SavedGeom::new(
        px(100),
        px(60),
        px(1000) as u32,
        px(660) as u32,
        false,
        scale,
    );
    let g = if opts.standalone {
        default_geom
    } else {
        geom_store
            .as_ref()
            .and_then(|s| s.load("main", scale))
            .unwrap_or(default_geom)
    };
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
        &conn,
        screen_num,
        g.x,
        g.y,
        g.w,
        g.h,
        px(680) as u32,
        px(460) as u32,
    );

    let Ok(win) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        px(680) as u32,
        px(460) as u32,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE
            | EventMask::SUBSTRUCTURE_NOTIFY,
    ) else {
        eprintln!("{}: failed to create window", snapins::APP_NAME);
        return 1;
    };

    let win_title = i18n::tr(snapins::TITLE);
    window_geom::set_window_title(&conn, win.window, win_title);
    window_geom::set_wm_class(&conn, win.window, snapins::APP_NAME, snapins::APP_NAME);
    let mut win_scale = WindowScale::attach(&conn, win.root, win.window, scale);

    let mut focus_mgr = match FocusManager::new(&conn, screen_num, win.window) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{}: focus manager init failed: {e}", snapins::APP_NAME);
            return 1;
        }
    };

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!(
            "{}: failed to initialize FreeType/Fontconfig text engine",
            snapins::APP_NAME
        );
        return 1;
    };
    let mut mmc_icons = MmcIcons::new();
    let mut menu_icons = IconLoader::new();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = match ClipboardManager::new(&conn) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: clipboard init failed: {e}", snapins::APP_NAME);
            return 1;
        }
    };
    let pkeys = PhysicalKeys::from_connection(&conn);

    let mut app = if CompMgmtApp::should_isolate_probes() {
        CompMgmtApp::new_isolated(settings_path, keys, scale)
    } else {
        CompMgmtApp::new(settings_path, keys, scale)
    };
    let start_node = opts
        .initial_node
        .as_deref()
        .and_then(snapins::resolve)
        .unwrap_or("compmgmt");
    app.select(start_node, Some(&conn), screen_num, win.window);

    // Paint initial frame BEFORE mapping window (zero flash!)
    app.render(&mut surf, &mut text, &mut mmc_icons);
    app.sync_host_slots(&conn);
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    window_geom::raise_and_activate(&conn, win.root, win.window);
    focus_mgr.give_to_us(&conn);
    let _ = conn.flush();

    if let Some(ref shot_path) = opts.shot_path {
        if start_node == "perfmon" || start_node == "compmgmt" {
            thread::sleep(Duration::from_millis(120));
            app.perf.sample();
            app.poll_background();
        } else if start_node.starts_with("fsmgmt") {
            let dl = Instant::now() + Duration::from_secs(2);
            while app.bg_running > 0 && Instant::now() < dl {
                app.poll_background();
                thread::sleep(Duration::from_millis(20));
            }
        }
        app.render(&mut surf, &mut text, &mut mmc_icons);
        let _ = surf.present(&conn, win.window, win.gc, win.depth);
        let _ = surf.save_png(shot_path);
        app.hosts.clear();
        cursors.release(&conn);
        surf.release(&conn);
        let _ = conn.destroy_window(win.window);
        let _ = conn.free_gc(win.gc);
        let _ = conn.flush();
        return 0;
    }

    let x_fd = conn.stream().as_raw_fd();
    let mut last_theme_check = Instant::now();
    let mut dirty = false;
    // Idle = zero wakeups: worker threads and signals write to the wake pipe, theme / font
    // changes arrive through inotify (400 ms stat polling only if inotify is unavailable).
    wake::install_term_handlers();
    let wake_pipe = wake::WakePipe::new();
    let mut stashed_event: Option<Event> = None;
    let mut theme_watcher =
        FileWatcher::new(&[nfua_common_rs::theme::theme_file(), nfua_common_rs::theme::fonts_file()]).ok();

    while !app.quit_requested && !wake::stop_requested() {
        // 1. Poll IPC Unix socket server
        if let Some(ref mut srv) = server {
            let mut ipc_dirty = false;

            let handled = srv.poll_once(|line, _peer_pid| {
                let keys_clone = app.keys.clone();
                let pending_sets = std::cell::RefCell::new(Vec::<(String, Value)>::new());
                let cur_settings = std::cell::RefCell::new(app.settings.to_map());
                // Only query the frame origin when a request actually arrived (an X round trip).
                let origin = window_geom::query_outer_geometry(&conn, win.root, win.window)
                    .map(|(x, y, _, _)| (x, y))
                    .unwrap_or((wx, wy));
                let mut st_snap = app.status_map(origin, true);
                st_snap.insert("focus_owner".into(), json!(focus_mgr.owner));
                st_snap.insert(
                    "focus_counts".into(),
                    json!({
                        "to_app": focus_mgr.counts.to_app,
                        "to_us": focus_mgr.counts.to_us,
                        "restore": focus_mgr.counts.restore,
                    }),
                );
                let hook_reply = cli::serve_hook(
                    line,
                    &keys_clone,
                    || cur_settings.borrow().clone(),
                    |k, v| {
                        cur_settings.borrow_mut().insert(k.to_string(), v.clone());
                        pending_sets.borrow_mut().push((k.to_string(), v));
                        Ok(())
                    },
                    || st_snap.clone(),
                );
                if let Some(reply) = hook_reply {
                    for (k, v) in pending_sets.into_inner() {
                        let _ = app.set_option(&k, v, true, &mut mmc_icons);
                        ipc_dirty = true;
                    }
                    return Some(reply);
                }
                if let Some(rest) = line.strip_prefix("DO ") {
                    let act = rest.split_whitespace().next().unwrap_or("");
                    if act == "refresh" {
                        app.refresh_current();
                        ipc_dirty = true;
                        return Some("OK".to_string());
                    }
                    return Some(format!("ERR unknown action {act}"));
                }
                if line == "PING" {
                    return Some("OK".to_string());
                }
                if line == "SHOW" {
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    ipc_dirty = true;
                    return Some("OK".to_string());
                }
                if let Some(rest) = line.strip_prefix("SELECT\t") {
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    if let Some(node_id) = snapins::resolve(rest) {
                        app.select(node_id, Some(&conn), screen_num, win.window);
                        ipc_dirty = true;
                        return Some(format!("OK {node_id}"));
                    }
                    return Some(format!("ERR no snap-in matches {rest}"));
                }
                if let Some(rest) = line.strip_prefix("OPEN\t") {
                    if let Some(node_id) = snapins::resolve(rest) {
                        if snapins::app_info(node_id).is_some() {
                            if app.open_own_window(node_id) {
                                ipc_dirty = true;
                                return Some(format!("OK {node_id}"));
                            }
                            return Some(format!("ERR could not open {node_id}"));
                        }
                        app.select(node_id, Some(&conn), screen_num, win.window);
                        ipc_dirty = true;
                        return Some(format!("OK {node_id}"));
                    }
                    return Some(format!("ERR no snap-in matches {rest}"));
                }
                if line == "TREE" {
                    return Some(format!(
                        "OK {}",
                        serde_json::to_string(&app.tree_json()).unwrap_or_else(|_| "[]".into())
                    ));
                }
                if let Some(title) = line.strip_prefix("MENU\t") {
                    return Some(format!(
                        "OK {}",
                        serde_json::to_string(&app.menu_json(title))
                            .unwrap_or_else(|_| "[]".into())
                    ));
                }
                if let Some(rest) = line.strip_prefix("TRIGGER\t") {
                    if let Some((title, target_text)) = rest.split_once('\t') {
                        let items = match title {
                            "File" => app.build_menubar_menu(0),
                            "Action" | "More" => app.build_action_menu(),
                            "View" => app.build_menubar_menu(2),
                            "Help" => app.build_menubar_menu(3),
                            _ => Vec::new(),
                        };
                        if let Some(act_id) = find_menu_action_id(&items, target_text) {
                            dispatch_action(
                                &act_id,
                                &mut app,
                                &conn,
                                screen_num,
                                win.window,
                                win.gc,
                                win.depth,
                                &mut surf,
                                &mut text,
                                &mut mmc_icons,
                                &mut clip,
                            );
                            ipc_dirty = true;
                            return Some("OK".to_string());
                        }
                    }
                    return Some("ERR no such enabled item".to_string());
                }
                if let Some(key) = line.strip_prefix("NODE\t") {
                    if app.select(key, Some(&conn), screen_num, win.window) {
                        ipc_dirty = true;
                        return Some("OK".to_string());
                    }
                    return Some("ERR no such node".to_string());
                }
                if let Some(act) = line.strip_prefix("ACT\t") {
                    let ok = match act {
                        "back" if app.can_go_back() => {
                            app.go_back(Some(&conn), screen_num, win.window);
                            true
                        }
                        "forward" if app.can_go_forward() => {
                            app.go_forward(Some(&conn), screen_num, win.window);
                            true
                        }
                        "up" if app.can_go_up() => {
                            app.go_up(Some(&conn), screen_num, win.window);
                            true
                        }
                        "refresh" => {
                            app.refresh_current();
                            true
                        }
                        "properties" if app.properties_enabled() => {
                            dispatch_action(
                                "properties",
                                &mut app,
                                &conn,
                                screen_num,
                                win.window,
                                win.gc,
                                win.depth,
                                &mut surf,
                                &mut text,
                                &mut mmc_icons,
                                &mut clip,
                            );
                            true
                        }
                        "tree" => {
                            let v = !app.settings.console_tree;
                            let _ =
                                app.set_option("console_tree", json!(v), true, &mut mmc_icons);
                            true
                        }
                        "pane" => {
                            let v = !app.settings.actions_pane;
                            let _ =
                                app.set_option("actions_pane", json!(v), true, &mut mmc_icons);
                            true
                        }
                        "exit" => {
                            app.quit_requested = true;
                            true
                        }
                        _ => false,
                    };
                    if ok {
                        ipc_dirty = true;
                        return Some("OK".to_string());
                    }
                    return Some("ERR no such enabled action".to_string());
                }
                if let Some(row_key) = line.strip_prefix("PAGEROW\t") {
                    let (snap, _) = CompMgmtApp::split_key(&app.current_key);
                    let snap = snap.to_string();
                    if let Some(lp) = app.list_pages.get_mut(&snap) {
                        if lp.rows.iter().any(|r| r.key == row_key && r.enabled) {
                            lp.selected = Some(row_key.to_string());
                            ipc_dirty = true;
                            return Some("OK".to_string());
                        }
                        return Some("ERR no such row".to_string());
                    }
                    return Some("ERR not a list".to_string());
                }
                if let Some(snap) = line.strip_prefix("HOSTRESTART\t") {
                    app.restart_host(snap, &conn, win.window);
                    ipc_dirty = true;
                    return Some("OK".to_string());
                }
                if let Some(rest) = line.strip_prefix("HOSTSEND\t") {
                    if let Some((snap, cmd)) = rest.split_once('\t') {
                        if let Some(h) = app.hosts.get_mut(snap) {
                            let ans = h.ask_sync(cmd, &app.embed_rx, &app.embed_tx, 3000);
                            return Some(format!(
                                "OK {}",
                                serde_json::to_string(&ans).unwrap_or_else(|_| "null".into())
                            ));
                        }
                        return Some("ERR not hosted".to_string());
                    }
                }
                if line == "QUIT" {
                    app.quit_requested = true;
                    return Some("OK".to_string());
                }
                None
            });
            if handled && ipc_dirty {
                dirty = true;
            }
        }

        // 2. Poll background workers & embedded snap-in events
        if app.poll_background() {
            dirty = true;
        }
        let (embed_dirty, forwarded_key) = app.poll_embed_events(&conn, &mut focus_mgr);
        if embed_dirty {
            dirty = true;
        }
        if let Some(fk) = forwarded_key {
            let menu_idx = match fk.to_ascii_lowercase().as_str() {
                "f10" | "alt+f" => Some(0),
                "alt+a" => Some(1),
                "alt+v" => Some(2),
                "alt+h" => Some(3),
                _ => None,
            };
            if let Some(idx) = menu_idx {
                open_menubar_loop(
                    idx,
                    &mut app,
                    &conn,
                    screen_num,
                    win.window,
                    win.root,
                    win.gc,
                    win.depth,
                    &mut surf,
                    &mut text,
                    &mut mmc_icons,
                    &mut menu_icons,
                    &mut clip,
                );
                dirty = true;
            }
        }

        // 3. Live 1-second Performance sampler tick (active on Overview & Performance)
        if perf_page_active(&app.current_key) && app.last_perf_tick.elapsed() >= Duration::from_secs(1)
        {
            app.perf.sample();
            app.last_perf_tick = Instant::now();
            dirty = true;
        }

        // 4. Live theme.json / fonts.json changes (inotify; 400 ms polling as a fallback)
        let theme_due = match theme_watcher.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => last_theme_check.elapsed() >= Duration::from_millis(400),
        };
        if theme_due {
            last_theme_check = Instant::now();
            if app.refresh_theme(&mut mmc_icons) {
                dirty = true;
            }
        }

        // 5. Drain X11 events
        let mut last_motion: Option<(i32, i32)> = None;
        loop {
            let ev = match stashed_event.take() {
                Some(ev) => ev,
                None => match conn.poll_for_event() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(_) => {
                        // X server gone: leave cleanly instead of spinning on a dead socket.
                        app.quit_requested = true;
                        break;
                    }
                },
            };
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
                scale = ch.new;
                app.scale = scale;
                mmc_icons.clear();
                menu_icons.clear();
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                let min_w = ((680.0 * scale).round() as u32).max(320);
                let min_h = ((460.0 * scale).round() as u32).max(240);
                let mut hints = [0u32; 18];
                hints[0] = 1 << 4; // PMinSize
                hints[5] = min_w;
                hints[6] = min_h;
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    win.window,
                    AtomEnum::WM_NORMAL_HINTS,
                    AtomEnum::WM_SIZE_HINTS,
                    &hints,
                );
                app.sidebar_scroll =
                    ((app.sidebar_scroll as f32) * ratio).round().max(0.0) as i32;
                app.content_scroll =
                    ((app.content_scroll as f32) * ratio).round().max(0.0) as i32;
                app.drag_scroll = None;
                app.hover_scroll = None;
                dirty = true;
            }
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    dirty = true;
                }
                Event::ConfigureNotify(cfg) if cfg.window == win.window => {
                    let nw = (cfg.width as u32).max(200);
                    let nh = (cfg.height as u32).max(200);
                    if nw != surf.width() || nh != surf.height() {
                        surf.ensure_size(&conn, nw, nh);
                        app.render(&mut surf, &mut text, &mut mmc_icons);
                        app.sync_host_slots(&conn);
                        let _ = surf.present(&conn, win.window, win.gc, win.depth);
                        let _ = conn.flush();
                        dirty = false;
                    }
                }
                Event::ReparentNotify(rn) => {
                    if app.adopt_plain_child(&conn, rn.parent, rn.window) {
                        dirty = true;
                    }
                }
                Event::CreateNotify(cn) => {
                    if app.adopt_plain_child(&conn, cn.parent, cn.window) {
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == win.window
                        && cm.data.as_data32()[0] == win.wm_delete_window
                    {
                        app.quit_requested = true;
                    } else if let Some(slot_wid) = focus_mgr.is_xembed_focus_request(&cm) {
                        if let Some((snap, child_wid)) = app
                            .hosts
                            .iter()
                            .find(|(_, h)| h.slot_wid == slot_wid && h.visible && h.child_wid != 0)
                            .map(|(k, h)| (k.clone(), h.child_wid))
                        {
                            focus_mgr.give_to_app(&conn, &snap, child_wid);
                        }
                    }
                }
                Event::FocusIn(fi) if fi.event == win.window => {
                    let active_child: Option<(String, Window)> =
                        focus_mgr.owner.as_deref().and_then(|snap| {
                            app.hosts
                                .get(snap)
                                .filter(|h| h.visible && h.child_wid != 0)
                                .map(|h| (snap.to_string(), h.child_wid))
                        });
                    focus_mgr.restore(
                        &conn,
                        active_child.as_ref().map(|(s, w)| (s.as_str(), *w)),
                    );
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(sc) => {
                    clip.handle_selection_clear(&sc);
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    last_motion = Some((m.event_x as i32, m.event_y as i32));
                }
                Event::LeaveNotify(ln) if ln.event == win.window => {
                    if app.drag_scroll.is_none()
                        && (app.hover_hit.is_some() || app.hover_scroll.is_some())
                    {
                        app.hover_hit = None;
                        app.hover_scroll = None;
                        cursors.set(&conn, win.window, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::ButtonRelease(br) if br.event == win.window && br.detail == 1 => {
                    if app.drag_scroll.take().is_some() {
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == win.window => {
                    if focus_mgr.owner.is_some() {
                        focus_mgr.give_to_us(&conn);
                    }
                    let bx = bp.event_x as i32;
                    let by = bp.event_y as i32;

                    // Mouse wheel scrolling (smooth unthrottled per-notch scrolling)
                    if bp.detail == 4 || bp.detail == 5 {
                        let step = app.px(42);
                        if app.sidebar_rect.contains(bx, by) && app.sidebar_max_scroll > 0 {
                            if bp.detail == 4 {
                                app.sidebar_scroll = (app.sidebar_scroll - step).max(0);
                            } else {
                                app.sidebar_scroll =
                                    (app.sidebar_scroll + step).min(app.sidebar_max_scroll);
                            }
                            dirty = true;
                        } else if app.table_body_rect.contains(bx, by) {
                            if let Some(ref tsnap) = app.table_snap_shown.clone() {
                                let vis = (app.table_body_rect.h / app.table_row_h.max(1)).max(1)
                                    as usize;
                                if let Some(lp) = app.list_pages.get_mut(tsnap) {
                                    let max_s = lp.rows.len().saturating_sub(vis);
                                    if bp.detail == 4 {
                                        lp.scroll_y = lp.scroll_y.saturating_sub(3);
                                    } else {
                                        lp.scroll_y = (lp.scroll_y + 3).min(max_s);
                                    }
                                    dirty = true;
                                }
                            }
                        } else if app.content_rect.contains(bx, by) && app.content_max_scroll > 0 {
                            if bp.detail == 4 {
                                app.content_scroll = (app.content_scroll - step).max(0);
                            } else {
                                app.content_scroll =
                                    (app.content_scroll + step).min(app.content_max_scroll);
                            }
                            dirty = true;
                        }
                        continue;
                    }

                    // Right-click context menu on table rows
                    if bp.detail == 3 {
                        if let Some(HitAction::TableRow { snap, key }) = app
                            .hit_targets
                            .iter()
                            .find(|(_, r)| r.contains(bx, by))
                            .map(|(a, _)| a.clone())
                        {
                            if let Some(lp) = app.list_pages.get_mut(&snap) {
                                lp.selected = Some(key);
                                app.focus_pane = FocusPane::Content;
                            }
                            app.render(&mut surf, &mut text, &mut mmc_icons);
                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            let items = app.build_action_menu();
                            let mut repaint = || {
                                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                let _ = conn.flush();
                            };
                            if let Some(picked) = context_menu::show_context_menu_with_expose(
                                &conn,
                                screen_num,
                                &mut text,
                                &mut menu_icons,
                                &items,
                                bp.root_x as i32,
                                bp.root_y as i32,
                                scale,
                                None,
                                Some(app.pal.light),
                                Some(&mut repaint),
                            ) {
                                dispatch_action(
                                    &picked,
                                    &mut app,
                                    &conn,
                                    screen_num,
                                    win.window,
                                    win.gc,
                                    win.depth,
                                    &mut surf,
                                    &mut text,
                                    &mut mmc_icons,
                                    &mut clip,
                                );
                            }
                            dirty = true;
                        }
                        continue;
                    }

                    if bp.detail != 1 {
                        continue;
                    }

                    // Check scrollbar drag / track click-jump before underlying items
                    if let Some(sb) = app.sidebar_vscroll {
                        if let Some((grab_off, jumped)) = sb.on_press(bx, by) {
                            if let Some(ns) = jumped {
                                app.sidebar_scroll = ns;
                            }
                            app.drag_scroll = Some((ScrollKind::Sidebar, grab_off));
                            dirty = true;
                            continue;
                        }
                    }
                    if let Some(sb) = app.table_vscroll {
                        if let Some((grab_off, jumped)) = sb.on_press(bx, by) {
                            if let Some(ns) = jumped {
                                if let Some(ref tsnap) = app.table_snap_shown.clone() {
                                    if let Some(lp) = app.list_pages.get_mut(tsnap) {
                                        lp.scroll_y = ns.max(0) as usize;
                                    }
                                }
                            }
                            app.drag_scroll = Some((ScrollKind::Table, grab_off));
                            dirty = true;
                            continue;
                        }
                    }
                    if let Some(sb) = app.content_vscroll {
                        if let Some((grab_off, jumped)) = sb.on_press(bx, by) {
                            if let Some(ns) = jumped {
                                app.content_scroll = ns;
                            }
                            app.drag_scroll = Some((ScrollKind::Content, grab_off));
                            dirty = true;
                            continue;
                        }
                    }

                    // Left-click dispatch via unified hit_targets
                    let hit = app
                        .hit_targets
                        .iter()
                        .find(|(_, r)| r.contains(bx, by))
                        .map(|(a, _)| a.clone());

                    if let Some(act) = hit {
                        match act {
                            HitAction::NavBack => {
                                app.go_back(Some(&conn), screen_num, win.window);
                            }
                            HitAction::NavForward => {
                                app.go_forward(Some(&conn), screen_num, win.window);
                            }
                            HitAction::NavRefresh => {
                                app.refresh_current();
                            }
                            HitAction::ExpandSidebar => {
                                let _ = app.set_option(
                                    "console_tree",
                                    json!(true),
                                    true,
                                    &mut mmc_icons,
                                );
                            }
                            HitAction::MenuButton => {
                                let mr = app.menu_anchor_rect;
                                let (ox, oy) = conn
                                    .translate_coordinates(
                                        win.window,
                                        win.root,
                                        mr.x as i16,
                                        (mr.y + mr.h) as i16,
                                    )
                                    .ok()
                                    .and_then(|c| c.reply().ok())
                                    .map(|p| (p.dst_x as i32, p.dst_y as i32))
                                    .unwrap_or((bp.root_x as i32, bp.root_y as i32));
                                let items = app.build_quick_menu();
                                let mut repaint = || {
                                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                    let _ = conn.flush();
                                };
                                if let Some(picked) = context_menu::show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut menu_icons,
                                    &items,
                                    ox,
                                    oy,
                                    scale,
                                    None,
                                    Some(app.pal.light),
                                    Some(&mut repaint),
                                ) {
                                    dispatch_action(
                                        &picked,
                                        &mut app,
                                        &conn,
                                        screen_num,
                                        win.window,
                                        win.gc,
                                        win.depth,
                                        &mut surf,
                                        &mut text,
                                        &mut mmc_icons,
                                        &mut clip,
                                    );
                                }
                            }
                            HitAction::ThemeToggle => {
                                let next = if app.pal.light { "dark" } else { "light" };
                                let _ = app.set_option(
                                    "theme",
                                    json!(next),
                                    true,
                                    &mut mmc_icons,
                                );
                            }
                            HitAction::AboutButton => {
                                dispatch_action(
                                    "about",
                                    &mut app,
                                    &conn,
                                    screen_num,
                                    win.window,
                                    win.gc,
                                    win.depth,
                                    &mut surf,
                                    &mut text,
                                    &mut mmc_icons,
                                    &mut clip,
                                );
                            }
                            HitAction::SidebarItem(id) => {
                                app.focus_pane = FocusPane::Sidebar;
                                let target = match id.as_str() {
                                    "fsmgmt" if snapins::sharing_installed() => "fsmgmt/shares",
                                    "lusrmgr" if !snapins::accounts_hosted() => "lusrmgr/users",
                                    other => other,
                                };
                                app.select(target, Some(&conn), screen_num, win.window);
                            }
                            HitAction::SelectNode(id) => {
                                app.focus_pane = FocusPane::Content;
                                let target = match id.as_str() {
                                    "fsmgmt" if snapins::sharing_installed() => "fsmgmt/shares",
                                    "lusrmgr" if !snapins::accounts_hosted() => "lusrmgr/users",
                                    other => other,
                                };
                                app.select(target, Some(&conn), screen_num, win.window);
                            }
                            HitAction::OpenTool(id) => {
                                app.open_own_window(&id);
                            }
                            HitAction::RestartHost(id) => {
                                app.restart_host(&id, &conn, win.window);
                            }
                            HitAction::HostAction(snap, act_id) => {
                                if let Some(h) = app.hosts.get_mut(&snap) {
                                    if h.state == HostState::Ready {
                                        h.send(&format!("@TRIGGER {act_id}"));
                                    }
                                }
                            }
                            HitAction::OpenTaskMgr => {
                                app.open_taskmgr();
                            }
                            HitAction::ManageSharing => {
                                app.open_sharing_settings();
                            }
                            HitAction::ManageAccounts => {
                                app.open_manage_accounts();
                            }
                            HitAction::OpenProperties => {
                                dispatch_action(
                                    "properties",
                                    &mut app,
                                    &conn,
                                    screen_num,
                                    win.window,
                                    win.gc,
                                    win.depth,
                                    &mut surf,
                                    &mut text,
                                    &mut mmc_icons,
                                    &mut clip,
                                );
                            }
                            HitAction::TableHeader(ci) => {
                                if let Some(ref tsnap) = app.table_snap_shown.clone() {
                                    if let Some(lp) = app.list_pages.get_mut(tsnap) {
                                        lp.toggle_sort(ci);
                                    }
                                }
                            }
                            HitAction::TableRow { snap, key } => {
                                app.focus_pane = FocusPane::Content;
                                if let Some(lp) = app.list_pages.get_mut(&snap) {
                                    lp.selected = Some(key.clone());
                                }
                                let now = Instant::now();
                                let tag = format!("row:{snap}:{key}");
                                let is_dbl = app.last_click_tag == tag
                                    && now.duration_since(app.last_click_time)
                                        < Duration::from_millis(400);
                                app.last_click_time = now;
                                app.last_click_tag = tag;
                                if is_dbl {
                                    activate_list_row(
                                        &snap,
                                        &key,
                                        &mut app,
                                        &conn,
                                        screen_num,
                                        win.window,
                                        win.gc,
                                        win.depth,
                                        &mut surf,
                                        &mut text,
                                        &mut mmc_icons,
                                        &mut clip,
                                    );
                                }
                            }
                            HitAction::PerfRow(i) => {
                                app.focus_pane = FocusPane::Content;
                                app.perf_selected = Some(i);
                            }
                        }
                        dirty = true;
                    }
                }
                Event::KeyPress(kp)
                    if kp.event == win.window || kp.event == focus_mgr.proxy =>
                {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let mods = kp.state;
                    let alt = mods.contains(KeyButMask::MOD1);
                    let ctrl = mods.contains(KeyButMask::CONTROL);

                    if ks == XK_F10 || (alt && (ks == b'f' as u32 || ks == b'F' as u32)) {
                        open_menubar_loop(
                            0,
                            &mut app,
                            &conn,
                            screen_num,
                            win.window,
                            win.root,
                            win.gc,
                            win.depth,
                            &mut surf,
                            &mut text,
                            &mut mmc_icons,
                            &mut menu_icons,
                            &mut clip,
                        );
                        dirty = true;
                    } else if alt && (ks == b'a' as u32 || ks == b'A' as u32) {
                        open_menubar_loop(
                            1,
                            &mut app,
                            &conn,
                            screen_num,
                            win.window,
                            win.root,
                            win.gc,
                            win.depth,
                            &mut surf,
                            &mut text,
                            &mut mmc_icons,
                            &mut menu_icons,
                            &mut clip,
                        );
                        dirty = true;
                    } else if alt && (ks == b'v' as u32 || ks == b'V' as u32) {
                        open_menubar_loop(
                            2,
                            &mut app,
                            &conn,
                            screen_num,
                            win.window,
                            win.root,
                            win.gc,
                            win.depth,
                            &mut surf,
                            &mut text,
                            &mut mmc_icons,
                            &mut menu_icons,
                            &mut clip,
                        );
                        dirty = true;
                    } else if alt && (ks == b'h' as u32 || ks == b'H' as u32) {
                        open_menubar_loop(
                            3,
                            &mut app,
                            &conn,
                            screen_num,
                            win.window,
                            win.root,
                            win.gc,
                            win.depth,
                            &mut surf,
                            &mut text,
                            &mut mmc_icons,
                            &mut menu_icons,
                            &mut clip,
                        );
                        dirty = true;
                    } else if alt && ks == XK_LEFT {
                        app.go_back(Some(&conn), screen_num, win.window);
                        dirty = true;
                    } else if alt && ks == XK_RIGHT {
                        app.go_forward(Some(&conn), screen_num, win.window);
                        dirty = true;
                    } else if alt && (ks == XK_RETURN || ks == XK_KP_ENTER) {
                        dispatch_action(
                            "properties",
                            &mut app,
                            &conn,
                            screen_num,
                            win.window,
                            win.gc,
                            win.depth,
                            &mut surf,
                            &mut text,
                            &mut mmc_icons,
                            &mut clip,
                        );
                        dirty = true;
                    } else if ks == XK_F5 {
                        app.refresh_current();
                        dirty = true;
                    } else if ks == XK_ESCAPE {
                        if let Some(ref tsnap) = app.table_snap_shown.clone() {
                            if let Some(lp) = app.list_pages.get_mut(tsnap) {
                                if lp.selected.is_some() {
                                    lp.selected = None;
                                    dirty = true;
                                    continue;
                                }
                            }
                        }
                        if app.current_key != "compmgmt" {
                            app.select("compmgmt", Some(&conn), screen_num, win.window);
                            app.focus_pane = FocusPane::Sidebar;
                            dirty = true;
                        }
                    } else if ctrl && (ks == b'c' as u32 || ks == b'C' as u32) {
                        if let Some(copied) = copy_selected_text(&app) {
                            clip.set_text(&conn, win.window, copied);
                        }
                    } else if ks == XK_TAB {
                        app.focus_pane = if app.focus_pane == FocusPane::Sidebar {
                            FocusPane::Content
                        } else {
                            FocusPane::Sidebar
                        };
                        dirty = true;
                    } else if app.focus_pane == FocusPane::Sidebar {
                        let active = app.active_nav_id();
                        let pos = NAV_ENTRIES
                            .iter()
                            .position(|e| e.id == active)
                            .unwrap_or(0);
                        match ks {
                            XK_DOWN if pos + 1 < NAV_ENTRIES.len() => {
                                let id = NAV_ENTRIES[pos + 1].id;
                                let target = match id {
                                    "fsmgmt" if snapins::sharing_installed() => "fsmgmt/shares",
                                    "lusrmgr" if !snapins::accounts_hosted() => "lusrmgr/users",
                                    other => other,
                                };
                                app.select(target, Some(&conn), screen_num, win.window);
                                dirty = true;
                            }
                            XK_UP if pos > 0 => {
                                let id = NAV_ENTRIES[pos - 1].id;
                                let target = match id {
                                    "fsmgmt" if snapins::sharing_installed() => "fsmgmt/shares",
                                    "lusrmgr" if !snapins::accounts_hosted() => "lusrmgr/users",
                                    other => other,
                                };
                                app.select(target, Some(&conn), screen_num, win.window);
                                dirty = true;
                            }
                            XK_HOME => {
                                app.select("compmgmt", Some(&conn), screen_num, win.window);
                                dirty = true;
                            }
                            XK_END => {
                                let last = NAV_ENTRIES[NAV_ENTRIES.len() - 1].id;
                                app.select(last, Some(&conn), screen_num, win.window);
                                dirty = true;
                            }
                            XK_RETURN | XK_KP_ENTER => {
                                let (snap, _) = CompMgmtApp::split_key(&app.current_key);
                                let snap = snap.to_string();
                                if snapins::effective_kind(&snap) == Some(NodeKind::Hosted)
                                    && app.current_host().is_none()
                                {
                                    app.open_own_window(&snap);
                                } else {
                                    app.focus_pane = FocusPane::Content;
                                }
                                dirty = true;
                            }
                            _ => {}
                        }
                    } else {
                        // Content pane keyboard nav
                        let (snap, _) = CompMgmtApp::split_key(&app.current_key);
                        let snap = snap.to_string();
                        if snap == "perfmon" {
                            match ks {
                                XK_DOWN => {
                                    let n = app.perf_selected.map(|i| (i + 1).min(6)).unwrap_or(0);
                                    app.perf_selected = Some(n);
                                    dirty = true;
                                }
                                XK_UP => {
                                    let n = app
                                        .perf_selected
                                        .map(|i| i.saturating_sub(1))
                                        .unwrap_or(0);
                                    app.perf_selected = Some(n);
                                    dirty = true;
                                }
                                XK_RETURN | XK_KP_ENTER => {
                                    app.open_taskmgr();
                                    dirty = true;
                                }
                                _ => {}
                            }
                        } else if snapins::effective_kind(&snap) == Some(NodeKind::Hosted)
                            && app.current_host().is_none()
                            && (ks == XK_RETURN || ks == XK_KP_ENTER)
                        {
                            app.open_own_window(&snap);
                            dirty = true;
                        } else if let Some(tsnap) = app.table_snap_shown.clone() {
                            if let Some(lp) = app.list_pages.get_mut(&tsnap) {
                                let enabled_indices: Vec<usize> = lp
                                    .rows
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, r)| r.enabled)
                                    .map(|(i, _)| i)
                                    .collect();
                                if !enabled_indices.is_empty() {
                                    let cur_pos = lp.selected.as_deref().and_then(|s| {
                                        enabled_indices
                                            .iter()
                                            .position(|&i| lp.rows[i].key == s)
                                    });
                                    match ks {
                                        XK_DOWN => {
                                            let next = cur_pos
                                                .map(|p| (p + 1).min(enabled_indices.len() - 1))
                                                .unwrap_or(0);
                                            lp.selected =
                                                Some(lp.rows[enabled_indices[next]].key.clone());
                                            dirty = true;
                                        }
                                        XK_UP => {
                                            let prev = cur_pos
                                                .map(|p| p.saturating_sub(1))
                                                .unwrap_or(0);
                                            lp.selected =
                                                Some(lp.rows[enabled_indices[prev]].key.clone());
                                            dirty = true;
                                        }
                                        XK_RETURN | XK_KP_ENTER => {
                                            if let Some(k) = lp.selected.clone() {
                                                activate_list_row(
                                                    &tsnap,
                                                    &k,
                                                    &mut app,
                                                    &conn,
                                                    screen_num,
                                                    win.window,
                                                    win.gc,
                                                    win.depth,
                                                    &mut surf,
                                                    &mut text,
                                                    &mut mmc_icons,
                                                    &mut clip,
                                                );
                                                dirty = true;
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // 6. Coalesced MotionNotify handling
        if let Some((mx, my)) = last_motion {
            if let Some((kind, grab_off)) = app.drag_scroll {
                match kind {
                    ScrollKind::Sidebar => {
                        if let Some(sb) = app.sidebar_vscroll {
                            let ns = sb.drag_scroll(my, grab_off);
                            if ns != app.sidebar_scroll {
                                app.sidebar_scroll = ns;
                                dirty = true;
                            }
                        }
                    }
                    ScrollKind::Content => {
                        if let Some(sb) = app.content_vscroll {
                            let ns = sb.drag_scroll(my, grab_off);
                            if ns != app.content_scroll {
                                app.content_scroll = ns;
                                dirty = true;
                            }
                        }
                    }
                    ScrollKind::Table => {
                        if let Some(sb) = app.table_vscroll {
                            let ns = sb.drag_scroll(my, grab_off).max(0) as usize;
                            if let Some(ref tsnap) = app.table_snap_shown.clone() {
                                if let Some(lp) = app.list_pages.get_mut(tsnap) {
                                    if ns != lp.scroll_y {
                                        lp.scroll_y = ns;
                                        dirty = true;
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                let new_scroll_hover = if app
                    .sidebar_vscroll
                    .is_some_and(|sb| sb.hit_track(mx, my))
                {
                    Some(ScrollKind::Sidebar)
                } else if app.table_vscroll.is_some_and(|sb| sb.hit_track(mx, my)) {
                    Some(ScrollKind::Table)
                } else if app.content_vscroll.is_some_and(|sb| sb.hit_track(mx, my)) {
                    Some(ScrollKind::Content)
                } else {
                    None
                };
                let new_hit = if new_scroll_hover.is_some() {
                    None
                } else {
                    app.hit_targets
                        .iter()
                        .find(|(_, r)| r.contains(mx, my))
                        .map(|(a, _)| a.clone())
                };
                let cur_kind = if new_hit.is_some() {
                    CursorKind::Pointer
                } else {
                    CursorKind::Arrow
                };
                cursors.set(&conn, win.window, cur_kind);
                if new_hit != app.hover_hit || new_scroll_hover != app.hover_scroll {
                    app.hover_hit = new_hit;
                    app.hover_scroll = new_scroll_hover;
                    dirty = true;
                }
            }
        }

        // 7. Repaint atomically when dirty
        if dirty && !app.quit_requested {
            app.render(&mut surf, &mut text, &mut mmc_icons);
            app.sync_host_slots(&conn);
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
            dirty = false;
        }

        if app.quit_requested || wake::stop_requested() {
            break;
        }

        // 8. Efficient poll(2) sleep (zero busy spin)
        let mut fds = Vec::with_capacity(6);
        fds.push(libc::pollfd {
            fd: x_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        for extra in [
            wake_pipe.as_ref().map(|p| p.read_fd()),
            theme_watcher.as_ref().map(|w| w.as_raw_fd()),
        ]
        .into_iter()
        .flatten()
        {
            fds.push(libc::pollfd {
                fd: extra,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = server {
            fds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                fds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        let timeout_ms = idle_poll_timeout(
            &app,
            wake_pipe.is_some(),
            theme_watcher.is_some(),
            server.as_ref().is_some_and(|s| !s.client_fds().is_empty()),
        );
        // x11rb may already hold events read by this pass's round trips: never sleep on them.
        let timeout_ms = match conn.poll_for_event() {
            Ok(Some(ev)) => {
                stashed_event = Some(ev);
                0
            }
            Ok(None) => timeout_ms,
            Err(_) => break,
        };
        // SAFETY: `fds` is a valid slice of `libc::pollfd`.
        unsafe {
            libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms);
        }
        if let Some(ref p) = wake_pipe {
            p.drain();
        }
    }

    // Save window geometry before teardown
    if !opts.standalone {
        if let Some(ref store) = geom_store {
            if let Some((ox, oy, ow, oh)) =
                window_geom::query_outer_geometry(&conn, win.root, win.window)
            {
                let max = window_geom::is_maximized(&conn, win.window);
                let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, max, scale));
            }
        }
    }

    // Stop all hosted snap-ins cleanly
    for host in app.hosts.values_mut() {
        host.stop(1500);
    }
    app.hosts.clear();
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    0
}

#[allow(clippy::too_many_arguments)]
fn open_menubar_loop(
    mut idx: usize,
    app: &mut CompMgmtApp,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    root: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    mmc_icons: &mut MmcIcons,
    menu_icons: &mut IconLoader,
    clip: &mut ClipboardManager,
) {
    let anchor = app.menu_anchor_rect;
    let (ax, ay) = conn
        .translate_coordinates(win, root, anchor.x as i16, (anchor.y + anchor.h) as i16)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|p| (p.dst_x as i32, p.dst_y as i32))
        .unwrap_or((anchor.x, anchor.y + anchor.h));
    let mb_screen_rects = vec![(ax, ay, anchor.w, anchor.h); 4];

    loop {
        let items = app.build_menubar_menu(idx);
        let light = app.pal.light;
        let scale = app.scale;

        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        };

        let outcome = show_menubar_menu_with_expose(
            conn,
            screen_num,
            text,
            menu_icons,
            &items,
            ax,
            ay,
            scale,
            None,
            Some(light),
            Some(&mut repaint),
            &mb_screen_rects,
            idx,
        );

        match outcome {
            MenuOutcome::SwitchMenu(next) if next < 4 => {
                idx = next;
                continue;
            }
            MenuOutcome::Picked(id) => {
                dispatch_action(
                    &id, app, conn, screen_num, win, gc, depth, surf, text, mmc_icons, clip,
                );
                break;
            }
            _ => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn activate_list_row(
    snap: &str,
    row_key: &str,
    app: &mut CompMgmtApp,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    mmc_icons: &mut MmcIcons,
    clip: &mut ClipboardManager,
) {
    let Some(kind) = snapins::effective_kind(snap) else {
        return;
    };
    match kind {
        NodeKind::Folder => {
            app.select(row_key, Some(conn), screen_num, win);
        }
        NodeKind::Users if snap == "lusrmgr" => {
            app.select(row_key, Some(conn), screen_num, win);
        }
        NodeKind::Users => {
            open_account_props(
                snap, row_key, app, conn, screen_num, win, gc, depth, surf, text, mmc_icons, clip,
            );
        }
        NodeKind::Shares if snap == "fsmgmt" => {
            app.select(row_key, Some(conn), screen_num, win);
        }
        NodeKind::Shares if snap == "fsmgmt/shares" => {
            app.open_share_properties(row_key);
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn open_account_props(
    snap: &str,
    key: &str,
    app: &mut CompMgmtApp,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    mmc_icons: &mut MmcIcons,
    clip: &mut ClipboardManager,
) {
    let Some(users_snap) = app.users_snap.clone() else {
        return;
    };
    let pal = app.pal;
    let scale = app.scale;
    let sp = app.settings_page.clone();

    if snap == "lusrmgr/users" {
        if let Some(acct) = users_snap.account(key) {
            app.active_dialog = Some(display_props_title(&acct.name));
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            dialogs_local::show_account_properties_dialog(
                conn,
                screen_num,
                win,
                text,
                mmc_icons,
                clip,
                &pal,
                scale,
                AccountSubject::User(acct),
                sp.as_deref(),
                &mut repaint,
            );
            app.active_dialog = None;
        }
    } else if let Some(grp) = users_snap.group(key) {
        app.active_dialog = Some(display_props_title(&grp.name));
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        };
        dialogs_local::show_account_properties_dialog(
            conn,
            screen_num,
            win,
            text,
            mmc_icons,
            clip,
            &pal,
            scale,
            AccountSubject::Group(grp),
            sp.as_deref(),
            &mut repaint,
        );
        app.active_dialog = None;
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_action(
    id: &str,
    app: &mut CompMgmtApp,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    mmc_icons: &mut MmcIcons,
    clip: &mut ClipboardManager,
) {
    if let Some(snap) = id.strip_prefix("open:") {
        app.open_own_window(snap);
        return;
    }
    if let Some(snap) = id.strip_prefix("restart:") {
        app.restart_host(snap, conn, win);
        return;
    }
    if let Some(rest) = id.strip_prefix("host:") {
        if let Some((snap, act_id)) = rest.split_once(':') {
            if let Some(h) = app.hosts.get_mut(snap) {
                if h.state == HostState::Ready {
                    h.send(&format!("@TRIGGER {act_id}"));
                }
            }
        }
        return;
    }
    if let Some(theme_val) = id.strip_prefix("theme:") {
        let _ = app.set_option("theme", json!(theme_val), true, mmc_icons);
        return;
    }

    match id {
        "exit" => app.quit_requested = true,
        "back" => app.go_back(Some(conn), screen_num, win),
        "forward" => app.go_forward(Some(conn), screen_num, win),
        "up" => app.go_up(Some(conn), screen_num, win),
        "tree" => {
            let v = !app.settings.console_tree;
            let _ = app.set_option("console_tree", json!(v), true, mmc_icons);
        }
        "pane" => {
            let v = !app.settings.actions_pane;
            let _ = app.set_option("actions_pane", json!(v), true, mmc_icons);
        }
        "refresh" => app.refresh_current(),
        "open_taskmgr" => {
            app.open_taskmgr();
        }
        "sharing_advanced" => {
            app.open_sharing_settings();
        }
        "manage_accounts" => {
            app.open_manage_accounts();
        }
        "properties" => {
            let (snap, _) = CompMgmtApp::split_key(&app.current_key);
            let effective = match snap {
                "fsmgmt" => "fsmgmt/shares",
                "lusrmgr" => "lusrmgr/users",
                other => other,
            }
            .to_string();
            if let Some(acc) = app.current_account() {
                if effective == "fsmgmt/shares" {
                    app.open_share_properties(&acc);
                } else {
                    open_account_props(
                        &effective, &acc, app, conn, screen_num, win, gc, depth, surf, text,
                        mmc_icons, clip,
                    );
                }
            } else {
                app.trigger_hosted_std_action("properties");
            }
        }
        "customize" => {
            let pal = app.pal;
            let scale = app.scale;
            let init = CustomizeState {
                console_tree: app.settings.console_tree,
                toolbar: app.settings.toolbar,
                statusbar: app.settings.statusbar,
                actions_pane: app.settings.actions_pane,
            };
            app.active_dialog = Some(i18n::tr("Customize View").to_owned());
            let mut on_toggle = |k: &str, v: bool, txt: &mut TextEngine| {
                let _ = app.set_option(k, json!(v), true, mmc_icons);
                app.render(surf, txt, mmc_icons);
                app.sync_host_slots(conn);
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            let mut noop_expose = || {};
            dialogs_local::show_customize_dialog(
                conn,
                screen_num,
                win,
                text,
                &pal,
                scale,
                init,
                &mut on_toggle,
                &mut noop_expose,
            );
            app.active_dialog = None;
        }
        "help" | "about" => {
            let light = app.pal.light;
            let scale = app.scale;
            app.active_dialog = Some(i18n::tr("About Computer Management").to_owned());
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            dialogs_local::show_about_compmgmt(
                conn,
                screen_num,
                win,
                text,
                scale,
                light,
                &mut repaint,
            );
            app.active_dialog = None;
        }
        _ => {}
    }
}

fn find_menu_action_id(items: &[MenuItem], target_text: &str) -> Option<String> {
    for it in items {
        match it {
            MenuItem::Action {
                id,
                label,
                enabled: true,
                ..
            } if label.eq_ignore_ascii_case(target_text) => return Some(id.clone()),
            MenuItem::Submenu { items, .. } => {
                if let Some(found) = find_menu_action_id(items, target_text) {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

fn copy_selected_text(app: &CompMgmtApp) -> Option<String> {
    let (snap, _) = CompMgmtApp::split_key(&app.current_key);
    if snap == "perfmon" {
        let rows = app.perf.rows();
        if let Some(i) = app.perf_selected {
            if let Some((k, v)) = rows.get(i) {
                return Some(format!("{}\t{v}", i18n::tr(k)));
            }
        }
        return None;
    }
    let effective = app.table_snap_shown.as_deref().unwrap_or(snap);
    let lp = app.list_pages.get(effective)?;
    let sel = lp.selected.as_deref()?;
    let row = lp.rows.iter().find(|r| r.key == sel)?;
    Some(row.cols.join("\t"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_settings_load_survives_corrupt_and_hostile_files() {
        let dir = std::env::temp_dir().join(format!("nfua-compmgmt-settings-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let cases: [&[u8]; 7] = [
            b"",
            b"{\"theme\": \"dark\", \"actions_pane\":",
            b"[1, 2, 3]",
            b"null",
            b"\xff\xfe\x00 not utf-8",
            b"{\"theme\": \"../../etc/passwd\", \"console_tree\": \"yes\", \"toolbar\": 0}",
            b"{\"theme\": \"light\", \"statusbar\": false}",
        ];
        for (i, body) in cases.iter().enumerate() {
            let p = dir.join(format!("s{i}.json"));
            fs::write(&p, body).unwrap();
            let s = AppSettings::load(&p);
            assert!(matches!(s.theme.as_str(), "follow" | "dark" | "light"), "case {i}");
            if i < 6 {
                assert_eq!(s.theme, "follow", "case {i}");
                assert!(s.console_tree && s.toolbar && s.statusbar && s.actions_pane, "case {i}");
            } else {
                assert_eq!(s.theme, "light");
                assert!(!s.statusbar);
            }
        }
        // Missing file and a directory in place of the file: defaults, no panic.
        assert_eq!(AppSettings::load(&dir.join("missing.json")).theme, "follow");
        assert_eq!(AppSettings::load(&dir).theme, "follow");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_idle_main_loop_sleeps_without_timeout() {
        let dir = std::env::temp_dir().join(format!("nfua-compmgmt-idle-{}", std::process::id()));
        let mut app = CompMgmtApp::new_isolated(dir.join("settings.json"), crate::build_keys(), 2.0);
        // A page without live counters, no snap-ins, wake pipe + inotify present: infinite sleep.
        app.current_key = "fsmgmt/shares".to_string();
        assert_eq!(idle_poll_timeout(&app, true, true, false), -1);
        // Fallbacks only when the event sources are missing.
        assert_eq!(idle_poll_timeout(&app, true, false, false), 400);
        assert_eq!(idle_poll_timeout(&app, false, true, false), 100);
        app.bg_running = 1;
        assert_eq!(idle_poll_timeout(&app, false, true, false), 25);
        assert_eq!(idle_poll_timeout(&app, true, true, false), -1, "workers wake the pipe");
        app.bg_running = 0;
        assert_eq!(idle_poll_timeout(&app, true, true, true), 1000);
        // Performance / Overview: wake for the next 1 s counter tick only.
        app.current_key = "perfmon".to_string();
        app.last_perf_tick = Instant::now();
        let t = idle_poll_timeout(&app, true, true, false);
        assert!((900..=1000).contains(&t), "{t}");
        app.last_perf_tick = Instant::now() - Duration::from_secs(5);
        assert_eq!(idle_poll_timeout(&app, true, true, false), 0);
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_node_state() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let tmp = std::env::temp_dir().join(format!(
            "nfua-compmgmt-scale-test-{}.json",
            std::process::id()
        ));
        let mut app = CompMgmtApp::new_isolated(tmp.clone(), crate::build_keys(), 2.0);
        app.current_key = "perfmon".to_string();
        let mut icons = MmcIcons::new();
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            app.scale = ch.new;
            icons.clear();
            let w = (1000.0 * ch.new).round() as u32;
            let h = (660.0 * ch.new).round() as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            app.render(&mut surf, &mut text, &mut icons);
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert_eq!(app.current_key, "perfmon");
        }
        let src = include_str!("ui.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, win.root, win.window, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn table_col_clamping_and_scrollbar_clamp_on_resize() {
        let cols = CompMgmtApp::compute_table_col_widths(120, 5, &[0.2, 0.2, 0.3, 0.09, 0.21], 1.0);
        assert_eq!(cols.len(), 5);
        assert!(cols.iter().sum::<i32>() <= 120);
        assert_eq!(cols[4], 0);

        let dir = std::env::temp_dir().join(format!("nfua-compmgmt-sb-{}", std::process::id()));
        let mut app = CompMgmtApp::new_isolated(dir.join("s.json"), crate::build_keys(), 1.0);
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = MmcIcons::new();
        app.current_key = "compmgmt".to_string();
        app.content_scroll = 250;
        let mut surf = ShmSurface::new_offscreen(1000, 320);
        app.render(&mut surf, &mut text, &mut icons);
        assert!(app.content_vscroll.is_some());
        if let Some(sb) = app.content_vscroll {
            assert!(sb.thumb_h >= VScrollbar::min_thumb_px(sb.track_w, sb.track_h));
            assert!(sb.hit_w >= 16);
        }
        // Resize grow to eliminate overflow resets content_scroll cleanly
        let mut surf_tall = ShmSurface::new_offscreen(1400, 2400);
        app.render(&mut surf_tall, &mut text, &mut icons);
        assert!(app.content_vscroll.is_none());
        assert_eq!(app.content_scroll, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn isolated_constructor_spawns_zero_host_probes() {
        let dir = std::env::temp_dir().join(format!("nfua-compmgmt-iso-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut app = CompMgmtApp::new_isolated(dir.join("s.json"), crate::build_keys(), 1.0);
        assert!(app.isolated_mode);
        app.refresh_current();
        std::thread::sleep(Duration::from_millis(30));
        assert!(app.bg_rx.try_recv().is_err(), "isolated mode must never enqueue background host probes");
        assert!(app.active_services_count.is_none());
        assert!(app.users_snap.is_none());
        assert!(app.shares_snap.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
