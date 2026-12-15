//! Modern native X11 Rust Task Scheduler UI (`nfua-tasksched-rs`).
//!
//! Layout:
//! - Clean Top Header Bar: title + live Active/Disabled/Failed summary pills,
//!   rounded live search box, filter chips (`All` | `My Tasks` | `System Timers` | `Cron` | `At Login`),
//!   primary `+ New Task` pill button, `Refresh`, inspector toggle, and overflow menu.
//! - Main Task Card List (`62 lpx` cards) with status dot, source badge, human-readable
//!   schedule & relative next-run countdown, last-run result badge, inline `Run`/`Stop`
//!   pill button, and inline pill Enable/Disable toggle switch.
//! - Resizable Right-Hand Inspector Drawer with `Details` & `History` tabs, full command
//!   code block, schedule directives, next/last run cards, editability badge, and action bar.
//! - Preserves 100% of backend, IPC (`STATUS`/`SELECT`/`CREATE`/`ACTION`/`SET`/`DO`/`PING`/`QUIT`),
//!   Computer Management `--embed-into`, `--shot` / `--shot-create`, and agent-session guards.

use crate::dialogs::{self, BtnKind, Rect, TaskDialogOutcome, TaskDialogState, TextField};
use crate::model::{self, Changes, HistoryRow, OverviewRun, OverviewSummary, Snapshot, Task, Tools};
use crate::sched;
use crate::theme_ts::{self, GlyphKind, Rgb, TsPalette};
use crate::units::{self, TaskSpec};
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config::{self, ConfigStore};
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self as common_dialogs, AboutInfo, ConfirmOpts};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::table_cols::col_visible;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, ThemeCache, ThemeMode, ThemeTarget, UiStyle};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use std::env;
use std::io::{self, BufRead, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, BackPixmap, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, CreateGCAux,
    CreateWindowAux, EventMask, Gravity, KeyButMask, PropMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const TITLE: &str = "Task Scheduler";
const XK_F5: u32 = 0xffc2;
/// One wheel notch scrolls three 20 lpx lines (the shell's 3-lines-per-notch setting);
/// one line per notch needed ~150 notches to get through a 44-task list.
const WHEEL_STEP_LPX: i32 = 60;
const XK_KP_ENTER: u32 = 0xff8d;

#[derive(Debug, Clone)]
pub struct EmbedSpec {
    pub slot: u32,
    pub top: u32,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub select: Option<String>,
    pub create: Option<TaskSpec>,
    pub embed: Option<EmbedSpec>,
    pub standalone: bool,
    pub theme_override: Option<String>,
    pub shot_path: Option<PathBuf>,
    pub shot_create_path: Option<PathBuf>,
}

pub fn build_keys() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            "Theme: follow the shell (apps key), or pin Dark / Light",
        ),
    );
    keys.insert(
        "style",
        KeySpec::word(
            "follow",
            &["follow", "classic", "modern"],
            "Corner style: follow shell, Classic sharp, or Modern rounded",
        ),
    );
    keys.insert(
        "actions_pane",
        KeySpec::bool(true, "Details card at the bottom"),
    );
    keys.insert(
        "refresh",
        KeySpec::Action {
            help: "read every task again (Refresh)".to_string(),
        },
    );
    keys
}

