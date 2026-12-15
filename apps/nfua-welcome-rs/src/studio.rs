//! Step 2: Look & Style (NFUA Studio presets, folder/icon style, bundled 4K wallpapers) and the
//! four independent layout controls, in the same order and wording as Desktop Personalize:
//!   1. `Taskbar alignment` (`Left` | `Centered`) -> taskbar `alignment`
//!   2. `Corners` (`Sharp (Square)` | `Small` | `Medium` | `Large`) -> frames `corner_radius`
//!   3. `Shell UI style` (`Classic` | `Titanium Neon`) -> `theme.json` `ui_style`
//!   4. `Start menu style` (`Classic (2-column)` | `Modern (Grid)`) -> startmenu `layout`
//!
//! Each control writes only its own key in its own file, so any mix works.

use crate::safety::{self, Refused, CFG_APP};
use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self, UiStyle};
use nfua_common_rs::themes_gallery::{self, ThemePreset};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const NAME: &str = "Welcome look";
pub const DEFAULT_WALLPAPER_ID: &str = "nfua-crimson-chevron-4k";

pub const ACCENTS: &[&str] = &[
    "#0078d7", "#0063b1", "#8764b8", "#b146c2", "#e3008c", "#c30052", "#e81123", "#ca5010",
    "#ff8c00", "#986f0b", "#10893e", "#00b294", "#038387", "#2d7d9a", "#515c6b", "#69797e",
];

#[derive(Debug, Clone, Copy)]
pub struct UiStyleSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub desc: &'static str,
}

pub const UI_STYLES: &[UiStyleSpec] = &[
    UiStyleSpec {
        id: "classic",
        title: "Classic",
        desc: "Classic flyouts, Search, Action Center & menus",
    },
    UiStyleSpec {
        id: "modern",
        title: "Titanium Neon",
        desc: "Plush rounded floating Search, Action Center, Flyouts, Context Menus & high-contrast armor cards",
    },
];

#[derive(Debug, Clone, Copy)]
pub struct LiveWallpaperSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub subtitle: &'static str,
}

pub const LIVE_WALLPAPERS: &[LiveWallpaperSpec] = &[
    LiveWallpaperSpec {
        id: "off",
        title: "Off",
        subtitle: "Static 4K wallpaper",
    },
    LiveWallpaperSpec {
        id: "hue-shift",
        title: "Hue-Shift",
        subtitle: "Ambient color cycling on your wallpaper",
    },
    LiveWallpaperSpec {
        id: "aurora-silk",
        title: "Aurora Silk",
        subtitle: "Ambient flowing neon waves",
    },
    LiveWallpaperSpec {
        id: "polyhedra",
        title: "Polyhedra",
        subtitle: "Morphing Kepler star solids",
    },
    LiveWallpaperSpec {
        id: "midnight-rain",
        title: "Midnight Rain",
        subtitle: "Neon bokeh rain over midnight street",
    },
    LiveWallpaperSpec {
        id: "sakura-night",
        title: "Sakura Night",
        subtitle: "Cherry blossom petals under full moon",
    },
    LiveWallpaperSpec {
        id: "twilight-comets",
        title: "Twilight Comets",
        subtitle: "Glowing comet over starry dusk sky",
    },
    LiveWallpaperSpec {
        id: "cozy-embers",
        title: "Cozy Embers",
        subtitle: "Warm hearth glow and swirling sparks",
    },
    LiveWallpaperSpec {
        id: "synthwave-grid",
        title: "Synthwave Grid",
        subtitle: "Retro sunset horizon and neon grid",
    },
    LiveWallpaperSpec {
        id: "bioluminescent",
        title: "Bioluminescent",
        subtitle: "Deep ocean caustics and glowing plankton",
    },
    LiveWallpaperSpec {
        id: "digital-rain",
        title: "Digital Rain",
        subtitle: "Crisp 4K cascading cipher glyphs",
    },
    LiveWallpaperSpec {
        id: "constellation",
        title: "Constellation",
        subtitle: "Cursor-reactive neon star web",
    },
    LiveWallpaperSpec {
        id: "solar-system",
        title: "Solar System",
        subtitle: "Orbiting planets around an animated Sun",
    },
];

/// Flagship preset IDs highlighted in Welcome's 1-click quick setup.
#[cfg(test)]
pub const FLAGSHIP_THEME_IDS: [&str; 6] = [
    "nfua-obsidian",
    "midnight-neon",
    "warm-cream",
    "sakura-pastel",
    "esports-stealth",
    "classic-sharp",
];

