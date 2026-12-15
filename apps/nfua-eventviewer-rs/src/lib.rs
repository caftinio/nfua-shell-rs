//! NFUA OS Native Event Viewer (`nfua-eventviewer-rs`).
//!
//! 1:1 MMC 3-pane Event Viewer over `journalctl` / apt / coredump / mock JSONL with
//! 200% HiDPI FreeType rendering, zero-flicker MIT-SHM presentation, non-blocking
//! background journal streaming, drift-free window geometry persistence, native X11
//! clipboard, themed HiDPI Xcursors, menubar flyover, and `--embed-into` support.

mod cli_hooks;
mod icons;
mod journal;
mod menu;
mod modal;
mod palette;
mod typing;
mod ui;

use std::env;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{MenuItem, MenuMark, MenuOutcome};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::{self, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, EventMask, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::cli_hooks::{LaunchOpts, APP_NAME, SERVER_APP};
use crate::journal::{
    BootInfo, EventStore, LoaderMsg, LogKind, LogLoader, LogSpec, SortCol, TimeRange, UnitGroups,
};
use crate::menu::{show_context_menu_with_expose, show_menubar_menu_with_expose};
use crate::ui::{
    AppState, DetailsTab, DetailsView, DragKind, FocusTarget, HitTarget, Rect, ThemePref,
    TreeNodeKind,
};

const XK_BACKSPACE: u32 = 0xff08;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_F1: u32 = 0xffbe;
const XK_F3: u32 = 0xffc0;
const XK_F5: u32 = 0xffc2;
const XK_KP_ENTER: u32 = 0xff8d;

static SIG_QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sig(_sig: libc::c_int) {
    SIG_QUIT.store(true, Ordering::Relaxed);
}

/// Theme / fonts file signature poll interval.
const CFG_POLL_EVERY: Duration = Duration::from_millis(350);
/// Embedded mode: host window geometry / liveness check interval.
const HOST_CHECK_EVERY: Duration = Duration::from_millis(400);
/// Longest single idle `poll(2)` wait.
const IDLE_WAIT_CAP_MS: u64 = 1000;

/// Milliseconds until the earliest pending deadline (0 if one already passed), capped at
/// `cap_ms`. X11 / IPC input still wakes `poll(2)` at once.
fn idle_wait_ms(now: Instant, deadlines: &[Option<Instant>], cap_ms: u64) -> libc::c_int {
    let ms = deadlines
        .iter()
        .flatten()
        .map(|d| {
            let left = d.saturating_duration_since(now);
            // Round up so the wake lands at or after the deadline (no 0 ms spin before it).
            (left.as_micros() as u64).div_ceil(1000)
        })
        .min()
        .unwrap_or(cap_ms)
        .min(cap_ms);
    ms.min(libc::c_int::MAX as u64) as libc::c_int
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGTERM, handle_sig as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_sig as *const () as libc::sighandler_t);
    }
}

fn max_load_events() -> usize {
    env::var("EVENTVIEWER_MAX_LOAD")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n >= 100)
        .unwrap_or(25_000)
}

fn load_viewer_prefs(state: &mut AppState) {
    let cfg = config::read(&cli_hooks::viewer_config_path());
    if let Some(arr) = cfg.get("split").and_then(Value::as_array) {
        if arr.len() == 3 {
            if let (Some(l), Some(r)) = (arr[0].as_i64(), arr[2].as_i64()) {
                state.left_w = (l as i32).clamp(150, 520);
                state.right_w = (r as i32).clamp(150, 480);
            }
        }
    }
    if let Some(arr) = cfg.get("vsplit").and_then(Value::as_array) {
        if arr.len() == 2 {
            if let Some(ph) = arr[1].as_i64() {
                state.preview_h = (ph as i32).clamp(140, 700);
            }
        }
    }
    if let Some(cols) = cfg.get("columns").and_then(Value::as_array) {
        for (i, v) in cols.iter().take(7).enumerate() {
            if let Some(w) = v.as_i64() {
                if w > 24 {
                    state.col_widths[i] = (w as i32).min(900);
                }
            }
        }
    }
    if let Some(extra) = cfg.get("extra_columns").and_then(Value::as_array) {
        state.show_user_col = extra.iter().any(|v| v.as_i64() == Some(5));
        state.show_msg_col = extra.iter().any(|v| v.as_i64() == Some(6));
    }
    if !state.embedded {
        if let Some(b) = cfg.get("tree").and_then(Value::as_bool) {
            state.show_tree = b;
        }
    }
    if let Some(b) = cfg.get("actions").and_then(Value::as_bool) {
        state.show_actions = b;
    }
    if let Some(b) = cfg.get("preview").and_then(Value::as_bool) {
        state.show_preview = b;
    }
    if cfg.get("details_tab").and_then(Value::as_i64) == Some(1) {
        state.details_tab = DetailsTab::Details;
    }
    if cfg.get("details_view").and_then(Value::as_str) == Some("text") {
        state.details_view = DetailsView::Text;
    }
    if let Some(th) = cfg.get("theme").and_then(Value::as_str) {
        state.set_theme_pref(ThemePref::parse(th));
    }
}

fn save_viewer_prefs(state: &AppState) {
    if state.embedded {
        return;
    }
    let mut changes = Map::new();
    let mid_w = ((state.width as f32 / state.scale).round() as i32 - state.left_w - state.right_w)
        .max(200);
    changes.insert("split".into(), json!([state.left_w, mid_w, state.right_w]));
    let table_h = ((state.height as f32 / state.scale).round() as i32 - state.preview_h - 100)
        .max(120);
    changes.insert("vsplit".into(), json!([table_h, state.preview_h]));
    changes.insert("columns".into(), json!(state.col_widths.to_vec()));
    let mut extra = Vec::new();
    if state.show_user_col {
        extra.push(5);
    }
    if state.show_msg_col {
        extra.push(6);
    }
    changes.insert("extra_columns".into(), json!(extra));
    changes.insert("tree".into(), json!(state.show_tree));
    changes.insert("actions".into(), json!(state.show_actions));
    changes.insert("preview".into(), json!(state.show_preview));
    changes.insert(
        "details_tab".into(),
        json!(if state.details_tab == DetailsTab::Details { 1 } else { 0 }),
    );
    changes.insert(
        "details_view".into(),
        json!(if state.details_view == DetailsView::Text { "text" } else { "friendly" }),
    );
    changes.insert("theme".into(), json!(state.theme_pref.as_str()));
    if state.is_log_selected() {
        changes.insert("last_log".into(), json!(state.selected_tree_key));
    }
    let _ = config::merge_write(&cli_hooks::viewer_config_path(), &changes, &[], true);
}

fn open_log_key(
    state: &mut AppState,
    loader: &mut Option<LogLoader>,
    key: &str,
    record_history: bool,
    keep_filter: bool,
) {
    if let Some(old) = loader.take() {
        old.stop();
    }
    state.selected_tree_key = key.to_string();
    if record_history && state.history.get(state.hpos).map(String::as_str) != Some(key) {
        state.history.truncate(state.hpos + 1);
        state.history.push(key.to_string());
        state.hpos = state.history.len() - 1;
    }
    // Expand parent folders so selected key is visible
    let mut parent = state
        .tree_nodes
        .iter()
        .find(|n| n.key == key)
        .and_then(|n| n.parent.clone());
    while let Some(pk) = parent {
        state.expanded.insert(pk.clone());
        parent = state
            .tree_nodes
            .iter()
            .find(|n| n.key == pk)
            .and_then(|n| n.parent.clone());
    }

    if !keep_filter {
        if let Some((_, _, _, saved_flt)) = state.custom_views.iter().find(|v| v.0 == key).cloned()
        {
            state.filter = saved_flt;
        } else {
            state.filter.clear();
        }
        state.search_cursor = state.filter.search.chars().count();
    }

    state.store = EventStore::with_cap(max_load_events());
    state.view_rows.clear();
    state.level_counts = [0; 4];
    state.selected_view_row = None;
    state.table_scroll = 0;
    state.msg_scroll = 0;
    state.details_scroll = 0;

    if let Some(spec) = state.specs.get(key).cloned() {
        let boot_id = state.active_boot.as_ref().map(|(b, _)| b.clone());
        *loader = Some(LogLoader::spawn(spec, boot_id, max_load_events()));
    } else {
        // Root or Folder summary view
        if key == "root" {
            if let Some(admin_spec) = state.specs.get("admin").cloned() {
                *loader = Some(LogLoader::spawn(admin_spec, None, 5_000));
            }
        }
        state.rebuild_summary();
    }
}

fn default_export_path(spec_name: &str, selected_only: bool) -> PathBuf {
    let dir = paths::app_dir(paths::XdgKind::Data, APP_NAME)
        .unwrap_or_else(|_| paths::home_dir().join(".local/share/nfua/eventviewer"))
        .join("exports");
    let slug: String = spec_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let suffix = if selected_only { "selected" } else { "events" };
    let ts = journal::now_usec() / 1_000_000;
    dir.join(format!("{slug}_{suffix}_{ts}.csv"))
}

fn default_saved_log_dir() -> PathBuf {
    let exports = paths::app_dir(paths::XdgKind::Data, APP_NAME)
        .unwrap_or_else(|_| paths::home_dir().join(".local/share/nfua/eventviewer"))
        .join("exports");
    if exports.is_dir()
        && std::fs::read_dir(&exports)
            .ok()
            .and_then(|mut rd| rd.next())
            .is_some()
    {
        return exports;
    }
    let sys_journal = PathBuf::from("/var/log/journal");
    if sys_journal.is_dir() && std::fs::read_dir(&sys_journal).is_ok() {
        return sys_journal;
    }
    let _ = std::fs::create_dir_all(&exports);
    exports
}

fn expand_user_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        Some(paths::home_dir().join(rest))
    } else if trimmed == "~" {
        Some(paths::home_dir())
    } else {
        Some(PathBuf::from(trimmed))
    }
}

#[allow(clippy::too_many_arguments)]
fn pick_open_saved_log(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    state: &AppState,
    text: &mut TextEngine,
    repaint_parent: &mut dyn FnMut(),
) -> Option<PathBuf> {
    use std::process::{Command, Stdio};
    let start_dir = default_saved_log_dir();
    let dir_str = start_dir.to_string_lossy().into_owned();
    let theme_arg = if state.light { "light" } else { "dark" };

    let dlg_title = i18n::tr("Open Saved Log");
    let flt_logs = if i18n::current_locale() == "en" {
        "Event Logs|*.journal;*.json;*.jsonl;*.log".to_string()
    } else {
        format!("{}|*.journal;*.json;*.jsonl;*.log", i18n::tr("Saved Logs"))
    };
    let flt_all = format!("{}|*", i18n::tr("All files"));
    if let Ok(out) = Command::new("nfua-filedialog")
        .args([
            "--open",
            "--title",
            dlg_title,
            "--dir",
            &dir_str,
            "--theme",
            theme_arg,
            "--filter",
            &flt_logs,
            "--filter",
            &flt_all,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        repaint_parent();
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            return expand_user_path(&line);
        }
        return None;
    }

    let with_slash = if dir_str.ends_with('/') {
        dir_str.clone()
    } else {
        format!("{dir_str}/")
    };
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            &format!("--title={dlg_title}"),
            &format!("--filename={with_slash}"),
            &format!("--file-filter={} | *.journal *.json *.jsonl *.log", i18n::tr("Saved Logs")),
            &format!("--file-filter={} | *", i18n::tr("All files")),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        repaint_parent();
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            return expand_user_path(&line);
        }
        return None;
    }

    if let Ok(out) = Command::new("kdialog")
        .args([
            "--getopenfilename",
            &dir_str,
            "*.journal *.json *.jsonl|Event Logs",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        repaint_parent();
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            return expand_user_path(&line);
        }
        return None;
    }

    modal::show_path_input_dialog(
        conn,
        screen_num,
        parent,
        state,
        text,
        "Open Saved Log",
        "Path to .journal, .json, or .jsonl log file:",
        &dir_str,
        repaint_parent,
    )
    .and_then(|s| expand_user_path(&s))
}

#[allow(clippy::too_many_arguments)]
fn pick_save_events_path(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    state: &AppState,
    text: &mut TextEngine,
    default_path: &std::path::Path,
    title: &str,
    repaint_parent: &mut dyn FnMut(),
) -> Option<PathBuf> {
    use std::process::{Command, Stdio};
    let dir = default_path
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(paths::home_dir);
    let _ = std::fs::create_dir_all(&dir);
    let dir_str = dir.to_string_lossy().into_owned();
    let name_str = default_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("events.csv");
    let theme_arg = if state.light { "light" } else { "dark" };

    let disp_title = i18n::tr_dyn(title);
    if let Ok(out) = Command::new("nfua-filedialog")
        .args([
            "--save",
            "--title",
            &disp_title,
            "--dir",
            &dir_str,
            "--name",
            name_str,
            "--theme",
            theme_arg,
            "--filter",
            "CSV (Comma Delimited)|*.csv",
            "--filter",
            "Text (Tab Delimited)|*.txt",
            "--filter",
            "JSON Lines|*.jsonl;*.json",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        repaint_parent();
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            return expand_user_path(&line);
        }
        return None;
    }

    let def_str = default_path.to_string_lossy().into_owned();
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            "--save",
            "--confirm-overwrite",
            &format!("--title={disp_title}"),
            &format!("--filename={def_str}"),
            "--file-filter=CSV (Comma Delimited) (*.csv) | *.csv",
            "--file-filter=Text (Tab Delimited) (*.txt) | *.txt",
            "--file-filter=JSON Lines (*.jsonl *.json) | *.jsonl *.json",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        repaint_parent();
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            return expand_user_path(&line);
        }
        return None;
    }

    if let Ok(out) = Command::new("kdialog")
        .args([
            "--getsavefilename",
            &def_str,
            "*.csv|CSV\n*.txt|Tab-delimited Text\n*.jsonl *.json|JSON Lines",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        repaint_parent();
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            return expand_user_path(&line);
        }
        return None;
    }

    modal::show_path_input_dialog(
        conn,
        screen_num,
        parent,
        state,
        text,
        title,
        "Output file path (.csv, .txt, or .jsonl):",
        &def_str,
        repaint_parent,
    )
    .and_then(|s| expand_user_path(&s))
}

