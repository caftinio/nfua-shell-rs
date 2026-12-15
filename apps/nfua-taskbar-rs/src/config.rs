//! Configuration, key schema, and deterministic layout engine for `nfua-taskbar-rs`.
//!
//! Mirrors Python `nfua-taskbar` `config.py`, `settings.py`, `move.py`, and `taskbar.py`:
//! - Exact Classic & Modern sizing presets (Small / Normal / Large) at 100-200% HiDPI.
//! - Full 4-edge support (`bottom`, `top`, `left`, `right`) + multi-row horizontal & resizable vertical.
//! - Full `colors.*` override table + `accent` + `start.*` glow + `solarclock.*` + Settings Cross-Audit keys.
//! - R13 zero-gap search box guarantee (`search.x == start.x + start.w`).
//! - Unlocked taskbar grips & drag-to-edge diagonal triangle geometry (`nearest_edge`).

use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::ipc;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::scrollbar::clamp_len;
use serde_json::{Map, Value};

use crate::glyphs::Rgb;
use crate::palette::{parse_hex_color, TaskbarColors};

pub const APP: &str = "nfua-taskbar";
pub const ID: &str = "taskbar";

// ---------------------------------------------------------------------------
// Paths & Environment Overrides
// ---------------------------------------------------------------------------

pub fn config_dir() -> PathBuf {
    if let Ok(d) = env::var("NFUA_TASKBAR_CONFIG_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    paths::xdg_base(XdgKind::Config).join("nfua").join(ID)
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_TASKBAR_SOCKET") {
        if !s.is_empty() {
            return if s.starts_with('/') {
                PathBuf::from(s)
            } else {
                paths::runtime_dir().join(format!("{s}.sock"))
            };
        }
    }
    ipc::socket_path(APP, false)
}

pub fn geometry_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_TASKBAR_GEOMETRY_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::runtime_dir()
        .join("nfua")
        .join("taskbar")
        .join("geometry.json")
}

pub fn startmenu_state_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_STARTMENU_STATE_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::runtime_dir().join("nfua-startmenu.state")
}

pub fn taskview_state_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_ALTTAB_TASKVIEW_STATE_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::runtime_dir().join("nfua-alttab-taskview.state")
}

pub fn gamemode_state_path() -> PathBuf {
    paths::runtime_dir()
        .join("nfua")
        .join("gamemode")
        .join("state.json")
}

/// Resolve `$XDG_RUNTIME_DIR/nfua/remote-active.json` (fallback `/tmp/nfua-remote-active-<uid>.json`
/// when `XDG_RUNTIME_DIR` is unset, or explicit `NFUA_REMOTE_ACTIVE_FILE` override for tests).
pub fn remote_active_state_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_REMOTE_ACTIVE_FILE") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(xdg) = env::var("XDG_RUNTIME_DIR") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join("nfua")
                .join("remote-active.json");
        }
    }
    // SAFETY: `geteuid()` is always safe to call.
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/nfua-remote-active-{uid}.json"))
}

pub fn presets_state_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_PRESETS_STATE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::xdg_base(XdgKind::State)
        .join("nfua")
        .join("presets")
        .join("state.json")
}

pub fn is_dryrun() -> bool {
    env::var("NFUA_TASKBAR_DRYRUN")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
        || env::var("NFUA_TASKBAR_POWER_DRYRUN")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
        || paths::in_automation()
}

// ---------------------------------------------------------------------------
// Key Table & Nested Config Helpers (100% Python settings.py + Settings Cross-Audit parity!)
// ---------------------------------------------------------------------------

