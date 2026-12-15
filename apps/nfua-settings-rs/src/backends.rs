//! Atomic JSON config & CLI hook read/write layer matching `SETTINGS-MAP.md`.
//!
//! Every write is atomic (`nfua_common_rs::config::merge_write`). Live subprocess `--set`
//! notifications run asynchronously off-thread and are strictly gated off whenever running
//! in a test sandbox (`XDG_CONFIG_HOME` under `/tmp`) or with `NFUA_SETTINGS_DRY_RUN=1`.

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::glass::{self, GlassConfig};
use nfua_common_rs::modern_ui::{current_palette_id, ModernPaletteId};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self, UiStyle};
use serde_json::{json, Map, Value};

/// Settings' own `--keys` schema matching `nfua-settings/wire.py`.
pub fn own_key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "icon_style",
        KeySpec::word(
            "line",
            &["line", "sharp"],
            "the look of Settings' own icons: line (rounded) or sharp",
        ),
    );
    t.insert(
        "home_layout",
        KeySpec::word(
            "stacked",
            &["side", "stacked"],
            "the Home page's tiles: icon beside the name (side) or above it (stacked)",
        ),
    );
    t.insert(
        "show_details",
        KeySpec::bool(
            false,
            "show where each setting is stored and how it applies under every row (technical details)",
        ),
    );
    t.insert(
        "ui_style",
        KeySpec::word(
            "classic",
            &["classic", "modern"],
            "shell and menu UI style: classic (sharp 90° flyouts & menus) or modern (Modern (Soft) rounded floating cards)",
        ),
    );
    t.insert(
        "modern_palette",
        KeySpec::word(
            "titanium_neon",
            &[
                "titanium_neon",
                "oled_obsidian",
                "midnight_cobalt",
                "carbon_pitch",
                "velvet_abyss",
                "high_sep_graphite",
            ],
            "Modern UI dark color palette: titanium_neon, oled_obsidian, midnight_cobalt, carbon_pitch, velvet_abyss, or high_sep_graphite",
        ),
    );
    t.insert(
        "glass_enabled",
        KeySpec::bool(
            false,
            "enable optional uncomposited glass transparency across taskbar, menus, and shell flyouts",
        ),
    );
    t.insert(
        "glass_strength",
        KeySpec::word(
            "balanced",
            &["subtle", "balanced", "frosted"],
            "uncomposited glass blur strength: subtle, balanced, or frosted",
        ),
    );
    t.insert(
        "glass_live_wallpaper",
        KeySpec::word(
            "live144hz",
            &["live144hz", "static_snapshot"],
            "live wallpaper glass mode: live144hz (tracks live wallpapers, auto-pauses in fullscreen) or static_snapshot",
        ),
    );
    t
}

pub fn own_cfg_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("settings")
        .join("config.json")
}

pub fn app_cfg_path(app: &str, file: &str) -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join(app)
        .join(file)
}

pub fn is_sandboxed() -> bool {
    if env::var("NFUA_SETTINGS_DRY_RUN")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return true;
    }
    let cfg = paths::xdg_base(XdgKind::Config);
    if cfg.starts_with("/tmp") {
        return true;
    }
    nfua_common_rs::agent_gate::current_env_is_agent()
        || !nfua_common_rs::agent_gate::agent_env_keys().is_empty()
}

/// Read a nested JSON value by dotted path (e.g. `"wallpaper.live"`).
pub fn read_dotted(path: &Path, dotted: &str) -> Option<Value> {
    let map = config::read(path);
    let mut parts = dotted.split('.');
    let first = parts.next()?;
    let mut cur = map.get(first)?;
    for p in parts {
        cur = cur.as_object()?.get(p)?;
    }
    Some(cur.clone())
}

