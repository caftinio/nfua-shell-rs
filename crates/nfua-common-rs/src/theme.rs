//! Shell-wide theme (`theme.json`) and font smoothing (`fonts.json`) readers
//! mirroring `nfua_common.theme` and `nfua_common.fonts`.

use crate::config::{self, FileSig};
use crate::paths;
use serde_json::{json, Map, Value};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_ACCENT: &str = "#0078d7";

/// Read `window_shadows` boolean from an explicit `theme.json` path (default: `false`).
///
/// Upgrade-safe: missing keys, missing files, or malformed values default to `false`.
pub fn window_shadows_from(path: &Path) -> bool {
    config::read(path)
        .get("window_shadows")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Whether `nfua-wm` outer window drop shadows are enabled (`NFUA_WM_SHADOWS` env override,
/// otherwise `window_shadows` in `theme.json`, defaulting to `false`).
pub fn window_shadows_enabled() -> bool {
    if let Ok(pin) = env::var("NFUA_WM_SHADOWS") {
        match pin.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" => return true,
            "0" | "false" | "off" | "no" => return false,
            _ => {}
        }
    }
    window_shadows_from(&theme_file())
}

/// Dark or light mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    Dark,
    Light,
}

impl ThemeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }
}

/// Which surface theme key to read from `theme.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeTarget {
    Apps,
    Shell,
}

impl ThemeTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apps => "apps",
            Self::Shell => "shell",
        }
    }
}

/// Global shell UI style: sharp `Classic` or Code C — Soft Fluent `Modern`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiStyle {
    Classic,
    Modern,
}

impl UiStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Modern => "modern",
        }
    }

    pub fn is_modern(self) -> bool {
        matches!(self, Self::Modern)
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "classic" | "legacy" => Some(Self::Classic),
            "modern" | "soft_fluent" | "fluent" => Some(Self::Modern),
            _ => None,
        }
    }
}

/// Font antialiasing / smoothing preference from `fonts.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontSmoothing {
    Off,
    On,
}

impl FontSmoothing {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
        }
    }

    pub fn is_smooth(self) -> bool {
        matches!(self, Self::On)
    }

    fn from_json(value: &Value) -> Option<Self> {
        match value {
            Value::Bool(true) => Some(Self::On),
            Value::Bool(false) => Some(Self::Off),
            Value::String(s) => Self::from_str_opt(s),
            _ => None,
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "on" => Some(Self::On),
            _ => None,
        }
    }
}

/// Effective shell theme snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeSnapshot {
    pub apps_mode: ThemeMode,
    pub shell_mode: ThemeMode,
    pub accent: String,
    pub font_smoothing: FontSmoothing,
}

impl ThemeSnapshot {
    pub fn mode(&self, target: ThemeTarget) -> ThemeMode {
        match target {
            ThemeTarget::Apps => self.apps_mode,
            ThemeTarget::Shell => self.shell_mode,
        }
    }
}