fn build_menubar_items(state: &AppState, idx: usize) -> Vec<MenuItem> {
    let is_log = state.is_log_selected();
    let has_ev = state.current_event_idx().is_some();
    let has_flt = is_log && state.filter.is_active();
    match idx {
        0 => vec![
            MenuItem::action("open_saved", i18n::tr("Open Saved Log...")),
            MenuItem::action("save_all", i18n::tr("Save All Events As..."))
                .with_shortcut("Ctrl+S")
                .with_enabled(is_log),
            MenuItem::Separator,
            MenuItem::action("exit", i18n::tr("Exit")).with_shortcut("Alt+F4"),
        ],
        1 => vec![
            MenuItem::action("custom_view", i18n::tr("Create Custom View...")).with_enabled(is_log),
            MenuItem::Separator,
            MenuItem::action("filter", i18n::tr("Filter Current Log..."))
                .with_shortcut("Ctrl+L")
                .with_enabled(is_log),
            MenuItem::action("clear_filter", i18n::tr("Clear Filter")).with_enabled(has_flt),
            MenuItem::action("find", i18n::tr("Find..."))
                .with_shortcut("Ctrl+F")
                .with_enabled(is_log),
            MenuItem::action("find_next", i18n::tr("Find Next"))
                .with_shortcut("F3")
                .with_enabled(is_log && !state.find_last_query.is_empty()),
            MenuItem::Separator,
            MenuItem::action("log_props", i18n::tr("Properties"))
                .with_shortcut("Alt+Enter")
                .with_enabled(is_log),
            MenuItem::action("ev_props", i18n::tr("Event Properties"))
                .with_shortcut("Enter")
                .with_enabled(has_ev),
            MenuItem::action("copy_details", i18n::tr("Copy Details as Text"))
                .with_shortcut("Ctrl+C")
                .with_enabled(has_ev),
            MenuItem::action("save_sel", i18n::tr("Save Selected Events...")).with_enabled(has_ev),
            MenuItem::Separator,
            MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"),
        ],
        2 => {
            let mut boot_items = vec![MenuItem::action("boot:all", i18n::tr("All boots")).with_mark(
                if state.active_boot.is_none() {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                },
            )];
            for b in state.boots.iter().take(20) {
                let checked = state
                    .active_boot
                    .as_ref()
                    .map(|(cur, _)| cur == &b.boot_id)
                    .unwrap_or(false);
                boot_items.push(
                    MenuItem::action(format!("boot:{}", b.boot_id), ui::boot_label_ui(b)).with_mark(
                        if checked {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        },
                    ),
                );
            }
            vec![
                MenuItem::action("toggle_tree", i18n::tr("Console Tree")).with_mark(if state.show_tree {
                    MenuMark::Check
                } else {
                    MenuMark::None
                }),
                MenuItem::action("toggle_actions", i18n::tr("Action Pane")).with_mark(
                    if state.show_actions {
                        MenuMark::Check
                    } else {
                        MenuMark::None
                    },
                ),
                MenuItem::action("toggle_preview", i18n::tr("Preview Pane")).with_mark(
                    if state.show_preview {
                        MenuMark::Check
                    } else {
                        MenuMark::None
                    },
                ),
                MenuItem::submenu(
                    i18n::tr("Add/Remove Columns"),
                    vec![
                        MenuItem::action("col_user", i18n::tr("User")).with_mark(if state.show_user_col {
                            MenuMark::Check
                        } else {
                            MenuMark::None
                        }),
                        MenuItem::action("col_msg", i18n::tr("Message")).with_mark(if state.show_msg_col {
                            MenuMark::Check
                        } else {
                            MenuMark::None
                        }),
                    ],
                ),
                MenuItem::Separator,
                MenuItem::submenu(
                    i18n::tr("Theme"),
                    vec![
                        MenuItem::action("theme:auto", i18n::tr("Follow system")).with_mark(
                            if state.theme_pref == ThemePref::Auto {
                                MenuMark::Radio
                            } else {
                                MenuMark::None
                            },
                        ),
                        MenuItem::action("theme:dark", i18n::tr("Dark")).with_mark(
                            if state.theme_pref == ThemePref::Dark {
                                MenuMark::Radio
                            } else {
                                MenuMark::None
                            },
                        ),
                        MenuItem::action("theme:light", i18n::tr("Light")).with_mark(
                            if state.theme_pref == ThemePref::Light {
                                MenuMark::Radio
                            } else {
                                MenuMark::None
                            },
                        ),
                    ],
                ),
                MenuItem::Separator,
                MenuItem::submenu(i18n::tr("Boot"), boot_items),
            ]
        }
        _ => vec![MenuItem::action("about", i18n::tr("About Event Viewer...")).with_shortcut("F1")],
    }
}

fn translate_to_root(conn: &RustConnection, win: Window, root: Window, x: i16, y: i16) -> (i32, i32) {
    conn.translate_coordinates(win, root, x, y)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((x as i32, y as i32))
}

#[allow(clippy::too_many_arguments)]
fn execute_command(
    id: &str,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    loader: &mut Option<LogLoader>,
    should_quit: &mut bool,
) {
    let repaint = |st: &mut AppState, sf: &mut ShmSurface, tx: &mut TextEngine| {
        ui::render_app(st, sf, tx);
        let _ = sf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };

    if let Some(bid) = id.strip_prefix("boot:") {
        if bid == "all" {
            state.active_boot = None;
        } else if let Some(info) = state.boots.iter().find(|b| b.boot_id == bid) {
            state.active_boot = Some((info.boot_id.clone(), ui::boot_short_label_ui(info)));
        }
        let cur = state.selected_tree_key.clone();
        open_log_key(state, loader, &cur, false, true);
        return;
    }

    if let Some(th) = id.strip_prefix("theme:") {
        let pref = ThemePref::parse(th);
        state.set_theme_pref(pref);
        if !state.embedded {
            let _ = cli_hooks::save_viewer_theme_pref(pref.as_str());
        }
        let msg = match pref {
            ThemePref::Auto => i18n::tr("Theme: Follow system."),
            ThemePref::Dark => i18n::tr("Theme: Dark."),
            ThemePref::Light => i18n::tr("Theme: Light."),
        };
        state.set_status(msg);
        repaint(state, surf, text);
        return;
    }

    if let Some(tr) = id.strip_prefix("time:") {
        state.filter.time_range = match tr {
            "1h" => TimeRange::LastHour,
            "12h" => TimeRange::Last12Hours,
            "24h" => TimeRange::Last24Hours,
            "7d" => TimeRange::Last7Days,
            "30d" => TimeRange::Last30Days,
            _ => TimeRange::AnyTime,
        };
        state.recompute_view();
        return;
    }

    if let Some(rest) = id.strip_prefix("ignore_all:") {
        if let Ok(rule) = cli_hooks::add_tray_ignore_rule(rest, None) {
            state.set_status(format!("Tray watcher now ignores {rule}"));
        }
        return;
    }
    if let Some(rest) = id.strip_prefix("ignore_eid:") {
        if let Some((eid_s, src)) = rest.split_once(':') {
            if let Ok(eid) = eid_s.parse::<u16>() {
                if let Ok(rule) = cli_hooks::add_tray_ignore_rule(src, Some(eid)) {
                    state.set_status(format!("Tray watcher now ignores {rule}"));
                }
            }
        }
        return;
    }

    match id {
        "exit" => *should_quit = true,
        "refresh" => {
            let cur = state.selected_tree_key.clone();
            open_log_key(state, loader, &cur, false, true);
            state.set_status(i18n::tr("Refreshed log."));
        }
        "clear_filter" | "clear" => {
            state.filter.clear();
            state.search_cursor = 0;
            state.recompute_view();
            state.set_status(i18n::tr("Filter cleared."));
        }
        "find" => {
            state.focus = FocusTarget::Search;
            state.search_cursor = state.filter.search.chars().count();
        }
        "find_next" => {
            let q = if !state.filter.search.is_empty() {
                state.filter.search.clone()
            } else {
                state.find_last_query.clone()
            };
            state.find_next_match(&q, true);
        }
        "filter" => {
            let new_flt = {
                let mut rp = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                modal::show_filter_dialog(conn, screen_num, win, state, text, &mut rp)
            };
            if let Some(f) = new_flt {
                state.filter = f;
                state.search_cursor = state.filter.search.chars().count();
                state.recompute_view();
                if i18n::current_locale() == "en" {
                    state.set_status(format!(
                        "Filter applied ({} events shown).",
                        journal::format_number(state.view_rows.len() as u64)
                    ));
                } else {
                    state.set_status(format!(
                        "{}: {}",
                        i18n::tr("Events"),
                        journal::format_number(state.view_rows.len() as u64)
                    ));
                }
            }
        }
        "log_props" | "props" => {
            let mut rp = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            modal::show_log_properties(conn, screen_num, win, state, text, &mut rp);
        }
        "ev_props" | "evprops" => {
            let mut copied: Option<String> = None;
            {
                let mut on_copy = |s: String| {
                    copied = Some(s);
                };
                let mut rp = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                modal::show_event_properties(
                    conn,
                    screen_num,
                    win,
                    state,
                    text,
                    &mut on_copy,
                    &mut rp,
                );
            }
            if let Some(txt) = copied {
                clip.set_text(conn, win, journal::redact_secrets(&txt));
                state.set_status(i18n::tr("Copied event details to clipboard."));
            }
        }
        "copy_details" | "copy" => {
            if let Some(idx) = state.current_event_idx() {
                let name = state
                    .current_spec()
                    .map(|s| s.name.clone())
                    .unwrap_or_else(|| "System".into());
                let kind = state
                    .current_spec()
                    .map(|s| s.kind)
                    .unwrap_or(LogKind::System);
                let txt = state.store.format_details_text(idx, &name, kind);
                clip.set_text(conn, win, txt);
                state.set_status(i18n::tr("Copied event details to clipboard."));
            }
        }
        "copy_message" => {
            if let Some(idx) = state.current_event_idx() {
                let msg = journal::redact_secrets(&state.store.events[idx].message);
                clip.set_text(conn, win, msg);
                state.set_status(i18n::tr("Copied event message to clipboard."));
            }
        }
        "save_all" | "saveall" => {
            if let Some(sp) = state.current_spec().cloned() {
                let default_path = default_export_path(&sp.name, false);
                let mut rp = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(path) = pick_save_events_path(
                    conn,
                    screen_num,
                    win,
                    state,
                    text,
                    &default_path,
                    "Save All Events As",
                    &mut rp,
                ) {
                    let fmt = journal::ExportFormat::from_path(&path);
                    match journal::export_events_fmt(&state.store, &state.view_rows, &path, fmt) {
                        Ok(n) => {
                            let s = if i18n::current_locale() == "en" {
                                format!(
                                    "Saved {} events to {}",
                                    journal::format_number(n as u64),
                                    path.display()
                                )
                            } else {
                                format!(
                                    "{}: {} \u{2192} {}",
                                    i18n::tr("Saved"),
                                    journal::format_number(n as u64),
                                    path.display()
                                )
                            };
                            state.set_status(s);
                        }
                        Err(e) => state.set_status(format!("{}: {e}", i18n::tr("Error"))),
                    }
                }
            }
        }
        "save_sel" | "savesel" => {
            if let (Some(sp), Some(idx)) = (state.current_spec().cloned(), state.current_event_idx())
            {
                let default_path = default_export_path(&sp.name, true);
                let mut rp = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(path) = pick_save_events_path(
                    conn,
                    screen_num,
                    win,
                    state,
                    text,
                    &default_path,
                    "Save Selected Event As",
                    &mut rp,
                ) {
                    let fmt = journal::ExportFormat::from_path(&path);
                    match journal::export_events_fmt(&state.store, &[idx], &path, fmt) {
                        Ok(n) => {
                            let s = if i18n::current_locale() == "en" {
                                format!("Saved {n} event to {}", path.display())
                            } else {
                                format!("{}: {n} \u{2192} {}", i18n::tr("Saved"), path.display())
                            };
                            state.set_status(s);
                        }
                        Err(e) => state.set_status(format!("{}: {e}", i18n::tr("Error"))),
                    }
                }
            }
        }
        "custom_view" | "custom" => {
            let base_spec = state
                .current_spec()
                .cloned()
                .or_else(|| state.specs.get("system").cloned());
            if let Some(sp) = base_spec {
                let n = state.custom_views.len() + 1;
                let desc = state.filter.describe();
                let default_name = if desc.is_empty() {
                    format!("{} View {n}", sp.name)
                } else {
                    let short: String = desc.chars().take(28).collect();
                    format!("{} - {short}", sp.name)
                };
                let mut default_units = sp.system_units.clone();
                for u in &sp.user_units {
                    if !default_units.contains(u) {
                        default_units.push(u.clone());
                    }
                }
                let default_units_str = default_units.join(", ");
                let mut rp = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let Some(cv) = modal::show_custom_view_dialog(
                    conn,
                    screen_num,
                    win,
                    state,
                    text,
                    &default_name,
                    &default_units_str,
                    &mut rp,
                ) {
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(n as u128);
                    let key = format!("custom:{ts}");
                    let units = journal::parse_units_csv(&cv.units_text);
                    let mut cspec = sp;
                    cspec.key = key.clone();
                    cspec.name = cv.name.clone();
                    cspec.full_path = format!("Custom Views\\{}", cv.name);
                    if !units.is_empty() {
                        cspec.kind = LogKind::Unit;
                        cspec.system_units = units.clone();
                        cspec.user_units = units;
                    }
                    state.specs.insert(key.clone(), cspec.clone());
                    state.custom_views.push((
                        key.clone(),
                        cv.name.clone(),
                        cspec,
                        cv.filter.clone(),
                    ));
                    let save_res = journal::save_custom_views(&state.custom_views);
                    state.expanded.insert("folder:custom".into());
                    state.rebuild_tree(&Default::default());
                    open_log_key(state, loader, &key, true, false);
                    if let Err(e) = save_res {
                        state.set_status(format!(
                            "Created custom view \"{}\" (save warning: {e}).",
                            cv.name
                        ));
                    } else {
                        state.set_status(format!("Created custom view \"{}\".", cv.name));
                    }
                }
            }
        }
        "delete_custom_view" => {
            let sel = state.selected_tree_key.clone();
            if sel.starts_with("custom:") {
                if let Some(pos) = state.custom_views.iter().position(|v| v.0 == sel) {
                    let (_, removed_name, _, _) = state.custom_views.remove(pos);
                    state.specs.remove(&sel);
                    let _ = journal::save_custom_views(&state.custom_views);
                    state.rebuild_tree(&Default::default());
                    open_log_key(state, loader, "system", true, false);
                    state.set_status(format!("Deleted custom view \"{removed_name}\"."));
                }
            }
        }
        "open_saved" | "open" => {
            let mut rp = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            if let Some(p) = pick_open_saved_log(conn, screen_num, win, state, text, &mut rp) {
                if !p.is_file() {
                    state.set_status(format!("{}: {}", i18n::tr("Not found"), p.display()));
                } else {
                    let name = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("saved.log")
                        .to_string();
                    let key = format!("saved:{}", p.display());
                    state.specs.insert(
                        key.clone(),
                        LogSpec {
                            key: key.clone(),
                            name: name.clone(),
                            full_path: format!("Saved Logs\\{name}"),
                            kind: LogKind::Saved,
                            system_units: Vec::new(),
                            user_units: Vec::new(),
                            saved_path: Some(p),
                        },
                    );
                    state.expanded.insert("folder:saved".into());
                    state.rebuild_tree(&Default::default());
                    open_log_key(state, loader, &key, true, false);
                }
            }
        }
        "toggle_tree" => {
            state.show_tree = !state.show_tree;
        }
        "toggle_actions" => {
            state.show_actions = !state.show_actions;
        }
        "toggle_preview" => {
            state.show_preview = !state.show_preview;
        }
        "col_user" => {
            state.show_user_col = !state.show_user_col;
        }
        "col_msg" => {
            state.show_msg_col = !state.show_msg_col;
        }
        "theme_toggle" => {
            let next = if state.light {
                ThemePref::Dark
            } else {
                ThemePref::Light
            };
            state.set_theme_pref(next);
            if !state.embedded {
                let _ = cli_hooks::save_viewer_theme_pref(next.as_str());
            }
            state.set_status(if state.light {
                i18n::tr("Theme: Light.")
            } else {
                i18n::tr("Theme: Dark.")
            });
        }
        "about" => {
            let mut rp = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            modal::show_about(
                conn,
                screen_num,
                win,
                text,
                state.scale,
                state.light,
                &mut rp,
            );
        }
        _ => {}
    }
    repaint(state, surf, text);
}