/// Write a nested JSON value atomically by dotted path under `flock`, preserving all sibling keys.
pub fn write_dotted(path: &Path, dotted: &str, val: Value) -> Result<(), String> {
    if dotted.is_empty() {
        return Err("empty key".into());
    }
    let mut changes = Map::new();
    changes.insert(dotted.to_string(), val);
    config::merge_write(path, &changes, &[], true)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The frames settings file under `~/.config/nfua/frames/`, shared by Welcome, Personalization,
/// Settings and the window manager.
pub const FRAMES_FILE: &str = "config.json";

/// `~/.config/nfua/frames/config.json`.
pub fn frames_cfg_path() -> PathBuf {
    app_cfg_path("frames", FRAMES_FILE)
}

/// Make the window frames show a theme or frames change: the window manager reads the files itself.
pub fn notify_frames() {
    run_detached("nfua-wm", &["--reload"]);
}

/// Where a setting's backing JSON file lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageRoot {
    /// `$XDG_CONFIG_HOME/nfua/<app>/<file>` (or `paths::shell_file(file)` when `app == "shell"`).
    Config,
    /// `$XDG_RUNTIME_DIR/nfua/<app>/<file>` (e.g. `gamemode/state.json`).
    Runtime,
}

/// How a live change is propagated to the target daemon/command after persisting JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingHook {
    None,
    /// `<cmd> --set KEY=VAL`
    SetKey(&'static str),
    /// `<cmd> <on_args...>` when truthy, `<cmd> <off_args...>` when falsy.
    OnOff {
        cmd: &'static str,
        on_args: &'static [&'static str],
        off_args: &'static [&'static str],
    },
    /// `<cmd> <args...>` whatever the value: the program reads the file itself (`nfua-wm --reload`).
    Reload {
        cmd: &'static str,
        args: &'static [&'static str],
    },
    /// `<cmd> <prefix...> <VAL> <suffix...>` (e.g. `nfua-osd brightness 80 --no-show`).
    SubcmdValue {
        cmd: &'static str,
        prefix: &'static [&'static str],
        suffix: &'static [&'static str],
    },
}

/// A setting storage binding: where to read and write a live value.
#[derive(Debug, Clone)]
pub struct SettingBinding {
    pub root: StorageRoot,
    pub app: &'static str,
    pub file: &'static str,
    pub key: &'static str,
    pub hook: SettingHook,
    pub default_val: Value,
}

impl SettingBinding {
    pub fn json(app: &'static str, file: &'static str, key: &'static str, default_val: Value) -> Self {
        Self {
            root: StorageRoot::Config,
            app,
            file,
            key,
            hook: SettingHook::None,
            default_val,
        }
    }

    pub fn hook(
        app: &'static str,
        file: &'static str,
        key: &'static str,
        hook_cmd: &'static str,
        default_val: Value,
    ) -> Self {
        Self {
            root: StorageRoot::Config,
            app,
            file,
            key,
            hook: SettingHook::SetKey(hook_cmd),
            default_val,
        }
    }

    /// A window-frame setting: `frames/config.json` (the file Welcome, Personalization and the window
    /// manager share), shown at once through `nfua-wm --reload`.
    pub fn frames(key: &'static str, default_val: Value) -> Self {
        Self {
            root: StorageRoot::Config,
            app: "frames",
            file: FRAMES_FILE,
            key,
            hook: SettingHook::Reload { cmd: "nfua-wm", args: &["--reload"] },
            default_val,
        }
    }

