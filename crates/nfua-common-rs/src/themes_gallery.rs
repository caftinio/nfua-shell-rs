//! Curated 1-click desktop theme gallery, Cozy Warm / Pastel / Dark palette presets,
//! and the portable `.nfua-theme.json` (`schema_version = 1`) Custom Theme Creator format.
//!
//! Each [`ThemePreset`] or [`CustomTheme`] bundles coordinated shell & app mode, accent colour,
//! optional frame and taskbar tints, cozy/pastel/dark surface tokens, corner rounding, and
//! wallpaper hints, and can be atomically applied to `shell/theme.json`, `frames/config.json`,
//! `taskbar/config.json`, and `desktop/config.json`.

use crate::config;
use crate::modern_ui::{mix_rgb, ModernPaletteId, ModernTokens};
use crate::paths::{self, XdgKind};
use crate::theme::{self, ThemeMode, UiStyle};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// RGB colour triple `(r, g, b)`.
pub type Rgb = (u8, u8, u8);

/// Visual mood category for grouping curated themes in Personalization and Studio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThemeCategory {
    Signature,
    CozyWarm,
    PastelSoft,
    EsportsDark,
    ClassicCrisp,
}

impl ThemeCategory {
    /// All categories in gallery display order.
    pub const ALL: [Self; 5] = [
        Self::Signature,
        Self::CozyWarm,
        Self::PastelSoft,
        Self::EsportsDark,
        Self::ClassicCrisp,
    ];

    /// Stable slug string used in config and JSON interchange.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Signature => "signature",
            Self::CozyWarm => "cozy-warm",
            Self::PastelSoft => "pastel-soft",
            Self::EsportsDark => "esports-dark",
            Self::ClassicCrisp => "classic-crisp",
        }
    }

    /// Clean user-facing category label.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Signature => "Signature",
            Self::CozyWarm => "Cozy Warm",
            Self::PastelSoft => "Pastel Soft",
            Self::EsportsDark => "Esports Dark",
            Self::ClassicCrisp => "Classic Crisp",
        }
    }

    /// Parse a category slug or display name case-insensitively.
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "signature" => Some(Self::Signature),
            "cozy-warm" | "cozywarm" | "cozy" => Some(Self::CozyWarm),
            "pastel-soft" | "pastelsoft" | "pastel" => Some(Self::PastelSoft),
            "esports-dark" | "esportsdark" | "esports" => Some(Self::EsportsDark),
            "classic-crisp" | "classiccrisp" | "classic" => Some(Self::ClassicCrisp),
            _ => None,
        }
    }

    /// Serialize category to a JSON string value.
    pub fn to_json(self) -> Value {
        json!(self.as_str())
    }
}

/// Wallpaper recommendation paired with a curated theme preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WallpaperPresetHint {
    /// Bundled static 4K wallpaper filename or stem under `/usr/share/backgrounds/nfua/`.
    StaticAsset(&'static str),
    /// Built-in procedural live wallpaper scene (`wallpaper.live` + `wallpaper.live_color`).
    LiveScene {
        scene: &'static str,
        color: &'static str,
    },
    /// Calm solid background colour (`wallpaper.mode = "color"`).
    SolidColor(Rgb),
}

impl WallpaperPresetHint {
    /// Serialize the wallpaper hint to a JSON object compatible with `serde_json::Value`.
    pub fn to_json(self) -> Value {
        match self {
            Self::StaticAsset(asset) => json!({
                "kind": "static_asset",
                "asset": asset,
            }),
            Self::LiveScene { scene, color } => json!({
                "kind": "live_scene",
                "scene": scene,
                "color": color,
            }),
            Self::SolidColor(rgb) => json!({
                "kind": "solid_color",
                "color": rgb_to_hex(rgb),
            }),
        }
    }
}

/// Full curated 1-click desktop theme preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePreset {
    pub id: &'static str,
    pub name: &'static str,
    pub tagline: &'static str,
    pub category: ThemeCategory,
    pub dark_mode: bool,
    pub accent_hex: &'static str,
    pub frame_tint_hex: Option<&'static str>,
    pub taskbar_tint_hex: Option<&'static str>,
    pub surface_bg: Rgb,
    pub card_bg: Rgb,
    pub text_fg: Rgb,
    pub muted_fg: Rgb,
    pub accent_on_bars: bool,
    pub rounded_corners: bool,
    pub wallpaper_hint: WallpaperPresetHint,
    pub preview_swatches: [Rgb; 4],
}

impl ThemePreset {
    /// Shell and app light/dark mode matching `dark_mode`.
    pub const fn theme_mode(&self) -> ThemeMode {
        if self.dark_mode {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        }
    }

    /// Shell UI style matching `rounded_corners` (`Modern` vs `Classic`).
    pub const fn ui_style(&self) -> UiStyle {
        if self.rounded_corners {
            UiStyle::Modern
        } else {
            UiStyle::Classic
        }
    }

    /// Window frame logical corner radius (`12` for rounded, `0` for sharp).
    pub const fn corner_radius(&self) -> i32 {
        if self.rounded_corners {
            12
        } else {
            0
        }
    }

    /// Matching built-in modern surface palette identifier.
    pub const fn modern_palette_id(&self) -> ModernPaletteId {
        resolve_modern_palette_id(self.id, self.category)
    }

    /// Build harmonized `modern_colors` overrides for `shell/theme.json`.
    pub fn modern_colors_map(&self) -> Map<String, Value> {
        build_modern_colors_map(
            self.dark_mode,
            self.surface_bg,
            self.card_bg,
            self.text_fg,
            self.muted_fg,
        )
    }

    /// Serialize this preset to a `serde_json::Value` object.
    pub fn to_json(&self) -> Value {
        let swatches: Vec<String> = self.preview_swatches.iter().copied().map(rgb_to_hex).collect();
        json!({
            "id": self.id,
            "name": self.name,
            "tagline": self.tagline,
            "category": self.category.to_json(),
            "dark_mode": self.dark_mode,
            "accent_hex": theme::parse_hex(self.accent_hex).unwrap_or_else(|| self.accent_hex.to_string()),
            "frame_tint_hex": self.frame_tint_hex.and_then(theme::parse_hex),
            "taskbar_tint_hex": self.taskbar_tint_hex.and_then(theme::parse_hex),
            "surface_bg": rgb_to_hex(self.surface_bg),
            "card_bg": rgb_to_hex(self.card_bg),
            "text_fg": rgb_to_hex(self.text_fg),
            "muted_fg": rgb_to_hex(self.muted_fg),
            "accent_on_bars": self.accent_on_bars,
            "rounded_corners": self.rounded_corners,
            "wallpaper_hint": self.wallpaper_hint.to_json(),
            "preview_swatches": swatches,
        })
    }

    /// Serialize this preset to formatted JSON text.
    pub fn to_json_string(&self) -> String {
        serde_json::to_string_pretty(&self.to_json()).unwrap_or_else(|_| "{}".into())
    }

    /// Resolve a built-in preset from a serialized JSON object containing `"id"`.
    pub fn from_json(value: &Value) -> Option<&'static ThemePreset> {
        value
            .get("id")
            .and_then(Value::as_str)
            .and_then(find_theme)
    }
}

/// Format an `(r, g, b)` tuple as lowercase `#rrggbb`.
pub fn rgb_to_hex(rgb: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2)
}

/// Curated 10-preset NFUA OS 5.0 Themes Gallery.
pub const BUILTIN_THEMES: &[ThemePreset] = &[
    ThemePreset {
        id: "nfua-obsidian",
        name: "NFUA Obsidian",
        tagline: "Signature deep obsidian dark with electric NFUA blue and Crimson Chevron 4K",
        category: ThemeCategory::Signature,
        dark_mode: true,
        accent_hex: "#0078d7",
        frame_tint_hex: None,
        taskbar_tint_hex: None,
        surface_bg: (0x0b, 0x10, 0x18),
        card_bg: (0x10, 0x18, 0x26),
        text_fg: (0xee, 0xf4, 0xff),
        muted_fg: (0x8e, 0xa3, 0xc2),
        accent_on_bars: false,
        rounded_corners: true,
        wallpaper_hint: WallpaperPresetHint::StaticAsset("nfua-crimson-chevron-4k.jpg"),
        preview_swatches: [
            (0x8c, 0x16, 0x2a),
            (0x0b, 0x10, 0x18),
            (0x10, 0x18, 0x26),
            (0x00, 0x78, 0xd7),
        ],
    },
    ThemePreset {
        id: "midnight-neon",
        name: "Midnight Neon",
        tagline: "Deep indigo-black canvas paired with vivid cyan aurora ribbons",
        category: ThemeCategory::Signature,
        dark_mode: true,
        accent_hex: "#00d4ff",
        frame_tint_hex: Some("#111329"),
        taskbar_tint_hex: Some("#0c0e1e"),
        surface_bg: (0x0a, 0x0b, 0x16),
        card_bg: (0x13, 0x15, 0x28),
        text_fg: (0xf2, 0xf6, 0xff),
        muted_fg: (0x94, 0xa3, 0xc8),
        accent_on_bars: false,
        rounded_corners: true,
        wallpaper_hint: WallpaperPresetHint::LiveScene {
            scene: "aurora-silk",
            color: "accent",
        },
        preview_swatches: [
            (0x0c, 0x18, 0x38),
            (0x0a, 0x0b, 0x16),
            (0x13, 0x15, 0x28),
            (0x00, 0xd4, 0xff),
        ],
    },
    ThemePreset {
        id: "warm-cream",
        name: "Warm Cream",
        tagline: "Cozy sunlit paper surfaces, warm espresso ink, terracotta accent, and sandstone bar",
        category: ThemeCategory::CozyWarm,
        dark_mode: false,
        accent_hex: "#c85a32",
        frame_tint_hex: Some("#f0e7d8"),
        taskbar_tint_hex: Some("#efe4d2"),
        surface_bg: (0xfa, 0xf5, 0xeb),
        card_bg: (0xff, 0xfd, 0xf8),
        text_fg: (0x2c, 0x24, 0x1e),
        muted_fg: (0x64, 0x55, 0x49),
        accent_on_bars: false,
        rounded_corners: true,
        wallpaper_hint: WallpaperPresetHint::SolidColor((0x4a, 0x37, 0x2d)),
        preview_swatches: [
            (0x4a, 0x37, 0x2d),
            (0xfa, 0xf5, 0xeb),
            (0xff, 0xfd, 0xf8),
            (0xc8, 0x5a, 0x32),
        ],
    },
    ThemePreset {
        id: "latte-linen",
        name: "Latte Linen",
        tagline: "Soft oat linen tones, deep roast ink, and calm botanical sage accents",
        category: ThemeCategory::CozyWarm,
        dark_mode: false,
        accent_hex: "#5e7a52",
        frame_tint_hex: Some("#e8dfd1"),
        taskbar_tint_hex: Some("#e5dac9"),
        surface_bg: (0xf3, 0xec, 0xe1),
        card_bg: (0xfc, 0xf8, 0xf2),
        text_fg: (0x26, 0x1e, 0x18),
        muted_fg: (0x5d, 0x50, 0x45),
        accent_on_bars: false,
        rounded_corners: true,
        wallpaper_hint: WallpaperPresetHint::SolidColor((0x3e, 0x4a, 0x3c)),
        preview_swatches: [
            (0x3e, 0x4a, 0x3c),
            (0xf3, 0xec, 0xe1),
            (0xfc, 0xf8, 0xf2),
            (0x5e, 0x7a, 0x52),
        ],
    },
    ThemePreset {
        id: "sakura-pastel",
        name: "Sakura Pastel",
        tagline: "Soft pastel blossom cards, plum-slate ink, rose accents, and moonlit petals",
        category: ThemeCategory::PastelSoft,
        dark_mode: false,
        accent_hex: "#d96b90",
        frame_tint_hex: Some("#f8e8ee"),
        taskbar_tint_hex: Some("#f6e4eb"),
        surface_bg: (0xfd, 0xf5, 0xf7),
        card_bg: (0xff, 0xff, 0xff),
        text_fg: (0x2e, 0x22, 0x2b),
        muted_fg: (0x68, 0x54, 0x62),
        accent_on_bars: false,
        rounded_corners: true,
        wallpaper_hint: WallpaperPresetHint::LiveScene {
            scene: "sakura-night",
            color: "default",
        },
        preview_swatches: [
            (0xf6, 0xd7, 0xe4),
            (0xfd, 0xf5, 0xf7),
            (0xff, 0xff, 0xff),
            (0xd9, 0x6b, 0x90),
        ],
    },
    ThemePreset {
        id: "sky-pastel",
        name: "Sky Pastel",
        tagline: "Airy morning mist surfaces with deep slate text and soft periwinkle accents",
        category: ThemeCategory::PastelSoft,
        dark_mode: false,
        accent_hex: "#5b8def",
        frame_tint_hex: Some("#e4eef9"),
        taskbar_tint_hex: Some("#e0ebf7"),
        surface_bg: (0xf2, 0xf7, 0xfc),
        card_bg: (0xff, 0xff, 0xff),
        text_fg: (0x1e, 0x2a, 0x38),
        muted_fg: (0x4e, 0x5f, 0x73),
        accent_on_bars: false,
        rounded_corners: true,
        wallpaper_hint: WallpaperPresetHint::SolidColor((0x33, 0x4e, 0x73)),
        preview_swatches: [
            (0x33, 0x4e, 0x73),
            (0xf2, 0xf7, 0xfc),
            (0xff, 0xff, 0xff),
            (0x5b, 0x8d, 0xef),
        ],
    },
    ThemePreset {
        id: "nordic-slate",
        name: "Nordic Slate",
        tagline: "Calm Nordic blue-grey dark surfaces with frost cyan and Northern Lights",
        category: ThemeCategory::Signature,
        dark_mode: true,
        accent_hex: "#64b5f6",
        frame_tint_hex: Some("#181f27"),
        taskbar_tint_hex: Some("#161c24"),
        surface_bg: (0x1c, 0x23, 0x2b),
        card_bg: (0x25, 0x2e, 0x38),
        text_fg: (0xf0, 0xf5, 0xfa),
        muted_fg: (0x9b, 0xab, 0xbd),
        accent_on_bars: false,
        rounded_corners: true,
        wallpaper_hint: WallpaperPresetHint::LiveScene {
            scene: "aurora-silk",
            color: "borealis",
        },
        preview_swatches: [
            (0x09, 0x2a, 0x38),
            (0x1c, 0x23, 0x2b),
            (0x25, 0x2e, 0x38),
            (0x64, 0xb5, 0xf6),
        ],
    },
    ThemePreset {
        id: "esports-stealth",
        name: "Esports Stealth",
        tagline: "Pure matte OLED black, razor-sharp corners, crimson highlights, zero distraction",
        category: ThemeCategory::EsportsDark,
        dark_mode: true,
        accent_hex: "#e53935",
        frame_tint_hex: Some("#080a0d"),
        taskbar_tint_hex: Some("#08090c"),
        surface_bg: (0x0b, 0x0d, 0x10),
        card_bg: (0x14, 0x18, 0x1f),
        text_fg: (0xf8, 0xfa, 0xfc),
        muted_fg: (0x94, 0x9c, 0xaa),
        accent_on_bars: false,
        rounded_corners: false,
        wallpaper_hint: WallpaperPresetHint::SolidColor((0x07, 0x09, 0x0c)),
        preview_swatches: [
            (0x07, 0x09, 0x0c),
            (0x0b, 0x0d, 0x10),
            (0x14, 0x18, 0x1f),
            (0xe5, 0x39, 0x35),
        ],
    },
    ThemePreset {
        id: "amber-dusk",
        name: "Amber Dusk",
        tagline: "Cozy dark roast charcoal warmed by golden amber and twilight comets",
        category: ThemeCategory::CozyWarm,
        dark_mode: true,
        accent_hex: "#f59e0b",
        frame_tint_hex: Some("#1a1512"),
        taskbar_tint_hex: Some("#17120f"),
        surface_bg: (0x1c, 0x17, 0x14),
        card_bg: (0x26, 0x20, 0x1b),
        text_fg: (0xfa, 0xf3, 0xe8),
        muted_fg: (0xb5, 0xa4, 0x92),
        accent_on_bars: false,
        rounded_corners: true,
        wallpaper_hint: WallpaperPresetHint::LiveScene {
            scene: "twilight-comets",
            color: "gold",
        },
        preview_swatches: [
            (0x2b, 0x1c, 0x14),
            (0x1c, 0x17, 0x14),
            (0x26, 0x20, 0x1b),
            (0xf5, 0x9e, 0x0b),
        ],
    },
    ThemePreset {
        id: "classic-sharp",
        name: "Classic Sharp",
        tagline: "Timeless crisp 90-degree graphite workspace with steel blue accents",
        category: ThemeCategory::ClassicCrisp,
        dark_mode: true,
        accent_hex: "#0078d7",
        frame_tint_hex: None,
        taskbar_tint_hex: None,
        surface_bg: (0x18, 0x18, 0x18),
        card_bg: (0x22, 0x22, 0x22),
        text_fg: (0xff, 0xff, 0xff),
        muted_fg: (0xaa, 0xaa, 0xaa),
        accent_on_bars: false,
        rounded_corners: false,
        wallpaper_hint: WallpaperPresetHint::StaticAsset("nfua-midnight-silk-4k.jpg"),
        preview_swatches: [
            (0x14, 0x24, 0x3c),
            (0x18, 0x18, 0x18),
            (0x22, 0x22, 0x22),
            (0x00, 0x78, 0xd7),
        ],
    },
];

