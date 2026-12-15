//! Native "How do you want to open this file?" / Choose App dialog & XDG `.desktop` discovery.
//!
//! 1:1 parity with `nfua-explorer/openwith.py`:
//! - Scans XDG `.desktop` entries across `$XDG_DATA_HOME/applications` and `$XDG_DATA_DIRS/applications`.
//! - Queries `gio mime <mime>` (LC_ALL=C) for default + registered handlers, with `.desktop` `MimeType=` fallback.
//! - Supports "Keep using this app", "Other options", expandable "More apps", and "Browse / custom command...".
//! - "Always use this app to open .ext files" runs `xdg-mime default <desktop> <mime>`, preserving the
//!   Paint `NEVER_DEFAULT` guard (Paint stays Open-with only, never set as system default).

use std::collections::HashSet;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::Window;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::dialogs_ui::{
    draw_button, draw_checkbox, draw_flat_input, draw_text_top, edit_text_key, hit_rect, sp,
    ModalWin,
};
use crate::fs_ops;
use crate::fs_ops::SpawnReaped as _;
use crate::icons::ExplorerIcons;
use crate::theme_pal::ExplorerPalette;

/// Paint stays "Open with" only and is never set as default file handler.
pub const NEVER_DEFAULT_IDS: &[&str] = &["nfua-paint.desktop", "nfua-paint-rs.desktop"];
pub const PAINT_TIP: &str = "Paint cannot be the default app. It stays in Open with.";
const USERAPP_PREFIX: &str = "nfua-explorer-userapp-";

pub fn is_never_default(desktop_id: &str) -> bool {
    let low = desktop_id.trim().to_ascii_lowercase();
    NEVER_DEFAULT_IDS.iter().any(|id| *id == low)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopApp {
    pub id: String,
    pub path: PathBuf,
    pub name: String,
    pub icon_name: String,
    pub exec: String,
    pub mimes: Vec<String>,
    pub shown: bool,
}

#[derive(Debug, Clone)]
pub struct OpenWithDiscovery {
    pub mime: String,
    pub ext: String,
    pub default_app: Option<DesktopApp>,
    pub registered: Vec<DesktopApp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChooseAppMode {
    Open,
    ChangeDefault,
}

#[derive(Debug, Clone)]
pub struct ChooseAppOutcome {
    pub app: DesktopApp,
    pub set_as_default: bool,
    pub custom_cmd: Option<String>,
}

pub fn app_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let data_home = paths::xdg_base(XdgKind::Data);
    dirs.push(data_home.join("applications"));
    let xdg_dirs = env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for d in xdg_dirs.split(':').filter(|s| !s.is_empty()) {
        let p = PathBuf::from(d).join("applications");
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

fn which_exists(bin: &str) -> bool {
    if bin.starts_with('/') {
        return Path::new(bin).is_file();
    }
    let path_var = env::var("PATH").unwrap_or_default();
    for dir in path_var.split(':').filter(|s| !s.is_empty()) {
        let cand = Path::new(dir).join(bin);
        if let Ok(m) = fs::metadata(&cand) {
            if m.is_file() && (m.permissions().mode() & 0o111 != 0) {
                return true;
            }
        }
    }
    false
}

/// Parse a `.desktop` file's `[Desktop Entry]` section into a usable [`DesktopApp`].
pub fn parse_desktop_entry(id: &str, path: &Path, content: &str) -> Option<DesktopApp> {
    let mut in_entry = false;
    let mut app_type = String::new();
    let mut name = String::new();
    let mut icon_name = String::new();
    let mut exec = String::new();
    let mut mimes_raw = String::new();
    let mut try_exec = String::new();
    let mut hidden = false;
    let mut no_display = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        match k {
            "Type" if app_type.is_empty() => app_type = v.to_string(),
            "Name" if name.is_empty() => name = v.to_string(),
            "Icon" if icon_name.is_empty() => icon_name = v.to_string(),
            "Exec" if exec.is_empty() => exec = v.to_string(),
            "MimeType" if mimes_raw.is_empty() => mimes_raw = v.to_string(),
            "TryExec" if try_exec.is_empty() => try_exec = v.to_string(),
            "Hidden" => hidden = v.eq_ignore_ascii_case("true"),
            "NoDisplay" => no_display = v.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }

    if app_type != "Application" || exec.is_empty() || hidden {
        return None;
    }
    if !try_exec.is_empty() && !which_exists(&try_exec) {
        return None;
    }
    let fallback_name = id.strip_suffix(".desktop").unwrap_or(id).to_string();
    let mimes = mimes_raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    Some(DesktopApp {
        id: id.to_string(),
        path: path.to_path_buf(),
        name: if name.is_empty() { fallback_name } else { name },
        icon_name,
        exec,
        mimes,
        shown: !no_display,
    })
}

pub fn read_desktop_file(id: &str, path: &Path) -> Option<DesktopApp> {
    let raw = fs::read_to_string(path).ok()?;
    parse_desktop_entry(id, path, &raw)
}

pub fn app_by_id_in(desktop_id: &str, dirs: &[PathBuf]) -> Option<DesktopApp> {
    for d in dirs {
        let p = d.join(desktop_id);
        if p.is_file() {
            return read_desktop_file(desktop_id, &p);
        }
    }
    None
}

#[allow(dead_code)]
pub fn app_by_id(desktop_id: &str) -> Option<DesktopApp> {
    app_by_id_in(desktop_id, &app_dirs())
}

pub fn scan_all_apps_in(dirs: &[PathBuf]) -> Vec<DesktopApp> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for d in dirs {
        let Ok(rd) = fs::read_dir(d) else {
            continue;
        };
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".desktop"))
            .collect();
        names.sort();
        for n in names {
            if !seen.insert(n.clone()) {
                continue;
            }
            let p = d.join(&n);
            if let Some(app) = read_desktop_file(&n, &p) {
                if app.shown {
                    out.push(app);
                }
            }
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

pub fn all_apps() -> Vec<DesktopApp> {
    scan_all_apps_in(&app_dirs())
}

pub fn mime_for_ext(ext: &str) -> String {
    match ext.to_ascii_lowercase().as_str() {
        "txt" | "log" | "md" | "rs" | "py" | "json" | "toml" | "yaml" | "yml" | "ini" | "cfg"
        | "conf" | "sh" | "c" | "h" | "cpp" | "js" | "ts" | "css" | "xml" => "text/plain",
        "html" | "htm" => "text/html",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" | "jfif" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "ogg" | "opus" => "audio/ogg",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "tar" => "application/x-tar",
        "gz" | "tgz" => "application/gzip",
        "xz" => "application/x-xz",
        "iso" => "application/x-cd-image",
        _ => "application/octet-stream",
    }
    .to_string()
}

pub fn mime_of_path(path: &Path) -> String {
    if path.exists() {
        let safe_p = fs_ops::safe_path_cli_arg(path);
        if let Ok(out) = Command::new("xdg-mime")
            .args(["query", "filetype"])
            .arg(&safe_p)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() && s.contains('/') {
                    return s;
                }
            }
        }
    }
    let ext = fs_ops::ext_of(path.file_name().and_then(|s| s.to_str()).unwrap_or(""));
    mime_for_ext(&ext)
}

pub fn parse_gio_mime_output(out: &str) -> (Option<String>, Vec<String>) {
    let mut default_id = None;
    let mut registered = Vec::new();
    let mut in_reg = false;
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("Default application") {
            if let Some((_, rhs)) = rest.rsplit_once(':') {
                let id = rhs.trim();
                if id.ends_with(".desktop") {
                    default_id = Some(id.to_string());
                }
            }
            in_reg = false;
        } else if line.starts_with("Registered applications") {
            in_reg = true;
        } else if line.starts_with("Recommended applications") {
            in_reg = false;
        } else if in_reg && line.starts_with('\t') {
            let id = line.trim();
            if id.ends_with(".desktop") && !registered.iter().any(|x| x == id) {
                registered.push(id.to_string());
            }
        }
    }
    (default_id, registered)
}