/// Five signature themes shown as a single calm row on Step 2 (Look & Style).
pub const SIGNATURE_THEME_IDS: [&str; 5] = [
    "nfua-obsidian",
    "midnight-neon",
    "warm-cream",
    "esports-stealth",
    "classic-sharp",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShowcaseWallpaperKind {
    StaticAsset(&'static str),
    LiveScene {
        scene: &'static str,
        color: &'static str,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct ShowcaseWallpaperSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub short_title: &'static str,
    pub subtitle: &'static str,
    pub kind: ShowcaseWallpaperKind,
    pub badge_rgb: (u8, u8, u8),
}

/// Curated 4K static & live-wallpaper quick-toggle showcase pills exposed in Welcome.
pub const SHOWCASE_WALLPAPERS: &[ShowcaseWallpaperSpec] = &[
    ShowcaseWallpaperSpec {
        id: "crimson-chevron",
        title: "Crimson Chevron (0% CPU)",
        short_title: "Crimson Chevron (0% CPU)",
        subtitle: "Static 4K geometric flagship (0% CPU/GPU)",
        kind: ShowcaseWallpaperKind::StaticAsset("nfua-crimson-chevron-4k"),
        badge_rgb: (0xc4, 0x1e, 0x3a),
    },
    ShowcaseWallpaperSpec {
        id: "aurora-borealis",
        title: "Aurora Borealis",
        short_title: "Aurora Borealis",
        subtitle: "Northern Lights auroral curtains",
        kind: ShowcaseWallpaperKind::LiveScene {
            scene: "aurora-silk",
            color: "borealis",
        },
        badge_rgb: (0x14, 0xf1, 0x95),
    },
    ShowcaseWallpaperSpec {
        id: "twilight-comets",
        title: "Twilight Comets",
        short_title: "Twilight Comets",
        subtitle: "Glowing comet over starry dusk sky",
        kind: ShowcaseWallpaperKind::LiveScene {
            scene: "twilight-comets",
            color: "default",
        },
        badge_rgb: (0x38, 0xb6, 0xff),
    },
    ShowcaseWallpaperSpec {
        id: "midnight-rain",
        title: "Midnight Rain",
        short_title: "Midnight Rain",
        subtitle: "Neon bokeh rain over midnight street",
        kind: ShowcaseWallpaperKind::LiveScene {
            scene: "midnight-rain",
            color: "default",
        },
        badge_rgb: (0x63, 0x66, 0xf1),
    },
    ShowcaseWallpaperSpec {
        id: "sakura-night",
        title: "Sakura Night",
        short_title: "Sakura Night",
        subtitle: "Cherry blossom petals under full moon",
        kind: ShowcaseWallpaperKind::LiveScene {
            scene: "sakura-night",
            color: "default",
        },
        badge_rgb: (0xf4, 0x72, 0xb6),
    },
];

/// Control 1 — taskbar alignment (`taskbar/config.json` `alignment`): stored word and label.
pub const TASKBAR_ALIGNMENTS: &[(&str, &str)] = &[("left", "Left"), ("center", "Centered")];

/// Control 4 — Start menu layout (`startmenu/config.json` `layout`): stored word and label.
pub const START_MENU_LAYOUTS: &[(&str, &str)] =
    &[("classic", "Classic (2-column)"), ("modern", "Modern (Grid)")];

#[derive(Debug, Clone, Copy)]
pub struct FolderStyleSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub icon_style: &'static str,
}

pub const FOLDER_STYLES: &[FolderStyleSpec] = &[
    FolderStyleSpec {
        id: "classic",
        title: "Classic / Rounded",
        icon_style: "line",
    },
    FolderStyleSpec {
        id: "esports",
        title: "Esports",
        icon_style: "sharp",
    },
];

#[derive(Debug, Clone, Copy)]
pub struct CornerRadiusSpec {
    pub value: i32,
    pub title: &'static str,
}

pub const CORNER_RADII: &[CornerRadiusSpec] = &[
    CornerRadiusSpec { value: 0, title: "Sharp (Square)" },
    CornerRadiusSpec { value: 4, title: "Small" },
    CornerRadiusSpec { value: 8, title: "Medium" },
    CornerRadiusSpec { value: 12, title: "Large" },
];

pub const BUNDLED_WALLPAPERS: &[(&str, &str, &str)] = &[
    ("nfua-crimson-chevron-4k", "Crimson Chevron", "Ruby geometric"),
    ("nfua-midnight-silk-4k", "Midnight Silk", "Deep indigo waves"),
    ("nfua-ember-ridge-4k", "Ember Ridge", "Warm obsidian glow"),
    ("nfua-emerald-blade-4k", "Emerald Blade", "Crisp dark teal"),
    ("nfua-amethyst-eclipse-4k", "Amethyst Eclipse", "Violet horizon"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WallpaperInfo {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LookState {
    pub available: bool,
    pub presets: Vec<String>,
    pub mode: String,
    pub accent: String,
    pub accent_surfaces: bool,
    pub ui_style: String,
    /// `left` or `center` (`taskbar/config.json` `alignment`).
    pub taskbar_alignment: String,
    /// `classic` or `modern` (`startmenu/config.json` `layout`).
    pub startmenu_layout: String,
    pub folder_icons_available: bool,
    pub folder_icons: String,
    pub icon_style_available: bool,
    pub icon_style: String,
    pub corner_radius_available: bool,
    pub corner_radius: i32,
    pub live_wallpaper: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LookChoice {
    pub preset: String,
    pub mode: Option<String>,
    pub accent: Option<String>,
    pub accent_surfaces: Option<bool>,
    pub ui_style: Option<String>,
    pub taskbar_alignment: Option<String>,
    pub startmenu_layout: Option<String>,
    pub wallpaper: Option<String>,
    pub live_wallpaper: Option<String>,
    pub folder_icons: Option<String>,
    pub corner_radius: Option<i32>,
}

pub fn desktop_config_path() -> PathBuf {
    paths::config_dir("desktop")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua/desktop"))
        .join("config.json")
}

pub fn current_ui_style() -> UiStyle {
    theme::ui_style()
}

/// Atomically merge `"ui_style"` into a `theme.json` path (fence-checked; preserves sibling keys).
pub fn merge_ui_style_file(path: &Path, style: UiStyle) -> Result<(), Refused> {
    safety::check_write(path)?;
    let mut obj = Map::new();
    obj.insert("ui_style".into(), json!(style.as_str()));
    config::merge_write(path, &obj, &[], true).map_err(Refused)?;
    Ok(())
}

/// Gated 1-click writer for global shell UI design (`~/.config/nfua/shell/theme.json`).
pub fn write_ui_style(style: UiStyle) -> Result<(), Refused> {
    safety::require()?;
    merge_ui_style_file(&theme::theme_file(), style)?;
    if let Some(cmd) = safety::app_command("nfua-frames") {
        let argv = vec![
            cmd.to_string_lossy().into_owned(),
            "--sync-accent".to_string(),
        ];
        let _ = safety::spawn_detached(&argv);
    }
    Ok(())
}

pub fn is_valid_live_wallpaper(id: &str) -> bool {
    let low = id.trim().to_ascii_lowercase();
    LIVE_WALLPAPERS.iter().any(|lw| lw.id == low)
}

pub fn read_live_wallpaper_from(path: &Path) -> String {
    let map = config::read(path);
    let raw = config::get_in(&map, "wallpaper.live")
        .and_then(Value::as_str)
        .unwrap_or("off")
        .trim()
        .to_ascii_lowercase();
    if is_valid_live_wallpaper(&raw) {
        raw
    } else {
        "off".to_string()
    }
}

pub fn current_live_wallpaper() -> String {
    read_live_wallpaper_from(&desktop_config_path())
}

pub fn read_live_color_from(path: &Path) -> String {
    let map = config::read(path);
    config::get_in(&map, "wallpaper.live_color")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .trim()
        .to_ascii_lowercase()
}

pub fn current_live_color() -> String {
    read_live_color_from(&desktop_config_path())
}

pub fn read_wallpaper_mode_from(path: &Path) -> String {
    let map = config::read(path);
    config::get_in(&map, "wallpaper.mode")
        .and_then(Value::as_str)
        .unwrap_or("picture")
        .trim()
        .to_ascii_lowercase()
}

pub fn current_wallpaper_mode() -> String {
    read_wallpaper_mode_from(&desktop_config_path())
}

/// Atomically merge `"wallpaper.live"` into a desktop `config.json` path (fence-checked; preserves sibling keys).
pub fn merge_live_wallpaper_file(path: &Path, live_id: &str) -> Result<(), Refused> {
    let low = live_id.trim().to_ascii_lowercase();
    if !is_valid_live_wallpaper(&low) {
        return Err(Refused(
            "live_wallpaper must be one of: off, hue-shift, aurora-silk, polyhedra, midnight-rain, sakura-night, twilight-comets, cozy-embers, synthwave-grid, bioluminescent, digital-rain, constellation, solar-system".to_string(),
        ));
    }
    safety::check_write(path)?;
    let mut obj = Map::new();
    obj.insert("wallpaper.live".into(), json!(low));
    config::merge_write(path, &obj, &[], true).map_err(Refused)?;
    Ok(())
}

/// Gated writer for Live Wallpaper (`~/.config/nfua/desktop/config.json` -> `wallpaper.live`).
pub fn write_live_wallpaper(live_id: &str) -> Result<(), Refused> {
    safety::require()?;
    merge_live_wallpaper_file(&desktop_config_path(), live_id)
}

/// All curated built-in theme presets (`themes_gallery::all_themes()`).
pub fn curated_themes() -> &'static [ThemePreset] {
    themes_gallery::all_themes()
}

/// Curated flagship presets highlighted on Welcome's first step.
#[cfg(test)]
pub fn flagship_themes() -> Vec<&'static ThemePreset> {
    FLAGSHIP_THEME_IDS
        .iter()
        .filter_map(|id| themes_gallery::find_theme(id))
        .collect()
}

/// Five signature theme presets shown on Step 2 (Look & Style).
pub fn signature_themes() -> Vec<&'static ThemePreset> {
    SIGNATURE_THEME_IDS
        .iter()
        .filter_map(|id| themes_gallery::find_theme(id))
        .collect()
}

/// Return the currently persisted preset id from `shell/theme.json`, if any.
pub fn active_theme_preset_id() -> Option<String> {
    themes_gallery::active_theme_id()
}

/// NFUA config root (`$XDG_CONFIG_HOME/nfua`).
pub fn config_root_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join(paths::ROOT)
}

fn check_theme_write_paths(config_root: &Path) -> Result<(), Refused> {
    safety::check_write(&config_root.join("shell").join("theme.json"))?;
    safety::check_write(&config_root.join("frames").join("config.json"))?;
    safety::check_write(&config_root.join("taskbar").join("config.json"))?;
    safety::check_write(&config_root.join("desktop").join("config.json"))?;
    Ok(())
}

/// Fence-checked helper to apply a curated [`ThemePreset`] into an explicit `config_root`.
#[cfg(test)]
pub fn apply_theme_preset_fenced(preset: &ThemePreset, config_root: &Path) -> Result<(), Refused> {
    check_theme_write_paths(config_root)?;
    themes_gallery::apply_theme_to_config_dir(preset, config_root).map_err(Refused)?;
    Ok(())
}

/// Gated 1-click theme applier calling `nfua_common_rs::themes_gallery::apply_theme(preset)`.
pub fn apply_theme_preset(preset: &ThemePreset) -> Result<(), Refused> {
    safety::require()?;
    let root = config_root_dir();
    check_theme_write_paths(&root)?;
    themes_gallery::apply_theme(preset).map_err(Refused)?;
    Ok(())
}

/// Find a showcase 4K / live wallpaper quick-toggle entry by id.
pub fn find_showcase_wallpaper(id: &str) -> Option<&'static ShowcaseWallpaperSpec> {
    let needle = id.trim();
    SHOWCASE_WALLPAPERS
        .iter()
        .find(|s| s.id.eq_ignore_ascii_case(needle))
}

/// Infer active showcase quick-toggle pill id from desktop config values.
pub fn detect_showcase_id(
    mode: &str,
    live: &str,
    live_color: &str,
    wallpaper_path_or_id: &str,
) -> Option<&'static str> {
    let live_low = live.trim().to_ascii_lowercase();
    let color_low = live_color.trim().to_ascii_lowercase();
    let mode_low = mode.trim().to_ascii_lowercase();
    if mode_low != "color" && live_low != "off" && !live_low.is_empty() {
        return match live_low.as_str() {
            "aurora-silk" if color_low == "borealis" => Some("aurora-borealis"),
            "twilight-comets" => Some("twilight-comets"),
            "midnight-rain" => Some("midnight-rain"),
            "sakura-night" => Some("sakura-night"),
            _ => None,
        };
    }
    if mode_low == "picture"
        && (live_low == "off" || live_low.is_empty())
        && wallpaper_path_or_id.contains(DEFAULT_WALLPAPER_ID)
    {
        return Some("crimson-chevron");
    }
    None
}