pub fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "style",
        KeySpec::word(
            "classic",
            &["classic", "modern"],
            "Taskbar visual style: classic or modern",
        ),
    );
    t.insert(
        "alignment",
        KeySpec::word(
            "center",
            &["left", "center"],
            "App group alignment: left or center",
        ),
    );
    t.insert(
        "size",
        KeySpec::word(
            "normal",
            &["small", "normal", "large"],
            "Taskbar height & icon preset: small, normal, or large",
        ),
    );
    t.insert(
        "edge",
        KeySpec::word(
            "bottom",
            &["bottom", "top", "left", "right"],
            "Screen edge where the taskbar docks",
        ),
    );
    t.insert(
        "rows",
        KeySpec::int(1, 1, 4, "Number of horizontal taskbar rows (1..4)"),
    );
    t.insert(
        "vertical_width",
        KeySpec::int(80, 60, 960, "Vertical taskbar width in logical px"),
    );
    t.insert(
        "locked",
        KeySpec::bool(true, "Lock the taskbar against drag/resize"),
    );
    t.insert(
        "autohide",
        KeySpec::bool(false, "Auto-hide taskbar when not hovered"),
    );
    t.insert(
        "hard_edge",
        KeySpec::bool(true, "Prevent normal windows from dragging behind the taskbar"),
    );
    t.insert(
        "accent",
        KeySpec::bool(false, "Tint the taskbar with the accent colour"),
    );
    t.insert(
        "small_buttons",
        KeySpec::bool(false, "Legacy small buttons switch (true = size small)"),
    );
    t.insert(
        "items",
        KeySpec::Names {
            default: default_items(),
            most: 32,
            max_len: 64,
            help: "Ordered list of taskbar parts (e.g. clock vs solarclock)".into(),
        },
    );
    // Search & Task View
    t.insert(
        "search.mode",
        KeySpec::word(
            "icon",
            &["hidden", "icon", "box"],
            "Search widget mode: hidden, icon, or box",
        ),
    );
    t.insert(
        "search.box_width",
        KeySpec::int(220, 120, 600, "Search box width in logical px"),
    );
    t.insert(
        "search.box_text",
        KeySpec::text("Type here to search", 80, true, "Search box placeholder text"),
    );
    t.insert(
        "taskview.shown",
        KeySpec::bool(true, "Show the Task View button next to Search"),
    );
    // Tasks
    t.insert(
        "tasks.combine",
        KeySpec::word(
            "always",
            &["always", "when_full", "never"],
            "Combine taskbar buttons: always, when_full, or never",
        ),
    );
    t.insert(
        "tasks.badges",
        KeySpec::bool(true, "Show notification count badges on taskbar buttons"),
    );
    t.insert(
        "tasks.this_workspace_only",
        KeySpec::bool(false, "Show only windows from the active workspace"),
    );
    t.insert(
        "tasks.super_number_keys",
        KeySpec::bool(true, "Enable Super+1..9 quick app switching"),
    );
    t.insert(
        "tasks.indicator",
        KeySpec::word(
            "auto",
            &["auto", "classic", "modern"],
            "Running app indicator style: auto, classic, or modern",
        ),
    );
    t.insert(
        "tasks.running_style",
        KeySpec::word(
            "line",
            &["line", "button"],
            "Classic running button look: line or button",
        ),
    );
    t.insert(
        "tasks.hover_list",
        KeySpec::bool(true, "Show live window preview list on hover"),
    );
    t.insert(
        "tasks.previews",
        KeySpec::bool(true, "Show live window thumbnails inside the hover list"),
    );
    t.insert(
        "tasks.spring_ms",
        KeySpec::int(400, 0, 60000, "XDND drag-over hover delay before raising window (ms)"),
    );
    t.insert(
        "tasks.drag_threshold",
        KeySpec::int(
            6,
            1,
            200,
            "Pointer movement before a taskbar button drag begins (logical px)",
        ),
    );
    t.insert(
        "tasks.wall",
        KeySpec::bool(
            true,
            "Keep vanished windows whose process is still alive reachable (R25 Taskbar Wall)",
        ),
    );
    t.insert(
        "tasks.wall_grace_ms",
        KeySpec::int(
            2500,
            0,
            30000,
            "Grace period before pinning a withdrawn process on the Taskbar Wall (ms)",
        ),
    );
    t.insert(
        "tasks.middle_click",
        KeySpec::word(
            "new",
            &["new", "close", "none"],
            "Middle-click action on a taskbar app button: new, close, or none",
        ),
    );
    // Start button & glow
    t.insert(
        "start.logo_pattern",
        KeySpec::word(
            "all",
            &["all", "plus", "crosshair", "x", "corners", "ring", "centre"],
            "Start 3x3 logo square pattern",
        ),
    );
    t.insert(
        "start.logo_colours",
        KeySpec::word(
            "mono",
            &["mono", "nfua", "esports", "ua-dual", "ua-left-flag"],
            "Start 3x3 logo colour preset",
        ),
    );
    t.insert(
        "start.hover_effect",
        KeySpec::word(
            "none",
            &["none", "glow"],
            "Start button hover effect: none or glow",
        ),
    );
    t.insert(
        "start.glow_colour",
        KeySpec::text("accent", 32, true, "Start hover glow colour: accent or #rrggbb"),
    );
    t.insert(
        "start.glow_strength",
        KeySpec::int(60, 0, 100, "Start hover glow intensity (0..100)"),
    );
    t.insert(
        "start.glow_pulse",
        KeySpec::bool(false, "Slow breathing animation while Start button glows"),
    );
    t.insert(
        "start.preset_glow",
        KeySpec::bool(
            true,
            "Show active performance preset radial glow behind Start logo",
        ),
    );
    t.insert(
        "start.logo_effects",
        KeySpec::bool(true, "Master switch for Start button glow and pattern effects"),
    );
    t.insert(
        "start.logo_privacy",
        KeySpec::bool(
            false,
            "Keep mic, camera, and recording privacy indicators active when Start logo effects are off",
        ),
    );
    t.insert(
        "start.logo_low_contrast",
        KeySpec::word(
            "outline",
            &["outline", "lift", "as_is"],
            "Low-contrast Start logo square handling: outline, lift, or as_is",
        ),
    );
    t.insert(
        "start.logo_camera",
        KeySpec::bool(
            true,
            "Show active camera indicator on Start logo middle-row outer squares",
        ),
    );
    t.insert(
        "start.tooltip",
        KeySpec::text("", 80, true, "Start button tooltip (empty disables tooltip)"),
    );
    // Colors.* (all 11 Python overrides; empty or "null" clears override)
    for (k, desc) in [
        ("colors.background", "Custom taskbar background hex colour (#rrggbb or null)"),
        ("colors.edge", "Custom taskbar edge hairline hex colour (#rrggbb or null)"),
        ("colors.hover", "Custom taskbar hover hex colour (#rrggbb or null)"),
        ("colors.pressed", "Custom taskbar pressed hex colour (#rrggbb or null)"),
        ("colors.running", "Custom running button plate hex colour (#rrggbb or null)"),
        ("colors.running_line", "Custom running indicator hex colour (#rrggbb or null)"),
        ("colors.active", "Custom active button fill hex colour (#rrggbb or null)"),
        ("colors.active_line", "Custom active indicator hex colour (#rrggbb or null)"),
        ("colors.text", "Custom taskbar text/glyph hex colour (#rrggbb or null)"),
        ("colors.accent", "Custom taskbar accent hex colour override (#rrggbb or null)"),
        ("colors.flyout", "Custom flyout/popup background hex colour (#rrggbb or null)"),
    ] {
        t.insert(k, KeySpec::text("", 32, true, desc));
    }
    // Tray
    t.insert("tray.show_all", KeySpec::bool(false, "Show all tray icons on the bar"));
    t.insert(
        "tray.new_icons",
        KeySpec::word("bar", &["bar", "overflow"], "Where newly seen tray icons appear"),
    );
    t.insert(
        "tray.shown",
        KeySpec::Names {
            default: Vec::new(),
            most: 128,
            max_len: 128,
            help: "Tray icon IDs kept visible on the taskbar".into(),
        },
    );
    t.insert(
        "tray.order",
        KeySpec::Names {
            default: Vec::new(),
            most: 256,
            max_len: 128,
            help: "Remembered order of all tray icon IDs".into(),
        },
    );
    // Peek & Drives
    t.insert(
        "peek.use_peek",
        KeySpec::bool(true, "Use Peek when hovering the Show desktop strip"),
    );
    t.insert(
        "drives.enabled",
        KeySpec::bool(true, "Show removable drives indicator in notification area"),
    );
    t.insert(
        "drives.autoplay",
        KeySpec::word(
            "ask",
            &["ask", "open", "nothing"],
            "Action when a removable drive is plugged in",
        ),
    );
    // Volume & Clock & Solar Clock
    t.insert("volume.step", KeySpec::int(5, 1, 50, "Volume scroll step (%)"));
    t.insert("volume.boost_max", KeySpec::int(100, 100, 150, "Highest volume of the mixer sliders (%)"));
    t.insert(
        "clock.time",
        KeySpec::text("%H:%M", 32, false, "Clock time format (%H:%M, %H:%M:%S, %I:%M %p)"),
    );
    t.insert(
        "clock.date",
        KeySpec::text(
            "%d.%m.%Y",
            32,
            true,
            "Clock date format (%d.%m.%Y, %Y-%m-%d, %d/%m/%Y, %m/%d/%Y, %a %d %b)",
        ),
    );
    t.insert(
        "clock.week_start",
        KeySpec::int(0, 0, 6, "First day of calendar week (0=Mon..6=Sun)"),
    );
    t.insert("clock.seconds", KeySpec::bool(false, "Show seconds in clock"));
    t.insert(
        "solarclock.lat",
        KeySpec::Num {
            default: 0.0,
            min: -90.0,
            max: 90.0,
            help: "Solar clock latitude in degrees".into(),
        },
    );
    t.insert(
        "solarclock.lon",
        KeySpec::Num {
            default: 0.0,
            min: -180.0,
            max: 180.0,
            help: "Solar clock longitude in degrees".into(),
        },
    );
    t.insert(
        "solarclock.refresh",
        KeySpec::int(60, 1, 3600, "Solar clock max refresh interval (seconds)"),
    );
    t.insert(
        "solarclock.sky_width",
        KeySpec::int(21, 8, 400, "Solar clock compact sky arc width (logical px)"),
    );
    t.insert(
        "solarclock.sky_height",
        KeySpec::int(16, 8, 200, "Solar clock compact sky arc height (logical px)"),
    );
    // System Icons
    t.insert("system_icons.clock", KeySpec::bool(true, "Show system clock"));
    t.insert("system_icons.volume", KeySpec::bool(true, "Show volume icon"));
    t.insert(
        "system_icons.network",
        KeySpec::bool(true, "Show network icon"),
    );
    t.insert(
        "system_icons.layout",
        KeySpec::bool(true, "Show keyboard layout indicator"),
    );
    t.insert(
        "system_icons.actioncenter",
        KeySpec::bool(true, "Show Action Center bubble"),
    );
    t.insert(
        "system_icons.battery",
        KeySpec::bool(true, "Show laptop battery indicator when a battery is present"),
    );
    t.insert(
        "battery.show_percent",
        KeySpec::bool(false, "Show battery charge percentage text next to the battery icon"),
    );
    t
}