pub fn query_gio_mime(mime: &str) -> (Option<String>, Vec<String>) {
    let Ok(out) = Command::new("gio")
        .args(["mime", "--", mime])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
    else {
        return (None, Vec::new());
    };
    parse_gio_mime_output(&String::from_utf8_lossy(&out.stdout))
}

pub fn discover_apps_for_file_in(path: &Path, dirs: &[PathBuf]) -> OpenWithDiscovery {
    let ext = fs_ops::ext_of(path.file_name().and_then(|s| s.to_str()).unwrap_or(""));
    let mime = mime_of_path(path);
    let (def_id, reg_ids) = query_gio_mime(&mime);
    let default_app = def_id.as_deref().and_then(|id| app_by_id_in(id, dirs));
    let mut registered = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(ref d) = default_app {
        seen.insert(d.id.clone());
    }
    for id in reg_ids {
        if seen.insert(id.clone()) {
            if let Some(a) = app_by_id_in(&id, dirs) {
                registered.push(a);
            }
        }
    }
    // Supplement with `.desktop` entries advertising this MIME type
    for a in scan_all_apps_in(dirs) {
        if a.mimes.iter().any(|m| m.eq_ignore_ascii_case(&mime)) && seen.insert(a.id.clone()) {
            registered.push(a);
        }
    }
    OpenWithDiscovery {
        mime,
        ext,
        default_app,
        registered,
    }
}

pub fn discover_apps_for_file(path: &Path) -> OpenWithDiscovery {
    discover_apps_for_file_in(path, &app_dirs())
}

pub fn default_app_display_name(path: &Path) -> String {
    let disc = discover_apps_for_file(path);
    disc.default_app
        .map(|a| a.name)
        .unwrap_or_else(|| i18n::tr("System Default").to_owned())
}