/// Current active showcase wallpaper id from desktop config, if it matches one of the 5 pills.
pub fn current_showcase_wallpaper_id() -> Option<&'static str> {
    let p = desktop_config_path();
    let map = config::read(&p);
    let mode = config::get_in(&map, "wallpaper.mode")
        .and_then(Value::as_str)
        .unwrap_or("picture");
    let live = config::get_in(&map, "wallpaper.live")
        .and_then(Value::as_str)
        .unwrap_or("off");
    let live_color = config::get_in(&map, "wallpaper.live_color")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let img = config::get_in(&map, "wallpaper.image")
        .and_then(Value::as_str)
        .unwrap_or("");
    detect_showcase_id(mode, live, live_color, img)
}

/// Atomically merge a showcase 4K / live wallpaper preset into `desktop/config.json`.
/// Preserves unrelated sibling keys; checked against `NFUA_WELCOME_FENCE`.
pub fn merge_showcase_wallpaper_file(
    path: &Path,
    spec_id: &str,
) -> Result<(&'static ShowcaseWallpaperSpec, Option<String>), Refused> {
    let spec = find_showcase_wallpaper(spec_id)
        .ok_or_else(|| Refused(format!("unknown showcase wallpaper: {spec_id:?}")))?;
    safety::check_write(path)?;
    let mut obj = Map::new();
    obj.insert("wallpaper_hue_shift".into(), json!("off"));
    let resolved_img = match spec.kind {
        ShowcaseWallpaperKind::StaticAsset(stem) => {
            let resolved = resolve_wallpaper(stem).unwrap_or_else(|| {
                themes_gallery::resolve_static_wallpaper_path(&format!("{stem}.jpg"))
            });
            obj.insert("wallpaper.mode".into(), json!("picture"));
            obj.insert("wallpaper.image".into(), json!(resolved));
            obj.insert("wallpaper.style".into(), json!("fill"));
            obj.insert("wallpaper.live".into(), json!("off"));
            Some(resolved)
        }
        ShowcaseWallpaperKind::LiveScene { scene, color } => {
            obj.insert("wallpaper.mode".into(), json!("live"));
            obj.insert("wallpaper.live".into(), json!(scene));
            obj.insert("wallpaper.live_color".into(), json!(color));
            None
        }
    };
    config::merge_write(path, &obj, &[], true).map_err(Refused)?;
    Ok((spec, resolved_img))
}

/// Gated 1-click writer for a showcase wallpaper quick-toggle pill.
pub fn write_showcase_wallpaper(
    spec_id: &str,
) -> Result<(&'static ShowcaseWallpaperSpec, Option<String>), Refused> {
    safety::require()?;
    let res = merge_showcase_wallpaper_file(&desktop_config_path(), spec_id)?;
    if !paths::in_test() && !paths::in_automation() {
        theme::reload_shell_daemons(&["nfua-desktop"]);
    }
    Ok(res)
}

/// `~/.config/nfua/frames/config.json`: the window-frame look (`corner_radius`, ...).
pub fn frames_config_path() -> PathBuf {
    paths::config_dir("frames")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua/frames"))
        .join("config.json")
}

/// Allowed window-corner radii (logical px).
pub const CORNER_VALUES: &[i32] = &[0, 4, 8, 12];

/// Current `corner_radius` in a frames `config.json` (missing / out of range = square, 0).
pub fn read_corner_radius_from(path: &Path) -> i32 {
    let map = config::read(path);
    config::get_in(&map, "corner_radius")
        .and_then(Value::as_i64)
        .filter(|v| (0..=12).contains(v))
        .map(|v| v as i32)
        .unwrap_or(0)
}