pub fn default_items() -> Vec<String> {
    vec![
        "start".into(),
        "tasks".into(),
        "tray".into(),
        "network".into(),
        "volume".into(),
        "layout".into(),
        "clock".into(),
        "actioncenter".into(),
        "peek".into(),
    ]
}

/// Pinned apps for a fresh install (no `tasks.pinned` / `pinned` key yet): Explorer, the web
/// browser, the App Installer, then Settings. A saved list, even an empty one, is always kept.
pub fn default_pinned() -> Vec<String> {
    DEFAULT_PINNED.iter().map(|s| (*s).to_string()).collect()
}

/// Desktop file ids (without `.desktop`) behind [`default_pinned`].
pub const DEFAULT_PINNED: [&str; 4] = ["nfua-explorer", "firefox", "nfua-install", "nfua-settings"];

/// Fresh-install default `taskbar/config.json` map (Modern, Center, Large, Classic indicator,
/// NFUA Obsidian surface palette).
#[cfg(test)]
pub fn fresh_install_config_map() -> Map<String, Value> {
    nfua_common_rs::themes_gallery::fresh_install_taskbar_json_map()
}

pub fn read_nested<'a>(raw: &'a Map<String, Value>, dotted: &str) -> Option<&'a Value> {
    if let Some(v) = raw.get(dotted) {
        return Some(v);
    }
    let mut parts = dotted.split('.');
    let first = parts.next()?;
    let mut cur = raw.get(first)?;
    for p in parts {
        cur = cur.as_object()?.get(p)?;
    }
    Some(cur)
}

pub fn flatten_for_hooks(raw: &Map<String, Value>, table: &KeyTable) -> Map<String, Value> {
    let mut flat = Map::new();
    for k in table.names() {
        if let Some(v) = read_nested(raw, k) {
            flat.insert(k.to_string(), v.clone());
        }
    }
    flat
}

pub fn write_nested_config(path: &Path, key: &str, val: Value) -> Result<(), String> {
    let mut root = config::read(path);
    // Normalize colors.* empty/"null"/"none" strings into JSON null matching Python settings.py
    let val = if key.starts_with("colors.") {
        match &val {
            Value::String(s)
                if s.trim().is_empty()
                    || s.trim().eq_ignore_ascii_case("null")
                    || s.trim().eq_ignore_ascii_case("none") =>
            {
                Value::Null
            }
            _ => val,
        }
    } else {
        val
    };
    if key.contains('.') {
        let mut parts = key.split('.').peekable();
        root.remove(key);
        let mut cur = &mut root;
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                cur.insert(part.to_string(), val);
                break;
            }
            let entry = cur
                .entry(part.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !entry.is_object() {
                *entry = Value::Object(Map::new());
            }
            cur = entry.as_object_mut().expect("object");
        }
    } else {
        root.insert(key.to_string(), val);
    }
    config::atomic_write_json(path, &root).map_err(|e| format!("write config: {e}"))
}