/// Return all curated built-in theme presets.
pub fn all_themes() -> &'static [ThemePreset] {
    BUILTIN_THEMES
}

/// Find a curated built-in preset by its slug `id` (trimmed, case-insensitive).
pub fn find_theme(id: &str) -> Option<&'static ThemePreset> {
    let needle = id.trim();
    if needle.is_empty() {
        return None;
    }
    BUILTIN_THEMES
        .iter()
        .find(|t| t.id == needle || t.id.eq_ignore_ascii_case(needle))
}

/// Return all curated presets belonging to `cat`, preserving gallery order.
pub fn themes_by_category(cat: ThemeCategory) -> Vec<&'static ThemePreset> {
    BUILTIN_THEMES
        .iter()
        .filter(|t| t.category == cat)
        .collect()
}

/// WCAG 2.1 contrast ratio between `fg` and `bg` (`1.0..=21.0`).
pub fn contrast_ratio(fg: Rgb, bg: Rgb) -> f64 {
    theme::contrast_ratio_rgb(fg, bg)
}

/// Resolve a static wallpaper filename or stem to an existing asset path in `dirs`,
/// otherwise returning its canonical `/usr/share/backgrounds/nfua/<asset>` location.
pub fn resolve_static_wallpaper_path_in(asset: &str, dirs: &[PathBuf]) -> String {
    const EXTS: [&str; 5] = ["jpg", "jpeg", "png", "webp", "bmp"];
    let trimmed = asset.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('/') {
        let p = Path::new(trimmed);
        if p.is_file() {
            return trimmed.to_string();
        }
        if let (Some(parent), Some(stem)) = (
            p.parent(),
            p.file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty()),
        ) {
            for ext in EXTS {
                let cand = parent.join(format!("{stem}.{ext}"));
                if cand.is_file() {
                    return cand.to_string_lossy().into_owned();
                }
            }
        }
        return trimmed.to_string();
    }
    let path = Path::new(trimmed);
    let has_ext = path.extension().is_some();
    if has_ext {
        for dir in dirs {
            let p = dir.join(trimmed);
            if p.is_file() {
                return p.to_string_lossy().into_owned();
            }
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty()) {
            for dir in dirs {
                for ext in EXTS {
                    let p = dir.join(format!("{stem}.{ext}"));
                    if p.is_file() {
                        return p.to_string_lossy().into_owned();
                    }
                }
            }
        }
        format!("/usr/share/backgrounds/nfua/{trimmed}")
    } else {
        for dir in dirs {
            for ext in EXTS {
                let p = dir.join(format!("{trimmed}.{ext}"));
                if p.is_file() {
                    return p.to_string_lossy().into_owned();
                }
            }
        }
        format!("/usr/share/backgrounds/nfua/{trimmed}.jpg")
    }
}

/// Resolve a static wallpaper filename or stem to an existing asset path when present,
/// otherwise returning its canonical `/usr/share/backgrounds/nfua/<asset>` location.
pub fn resolve_static_wallpaper_path(asset: &str) -> String {
    let trimmed = asset.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut dirs = Vec::new();
    if let Ok(d) = env::var("NFUA_DESKTOP_BACKGROUNDS_DIR") {
        if !d.is_empty() {
            dirs.push(PathBuf::from(d));
        }
    }
    dirs.push(PathBuf::from("/usr/share/backgrounds/nfua"));
    dirs.push(paths::xdg_base(XdgKind::Data).join("backgrounds/nfua"));
    resolve_static_wallpaper_path_in(trimmed, &dirs)
}

/// Read the `active_preset` slug stored in `<config_root>/shell/theme.json`, if any.
pub fn active_theme_id_from_dir(config_root: &Path) -> Option<String> {
    let map = config::read(&config_root.join("shell").join("theme.json"));
    map.get("active_preset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Read the `active_preset` slug from the current user's NFUA config root.
pub fn active_theme_id() -> Option<String> {
    let root = paths::xdg_base(XdgKind::Config).join(paths::ROOT);
    active_theme_id_from_dir(&root)
}

/// Shared modern surface palette resolver used by both [`ThemePreset`] and [`CustomTheme`].
const fn resolve_modern_palette_id(id: &str, category: ThemeCategory) -> ModernPaletteId {
    match category {
        ThemeCategory::EsportsDark => ModernPaletteId::OledObsidian,
        ThemeCategory::ClassicCrisp => ModernPaletteId::HighSepGraphite,
        ThemeCategory::Signature => {
            if matches!(id.as_bytes(), b"midnight-neon") {
                ModernPaletteId::MidnightCobalt
            } else if matches!(id.as_bytes(), b"nfua-obsidian") {
                ModernPaletteId::OledObsidian
            } else {
                ModernPaletteId::TitaniumNeon
            }
        }
        ThemeCategory::CozyWarm | ThemeCategory::PastelSoft => ModernPaletteId::TitaniumNeon,
    }
}

/// Shared harmonized `modern_colors` map builder used by both [`ThemePreset`] and [`CustomTheme`].
fn build_modern_colors_map(
    dark_mode: bool,
    surface_bg: Rgb,
    card_bg: Rgb,
    text_fg: Rgb,
    muted_fg: Rgb,
) -> Map<String, Value> {
    let mut m = Map::new();
    let (sidebar, card2, hover, border, border_strong, key_num, key_op) = if dark_mode {
        let sidebar = mix_rgb(surface_bg, (0, 0, 0), 0.16);
        let card2 = mix_rgb(card_bg, (255, 255, 255), 0.06);
        let hover = mix_rgb(card_bg, (255, 255, 255), 0.12);
        let border = mix_rgb(card_bg, text_fg, 0.16);
        let border_strong = mix_rgb(card_bg, text_fg, 0.28);
        let key_num = card2;
        let key_op = mix_rgb(surface_bg, card_bg, 0.65);
        (sidebar, card2, hover, border, border_strong, key_num, key_op)
    } else {
        let sidebar = mix_rgb(surface_bg, text_fg, 0.04);
        let card2 = mix_rgb(card_bg, surface_bg, 0.55);
        let hover = mix_rgb(surface_bg, text_fg, 0.08);
        let border = mix_rgb(surface_bg, text_fg, 0.14);
        let border_strong = mix_rgb(surface_bg, text_fg, 0.26);
        let key_num = card_bg;
        let key_op = mix_rgb(surface_bg, text_fg, 0.05);
        (sidebar, card2, hover, border, border_strong, key_num, key_op)
    };
    m.insert("canvas".into(), json!(rgb_to_hex(surface_bg)));
    m.insert("sidebar".into(), json!(rgb_to_hex(sidebar)));
    m.insert("card".into(), json!(rgb_to_hex(card_bg)));
    m.insert("card2".into(), json!(rgb_to_hex(card2)));
    m.insert("hover".into(), json!(rgb_to_hex(hover)));
    m.insert("border".into(), json!(rgb_to_hex(border)));
    m.insert("border_strong".into(), json!(rgb_to_hex(border_strong)));
    m.insert("text".into(), json!(rgb_to_hex(text_fg)));
    m.insert("muted".into(), json!(rgb_to_hex(muted_fg)));
    m.insert("key_num".into(), json!(rgb_to_hex(key_num)));
    m.insert("key_op".into(), json!(rgb_to_hex(key_op)));
    m
}

enum ResolvedWallpaper<'a> {
    Static(&'a str),
    Live { scene: &'a str, color: &'a str },
    Color(Rgb),
}

struct ResolvedThemeSpec<'a> {
    id: &'a str,
    category: ThemeCategory,
    dark_mode: bool,
    accent_hex: &'a str,
    frame_tint_hex: Option<&'a str>,
    taskbar_tint_hex: Option<&'a str>,
    surface_bg: Rgb,
    card_bg: Rgb,
    text_fg: Rgb,
    muted_fg: Rgb,
    accent_on_bars: bool,
    rounded_corners: bool,
    wallpaper: ResolvedWallpaper<'a>,
}

fn apply_resolved_theme_to_config_dir(
    spec: &ResolvedThemeSpec<'_>,
    config_root: &Path,
) -> Result<(), String> {
    let accent = parse_strict_hex(spec.accent_hex)
        .ok_or_else(|| format!("invalid accent_hex {:?} in preset {}", spec.accent_hex, spec.id))?;
    let mode_str = if spec.dark_mode { "dark" } else { "light" };
    let style_str = if spec.rounded_corners {
        "modern"
    } else {
        "classic"
    };
    let corner_radius = if spec.rounded_corners { 12 } else { 0 };
    let button_style = style_str;

    // 1. <config_root>/shell/theme.json
    let shell_theme_path = config_root.join("shell").join("theme.json");
    let mut shell_patch = Map::new();
    let mut shell_remove: Vec<&str> = Vec::new();
    shell_patch.insert("apps".into(), json!(mode_str));
    shell_patch.insert("shell".into(), json!(mode_str));
    shell_patch.insert("mode".into(), json!(mode_str));
    shell_patch.insert("accent".into(), json!(accent));
    shell_patch.insert("ui_style".into(), json!(style_str));
    shell_patch.insert(
        "modern_palette".into(),
        json!(resolve_modern_palette_id(spec.id, spec.category).as_str()),
    );
    shell_patch.insert(
        "modern_colors".into(),
        Value::Object(build_modern_colors_map(
            spec.dark_mode,
            spec.surface_bg,
            spec.card_bg,
            spec.text_fg,
            spec.muted_fg,
        )),
    );
    shell_patch.insert("active_preset".into(), json!(spec.id));

    if let Some(raw_tb) = spec.taskbar_tint_hex {
        let tb_hex = parse_strict_hex(raw_tb)
            .ok_or_else(|| format!("invalid taskbar_tint_hex {raw_tb:?} in preset {}", spec.id))?;
        shell_patch.insert("taskbar_bg".into(), json!(tb_hex));
        shell_remove.push("taskbar_color");
    } else {
        shell_remove.push("taskbar_bg");
        shell_remove.push("taskbar_color");
    }
    config::merge_write(&shell_theme_path, &shell_patch, &shell_remove, true)
        .map_err(|e| format!("write shell/theme.json: {e}"))?;

    // 2. <config_root>/frames/config.json
    let frames_cfg_path = config_root.join("frames").join("config.json");
    let mut frames_patch = Map::new();
    let mut frames_remove: Vec<&str> = Vec::new();
    frames_patch.insert("corner_radius".into(), json!(corner_radius));
    frames_patch.insert("button_style".into(), json!(button_style));
    frames_patch.insert("title_follow_accent".into(), json!(spec.accent_on_bars));
    frames_patch.insert("accent_border".into(), json!(spec.accent_on_bars));
    if let Some(raw_ft) = spec.frame_tint_hex {
        let ft_hex = parse_strict_hex(raw_ft)
            .ok_or_else(|| format!("invalid frame_tint_hex {raw_ft:?} in preset {}", spec.id))?;
        frames_patch.insert("title_active".into(), json!(ft_hex));
    } else {
        frames_remove.push("title_active");
    }
    config::merge_write(&frames_cfg_path, &frames_patch, &frames_remove, true)
        .map_err(|e| format!("write frames/config.json: {e}"))?;

    // 3. <config_root>/taskbar/config.json
    let taskbar_cfg_path = config_root.join("taskbar").join("config.json");
    let mut taskbar_patch = Map::new();
    let mut taskbar_remove: Vec<&str> = Vec::new();
    taskbar_patch.insert("style".into(), json!(style_str));
    taskbar_patch.insert("accent".into(), json!(spec.accent_on_bars));
    taskbar_remove.push("colors.accent");
    if !spec.accent_on_bars {
        if let Some(raw_tb) = spec.taskbar_tint_hex {
            let tb_hex = parse_strict_hex(raw_tb).ok_or_else(|| {
                format!("invalid taskbar_tint_hex {raw_tb:?} in preset {}", spec.id)
            })?;
            taskbar_patch.insert("colors.background".into(), json!(tb_hex));
            taskbar_patch.insert("colors.text".into(), json!(rgb_to_hex(spec.text_fg)));
        } else {
            taskbar_remove.push("colors.background");
            taskbar_remove.push("colors.text");
        }
    } else {
        taskbar_remove.push("colors.background");
        taskbar_remove.push("colors.text");
    }
    config::merge_write(&taskbar_cfg_path, &taskbar_patch, &taskbar_remove, true)
        .map_err(|e| format!("write taskbar/config.json: {e}"))?;

    // 4. <config_root>/desktop/config.json
    let desktop_cfg_path = config_root.join("desktop").join("config.json");
    let mut desktop_patch = Map::new();
    desktop_patch.insert("wallpaper_hue_shift".into(), json!("off"));
    match spec.wallpaper {
        ResolvedWallpaper::Static(asset) => {
            let resolved = resolve_static_wallpaper_path(asset);
            desktop_patch.insert("wallpaper.mode".into(), json!("picture"));
            desktop_patch.insert("wallpaper.image".into(), json!(resolved));
            desktop_patch.insert("wallpaper.style".into(), json!("fill"));
            desktop_patch.insert("wallpaper.live".into(), json!("off"));
        }
        ResolvedWallpaper::Live { scene, color } => {
            desktop_patch.insert("wallpaper.mode".into(), json!("live"));
            desktop_patch.insert("wallpaper.live".into(), json!(scene));
            desktop_patch.insert("wallpaper.live_color".into(), json!(color));
        }
        ResolvedWallpaper::Color(rgb) => {
            desktop_patch.insert("wallpaper.mode".into(), json!("color"));
            desktop_patch.insert("wallpaper.color".into(), json!(rgb_to_hex(rgb)));
            desktop_patch.insert("wallpaper.image".into(), json!(""));
            desktop_patch.insert("wallpaper.live".into(), json!("off"));
        }
    }
    config::merge_write(&desktop_cfg_path, &desktop_patch, &[], true)
        .map_err(|e| format!("write desktop/config.json: {e}"))?;

    Ok(())
}

/// Atomically apply `preset` across `shell/theme.json`, `frames/config.json`,
/// `taskbar/config.json`, and `desktop/config.json` inside `config_root`.
///
/// Preserves unrelated sibling keys in each file while updating all theme, corner,
/// surface, bar tint, and wallpaper fields.
pub fn apply_theme_to_config_dir(preset: &ThemePreset, config_root: &Path) -> Result<(), String> {
    let wallpaper = match preset.wallpaper_hint {
        WallpaperPresetHint::StaticAsset(asset) => ResolvedWallpaper::Static(asset),
        WallpaperPresetHint::LiveScene { scene, color } => ResolvedWallpaper::Live { scene, color },
        WallpaperPresetHint::SolidColor(rgb) => ResolvedWallpaper::Color(rgb),
    };
    let spec = ResolvedThemeSpec {
        id: preset.id,
        category: preset.category,
        dark_mode: preset.dark_mode,
        accent_hex: preset.accent_hex,
        frame_tint_hex: preset.frame_tint_hex,
        taskbar_tint_hex: preset.taskbar_tint_hex,
        surface_bg: preset.surface_bg,
        card_bg: preset.card_bg,
        text_fg: preset.text_fg,
        muted_fg: preset.muted_fg,
        accent_on_bars: preset.accent_on_bars,
        rounded_corners: preset.rounded_corners,
        wallpaper,
    };
    apply_resolved_theme_to_config_dir(&spec, config_root)
}

/// Apply `preset` to the active user's NFUA configuration directory (`$XDG_CONFIG_HOME/nfua`)
/// and ask live shell daemons to reload when running outside test/automation sessions.
pub fn apply_theme(preset: &ThemePreset) -> Result<(), String> {
    let config_root = paths::xdg_base(XdgKind::Config).join(paths::ROOT);
    apply_theme_to_config_dir(preset, &config_root)?;
    if !paths::in_test() && !paths::in_automation() {
        theme::reload_shell_daemons(&["nfua-wm", "nfua-taskbar", "nfua-desktop"]);
    }
    Ok(())
}

/// Default fresh-install `shell/theme.json` map (NFUA Obsidian + Modern G2 + Uncomposited Glass ON +
/// zero outer window shadows).
pub fn fresh_install_theme_json_map() -> Map<String, Value> {
    let obs = find_theme("nfua-obsidian").unwrap_or(&BUILTIN_THEMES[0]);
    let mut m = Map::new();
    m.insert("active_preset".into(), json!("nfua-obsidian"));
    m.insert("apps".into(), json!("dark"));
    m.insert("shell".into(), json!("dark"));
    m.insert("mode".into(), json!("dark"));
    m.insert("accent".into(), json!("#0078d7"));
    m.insert("ui_style".into(), json!("modern"));
    m.insert("modern_palette".into(), json!("oled_obsidian"));
    m.insert(
        "modern_colors".into(),
        Value::Object(build_modern_colors_map(
            obs.dark_mode,
            obs.surface_bg,
            obs.card_bg,
            obs.text_fg,
            obs.muted_fg,
        )),
    );
    m.insert("glass_enabled".into(), json!(true));
    m.insert("glass_strength".into(), json!("balanced"));
    m.insert("glass_live_wallpaper".into(), json!("live_144hz"));
    m.insert("window_shadows".into(), json!(false));
    m
}

/// Default fresh-install `desktop/config.json` map (static Crimson Chevron 4K, 0 idle wakeups).
pub fn fresh_install_desktop_json_map() -> Map<String, Value> {
    let resolved = resolve_static_wallpaper_path(DEFAULT_STATIC_WALLPAPER);
    let mut m = Map::new();
    m.insert(
        "wallpaper".into(),
        json!({
            "mode": "picture",
            "image": resolved,
            "style": "fill",
            "live": "off",
        }),
    );
    m.insert("wallpaper_hue_shift".into(), json!("off"));
    m
}

/// Default fresh-install `taskbar/config.json` map (Modern / Center / Large / Classic indicator +
/// NFUA Obsidian surface colours).
pub fn fresh_install_taskbar_json_map() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("style".into(), json!("modern"));
    m.insert("alignment".into(), json!("center"));
    m.insert("size".into(), json!("large"));
    m.insert("tasks".into(), json!({ "indicator": "classic" }));
    m.insert(
        "colors".into(),
        json!({
            "background": "#101826",
            "text": "#f0f4fa",
        }),
    );
    m
}