    pub fn on_off(
        app: &'static str,
        file: &'static str,
        key: &'static str,
        cmd: &'static str,
        on_args: &'static [&'static str],
        off_args: &'static [&'static str],
        default_val: Value,
    ) -> Self {
        Self {
            root: StorageRoot::Config,
            app,
            file,
            key,
            hook: SettingHook::OnOff {
                cmd,
                on_args,
                off_args,
            },
            default_val,
        }
    }

    pub fn runtime_on_off(
        app: &'static str,
        file: &'static str,
        key: &'static str,
        cmd: &'static str,
        on_args: &'static [&'static str],
        off_args: &'static [&'static str],
        default_val: Value,
    ) -> Self {
        Self {
            root: StorageRoot::Runtime,
            app,
            file,
            key,
            hook: SettingHook::OnOff {
                cmd,
                on_args,
                off_args,
            },
            default_val,
        }
    }

    pub fn subcmd_val(
        app: &'static str,
        file: &'static str,
        key: &'static str,
        cmd: &'static str,
        prefix: &'static [&'static str],
        suffix: &'static [&'static str],
        default_val: Value,
    ) -> Self {
        Self {
            root: StorageRoot::Config,
            app,
            file,
            key,
            hook: SettingHook::SubcmdValue {
                cmd,
                prefix,
                suffix,
            },
            default_val,
        }
    }

    pub fn path(&self) -> PathBuf {
        match self.root {
            StorageRoot::Runtime => paths::runtime_dir()
                .join("nfua")
                .join(self.app)
                .join(self.file),
            StorageRoot::Config => {
                if self.app == "shell" {
                    return paths::shell_file(self.file);
                }
                app_cfg_path(self.app, self.file)
            }
        }
    }

    pub fn read(&self) -> Value {
        let p = self.path();
        if self.app == "frames" && self.key == "corner_radius" {
            return read_dotted(&p, "corner_radius_lpx")
                .or_else(|| read_dotted(&p, "corner_radius"))
                .unwrap_or_else(|| self.default_val.clone());
        }
        read_dotted(&p, self.key).unwrap_or_else(|| self.default_val.clone())
    }

    pub fn read_bool(&self) -> bool {
        let v = self.read();
        if let Some(b) = v.as_bool() {
            return b;
        }
        if let Some(s) = v.as_str() {
            return matches!(s.to_ascii_lowercase().as_str(), "on" | "true" | "1" | "yes");
        }
        if let Some(i) = v.as_i64() {
            return i != 0;
        }
        false
    }

    pub fn read_str(&self) -> String {
        let v = self.read();
        match v {
            Value::String(s) => s,
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => if b { "true" } else { "false" }.to_string(),
            _ => String::new(),
        }
    }

    /// Read current choice key string, matching numeric representations (e.g. `2` == `"2.0"`).
    pub fn read_choice_str(&self, options: &[(String, String)]) -> String {
        let raw = self.read_str();
        if options.iter().any(|(k, _)| k == &raw) {
            return raw;
        }
        if let Ok(fv) = raw.parse::<f64>() {
            for (k, _) in options {
                if let Ok(ok_f) = k.parse::<f64>() {
                    if (fv - ok_f).abs() < 1e-6 {
                        return k.clone();
                    }
                }
            }
        }
        raw
    }

    /// Coerce a choice option key string into the exact JSON value type expected by `default_val`.
    pub fn parse_choice_value(&self, raw: &str) -> Value {
        if self.default_val.is_boolean() {
            let b = matches!(raw.to_ascii_lowercase().as_str(), "on" | "true" | "1" | "yes");
            return Value::Bool(b);
        }
        if self.default_val.is_i64() {
            if let Ok(n) = raw.parse::<i64>() {
                return Value::from(n);
            }
        } else if self.default_val.is_f64() {
            if let Ok(f) = raw.parse::<f64>() {
                if let Some(num) = serde_json::Number::from_f64(f) {
                    return Value::Number(num);
                }
            }
        }
        Value::String(raw.to_string())
    }

    pub fn read_i64(&self) -> i64 {
        let v = self.read();
        v.as_i64()
            .or_else(|| v.as_f64().map(|f| f.round() as i64))
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            .unwrap_or(0)
    }

    /// Write value atomically to the app's JSON config and asynchronously notify the app hook
    /// (only when running outside test sandboxes / dry-run).
    pub fn write(&self, val: Value) -> Result<(), String> {
        let p = self.path();
        if self.app == "frames" && self.key == "corner_radius" {
            let canonical_val = val
                .as_i64()
                .map(Value::from)
                .or_else(|| {
                    val.as_str()
                        .and_then(|s| s.trim().parse::<i64>().ok())
                        .map(Value::from)
                })
                .unwrap_or_else(|| val.clone());
            let mut changes = Map::new();
            changes.insert("corner_radius_lpx".to_string(), canonical_val);
            config::merge_write(&p, &changes, &["corner_radius"], true)
                .map_err(|e| e.to_string())?;
        } else {
            write_dotted(&p, self.key, val.clone())?;
        }

        // Snap Assist is enforced by both nfua-alttab (picker) and nfua-wm (snap trigger).
        if self.app == "alttab" && self.key == "snap_assist" {
            let wm_path = app_cfg_path("wm", "config.json");
            let _ = write_dotted(&wm_path, "snap_assist", val.clone());
            notify_frames();
        }

        if !is_sandboxed() {
            match self.hook {
                SettingHook::None => {}
                SettingHook::SetKey(cmd_name) => {
                    let key_s = self.key.to_string();
                    let val_s = match &val {
                        Value::String(s) => s.clone(),
                        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
                        Value::Number(n) => n.to_string(),
                        other => other.to_string(),
                    };
                    run_detached_owned(cmd_name.to_string(), vec!["--set".into(), format!("{key_s}={val_s}")]);
                }
                SettingHook::OnOff {
                    cmd,
                    on_args,
                    off_args,
                } => {
                    let is_on = val.as_bool().unwrap_or(false);
                    let chosen = if is_on { on_args } else { off_args };
                    run_detached_owned(
                        cmd.to_string(),
                        chosen.iter().map(|s| (*s).to_string()).collect(),
                    );
                }
                SettingHook::Reload { cmd, args } => {
                    run_detached_owned(cmd.to_string(), args.iter().map(|s| (*s).to_string()).collect());
                }
                SettingHook::SubcmdValue {
                    cmd,
                    prefix,
                    suffix,
                } => {
                    let val_s = match &val {
                        Value::String(s) => s.clone(),
                        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
                        Value::Number(n) => n.to_string(),
                        other => other.to_string(),
                    };
                    let mut args: Vec<String> = prefix.iter().map(|s| (*s).to_string()).collect();
                    args.push(val_s);
                    args.extend(suffix.iter().map(|s| (*s).to_string()));
                    run_detached_owned(cmd.to_string(), args);
                }
            }
        }
        Ok(())
    }
}