pub fn default_settings() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("theme".to_string(), json!("follow"));
    m.insert("style".to_string(), json!("follow"));
    m.insert("actions_pane".to_string(), json!(true));
    m
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavNode {
    Root,
    Library,
    Folder(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskFilter {
    All,
    MyTasks,
    SystemTimers,
    Cron,
    AtLogin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFilter {
    Active,
    Disabled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragState {
    None,
    InspectorSplit,
    ListScroll { grab_off: i32 },
    InspectorScroll { grab_off: i32 },
}

#[derive(Default)]
struct LayoutHits {
    // Header Row 1
    status_pills: Vec<(StatusFilter, Rect)>,
    new_task_btn: Rect,
    refresh_btn: Rect,
    inspector_btn: Rect,
    more_btn: Rect,
    // Header Row 2
    filter_chips: Vec<(TaskFilter, Rect)>,
    search_rect: Rect,
    search_clear_btn: Rect,
    // Main list
    list_rect: Rect,
    list_vscroll: Option<VScrollbar>,
    task_cards: Vec<(String, Rect)>,
    card_toggle_btns: Vec<(String, bool, Rect)>, // (task_id, currently_enabled, rect)
    card_run_btns: Vec<(String, bool, Rect)>,    // (task_id, currently_running, rect)
    clear_filters_btn: Rect,
    // Inspector drawer
    inspector_split: Rect,
    inspector_rect: Rect,
    inspector_vscroll: Option<VScrollbar>,
    inspector_tabs: Vec<(usize, Rect)>, // 0=Details, 1=History
    inspector_actions: Vec<(String, Rect, bool)>,
    recent_run_rows: Vec<(String, Rect)>,
}

pub fn task_is_failed(t: &Task) -> bool {
    if t.running {
        return false;
    }
    if let Some(c) = t.last_code {
        if c != 0 && c != 0x41301 && c != 0x41303 {
            return true;
        }
    }
    let low = t.last_result.to_ascii_lowercase();
    low.starts_with("exit code")
        || low.starts_with("failed")
        || low.contains("terminated")
        || low.contains("ended by a signal")
        || low.contains("started too often")
}

fn format_relative_next(next_run: Option<f64>) -> Option<String> {
    crate::i18n::format_relative_next(next_run)
}

/// Header line of a History card: `Category · time (Info #102 c133b681)`; the
/// parenthesised part only lists what is known and is left out when empty.
fn history_meta(row: &HistoryRow) -> String {
    let mut extra: Vec<String> = Vec::new();
    if !row.op.is_empty() {
        extra.push(crate::i18n::history_op_tr(&row.op).into_owned());
    }
    if row.event_id > 0 {
        extra.push(format!("#{}", row.event_id));
    }
    if !row.correlation.is_empty() {
        extra.push(row.correlation.clone());
    }
    let cat = crate::i18n::history_category_tr(&row.category);
    let when = sched::format_datetime(Some(row.time));
    if extra.is_empty() {
        format!("{cat} · {when}")
    } else {
        format!("{cat} · {when} ({})", extra.join(" "))
    }
}

fn source_badge(t: &Task, pal: &TsPalette) -> (&'static str, Rgb, Rgb) {
    if t.owned {
        (crate::i18n::tr("My Task"), pal.accent_soft, pal.accent)
    } else if t.kind == "timer" && t.scope == "user" {
        (crate::i18n::tr("User Timer"), pal.cyan_bg, pal.cyan_fg)
    } else if t.kind == "timer" {
        (crate::i18n::tr("Systemd"), pal.muted_bg, pal.text_dim)
    } else if t.kind == "cron" {
        (crate::i18n::tr("Cron"), pal.amber_bg, pal.amber_fg)
    } else {
        (crate::i18n::tr("Login"), pal.violet_bg, pal.violet_fg)
    }
}

fn editability_badge(t: &Task, pal: &TsPalette) -> (&'static str, Rgb, Rgb) {
    if t.owned {
        (crate::i18n::tr("Editable · My Task"), pal.emerald_bg, pal.emerald_fg)
    } else if t.kind == "timer" && t.scope == "system" {
        if t.has_op("change") {
            (crate::i18n::tr("System Timer · Drop-in (Polkit)"), pal.amber_bg, pal.amber_fg)
        } else {
            (crate::i18n::tr("Read-only System Timer"), pal.muted_bg, pal.muted_fg)
        }
    } else if t.kind == "timer" {
        (crate::i18n::tr("User Timer · Drop-in Editable"), pal.cyan_bg, pal.cyan_fg)
    } else if t.kind == "cron" && t.has_op("change") {
        if t.admin {
            (crate::i18n::tr("System Cron · Editable (Polkit)"), pal.amber_bg, pal.amber_fg)
        } else {
            (crate::i18n::tr("User Cron · Editable"), pal.amber_bg, pal.amber_fg)
        }
    } else if t.kind == "cron" {
        (crate::i18n::tr("Read-only Cron"), pal.muted_bg, pal.muted_fg)
    } else {
        (crate::i18n::tr("At Login · Managed by NFUA Startup"), pal.violet_bg, pal.violet_fg)
    }
}

fn trigger_type_label(t: &Task) -> &'static str {
    if t.kind == "cron" {
        return crate::i18n::tr("Cron schedule");
    }
    if t.kind == "logon" {
        return crate::i18n::tr("XDG Autostart (Login)");
    }
    let has_cal = t.triggers.iter().any(|(_, r)| r.contains("OnCalendar"));
    let has_boot = t.triggers.iter().any(|(_, r)| r.contains("OnBoot"));
    let has_startup = t.triggers.iter().any(|(_, r)| r.contains("OnStartup"));
    match (has_cal, has_boot, has_startup) {
        (true, false, false) => crate::i18n::tr("Calendar timer (OnCalendar)"),
        (false, true, false) => crate::i18n::tr("Boot monotonic timer (OnBootSec)"),
        (false, false, true) => crate::i18n::tr("Login monotonic timer (OnStartupSec)"),
        (true, _, _) => crate::i18n::tr("Calendar + Monotonic timer"),
        _ => crate::i18n::tr("Systemd timer"),
    }
}

fn filter_for_task(t: &Task) -> TaskFilter {
    if t.owned || t.folder.is_empty() {
        TaskFilter::MyTasks
    } else if t.kind == "timer" {
        TaskFilter::SystemTimers
    } else if t.kind == "cron" || t.folder == "Cron" {
        TaskFilter::Cron
    } else {
        TaskFilter::AtLogin
    }
}

pub struct AppState {
    pub tools: Tools,
    pub changes: Changes,
    pub cfg: ConfigStore,
    pub theme_cache: ThemeCache,
    pub theme_override: Option<String>,
    pub scale: f32,
    pub width: i32,
    pub height: i32,
    pub embedded: bool,
    pub show_actions: bool,
    pub nav: NavNode,
    pub filter: TaskFilter,
    pub status_filter: Option<StatusFilter>,
    pub search: TextField,
    pub search_focused: bool,
    pub selected_task_id: Option<String>,
    pub inspector_tab: usize, // 0=Details, 1=History
    pub inspector_h: i32,
    /// Height of the card list as last rendered (0 before the first frame).
    pub list_view_h: i32,
    pub list_scroll_y: i32,
    pub inspector_scroll_y: i32,
    pub snap: Snapshot,
    pub runs: Vec<OverviewRun>,
    pub summary: OverviewSummary,
    pub history_for: Option<String>,
    pub history_rows: Option<Vec<HistoryRow>>,
    pub scans: usize,
    pub events: usize,
    pub hover_pt: Option<(i32, i32)>,
    pub drag: DragState,
    pub last_click: Option<(String, Instant)>,
    pub next_wake: Option<Instant>,
    pub pending_rescan_at: Option<Instant>,
    pub quit: bool,
}

impl AppState {
    pub fn new(opts: &RunOptions, scale: f32, width: i32, height: i32) -> Self {
        let tools = Tools::new();
        let changes = Changes::new(tools.clone());
        let cfg = ConfigStore::new(model::settings_path(), default_settings());
        let theme_cache = ThemeCache::new();
        let show_actions = cfg
            .data
            .get("actions_pane")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let st_disk = config::read(&model::state_path());
        let mut inspector_h = theme_ts::px(248, scale);
        if let Some(h) = st_disk.get("inspector_h").and_then(Value::as_i64) {
            if (140..1200).contains(&h) {
                inspector_h = h as i32;
            }
        }

        let snap = model::scan(&tools);
        let (runs, summary) = model::overview(&tools, &snap, 24 * 3600);
        let next_wake = compute_next_wake(&snap);

        let mut app = Self {
            tools,
            changes,
            cfg,
            theme_cache,
            theme_override: opts.theme_override.clone(),
            scale,
            width,
            height,
            embedded: opts.embed.is_some(),
            show_actions,
            nav: NavNode::Root,
            filter: TaskFilter::All,
            status_filter: None,
            search: TextField::new("", false),
            search_focused: false,
            selected_task_id: None,
            inspector_tab: 0,
            inspector_h,
            list_view_h: 0,
            list_scroll_y: 0,
            inspector_scroll_y: 0,
            snap,
            runs,
            summary,
            history_for: None,
            history_rows: None,
            scans: 1,
            events: 0,
            hover_pt: None,
            drag: DragState::None,
            last_click: None,
            next_wake,
            pending_rescan_at: None,
            quit: false,
        };
        let list = app.visible_tasks();
        app.selected_task_id = list.first().map(|t| t.id.clone());
        app
    }

    pub fn effective_mode(&self) -> ThemeMode {
        if let Some(ref ov) = self.theme_override {
            if let Some(m) = ThemeMode::from_str_opt(ov) {
                return m;
            }
        }
        let pin = self
            .cfg
            .data
            .get("theme")
            .and_then(Value::as_str)
            .unwrap_or("follow");
        match pin {
            "dark" => ThemeMode::Dark,
            "light" => ThemeMode::Light,
            _ => self.theme_cache.snapshot().mode(ThemeTarget::Apps),
        }
    }

    pub fn effective_ui_style(&self) -> UiStyle {
        let pin = self
            .cfg
            .data
            .get("style")
            .and_then(Value::as_str)
            .unwrap_or("follow");
        match pin {
            "classic" => UiStyle::Classic,
            "modern" => UiStyle::Modern,
            _ => theme::effective_ui_style(units::APP),
        }
    }

    pub fn palette(&self) -> TsPalette {
        TsPalette::for_style_live(
            self.effective_mode(),
            self.effective_ui_style(),
            &self.theme_cache.snapshot().accent,
        )
    }

    pub fn summary_counts(&self) -> (usize, usize, usize) {
        let mut active = 0usize;
        let mut disabled = 0usize;
        let mut failed = 0usize;
        for t in &self.snap.tasks {
            if task_is_failed(t) {
                failed += 1;
            }
            if t.enabled {
                active += 1;
            } else {
                disabled += 1;
            }
        }
        (active, disabled, failed)
    }

    pub fn rescan(&mut self) {
        let keep = self.selected_task_id.clone();
        self.snap = model::scan(&self.tools);
        let (runs, summ) = model::overview(&self.tools, &self.snap, 24 * 3600);
        self.runs = runs;
        self.summary = summ;
        self.scans += 1;
        self.next_wake = compute_next_wake(&self.snap);
        self.history_for = None;
        self.history_rows = None;

        let list = self.visible_tasks();
        if let Some(ref k) = keep {
            if list.iter().any(|t| &t.id == k) {
                self.selected_task_id = Some(k.clone());
            } else {
                self.selected_task_id = list.first().map(|t| t.id.clone());
            }
        } else {
            self.selected_task_id = list.first().map(|t| t.id.clone());
        }
        self.ensure_history_if_needed();
    }

    pub fn current_task(&self) -> Option<&Task> {
        let id = self.selected_task_id.as_deref()?;
        self.snap.get(id)
    }

    pub fn visible_tasks(&self) -> Vec<&Task> {
        let q = self.search.value.trim().to_lowercase();
        let matches_filter = |t: &&Task| -> bool {
            let cat_ok = match self.filter {
                TaskFilter::All => true,
                TaskFilter::MyTasks => t.owned || t.folder.is_empty(),
                TaskFilter::SystemTimers => t.kind == "timer" && !t.owned,
                TaskFilter::Cron => t.kind == "cron" || t.folder == "Cron",
                TaskFilter::AtLogin => t.kind == "logon" || t.folder == "At log on",
            };
            if !cat_ok {
                return false;
            }
            if let Some(sf) = self.status_filter {
                let st_ok = match sf {
                    StatusFilter::Active => t.enabled && !task_is_failed(t),
                    StatusFilter::Disabled => !t.enabled,
                    StatusFilter::Failed => task_is_failed(t),
                };
                if !st_ok {
                    return false;
                }
            }
            if !q.is_empty() {
                let raw_trig = t.trigger_text();
                let tr_trig = crate::i18n::translate_sched_text(&raw_trig);
                let in_name = t.name.to_lowercase().contains(&q);
                let in_unit = t.unit.to_lowercase().contains(&q);
                let in_desc = t.description.to_lowercase().contains(&q);
                let in_trig = raw_trig.to_lowercase().contains(&q)
                    || tr_trig.to_lowercase().contains(&q);
                let in_raw = t.raw.to_lowercase().contains(&q);
                let in_act = t
                    .actions
                    .iter()
                    .any(|a| units::action_text(a).to_lowercase().contains(&q));
                if !(in_name || in_unit || in_desc || in_trig || in_raw || in_act) {
                    return false;
                }
            }
            true
        };

        let filtered: Vec<&Task> = self.snap.tasks.iter().filter(matches_filter).collect();
        // Order: running -> failed -> enabled timers via model::active_order -> other enabled -> disabled
        let mut running: Vec<&Task> = Vec::new();
        let mut failed: Vec<&Task> = Vec::new();
        let mut active_timers: Vec<&Task> = Vec::new();
        let mut other_enabled: Vec<&Task> = Vec::new();
        let mut disabled: Vec<&Task> = Vec::new();

        for t in filtered {
            if t.running {
                running.push(t);
            } else if task_is_failed(t) {
                failed.push(t);
            } else if t.enabled && t.kind == "timer" {
                active_timers.push(t);
            } else if t.enabled {
                other_enabled.push(t);
            } else {
                disabled.push(t);
            }
        }
        let sort_alpha = |v: &mut Vec<&Task>| {
            v.sort_by_key(|a| a.name.to_lowercase());
        };
        sort_alpha(&mut running);
        sort_alpha(&mut failed);
        let ordered_timers = model::active_order(active_timers);
        sort_alpha(&mut other_enabled);
        sort_alpha(&mut disabled);

        let mut out = Vec::with_capacity(
            running.len() + failed.len() + ordered_timers.len() + other_enabled.len() + disabled.len(),
        );
        out.extend(running);
        out.extend(failed);
        out.extend(ordered_timers);
        out.extend(other_enabled);
        out.extend(disabled);
        out
    }

    pub fn select_filter(&mut self, filter: TaskFilter) {
        self.filter = filter;
        self.nav = match filter {
            TaskFilter::All => NavNode::Root,
            TaskFilter::MyTasks => NavNode::Library,
            TaskFilter::SystemTimers => NavNode::Folder("System timers".to_string()),
            TaskFilter::Cron => NavNode::Folder("Cron".to_string()),
            TaskFilter::AtLogin => NavNode::Folder("At log on".to_string()),
        };
        self.list_scroll_y = 0;
        self.inspector_scroll_y = 0;
        self.history_for = None;
        let list = self.visible_tasks();
        if !list
            .iter()
            .any(|t| Some(t.id.as_str()) == self.selected_task_id.as_deref())
        {
            self.selected_task_id = list.first().map(|t| t.id.clone());
        }
        self.ensure_history_if_needed();
    }

    pub fn select_nav(&mut self, node: NavNode) {
        self.nav = node.clone();
        self.filter = match &node {
            NavNode::Root => TaskFilter::All,
            NavNode::Library => TaskFilter::MyTasks,
            NavNode::Folder(f) => match f.as_str() {
                "Cron" => TaskFilter::Cron,
                "At log on" => TaskFilter::AtLogin,
                _ => TaskFilter::SystemTimers,
            },
        };
        self.list_scroll_y = 0;
        self.inspector_scroll_y = 0;
        self.history_for = None;
        let list = self.visible_tasks();
        self.selected_task_id = list.first().map(|t| t.id.clone());
        self.ensure_history_if_needed();
    }

    pub fn select_task_by_id(&mut self, tid: &str) -> bool {
        let Some(t) = self.snap.get(tid).cloned() else {
            return false;
        };
        self.nav = if t.folder.is_empty() {
            NavNode::Library
        } else {
            NavNode::Folder(t.folder.clone())
        };
        let target_filter = filter_for_task(&t);
        if self.filter != TaskFilter::All && self.filter != target_filter {
            self.filter = target_filter;
        }
        self.status_filter = None;
        self.selected_task_id = Some(t.id.clone());
        self.inspector_scroll_y = 0;
        self.history_for = None;
        self.ensure_history_if_needed();
        self.scroll_selected_into_view();
        true
    }

    fn scroll_selected_into_view(&mut self) {
        let Some(ref sel) = self.selected_task_id else {
            return;
        };
        let list = self.visible_tasks();
        let Some(idx) = list.iter().position(|t| &t.id == sel) else {
            return;
        };
        // Same geometry as `render_task_cards` (table body below header: row_h 44 lpx, stride 44 lpx).
        let pad = 0;
        let card_h = theme_ts::px(44, self.scale);
        let stride = card_h;
        let view_h = if self.list_view_h > 0 {
            self.list_view_h
        } else {
            (self.height - theme_ts::px(380, self.scale)).max(stride)
        };
        self.list_scroll_y = scroll_to_show(self.list_scroll_y, idx, pad, card_h, stride, view_h);
    }

    pub fn ensure_history_if_needed(&mut self) {
        if self.inspector_tab != 1 {
            return;
        }
        let Some(t) = self.current_task().cloned() else {
            self.history_for = None;
            self.history_rows = None;
            return;
        };
        if self.history_for.as_deref() == Some(&t.id) {
            return;
        }
        self.history_for = Some(t.id.clone());
        self.history_rows = model::history(&self.tools, &t, 300);
    }

    pub fn allowed(&self, key: &str, t: Option<&Task>) -> bool {
        if matches!(key, "basic" | "create" | "refresh" | "help") {
            return true;
        }
        let Some(task) = t else {
            return false;
        };
        match key {
            "properties" => true,
            "run" => task.has_op("run") && !task.running,
            "end" => task.has_op("end") && task.running,
            "enable" => task.has_op("enable") && !task.enabled,
            "disable" => task.has_op("disable") && task.enabled,
            other => task.has_op(other),
        }
    }

    pub fn status_json(&self) -> Map<String, Value> {
        let mut st = Map::new();
        st.insert("visible".into(), json!(true));
        st.insert("scans".into(), json!(self.scans));
        st.insert("events".into(), json!(self.events));
        st.insert(
            "folder".into(),
            match &self.nav {
                NavNode::Root => Value::Null,
                NavNode::Library => json!("Task Scheduler Library"),
                NavNode::Folder(f) => json!(f),
            },
        );
        st.insert(
            "selected".into(),
            match &self.selected_task_id {
                Some(id) => json!(id),
                None => Value::Null,
            },
        );
        st.insert("counts".into(), Value::Object(self.snap.counts()));
        st.insert("errors".into(), json!(self.snap.errors));
        st.insert("dialogs".into(), json!([]));
        st.insert("actions_pane".into(), json!(self.show_actions));
        let mut tf = nfua_common_rs::theme::status_fields(ThemeTarget::Apps);
        let eff = self.effective_mode();
        tf.insert("theme".into(), json!(eff.as_str()));
        tf.insert("mode".into(), json!(eff.as_str()));
        tf.insert("ui_style".into(), json!(self.effective_ui_style().as_str()));
        tf.insert("has_light".into(), json!(true));
        for (k, v) in tf {
            st.insert(k, v);
        }
        st
    }

    pub fn set_theme(&mut self, which: &str) {
        self.theme_override = None;
        let mut m = Map::new();
        m.insert("theme".into(), json!(which));
        let _ = self.cfg.change(&m);
    }

    pub fn set_style(&mut self, which: &str) {
        let mut m = Map::new();
        m.insert("style".into(), json!(which));
        let _ = self.cfg.change(&m);
    }

    pub fn set_actions_pane(&mut self, on: bool, save: bool) {
        self.show_actions = on;
        if save && !self.embedded {
            let mut m = Map::new();
            m.insert("actions_pane".into(), json!(on));
            let _ = self.cfg.change(&m);
        }
    }

    fn save_splitters(&self) {
        if self.embedded {
            return;
        }
        let mut patch = Map::new();
        patch.insert("inspector_h".into(), json!(self.inspector_h));
        let _ = config::merge_write(&model::state_path(), &patch, &[], false);
    }
}

/// List scroll offset that shows card `idx` fully (with its outer padding), moving as
/// little as possible. The old estimate ignored the top padding and guessed the list
/// height from the window, so Down to the last card could leave it cut off.
fn scroll_to_show(cur: i32, idx: usize, pad: i32, card_h: i32, stride: i32, view_h: i32) -> i32 {
    let top = pad + idx as i32 * stride;
    let bottom = top + card_h;
    if top - pad < cur {
        (top - pad).max(0)
    } else if bottom + pad > cur + view_h {
        (bottom + pad - view_h).max(0)
    } else {
        cur
    }
}

/// Shortest gap between two automatic "a timer just elapsed" rescans. A full scan costs
/// about a second on the UI thread, so a timer that fires every few seconds must not
/// turn the idle window into a rescan loop; the D-Bus watcher still reports real changes.
const MIN_AUTO_RESCAN_S: f64 = 15.0;

fn next_wake_delay(next_epoch: f64, now_epoch: f64) -> f64 {
    let d = next_epoch - now_epoch + 1.5;
    if d.is_nan() {
        return 86400.0;
    }
    d.clamp(MIN_AUTO_RESCAN_S, 86400.0)
}

fn compute_next_wake(snap: &Snapshot) -> Option<Instant> {
    let nw = snap.next_wake()?;
    let delta = next_wake_delay(nw, sched::now_epoch());
    Some(Instant::now() + Duration::from_secs_f64(delta))
}

// ---------------------------------------------------------------------------
// Modern Rendering Engine
// ---------------------------------------------------------------------------

fn render_and_clamp(surf: &mut ShmSurface, text: &mut TextEngine, app: &mut AppState) -> LayoutHits {
    let mut hits = render_window(surf, text, app);
    let prev_list = app.list_scroll_y;
    let prev_insp = app.inspector_scroll_y;
    VScrollbar::clamp_to_optional(&mut app.list_scroll_y, hits.list_vscroll.as_ref());
    VScrollbar::clamp_to_optional(&mut app.inspector_scroll_y, hits.inspector_vscroll.as_ref());
    if app.list_scroll_y != prev_list || app.inspector_scroll_y != prev_insp {
        hits = render_window(surf, text, app);
    }
    hits
}

fn render_window(surf: &mut ShmSurface, text: &mut TextEngine, app: &AppState) -> LayoutHits {
    let mut hits = LayoutHits::default();
    let pal = app.palette();
    let s = app.scale;
    let wi = surf.width() as i32;
    let hi = surf.height() as i32;
    let bdr = theme_ts::px(1, s).max(1);
    let hover = |r: Rect| app.hover_pt.map(|(x, y)| r.contains(x, y)).unwrap_or(false);

    surf.clear(pal.canvas);

    // -----------------------------------------------------------------------
    // 1. Clean Top Header Bar (Row 1: Title + Summary Pills + Action Buttons,
    //    Row 2: Filter Chips + Rounded Live Search Input)
    // -----------------------------------------------------------------------
    let row1_h = theme_ts::px(52, s);
    let row2_h = theme_ts::px(46, s);
    let header_h = row1_h + row2_h;
    let pad_x = theme_ts::px(16, s);

    surf.fill_rect(0, 0, wi, header_h, pal.sidebar);
    surf.fill_rect(0, header_h - bdr, wi, bdr, pal.hairline);

    // Row 1 Right controls (laid out right-to-left first so summary pills know available width)
    let btn_h = theme_ts::px(30, s);
    let btn_y = (row1_h - btn_h) / 2;
    let gap = theme_ts::px(8, s);
    let mut rx = wi - pad_x;

    // Overflow `⋯` menu pill
    let icon_btn_w = theme_ts::px(32, s);
    rx -= icon_btn_w;
    hits.more_btn = Rect::new(rx, btn_y, icon_btn_w, btn_h);
    let btn_r = pal.radius(999, icon_btn_w, btn_h, s);
    {
        let hov = hover(hits.more_btn);
        theme_ts::fill_rounded_rect(
            surf,
            hits.more_btn.x,
            hits.more_btn.y,
            hits.more_btn.w,
            hits.more_btn.h,
            btn_r,
            if hov { pal.btn_hover } else { pal.btn_bg },
        );
        theme_ts::stroke_rounded_rect(
            surf,
            hits.more_btn.x,
            hits.more_btn.y,
            hits.more_btn.w,
            hits.more_btn.h,
            btn_r,
            bdr,
            if hov { pal.hairline_strong } else { pal.hairline },
        );
        let gsz = theme_ts::px(15, s);
        theme_ts::draw_glyph(
            surf,
            GlyphKind::MoreDots,
            hits.more_btn.x + (hits.more_btn.w - gsz) / 2,
            hits.more_btn.y + (hits.more_btn.h - gsz) / 2,
            gsz,
            pal.text_dim,
            &pal,
        );
    }

    // Inspector toggle button
    rx -= gap + icon_btn_w;
    hits.inspector_btn = Rect::new(rx, btn_y, icon_btn_w, btn_h);
    {
        let hov = hover(hits.inspector_btn);
        let bg = if app.show_actions {
            pal.accent_soft
        } else if hov {
            pal.btn_hover
        } else {
            pal.btn_bg
        };
        let bc = if app.show_actions {
            pal.accent
        } else if hov {
            pal.hairline_strong
        } else {
            pal.hairline
        };
        theme_ts::fill_rounded_rect(
            surf,
            hits.inspector_btn.x,
            hits.inspector_btn.y,
            hits.inspector_btn.w,
            hits.inspector_btn.h,
            btn_r,
            bg,
        );
        theme_ts::stroke_rounded_rect(
            surf,
            hits.inspector_btn.x,
            hits.inspector_btn.y,
            hits.inspector_btn.w,
            hits.inspector_btn.h,
            btn_r,
            bdr,
            bc,
        );
        let gsz = theme_ts::px(15, s);
        theme_ts::draw_glyph(
            surf,
            GlyphKind::Inspector,
            hits.inspector_btn.x + (hits.inspector_btn.w - gsz) / 2,
            hits.inspector_btn.y + (hits.inspector_btn.h - gsz) / 2,
            gsz,
            if app.show_actions { pal.accent } else { pal.text_dim },
            &pal,
        );
    }

    // Refresh pill button
    let show_ref_label = wi >= theme_ts::px(820, s);
    let ref_lbl = crate::i18n::tr("Refresh");
    let ref_w = if show_ref_label {
        theme_ts::px(88, s).max(
            theme_ts::measure_text(text, ref_lbl, FontRole::UiRegular, 11.5, s)
                + theme_ts::px(38, s),
        )
    } else {
        icon_btn_w
    };
    rx -= gap + ref_w;
    hits.refresh_btn = Rect::new(rx, btn_y, ref_w, btn_h);
    {
        let hov = hover(hits.refresh_btn);
        let ref_r = pal.radius(999, hits.refresh_btn.w, hits.refresh_btn.h, s);
        theme_ts::fill_rounded_rect(
            surf,
            hits.refresh_btn.x,
            hits.refresh_btn.y,
            hits.refresh_btn.w,
            hits.refresh_btn.h,
            ref_r,
            if hov { pal.btn_hover } else { pal.btn_bg },
        );
        theme_ts::stroke_rounded_rect(
            surf,
            hits.refresh_btn.x,
            hits.refresh_btn.y,
            hits.refresh_btn.w,
            hits.refresh_btn.h,
            ref_r,
            bdr,
            if hov { pal.hairline_strong } else { pal.hairline },
        );
        let gsz = theme_ts::px(14, s);
        if show_ref_label {
            let ix = hits.refresh_btn.x + theme_ts::px(11, s);
            theme_ts::draw_glyph(
                surf,
                GlyphKind::Refresh,
                ix,
                hits.refresh_btn.y + (btn_h - gsz) / 2,
                gsz,
                pal.text_dim,
                &pal,
            );
            let by = text.optical_baseline_y(hits.refresh_btn.y, btn_h, 11.5, s, FontRole::UiRegular);
            theme_ts::draw_text_baseline(
                surf,
                text,
                ref_lbl,
                (ix + gsz + theme_ts::px(6, s), by),
                (FontRole::UiRegular, 11.5, s),
                pal.text,
            );
        } else {
            theme_ts::draw_glyph(
                surf,
                GlyphKind::Refresh,
                hits.refresh_btn.x + (hits.refresh_btn.w - gsz) / 2,
                hits.refresh_btn.y + (btn_h - gsz) / 2,
                gsz,
                pal.text_dim,
                &pal,
            );
        }
    }

    // Bright Accent `+ New Task` Primary Pill Button
    let new_lbl = crate::i18n::tr("New Task");
    let new_w = theme_ts::px(112, s).max(
        theme_ts::measure_text(text, new_lbl, FontRole::UiBold, 12.0, s)
            + theme_ts::px(42, s),
    );
    rx -= gap + new_w;
    hits.new_task_btn = Rect::new(rx, btn_y, new_w, btn_h);
    {
        let hov = hover(hits.new_task_btn);
        let new_r = pal.radius(999, hits.new_task_btn.w, hits.new_task_btn.h, s);
        theme_ts::fill_rounded_rect(
            surf,
            hits.new_task_btn.x,
            hits.new_task_btn.y,
            hits.new_task_btn.w,
            hits.new_task_btn.h,
            new_r,
            if hov { pal.accent_hover } else { pal.accent },
        );
        let gsz = theme_ts::px(13, s);
        let ix = hits.new_task_btn.x + theme_ts::px(13, s);
        theme_ts::draw_glyph(
            surf,
            GlyphKind::Plus,
            ix,
            hits.new_task_btn.y + (btn_h - gsz) / 2,
            gsz,
            pal.on_accent,
            &pal,
        );
        let by = text.optical_baseline_y(hits.new_task_btn.y, btn_h, 12.0, s, FontRole::UiBold);
        theme_ts::draw_text_baseline(
            surf,
            text,
            new_lbl,
            (ix + gsz + theme_ts::px(6, s), by),
            (FontRole::UiBold, 12.0, s),
            pal.on_accent,
        );
    }

    // Row 1 Left: Logo + Title + Live Summary Pills (`Active`, `Disabled`, `Failed`)
    let logo_sz = theme_ts::px(22, s);
    theme_ts::draw_glyph(
        surf,
        GlyphKind::ClockLogo,
        pad_x,
        (row1_h - logo_sz) / 2,
        logo_sz,
        pal.accent,
        &pal,
    );
    let title_x = pad_x + logo_sz + theme_ts::px(10, s);
    let title_lbl = crate::i18n::tr(TITLE);
    let title_by = text.optical_baseline_y(0, row1_h, 15.5, s, FontRole::UiBold);
    theme_ts::draw_text_baseline(
        surf,
        text,
        title_lbl,
        (title_x, title_by),
        (FontRole::UiBold, 15.5, s),
        pal.text,
    );
    let title_w = theme_ts::measure_text(text, title_lbl, FontRole::UiBold, 15.5, s);

    let (cnt_active, cnt_disabled, cnt_failed) = app.summary_counts();
    let pill_h = theme_ts::px(24, s);
    let pill_y = (row1_h - pill_h) / 2;
    let mut px_cur = title_x + title_w + theme_ts::px(16, s);
    let pills_max_x = rx - theme_ts::px(12, s);

    let pill_specs = [
        (
            StatusFilter::Active,
            crate::i18n::format_summary_pill("active", cnt_active),
            pal.emerald_bg,
            pal.emerald_fg,
            pal.emerald,
        ),
        (
            StatusFilter::Disabled,
            crate::i18n::format_summary_pill("disabled", cnt_disabled),
            pal.muted_bg,
            pal.muted_fg,
            pal.text_muted,
        ),
        (
            StatusFilter::Failed,
            crate::i18n::format_summary_pill("failed", cnt_failed),
            if cnt_failed > 0 { pal.crimson_bg } else { pal.muted_bg },
            if cnt_failed > 0 { pal.crimson_fg } else { pal.text_muted },
            if cnt_failed > 0 { pal.crimson } else { pal.text_muted },
        ),
    ];
    for (sf, lbl, bg, fg, dot) in pill_specs {
        let est_w = theme_ts::measure_text(text, &lbl, FontRole::UiBold, 11.0, s)
            + theme_ts::px(28, s);
        if px_cur + est_w > pills_max_x {
            break;
        }
        let active_sf = app.status_filter == Some(sf);
        let bdr_col = if active_sf { Some(dot) } else { None };
        let w = theme_ts::draw_pill_badge(
            surf,
            text,
            px_cur,
            pill_y,
            pill_h,
            &lbl,
            bg,
            fg,
            Some(dot),
            bdr_col,
            11.0,
            s,
            pal.rounded,
        );
        hits.status_pills.push((sf, Rect::new(px_cur, pill_y, w, pill_h)));
        px_cur += w + theme_ts::px(7, s);
    }

    // Row 2 Left: Filter Chips (`All` | `My Tasks` | `System Timers` | `Cron` | `At Login`)
    let chip_h = theme_ts::px(28, s);
    let chip_y = row1_h + (row2_h - chip_h) / 2;
    let chip_gap = theme_ts::px(6, s);
    let chips = [
        (TaskFilter::All, crate::i18n::tr("All"), 56),
        (TaskFilter::MyTasks, crate::i18n::tr("My Tasks"), 88),
        (TaskFilter::SystemTimers, crate::i18n::tr("System Timers"), 120),
        (TaskFilter::Cron, crate::i18n::tr("Cron"), 64),
        (TaskFilter::AtLogin, crate::i18n::tr("At Login"), 84),
    ];
    let mut cx = pad_x;
    for (flt, lbl, min_lpx) in chips {
        let tw = theme_ts::measure_text(text, lbl, FontRole::UiBold, 11.5, s);
        let cw = theme_ts::px(min_lpx, s).max(tw + theme_ts::px(20, s));
        let cr = Rect::new(cx, chip_y, cw, chip_h);
        let active = app.filter == flt;
        let hov = hover(cr);
        let (bg, fg, stroke) = if active {
            (pal.accent, pal.on_accent, None)
        } else if hov {
            (pal.card_hover, pal.text, Some(pal.hairline_strong))
        } else {
            (pal.card, pal.text_dim, Some(pal.hairline))
        };
        let chip_r = pal.radius(999, cr.w, cr.h, s);
        theme_ts::fill_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, chip_r, bg);
        if let Some(bc) = stroke {
            theme_ts::stroke_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, chip_r, bdr, bc);
        }
        let role = if active {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let ltw = theme_ts::measure_text(text, lbl, role, 11.5, s);
        let chip_by = text.optical_baseline_y(cr.y, cr.h, 11.5, s, role);
        theme_ts::draw_text_baseline(
            surf,
            text,
            lbl,
            (cr.x + (cr.w - ltw) / 2, chip_by),
            (role, 11.5, s),
            fg,
        );
        hits.filter_chips.push((flt, cr));
        cx += cw + chip_gap;
    }

    // Row 2 Right: Rounded Live Search Input
    let max_sr = (wi - pad_x - cx - theme_ts::px(12, s)).max(theme_ts::px(60, s));
    let search_w = if max_sr >= theme_ts::px(140, s) {
        max_sr.min(theme_ts::px(310, s))
    } else {
        max_sr
    };
    let sr = Rect::new(wi - pad_x - search_w, chip_y, search_w, chip_h);
    hits.search_rect = sr;
    {
        let rad = pal.radius(999, sr.w, sr.h, s);
        theme_ts::fill_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, rad, pal.input_bg);
        let sb = if app.search_focused {
            (bdr * 2).max(2)
        } else {
            bdr
        };
        let sc = if app.search_focused {
            pal.accent
        } else if hover(sr) {
            pal.hairline_strong
        } else {
            pal.input_border
        };
        theme_ts::stroke_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, rad, sb, sc);

        let gsz = theme_ts::px(13, s);
        let gx = sr.x + theme_ts::px(10, s);
        theme_ts::draw_glyph(
            surf,
            GlyphKind::Search,
            gx,
            sr.y + (sr.h - gsz) / 2,
            gsz,
            if app.search_focused { pal.accent } else { pal.text_muted },
            &pal,
        );

        let clear_space = if !app.search.value.is_empty() {
            let clr_r = Rect::new(sr.x + sr.w - chip_h, sr.y, chip_h, chip_h);
            hits.search_clear_btn = clr_r;
            let xsz = theme_ts::px(12, s);
            theme_ts::draw_glyph(
                surf,
                GlyphKind::ClearX,
                clr_r.x + (clr_r.w - xsz) / 2,
                clr_r.y + (clr_r.h - xsz) / 2,
                xsz,
                if hover(clr_r) { pal.text } else { pal.text_muted },
                &pal,
            );
            chip_h
        } else {
            theme_ts::px(10, s)
        };

        let tx = gx + gsz + theme_ts::px(7, s);
        let tw_avail = (sr.x + sr.w - clear_space - tx).max(20);
        let lh = theme_ts::text_line_h(text, FontRole::UiRegular, 11.5, s);
        let ty = sr.y + (sr.h - lh) / 2;
        let s_by = text.optical_baseline_y(sr.y, sr.h, 11.5, s, FontRole::UiRegular);
        if app.search.value.is_empty() {
            dialogs::draw_clipped_text_baseline(
                surf,
                text,
                crate::i18n::tr("Search tasks, commands, timers..."),
                (tx, s_by, tw_avail),
                (FontRole::UiRegular, 11.5, s),
                pal.text_muted,
            );
            if app.search_focused {
                surf.fill_rect(tx, ty, bdr, lh, pal.accent);
            }
        } else {
            dialogs::draw_clipped_text_baseline(
                surf,
                text,
                &app.search.value,
                (tx, s_by, tw_avail),
                (FontRole::UiRegular, 11.5, s),
                pal.text,
            );
            if app.search_focused {
                let before = &app.search.value[..app.search.cursor.min(app.search.value.len())];
                let caret_x =
                    tx + theme_ts::measure_text(text, before, FontRole::UiRegular, 11.5, s);
                if caret_x < sr.x + sr.w - clear_space {
                    surf.fill_rect(caret_x, ty, bdr, lh, pal.accent);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // 2. Body Geometry (Card-Wrapped Task Table + Optional Bottom Details Card)
    // -----------------------------------------------------------------------
    let footer_h = theme_ts::px(26, s);
    let body_y = header_h;
    let body_h = (hi - header_h - footer_h).max(120);
    let outer_pad = theme_ts::px(12, s);
    let content_w = (wi - outer_pad * 2).max(theme_ts::px(260, s));
    let vsplit_h = theme_ts::px(10, s).max(6);

    let (table_card_r, insp_r_opt) = if app.show_actions {
        let min_insp = theme_ts::px(160, s);
        let max_insp = (body_h - outer_pad * 2 - vsplit_h - theme_ts::px(120, s)).max(min_insp);
        let insp_h = app.inspector_h.clamp(min_insp, max_insp);
        let table_h = (body_h - outer_pad * 2 - vsplit_h - insp_h).max(theme_ts::px(110, s));
        let t_r = Rect::new(outer_pad, body_y + outer_pad, content_w, table_h);
        let sp_y = t_r.y + t_r.h;
        let i_r = Rect::new(outer_pad, sp_y + vsplit_h, content_w, insp_h);
        (t_r, Some((sp_y, i_r)))
    } else {
        let table_h = (body_h - outer_pad * 2).max(theme_ts::px(110, s));
        (Rect::new(outer_pad, body_y + outer_pad, content_w, table_h), None)
    };

    let visible = app.visible_tasks();
    render_task_cards(surf, text, app, &visible, table_card_r, &pal, &mut hits);

    if let Some((sp_y, insp_r)) = insp_r_opt {
        let grip_w = theme_ts::px(44, s).min(content_w / 3);
        let grip_h = theme_ts::px(3, s).max(2);
        let grip_x = outer_pad + (content_w - grip_w) / 2;
        let grip_y = sp_y + (vsplit_h - grip_h) / 2;
        hits.inspector_split = Rect::new(
            outer_pad,
            sp_y - theme_ts::px(2, s),
            content_w,
            vsplit_h + theme_ts::px(4, s),
        );
        let sp_hov = hover(hits.inspector_split) || app.drag == DragState::InspectorSplit;
        theme_ts::fill_rounded_rect(
            surf,
            grip_x,
            grip_y,
            grip_w,
            grip_h,
            pal.radius(999, grip_w, grip_h, s),
            if sp_hov { pal.accent } else { pal.hairline_strong },
        );
        hits.inspector_rect = insp_r;
        render_inspector(surf, text, app, insp_r, &pal, &mut hits);
    }

    // -----------------------------------------------------------------------
    // 3. Slim Bottom Status Strip (uses 24h overview summary cleanly)
    // -----------------------------------------------------------------------
    let fy = hi - footer_h;
    surf.fill_rect(0, fy, wi, footer_h, pal.sidebar);
    surf.fill_rect(0, fy, wi, bdr, pal.hairline);
    let f_by = text.optical_baseline_y(fy, footer_h, 10.5, s, FontRole::UiRegular);

    let mut left_status = crate::i18n::format_tasks_count(visible.len(), app.snap.tasks.len());
    if let Some(sf) = app.status_filter {
        let tag = match sf {
            StatusFilter::Active => crate::i18n::tr("Active only"),
            StatusFilter::Disabled => crate::i18n::tr("Disabled only"),
            StatusFilter::Failed => crate::i18n::tr("Failed only"),
        };
        left_status.push_str(&format!(
            "  ·  {}",
            crate::i18n::tr("Filter: {0}").replace("{0}", tag)
        ));
    }
    if !app.snap.errors.is_empty() {
        left_status.push_str(&format!(
            "  ·  {}",
            crate::i18n::format_read_warnings(app.snap.errors.len())
        ));
    }
    let summ = &app.summary;
    let right_status = crate::i18n::format_overview_status(
        summ.total,
        summ.succeeded,
        summ.running,
        summ.stopped,
        summ.failed,
        &sched::format_time(app.snap.at, false),
    );
    let rw = theme_ts::measure_text(text, &right_status, FontRole::UiRegular, 10.5, s);
    let left_avail = (wi - pad_x * 2 - rw - theme_ts::px(16, s)).max(theme_ts::px(140, s));
    dialogs::draw_clipped_text_baseline(
        surf,
        text,
        &left_status,
        (pad_x, f_by, left_avail),
        (FontRole::UiRegular, 10.5, s),
        if !app.snap.errors.is_empty() {
            pal.amber_fg
        } else {
            pal.text_dim
        },
    );
    if rw + pad_x * 2 + theme_ts::px(160, s) <= wi {
        theme_ts::draw_text_baseline(
            surf,
            text,
            &right_status,
            (wi - pad_x - rw, f_by),
            (FontRole::UiRegular, 10.5, s),
            pal.text_muted,
        );
    }

    hits
}

/// The part of `rect` that lies between `bounds`' top and bottom edges (None if nothing).
fn clip_rows(rect: Rect, bounds: Rect) -> Option<Rect> {
    let y0 = rect.y.max(bounds.y);
    let y1 = (rect.y + rect.h).min(bounds.y + bounds.h);
    (y1 > y0).then(|| Rect::new(rect.x, y0, rect.w, y1 - y0))
}

/// A saved horizontal band of surface pixels: (x, y, w, h, BGRA bytes row by row).
type SavedBand = (i32, i32, i32, i32, Vec<u8>);

fn save_band(surf: &ShmSurface, x: i32, w: i32, y0: i32, y1: i32) -> SavedBand {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = x.clamp(0, sw);
    let x1 = (x + w).clamp(0, sw);
    let (y0, y1) = (y0.clamp(0, sh), y1.clamp(0, sh));
    if x1 <= x0 || y1 <= y0 {
        return (0, 0, 0, 0, Vec::new());
    }
    let px = surf.pixels();
    let row = (x1 - x0) as usize * 4;
    let mut out = Vec::with_capacity(row * (y1 - y0) as usize);
    for yy in y0..y1 {
        let off = (yy as usize * sw as usize + x0 as usize) * 4;
        if let Some(src) = px.get(off..off + row) {
            out.extend_from_slice(src);
        }
    }
    (x0, y0, x1 - x0, y1 - y0, out)
}

fn restore_band(surf: &mut ShmSurface, band: &SavedBand) {
    let (x, y, w, h, ref data) = *band;
    if w <= 0 || h <= 0 {
        return;
    }
    let sw = surf.width() as usize;
    let row = w as usize * 4;
    if data.len() != row * h as usize {
        return;
    }
    let px = surf.pixels_mut();
    for i in 0..h as usize {
        let off = ((y as usize + i) * sw + x as usize) * 4;
        if let Some(dst) = px.get_mut(off..off + row) {
            dst.copy_from_slice(&data[i * row..(i + 1) * row]);
        }
    }
}

fn status_pill_spec(t: &Task, pal: &TsPalette) -> (&'static str, Rgb, Rgb, Rgb) {
    if t.running {
        (crate::i18n::tr("Running"), pal.cyan_bg, pal.cyan_fg, pal.cyan)
    } else if !t.enabled {
        (crate::i18n::tr("Disabled"), pal.muted_bg, pal.muted_fg, pal.text_muted)
    } else {
        (crate::i18n::tr("Ready"), pal.emerald_bg, pal.emerald_fg, pal.emerald)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColKind {
    Task,
    Status,
    Triggers,
    NextRun,
    LastRun,
    Actions,
}

fn render_task_cards(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    app: &AppState,
    tasks: &[&Task],
    card: Rect,
    pal: &TsPalette,
    hits: &mut LayoutHits,
) {
    let s = app.scale;
    let bdr = theme_ts::px(1, s).max(1);
    let hover = |rect: Rect| app.hover_pt.map(|(x, y)| rect.contains(x, y)).unwrap_or(false);

    // Elevated Code C outer card wrapping the task table
    theme_ts::draw_card(surf, card.x, card.y, card.w, card.h, s, pal);

    let inset_x = theme_ts::px(8, s);
    let inset_top = theme_ts::px(6, s);
    let inset_bot = theme_ts::px(6, s);
    let area = Rect::new(
        card.x + inset_x,
        card.y + inset_top,
        (card.w - inset_x * 2).max(theme_ts::px(140, s)),
        (card.h - inset_top - inset_bot).max(theme_ts::px(60, s)),
    );

    let sb_w = theme_ts::px(8, s);
    let hdr_h = theme_ts::px(28, s);
    let table_w = (area.w - sb_w - theme_ts::px(4, s)).max(0);

    // Responsive column widths clamped strictly within `table_w`
    let run_bw_req = ["Run", "Stop"]
        .iter()
        .map(|&k| {
            theme_ts::measure_text(text, crate::i18n::tr(k), FontRole::UiBold, 10.5, s)
                + theme_ts::px(32, s)
        })
        .max()
        .unwrap_or(0)
        .max(theme_ts::px(64, s));
    let actions_w = if table_w >= theme_ts::px(180, s) {
        theme_ts::px(126, s)
            .max(run_bw_req + theme_ts::px(62, s))
            .min(table_w / 3)
    } else {
        0
    };
    let last_w = if table_w >= theme_ts::px(760, s) {
        theme_ts::px(110, s)
    } else {
        0
    };
    let next_w = if table_w >= theme_ts::px(600, s) {
        theme_ts::px(118, s)
    } else {
        0
    };
    let status_w = if table_w >= theme_ts::px(380, s) {
        let max_st_pill = ["Running", "Disabled", "Ready"]
            .iter()
            .map(|&k| {
                theme_ts::measure_text(text, crate::i18n::tr(k), FontRole::UiBold, 10.0, s)
                    + theme_ts::px(40, s)
            })
            .max()
            .unwrap_or(0);
        theme_ts::px(102, s)
            .max(max_st_pill)
            .min((table_w - actions_w - theme_ts::px(120, s)).max(0))
    } else {
        0
    };
    let rem_w = (table_w - actions_w - last_w - next_w - status_w).max(0);
    let (task_w, trig_w) = if rem_w >= theme_ts::px(310, s) {
        let tw = (rem_w * 46 / 100).clamp(theme_ts::px(180, s), theme_ts::px(360, s));
        (tw, rem_w - tw)
    } else {
        (rem_w, 0)
    };

    let mut cols: Vec<(ColKind, &str, i32, i32)> = Vec::with_capacity(6);
    let mut cx = area.x;
    if col_visible(task_w) {
        cols.push((ColKind::Task, crate::i18n::tr("Task"), cx, task_w));
        cx += task_w;
    }
    if col_visible(status_w) {
        cols.push((ColKind::Status, crate::i18n::tr("Status"), cx, status_w));
        cx += status_w;
    }
    if col_visible(trig_w) {
        cols.push((ColKind::Triggers, crate::i18n::tr("Triggers"), cx, trig_w));
        cx += trig_w;
    }
    if col_visible(next_w) {
        cols.push((ColKind::NextRun, crate::i18n::tr("Next Run"), cx, next_w));
        cx += next_w;
    }
    if col_visible(last_w) {
        cols.push((ColKind::LastRun, crate::i18n::tr("Last Run"), cx, last_w));
        cx += last_w;
    }
    if col_visible(actions_w) {
        cols.push((ColKind::Actions, crate::i18n::tr("Actions"), cx, actions_w));
    }

    // Rounded/sharp Column Header Strip inside card
    let hdr_rad = pal.radius(8, area.w, hdr_h, s);
    theme_ts::fill_rounded_rect(surf, area.x, area.y, area.w, hdr_h, hdr_rad, pal.panel);
    let hdr_by = text.optical_baseline_y(area.y, hdr_h, 10.5, s, FontRole::UiBold);
    for (ci, &(_kind, label, col_x, col_w)) in cols.iter().enumerate() {
        dialogs::draw_clipped_text_baseline(
            surf,
            text,
            label,
            (col_x + theme_ts::px(10, s), hdr_by, (col_w - theme_ts::px(14, s)).max(0)),
            (FontRole::UiBold, 10.5, s),
            pal.text_dim,
        );
        if ci + 1 < cols.len() {
            surf.fill_rect(
                col_x + col_w - bdr,
                area.y + theme_ts::px(6, s),
                bdr,
                hdr_h - theme_ts::px(12, s),
                pal.hairline,
            );
        }
    }
    surf.fill_rect(
        area.x + theme_ts::px(4, s),
        area.y + hdr_h + bdr,
        (area.w - theme_ts::px(8, s)).max(1),
        bdr,
        pal.hairline,
    );

    let body_top = area.y + hdr_h + theme_ts::px(4, s);
    let r = Rect::new(
        area.x,
        body_top,
        table_w,
        (area.y + area.h - body_top).max(theme_ts::px(32, s)),
    );
    hits.list_rect = r;

    if tasks.is_empty() {
        let msg = if !app.search.value.trim().is_empty() || app.status_filter.is_some() {
            crate::i18n::tr("No scheduled tasks match your current search or filter.")
        } else {
            crate::i18n::tr("No tasks in this category yet.")
        };
        let mw = theme_ts::measure_text(text, msg, FontRole::UiRegular, 13.0, s)
            .min((r.w - theme_ts::px(20, s)).max(40));
        let cy = r.y + r.h / 2 - theme_ts::px(22, s);
        dialogs::draw_clipped_text(
            surf,
            text,
            msg,
            r.x + (r.w - mw) / 2,
            cy,
            (r.w - theme_ts::px(20, s)).max(40),
            FontRole::UiRegular,
            13.0,
            s,
            pal.text_dim,
        );
        if !app.search.value.trim().is_empty()
            || app.status_filter.is_some()
            || app.filter != TaskFilter::All
        {
            let show_lbl = crate::i18n::tr("Show All Tasks");
            let bw = theme_ts::px(118, s).max(
                theme_ts::measure_text(text, show_lbl, FontRole::UiRegular, 12.0, s)
                    + theme_ts::px(28, s),
            );
            let bh = theme_ts::px(30, s);
            let br = Rect::new(r.x + (r.w - bw) / 2, cy + theme_ts::px(28, s), bw, bh);
            dialogs::draw_pill_button(
                surf,
                text,
                br,
                show_lbl,
                BtnKind::Secondary,
                hover(br),
                true,
                s,
                pal,
            );
            hits.clear_filters_btn = br;
        }
        return;
    }

    let row_h = theme_ts::px(44, s);
    let stride = row_h;
    let total_h = tasks.len() as i32 * stride;
    let max_scroll = (total_h - r.h).max(0);
    let sy = app.list_scroll_y.clamp(0, max_scroll);
    let row_sep = theme_ts::mix_rgb(pal.card, pal.hairline, 0.38);

    // Preserve header strip & card bottom border when partially scrolled rows touch the body edges.
    let guard_top = (r.y - row_h).max(0);
    let guard_bot = (r.y + r.h + row_h).min(surf.height() as i32);
    let saved_above = save_band(surf, r.x, r.w, guard_top, r.y);
    let saved_below = save_band(surf, r.x, r.w, r.y + r.h, guard_bot);
    let inside = |rect: Rect| rect.y >= r.y && rect.y + rect.h <= r.y + r.h;

    let task_x = cols.first().map(|c| c.2).unwrap_or(area.x);
    let mut status_x = None;
    let mut trig_x = None;
    let mut next_x = None;
    let mut last_x = None;
    let mut act_x = cols.last().map(|c| c.2).unwrap_or(r.x + r.w - actions_w);
    for &(kind, _, cx_c, _) in &cols {
        match kind {
            ColKind::Status => status_x = Some(cx_c),
            ColKind::Triggers => trig_x = Some(cx_c),
            ColKind::NextRun => next_x = Some(cx_c),
            ColKind::LastRun => last_x = Some(cx_c),
            ColKind::Actions => act_x = cx_c,
            ColKind::Task => {}
        }
    }

    for (idx, t) in tasks.iter().enumerate() {
        let cy = r.y + idx as i32 * stride - sy;
        if cy + row_h <= r.y {
            continue;
        }
        if cy >= r.y + r.h {
            break;
        }

        let cr = Rect::new(r.x, cy, r.w, row_h);
        let selected = app.selected_task_id.as_deref() == Some(t.id.as_str());
        let hov = hover(cr);
        let hl_rad = pal.radius(6, cr.w, cr.h, s);

        if selected {
            theme_ts::fill_rounded_rect(
                surf,
                cr.x + theme_ts::px(2, s),
                cr.y + bdr,
                (cr.w - theme_ts::px(4, s)).max(1),
                (cr.h - bdr * 2).max(1),
                hl_rad,
                pal.card_selected,
            );
            // Left 3px accent bar inside selected row
            let bar_w = theme_ts::px(3, s).max(2);
            let bar_h = (cr.h - theme_ts::px(12, s)).max(theme_ts::px(10, s));
            theme_ts::fill_rounded_rect(
                surf,
                cr.x + theme_ts::px(4, s),
                cr.y + (cr.h - bar_h) / 2,
                bar_w,
                bar_h,
                pal.radius(999, bar_w, bar_h, s),
                pal.accent,
            );
        } else if hov {
            theme_ts::fill_rounded_rect(
                surf,
                cr.x + theme_ts::px(2, s),
                cr.y + bdr,
                (cr.w - theme_ts::px(4, s)).max(1),
                (cr.h - bdr * 2).max(1),
                hl_rad,
                pal.card_hover,
            );
        } else if idx % 2 == 1 {
            theme_ts::fill_rounded_rect(
                surf,
                cr.x + theme_ts::px(2, s),
                cr.y + bdr,
                (cr.w - theme_ts::px(4, s)).max(1),
                (cr.h - bdr * 2).max(1),
                hl_rad,
                pal.row_alt,
            );
        }
        if !selected && !hov && cy + row_h < r.y + r.h {
            surf.fill_rect(
                cr.x + theme_ts::px(8, s),
                cy + row_h - bdr,
                (cr.w - theme_ts::px(16, s)).max(1),
                bdr,
                row_sep,
            );
        }

        let failed = task_is_failed(t);

        // 1. Task column (name + source badge, or stacked trigger subline when narrow)
        let tx = task_x + theme_ts::px(12, s);
        let (src_lbl, src_bg, src_fg) = source_badge(t, pal);
        let badge_h = theme_ts::px(18, s);
        let src_w = theme_ts::measure_text(text, src_lbl, FontRole::UiBold, 9.5, s)
            + theme_ts::px(16, s);
        let name_col = if t.enabled { pal.text } else { pal.text_dim };
        let task_cell_right = task_x + task_w - theme_ts::px(8, s);
        if trig_w > 0 {
            let name_by = text.optical_baseline_y(cy, row_h, 12.5, s, FontRole::UiBold);
            let name_budget = (task_cell_right - tx - src_w - theme_ts::px(8, s))
                .max(theme_ts::px(50, s));
            dialogs::draw_clipped_text_baseline(
                surf,
                text,
                &t.name,
                (tx, name_by, name_budget),
                (FontRole::UiBold, 12.5, s),
                name_col,
            );
            let actual_nw = theme_ts::measure_text(text, &t.name, FontRole::UiBold, 12.5, s)
                .min(name_budget);
            let bx = tx + actual_nw + theme_ts::px(8, s);
            if bx + src_w <= task_cell_right {
                theme_ts::draw_pill_badge(
                    surf,
                    text,
                    bx,
                    cy + (row_h - badge_h) / 2,
                    badge_h,
                    src_lbl,
                    src_bg,
                    src_fg,
                    None,
                    None,
                    9.5,
                    s,
                    pal.rounded,
                );
            }
        } else {
            let y1 = cy + theme_ts::px(5, s);
            let y2 = cy + theme_ts::px(24, s);
            let name_budget = (task_cell_right - tx - src_w - theme_ts::px(8, s))
                .max(theme_ts::px(50, s));
            dialogs::draw_clipped_text(
                surf,
                text,
                &t.name,
                tx,
                y1,
                name_budget,
                FontRole::UiBold,
                12.0,
                s,
                name_col,
            );
            let mut sub = crate::i18n::translate_sched_text(&t.trigger_text());
            if sub.is_empty() {
                sub = crate::i18n::tr("No trigger configured").to_string();
            }
            if failed {
                sub.push_str(&format!("  ·  {}", crate::i18n::tr("Failed")));
            }
            dialogs::draw_clipped_text(
                surf,
                text,
                &sub,
                tx,
                y2,
                (task_cell_right - tx).max(40),
                FontRole::UiRegular,
                10.5,
                s,
                if failed { pal.crimson_fg } else { pal.text_dim },
            );
        }

        // 2. Status column: crisp Ready / Running / Disabled pill
        if let Some(sx_col) = status_x {
            let (st_lbl, st_bg, st_fg, st_dot) = status_pill_spec(t, pal);
            let st_h = theme_ts::px(21, s);
            let st_bdr = Some(theme_ts::mix_rgb(pal.hairline, st_dot, 0.45));
            theme_ts::draw_pill_badge(
                surf,
                text,
                sx_col + theme_ts::px(10, s),
                cy + (row_h - st_h) / 2,
                st_h,
                st_lbl,
                st_bg,
                st_fg,
                Some(st_dot),
                st_bdr,
                10.0,
                s,
                pal.rounded,
            );
        }

        // 3. Triggers column
        if let Some(tx_col) = trig_x {
            let mut sched_line = crate::i18n::translate_sched_text(&t.trigger_text());
            if sched_line.is_empty() {
                sched_line = crate::i18n::tr("No trigger configured").to_string();
            }
            let trig_by = text.optical_baseline_y(cy, row_h, 11.0, s, FontRole::UiRegular);
            dialogs::draw_clipped_text_baseline(
                surf,
                text,
                &sched_line,
                (tx_col + theme_ts::px(10, s), trig_by, (trig_w - theme_ts::px(16, s)).max(0)),
                (FontRole::UiRegular, 11.0, s),
                if selected { pal.text } else { pal.text_dim },
            );
        }

        // 4. Next Run column
        if let Some(nx_col) = next_x {
            let next_str = if !t.enabled {
                crate::i18n::tr("Paused").to_string()
            } else if let Some(rel) = format_relative_next(t.next_run) {
                rel
            } else {
                "—".to_string()
            };
            let next_col = if !t.enabled { pal.text_muted } else { pal.text_dim };
            let next_by = text.optical_baseline_y(cy, row_h, 10.5, s, FontRole::Mono);
            dialogs::draw_clipped_text_baseline(
                surf,
                text,
                &next_str,
                (nx_col + theme_ts::px(10, s), next_by, (next_w - theme_ts::px(16, s)).max(0)),
                (FontRole::Mono, 10.5, s),
                next_col,
            );
        }

        // 5. Last Run column
        if let Some(lx_col) = last_x {
            let res_tag: Option<(String, Rgb, Rgb)> = if failed {
                let short = if let Some(c) = t.last_code {
                    crate::i18n::format_exit_short(c)
                } else {
                    crate::i18n::tr("Failed").to_string()
                };
                Some((short, pal.crimson_bg, pal.crimson_fg))
            } else if t.last_result == model::HRESULT_OK {
                Some((crate::i18n::tr("OK").to_string(), pal.emerald_bg, pal.emerald_fg))
            } else if t.last_result == model::HRESULT_NEVER && t.kind == "timer" {
                Some((crate::i18n::tr("Never").to_string(), pal.muted_bg, pal.text_muted))
            } else {
                None
            };
            if let Some((rlbl, rbg, rfg)) = res_tag {
                let rh = theme_ts::px(19, s);
                theme_ts::draw_pill_badge(
                    surf,
                    text,
                    lx_col + theme_ts::px(10, s),
                    cy + (row_h - rh) / 2,
                    rh,
                    &rlbl,
                    rbg,
                    rfg,
                    None,
                    None,
                    9.5,
                    s,
                    pal.rounded,
                );
            } else {
                let dash_by = text.optical_baseline_y(cy, row_h, 11.0, s, FontRole::UiRegular);
                dialogs::draw_clipped_text_baseline(
                    surf,
                    text,
                    "—",
                    (lx_col + theme_ts::px(10, s), dash_by, (last_w - theme_ts::px(16, s)).max(0)),
                    (FontRole::UiRegular, 11.0, s),
                    pal.text_muted,
                );
            }
        }

        // 6. Actions column (Run/Stop pill + Enable/Disable toggle switch)
        if col_visible(actions_w) {
            let mut right_edge = act_x + actions_w - theme_ts::px(10, s);
            let can_toggle = t.has_op("enable") || t.has_op("disable");
            if can_toggle {
                let tw = theme_ts::px(36, s);
                let th = theme_ts::px(19, s);
                if right_edge - tw >= act_x + theme_ts::px(4, s) {
                    let tr = Rect::new(right_edge - tw, cy + (row_h - th) / 2, tw, th);
                    theme_ts::draw_toggle_switch(
                        surf,
                        tr.x,
                        tr.y,
                        tr.w,
                        tr.h,
                        t.enabled,
                        true,
                        hover(tr),
                        pal,
                    );
                    if inside(tr) {
                        hits.card_toggle_btns.push((t.id.clone(), t.enabled, tr));
                    }
                    right_edge = tr.x - theme_ts::px(8, s);
                }
            }

            let can_run = t.has_op("run") && !t.running;
            let can_end = t.has_op("end") && t.running;
            let avail_run = right_edge - act_x - theme_ts::px(4, s);
            let min_run_w = theme_ts::px(40, s);
            if (can_run || can_end) && avail_run >= min_run_w {
                let (bbg, bfg, bbc, glyph, lbl) = if can_end {
                    (
                        pal.crimson_bg,
                        pal.crimson_fg,
                        pal.crimson,
                        GlyphKind::Stop,
                        crate::i18n::tr("Stop"),
                    )
                } else {
                    (
                        pal.btn_bg,
                        pal.text,
                        pal.hairline,
                        GlyphKind::Play,
                        crate::i18n::tr("Run"),
                    )
                };
                let bw_max = avail_run;
                let bw_want = theme_ts::px(64, s).max(
                    theme_ts::measure_text(text, lbl, FontRole::UiBold, 10.5, s)
                        + theme_ts::px(32, s),
                );
                let bw = bw_want.min(bw_max);
                let bh = theme_ts::px(24, s);
                let br = Rect::new(right_edge - bw, cy + (row_h - bh) / 2, bw, bh);
                let bhov = hover(br);
                let (bbg, bfg, bbc) = if can_end {
                    let bhov_fg = nfua_common_rs::theme::contrast_ink(pal.crimson);
                    (
                        if bhov { pal.crimson } else { bbg },
                        if bhov { bhov_fg } else { bfg },
                        bbc,
                    )
                } else {
                    (
                        if bhov { pal.accent } else { bbg },
                        if bhov { pal.on_accent } else { bfg },
                        if bhov { pal.accent } else { bbc },
                    )
                };
                let b_rad = pal.radius(999, br.w, br.h, s);
                theme_ts::fill_rounded_rect(surf, br.x, br.y, br.w, br.h, b_rad, bbg);
                theme_ts::stroke_rounded_rect(surf, br.x, br.y, br.w, br.h, b_rad, bdr, bbc);
                let gsz = theme_ts::px(10, s);
                let gx = br.x + theme_ts::px(9, s);
                theme_ts::draw_glyph(
                    surf,
                    glyph,
                    gx,
                    br.y + (bh - gsz) / 2,
                    gsz,
                    if can_end || bhov { bfg } else { pal.emerald },
                    pal,
                );
                let tx_lbl = gx + gsz + theme_ts::px(4, s);
                let act_by = text.optical_baseline_y(br.y, bh, 10.5, s, FontRole::UiBold);
                dialogs::draw_clipped_text_baseline(
                    surf,
                    text,
                    lbl,
                    (tx_lbl, act_by, (br.x + br.w - theme_ts::px(6, s) - tx_lbl).max(8)),
                    (FontRole::UiBold, 10.5, s),
                    bfg,
                );
                if inside(br) {
                    hits.card_run_btns.push((t.id.clone(), t.running, br));
                }
            }
        }

        if let Some(vis) = clip_rows(cr, r) {
            hits.task_cards.push((t.id.clone(), vis));
        }
    }
    restore_band(surf, &saved_above);
    restore_band(surf, &saved_below);

    // Slim scrollbar thumb inside table card
    if max_scroll > 0 {
        let track_x = area.x + area.w - sb_w - theme_ts::px(2, s);
        let track_y = r.y + theme_ts::px(4, s);
        let track_h = (r.h - theme_ts::px(8, s)).max(24);
        let min_hit_w = theme_ts::px(16, s).max(sb_w);
        if let Some(sb) = VScrollbar::compute(
            track_x,
            track_y,
            sb_w,
            track_h,
            r.h,
            total_h,
            sy,
            VScrollbar::min_thumb_px(sb_w, track_h),
            min_hit_w,
        ) {
            hits.list_vscroll = Some(sb);
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.card);
            let active = matches!(app.drag, DragState::ListScroll { .. })
                || app.hover_pt.is_some_and(|(mx, my)| sb.hit_track(mx, my));
            let col = if active {
                if pal.light {
                    (0x92, 0x9c, 0xad)
                } else {
                    (0x6e, 0x7e, 0x9c)
                }
            } else {
                pal.scroll_thumb
            };
            theme_ts::fill_rounded_rect(
                surf,
                sb.track_x,
                sb.thumb_y,
                sb.track_w,
                sb.thumb_h,
                pal.radius(999, sb.track_w, sb.thumb_h, s),
                col,
            );
        }
    }
}

fn render_inspector(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    app: &AppState,
    r: Rect,
    pal: &TsPalette,
    hits: &mut LayoutHits,
) {
    let s = app.scale;
    let bdr = theme_ts::px(1, s).max(1);
    let pad = theme_ts::px(14, s);
    let iw = (r.w - pad * 2).max(140);
    let hover = |rect: Rect| app.hover_pt.map(|(x, y)| rect.contains(x, y)).unwrap_or(false);

    // Elevated Code C bottom details card
    theme_ts::draw_card(surf, r.x, r.y, r.w, r.h, s, pal);

    let Some(t) = app.current_task() else {
        let mut y = r.y + pad;
        theme_ts::draw_text_top(
            surf,
            text,
            crate::i18n::tr("Recent Activity (24h)"),
            r.x + pad,
            y,
            FontRole::UiBold,
            13.0,
            s,
            pal.text,
        );
        y += theme_ts::text_line_h(text, FontRole::UiBold, 13.0, s) + theme_ts::px(10, s);
        if app.runs.is_empty() {
            let lh_e = theme_ts::text_line_h(text, FontRole::UiRegular, 11.5, s);
            for l in dialogs::wrap_lines(
                text,
                crate::i18n::tr("Select a task above to inspect its schedule, command, and run history."),
                iw,
                FontRole::UiRegular,
                11.5,
                s,
            ) {
                theme_ts::draw_text_top(surf, text, &l, r.x + pad, y, FontRole::UiRegular, 11.5, s, pal.text_dim);
                y += lh_e + theme_ts::px(3, s);
            }
        } else {
            let cols = if iw >= theme_ts::px(560, s) { 2 } else { 1 };
            let col_gap = theme_ts::px(10, s);
            let card_w = (iw - col_gap * (cols - 1)) / cols;
            let row_h = theme_ts::px(44, s);
            for (i, run) in app.runs.iter().take(12).enumerate() {
                let col_i = i as i32 % cols;
                let row_i = i as i32 / cols;
                let ry = y + row_i * (row_h + theme_ts::px(6, s));
                if ry + row_h > r.y + r.h - pad {
                    break;
                }
                let rr = Rect::new(r.x + pad + col_i * (card_w + col_gap), ry, card_w, row_h);
                let rr_rad = pal.radius(8, rr.w, rr.h, s);
                theme_ts::fill_rounded_rect(
                    surf,
                    rr.x,
                    rr.y,
                    rr.w,
                    rr.h,
                    rr_rad,
                    if hover(rr) { pal.card_hover } else { pal.panel },
                );
                theme_ts::stroke_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, rr_rad, bdr, pal.hairline);
                let loc_lbl = crate::i18n::location_label(&run.location);
                let head = format!("{}  ({loc_lbl})", run.name);
                dialogs::draw_clipped_text(
                    surf,
                    text,
                    &head,
                    rr.x + theme_ts::px(10, s),
                    rr.y + theme_ts::px(6, s),
                    rr.w - theme_ts::px(20, s),
                    FontRole::UiBold,
                    11.0,
                    s,
                    pal.text,
                );
                let when = format!(
                    "{} → {} · {}",
                    sched::format_datetime(run.start),
                    if run.end.is_some() {
                        sched::format_datetime(run.end)
                    } else {
                        crate::i18n::tr("running").to_string()
                    },
                    crate::i18n::translate_result(&run.result)
                );
                dialogs::draw_clipped_text(
                    surf,
                    text,
                    &when,
                    rr.x + theme_ts::px(10, s),
                    rr.y + theme_ts::px(23, s),
                    rr.w - theme_ts::px(20, s),
                    FontRole::UiRegular,
                    10.0,
                    s,
                    pal.text_dim,
                );
                hits.recent_run_rows.push((run.task_id.clone(), rr));
            }
        }
        return;
    };

    // 1. Details Card Header Bar: [Task Name + Status/Source/Editability Pills] ... [Details | History]
    let hdr_h = theme_ts::px(40, s);
    let hdr_y = r.y + theme_ts::px(2, s);
    let tab_labels = [crate::i18n::tr("Details"), crate::i18n::tr("History")];
    let max_tab_w = tab_labels
        .iter()
        .map(|lbl| theme_ts::measure_text(text, lbl, FontRole::UiBold, 11.0, s))
        .max()
        .unwrap_or(0);
    let seg_w = theme_ts::px(164, s).max(max_tab_w * 2 + theme_ts::px(40, s));
    let seg_h = theme_ts::px(26, s);
    let seg_r = Rect::new(r.x + r.w - pad - seg_w, hdr_y + (hdr_h - seg_h) / 2, seg_w, seg_h);
    let seg_rad = pal.radius(8, seg_r.w, seg_r.h, s);
    theme_ts::fill_rounded_rect(surf, seg_r.x, seg_r.y, seg_r.w, seg_r.h, seg_rad, pal.panel);
    theme_ts::stroke_rounded_rect(surf, seg_r.x, seg_r.y, seg_r.w, seg_r.h, seg_rad, bdr, pal.hairline);
    let half_w = (seg_r.w - theme_ts::px(4, s)) / 2;
    for (ti, &tlbl) in tab_labels.iter().enumerate() {
        let tr = Rect::new(
            seg_r.x + theme_ts::px(2, s) + ti as i32 * half_w,
            seg_r.y + theme_ts::px(2, s),
            half_w,
            seg_h - theme_ts::px(4, s),
        );
        let active = app.inspector_tab == ti;
        let tr_rad = pal.radius(6, tr.w, tr.h, s);
        if active {
            theme_ts::fill_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, tr_rad, pal.accent_soft);
            theme_ts::stroke_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, tr_rad, bdr, pal.accent);
        }
        let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
        let tw = theme_ts::measure_text(text, tlbl, role, 11.0, s);
        let tab_by = text.optical_baseline_y(tr.y, tr.h, 11.0, s, role);
        theme_ts::draw_text_baseline(
            surf,
            text,
            tlbl,
            (tr.x + (tr.w - tw) / 2, tab_by),
            (role, 11.0, s),
            if active { pal.text } else { pal.text_dim },
        );
        hits.inspector_tabs.push((ti, tr));
    }

    let left_limit = seg_r.x - theme_ts::px(10, s);
    let mut hx = r.x + pad;
    let name_max = (left_limit - hx).max(theme_ts::px(90, s));
    let name_w = theme_ts::measure_text(text, &t.name, FontRole::UiBold, 13.5, s).min(name_max);
    let hdr_t_by = text.optical_baseline_y(hdr_y, hdr_h, 13.5, s, FontRole::UiBold);
    dialogs::draw_clipped_text_baseline(
        surf,
        text,
        &t.name,
        (hx, hdr_t_by, name_max),
        (FontRole::UiBold, 13.5, s),
        pal.text,
    );
    hx += name_w + theme_ts::px(10, s);

    let bh_pill = theme_ts::px(20, s);
    let (st_lbl, st_bg, st_fg, st_dot) = status_pill_spec(t, pal);
    let st_w_est = theme_ts::measure_text(text, st_lbl, FontRole::UiBold, 10.0, s) + theme_ts::px(28, s);
    if hx + st_w_est <= left_limit {
        let w = theme_ts::draw_pill_badge(
            surf,
            text,
            hx,
            hdr_y + (hdr_h - bh_pill) / 2,
            bh_pill,
            st_lbl,
            st_bg,
            st_fg,
            Some(st_dot),
            Some(theme_ts::mix_rgb(pal.hairline, st_dot, 0.45)),
            10.0,
            s,
            pal.rounded,
        );
        hx += w + theme_ts::px(6, s);
    }

    let (eb_lbl, eb_bg, eb_fg) = editability_badge(t, pal);
    let eb_w_est = theme_ts::measure_text(text, eb_lbl, FontRole::UiBold, 10.0, s) + theme_ts::px(18, s);
    if hx + eb_w_est <= left_limit {
        theme_ts::draw_pill_badge(
            surf,
            text,
            hx,
            hdr_y + (hdr_h - bh_pill) / 2,
            bh_pill,
            eb_lbl,
            eb_bg,
            eb_fg,
            None,
            None,
            10.0,
            s,
            pal.rounded,
        );
    }

    let div_y = hdr_y + hdr_h;
    surf.fill_rect(r.x + theme_ts::px(8, s), div_y, (r.w - theme_ts::px(16, s)).max(1), bdr, pal.hairline);

    // 2. Pinned Bottom Action Strip inside the Details Card
    let footer_h = theme_ts::px(42, s);
    let footer_y = r.y + r.h - footer_h;
    surf.fill_rect(r.x + theme_ts::px(8, s), footer_y, (r.w - theme_ts::px(16, s)).max(1), bdr, pal.hairline);

    let bgap = theme_ts::px(8, s);
    let bh = theme_ts::px(27, s);
    let by = footer_y + (footer_h - bh) / 2;
    let mut act_defs: Vec<(&str, &str, BtnKind, bool)> = Vec::with_capacity(8);
    if t.running {
        act_defs.push(("end", crate::i18n::tr("Stop Task"), BtnKind::Danger, app.allowed("end", Some(t))));
    } else {
        act_defs.push(("run", crate::i18n::tr("Run Now"), BtnKind::Primary, app.allowed("run", Some(t))));
    }
    if t.enabled {
        act_defs.push(("disable", crate::i18n::tr("Disable"), BtnKind::Secondary, app.allowed("disable", Some(t))));
    } else {
        act_defs.push(("enable", crate::i18n::tr("Enable"), BtnKind::Secondary, app.allowed("enable", Some(t))));
    }
    let (edit_key, edit_en) = if t.owned && t.has_op("edit") {
        ("properties", true)
    } else if t.has_op("change") {
        ("change", true)
    } else {
        ("change", false)
    };
    act_defs.push((edit_key, crate::i18n::tr("Edit"), BtnKind::Secondary, edit_en));
    act_defs.push(("properties", crate::i18n::tr("Properties"), BtnKind::Secondary, true));
    if t.has_op("export") {
        act_defs.push(("export", crate::i18n::tr("Export"), BtnKind::Secondary, true));
    }
    if t.has_op("revert") {
        act_defs.push(("revert", crate::i18n::tr("Revert Schedule"), BtnKind::Secondary, true));
    }
    if t.has_op("autoruns") {
        act_defs.push(("autoruns", crate::i18n::tr("Open NFUA Startup"), BtnKind::Secondary, true));
    }
    act_defs.push(("delete", crate::i18n::tr("Delete"), BtnKind::Danger, app.allowed("delete", Some(t))));

    let max_span = (r.w - pad * 2).max(120);
    let full_widths: Vec<i32> = act_defs
        .iter()
        .map(|(_, albl, akind, _)| {
            let tw = theme_ts::measure_text(
                text,
                albl,
                if *akind == BtnKind::Primary { FontRole::UiBold } else { FontRole::UiRegular },
                11.0,
                s,
            );
            (tw + theme_ts::px(22, s)).max(theme_ts::px(68, s))
        })
        .collect();
    let full_total: i32 = full_widths.iter().sum::<i32>() + bgap * (act_defs.len().saturating_sub(1) as i32);
    let (eff_widths, eff_gap) = if full_total <= max_span {
        (full_widths, bgap)
    } else {
        let cgap = theme_ts::px(5, s);
        let cwidths: Vec<i32> = act_defs
            .iter()
            .map(|(_, albl, akind, _)| {
                let tw = theme_ts::measure_text(
                    text,
                    albl,
                    if *akind == BtnKind::Primary { FontRole::UiBold } else { FontRole::UiRegular },
                    11.0,
                    s,
                );
                (tw + theme_ts::px(14, s)).max(theme_ts::px(48, s))
            })
            .collect();
        (cwidths, cgap)
    };

    let mut ax = r.x + pad;
    let max_ax = r.x + r.w - pad;
    for ((ak, albl, akind, aen), bw) in act_defs.into_iter().zip(eff_widths) {
        if ax + bw > max_ax {
            break;
        }
        let br = Rect::new(ax, by, bw, bh);
        dialogs::draw_pill_button(surf, text, br, albl, akind, hover(br), aen, s, pal);
        hits.inspector_actions.push((ak.to_string(), br, aen));
        ax += bw + eff_gap;
    }

    // 3. Scrollable Details Body
    let content_top = div_y + theme_ts::px(10, s);
    let content_bot = footer_y - theme_ts::px(8, s);
    let mut cy = content_top - app.inspector_scroll_y;
    let lh_sec = theme_ts::text_line_h(text, FontRole::UiBold, 9.5, s);
    let lh_body = theme_ts::text_line_h(text, FontRole::UiRegular, 11.0, s);
    let lh_mono = theme_ts::text_line_h(text, FontRole::Mono, 11.0, s);
    let can_draw = |yy: i32, hh: i32| yy >= content_top && yy + hh <= content_bot;

    if app.inspector_tab == 0 {
        let two_col = iw >= theme_ts::px(560, s);
        let col_gap = theme_ts::px(16, s);
        let (left_x, left_w, right_x, right_w) = if two_col {
            let lw = (iw * 50 / 100).max(theme_ts::px(220, s));
            let rw = (iw - lw - col_gap).max(theme_ts::px(200, s));
            (r.x + pad, lw, r.x + pad + lw + col_gap, rw)
        } else {
            (r.x + pad, iw, r.x + pad, iw)
        };

        // Left column: Command payload box + Schedule summary & directive
        let mut ly_col = cy;
        if can_draw(ly_col, lh_sec) {
            theme_ts::draw_text_top(surf, text, crate::i18n::tr("COMMAND"), left_x, ly_col, FontRole::UiBold, 9.5, s, pal.text_muted);
        }
        ly_col += lh_sec + theme_ts::px(4, s);
        let cmd_str = if t.actions.is_empty() {
            crate::i18n::tr("(no command recorded)").to_string()
        } else {
            t.actions
                .iter()
                .map(|a| {
                    let mut s_act = units::action_text(a);
                    if !a.start_in.is_empty() {
                        s_act.push_str(&crate::i18n::format_cwd_tag(&a.start_in));
                    }
                    s_act
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let cmd_lines = dialogs::wrap_lines(text, &cmd_str, left_w - theme_ts::px(20, s), FontRole::Mono, 11.0, s);
        let max_cmd_lines = if two_col { 3 } else { 4 };
        let cmd_box_h = (cmd_lines.len().clamp(1, max_cmd_lines) as i32) * (lh_mono + theme_ts::px(2, s)) + theme_ts::px(12, s);
        if can_draw(ly_col, cmd_box_h) {
            let cmd_r = pal.radius(8, left_w, cmd_box_h, s);
            theme_ts::fill_rounded_rect(surf, left_x, ly_col, left_w, cmd_box_h, cmd_r, pal.code_bg);
            theme_ts::stroke_rounded_rect(surf, left_x, ly_col, left_w, cmd_box_h, cmd_r, bdr, pal.hairline);
            let mut ty = ly_col + theme_ts::px(6, s);
            for l in cmd_lines.iter().take(max_cmd_lines) {
                dialogs::draw_clipped_text(
                    surf,
                    text,
                    l,
                    left_x + theme_ts::px(10, s),
                    ty,
                    left_w - theme_ts::px(20, s),
                    FontRole::Mono,
                    11.0,
                    s,
                    pal.text,
                );
                ty += lh_mono + theme_ts::px(2, s);
            }
        }
        ly_col += cmd_box_h + theme_ts::px(10, s);

        if can_draw(ly_col, lh_sec) {
            theme_ts::draw_text_top(surf, text, crate::i18n::tr("SCHEDULE"), left_x, ly_col, FontRole::UiBold, 9.5, s, pal.text_muted);
        }
        ly_col += lh_sec + theme_ts::px(4, s);
        let trig_summary = crate::i18n::translate_sched_text(&t.trigger_text());
        let trig_lines = dialogs::wrap_lines(
            text,
            if trig_summary.is_empty() { crate::i18n::tr("No triggers") } else { &trig_summary },
            left_w,
            FontRole::UiRegular,
            11.0,
            s,
        );
        for l in trig_lines.iter().take(2) {
            if can_draw(ly_col, lh_body) {
                theme_ts::draw_text_top(surf, text, l, left_x, ly_col, FontRole::UiRegular, 11.0, s, pal.text);
            }
            ly_col += lh_body + theme_ts::px(2, s);
        }
        let raw_expr: String = t
            .triggers
            .iter()
            .map(|(_, raw)| raw.as_str())
            .filter(|st_raw| !st_raw.is_empty())
            .collect::<Vec<_>>()
            .join("  ·  ");
        if !raw_expr.is_empty() {
            ly_col += theme_ts::px(3, s);
            let raw_h = lh_mono + theme_ts::px(8, s);
            if can_draw(ly_col, raw_h) {
                let raw_r = pal.radius(6, left_w, raw_h, s);
                theme_ts::fill_rounded_rect(surf, left_x, ly_col, left_w, raw_h, raw_r, pal.code_bg);
                theme_ts::stroke_rounded_rect(surf, left_x, ly_col, left_w, raw_h, raw_r, bdr, pal.hairline);
                dialogs::draw_clipped_text(
                    surf,
                    text,
                    &raw_expr,
                    left_x + theme_ts::px(8, s),
                    ly_col + theme_ts::px(4, s),
                    left_w - theme_ts::px(16, s),
                    FontRole::Mono,
                    10.5,
                    s,
                    pal.text_dim,
                );
            }
            ly_col += raw_h;
        }

        // Right column (or stacked below if narrow): Next/Last timing cards + Key-Value Metadata grid
        let mut ry_col = if two_col { cy } else { ly_col + theme_ts::px(12, s) };
        let card2_gap = theme_ts::px(8, s);
        let half_cw = (right_w - card2_gap) / 2;
        let tcard_h = theme_ts::px(52, s);
        if can_draw(ry_col, tcard_h) {
            let next_rel = if t.enabled {
                format_relative_next(t.next_run).unwrap_or_else(|| crate::i18n::tr("None").to_string())
            } else {
                crate::i18n::tr("Paused").to_string()
            };
            let next_abs = if t.next_run.is_some() {
                sched::format_datetime(t.next_run)
            } else {
                "—".to_string()
            };
            let last_abs = if t.last_run.is_some() {
                sched::format_datetime(t.last_run)
            } else {
                crate::i18n::tr("Never").to_string()
            };

            let cards = [
                (right_x, crate::i18n::tr("NEXT RUN"), next_rel.as_str(), next_abs.as_str()),
                (
                    right_x + half_cw + card2_gap,
                    crate::i18n::tr("LAST RUN"),
                    if t.last_run.is_some() {
                        if task_is_failed(t) { crate::i18n::tr("Failed") } else { crate::i18n::tr("Completed") }
                    } else {
                        crate::i18n::tr("Never")
                    },
                    last_abs.as_str(),
                ),
            ];
            let tc_rad = pal.radius(8, half_cw, tcard_h, s);
            for (cx_i, title, main_v, sub_v) in cards {
                theme_ts::fill_rounded_rect(surf, cx_i, ry_col, half_cw, tcard_h, tc_rad, pal.panel);
                theme_ts::stroke_rounded_rect(surf, cx_i, ry_col, half_cw, tcard_h, tc_rad, bdr, pal.hairline);
                theme_ts::draw_text_top(surf, text, title, cx_i + theme_ts::px(10, s), ry_col + theme_ts::px(6, s), FontRole::UiBold, 9.0, s, pal.text_muted);
                dialogs::draw_clipped_text(surf, text, main_v, cx_i + theme_ts::px(10, s), ry_col + theme_ts::px(19, s), half_cw - theme_ts::px(20, s), FontRole::UiBold, 11.0, s, pal.text);
                dialogs::draw_clipped_text(surf, text, sub_v, cx_i + theme_ts::px(10, s), ry_col + theme_ts::px(35, s), half_cw - theme_ts::px(20, s), FontRole::UiRegular, 9.5, s, pal.text_dim);
            }
        }
        ry_col += tcard_h + theme_ts::px(10, s);

        let mut kv: Vec<(&str, String)> = vec![
            (crate::i18n::tr("Trigger"), trigger_type_label(t).to_string()),
            (
                crate::i18n::tr("Scope"),
                format!("{} ({})", crate::i18n::scope_label(&t.scope), crate::i18n::location_label(&t.location())),
            ),
            (crate::i18n::tr("Author"), t.author.clone()),
        ];
        if !t.last_result.is_empty() {
            kv.push((crate::i18n::tr("Result"), crate::i18n::translate_result(&t.last_result)));
        }
        if t.kind == "timer" {
            kv.push((crate::i18n::tr("Unit"), format!("{} → {}", t.unit, t.service)));
        } else if t.kind == "cron" && !t.raw.is_empty() {
            kv.push((crate::i18n::tr("Source"), t.raw.clone()));
        } else if let Some(fp) = t.paths.first() {
            kv.push((crate::i18n::tr("File"), fp.clone()));
        }
        if !t.description.is_empty() {
            kv.push((crate::i18n::tr("Notes"), t.description.clone()));
        }
        let max_kw = kv
            .iter()
            .map(|(k, _)| theme_ts::measure_text(text, k, FontRole::UiBold, 10.5, s) + theme_ts::px(10, s))
            .max()
            .unwrap_or(0);
        let kw = theme_ts::px(58, s).max(max_kw);
        let vw = (right_w - kw).max(60);
        for (k, v) in kv {
            if can_draw(ry_col, lh_body) {
                theme_ts::draw_text_top(surf, text, k, right_x, ry_col, FontRole::UiBold, 10.5, s, pal.text_muted);
                dialogs::draw_clipped_text(surf, text, &v, right_x + kw, ry_col, vw, FontRole::UiRegular, 10.5, s, pal.text);
            }
            ry_col += lh_body + theme_ts::px(3, s);
        }
        cy = ly_col.max(ry_col);
    } else {
        // HISTORY TAB
        if let Some(ref rows) = app.history_rows {
            let hdr = crate::i18n::format_events_count(rows.len());
            if can_draw(cy, lh_sec) {
                theme_ts::draw_text_top(surf, text, &hdr, r.x + pad, cy, FontRole::UiBold, 10.5, s, pal.text_dim);
            }
            cy += lh_sec + theme_ts::px(6, s);
            let rh = theme_ts::px(48, s);
            let hr_rad = pal.radius(8, iw, rh, s);
            for row in rows {
                if cy + rh < content_top {
                    cy += rh + theme_ts::px(6, s);
                    continue;
                }
                if cy + rh > content_bot {
                    break;
                }
                let hr = Rect::new(r.x + pad, cy, iw, rh);
                theme_ts::fill_rounded_rect(surf, hr.x, hr.y, hr.w, hr.h, hr_rad, pal.panel);
                theme_ts::stroke_rounded_rect(surf, hr.x, hr.y, hr.w, hr.h, hr_rad, bdr, pal.hairline);
                let lvl_col = if row.level.eq_ignore_ascii_case("error") {
                    pal.crimson
                } else if row.level.eq_ignore_ascii_case("warning") {
                    pal.amber
                } else {
                    pal.emerald
                };
                theme_ts::fill_circle(
                    surf,
                    (hr.x + theme_ts::px(12, s)) as f32,
                    (hr.y + theme_ts::px(13, s)) as f32,
                    (3.5 * s).max(2.5),
                    Some(lvl_col),
                    None,
                );
                let meta = history_meta(row);
                dialogs::draw_clipped_text(
                    surf,
                    text,
                    &meta,
                    hr.x + theme_ts::px(22, s),
                    hr.y + theme_ts::px(6, s),
                    hr.w - theme_ts::px(30, s),
                    FontRole::UiBold,
                    10.5,
                    s,
                    pal.text_dim,
                );
                let msg_tr = crate::i18n::history_message_tr(&row.message);
                dialogs::draw_clipped_text(
                    surf,
                    text,
                    &msg_tr,
                    hr.x + theme_ts::px(10, s),
                    hr.y + theme_ts::px(24, s),
                    hr.w - theme_ts::px(20, s),
                    FontRole::UiRegular,
                    11.0,
                    s,
                    pal.text,
                );
                cy += rh + theme_ts::px(6, s);
            }
        } else if can_draw(cy, lh_body) {
            theme_ts::draw_text_top(
                surf,
                text,
                crate::i18n::tr("Journal history is only available for systemd timers."),
                r.x + pad,
                cy,
                FontRole::UiRegular,
                11.5,
                s,
                pal.text_dim,
            );
        }
    }

    // Slim scrollbar for details body when content overflows
    let insp_view_h = (content_bot - content_top).max(1);
    let insp_content_h = (cy + app.inspector_scroll_y - content_top).max(0);
    if insp_content_h > insp_view_h && insp_view_h >= theme_ts::px(32, s) {
        let sb_w = theme_ts::px(6, s).max(4);
        let track_x = r.x + r.w - sb_w - theme_ts::px(4, s);
        let track_y = content_top + theme_ts::px(2, s);
        let track_h = (insp_view_h - theme_ts::px(4, s)).max(16);
        let min_hit_w = theme_ts::px(16, s).max(sb_w);
        if let Some(sb) = VScrollbar::compute(
            track_x,
            track_y,
            sb_w,
            track_h,
            insp_view_h,
            insp_content_h,
            app.inspector_scroll_y,
            VScrollbar::min_thumb_px(sb_w, track_h),
            min_hit_w,
        ) {
            hits.inspector_vscroll = Some(sb);
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.card);
            let active = matches!(app.drag, DragState::InspectorScroll { .. })
                || app.hover_pt.is_some_and(|(mx, my)| sb.hit_track(mx, my));
            let col = if active {
                if pal.light {
                    (0x92, 0x9c, 0xad)
                } else {
                    (0x6e, 0x7e, 0x9c)
                }
            } else {
                pal.scroll_thumb
            };
            theme_ts::fill_rounded_rect(
                surf,
                sb.track_x,
                sb.thumb_y,
                sb.track_w,
                sb.thumb_h,
                pal.radius(999, sb.track_w, sb.thumb_h, s),
                col,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Context & Overflow Menu Builders
// ---------------------------------------------------------------------------

fn build_overflow_menu_items(app: &AppState) -> Vec<MenuItem> {
    let cur_theme = app
        .cfg
        .data
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("follow");
    let cur_style = app
        .cfg
        .data
        .get("style")
        .and_then(Value::as_str)
        .unwrap_or("follow");
    vec![
        MenuItem::action("create", crate::i18n::tr("New Task...")).with_shortcut("Ctrl+N"),
        MenuItem::action("basic", crate::i18n::tr("Guided Basic Task Wizard...")),
        MenuItem::Separator,
        MenuItem::action("toggle_pane", crate::i18n::tr("Show Details Card")).with_mark(if app.show_actions {
            MenuMark::Check
        } else {
            MenuMark::None
        }),
        MenuItem::submenu(
            crate::i18n::tr("Theme"),
            vec![
                MenuItem::action("theme_follow", crate::i18n::tr("Follow Shell")).with_mark(if cur_theme == "follow" {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }),
                MenuItem::action("theme_dark", crate::i18n::tr("Dark")).with_mark(if cur_theme == "dark" {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }),
                MenuItem::action("theme_light", crate::i18n::tr("Light")).with_mark(if cur_theme == "light" {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }),
            ],
        ),
        MenuItem::submenu(
            crate::i18n::tr("Style"),
            vec![
                MenuItem::action("style_follow", crate::i18n::tr("Follow Shell")).with_mark(if cur_style == "follow" {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }),
                MenuItem::action("style_classic", crate::i18n::tr("Classic (Sharp)")).with_mark(if cur_style == "classic" {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }),
                MenuItem::action("style_modern", crate::i18n::tr("Modern (Rounded)")).with_mark(if cur_style == "modern" {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }),
            ],
        ),
        MenuItem::action("refresh", crate::i18n::tr("Refresh")).with_shortcut("F5"),
        MenuItem::Separator,
        MenuItem::action("about", crate::i18n::tr("About Task Scheduler")),
        MenuItem::action("exit", crate::i18n::tr("Exit")).with_shortcut("Alt+F4"),
    ]
}

fn build_task_menu_items(app: &AppState, t: &Task) -> Vec<MenuItem> {
    let mut items = vec![
        MenuItem::action("run", crate::i18n::tr("Run Now")).with_enabled(app.allowed("run", Some(t))),
        MenuItem::action("end", crate::i18n::tr("Stop")).with_enabled(app.allowed("end", Some(t))),
    ];
    if t.enabled {
        items.push(MenuItem::action("disable", crate::i18n::tr("Disable")).with_enabled(app.allowed("disable", Some(t))));
    } else {
        items.push(MenuItem::action("enable", crate::i18n::tr("Enable")).with_enabled(app.allowed("enable", Some(t))));
    }
    if t.has_op("change") {
        items.push(MenuItem::action("change", crate::i18n::tr("Edit Schedule / Command...")));
    }
    if t.has_op("revert") {
        items.push(MenuItem::action("revert", crate::i18n::tr("Use unit file's default schedule")));
    }
    if t.has_op("export") {
        items.push(MenuItem::action("export", crate::i18n::tr("Export...")));
    }
    items.push(MenuItem::Separator);
    items.push(MenuItem::action("properties", crate::i18n::tr("Properties")).with_shortcut("Enter"));
    items.push(
        MenuItem::action("delete", crate::i18n::tr("Delete"))
            .with_shortcut("Del")
            .with_enabled(app.allowed("delete", Some(t)))
            .with_danger(),
    );
    if t.has_op("autoruns") {
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("autoruns", crate::i18n::tr("Open NFUA Startup")));
    }
    items
}

// ---------------------------------------------------------------------------
// Action Execution (Preserves 100% of Guards, Warnings, Polkit, and Dialogs)
// ---------------------------------------------------------------------------

fn delete_question(t: &Task) -> String {
    crate::i18n::delete_question(t)
}

#[allow(clippy::too_many_arguments)]
fn confirm_delete(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    q: &str,
    on_expose: &mut dyn FnMut(),
) -> bool {
    if let Some(env_c) = model::test_env_var("NFUA_TASKSCHED_CONFIRM") {
        if env_c == "yes" {
            return true;
        }
        if env_c == "no" {
            return false;
        }
    }
    common_dialogs::show_confirm_dialog(
        conn,
        screen_num,
        parent,
        text,
        scale,
        light,
        &ConfirmOpts {
            title: crate::i18n::tr(TITLE),
            heading: crate::i18n::tr("Delete Task"),
            body: q,
            confirm_label: crate::i18n::tr("Yes"),
            cancel_label: crate::i18n::tr("No"),
            danger: true,
        },
        on_expose,
    )
}

/// Start a helper program (file opener, NFUA Startup) and reap it in the background,
/// so it does not stay behind as a zombie child for as long as Task Scheduler runs.
/// Returns the child's pid.
fn spawn_reaped(cmd: &mut Command) -> io::Result<u32> {
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let _ = std::thread::Builder::new()
        .name("reap-helper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(pid)
}

fn open_unit_file_external(t: &Task) -> Result<(), String> {
    let path = t.paths.first().map(String::as_str).unwrap_or("");
    if path.is_empty() || !std::path::Path::new(path).exists() {
        return Err(crate::i18n::format_unit_not_found(&t.name));
    }
    let opener = model::test_env_var("NFUA_TASKSCHED_OPENER")
        .unwrap_or_else(|| "xdg-open".to_string());
    let mut cmd = Command::new(&opener);
    cmd.arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, _) in env::vars() {
        if k.starts_with("NFUA_TASKSCHED_") {
            cmd.env_remove(&k);
        }
    }
    spawn_reaped(&mut cmd)
        .map(|_| ())
        .map_err(|e| crate::i18n::format_unit_open_err(&e))
}

fn open_autoruns_external() -> Result<(), String> {
    let cand = units::find_in_path("nfua-startup")
        .ok_or_else(|| crate::i18n::tr("NFUA Startup is not installed.").to_string())?;
    let mut cmd = Command::new(cand);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, _) in env::vars() {
        if k.starts_with("NFUA_TASKSCHED_") {
            cmd.env_remove(&k);
        }
    }
    spawn_reaped(&mut cmd)
        .map(|_| ())
        .map_err(|e| crate::i18n::format_autoruns_start_err(&e))
}

#[allow(clippy::too_many_arguments)]
fn execute_action(
    key: &str,
    app: &mut AppState,
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    on_expose: &mut dyn FnMut(),
) {
    let pal = app.palette();
    let scale = app.scale;

    match key {
        "exit" => {
            app.quit = true;
            return;
        }
        "pane" | "toggle_pane" => {
            app.set_actions_pane(!app.show_actions, true);
            return;
        }
        "theme_follow" => {
            app.set_theme("follow");
            return;
        }
        "theme_dark" => {
            app.set_theme("dark");
            return;
        }
        "theme_light" => {
            app.set_theme("light");
            return;
        }
        "style_follow" => {
            app.set_style("follow");
            return;
        }
        "style_classic" => {
            app.set_style("classic");
            return;
        }
        "style_modern" => {
            app.set_style("modern");
            return;
        }
        "refresh" => {
            app.rescan();
            return;
        }
        "help" | "about" => {
            let footer = crate::i18n::format_about_footer(units::PREFIX, &model::log_path());
            common_dialogs::show_about_dialog(
                conn,
                screen_num,
                parent,
                text,
                scale,
                pal.light,
                &AboutInfo {
                    app_name: crate::i18n::tr(TITLE),
                    version: env!("CARGO_PKG_VERSION"),
                    summary: crate::i18n::tr("Modern schedule & automation manager for systemd user timers, system timers, cron jobs, and login tasks."),
                    bullets: &[
                        crate::i18n::tr("Filter tasks by category, live status, or instant full-text search"),
                        crate::i18n::tr("Toggle tasks on/off or trigger Run Now directly from each task card"),
                        crate::i18n::tr("Inspect commands, raw directives, timestamps, and journal history"),
                        crate::i18n::tr("System timers and cron jobs require confirmation and polkit authentication"),
                    ],
                    shortcuts: &[
                        (crate::i18n::tr("Ctrl+F / /"), crate::i18n::tr("Focus live search")),
                        (crate::i18n::tr("Ctrl+N"), crate::i18n::tr("Create a new task")),
                        (crate::i18n::tr("F5"), crate::i18n::tr("Refresh task list")),
                        (crate::i18n::tr("Enter"), crate::i18n::tr("Open selected task properties")),
                        ("Delete", crate::i18n::tr("Delete selected task")),
                    ],
                    footer: &footer,
                },
                on_expose,
            );
            return;
        }
        "basic" => {
            if let Some(res) = dialogs::show_basic_wizard(
                conn,
                screen_num,
                parent,
                text,
                clip,
                scale,
                &pal,
                on_expose,
            ) {
                match app.changes.create(&res.spec) {
                    Ok(tname) => {
                        app.rescan();
                        app.select_task_by_id(&format!("user:{tname}"));
                        if res.open_props {
                            execute_action(
                                "properties",
                                app,
                                conn,
                                screen_num,
                                parent,
                                text,
                                clip,
                                on_expose,
                            );
                        }
                    }
                    Err(e) => {
                        let e_tr = crate::i18n::translate_error(&e);
                        dialogs::show_info_box(
                            conn,
                            screen_num,
                            parent,
                            text,
                            scale,
                            &pal,
                            crate::i18n::tr(TITLE),
                            &e_tr,
                            on_expose,
                        );
                    }
                }
            }
            return;
        }
        "create" => {
            let st = TaskDialogState::for_create(None);
            if let TaskDialogOutcome::Accepted(spec) = dialogs::show_task_dialog(
                conn,
                screen_num,
                parent,
                text,
                clip,
                scale,
                &pal,
                st,
                None,
                on_expose,
            ) {
                match app.changes.create(&spec) {
                    Ok(tname) => {
                        app.rescan();
                        app.select_task_by_id(&format!("user:{tname}"));
                    }
                    Err(e) => {
                        let e_tr = crate::i18n::translate_error(&e);
                        dialogs::show_info_box(
                            conn,
                            screen_num,
                            parent,
                            text,
                            scale,
                            &pal,
                            crate::i18n::tr(TITLE),
                            &e_tr,
                            on_expose,
                        );
                    }
                }
            }
            return;
        }
        _ => {}
    }

    let Some(task) = app.current_task().cloned() else {
        return;
    };
    if !app.allowed(key, Some(&task)) {
        return;
    }

    match key {
        "properties" => {
            let editable = task.owned && task.has_op("edit");
            let mut reason = if editable {
                String::new()
            } else {
                crate::i18n::readonly_props_reason(&task)
            };
            let hist = if task.kind == "timer" {
                model::history(&app.tools, &task, 300)
            } else {
                None
            };
            let st =
                TaskDialogState::for_properties(&task, editable, std::mem::take(&mut reason), hist);
            match dialogs::show_task_dialog(
                conn,
                screen_num,
                parent,
                text,
                clip,
                scale,
                &pal,
                st,
                Some(&task),
                on_expose,
            ) {
                TaskDialogOutcome::Accepted(spec) if editable => {
                    if let Err(e) = app.changes.update(&task, &spec) {
                        let e_tr = crate::i18n::translate_error(&e);
                        dialogs::show_info_box(
                            conn, screen_num, parent, text, scale, &pal, crate::i18n::tr(TITLE), &e_tr, on_expose,
                        );
                    }
                    app.rescan();
                }
                TaskDialogOutcome::OpenUnitFile => {
                    if let Err(e) = open_unit_file_external(&task) {
                        dialogs::show_info_box(
                            conn, screen_num, parent, text, scale, &pal, crate::i18n::tr(TITLE), &e, on_expose,
                        );
                    }
                }
                _ => {}
            }
        }
        "autoruns" => {
            if let Err(e) = open_autoruns_external() {
                dialogs::show_info_box(
                    conn, screen_num, parent, text, scale, &pal, crate::i18n::tr(TITLE), &e, on_expose,
                );
            }
        }
        "export" => {
            let Some(dest) = dialogs::pick_export_folder(
                conn,
                screen_num,
                parent,
                text,
                clip,
                scale,
                &pal,
                &model::home_dir(),
                on_expose,
            ) else {
                return;
            };
            match app.changes.export(&task, &dest) {
                Ok(files) => {
                    let names: Vec<String> =
                        files.iter().map(|p| p.display().to_string()).collect();
                    let body = crate::i18n::format_exported_files(&names);
                    dialogs::show_info_box(
                        conn,
                        screen_num,
                        parent,
                        text,
                        scale,
                        &pal,
                        crate::i18n::tr(TITLE),
                        &body,
                        on_expose,
                    );
                }
                Err(e) => {
                    let e_tr = crate::i18n::translate_error(&e);
                    dialogs::show_info_box(
                        conn, screen_num, parent, text, scale, &pal, crate::i18n::tr(TITLE), &e_tr, on_expose,
                    );
                }
            }
        }
        "change" => {
            if task.kind == "cron" {
                let Some(val) = dialogs::show_cron_edit_dialog(
                    conn, screen_num, parent, text, clip, scale, &pal, &task, on_expose,
                ) else {
                    return;
                };
                let confirmed = if let Some(w) = crate::i18n::warning_tr(&task, "change", &app.tools) {
                    if !dialogs::show_warning_box(
                        conn, screen_num, parent, text, scale, &pal, &w.head, &w.text, on_expose,
                    ) {
                        return;
                    }
                    true
                } else {
                    false
                };
                if let Err(e) = app.changes.change_cron(&task, &val, confirmed) {
                    let msg = crate::i18n::format_nothing_else_changed(&e);
                    dialogs::show_info_box(
                        conn,
                        screen_num,
                        parent,
                        text,
                        scale,
                        &pal,
                        crate::i18n::tr(TITLE),
                        &msg,
                        on_expose,
                    );
                }
                app.rescan();
            } else {
                let Some(val) = dialogs::show_timer_edit_dialog(
                    conn, screen_num, parent, text, clip, scale, &pal, &task, on_expose,
                ) else {
                    return;
                };
                let confirmed = if let Some(w) = crate::i18n::warning_tr(&task, "change", &app.tools) {
                    if !dialogs::show_warning_box(
                        conn, screen_num, parent, text, scale, &pal, &w.head, &w.text, on_expose,
                    ) {
                        return;
                    }
                    true
                } else {
                    false
                };
                if let Err(e) = app.changes.change_timer(&task, &val, confirmed) {
                    let msg = crate::i18n::format_nothing_else_changed(&e);
                    dialogs::show_info_box(
                        conn,
                        screen_num,
                        parent,
                        text,
                        scale,
                        &pal,
                        crate::i18n::tr(TITLE),
                        &msg,
                        on_expose,
                    );
                }
                app.rescan();
            }
        }
        "run" | "end" | "enable" | "disable" | "delete" | "revert" => {
            let confirmed = if let Some(w) = crate::i18n::warning_tr(&task, key, &app.tools) {
                if !dialogs::show_warning_box(
                    conn, screen_num, parent, text, scale, &pal, &w.head, &w.text, on_expose,
                ) {
                    return;
                }
                true
            } else {
                if key == "delete" {
                    let q = delete_question(&task);
                    if !confirm_delete(
                        conn, screen_num, parent, text, scale, pal.light, &q, on_expose,
                    ) {
                        return;
                    }
                }
                false
            };
            let res = match key {
                "run" => app.changes.run(&task, confirmed),
                "end" => app.changes.end(&task, confirmed),
                "enable" => app.changes.enable(&task, confirmed),
                "disable" => app.changes.disable(&task, confirmed),
                "delete" => app.changes.delete(&task, confirmed),
                "revert" => app.changes.revert(&task, confirmed),
                _ => Ok(String::new()),
            };
            if let Err(e) = res {
                let msg = crate::i18n::format_nothing_else_changed(&e);
                dialogs::show_info_box(
                    conn,
                    screen_num,
                    parent,
                    text,
                    scale,
                    &pal,
                    crate::i18n::tr(TITLE),
                    &msg,
                    on_expose,
                );
            }
            app.rescan();
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Computer Management XEmbed wire helper (optional when --embed-into is set)
// ---------------------------------------------------------------------------

struct EmbedWire {
    out: std::fs::File,
    rx: Receiver<Option<String>>,
}

impl EmbedWire {
    fn start(wid: Window, has_pane: bool) -> io::Result<Self> {
        let dup_fd = unsafe { libc::dup(1) };
        if dup_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            libc::dup2(2, 1);
        }
        use std::os::fd::FromRawFd;
        let mut out = unsafe { std::fs::File::from_raw_fd(dup_fd) };
        let hello = json!({
            "proto": 1,
            "wid": wid,
            "pid": std::process::id(),
            "app": units::APP,
            "pane": has_pane,
            "tree": true,
            "toolbar": true,
        });
        let _ = writeln!(out, "EMBED {}", hello);
        let _ = out.flush();

        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("embed-stdin".to_string())
            .spawn(move || {
                let stdin = io::stdin();
                for line in stdin.lock().lines() {
                    match line {
                        Ok(l) => {
                            if tx.send(Some(l)).is_err() {
                                break;
                            }
                            crate::wake::notify();
                        }
                        Err(_) => break,
                    }
                }
                let _ = tx.send(None);
                crate::wake::notify();
            });
        Ok(Self { out, rx })
    }

    fn send_line(&mut self, line: &str) {
        let _ = writeln!(self.out, "{line}");
        let _ = self.out.flush();
    }
}

// ---------------------------------------------------------------------------
// Main GUI Entry Point
// ---------------------------------------------------------------------------

pub fn run_gui(opts: RunOptions) -> i32 {
    crate::i18n::reload();
    let sock_path = ipc::socket_path(units::APP, false);
    let _lock = if opts.embed.is_none()
        && !opts.standalone
        && opts.shot_path.is_none()
        && opts.shot_create_path.is_none()
    {
        match InstanceLock::acquire_app(units::APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                let msg = if let Some(ref sel) = opts.select {
                    format!("SELECT\t{sel}")
                } else if let Some(ref cr) = opts.create {
                    format!("CREATE\t{}", serde_json::to_string(cr).unwrap_or_default())
                } else {
                    "SHOW".to_string()
                };
                return if ipc::hand_over(
                    &sock_path,
                    &msg,
                    Duration::from_secs(8),
                    Duration::from_secs(5),
                )
                .is_some()
                {
                    0
                } else {
                    1
                };
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            if opts.embed.is_some() {
                eprintln!("{}: cannot embed: {e}", units::APP);
            } else {
                eprintln!("{}: cannot connect to X11 display: {e}", units::APP);
            }
            return 1;
        }
    };

    let geom_store = WindowGeomStore::for_app(units::APP).ok();
    let fallback_scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let place_hint = if opts.embed.is_none()
        && !opts.standalone
        && opts.shot_path.is_none()
        && opts.shot_create_path.is_none()
    {
        geom_store
            .as_ref()
            .and_then(|s| s.load("main", fallback_scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2))
    } else {
        None
    };
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);
    let default_w = theme_ts::px(1060, scale) as u32;
    let default_h = theme_ts::px(650, scale) as u32;

    let (win_x, win_y, win_w, win_h) = if opts.embed.is_some() {
        (0, 0, default_w, default_h)
    } else if opts.standalone || opts.shot_path.is_some() || opts.shot_create_path.is_some() {
        window_geom::clamp_to_workarea(&conn, screen_num, 60, 40, default_w, default_h, 640, 420)
    } else {
        let g = geom_store
            .as_ref()
            .and_then(|s| s.load("main", scale))
            .unwrap_or(SavedGeom::new(100, 80, default_w, default_h, false, scale));
        window_geom::clamp_to_workarea(&conn, screen_num, g.x, g.y, g.w, g.h, 640, 420)
    };

    let root = conn.setup().roots[screen_num].root;
    let depth = conn.setup().roots[screen_num].root_depth;
    let event_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;

    let (win, gc, wm_delete_atom, wm_protocols_atom, transient_parent) =
        if let Some(ref emb) = opts.embed {
            let Ok(wid) = conn.generate_id() else {
                eprintln!("{}: cannot embed: X11 id exhausted", units::APP);
                return 1;
            };
            let aux = CreateWindowAux::new()
                .background_pixmap(BackPixmap::NONE)
                .bit_gravity(Gravity::NORTH_WEST)
                .event_mask(event_mask);
            if let Err(e) = conn.create_window(
                depth,
                wid,
                emb.slot,
                0,
                0,
                win_w.min(u16::MAX as u32) as u16,
                win_h.min(u16::MAX as u32) as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &aux,
            ) {
                eprintln!("{}: cannot embed: {e}", units::APP);
                return 1;
            }
            if let Some(a) = conn
                .intern_atom(false, b"_XEMBED_INFO")
                .ok()
                .and_then(|c| c.reply().ok())
            {
                let _ = conn.change_property32(PropMode::REPLACE, wid, a.atom, a.atom, &[0, 1]);
            }
            let Ok(gc) = conn.generate_id() else {
                return 1;
            };
            let _ = conn.create_gc(gc, wid, &CreateGCAux::new().graphics_exposures(0));
            (wid, gc, 0, 0, if emb.top != 0 { emb.top } else { wid })
        } else {
            let Ok(mwin) = window_geom::create_zero_flicker_window(
                &conn,
                screen_num,
                win_x,
                win_y,
                win_w,
                win_h,
                640,
                420,
                None,
                event_mask,
            ) else {
                eprintln!("{}: failed to create X11 window", units::APP);
                return 1;
            };
            window_geom::set_window_title(&conn, mwin.window, crate::i18n::tr(TITLE));
            window_geom::set_wm_class(&conn, mwin.window, units::APP, "TaskScheduler");
            (
                mwin.window,
                mwin.gc,
                mwin.wm_delete_window,
                mwin.wm_protocols,
                mwin.window,
            )
        };
    let mut win_scale = WindowScale::attach(&conn, root, win, scale);

    let mut app = AppState::new(&opts, scale, win_w as i32, win_h as i32);
    if let Some(ref sel) = opts.select {
        if let Some(t) = app.snap.find_task(sel).cloned() {
            app.select_task_by_id(&t.id);
        }
    }

    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("{}: failed to initialize FreeType/Fontconfig text engine", units::APP);
        return 1;
    };
    text.set_mode(TextMode::from(app.theme_cache.snapshot().font_smoothing));
    let mut icons = IconLoader::new();
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, win_w, win_h);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = match ClipboardManager::new(&conn) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: clipboard init failed: {e}", units::APP);
            return 1;
        }
    };
    let pkeys = PhysicalKeys::from_connection(&conn);

    // Deterministic screenshot capture modes
    if let Some(ref path) = opts.shot_path {
        let _ = render_window(&mut surf, &mut text, &app);
        if let Some(parent_dir) = path.parent() {
            let _ = std::fs::create_dir_all(parent_dir);
        }
        let rc = match surf.save_png(path) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{}: save_png failed: {e}", units::APP);
                1
            }
        };
        surf.release(&conn);
        cursors.release(&conn);
        let _ = conn.destroy_window(win);
        let _ = conn.flush();
        return rc;
    }
    if let Some(ref path) = opts.shot_create_path {
        let dw = theme_ts::px(600, scale) as u32;
        let dh = theme_ts::px(540, scale) as u32;
        let mut dsurf = ShmSurface::new(&conn);
        dsurf.ensure_size(&conn, dw, dh);
        let st = TaskDialogState::for_create(opts.create.as_ref());
        let pal = app.palette();
        let _ = dialogs::render_task_dialog_into(&mut dsurf, &mut text, &st, scale, &pal, None);
        if let Some(parent_dir) = path.parent() {
            let _ = std::fs::create_dir_all(parent_dir);
        }
        let rc = match dsurf.save_png(path) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{}: save_png failed: {e}", units::APP);
                1
            }
        };
        dsurf.release(&conn);
        surf.release(&conn);
        cursors.release(&conn);
        let _ = conn.destroy_window(win);
        let _ = conn.flush();
        return rc;
    }

    // Paint initial frame BEFORE map_window (zero flash)
    let mut hits = render_and_clamp(&mut surf, &mut text, &mut app);
    let _ = conn.change_window_attributes(
        win,
        &ChangeWindowAttributesAux::new().background_pixmap(BackPixmap::NONE),
    );
    let _ = conn.map_window(win);
    let _ = surf.present(&conn, win, gc, depth);
    if opts.embed.is_none() {
        window_geom::raise_and_activate(&conn, root, win);
    }
    let _ = conn.flush();

    let mut embed_wire = if opts.embed.is_some() {
        EmbedWire::start(win, app.show_actions).ok()
    } else {
        None
    };

    let mut server = if opts.embed.is_none() && !opts.standalone {
        LineServer::bind(&sock_path).ok().flatten()
    } else {
        None
    };

    let (user_auto, sys_auto) = model::autostart_dirs();
    let etc = model::etc_root();
    let locale_path = nfua_common_rs::i18n::locale_file();
    let mut watch_paths = vec![
        model::unit_dir(),
        user_auto,
        etc.join("cron.d"),
        etc.join("crontab"),
        nfua_common_rs::theme::theme_file(),
        nfua_common_rs::theme::fonts_file(),
        locale_path.clone(),
    ];
    watch_paths.extend(sys_auto);
    let mut fswatch = FileWatcher::new(&watch_paths).ok();
    let mut cur_locale = crate::i18n::locale();

    let dbus_dirty = Arc::new(AtomicBool::new(false));
    let dbus_stop = Arc::new(AtomicBool::new(false));
    let watched_units: model::SharedWatchedUnits = Arc::new(std::sync::RwLock::new(
        model::WatchedUnits::from_snapshot(&app.snap),
    ));
    model::spawn_bus_watcher(
        Arc::clone(&dbus_dirty),
        Arc::clone(&dbus_stop),
        Arc::clone(&watched_units),
    );
    let mut watched_scan = app.scans;

    let debounce_ms: u64 = model::test_env_var("NFUA_TASKSCHED_DEBOUNCE_MS")
        .and_then(|s| s.parse().ok())
        .unwrap_or(400);

    // Pre-filled `--create ...` modal on startup
    if let Some(ref pre_spec) = opts.create {
        let pal = app.palette();
        let st = TaskDialogState::for_create(Some(pre_spec));
        let mut on_expose = || {
            let _ = surf.present(&conn, win, gc, depth);
            let _ = conn.flush();
        };
        if let TaskDialogOutcome::Accepted(spec) = dialogs::show_task_dialog(
            &conn,
            screen_num,
            transient_parent,
            &mut text,
            &mut clip,
            scale,
            &pal,
            st,
            None,
            &mut on_expose,
        ) {
            match app.changes.create(&spec) {
                Ok(tname) => {
                    app.rescan();
                    app.select_task_by_id(&format!("user:{tname}"));
                }
                Err(e) => {
                    let e_tr = crate::i18n::translate_error(&e);
                    dialogs::show_info_box(
                        &conn,
                        screen_num,
                        transient_parent,
                        &mut text,
                        scale,
                        &pal,
                        crate::i18n::tr(TITLE),
                        &e_tr,
                        &mut on_expose,
                    );
                }
            }
            hits = render_and_clamp(&mut surf, &mut text, &mut app);
            let _ = surf.present(&conn, win, gc, depth);
            let _ = conn.flush();
        }
    }

    let keys = build_keys();

    crate::wake::install_signals();
    let mut x_dead = false;
    while !app.quit {
        let mut dirty = false;
        crate::wake::drain();
        app.list_view_h = hits.list_rect.h;
        if crate::wake::stop_requested() {
            app.quit = true;
            break;
        }

        // A lost X connection makes the socket readable forever: stop instead of
        // spinning `poll` at 100 % CPU.
        while let Some(ev) = next_x_event(&conn, &mut x_dead) {
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
                scale = ch.new;
                app.scale = scale;
                icons.clear();
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                if opts.embed.is_none() {
                    let min_w = theme_ts::px(640, scale).max(320) as u32;
                    let min_h = theme_ts::px(420, scale).max(240) as u32;
                    let mut hints = [0u32; 18];
                    hints[0] = 1 << 4; // PMinSize
                    hints[5] = min_w;
                    hints[6] = min_h;
                    let _ = conn.change_property32(
                        PropMode::REPLACE,
                        win,
                        AtomEnum::WM_NORMAL_HINTS,
                        AtomEnum::WM_SIZE_HINTS,
                        &hints,
                    );
                }
                app.inspector_h = ((app.inspector_h as f32) * ratio).round().max(120.0) as i32;
                app.list_scroll_y = ((app.list_scroll_y as f32) * ratio).round().max(0.0) as i32;
                app.inspector_scroll_y =
                    ((app.inspector_scroll_y as f32) * ratio).round().max(0.0) as i32;
                app.drag = DragState::None;
                app.hover_pt = None;
                dirty = true;
            }
            match ev {
                Event::Expose(e) if e.window == win => {
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                }
                Event::ConfigureNotify(e) if e.window == win => {
                    let nw = (e.width as u32).max(200);
                    let nh = (e.height as u32).max(160);
                    if nw as i32 != app.width || nh as i32 != app.height {
                        app.width = nw as i32;
                        app.height = nh as i32;
                        surf.ensure_size(&conn, nw, nh);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm)
                    if cm.window == win
                        && wm_protocols_atom != 0
                        && cm.type_ == wm_protocols_atom
                        && cm.data.as_data32()[0] == wm_delete_atom =>
                {
                    app.quit = true;
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(ev) => {
                    clip.handle_selection_clear(&ev);
                }
                Event::LeaveNotify(_) => {
                    if app.hover_pt.is_some() {
                        app.hover_pt = None;
                        dirty = true;
                    }
                }
                Event::MotionNotify(m) if m.event == win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    app.hover_pt = Some((mx, my));
                    match app.drag {
                        DragState::InspectorSplit => {
                            let body_bot = app.height - theme_ts::px(26, scale) - theme_ts::px(12, scale);
                            let body_h = (app.height - theme_ts::px(98 + 26, scale)).max(120);
                            let min_insp = theme_ts::px(160, scale);
                            let max_insp = (body_h - theme_ts::px(150, scale)).max(min_insp);
                            app.inspector_h = (body_bot - my).clamp(min_insp, max_insp);
                            dirty = true;
                        }
                        DragState::ListScroll { grab_off } => {
                            if let Some(sb) = hits.list_vscroll {
                                app.list_scroll_y = sb.drag_scroll(my, grab_off);
                                dirty = true;
                            }
                        }
                        DragState::InspectorScroll { grab_off } => {
                            if let Some(sb) = hits.inspector_vscroll {
                                app.inspector_scroll_y = sb.drag_scroll(my, grab_off);
                                dirty = true;
                            }
                        }
                        DragState::None => {
                            let ck = if hits.inspector_split.contains(mx, my) {
                                CursorKind::ResizeNS
                            } else if hits.search_rect.contains(mx, my)
                                && !hits.search_clear_btn.contains(mx, my)
                            {
                                CursorKind::Text
                            } else if hits.new_task_btn.contains(mx, my)
                                || hits.refresh_btn.contains(mx, my)
                                || hits.inspector_btn.contains(mx, my)
                                || hits.more_btn.contains(mx, my)
                                || hits.search_clear_btn.contains(mx, my)
                                || hits.clear_filters_btn.contains(mx, my)
                                || hits.status_pills.iter().any(|(_, r)| r.contains(mx, my))
                                || hits.filter_chips.iter().any(|(_, r)| r.contains(mx, my))
                                || hits.card_toggle_btns.iter().any(|(_, _, r)| r.contains(mx, my))
                                || hits.card_run_btns.iter().any(|(_, _, r)| r.contains(mx, my))
                                || hits.inspector_tabs.iter().any(|(_, r)| r.contains(mx, my))
                                || hits
                                    .inspector_actions
                                    .iter()
                                    .any(|(_, r, en)| *en && r.contains(mx, my))
                                || hits.task_cards.iter().any(|(_, r)| r.contains(mx, my))
                            {
                                CursorKind::Pointer
                            } else {
                                CursorKind::Arrow
                            };
                            cursors.set(&conn, win, ck);
                            dirty = true;
                        }
                    }
                }
                Event::ButtonRelease(b) if b.event == win && b.detail == 1 => {
                    if app.drag != DragState::None {
                        let was_split = app.drag == DragState::InspectorSplit;
                        app.drag = DragState::None;
                        if was_split {
                            app.save_splitters();
                        }
                        dirty = true;
                    }
                }
                Event::ButtonPress(b) if b.event == win => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    // Wheel scrolling
                    if WheelCoalescer::dir_from_button(b.detail).is_some() {
                        let step = theme_ts::px(WHEEL_STEP_LPX, scale);
                        let delta = if matches!(b.detail, 4 | 6) { -step } else { step };
                        if hits.list_rect.contains(mx, my) {
                            // Same limit the renderer and the scrollbar use (the old local
                            // estimate overshot by one card gap, so the first notch back up
                            // after reaching the end did nothing).
                            let max_y = hits.list_vscroll.map_or(0, |sb| sb.max_scroll.max(0));
                            app.list_scroll_y = (app.list_scroll_y + delta).clamp(0, max_y);
                        } else if hits.inspector_rect.contains(mx, my) {
                            let max_y = hits.inspector_vscroll.map_or(0, |sb| sb.max_scroll);
                            app.inspector_scroll_y = (app.inspector_scroll_y + delta).clamp(0, max_y);
                        }
                        dirty = true;
                        continue;
                    }

                    // Right-click task context menu
                    if b.detail == 3 {
                        if hits.list_rect.contains(mx, my) {
                            for (tid, cr) in &hits.task_cards {
                                if cr.contains(mx, my) {
                                    app.selected_task_id = Some(tid.clone());
                                    app.history_for = None;
                                    app.ensure_history_if_needed();
                                    hits = render_and_clamp(&mut surf, &mut text, &mut app);
                                    let _ = surf.present(&conn, win, gc, depth);
                                    let _ = conn.flush();
                                    break;
                                }
                            }
                            if let Some(t) = app.current_task().cloned() {
                                let items = build_task_menu_items(&app, &t);
                                let pal = app.palette();
                                let mut on_exp = || {
                                    let _ = surf.present(&conn, win, gc, depth);
                                    let _ = conn.flush();
                                };
                                if let Some(picked) = show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut icons,
                                    &items,
                                    b.root_x as i32,
                                    b.root_y as i32,
                                    scale,
                                    None,
                                    Some(pal.light),
                                    Some(&mut on_exp),
                                ) {
                                    execute_action(
                                        &picked,
                                        &mut app,
                                        &conn,
                                        screen_num,
                                        transient_parent,
                                        &mut text,
                                        &mut clip,
                                        &mut on_exp,
                                    );
                                    dirty = true;
                                }
                            }
                        }
                        continue;
                    }

                    if b.detail != 1 {
                        continue;
                    }

                    // Scrollbar drag & track click-jump
                    if let Some(sb) = hits.list_vscroll {
                        if let Some((grab_off, jumped)) = sb.on_press(mx, my) {
                            if let Some(ns) = jumped {
                                app.list_scroll_y = ns;
                            }
                            app.drag = DragState::ListScroll { grab_off };
                            dirty = true;
                            continue;
                        }
                    }
                    if let Some(sb) = hits.inspector_vscroll {
                        if let Some((grab_off, jumped)) = sb.on_press(mx, my) {
                            if let Some(ns) = jumped {
                                app.inspector_scroll_y = ns;
                            }
                            app.drag = DragState::InspectorScroll { grab_off };
                            dirty = true;
                            continue;
                        }
                    }

                    // Search focus / clear
                    if !app.search.value.is_empty() && hits.search_clear_btn.contains(mx, my) {
                        app.search = TextField::new("", false);
                        app.list_scroll_y = 0;
                        app.search_focused = true;
                        dirty = true;
                        continue;
                    }
                    if hits.search_rect.contains(mx, my) {
                        app.search_focused = true;
                        dirty = true;
                        continue;
                    }
                    if app.search_focused {
                        app.search_focused = false;
                        dirty = true;
                    }

                    // Header Row 1 buttons
                    if hits.new_task_btn.contains(mx, my) {
                        let mut on_exp = || {
                            let _ = surf.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        execute_action(
                            "create",
                            &mut app,
                            &conn,
                            screen_num,
                            transient_parent,
                            &mut text,
                            &mut clip,
                            &mut on_exp,
                        );
                        dirty = true;
                        continue;
                    }
                    if hits.refresh_btn.contains(mx, my) {
                        app.rescan();
                        dirty = true;
                        continue;
                    }
                    if hits.inspector_btn.contains(mx, my) {
                        app.set_actions_pane(!app.show_actions, true);
                        dirty = true;
                        continue;
                    }
                    if hits.more_btn.contains(mx, my) {
                        let items = build_overflow_menu_items(&app);
                        let pal = app.palette();
                        let mut on_exp = || {
                            let _ = surf.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        if let Some(picked) = show_context_menu_with_expose(
                            &conn,
                            screen_num,
                            &mut text,
                            &mut icons,
                            &items,
                            b.root_x as i32,
                            b.root_y as i32 + theme_ts::px(14, scale),
                            scale,
                            None,
                            Some(pal.light),
                            Some(&mut on_exp),
                        ) {
                            execute_action(
                                &picked,
                                &mut app,
                                &conn,
                                screen_num,
                                transient_parent,
                                &mut text,
                                &mut clip,
                                &mut on_exp,
                            );
                            dirty = true;
                        }
                        continue;
                    }

                    // Status summary pill toggle
                    let mut hit_pill = false;
                    for &(sf, pr) in &hits.status_pills {
                        if pr.contains(mx, my) {
                            app.status_filter = if app.status_filter == Some(sf) {
                                None
                            } else {
                                Some(sf)
                            };
                            app.list_scroll_y = 0;
                            let list = app.visible_tasks();
                            if !list
                                .iter()
                                .any(|t| Some(t.id.as_str()) == app.selected_task_id.as_deref())
                            {
                                app.selected_task_id = list.first().map(|t| t.id.clone());
                            }
                            hit_pill = true;
                            dirty = true;
                            break;
                        }
                    }
                    if hit_pill {
                        continue;
                    }

                    // Filter chips (`All`, `My Tasks`, `System Timers`, `Cron`, `At Login`)
                    let mut hit_chip = false;
                    for &(flt, cr) in &hits.filter_chips {
                        if cr.contains(mx, my) {
                            app.select_filter(flt);
                            hit_chip = true;
                            dirty = true;
                            break;
                        }
                    }
                    if hit_chip {
                        continue;
                    }

                    // Empty-state Clear Filters button
                    if hits.clear_filters_btn.contains(mx, my) {
                        app.search = TextField::new("", false);
                        app.status_filter = None;
                        app.select_filter(TaskFilter::All);
                        dirty = true;
                        continue;
                    }

                    // Inspector splitter drag
                    if hits.inspector_split.contains(mx, my) {
                        app.drag = DragState::InspectorSplit;
                        continue;
                    }

                    // Inline Card Toggle Switch
                    let mut card_action: Option<(String, &'static str)> = None;
                    for (tid, cur_en, tr) in &hits.card_toggle_btns {
                        if tr.contains(mx, my) {
                            card_action =
                                Some((tid.clone(), if *cur_en { "disable" } else { "enable" }));
                            break;
                        }
                    }
                    if card_action.is_none() {
                        for (tid, cur_run, br) in &hits.card_run_btns {
                            if br.contains(mx, my) {
                                card_action =
                                    Some((tid.clone(), if *cur_run { "end" } else { "run" }));
                                break;
                            }
                        }
                    }
                    if let Some((tid, act_key)) = card_action {
                        app.selected_task_id = Some(tid);
                        hits = render_and_clamp(&mut surf, &mut text, &mut app);
                        let _ = surf.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                        let mut on_exp = || {
                            let _ = surf.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        execute_action(
                            act_key,
                            &mut app,
                            &conn,
                            screen_num,
                            transient_parent,
                            &mut text,
                            &mut clip,
                            &mut on_exp,
                        );
                        dirty = true;
                        continue;
                    }

                    // Task card click (select) & double-click (Properties)
                    let mut dbl_props = false;
                    let mut hit_card = false;
                    for (tid, cr) in &hits.task_cards {
                        if cr.contains(mx, my) {
                            let now = Instant::now();
                            if let Some((ref prev_id, prev_t)) = app.last_click {
                                if prev_id == tid
                                    && now.duration_since(prev_t) < Duration::from_millis(400)
                                {
                                    dbl_props = true;
                                }
                            }
                            app.last_click = Some((tid.clone(), now));
                            app.selected_task_id = Some(tid.clone());
                            app.inspector_scroll_y = 0;
                            app.history_for = None;
                            app.ensure_history_if_needed();
                            hit_card = true;
                            dirty = true;
                            break;
                        }
                    }
                    if dbl_props {
                        hits = render_and_clamp(&mut surf, &mut text, &mut app);
                        let _ = surf.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                        let mut on_exp = || {
                            let _ = surf.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        execute_action(
                            "properties",
                            &mut app,
                            &conn,
                            screen_num,
                            transient_parent,
                            &mut text,
                            &mut clip,
                            &mut on_exp,
                        );
                        dirty = true;
                        continue;
                    }
                    if hit_card {
                        continue;
                    }

                    // Inspector tabs (`Details` | `History`)
                    let mut hit_tab = false;
                    for &(ti, tr) in &hits.inspector_tabs {
                        if tr.contains(mx, my) {
                            app.inspector_tab = ti;
                            app.inspector_scroll_y = 0;
                            app.ensure_history_if_needed();
                            hit_tab = true;
                            dirty = true;
                            break;
                        }
                    }
                    if hit_tab {
                        continue;
                    }

                    // Inspector Recent Activity jump
                    for (tid, rr) in &hits.recent_run_rows {
                        if rr.contains(mx, my) {
                            app.select_task_by_id(tid);
                            dirty = true;
                            break;
                        }
                    }

                    // Inspector footer action buttons
                    let mut insp_act = None;
                    for (k, ar, en) in &hits.inspector_actions {
                        if *en && ar.contains(mx, my) {
                            insp_act = Some(k.clone());
                            break;
                        }
                    }
                    if let Some(k) = insp_act {
                        let mut on_exp = || {
                            let _ = surf.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        execute_action(
                            &k,
                            &mut app,
                            &conn,
                            screen_num,
                            transient_parent,
                            &mut text,
                            &mut clip,
                            &mut on_exp,
                        );
                        dirty = true;
                    }
                }
                Event::KeyPress(k) if k.event == win => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let ks_base = pkeys.group0_keysym(k.detail);
                    let ks = pkeys.shifted_keysym(k.detail, shift);

                    if app.search_focused {
                        if ks_base == XK_ESCAPE {
                            if !app.search.value.is_empty() {
                                app.search = TextField::new("", false);
                                app.list_scroll_y = 0;
                            } else {
                                app.search_focused = false;
                            }
                            dirty = true;
                        } else if matches!(ks_base, XK_RETURN | XK_KP_ENTER | XK_DOWN) {
                            app.search_focused = false;
                            dirty = true;
                        } else if app.search.handle_key(ks, ctrl, &mut clip, &conn, win) {
                            app.list_scroll_y = 0;
                            let list = app.visible_tasks();
                            if !list
                                .iter()
                                .any(|t| Some(t.id.as_str()) == app.selected_task_id.as_deref())
                            {
                                app.selected_task_id = list.first().map(|t| t.id.clone());
                            }
                            dirty = true;
                        }
                        continue;
                    }

                    match ks_base {
                        XK_F5 => {
                            app.rescan();
                            dirty = true;
                        }
                        0x0066 | 0x0046 if ctrl => {
                            app.search_focused = true;
                            dirty = true;
                        }
                        0x002f if !ctrl => {
                            app.search_focused = true;
                            dirty = true;
                        }
                        0x006e | 0x004e if ctrl => {
                            let mut on_exp = || {
                                let _ = surf.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            execute_action(
                                "create",
                                &mut app,
                                &conn,
                                screen_num,
                                transient_parent,
                                &mut text,
                                &mut clip,
                                &mut on_exp,
                            );
                            dirty = true;
                        }
                        XK_UP => {
                            let list = app.visible_tasks();
                            if let Some(cur) = app.selected_task_id.as_deref() {
                                if let Some(pos) = list.iter().position(|t| t.id == cur) {
                                    if pos > 0 {
                                        app.selected_task_id = Some(list[pos - 1].id.clone());
                                        app.inspector_scroll_y = 0;
                                        app.history_for = None;
                                        app.ensure_history_if_needed();
                                        app.scroll_selected_into_view();
                                        dirty = true;
                                    }
                                }
                            }
                        }
                        XK_DOWN => {
                            let list = app.visible_tasks();
                            if let Some(cur) = app.selected_task_id.as_deref() {
                                if let Some(pos) = list.iter().position(|t| t.id == cur) {
                                    if pos + 1 < list.len() {
                                        app.selected_task_id = Some(list[pos + 1].id.clone());
                                        app.inspector_scroll_y = 0;
                                        app.history_for = None;
                                        app.ensure_history_if_needed();
                                        app.scroll_selected_into_view();
                                        dirty = true;
                                    }
                                }
                            }
                        }
                        XK_RETURN | XK_KP_ENTER => {
                            let mut on_exp = || {
                                let _ = surf.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            execute_action(
                                "properties",
                                &mut app,
                                &conn,
                                screen_num,
                                transient_parent,
                                &mut text,
                                &mut clip,
                                &mut on_exp,
                            );
                            dirty = true;
                        }
                        XK_DELETE => {
                            let mut on_exp = || {
                                let _ = surf.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            execute_action(
                                "delete",
                                &mut app,
                                &conn,
                                screen_num,
                                transient_parent,
                                &mut text,
                                &mut clip,
                                &mut on_exp,
                            );
                            dirty = true;
                        }
                        0x0063 | 0x0043 if ctrl => {
                            if let Some(t) = app.current_task() {
                                let summary = format!(
                                    "{}\t{}\t{}\t{}",
                                    t.name,
                                    t.status,
                                    t.trigger_text(),
                                    t.last_result
                                );
                                clip.set_text(&conn, win, summary);
                            }
                        }
                        XK_ESCAPE => {
                            if app.drag != DragState::None {
                                app.drag = DragState::None;
                            } else if !app.search.value.is_empty() || app.status_filter.is_some() {
                                app.search = TextField::new("", false);
                                app.status_filter = None;
                                dirty = true;
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        // Poll IPC Unix socket server
        if let Some(ref mut srv) = server {
            let mut pending_create: Option<TaskSpec> = None;
            let mut pending_action: Option<String> = None;
            let mut pending_sets: Vec<(String, Value)> = Vec::new();
            let in_harness = model::test_harness_active();
            srv.poll_once(|line, pid| {
                let caller_ok = || {
                    ipc_caller_allowed(Some(pid), &app.tools, std::path::Path::new("/proc"), in_harness)
                };
                if let Some(rest) = line.strip_prefix("DO ") {
                    if rest.trim() == "refresh" {
                        app.rescan();
                        dirty = true;
                        return Some("OK".to_string());
                    }
                    return Some(format!("ERR unknown action {}", rest.trim()));
                }
                if line.starts_with("SET") && !caller_ok() {
                    return Some("ERR read-only for automated sessions".to_string());
                }
                let cfg_snap = std::cell::RefCell::new(app.cfg.data.clone());
                let st_snap = if line == "STATUS" {
                    Some(app.status_json())
                } else {
                    None
                };
                if let Some(r) = cli::serve_hook(
                    line,
                    &keys,
                    || cfg_snap.borrow().clone(),
                    |k, v| {
                        cfg_snap.borrow_mut().insert(k.to_string(), v.clone());
                        pending_sets.push((k.to_string(), v));
                        Ok(())
                    },
                    || st_snap.clone().unwrap_or_default(),
                ) {
                    return Some(r);
                }
                if line == "SHOW" {
                    window_geom::raise_and_activate(&conn, root, win);
                    let _ = conn.flush();
                    return Some("OK".to_string());
                }
                if let Some(q) = line.strip_prefix("SELECT\t") {
                    if !caller_ok() {
                        return Some("ERR read-only for automated sessions".to_string());
                    }
                    window_geom::raise_and_activate(&conn, root, win);
                    if let Some(t) = app.snap.find_task(q).cloned() {
                        app.select_task_by_id(&t.id);
                        dirty = true;
                        return Some(format!("OK {}", t.id));
                    }
                    return Some(format!("ERR no task matches {q}"));
                }
                if let Some(raw_json) = line.strip_prefix("CREATE\t") {
                    if !caller_ok() {
                        return Some("ERR read-only for automated sessions".to_string());
                    }
                    window_geom::raise_and_activate(&conn, root, win);
                    match serde_json::from_str::<TaskSpec>(raw_json) {
                        Ok(sp) => {
                            pending_create = Some(sp);
                            return Some("OK".to_string());
                        }
                        Err(_) => return Some("ERR bad task".to_string()),
                    }
                }
                if let Some(ak) = line.strip_prefix("ACTION\t") {
                    if !caller_ok() {
                        return Some("ERR read-only for automated sessions".to_string());
                    }
                    if app.allowed(ak, app.current_task()) {
                        pending_action = Some(ak.to_string());
                        return Some("OK".to_string());
                    }
                    return Some("ERR not available".to_string());
                }
                if line == "PING" {
                    return Some("OK".to_string());
                }
                if line == "QUIT" {
                    if !caller_ok() {
                        return Some("ERR read-only for automated sessions".to_string());
                    }
                    app.quit = true;
                    return Some("OK".to_string());
                }
                None
            });
            for (k, v) in pending_sets {
                if k == "theme" {
                    if let Some(s_val) = v.as_str() {
                        app.set_theme(s_val);
                        dirty = true;
                    }
                } else if k == "style" {
                    if let Some(s_val) = v.as_str() {
                        app.set_style(s_val);
                        dirty = true;
                    }
                } else if k == "actions_pane" {
                    if let Some(b_val) = v.as_bool() {
                        app.set_actions_pane(b_val, true);
                        dirty = true;
                    }
                }
            }
            if let Some(sp) = pending_create {
                let pal = app.palette();
                let st = TaskDialogState::for_create(Some(&sp));
                let mut on_exp = || {
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let TaskDialogOutcome::Accepted(spec) = dialogs::show_task_dialog(
                    &conn,
                    screen_num,
                    transient_parent,
                    &mut text,
                    &mut clip,
                    scale,
                    &pal,
                    st,
                    None,
                    &mut on_exp,
                ) {
                    if let Ok(tname) = app.changes.create(&spec) {
                        app.rescan();
                        app.select_task_by_id(&format!("user:{tname}"));
                    }
                    dirty = true;
                }
            }
            if let Some(ak) = pending_action {
                let mut on_exp = || {
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                };
                execute_action(
                    &ak,
                    &mut app,
                    &conn,
                    screen_num,
                    transient_parent,
                    &mut text,
                    &mut clip,
                    &mut on_exp,
                );
                dirty = true;
            }
        }

        // Poll Computer Management embed wire
        if let Some(ref mut ew) = embed_wire {
            while let Ok(msg) = ew.rx.try_recv() {
                match msg {
                    None => {
                        app.quit = true;
                    }
                    Some(line) => {
                        let trimmed = line.trim();
                        if trimmed == "@QUIT" || trimmed == "QUIT" {
                            app.quit = true;
                        } else if let Some(rest) = trimmed.strip_prefix("@PANE ") {
                            app.set_actions_pane(rest.trim() == "1", false);
                            ew.send_line("R OK");
                            dirty = true;
                        } else if trimmed == "@MENUS" || trimmed.starts_with("@MENUS ") {
                            ew.send_line("MENUS []");
                        } else if trimmed == "@TOOLBAR" || trimmed.starts_with("@TOOLBAR ") {
                            ew.send_line("TOOLBAR []");
                        } else if trimmed == "@TREE" || trimmed.starts_with("@TREE ") {
                            let tree = json!({
                                "t": crate::i18n::folder_label("Task Scheduler (Local)"), "p": "0", "x": true, "on": true,
                                "k": [{
                                    "t": crate::i18n::folder_label("Task Scheduler Library"), "p": "0/0", "x": true, "on": true,
                                    "k": model::FOLDERS[1..].iter().enumerate().map(|(i, f)| {
                                        json!({"t": crate::i18n::folder_label(f), "p": format!("0/0/{i}"), "x": false, "on": true, "k": []})
                                    }).collect::<Vec<_>>()
                                }]
                            });
                            ew.send_line(&format!("TREE {tree}"));
                        } else if let Some(path) = trimmed.strip_prefix("@TREESEL ") {
                            let p = path.trim();
                            if p == "0" {
                                app.select_nav(NavNode::Root);
                            } else if p == "0/0" {
                                app.select_nav(NavNode::Library);
                            } else if let Some(idx_s) = p.strip_prefix("0/0/") {
                                if let Ok(i) = idx_s.parse::<usize>() {
                                    if let Some(&f) = model::FOLDERS.get(i + 1) {
                                        app.select_nav(NavNode::Folder(f.to_string()));
                                    }
                                }
                            }
                            ew.send_line("R OK");
                            dirty = true;
                        } else if let Some(act_id) = trimmed.strip_prefix("@TRIGGER ") {
                            let mut on_exp = || {
                                let _ = surf.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            execute_action(
                                act_id.trim(),
                                &mut app,
                                &conn,
                                screen_num,
                                transient_parent,
                                &mut text,
                                &mut clip,
                                &mut on_exp,
                            );
                            ew.send_line("R OK");
                            dirty = true;
                        } else if trimmed == "PING" {
                            ew.send_line("R OK");
                        } else if trimmed == "STATUS" {
                            ew.send_line(&format!("R {}", Value::Object(app.status_json())));
                        } else {
                            ew.send_line("R OK");
                        }
                    }
                }
            }
        }

        // Watch inotify & D-Bus changes
        if let Some(ref mut fw) = fswatch {
            let changed = fw.drain_changes();
            if !changed.is_empty() {
                app.events += changed.len();
                if app.theme_cache.refresh() {
                    text.set_mode(TextMode::from(app.theme_cache.snapshot().font_smoothing));
                    dirty = true;
                }
                if changed.iter().any(|p| p == &locale_path) {
                    crate::i18n::reload();
                    let next_locale = crate::i18n::locale();
                    if next_locale != cur_locale {
                        cur_locale = next_locale;
                        if opts.embed.is_none() {
                            window_geom::set_window_title(&conn, win, crate::i18n::tr(TITLE));
                        }
                        dirty = true;
                    }
                }
                let non_theme = changed.iter().any(|p| {
                    p != &nfua_common_rs::theme::theme_file()
                        && p != &nfua_common_rs::theme::fonts_file()
                        && p != &locale_path
                });
                if non_theme {
                    app.pending_rescan_at = Some(Instant::now() + Duration::from_millis(debounce_ms));
                }
            }
        }
        if dbus_dirty.swap(false, Ordering::Relaxed) {
            app.events += 1;
            app.pending_rescan_at = Some(Instant::now() + Duration::from_millis(debounce_ms));
        }

        let now = Instant::now();
        if app.pending_rescan_at.map(|t| now >= t).unwrap_or(false) {
            app.pending_rescan_at = None;
            app.rescan();
            dirty = true;
        } else if app.next_wake.map(|t| now >= t).unwrap_or(false) {
            app.rescan();
            dirty = true;
        }

        if app.scans != watched_scan {
            watched_scan = app.scans;
            if let Ok(mut w) = watched_units.write() {
                *w = model::WatchedUnits::from_snapshot(&app.snap);
            }
        }

        if dirty && !app.quit {
            hits = render_and_clamp(&mut surf, &mut text, &mut app);
            let _ = surf.present(&conn, win, gc, depth);
            let _ = conn.flush();
        }

        if app.quit {
            break;
        }

        let mut pfds = vec![libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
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
        if let Some(ref fw) = fswatch {
            pfds.push(libc::pollfd {
                fd: fw.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if x_dead {
            app.quit = true;
        }
        if crate::wake::read_fd() >= 0 {
            pfds.push(libc::pollfd {
                fd: crate::wake::read_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // Idle = no timeout (0 wakeups/s): X events, IPC, inotify, D-Bus and the embed
        // wire all wake the loop through their fds / the wake pipe. Only a scheduled
        // rescan sets a deadline. Without the wake pipe fall back to a slow tick.
        let mut timeout_ms: i32 = if crate::wake::read_fd() >= 0 { -1 } else { 500 };
        if let Some(at) = app.pending_rescan_at {
            let rem = at.saturating_duration_since(Instant::now()).as_millis() as i32;
            timeout_ms = min_timeout(timeout_ms, rem.max(5));
        }
        if let Some(nw) = app.next_wake {
            let rem = nw
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(60_000) as i32;
            timeout_ms = min_timeout(timeout_ms, rem.max(20));
        }
        if app.quit {
            break;
        }
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
    }

    dbus_stop.store(true, Ordering::Relaxed);

    if opts.embed.is_none() && !opts.standalone {
        if let Some(ref store) = geom_store {
            if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, root, win) {
                let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
            }
        }
        app.save_splitters();
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    0
}

/// Next queued X event; marks `dead` (and returns `None`) when the connection is gone.
fn next_x_event(conn: &RustConnection, dead: &mut bool) -> Option<Event> {
    match conn.poll_for_event() {
        Ok(ev) => ev,
        Err(_) => {
            *dead = true;
            None
        }
    }
}

/// `min` for poll timeouts where a negative value means "no timeout".
fn min_timeout(cur: i32, other: i32) -> i32 {
    if cur < 0 {
        other
    } else {
        cur.min(other)
    }
}

#[allow(dead_code)]
pub fn _touch_configure_aux() -> ConfigureWindowAux {
    ConfigureWindowAux::new()
}

fn ipc_caller_allowed(
    pid: Option<u32>,
    tools: &model::Tools,
    proc_root: &std::path::Path,
    in_harness: bool,
) -> bool {
    let Some(p) = pid.filter(|&p| p > 0) else {
        return false;
    };
    if tools.has_standins() && in_harness {
        return true;
    }
    model::agent_in_chain(Some(p as i32), proc_root).is_none()
}

#[cfg(test)]
mod qa_tests {
    use super::*;
    use std::fs;

    fn row(op: &str, id: u32, corr: &str) -> HistoryRow {
        HistoryRow {
            level: "Information".to_string(),
            time: 0.0,
            event_id: id,
            category: "Trigger".to_string(),
            op: op.to_string(),
            correlation: corr.to_string(),
            message: String::new(),
        }
    }

    #[test]
    fn history_meta_has_no_stray_space_or_empty_parens() {
        let m = history_meta(&row("", 0, "aa36d9e7"));
        assert!(m.ends_with(" (aa36d9e7)"), "{m}");
        assert!(!m.contains("( "), "{m}");
        let m = history_meta(&row("Info", 102, "c133b681"));
        assert!(m.ends_with(" (Info #102 c133b681)"), "{m}");
        let m = history_meta(&row("", 0, ""));
        assert!(!m.contains('('), "{m}");
        assert!(m.starts_with("Trigger · "), "{m}");
    }

    #[test]
    fn cards_cut_by_the_list_edge_stay_clickable_only_where_visible() {
        let list = Rect::new(0, 100, 500, 300);
        // Half above the top edge: only the visible lower part is clickable.
        let r = clip_rows(Rect::new(10, 70, 480, 62), list).expect("partly visible");
        assert_eq!((r.y, r.h), (100, 32));
        // Cut by the bottom edge.
        let r = clip_rows(Rect::new(10, 370, 480, 62), list).expect("partly visible");
        assert_eq!((r.y, r.h), (370, 30));
        // Fully outside.
        assert!(clip_rows(Rect::new(10, 20, 480, 62), list).is_none());
        assert!(clip_rows(Rect::new(10, 400, 480, 62), list).is_none());
    }

    #[test]
    fn wheel_notch_moves_about_one_card() {
        // A card plus its gap is 70 lpx: one notch must move most of a card, not a third.
        assert!((50..=80).contains(&WHEEL_STEP_LPX));
    }

    #[test]
    fn helper_programs_are_reaped_not_left_as_zombies() {
        let pid = spawn_reaped(Command::new("true").stdin(Stdio::null())).expect("spawn true");
        let proc_dir = std::path::PathBuf::from(format!("/proc/{pid}"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while proc_dir.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let state = std::fs::read_to_string(proc_dir.join("stat")).unwrap_or_default();
        assert!(!proc_dir.exists(), "child {pid} was not reaped: {state}");
    }

    #[test]
    fn auto_rescan_is_rate_limited_and_nan_safe() {
        assert_eq!(next_wake_delay(100.0, 100.0), MIN_AUTO_RESCAN_S);
        assert_eq!(next_wake_delay(90.0, 100.0), MIN_AUTO_RESCAN_S);
        assert_eq!(next_wake_delay(1.0e12, 0.0), 86400.0);
        assert_eq!(next_wake_delay(f64::INFINITY, 0.0), 86400.0);
        assert_eq!(next_wake_delay(f64::NAN, 0.0), 86400.0);
        assert!((next_wake_delay(160.0, 100.0) - 61.5).abs() < 1e-9);
        // Must be accepted by Duration (panics on NaN / negative).
        let _ = Duration::from_secs_f64(next_wake_delay(f64::NAN, f64::NAN));
    }

    #[test]
    fn poll_timeout_min_treats_negative_as_infinite() {
        assert_eq!(min_timeout(-1, 250), 250);
        assert_eq!(min_timeout(500, 20), 20);
        assert_eq!(min_timeout(20, 500), 20);
    }

    #[test]
    fn idle_main_loop_has_no_periodic_timeout() {
        let src = include_str!("ui.rs");
        let old = concat!("if opts.embed.is_some() { 50 } else { ", "500 }");
        assert!(!src.contains(old), "idle loop must sleep until an fd / the wake pipe fires");
        let bare = concat!("while let Ok(Some(ev)) = conn.", "poll_for_event()");
        assert!(!src.contains(bare), "X errors must end the loop (next_x_event)");
    }

    #[test]
    fn keyboard_scroll_shows_the_whole_selected_card() {
        let (pad, card, stride, view) = (24, 124, 140, 600);
        // Already visible: no move.
        assert_eq!(scroll_to_show(0, 1, pad, card, stride, view), 0);
        // Below the fold: card bottom + pad lands exactly on the view bottom.
        let sy = scroll_to_show(0, 5, pad, card, stride, view);
        assert_eq!(pad + 5 * stride + card + pad - sy, view);
        // Above: scroll up so the card top (with its padding) is visible.
        assert_eq!(scroll_to_show(2000, 3, pad, card, stride, view), 3 * stride);
        assert_eq!(scroll_to_show(50, 0, pad, card, stride, view), 0);
        // Tiny view never goes negative.
        assert!(scroll_to_show(0, 0, pad, card, stride, 1) >= 0);
    }

    #[test]
    fn nfua5_card_table_status_pills_and_bottom_details_render_dark_and_light() {
        let mut text = TextEngine::new(None).expect("TextEngine init");
        let opts = RunOptions {
            select: None,
            create: None,
            embed: None,
            standalone: true,
            theme_override: None,
            shot_path: None,
            shot_create_path: None,
        };
        let mut app = AppState::new(&opts, 2.0, 2400, 1500);
        let mk_task = |id: &str, name: &str, enabled: bool, running: bool| Task {
            id: id.into(),
            name: name.into(),
            folder: String::new(),
            kind: "timer".into(),
            scope: "user".into(),
            status: if running {
                "Running".into()
            } else if enabled {
                "Ready".into()
            } else {
                "Disabled".into()
            },
            enabled,
            running,
            triggers: vec![("Daily at 03:00".into(), "OnCalendar=*-*-* 03:00:00".into())],
            actions: vec![units::ActionSpec {
                program: "/usr/bin/true".into(),
                arguments: "demo".into(),
                start_in: String::new(),
            }],
            next_run: None,
            last_run: None,
            last_result: model::HRESULT_OK.into(),
            last_code: Some(0),
            author: "tester".into(),
            created: None,
            description: "Demo task".into(),
            unit: format!("{id}.timer"),
            service: format!("{id}.service"),
            fragment: String::new(),
            paths: vec![],
            ops: ["run", "enable", "disable", "edit", "delete"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            owned: true,
            spec: None,
            admin: false,
            note: String::new(),
            raw: String::new(),
            settings: units::TaskSettings::default(),
            has_settings: true,
            cron: None,
            exec_count: 1,
        };
        app.snap.tasks = vec![
            mk_task("nfua-task-ready", "Ready Task", true, false),
            mk_task("nfua-task-running", "Running Task", true, true),
            mk_task("nfua-task-disabled", "Disabled Task", false, false),
        ];
        app.selected_task_id = Some("nfua-task-ready".into());

        for mode in ["dark", "light"] {
            app.theme_override = Some(mode.into());
            for style in ["modern", "classic"] {
                app.cfg.data.insert("style".into(), json!(style));
                let pal = app.palette();
                assert_eq!(pal.rounded, style == "modern");
                let mut surf = ShmSurface::new_offscreen(2400, 1500);
                let hits = render_window(&mut surf, &mut text, &app);
                assert_eq!(hits.task_cards.len(), 3);
                assert!(hits.inspector_rect.y > hits.list_rect.y + hits.list_rect.h);
                assert!(hits.inspector_rect.h > 200);
                assert!(!hits.inspector_actions.is_empty());
                assert!(hits.filter_chips.len() >= 5);
            }
        }
    }

    #[test]
    fn ukrainian_render_has_distinct_non_overlapping_layout() {
        const CHILD_ENV: &str = "NFUA_TASKSCHED_UK_RENDER_CHILD";
        if env::var_os(CHILD_ENV).is_some() {
            let mut text = TextEngine::new(None).expect("TextEngine init");
            let opts = RunOptions {
                select: None,
                create: None,
                embed: None,
                standalone: true,
                theme_override: Some("dark".into()),
                shot_path: None,
                shot_create_path: None,
            };
            let mut app = AppState::new(&opts, 2.0, 2120, 1300);
            app.snap.tasks = vec![Task {
                id: "user:demo".into(),
                name: "Demo Task".into(),
                folder: String::new(),
                kind: "timer".into(),
                scope: "user".into(),
                status: "Running".into(),
                enabled: true,
                running: true,
                triggers: vec![("At 3:00 AM every day".into(), "OnCalendar=*-*-* 03:00:00".into())],
                actions: vec![units::ActionSpec {
                    program: "/usr/bin/true".into(),
                    arguments: String::new(),
                    start_in: String::new(),
                }],
                next_run: None,
                last_run: None,
                last_result: model::HRESULT_OK.into(),
                last_code: Some(0),
                author: "tester".into(),
                created: None,
                description: "Note".into(),
                unit: "nfua-task-demo.timer".into(),
                service: "nfua-task-demo.service".into(),
                fragment: String::new(),
                paths: vec![],
                ops: ["run", "end", "enable", "disable", "edit", "export", "revert", "autoruns", "delete"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
                owned: true,
                spec: None,
                admin: false,
                note: String::new(),
                raw: String::new(),
                settings: units::TaskSettings::default(),
                has_settings: true,
                cron: None,
                exec_count: 1,
            }];
            app.selected_task_id = Some("user:demo".into());

            let _ = nfua_common_rs::i18n::set_active_locale("en");
            let mut surf_en = ShmSurface::new_offscreen(2120, 1300);
            let _ = render_window(&mut surf_en, &mut text, &app);

            let _ = nfua_common_rs::i18n::set_active_locale("uk");
            for &(w, h) in &[(1280u32, 840u32), (2120u32, 1300u32)] {
                app.width = w as i32;
                app.height = h as i32;
                let mut surf_uk = ShmSurface::new_offscreen(w, h);
                let hits = render_window(&mut surf_uk, &mut text, &app);
                if (w, h) == (2120, 1300) {
                    assert_ne!(surf_en.pixels(), surf_uk.pixels());
                }
                let row1_rects: Vec<Rect> = hits
                    .status_pills
                    .iter()
                    .map(|(_, r)| *r)
                    .chain([hits.new_task_btn, hits.refresh_btn, hits.inspector_btn, hits.more_btn])
                    .collect();
                for i in 0..row1_rects.len() {
                    for j in (i + 1)..row1_rects.len() {
                        let (a, b) = (row1_rects[i], row1_rects[j]);
                        assert!(
                            !(a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h),
                            "uk row1 overlap at {w}x{h}: {a:?} vs {b:?}"
                        );
                    }
                }
                let row2_rects: Vec<Rect> = hits
                    .filter_chips
                    .iter()
                    .map(|(_, r)| *r)
                    .chain([hits.search_rect])
                    .collect();
                for i in 0..row2_rects.len() {
                    for j in (i + 1)..row2_rects.len() {
                        let (a, b) = (row2_rects[i], row2_rects[j]);
                        assert!(
                            !(a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h),
                            "uk row2 overlap at {w}x{h}: {a:?} vs {b:?}"
                        );
                    }
                }
                let insp_rects: Vec<Rect> = hits.inspector_actions.iter().map(|(_, r, _)| *r).collect();
                for i in 0..insp_rects.len() {
                    for j in (i + 1)..insp_rects.len() {
                        let (a, b) = (insp_rects[i], insp_rects[j]);
                        assert!(
                            !(a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h),
                            "uk insp action overlap at {w}x{h}: {a:?} vs {b:?}"
                        );
                    }
                }
            }
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .args([
                "--exact",
                "ui::qa_tests::ukrainian_render_has_distinct_non_overlapping_layout",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "uk child render failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn ipc_caller_gate_blocks_agent_peers_on_real_desktop() {
        let tmp = std::env::temp_dir().join(format!("nfua-ts-ipc-peer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let p_agent = tmp.join("42");
        fs::create_dir_all(&p_agent).unwrap();
        fs::write(p_agent.join("environ"), b"PATH=/usr/bin\0CLAUDECODE=1\0").unwrap();
        fs::write(p_agent.join("comm"), "agent\n").unwrap();
        fs::write(p_agent.join("stat"), "42 (agent) S 1 42 42 0 -1\n").unwrap();

        let p_user = tmp.join("43");
        fs::create_dir_all(&p_user).unwrap();
        fs::write(p_user.join("environ"), b"PATH=/usr/bin\0HOME=/home/u\0").unwrap();
        fs::write(p_user.join("comm"), "bash\n").unwrap();
        fs::write(p_user.join("stat"), "43 (bash) S 1 43 43 0 -1\n").unwrap();

        let real_tools = model::Tools { bin: String::new() };
        assert!(!ipc_caller_allowed(None, &real_tools, &tmp, false));
        assert!(!ipc_caller_allowed(Some(0), &real_tools, &tmp, false));
        assert!(!ipc_caller_allowed(Some(42), &real_tools, &tmp, false));
        assert!(!ipc_caller_allowed(Some(42), &real_tools, &tmp, true));
        assert!(ipc_caller_allowed(Some(43), &real_tools, &tmp, false));

        let fake_tools = model::Tools { bin: "/tmp/standin".into() };
        assert!(ipc_caller_allowed(Some(42), &fake_tools, &tmp, true));
        assert!(!ipc_caller_allowed(Some(42), &fake_tools, &tmp, false));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_tab_state() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let opts = RunOptions {
            select: None,
            create: None,
            embed: None,
            standalone: true,
            theme_override: Some("light".into()),
            shot_path: None,
            shot_create_path: None,
        };
        let mut app = AppState::new(&opts, 2.0, 2120, 1300);
        app.inspector_tab = 1;
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            app.scale = ch.new;
            app.width = theme_ts::px(1060, ch.new);
            app.height = theme_ts::px(650, ch.new);
            let mut surf = ShmSurface::new_offscreen(app.width as u32, app.height as u32);
            let hits = render_window(&mut surf, &mut text, &app);
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert!(hits.list_rect.w > 0 && hits.list_rect.h > 0);
            assert_eq!(app.inspector_tab, 1);
        }
        let src = include_str!("ui.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, root, win, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
    }

    fn sample_task(id: &str, name: &str, desc: &str) -> crate::model::Task {
        crate::model::Task {
            id: id.into(),
            name: name.into(),
            folder: String::new(),
            kind: "timer".into(),
            scope: "user".into(),
            status: "Ready".into(),
            enabled: true,
            running: false,
            triggers: vec![("Daily".into(), "OnCalendar=daily".into())],
            actions: vec![units::ActionSpec {
                program: "/usr/bin/echo".into(),
                arguments: "hi".into(),
                start_in: String::new(),
            }],
            next_run: None,
            last_run: None,
            last_result: model::HRESULT_OK.into(),
            last_code: Some(0),
            author: "tester".into(),
            created: None,
            description: desc.into(),
            unit: format!("{id}.timer"),
            service: format!("{id}.service"),
            fragment: String::new(),
            paths: vec![],
            ops: ["enable", "disable", "run"].into_iter().map(str::to_string).collect(),
            owned: true,
            spec: None,
            admin: false,
            note: String::new(),
            raw: String::new(),
            settings: units::TaskSettings::default(),
            has_settings: true,
            cron: None,
            exec_count: 1,
        }
    }

    #[test]
    fn resize_grow_clamps_inspector_scroll_before_render() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let opts = RunOptions {
            select: None,
            create: None,
            embed: None,
            standalone: true,
            theme_override: None,
            shot_path: None,
            shot_create_path: None,
        };
        let mut app = AppState::new(&opts, 1.0, 900, 420);
        let task = sample_task(
            "user:sample",
            "Sample Task",
            "Scheduled maintenance job.",
        );
        app.snap.tasks = vec![task];
        app.selected_task_id = Some("user:sample".into());
        app.inspector_h = 160;
        app.inspector_scroll_y = 180;

        // First render at compact inspector height where details overflow
        let mut surf_small = ShmSurface::new_offscreen(900, 420);
        let h_small = render_and_clamp(&mut surf_small, &mut text, &mut app);
        assert!(h_small.inspector_vscroll.is_some());
        assert!(app.inspector_scroll_y > 0);

        // Grow inspector height so details no longer overflow:
        // render_and_clamp must reset inspector_scroll_y to 0 AND re-render the non-stale frame!
        app.width = 1200;
        app.height = 1000;
        app.inspector_h = 480;
        let mut surf_tall = ShmSurface::new_offscreen(1200, 1000);
        let h_tall = render_and_clamp(&mut surf_tall, &mut text, &mut app);
        assert!(h_tall.inspector_vscroll.is_none());
        assert_eq!(app.inspector_scroll_y, 0);

        let mut surf_ref = ShmSurface::new_offscreen(1200, 1000);
        let _ = render_window(&mut surf_ref, &mut text, &app);
        assert_eq!(surf_tall.pixels(), surf_ref.pixels(), "frame presented after resize-grow must not be stale");
    }

    #[test]
    fn narrow_table_omits_run_without_bleed_or_overlap() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let opts = RunOptions {
            select: None,
            create: None,
            embed: None,
            standalone: true,
            theme_override: None,
            shot_path: None,
            shot_create_path: None,
        };
        let task = sample_task("user:narrow", "Narrow", "Demo");

        // Narrow window where table_w ~ 248 -> actions_w ~ 82: Toggle fits, Run omits cleanly (<40px left)
        let mut app = AppState::new(&opts, 1.0, 380, 620);
        app.snap.tasks = vec![task];
        app.selected_task_id = Some("user:narrow".into());
        let mut surf_narrow = ShmSurface::new_offscreen(380, 620);
        let hits_narrow = render_and_clamp(&mut surf_narrow, &mut text, &mut app);
        assert_eq!(hits_narrow.card_toggle_btns.len(), 1);
        let (_, _, tog_r) = hits_narrow.card_toggle_btns[0];
        let act_col_left = hits_narrow.list_rect.x + hits_narrow.list_rect.w - theme_ts::px(8, 1.0) - theme_ts::px(4, 1.0) - ((hits_narrow.list_rect.w - theme_ts::px(12, 1.0)) / 3);
        assert!(tog_r.x >= act_col_left, "toggle bled left of Actions col: {:?}", tog_r);
        for (_, _, run_r) in &hits_narrow.card_run_btns {
            assert!(run_r.x >= act_col_left + 4, "run btn bled left: {:?}", run_r);
            assert!(run_r.x + run_r.w <= tog_r.x, "run btn overlapped toggle: {:?} vs {:?}", run_r, tog_r);
        }

        // Wide window has room for both Run and Toggle with zero overlap
        app.width = 1100;
        app.height = 700;
        let mut surf_wide = ShmSurface::new_offscreen(1100, 700);
        let hits_wide = render_and_clamp(&mut surf_wide, &mut text, &mut app);
        assert_eq!(hits_wide.card_toggle_btns.len(), 1);
        assert_eq!(hits_wide.card_run_btns.len(), 1);
        let (_, _, tog_w) = hits_wide.card_toggle_btns[0];
        let (_, _, run_w) = hits_wide.card_run_btns[0];
        assert!(run_w.x + run_w.w <= tog_w.x, "run btn overlapped toggle at wide width");
    }
}