/// Seed fresh-install defaults under `config_root` (`$XDG_CONFIG_HOME/nfua`) strictly for files
/// that do not yet exist (`NotFound`), preserving any existing user config or symlink untouched.
///
/// Returns `Ok(true)` if at least one missing default file was created.
pub fn seed_fresh_install_defaults_in(config_root: &Path) -> Result<bool, String> {
    let mut seeded_any = false;
    let seeds = [
        ("shell/theme.json", fresh_install_theme_json_map()),
        ("desktop/config.json", fresh_install_desktop_json_map()),
        ("taskbar/config.json", fresh_install_taskbar_json_map()),
    ];
    for (rel, map) in seeds {
        let path = config_root.join(rel);
        match fs::symlink_metadata(&path) {
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                config::atomic_write_json(&path, &map)
                    .map_err(|w| format!("seed {rel}: {w}"))?;
                seeded_any = true;
            }
            Err(e) => return Err(format!("stat {rel}: {e}")),
        }
    }
    Ok(seeded_any)
}

/// Seed fresh-install defaults in the active user's `$XDG_CONFIG_HOME/nfua` directory when missing.
pub fn seed_fresh_install_defaults() -> Result<bool, String> {
    let root = paths::xdg_base(XdgKind::Config).join(paths::ROOT);
    seed_fresh_install_defaults_in(&root)
}

// ---------------------------------------------------------------------------
// Portable Community Custom Theme Format (`.nfua-theme.json`, schema v1)
// ---------------------------------------------------------------------------

/// Current portable `.nfua-theme.json` schema version.
pub const CUSTOM_THEME_SCHEMA_VERSION: u32 = 1;

/// Maximum accepted byte size for an imported/loaded `.nfua-theme.json` payload (64 KiB).
pub const MAX_THEME_FILE_BYTES: usize = 64 * 1024;

/// File suffix for stored portable user themes under `<config_root>/nfua/themes/`.
pub const THEME_FILE_EXT: &str = ".nfua-theme.json";

const DEFAULT_STATIC_WALLPAPER: &str = "nfua-crimson-chevron-4k.jpg";

/// Owned portable community / custom theme definition (`.nfua-theme.json`, `schema_version = 1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomTheme {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub author: String,
    pub tagline: String,
    pub category: ThemeCategory,
    pub dark_mode: bool,
    pub accent_hex: String,
    pub frame_tint_hex: Option<String>,
    pub taskbar_tint_hex: Option<String>,
    pub surface_bg: (u8, u8, u8),
    pub card_bg: (u8, u8, u8),
    pub text_fg: (u8, u8, u8),
    pub muted_fg: (u8, u8, u8),
    pub accent_on_bars: bool,
    pub rounded_corners: bool,
    pub wallpaper_mode: String,
    pub wallpaper_scene: Option<String>,
    pub wallpaper_color: Option<String>,
    pub preview_swatches: [(u8, u8, u8); 4],
}

/// Live WCAG 2.1 contrast audit result produced by [`validate_custom_theme`] and [`contrast_report`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeContrastReport {
    pub surface_contrast: f64,
    pub card_contrast: f64,
    pub muted_contrast: f64,
    pub passes_aa: bool,
}

fn parse_strict_hex(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    if bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit) {
        Some(s.to_ascii_lowercase())
    } else {
        None
    }
}

fn hex_to_rgb_strict(s: &str) -> Option<Rgb> {
    let norm = parse_strict_hex(s)?;
    theme::hex_to_rgb(&norm)
}

fn has_forbidden_metadata_chars(s: &str) -> bool {
    if s.chars().any(|c| {
        c.is_control()
            || matches!(c, '<' | '>')
            || ('\u{202A}'..='\u{202E}').contains(&c)
            || ('\u{2066}'..='\u{2069}').contains(&c)
    }) {
        return true;
    }
    let low = s.to_ascii_lowercase();
    low.contains("javascript:") || low.contains("vbscript:") || low.contains("data:text/html")
}

/// Transliterate Ukrainian Cyrillic and common accented Latin letters into lowercase ASCII
/// fragments for clean, readable `[a-z0-9-]` theme slugs.
fn transliterate_slug_char(ch: char, word_start: bool) -> Option<&'static str> {
    match ch {
        // Ukrainian alphabet (official Latin transliteration)
        'а' | 'А' => Some("a"),
        'б' | 'Б' => Some("b"),
        'в' | 'В' => Some("v"),
        'г' | 'Г' => Some("h"),
        'ґ' | 'Ґ' => Some("g"),
        'д' | 'Д' => Some("d"),
        'е' | 'Е' => Some("e"),
        'є' | 'Є' => Some(if word_start { "ye" } else { "ie" }),
        'ж' | 'Ж' => Some("zh"),
        'з' | 'З' => Some("z"),
        'и' | 'И' => Some("y"),
        'і' | 'І' => Some("i"),
        'ї' | 'Ї' => Some(if word_start { "yi" } else { "i" }),
        'й' | 'Й' => Some(if word_start { "y" } else { "i" }),
        'к' | 'К' => Some("k"),
        'л' | 'Л' => Some("l"),
        'м' | 'М' => Some("m"),
        'н' | 'Н' => Some("n"),
        'о' | 'О' => Some("o"),
        'п' | 'П' => Some("p"),
        'р' | 'Р' => Some("r"),
        'с' | 'С' => Some("s"),
        'т' | 'Т' => Some("t"),
        'у' | 'У' => Some("u"),
        'ф' | 'Ф' => Some("f"),
        'х' | 'Х' => Some("kh"),
        'ц' | 'Ц' => Some("ts"),
        'ч' | 'Ч' => Some("ch"),
        'ш' | 'Ш' => Some("sh"),
        'щ' | 'Щ' => Some("shch"),
        'ь' | 'Ь' | '\'' | '\u{2019}' | '\u{02BC}' => Some(""),
        'ю' | 'Ю' => Some(if word_start { "yu" } else { "iu" }),
        'я' | 'Я' => Some(if word_start { "ya" } else { "ia" }),
        // Common European Latin diacritics
        'ä' | 'Ä' | 'á' | 'Á' | 'à' | 'À' | 'â' | 'Â' | 'ã' | 'Ã' | 'ą' | 'Ą' => Some("a"),
        'ć' | 'Ć' | 'ç' | 'Ç' | 'č' | 'Č' => Some("c"),
        'ď' | 'Ď' => Some("d"),
        'é' | 'É' | 'è' | 'È' | 'ê' | 'Ê' | 'ë' | 'Ë' | 'ę' | 'Ę' | 'ě' | 'Ě' => Some("e"),
        'í' | 'Í' | 'ì' | 'Ì' | 'î' | 'Î' | 'ï' | 'Ï' => Some("i"),
        'ł' | 'Ł' => Some("l"),
        'ń' | 'Ń' | 'ñ' | 'Ñ' | 'ň' | 'Ň' => Some("n"),
        'ö' | 'Ö' | 'ó' | 'Ó' | 'ò' | 'Ò' | 'ô' | 'Ô' | 'õ' | 'Õ' => Some("o"),
        'ř' | 'Ř' => Some("r"),
        'ś' | 'Ś' | 'š' | 'Š' => Some("s"),
        'ß' => Some("ss"),
        'ť' | 'Ť' => Some("t"),
        'ü' | 'Ü' | 'ú' | 'Ú' | 'ù' | 'Ù' | 'û' | 'Û' | 'ů' | 'Ů' => Some("u"),
        'ý' | 'Ý' | 'ÿ' | 'Ÿ' => Some("y"),
        'ź' | 'Ź' | 'ż' | 'Ż' | 'ž' | 'Ž' => Some("z"),
        _ => None,
    }
}

/// Convert an arbitrary display name (including Ukrainian Cyrillic & accented Latin) into a clean
/// lowercase `[a-z0-9-]` slug (max 48 chars).
pub fn slugify_theme_id(name: &str) -> String {
    let mut out = String::with_capacity(name.len().min(48));
    let mut prev_dash = true;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            if out.len() >= 48 {
                break;
            }
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if let Some(mapped) = transliterate_slug_char(ch, prev_dash) {
            if mapped.is_empty() {
                continue;
            }
            for b in mapped.bytes() {
                if out.len() >= 48 {
                    break;
                }
                out.push(b as char);
            }
            prev_dash = false;
            if out.len() >= 48 {
                break;
            }
        } else if !prev_dash && !out.is_empty() && out.len() < 48 {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Generate a unique `[a-z0-9-]` slug (max 48 chars) for a custom theme display name:
/// - Transliterates Ukrainian Cyrillic and accented Latin via [`slugify_theme_id`].
/// - Appends `-custom` if the base slug matches a built-in preset.
/// - Appends `-2`, `-3`, … if the slug collides with any id in `existing_ids` (ignoring
///   `editing_id` so editing an existing custom theme in place keeps its own slug).
pub fn unique_custom_theme_id(
    name: &str,
    existing_ids: &[&str],
    editing_id: Option<&str>,
) -> String {
    let mut base = slugify_theme_id(name);
    if base.is_empty() {
        base = "custom-theme".to_string();
    }
    if find_theme(&base).is_some() {
        let suffix = "-custom";
        let max_prefix = 48usize.saturating_sub(suffix.len());
        let mut prefix = base.clone();
        if prefix.len() > max_prefix {
            prefix.truncate(max_prefix);
        }
        let trimmed = prefix.trim_end_matches('-');
        base = if trimmed.is_empty() {
            "custom-theme".to_string()
        } else {
            format!("{trimmed}{suffix}")
        };
    }

    let is_taken = |cand: &str| -> bool {
        if find_theme(cand).is_some() {
            return true;
        }
        if let Some(ed) = editing_id {
            if cand.eq_ignore_ascii_case(ed) {
                return false;
            }
        }
        existing_ids.iter().any(|id| id.eq_ignore_ascii_case(cand))
    };

    if !is_taken(&base) {
        return base;
    }

    for n in 2u32..=9999 {
        let suffix = format!("-{n}");
        let max_prefix = 48usize.saturating_sub(suffix.len());
        let mut prefix = base.clone();
        if prefix.len() > max_prefix {
            prefix.truncate(max_prefix);
        }
        let trimmed = prefix.trim_end_matches('-');
        let cand = if trimmed.is_empty() {
            format!("custom-theme{suffix}")
        } else {
            format!("{trimmed}{suffix}")
        };
        if !is_taken(&cand) {
            return cand;
        }
    }
    base
}

fn validate_slug(s: &str, field: &str, max_len: usize, allow_underscore: bool) -> Result<(), String> {
    if s.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if s.len() > max_len {
        return Err(format!("{field} exceeds max length of {max_len} chars"));
    }
    if has_forbidden_metadata_chars(s) || s.contains("..") || s.contains('/') || s.contains('\\') {
        return Err(format!("{field} contains forbidden characters or path traversal"));
    }
    let valid_char = |b: u8| {
        b.is_ascii_lowercase()
            || b.is_ascii_digit()
            || b == b'-'
            || (allow_underscore && b == b'_')
    };
    if !s.bytes().all(valid_char) {
        return Err(format!("{field} must contain only clean lowercase slug characters"));
    }
    let first = s.as_bytes()[0];
    let last = s.as_bytes()[s.len() - 1];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit())
        || !(last.is_ascii_lowercase() || last.is_ascii_digit())
    {
        return Err(format!("{field} must start and end with [a-z0-9]"));
    }
    Ok(())
}

fn validate_asset_name(s: &str, field: &str, max_len: usize) -> Result<(), String> {
    if s.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if s.len() > max_len {
        return Err(format!("{field} exceeds max length of {max_len} chars"));
    }
    if has_forbidden_metadata_chars(s) || s.contains("..") || s.contains('/') || s.contains('\\') {
        return Err(format!("{field} contains forbidden characters or path traversal"));
    }
    if s.starts_with('.') || s.starts_with('-') {
        return Err(format!("{field} must not start with '.' or '-'"));
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!("{field} contains invalid filename characters"));
    }
    Ok(())
}

fn validate_metadata_text(
    s: &str,
    field: &str,
    min_chars: usize,
    max_chars: usize,
) -> Result<(), String> {
    if has_forbidden_metadata_chars(s) {
        return Err(format!("{field} contains forbidden control or HTML/script characters"));
    }
    if min_chars > 0 && s.trim().is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    let count = s.chars().count();
    if count < min_chars || count > max_chars {
        return Err(format!(
            "{field} length {count} is outside allowed range {min_chars}..={max_chars}"
        ));
    }
    Ok(())
}