/// Persist `<desktop_id>` as the default handler for `<mime>` via `xdg-mime default`.
/// Refuses Paint (`NEVER_DEFAULT_IDS`) to keep Paint Open-with only. Locked default apps follow the choice.
pub fn set_default_app(desktop_id: &str, mime: &str) -> Result<(), String> {
    if is_never_default(desktop_id) {
        return Err(PAINT_TIP.to_string());
    }
    if desktop_id.trim().is_empty() || mime.trim().is_empty() {
        return Err("Missing desktop entry or MIME type.".into());
    }
    with_locked_choice(&default_apps_lock_file(), desktop_id, mime, || run_xdg_mime_default(desktop_id, mime))
}

/// "Lock Default Apps" of NFUA Settings; `nfua-sessiond` puts back what differs from it.
fn default_apps_lock_file() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join(paths::ROOT).join("settings/default-apps-lock.json")
}

/// Run `change` (which makes `app` the default for `mime`) with the lock already expecting it, as NFUA
/// Settings does: the other order would let `nfua-sessiond` undo the user's own choice. A failed change
/// leaves the lock as it was. Without an enabled lock its file is neither created nor changed.
fn with_locked_choice(
    lock: &Path,
    app: &str,
    mime: &str,
    change: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let data = config::read(lock);
    if data.get("enabled").and_then(Value::as_bool) != Some(true) {
        return change();
    }
    let before = data.get("associations").and_then(Value::as_object).cloned().unwrap_or_default();
    // The whole list at once: type names contain dots, which are paths for `merge_write`.
    let write = |all: Map<String, Value>| {
        let ch = Map::from_iter([("associations".to_string(), Value::Object(all))]);
        config::merge_write(lock, &ch, &[], false).map(|_| ())
    };
    let mut after = before.clone();
    after.insert(mime.to_string(), json!(app));
    write(after)?;
    let done = change();
    if done.is_err() {
        write(before)?;
    }
    done
}

fn run_xdg_mime_default(desktop_id: &str, mime: &str) -> Result<(), String> {
    if desktop_id.starts_with('-')
        || mime.starts_with('-')
        || desktop_id.chars().any(|c| c.is_control())
        || mime.chars().any(|c| c.is_control())
    {
        return Err("Invalid desktop entry or MIME type.".into());
    }
    let out = Command::new("xdg-mime")
        .args(["default", desktop_id, mime])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("xdg-mime could not be run: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = err.trim();
        return Err(if msg.is_empty() {
            "xdg-mime default failed".into()
        } else {
            msg.to_string()
        });
    }
    Ok(())
}

/// Create a user-local `.desktop` entry for a custom command so `xdg-mime default` can target it.
pub fn create_user_app_entry(command_str: &str, mime: &str) -> Result<DesktopApp, String> {
    let trimmed = command_str.trim();
    if trimmed.is_empty() {
        return Err("Enter a program or command.".into());
    }
    let bin = trimmed.split_whitespace().next().unwrap_or(trimmed);
    let base_name = Path::new(bin)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("app");
    let slug: String = base_name
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "app" } else { slug };
    let folder = app_dirs()
        .into_iter()
        .next()
        .unwrap_or_else(|| paths::xdg_base(XdgKind::Data).join("applications"));
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let id = format!("{USERAPP_PREFIX}{slug}.desktop");
    let path = folder.join(&id);
    let exec_line = if trimmed.contains("%f") || trimmed.contains("%F") || trimmed.contains("%u") || trimmed.contains("%U") {
        trimmed.to_string()
    } else {
        format!("{trimmed} %f")
    };
    let content = format!(
        "[Desktop Entry]\nType=Application\nName={base_name}\nExec={exec_line}\nNoDisplay=true\nMimeType={mime};\n"
    );
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, &content).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(DesktopApp {
        id,
        path,
        name: base_name.to_string(),
        icon_name: String::new(),
        exec: exec_line,
        mimes: vec![mime.to_string()],
        shown: false,
    })
}