/// Atomically merge `"corner_radius"` into a frames `config.json` (fence-checked; keeps siblings).
pub fn merge_corner_radius_file(path: &Path, radius: i32) -> Result<(), Refused> {
    if !CORNER_VALUES.contains(&radius) {
        return Err(Refused("corner_radius must be one of: 0, 4, 8, 12".to_string()));
    }
    safety::check_write(path)?;
    let mut obj = Map::new();
    obj.insert("corner_radius".into(), json!(radius));
    config::merge_write(path, &obj, &[], true).map_err(Refused)?;
    Ok(())
}

/// Gated writer for window corners: writes the frames config directly (the window manager
/// watches it), then asks a running `nfua-wm` to reload. Best effort: no window manager or an
/// older one that does not know `--reload` just picks the file up at its next start.
pub fn write_corner_radius(radius: i32) -> Result<(), Refused> {
    safety::require()?;
    merge_corner_radius_file(&frames_config_path(), radius)?;
    if let Some(cmd) = safety::app_command("nfua-wm") {
        let _ = safety::spawn_detached(&[cmd.to_string_lossy().into_owned(), "--reload".to_string()]);
    }
    Ok(())
}

/// Atomically point a desktop `config.json` at a picture (`wallpaper.mode = "picture"`,
/// `wallpaper.image = path`; fence-checked; keeps sibling keys such as `wallpaper.live`).
pub fn merge_wallpaper_file(path: &Path, image: &str) -> Result<(), Refused> {
    if image.trim().is_empty() {
        return Err(Refused("wallpaper path is empty".to_string()));
    }
    safety::check_write(path)?;
    let mut obj = Map::new();
    obj.insert("wallpaper.mode".into(), json!("picture"));
    obj.insert("wallpaper.image".into(), json!(image));
    config::merge_write(path, &obj, &[], true).map_err(Refused)?;
    Ok(())
}

/// Gated writer for the desktop picture (`~/.config/nfua/desktop/config.json`). A running
/// `nfua-desktop` watches that file and repaints at once.
pub fn write_wallpaper(image: &str) -> Result<(), Refused> {
    safety::require()?;
    merge_wallpaper_file(&desktop_config_path(), image)
}

fn app_config_path(app: &str) -> PathBuf {
    paths::config_dir(app)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(app))
        .join("config.json")
}

/// `~/.config/nfua/taskbar/config.json` (`alignment`, ...).
pub fn taskbar_config_path() -> PathBuf {
    app_config_path("taskbar")
}

/// `~/.config/nfua/startmenu/config.json` (`layout`, ...).
pub fn startmenu_config_path() -> PathBuf {
    app_config_path("startmenu")
}

/// A known taskbar alignment word (`left` / `center`; `centre` / `centered` accepted), else `None`.
pub fn parse_taskbar_alignment(s: &str) -> Option<&'static str> {
    match s.trim().to_ascii_lowercase().as_str() {
        "left" => Some("left"),
        "center" | "centre" | "centered" | "centred" => Some("center"),
        _ => None,
    }
}

/// A known Start menu layout word (`classic` / `modern`), else `None`.
pub fn parse_startmenu_layout(s: &str) -> Option<&'static str> {
    START_MENU_LAYOUTS
        .iter()
        .map(|(id, _)| *id)
        .find(|id| id.eq_ignore_ascii_case(s.trim()))
}

/// Current `alignment` in a taskbar `config.json` (missing / unknown = `center`, the taskbar default).
pub fn read_taskbar_alignment_from(path: &Path) -> String {
    let map = config::read(path);
    config::get_in(&map, "alignment")
        .and_then(Value::as_str)
        .and_then(parse_taskbar_alignment)
        .unwrap_or("center")
        .to_string()
}

/// Current `layout` in a startmenu `config.json` (missing / unknown = `classic`, the Start menu default).
pub fn read_startmenu_layout_from(path: &Path) -> String {
    let map = config::read(path);
    config::get_in(&map, "layout")
        .and_then(Value::as_str)
        .and_then(parse_startmenu_layout)
        .unwrap_or("classic")
        .to_string()
}

/// Atomically merge one top-level key into an app `config.json` (fence-checked; keeps siblings).
fn merge_key_file(path: &Path, key: &str, val: Value) -> Result<(), Refused> {
    safety::check_write(path)?;
    let mut obj = Map::new();
    obj.insert(key.into(), val);
    config::merge_write(path, &obj, &[], true).map_err(Refused)?;
    Ok(())
}

/// Atomically merge `"alignment"` into a taskbar `config.json`. Touches nothing else: not the
/// taskbar look (`style`), not the Start menu, not the shell UI style.
pub fn merge_taskbar_alignment_file(path: &Path, align: &str) -> Result<(), Refused> {
    let a = parse_taskbar_alignment(align)
        .ok_or_else(|| Refused("taskbar_alignment must be one of: left, center".to_string()))?;
    merge_key_file(path, "alignment", json!(a))
}

/// Atomically merge `"layout"` into a startmenu `config.json`. Touches nothing else.
pub fn merge_startmenu_layout_file(path: &Path, layout: &str) -> Result<(), Refused> {
    let l = parse_startmenu_layout(layout)
        .ok_or_else(|| Refused("startmenu_layout must be one of: classic, modern".to_string()))?;
    merge_key_file(path, "layout", json!(l))
}

/// Ask a running NFUA app to pick up one key at once (`<app> --set key=value`). Best effort: an
/// app that is not installed or not running reads its config file at its next start.
fn notify_app_set(app: &str, key: &str, val: &str) {
    if let Some(cmd) = safety::app_command(app) {
        let _ = safety::spawn_detached(&[
            cmd.to_string_lossy().into_owned(),
            "--set".to_string(),
            format!("{key}={val}"),
        ]);
    }
}

/// Gated live writer for control 1 (taskbar `alignment` only).
pub fn write_taskbar_alignment(align: &str) -> Result<(), Refused> {
    safety::require()?;
    merge_taskbar_alignment_file(&taskbar_config_path(), align)?;
    if let Some(a) = parse_taskbar_alignment(align) {
        notify_app_set("nfua-taskbar", "alignment", a);
    }
    Ok(())
}

/// Gated live writer for control 4 (Start menu `layout` only).
pub fn write_startmenu_layout(layout: &str) -> Result<(), Refused> {
    safety::require()?;
    merge_startmenu_layout_file(&startmenu_config_path(), layout)?;
    if let Some(l) = parse_startmenu_layout(layout) {
        notify_app_set("nfua-startmenu", "layout", l);
    }
    Ok(())
}

pub fn icon_style_for_folder_style(folder_style: &str) -> Option<&'static str> {
    FOLDER_STYLES
        .iter()
        .find(|f| f.id == folder_style)
        .map(|f| f.icon_style)
}