fn sanitize_metadata_text(raw: &str, default_val: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars));
    for ch in raw.trim().chars() {
        if ch.is_control()
            || matches!(ch, '<' | '>')
            || ('\u{202A}'..='\u{202E}').contains(&ch)
            || ('\u{2066}'..='\u{2069}').contains(&ch)
        {
            continue;
        }
        if cleaned.chars().count() >= max_chars {
            break;
        }
        cleaned.push(ch);
    }
    let low = cleaned.to_ascii_lowercase();
    if cleaned.trim().is_empty()
        || low.contains("javascript:")
        || low.contains("vbscript:")
        || low.contains("data:text/html")
    {
        default_val.chars().take(max_chars).collect()
    } else {
        cleaned.trim().to_string()
    }
}

/// Compute a live [`ThemeContrastReport`] without mutating or validating metadata strings.
pub fn contrast_report(theme: &CustomTheme) -> ThemeContrastReport {
    let surface_contrast = contrast_ratio(theme.text_fg, theme.surface_bg);
    let card_contrast = contrast_ratio(theme.text_fg, theme.card_bg);
    let muted_surface = contrast_ratio(theme.muted_fg, theme.surface_bg);
    let muted_card = contrast_ratio(theme.muted_fg, theme.card_bg);
    let muted_contrast = muted_surface.min(muted_card);
    let passes_aa = surface_contrast >= 4.5 && card_contrast >= 4.5;
    ThemeContrastReport {
        surface_contrast,
        card_contrast,
        muted_contrast,
        passes_aa,
    }
}

/// Strictly validate all metadata, slug/path safety, hex colours, and wallpaper fields of `theme`,
/// returning its live WCAG AA [`ThemeContrastReport`].
pub fn validate_custom_theme(theme: &CustomTheme) -> Result<ThemeContrastReport, String> {
    if theme.schema_version != CUSTOM_THEME_SCHEMA_VERSION {
        return Err(format!(
            "unsupported schema_version {} (expected {CUSTOM_THEME_SCHEMA_VERSION})",
            theme.schema_version
        ));
    }
    validate_slug(&theme.id, "id", 48, false)?;
    validate_metadata_text(&theme.name, "name", 1, 40)?;
    validate_metadata_text(&theme.author, "author", 1, 32)?;
    validate_metadata_text(&theme.tagline, "tagline", 0, 100)?;

    if parse_strict_hex(&theme.accent_hex).is_none() {
        return Err(format!("invalid accent_hex {:?}", theme.accent_hex));
    }
    if let Some(ref ft) = theme.frame_tint_hex {
        if parse_strict_hex(ft).is_none() {
            return Err(format!("invalid frame_tint_hex {ft:?}"));
        }
    }
    if let Some(ref tb) = theme.taskbar_tint_hex {
        if parse_strict_hex(tb).is_none() {
            return Err(format!("invalid taskbar_tint_hex {tb:?}"));
        }
    }

    match theme.wallpaper_mode.as_str() {
        "static" => {
            if let Some(ref asset) = theme.wallpaper_scene {
                validate_asset_name(asset, "wallpaper_scene", 64)?;
            }
            if let Some(ref col) = theme.wallpaper_color {
                if parse_strict_hex(col).is_none() {
                    validate_slug(col, "wallpaper_color", 32, true)?;
                }
            }
        }
        "live" => {
            let scene = theme
                .wallpaper_scene
                .as_deref()
                .ok_or_else(|| "wallpaper_scene is required when wallpaper_mode is \"live\"".to_string())?;
            validate_slug(scene, "wallpaper_scene", 48, true)?;
            if let Some(ref col) = theme.wallpaper_color {
                if parse_strict_hex(col).is_none() {
                    validate_slug(col, "wallpaper_color", 32, true)?;
                }
            }
        }
        "color" => {
            if let Some(ref scene) = theme.wallpaper_scene {
                validate_asset_name(scene, "wallpaper_scene", 64)?;
            }
            if let Some(ref col) = theme.wallpaper_color {
                if parse_strict_hex(col).is_none() {
                    return Err(format!("invalid wallpaper_color {col:?} for solid color mode"));
                }
            }
        }
        other => {
            return Err(format!(
                "invalid wallpaper_mode {other:?} (expected \"static\", \"live\", or \"color\")"
            ));
        }
    }

    Ok(contrast_report(theme))
}

fn min_pair_contrast(fg: Rgb, a: Rgb, b: Rgb) -> f64 {
    contrast_ratio(fg, a).min(contrast_ratio(fg, b))
}

/// Automatically select crisp, WCAG AA-compliant `text_fg` and `muted_fg` (`>= 4.5:1` on both
/// `surface_bg` and `card_bg`) while preserving already-readable ink whenever possible.
pub fn auto_fix_ink(theme: &mut CustomTheme) {
    let s = theme.surface_bg;
    let c = theme.card_bg;

    if min_pair_contrast(theme.text_fg, s, c) < 4.5 {
        const LIGHT_SOFT: Rgb = (0xf2, 0xf5, 0xfb);
        const LIGHT_PURE: Rgb = (0xff, 0xff, 0xff);
        const DARK_SOFT: Rgb = (0x16, 0x1a, 0x22);
        const DARK_PURE: Rgb = (0x00, 0x00, 0x00);

        let light_cand = if min_pair_contrast(LIGHT_SOFT, s, c) >= 7.0 {
            LIGHT_SOFT
        } else {
            LIGHT_PURE
        };
        let dark_cand = if min_pair_contrast(DARK_SOFT, s, c) >= 7.0 {
            DARK_SOFT
        } else {
            DARK_PURE
        };

        let cl = min_pair_contrast(light_cand, s, c);
        let cd = min_pair_contrast(dark_cand, s, c);

        let mut picked = if theme.dark_mode && cl >= 4.5 && (cl >= cd || cl >= 7.0) {
            light_cand
        } else if !theme.dark_mode && cd >= 4.5 && (cd >= cl || cd >= 7.0) {
            dark_cand
        } else if cl >= cd {
            light_cand
        } else {
            dark_cand
        };

        // Extreme split edge case (e.g. near-black surface + near-white card): pick optimal gray.
        if min_pair_contrast(picked, s, c) < 4.5 {
            let mut best = picked;
            let mut best_score = min_pair_contrast(picked, s, c);
            for v in 0u8..=255 {
                let cand = (v, v, v);
                let sc = min_pair_contrast(cand, s, c);
                if sc > best_score {
                    best_score = sc;
                    best = cand;
                }
            }
            picked = best;
        }
        theme.text_fg = picked;
    }

    if min_pair_contrast(theme.muted_fg, s, c) < 4.5 {
        let avg_bg = mix_rgb(s, c, 0.5);
        let mut chosen = theme.text_fg;
        for step in 10..=20 {
            let t = step as f32 / 20.0;
            let cand = mix_rgb(avg_bg, theme.text_fg, t);
            if min_pair_contrast(cand, s, c) >= 4.5 {
                chosen = cand;
                break;
            }
        }
        theme.muted_fg = chosen;
    }
}

fn default_swatches(
    surface_bg: Rgb,
    card_bg: Rgb,
    accent_rgb: Rgb,
    frame_tint_hex: Option<&str>,
    wallpaper_color: Option<&str>,
) -> [Rgb; 4] {
    let wp_or_frame = wallpaper_color
        .and_then(hex_to_rgb_strict)
        .or_else(|| frame_tint_hex.and_then(hex_to_rgb_strict))
        .unwrap_or_else(|| mix_rgb(surface_bg, accent_rgb, 0.35));
    [wp_or_frame, surface_bg, card_bg, accent_rgb]
}

fn read_desktop_str(map: &Map<String, Value>, key: &str) -> String {
    map.get(key)
        .or_else(|| config::get_in(map, key))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

fn resolve_nfua_config_dir(config_root: &Path) -> PathBuf {
    let has_direct = config_root.join("shell").is_dir()
        || config_root.join("desktop").is_dir()
        || config_root.join("frames").is_dir()
        || config_root.join("taskbar").is_dir();
    let nfua_sub = config_root.join(paths::ROOT);
    let has_nested = nfua_sub.join("shell").is_dir()
        || nfua_sub.join("desktop").is_dir()
        || nfua_sub.join("frames").is_dir()
        || nfua_sub.join("taskbar").is_dir();
    if !has_direct && has_nested {
        nfua_sub
    } else {
        config_root.to_path_buf()
    }
}

fn infer_category(
    active_preset: Option<&str>,
    dark_mode: bool,
    rounded_corners: bool,
    palette_id: ModernPaletteId,
    surface_bg: Rgb,
) -> ThemeCategory {
    if let Some(p) = active_preset.and_then(find_theme) {
        if p.dark_mode == dark_mode && p.rounded_corners == rounded_corners {
            return p.category;
        }
    }
    if !rounded_corners {
        if dark_mode && matches!(palette_id, ModernPaletteId::OledObsidian | ModernPaletteId::CarbonPitch) {
            return ThemeCategory::EsportsDark;
        }
        return ThemeCategory::ClassicCrisp;
    }
    if !dark_mode {
        if surface_bg.0 > surface_bg.2.saturating_add(6) {
            return ThemeCategory::CozyWarm;
        }
        return ThemeCategory::PastelSoft;
    }
    if matches!(palette_id, ModernPaletteId::OledObsidian | ModernPaletteId::CarbonPitch) {
        ThemeCategory::EsportsDark
    } else {
        ThemeCategory::Signature
    }
}

impl CustomTheme {
    /// Clone any curated built-in [`ThemePreset`] into an editable [`CustomTheme`].
    pub fn from_preset(p: &ThemePreset) -> Self {
        let (wallpaper_mode, wallpaper_scene, wallpaper_color) = match p.wallpaper_hint {
            WallpaperPresetHint::StaticAsset(asset) => {
                ("static".to_string(), Some(asset.to_string()), None)
            }
            WallpaperPresetHint::LiveScene { scene, color } => (
                "live".to_string(),
                Some(scene.to_string()),
                Some(color.to_string()),
            ),
            WallpaperPresetHint::SolidColor(rgb) => {
                ("color".to_string(), None, Some(rgb_to_hex(rgb)))
            }
        };
        Self {
            schema_version: CUSTOM_THEME_SCHEMA_VERSION,
            id: p.id.to_string(),
            name: p.name.to_string(),
            author: "NFUA OS".to_string(),
            tagline: p.tagline.to_string(),
            category: p.category,
            dark_mode: p.dark_mode,
            accent_hex: parse_strict_hex(p.accent_hex)
                .unwrap_or_else(|| p.accent_hex.to_ascii_lowercase()),
            frame_tint_hex: p.frame_tint_hex.and_then(parse_strict_hex),
            taskbar_tint_hex: p.taskbar_tint_hex.and_then(parse_strict_hex),
            surface_bg: p.surface_bg,
            card_bg: p.card_bg,
            text_fg: p.text_fg,
            muted_fg: p.muted_fg,
            accent_on_bars: p.accent_on_bars,
            rounded_corners: p.rounded_corners,
            wallpaper_mode,
            wallpaper_scene,
            wallpaper_color,
            preview_swatches: p.preview_swatches,
        }
    }

    /// Capture the user's live desktop setup (`shell/theme.json`, `frames/config.json`,
    /// `taskbar/config.json`, `desktop/config.json`) under `config_root` as a portable [`CustomTheme`].
    pub fn capture_current_from(config_root: &Path, name: &str, author: &str) -> Self {
        let dir = resolve_nfua_config_dir(config_root);
        let shell_map = config::read(&dir.join("shell").join("theme.json"));
        let frames_map = config::read(&dir.join("frames").join("config.json"));
        let taskbar_map = config::read(&dir.join("taskbar").join("config.json"));
        let desktop_map = config::read(&dir.join("desktop").join("config.json"));

        let clean_name = sanitize_metadata_text(name, "Saved Setup", 40);
        let clean_author = sanitize_metadata_text(author, "Community", 32);
        let mut id = slugify_theme_id(&clean_name);
        if id.is_empty() {
            id = "saved-setup".to_string();
        }

        let mode = shell_map
            .get("apps")
            .or_else(|| shell_map.get("shell"))
            .or_else(|| shell_map.get("mode"))
            .and_then(Value::as_str)
            .and_then(ThemeMode::from_str_opt)
            .unwrap_or(ThemeMode::Dark);
        let dark_mode = mode != ThemeMode::Light;

        let accent_hex = shell_map
            .get("accent")
            .and_then(Value::as_str)
            .and_then(parse_strict_hex)
            .unwrap_or_else(|| theme::DEFAULT_ACCENT.to_string());
        let accent_rgb = hex_to_rgb_strict(&accent_hex).unwrap_or((0x00, 0x78, 0xd7));

        let palette_id = shell_map
            .get("modern_palette")
            .and_then(Value::as_str)
            .and_then(ModernPaletteId::from_str_opt)
            .unwrap_or(ModernPaletteId::TitaniumNeon);

        let fallback_tokens = ModernTokens::for_palette(palette_id, !dark_mode, &accent_hex);
        let mc = shell_map.get("modern_colors").and_then(Value::as_object);
        let read_mc = |k: &str, fb: Rgb| -> Rgb {
            mc.and_then(|m| m.get(k))
                .and_then(Value::as_str)
                .and_then(hex_to_rgb_strict)
                .unwrap_or(fb)
        };
        let surface_bg = read_mc("canvas", fallback_tokens.canvas);
        let card_bg = read_mc("card", fallback_tokens.card);
        let text_fg = read_mc("text", fallback_tokens.text);
        let muted_fg = read_mc("muted", fallback_tokens.muted);

        let rounded_corners = if let Some(v) = frames_map.get("corner_radius") {
            let r = v
                .as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                .unwrap_or(0);
            r > 0
        } else if let Some(style) = shell_map
            .get("ui_style")
            .and_then(Value::as_str)
            .and_then(UiStyle::from_str_opt)
        {
            style.is_modern()
        } else if let Some(style) = taskbar_map
            .get("style")
            .and_then(Value::as_str)
            .and_then(UiStyle::from_str_opt)
        {
            style.is_modern()
        } else {
            false
        };

        let fr_follow = frames_map.get("title_follow_accent").and_then(Value::as_bool);
        let tb_follow = taskbar_map.get("accent").and_then(Value::as_bool);
        let accent_on_bars = match (fr_follow, tb_follow) {
            (Some(a), Some(b)) => a && b,
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => false,
        };

        let frame_tint_hex = frames_map
            .get("title_active")
            .and_then(Value::as_str)
            .and_then(parse_strict_hex);

        let taskbar_tint_hex = taskbar_map
            .get("colors.background")
            .or_else(|| config::get_in(&taskbar_map, "colors.background"))
            .or_else(|| shell_map.get("taskbar_bg"))
            .or_else(|| shell_map.get("taskbar_color"))
            .and_then(Value::as_str)
            .and_then(parse_strict_hex);

        let raw_wp_mode = read_desktop_str(&desktop_map, "wallpaper.mode").to_ascii_lowercase();
        let raw_live = read_desktop_str(&desktop_map, "wallpaper.live");
        let raw_live_color = read_desktop_str(&desktop_map, "wallpaper.live_color");
        let raw_image = read_desktop_str(&desktop_map, "wallpaper.image");
        let raw_color = read_desktop_str(&desktop_map, "wallpaper.color");

        let live_low = raw_live.to_ascii_lowercase();
        let (wallpaper_mode, wallpaper_scene, wallpaper_color) =
            if raw_wp_mode == "live"
                || (!live_low.is_empty() && live_low != "off" && live_low != "hue-shift")
            {
                let mut scene = slugify_theme_id(&live_low);
                if live_low.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
                    && validate_slug(&live_low, "wallpaper_scene", 48, true).is_ok()
                {
                    scene = live_low;
                }
                if scene.is_empty() {
                    scene = "aurora-silk".to_string();
                }
                let live_color_clean = if raw_live_color.is_empty() {
                    None
                } else if let Some(h) = parse_strict_hex(&raw_live_color) {
                    Some(h)
                } else {
                    let lc = raw_live_color.to_ascii_lowercase();
                    if validate_slug(&lc, "wallpaper_color", 32, true).is_ok() {
                        Some(lc)
                    } else {
                        Some("default".to_string())
                    }
                };
                ("live".to_string(), Some(scene), live_color_clean)
            } else if raw_wp_mode == "color" || (raw_wp_mode.is_empty() && raw_image.is_empty()) {
                let col_hex = parse_strict_hex(&raw_color).unwrap_or_else(|| rgb_to_hex(surface_bg));
                ("color".to_string(), None, Some(col_hex))
            } else {
                let asset = Path::new(&raw_image)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| validate_asset_name(s, "wallpaper_scene", 64).is_ok())
                    .map(String::from);
                ("static".to_string(), asset, None)
            };

        let active_preset = shell_map.get("active_preset").and_then(Value::as_str);
        let category = infer_category(active_preset, dark_mode, rounded_corners, palette_id, surface_bg);
        let preview_swatches = default_swatches(
            surface_bg,
            card_bg,
            accent_rgb,
            frame_tint_hex.as_deref(),
            wallpaper_color.as_deref(),
        );

        let wp_desc = match wallpaper_mode.as_str() {
            "live" => wallpaper_scene.as_deref().unwrap_or("live"),
            "color" => wallpaper_color.as_deref().unwrap_or("solid"),
            _ => wallpaper_scene.as_deref().unwrap_or("wallpaper"),
        };
        let mode_label = if dark_mode { "dark" } else { "light" };
        let tagline = sanitize_metadata_text(
            &format!("Captured {mode_label} setup ({accent_hex}, {wp_desc})"),
            "Captured desktop theme setup",
            100,
        );

        Self {
            schema_version: CUSTOM_THEME_SCHEMA_VERSION,
            id,
            name: clean_name,
            author: clean_author,
            tagline,
            category,
            dark_mode,
            accent_hex,
            frame_tint_hex,
            taskbar_tint_hex,
            surface_bg,
            card_bg,
            text_fg,
            muted_fg,
            accent_on_bars,
            rounded_corners,
            wallpaper_mode,
            wallpaper_scene,
            wallpaper_color,
            preview_swatches,
        }
    }

    /// Capture the current user's live NFUA configuration under `$XDG_CONFIG_HOME/nfua` as a [`CustomTheme`].
    pub fn capture_current(name: &str, author: &str) -> Self {
        let root = paths::xdg_base(XdgKind::Config).join(paths::ROOT);
        Self::capture_current_from(&root, name, author)
    }

    /// Shell and app light/dark mode matching `dark_mode`.
    pub const fn theme_mode(&self) -> ThemeMode {
        if self.dark_mode {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        }
    }

    /// Shell UI style matching `rounded_corners` (`Modern` vs `Classic`).
    pub const fn ui_style(&self) -> UiStyle {
        if self.rounded_corners {
            UiStyle::Modern
        } else {
            UiStyle::Classic
        }
    }

    /// Window frame logical corner radius (`12` for rounded, `0` for sharp).
    pub const fn corner_radius(&self) -> i32 {
        if self.rounded_corners {
            12
        } else {
            0
        }
    }

    /// Matching built-in modern surface palette identifier.
    pub fn modern_palette_id(&self) -> ModernPaletteId {
        resolve_modern_palette_id(&self.id, self.category)
    }

    /// Build harmonized `modern_colors` overrides for `shell/theme.json`.
    pub fn modern_colors_map(&self) -> Map<String, Value> {
        build_modern_colors_map(
            self.dark_mode,
            self.surface_bg,
            self.card_bg,
            self.text_fg,
            self.muted_fg,
        )
    }

    /// Serialize this custom theme to a `serde_json::Value` matching `.nfua-theme.json` schema v1.
    pub fn to_json(&self) -> Value {
        let swatches: Vec<String> = self.preview_swatches.iter().copied().map(rgb_to_hex).collect();
        json!({
            "schema_version": self.schema_version,
            "id": self.id,
            "name": self.name,
            "author": self.author,
            "tagline": self.tagline,
            "category": self.category.to_json(),
            "dark_mode": self.dark_mode,
            "accent_hex": parse_strict_hex(&self.accent_hex).unwrap_or_else(|| self.accent_hex.clone()),
            "frame_tint_hex": self.frame_tint_hex.as_deref().and_then(parse_strict_hex),
            "taskbar_tint_hex": self.taskbar_tint_hex.as_deref().and_then(parse_strict_hex),
            "surface_bg": rgb_to_hex(self.surface_bg),
            "card_bg": rgb_to_hex(self.card_bg),
            "text_fg": rgb_to_hex(self.text_fg),
            "muted_fg": rgb_to_hex(self.muted_fg),
            "accent_on_bars": self.accent_on_bars,
            "rounded_corners": self.rounded_corners,
            "wallpaper_mode": self.wallpaper_mode,
            "wallpaper_scene": self.wallpaper_scene,
            "wallpaper_color": self.wallpaper_color,
            "preview_swatches": swatches,
        })
    }
}