/// Launch `app` with `paths` using `gio launch` (falling back to Exec token parsing).
pub fn launch_desktop_app(app: &DesktopApp, paths: &[PathBuf]) -> Result<(), String> {
    if app.path.is_file() {
        let safe_app = fs_ops::safe_path_cli_arg(&app.path);
        let mut cmd = Command::new("gio");
        cmd.arg("launch").arg("--").arg(&safe_app);
        for p in paths {
            cmd.arg(p);
        }
        if cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_reaped()
            .is_ok()
        {
            nfua_common_rs::x11::notify_app_starting(nfua_common_rs::x11::app_starting_timeout_ms(&app.exec));
            return Ok(());
        }
    }
    let mut parts: Vec<String> = app
        .exec
        .split_whitespace()
        .map(|s| s.trim_matches('"').to_string())
        .collect();
    if parts.is_empty() {
        return Err(format!("No command defined for {}", app.name));
    }
    let bin = parts.remove(0);
    let mut args = Vec::new();
    let mut substituted = false;
    for tok in parts {
        match tok.as_str() {
            "%f" | "%u" => {
                if let Some(first) = paths.first() {
                    args.push(first.to_string_lossy().into_owned());
                }
                substituted = true;
            }
            "%F" | "%U" => {
                for p in paths {
                    args.push(p.to_string_lossy().into_owned());
                }
                substituted = true;
            }
            "%i" | "%c" | "%k" => {}
            other => args.push(other.to_string()),
        }
    }
    if !substituted {
        for p in paths {
            args.push(p.to_string_lossy().into_owned());
        }
    }
    Command::new(&bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_reaped()
        .map(|_| {
            nfua_common_rs::x11::notify_app_starting(nfua_common_rs::x11::app_starting_timeout_ms(&bin));
        })
        .map_err(|e| format!("Could not start {}: {e}", app.name))
}

#[derive(Clone)]
enum ListRow {
    Header(String),
    App { app: DesktopApp, disabled: bool },
    MoreLink,
    BrowseLink,
}

#[allow(clippy::too_many_arguments)]
pub fn show_choose_app_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    path: &Path,
    mode: ChooseAppMode,
    repaint_parent: &mut dyn FnMut(),
) -> Option<ChooseAppOutcome> {
    let disc = discover_apps_for_file(path);
    let title = if mode == ChooseAppMode::ChangeDefault {
        i18n::tr("Change default app")
    } else {
        i18n::tr("Open with")
    };
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, title, 430, 520, scale) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut rows: Vec<ListRow> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    if let Some(ref def) = disc.default_app {
        rows.push(ListRow::Header(i18n::tr("Keep using this app").to_owned()));
        let disabled = mode == ChooseAppMode::ChangeDefault && is_never_default(&def.id);
        seen_ids.insert(def.id.clone());
        rows.push(ListRow::App { app: def.clone(), disabled });
    }
    if !disc.registered.is_empty() {
        rows.push(ListRow::Header(i18n::tr("Other options").to_owned()));
        for a in &disc.registered {
            if seen_ids.insert(a.id.clone()) {
                let disabled = mode == ChooseAppMode::ChangeDefault && is_never_default(&a.id);
                rows.push(ListRow::App { app: a.clone(), disabled });
            }
        }
    }

    let mut expanded_more = false;
    if rows.is_empty() {
        expanded_more = true;
        rows.push(ListRow::Header(i18n::tr("Installed apps").to_owned()));
        for a in all_apps() {
            if seen_ids.insert(a.id.clone()) {
                let disabled = mode == ChooseAppMode::ChangeDefault && is_never_default(&a.id);
                rows.push(ListRow::App { app: a, disabled });
            }
        }
        rows.push(ListRow::BrowseLink);
    } else {
        rows.push(ListRow::MoreLink);
    }

    let mut selected_row: Option<usize> = rows
        .iter()
        .position(|r| matches!(r, ListRow::App { disabled: false, .. }));
    let mut scroll_px: i32 = 0;
    let mut sb_drag_grab: Option<i32> = None;
    let mut sb_hovered = false;
    let mut always_checked = mode == ChooseAppMode::ChangeDefault;
    let mut wanted_always = always_checked;
    let mut custom_open = false;
    let mut custom_cmd = String::new();
    let mut err_msg = String::new();
    let mut hover_row: Option<usize> = None;
    let mut hover_btn: i32 = -1;
    let mut last_click: Option<(usize, std::time::Instant)> = None;
    let mut need_draw = true;
    let mut mapped = false;

    let is_en = i18n::active_locale() == "en";
    let heading = if mode == ChooseAppMode::ChangeDefault {
        if disc.ext.is_empty() {
            i18n::tr("How do you want to open files of this type from now on?").to_owned()
        } else if is_en {
            format!("How do you want to open .{} files from now on?", disc.ext)
        } else {
            format!(
                "{} (.{})",
                i18n::tr("How do you want to open files of this type from now on?"),
                disc.ext
            )
        }
    } else {
        i18n::tr("How do you want to open this file?").to_owned()
    };

    let always_label = if disc.ext.is_empty() {
        i18n::tr("Always use this app to open files of this type").to_owned()
    } else if is_en {
        format!("Always use this app to open .{} files", disc.ext)
    } else {
        format!(
            "{} (.{})",
            i18n::tr("Always use this app to open files of this type"),
            disc.ext
        )
    };

    fn selected_app(rows: &[ListRow], idx: Option<usize>) -> Option<&DesktopApp> {
        idx.and_then(|i| rows.get(i)).and_then(|r| match r {
            ListRow::App { app, disabled: false } => Some(app),
            _ => None,
        })
    }

    let expand_more = |rows: &mut Vec<ListRow>, seen_ids: &mut HashSet<String>, expanded: &mut bool| {
        if *expanded {
            return;
        }
        *expanded = true;
        rows.retain(|r| !matches!(r, ListRow::MoreLink));
        let more: Vec<DesktopApp> = all_apps()
            .into_iter()
            .filter(|a| seen_ids.insert(a.id.clone()))
            .collect();
        if !more.is_empty() {
            rows.push(ListRow::Header(i18n::tr("More apps").to_owned()));
            for a in more {
                let disabled = mode == ChooseAppMode::ChangeDefault && is_never_default(&a.id);
                rows.push(ListRow::App { app: a, disabled });
            }
        }
        rows.push(ListRow::BrowseLink);
    };

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(18, scale);
        let t1 = sp(1, scale).max(1);
        let head_y = sp(16, scale);
        let list_x = pad;
        let list_y = sp(54, scale);
        let list_w = w - pad * 2;
        let custom_h = if custom_open { sp(34, scale) } else { 0 };
        let bottom_block = sp(114, scale) + custom_h;
        let list_h = (h - list_y - bottom_block).max(sp(120, scale));
        let custom_y = list_y + list_h + sp(8, scale);
        let custom_r = (list_x, custom_y, list_w, sp(28, scale));
        let always_y = custom_y + custom_h + sp(6, scale);
        let always_r = (list_x, always_y, list_w, sp(24, scale));
        let err_y = always_y + sp(26, scale);
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let mut bw = |lbl: &str| {
            sp(90, scale).max(text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + sp(20, scale))
        };
        let cancel_w = bw(cancel_lbl);
        let ok_w = bw(ok_lbl);
        let btn_h = sp(28, scale);
        let btn_y = h - sp(42, scale);
        let cancel_r = (w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - ok_w, btn_y, ok_w, btn_h);

        let row_height = |r: &ListRow| -> i32 {
            match r {
                ListRow::Header(_) => sp(24, scale),
                ListRow::App { .. } => sp(40, scale),
                ListRow::MoreLink | ListRow::BrowseLink => sp(30, scale),
            }
        };
        let total_list_h: i32 = rows.iter().map(row_height).sum();
        let max_scroll = (total_list_h - list_h).max(0);
        scroll_px = scroll_px.clamp(0, max_scroll);
        let sb_w_vis = sp(10, scale);
        let sb_track_h = (list_h - t1 * 2).max(1);
        let list_sb = VScrollbar::compute(
            list_x + list_w - sb_w_vis - t1,
            list_y + t1,
            sb_w_vis,
            sb_track_h,
            list_h,
            total_list_h,
            scroll_px,
            VScrollbar::min_thumb_px(sb_w_vis, sb_track_h),
            sp(16, scale).max(16),
        );

        let cur_app = selected_app(&rows, selected_row).cloned();
        let cur_is_paint = cur_app.as_ref().is_some_and(|a| is_never_default(&a.id));
        if cur_is_paint {
            always_checked = false;
        } else if mode == ChooseAppMode::Open {
            always_checked = wanted_always;
        }
        let can_ok = if custom_open && !custom_cmd.trim().is_empty() {
            true
        } else {
            cur_app.is_some()
        };

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            let head_el = text.elide_right(&heading, w - pad * 2, 14.0, scale, FontRole::UiBold);
            draw_text_top(&mut dlg.surf, text, &head_el, pad, head_y, w - pad, 14.0, scale, FontRole::UiBold, pal.text);

            // List container
            dlg.surf.fill_rect(list_x, list_y, list_w, list_h, pal.bg);
            dlg.surf.stroke_rect(list_x, list_y, list_w, list_h, t1, pal.border);

            let px24 = sp(24, scale) as u32;
            let mut ry = list_y + t1 - scroll_px;
            for (idx, row) in rows.iter().enumerate() {
                let rh = row_height(row);
                if ry + rh > list_y && ry < list_y + list_h {
                    let clip_top = ry.max(list_y + t1);
                    let clip_bot = (ry + rh).min(list_y + list_h - t1);
                    let clip_h = (clip_bot - clip_top).max(0);
                    let is_sel = selected_row == Some(idx) && !custom_open;
                    let is_hov = hover_row == Some(idx);

                    match row {
                        ListRow::Header(hdr) => {
                            if clip_h > sp(10, scale) {
                                draw_text_top(
                                    &mut dlg.surf,
                                    text,
                                    hdr,
                                    list_x + sp(8, scale),
                                    ry + sp(5, scale),
                                    list_x + list_w - sp(8, scale),
                                    11.5,
                                    scale,
                                    FontRole::UiBold,
                                    pal.dim,
                                );
                            }
                        }
                        ListRow::App { app, disabled } => {
                            if clip_h > 0 {
                                if is_sel {
                                    dlg.surf.fill_rect(list_x + t1, clip_top, list_w - t1 * 2, clip_h, pal.selfocus);
                                } else if is_hov && !disabled {
                                    dlg.surf.fill_rect(list_x + t1, clip_top, list_w - t1 * 2, clip_h, pal.hover);
                                }
                            }
                            if ry >= list_y && ry + rh <= list_y + list_h {
                                let ic_name = if app.icon_name.is_empty() { "file_exe" } else { app.icon_name.as_str() };
                                if let Some(pix) = icons.load(ic_name, px24).or_else(|| icons.load("file_exe", px24)) {
                                    dlg.surf.blit_icon(list_x + sp(10, scale), ry + (rh - px24 as i32) / 2, &pix);
                                }
                                let fg = if *disabled { pal.disabled } else { pal.text };
                                let nm = text.elide_right(&app.name, list_w - sp(52, scale), 12.0, scale, FontRole::UiRegular);
                                draw_text_top(&mut dlg.surf, text, &nm, list_x + sp(42, scale), ry + sp(6, scale), list_x + list_w - sp(10, scale), 12.0, scale, FontRole::UiRegular, fg);
                                let paint_tip_loc = i18n::tr(
                                    "Live XDG MIME defaults (gio mime / xdg-mime default). Paint is Open-with only.",
                                );
                                let sub = if *disabled {
                                    if is_en { PAINT_TIP } else { paint_tip_loc }
                                } else {
                                    app.id.as_str()
                                };
                                let sub_el = text.elide_right(sub, list_w - sp(52, scale), 10.5, scale, FontRole::UiRegular);
                                draw_text_top(&mut dlg.surf, text, &sub_el, list_x + sp(42, scale), ry + sp(22, scale), list_x + list_w - sp(10, scale), 10.5, scale, FontRole::UiRegular, pal.dim);
                            }
                        }
                        ListRow::MoreLink | ListRow::BrowseLink => {
                            if clip_h > 0 && is_hov {
                                dlg.surf.fill_rect(list_x + t1, clip_top, list_w - t1 * 2, clip_h, pal.hover);
                            }
                            if ry >= list_y && ry + rh <= list_y + list_h {
                                let label = if matches!(row, ListRow::MoreLink) {
                                    i18n::tr("More apps \u{2193}")
                                } else {
                                    i18n::tr("Browse / custom command...")
                                };
                                draw_text_top(&mut dlg.surf, text, label, list_x + sp(12, scale), ry + sp(7, scale), list_x + list_w - sp(10, scale), 12.0, scale, FontRole::UiRegular, pal.link);
                            }
                        }
                    }
                }
                ry += rh;
            }

            if custom_open {
                let cmd_ph = if is_en {
                    "Enter binary or command (e.g. code, mpv, /usr/bin/my-app)"
                } else {
                    i18n::tr("Command:")
                };
                draw_flat_input(
                    &mut dlg.surf,
                    text,
                    pal,
                    custom_r,
                    &custom_cmd,
                    cmd_ph,
                    true,
                    false,
                    0,
                    scale,
                );
            }

            if let Some(sb) = list_sb {
                dlg.surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
                let hcol = if sb_drag_grab.is_some() || sb_hovered {
                    pal.scroll_handle_hover
                } else {
                    pal.scroll_handle
                };
                dlg.surf.fill_rect(
                    sb.track_x + t1,
                    sb.thumb_y,
                    (sb.track_w - t1 * 2).max(2),
                    sb.thumb_h,
                    hcol,
                );
            }

            if mode == ChooseAppMode::Open {
                let fg = if cur_is_paint { pal.disabled } else { pal.text };
                draw_checkbox(&mut dlg.surf, pal, always_r.0, always_r.1 + sp(5, scale), always_checked, scale);
                let al_el = text.elide_right(&always_label, always_r.2 - sp(22, scale), 12.0, scale, FontRole::UiRegular);
                draw_text_top(&mut dlg.surf, text, &al_el, always_r.0 + sp(20, scale), always_r.1 + sp(4, scale), always_r.0 + always_r.2, 12.0, scale, FontRole::UiRegular, fg);
            }

            let paint_tip_loc = i18n::tr(
                "Live XDG MIME defaults (gio mime / xdg-mime default). Paint is Open-with only.",
            );
            let tip_or_err = if !err_msg.is_empty() {
                err_msg.as_str()
            } else if cur_is_paint {
                if is_en { PAINT_TIP } else { paint_tip_loc }
            } else {
                ""
            };
            if !tip_or_err.is_empty() {
                let col = if !err_msg.is_empty() { pal.warn } else { pal.dim };
                let el = text.elide_right(tip_or_err, list_w, 11.0, scale, FontRole::UiRegular);
                draw_text_top(&mut dlg.surf, text, &el, pad, err_y, w - pad, 11.0, scale, FontRole::UiRegular, col);
            }

            draw_button(&mut dlg.surf, text, pal, ok_r.0, ok_r.1, ok_r.2, ok_r.3, ok_lbl, hover_btn == 1, true, can_ok, scale);
            draw_button(&mut dlg.surf, text, pal, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3, cancel_lbl, hover_btn == 2, false, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let try_confirm = |rows: &[ListRow],
                           selected_row: Option<usize>,
                           custom_open: bool,
                           custom_cmd: &str,
                           always_checked: bool,
                           err_msg: &mut String|
         -> Option<ChooseAppOutcome> {
            let set_def = mode == ChooseAppMode::ChangeDefault || always_checked;
            if custom_open && !custom_cmd.trim().is_empty() {
                if set_def {
                    match create_user_app_entry(custom_cmd, &disc.mime) {
                        Ok(app) => {
                            if let Err(e) = set_default_app(&app.id, &disc.mime) {
                                *err_msg = e;
                                return None;
                            }
                            return Some(ChooseAppOutcome {
                                app,
                                set_as_default: true,
                                custom_cmd: Some(custom_cmd.trim().to_string()),
                            });
                        }
                        Err(e) => {
                            *err_msg = e;
                            return None;
                        }
                    }
                } else {
                    let bin = custom_cmd.trim().to_string();
                    return Some(ChooseAppOutcome {
                        app: DesktopApp {
                            id: String::new(),
                            path: PathBuf::new(),
                            name: bin.clone(),
                            icon_name: String::new(),
                            exec: bin.clone(),
                            mimes: Vec::new(),
                            shown: false,
                        },
                        set_as_default: false,
                        custom_cmd: Some(bin),
                    });
                }
            }
            let app = selected_app(rows, selected_row)?.clone();
            if set_def {
                if let Err(e) = set_default_app(&app.id, &disc.mime) {
                    *err_msg = e;
                    return None;
                }
            }
            Some(ChooseAppOutcome {
                app,
                set_as_default: set_def,
                custom_cmd: None,
            })
        };

        let row_at_y = |my: i32| -> Option<usize> {
            if my < list_y || my >= list_y + list_h {
                return None;
            }
            let mut ry = list_y + t1 - scroll_px;
            for (idx, row) in rows.iter().enumerate() {
                let rh = row_height(row);
                if my >= ry && my < ry + rh {
                    return Some(idx);
                }
                ry += rh;
            }
            None
        };

        match conn.poll_for_event() {
            Ok(Some(ev)) => match ev {
                Event::Expose(e) if e.window == dlg.win => need_draw = true,
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    return None;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if let Some(grab) = sb_drag_grab {
                        if let Some(sb) = list_sb {
                            let ns = sb.drag_scroll(my, grab);
                            if ns != scroll_px {
                                scroll_px = ns;
                                need_draw = true;
                            }
                        }
                    } else {
                        let nsb = list_sb.is_some_and(|sb| sb.hit_track(mx, my));
                        let nh_btn = if hit_rect(mx, my, ok_r) {
                            1
                        } else if hit_rect(mx, my, cancel_r) {
                            2
                        } else {
                            -1
                        };
                        let nh_row = if !nsb && mx >= list_x && mx < list_x + list_w {
                            row_at_y(my)
                        } else {
                            None
                        };
                        if nh_btn != hover_btn || nh_row != hover_row || nsb != sb_hovered {
                            hover_btn = nh_btn;
                            hover_row = nh_row;
                            sb_hovered = nsb;
                            need_draw = true;
                        }
                    }
                }
                Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                    if sb_drag_grab.take().is_some() {
                        need_draw = true;
                    }
                }
                Event::ButtonPress(b) if b.event == dlg.win => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if b.detail == 4 {
                        scroll_px = (scroll_px - sp(36, scale)).max(0);
                        need_draw = true;
                    } else if b.detail == 5 {
                        scroll_px = (scroll_px + sp(36, scale)).min(max_scroll);
                        need_draw = true;
                    } else if b.detail == 1 {
                        if let Some(sb) = list_sb {
                            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                                sb_drag_grab = Some(grab);
                                sb_hovered = true;
                                if let Some(ns) = jumped {
                                    scroll_px = ns;
                                }
                                need_draw = true;
                                continue;
                            }
                        }
                        if hit_rect(mx, my, ok_r) && can_ok {
                            if let Some(res) = try_confirm(&rows, selected_row, custom_open, &custom_cmd, always_checked, &mut err_msg) {
                                return Some(res);
                            }
                            need_draw = true;
                        } else if hit_rect(mx, my, cancel_r) {
                            return None;
                        } else if mode == ChooseAppMode::Open && hit_rect(mx, my, always_r) && !cur_is_paint {
                            wanted_always = !wanted_always;
                            always_checked = wanted_always;
                            err_msg.clear();
                            need_draw = true;
                        } else if custom_open && hit_rect(mx, my, custom_r) {
                            need_draw = true;
                        } else if mx >= list_x && mx < list_x + list_w {
                            if let Some(idx) = row_at_y(my) {
                                match rows.get(idx) {
                                    Some(ListRow::MoreLink) => {
                                        expand_more(&mut rows, &mut seen_ids, &mut expanded_more);
                                        need_draw = true;
                                    }
                                    Some(ListRow::BrowseLink) => {
                                        custom_open = true;
                                        err_msg.clear();
                                        need_draw = true;
                                    }
                                    Some(ListRow::App { disabled: false, .. }) => {
                                        custom_open = false;
                                        err_msg.clear();
                                        let now = std::time::Instant::now();
                                        let is_dbl = last_click
                                            .is_some_and(|(prev, t)| prev == idx && now.duration_since(t) < Duration::from_millis(400));
                                        selected_row = Some(idx);
                                        last_click = Some((idx, now));
                                        if is_dbl {
                                            if let Some(res) = try_confirm(&rows, selected_row, false, "", always_checked, &mut err_msg) {
                                                return Some(res);
                                            }
                                        }
                                        need_draw = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let mods = u16::from(kp.state);
                    let ctrl = (mods & 4) != 0;
                    let alt = (mods & 8) != 0;
                    if ks == XK_ESCAPE {
                        if custom_open {
                            custom_open = false;
                            need_draw = true;
                        } else {
                            return None;
                        }
                    } else if ks == XK_RETURN {
                        if can_ok {
                            if let Some(res) = try_confirm(&rows, selected_row, custom_open, &custom_cmd, always_checked, &mut err_msg) {
                                return Some(res);
                            }
                            need_draw = true;
                        }
                    } else if custom_open {
                        if edit_text_key(&mut custom_cmd, crate::typed_char(conn, kp.detail, u16::from(kp.state)), ks, ctrl, alt) {
                            err_msg.clear();
                            need_draw = true;
                        }
                    } else if ks == XK_DOWN || ks == XK_UP {
                        let selectable: Vec<usize> = rows
                            .iter()
                            .enumerate()
                            .filter_map(|(i, r)| matches!(r, ListRow::App { disabled: false, .. }).then_some(i))
                            .collect();
                        if !selectable.is_empty() {
                            let cur_pos = selected_row.and_then(|s| selectable.iter().position(|&x| x == s)).unwrap_or(0);
                            let next_pos = if ks == XK_DOWN {
                                (cur_pos + 1).min(selectable.len() - 1)
                            } else {
                                cur_pos.saturating_sub(1)
                            };
                            selected_row = Some(selectable[next_pos]);
                            need_draw = true;
                        }
                    }
                }
                _ => {}
            },
            Ok(None) => std::thread::sleep(Duration::from_millis(8)),
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Self {
            let d = env::temp_dir().join(format!("nfua-explorer-lock-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn lock(&self) -> PathBuf {
            self.0.join("default-apps-lock.json")
        }
        fn names(&self) -> Vec<String> {
            let rd = fs::read_dir(&self.0).unwrap();
            rd.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn content(enabled: bool) -> String {
        json!({
            "enabled": enabled,
            "notify": false,
            "associations": {"image/png": "viewer.desktop", "text/html": "browser.desktop"},
        })
        .to_string()
    }

    #[test]
    fn enabled_lock_follows_the_choice() {
        let d = Dir::new("on");
        let lock = d.lock();
        fs::write(&lock, content(true)).unwrap();
        let app_of = |mime: &str| config::read(&lock)["associations"].get(mime).cloned();
        with_locked_choice(&lock, "new.desktop", "image/png", || {
            assert_eq!(app_of("image/png"), Some(json!("new.desktop")), "before the change itself");
            Ok(())
        })
        .unwrap();
        // A type that was not locked yet, with dots in its name.
        let odt = "application/vnd.oasis.opendocument.text";
        with_locked_choice(&lock, "office.desktop", odt, || Ok(())).unwrap();
        let want = json!({
            "enabled": true,
            "notify": false,
            "associations": {"image/png": "new.desktop", "text/html": "browser.desktop", odt: "office.desktop"},
        });
        assert_eq!(Value::Object(config::read(&lock)), want);

        // A failed change moves the lock back.
        let failed = with_locked_choice(&lock, "bad.desktop", "image/png", || Err("no".into()));
        assert_eq!(failed, Err("no".to_string()));
        let failed = with_locked_choice(&lock, "bad.desktop", "video/mp4", || Err("no".into()));
        assert!(failed.is_err());
        assert_eq!(Value::Object(config::read(&lock)), want);

        // Enabled without a list.
        fs::write(&lock, "{\"enabled\": true}").unwrap();
        with_locked_choice(&lock, "new.desktop", "image/png", || Ok(())).unwrap();
        assert_eq!(app_of("image/png"), Some(json!("new.desktop")));
    }

    #[test]
    fn disabled_lock_is_not_touched() {
        let d = Dir::new("off");
        for text in [content(false), "{}".into(), "{\"enabled\": \"yes\"}".into(), "broken {".into()] {
            fs::write(d.lock(), &text).unwrap();
            let mut ran = false;
            with_locked_choice(&d.lock(), "new.desktop", "image/png", || {
                ran = true;
                Ok(())
            })
            .unwrap();
            assert!(ran);
            assert_eq!(fs::read_to_string(d.lock()).unwrap(), text);
            assert_eq!(d.names(), ["default-apps-lock.json"], "no helper files either");
        }
    }

    #[test]
    fn missing_lock_is_not_created() {
        let d = Dir::new("none");
        let mut ran = false;
        with_locked_choice(&d.lock(), "new.desktop", "image/png", || {
            ran = true;
            Ok(())
        })
        .unwrap();
        assert!(ran && d.names().is_empty());
        let failed = with_locked_choice(&d.lock(), "new.desktop", "image/png", || Err("no".into()));
        assert_eq!(failed, Err("no".to_string()));
        assert!(d.names().is_empty());
    }
}