// ---------------------------------------------------------------------------
// Enums & Config Struct
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarStyle {
    Classic,
    Modern,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarAlign {
    Left,
    Center,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarSize {
    Small,
    Normal,
    Large,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarEdge {
    Bottom,
    Top,
    Left,
    Right,
}

impl BarEdge {
    pub fn as_str(self) -> &'static str {
        match self {
            BarEdge::Bottom => "bottom",
            BarEdge::Top => "top",
            BarEdge::Left => "left",
            BarEdge::Right => "right",
        }
    }

    pub fn is_vertical(self) -> bool {
        matches!(self, BarEdge::Left | BarEdge::Right)
    }

    pub fn popups_open(self) -> &'static str {
        match self {
            BarEdge::Bottom => "up",
            BarEdge::Top => "down",
            BarEdge::Left => "right",
            BarEdge::Right => "left",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Hidden,
    Icon,
    Box,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct TaskbarConfig {
    pub style: BarStyle,
    pub alignment: BarAlign,
    pub size: BarSize,
    pub edge: BarEdge,
    pub rows: i32,
    pub height_logical: i32,
    pub vertical_width: i32,
    pub items: Vec<String>,
    pub use_solar_clock: bool,
    pub start_w: i32,
    pub start_logo_px: i32,
    pub start_tooltip: String,
    pub search_mode: SearchMode,
    pub search_box_width: i32,
    pub search_box_text: String,
    pub search_icon_w: i32,
    pub taskview_shown: bool,
    pub taskview_w: i32,
    pub task_btn_w: i32,
    pub task_icon_size: i32,
    pub task_gap: i32,
    pub tasks_combine: String,
    pub tasks_badges: bool,
    pub this_workspace_only: bool,
    pub super_number_keys: bool,
    pub indicator_modern: bool,
    pub running_button_plate: bool,
    pub hover_list: bool,
    pub hover_delay_ms: u64,
    pub hover_hide_ms: u64,
    pub previews: bool,
    pub spring_ms: u64,
    pub drag_threshold: i32,
    pub wall_enabled: bool,
    pub wall_grace_ms: u64,
    pub tasks_middle_click: String,
    pub locked: bool,
    pub autohide: bool,
    pub hard_edge: bool,
    pub accent: bool,
    pub colors: TaskbarColors,
    pub logo_pattern: String,
    pub logo_colours: String,
    pub hover_glow: bool,
    pub glow_colour: Option<Rgb>,
    pub glow_strength: u8,
    pub glow_pulse: bool,
    pub preset_glow: bool,
    pub logo_effects: bool,
    pub logo_privacy: bool,
    pub logo_low_contrast: String,
    pub logo_camera: bool,
    pub pinned: Vec<String>,
    pub tray_show_all: bool,
    pub tray_new_overflow: bool,
    pub tray_shown: Option<Vec<String>>,
    pub tray_order: Vec<String>,
    pub tray_pitch: i32,
    pub volume_step: i32,
    /// Highest level the flyout's sliders reach; past 100 needs a second drag.
    pub volume_boost_max: u16,
    pub peek_use_peek: bool,
    pub drives_enabled: bool,
    pub drives_autoplay: String,
    pub show_clock: bool,
    pub clock_time_fmt: String,
    pub clock_date_fmt: String,
    pub clock_week_start: i32,
    pub clock_seconds: bool,
    pub solar_lat: Option<f64>,
    pub solar_lon: Option<f64>,
    pub solar_refresh: u64,
    pub solar_sky_w: i32,
    pub solar_sky_h: i32,
    pub show_volume: bool,
    pub show_network: bool,
    pub show_layout: bool,
    pub layout_labels: HashMap<String, String>,
    pub show_actioncenter: bool,
    pub show_battery: bool,
    pub battery_show_percent: bool,
}

fn region_clock_time_fallback(region: &Map<String, Value>) -> &'static str {
    match region.get("clock").and_then(Value::as_str) {
        Some("12") => "%I:%M %p",
        _ => "%H:%M",
    }
}

fn region_week_start_fallback(region: &Map<String, Value>) -> i32 {
    match region.get("week_start") {
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "monday" | "mon" | "0" => 0,
            "tuesday" | "tue" | "1" => 1,
            "wednesday" | "wed" | "2" => 2,
            "thursday" | "thu" | "3" => 3,
            "friday" | "fri" | "4" => 4,
            "saturday" | "sat" | "5" => 5,
            "sunday" | "sun" | "6" => 6,
            _ => 0,
        },
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0).clamp(0, 6) as i32,
        _ => 0,
    }
}

fn normalize_low_contrast(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "lift" | "shade" => "lift".to_string(),
        "as_is" | "as-is" => "as_is".to_string(),
        _ => "outline".to_string(),
    }
}

fn normalize_middle_click(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "close" => "close".to_string(),
        "none" => "none".to_string(),
        _ => "new".to_string(),
    }
}

impl TaskbarConfig {
    pub fn from_raw(raw: &Map<String, Value>) -> Self {
        Self::from_raw_for_display(raw, 0, 1.0)
    }

    pub fn from_raw_for_display(raw: &Map<String, Value>, mon_h: i32, scale: f32) -> Self {
        let region = config::read(&paths::shell_file("region.json"));
        Self::from_raw_with_region(raw, &region, mon_h, scale)
    }