/// Fire-and-forget external CLI notification off the UI thread (strictly no-op in sandboxes).
pub fn run_detached_owned(program: String, args: Vec<String>) {
    if is_sandboxed() {
        return;
    }
    std::thread::spawn(move || {
        let _ = Command::new(&program)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });
}

pub fn run_detached(program: &str, args: &[&str]) {
    run_detached_owned(
        program.to_string(),
        args.iter().map(|s| (*s).to_string()).collect(),
    );
}

/// Read own setting (`icon_style`, `home_layout`, `show_details`).
pub fn own_read_str(key: &str, default: &str) -> String {
    read_dotted(&own_cfg_path(), key)
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| default.to_string())
}

pub fn own_read_bool(key: &str, default: bool) -> bool {
    read_dotted(&own_cfg_path(), key)
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

pub fn own_write(key: &str, val: Value) -> Result<(), String> {
    write_dotted(&own_cfg_path(), key, val)
}

/// Read/write shell theme (`~/.config/nfua/shell/theme.json`), clear preset taskbar overrides
/// (`taskbar_bg`, `colors.background`, `colors.text`), and sync accent-following frames.
pub fn write_shell_theme(shell_mode: &str, apps_mode: &str, accent: &str) -> Result<(), String> {
    let mut obj = Map::new();
    obj.insert("shell".into(), json!(shell_mode));
    obj.insert("apps".into(), json!(apps_mode));
    obj.insert("accent".into(), json!(accent));
    config::merge_write(&theme::theme_file(), &obj, &["taskbar_bg"], true)
        .map_err(|e| e.to_string())?;
    let tb_path = app_cfg_path("taskbar", "config.json");
    if tb_path.exists() {
        let _ = config::merge_write(
            &tb_path,
            &Map::new(),
            &["colors.background", "colors.text"],
            true,
        );
    }
    run_detached("nfua-taskbar", &["--set", "colors.background=null"]);
    run_detached("nfua-taskbar", &["--set", "colors.text=null"]);
    notify_frames();
    Ok(())
}

/// Read global shell UI style (`Classic` or `Modern`) via `nfua_common_rs::theme::ui_style()`.
pub fn read_ui_style() -> UiStyle {
    theme::ui_style()
}

/// Atomically update `"ui_style"` in `~/.config/nfua/shell/theme.json` while preserving
/// `shell`, `apps`, `accent`, and any other sibling keys, and trigger the live-refresh
/// notification path used by dark/light and accent changes.
pub fn write_ui_style(style: UiStyle) -> Result<(), String> {
    let mut obj = Map::new();
    obj.insert("ui_style".into(), json!(style.as_str()));
    config::merge_write(&theme::theme_file(), &obj, &[], true)
        .map_err(|e| e.to_string())?;
    notify_frames();
    Ok(())
}

/// Read active Modern color palette via `nfua_common_rs::modern_ui::current_palette_id()`.
pub fn read_modern_palette() -> ModernPaletteId {
    current_palette_id()
}

/// Atomically update `"modern_palette"` in `~/.config/nfua/shell/theme.json`, removing
/// preset-injected `"modern_colors"` and `"active_preset"` overrides so the chosen palette
/// takes effect immediately while preserving `shell`, `apps`, `accent`, `ui_style`, and
/// any other sibling keys, and trigger the live-refresh notification path (`nfua-wm --reload`).
pub fn write_modern_palette(palette: ModernPaletteId) -> Result<(), String> {
    let mut patch = Map::new();
    patch.insert("modern_palette".into(), json!(palette.as_str()));
    config::merge_write(
        &theme::theme_file(),
        &patch,
        &["modern_colors", "active_preset"],
        true,
    )
    .map_err(|e| e.to_string())?;
    notify_frames();
    Ok(())
}

/// Read current uncomposited glass transparency config from `~/.config/nfua/shell/theme.json`.
pub fn read_glass_config() -> GlassConfig {
    glass::current_config()
}

/// Atomically persist glass transparency config into `~/.config/nfua/shell/theme.json` while
/// preserving all sibling keys, and live-reload running shell daemons outside test sandboxes.
pub fn write_glass_config(cfg: GlassConfig) -> Result<(), String> {
    glass::write_config_to(&theme::theme_file(), cfg)?;
    if !is_sandboxed() {
        notify_frames();
        for daemon in [
            "nfua-desktop",
            "nfua-taskbar",
            "nfua-startmenu",
            "nfua-actioncenter",
            "nfua-search-ui",
        ] {
            run_detached(daemon, &["--reload"]);
        }
    }
    Ok(())
}

/// Read/write shell font smoothing (`~/.config/nfua/shell/fonts.json`).
pub fn read_font_smoothing() -> bool {
    matches!(theme::font_smoothing(), theme::FontSmoothing::On)
}

pub fn write_font_smoothing(on: bool) -> Result<(), String> {
    // `fonts.json` + the user's Fontconfig file always; X resources and shell reloads only live.
    theme::apply_font_smoothing_in(on, &theme::fonts_file(), &theme::fontconfig_file(), !is_sandboxed())
}

/// Font roles the Fonts page edits in `font-roles.json` (`"ui"` and `"mono"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontRoleKey {
    Ui,
    Mono,
}