/// Format `theme` as pretty-printed `.nfua-theme.json` (schema v1, matching `nfuaos.org/themes`).
pub fn to_nfua_theme_json(theme: &CustomTheme) -> String {
    serde_json::to_string_pretty(&theme.to_json()).unwrap_or_else(|_| "{}".into())
}

fn parse_rgb_value(val: &Value, field: &str) -> Result<Rgb, String> {
    if let Some(s) = val.as_str() {
        return hex_to_rgb_strict(s).ok_or_else(|| format!("invalid hex color for {field}: {s:?}"));
    }
    if let Some(arr) = val.as_array() {
        if arr.len() == 3 {
            let mut out = [0u8; 3];
            for (i, item) in arr.iter().enumerate() {
                let n = item
                    .as_u64()
                    .filter(|&v| v <= 255)
                    .ok_or_else(|| format!("invalid RGB channel in {field}"))?;
                out[i] = n as u8;
            }
            return Ok((out[0], out[1], out[2]));
        }
    }
    Err(format!("invalid color value for {field}"))
}

fn parse_opt_hex(map: &Map<String, Value>, field: &str) -> Result<Option<String>, String> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => parse_strict_hex(s)
            .map(Some)
            .ok_or_else(|| format!("invalid hex color for {field}: {s:?}")),
        Some(_) => Err(format!("{field} must be a #rrggbb string or null")),
    }
}

fn parse_opt_string(map: &Map<String, Value>, field: &str) -> Result<Option<String>, String> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{field} must be a string or null")),
    }
}

fn parse_req_bool(map: &Map<String, Value>, field: &str, default: Option<bool>) -> Result<bool, String> {
    match map.get(field) {
        Some(Value::Bool(b)) => Ok(*b),
        None => default.ok_or_else(|| format!("missing boolean field {field}")),
        Some(_) => Err(format!("{field} must be a boolean")),
    }
}

/// Parse and strictly validate a `.nfua-theme.json` document into a [`CustomTheme`].
pub fn parse_nfua_theme_json(raw: &str) -> Result<CustomTheme, String> {
    if raw.len() > MAX_THEME_FILE_BYTES {
        return Err(format!(
            "theme payload exceeds maximum size ({} > {MAX_THEME_FILE_BYTES} bytes)",
            raw.len()
        ));
    }
    if raw.contains('\0') {
        return Err("theme payload contains NUL byte".to_string());
    }
    let parsed: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid theme JSON: {e}"))?;
    let map = parsed
        .as_object()
        .ok_or_else(|| "theme JSON root must be an object".to_string())?;

    let schema_version = map
        .get("schema_version")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| "missing or invalid schema_version".to_string())?;
    if schema_version != CUSTOM_THEME_SCHEMA_VERSION {
        return Err(format!(
            "unsupported schema_version {schema_version} (expected {CUSTOM_THEME_SCHEMA_VERSION})"
        ));
    }

    let name = map
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing or invalid name".to_string())?
        .to_string();

    let id = match map.get("id") {
        None | Some(Value::Null) => {
            let slug = slugify_theme_id(&name);
            if slug.is_empty() {
                "custom-theme".to_string()
            } else {
                slug
            }
        }
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("id must be a string".to_string()),
    };

    let author = match map.get("author") {
        None | Some(Value::Null) => "Community".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("author must be a string".to_string()),
    };

    let tagline = match map.get("tagline") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("tagline must be a string".to_string()),
    };

    let category_str = map
        .get("category")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing or invalid category".to_string())?;
    let category = ThemeCategory::from_str_opt(category_str)
        .ok_or_else(|| format!("unknown theme category {category_str:?}"))?;

    let dark_mode = parse_req_bool(map, "dark_mode", None)?;

    let raw_accent = map
        .get("accent_hex")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing or invalid accent_hex".to_string())?;
    let accent_hex = parse_strict_hex(raw_accent)
        .ok_or_else(|| format!("invalid accent_hex {raw_accent:?}"))?;

    let frame_tint_hex = parse_opt_hex(map, "frame_tint_hex")?;
    let taskbar_tint_hex = parse_opt_hex(map, "taskbar_tint_hex")?;

    let surface_bg = map
        .get("surface_bg")
        .ok_or_else(|| "missing surface_bg".to_string())
        .and_then(|v| parse_rgb_value(v, "surface_bg"))?;
    let card_bg = map
        .get("card_bg")
        .ok_or_else(|| "missing card_bg".to_string())
        .and_then(|v| parse_rgb_value(v, "card_bg"))?;
    let text_fg = map
        .get("text_fg")
        .ok_or_else(|| "missing text_fg".to_string())
        .and_then(|v| parse_rgb_value(v, "text_fg"))?;
    let muted_fg = map
        .get("muted_fg")
        .ok_or_else(|| "missing muted_fg".to_string())
        .and_then(|v| parse_rgb_value(v, "muted_fg"))?;

    let accent_on_bars = parse_req_bool(map, "accent_on_bars", Some(false))?;
    let rounded_corners = parse_req_bool(map, "rounded_corners", Some(true))?;

    let wallpaper_mode = match map.get("wallpaper_mode") {
        Some(Value::String(s)) => {
            let low = s.trim().to_ascii_lowercase();
            match low.as_str() {
                "picture" => "static".to_string(),
                _ => low,
            }
        }
        None => "static".to_string(),
        Some(_) => return Err("wallpaper_mode must be a string".to_string()),
    };
    let wallpaper_scene = parse_opt_string(map, "wallpaper_scene")?;
    let wallpaper_color = parse_opt_string(map, "wallpaper_color")?.map(|c| {
        parse_strict_hex(&c).unwrap_or(c)
    });

    let accent_rgb = hex_to_rgb_strict(&accent_hex).unwrap_or((0x00, 0x78, 0xd7));
    let preview_swatches = match map.get("preview_swatches") {
        None | Some(Value::Null) => default_swatches(
            surface_bg,
            card_bg,
            accent_rgb,
            frame_tint_hex.as_deref(),
            wallpaper_color.as_deref(),
        ),
        Some(Value::Array(arr)) => {
            if arr.len() != 4 {
                return Err(format!(
                    "preview_swatches must have 4 entries, got {}",
                    arr.len()
                ));
            }
            [
                parse_rgb_value(&arr[0], "preview_swatches[0]")?,
                parse_rgb_value(&arr[1], "preview_swatches[1]")?,
                parse_rgb_value(&arr[2], "preview_swatches[2]")?,
                parse_rgb_value(&arr[3], "preview_swatches[3]")?,
            ]
        }
        Some(_) => return Err("preview_swatches must be an array of 4 colors".to_string()),
    };

    let theme = CustomTheme {
        schema_version,
        id,
        name,
        author,
        tagline,
        category,
        dark_mode,
        accent_hex,
        frame_tint_hex,
        taskbar_tint_hex,
        surface_bg,
        card_bg,
        text_fg,
        muted_fg,
        accent_on_bars,
        rounded_corners,
        wallpaper_mode,
        wallpaper_scene,
        wallpaper_color,
        preview_swatches,
    };
    validate_custom_theme(&theme)?;
    Ok(theme)
}

/// Directory storing user/community `.nfua-theme.json` files (`<config_root>/nfua/themes`).
pub fn user_themes_dir(config_root: &Path) -> PathBuf {
    config_root.join(paths::ROOT).join("themes")
}

fn ensure_not_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("refusing symlink path {}", path.display()))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("stat {}: {e}", path.display())),
    }
}

fn read_bounded_utf8(path: &Path) -> Result<String, String> {
    let meta = fs::metadata(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    if meta.len() > MAX_THEME_FILE_BYTES as u64 {
        return Err(format!(
            "theme file exceeds maximum size ({} > {MAX_THEME_FILE_BYTES} bytes)",
            meta.len()
        ));
    }
    let f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_THEME_FILE_BYTES));
    f.take((MAX_THEME_FILE_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if buf.len() > MAX_THEME_FILE_BYTES {
        return Err(format!(
            "theme file exceeds maximum size ({MAX_THEME_FILE_BYTES} bytes)"
        ));
    }
    String::from_utf8(buf).map_err(|e| format!("theme file is not valid UTF-8: {e}"))
}

/// Load and validate all `*.nfua-theme.json` themes under `<config_root>/nfua/themes`.
pub fn load_user_themes_from(config_root: &Path) -> Vec<CustomTheme> {
    let dir = user_themes_dir(config_root);
    if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.ends_with(THEME_FILE_EXT) || fname.starts_with('.') {
            continue;
        }
        let Ok(raw) = read_bounded_utf8(&path) else {
            continue;
        };
        if let Ok(theme) = parse_nfua_theme_json(&raw) {
            if seen_ids.insert(theme.id.clone()) {
                out.push(theme);
            }
        }
    }
    out.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// Load all valid user/community themes from `$XDG_CONFIG_HOME/nfua/themes`.
pub fn load_user_themes() -> Vec<CustomTheme> {
    load_user_themes_from(&paths::xdg_base(XdgKind::Config))
}

/// Validate and atomically write `theme` to `<config_root>/nfua/themes/<id>.nfua-theme.json`.
pub fn save_user_theme_to(theme: &CustomTheme, config_root: &Path) -> Result<PathBuf, String> {
    validate_custom_theme(theme)?;
    let nfua_dir = config_root.join(paths::ROOT);
    ensure_not_symlink(config_root)?;
    ensure_not_symlink(&nfua_dir)?;
    let themes_dir = user_themes_dir(config_root);
    ensure_not_symlink(&themes_dir)?;

    let dst = themes_dir.join(format!("{}{THEME_FILE_EXT}", theme.id));
    ensure_not_symlink(&dst)?;

    let mut text = to_nfua_theme_json(theme);
    if !text.ends_with('\n') {
        text.push('\n');
    }
    config::atomic_write_text(&dst, &text)
        .map_err(|e| format!("write {}: {e}", dst.display()))?;
    Ok(dst)
}

/// Validate and atomically save `theme` under `$XDG_CONFIG_HOME/nfua/themes/<id>.nfua-theme.json`.
pub fn save_user_theme(theme: &CustomTheme) -> Result<PathBuf, String> {
    save_user_theme_to(theme, &paths::xdg_base(XdgKind::Config))
}

/// Delete `<config_root>/nfua/themes/<id>.nfua-theme.json` if present, rejecting invalid slugs.
pub fn delete_user_theme_from(id: &str, config_root: &Path) -> Result<bool, String> {
    validate_slug(id, "id", 48, false)?;
    let themes_dir = user_themes_dir(config_root);
    ensure_not_symlink(&themes_dir)?;
    let path = themes_dir.join(format!("{id}{THEME_FILE_EXT}"));
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("stat {}: {e}", path.display())),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(format!("refusing non-regular theme file {}", path.display()));
            }
            match fs::remove_file(&path) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(format!("remove {}: {e}", path.display())),
            }
        }
    }
}

/// Delete a saved user theme by slug `id` from `$XDG_CONFIG_HOME/nfua/themes`.
pub fn delete_user_theme(id: &str) -> Result<bool, String> {
    delete_user_theme_from(id, &paths::xdg_base(XdgKind::Config))
}

/// Parse, validate, and import a `.nfua-theme.json` file into `<config_root>/nfua/themes`.
pub fn import_theme_file_into(src_path: &Path, config_root: &Path) -> Result<CustomTheme, String> {
    let raw = read_bounded_utf8(src_path)?;
    let theme = parse_nfua_theme_json(&raw)?;
    save_user_theme_to(&theme, config_root)?;
    Ok(theme)
}