pub fn wallpaper_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(env_dir) = safety::test_env("NFUA_WELCOME_BACKGROUNDS") {
        dirs.push(PathBuf::from(env_dir));
    }
    dirs.push(PathBuf::from("/usr/share/backgrounds/nfua"));
    // Check sibling nfua-backgrounds artwork folder if present in a local source checkout
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().take(6) {
            let cand = anc.join("nfua-backgrounds/artwork");
            if cand.is_dir() {
                dirs.push(cand);
                break;
            }
        }
    }
    let xdg_data_dir = paths::xdg_base(XdgKind::Data).join("backgrounds/nfua");
    if xdg_data_dir.is_dir() {
        dirs.push(xdg_data_dir);
    }
    dirs.into_iter().filter(|d| d.is_dir()).collect()
}

pub fn wallpapers() -> Vec<WallpaperInfo> {
    let dirs = wallpaper_dirs();
    let mut out = Vec::new();
    for &(wid, title, sub) in BUNDLED_WALLPAPERS {
        let mut found = None;
        for d in &dirs {
            for ext in [".png", ".jpg", ".jpeg"] {
                let cand = d.join(format!("{wid}{ext}"));
                if cand.is_file() {
                    found = Some(cand);
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        if let Some(p) = found {
            out.push(WallpaperInfo {
                id: wid.to_string(),
                title: title.to_string(),
                subtitle: sub.to_string(),
                path: p.to_string_lossy().into_owned(),
            });
        }
    }
    out
}

pub fn default_wallpaper_path() -> Option<String> {
    let ws = wallpapers();
    ws.iter()
        .find(|w| w.id == DEFAULT_WALLPAPER_ID)
        .or_else(|| ws.first())
        .map(|w| w.path.clone())
}

pub fn resolve_wallpaper(val: &str) -> Option<String> {
    let s = val.trim();
    if s.is_empty() {
        return None;
    }
    let expanded = if let Some(rest) = s.strip_prefix("~/") {
        paths::home_dir().join(rest)
    } else {
        PathBuf::from(s)
    };
    if expanded.is_file() {
        return Some(expanded.to_string_lossy().into_owned());
    }
    wallpapers()
        .into_iter()
        .find(|w| w.id == s)
        .map(|w| w.path)
}

fn is_hex_color(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 7 && b[0] == b'#' && b[1..].iter().all(|c| c.is_ascii_hexdigit())
}

pub fn normal(choice: &LookChoice) -> Result<LookChoice, String> {
    let mut c = choice.clone();
    if let Some(ref m) = c.mode {
        if m != "light" && m != "dark" {
            return Err("mode must be light or dark".to_string());
        }
    }
    if let Some(ref a) = c.accent {
        if !is_hex_color(a) {
            return Err("accent must be #rrggbb".to_string());
        }
        c.accent = Some(a.to_ascii_lowercase());
    }
    if let Some(ref us) = c.ui_style {
        let parsed = UiStyle::from_str_opt(us)
            .ok_or_else(|| "ui_style must be one of: classic, modern".to_string())?;
        c.ui_style = Some(parsed.as_str().to_string());
    }
    if let Some(ref a) = c.taskbar_alignment {
        let parsed = parse_taskbar_alignment(a)
            .ok_or_else(|| "taskbar_alignment must be one of: left, center".to_string())?;
        c.taskbar_alignment = Some(parsed.to_string());
    }
    if let Some(ref l) = c.startmenu_layout {
        let parsed = parse_startmenu_layout(l)
            .ok_or_else(|| "startmenu_layout must be one of: classic, modern".to_string())?;
        c.startmenu_layout = Some(parsed.to_string());
    }
    if let Some(ref wp) = c.wallpaper {
        let resolved = resolve_wallpaper(wp)
            .ok_or_else(|| format!("wallpaper not found: {wp:?}"))?;
        c.wallpaper = Some(resolved);
    }
    if let Some(ref lw) = c.live_wallpaper {
        let low = lw.trim().to_ascii_lowercase();
        if !is_valid_live_wallpaper(&low) {
            return Err("live_wallpaper must be one of: off, hue-shift, aurora-silk, polyhedra, midnight-rain, sakura-night, twilight-comets, cozy-embers, synthwave-grid, bioluminescent, digital-rain, constellation, solar-system".to_string());
        }
        c.live_wallpaper = Some(low);
    }
    if let Some(ref fi) = c.folder_icons {
        let low = fi.trim().to_ascii_lowercase();
        if !FOLDER_STYLES.iter().any(|f| f.id == low) {
            return Err("folder_icons must be one of: classic, esports".to_string());
        }
        c.folder_icons = Some(low);
    }
    if let Some(cr) = c.corner_radius {
        if !CORNER_RADII.iter().any(|r| r.value == cr) {
            return Err("corner_radius must be one of: 0, 4, 8, 12".to_string());
        }
    }
    Ok(c)
}

pub fn has_studio_parts(c: &LookChoice) -> bool {
    !c.preset.is_empty()
        || c.mode.is_some()
        || c.accent.is_some()
        || c.accent_surfaces.is_some()
}

pub fn is_empty(c: &LookChoice) -> bool {
    !has_studio_parts(c)
        && c.wallpaper.is_none()
        && c.ui_style.is_none()
        && c.taskbar_alignment.is_none()
        && c.startmenu_layout.is_none()
        && c.live_wallpaper.is_none()
        && c.folder_icons.is_none()
        && c.corner_radius.is_none()
}

fn run_json(argv: &[&str]) -> Result<Value, String> {
    let r = safety::run(argv, 60, true).map_err(|e| e.0)?;
    if r.code != 0 {
        let msg = if !r.stderr.trim().is_empty() {
            r.stderr.trim().to_string()
        } else if !r.stdout.trim().is_empty() {
            r.stdout.trim().to_string()
        } else {
            format!("exit {}", r.code)
        };
        return Err(safety::clip_str(&msg, 300).to_string());
    }
    serde_json::from_str::<Value>(&r.stdout)
        .map_err(|_| "NFUA Studio gave no readable answer".to_string())
}

fn query_string_key(app: &str, key: &str, allowed: &[&str], default_val: &str) -> (bool, String) {
    let Some(cmd) = safety::app_command(app) else {
        return (false, default_val.to_string());
    };
    let cs = cmd.to_string_lossy().into_owned();
    if let Ok(r) = safety::run(&[&cs, "--get", key], 20, true) {
        if r.code == 0 {
            let parsed = serde_json::from_str::<Value>(&r.stdout)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| r.stdout.trim().trim_matches('"').trim_matches('\'').to_string());
            let low = parsed.trim().to_ascii_lowercase();
            if allowed.contains(&low.as_str()) {
                return (true, low);
            }
        }
    }
    (true, default_val.to_string())
}

/// Start menu layout, read straight from its config file (Welcome writes the file itself).
pub fn current_startmenu_layout() -> String {
    read_startmenu_layout_from(&startmenu_config_path())
}

/// Taskbar alignment, read straight from its config file (Welcome writes the file itself).
pub fn current_taskbar_alignment() -> String {
    read_taskbar_alignment_from(&taskbar_config_path())
}

pub fn current_folder_icons() -> (bool, String) {
    query_string_key(
        "nfua-explorer",
        "folder_icons",
        &["classic", "esports"],
        "esports",
    )
}

pub fn current_icon_style() -> (bool, String) {
    query_string_key("nfua-settings", "icon_style", &["line", "sharp"], "line")
}

/// Window corners are always available: Welcome writes the frames config itself.
pub fn current_corner_radius() -> (bool, i32) {
    (true, read_corner_radius_from(&frames_config_path()))
}

pub fn now() -> LookState {
    let cmd = safety::app_command("nfua-studio");
    let sm_val = current_startmenu_layout();
    let tb_align = current_taskbar_alignment();
    let (fi_avail, fi_val) = current_folder_icons();
    let (is_avail, is_val) = current_icon_style();
    let (cr_avail, cr_val) = current_corner_radius();
    let cur_ui_style = current_ui_style().as_str().to_string();
    let cur_live_wp = current_live_wallpaper();
    let mut d = LookState {
        available: cmd.is_some(),
        presets: Vec::new(),
        mode: String::new(),
        accent: String::new(),
        accent_surfaces: false,
        ui_style: cur_ui_style,
        taskbar_alignment: tb_align,
        startmenu_layout: sm_val,
        folder_icons_available: fi_avail,
        folder_icons: fi_val,
        icon_style_available: is_avail,
        icon_style: is_val,
        corner_radius_available: cr_avail,
        corner_radius: cr_val,
        live_wallpaper: cur_live_wp,
        error: None,
    };
    let Some(cmd) = cmd else {
        d.error = Some("NFUA Studio is not installed.".to_string());
        return d;
    };
    let cs = cmd.to_string_lossy().into_owned();
    match run_json(&[&cs, "--presets", "--json"]) {
        Ok(pv) => {
            if let Some(arr) = pv.get("presets").and_then(|v| v.as_array()) {
                d.presets = arr
                    .iter()
                    .filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(str::to_string))
                    .collect();
            }
        }
        Err(e) => {
            d.error = Some(e);
            return d;
        }
    }
    match run_json(&[&cs, "--snapshot", "--json"]) {
        Ok(snap) => {
            let parts = snap.get("parts").unwrap_or(&snap);
            d.mode = parts
                .get("mode")
                .and_then(|m| m.get("apps"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let fr = parts.get("frames");
            let tb = parts.get("taskbar");
            d.accent = fr
                .and_then(|f| f.get("accent_color"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            d.accent_surfaces = fr
                .and_then(|f| f.get("accent_border"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || tb
                    .and_then(|t| t.get("accent"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
        }
        Err(e) => {
            d.error = Some(e);
        }
    }
    d
}

fn overlay_parts(mut parts: Map<String, Value>, c: &LookChoice) -> Value {
    if let Some(ref m) = c.mode {
        parts.insert("mode".into(), json!({ "apps": m, "shell": m }));
    }
    if c.accent.is_some() || c.accent_surfaces.is_some() {
        let mut fr = parts
            .get("frames")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        if let Some(ref a) = c.accent {
            fr.insert("accent_color".into(), json!(a));
        }
        if let Some(surf) = c.accent_surfaces {
            fr.insert("accent_border".into(), json!(surf));
            let mut tb = parts
                .get("taskbar")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            tb.insert("accent".into(), json!(surf));
            parts.insert("taskbar".into(), Value::Object(tb));
        }
        parts.insert("frames".into(), Value::Object(fr));
    }
    if let Some(ref wp) = c.wallpaper {
        parts.insert(
            "wallpaper".into(),
            json!({ "mode": "picture", "image": wp, "style": "fill" }),
        );
    }
    Value::Object(parts)
}

fn ensure_private_dir(folder: &Path) -> Result<(), String> {
    if !folder.exists() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)
            .map_err(|e| e.to_string())?;
    }
    let meta = fs::symlink_metadata(folder).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("Refusing symlink or non-directory look preset folder.".to_string());
    }
    let my_uid = unsafe { libc::geteuid() };
    if meta.uid() != my_uid {
        return Err("Refusing preset folder not owned by current user.".to_string());
    }
    fs::set_permissions(folder, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())
}

fn create_private_tmp_look_dir(base: &Path) -> Result<PathBuf, String> {
    if safety::check_write(base).is_err() && base != std::env::temp_dir() {
        fs::create_dir_all(base).map_err(|e| e.to_string())?;
    }
    let mut rnd = [0u8; 8];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut rnd);
    } else {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        rnd = nanos.to_le_bytes();
    }
    let tag: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
    let dir = base.join(format!("nfua-welcome-look-{}-{tag}", std::process::id()));
    DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| e.to_string())?;
    Ok(dir)
}

pub fn build_preset(choice: &LookChoice, folder: &Path) -> Result<Option<PathBuf>, String> {
    let c = normal(choice)?;
    if !has_studio_parts(&c) {
        return Ok(None);
    }
    let _cmd = safety::app_command("nfua-studio")
        .ok_or_else(|| "NFUA Studio is not installed.".to_string())?;
    let dest = folder.join("welcome-look.json");
    safety::check_write(&dest).map_err(|e| e.0)?;
    ensure_private_dir(folder)?;
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("Refusing to overwrite symlink or non-regular welcome-look.json.".to_string());
        }
        fs::remove_file(&dest).map_err(|e| e.to_string())?;
    }
    let theme = json!({
        "format": 1,
        "kind": "nfua-theme",
        "name": if c.preset.is_empty() { NAME.to_string() } else { format!("{NAME} ({})", c.preset) },
        "author": "",
        "parts": overlay_parts(Map::new(), &c),
    });
    let text = serde_json::to_string_pretty(&theme).map_err(|e| e.to_string())?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&dest)
        .map_err(|e| e.to_string())?;
    file.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    Ok(Some(dest))
}