impl FontRoleKey {
    pub fn json_key(self) -> &'static str {
        match self {
            FontRoleKey::Ui => "ui",
            FontRoleKey::Mono => "mono",
        }
    }

    /// Families tried in order when the role is not set (same chain as the shell's text engine).
    fn auto_candidates(self) -> &'static [&'static str] {
        match self {
            FontRoleKey::Ui => &["Arial", "Liberation Sans", "Arimo", "Selawik"],
            FontRoleKey::Mono => &["Noto Mono", "Liberation Mono"],
        }
    }

    fn generic(self) -> &'static str {
        match self {
            FontRoleKey::Ui => "Sans",
            FontRoleKey::Mono => "Monospace",
        }
    }
}

/// Dropdown value meaning "no override" (the role key is removed from `font-roles.json`).
pub const FONT_AUTO_VALUE: &str = "";
/// Dropdown label for the "no override" entry.
pub const FONT_AUTO_LABEL: &str = "Automatic (default)";

/// Read one role from a `font-roles.json` map: `"ui": "Family"` or `"ui": {"family": "Family"}`.
pub fn font_role_from_map(map: &Map<String, Value>, role: FontRoleKey) -> Option<String> {
    let entry = map.get(role.json_key())?;
    entry
        .as_str()
        .or_else(|| entry.get("family").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

pub fn read_font_role_at(path: &Path, role: FontRoleKey) -> Option<String> {
    font_role_from_map(&config::read(path), role)
}

/// Current override for `role` in the shell's `font-roles.json` (`None` = Automatic).
pub fn read_font_role(role: FontRoleKey) -> Option<String> {
    read_font_role_at(&theme::font_roles_file(), role)
}

/// A family name that is safe to store: trimmed, 1..=128 chars, no control characters.
pub fn clean_family_name(raw: &str) -> Option<String> {
    let fam = raw.trim();
    if fam.is_empty() || fam.chars().count() > 128 || fam.chars().any(char::is_control) {
        return None;
    }
    Some(fam.to_string())
}

/// Set (`Some`) or clear (`None` / Automatic) one role in `path`, keeping every other key.
pub fn write_font_role_at(path: &Path, role: FontRoleKey, family: Option<&str>) -> Result<(), String> {
    let family = family.filter(|f| !f.trim().is_empty());
    match family {
        Some(raw) => {
            let fam = clean_family_name(raw).ok_or_else(|| format!("Invalid font family name: {raw:?}"))?;
            let mut patch = Map::new();
            patch.insert(role.json_key().into(), json!(fam));
            config::merge_write(path, &patch, &[], true)?;
        }
        None => {
            // Nothing to clear when the file is absent: don't create an empty one.
            if path.exists() {
                config::merge_write(path, &Map::new(), &[role.json_key()], true)?;
            }
        }
    }
    Ok(())
}

/// Bump the mtime of an existing file so `stat()`-based watchers re-read it. Never creates it.
pub fn bump_mtime_at(path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let f = std::fs::OpenOptions::new().append(true).open(path)?;
    f.set_modified(std::time::SystemTime::now())
}

/// Persist a role in the shell's `font-roles.json` and nudge live watchers: the session's
/// XSETTINGS manager watches `font-roles.json` itself; apps that only watch `fonts.json`
/// see its mtime move.
pub fn write_font_role(role: FontRoleKey, family: Option<&str>) -> Result<(), String> {
    write_font_role_at(&theme::font_roles_file(), role, family)?;
    let _ = bump_mtime_at(&theme::fonts_file());
    Ok(())
}

/// Clear both overrides (Reset to default).
pub fn reset_font_roles() -> Result<(), String> {
    write_font_role_at(&theme::font_roles_file(), FontRoleKey::Ui, None)?;
    write_font_role_at(&theme::font_roles_file(), FontRoleKey::Mono, None)?;
    let _ = bump_mtime_at(&theme::fonts_file());
    Ok(())
}

/// First family of one `fc-list` output line: splits on unescaped `,` and drops `\` escapes.
fn first_family(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            }
            ',' => break,
            _ => out.push(c),
        }
    }
    out.trim().to_string()
}