/// Validate and atomically export `theme` as `.nfua-theme.json` to `dst_path`.
pub fn export_theme_file(theme: &CustomTheme, dst_path: &Path) -> Result<(), String> {
    validate_custom_theme(theme)?;
    ensure_not_symlink(dst_path)?;
    let mut text = to_nfua_theme_json(theme);
    if !text.ends_with('\n') {
        text.push('\n');
    }
    config::atomic_write_text(dst_path, &text)
        .map_err(|e| format!("export {}: {e}", dst_path.display()))
}

/// Validate and atomically apply a [`CustomTheme`] across `shell/theme.json`, `frames/config.json`,
/// `taskbar/config.json`, and `desktop/config.json` inside `config_root`.
pub fn apply_custom_theme_to_config_dir(
    theme: &CustomTheme,
    config_root: &Path,
) -> Result<(), String> {
    let report = validate_custom_theme(theme)?;
    let mut normalized = theme.clone();
    let avg_lum = (theme::relative_luminance_rgb(normalized.surface_bg)
        + theme::relative_luminance_rgb(normalized.card_bg))
        * 0.5;
    normalized.dark_mode = avg_lum < 0.45;
    if !report.passes_aa || !contrast_report(&normalized).passes_aa {
        auto_fix_ink(&mut normalized);
    }
    let wallpaper = match normalized.wallpaper_mode.as_str() {
        "static" => ResolvedWallpaper::Static(
            normalized
                .wallpaper_scene
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_STATIC_WALLPAPER),
        ),
        "live" => ResolvedWallpaper::Live {
            scene: normalized
                .wallpaper_scene
                .as_deref()
                .ok_or_else(|| "missing wallpaper_scene for live mode".to_string())?,
            color: normalized
                .wallpaper_color
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("default"),
        },
        "color" => {
            let rgb = normalized
                .wallpaper_color
                .as_deref()
                .and_then(hex_to_rgb_strict)
                .unwrap_or(normalized.surface_bg);
            ResolvedWallpaper::Color(rgb)
        }
        other => return Err(format!("invalid wallpaper_mode {other:?}")),
    };
    let spec = ResolvedThemeSpec {
        id: &normalized.id,
        category: normalized.category,
        dark_mode: normalized.dark_mode,
        accent_hex: &normalized.accent_hex,
        frame_tint_hex: normalized.frame_tint_hex.as_deref(),
        taskbar_tint_hex: normalized.taskbar_tint_hex.as_deref(),
        surface_bg: normalized.surface_bg,
        card_bg: normalized.card_bg,
        text_fg: normalized.text_fg,
        muted_fg: normalized.muted_fg,
        accent_on_bars: normalized.accent_on_bars,
        rounded_corners: normalized.rounded_corners,
        wallpaper,
    };
    apply_resolved_theme_to_config_dir(&spec, config_root)
}