    pub fn from_raw_with_region(
        raw: &Map<String, Value>,
        region: &Map<String, Value>,
        mon_h: i32,
        scale: f32,
    ) -> Self {
        let get_str = |k: &str, d: &str| {
            read_nested(raw, k)
                .and_then(|v| v.as_str())
                .unwrap_or(d)
                .to_string()
        };
        let get_bool = |k: &str, d: bool| {
            read_nested(raw, k).and_then(|v| v.as_bool()).unwrap_or(d)
        };
        let get_i32 = |k: &str, d: i32| {
            read_nested(raw, k)
                .and_then(|v| v.as_i64())
                .map(|n| n as i32)
                .unwrap_or(d)
        };
        let get_f64_opt = |k: &str| {
            read_nested(raw, k).and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_f64()
                }
            })
        };

        let explicit_size = read_nested(raw, "size").is_some()
            || get_bool("small_buttons", false)
            || read_nested(raw, "height").is_some();
        let small_laptop = mon_h > 0 && mon_h <= 800 && scale <= 1.05;
        let style = match get_str("style", "classic").as_str() {
            "modern" => BarStyle::Modern,
            _ => BarStyle::Classic,
        };
        let mut size = if !explicit_size && small_laptop {
            BarSize::Normal
        } else {
            match get_str("size", "normal").as_str() {
                "small" => BarSize::Small,
                "large" => BarSize::Large,
                _ => BarSize::Normal,
            }
        };
        if get_bool("small_buttons", false) {
            size = BarSize::Small;
        }
        let default_align = "center";
        let alignment = match get_str("alignment", default_align).as_str() {
            "left" => BarAlign::Left,
            _ => BarAlign::Center,
        };
        let edge = match get_str("edge", "bottom").as_str() {
            "top" => BarEdge::Top,
            "left" => BarEdge::Left,
            "right" => BarEdge::Right,
            _ => BarEdge::Bottom,
        };
        let rows = if edge.is_vertical() {
            1
        } else {
            get_i32("rows", 1).clamp(1, 4)
        };

        // Exact logical px sizes matching Python config.py:
        let (default_h, default_start_w, default_logo, default_btn_w, default_ico, default_gap, default_search_w) =
            match (style, size) {
                (BarStyle::Classic, BarSize::Small) => (30, 38, 12, 35, 16, 2, 36),
                (BarStyle::Classic, BarSize::Normal) => (40, 50, 16, 47, 24, 2, 48),
                (BarStyle::Classic, BarSize::Large) => (52, 64, 22, 62, 32, 2, 62),
                (BarStyle::Modern, BarSize::Small) => (30, 28, 16, 28, 16, 0, 28),
                (BarStyle::Modern, BarSize::Normal) => (48, 44, 18, 44, 24, 0, 44),
                (BarStyle::Modern, BarSize::Large) => (60, 54, 24, 54, 32, 0, 54),
            };
        let height_logical = match read_nested(raw, "height") {
            Some(Value::Number(n)) => n.as_i64().unwrap_or(default_h as i64).clamp(24, 200) as i32,
            _ => default_h,
        };
        let vertical_width = get_i32("vertical_width", 82).clamp(78, 960);

        let start_logo_px = match read_nested(raw, "start.logo") {
            Some(Value::Number(n)) => n.as_i64().unwrap_or(default_logo as i64).clamp(8, 64) as i32,
            _ => default_logo,
        }
        .min((height_logical - 8).max(10));
        let start_w = match read_nested(raw, "start.width") {
            Some(Value::Number(n)) => n.as_i64().unwrap_or(default_start_w as i64).clamp(20, 400) as i32,
            _ => default_start_w,
        };
        // Default Start tooltip is "" (no "Start" tooltip clutter on hover!)
        let start_tooltip = get_str("start.tooltip", "");

        let items: Vec<String> = read_nested(raw, "items")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .filter(|v: &Vec<String>| !v.is_empty())
            .unwrap_or_else(default_items);
        let use_solar_clock =
            items.iter().any(|it| it == "solarclock") && !items.iter().any(|it| it == "clock");

        let search_mode = match get_str("search.mode", "icon").as_str() {
            "hidden" => SearchMode::Hidden,
            "box" => SearchMode::Box,
            _ => SearchMode::Icon,
        };

        let indicator_str = get_str("tasks.indicator", "auto");
        let indicator_modern = match indicator_str.as_str() {
            "modern" => true,
            "classic" => false,
            _ => style == BarStyle::Modern,
        };
        let running_style = get_str("tasks.running_style", "line");
        let running_button_plate = running_style == "button" || running_style == "classic";

        let pinned: Vec<String> = read_nested(raw, "tasks.pinned")
            .or_else(|| read_nested(raw, "pinned"))
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_else(default_pinned);

        let tray_shown: Option<Vec<String>> = match read_nested(raw, "tray.shown") {
            Some(Value::Array(a)) => {
                Some(a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            }
            _ => None,
        };
        let tray_order: Vec<String> = read_nested(raw, "tray.order")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();

        let tray_pitch = match read_nested(raw, "tray.pitch") {
            Some(Value::Number(n)) => n.as_i64().unwrap_or(24).clamp(16, 64) as i32,
            _ => {
                if style == BarStyle::Modern {
                    28
                } else {
                    24
                }
            }
        };

        let mut layout_labels = HashMap::new();
        layout_labels.insert("us".into(), "EN".into());
        layout_labels.insert("ua".into(), "UA".into());
        if let Some(Value::Object(map)) = read_nested(raw, "layout.labels") {
            for (k, v) in map {
                if let Some(s) = v.as_str() {
                    layout_labels.insert(k.to_lowercase(), s.to_string());
                }
            }
        }

        let wall_grace_ms = env::var("NFUA_TASKBAR_WALL_GRACE_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or_else(|| {
                read_nested(raw, "tasks.wall_grace_ms")
                    .or_else(|| read_nested(raw, "wall.grace_ms"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(2500)
                    .max(0) as u64
            });

        let glow_colour = {
            let s = get_str("start.glow_colour", "accent");
            if s.eq_ignore_ascii_case("accent") {
                None
            } else {
                parse_hex_color(&s)
            }
        };
        let glow_strength = get_i32("start.glow_strength", 60).clamp(0, 100) as u8;

        let default_sky_w = if size == BarSize::Small { 19 } else { 21 };
        let default_sky_h = if size == BarSize::Small { 14 } else { 16 };

        Self {
            style,
            alignment,
            size,
            edge,
            rows,
            height_logical,
            vertical_width,
            items,
            use_solar_clock,
            start_w,
            start_logo_px,
            start_tooltip,
            search_mode,
            search_box_width: get_i32("search.box_width", 220).clamp(120, 600),
            search_box_text: get_str("search.box_text", "Type here to search"),
            search_icon_w: default_search_w,
            taskview_shown: get_bool("taskview.shown", true),
            taskview_w: default_search_w,
            task_btn_w: default_btn_w,
            task_icon_size: default_ico,
            task_gap: default_gap,
            tasks_combine: get_str("tasks.combine", "always"),
            tasks_badges: get_bool("tasks.badges", true),
            this_workspace_only: get_bool("tasks.this_workspace_only", false),
            super_number_keys: get_bool("tasks.super_number_keys", true),
            indicator_modern,
            running_button_plate,
            hover_list: get_bool("tasks.hover_list", true),
            hover_delay_ms: get_i32("tasks.hover_delay_ms", 250).clamp(50, 2000) as u64,
            hover_hide_ms: get_i32("tasks.hover_hide_ms", 110).clamp(40, 2000) as u64,
            previews: get_bool("tasks.previews", true),
            spring_ms: get_i32("tasks.spring_ms", 400).clamp(50, 5000) as u64,
            drag_threshold: get_i32("tasks.drag_threshold", 6).clamp(1, 200),
            wall_enabled: get_bool("tasks.wall", true),
            wall_grace_ms,
            tasks_middle_click: normalize_middle_click(&get_str("tasks.middle_click", "new")),
            locked: get_bool("locked", true),
            autohide: get_bool("autohide", false),
            hard_edge: get_bool("hard_edge", true),
            accent: get_bool("accent", false),
            colors: TaskbarColors::from_raw(raw),
            logo_pattern: get_str("start.logo_pattern", "all"),
            logo_colours: get_str("start.logo_colours", "mono"),
            hover_glow: get_str("start.hover_effect", "none") == "glow",
            glow_colour,
            glow_strength,
            glow_pulse: get_bool("start.glow_pulse", false),
            preset_glow: get_bool("start.preset_glow", true),
            logo_effects: get_bool("start.logo_effects", true),
            logo_privacy: get_bool("start.logo_privacy", false),
            logo_low_contrast: normalize_low_contrast(&get_str("start.logo_low_contrast", "outline")),
            logo_camera: get_bool("start.logo_camera", true),
            pinned,
            tray_show_all: get_bool("tray.show_all", false),
            tray_new_overflow: get_str("tray.new_icons", "bar") == "overflow",
            tray_shown,
            tray_order,
            tray_pitch,
            volume_step: get_i32("volume.step", 5).clamp(1, 50),
            volume_boost_max: get_i32("volume.boost_max", 100).clamp(100, 150) as u16,
            peek_use_peek: get_bool("peek.use_peek", true),
            drives_enabled: get_bool("drives.enabled", true),
            drives_autoplay: get_str("drives.autoplay", "ask"),
            show_clock: get_bool("system_icons.clock", true),
            clock_time_fmt: read_nested(raw, "clock.time")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| region_clock_time_fallback(region).to_string()),
            clock_date_fmt: get_str("clock.date", "%d.%m.%Y"),
            clock_week_start: read_nested(raw, "clock.week_start")
                .and_then(|v| v.as_i64())
                .map(|n| (n as i32).clamp(0, 6))
                .unwrap_or_else(|| region_week_start_fallback(region)),
            clock_seconds: get_bool("clock.seconds", false),
            solar_lat: get_f64_opt("solarclock.lat"),
            solar_lon: get_f64_opt("solarclock.lon"),
            solar_refresh: get_i32("solarclock.refresh", 60).clamp(1, 3600) as u64,
            solar_sky_w: get_i32("solarclock.sky_width", default_sky_w).clamp(8, 200),
            solar_sky_h: get_i32("solarclock.sky_height", default_sky_h).clamp(8, 120),
            show_volume: get_bool("system_icons.volume", true),
            show_network: get_bool("system_icons.network", true),
            show_layout: get_bool("system_icons.layout", true),
            layout_labels,
            show_actioncenter: get_bool("system_icons.actioncenter", true),
            show_battery: get_bool("system_icons.battery", true),
            battery_show_percent: get_bool("battery.show_percent", false),
        }
    }

    /// Whether centered alignment is permitted (top/bottom horizontal, and single-row if Classic).
    pub fn can_center(&self) -> bool {
        !self.edge.is_vertical() && (self.style == BarStyle::Modern || self.rows == 1)
    }

    pub fn effective_alignment(&self) -> BarAlign {
        if self.can_center() {
            self.alignment
        } else {
            BarAlign::Left
        }
    }

    /// Logical tile size for Modern style (`even(height * 5 / 6)` -> 24 / 40 / 50).
    pub fn modern_tile_logical(&self) -> i32 {
        let raw = (self.height_logical as f32 * 5.0 / 6.0 / 2.0).round() as i32 * 2;
        raw.max(8)
    }
}