/// Parse `fc-list` family output into a deduplicated (case-insensitive), sorted list.
/// Hidden families (leading `.`) and empty lines are skipped.
pub fn parse_font_families(output: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for line in output.lines() {
        let fam = first_family(line);
        if fam.is_empty() || fam.starts_with('.') || fam.chars().any(char::is_control) {
            continue;
        }
        if seen.insert(fam.to_lowercase()) {
            out.push(fam);
        }
    }
    out.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b)));
    out
}

/// Installed font families for the two pickers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontLists {
    pub ui: Vec<String>,
    pub mono: Vec<String>,
}

impl FontLists {
    pub fn list(&self, role: FontRoleKey) -> &[String] {
        match role {
            FontRoleKey::Ui => &self.ui,
            FontRoleKey::Mono => &self.mono,
        }
    }
}

fn fc_list(pattern: &str) -> String {
    Command::new("fc-list")
        .args(["--format", "%{family}\\n", pattern])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// Ask fontconfig for every family (`:`) and the monospace ones (`:spacing=100`, then
/// `:spacing=90` dual-width if that is empty). Read-only.
pub fn load_font_lists() -> FontLists {
    let ui = parse_font_families(&fc_list(":"));
    let mut mono = parse_font_families(&fc_list(":spacing=100"));
    if mono.is_empty() {
        mono = parse_font_families(&fc_list(":spacing=90"));
    }
    FontLists { ui, mono }
}

/// The family "Automatic" resolves to on this system: the first installed family of the
/// shell's fallback chain, else the generic fontconfig alias.
pub fn auto_font_family(installed: &[String], role: FontRoleKey) -> String {
    role.auto_candidates()
        .iter()
        .find_map(|c| installed.iter().find(|f| f.eq_ignore_ascii_case(c)).cloned())
        .unwrap_or_else(|| role.generic().to_string())
}

/// Dropdown options: Automatic first, then every installed family. A stored family that is
/// no longer installed stays listed (marked) so the current value is always visible.
pub fn font_dropdown_options(installed: &[String], current: Option<&str>) -> Vec<(String, String)> {
    let mut opts = vec![(FONT_AUTO_VALUE.to_string(), FONT_AUTO_LABEL.to_string())];
    if let Some(cur) = current {
        if !installed.iter().any(|f| f.eq_ignore_ascii_case(cur)) {
            opts.push((cur.to_string(), format!("{cur} (not installed)")));
        }
    }
    opts.extend(installed.iter().map(|f| (f.clone(), f.clone())));
    opts
}

/// Text shown in the closed picker: the override, or "Automatic (default) — <family>".
pub fn font_picker_label(installed: &[String], role: FontRoleKey, current: Option<&str>) -> String {
    match current {
        Some(f) => f.to_string(),
        None => format!("{FONT_AUTO_LABEL} — {}", auto_font_family(installed, role)),
    }
}

/// Safely open an external URL or application (no-op in test sandbox / dry-run).
pub fn spawn_external(program: &str, args: &[&str]) -> String {
    if is_sandboxed() {
        return format!("Dry-run: would open {} {}", program, args.join(" "));
    }
    if program == "nfua-settings" {
        if let Some(self_bin) = env::args_os().next() {
            let is_self_settings = Path::new(&self_bin)
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("nfua-settings"));
            if is_self_settings
                && Command::new(&self_bin)
                    .args(args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map(reap_in_background)
                    .is_ok()
            {
                return "Opened.".into();
            }
        }
    }
    match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => {
            reap_in_background(child);
            "Opened.".into()
        }
        Err(e) => format!("Could not start {program}: {e}"),
    }
}