fn state_folder() -> PathBuf {
    paths::app_dir(XdgKind::State, CFG_APP)
        .unwrap_or_else(|_| paths::home_dir().join(".local/state/nfua/welcome"))
        .join("look")
}

pub fn plan(choice: &LookChoice) -> Result<Value, String> {
    let c = normal(choice)?;
    if is_empty(&c) {
        return Ok(json!({ "nothing": true, "changes": {}, "notes": [], "choice": c }));
    }
    let mut changes = Map::new();
    let mut skipped = Map::new();
    let mut notes: Vec<String> = Vec::new();
    let mut err: Option<String> = None;

    if has_studio_parts(&c) {
        if safety::gate().is_some() {
            if let Value::Object(parts) = overlay_parts(Map::new(), &c) {
                for (k, val) in parts {
                    changes.insert(k, val);
                }
            }
            notes.push("Preview mode: skipped writing temporary look preset.".to_string());
        } else {
            let base = if safety::in_harness() {
                safety::test_env("NFUA_WELCOME_FENCE")
                    .map(PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir)
            } else {
                std::env::temp_dir()
            };
            match create_private_tmp_look_dir(&base) {
                Ok(tmp) => {
                    let res = (|| -> Result<Value, String> {
                        let Some(f) = build_preset(&c, &tmp)? else {
                            return Ok(json!({}));
                        };
                        let cmd = safety::app_command("nfua-studio")
                            .ok_or_else(|| "NFUA Studio is not installed.".to_string())?;
                        let cs = cmd.to_string_lossy().into_owned();
                        let fs_str = f.to_string_lossy().into_owned();
                        run_json(&[&cs, "--apply-preset", &fs_str, "--plan"])
                    })();
                    let _ = fs::remove_dir_all(&tmp);
                    match res {
                        Ok(v) => {
                            if let Some(parts) = v.get("parts").and_then(|p| p.as_object()) {
                                for (k, val) in parts {
                                    let non_empty = match val {
                                        Value::Bool(b) => *b,
                                        Value::Object(m) => !m.is_empty(),
                                        Value::Array(a) => !a.is_empty(),
                                        Value::Null => false,
                                        _ => true,
                                    };
                                    if non_empty {
                                        changes.insert(k.clone(), val.clone());
                                    }
                                }
                            }
                            if let Some(sk) = v.get("skipped").and_then(|s| s.as_object()) {
                                skipped = sk.clone();
                            }
                            if let Some(ns) = v.get("notes").and_then(|n| n.as_array()) {
                                for n in ns {
                                    if let Some(s) = n.as_str() {
                                        notes.push(s.to_string());
                                    }
                                }
                            }
                        }
                        Err(e) => err = Some(e),
                    }
                }
                Err(e) => err = Some(e),
            }
        }
    }

    let mut tb_plan = Value::Null;
    if let Some(ref a) = c.taskbar_alignment {
        tb_plan = json!({
            "value": a,
            "current": current_taskbar_alignment(),
            "available": true,
            "file": taskbar_config_path().to_string_lossy(),
            "command": ["nfua-taskbar", "--set", format!("alignment={a}")],
        });
    }

    let mut sm_plan = Value::Null;
    if let Some(ref l) = c.startmenu_layout {
        sm_plan = json!({
            "value": l,
            "current": current_startmenu_layout(),
            "available": true,
            "file": startmenu_config_path().to_string_lossy(),
            "command": ["nfua-startmenu", "--set", format!("layout={l}")],
        });
    }

    let mut fi_plan = Value::Null;
    let mut is_plan = Value::Null;
    if let Some(ref fi) = c.folder_icons {
        let (avail, cur) = current_folder_icons();
        if avail {
            fi_plan = json!({
                "value": fi,
                "current": cur,
                "available": true,
                "command": ["nfua-explorer", "--set", format!("folder_icons={fi}")],
            });
        } else {
            fi_plan = json!({
                "value": fi,
                "available": false,
                "skipped": "NFUA Explorer is not installed",
            });
            notes.push(format!(
                "NFUA Explorer is not installed; folder style ({fi}) will be skipped."
            ));
        }
        if let Some(want_is) = icon_style_for_folder_style(fi) {
            let (is_avail, is_cur) = current_icon_style();
            if is_avail {
                is_plan = json!({
                    "value": want_is,
                    "current": is_cur,
                    "available": true,
                    "command": ["nfua-settings", "--set", format!("icon_style={want_is}")],
                });
            } else {
                is_plan = json!({
                    "value": want_is,
                    "available": false,
                    "skipped": "NFUA Settings is not installed",
                });
                notes.push(format!(
                    "NFUA Settings is not installed; Settings icon style ({want_is}) will be skipped."
                ));
            }
        }
    }

    let mut cr_plan = Value::Null;
    if let Some(cr) = c.corner_radius {
        let (_, cur) = current_corner_radius();
        cr_plan = json!({
            "value": cr,
            "current": cur,
            "available": true,
            "file": frames_config_path().to_string_lossy(),
            "reload": ["nfua-wm", "--reload"],
        });
    }

    let mut wp_plan = Value::Null;
    if let Some(ref wp) = c.wallpaper {
        wp_plan = json!({
            "value": wp,
            "available": true,
            "file": desktop_config_path().to_string_lossy(),
        });
    }

    let mut ui_style_plan = Value::Null;
    if let Some(ref us) = c.ui_style {
        let cur = current_ui_style().as_str().to_string();
        ui_style_plan = json!({
            "value": us,
            "current": cur,
            "available": true,
            "file": theme::theme_file().to_string_lossy(),
        });
    }

    let mut live_wp_plan = Value::Null;
    if let Some(ref lw) = c.live_wallpaper {
        let cur = current_live_wallpaper();
        live_wp_plan = json!({
            "value": lw,
            "current": cur,
            "available": true,
            "file": desktop_config_path().to_string_lossy(),
        });
    }

    let nothing = err.is_none()
        && changes.is_empty()
        && ui_style_plan.is_null()
        && live_wp_plan.is_null()
        && wp_plan.is_null()
        && tb_plan.is_null()
        && sm_plan.is_null()
        && fi_plan.is_null()
        && is_plan.is_null()
        && cr_plan.is_null();

    let mut out = json!({
        "nothing": nothing,
        "changes": Value::Object(changes),
        "skipped": Value::Object(skipped),
        "notes": notes,
        "choice": c,
    });
    if !ui_style_plan.is_null() {
        out["ui_style"] = ui_style_plan;
    }
    if !live_wp_plan.is_null() {
        out["live_wallpaper"] = live_wp_plan;
    }
    if !wp_plan.is_null() {
        out["wallpaper"] = wp_plan;
    }
    if !tb_plan.is_null() {
        out["taskbar_alignment"] = tb_plan;
    }
    if !sm_plan.is_null() {
        out["startmenu_layout"] = sm_plan;
    }
    if !fi_plan.is_null() {
        out["folder_icons"] = fi_plan;
    }
    if !is_plan.is_null() {
        out["icon_style"] = is_plan;
    }
    if !cr_plan.is_null() {
        out["corner_radius"] = cr_plan;
    }
    if let Some(e) = err {
        out["error"] = json!(e);
    }
    Ok(out)
}