/// Exact Python `move.py` diagonal-triangle screen edge rule for drag-to-edge docking.
pub fn nearest_edge(x: i32, y: i32, mon: [i32; 4]) -> BarEdge {
    let [mx, my, mw, mh] = mon;
    let dx = (x as f64 - (mx as f64 + mw as f64 / 2.0)) / (mw.max(1) as f64);
    let dy = (y as f64 - (my as f64 + mh as f64 / 2.0)) / (mh.max(1) as f64);
    if dy.abs() >= dx.abs() {
        if dy > 0.0 {
            BarEdge::Bottom
        } else {
            BarEdge::Top
        }
    } else if dx > 0.0 {
        BarEdge::Right
    } else {
        BarEdge::Left
    }
}

/// Switch `items` between `"clock"` and `"solarclock"` matching Python `cal.py` `switch_clock`.
pub fn switched_clock_items(current_items: &[String], target: &str) -> Vec<String> {
    let other = if target == "solarclock" {
        "clock"
    } else {
        "solarclock"
    };
    let mut names: Vec<String> = current_items
        .iter()
        .filter(|n| n.as_str() != other)
        .cloned()
        .collect();
    if names.iter().any(|n| n == target) {
        return names;
    }
    if let Some(pos) = current_items.iter().position(|n| n == other) {
        let idx = pos.min(names.len());
        names.insert(idx, target.to_string());
    } else if let Some(pos) = names.iter().position(|n| n == "actioncenter") {
        names.insert(pos, target.to_string());
    } else {
        names.push(target.to_string());
    }
    names
}

// ---------------------------------------------------------------------------
// Deterministic Layout Engine (Horizontal + Vertical + R13 Zero-Gap)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct BarLayout {
    pub start: [i32; 4],
    pub search: Option<[i32; 4]>,
    pub taskview: Option<[i32; 4]>,
    pub grip_tasks: Option<[i32; 4]>,
    pub tasks_area: [i32; 4],
    pub task_rects: Vec<[i32; 4]>,
    pub grip_tray: Option<[i32; 4]>,
    pub chevron: Option<[i32; 4]>,
    pub tray_icon_rects: Vec<[i32; 4]>,
    pub drives: Option<[i32; 4]>,
    pub tray: [i32; 4],
    pub battery: Option<[i32; 4]>,
    pub network: Option<[i32; 4]>,
    pub volume: Option<[i32; 4]>,
    pub layout_ind: Option<[i32; 4]>,
    pub clock: Option<[i32; 4]>,
    pub actioncenter: Option<[i32; 4]>,
    pub peek: [i32; 4],
}

pub fn compute_bar_rect_on_monitor(cfg: &TaskbarConfig, mon: [i32; 4], scale: f32) -> [i32; 4] {
    let [mx, my, mw, mh] = mon;
    let h_px = ((cfg.height_logical * cfg.rows.max(1)) as f32 * scale)
        .round()
        .min((mh / 2).max(24) as f32) as i32;
    let v_px = (cfg.vertical_width as f32 * scale)
        .round()
        .min((mw / 2).max(48) as f32) as i32;
    match cfg.edge {
        BarEdge::Bottom => [mx, my + mh - h_px, mw, h_px],
        BarEdge::Top => [mx, my, mw, h_px],
        BarEdge::Left => [mx, my, v_px, mh],
        BarEdge::Right => [mx + mw - v_px, my, v_px, mh],
    }
}

#[allow(dead_code)]
pub fn compute_bar_rect(cfg: &TaskbarConfig, sw: i32, sh: i32, scale: f32) -> [i32; 4] {
    compute_bar_rect_on_monitor(cfg, [0, 0, sw, sh], scale)
}