/// Wait for a launched app on a small detached thread, so every link / app Settings opens is
/// reaped when it exits instead of staying a zombie until Settings itself quits.
fn reap_in_background(mut child: std::process::Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

pub fn open_url(url: &str) -> String {
    spawn_external("xdg-open", &[url])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn launched_children_are_reaped_not_left_as_zombies() {
        let child = Command::new("true").stdin(Stdio::null()).spawn().expect("spawn true");
        let pid = child.id();
        reap_in_background(child);
        let stat = format!("/proc/{pid}/stat");
        let t = std::time::Instant::now();
        while t.elapsed() < std::time::Duration::from_secs(5) {
            // Reaped => the pid is gone; a zombie would keep a `Z` entry until we exit.
            if !Path::new(&stat).exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("child {pid} was not reaped");
    }

    #[test]
    fn test_dotted_json_roundtrip() {
        let tmp = env::temp_dir().join(format!("nfua-settings-be-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("cfg.json");
        write_dotted(&f, "wallpaper.live", json!("aurora-silk")).unwrap();
        write_dotted(&f, "wallpaper.live_fps", json!(20)).unwrap();
        assert_eq!(read_dotted(&f, "wallpaper.live"), Some(json!("aurora-silk")));
        assert_eq!(read_dotted(&f, "wallpaper.live_fps"), Some(json!(20)));
        let _ = fs::remove_dir_all(&tmp);
    }

    fn font_tmp(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("nfua-settings-fonts-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn font_roles_write_read_and_keep_other_keys() {
        let dir = font_tmp("rw");
        let f = dir.join("font-roles.json");
        fs::write(&f, r#"{"title": "Keep Me", "mono": {"family": "Old Mono"}}"#).unwrap();
        assert_eq!(read_font_role_at(&f, FontRoleKey::Mono).as_deref(), Some("Old Mono"));
        assert_eq!(read_font_role_at(&f, FontRoleKey::Ui), None);

        write_font_role_at(&f, FontRoleKey::Ui, Some("  Test Sans ")).unwrap();
        write_font_role_at(&f, FontRoleKey::Mono, Some("Test Mono")).unwrap();
        assert_eq!(read_font_role_at(&f, FontRoleKey::Ui).as_deref(), Some("Test Sans"));
        assert_eq!(read_font_role_at(&f, FontRoleKey::Mono).as_deref(), Some("Test Mono"));

        // The exact schema the shell's readers use: a plain string under "ui" / "mono".
        let raw: Value = serde_json::from_str(&fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(raw["ui"], json!("Test Sans"));
        assert_eq!(raw["mono"], json!("Test Mono"));
        assert_eq!(raw["title"], json!("Keep Me"));

        assert!(write_font_role_at(&f, FontRoleKey::Ui, Some("bad\nname")).is_err());
        assert_eq!(read_font_role_at(&f, FontRoleKey::Ui).as_deref(), Some("Test Sans"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn font_roles_reset_to_automatic() {
        let dir = font_tmp("reset");
        let f = dir.join("font-roles.json");
        write_font_role_at(&f, FontRoleKey::Ui, Some("Test Sans")).unwrap();
        write_font_role_at(&f, FontRoleKey::Mono, Some("Test Mono")).unwrap();
        // Empty string = the "Automatic (default)" dropdown value.
        write_font_role_at(&f, FontRoleKey::Ui, Some(FONT_AUTO_VALUE)).unwrap();
        assert_eq!(read_font_role_at(&f, FontRoleKey::Ui), None);
        assert_eq!(read_font_role_at(&f, FontRoleKey::Mono).as_deref(), Some("Test Mono"));
        write_font_role_at(&f, FontRoleKey::Mono, None).unwrap();
        let raw = config::read(&f);
        assert!(!raw.contains_key("ui") && !raw.contains_key("mono"));

        // Clearing a missing file does not create it.
        let missing = dir.join("absent.json");
        write_font_role_at(&missing, FontRoleKey::Ui, None).unwrap();
        assert!(!missing.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bump_mtime_moves_existing_file_and_never_creates() {
        let dir = font_tmp("mtime");
        let f = dir.join("fonts.json");
        fs::write(&f, r#"{"smoothing": "off"}"#).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        fs::OpenOptions::new().append(true).open(&f).unwrap().set_modified(old).unwrap();
        bump_mtime_at(&f).unwrap();
        assert!(fs::metadata(&f).unwrap().modified().unwrap() > old);
        assert_eq!(fs::read_to_string(&f).unwrap(), r#"{"smoothing": "off"}"#);
        let missing = dir.join("none.json");
        bump_mtime_at(&missing).unwrap();
        assert!(!missing.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn font_list_parsing_dedups_and_sorts() {
        let out = "Zeta Sans\nalpha mono,Alpha Mono Light\nAlpha Mono\n\n.Hidden UI\nBeta\\-Dash\nZeta Sans\nbeta\\-dash,Other\n";
        assert_eq!(parse_font_families(out), vec!["alpha mono", "Beta-Dash", "Zeta Sans"]);
        assert!(parse_font_families("").is_empty());
    }

    #[test]
    fn font_dropdown_options_and_labels() {
        let installed = vec!["Arimo".to_string(), "Test Sans".to_string()];
        let opts = font_dropdown_options(&installed, None);
        assert_eq!(opts[0], (FONT_AUTO_VALUE.to_string(), FONT_AUTO_LABEL.to_string()));
        assert_eq!(opts.len(), 3);
        let opts = font_dropdown_options(&installed, Some("Gone Font"));
        assert_eq!(opts[1], ("Gone Font".to_string(), "Gone Font (not installed)".to_string()));
        assert_eq!(font_dropdown_options(&installed, Some("test sans")).len(), 3);

        assert_eq!(auto_font_family(&installed, FontRoleKey::Ui), "Arimo");
        assert_eq!(auto_font_family(&[], FontRoleKey::Ui), "Sans");
        assert_eq!(auto_font_family(&[], FontRoleKey::Mono), "Monospace");
        assert_eq!(font_picker_label(&installed, FontRoleKey::Ui, None), "Automatic (default) — Arimo");
        assert_eq!(font_picker_label(&installed, FontRoleKey::Ui, Some("Test Sans")), "Test Sans");
    }

    #[test]
    fn test_own_key_table_validation() {
        let kt = own_key_table();
        assert!(kt.parse("icon_style", &json!("sharp")).is_ok());
        assert!(kt.parse("icon_style", &json!("bogus")).is_err());
        assert!(kt.parse("home_layout", &json!("stacked")).is_ok());
        assert!(kt.parse("home_layout", &json!("side")).is_ok());
        assert!(kt.parse("show_details", &json!(true)).is_ok());
        assert_eq!(kt.parse("ui_style", &json!("classic")).unwrap(), json!("classic"));
        assert_eq!(kt.parse("ui_style", &json!("modern")).unwrap(), json!("modern"));
        assert_eq!(kt.parse("ui_style", &json!("MODERN")).unwrap(), json!("modern"));
        assert!(kt.parse("ui_style", &json!("bogus")).is_err());
        for pid in ModernPaletteId::ALL {
            assert_eq!(
                kt.parse("modern_palette", &json!(pid.as_str())).unwrap(),
                json!(pid.as_str())
            );
        }
        assert_eq!(
            kt.parse("modern_palette", &json!("OLED_OBSIDIAN")).unwrap(),
            json!("oled_obsidian")
        );
        assert!(kt.parse("modern_palette", &json!("bogus")).is_err());
    }
}