pub fn apply(choice: &LookChoice) -> Result<Value, Refused> {
    safety::require()?;
    let c = match normal(choice) {
        Ok(v) => v,
        Err(e) => return Ok(json!({ "ok": false, "done": false, "error": e })),
    };
    if is_empty(&c) {
        return Ok(json!({ "ok": true, "done": false }));
    }
    let mut ok = true;
    let mut done = false;
    let mut out = Map::new();
    let mut errors: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    if has_studio_parts(&c) {
        match build_preset(&c, &state_folder()) {
            Ok(Some(f)) => {
                let f_str = f.to_string_lossy().into_owned();
                out.insert("file".into(), json!(f_str));
                if let Some(cmd) = safety::app_command("nfua-studio") {
                    let cs = cmd.to_string_lossy().into_owned();
                    match safety::run(&[&cs, "--apply-preset", &f_str], 180, false) {
                        Ok(r) if r.code == 0 => done = true,
                        Ok(r) => {
                            ok = false;
                            let msg = if !r.stderr.trim().is_empty() {
                                r.stderr.trim().to_string()
                            } else if !r.stdout.trim().is_empty() {
                                r.stdout.trim().to_string()
                            } else {
                                format!("exit {}", r.code)
                            };
                            errors.push(safety::clip_str(&msg, 300).to_string());
                        }
                        Err(e) => {
                            ok = false;
                            errors.push(e.0);
                        }
                    }
                } else {
                    ok = false;
                    errors.push("NFUA Studio is not installed.".to_string());
                }
            }
            Ok(None) => {}
            Err(e) => {
                ok = false;
                errors.push(e);
            }
        }
    }

    if let Some(ref a) = c.taskbar_alignment {
        match write_taskbar_alignment(a) {
            Ok(()) => {
                done = true;
                out.insert("taskbar_alignment".into(), json!({ "ok": true, "done": true, "value": a }));
            }
            Err(e) => {
                ok = false;
                errors.push(format!("Taskbar alignment: {}", e.0));
                out.insert(
                    "taskbar_alignment".into(),
                    json!({ "ok": false, "done": false, "error": e.0, "value": a }),
                );
            }
        }
    }

    if let Some(ref l) = c.startmenu_layout {
        match write_startmenu_layout(l) {
            Ok(()) => {
                done = true;
                out.insert("startmenu_layout".into(), json!({ "ok": true, "done": true, "value": l }));
            }
            Err(e) => {
                ok = false;
                errors.push(format!("Start menu style: {}", e.0));
                out.insert(
                    "startmenu_layout".into(),
                    json!({ "ok": false, "done": false, "error": e.0, "value": l }),
                );
            }
        }
    }

    if let Some(ref fi) = c.folder_icons {
        if let Some(exp_cmd) = safety::app_command("nfua-explorer") {
            let cs = exp_cmd.to_string_lossy().into_owned();
            let arg = format!("folder_icons={fi}");
            match safety::run(&[&cs, "--set", &arg], 60, false) {
                Ok(r) if r.code == 0 => {
                    done = true;
                    out.insert(
                        "folder_icons".into(),
                        json!({ "ok": true, "done": true, "value": fi }),
                    );
                }
                Ok(r) => {
                    ok = false;
                    let msg = if !r.stderr.trim().is_empty() {
                        r.stderr.trim().to_string()
                    } else {
                        format!("exit {}", r.code)
                    };
                    errors.push(format!("Folder style: {msg}"));
                    out.insert(
                        "folder_icons".into(),
                        json!({ "ok": false, "done": false, "error": msg, "value": fi }),
                    );
                }
                Err(e) => {
                    ok = false;
                    errors.push(e.0);
                }
            }
        } else {
            let msg = "NFUA Explorer is not installed; folder style skipped.";
            notes.push(msg.to_string());
            out.insert(
                "folder_icons".into(),
                json!({ "ok": true, "done": false, "skipped": true, "note": msg, "value": fi }),
            );
        }

        if let Some(want_is) = icon_style_for_folder_style(fi) {
            if let Some(set_cmd) = safety::app_command("nfua-settings") {
                let cs = set_cmd.to_string_lossy().into_owned();
                let arg = format!("icon_style={want_is}");
                match safety::run(&[&cs, "--set", &arg], 60, false) {
                    Ok(r) if r.code == 0 => {
                        done = true;
                        out.insert(
                            "icon_style".into(),
                            json!({ "ok": true, "done": true, "value": want_is }),
                        );
                    }
                    Ok(r) => {
                        ok = false;
                        let msg = if !r.stderr.trim().is_empty() {
                            r.stderr.trim().to_string()
                        } else {
                            format!("exit {}", r.code)
                        };
                        errors.push(format!("Settings icon style: {msg}"));
                        out.insert(
                            "icon_style".into(),
                            json!({ "ok": false, "done": false, "error": msg, "value": want_is }),
                        );
                    }
                    Err(e) => {
                        ok = false;
                        errors.push(e.0);
                    }
                }
            } else {
                let msg = "NFUA Settings is not installed; Settings icon style skipped.";
                notes.push(msg.to_string());
                out.insert(
                    "icon_style".into(),
                    json!({ "ok": true, "done": false, "skipped": true, "note": msg, "value": want_is }),
                );
            }
        }
    }

    if let Some(cr) = c.corner_radius {
        match write_corner_radius(cr) {
            Ok(()) => {
                done = true;
                out.insert(
                    "corner_radius".into(),
                    json!({ "ok": true, "done": true, "value": cr }),
                );
                // The older xfwm4 theme builder still renders its own frames from the same key:
                // keep it in step when it is installed (best effort, never fails the step).
                if let Some(frm_cmd) = safety::app_command("nfua-frames") {
                    let cs = frm_cmd.to_string_lossy().into_owned();
                    let arg = format!("corner_radius={cr}");
                    match safety::run(&[&cs, "--set", &arg], 120, false) {
                        Ok(r) if r.code == 0 => {}
                        Ok(r) => notes.push(format!(
                            "Window corners: the frame theme builder answered exit {}.",
                            r.code
                        )),
                        Err(e) => notes.push(format!("Window corners: {}", e.0)),
                    }
                }
            }
            Err(e) => {
                ok = false;
                errors.push(format!("Window corners: {}", e.0));
                out.insert(
                    "corner_radius".into(),
                    json!({ "ok": false, "done": false, "error": e.0, "value": cr }),
                );
            }
        }
    }

    if let Some(ref wp) = c.wallpaper {
        match write_wallpaper(wp) {
            Ok(()) => {
                done = true;
                out.insert(
                    "wallpaper".into(),
                    json!({ "ok": true, "done": true, "value": wp }),
                );
            }
            Err(e) => {
                ok = false;
                errors.push(format!("Wallpaper: {}", e.0));
                out.insert(
                    "wallpaper".into(),
                    json!({ "ok": false, "done": false, "error": e.0, "value": wp }),
                );
            }
        }
    }

    if let Some(ref us) = c.ui_style {
        if let Some(parsed) = UiStyle::from_str_opt(us) {
            match write_ui_style(parsed) {
                Ok(()) => {
                    done = true;
                    out.insert(
                        "ui_style".into(),
                        json!({ "ok": true, "done": true, "value": parsed.as_str() }),
                    );
                }
                Err(e) => {
                    ok = false;
                    errors.push(format!("Shell UI style: {}", e.0));
                    out.insert(
                        "ui_style".into(),
                        json!({ "ok": false, "done": false, "error": e.0, "value": parsed.as_str() }),
                    );
                }
            }
        }
    }

    if let Some(ref lw) = c.live_wallpaper {
        match write_live_wallpaper(lw) {
            Ok(()) => {
                done = true;
                out.insert(
                    "live_wallpaper".into(),
                    json!({ "ok": true, "done": true, "value": lw }),
                );
            }
            Err(e) => {
                ok = false;
                errors.push(format!("Live wallpaper: {}", e.0));
                out.insert(
                    "live_wallpaper".into(),
                    json!({ "ok": false, "done": false, "error": e.0, "value": lw }),
                );
            }
        }
    }

    out.insert("ok".into(), json!(ok));
    out.insert("done".into(), json!(done));
    if !notes.is_empty() {
        out.insert("notes".into(), json!(notes));
    }
    if !errors.is_empty() {
        out.insert("error".into(), json!(errors.join("; ")));
    }
    Ok(Value::Object(out))
}