/// Path to `theme.json` (`$NFUA_SHELL_THEME_FILE` or `~/.config/nfua/shell/theme.json`).
pub fn theme_file() -> PathBuf {
    env::var_os("NFUA_SHELL_THEME_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::shell_file("theme.json"))
}

/// Path to `fonts.json` (`$NFUA_SHELL_FONTS_FILE` or `~/.config/nfua/shell/fonts.json`).
pub fn fonts_file() -> PathBuf {
    env::var_os("NFUA_SHELL_FONTS_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::shell_file("fonts.json"))
}

/// Path to `font-roles.json` (`$NFUA_SHELL_FONT_ROLES_FILE` or `~/.config/nfua/shell/font-roles.json`).
pub fn font_roles_file() -> PathBuf {
    env::var_os("NFUA_SHELL_FONT_ROLES_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::shell_file("font-roles.json"))
}

/// Validate and normalize `#rrggbb` hex colour string.
pub fn parse_hex(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.len() == 7
        && trimmed.starts_with('#')
        && u32::from_str_radix(&trimmed[1..], 16).is_ok()
    {
        return Some(trimmed.to_ascii_lowercase());
    }
    None
}

/// Pick high-contrast foreground text ink (white or near-black) for a given RGB background
/// by comparing actual WCAG 2.1 contrast ratios and selecting whichever ink maximizes contrast.
pub fn contrast_ink(rgb: (u8, u8, u8)) -> (u8, u8, u8) {
    const DARK_INK: (u8, u8, u8) = (16, 16, 16);
    const LIGHT_INK: (u8, u8, u8) = (255, 255, 255);
    if contrast_ratio_rgb(rgb, DARK_INK) > contrast_ratio_rgb(rgb, LIGHT_INK) {
        DARK_INK
    } else {
        LIGHT_INK
    }
}

/// Parse `#rrggbb` into `(r, g, b)`.
pub fn hex_to_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let norm = parse_hex(hex)?;
    let v = u32::from_str_radix(&norm[1..], 16).ok()?;
    Some((((v >> 16) & 0xff) as u8, ((v >> 8) & 0xff) as u8, (v & 0xff) as u8))
}

/// Linearly blend two `#rrggbb` colours by `t` in `[0.0, 1.0]`.
pub fn mix_hex(a: &str, b: &str, t: f64) -> String {
    let (r1, g1, b1) = hex_to_rgb(a).unwrap_or((0, 0, 0));
    let (r2, g2, b2) = hex_to_rgb(b).unwrap_or((0, 0, 0));
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 {
        ((f64::from(x) * (1.0 - t) + f64::from(y) * t).round() as i32).clamp(0, 255) as u8
    };
    format!("#{:02x}{:02x}{:02x}", mix(r1, r2), mix(g1, g2), mix(b1, b2))
}

/// WCAG 2.1 relative luminance (`0.0..=1.0`) for an sRGB `(r, g, b)` triple.
pub fn relative_luminance_rgb(rgb: (u8, u8, u8)) -> f64 {
    let lin = |c: u8| {
        let x = f64::from(c) / 255.0;
        if x <= 0.03928 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(rgb.0) + 0.7152 * lin(rgb.1) + 0.0722 * lin(rgb.2)
}

/// WCAG contrast ratio between two RGB triples (`1.0..=21.0`).
pub fn contrast_ratio_rgb(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let la = relative_luminance_rgb(a);
    let lb = relative_luminance_rgb(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// WCAG contrast ratio between two `#rrggbb` colours (`1.0..=21.0`).
pub fn wcag_contrast(a: &str, b: &str) -> f64 {
    let ca = hex_to_rgb(a).unwrap_or((0, 0, 0));
    let cb = hex_to_rgb(b).unwrap_or((255, 255, 255));
    contrast_ratio_rgb(ca, cb)
}

/// Anti-same-color-as-background guard: ensure foreground/accent `fg` achieves at least
/// `min_ratio` WCAG contrast against `bg` (e.g. `3.5` for accents/icons, `4.5` for body text).
/// Preserves the user's colour untouched whenever it is already readable, and lifts/darkens
/// hue-preservingly (or picks a clean high-contrast neutral/sky fallback for pitch-black on dark
/// or pure-white on light) when it would otherwise blend into `bg`.
pub fn ensure_visible_on_bg(fg: (u8, u8, u8), bg: (u8, u8, u8), min_ratio: f64) -> (u8, u8, u8) {
    if contrast_ratio_rgb(fg, bg) >= min_ratio {
        return fg;
    }
    let bg_dark = relative_luminance_rgb(bg) < 0.2;
    let max_ch = fg.0.max(fg.1).max(fg.2);
    let min_ch = fg.0.min(fg.1).min(fg.2);
    let chroma = max_ch.saturating_sub(min_ch);

    if bg_dark {
        if chroma <= 18 && max_ch < 85 {
            let sky = (0x4c, 0xc2, 0xff); // #4cc2ff crisp readable accent on dark canvas
            if contrast_ratio_rgb(sky, bg) >= min_ratio {
                return sky;
            }
        }
        for step in 1..=20 {
            let t = f64::from(step) / 20.0;
            let cand = (
                (f64::from(fg.0) + (255.0 - f64::from(fg.0)) * t).round() as u8,
                (f64::from(fg.1) + (255.0 - f64::from(fg.1)) * t).round() as u8,
                (f64::from(fg.2) + (255.0 - f64::from(fg.2)) * t).round() as u8,
            );
            if contrast_ratio_rgb(cand, bg) >= min_ratio {
                return cand;
            }
        }
    } else {
        if chroma <= 18 && min_ch > 180 {
            let blue = (0x00, 0x67, 0xc0); // #0067c0 crisp readable accent on light canvas
            if contrast_ratio_rgb(blue, bg) >= min_ratio {
                return blue;
            }
        }
        for step in 1..=20 {
            let t = f64::from(step) / 20.0;
            let cand = (
                (f64::from(fg.0) * (1.0 - t)).round() as u8,
                (f64::from(fg.1) * (1.0 - t)).round() as u8,
                (f64::from(fg.2) * (1.0 - t)).round() as u8,
            );
            if contrast_ratio_rgb(cand, bg) >= min_ratio {
                return cand;
            }
        }
    }
    if contrast_ratio_rgb((0xff, 0xff, 0xff), bg) >= contrast_ratio_rgb((0x00, 0x00, 0x00), bg) {
        (0xff, 0xff, 0xff)
    } else {
        (0x00, 0x00, 0x00)
    }
}

/// Read `ui_style` (`"classic"` | `"modern"`) from an explicit `theme.json` path.
pub fn read_ui_style_from(path: &Path) -> UiStyle {
    let map = config::read(path);
    map.get("ui_style")
        .and_then(Value::as_str)
        .and_then(UiStyle::from_str_opt)
        .unwrap_or(UiStyle::Classic)
}

/// Current effective UI style (`$NFUA_SHELL_UI_STYLE` pin, else `theme.json`, else `Classic`).
pub fn ui_style() -> UiStyle {
    if let Ok(pin) = env::var("NFUA_SHELL_UI_STYLE") {
        if !pin.is_empty() {
            return UiStyle::from_str_opt(&pin).unwrap_or(UiStyle::Classic);
        }
    }
    read_ui_style_from(&theme_file())
}

/// Effective UI style for a specific app (`app_ui_styles.<app>` override in `theme.json`,
/// falling back to the global `ui_style()`).
pub fn effective_ui_style(app_name: &str) -> UiStyle {
    if let Ok(pin) = env::var("NFUA_SHELL_UI_STYLE") {
        if !pin.is_empty() {
            return UiStyle::from_str_opt(&pin).unwrap_or(UiStyle::Classic);
        }
    }
    let map = config::read(&theme_file());
    if let Some(ov) = map
        .get("app_ui_styles")
        .and_then(Value::as_object)
        .and_then(|o| o.get(app_name))
        .and_then(Value::as_str)
        .and_then(UiStyle::from_str_opt)
    {
        return ov;
    }
    map.get("ui_style")
        .and_then(Value::as_str)
        .and_then(UiStyle::from_str_opt)
        .unwrap_or(UiStyle::Classic)
}

/// Set or clear a per-app UI style override in `theme.json` (`None` = follow global `ui_style`).
pub fn set_app_ui_style(app_name: &str, style: Option<UiStyle>) -> Result<(), String> {
    let path = theme_file();
    let mut map = config::read(&path);
    let mut per_app = map
        .get("app_ui_styles")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match style {
        Some(s) => {
            per_app.insert(app_name.to_string(), json!(s.as_str()));
        }
        None => {
            per_app.remove(app_name);
        }
    }
    map.insert("app_ui_styles".to_string(), Value::Object(per_app));
    let mut patch = Map::new();
    patch.insert(
        "app_ui_styles".to_string(),
        map.get("app_ui_styles").cloned().unwrap_or_else(|| json!({})),
    );
    config::merge_write(&path, &patch, &[], true)
        .map(|_| ())
        .map_err(|e| format!("write app_ui_styles: {e}"))
}

/// Read `theme.json` from an explicit path (pure helper for tests and callers).
pub fn read_theme_from(path: &Path) -> (ThemeMode, ThemeMode, String) {
    let map = config::read(path);
    let apps = map
        .get("apps")
        .and_then(Value::as_str)
        .and_then(ThemeMode::from_str_opt)
        .unwrap_or(ThemeMode::Dark);
    let shell = map
        .get("shell")
        .and_then(Value::as_str)
        .and_then(ThemeMode::from_str_opt)
        .unwrap_or(ThemeMode::Dark);
    let accent = map
        .get("accent")
        .and_then(Value::as_str)
        .and_then(parse_hex)
        .unwrap_or_else(|| DEFAULT_ACCENT.to_string());
    (apps, shell, accent)
}

/// Read font smoothing from an explicit `fonts.json` path (falls back to `default`).
pub fn read_smoothing_from(path: &Path, default: FontSmoothing) -> FontSmoothing {
    let map = config::read(path);
    map.get("smoothing")
        .and_then(FontSmoothing::from_json)
        .unwrap_or(default)
}

/// Inspect `~/.config/fontconfig/fonts.conf` for an explicit `<edit mode="assign" name="antialias">`.
fn fontconfig_antialias_fallback(path: &Path) -> Option<FontSmoothing> {
    let text = fs::read_to_string(path).ok()?;
    // Find last occurrence of name="antialias" followed by <bool>false|true</bool>.
    let mut found = None;
    let mut rest = text.as_str();
    while let Some(idx) = rest.find("name=\"antialias\"") {
        let after = &rest[idx..];
        if let Some(bstart) = after.find("<bool>") {
            let val_area = &after[bstart + 6..];
            if let Some(bend) = val_area.find("</bool>") {
                match val_area[..bend].trim() {
                    "false" => found = Some(FontSmoothing::Off),
                    "true" => found = Some(FontSmoothing::On),
                    _ => {}
                }
            }
        }
        rest = &rest[idx + 16..];
    }
    found
}

/// Antialias text unless the user has chosen otherwise.
pub const DEFAULT_FONT_SMOOTHING: FontSmoothing = FontSmoothing::On;

/// Current font smoothing setting (`$NFUA_SHELL_FONT_SMOOTHING` pin, else `fonts.json`,
/// else user's `fonts.conf`, else [`DEFAULT_FONT_SMOOTHING`]).
pub fn font_smoothing() -> FontSmoothing {
    let pin = env::var("NFUA_SHELL_FONT_SMOOTHING").ok();
    smoothing_of(pin.as_deref(), &fonts_file(), &fontconfig_file())
}

/// [`font_smoothing`] with explicit inputs.
fn smoothing_of(pin: Option<&str>, fonts_json: &Path, fontconfig: &Path) -> FontSmoothing {
    if let Some(mode) = pin.and_then(FontSmoothing::from_str_opt) {
        return mode;
    }
    if let Some(s) = config::read(fonts_json)
        .get("smoothing")
        .and_then(FontSmoothing::from_json)
    {
        return s;
    }
    fontconfig_antialias_fallback(fontconfig).unwrap_or(DEFAULT_FONT_SMOOTHING)
}

/// Path to the user's Fontconfig file (`~/.config/fontconfig/fonts.conf`).
pub fn fontconfig_file() -> PathBuf {
    paths::xdg_base(paths::XdgKind::Config)
        .join("fontconfig")
        .join("fonts.conf")
}

const FONTCONFIG_MARK: &str = "Written by NFUA OS";

/// Fontconfig XML that every toolkit (GTK, Qt, browsers, game launchers) reads for smoothing.
pub fn fontconfig_xml(on: bool) -> String {
    let (aa, style, rgba) = if on {
        ("true", "hintslight", "rgb")
    } else {
        ("false", "hintfull", "none")
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
<!-- {FONTCONFIG_MARK} (Smooth edges of screen fonts). Changes here are replaced on the next switch. -->
<fontconfig>
  <match target="font">
    <edit mode="assign" name="antialias"><bool>{aa}</bool></edit>
    <edit mode="assign" name="hinting"><bool>true</bool></edit>
    <edit mode="assign" name="hintstyle"><const>{style}</const></edit>
    <edit mode="assign" name="rgba"><const>{rgba}</const></edit>
  </match>
</fontconfig>
"#
    )
}

/// `Xft.*` resources matching [`fontconfig_xml`] for `xrdb -merge`.
pub fn xft_resources(on: bool) -> String {
    let (aa, style, rgba) = if on {
        (1, "hintslight", "rgb")
    } else {
        (0, "hintfull", "none")
    };
    format!("Xft.antialias: {aa}\nXft.hinting: 1\nXft.hintstyle: {style}\nXft.rgba: {rgba}\n")
}

/// Ask running shell daemons to re-read their settings (best effort, never blocks, never fails).
/// Skipped inside test harnesses and without an X display.
pub fn reload_shell_daemons(daemons: &[&str]) {
    if paths::in_test() || env::var("DISPLAY").map(|d| d.is_empty()).unwrap_or(true) {
        return;
    }
    for d in daemons {
        let mut cmd = std::process::Command::new(d);
        cmd.arg("--reload")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let _ = paths::spawn_reaped(&mut cmd);
    }
}

fn merge_xft_resources(on: bool) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new("xrdb")
        .arg("-merge")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(xft_resources(on).as_bytes());
    }
    let _ = std::thread::Builder::new()
        .name("nfua-xrdb-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
}

/// Switch font smoothing for the whole session: `fonts.json`, the user's Fontconfig file, the X
/// resources and the running shell. No external helper is needed.
pub fn apply_font_smoothing(on: bool) -> Result<(), String> {
    apply_font_smoothing_in(on, &fonts_file(), &fontconfig_file(), true)
}

/// [`apply_font_smoothing`] with explicit files. `run_xrdb` (ignored inside test harnesses and
/// without `$DISPLAY`) also merges the `Xft.*` resources and asks the shell daemons to reload.
pub fn apply_font_smoothing_in(
    on: bool,
    fonts_json: &Path,
    fontconfig_file: &Path,
    run_xrdb: bool,
) -> Result<(), String> {
    let mut patch = Map::new();
    patch.insert(
        "smoothing".into(),
        json!(if on { FontSmoothing::On } else { FontSmoothing::Off }.as_str()),
    );
    config::merge_write(fonts_json, &patch, &[], true)
        .map_err(|e| format!("write font smoothing: {e}"))?;
    // A hand-written file is kept once as `fonts.conf.bak` before NFUA OS takes it over.
    if let Ok(old) = fs::read_to_string(fontconfig_file) {
        let bak = PathBuf::from(format!("{}.bak", fontconfig_file.display()));
        if !old.contains(FONTCONFIG_MARK) && !bak.exists() {
            let _ = fs::write(&bak, old);
        }
    }
    config::atomic_write_text(fontconfig_file, &fontconfig_xml(on))
        .map_err(|e| format!("{}: {e}", fontconfig_file.display()))?;
    let display = env::var("DISPLAY").map(|d| !d.is_empty()).unwrap_or(false);
    if run_xrdb && display && !paths::in_test() {
        merge_xft_resources(on);
        reload_shell_daemons(&["nfua-wm", "nfua-taskbar", "nfua-desktop"]);
    }
    Ok(())
}

/// Read the current effective `ThemeSnapshot` honouring env pins and config files.
pub fn current_theme() -> ThemeSnapshot {
    let path = theme_file();
    let (mut apps_mode, mut shell_mode, mut accent) = read_theme_from(&path);

    if let Ok(pin) = env::var("NFUA_SHELL_THEME") {
        if !pin.is_empty() {
            let (a, s) = match pin.split_once(':') {
                Some((a, s)) => (a, s),
                None => (pin.as_str(), pin.as_str()),
            };
            apps_mode = ThemeMode::from_str_opt(a).unwrap_or(ThemeMode::Dark);
            shell_mode = ThemeMode::from_str_opt(s).unwrap_or(ThemeMode::Dark);
        }
    }

    if let Ok(pin) = env::var("NFUA_SHELL_ACCENT") {
        if let Some(valid) = parse_hex(&pin) {
            accent = valid;
        }
    }

    ThemeSnapshot {
        apps_mode,
        shell_mode,
        accent,
        font_smoothing: font_smoothing(),
    }
}

/// Return the standard `--status` theme fields matching `nfua_common.theme.status_fields`.
pub fn status_fields(target: ThemeTarget) -> Map<String, Value> {
    let snap = current_theme();
    let mut m = Map::new();
    m.insert("theme".into(), json!(snap.mode(target).as_str()));
    m.insert("theme_which".into(), json!(target.as_str()));
    m
}

/// Resolve the configured UI font family from `font-roles.json` or Xfce `xsettings.xml`.
/// Returns `None` if neither specifies a family (caller falls back to `sans-serif`).
pub fn ui_font_family() -> Option<String> {
    // 1. ~/.config/nfua/shell/font-roles.json ("ui": "Family" or {"family": "Family"})
    let roles = config::read(&font_roles_file());
    if let Some(entry) = roles.get("ui") {
        if let Some(s) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
        if let Some(s) = entry
            .get("family")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    // 2. ~/.config/xfce4/xfconf/xfce-perchannel-xml/xsettings.xml (/Gtk/FontName)
    let xsettings = paths::xdg_base(paths::XdgKind::Config)
        .join("xfce4")
        .join("xfconf")
        .join("xfce-perchannel-xml")
        .join("xsettings.xml");
    if let Ok(xml) = fs::read_to_string(xsettings) {
        if let Some(fam) = parse_xsettings_font_name(&xml) {
            return Some(fam);
        }
    }
    None
}

fn parse_xsettings_font_name(xml: &str) -> Option<String> {
    let marker = "name=\"FontName\"";
    let pos = xml.find(marker)?;
    let line = &xml[pos..];
    let vpos = line.find("value=\"")?;
    let rest = &line[vpos + 7..];
    let vend = rest.find('"')?;
    let raw = rest[..vend].trim();
    if raw.is_empty() {
        return None;
    }
    // Strip trailing size token (e.g. "Liberation Sans 10" -> "Liberation Sans")
    let mut parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() > 1 && parts.last().unwrap().parse::<f32>().is_ok() {
        parts.pop();
    }
    // Strip common style suffixes
    const STYLES: &[&str] = &[
        "regular", "normal", "bold", "italic", "oblique", "medium", "light", "semibold",
    ];
    while parts.len() > 1 && STYLES.contains(&parts.last().unwrap().to_ascii_lowercase().as_str()) {
        parts.pop();
    }
    let fam = parts.join(" ");
    if fam.is_empty() { None } else { Some(fam) }
}

/// Cached watcher state for `theme.json`, `fonts.json`, `font-roles.json`, and `a11y.json`
/// using cheap `stat()` checks.
#[derive(Debug, Clone)]
pub struct ThemeCache {
    theme_sig: Option<FileSig>,
    fonts_sig: Option<FileSig>,
    roles_sig: Option<FileSig>,
    a11y_sig: Option<FileSig>,
    snapshot: ThemeSnapshot,
    ui_style: UiStyle,
    modern_palette: crate::modern_ui::ModernPaletteId,
    modern_colors: Map<String, Value>,
    glass: crate::glass::GlassConfig,
}

impl ThemeCache {
    pub fn new() -> Self {
        let theme_sig = config::signature(&theme_file());
        let fonts_sig = config::signature(&fonts_file());
        let roles_sig = config::signature(&font_roles_file());
        let a11y_sig = config::signature(&crate::a11y::a11y_file());
        let snapshot = current_theme();
        let ui_style = ui_style();
        let modern_palette = crate::modern_ui::current_palette_id();
        let modern_colors = crate::modern_ui::current_custom_colors();
        let glass = crate::glass::current_config();
        Self {
            theme_sig,
            fonts_sig,
            roles_sig,
            a11y_sig,
            snapshot,
            ui_style,
            modern_palette,
            modern_colors,
            glass,
        }
    }

    /// Refresh if `theme.json`, `fonts.json`, `font-roles.json`, or `a11y.json` changed on disk
    /// (or env pin active).
    /// Returns `true` if the snapshot, `ui_style`, `modern_palette`, `modern_colors`, font roles,
    /// or `a11y.json` changed (reloading the global a11y/color-vision gate on `a11y.json` changes).
    pub fn refresh(&mut self) -> bool {
        let t_sig = config::signature(&theme_file());
        let f_sig = config::signature(&fonts_file());
        let r_sig = config::signature(&font_roles_file());
        let a_sig = config::signature(&crate::a11y::a11y_file());
        let roles_changed = r_sig != self.roles_sig;
        let a11y_changed = a_sig != self.a11y_sig;
        if a11y_changed {
            self.a11y_sig = a_sig;
            crate::a11y::apply_config_to_gate(&crate::a11y::load());
        }
        let mut changed = a11y_changed;
        let pinned = env::var_os("NFUA_SHELL_THEME").is_some()
            || env::var_os("NFUA_SHELL_ACCENT").is_some()
            || env::var_os("NFUA_SHELL_UI_STYLE").is_some()
            || env::var_os("NFUA_SHELL_FONT_SMOOTHING").is_some()
            || env::var_os("NFUA_SHELL_GLASS").is_some()
            || env::var_os("NFUA_SHELL_GLASS_STRENGTH").is_some()
            || env::var_os("NFUA_SHELL_GLASS_LIVE").is_some();
        if pinned || t_sig != self.theme_sig || f_sig != self.fonts_sig || roles_changed {
            self.theme_sig = t_sig;
            self.fonts_sig = f_sig;
            self.roles_sig = r_sig;
            let next = current_theme();
            let next_style = ui_style();
            let next_palette = crate::modern_ui::current_palette_id();
            let next_colors = crate::modern_ui::current_custom_colors();
            let next_glass = crate::glass::current_config();
            if next != self.snapshot
                || next_style != self.ui_style
                || next_palette != self.modern_palette
                || next_colors != self.modern_colors
                || next_glass != self.glass
                || roles_changed
            {
                self.snapshot = next;
                self.ui_style = next_style;
                self.modern_palette = next_palette;
                self.modern_colors = next_colors;
                self.glass = next_glass;
                changed = true;
            }
        }
        changed
    }

    pub fn snapshot(&self) -> &ThemeSnapshot {
        &self.snapshot
    }

    pub fn ui_style(&self) -> UiStyle {
        self.ui_style
    }

    pub fn modern_palette(&self) -> crate::modern_ui::ModernPaletteId {
        self.modern_palette
    }

    pub fn glass(&self) -> crate::glass::GlassConfig {
        self.glass
    }
}

#[cfg(test)]
static THEME_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn lock_theme_env_for_test() -> std::sync::MutexGuard<'static, ()> {
    THEME_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

impl Default for ThemeCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_file(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-theme-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn test_hex_and_contrast() {
        assert_eq!(parse_hex("#0078D7").as_deref(), Some("#0078d7"));
        assert_eq!(parse_hex("0078d7"), None);
        assert_eq!(parse_hex("#zzzzzz"), None);
        assert_eq!(hex_to_rgb("#1f2f3f"), Some((0x1f, 0x2f, 0x3f)));
        assert!((wcag_contrast("#ffffff", "#000000") - 21.0).abs() < 0.01);
        assert_eq!(mix_hex("#000000", "#ffffff", 0.5), "#808080");
    }

    #[test]
    fn test_read_theme_and_corrupt_defaults() {
        let f = temp_file("theme.json");
        // Missing -> dark + default accent
        let (a, s, acc) = read_theme_from(&f);
        assert_eq!((a, s, acc.as_str()), (ThemeMode::Dark, ThemeMode::Dark, DEFAULT_ACCENT));

        fs::write(&f, r##"{"apps":"light","shell":"light","accent":"#E81123"}"##).unwrap();
        let (a, s, acc) = read_theme_from(&f);
        assert_eq!(a, ThemeMode::Light);
        assert_eq!(s, ThemeMode::Light);
        assert_eq!(acc, "#e81123");

        // Corrupt JSON -> safe defaults
        fs::write(&f, "broken").unwrap();
        let (a, s, acc) = read_theme_from(&f);
        assert_eq!((a, s, acc.as_str()), (ThemeMode::Dark, ThemeMode::Dark, DEFAULT_ACCENT));

        let _ = fs::remove_dir_all(f.parent().unwrap());
    }

    #[test]
    fn test_read_smoothing() {
        let f = temp_file("fonts.json");
        assert_eq!(read_smoothing_from(&f, FontSmoothing::On), FontSmoothing::On);
        fs::write(&f, r#"{"smoothing":"off"}"#).unwrap();
        assert_eq!(read_smoothing_from(&f, FontSmoothing::On), FontSmoothing::Off);
        fs::write(&f, r#"{"smoothing":"invalid"}"#).unwrap();
        assert_eq!(read_smoothing_from(&f, FontSmoothing::On), FontSmoothing::On);

        let _ = fs::remove_dir_all(f.parent().unwrap());
    }

    #[test]
    fn fresh_home_smooths_text_and_explicit_choices_take_precedence() {
        let f = temp_file("fonts.json");
        let fc = f.parent().unwrap().join("fonts.conf");
        assert_eq!(smoothing_of(None, &f, &fc), FontSmoothing::On);
        assert_eq!(smoothing_of(Some(""), &f, &fc), FontSmoothing::On);
        assert!(xft_resources(smoothing_of(None, &f, &fc).is_smooth()).starts_with("Xft.antialias: 1\n"));
        fs::write(&f, "{}").unwrap();
        fs::write(&fc, fontconfig_xml(false)).unwrap();
        assert_eq!(smoothing_of(None, &f, &fc), FontSmoothing::Off);
        fs::write(&f, r#"{"smoothing":true}"#).unwrap();
        assert_eq!(smoothing_of(None, &f, &fc), FontSmoothing::On);
        fs::write(&fc, fontconfig_xml(true)).unwrap();
        fs::write(&f, r#"{"smoothing":false}"#).unwrap();
        assert_eq!(smoothing_of(None, &f, &fc), FontSmoothing::Off);
        fs::write(&f, r#"{"smoothing":"off"}"#).unwrap();
        assert_eq!(smoothing_of(None, &f, &fc), FontSmoothing::Off);
        assert_eq!(smoothing_of(Some("on"), &f, &fc), FontSmoothing::On);
        fs::write(&f, r#"{"smoothing":"bogus"}"#).unwrap();
        fs::write(&fc, "<fontconfig/>").unwrap();
        assert_eq!(smoothing_of(None, &f, &fc), FontSmoothing::On);
        let _ = fs::remove_dir_all(f.parent().unwrap());
    }

    #[test]
    fn test_xsettings_font_parser() {
        let xml = r#"<property name="FontName" type="string" value="Liberation Sans Regular 10"/>"#;
        assert_eq!(parse_xsettings_font_name(xml).as_deref(), Some("Liberation Sans"));
    }

    #[test]
    fn test_ensure_visible_on_bg() {
        // Pure black on dark canvas must lift cleanly to readable accent
        let dark_bg = (0x06, 0x07, 0x09);
        let lifted = ensure_visible_on_bg((0x00, 0x00, 0x00), dark_bg, 3.5);
        assert!(contrast_ratio_rgb(lifted, dark_bg) >= 3.5);
        assert_eq!(lifted, (0x4c, 0xc2, 0xff));

        // Pure white on light canvas must darken cleanly to readable accent
        let light_bg = (0xff, 0xff, 0xff);
        let darkened = ensure_visible_on_bg((0xff, 0xff, 0xff), light_bg, 3.5);
        assert!(contrast_ratio_rgb(darkened, light_bg) >= 3.5);
        assert_eq!(darkened, (0x00, 0x67, 0xc0));

        // Vivid red (#e81123) on dark canvas stays untouched
        let red = (0xe8, 0x11, 0x23);
        assert_eq!(ensure_visible_on_bg(red, dark_bg, 3.5), red);

        // Standard blue (#0078d7) stays untouched on both dark and light
        let blue = (0x00, 0x78, 0xd7);
        assert_eq!(ensure_visible_on_bg(blue, dark_bg, 3.5), blue);
        assert_eq!(ensure_visible_on_bg(blue, light_bg, 3.5), blue);

        // Mid-tone background must NOT blindly return #0067c0 / #4cc2ff when below min_ratio
        let mid_light = (0x80, 0x80, 0x80);
        let on_mid_light = ensure_visible_on_bg((0xff, 0xff, 0xff), mid_light, 4.5);
        assert!(contrast_ratio_rgb(on_mid_light, mid_light) >= 4.5);

        let mid_dark = (0x6e, 0x6e, 0x6e);
        let on_mid_dark = ensure_visible_on_bg((0x00, 0x00, 0x00), mid_dark, 4.5);
        assert!(contrast_ratio_rgb(on_mid_dark, mid_dark) >= 4.5);
    }

    #[test]
    fn test_contrast_ink_wcag_luminance() {
        // Teal #00b7c3: dark ink (~7.8:1) beats white (~2.45:1)
        assert_eq!(contrast_ink((0x00, 0xb7, 0xc3)), (16, 16, 16));
        // Default blue #0078d7: white (~4.50:1) beats dark (~4.23:1)
        assert_eq!(contrast_ink((0x00, 0x78, 0xd7)), (255, 255, 255));
        // Yellow #ffd700 -> dark ink
        assert_eq!(contrast_ink((0xff, 0xd7, 0x00)), (16, 16, 16));
        // Deep red #e81123 -> white ink
        assert_eq!(contrast_ink((0xe8, 0x11, 0x23)), (255, 255, 255));
    }

    #[test]
    fn test_apply_font_smoothing_writes_json_and_fontconfig() {
        let fonts = temp_file("fonts.json");
        let fc = fonts.parent().unwrap().join("fontconfig").join("fonts.conf");
        fs::write(&fonts, r#"{"ui_size": 9, "hinting": "slight"}"#).unwrap();
        fs::create_dir_all(fc.parent().unwrap()).unwrap();
        fs::write(&fc, "<fontconfig><!-- mine --></fontconfig>").unwrap();

        apply_font_smoothing_in(true, &fonts, &fc, false).unwrap();
        assert_eq!(read_smoothing_from(&fonts, FontSmoothing::Off), FontSmoothing::On);
        let m = config::read(&fonts);
        assert_eq!(m.get("ui_size"), Some(&json!(9)));
        assert_eq!(m.get("hinting"), Some(&json!("slight")));
        let xml = fs::read_to_string(&fc).unwrap();
        assert!(xml.starts_with("<?xml version=\"1.0\""));
        assert!(xml.contains("<!DOCTYPE fontconfig"));
        assert!(xml.contains(r#"name="antialias"><bool>true</bool>"#));
        assert!(xml.contains(r#"name="hinting"><bool>true</bool>"#));
        assert!(xml.contains("<const>hintslight</const>"));
        assert!(xml.contains("<const>rgb</const>"));
        assert_eq!(xml.matches("<fontconfig>").count(), 1);
        assert_eq!(xml.matches("</fontconfig>").count(), 1);
        assert_eq!(xml.matches("<edit ").count(), xml.matches("</edit>").count());

        apply_font_smoothing_in(false, &fonts, &fc, false).unwrap();
        assert_eq!(read_smoothing_from(&fonts, FontSmoothing::On), FontSmoothing::Off);
        assert_eq!(config::read(&fonts).get("ui_size"), Some(&json!(9)));
        let xml = fs::read_to_string(&fc).unwrap();
        assert!(xml.contains(r#"name="antialias"><bool>false</bool>"#));
        assert!(xml.contains("<const>hintfull</const>"));
        assert!(xml.contains("<const>none</const>"));
        assert!(!xml.contains("hintslight"));
        // The hand-written file was kept once and never overwritten by our own output.
        let bak = fs::read_to_string(fc.with_file_name("fonts.conf.bak")).unwrap();
        assert_eq!(bak, "<fontconfig><!-- mine --></fontconfig>");
    }

    #[test]
    fn test_xft_resources_match_fontconfig() {
        assert_eq!(
            xft_resources(true),
            "Xft.antialias: 1\nXft.hinting: 1\nXft.hintstyle: hintslight\nXft.rgba: rgb\n"
        );
        assert_eq!(
            xft_resources(false),
            "Xft.antialias: 0\nXft.hinting: 1\nXft.hintstyle: hintfull\nXft.rgba: none\n"
        );
    }

    #[test]
    fn test_theme_cache_tracks_modern_palette_and_modern_colors() {
        let _env_guard = lock_theme_env_for_test();
        let theme_p = temp_file("theme.json");
        let dir = theme_p.parent().unwrap().to_path_buf();
        let fonts_p = dir.join("fonts.json");
        let roles_p = dir.join("font-roles.json");
        let a11y_p = dir.join("a11y.json");

        let mut init = Map::new();
        init.insert("apps".into(), json!("dark"));
        init.insert("shell".into(), json!("dark"));
        init.insert("accent".into(), json!("#3898ff"));
        init.insert("ui_style".into(), json!("modern"));
        init.insert("modern_palette".into(), json!("titanium_neon"));
        config::merge_write(&theme_p, &init, &[], true).unwrap();

        let prev_t = env::var_os("NFUA_SHELL_THEME_FILE");
        let prev_f = env::var_os("NFUA_SHELL_FONTS_FILE");
        let prev_r = env::var_os("NFUA_SHELL_FONT_ROLES_FILE");
        let prev_a = env::var_os(crate::a11y::A11Y_FILE_ENV);
        unsafe {
            env::set_var("NFUA_SHELL_THEME_FILE", &theme_p);
            env::set_var("NFUA_SHELL_FONTS_FILE", &fonts_p);
            env::set_var("NFUA_SHELL_FONT_ROLES_FILE", &roles_p);
            env::set_var(crate::a11y::A11Y_FILE_ENV, &a11y_p);
        }

        let mut cache = ThemeCache::new();
        assert_eq!(cache.modern_palette(), crate::modern_ui::ModernPaletteId::TitaniumNeon);
        assert!(!cache.refresh(), "unchanged files must not trigger repaint");

        // Switch modern_palette only (apps/shell/accent/ui_style unchanged)
        let mut p1 = Map::new();
        p1.insert("modern_palette".into(), json!("oled_obsidian"));
        config::merge_write(&theme_p, &p1, &[], true).unwrap();
        assert!(cache.refresh(), "switching modern_palette must trigger live repaint");
        assert_eq!(cache.modern_palette(), crate::modern_ui::ModernPaletteId::OledObsidian);
        assert!(!cache.refresh(), "second refresh without changes must be quiet");

        // Add modern_colors override
        let mut p2 = Map::new();
        p2.insert("modern_colors".into(), json!({"card": "#1b1c24"}));
        config::merge_write(&theme_p, &p2, &[], true).unwrap();
        assert!(cache.refresh(), "setting modern_colors must trigger live repaint");
        assert!(!cache.refresh());

        // Clear modern_colors override
        config::merge_write(&theme_p, &Map::new(), &["modern_colors"], true).unwrap();
        assert!(cache.refresh(), "clearing modern_colors must trigger live repaint");
        assert!(!cache.refresh());

        let restore = |k: &str, v: Option<std::ffi::OsString>| match v {
            Some(val) => unsafe { env::set_var(k, val) },
            None => unsafe { env::remove_var(k) },
        };
        restore("NFUA_SHELL_THEME_FILE", prev_t);
        restore("NFUA_SHELL_FONTS_FILE", prev_f);
        restore("NFUA_SHELL_FONT_ROLES_FILE", prev_r);
        restore(crate::a11y::A11Y_FILE_ENV, prev_a);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_theme_cache_reloads_a11y_color_vision_gate() {
        let _env_guard = lock_theme_env_for_test();
        let _a11y_guard = crate::a11y::lock_gate_for_test();
        let theme_p = temp_file("theme.json");
        let dir = theme_p.parent().unwrap().to_path_buf();
        let fonts_p = dir.join("fonts.json");
        let roles_p = dir.join("font-roles.json");
        let a11y_p = dir.join("a11y.json");

        let prev_t = env::var_os("NFUA_SHELL_THEME_FILE");
        let prev_f = env::var_os("NFUA_SHELL_FONTS_FILE");
        let prev_r = env::var_os("NFUA_SHELL_FONT_ROLES_FILE");
        let prev_a = env::var_os(crate::a11y::A11Y_FILE_ENV);
        unsafe {
            env::set_var("NFUA_SHELL_THEME_FILE", &theme_p);
            env::set_var("NFUA_SHELL_FONTS_FILE", &fonts_p);
            env::set_var("NFUA_SHELL_FONT_ROLES_FILE", &roles_p);
            env::set_var(crate::a11y::A11Y_FILE_ENV, &a11y_p);
        }

        // Start with default (color filter off)
        let mut cfg = crate::a11y::A11yConfig::default();
        crate::a11y::save_to(&a11y_p, &cfg).unwrap();
        crate::a11y::apply_config_to_gate(&cfg);
        assert_eq!(crate::a11y::active_color_filter(), None);

        let mut cache = ThemeCache::new();
        assert!(!cache.refresh());

        // Enable Deuteranopia color-vision filter in a11y.json -> ThemeCache live-reloads gate
        cfg.color_vision_mode = crate::a11y::ColorVisionMode::Deuteranopia;
        cfg.color_vision_strength = 80;
        crate::a11y::save_to(&a11y_p, &cfg).unwrap();
        assert!(cache.refresh(), "a11y.json change must make ThemeCache::refresh() return true");
        assert_eq!(
            crate::a11y::active_color_filter(),
            Some((crate::a11y::ColorVisionMode::Deuteranopia, 80))
        );
        assert!(!cache.refresh(), "unchanged a11y.json must not retrigger");

        // Disable filter again -> gate clears cleanly
        cfg.color_vision_mode = crate::a11y::ColorVisionMode::Off;
        crate::a11y::save_to(&a11y_p, &cfg).unwrap();
        assert!(cache.refresh());
        assert_eq!(crate::a11y::active_color_filter(), None);

        let restore = |k: &str, v: Option<std::ffi::OsString>| match v {
            Some(val) => unsafe { env::set_var(k, val) },
            None => unsafe { env::remove_var(k) },
        };
        restore("NFUA_SHELL_THEME_FILE", prev_t);
        restore("NFUA_SHELL_FONTS_FILE", prev_f);
        restore("NFUA_SHELL_FONT_ROLES_FILE", prev_r);
        restore(crate::a11y::A11Y_FILE_ENV, prev_a);
        crate::a11y::apply_config_to_gate(&crate::a11y::A11yConfig::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_window_shadows_defaults_off_and_respects_explicit_bool() {
        let f = temp_file("theme.json");
        assert!(!window_shadows_from(&f), "missing file defaults window_shadows=false");

        fs::write(&f, r#"{"apps":"dark","shell":"dark"}"#).unwrap();
        assert!(!window_shadows_from(&f), "legacy theme.json without key keeps window_shadows=false");

        fs::write(&f, r#"{"window_shadows":true}"#).unwrap();
        assert!(window_shadows_from(&f));

        fs::write(&f, r#"{"window_shadows":false}"#).unwrap();
        assert!(!window_shadows_from(&f));

        fs::write(&f, "not json").unwrap();
        assert!(!window_shadows_from(&f));

        let _ = fs::remove_dir_all(f.parent().unwrap());
    }
}