/// Validate and apply a [`CustomTheme`] to the active user's NFUA configuration directory
/// (`$XDG_CONFIG_HOME/nfua`) and notify live shell daemons outside test/automation sessions.
pub fn apply_custom_theme(theme: &CustomTheme) -> Result<(), String> {
    let config_root = paths::xdg_base(XdgKind::Config).join(paths::ROOT);
    apply_custom_theme_to_config_dir(theme, &config_root)?;
    if !paths::in_test() && !paths::in_automation() {
        theme::reload_shell_daemons(&["nfua-wm", "nfua-taskbar", "nfua-desktop"]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_config_root(label: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nfua-themes-gallery-{label}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn curated_presets_count_unique_ids_and_valid_hex_strings() {
        let all = all_themes();
        assert_eq!(all.len(), 10, "expected 10 curated built-in themes");

        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for p in all {
            assert!(!p.id.is_empty());
            assert!(!p.name.is_empty());
            assert!(!p.tagline.is_empty());
            assert!(ids.insert(p.id), "duplicate preset id: {}", p.id);
            assert!(names.insert(p.name), "duplicate preset name: {}", p.name);

            let acc = theme::parse_hex(p.accent_hex)
                .unwrap_or_else(|| panic!("{}: invalid accent_hex {}", p.id, p.accent_hex));
            let acc_rgb = theme::hex_to_rgb(&acc).unwrap();
            assert_eq!(p.preview_swatches[1], p.surface_bg, "{}: swatch[1]", p.id);
            assert_eq!(p.preview_swatches[2], p.card_bg, "{}: swatch[2]", p.id);
            assert_eq!(p.preview_swatches[3], acc_rgb, "{}: swatch[3]", p.id);

            if let Some(ft) = p.frame_tint_hex {
                assert!(theme::parse_hex(ft).is_some(), "{}: invalid frame_tint_hex {ft}", p.id);
            }
            if let Some(tb) = p.taskbar_tint_hex {
                assert!(theme::parse_hex(tb).is_some(), "{}: invalid taskbar_tint_hex {tb}", p.id);
            }
        }
    }

    #[test]
    fn every_preset_passes_wcag_aa_contrast_on_surface_and_card() {
        for p in all_themes() {
            let on_surface = contrast_ratio(p.text_fg, p.surface_bg);
            let on_card = contrast_ratio(p.text_fg, p.card_bg);
            assert!(
                on_surface >= 4.5,
                "{}: text_fg on surface_bg contrast {:.2} < 4.5",
                p.id,
                on_surface
            );
            assert!(
                on_card >= 4.5,
                "{}: text_fg on card_bg contrast {:.2} < 4.5",
                p.id,
                on_card
            );

            let muted_surface = contrast_ratio(p.muted_fg, p.surface_bg);
            let muted_card = contrast_ratio(p.muted_fg, p.card_bg);
            assert!(
                muted_surface >= 4.5,
                "{}: muted_fg on surface_bg contrast {:.2} < 4.5",
                p.id,
                muted_surface
            );
            assert!(
                muted_card >= 4.5,
                "{}: muted_fg on card_bg contrast {:.2} < 4.5",
                p.id,
                muted_card
            );

            if let Some(tb_hex) = p.taskbar_tint_hex {
                let tb_rgb = theme::hex_to_rgb(tb_hex).unwrap();
                let on_tb = contrast_ratio(p.text_fg, tb_rgb);
                assert!(
                    on_tb >= 4.5,
                    "{}: text_fg on taskbar_tint contrast {:.2} < 4.5",
                    p.id,
                    on_tb
                );
            }
        }
    }

    #[test]
    fn lookup_and_category_filtering_cover_all_categories() {
        for cat in ThemeCategory::ALL {
            assert_eq!(ThemeCategory::from_str_opt(cat.as_str()), Some(cat));
            assert!(!themes_by_category(cat).is_empty(), "empty category: {cat:?}");
        }

        let warm = find_theme("warm-cream").expect("warm-cream exists");
        assert_eq!(warm.category, ThemeCategory::CozyWarm);
        assert!(!warm.dark_mode);
        assert_eq!(warm.surface_bg, (0xfa, 0xf5, 0xeb));
        assert_eq!(warm.card_bg, (0xff, 0xfd, 0xf8));
        assert_eq!(warm.text_fg, (0x2c, 0x24, 0x1e));
        assert_eq!(warm.accent_hex, "#c85a32");
        assert_eq!(warm.taskbar_tint_hex, Some("#efe4d2"));

        assert_eq!(find_theme("  WARM-CREAM "), Some(warm));
        assert!(find_theme("nonexistent-theme").is_none());
        assert!(find_theme("").is_none());

        let classic = find_theme("classic-sharp").expect("classic-sharp exists");
        assert!(!classic.rounded_corners);
        assert_eq!(classic.corner_radius(), 0);
        assert_eq!(classic.ui_style(), UiStyle::Classic);

        let stealth = find_theme("esports-stealth").expect("esports-stealth exists");
        assert!(!stealth.rounded_corners);
        assert_eq!(stealth.category, ThemeCategory::EsportsDark);
    }

    #[test]
    fn json_serialization_and_resolution_round_trip() {
        for p in all_themes() {
            let val = p.to_json();
            let raw = p.to_json_string();
            let parsed: Value = serde_json::from_str(&raw).expect("valid JSON");
            assert_eq!(parsed, val);
            assert_eq!(ThemePreset::from_json(&parsed), Some(p));
        }
    }

    #[test]
    fn apply_theme_to_config_dir_writes_valid_json_and_preserves_siblings() {
        let root = temp_config_root("apply");

        // Pre-populate unrelated sibling keys in each config file to verify merge_write preserves them.
        let shell_dir = root.join("shell");
        let desktop_dir = root.join("desktop");
        let taskbar_dir = root.join("taskbar");
        let frames_dir = root.join("frames");
        for d in [&shell_dir, &desktop_dir, &taskbar_dir, &frames_dir] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(shell_dir.join("theme.json"), r#"{"custom_flag":true}"#).unwrap();
        fs::write(desktop_dir.join("config.json"), r#"{"icon_size":64}"#).unwrap();
        fs::write(taskbar_dir.join("config.json"), r#"{"alignment":"center"}"#).unwrap();
        fs::write(frames_dir.join("config.json"), r#"{"button_side":"left"}"#).unwrap();

        // 1. Cozy warm solid-color light theme with sandstone taskbar tint
        let warm = find_theme("warm-cream").unwrap();
        apply_theme_to_config_dir(warm, &root).unwrap();

        assert_eq!(active_theme_id_from_dir(&root).as_deref(), Some("warm-cream"));

        let th = config::read(&shell_dir.join("theme.json"));
        assert_eq!(th.get("apps"), Some(&json!("light")));
        assert_eq!(th.get("shell"), Some(&json!("light")));
        assert_eq!(th.get("accent"), Some(&json!("#c85a32")));
        assert_eq!(th.get("ui_style"), Some(&json!("modern")));
        assert_eq!(th.get("taskbar_bg"), Some(&json!("#efe4d2")));
        assert_eq!(th.get("custom_flag"), Some(&json!(true)));
        assert_eq!(
            config::get_in(&th, "modern_colors.canvas"),
            Some(&json!("#faf5eb"))
        );
        assert_eq!(
            config::get_in(&th, "modern_colors.card"),
            Some(&json!("#fffdf8"))
        );

        let fr = config::read(&frames_dir.join("config.json"));
        assert_eq!(fr.get("corner_radius"), Some(&json!(12)));
        assert_eq!(fr.get("button_style"), Some(&json!("modern")));
        assert_eq!(fr.get("title_active"), Some(&json!("#f0e7d8")));
        assert_eq!(fr.get("button_side"), Some(&json!("left")));

        let tb = config::read(&taskbar_dir.join("config.json"));
        assert_eq!(tb.get("style"), Some(&json!("modern")));
        assert_eq!(tb.get("accent"), Some(&json!(false)));
        assert_eq!(tb.get("alignment"), Some(&json!("center")));
        assert_eq!(
            config::get_in(&tb, "colors.background"),
            Some(&json!("#efe4d2"))
        );

        let dk = config::read(&desktop_dir.join("config.json"));
        assert_eq!(dk.get("icon_size"), Some(&json!(64)));
        assert_eq!(config::get_in(&dk, "wallpaper.mode"), Some(&json!("color")));
        assert_eq!(
            config::get_in(&dk, "wallpaper.color"),
            Some(&json!("#4a372d"))
        );
        assert_eq!(config::get_in(&dk, "wallpaper.live"), Some(&json!("off")));

        // 2. Switch to live-scene dark theme (nordic-slate)
        let nordic = find_theme("nordic-slate").unwrap();
        apply_theme_to_config_dir(nordic, &root).unwrap();

        let th2 = config::read(&shell_dir.join("theme.json"));
        assert_eq!(th2.get("apps"), Some(&json!("dark")));
        assert_eq!(th2.get("accent"), Some(&json!("#64b5f6")));
        let dk2 = config::read(&desktop_dir.join("config.json"));
        assert_eq!(config::get_in(&dk2, "wallpaper.mode"), Some(&json!("live")));
        assert_eq!(
            config::get_in(&dk2, "wallpaper.live"),
            Some(&json!("aurora-silk"))
        );
        assert_eq!(
            config::get_in(&dk2, "wallpaper.live_color"),
            Some(&json!("borealis"))
        );

        // 3. Switch to sharp classic static-asset theme (classic-sharp) -> clears custom tints!
        let classic = find_theme("classic-sharp").unwrap();
        apply_theme_to_config_dir(classic, &root).unwrap();

        let th3 = config::read(&shell_dir.join("theme.json"));
        assert_eq!(th3.get("ui_style"), Some(&json!("classic")));
        assert!(th3.get("taskbar_bg").is_none());

        let fr3 = config::read(&frames_dir.join("config.json"));
        assert_eq!(fr3.get("corner_radius"), Some(&json!(0)));
        assert_eq!(fr3.get("button_style"), Some(&json!("classic")));
        assert!(fr3.get("title_active").is_none());

        let tb3 = config::read(&taskbar_dir.join("config.json"));
        assert_eq!(tb3.get("style"), Some(&json!("classic")));
        assert!(config::get_in(&tb3, "colors.background").is_none());

        let dk3 = config::read(&desktop_dir.join("config.json"));
        assert_eq!(
            config::get_in(&dk3, "wallpaper.mode"),
            Some(&json!("picture"))
        );
        assert!(config::get_in(&dk3, "wallpaper.image")
            .and_then(Value::as_str)
            .is_some_and(|s| {
                s.ends_with("nfua-midnight-silk-4k.jpg")
                    || s.ends_with("nfua-midnight-silk-4k.png")
            }));
        assert_eq!(config::get_in(&dk3, "wallpaper.live"), Some(&json!("off")));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn contrast_ratio_matches_wcag_reference_points() {
        assert!((contrast_ratio((255, 255, 255), (0, 0, 0)) - 21.0).abs() < 0.01);
        assert!((contrast_ratio((128, 128, 128), (128, 128, 128)) - 1.0).abs() < 0.001);
    }

    #[test]
    fn apply_every_builtin_preset_round_trips_theme_readers() {
        const EXPECTED_IDS: [&str; 10] = [
            "nfua-obsidian",
            "midnight-neon",
            "warm-cream",
            "latte-linen",
            "sakura-pastel",
            "sky-pastel",
            "nordic-slate",
            "esports-stealth",
            "amber-dusk",
            "classic-sharp",
        ];
        for id in EXPECTED_IDS {
            assert!(find_theme(id).is_some(), "missing expected preset {id}");
        }

        let root = temp_config_root("all10");
        for p in all_themes() {
            apply_theme_to_config_dir(p, &root).unwrap();
            let theme_json = root.join("shell").join("theme.json");
            let (apps, shell, accent) = theme::read_theme_from(&theme_json);
            let want_mode = if p.dark_mode { ThemeMode::Dark } else { ThemeMode::Light };
            assert_eq!(apps, want_mode, "{}", p.id);
            assert_eq!(shell, want_mode, "{}", p.id);
            assert_eq!(accent, theme::parse_hex(p.accent_hex).unwrap(), "{}", p.id);
            assert_eq!(
                theme::read_ui_style_from(&theme_json),
                if p.rounded_corners { UiStyle::Modern } else { UiStyle::Classic },
                "{}",
                p.id
            );
            assert_eq!(active_theme_id_from_dir(&root).as_deref(), Some(p.id));
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_accent_on_bars_and_rejects_bad_hex() {
        let root = temp_config_root("accent_bars");
        let mut custom = *find_theme("nfua-obsidian").unwrap();
        custom.accent_on_bars = true;
        custom.taskbar_tint_hex = Some("#112233");
        apply_theme_to_config_dir(&custom, &root).unwrap();

        let tb = config::read(&root.join("taskbar").join("config.json"));
        assert_eq!(tb.get("accent"), Some(&json!(true)));
        assert!(config::get_in(&tb, "colors.background").is_none());
        let fr = config::read(&root.join("frames").join("config.json"));
        assert_eq!(fr.get("title_follow_accent"), Some(&json!(true)));
        assert_eq!(fr.get("accent_border"), Some(&json!(true)));

        let mut broken = custom;
        broken.accent_hex = "not-hex";
        assert!(apply_theme_to_config_dir(&broken, &root).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_static_wallpaper_path_finds_existing_and_falls_back() {
        let root = temp_config_root("wp_resolve");
        let existing = root.join("nfua-crimson-chevron-4k.png");
        fs::write(&existing, b"png").unwrap();

        assert_eq!(
            resolve_static_wallpaper_path_in("nfua-crimson-chevron-4k", std::slice::from_ref(&root)),
            existing.to_string_lossy()
        );
        assert_eq!(
            resolve_static_wallpaper_path_in(
                "nfua-crimson-chevron-4k.jpg",
                std::slice::from_ref(&root)
            ),
            existing.to_string_lossy()
        );
        assert_eq!(
            resolve_static_wallpaper_path_in("/abs/custom.jpg", std::slice::from_ref(&root)),
            "/abs/custom.jpg"
        );
        assert_eq!(
            resolve_static_wallpaper_path_in("nfua-missing-4k.jpg", std::slice::from_ref(&root)),
            "/usr/share/backgrounds/nfua/nfua-missing-4k.jpg"
        );
        assert_eq!(
            resolve_static_wallpaper_path_in("nfua-missing-4k", std::slice::from_ref(&root)),
            "/usr/share/backgrounds/nfua/nfua-missing-4k.jpg"
        );
        assert_eq!(
            resolve_static_wallpaper_path_in("", std::slice::from_ref(&root)),
            ""
        );
        assert_eq!(resolve_static_wallpaper_path("   "), "");
        let abs_stem = root.join("nfua-crimson-chevron-4k");
        assert_eq!(
            resolve_static_wallpaper_path_in(
                &abs_stem.to_string_lossy(),
                std::slice::from_ref(&root)
            ),
            existing.to_string_lossy()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn light_solid_wallpapers_pop_against_windows_and_white_desktop_labels() {
        for id in ["warm-cream", "latte-linen", "sky-pastel"] {
            let p = find_theme(id).expect("light preset exists");
            assert!(!p.dark_mode);
            let WallpaperPresetHint::SolidColor(wp_rgb) = p.wallpaper_hint else {
                panic!("{id} should use SolidColor wallpaper");
            };
            assert_eq!(p.preview_swatches[0], wp_rgb, "{id}: swatch[0] matches wallpaper");
            let label_contrast = contrast_ratio((255, 255, 255), wp_rgb);
            let window_sep = contrast_ratio(p.surface_bg, wp_rgb);
            assert!(
                label_contrast >= 7.0,
                "{id}: white desktop icon label contrast {label_contrast:.2} < 7.0"
            );
            assert!(
                window_sep >= 7.0,
                "{id}: floating window contrast {window_sep:.2} < 7.0"
            );
        }
    }

    #[test]
    fn custom_theme_round_trip_all_10_presets_and_identical_config_apply() {
        for p in all_themes() {
            let custom = CustomTheme::from_preset(p);
            let report = validate_custom_theme(&custom)
                .unwrap_or_else(|e| panic!("{} validation failed: {e}", p.id));
            assert!(report.passes_aa, "{}: expected AA pass", p.id);
            assert!(report.surface_contrast >= 4.5, "{}", p.id);
            assert!(report.card_contrast >= 4.5, "{}", p.id);
            assert!(report.muted_contrast >= 4.5, "{}", p.id);

            let json_text = to_nfua_theme_json(&custom);
            let reparsed = parse_nfua_theme_json(&json_text)
                .unwrap_or_else(|e| panic!("{} parse failed: {e}", p.id));
            assert_eq!(reparsed, custom, "{} JSON round-trip mismatch", p.id);

            let dir_builtin = temp_config_root("cmp-builtin");
            let dir_custom = temp_config_root("cmp-custom");
            apply_theme_to_config_dir(p, &dir_builtin).unwrap();
            apply_custom_theme_to_config_dir(&reparsed, &dir_custom).unwrap();

            for rel in [
                "shell/theme.json",
                "frames/config.json",
                "taskbar/config.json",
                "desktop/config.json",
            ] {
                let b_val = config::read(&dir_builtin.join(rel));
                let c_val = config::read(&dir_custom.join(rel));
                assert_eq!(c_val, b_val, "{}: mismatch in {rel}", p.id);
            }
            let _ = fs::remove_dir_all(&dir_builtin);
            let _ = fs::remove_dir_all(&dir_custom);
        }
    }

    #[test]
    fn user_themes_save_load_import_export_delete_and_apply_in_temp_dir() {
        let xdg_root = temp_config_root("user-themes");
        let nfua_root = xdg_root.join("nfua");
        let themes_dir = user_themes_dir(&xdg_root);
        assert_eq!(themes_dir, nfua_root.join("themes"));

        let mut custom = CustomTheme::from_preset(find_theme("midnight-neon").unwrap());
        custom.id = slugify_theme_id("Cyber Biolume 2026!!");
        assert_eq!(custom.id, "cyber-biolume-2026");
        custom.name = "Cyber Biolume".to_string();
        custom.author = "Community".to_string();
        custom.tagline = "Deep indigo shell with bioluminescent live backdrop".to_string();
        custom.accent_hex = "#14f195".to_string();
        custom.wallpaper_mode = "live".to_string();
        custom.wallpaper_scene = Some("bioluminescent".to_string());
        custom.wallpaper_color = Some("accent".to_string());
        custom.preview_swatches[3] = (0x14, 0xf1, 0x95);

        let saved_path = save_user_theme_to(&custom, &xdg_root).unwrap();
        assert_eq!(saved_path, themes_dir.join("cyber-biolume-2026.nfua-theme.json"));
        assert!(saved_path.is_file());

        // Non-theme files and corrupt files are safely ignored.
        fs::write(themes_dir.join("notes.txt"), "ignore me").unwrap();
        fs::write(themes_dir.join("broken.nfua-theme.json"), "{broken json").unwrap();

        let loaded = load_user_themes_from(&xdg_root);
        assert_eq!(loaded, vec![custom.clone()]);

        // Export to external file, then import into a second isolated config root.
        let export_path = xdg_root.join("exported.nfua-theme.json");
        export_theme_file(&custom, &export_path).unwrap();
        let xdg_root2 = temp_config_root("user-themes-import");
        let imported = import_theme_file_into(&export_path, &xdg_root2).unwrap();
        assert_eq!(imported, custom);
        assert_eq!(load_user_themes_from(&xdg_root2), vec![custom.clone()]);

        // Apply custom theme to isolated nfua config dir.
        apply_custom_theme_to_config_dir(&imported, &nfua_root).unwrap();
        assert_eq!(
            active_theme_id_from_dir(&nfua_root).as_deref(),
            Some("cyber-biolume-2026")
        );
        let dk = config::read(&nfua_root.join("desktop").join("config.json"));
        assert_eq!(config::get_in(&dk, "wallpaper.mode"), Some(&json!("live")));
        assert_eq!(
            config::get_in(&dk, "wallpaper.live"),
            Some(&json!("bioluminescent"))
        );

        // Delete removes existing file and returns false on second attempt.
        assert!(delete_user_theme_from("cyber-biolume-2026", &xdg_root).unwrap());
        assert!(!delete_user_theme_from("cyber-biolume-2026", &xdg_root).unwrap());
        assert!(load_user_themes_from(&xdg_root).is_empty());

        let _ = fs::remove_dir_all(&xdg_root);
        let _ = fs::remove_dir_all(&xdg_root2);
    }

    #[test]
    fn security_rejects_traversal_xss_bad_hex_and_oversized_payloads() {
        let base = CustomTheme::from_preset(find_theme("nfua-obsidian").unwrap());
        let xdg_root = temp_config_root("security");

        // 1. Path traversal IDs rejected across validate, JSON parse, save, and delete
        for bad_id in ["../evil", "a/b", "a\\b", "..", ".", "-lead", "trail-", "UPPER", ""] {
            let mut t = base.clone();
            t.id = bad_id.to_string();
            assert!(validate_custom_theme(&t).is_err(), "accepted bad id {bad_id:?}");
            assert!(save_user_theme_to(&t, &xdg_root).is_err());
            assert!(delete_user_theme_from(bad_id, &xdg_root).is_err());

            let mut val = base.to_json();
            val["id"] = json!(bad_id);
            let raw = serde_json::to_string(&val).unwrap();
            assert!(parse_nfua_theme_json(&raw).is_err(), "parsed bad id {bad_id:?}");
        }

        // Traversal in wallpaper_scene
        for bad_scene in ["../../etc/passwd", "/abs/path", "sub\\file", "<script>"] {
            let mut t = base.clone();
            t.wallpaper_mode = "static".to_string();
            t.wallpaper_scene = Some(bad_scene.to_string());
            assert!(validate_custom_theme(&t).is_err(), "accepted bad scene {bad_scene:?}");
        }

        // 2. HTML/script injection, control chars, and bidi overrides rejected in metadata
        for bad_text in [
            "<script>alert(1)</script>",
            "<img src=x onerror=alert(1)>",
            "javascript:alert(1)",
            "vbscript:msgbox(1)",
            "data:text/html,<svg>",
            "bad\nline",
            "null\0byte",
            "bidi\u{202e}override",
        ] {
            let mut t1 = base.clone();
            t1.name = bad_text.to_string();
            assert!(validate_custom_theme(&t1).is_err(), "accepted bad name {bad_text:?}");

            let mut t2 = base.clone();
            t2.author = bad_text.to_string();
            assert!(validate_custom_theme(&t2).is_err(), "accepted bad author {bad_text:?}");

            let mut t3 = base.clone();
            t3.tagline = bad_text.to_string();
            assert!(validate_custom_theme(&t3).is_err(), "accepted bad tagline {bad_text:?}");
        }

        // 3. Empty / whitespace-only / oversized metadata
        let mut empty_name = base.clone();
        empty_name.name = "   ".to_string();
        assert!(validate_custom_theme(&empty_name).is_err());

        let mut long_name = base.clone();
        long_name.name = "A".repeat(41);
        assert!(validate_custom_theme(&long_name).is_err());

        let mut long_author = base.clone();
        long_author.author = "B".repeat(33);
        assert!(validate_custom_theme(&long_author).is_err());

        let mut long_tagline = base.clone();
        long_tagline.tagline = "C".repeat(101);
        assert!(validate_custom_theme(&long_tagline).is_err());

        let mut long_id = base.clone();
        long_id.id = "x".repeat(49);
        assert!(validate_custom_theme(&long_id).is_err());

        // 4. Bad hex strings (including "+12345" sign quirk)
        for bad_hex in ["not-hex", "#123", "#12345", "#+12345", "#zzzzzz", "0078d7"] {
            let mut t = base.clone();
            t.accent_hex = bad_hex.to_string();
            assert!(validate_custom_theme(&t).is_err(), "accepted bad accent {bad_hex:?}");

            let mut t_ft = base.clone();
            t_ft.frame_tint_hex = Some(bad_hex.to_string());
            assert!(validate_custom_theme(&t_ft).is_err(), "accepted bad frame_tint {bad_hex:?}");

            let mut t_tb = base.clone();
            t_tb.taskbar_tint_hex = Some(bad_hex.to_string());
            assert!(validate_custom_theme(&t_tb).is_err(), "accepted bad taskbar_tint {bad_hex:?}");

            let mut t_wp = base.clone();
            t_wp.wallpaper_mode = "color".to_string();
            t_wp.wallpaper_scene = None;
            t_wp.wallpaper_color = Some(bad_hex.to_string());
            assert!(validate_custom_theme(&t_wp).is_err(), "accepted bad wp_color {bad_hex:?}");
        }

        // 5. Wrong schema_version & oversized payload
        let mut bad_ver = base.to_json();
        bad_ver["schema_version"] = json!(99);
        assert!(parse_nfua_theme_json(&serde_json::to_string(&bad_ver).unwrap()).is_err());

        let mut huge_val = base.to_json();
        huge_val["tagline"] = json!("x".repeat(MAX_THEME_FILE_BYTES + 128));
        let huge_raw = serde_json::to_string(&huge_val).unwrap();
        assert!(parse_nfua_theme_json(&huge_raw).is_err());

        let huge_path = xdg_root.join("huge.nfua-theme.json");
        fs::write(&huge_path, &huge_raw).unwrap();
        assert!(import_theme_file_into(&huge_path, &xdg_root).is_err());

        // 6. Auto-slugify when "id" is omitted from valid JSON
        let mut omitted_id = base.to_json();
        omitted_id.as_object_mut().unwrap().remove("id");
        omitted_id["name"] = json!("Twilight Cozy Mix");
        let auto_parsed = parse_nfua_theme_json(&serde_json::to_string(&omitted_id).unwrap()).unwrap();
        assert_eq!(auto_parsed.id, "twilight-cozy-mix");

        // Omitted id + Ukrainian Cyrillic name transliterates cleanly into ASCII slug
        let mut uk_name = base.to_json();
        uk_name.as_object_mut().unwrap().remove("id");
        uk_name["name"] = json!("Нічна Тема");
        let uk_parsed = parse_nfua_theme_json(&serde_json::to_string(&uk_name).unwrap()).unwrap();
        assert_eq!(uk_parsed.id, "nichna-tema");

        // Omitted id + pure-symbol name that slugifies empty falls back to "custom-theme"
        let mut symbols_only = base.to_json();
        symbols_only.as_object_mut().unwrap().remove("id");
        symbols_only["name"] = json!("*** !!!");
        let fallback_parsed =
            parse_nfua_theme_json(&serde_json::to_string(&symbols_only).unwrap()).unwrap();
        assert_eq!(fallback_parsed.id, "custom-theme");

        // Apply normalizes wrong dark_mode polarity & fixes failing AA ink automatically
        let mut bad_apply = CustomTheme::from_preset(find_theme("warm-cream").unwrap());
        bad_apply.dark_mode = true; // wrong polarity for light surface
        bad_apply.text_fg = bad_apply.surface_bg; // unreadable
        let apply_root = temp_config_root("apply-polarity-fix");
        apply_custom_theme_to_config_dir(&bad_apply, &apply_root).unwrap();
        let sh = config::read(&apply_root.join("shell").join("theme.json"));
        assert_eq!(sh.get("apps"), Some(&json!("light")));
        let fixed_text = parse_rgb_value(
            config::get_in(&sh, "modern_colors.text").unwrap(),
            "text",
        )
        .unwrap();
        assert!(contrast_ratio(fixed_text, bad_apply.surface_bg) >= 4.5);
        let _ = fs::remove_dir_all(&apply_root);

        let _ = fs::remove_dir_all(&xdg_root);
    }

    #[test]
    fn contrast_audit_and_auto_fix_ink_cover_dark_light_midgrey_and_split() {
        // Dark theme with unreadable dark text
        let mut dark_bad = CustomTheme::from_preset(find_theme("nfua-obsidian").unwrap());
        dark_bad.text_fg = (20, 24, 32);
        dark_bad.muted_fg = (18, 22, 28);
        let r_bad = validate_custom_theme(&dark_bad).unwrap();
        assert!(!r_bad.passes_aa);
        assert!(r_bad.surface_contrast < 4.5);
        assert!(r_bad.card_contrast < 4.5);

        auto_fix_ink(&mut dark_bad);
        let r_fixed = validate_custom_theme(&dark_bad).unwrap();
        assert!(r_fixed.passes_aa);
        assert!(r_fixed.surface_contrast >= 4.5);
        assert!(r_fixed.card_contrast >= 4.5);
        assert!(r_fixed.muted_contrast >= 4.5);

        // Light theme with unreadable pale text
        let mut light_bad = CustomTheme::from_preset(find_theme("warm-cream").unwrap());
        light_bad.text_fg = (245, 240, 230);
        light_bad.muted_fg = (235, 228, 218);
        assert!(!validate_custom_theme(&light_bad).unwrap().passes_aa);
        auto_fix_ink(&mut light_bad);
        let r_light = validate_custom_theme(&light_bad).unwrap();
        assert!(r_light.passes_aa);
        assert!(r_light.muted_contrast >= 4.5);

        // Mid-grey background where white is < 4.5 (3.95) and black is >= 4.5 (5.32)
        let mut mid = light_bad.clone();
        mid.surface_bg = (128, 128, 128);
        mid.card_bg = (128, 128, 128);
        mid.text_fg = (132, 132, 132);
        mid.muted_fg = (126, 126, 126);
        auto_fix_ink(&mut mid);
        let r_mid = validate_custom_theme(&mid).unwrap();
        assert!(r_mid.passes_aa);
        assert!(r_mid.muted_contrast >= 4.5);

        // Pathological split surface/card: pure black surface + pure white card
        let mut split = dark_bad.clone();
        split.surface_bg = (0, 0, 0);
        split.card_bg = (255, 255, 255);
        split.text_fg = (0, 0, 0);
        split.muted_fg = (255, 255, 255);
        auto_fix_ink(&mut split);
        let r_split = validate_custom_theme(&split).unwrap();
        assert!(r_split.passes_aa);
        assert!(r_split.muted_contrast >= 4.5);
    }

    #[test]
    fn capture_current_from_saves_and_faithfully_restores_user_setup() {
        let xdg_root = temp_config_root("capture-restore");
        let nfua_root = xdg_root.join("nfua");

        // Build a bespoke user setup across shell, frames, taskbar, and desktop
        let mut hand_tuned = CustomTheme::from_preset(find_theme("midnight-neon").unwrap());
        hand_tuned.id = "my-rig-night".to_string();
        hand_tuned.name = "My Rig Night".to_string();
        hand_tuned.accent_hex = "#ff66aa".to_string();
        hand_tuned.frame_tint_hex = Some("#1a1026".to_string());
        hand_tuned.taskbar_tint_hex = Some("#120b1c".to_string());
        hand_tuned.surface_bg = (0x0d, 0x09, 0x15);
        hand_tuned.card_bg = (0x17, 0x11, 0x24);
        hand_tuned.text_fg = (0xf6, 0xf2, 0xff);
        hand_tuned.muted_fg = (0xa8, 0x99, 0xc4);
        hand_tuned.wallpaper_mode = "live".to_string();
        hand_tuned.wallpaper_scene = Some("twilight-comets".to_string());
        hand_tuned.wallpaper_color = Some("gold".to_string());
        apply_custom_theme_to_config_dir(&hand_tuned, &nfua_root).unwrap();

        // User captures current setup (even if name has naughty chars, capture sanitizes cleanly)
        let captured = CustomTheme::capture_current_from(&nfua_root, "Saved <Night> Setup", "Alex");
        assert!(validate_custom_theme(&captured).is_ok());
        assert_eq!(captured.id, "saved-night-setup");
        assert!(captured.dark_mode);
        assert_eq!(captured.accent_hex, "#ff66aa");
        assert_eq!(captured.frame_tint_hex.as_deref(), Some("#1a1026"));
        assert_eq!(captured.taskbar_tint_hex.as_deref(), Some("#120b1c"));
        assert_eq!(captured.surface_bg, (0x0d, 0x09, 0x15));
        assert_eq!(captured.card_bg, (0x17, 0x11, 0x24));
        assert_eq!(captured.text_fg, (0xf6, 0xf2, 0xff));
        assert_eq!(captured.muted_fg, (0xa8, 0x99, 0xc4));
        assert!(captured.rounded_corners);
        assert!(!captured.accent_on_bars);
        assert_eq!(captured.wallpaper_mode, "live");
        assert_eq!(captured.wallpaper_scene.as_deref(), Some("twilight-comets"));
        assert_eq!(captured.wallpaper_color.as_deref(), Some("gold"));

        // Save captured preset into <xdg_root>/nfua/themes/
        save_user_theme_to(&captured, &xdg_root).unwrap();

        // User experiments by switching to a totally different built-in theme (classic-sharp)
        apply_theme_to_config_dir(find_theme("classic-sharp").unwrap(), &nfua_root).unwrap();
        assert_eq!(
            active_theme_id_from_dir(&nfua_root).as_deref(),
            Some("classic-sharp")
        );

        // User restores their saved setup from user themes
        let loaded = load_user_themes_from(&xdg_root);
        let restored = loaded
            .iter()
            .find(|t| t.id == "saved-night-setup")
            .expect("captured theme persisted");
        apply_custom_theme_to_config_dir(restored, &nfua_root).unwrap();

        // Verify all 4 live config files faithfully match original setup
        let th = config::read(&nfua_root.join("shell").join("theme.json"));
        assert_eq!(th.get("apps"), Some(&json!("dark")));
        assert_eq!(th.get("accent"), Some(&json!("#ff66aa")));
        assert_eq!(th.get("ui_style"), Some(&json!("modern")));
        assert_eq!(th.get("taskbar_bg"), Some(&json!("#120b1c")));
        assert_eq!(config::get_in(&th, "modern_colors.canvas"), Some(&json!("#0d0915")));
        assert_eq!(config::get_in(&th, "modern_colors.card"), Some(&json!("#171124")));
        assert_eq!(config::get_in(&th, "modern_colors.text"), Some(&json!("#f6f2ff")));
        assert_eq!(config::get_in(&th, "modern_colors.muted"), Some(&json!("#a899c4")));

        let fr = config::read(&nfua_root.join("frames").join("config.json"));
        assert_eq!(fr.get("corner_radius"), Some(&json!(12)));
        assert_eq!(fr.get("title_active"), Some(&json!("#1a1026")));
        assert_eq!(fr.get("title_follow_accent"), Some(&json!(false)));

        let tb = config::read(&nfua_root.join("taskbar").join("config.json"));
        assert_eq!(tb.get("style"), Some(&json!("modern")));
        assert_eq!(tb.get("accent"), Some(&json!(false)));
        assert_eq!(config::get_in(&tb, "colors.background"), Some(&json!("#120b1c")));
        assert_eq!(config::get_in(&tb, "colors.text"), Some(&json!("#f6f2ff")));

        let dk = config::read(&nfua_root.join("desktop").join("config.json"));
        assert_eq!(config::get_in(&dk, "wallpaper.mode"), Some(&json!("live")));
        assert_eq!(config::get_in(&dk, "wallpaper.live"), Some(&json!("twilight-comets")));
        assert_eq!(config::get_in(&dk, "wallpaper.live_color"), Some(&json!("gold")));

        let _ = fs::remove_dir_all(&xdg_root);
    }

    #[test]
    fn capture_current_from_covers_static_solid_nested_root_and_symlinks() {
        let xdg_root = temp_config_root("capture-extra");
        let nfua_root = xdg_root.join("nfua");

        // 1. Light solid-color theme (Warm Cream) captured via either nfua_root or xdg_root
        let warm = find_theme("warm-cream").unwrap();
        apply_theme_to_config_dir(warm, &nfua_root).unwrap();
        let cap_warm = CustomTheme::capture_current_from(&xdg_root, "My Warm Cream", "Designer");
        assert!(validate_custom_theme(&cap_warm).unwrap().passes_aa);
        assert!(!cap_warm.dark_mode);
        assert_eq!(cap_warm.wallpaper_mode, "color");
        assert_eq!(cap_warm.wallpaper_color.as_deref(), Some("#4a372d"));
        assert_eq!(cap_warm.frame_tint_hex.as_deref(), Some("#f0e7d8"));
        assert_eq!(cap_warm.taskbar_tint_hex.as_deref(), Some("#efe4d2"));

        // 2. Static wallpaper sharp theme (Classic Sharp)
        let classic = find_theme("classic-sharp").unwrap();
        apply_theme_to_config_dir(classic, &nfua_root).unwrap();
        let cap_classic = CustomTheme::capture_current_from(&nfua_root, "Classic Copy", "Alex");
        assert!(validate_custom_theme(&cap_classic).unwrap().passes_aa);
        assert!(cap_classic.dark_mode);
        assert!(!cap_classic.rounded_corners);
        assert_eq!(cap_classic.wallpaper_mode, "static");
        assert!(cap_classic
            .wallpaper_scene
            .as_deref()
            .is_some_and(|s| s.starts_with("nfua-midnight-silk-4k.")));

        // 3. Auto-fix leaves already-compliant ink untouched
        let mut already_ok = cap_warm.clone();
        let orig_text = already_ok.text_fg;
        let orig_muted = already_ok.muted_fg;
        auto_fix_ink(&mut already_ok);
        assert_eq!(already_ok.text_fg, orig_text);
        assert_eq!(already_ok.muted_fg, orig_muted);

        // 4. Symlink rejection in user themes dir
        let themes_dir = user_themes_dir(&xdg_root);
        fs::create_dir_all(&themes_dir).unwrap();
        let target = xdg_root.join("outside.txt");
        fs::write(&target, "keep").unwrap();
        let link_path = themes_dir.join("symlink-evil.nfua-theme.json");
        std::os::unix::fs::symlink(&target, &link_path).unwrap();

        let mut sym_theme = cap_warm.clone();
        sym_theme.id = "symlink-evil".to_string();
        assert!(save_user_theme_to(&sym_theme, &xdg_root).is_err());
        assert!(delete_user_theme_from("symlink-evil", &xdg_root).is_err());
        assert!(export_theme_file(&sym_theme, &link_path).is_err());
        assert!(load_user_themes_from(&xdg_root).is_empty());
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");

        let _ = fs::remove_dir_all(&xdg_root);
    }

    #[test]
    fn ukrainian_slug_transliteration_and_unique_deduplication() {
        assert_eq!(slugify_theme_id("Нічний Київ"), "nichnyi-kyiv");
        assert_eq!(slugify_theme_id("Теплий Львів"), "teplyi-lviv");
        assert_ne!(
            slugify_theme_id("Нічний Київ"),
            slugify_theme_id("Теплий Львів")
        );
        assert_eq!(slugify_theme_id("Єдність Їжака Юрія Ярослава"), "yednist-yizhaka-yuriia-yaroslava");
        assert_eq!(slugify_theme_id("Солов'їна Ґрафіка"), "solovina-grafika");

        // Deduplicating user themes appends -2, -3, ... without overwriting existing themes
        let existing = ["nichnyi-kyiv", "nichnyi-kyiv-2", "teplyi-lviv"];
        assert_eq!(
            unique_custom_theme_id("Нічний Київ", &existing, None),
            "nichnyi-kyiv-3"
        );
        assert_eq!(
            unique_custom_theme_id("Теплий Львів", &existing, None),
            "teplyi-lviv-2"
        );
        // Editing an existing custom theme in place preserves its exact id
        assert_eq!(
            unique_custom_theme_id("Нічний Київ", &existing, Some("nichnyi-kyiv")),
            "nichnyi-kyiv"
        );
        // Built-in collision still gets -custom, and a second one gets -custom-2
        assert_eq!(
            unique_custom_theme_id("NFUA Obsidian", &[], None),
            "nfua-obsidian-custom"
        );
        assert_eq!(
            unique_custom_theme_id("NFUA Obsidian", &["nfua-obsidian-custom"], None),
            "nfua-obsidian-custom-2"
        );
        // Non-transliterable symbol-only names also deduplicate cleanly
        assert_eq!(
            unique_custom_theme_id("!!!", &["custom-theme"], None),
            "custom-theme-2"
        );
    }

    #[test]
    fn fresh_install_seed_defaults_to_obsidian_and_preserves_existing_user_configs() {
        let obs = find_theme("nfua-obsidian").expect("nfua-obsidian");
        assert_eq!(obs.modern_palette_id(), ModernPaletteId::OledObsidian);

        // 1. Fresh empty XDG_CONFIG_HOME/nfua seeds all 3 files with NFUA Obsidian + Glass + Crimson Chevron 4K.
        let fresh_root = temp_config_root("fresh-seed");
        assert!(seed_fresh_install_defaults_in(&fresh_root).unwrap());
        assert!(!seed_fresh_install_defaults_in(&fresh_root).unwrap(), "second call must be a no-op");

        let th_path = fresh_root.join("shell/theme.json");
        let th = config::read(&th_path);
        assert_eq!(th.get("active_preset"), Some(&json!("nfua-obsidian")));
        assert_eq!(th.get("apps"), Some(&json!("dark")));
        assert_eq!(th.get("shell"), Some(&json!("dark")));
        assert_eq!(th.get("ui_style"), Some(&json!("modern")));
        assert_eq!(th.get("modern_palette"), Some(&json!("oled_obsidian")));
        assert_eq!(th.get("accent"), Some(&json!("#0078d7")));
        assert_eq!(th.get("glass_enabled"), Some(&json!(true)));
        assert_eq!(th.get("glass_strength"), Some(&json!("balanced")));
        assert_eq!(th.get("glass_live_wallpaper"), Some(&json!("live_144hz")));
        assert_eq!(th.get("window_shadows"), Some(&json!(false)));
        let g_cfg = crate::glass::read_config_from(&th_path);
        assert!(g_cfg.glass_enabled);
        assert_eq!(g_cfg.glass_strength, crate::glass::GlassStrength::Balanced);
        assert_eq!(g_cfg.glass_live_wallpaper, crate::glass::GlassLiveMode::Live144Hz);
        assert!(!theme::window_shadows_from(&th_path));

        let dk = config::read(&fresh_root.join("desktop/config.json"));
        assert_eq!(config::get_in(&dk, "wallpaper.mode"), Some(&json!("picture")));
        assert!(
            config::get_in(&dk, "wallpaper.image")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains("nfua-crimson-chevron-4k"))
        );
        assert_eq!(config::get_in(&dk, "wallpaper.live"), Some(&json!("off")));
        assert_eq!(config::get_in(&dk, "wallpaper_hue_shift"), Some(&json!("off")));

        let tb = config::read(&fresh_root.join("taskbar/config.json"));
        assert_eq!(tb.get("style"), Some(&json!("modern")));
        assert_eq!(tb.get("alignment"), Some(&json!("center")));
        assert_eq!(tb.get("size"), Some(&json!("large")));
        assert_eq!(config::get_in(&tb, "tasks.indicator"), Some(&json!("classic")));
        assert_eq!(config::get_in(&tb, "colors.background"), Some(&json!("#101826")));
        assert_eq!(config::get_in(&tb, "colors.text"), Some(&json!("#f0f4fa")));

        // 2. Upgrade safety: pre-existing legacy configs (without glass_enabled) stay byte-for-byte intact!
        let legacy_root = temp_config_root("legacy-upgrade");
        let legacy_theme = legacy_root.join("shell/theme.json");
        let legacy_desktop = legacy_root.join("desktop/config.json");
        let legacy_taskbar = legacy_root.join("taskbar/config.json");
        let legacy_fonts = legacy_root.join("shell/fonts.json");
        for p in [&legacy_theme, &legacy_desktop, &legacy_taskbar, &legacy_fonts] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        let raw_theme = r##"{"apps":"dark","shell":"dark","ui_style":"classic","accent":"#e81123"}"##;
        let raw_desktop = r#"{"wallpaper":{"mode":"live","live":"aurora-silk"}}"#;
        let raw_taskbar = r#"{"style":"classic","alignment":"left","size":"small"}"#;
        let raw_fonts = r#"{"smoothing":"off"}"#;
        fs::write(&legacy_theme, raw_theme).unwrap();
        fs::write(&legacy_desktop, raw_desktop).unwrap();
        fs::write(&legacy_taskbar, raw_taskbar).unwrap();
        fs::write(&legacy_fonts, raw_fonts).unwrap();

        assert!(!seed_fresh_install_defaults_in(&legacy_root).unwrap());
        assert_eq!(fs::read_to_string(&legacy_theme).unwrap(), raw_theme);
        assert_eq!(fs::read_to_string(&legacy_desktop).unwrap(), raw_desktop);
        assert_eq!(fs::read_to_string(&legacy_taskbar).unwrap(), raw_taskbar);
        assert_eq!(fs::read_to_string(&legacy_fonts).unwrap(), raw_fonts);
        assert!(!crate::glass::read_config_from(&legacy_theme).glass_enabled);
        assert!(!theme::window_shadows_from(&legacy_theme));

        let _ = fs::remove_dir_all(&fresh_root);
        let _ = fs::remove_dir_all(&legacy_root);
    }
}