#[allow(dead_code, clippy::too_many_arguments)]
pub fn compute_layout(
    cfg: &TaskbarConfig,
    bar_w: i32,
    bar_h: i32,
    scale: f32,
    task_count: usize,
    bar_tray_count: usize,
    has_chevron: bool,
    has_battery: bool,
) -> BarLayout {
    compute_layout_with_drives(
        cfg,
        bar_w,
        bar_h,
        scale,
        task_count,
        bar_tray_count,
        has_chevron,
        has_battery,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn compute_layout_with_drives(
    cfg: &TaskbarConfig,
    bar_w: i32,
    bar_h: i32,
    scale: f32,
    task_count: usize,
    bar_tray_count: usize,
    has_chevron: bool,
    has_battery: bool,
    has_drives: bool,
) -> BarLayout {
    if cfg.edge.is_vertical() {
        compute_vertical_layout(
            cfg,
            bar_w,
            bar_h,
            scale,
            task_count,
            bar_tray_count,
            has_chevron,
            has_battery,
            has_drives,
        )
    } else {
        compute_horizontal_layout_ex(
            cfg,
            bar_w,
            bar_h,
            scale,
            task_count,
            bar_tray_count,
            has_chevron,
            has_battery,
            has_drives,
        )
    }
}

#[allow(dead_code)]
pub fn compute_horizontal_layout(
    cfg: &TaskbarConfig,
    bar_w: i32,
    bar_h: i32,
    scale: f32,
    task_count: usize,
    bar_tray_count: usize,
    has_chevron: bool,
) -> BarLayout {
    compute_horizontal_layout_ex(
        cfg,
        bar_w,
        bar_h,
        scale,
        task_count,
        bar_tray_count,
        has_chevron,
        false,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn compute_horizontal_layout_ex(
    cfg: &TaskbarConfig,
    bar_w: i32,
    bar_h: i32,
    scale: f32,
    task_count: usize,
    bar_tray_count: usize,
    has_chevron: bool,
    has_battery: bool,
    has_drives: bool,
) -> BarLayout {
    let p = |l: i32| (l as f32 * scale).round() as i32;
    let mut lay = BarLayout::default();
    let row_h = if cfg.rows > 1 {
        (bar_h / cfg.rows).max(p(24))
    } else {
        bar_h
    };

    // Exact Python Beta 1.3 right-hand cluster widths:
    let mut rx = bar_w;
    let peek_w = p(6);
    rx -= peek_w;
    lay.peek = [rx, 0, peek_w, bar_h];

    if cfg.show_actioncenter {
        let ac_w = if cfg.style == BarStyle::Modern {
            p(40)
        } else {
            p(47)
        };
        rx -= ac_w;
        lay.actioncenter = Some([rx, 0, ac_w, row_h]);
    }
    if cfg.show_clock {
        let clk_w = if cfg.use_solar_clock {
            // Sky arc + gap + 2-line countdown/event text
            p(cfg.solar_sky_w + 6 + 5 + 8 + 78)
        } else if cfg.size == BarSize::Small {
            p(58)
        } else if cfg.clock_seconds || cfg.clock_time_fmt.contains("%p") || cfg.clock_date_fmt.contains("%a") {
            p(90)
        } else {
            p(78)
        };
        rx -= clk_w;
        lay.clock = Some([rx, 0, clk_w, bar_h]);
    }
    if cfg.show_layout {
        let lay_w = p(33);
        rx -= lay_w;
        lay.layout_ind = Some([rx, 0, lay_w, row_h]);
    }
    let pitch = p(cfg.tray_pitch);
    if cfg.show_volume {
        rx -= pitch;
        lay.volume = Some([rx, 0, pitch, row_h]);
    }
    if cfg.show_network {
        rx -= pitch;
        lay.network = Some([rx, 0, pitch, row_h]);
    }
    if has_battery && cfg.show_battery {
        let bat_w = if cfg.battery_show_percent {
            p(56)
        } else {
            p(28).max(pitch)
        };
        rx -= bat_w;
        lay.battery = Some([rx, 0, bat_w, row_h]);
    }

    // System tray icons + optional removable drives icon + overflow chevron (matches Python tray.py)
    let tray_right = rx;
    if has_drives {
        rx -= pitch;
        lay.drives = Some([rx, 0, pitch, row_h]);
    }
    let mut icon_rects = Vec::with_capacity(bar_tray_count);
    for _ in 0..bar_tray_count {
        rx -= pitch;
        icon_rects.push([rx, 0, pitch, row_h]);
    }
    icon_rects.reverse();
    lay.tray_icon_rects = icon_rects;

    if has_chevron {
        rx -= pitch;
        lay.chevron = Some([rx, 0, pitch, row_h]);
    }
    lay.tray = [rx, 0, (tray_right - rx).max(p(1)), row_h];

    if !cfg.locked {
        let gw = p(8);
        rx -= gw;
        lay.grip_tray = Some([rx, 0, gw, row_h]);
    }

    let right_edge = rx - p(2);

    // Left / Centered app group
    let start_w = p(cfg.start_w);
    let search_w = match cfg.search_mode {
        SearchMode::Hidden => 0,
        SearchMode::Icon => p(cfg.search_icon_w),
        SearchMode::Box => p(cfg.search_box_width),
    };
    let tv_w = if cfg.taskview_shown {
        p(cfg.taskview_w)
    } else {
        0
    };
    let grip_w = if !cfg.locked { p(8) } else { 0 };
    let btn_w = p(cfg.task_btn_w);
    let gap = p(cfg.task_gap);
    let tasks_total_w = if task_count == 0 {
        0
    } else {
        (task_count as i32) * btn_w + ((task_count as i32) - 1) * gap
    };
    let group_total_w = start_w + search_w + tv_w + grip_w + tasks_total_w;

    let x0 = if cfg.effective_alignment() == BarAlign::Center {
        let centered = (bar_w - group_total_w) / 2;
        let max_x0 = (right_edge - group_total_w).max(0);
        centered.clamp(0, max_x0)
    } else {
        0
    };

    // R13 Guarantee: search.x == start.x + start.w (0 px gap!)
    let mut cx = x0;
    lay.start = [cx, 0, start_w, row_h];
    cx += start_w;

    if search_w > 0 {
        lay.search = Some([cx, 0, search_w, row_h]);
        cx += search_w;
    }
    if tv_w > 0 {
        lay.taskview = Some([cx, 0, tv_w, row_h]);
        cx += tv_w;
    }
    if grip_w > 0 {
        lay.grip_tasks = Some([cx, 0, grip_w, row_h]);
        cx += grip_w;
    }

    let tasks_x = cx;
    let avail_tasks_w = (right_edge - tasks_x).max(0);
    lay.tasks_area = [tasks_x, 0, avail_tasks_w, bar_h];

    let rows = cfg.rows.max(1);
    if rows == 1 {
        let eff_btn_w = if task_count > 0 && tasks_total_w > avail_tasks_w && avail_tasks_w > 0 {
            let low = p(cfg.task_icon_size + 4);
            clamp_len((avail_tasks_w - ((task_count as i32) - 1) * gap) / (task_count as i32), low, btn_w)
        } else {
            btn_w
        };
        let mut tx = tasks_x + gap / 2;
        for _ in 0..task_count {
            if tx + eff_btn_w > right_edge {
                break;
            }
            lay.task_rects.push([tx, 0, eff_btn_w, bar_h]);
            tx += eff_btn_w + gap;
        }
    } else {
        // Multi-row task layout when unlocked & resized taller
        let mut tx = tasks_x + gap / 2;
        let mut cur_row = 0;
        for _ in 0..task_count {
            if tx + btn_w > right_edge {
                cur_row += 1;
                if cur_row >= rows {
                    break;
                }
                tx = tasks_x + gap / 2;
            }
            lay.task_rects.push([tx, cur_row * row_h, btn_w, row_h]);
            tx += btn_w + gap;
        }
    }

    lay
}

#[allow(clippy::too_many_arguments)]
fn compute_vertical_layout(
    cfg: &TaskbarConfig,
    bar_w: i32,
    bar_h: i32,
    scale: f32,
    task_count: usize,
    bar_tray_count: usize,
    has_chevron: bool,
    has_battery: bool,
    has_drives: bool,
) -> BarLayout {
    let p = |l: i32| (l as f32 * scale).round() as i32;
    let mut lay = BarLayout::default();

    let mut by = bar_h;
    let peek_h = p(6);
    by -= peek_h;
    lay.peek = [0, by, bar_w, peek_h];

    if cfg.show_actioncenter {
        let h = p(36);
        by -= h;
        lay.actioncenter = Some([0, by, bar_w, h]);
    }
    if cfg.show_clock {
        let h = if cfg.use_solar_clock { p(54) } else { p(44) };
        by -= h;
        lay.clock = Some([0, by, bar_w, h]);
    }
    if cfg.show_layout {
        let h = p(28);
        by -= h;
        lay.layout_ind = Some([0, by, bar_w, h]);
    }
    let pitch = p(cfg.tray_pitch);
    if cfg.show_volume || cfg.show_network {
        let row_h = p(30);
        by -= row_h;
        if cfg.show_network && cfg.show_volume {
            lay.network = Some([0, by, bar_w / 2, row_h]);
            lay.volume = Some([bar_w / 2, by, bar_w - bar_w / 2, row_h]);
        } else if cfg.show_volume {
            lay.volume = Some([0, by, bar_w, row_h]);
        } else if cfg.show_network {
            lay.network = Some([0, by, bar_w, row_h]);
        }
    }
    if has_battery && cfg.show_battery {
        let bh = p(28);
        by -= bh;
        lay.battery = Some([0, by, bar_w, bh]);
    }

    let tray_bottom = by;
    if has_drives {
        by -= pitch;
        lay.drives = Some([0, by, bar_w, pitch]);
    }
    let cols = (bar_w / pitch.max(1)).max(1) as usize;
    let rows_needed = if bar_tray_count == 0 {
        0
    } else {
        bar_tray_count.div_ceil(cols)
    };
    if rows_needed > 0 {
        let grid_h = rows_needed as i32 * pitch;
        by -= grid_h;
        let x_pad = ((bar_w - (cols as i32 * pitch)) / 2).max(0);
        for idx in 0..bar_tray_count {
            let r = (idx / cols) as i32;
            let c = (idx % cols) as i32;
            lay.tray_icon_rects
                .push([x_pad + c * pitch, by + r * pitch, pitch, pitch]);
        }
    }
    if has_chevron {
        by -= pitch;
        lay.chevron = Some([0, by, bar_w, pitch]);
    }
    lay.tray = [0, by, bar_w, (tray_bottom - by).max(p(1))];

    if !cfg.locked {
        let gh = p(8);
        by -= gh;
        lay.grip_tray = Some([0, by, bar_w, gh]);
    }

    let bottom_limit = by - p(4);
    let mut cy = 0;
    let start_h = p(cfg.height_logical);
    lay.start = [0, cy, bar_w, start_h];
    cy += start_h;

    if cfg.search_mode != SearchMode::Hidden {
        let sh = p(cfg.height_logical);
        lay.search = Some([0, cy, bar_w, sh]);
        cy += sh;
    }
    if cfg.taskview_shown {
        let th = p(cfg.height_logical);
        lay.taskview = Some([0, cy, bar_w, th]);
        cy += th;
    }
    if !cfg.locked {
        let gh = p(8);
        lay.grip_tasks = Some([0, cy, bar_w, gh]);
        cy += gh;
    }

    let tasks_y = cy;
    lay.tasks_area = [0, tasks_y, bar_w, (bottom_limit - tasks_y).max(0)];
    let row_h = p(cfg.height_logical);
    let gap = p(cfg.task_gap);
    let mut ty = tasks_y + gap / 2;
    for _ in 0..task_count {
        if ty + row_h > bottom_limit {
            break;
        }
        lay.task_rects.push([0, ty, bar_w, row_h]);
        ty += row_h + gap;
    }

    lay
}

#[cfg(test)]
mod default_pins_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_fresh_install_pins_settings_after_explorer_browser_and_installer() {
        let pins = default_pinned();
        assert_eq!(pins.len(), 4);
        assert_eq!(pins[0], "nfua-explorer", "Explorer first");
        assert_eq!(pins[2], "nfua-install");
        assert_eq!(pins.last().map(String::as_str), Some("nfua-settings"), "Settings after Explorer, browser, installer");
        assert_eq!(pins.iter().filter(|p| p.as_str() == "nfua-settings").count(), 1, "pinned once");
        assert!(pins.iter().all(|p| !p.ends_with(".desktop")), "ids, not file names");
    }

    #[test]
    fn test_saved_pins_are_never_replaced_by_the_defaults() {
        let cfg = |v: Value| TaskbarConfig::from_raw(v.as_object().unwrap());
        // Fresh install: no key at all -> defaults, Settings included.
        assert_eq!(cfg(json!({})).pinned, default_pinned());
        // A user's own list (nested or flat key) is kept as is, without Settings added.
        assert_eq!(cfg(json!({"tasks": {"pinned": ["nfua-explorer", "my-editor"]}})).pinned, ["nfua-explorer", "my-editor"]);
        assert_eq!(cfg(json!({"pinned": ["my-editor"]})).pinned, ["my-editor"]);
        // Someone who unpinned everything stays empty.
        assert!(cfg(json!({"tasks": {"pinned": []}})).pinned.is_empty());
    }

    #[test]
    fn test_small_laptop_display_defaults_to_normal_40px() {
        let empty = Map::new();
        let laptop = TaskbarConfig::from_raw_for_display(&empty, 768, 1.0);
        assert_eq!(laptop.size, BarSize::Normal);
        assert_eq!(laptop.height_logical, 40);

        let large_explicit = json!({"size": "large"});
        let overridden = TaskbarConfig::from_raw_for_display(large_explicit.as_object().unwrap(), 768, 1.0);
        assert_eq!(overridden.size, BarSize::Large);
        assert_eq!(overridden.height_logical, 52);
    }

    #[test]
    fn test_fresh_install_taskbar_seed_uses_modern_center_large_classic_indicator_and_obsidian_colors() {
        let raw = fresh_install_config_map();
        let cfg = TaskbarConfig::from_raw(&raw);
        assert_eq!(cfg.style, BarStyle::Modern);
        assert_eq!(cfg.alignment, BarAlign::Center);
        assert_eq!(cfg.size, BarSize::Large);
        assert!(!cfg.indicator_modern, "tasks.indicator must be classic");
        assert_eq!(cfg.colors.background, Some((0x10, 0x18, 0x26)));
        assert_eq!(cfg.colors.text, Some((0xf0, 0xf4, 0xfa)));
    }
}