#[allow(clippy::too_many_arguments)]
fn open_menubar_cascade(
    start_idx: usize,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    root: Window,
    gc: u32,
    depth: u8,
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    clip: &mut ClipboardManager,
    loader: &mut Option<LogLoader>,
    should_quit: &mut bool,
) {
    let mut cur = start_idx;
    loop {
        state.active_menu_idx = Some(cur);
        ui::render_app(state, surf, text);
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();

        let items = build_menubar_items(state, cur);
        let Some(&(rx, ry, _rw, rh)) = state.menubar_rects.get(cur) else {
            break;
        };
        let (ax, ay) = translate_to_root(conn, win, root, rx as i16, (ry + rh) as i16);
        let (wx, wy) = translate_to_root(conn, win, root, 0, 0);
        let screen_mb_rects: Vec<(i32, i32, i32, i32)> = state
            .menubar_rects
            .iter()
            .map(|&(x, y, w, h)| (wx + x, wy + y, w, h))
            .collect();

        let outcome = {
            let mut rp = || {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            };
            show_menubar_menu_with_expose(
                conn,
                screen_num,
                text,
                icons,
                &items,
                ax,
                ay,
                state.scale,
                None,
                Some(state.light),
                Some(&mut rp),
                &screen_mb_rects,
                cur,
            )
        };
        match outcome {
            MenuOutcome::SwitchMenu(next_idx) => {
                cur = next_idx;
            }
            MenuOutcome::Picked(cmd_id) => {
                state.active_menu_idx = None;
                execute_command(
                    &cmd_id,
                    conn,
                    screen_num,
                    win,
                    gc,
                    depth,
                    state,
                    surf,
                    text,
                    clip,
                    loader,
                    should_quit,
                );
                break;
            }
            MenuOutcome::Closed => {
                state.active_menu_idx = None;
                break;
            }
        }
    }
    ui::render_app(state, surf, text);
    let _ = surf.present(conn, win, gc, depth);
    let _ = conn.flush();
}

fn in_test_harness() -> bool {
    env::var("NFUA_EVENTVIEWER_TEST").ok().as_deref() == Some("1")
        || ["NFUA_HARNESS", "NFUA_HIDDEN_DISPLAY", "NFUA_COMMON_RESTART_TEST", "NFUA_COMMON_HIDDEN"]
            .iter()
            .any(|k| env::var(k).map(|v| !v.is_empty()).unwrap_or(false))
}

fn ipc_allowed_export_roots() -> Vec<PathBuf> {
    let mut roots = vec![
        paths::app_dir(paths::XdgKind::Data, APP_NAME)
            .unwrap_or_else(|_| paths::home_dir().join(".local/share/nfua/eventviewer"))
            .join("exports"),
        paths::runtime_dir(),
    ];
    if in_test_harness() || cfg!(test) {
        roots.push(env::temp_dir());
    }
    roots
}

fn resolve_safe_ipc_output_path(
    raw: &str,
    allowed_roots: &[PathBuf],
    allowed_exts: &[&str],
) -> Result<PathBuf, String> {
    use std::path::Component;

    let s = raw.trim();
    if s.is_empty() || s.chars().any(char::is_control) {
        return Err("invalid_path".into());
    }
    let p = PathBuf::from(s);
    if !p.is_absolute()
        || p.components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("path_outside_allowed_dir".into());
    }
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !allowed_exts.iter().any(|&a| a == ext) {
        return Err("unsupported_extension".into());
    }
    let fname = p
        .file_name()
        .filter(|f| !f.is_empty())
        .ok_or_else(|| "invalid_filename".to_string())?;
    let parent = p.parent().ok_or_else(|| "invalid_parent".to_string())?;

    // Check symlink-resolved parent against canonicalized allowed roots (create exports dir if needed).
    let canon_roots: Vec<PathBuf> = allowed_roots
        .iter()
        .filter_map(|r| {
            if !r.exists() && r.ends_with("exports") {
                let _ = std::fs::create_dir_all(r);
            }
            std::fs::canonicalize(r).ok()
        })
        .collect();
    if !parent.exists() {
        if let Some(exp) = allowed_roots.first() {
            if p.starts_with(exp) {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
    }
    let canon_parent = std::fs::canonicalize(parent).map_err(|_| "parent_not_found".to_string())?;
    if !canon_roots.iter().any(|r| canon_parent.starts_with(r)) {
        return Err("path_outside_allowed_dir".into());
    }
    let target = canon_parent.join(fname);
    if std::fs::symlink_metadata(&target).is_ok() {
        return Err("target_already_exists".into());
    }
    Ok(target)
}

fn save_shot_exclusive(surf: &ShmSurface, dst: &Path) -> Result<(), String> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    let parent = dst.parent().ok_or_else(|| "invalid_parent".to_string())?;
    let tmp = parent.join(format!(
        ".nfua-ev-shot-{}-{}.png",
        std::process::id(),
        journal::now_usec()
    ));
    let _guard = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    drop(_guard);
    if let Err(e) = surf.save_png(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let link_res = std::fs::hard_link(&tmp, dst);
    let _ = std::fs::remove_file(&tmp);
    link_res.map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
fn handle_ipc_line(
    line: &str,
    conn: &RustConnection,
    win: Window,
    gc: u32,
    depth: u8,
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    loader: &mut Option<LogLoader>,
    should_quit: &mut bool,
    need_paint: &mut bool,
) -> String {
    let trimmed = line.trim();
    if trimmed == "PING" {
        return "PONG".into();
    }
    if trimmed == "QUIT" {
        *should_quit = true;
        return "OK".into();
    }
    if trimmed == "STATUS" {
        return json!({
            "app": SERVER_APP,
            "painted": surf.width() > 0 && surf.height() > 0,
            "log": state.selected_tree_key,
            "total_events": state.store.events.len(),
            "visible_events": state.view_rows.len(),
            "selected_row": state.selected_view_row,
            "details_tab": if state.details_tab == DetailsTab::Details { "details" } else { "general" },
            "details_view": if state.details_view == DetailsView::Text { "text" } else { "friendly" },
            "filter_active": state.filter.is_active(),
            "search": state.filter.search,
            "levels": state.filter.levels,
            "theme": if state.light { "light" } else { "dark" },
            "theme_pref": state.theme_pref.as_str(),
            "ui_style": state.ui_style.as_str(),
            "width": state.width,
            "height": state.height,
            "scale": state.scale,
            "history_done": state.store.history_done,
            "embedded": state.embedded,
        })
        .to_string();
    }
    if let Some(key) = trimmed.strip_prefix("LOG ") {
        open_log_key(state, loader, key.trim(), true, false);
        *need_paint = true;
        return "OK".into();
    }
    if let Some(q) = trimmed.strip_prefix("SEARCH ") {
        state.filter.search = q.to_string();
        state.search_cursor = state.filter.search.chars().count();
        state.recompute_view();
        *need_paint = true;
        return format!("OK {}", state.view_rows.len());
    }
    if trimmed == "SEARCH" {
        state.filter.search.clear();
        state.search_cursor = 0;
        state.recompute_view();
        *need_paint = true;
        return format!("OK {}", state.view_rows.len());
    }
    if let Some(lv) = trimmed.strip_prefix("LEVELS ") {
        let lvls: Vec<u8> = lv
            .split(',')
            .filter_map(|p| p.trim().parse::<u8>().ok())
            .filter(|&l| (1..=4).contains(&l))
            .collect();
        state.filter.set_only_levels(&lvls);
        state.recompute_view();
        *need_paint = true;
        return format!("OK {}", state.view_rows.len());
    }
    if let Some(tr) = trimmed.strip_prefix("TIME ") {
        state.filter.time_range = match tr.trim() {
            "1h" => TimeRange::LastHour,
            "12h" => TimeRange::Last12Hours,
            "24h" => TimeRange::Last24Hours,
            "7d" => TimeRange::Last7Days,
            "30d" => TimeRange::Last30Days,
            _ => TimeRange::AnyTime,
        };
        state.recompute_view();
        *need_paint = true;
        return format!("OK {}", state.view_rows.len());
    }
    if let Some(r_s) = trimmed.strip_prefix("SELECT ") {
        if let Ok(r) = r_s.trim().parse::<usize>() {
            if r < state.view_rows.len() {
                state.selected_view_row = Some(r);
                state.ensure_selected_visible();
                *need_paint = true;
                return "OK".into();
            }
        }
        return "ERR out_of_range".into();
    }
    if let Some(tb) = trimmed.strip_prefix("TAB ") {
        state.details_tab = if tb.trim().eq_ignore_ascii_case("details") {
            DetailsTab::Details
        } else {
            DetailsTab::General
        };
        *need_paint = true;
        return "OK".into();
    }
    if let Some(dv) = trimmed.strip_prefix("DVIEW ") {
        state.details_view = if dv.trim().eq_ignore_ascii_case("text") {
            DetailsView::Text
        } else {
            DetailsView::Friendly
        };
        *need_paint = true;
        return "OK".into();
    }
    if let Some(rest) = trimmed.strip_prefix("SORT ") {
        let mut parts = rest.split_whitespace();
        let col = parts.next().and_then(|s| s.parse::<usize>().ok()).unwrap_or(1);
        let desc = parts.next().map(|s| s != "asc").unwrap_or(true);
        state.sort_col = SortCol::from_index(col);
        state.sort_desc = desc;
        state.recompute_view();
        *need_paint = true;
        return "OK".into();
    }
    if trimmed == "COPY" {
        if let Some(idx) = state.current_event_idx() {
            let name = state
                .current_spec()
                .map(|s| s.name.clone())
                .unwrap_or_else(|| "System".into());
            let kind = state
                .current_spec()
                .map(|s| s.kind)
                .unwrap_or(LogKind::System);
            let txt = state.store.format_details_text(idx, &name, kind);
            clip.set_text(conn, win, txt);
            state.set_status(i18n::tr("Copied event details to clipboard."));
            *need_paint = true;
            return "OK".into();
        }
        return "ERR no_selection".into();
    }
    if let Some(p_str) = trimmed.strip_prefix("EXPORT ") {
        if paths::in_automation() && !in_test_harness() {
            return "ERR refused_in_automation".into();
        }
        let roots = ipc_allowed_export_roots();
        let p = match resolve_safe_ipc_output_path(
            p_str,
            &roots,
            &["csv", "txt", "tsv", "json", "jsonl"],
        ) {
            Ok(p) => p,
            Err(e) => return format!("ERR {e}"),
        };
        let is_txt = p
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| e.eq_ignore_ascii_case("txt"))
            .unwrap_or(false);
        return match journal::export_events_exclusive(&state.store, &state.view_rows, &p, is_txt) {
            Ok(n) => {
                state.set_status(format!("Saved {n} events to {}", p.display()));
                *need_paint = true;
                format!("OK {n}")
            }
            Err(e) => format!("ERR {e}"),
        };
    }
    if let Some(th) = trimmed.strip_prefix("THEME ") {
        let arg = th.trim().to_ascii_lowercase();
        let pref = if arg == "toggle" {
            if state.light {
                ThemePref::Dark
            } else {
                ThemePref::Light
            }
        } else {
            match arg.as_str() {
                "auto" | "follow" | "system" => ThemePref::Auto,
                "dark" => ThemePref::Dark,
                "light" => ThemePref::Light,
                _ => return "ERR invalid_theme".into(),
            }
        };
        state.set_theme_pref(pref);
        if !state.embedded {
            let _ = cli_hooks::save_viewer_theme_pref(pref.as_str());
        }
        *need_paint = true;
        return format!("OK {}", if state.light { "light" } else { "dark" });
    }
    if let Some(p_str) = trimmed.strip_prefix("SHOT ") {
        if !in_test_harness() && !cfg!(test) {
            return "ERR disabled_outside_test_mode".into();
        }
        if paths::in_automation() && !in_test_harness() {
            return "ERR refused_in_automation".into();
        }
        let shot_roots = [env::temp_dir(), paths::runtime_dir()];
        let dst = match resolve_safe_ipc_output_path(p_str, &shot_roots, &["png"]) {
            Ok(p) => p,
            Err(e) => return format!("ERR {e}"),
        };
        ui::render_app(state, surf, text);
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
        return match save_shot_exclusive(surf, &dst) {
            Ok(()) => "OK".into(),
            Err(e) => format!("ERR {e}"),
        };
    }
    "ERR unknown".into()
}

fn run_gui(opts: LaunchOpts) -> Result<(), String> {
    i18n::reload_active_locale();
    install_signal_handlers();

    let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("X11 connect: {e}"))?;
    let embedded = opts.embed_into.is_some();
    let geom_store = WindowGeomStore::for_app(APP_NAME).ok();
    let fallback_scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let place_hint = if !embedded {
        geom_store
            .as_ref()
            .and_then(|st| st.load("main", fallback_scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2))
    } else {
        None
    };
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);
    let th = theme::current_theme();
    let light = th.mode(ThemeTarget::Apps) == ThemeMode::Light;
    let mut text = TextEngine::new(None).ok_or_else(|| "TextEngine init failed".to_string())?;
    text.set_mode(TextMode::from(th.font_smoothing));
    let mut icons_loader = IconLoader::new();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = ClipboardManager::new(&conn)?;
    let pkeys = PhysicalKeys::from_connection(&conn);
    typing::enable_group_reporting(&conn);

    let (init_x, init_y, init_w, init_h) = if let Some(host_xid) = opts.embed_into {
        let geom = conn
            .get_geometry(host_xid)
            .map_err(|e| format!("embed host geometry: {e}"))?
            .reply()
            .map_err(|e| format!("embed host invalid XID {host_xid}: {e}"))?;
        (0, 0, (geom.width as u32).max(320), (geom.height as u32).max(240))
    } else {
        let def_w = (1400.0 * scale).round() as u32;
        let def_h = (860.0 * scale).round() as u32;
        let g = geom_store
            .as_ref()
            .and_then(|st| st.load("main", scale))
            .unwrap_or_else(|| SavedGeom::new(100, 80, def_w, def_h, false, scale));
        let min_w = (680.0 * scale).round() as u32;
        let min_h = (420.0 * scale).round() as u32;
        window_geom::clamp_to_workarea(&conn, screen_num, g.x, g.y, g.w, g.h, min_w, min_h)
    };

    let min_w = if embedded { 200 } else { (680.0 * scale).round() as u32 };
    let min_h = if embedded { 160 } else { (420.0 * scale).round() as u32 };
    let win = window_geom::create_zero_flicker_window(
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
    )?;
    window_geom::set_window_title(&conn, win.window, i18n::tr("Event Viewer"));
    window_geom::set_wm_class(&conn, win.window, "nfua-eventviewer", "nfua-eventviewer");
    let mut win_scale = WindowScale::attach(&conn, win.root, win.window, scale);

    if let Some(host_xid) = opts.embed_into {
        conn.reparent_window(win.window, host_xid, 0, 0)
            .map_err(|e| format!("reparent_window: {e}"))?;
        let _ = conn.flush();
        // Computer Management handshake: upgrade from plain XEmbed to the embed protocol.
        nfua_common_rs::cli::announce_embed(win.window, "nfua-eventviewer", Default::default());
    }

    let mut state = AppState::new(embedded, init_w, init_h, scale, light, th.accent.clone());
    load_viewer_prefs(&mut state);
    // Reload persisted custom views from ~/.config/nfua/eventviewer/custom-views.json
    let persisted_views = journal::load_custom_views();
    if !persisted_views.is_empty() {
        for (ckey, cname, cspec, cflt) in persisted_views {
            state.specs.insert(ckey.clone(), cspec.clone());
            state.custom_views.push((ckey, cname, cspec, cflt));
        }
        state.expanded.insert("folder:custom".into());
        state.rebuild_tree(&Default::default());
    }
    if let Some(ref ov) = opts.theme_override {
        state.set_theme_pref(ThemePref::parse(ov));
    }

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, init_w, init_h);

    // Paint initial frame BEFORE mapping window (zero white/black flash!)
    let start_key = opts.start_log.clone().unwrap_or_else(|| "system".into());
    let valid_start = if state.specs.contains_key(&start_key) {
        start_key
    } else {
        "system".into()
    };
    if !opts.levels.is_empty() {
        state.filter.set_only_levels(&opts.levels);
    }
    if let Some(s) = opts.since_usec {
        state.filter.time_range = TimeRange::CustomSince(s);
    }

    let mut loader: Option<LogLoader> = None;
    open_log_key(&mut state, &mut loader, &valid_start, false, true);

    ui::render_app(&mut state, &mut surf, &mut text);
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    // Background units + boots discovery (never blocks startup!)
    let (units_tx, units_rx) = mpsc::channel::<UnitGroups>();
    let (boots_tx, boots_rx) = mpsc::channel::<Vec<BootInfo>>();
    thread::spawn(move || {
        let _ = units_tx.send(journal::load_unit_groups());
    });
    thread::spawn(move || {
        let _ = boots_tx.send(journal::list_boots());
    });

    // Optional Unix domain control socket for tests & A/B benchmarks
    let sock_path = ipc::socket_path(SERVER_APP, true);
    let mut server = LineServer::bind(&sock_path).ok().flatten();

    let mut theme_sig = config::signature(&theme::theme_file());
    let mut fonts_sig = config::signature(&theme::fonts_file());
    let mut last_cfg_poll = Instant::now();
    let mut last_host_check = Instant::now();
    let mut last_stream_paint = Instant::now();
    let mut stream_dirty = false;
    let mut should_quit = false;
    let mut shot_pending = opts.shot_path;

    let autoclose_ms: Option<u64> = env::var("EVENTVIEWER_AUTOCLOSE_MS")
        .ok()
        .and_then(|s| s.parse().ok());
    let started_at = Instant::now();

    while !should_quit && !SIG_QUIT.load(Ordering::Relaxed) {
        if let Some(ms) = autoclose_ms {
            if started_at.elapsed().as_millis() as u64 >= ms {
                break;
            }
        }

        let mut need_paint = false;

        // 1. Drain background log loader batches & live journal tailer entries
        if let Some(ref ld) = loader {
            let mut got_any = false;
            for _ in 0..32 {
                match ld.rx.try_recv() {
                    Ok(LoaderMsg::Batch(batch)) => {
                        for ev in batch {
                            state.store.push_raw(ev);
                        }
                        got_any = true;
                    }
                    Ok(LoaderMsg::Live(ev)) => {
                        state.store.push_raw(*ev);
                        got_any = true;
                    }
                    Ok(LoaderMsg::Done) => {
                        state.store.history_done = true;
                        shm_surface::trim_heap();
                        got_any = true;
                        break;
                    }
                    Ok(LoaderMsg::Error(e)) => {
                        state.store.error = Some(e);
                        state.store.history_done = true;
                        got_any = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
            if got_any {
                if state.is_log_selected() {
                    state.recompute_view();
                } else {
                    state.rebuild_summary();
                }
                if state.store.history_done || last_stream_paint.elapsed() >= Duration::from_millis(40)
                {
                    need_paint = true;
                    stream_dirty = false;
                    last_stream_paint = Instant::now();
                } else {
                    stream_dirty = true;
                }
            }
        }
        if stream_dirty && last_stream_paint.elapsed() >= Duration::from_millis(50) {
            need_paint = true;
            stream_dirty = false;
            last_stream_paint = Instant::now();
        }

        // 2. Drain background units / boots results
        if let Ok(groups) = units_rx.try_recv() {
            if !groups.is_empty() {
                state.rebuild_tree(&groups);
                need_paint = true;
            }
        }
        if let Ok(boots) = boots_rx.try_recv() {
            state.boots = boots;
        }

        // 3. Handle deterministic `--shot` once initial history is done (or 2s fallback)
        if shot_pending.is_some()
            && (state.store.history_done || started_at.elapsed() >= Duration::from_secs(2))
        {
            if let Some(p) = shot_pending.take() {
                ui::render_app(&mut state, &mut surf, &mut text);
                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                let _ = conn.flush();
                let _ = surf.save_png(&p);
                break;
            }
        }

        // 4. Poll live theme.json / fonts.json changes
        if last_cfg_poll.elapsed() >= CFG_POLL_EVERY {
            last_cfg_poll = Instant::now();
            let ns = config::signature(&theme::theme_file());
            let fs = config::signature(&theme::fonts_file());
            let next_style = theme::effective_ui_style(APP_NAME);
            if ns != theme_sig || fs != fonts_sig || next_style != state.ui_style {
                theme_sig = ns;
                fonts_sig = fs;
                let cur = theme::current_theme();
                state.system_light = cur.mode(ThemeTarget::Apps) == ThemeMode::Light;
                state.light = state.theme_pref.resolve_light(state.system_light);
                state.ui_style = next_style;
                state.accent_hex = cur.accent.clone();
                text.set_mode(TextMode::from(cur.font_smoothing));
                need_paint = true;
            }
        }

        // 5. Embedded host health check (quit cleanly if host window disappears)
        if let Some(host_xid) = opts.embed_into {
            if last_host_check.elapsed() >= HOST_CHECK_EVERY {
                last_host_check = Instant::now();
                if let Ok(cookie) = conn.get_geometry(host_xid) {
                    match cookie.reply() {
                        Ok(g) => {
                            let hw = (g.width as u32).max(200);
                            let hh = (g.height as u32).max(160);
                            if hw != state.width || hh != state.height {
                                let _ = conn.configure_window(
                                    win.window,
                                    &ConfigureWindowAux::new().width(hw).height(hh),
                                );
                                state.width = hw;
                                state.height = hh;
                                surf.ensure_size(&conn, hw, hh);
                                need_paint = true;
                            }
                        }
                        Err(_) => {
                            break;
                        }
                    }
                }
            }
        }

        // 5b. Clear an expired status bar message once (no per-tick repaint)
        if state.expire_status_msg() {
            need_paint = true;
        }

        // 6. Poll Unix domain IPC commands
        if let Some(ref mut srv) = server {
            srv.poll_once(|line, _pid| {
                Some(handle_ipc_line(
                    line,
                    &conn,
                    win.window,
                    win.gc,
                    win.depth,
                    &mut state,
                    &mut surf,
                    &mut text,
                    &mut clip,
                    &mut loader,
                    &mut should_quit,
                    &mut need_paint,
                ))
            });
        }

        // 7. Drain all pending X11 events (coalescing MotionNotify to avoid drag lag!)
        let mut last_motion: Option<(i32, i32)> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
                scale = ch.new;
                state.scale = scale;
                icons_loader.clear();
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                if !embedded {
                    let min_w = (680.0 * scale).round() as u32;
                    let min_h = (420.0 * scale).round() as u32;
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
                }
                state.tree_scroll = ((state.tree_scroll as f32) * ratio).round().max(0.0) as i32;
                state.table_scroll = ((state.table_scroll as f32) * ratio).round().max(0.0) as i32;
                state.msg_scroll = ((state.msg_scroll as f32) * ratio).round().max(0.0) as i32;
                state.details_scroll =
                    ((state.details_scroll as f32) * ratio).round().max(0.0) as i32;
                state.clamp_table_scroll();
                state.drag = None;
                state.hover = None;
                need_paint = true;
            }
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    if e.count == 0 {
                        need_paint = true;
                    }
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    let nw = (e.width as u32).max(1);
                    let nh = (e.height as u32).max(1);
                    if nw != state.width || nh != state.height {
                        state.width = nw;
                        state.height = nh;
                        surf.ensure_size(&conn, nw, nh);
                        need_paint = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        should_quit = true;
                        break;
                    }
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(ev_clr) => {
                    clip.handle_selection_clear(&ev_clr);
                }
                Event::LeaveNotify(_) => {
                    if state.hover.is_some() {
                        state.hover = None;
                        cursors.set(&conn, win.window, CursorKind::Arrow);
                        need_paint = true;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    last_motion = Some((m.event_x as i32, m.event_y as i32));
                }
                Event::ButtonPress(b) if b.event == win.window => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);

                    // Mouse wheel (buttons 4 = up, 5 = down): direct per-event scroll for smooth 3x scrolling
                    if b.detail == 4 || b.detail == 5 {
                        let step = if b.detail == 4 { -1 } else { 1 };
                        if state.tree_rect.contains(mx, my) {
                            state.tree_scroll =
                                (state.tree_scroll + step * state.row_h_px() * 2).max(0);
                        } else if state.preview_msg_rect.contains(mx, my)
                            && state.details_tab == DetailsTab::General
                        {
                            state.msg_scroll =
                                (state.msg_scroll + step * state.row_h_px() * 2).max(0);
                        } else if state.details_area_rect.contains(mx, my)
                            && state.details_tab == DetailsTab::Details
                        {
                            state.details_scroll =
                                (state.details_scroll + step * state.row_h_px() * 2).max(0);
                        } else {
                            state.table_scroll =
                                (state.table_scroll + step * state.row_h_px() * 3).max(0);
                            state.clamp_table_scroll();
                        }
                        need_paint = true;
                        continue;
                    }

                    let hit = state.hit_test(mx, my);

                    // Right-click context menus (button 3)
                    if b.detail == 3 {
                        let (rx, ry) = translate_to_root(&conn, win.window, win.root, b.event_x, b.event_y);
                        if let Some(HitTarget::TableRow(vr)) = hit {
                            state.selected_view_row = Some(vr);
                            state.focus = FocusTarget::Table;
                            ui::render_app(&mut state, &mut surf, &mut text);
                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            let _ = conn.flush();
                            let mut items = vec![
                                MenuItem::action("ev_props", i18n::tr("Event Properties")).with_shortcut("Enter"),
                                MenuItem::Separator,
                                MenuItem::action("copy_details", i18n::tr("Copy Details as Text")).with_shortcut("Ctrl+C"),
                                MenuItem::action("copy_message", i18n::tr("Copy Message")),
                                MenuItem::action("save_sel", i18n::tr("Save Selected Events...")),
                            ];
                            if let Some(idx) = state.current_event_idx() {
                                let src = state.store.source(idx).to_string();
                                let eid = state.store.events[idx].eid;
                                let (lbl_all, lbl_eid) = if i18n::current_locale() == "en" {
                                    (
                                        format!("All events from {src}"),
                                        format!("Event {eid} from {src}"),
                                    )
                                } else {
                                    (
                                        format!("{}: {src}", i18n::tr("All")),
                                        format!("{} {eid}: {src}", i18n::tr("Event")),
                                    )
                                };
                                items.push(MenuItem::submenu(
                                    i18n::tr("Ignore in tray notifications"),
                                    vec![
                                        MenuItem::action(format!("ignore_all:{src}"), lbl_all),
                                        MenuItem::action(format!("ignore_eid:{eid}:{src}"), lbl_eid),
                                    ],
                                ));
                            }
                            items.push(MenuItem::Separator);
                            items.push(MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"));
                            let picked = {
                                let mut rp = || {
                                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                    let _ = conn.flush();
                                };
                                show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut icons_loader,
                                    &items,
                                    rx,
                                    ry,
                                    state.scale,
                                    None,
                                    Some(state.light),
                                    Some(&mut rp),
                                )
                            };
                            if let Some(cmd) = picked {
                                execute_command(
                                    &cmd,
                                    &conn,
                                    screen_num,
                                    win.window,
                                    win.gc,
                                    win.depth,
                                    &mut state,
                                    &mut surf,
                                    &mut text,
                                    &mut clip,
                                    &mut loader,
                                    &mut should_quit,
                                );
                            }
                            need_paint = true;
                        } else if let Some(HitTarget::TreeRow(k)) = hit {
                            open_log_key(&mut state, &mut loader, &k, true, false);
                            ui::render_app(&mut state, &mut surf, &mut text);
                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            let _ = conn.flush();
                            let is_log = state.is_log_selected();
                            let has_flt = is_log && state.filter.is_active();
                            let mut items = vec![MenuItem::action("open_saved", i18n::tr("Open Saved Log..."))];
                            if is_log {
                                items.push(MenuItem::action("custom_view", i18n::tr("Create Custom View...")));
                                if k.starts_with("custom:") {
                                    items.push(MenuItem::action(
                                        "delete_custom_view",
                                        i18n::tr("Delete Custom View"),
                                    ));
                                }
                                items.push(MenuItem::action("filter", i18n::tr("Filter Current Log...")).with_shortcut("Ctrl+L"));
                                items.push(MenuItem::action("clear_filter", i18n::tr("Clear Filter")).with_enabled(has_flt));
                                items.push(MenuItem::action("log_props", i18n::tr("Properties")).with_shortcut("Alt+Enter"));
                                items.push(MenuItem::action("find", i18n::tr("Find...")).with_shortcut("Ctrl+F"));
                                items.push(MenuItem::action("save_all", i18n::tr("Save All Events As...")).with_shortcut("Ctrl+S"));
                            }
                            items.push(MenuItem::Separator);
                            items.push(MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"));
                            let picked = {
                                let mut rp = || {
                                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                    let _ = conn.flush();
                                };
                                show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut icons_loader,
                                    &items,
                                    rx,
                                    ry,
                                    state.scale,
                                    None,
                                    Some(state.light),
                                    Some(&mut rp),
                                )
                            };
                            if let Some(cmd) = picked {
                                execute_command(
                                    &cmd,
                                    &conn,
                                    screen_num,
                                    win.window,
                                    win.gc,
                                    win.depth,
                                    &mut state,
                                    &mut surf,
                                    &mut text,
                                    &mut clip,
                                    &mut loader,
                                    &mut should_quit,
                                );
                            }
                            need_paint = true;
                        }
                        continue;
                    }

                    if b.detail != 1 {
                        continue;
                    }

                    match hit {
                        Some(HitTarget::Menubar(idx)) => {
                            open_menubar_cascade(
                                idx,
                                &conn,
                                screen_num,
                                win.window,
                                win.root,
                                win.gc,
                                win.depth,
                                &mut state,
                                &mut surf,
                                &mut text,
                                &mut icons_loader,
                                &mut clip,
                                &mut loader,
                                &mut should_quit,
                            );
                            need_paint = true;
                        }
                        Some(HitTarget::ToolbarBtn(id)) => {
                            match id {
                                "back" => {
                                    if state.hpos > 0 {
                                        state.hpos -= 1;
                                        let k = state.history[state.hpos].clone();
                                        open_log_key(&mut state, &mut loader, &k, false, false);
                                    }
                                }
                                "fwd" => {
                                    if state.hpos + 1 < state.history.len() {
                                        state.hpos += 1;
                                        let k = state.history[state.hpos].clone();
                                        open_log_key(&mut state, &mut loader, &k, false, false);
                                    }
                                }
                                "tree" => state.show_tree = !state.show_tree,
                                "actions" => state.show_actions = !state.show_actions,
                                other => execute_command(
                                    other,
                                    &conn,
                                    screen_num,
                                    win.window,
                                    win.gc,
                                    win.depth,
                                    &mut state,
                                    &mut surf,
                                    &mut text,
                                    &mut clip,
                                    &mut loader,
                                    &mut should_quit,
                                ),
                            }
                            need_paint = true;
                        }
                        Some(HitTarget::SevAll) => {
                            state.filter.levels = [true, true, true, true];
                            state.recompute_view();
                            need_paint = true;
                        }
                        Some(HitTarget::SevToggle(lvl)) => {
                            state.filter.toggle_level(lvl);
                            state.recompute_view();
                            need_paint = true;
                        }
                        Some(HitTarget::ClearFilter) => {
                            execute_command(
                                "clear_filter",
                                &conn,
                                screen_num,
                                win.window,
                                win.gc,
                                win.depth,
                                &mut state,
                                &mut surf,
                                &mut text,
                                &mut clip,
                                &mut loader,
                                &mut should_quit,
                            );
                            need_paint = true;
                        }
                        Some(HitTarget::TimeDropdown) => {
                            let tr = state.time_btn_rect;
                            let (ax, ay) = translate_to_root(
                                &conn,
                                win.window,
                                win.root,
                                tr.x as i16,
                                (tr.y + tr.h) as i16,
                            );
                            let presets = [
                                ("time:any", i18n::tr("Any time"), TimeRange::AnyTime),
                                ("time:1h", i18n::tr("Last hour"), TimeRange::LastHour),
                                ("time:12h", i18n::tr("Last 12 hours"), TimeRange::Last12Hours),
                                ("time:24h", i18n::tr("Last 24 hours"), TimeRange::Last24Hours),
                                ("time:7d", i18n::tr("Last 7 days"), TimeRange::Last7Days),
                                ("time:30d", i18n::tr("Last 30 days"), TimeRange::Last30Days),
                            ];
                            let items: Vec<MenuItem> = presets
                                .iter()
                                .map(|&(id, lbl, val)| {
                                    MenuItem::action(id, lbl).with_mark(
                                        if state.filter.time_range == val {
                                            MenuMark::Radio
                                        } else {
                                            MenuMark::None
                                        },
                                    )
                                })
                                .collect();
                            let picked = {
                                let mut rp = || {
                                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                    let _ = conn.flush();
                                };
                                show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut icons_loader,
                                    &items,
                                    ax,
                                    ay,
                                    state.scale,
                                    None,
                                    Some(state.light),
                                    Some(&mut rp),
                                )
                            };
                            if let Some(cmd) = picked {
                                execute_command(
                                    &cmd,
                                    &conn,
                                    screen_num,
                                    win.window,
                                    win.gc,
                                    win.depth,
                                    &mut state,
                                    &mut surf,
                                    &mut text,
                                    &mut clip,
                                    &mut loader,
                                    &mut should_quit,
                                );
                            }
                            need_paint = true;
                        }
                        Some(HitTarget::SearchBox) => {
                            state.focus = FocusTarget::Search;
                            state.search_cursor = state.filter.search.chars().count();
                            need_paint = true;
                        }
                        Some(HitTarget::SearchClear) => {
                            state.filter.search.clear();
                            state.search_cursor = 0;
                            state.recompute_view();
                            need_paint = true;
                        }
                        Some(HitTarget::TreeChevron(k)) => {
                            if state.expanded.contains(&k) {
                                state.expanded.remove(&k);
                            } else {
                                state.expanded.insert(k);
                            }
                            need_paint = true;
                        }
                        Some(HitTarget::TreeRow(k)) => {
                            state.focus = FocusTarget::Tree;
                            if state.selected_tree_key == k {
                                if let Some(n) = state.tree_nodes.iter().find(|n| n.key == k) {
                                    if n.kind != TreeNodeKind::Log {
                                        if state.expanded.contains(&k) {
                                            state.expanded.remove(&k);
                                        } else {
                                            state.expanded.insert(k.clone());
                                        }
                                    }
                                }
                            } else {
                                open_log_key(&mut state, &mut loader, &k, true, false);
                            }
                            need_paint = true;
                        }
                        Some(HitTarget::SplitLeft) => {
                            state.drag = Some(DragKind::SplitLeft);
                        }
                        Some(HitTarget::SplitRight) => {
                            state.drag = Some(DragKind::SplitRight);
                        }
                        Some(HitTarget::SplitPreview) => {
                            state.drag = Some(DragKind::SplitPreview);
                        }
                        Some(HitTarget::ColDivider(col)) => {
                            state.drag = Some(DragKind::ColResize {
                                col,
                                start_x: mx,
                                orig_w: state.col_widths[col],
                            });
                        }
                        Some(HitTarget::ColHeader(col)) => {
                            state.click_sort_column(SortCol::from_index(col));
                            need_paint = true;
                        }
                        Some(HitTarget::TableRow(vr)) => {
                            state.focus = FocusTarget::Table;
                            let is_dbl = state
                                .last_click_row
                                .map(|(prev_r, at)| {
                                    prev_r == vr && at.elapsed() < Duration::from_millis(420)
                                })
                                .unwrap_or(false);
                            state.selected_view_row = Some(vr);
                            state.msg_scroll = 0;
                            state.details_scroll = 0;
                            state.last_click_row = Some((vr, Instant::now()));
                            if is_dbl {
                                execute_command(
                                    "ev_props",
                                    &conn,
                                    screen_num,
                                    win.window,
                                    win.gc,
                                    win.depth,
                                    &mut state,
                                    &mut surf,
                                    &mut text,
                                    &mut clip,
                                    &mut loader,
                                    &mut should_quit,
                                );
                            }
                            need_paint = true;
                        }
                        Some(HitTarget::PreviewMsgScrollbar) => {
                            if let Some(sb) = state.msg_vscroll {
                                if let Some((grab, jump)) = sb.on_press(mx, my) {
                                    if let Some(ns) = jump {
                                        state.msg_scroll = ns;
                                    }
                                    state.drag = Some(DragKind::PreviewMsgScroll { grab_off_y: grab });
                                    need_paint = true;
                                }
                            }
                        }
                        Some(HitTarget::DetailsScrollbar) => {
                            if let Some(sb) = state.details_vscroll {
                                if let Some((grab, jump)) = sb.on_press(mx, my) {
                                    if let Some(ns) = jump {
                                        state.details_scroll = ns;
                                    }
                                    state.drag = Some(DragKind::DetailsScroll { grab_off_y: grab });
                                    need_paint = true;
                                }
                            }
                        }
                        Some(HitTarget::TableScrollbar) => {
                            let tr = state.table_thumb_rect;
                            if my >= tr.y && my < tr.y + tr.h {
                                state.drag = Some(DragKind::TableScroll {
                                    grab_off_y: my - tr.y,
                                });
                            } else if state.table_track_rect.h > 0 {
                                let travel = (state.table_track_rect.h - tr.h).max(1);
                                let grab = tr.h / 2;
                                let pos = (my - grab - state.table_track_rect.y).clamp(0, travel);
                                let frac = pos as f64 / travel as f64;
                                let total_h = (state.view_rows.len() as i32)
                                    .saturating_mul(state.row_h_px());
                                let max_s = (total_h - state.table_rect.h).max(0);
                                state.table_scroll = (frac * max_s as f64).round() as i32;
                                state.clamp_table_scroll();
                                state.drag = Some(DragKind::TableScroll { grab_off_y: grab });
                                need_paint = true;
                            }
                        }
                        Some(HitTarget::SummaryRow(idx)) => {
                            let target = state
                                .summary_rows
                                .get(idx)
                                .and_then(|r| r.target_key.clone());
                            if state.summary_selected == Some(idx) {
                                if let Some(k) = target {
                                    open_log_key(&mut state, &mut loader, &k, true, false);
                                }
                            } else {
                                state.summary_selected = Some(idx);
                            }
                            need_paint = true;
                        }
                        Some(HitTarget::PreviewCopy) => {
                            execute_command(
                                "copy_details",
                                &conn,
                                screen_num,
                                win.window,
                                win.gc,
                                win.depth,
                                &mut state,
                                &mut surf,
                                &mut text,
                                &mut clip,
                                &mut loader,
                                &mut should_quit,
                            );
                            need_paint = true;
                        }
                        Some(HitTarget::PreviewClose) => {
                            state.show_preview = false;
                            need_paint = true;
                        }
                        Some(HitTarget::PreviewTab(tab)) => {
                            state.details_tab = tab;
                            state.details_scroll = 0;
                            need_paint = true;
                        }
                        Some(HitTarget::DetailsRadio(dv)) => {
                            state.details_view = dv;
                            state.details_scroll = 0;
                            need_paint = true;
                        }
                        Some(HitTarget::DetailsSectionToggle(is_data)) => {
                            if is_data {
                                state.details_expand_data = !state.details_expand_data;
                            } else {
                                state.details_expand_sys = !state.details_expand_sys;
                            }
                            need_paint = true;
                        }
                        Some(HitTarget::ActionSection(title)) => {
                            if state.collapsed_actions.contains(&title) {
                                state.collapsed_actions.remove(&title);
                            } else {
                                state.collapsed_actions.insert(title);
                            }
                            need_paint = true;
                        }
                        Some(HitTarget::ActionItem(key)) => {
                            let anchor = state
                                .action_item_rects
                                .get(&key)
                                .copied()
                                .unwrap_or(Rect::new(mx, my, 10, 20));
                            let (ax, ay) = translate_to_root(
                                &conn,
                                win.window,
                                win.root,
                                (anchor.x + 24) as i16,
                                (anchor.y + anchor.h) as i16,
                            );
                            match key.as_str() {
                                "boot" => {
                                    let mut items = vec![MenuItem::action("boot:all", i18n::tr("All boots"))
                                        .with_mark(if state.active_boot.is_none() {
                                            MenuMark::Radio
                                        } else {
                                            MenuMark::None
                                        })];
                                    for b in state.boots.iter().take(20) {
                                        let ch = state
                                            .active_boot
                                            .as_ref()
                                            .map(|(cur, _)| cur == &b.boot_id)
                                            .unwrap_or(false);
                                        items.push(
                                            MenuItem::action(
                                                format!("boot:{}", b.boot_id),
                                                ui::boot_label_ui(b),
                                            )
                                            .with_mark(if ch {
                                                MenuMark::Radio
                                            } else {
                                                MenuMark::None
                                            }),
                                        );
                                    }
                                    let picked = {
                                        let mut rp = || {
                                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                            let _ = conn.flush();
                                        };
                                        show_context_menu_with_expose(
                                            &conn, screen_num, &mut text, &mut icons_loader, &items,
                                            ax, ay, state.scale, None, Some(state.light), Some(&mut rp),
                                        )
                                    };
                                    if let Some(cmd) = picked {
                                        execute_command(
                                            &cmd, &conn, screen_num, win.window, win.gc, win.depth,
                                            &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                                            &mut should_quit,
                                        );
                                    }
                                }
                                "view" => {
                                    let items = build_menubar_items(&state, 2);
                                    let picked = {
                                        let mut rp = || {
                                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                            let _ = conn.flush();
                                        };
                                        show_context_menu_with_expose(
                                            &conn, screen_num, &mut text, &mut icons_loader, &items,
                                            ax, ay, state.scale, None, Some(state.light), Some(&mut rp),
                                        )
                                    };
                                    if let Some(cmd) = picked {
                                        execute_command(
                                            &cmd, &conn, screen_num, win.window, win.gc, win.depth,
                                            &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                                            &mut should_quit,
                                        );
                                    }
                                }
                                "help" => {
                                    let items = vec![MenuItem::action("about", i18n::tr("About Event Viewer..."))
                                        .with_shortcut("F1")];
                                    let picked = {
                                        let mut rp = || {
                                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                            let _ = conn.flush();
                                        };
                                        show_context_menu_with_expose(
                                            &conn, screen_num, &mut text, &mut icons_loader, &items,
                                            ax, ay, state.scale, None, Some(state.light), Some(&mut rp),
                                        )
                                    };
                                    if let Some(cmd) = picked {
                                        execute_command(
                                            &cmd, &conn, screen_num, win.window, win.gc, win.depth,
                                            &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                                            &mut should_quit,
                                        );
                                    }
                                }
                                "copy" => {
                                    let items = vec![
                                        MenuItem::action("copy_details", i18n::tr("Copy Details as Text"))
                                            .with_shortcut("Ctrl+C"),
                                        MenuItem::action("copy_message", i18n::tr("Copy Message")),
                                    ];
                                    let picked = {
                                        let mut rp = || {
                                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                            let _ = conn.flush();
                                        };
                                        show_context_menu_with_expose(
                                            &conn, screen_num, &mut text, &mut icons_loader, &items,
                                            ax, ay, state.scale, None, Some(state.light), Some(&mut rp),
                                        )
                                    };
                                    if let Some(cmd) = picked {
                                        execute_command(
                                            &cmd, &conn, screen_num, win.window, win.gc, win.depth,
                                            &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                                            &mut should_quit,
                                        );
                                    }
                                }
                                other => {
                                    execute_command(
                                        other, &conn, screen_num, win.window, win.gc, win.depth,
                                        &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                                        &mut should_quit,
                                    );
                                }
                            }
                            need_paint = true;
                        }
                        _ => {}
                    }
                }
                Event::ButtonRelease(b) if b.event == win.window && b.detail == 1 => {
                    if state.drag.is_some() {
                        state.drag = None;
                        need_paint = true;
                    }
                }
                Event::KeyPress(k) if k.event == win.window => {
                    let mods = u16::from(k.state);
                    let ctrl = (mods & u16::from(KeyButMask::CONTROL)) != 0;
                    let alt = (mods & u16::from(KeyButMask::MOD1)) != 0;
                    let g0 = pkeys.group0_keysym(k.detail);

                    if g0 == XK_F1 {
                        execute_command(
                            "about", &conn, screen_num, win.window, win.gc, win.depth,
                            &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                            &mut should_quit,
                        );
                        need_paint = true;
                    } else if g0 == XK_F5 {
                        execute_command(
                            "refresh", &conn, screen_num, win.window, win.gc, win.depth,
                            &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                            &mut should_quit,
                        );
                        need_paint = true;
                    } else if g0 == XK_F3 {
                        execute_command(
                            "find_next", &conn, screen_num, win.window, win.gc, win.depth,
                            &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                            &mut should_quit,
                        );
                        need_paint = true;
                    } else if alt && !ctrl {
                        match g0 {
                            XK_LEFT => {
                                if state.hpos > 0 {
                                    state.hpos -= 1;
                                    let key = state.history[state.hpos].clone();
                                    open_log_key(&mut state, &mut loader, &key, false, false);
                                    need_paint = true;
                                }
                            }
                            XK_RIGHT => {
                                if state.hpos + 1 < state.history.len() {
                                    state.hpos += 1;
                                    let key = state.history[state.hpos].clone();
                                    open_log_key(&mut state, &mut loader, &key, false, false);
                                    need_paint = true;
                                }
                            }
                            XK_RETURN | XK_KP_ENTER => {
                                execute_command(
                                    "log_props", &conn, screen_num, win.window, win.gc, win.depth,
                                    &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                                    &mut should_quit,
                                );
                                need_paint = true;
                            }
                            0x66 | 0x46 if !state.embedded => {
                                // Alt+F -> File
                                open_menubar_cascade(
                                    0, &conn, screen_num, win.window, win.root, win.gc, win.depth,
                                    &mut state, &mut surf, &mut text, &mut icons_loader, &mut clip,
                                    &mut loader, &mut should_quit,
                                );
                                need_paint = true;
                            }
                            0x61 | 0x41 if !state.embedded => {
                                // Alt+A -> Action
                                open_menubar_cascade(
                                    1, &conn, screen_num, win.window, win.root, win.gc, win.depth,
                                    &mut state, &mut surf, &mut text, &mut icons_loader, &mut clip,
                                    &mut loader, &mut should_quit,
                                );
                                need_paint = true;
                            }
                            0x76 | 0x56 if !state.embedded => {
                                // Alt+V -> View
                                open_menubar_cascade(
                                    2, &conn, screen_num, win.window, win.root, win.gc, win.depth,
                                    &mut state, &mut surf, &mut text, &mut icons_loader, &mut clip,
                                    &mut loader, &mut should_quit,
                                );
                                need_paint = true;
                            }
                            0x68 | 0x48 if !state.embedded => {
                                // Alt+H -> Help
                                open_menubar_cascade(
                                    3, &conn, screen_num, win.window, win.root, win.gc, win.depth,
                                    &mut state, &mut surf, &mut text, &mut icons_loader, &mut clip,
                                    &mut loader, &mut should_quit,
                                );
                                need_paint = true;
                            }
                            _ => {}
                        }
                    } else if ctrl && !alt {
                        match g0 {
                            0x66 | 0x46 => {
                                // Ctrl+F -> Search box
                                state.focus = FocusTarget::Search;
                                state.search_cursor = state.filter.search.chars().count();
                                need_paint = true;
                            }
                            0x6c | 0x4c => {
                                // Ctrl+L -> Filter Current Log dialog
                                execute_command(
                                    "filter", &conn, screen_num, win.window, win.gc, win.depth,
                                    &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                                    &mut should_quit,
                                );
                                need_paint = true;
                            }
                            0x63 | 0x43 => {
                                // Ctrl+C -> Copy event details
                                execute_command(
                                    "copy_details", &conn, screen_num, win.window, win.gc, win.depth,
                                    &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                                    &mut should_quit,
                                );
                                need_paint = true;
                            }
                            0x73 | 0x53 => {
                                // Ctrl+S -> Save All Events
                                execute_command(
                                    "save_all", &conn, screen_num, win.window, win.gc, win.depth,
                                    &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                                    &mut should_quit,
                                );
                                need_paint = true;
                            }
                            0x71 | 0x51 => {
                                should_quit = true;
                            }
                            _ => {}
                        }
                    } else if state.focus == FocusTarget::Search {
                        if g0 == XK_ESCAPE {
                            if !state.filter.search.is_empty() {
                                state.filter.search.clear();
                                state.search_cursor = 0;
                                state.recompute_view();
                            }
                            state.focus = FocusTarget::Table;
                            need_paint = true;
                        } else if g0 == XK_RETURN || g0 == XK_KP_ENTER {
                            let q = state.filter.search.clone();
                            state.find_next_match(&q, true);
                            need_paint = true;
                        } else if g0 == XK_BACKSPACE {
                            if state.search_cursor > 0 {
                                let mut chars: Vec<char> = state.filter.search.chars().collect();
                                state.search_cursor = state.search_cursor.min(chars.len());
                                if state.search_cursor > 0 {
                                    chars.remove(state.search_cursor - 1);
                                    state.search_cursor -= 1;
                                    state.filter.search = chars.into_iter().collect();
                                    state.recompute_view();
                                }
                            }
                            need_paint = true;
                        } else if g0 == XK_LEFT {
                            state.search_cursor = state.search_cursor.saturating_sub(1);
                            need_paint = true;
                        } else if g0 == XK_RIGHT {
                            let max_c = state.filter.search.chars().count();
                            state.search_cursor = (state.search_cursor + 1).min(max_c);
                            need_paint = true;
                        } else if !ctrl {
                            if let Some(ch) = typing::typed_char(&conn, k.detail, k.state) {
                                state.search_cursor =
                                    typing::insert_at(&mut state.filter.search, state.search_cursor, ch);
                                state.recompute_view();
                                need_paint = true;
                            }
                        }
                    } else {
                        match g0 {
                            XK_UP => {
                                state.move_selection(-1);
                                need_paint = true;
                            }
                            XK_DOWN => {
                                state.move_selection(1);
                                need_paint = true;
                            }
                            XK_PAGE_UP => {
                                let page = (state.table_rect.h / state.row_h_px().max(1)).max(1);
                                state.move_selection(-page);
                                need_paint = true;
                            }
                            XK_PAGE_DOWN => {
                                let page = (state.table_rect.h / state.row_h_px().max(1)).max(1);
                                state.move_selection(page);
                                need_paint = true;
                            }
                            XK_HOME => {
                                if !state.view_rows.is_empty() {
                                    state.selected_view_row = Some(0);
                                    state.ensure_selected_visible();
                                    need_paint = true;
                                }
                            }
                            XK_END => {
                                if !state.view_rows.is_empty() {
                                    state.selected_view_row = Some(state.view_rows.len() - 1);
                                    state.ensure_selected_visible();
                                    need_paint = true;
                                }
                            }
                            XK_RETURN | XK_KP_ENTER => {
                                execute_command(
                                    "ev_props", &conn, screen_num, win.window, win.gc, win.depth,
                                    &mut state, &mut surf, &mut text, &mut clip, &mut loader,
                                    &mut should_quit,
                                );
                                need_paint = true;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }

        // Process coalesced MotionNotify once per frame
        if let Some((mx, my)) = last_motion {
            if let Some(drag) = state.drag {
                match drag {
                    DragKind::SplitLeft => {
                        state.left_w = ((mx as f32) / state.scale).round() as i32;
                        state.left_w = state.left_w.clamp(140, 500);
                        need_paint = true;
                    }
                    DragKind::SplitRight => {
                        let rw = (((state.width as i32 - mx) as f32) / state.scale).round() as i32;
                        state.right_w = rw.clamp(150, 480);
                        need_paint = true;
                    }
                    DragKind::SplitPreview => {
                        let sb_h = (24.0 * state.scale).round() as i32;
                        let ph = (((state.height as i32 - sb_h - my) as f32) / state.scale).round()
                            as i32;
                        state.preview_h = ph.clamp(150, 680);
                        need_paint = true;
                    }
                    DragKind::ColResize {
                        col,
                        start_x,
                        orig_w,
                    } => {
                        let dx = (((mx - start_x) as f32) / state.scale).round() as i32;
                        state.col_widths[col] = (orig_w + dx).clamp(48, 800);
                        need_paint = true;
                    }
                    DragKind::TableScroll { grab_off_y } => {
                        let track = state.table_track_rect;
                        let thumb_h = state.table_thumb_rect.h;
                        let avail = (track.h - thumb_h).max(1);
                        let rel = (my - grab_off_y - track.y).clamp(0, avail);
                        let total_h =
                            (state.view_rows.len() as i32).saturating_mul(state.row_h_px());
                        let max_s = (total_h - state.table_rect.h).max(0);
                        state.table_scroll =
                            ((rel as i64 * max_s as i64) / avail as i64) as i32;
                        state.clamp_table_scroll();
                        need_paint = true;
                    }
                    DragKind::PreviewMsgScroll { grab_off_y } => {
                        if let Some(sb) = state.msg_vscroll {
                            state.msg_scroll = sb.drag_scroll(my, grab_off_y);
                            need_paint = true;
                        }
                    }
                    DragKind::DetailsScroll { grab_off_y } => {
                        if let Some(sb) = state.details_vscroll {
                            state.details_scroll = sb.drag_scroll(my, grab_off_y);
                            need_paint = true;
                        }
                    }
                }
            } else {
                let nh = state.hit_test(mx, my);
                if nh != state.hover {
                    let kind = match nh {
                        Some(HitTarget::SplitLeft | HitTarget::SplitRight | HitTarget::ColDivider(_)) => {
                            CursorKind::ResizeEW
                        }
                        Some(HitTarget::SplitPreview) => CursorKind::ResizeNS,
                        Some(HitTarget::SearchBox) => CursorKind::Text,
                        Some(
                            HitTarget::ActionItem(_)
                            | HitTarget::SevAll
                            | HitTarget::SevToggle(_)
                            | HitTarget::ClearFilter
                            | HitTarget::PreviewCopy
                            | HitTarget::PreviewClose
                            | HitTarget::PreviewTab(_)
                            | HitTarget::DetailsRadio(_)
                            | HitTarget::ToolbarBtn(_)
                            | HitTarget::TimeDropdown
                            | HitTarget::SearchClear,
                        ) => CursorKind::Pointer,
                        _ => CursorKind::Arrow,
                    };
                    cursors.set(&conn, win.window, kind);
                    state.hover = nh;
                    need_paint = true;
                }
            }
        }

        if should_quit || SIG_QUIT.load(Ordering::Relaxed) {
            break;
        }

        if need_paint {
            ui::render_app(&mut state, &mut surf, &mut text);
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }

        if should_quit || SIG_QUIT.load(Ordering::Relaxed) {
            break;
        }

        // Wait via poll(2) on X11 + IPC fds for sub-millisecond wakeup and 0.0% idle CPU
        let mut fds = Vec::with_capacity(8);
        fds.push(libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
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
        // Idle: sleep until the next real deadline (theme poll, embed host check, status
        // message expiry, autoclose / shot fallback) instead of a fixed 80 ms tick. After a
        // frame, `present()` has synced and may have queued events: don't block then.
        let timeout_ms: libc::c_int = if need_paint {
            0
        } else if !state.store.history_done || stream_dirty {
            10
        } else {
            let now = Instant::now();
            idle_wait_ms(
                now,
                &[
                    Some(last_cfg_poll + CFG_POLL_EVERY),
                    opts.embed_into.map(|_| last_host_check + HOST_CHECK_EVERY),
                    state.status_msg_deadline(),
                    autoclose_ms.map(|ms| started_at + Duration::from_millis(ms)),
                    shot_pending.as_ref().map(|_| started_at + Duration::from_secs(2)),
                ],
                IDLE_WAIT_CAP_MS,
            )
        };
        unsafe {
            libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms);
        }
    }

    // Clean shutdown: stop loader, save drift-free outer window geometry + prefs, release resources
    if let Some(old) = loader.take() {
        old.stop();
    }
    if !embedded {
        if let Some(ref st) = geom_store {
            if let Some((ox, oy, ow, oh)) =
                window_geom::query_outer_geometry(&conn, win.root, win.window)
            {
                let maxd = window_geom::is_maximized(&conn, win.window);
                let _ = st.save("main", SavedGeom::new(ox, oy, ow, oh, maxd, scale));
            }
        }
        save_viewer_prefs(&state);
    }
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.flush();
    Ok(())
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::Termination::report(())
}

fn __nfua_orig_main() {
    i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();

    if let Some(code) = cli_hooks::try_run_cli_hook(&args) {
        std::process::exit(code);
    }

    let opts = match cli_hooks::parse_launch_opts(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("nfua-eventviewer: {e}");
            std::process::exit(2);
        }
    };

    if let Err(e) = run_gui(opts) {
        eprintln!("nfua-eventviewer: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::text::FontRole;

    #[test]
    fn test_theme_pref_resolution_and_view_menu_marks() {
        let mut st = AppState::new(false, 2800, 1720, 2.0, false, "#0078d7".into());
        assert_eq!(st.theme_pref, ThemePref::Auto);
        assert!(!st.light);

        st.set_theme_pref(ThemePref::Light);
        assert!(st.light);
        st.set_theme_pref(ThemePref::Dark);
        assert!(!st.light);

        st.system_light = true;
        st.set_theme_pref(ThemePref::Auto);
        assert!(st.light);

        let view_items = build_menubar_items(&st, 2);
        let theme_sub = view_items
            .iter()
            .find_map(|it| match it {
                MenuItem::Submenu { label, items, .. } if label == i18n::tr("Theme") => Some(items),
                _ => None,
            })
            .expect("View menu must contain Theme submenu");
        assert_eq!(theme_sub.len(), 3);
        let labels: Vec<&str> = theme_sub
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                i18n::tr("Follow system"),
                i18n::tr("Dark"),
                i18n::tr("Light"),
            ]
        );
    }

    #[test]
    fn test_zero_truncation_in_all_menus_at_hidpi() {
        let mut text = TextEngine::new(None).expect("TextEngine init");
        let mut st = AppState::new(false, 2800, 1720, 2.0, false, "#0078d7".into());
        st.boots.push(BootInfo {
            index: 0,
            boot_id: "abcdef0123456789".into(),
            first_usec: 1_764_600_000_000_000,
            last_usec: 1_764_640_000_000_000,
        });
        st.boots.push(BootInfo {
            index: -1,
            boot_id: "fedcba9876543210".into(),
            first_usec: 1_764_500_000_000_000,
            last_usec: 1_764_590_000_000_000,
        });

        for scale in [1.0f32, 2.0f32] {
            for idx in 0..4 {
                let items = build_menubar_items(&st, idx);
                let bad = menu::find_truncated_menu_labels(&items, &mut text, scale);
                assert!(
                    bad.is_empty(),
                    "menubar idx={idx} @ scale={scale} had truncated labels: {bad:?}"
                );
            }

            // Right-click table row menu
            let row_menu = vec![
                MenuItem::action("ev_props", "Event Properties").with_shortcut("Enter"),
                MenuItem::Separator,
                MenuItem::action("copy_details", "Copy Details as Text").with_shortcut("Ctrl+C"),
                MenuItem::action("copy_message", "Copy Message"),
                MenuItem::action("save_sel", "Save Selected Events..."),
                MenuItem::submenu(
                    "Ignore in tray notifications",
                    vec![
                        MenuItem::action("ignore_all:systemd-resolved", "All events from systemd-resolved"),
                        MenuItem::action("ignore_eid:54337:systemd-resolved", "Event 54337 from systemd-resolved"),
                    ],
                ),
                MenuItem::Separator,
                MenuItem::action("refresh", "Refresh").with_shortcut("F5"),
            ];
            let bad_row = menu::find_truncated_menu_labels(&row_menu, &mut text, scale);
            assert!(
                bad_row.is_empty(),
                "row context menu @ scale={scale} had truncated labels: {bad_row:?}"
            );

            // Actions > Copy popup
            let copy_menu = vec![
                MenuItem::action("copy_details", "Copy Details as Text").with_shortcut("Ctrl+C"),
                MenuItem::action("copy_message", "Copy Message"),
            ];
            let bad_copy = menu::find_truncated_menu_labels(&copy_menu, &mut text, scale);
            assert!(
                bad_copy.is_empty(),
                "copy menu @ scale={scale} had truncated labels: {bad_copy:?}"
            );
        }
    }

    #[test]
    fn test_zero_truncation_in_tree_actions_columns_and_toolbar() {
        let mut text = TextEngine::new(None).expect("TextEngine init");
        let mut st = AppState::new(false, 2800, 1720, 2.0, false, "#0078d7".into());
        let sc = st.scale;
        let spx = |v: i32| ((v as f32) * sc).round() as i32;

        // 1. Console Tree standard nodes at default left_w
        let tree_w = spx(st.left_w);
        let indent = spx(14);
        let ico_s = spx(16);
        for node in &st.tree_nodes {
            let base_x = spx(6) + (node.depth as i32) * indent;
            let text_x = base_x + spx(15) + ico_s + spx(6);
            let avail = (tree_w - spx(6)) - text_x;
            let el = text.elide_right(&node.label, avail, ui::UI_LPX, sc, FontRole::UiRegular);
            assert_eq!(
                el, node.label,
                "Tree node '{}' truncated to '{}' at default left_w={}",
                node.label, el, st.left_w
            );
        }

        // 2. Actions pane items (unfiltered & filtered) at default right_w
        let act_w = spx(st.right_w);
        for filtered in [false, true] {
            if filtered {
                st.filter.search = "test".into();
            } else {
                st.filter.clear();
            }
            for (_, items) in st.action_sections() {
                for (_, lbl, _, _, _, has_sub) in items {
                    let rpad = if has_sub { spx(18) } else { spx(8) };
                    let avail = (act_w - rpad) - spx(32);
                    let el = text.elide_right(lbl, avail, ui::UI_LPX, sc, FontRole::UiRegular);
                    assert_eq!(
                        el, lbl,
                        "Action item '{}' truncated to '{}' at default right_w={}",
                        lbl, el, st.right_w
                    );
                }
            }
        }

        // 3. Table column headers (even WITH sort arrow active!)
        let headers = ui::event_column_headers();
        for (i, hdr) in headers.iter().enumerate() {
            let cw = spx(st.col_widths[i]);
            let avail = (cw - spx(18)) - spx(6);
            let el = text.elide_right(hdr, avail, ui::UI_LPX, sc, FontRole::UiRegular);
            assert_eq!(
                el, *hdr,
                "Column header '{}' truncated to '{}' at default col_widths[{}]={}",
                hdr, el, i, st.col_widths[i]
            );
        }

        // 4. Time Range dropdown presets
        for tr in TimeRange::PRESETS {
            let lbl = ui::time_range_label_ui(*tr);
            let time_text_w =
                text.measure_width(&lbl, ui::UI_LPX * 0.92, sc, FontRole::UiRegular);
            let time_w = spx(118).max(time_text_w + spx(26)).min(spx(220));
            let avail = (time_w - spx(16)) - spx(6);
            let el = text.elide_right(&lbl, avail, ui::UI_LPX * 0.92, sc, FontRole::UiRegular);
            assert_eq!(el, lbl, "TimeRange '{}' truncated to '{}'", lbl, el);
        }
    }

    // ---- Manual-QA regressions (2026-12-03) ----

    fn qa_event(i: usize, host: &str, msg: &str) -> journal::RawEvent {
        journal::RawEvent {
            rt_usec: 1_764_669_627_000_000 - (i as i64) * 61_000_000,
            prio: 3,
            level: journal::ERROR,
            cat: 3,
            eid: (1000 + i) as u16,
            uid: journal::NO_UID,
            pid: 100 + i as u32,
            source: format!("qa-source-{}", i % 7),
            unit: "qa.service".into(),
            comm: "qa".into(),
            hostname: host.into(),
            boot_id: "b1".into(),
            transport: "journal".into(),
            message_id: String::new(),
            message: msg.into(),
            fields: vec![],
        }
    }

    fn qa_state(n: usize) -> AppState {
        let mut st = AppState::new(false, 2800, 1720, 2.0, false, "#0078d7".into());
        for i in 0..n {
            st.store.push_raw(qa_event(i, "qa-host", &format!("Message number {i} WWWW")));
        }
        st.recompute_view();
        st
    }

    fn band_pixels(surf: &ShmSurface, r: ui::Rect) -> Vec<u8> {
        let stride = surf.width() as usize * 4;
        let px = surf.pixels();
        let mut out = Vec::new();
        for y in r.y..r.y + r.h {
            let off = y as usize * stride + r.x as usize * 4;
            out.extend_from_slice(&px[off..off + r.w as usize * 4]);
        }
        out
    }

    fn render_at(st: &mut AppState, text: &mut TextEngine, w: u32, h: u32) {
        st.width = w;
        st.height = h;
        let mut surf = ShmSurface::new_offscreen(w, h);
        ui::render_app(st, &mut surf, text);
    }

    #[test]
    fn test_short_table_body_never_panics_on_scrollbar_thumb() {
        // The thumb used `clamp(min_thumb, body_h)` gated on `body_h > spx(24)`, with
        // `min_thumb = spx(26)`: a body 49-51 px tall at 200% (25 px at 100%) panicked
        // (min > max). With the preview pane hidden the body follows the window height.
        let mut text = TextEngine::new(None).expect("TextEngine init");
        let mut st = qa_state(400);
        st.show_preview = false;
        // Coarse pass: find the window height where the body crosses 50 px.
        let mut lo = None;
        for h in (100..1200u32).step_by(10) {
            render_at(&mut st, &mut text, 2800, h);
            if st.table_rect.h >= 50 {
                lo = Some(h.saturating_sub(12));
                break;
            }
        }
        let lo = lo.expect("table body never reached 50 px");
        let mut hit_band = false;
        for h in lo..lo + 24 {
            render_at(&mut st, &mut text, 2800, h);
            let bh = st.table_rect.h;
            if (49..=51).contains(&bh) {
                hit_band = true;
                assert!(
                    st.table_thumb_rect.h <= bh,
                    "thumb {} taller than body {bh}",
                    st.table_thumb_rect.h
                );
            }
        }
        assert!(hit_band, "sweep never produced a 49-51 px body (layout changed?)");
    }

    #[test]
    fn test_tiny_and_degenerate_window_sizes_render_without_panic() {
        let mut text = TextEngine::new(None).expect("TextEngine init");
        let mut st = qa_state(50);
        for (w, h) in [(1, 1), (2, 3), (40, 30), (200, 160), (320, 240), (1360, 840), (5000, 90)] {
            render_at(&mut st, &mut text, w, h);
            st.move_selection(1);
            st.ensure_selected_visible();
        }
        let mut empty = qa_state(0);
        for (w, h) in [(1, 1), (200, 160), (2800, 1720)] {
            render_at(&mut empty, &mut text, w, h);
            empty.move_selection(-1);
            assert_eq!(empty.selected_view_row, None);
        }
    }

    #[test]
    fn test_idle_wait_sleeps_until_the_next_deadline() {
        let now = Instant::now();
        let ms = |d: u64| Some(now + Duration::from_millis(d));
        // Nothing pending: the cap.
        assert_eq!(idle_wait_ms(now, &[], 1000), 1000);
        assert_eq!(idle_wait_ms(now, &[None, None], 1000), 1000);
        // Earliest deadline wins, rounded up so the wake never lands early.
        assert_eq!(idle_wait_ms(now, &[ms(350), None, ms(120)], 1000), 120);
        assert_eq!(
            idle_wait_ms(now, &[Some(now + Duration::from_micros(1500))], 1000),
            2
        );
        // Far deadline: capped. Passed deadline: no sleep.
        assert_eq!(idle_wait_ms(now, &[ms(9_000_000)], 1000), 1000);
        assert_eq!(idle_wait_ms(now + Duration::from_secs(1), &[ms(5)], 1000), 0);
        // Huge cap never overflows c_int.
        assert_eq!(idle_wait_ms(now, &[], u64::MAX), libc::c_int::MAX);
    }

    #[test]
    fn test_status_message_expires_once_with_a_deadline() {
        let mut st = qa_state(1);
        assert_eq!(st.status_msg_deadline(), None);
        assert!(!st.expire_status_msg());
        st.set_status("Copied.");
        let dl = st.status_msg_deadline().expect("deadline");
        assert!(dl > Instant::now());
        assert!(!st.expire_status_msg(), "fresh message stays");
        assert_eq!(st.active_status_msg(), Some("Copied."));
        // Age it past the TTL.
        st.status_msg = Some(("Copied.".into(), Instant::now() - ui::STATUS_MSG_TTL - Duration::from_millis(1)));
        assert!(st.expire_status_msg(), "expired message is dropped once");
        assert!(!st.expire_status_msg());
        assert_eq!(st.status_msg_deadline(), None, "no further wakeups for it");
    }

    #[test]
    fn test_snapshot_restore_band_round_trip_and_clipping() {
        let mut surf = ShmSurface::new_offscreen(64, 32);
        surf.clear((10, 20, 30));
        surf.fill_rect(4, 4, 20, 10, (200, 100, 50));
        let before = surf.pixels().to_vec();
        // Partly off-surface on the top/left: must clip, not panic.
        let saved = ui::snapshot_band(&surf, ui::Rect::new(-5, -5, 40, 20));
        surf.fill_rect(0, 0, 64, 32, (255, 255, 255));
        ui::restore_band(&mut surf, saved);
        let after = surf.pixels().to_vec();
        let stride = 64 * 4;
        for y in 0..15usize {
            for x in 0..35usize {
                let o = y * stride + x * 4;
                assert_eq!(&after[o..o + 4], &before[o..o + 4], "pixel {x},{y} not restored");
            }
        }
        // Outside the saved band the scribble stays.
        let o = 20 * stride + 50 * 4;
        assert_eq!(&after[o..o + 3], &[255, 255, 255]);
        assert!(ui::snapshot_band(&surf, ui::Rect::new(100, 100, 10, 10)).is_none());
        ui::restore_band(&mut surf, None);
    }

    #[test]
    fn test_partially_scrolled_table_rows_show_text_and_header_stays_clean() {
        let mut text = TextEngine::new(None).expect("TextEngine init");
        let mut st = qa_state(200);
        let mut surf = ShmSurface::new_offscreen(2800, 1720);
        ui::render_app(&mut st, &mut surf, &mut text);
        let body = st.table_rect;
        let row_h = st.row_h_px();
        let header = ui::Rect::new(body.x, body.y - row_h, body.w, row_h);
        let header_aligned = band_pixels(&surf, header);

        // Half a row scrolled: the first visible row is cut in half.
        st.table_scroll = row_h * 3 + row_h / 2;
        ui::render_app(&mut st, &mut surf, &mut text);
        assert_eq!(st.table_rect, body);
        // Header strip is identical: text of the cut row never bleeds into it.
        assert_eq!(band_pixels(&surf, header), header_aligned, "header was overdrawn");

        // The visible half of the cut row must carry text (before the fix it was
        // a blank band of one flat colour plus a separator line).
        let strip = ui::Rect::new(body.x, body.y, body.w, row_h / 2 - 2);
        let px = band_pixels(&surf, strip);
        let mut colours = std::collections::HashSet::new();
        for c in px.as_chunks::<4>().0 {
            colours.insert((c[0], c[1], c[2]));
        }
        assert!(
            colours.len() > 4,
            "partly visible row drew no text ({} colours)",
            colours.len()
        );
    }

    #[test]
    fn test_header_sort_keeps_selected_event_visible() {
        let mut st = qa_state(300);
        let mut text = TextEngine::new(None).expect("TextEngine init");
        let mut surf = ShmSurface::new_offscreen(2800, 1720);
        ui::render_app(&mut st, &mut surf, &mut text);
        st.selected_view_row = Some(0);
        let ev_idx = st.current_event_idx().unwrap();
        st.click_sort_column(SortCol::from_index(2)); // Source
        assert_eq!(st.current_event_idx(), Some(ev_idx), "selection must follow the event");
        let row = st.selected_view_row.unwrap() as i32;
        let row_h = st.row_h_px();
        let top = row * row_h - st.table_scroll;
        assert!(
            top >= 0 && top + row_h <= st.table_rect.h,
            "selected row {row} scrolled out of view (top={top}, view_h={})",
            st.table_rect.h
        );
        // Same column again flips the order.
        let desc = st.sort_desc;
        st.click_sort_column(SortCol::from_index(2));
        assert_eq!(st.sort_desc, !desc);
    }

    #[test]
    fn test_friendly_details_value_keeps_line_breaks_as_spaces() {
        assert_eq!(ui::single_line_value("plain"), "plain");
        assert_eq!(
            ui::single_line_value("first line\nsecond\r\nthird\rfourth\tfifth"),
            "first line second third fourth fifth"
        );
    }

    #[test]
    fn test_wrap_breaks_words_longer_than_the_box() {
        let mut text = TextEngine::new(None).expect("TextEngine init");
        let sc = 2.0;
        let max_w = 300;
        let long = "x".repeat(400);
        let msg = format!("third line {long} tail");
        let lines = ui::wrap_text_lines(&mut text, &msg, max_w, ui::MONO_LPX, sc, FontRole::Mono);
        assert!(lines.len() > 3, "long word was not broken: {lines:?}");
        for ln in &lines {
            let w = text.measure_width(ln, ui::MONO_LPX, sc, FontRole::Mono);
            assert!(w <= max_w, "line wider than box ({w} > {max_w}): {ln:?}");
        }
        // Nothing is lost: all characters survive, in order.
        let joined: String = lines.concat().chars().filter(|c| !c.is_whitespace()).collect();
        let expect: String = msg.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(joined, expect);
        // Short text still wraps on spaces only.
        let short = ui::wrap_text_lines(&mut text, "a b c", max_w, ui::MONO_LPX, sc, FontRole::Mono);
        assert_eq!(short, vec!["a b c".to_string()]);
    }

    #[test]
    fn test_event_host_is_shown_not_local_hostname() {
        let mut store = journal::EventStore::new();
        store.push_raw(qa_event(0, "remote-box", "m"));
        store.push_raw(qa_event(1, "", "m"));
        assert_eq!(store.host_display(0), "remote-box");
        assert_eq!(store.host_display(1), journal::local_hostname());
        let txt = store.format_details_text(0, "System", LogKind::System);
        assert!(txt.contains("Computer:      remote-box"), "{txt}");
    }

    #[test]
    fn test_nfua5_filter_pills_severity_badges_and_corner_styles_render_dark_and_light() {
        use nfua_common_rs::theme::UiStyle;
        let mut text = TextEngine::new(None).expect("TextEngine init");
        for light in [false, true] {
            for style in [UiStyle::Modern, UiStyle::Classic] {
                let mut st = AppState::new(false, 2560, 1600, 2.0, light, "#0078d7".into());
                st.ui_style = style;
                for (i, lvl) in [
                    journal::CRITICAL,
                    journal::ERROR,
                    journal::WARNING,
                    journal::INFORMATION,
                ]
                .into_iter()
                .enumerate()
                {
                    let mut ev = qa_event(i, "nfua-pc", &format!("Payload line 1 for sev {lvl}\nPayload line 2"));
                    ev.level = lvl;
                    st.store.push_raw(ev);
                }
                st.recompute_view();
                let mut surf = ShmSurface::new_offscreen(2560, 1600);
                ui::render_app(&mut st, &mut surf, &mut text);
                assert!(st.hits.iter().any(|(_, h)| matches!(h, ui::HitTarget::SevAll)));
                for lvl in [journal::CRITICAL, journal::ERROR, journal::WARNING, journal::INFORMATION] {
                    assert!(
                        st.hits.iter().any(|(_, h)| *h == ui::HitTarget::SevToggle(lvl)),
                        "missing severity filter pill {lvl}"
                    );
                }
                assert!(st.preview_msg_rect.w > 200 && st.preview_msg_rect.h > 80);
                assert!(st.table_rect.w > 200 && st.table_rect.h > 100);
            }
        }
    }

    #[test]
    fn test_ipc_path_restriction_rejects_escape_and_existing_targets() {
        let roots = ipc_allowed_export_roots();
        assert!(resolve_safe_ipc_output_path("/etc/passwd", &roots, &["csv"]).is_err());
        assert!(resolve_safe_ipc_output_path("relative.csv", &roots, &["csv"]).is_err());
        assert!(resolve_safe_ipc_output_path("/tmp/../etc/x.csv", &roots, &["csv"]).is_err());
        assert!(resolve_safe_ipc_output_path("/tmp/ok.sh", &roots, &["csv"]).is_err());

        let fresh = env::temp_dir().join(format!("nfua-ev-ipc-fresh-{}.csv", std::process::id()));
        let _ = std::fs::remove_file(&fresh);
        let prev_h = env::var_os("NFUA_HARNESS");
        env::set_var("NFUA_HARNESS", "1");
        let roots_h = ipc_allowed_export_roots();
        assert!(resolve_safe_ipc_output_path(fresh.to_str().unwrap(), &roots_h, &["csv"]).is_ok());
        std::fs::write(&fresh, "occupied").unwrap();
        assert!(resolve_safe_ipc_output_path(fresh.to_str().unwrap(), &roots_h, &["csv"]).is_err());
        let _ = std::fs::remove_file(&fresh);
        if let Some(v) = prev_h {
            env::set_var("NFUA_HARNESS", v);
        } else {
            env::remove_var("NFUA_HARNESS");
        }
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_state() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let mut text = TextEngine::new(None).expect("TextEngine init");
        let mut st = AppState::new(false, 2800, 1720, 2.0, true, "#0078d7".into());
        for i in 0..5 {
            st.store.push_raw(qa_event(i, "nfua-pc", &format!("Message {i}")));
        }
        st.recompute_view();
        st.selected_view_row = Some(2);
        st.details_tab = DetailsTab::Details;
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            st.scale = ch.new;
            st.width = (1400.0 * ch.new).round() as u32;
            st.height = (860.0 * ch.new).round() as u32;
            let mut surf = ShmSurface::new_offscreen(st.width, st.height);
            ui::render_app(&mut st, &mut surf, &mut text);
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert_eq!(st.selected_view_row, Some(2));
            assert_eq!(st.details_tab, DetailsTab::Details);
        }
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, win.root, win.window, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
    }

    #[test]
    fn preview_msg_and_details_scrollbars_wire_thumb_drag_and_track_click() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut st = AppState::new(false, 1280, 760, 1.0, false, "#0078d7".into());
        let long_msg = (0..30)
            .map(|i| format!("Line {i}: kernel subsystem reported diagnostic payload chunk for scroll verification"))
            .collect::<Vec<_>>()
            .join("\n");
        st.store.push_raw(qa_event(0, "nfua-pc", &long_msg));
        st.recompute_view();
        st.selected_view_row = Some(0);
        st.details_tab = DetailsTab::General;
        let mut surf = ShmSurface::new_offscreen(1280, 760);
        ui::render_app(&mut st, &mut surf, &mut text);
        let msb = st
            .msg_vscroll
            .expect("overflowing preview message must expose interactive VScrollbar");
        let (grab, jump) = msb
            .on_press(msb.track_x + msb.track_w / 2, msb.thumb_y + 2)
            .expect("thumb press");
        assert!(jump.is_none());
        let dragged = msb.drag_scroll(msb.track_y + msb.track_h + 150, grab);
        assert_eq!(dragged, msb.max_scroll);
        assert!(dragged > 0);
        st.msg_scroll = dragged;
        ui::render_app(&mut st, &mut surf, &mut text);
        let msb2 = st.msg_vscroll.expect("msg vscroll at bottom");
        let (_, jumped) = msb2
            .on_press(msb2.track_x + msb2.track_w / 2, msb2.track_y + 1)
            .expect("track click above thumb");
        assert!(jumped.expect("jump up") < msb2.max_scroll);

        // Details tab Text view also wires interactive VScrollbar when overflowing.
        st.details_tab = DetailsTab::Details;
        st.details_view = DetailsView::Text;
        st.preview_h = 180;
        ui::render_app(&mut st, &mut surf, &mut text);
        if let Some(dsb) = st.details_vscroll {
            let (dgrab, _) = dsb
                .on_press(dsb.track_x + dsb.track_w / 2, dsb.thumb_y + 2)
                .expect("details thumb press");
            assert_eq!(dsb.drag_scroll(dsb.track_y + dsb.track_h + 100, dgrab), dsb.max_scroll);
        }
    }
}
