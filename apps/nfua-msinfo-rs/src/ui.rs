//! Modernized NFUA System Information UI (`nfua-msinfo-rs`) using the official
//! **NFUA OS Modern Design Code: C6 — Titanium Neon** (Code C Plush Shapes +
//! Titanium Neon High-Contrast Palette) via `nfua_common_rs::modern_ui`.
//!
//! Features:
//! - Clean Top Header Bar with bold title, rounded `10 lpx` live instant search box
//!   (`Find across all specs...`, `Ctrl+F`), and full-pill `Copy`, `Export…`, `Refresh`,
//!   and `⋮` menu buttons.
//! - Sleek left category sidebar (`#0c0e13` dark / `#eff1f6` light) with rounded pill
//!   rows, vector micro-icons, and a `4 lpx` left active accent bar.
//! - 4 Bento Hero Hardware Cards (`OS & Kernel`, `Processor`, `Memory`, `Graphics`)
//!   inside `12 lpx` elevated cards on System Summary with click-to-copy.
//! - Elevated `12 lpx` Spec Table card with `29 lpx` rows, subtle alternating tint,
//!   muted left labels / bright right values, hover & live-search highlights,
//!   and `•••• (redacted)` pill badges on hidden secret environment values.
//! - Crisp at 100%, 150%, and 200% HiDPI in both Dark and Light modes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::env;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::modern_ui::{
    self, draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernPaletteId, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, UiStyle};
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::CursorKind;
use nfua_common_rs::xkb;
use serde_json::{Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::info::{self, FlatPage, PageId, Src};
use crate::secrets;

pub const TITLE: &str = "System Information";
pub const FONT_LOGICAL_PX: f32 = 12.0;
pub const TREE_ROW_H_LOGICAL: f32 = 30.0;
pub const TABLE_ROW_H_LOGICAL: f32 = 29.0;

type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy, Default)]
pub struct IRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl IRect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        self.w > 0
            && self.h > 0
            && px >= self.x
            && px < self.x + self.w
            && py >= self.y
            && py < self.y + self.h
    }
}

fn parse_ui_style(s: &str) -> Option<UiStyle> {
    match s.trim().to_ascii_lowercase().as_str() {
        "classic" | "legacy" | "sharp" | "square" | "0" => Some(UiStyle::Classic),
        "modern" | "soft_fluent" | "fluent" | "rounded" | "round" | "1" => Some(UiStyle::Modern),
        _ => None,
    }
}

/// Resolve active `UiStyle` (`Modern` rounded vs `Classic` sharp) from env pins or
/// `theme.json` (`corner_style`, `app_ui_styles.msinfo`, `ui_style`). Defaults to `Modern`.
pub fn resolve_ui_style() -> UiStyle {
    resolve_ui_style_from(&theme::theme_file())
}

pub fn resolve_ui_style_from(path: &Path) -> UiStyle {
    for var in [
        "NFUA_MSINFO_CORNERS",
        "NFUA_SHELL_CORNER_STYLE",
        "NFUA_SHELL_UI_STYLE",
    ] {
        if let Ok(pin) = env::var(var) {
            if let Some(style) = parse_ui_style(&pin) {
                return style;
            }
        }
    }
    let map = config::read(path);
    if let Some(style) = map
        .get("corner_style")
        .and_then(Value::as_str)
        .and_then(parse_ui_style)
    {
        return style;
    }
    if let Some(apps) = map.get("app_ui_styles").and_then(Value::as_object) {
        for key in ["msinfo", "nfua-msinfo"] {
            if let Some(style) = apps
                .get(key)
                .and_then(Value::as_str)
                .and_then(parse_ui_style)
            {
                return style;
            }
        }
    }
    if let Some(style) = map
        .get("ui_style")
        .and_then(Value::as_str)
        .and_then(parse_ui_style)
    {
        return style;
    }
    UiStyle::Modern
}

fn ensure_accent_on_surfaces(
    raw_acc: Rgb,
    card: Rgb,
    canvas: Rgb,
    sidebar: Rgb,
    min_ratio: f64,
) -> Rgb {
    let mut acc = theme::ensure_visible_on_bg(raw_acc, card, min_ratio);
    if theme::contrast_ratio_rgb(acc, canvas) < min_ratio {
        acc = theme::ensure_visible_on_bg(acc, canvas, min_ratio);
    }
    if theme::contrast_ratio_rgb(acc, sidebar) < min_ratio {
        acc = theme::ensure_visible_on_bg(acc, sidebar, min_ratio);
    }
    let min_c = theme::contrast_ratio_rgb(acc, card)
        .min(theme::contrast_ratio_rgb(acc, canvas))
        .min(theme::contrast_ratio_rgb(acc, sidebar));
    if min_c < min_ratio {
        let w_min = theme::contrast_ratio_rgb((255, 255, 255), card)
            .min(theme::contrast_ratio_rgb((255, 255, 255), canvas))
            .min(theme::contrast_ratio_rgb((255, 255, 255), sidebar));
        let k_min = theme::contrast_ratio_rgb((0, 0, 0), card)
            .min(theme::contrast_ratio_rgb((0, 0, 0), canvas))
            .min(theme::contrast_ratio_rgb((0, 0, 0), sidebar));
        acc = if w_min >= k_min {
            (255, 255, 255)
        } else {
            (0, 0, 0)
        };
    }
    acc
}

/// Resolve `ModernTokens` supporting Titanium Neon Dark, Clean Light, built-in `ModernPaletteId`,
/// Cozy Warm / Pastel `modern_colors` overrides in BOTH light & dark modes, and `UiStyle`.
pub fn resolve_tokens_with(
    palette: ModernPaletteId,
    is_light: bool,
    accent_hex: &str,
    overrides: &Map<String, Value>,
    ui_style: UiStyle,
) -> ModernTokens {
    let mut tok = ModernTokens::for_palette(palette, is_light, accent_hex);
    tok.apply_overrides(overrides);

    tok.accent = ensure_accent_on_surfaces(tok.accent, tok.card, tok.canvas, tok.sidebar, 3.5);
    tok.accent_ink = theme::contrast_ink(tok.accent);
    tok.accent_soft = mix_rgb(tok.card, tok.accent, if is_light { 0.14 } else { 0.24 });
    tok.text = theme::ensure_visible_on_bg(tok.text, tok.card, 7.0);
    if theme::contrast_ratio_rgb(tok.text, tok.canvas) < 7.0 {
        tok.text = theme::ensure_visible_on_bg(tok.text, tok.canvas, 7.0);
    }
    tok.muted = theme::ensure_visible_on_bg(tok.muted, tok.card, 4.5);
    if theme::contrast_ratio_rgb(tok.muted, tok.sidebar) < 4.5 {
        tok.muted = theme::ensure_visible_on_bg(tok.muted, tok.sidebar, 4.5);
    }

    if ui_style == UiStyle::Classic {
        tok.r_window = 0;
        tok.r_card = 0;
        tok.r_input = 0;
        tok.r_tile = 0;
        tok.r_pill = 0;
    }
    tok
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub ui_style: UiStyle,
    pub tok: ModernTokens,
    pub window: Rgb,
    pub tree: Rgb,
    pub table: Rgb,
    pub table_alt: Rgb,
    pub table_header: Rgb,
    pub table_text: Rgb,
    pub spec_key_text: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub chevron: Rgb,
    pub line: Rgb,
    pub border: Rgb,
    pub hover: Rgb,
    pub row_sel: Rgb,
    pub row_sel_text: Rgb,
    pub selected_inactive: Rgb,
    pub find_bar: Rgb,
    pub field: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub field_border_hover: Rgb,
    pub field_border_focus: Rgb,
    pub accent: Rgb,
    pub accent_border: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_pressed: Rgb,
    pub button_border: Rgb,
    pub button_border_hover: Rgb,
    pub box_bg: Rgb,
    pub box_border: Rgb,
    pub box_hover: Rgb,
    pub redacted_bg: Rgb,
    pub redacted_border: Rgb,
    pub redacted_fg: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
}

impl Palette {
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        Self::for_mode_style(light, accent_hex, resolve_ui_style())
    }

    pub fn for_mode_style(light: bool, accent_hex: &str, ui_style: UiStyle) -> Self {
        let palette = modern_ui::current_palette_id();
        let overrides = modern_ui::current_custom_colors();
        let tok = resolve_tokens_with(palette, light, accent_hex, &overrides, ui_style);
        Self::for_tokens(tok, ui_style)
    }

    pub fn for_tokens(mut tok: ModernTokens, ui_style: UiStyle) -> Self {
        if ui_style == UiStyle::Classic {
            tok.r_window = 0;
            tok.r_card = 0;
            tok.r_input = 0;
            tok.r_tile = 0;
            tok.r_pill = 0;
        }
        let light = tok.is_light;
        let card = tok.card;
        let accent = ensure_accent_on_surfaces(tok.accent, card, tok.canvas, tok.sidebar, 3.5);
        tok.accent = accent;
        tok.accent_ink = theme::contrast_ink(accent);
        tok.accent_soft = mix_rgb(card, accent, if light { 0.14 } else { 0.24 });

        let field = if light { card } else { tok.card2 };
        let button = if light { card } else { tok.card2 };
        let table_alt = mix_rgb(card, tok.card2, if light { 0.72 } else { 0.56 });
        let selected_inactive = mix_rgb(card, tok.hover, 0.72);
        let button_pressed = mix_rgb(tok.hover, accent, 0.28);

        let text = theme::ensure_visible_on_bg(tok.text, tok.canvas, 7.0);
        let table_text = theme::ensure_visible_on_bg(
            theme::ensure_visible_on_bg(text, card, 7.0),
            table_alt,
            7.0,
        );
        let field_text = theme::ensure_visible_on_bg(text, field, 7.0);
        let row_sel = tok.accent_soft;
        let row_sel_text = theme::ensure_visible_on_bg(text, row_sel, 4.5);
        let hover_safe = if theme::contrast_ratio_rgb(text, tok.hover) >= 4.5 {
            tok.hover
        } else {
            mix_rgb(card, text, 0.08)
        };
        let text_dim = theme::ensure_visible_on_bg(tok.muted, table_alt, 4.5);
        let spec_key_text =
            theme::ensure_visible_on_bg(mix_rgb(text, tok.muted, 0.58), table_alt, 4.5);
        let accent_border = mix_rgb(tok.border, accent, if light { 0.34 } else { 0.46 });

        let (redacted_bg, redacted_border, redacted_fg_raw) = if light {
            (
                mix_rgb(card, tok.warning, 0.14),
                mix_rgb(tok.border, tok.warning, 0.42),
                mix_rgb(tok.warning, (0, 0, 0), 0.38),
            )
        } else {
            (
                mix_rgb(card, tok.warning, 0.18),
                mix_rgb(tok.border, tok.warning, 0.46),
                mix_rgb(tok.warning, (255, 255, 255), 0.28),
            )
        };
        let redacted_fg = theme::ensure_visible_on_bg(redacted_fg_raw, redacted_bg, 4.5);

        Self {
            ui_style,
            tok,
            window: tok.canvas,
            tree: card,
            table: card,
            table_alt,
            table_header: tok.card2,
            table_text,
            spec_key_text,
            text,
            text_dim,
            chevron: text_dim,
            line: tok.border,
            border: tok.border,
            hover: hover_safe,
            row_sel,
            row_sel_text,
            selected_inactive,
            find_bar: tok.sidebar,
            field,
            field_text,
            field_border: tok.border,
            field_border_hover: tok.border_strong,
            field_border_focus: accent,
            accent,
            accent_border,
            button,
            button_hover: hover_safe,
            button_pressed,
            button_border: tok.border,
            button_border_hover: tok.border_strong,
            box_bg: field,
            box_border: tok.border_strong,
            box_hover: accent,
            redacted_bg,
            redacted_border,
            redacted_fg,
            scroll_handle: tok.border,
            scroll_handle_hover: tok.border_strong,
        }
    }

    pub fn rad(&self, logical_r: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.ui_style == UiStyle::Classic {
            0
        } else {
            ModernTokens::radius_px(logical_r, w, h, scale)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusZone {
    Tree,
    Table,
    FindEdit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragKind {
    None,
    Splitter,
    ColResize { col: usize, start_x: i32, start_w: i32 },
    TreeVScroll { grab_offset: i32 },
    TableVScroll { grab_offset: i32 },
    TableHScroll { grab_offset: i32 },
    FindSelect,
}

#[derive(Debug, Clone)]
pub struct FindState {
    pub query: String,
    pub hits: Vec<(PageId, Option<usize>)>,
    pub index: isize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeroCardKind {
    OsKernel,
    Processor,
    Memory,
    Graphics,
}

#[derive(Debug, Clone)]
pub struct HeroCard {
    pub label: String,
    pub primary: String,
    pub secondary: String,
    pub copy_value: String,
    pub kind: HeroCardKind,
}

#[derive(Debug, Clone, Default)]
pub struct Layout {
    pub header_bar: IRect,
    pub find_edit: IRect,
    pub find_clear_btn: IRect,
    pub btn_copy: IRect,
    pub btn_export: IRect,
    pub btn_refresh: IRect,
    pub btn_more: IRect,

    pub findbar: IRect,
    pub find_btn: IRect,
    pub close_find_btn: IRect,
    pub chk_selected: IRect,
    pub chk_names: IRect,
    pub note_rect: IRect,

    pub tree_outer: IRect,
    pub tree_card: IRect,
    pub tree_inner: IRect,
    pub tree_vscroll: Option<VScrollbar>,
    pub splitter: IRect,

    pub main_canvas: IRect,
    pub page_header: IRect,
    pub hero_cards: [IRect; 4],
    pub has_hero_cards: bool,

    pub table_outer: IRect,
    pub table_header: IRect,
    pub table_body: IRect,
    pub table_vscroll: Option<VScrollbar>,
    pub table_hscroll: IRect,
    pub row_copy_btn: Option<(usize, IRect)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverTarget {
    None,
    CopyBtn,
    ExportBtn,
    RefreshBtn,
    MoreBtn,
    FindEdit,
    FindClearBtn,
    FindBtn,
    CloseFindBtn,
    ChkSelected,
    ChkNames,
    HeroCard(usize),
    TreeRow(usize),
    TableRow(usize),
    RowCopyBtn(usize),
    TreeVThumb,
    TableVThumb,
    TableHThumb,
}

pub struct AppState {
    pub src: Src,
    pub flat_pages: Vec<FlatPage>,
    pub page_index: HashMap<PageId, usize>,
    pub expanded: HashSet<PageId>,
    pub current_page: PageId,
    pub cache: HashMap<PageId, Vec<Vec<String>>>,
    pub modules_pid: Option<String>,
    pub hero_cards: Option<[HeroCard; 4]>,

    // Table state
    pub current_rows: Vec<Vec<String>>,
    pub col_widths: Vec<i32>,
    pub col_widths_auto_fitted: bool,
    pub selected_rows: BTreeSet<usize>,
    pub current_row: Option<usize>,
    pub anchor_row: Option<usize>,
    pub tree_scroll_y: i32,
    pub table_scroll_y: i32,
    /// Row to scroll into view once the next layout pass knows the real table body
    /// (a page switch changes hero cards / scrollbars, so the old layout is stale).
    pub pending_reveal_row: Option<usize>,
    /// Column sort of the current list page: (column, descending). `None` = report order.
    pub sort: Option<(usize, bool)>,
    /// The current page's rows in report order (restored when sorting is switched off).
    pub base_rows: Vec<Vec<String>>,
    /// Same for the tree selection (the find bar changes the tree's height).
    pub pending_tree_reveal: bool,
    pub table_scroll_x: i32,

    // Splitter width in logical px
    pub tree_width_logical: f32,

    // Find bar state
    pub find_visible: bool,
    pub find_text: String,
    pub find_cursor: usize,
    pub find_sel_anchor: Option<usize>,
    pub find_only_selected: bool,
    pub find_only_names: bool,
    pub find_state: Option<FindState>,
    pub note_text: String,

    // Transient feedback pill ("Copied to clipboard", etc.)
    pub toast: Option<(String, Instant)>,
    /// The toast reports a failure (danger colors instead of success).
    pub toast_error: bool,

    // UI interaction state
    pub focus: FocusZone,
    pub hover: HoverTarget,
    pub pressed_btn: HoverTarget,
    pub drag: DragKind,
    pub last_tree_click: Option<(PageId, Instant)>,
    pub last_table_click: Option<(usize, Instant)>,
    pub light: bool,
    pub accent: String,
    pub ui_style: UiStyle,
    pub scale: f32,
    pub row_copy_btn_w: i32,
    pub layout: Layout,
}

impl AppState {
    pub fn new(src: Src, scale: f32, light: bool, accent: String) -> Self {
        Self::new_with_style(src, scale, light, accent, resolve_ui_style())
    }

    pub fn new_with_style(
        src: Src,
        scale: f32,
        light: bool,
        accent: String,
        ui_style: UiStyle,
    ) -> Self {
        let flat_pages = info::walk_tree(&info::tree());
        let mut page_index = HashMap::new();
        for (i, fp) in flat_pages.iter().enumerate() {
            page_index.insert(fp.id, i);
        }
        let mut expanded = HashSet::new();
        expanded.insert(PageId::SystemSummary);

        let mut st = Self {
            src,
            flat_pages,
            page_index,
            expanded,
            current_page: PageId::SystemSummary,
            cache: HashMap::new(),
            modules_pid: None,
            hero_cards: None,
            current_rows: Vec::new(),
            col_widths: Vec::new(),
            col_widths_auto_fitted: false,
            selected_rows: BTreeSet::new(),
            current_row: None,
            anchor_row: None,
            tree_scroll_y: 0,
            table_scroll_y: 0,
            pending_reveal_row: None,
            sort: None,
            base_rows: Vec::new(),
            pending_tree_reveal: false,
            table_scroll_x: 0,
            tree_width_logical: 232.0,
            find_visible: false,
            find_text: String::new(),
            find_cursor: 0,
            find_sel_anchor: None,
            find_only_selected: false,
            find_only_names: false,
            find_state: None,
            note_text: String::new(),
            toast: None,
            toast_error: false,
            focus: FocusZone::Tree,
            hover: HoverTarget::None,
            pressed_btn: HoverTarget::None,
            drag: DragKind::None,
            last_tree_click: None,
            last_table_click: None,
            light,
            accent,
            ui_style,
            scale: scale.max(0.5),
            row_copy_btn_w: 0,
            layout: Layout::default(),
        };
        st.show_page(PageId::SystemSummary);
        st
    }

    pub fn px(&self, logical: f32) -> i32 {
        (logical * self.scale).round() as i32
    }

    pub fn px_min1(&self, logical: f32) -> i32 {
        self.px(logical).max(1)
    }

    pub fn tree_row_h(&self) -> i32 {
        self.px_min1(TREE_ROW_H_LOGICAL)
    }

    pub fn table_row_h(&self) -> i32 {
        self.px_min1(TABLE_ROW_H_LOGICAL)
    }

    pub fn palette(&self) -> Palette {
        Palette::for_mode_style(self.light, &self.accent, self.ui_style)
    }

    pub fn page(&self, id: PageId) -> &FlatPage {
        &self.flat_pages[self.page_index[&id]]
    }

    pub fn current_page_def(&self) -> &FlatPage {
        self.page(self.current_page)
    }

    pub fn current_path_string(&self) -> String {
        self.current_page_def().path.join(" > ")
    }

    pub fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
        self.toast_error = false;
    }

    /// Failure toast: danger colors, shown twice as long as a success toast.
    pub fn set_error_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
        self.toast_error = true;
    }

    fn toast_keep_ms(&self) -> u64 {
        if self.toast_error {
            4400
        } else {
            2200
        }
    }

    pub fn expire_toast(&mut self) -> bool {
        if let Some((_, ts)) = self.toast {
            if ts.elapsed() >= Duration::from_millis(self.toast_keep_ms()) {
                self.toast = None;
                return true;
            }
        }
        false
    }

    /// Milliseconds until the visible toast expires (`None` = no toast), so the main loop can
    /// sleep exactly that long instead of polling on a fixed tick.
    pub fn toast_remaining_ms(&self) -> Option<u64> {
        let (_, ts) = self.toast.as_ref()?;
        let elapsed = u64::try_from(ts.elapsed().as_millis()).unwrap_or(u64::MAX);
        Some(self.toast_keep_ms().saturating_sub(elapsed))
    }

    /// Visible tree nodes respecting expanded branches.
    pub fn visible_tree_nodes(&self) -> Vec<PageId> {
        let mut out = Vec::with_capacity(self.flat_pages.len());
        let mut hidden_depth: Option<usize> = None;
        for fp in &self.flat_pages {
            if let Some(hd) = hidden_depth {
                if fp.depth > hd {
                    continue;
                }
                hidden_depth = None;
            }
            out.push(fp.id);
            if fp.has_children && !self.expanded.contains(&fp.id) {
                hidden_depth = Some(fp.depth);
            }
        }
        out
    }

    pub fn rows_for(&mut self, id: PageId) -> Vec<Vec<String>> {
        if id == PageId::LoadedModules {
            let pid = self.modules_pid.clone();
            return info::loaded_modules(&mut self.src, pid.as_deref());
        }
        if let Some(cached) = self.cache.get(&id) {
            return cached.clone();
        }
        let rows = info::rows_of(&mut self.src, id);
        self.cache.insert(id, rows.clone());
        rows
    }

    pub fn ensure_hero_cards(&mut self) {
        if self.hero_cards.is_some() {
            return;
        }
        let sum = self.rows_for(PageId::SystemSummary);
        let disp = self.rows_for(PageId::Display);
        let is_en = i18n::current_locale() == "en";

        let find_val = |rows: &[Vec<String>], key: &str| -> String {
            rows.iter()
                .find(|r| r.first().map(String::as_str) == Some(key))
                .and_then(|r| r.get(1))
                .cloned()
                .unwrap_or_else(|| secrets::NOT_AVAILABLE.to_string())
        };

        // 1. OS & Kernel
        let os_name = i18n::tr_dyn(&find_val(&sum, "OS Name")).into_owned();
        let ver_raw = find_val(&sum, "Version");
        let desktop = i18n::tr_dyn(&find_val(&sum, "Desktop")).into_owned();
        let kernel_short = ver_raw
            .split("(kernel ")
            .nth(1)
            .and_then(|s| s.strip_suffix(')'))
            .map(str::trim)
            .unwrap_or("");
        let k_lbl = i18n::tr("Kernel");
        let os_secondary = if !kernel_short.is_empty() && desktop != i18n::tr(secrets::NOT_AVAILABLE) {
            format!("{k_lbl} {kernel_short} · {desktop}")
        } else if !kernel_short.is_empty() {
            format!("{k_lbl} {kernel_short}")
        } else {
            ver_raw.clone()
        };
        let os_copy = format!("{}: {os_name} ({os_secondary})", i18n::tr("OS & KERNEL"));

        // 2. Processor
        let proc_raw = find_val(&sum, "Processor");
        let x86_lvl_raw = find_val(&sum, "x86-64 Level");
        let x86_lvl = x86_lvl_raw.split(':').next().unwrap_or("").trim();
        let mut proc_parts = proc_raw.split(", ");
        let cpu_model = i18n::tr_dyn(
            proc_parts
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(secrets::NOT_AVAILABLE),
        )
        .into_owned();
        let mut proc_meta = Vec::new();
        let mut mhz_s: Option<String> = None;
        let mut cores_s: Option<String> = None;
        for seg in proc_parts {
            let t = seg.trim();
            if t.ends_with("Core(s)") {
                let n = t.trim_end_matches("Core(s)").trim();
                cores_s = Some(format!("{n} {}", i18n::tr("Cores")));
            } else if t.ends_with("Mhz") || t.ends_with("MHz") {
                let n = t.trim_end_matches("Mhz").trim_end_matches("MHz").trim();
                mhz_s = Some(format!("{n} {}", i18n::tr("MHz")));
            }
        }
        if let Some(c) = cores_s {
            proc_meta.push(c);
        }
        if let Some(m) = mhz_s {
            proc_meta.push(m);
        }
        if !x86_lvl.is_empty() && x86_lvl != secrets::NOT_AVAILABLE {
            proc_meta.push(i18n::tr_dyn(x86_lvl).into_owned());
        }
        let proc_secondary = if proc_meta.is_empty() {
            i18n::tr_dyn(&find_val(&sum, "System Type")).into_owned()
        } else {
            proc_meta.join(" · ")
        };
        let proc_copy = format!("{} {proc_raw}", i18n::tr("Processor:"));

        // 3. Memory
        let installed_raw = find_val(&sum, "Installed Physical Memory (RAM)");
        let total_mem_raw = find_val(&sum, "Total Physical Memory");
        let avail_mem_raw = find_val(&sum, "Available Physical Memory");
        let installed = i18n::tr_dyn(&installed_raw).into_owned();
        let total_mem = i18n::tr_dyn(&total_mem_raw).into_owned();
        let avail_mem = i18n::tr_dyn(&avail_mem_raw).into_owned();
        let mem_primary = if installed_raw != secrets::NOT_AVAILABLE {
            format!("{installed} RAM")
        } else {
            total_mem.clone()
        };
        let mem_secondary = if avail_mem_raw != secrets::NOT_AVAILABLE && total_mem_raw != secrets::NOT_AVAILABLE {
            if is_en {
                format!("{avail_mem} free · {total_mem} total")
            } else {
                format!(
                    "{avail_mem} {} · {total_mem} {}",
                    i18n::tr("Free").to_lowercase(),
                    i18n::tr("Total").to_lowercase()
                )
            }
        } else if avail_mem_raw != secrets::NOT_AVAILABLE {
            if is_en {
                format!("{avail_mem} available")
            } else {
                format!("{avail_mem} ({})", i18n::tr("Available").to_lowercase())
            }
        } else {
            total_mem.clone()
        };
        let mem_copy = format!("{}: {mem_primary} ({mem_secondary})", i18n::tr("Memory"));

        // 4. Graphics
        let gpu_name = i18n::tr_dyn(
            disp.iter()
                .find(|r| r.first().map(String::as_str) == Some("Name"))
                .and_then(|r| r.get(1))
                .filter(|s| !s.is_empty())
                .map(String::as_str)
                .unwrap_or(secrets::NOT_AVAILABLE),
        )
        .into_owned();
        let res_str = disp
            .iter()
            .find(|r| {
                r.first()
                    .map(|k| k.starts_with("Resolution ("))
                    .unwrap_or(false)
            })
            .and_then(|r| r.get(1))
            .cloned()
            .unwrap_or_default();
        let drv_ver = disp
            .iter()
            .find(|r| r.first().map(String::as_str) == Some("Driver Version"))
            .and_then(|r| r.get(1))
            .filter(|s| !s.is_empty() && s.as_str() != secrets::NOT_AVAILABLE)
            .cloned()
            .unwrap_or_default();
        let drv_lbl = i18n::tr("Driver");
        let gpu_secondary = match (!res_str.is_empty(), !drv_ver.is_empty()) {
            (true, true) => format!("{res_str} · {drv_lbl} {drv_ver}"),
            (true, false) => res_str,
            (false, true) => format!("{drv_lbl} {drv_ver}"),
            (false, false) => i18n::tr("Display adapter").to_string(),
        };
        let gpu_copy = format!("{} {gpu_name} ({gpu_secondary})", i18n::tr("Graphics:"));

        self.hero_cards = Some([
            HeroCard {
                label: i18n::tr("OS & KERNEL").to_string(),
                primary: os_name,
                secondary: os_secondary,
                copy_value: os_copy,
                kind: HeroCardKind::OsKernel,
            },
            HeroCard {
                label: i18n::tr("Processor").to_uppercase(),
                primary: cpu_model,
                secondary: proc_secondary,
                copy_value: proc_copy,
                kind: HeroCardKind::Processor,
            },
            HeroCard {
                label: i18n::tr("Memory").to_uppercase(),
                primary: mem_primary,
                secondary: mem_secondary,
                copy_value: mem_copy,
                kind: HeroCardKind::Memory,
            },
            HeroCard {
                label: i18n::tr("Graphics").to_uppercase(),
                primary: gpu_name,
                secondary: gpu_secondary,
                copy_value: gpu_copy,
                kind: HeroCardKind::Graphics,
            },
        ]);
    }

    pub fn hero_copy_text(&self, idx: usize) -> String {
        self.hero_cards
            .as_ref()
            .and_then(|cards| cards.get(idx))
            .map(|c| c.copy_value.clone())
            .unwrap_or_default()
    }

    pub fn show_page(&mut self, id: PageId) {
        let mut cur = self.page(id).parent_id;
        while let Some(pid) = cur {
            self.expanded.insert(pid);
            cur = self.page(pid).parent_id;
        }
        self.current_page = id;
        let has_cols = !self.page(id).columns.is_empty();
        self.current_rows = if has_cols {
            self.rows_for(id)
        } else {
            Vec::new()
        };
        self.base_rows = self.current_rows.clone();
        self.sort = None;
        self.selected_rows.clear();
        self.current_row = None;
        self.anchor_row = None;
        self.table_scroll_y = 0;
        self.table_scroll_x = 0;
        self.pending_reveal_row = None;
        self.pending_tree_reveal = true;
        self.col_widths.clear();
        self.col_widths_auto_fitted = false;

        let pg = self.page(id);
        self.note_text = if id == PageId::LoadedModules {
            if let Some(ref pid) = self.modules_pid {
                if i18n::current_locale() == "en" {
                    format!("Shared libraries of process {pid}.")
                } else {
                    format!("{}: PID {pid}.", i18n::tr("Loaded Modules"))
                }
            } else {
                i18n::tr(pg.note).to_string()
            }
        } else if pg.note.is_empty() {
            String::new()
        } else {
            i18n::tr(pg.note).to_string()
        };
        self.ensure_tree_selection_visible();
    }

    pub fn show_page_by_name(&mut self, name: &str) -> bool {
        if let Some(fp) = info::find_page_by_name(name) {
            self.show_page(fp.id);
            true
        } else {
            false
        }
    }

    pub fn show_modules_for_pid(&mut self, pid: String) {
        self.modules_pid = Some(pid);
        self.show_page(PageId::LoadedModules);
    }

    pub fn refresh(&mut self) {
        self.cache.clear();
        self.hero_cards = None;
        let root = if self.src.fake {
            Some(self.src.root.clone())
        } else {
            None
        };
        self.src = Src::new(root.as_deref());
        let cur = self.current_page;
        let sort = self.sort;
        self.show_page(cur);
        if let Some((col, desc)) = sort {
            if self.sortable() {
                self.sort = Some((col, desc));
                self.apply_sort();
            }
        }
    }

    /// List pages sort by a header click. Item/Value pages, pages with blank separator rows
    /// (several devices) and indented hierarchies (memory map) keep the report order.
    pub fn sortable(&self) -> bool {
        let cols = self.current_page_def().columns;
        !cols.is_empty()
            && cols[0] != "Item"
            && self.base_rows.len() > 1
            && !self.base_rows.iter().any(|r| {
                r.iter().all(|c| c.is_empty()) || r.iter().any(|c| c.starts_with(' '))
            })
    }

    /// Header click: ascending, then descending, then back to the report order.
    pub fn toggle_sort(&mut self, col: usize) -> bool {
        if !self.sortable() || col >= self.current_page_def().columns.len() {
            return false;
        }
        self.sort = match self.sort {
            Some((c, false)) if c == col => Some((col, true)),
            Some((c, true)) if c == col => None,
            _ => Some((col, false)),
        };
        self.apply_sort();
        true
    }

    /// Re-order `current_rows` from `base_rows` by `sort`, keeping the focused row selected.
    pub fn apply_sort(&mut self) {
        let keep = self.current_row.and_then(|r| self.current_rows.get(r).cloned());
        let mut rows = self.base_rows.clone();
        if let Some((col, desc)) = self.sort {
            rows.sort_by(|a, b| {
                let o = sort_cmp(
                    a.get(col).map(String::as_str).unwrap_or(""),
                    b.get(col).map(String::as_str).unwrap_or(""),
                );
                if desc {
                    o.reverse()
                } else {
                    o
                }
            });
        }
        self.current_rows = rows;
        self.selected_rows.clear();
        self.current_row = None;
        self.anchor_row = None;
        if let Some(k) = keep {
            if let Some(i) = self.current_rows.iter().position(|r| *r == k) {
                self.selected_rows.insert(i);
                self.current_row = Some(i);
                self.anchor_row = Some(i);
                self.pending_reveal_row = Some(i);
            }
        }
        // Row indices of an open search refer to the old order.
        self.find_state = None;
    }

    /// Column index under a header x position, if any.
    pub fn header_col_at(&self, x: i32, y: i32) -> Option<usize> {
        let hdr = self.layout.table_header;
        if !hdr.contains(x, y) {
            return None;
        }
        let mut cx = hdr.x - self.table_scroll_x;
        for (i, w) in self.rendered_col_widths().into_iter().enumerate() {
            if x >= cx && x < cx + w {
                return Some(i);
            }
            cx += w;
        }
        None
    }

    pub fn ensure_tree_selection_visible(&mut self) {
        if self.layout.tree_inner.h <= 0 {
            return;
        }
        let vis = self.visible_tree_nodes();
        let Some(idx) = vis.iter().position(|&id| id == self.current_page) else {
            return;
        };
        let row_h = self.tree_row_h();
        let y = (idx as i32) * row_h;
        let view_h = self.layout.tree_inner.h.max(row_h);
        if y < self.tree_scroll_y {
            self.tree_scroll_y = y;
        } else if y + row_h > self.tree_scroll_y + view_h {
            self.tree_scroll_y = (y + row_h - view_h).max(0);
        }
    }

    pub fn ensure_table_row_visible(&mut self, row: usize) {
        if self.layout.table_body.h <= 0 {
            return;
        }
        let row_h = self.table_row_h();
        let y = (row as i32) * row_h;
        let view_h = self.layout.table_body.h.max(row_h);
        if y < self.table_scroll_y {
            self.table_scroll_y = y;
        } else if y + row_h > self.table_scroll_y + view_h {
            self.table_scroll_y = (y + row_h - view_h).max(0);
        }
    }

    pub fn auto_fit_columns(&mut self, text: &mut TextEngine) {
        if self.col_widths_auto_fitted {
            return;
        }
        let cols = self.effective_columns();
        let ncols = cols.len();
        self.col_widths.clear();
        let min_w = self.px(110.0);
        let max_w = self.px(320.0);
        let pad = self.px(28.0);

        for (c, col_title) in cols.iter().enumerate() {
            let disp_col = i18n::tr_dyn(col_title);
            let mut w = text.measure_width(disp_col.as_ref(), 11.5, self.scale, FontRole::UiBold) + pad;
            for r in self.current_rows.iter().take(200) {
                if let Some(val) = r.get(c) {
                    let disp_owned;
                    let display_val = if val == secrets::HIDDEN || val == secrets::HIDDEN_PART {
                        disp_owned = format!("{}   ", i18n::tr("•••• (redacted)"));
                        disp_owned.as_str()
                    } else {
                        disp_owned = i18n::tr_dyn(val).into_owned();
                        disp_owned.as_str()
                    };
                    let vw =
                        text.measure_width(display_val, FONT_LOGICAL_PX, self.scale, FontRole::UiRegular)
                            + pad;
                    w = w.max(vw);
                }
            }
            if c + 1 == ncols {
                self.col_widths.push(w.max(min_w));
            } else {
                self.col_widths.push(w.clamp(min_w, max_w));
            }
        }
        self.col_widths_auto_fitted = true;
    }

    pub fn effective_columns(&self) -> &'static [&'static str] {
        let cols = self.current_page_def().columns;
        if cols.is_empty() {
            &["Item", "Value"]
        } else {
            cols
        }
    }

    pub fn rendered_col_widths(&self) -> Vec<i32> {
        let cols = self.effective_columns();
        let mut widths = if self.col_widths.len() == cols.len() {
            self.col_widths.clone()
        } else {
            vec![self.px(200.0); cols.len()]
        };
        if !widths.is_empty() {
            let sum_prev: i32 = widths.iter().take(widths.len() - 1).sum();
            let avail = (self.layout.table_body.w - sum_prev).max(self.px(110.0));
            if let Some(last) = widths.last_mut() {
                if *last < avail {
                    *last = avail;
                }
            }
        }
        widths
    }

    /// True if `bx` lands on the expand/collapse chevron of `pid` in the sidebar.
    pub fn tree_chevron_hit(&self, pid: PageId, bx: i32) -> bool {
        let fp = self.page(pid);
        if !fp.has_children {
            return false;
        }
        let indent = self.px(14.0);
        let chev_w = self.px(14.0);
        let chev_x = self.layout.tree_inner.x + self.px(18.0) + (fp.depth as i32) * indent;
        bx >= chev_x - self.px(4.0) && bx < chev_x + chev_w + self.px(2.0)
    }

    /// Pixel x where search input text begins (used by both rendering and cursor hit-testing).
    pub fn find_text_origin_x(&self) -> i32 {
        self.layout.find_edit.x + self.px(30.0)
    }

    // ------------------------------------------------------------ Find & Edit

    pub fn open_find(&mut self) {
        self.find_visible = true;
        self.focus = FocusZone::FindEdit;
        self.find_sel_anchor = Some(0);
        self.find_cursor = self.find_text.len();
    }

    pub fn close_find(&mut self) {
        self.reset_find();
        self.find_text.clear();
        self.find_cursor = 0;
        self.find_sel_anchor = None;
        self.note_text.clear();
        self.find_visible = false;
        self.focus = FocusZone::Table;
    }

    pub fn reset_find(&mut self) {
        self.find_state = None;
    }

    pub fn find_btn_label(&self) -> &'static str {
        if self.find_state.is_some() {
            i18n::tr("Find Next")
        } else {
            i18n::tr("Find")
        }
    }

    pub fn find_next(&mut self) -> Option<(PageId, Option<usize>)> {
        let trimmed = self.find_text.trim().to_string();
        let query = trimmed.to_lowercase();
        if query.is_empty() {
            return None;
        }
        let need_rebuild = match &self.find_state {
            Some(st) => st.query != query,
            None => true,
        };
        if need_rebuild {
            let cur_path = self.current_page_def().path.clone();
            let search_pages: Vec<FlatPage> = if self.find_only_selected {
                self.flat_pages
                    .iter()
                    .filter(|fp| {
                        fp.path.len() >= cur_path.len() && fp.path[..cur_path.len()] == cur_path[..]
                    })
                    .cloned()
                    .collect()
            } else {
                self.flat_pages.clone()
            };
            let mut hits = Vec::new();
            for fp in search_pages {
                if fp.name.to_lowercase().contains(&query)
                    || i18n::tr(fp.name).to_lowercase().contains(&query)
                {
                    hits.push((fp.id, None));
                }
                if self.find_only_names {
                    continue;
                }
                if !fp.columns.is_empty() {
                    let rows = self.rows_for(fp.id);
                    for (ri, r) in rows.iter().enumerate() {
                        if r.iter().any(|cell| {
                            cell.to_lowercase().contains(&query)
                                || i18n::tr_dyn(cell).to_lowercase().contains(&query)
                        }) {
                            hits.push((fp.id, Some(ri)));
                        }
                    }
                }
            }
            self.find_state = Some(FindState {
                query,
                hits,
                index: -1,
            });
        }
        let (total, next_hit, match_num) = {
            let st = self.find_state.as_mut().unwrap();
            st.index += 1;
            if st.index as usize >= st.hits.len() {
                st.index = -1;
                (st.hits.len(), None, 0)
            } else {
                let idx = st.index as usize;
                (st.hits.len(), Some(st.hits[idx]), idx + 1)
            }
        };
        let Some((page_id, row_opt)) = next_hit else {
            self.note_text = if i18n::current_locale() == "en" {
                format!("Search complete: no more matches for \"{trimmed}\".")
            } else {
                format!("{}: \"{trimmed}\"", i18n::tr("No matches"))
            };
            let _ = total;
            return None;
        };
        self.show_page(page_id);
        match row_opt {
            None => {
                self.focus = FocusZone::Tree;
            }
            Some(ri) => {
                self.selected_rows.clear();
                self.selected_rows.insert(ri);
                self.current_row = Some(ri);
                self.anchor_row = Some(ri);
                self.focus = FocusZone::Table;
                self.ensure_table_row_visible(ri);
                self.pending_reveal_row = Some(ri);
            }
        }
        self.note_text = if i18n::current_locale() == "en" {
            format!("Match {match_num} of {total}.")
        } else {
            format!("{}: {match_num} / {total}", i18n::tr("Find"))
        };
        Some((page_id, row_opt))
    }

    pub fn find_selected_range(&self) -> Option<(usize, usize)> {
        let a = self.find_sel_anchor?;
        if a == self.find_cursor {
            return None;
        }
        Some((a.min(self.find_cursor), a.max(self.find_cursor)))
    }

    pub fn find_delete_selection(&mut self) -> bool {
        if let Some((lo, hi)) = self.find_selected_range() {
            self.find_text.replace_range(lo..hi, "");
            self.find_cursor = lo;
            self.find_sel_anchor = None;
            self.reset_find();
            true
        } else {
            false
        }
    }

    pub fn find_insert_str(&mut self, s: &str) {
        self.find_delete_selection();
        let clean: String = s.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return;
        }
        self.find_text.insert_str(self.find_cursor, &clean);
        self.find_cursor += clean.len();
        self.find_sel_anchor = None;
        self.reset_find();
    }

    pub fn copy_text(&self) -> String {
        if self.focus == FocusZone::FindEdit {
            if let Some((lo, hi)) = self.find_selected_range() {
                return self.find_text[lo..hi].to_string();
            }
            return String::new();
        }
        if self.selected_rows.is_empty() {
            return String::new();
        }
        let mut lines = Vec::with_capacity(self.selected_rows.len());
        for &ri in &self.selected_rows {
            if let Some(row) = self.current_rows.get(ri) {
                lines.push(row.join("\t"));
            }
        }
        lines.join("\n")
    }

    /// Copy the value column (col 1 if present, else full row) of selected row(s).
    pub fn copy_selected_value(&self) -> String {
        if self.selected_rows.is_empty() {
            return String::new();
        }
        let mut lines = Vec::with_capacity(self.selected_rows.len());
        for &ri in &self.selected_rows {
            if let Some(row) = self.current_rows.get(ri) {
                if let Some(v) = row.get(1) {
                    lines.push(v.clone());
                } else if let Some(v) = row.first() {
                    lines.push(v.clone());
                }
            }
        }
        lines.join("\n")
    }

    /// Copy all rows on the current category page (fallback for header Copy pill button).
    pub fn copy_page_summary(&self) -> String {
        if self.current_rows.is_empty() {
            return String::new();
        }
        let mut lines = Vec::with_capacity(self.current_rows.len() + 1);
        lines.push(format!("[{}]", self.current_page_def().name));
        for row in &self.current_rows {
            if row.iter().all(|c| c.is_empty()) {
                lines.push(String::new());
            } else {
                lines.push(row.join("\t"));
            }
        }
        lines.join("\n")
    }

    /// Copy a single scrubbed row (preserving secret redaction).
    pub fn copy_single_row_text(&self, ri: usize) -> String {
        self.current_rows
            .get(ri)
            .map(|r| r.join("\t"))
            .unwrap_or_default()
    }

    /// Bounding box for the inline row `"Copy"` pill inside `body`, when visible & wide enough.
    pub fn calc_row_copy_btn(&self, ri: usize, body: IRect) -> Option<IRect> {
        let row = self.current_rows.get(ri)?;
        if row.iter().all(|c| c.is_empty()) || body.w < self.px(170.0) || body.h <= 0 {
            return None;
        }
        let row_h = self.table_row_h();
        let ry = body.y + (ri as i32) * row_h - self.table_scroll_y;
        if ry < body.y - self.px(2.0) || ry + row_h > body.y + body.h + self.px(3.0) {
            return None;
        }
        let btn_w = if self.row_copy_btn_w > 0 {
            self.row_copy_btn_w
        } else {
            self.px(54.0)
        };
        let btn_h = self.px(20.0).min(row_h - self.px(6.0)).max(14);
        let btn_x = body.x + body.w - btn_w - self.px(10.0);
        let btn_y = ry + (row_h - btn_h) / 2;
        Some(IRect::new(btn_x, btn_y, btn_w, btn_h))
    }

    pub fn select_all(&mut self) {
        if self.focus == FocusZone::FindEdit {
            self.find_sel_anchor = Some(0);
            self.find_cursor = self.find_text.len();
            return;
        }
        self.focus = FocusZone::Table;
        self.selected_rows = (0..self.current_rows.len()).collect();
        if !self.current_rows.is_empty() && self.current_row.is_none() {
            self.current_row = Some(0);
            self.anchor_row = Some(0);
        }
    }

    // ------------------------------------------------------------ Layout

    pub fn compute_layout(&mut self, win_w: i32, win_h: i32, text: &mut TextEngine) {
        let s = self.scale;
        let px = |v: f32| (v * s).round() as i32;
        let px1 = px(1.0).max(1);

        // 1. Top Header Bar
        let header_h = px(54.0).max(40);
        let header_bar = IRect::new(0, 0, win_w, header_h);
        let h_pad_x = px(16.0);
        let btn_h = px(30.0);
        let btn_y = (header_h - btn_h) / 2;
        let btn_gap = px(8.0);

        // Right-side full-pill action buttons
        let more_w = btn_h;
        let btn_more = IRect::new(win_w - h_pad_x - more_w, btn_y, more_w, btn_h);

        let pill_w = |text: &mut TextEngine, label: &str| -> i32 {
            let tw = text.measure_width(label, 11.5, s, FontRole::UiBold);
            (tw + px(38.0)).max(px(74.0))
        };
        let refresh_w = pill_w(text, i18n::tr("Refresh"));
        let export_w = pill_w(text, i18n::tr("Export…"));
        let copy_w = pill_w(text, i18n::tr("Copy"));
        self.row_copy_btn_w =
            (text.measure_width(i18n::tr("Copy"), 10.0, s, FontRole::UiBold) + px(26.0))
                .max(px(54.0));

        let btn_refresh = IRect::new(btn_more.x - btn_gap - refresh_w, btn_y, refresh_w, btn_h);
        let btn_export = IRect::new(btn_refresh.x - btn_gap - export_w, btn_y, export_w, btn_h);
        let btn_copy = IRect::new(btn_export.x - btn_gap - copy_w, btn_y, copy_w, btn_h);

        // Left title footprint + live search box in remaining header width
        let title_w = text.measure_width(i18n::tr(TITLE), 15.0, s, FontRole::UiBold);
        let left_end = h_pad_x + px(26.0) + px(10.0) + title_w + px(18.0);
        let right_start = btn_copy.x - px(14.0);
        let avail_search_w = (right_start - left_end).max(0);
        let edit_h = px(32.0);
        let edit_y = (header_h - edit_h) / 2;
        let find_edit = if avail_search_w >= px(96.0) {
            let ew = avail_search_w.min(px(340.0));
            let ex = left_end + ((avail_search_w - ew) / 3).max(0);
            IRect::new(ex, edit_y, ew, edit_h)
        } else {
            let ew = avail_search_w.max(px(64.0));
            let ex = (right_start - ew).max(h_pad_x);
            IRect::new(ex, edit_y, ew, edit_h)
        };
        let find_clear_btn = if !self.find_text.is_empty() && find_edit.w > px(54.0) {
            let sz = px(20.0);
            IRect::new(
                find_edit.x + find_edit.w - sz - px(6.0),
                find_edit.y + (find_edit.h - sz) / 2,
                sz,
                sz,
            )
        } else {
            IRect::default()
        };

        // 2. Optional Search Filter Strip (visible on Ctrl+F / search focus / --find)
        let findbar_h = if self.find_visible { px(38.0) } else { 0 };
        let findbar = if self.find_visible {
            IRect::new(0, header_h, win_w, findbar_h)
        } else {
            IRect::default()
        };
        let mut find_btn = IRect::default();
        let mut close_find_btn = IRect::default();
        let mut chk_selected = IRect::default();
        let mut chk_names = IRect::default();
        let mut note_rect = IRect::default();

        if self.find_visible {
            let fb_pad = px(16.0);
            let fb_gap = px(12.0);
            let fb_btn_h = px(24.0);
            let fb_y = findbar.y + (findbar.h - fb_btn_h) / 2;

            let find_w = (text.measure_width(self.find_btn_label(), 11.5, s, FontRole::UiBold)
                + px(24.0))
            .max(px(74.0));
            let close_w = (text.measure_width(
                i18n::tr("Close Find"),
                11.5,
                s,
                FontRole::UiRegular,
            ) + px(22.0))
            .max(px(78.0));

            find_btn = IRect::new(fb_pad, fb_y, find_w, fb_btn_h);
            close_find_btn = IRect::new(win_w - fb_pad - close_w, fb_y, close_w, fb_btn_h);

            let chk_box = px(15.0);
            let chk_sp = px(6.0);
            let chk1_tw = text.measure_width(
                i18n::tr("Selected category only"),
                11.5,
                s,
                FontRole::UiRegular,
            );
            let chk2_tw = text.measure_width(
                i18n::tr("Category names only"),
                11.5,
                s,
                FontRole::UiRegular,
            );
            chk_selected = IRect::new(
                find_btn.x + find_btn.w + fb_gap,
                fb_y,
                chk_box + chk_sp + chk1_tw,
                fb_btn_h,
            );
            chk_names = IRect::new(
                chk_selected.x + chk_selected.w + fb_gap,
                fb_y,
                chk_box + chk_sp + chk2_tw,
                fb_btn_h,
            );
            let note_x = chk_names.x + chk_names.w + px(14.0);
            let note_w = (close_find_btn.x - px(10.0) - note_x).max(0);
            note_rect = IRect::new(note_x, fb_y, note_w, fb_btn_h);
        }

        // 3. Main split area (Elevated Category Tree Card on Left + Right Canvas)
        let content_y = header_h + findbar_h;
        let content_h = (win_h - content_y).max(px(60.0));
        let max_tree = (win_w - px(260.0)).max(px(140.0));
        let min_tree = px(150.0).min(max_tree);
        let tree_w = px(self.tree_width_logical).clamp(min_tree, max_tree);

        let tree_outer = IRect::new(0, content_y, tree_w, content_h);
        let splitter = IRect::new(tree_w - px(3.0), content_y, px(6.0).max(4), content_h);

        let c_pad_top = px(14.0);
        let c_pad_bot = px(16.0);
        let tree_card_x = tree_outer.x + px(14.0);
        let tree_card_w = (tree_outer.w - px(14.0) - px(6.0)).max(px(100.0));
        let tree_card_y = tree_outer.y + c_pad_top;
        let tree_card_h = (tree_outer.h - c_pad_top - c_pad_bot).max(px(64.0));
        let tree_card = IRect::new(tree_card_x, tree_card_y, tree_card_w, tree_card_h);

        let sb_w = px(10.0).max(6);
        let sb_hit_w = px(16.0).max(sb_w);
        let tree_row_h = self.tree_row_h();
        let vis_count = self.visible_tree_nodes().len() as i32;
        let tree_hdr_h = px(30.0).max(22);
        let tree_pad_bot = px(6.0);
        let tree_inner_h =
            (tree_card.h - 2 * px1 - tree_hdr_h - px(4.0) - tree_pad_bot).max(1);
        let tree_content_h = vis_count * tree_row_h;
        let tree_need_v = tree_content_h > tree_inner_h;
        let tree_inner = IRect::new(
            tree_card.x + px1,
            tree_card.y + px1 + tree_hdr_h + px(4.0),
            (tree_card.w - 2 * px1 - if tree_need_v { sb_w + px(3.0) } else { 0 }).max(1),
            tree_inner_h,
        );
        let tree_vscroll = if tree_need_v {
            let track_x = tree_card.x + tree_card.w - px1 - sb_w - px(2.0);
            let track_y = tree_inner.y;
            let track_h = tree_inner.h;
            let max_s = (tree_content_h - tree_inner.h).max(0);
            self.tree_scroll_y = self.tree_scroll_y.clamp(0, max_s);
            let sb = VScrollbar::compute(
                track_x,
                track_y,
                sb_w,
                track_h,
                tree_inner.h,
                tree_content_h,
                self.tree_scroll_y,
                VScrollbar::min_thumb_px(sb_w, track_h),
                sb_hit_w,
            );
            VScrollbar::clamp_to_optional(&mut self.tree_scroll_y, sb.as_ref());
            sb
        } else {
            VScrollbar::clamp_to_optional(&mut self.tree_scroll_y, None);
            None
        };

        // 4. Right Main Canvas
        let main_canvas = IRect::new(
            tree_w + px1,
            content_y,
            (win_w - tree_w - px1).max(px(120.0)),
            content_h,
        );
        let c_pad_x = px(18.0);
        let inner_x = main_canvas.x + c_pad_x;
        let inner_w = (main_canvas.w - 2 * c_pad_x).max(px(80.0));
        let mut cur_y = main_canvas.y + c_pad_top;

        // Page title header row
        let ph_h = px(26.0);
        let page_header = IRect::new(inner_x, cur_y, inner_w, ph_h);
        cur_y += ph_h + px(12.0);

        // 4 Bento Hero Hardware Cards on System Summary
        let mut hero_cards = [IRect::default(); 4];
        let has_hero_cards =
            self.current_page == PageId::SystemSummary && main_canvas.h >= px(280.0);
        if has_hero_cards {
            let gap = px(10.0);
            if inner_w >= px(580.0) {
                let ch = px(78.0);
                let cw = (inner_w - 3 * gap) / 4;
                for (i, slot) in hero_cards.iter_mut().enumerate() {
                    let x = inner_x + (i as i32) * (cw + gap);
                    let w = if i == 3 {
                        (inner_x + inner_w - x).max(cw)
                    } else {
                        cw
                    };
                    *slot = IRect::new(x, cur_y, w, ch);
                }
                cur_y += ch + px(14.0);
            } else {
                let ch = px(68.0);
                let cw = (inner_w - gap) / 2;
                let cw_r = (inner_w - gap - cw).max(cw);
                hero_cards[0] = IRect::new(inner_x, cur_y, cw, ch);
                hero_cards[1] = IRect::new(inner_x + cw + gap, cur_y, cw_r, ch);
                hero_cards[2] = IRect::new(inner_x, cur_y + ch + gap, cw, ch);
                hero_cards[3] = IRect::new(inner_x + cw + gap, cur_y + ch + gap, cw_r, ch);
                cur_y += 2 * ch + gap + px(12.0);
            }
        }

        // Spec Table Card (`12 lpx` elevated card)
        let tbl_h = (main_canvas.y + main_canvas.h - c_pad_bot - cur_y).max(px(80.0));
        let table_outer = IRect::new(inner_x, cur_y, inner_w, tbl_h);

        let hdr_h = px(32.0).max(24);
        let card_bot_inset = px(6.0);
        let tbl_avail_w = (table_outer.w - 2 * px1).max(1);
        let tbl_avail_h = (table_outer.h - px1 - hdr_h - card_bot_inset).max(1);
        let table_row_h = self.table_row_h();
        let total_rows_h = (self.current_rows.len() as i32) * table_row_h;

        let mut need_v = total_rows_h > tbl_avail_h;
        let total_cols_w: i32 = self.col_widths.iter().sum();
        let mut need_h = total_cols_w > (tbl_avail_w - if need_v { sb_w } else { 0 });
        if need_h && !need_v && total_rows_h > (tbl_avail_h - sb_w) {
            need_v = true;
        }
        if need_v && !need_h && total_cols_w > (tbl_avail_w - sb_w) {
            need_h = true;
        }

        let body_w = (tbl_avail_w - if need_v { sb_w } else { 0 }).max(1);
        let body_h = (tbl_avail_h - if need_h { sb_w } else { 0 }).max(1);

        let table_header = IRect::new(table_outer.x + px1, table_outer.y + px1, body_w, hdr_h);
        let table_body = IRect::new(
            table_outer.x + px1,
            table_outer.y + px1 + hdr_h,
            body_w,
            body_h,
        );
        let table_vscroll = if need_v {
            let track_x = table_outer.x + table_outer.w - px1 - sb_w;
            let track_y = table_body.y + px(2.0);
            let track_h = (body_h - px(4.0)).max(1);
            let max_s = (total_rows_h - table_body.h).max(0);
            self.table_scroll_y = self.table_scroll_y.clamp(0, max_s);
            let sb = VScrollbar::compute(
                track_x,
                track_y,
                sb_w,
                track_h,
                table_body.h,
                total_rows_h,
                self.table_scroll_y,
                VScrollbar::min_thumb_px(sb_w, track_h),
                sb_hit_w,
            );
            VScrollbar::clamp_to_optional(&mut self.table_scroll_y, sb.as_ref());
            sb
        } else {
            VScrollbar::clamp_to_optional(&mut self.table_scroll_y, None);
            None
        };
        let table_hscroll = if need_h {
            IRect::new(
                table_outer.x + px(8.0),
                table_body.y + body_h,
                (body_w - px(12.0)).max(1),
                sb_w,
            )
        } else {
            IRect::default()
        };

        let max_tbl_vy = (total_rows_h - table_body.h).max(0);
        let rendered_total_w: i32 = self.col_widths.iter().sum::<i32>().max(body_w);
        let max_tbl_hx = (rendered_total_w - table_body.w).max(0);
        self.table_scroll_x = self.table_scroll_x.clamp(0, max_tbl_hx);

        self.layout = Layout {
            header_bar,
            find_edit,
            find_clear_btn,
            btn_copy,
            btn_export,
            btn_refresh,
            btn_more,
            findbar,
            find_btn,
            close_find_btn,
            chk_selected,
            chk_names,
            note_rect,
            tree_outer,
            tree_card,
            tree_inner,
            tree_vscroll,
            splitter,
            main_canvas,
            page_header,
            hero_cards,
            has_hero_cards,
            table_outer,
            table_header,
            table_body,
            table_vscroll,
            table_hscroll,
            row_copy_btn: None,
        };
        if let Some(row) = self.pending_reveal_row.take() {
            self.ensure_table_row_visible(row);
            self.table_scroll_y = self.table_scroll_y.clamp(0, max_tbl_vy);
            if let Some(sb) = self.layout.table_vscroll.as_mut() {
                let updated = VScrollbar::compute(
                    sb.track_x,
                    sb.track_y,
                    sb.track_w,
                    sb.track_h,
                    self.layout.table_body.h,
                    total_rows_h,
                    self.table_scroll_y,
                    VScrollbar::min_thumb_px(sb.track_w, sb.track_h),
                    sb_hit_w,
                );
                self.layout.table_vscroll = updated;
            }
        }
        if std::mem::take(&mut self.pending_tree_reveal) {
            self.ensure_tree_selection_visible();
            let max_tree_vy = (tree_content_h - self.layout.tree_inner.h).max(0);
            self.tree_scroll_y = self.tree_scroll_y.clamp(0, max_tree_vy);
            if let Some(sb) = self.layout.tree_vscroll {
                self.layout.tree_vscroll = VScrollbar::compute(
                    sb.track_x,
                    sb.track_y,
                    sb.track_w,
                    sb.track_h,
                    self.layout.tree_inner.h,
                    tree_content_h,
                    self.tree_scroll_y,
                    VScrollbar::min_thumb_px(sb.track_w, sb.track_h),
                    sb_hit_w,
                );
            }
        }
        let active_copy_row = match self.hover {
            HoverTarget::RowCopyBtn(ri) | HoverTarget::TableRow(ri) => Some(ri),
            _ if self.selected_rows.len() == 1 => self.selected_rows.iter().next().copied(),
            _ => None,
        };
        self.layout.row_copy_btn = active_copy_row
            .and_then(|ri| self.calc_row_copy_btn(ri, self.layout.table_body).map(|r| (ri, r)));
    }

    // ------------------------------------------------------------ Scrollbar thumb math

    pub fn hscroll_thumb(&self, track: IRect, content_w: i32, view_w: i32, scroll: i32) -> IRect {
        if track.w <= 0 || content_w <= view_w {
            return IRect::default();
        }
        let min_w = VScrollbar::min_thumb_px(track.h, track.w).max(self.px(26.0).min(track.w));
        let tw = ((track.w as f64 * view_w as f64 / content_w as f64).round() as i32)
            .clamp(min_w, track.w);
        let max_scroll = (content_w - view_w).max(1);
        let tx = track.x
            + ((track.w - tw) as f64 * (scroll as f64 / max_scroll as f64)).round() as i32;
        let m = self.px(2.0).max(1);
        IRect::new(tx, track.y + m, tw, (track.h - 2 * m).max(3))
    }

    // ------------------------------------------------------------ Hit testing & cursor

    pub fn col_divider_at(&self, px_x: i32, px_y: i32) -> Option<usize> {
        let hdr = self.layout.table_header;
        if px_y < hdr.y || px_y >= hdr.y + hdr.h {
            return None;
        }
        let widths = self.rendered_col_widths();
        let tol = self.px(5.0).max(4);
        let mut x = hdr.x - self.table_scroll_x;
        for (i, &w) in widths.iter().enumerate() {
            x += w;
            if i + 1 < widths.len() && (px_x - x).abs() <= tol {
                return Some(i);
            }
        }
        None
    }

    pub fn cursor_for(&self, x: i32, y: i32) -> CursorKind {
        match self.drag {
            DragKind::Splitter | DragKind::ColResize { .. } => return CursorKind::ResizeEW,
            DragKind::FindSelect => return CursorKind::Text,
            _ => {}
        }
        if self.layout.splitter.contains(x, y) || self.col_divider_at(x, y).is_some() {
            return CursorKind::ResizeEW;
        }
        if self.layout.find_clear_btn.contains(x, y) {
            return CursorKind::Pointer;
        }
        if self.layout.find_edit.contains(x, y) {
            return CursorKind::Text;
        }
        if self.layout.btn_copy.contains(x, y)
            || self.layout.btn_export.contains(x, y)
            || self.layout.btn_refresh.contains(x, y)
            || self.layout.btn_more.contains(x, y)
        {
            return CursorKind::Pointer;
        }
        if self.find_visible
            && (self.layout.find_btn.contains(x, y)
                || self.layout.close_find_btn.contains(x, y)
                || self.layout.chk_selected.contains(x, y)
                || self.layout.chk_names.contains(x, y))
        {
            return CursorKind::Pointer;
        }
        if self.layout.has_hero_cards
            && self.layout.hero_cards.iter().any(|r| r.contains(x, y))
        {
            return CursorKind::Pointer;
        }
        if self.layout.row_copy_btn.is_some_and(|(_, r)| r.contains(x, y)) {
            return CursorKind::Pointer;
        }
        CursorKind::Arrow
    }

    /// Wheel-scroll the tree or table under (x, y) by `rows` rows (negative = up, `horizontal`
    /// moves the table sideways), clamp to the current layout, and re-hit-test the hover so the
    /// highlight follows the row that is now under the pointer. Returns true when anything moved.
    pub fn wheel_scroll(&mut self, x: i32, y: i32, rows: i32, horizontal: bool) -> bool {
        let before = (self.tree_scroll_y, self.table_scroll_y, self.table_scroll_x);
        if self.layout.tree_outer.contains(x, y) {
            if horizontal {
                return false;
            }
            let row_h = self.tree_row_h();
            let content = self.visible_tree_nodes().len() as i32 * row_h;
            let max = (content - self.layout.tree_inner.h).max(0);
            self.tree_scroll_y = (self.tree_scroll_y + rows * row_h).clamp(0, max);
        } else if self.layout.table_outer.contains(x, y) || self.layout.main_canvas.contains(x, y) {
            let row_h = self.table_row_h();
            if horizontal {
                let total: i32 = self.rendered_col_widths().iter().sum();
                let max = (total - self.layout.table_body.w).max(0);
                self.table_scroll_x = (self.table_scroll_x + rows * row_h).clamp(0, max);
            } else {
                let content = self.current_rows.len() as i32 * row_h;
                let max = (content - self.layout.table_body.h).max(0);
                self.table_scroll_y = (self.table_scroll_y + rows * row_h).clamp(0, max);
            }
        } else {
            return false;
        }
        self.update_hover(x, y);
        before != (self.tree_scroll_y, self.table_scroll_y, self.table_scroll_x)
    }

    pub fn update_hover(&mut self, x: i32, y: i32) -> bool {
        let old = self.hover;
        let mut h = HoverTarget::None;

        if self.layout.find_clear_btn.contains(x, y) {
            h = HoverTarget::FindClearBtn;
        } else if self.layout.find_edit.contains(x, y) {
            h = HoverTarget::FindEdit;
        } else if self.layout.btn_copy.contains(x, y) {
            h = HoverTarget::CopyBtn;
        } else if self.layout.btn_export.contains(x, y) {
            h = HoverTarget::ExportBtn;
        } else if self.layout.btn_refresh.contains(x, y) {
            h = HoverTarget::RefreshBtn;
        } else if self.layout.btn_more.contains(x, y) {
            h = HoverTarget::MoreBtn;
        } else if self.find_visible && self.layout.find_btn.contains(x, y) {
            h = HoverTarget::FindBtn;
        } else if self.find_visible && self.layout.close_find_btn.contains(x, y) {
            h = HoverTarget::CloseFindBtn;
        } else if self.find_visible && self.layout.chk_selected.contains(x, y) {
            h = HoverTarget::ChkSelected;
        } else if self.find_visible && self.layout.chk_names.contains(x, y) {
            h = HoverTarget::ChkNames;
        } else if self.layout.tree_vscroll.is_some_and(|sb| sb.hit_track(x, y)) {
            h = HoverTarget::TreeVThumb;
        } else if self.layout.tree_inner.contains(x, y) {
            let row_h = self.tree_row_h();
            let idx = ((y - self.layout.tree_inner.y + self.tree_scroll_y) / row_h) as usize;
            if idx < self.visible_tree_nodes().len() {
                h = HoverTarget::TreeRow(idx);
            }
        } else if self.layout.has_hero_cards {
            if let Some(ci) = self.layout.hero_cards.iter().position(|r| r.contains(x, y)) {
                h = HoverTarget::HeroCard(ci);
            }
        }

        if h == HoverTarget::None {
            if self.layout.table_vscroll.is_some_and(|sb| sb.hit_track(x, y)) {
                h = HoverTarget::TableVThumb;
            } else if self.layout.table_hscroll.contains(x, y) {
                h = HoverTarget::TableHThumb;
            } else if self.layout.table_body.contains(x, y) {
                if let Some((btn_ri, btn_r)) = self.layout.row_copy_btn {
                    if btn_r.contains(x, y) {
                        h = HoverTarget::RowCopyBtn(btn_ri);
                    }
                }
                if h == HoverTarget::None {
                    let row_h = self.table_row_h();
                    let idx = ((y - self.layout.table_body.y + self.table_scroll_y) / row_h) as usize;
                    if idx < self.current_rows.len() {
                        if let Some(btn_r) = self.calc_row_copy_btn(idx, self.layout.table_body) {
                            self.layout.row_copy_btn = Some((idx, btn_r));
                            if btn_r.contains(x, y) {
                                h = HoverTarget::RowCopyBtn(idx);
                            } else {
                                h = HoverTarget::TableRow(idx);
                            }
                        } else {
                            h = HoverTarget::TableRow(idx);
                        }
                    }
                }
            }
        }

        self.hover = h;
        old != h
    }

    // ------------------------------------------------------------ Rendering

    pub fn render(&mut self, surf: &mut ShmSurface, text: &mut TextEngine) {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        if w <= 0 || h <= 0 {
            return;
        }
        if self.current_page == PageId::SystemSummary {
            self.ensure_hero_cards();
        }
        self.auto_fit_columns(text);
        self.compute_layout(w, h, text);

        let pal = self.palette();
        let tok = pal.tok;
        let s = self.scale;
        let px1 = self.px_min1(1.0);
        let (asc, _desc, lh) = text.line_metrics(FONT_LOGICAL_PX, s, FontRole::UiRegular);

        // Canvas backdrop (`#060709` dark / `#f5f6f9` light)
        surf.clear(pal.window);

        // ============================================================
        // 1. Clean Top Header Bar
        // ============================================================
        let hb = self.layout.header_bar;
        surf.fill_rect(hb.x, hb.y, hb.w, hb.h, pal.find_bar);
        surf.fill_rect(hb.x, hb.y + hb.h - px1, hb.w, px1, pal.line);

        // App icon tile + bold "System Information" title
        let icon_sz = self.px(26.0);
        let icon_x = self.px(16.0);
        let icon_y = hb.y + (hb.h - icon_sz) / 2;
        let icon_r = pal.rad(8, icon_sz, icon_sz, s);
        fill_rounded_rect(surf, icon_x, icon_y, icon_sz, icon_sz, icon_r, tok.accent_soft);
        stroke_rounded_rect(
            surf,
            icon_x,
            icon_y,
            icon_sz,
            icon_sz,
            icon_r,
            px1,
            mix_rgb(tok.border, tok.accent, 0.35),
        );
        draw_monitor_icon(
            surf,
            icon_x + icon_sz / 2,
            icon_y + icon_sz / 2,
            s,
            tok.accent,
        );

        let (t_asc, _, t_lh) = text.line_metrics(15.0, s, FontRole::UiBold);
        let title_x = icon_x + icon_sz + self.px(10.0);
        let title_by = hb.y + (hb.h - t_lh) / 2 + t_asc;
        surf.draw_text(
            text,
            title_x,
            title_by,
            self.layout.find_edit.x - self.px(10.0),
            i18n::tr(TITLE),
            15.0,
            s,
            FontRole::UiBold,
            pal.text,
        );

        // Live instant search box (`10 lpx` rounded)
        self.render_search_box(surf, text, &pal);

        // Full-pill header action buttons (`Copy`, `Export…`, `Refresh`, `⋮`)
        self.draw_pill_button(
            surf,
            text,
            self.layout.btn_copy,
            i18n::tr("Copy"),
            HoverTarget::CopyBtn,
            false,
            Some(HeaderIcon::Copy),
            &pal,
        );
        self.draw_pill_button(
            surf,
            text,
            self.layout.btn_export,
            i18n::tr("Export…"),
            HoverTarget::ExportBtn,
            false,
            Some(HeaderIcon::Export),
            &pal,
        );
        self.draw_pill_button(
            surf,
            text,
            self.layout.btn_refresh,
            i18n::tr("Refresh"),
            HoverTarget::RefreshBtn,
            false,
            Some(HeaderIcon::Refresh),
            &pal,
        );
        self.draw_more_button(surf, self.layout.btn_more, &pal);

        // ============================================================
        // 2. Optional Sleek Search Filter Strip (when active)
        // ============================================================
        if self.find_visible {
            let fb = self.layout.findbar;
            surf.fill_rect(fb.x, fb.y, fb.w, fb.h, pal.find_bar);
            surf.fill_rect(fb.x, fb.y + fb.h - px1, fb.w, px1, pal.line);

            self.draw_pill_button(
                surf,
                text,
                self.layout.find_btn,
                self.find_btn_label(),
                HoverTarget::FindBtn,
                true,
                None,
                &pal,
            );
            self.draw_checkbox(
                surf,
                text,
                self.layout.chk_selected,
                i18n::tr("Selected category only"),
                self.find_only_selected,
                self.hover == HoverTarget::ChkSelected,
                &pal,
            );
            self.draw_checkbox(
                surf,
                text,
                self.layout.chk_names,
                i18n::tr("Category names only"),
                self.find_only_names,
                self.hover == HoverTarget::ChkNames,
                &pal,
            );

            // Live search status or match count in note_rect
            let status_note = self.effective_search_note();
            if !status_note.is_empty() && self.layout.note_rect.w > self.px(32.0) {
                let nr = self.layout.note_rect;
                let (n_asc, _, n_lh) = text.line_metrics(11.5, s, FontRole::UiRegular);
                let elided = text.elide_right(&status_note, nr.w, 11.5, s, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    nr.x,
                    nr.y + (nr.h - n_lh) / 2 + n_asc,
                    nr.x + nr.w,
                    &elided,
                    11.5,
                    s,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }

            self.draw_pill_button(
                surf,
                text,
                self.layout.close_find_btn,
                i18n::tr("Close Find"),
                HoverTarget::CloseFindBtn,
                false,
                None,
                &pal,
            );
        }

        // ============================================================
        // 3. Elevated Left Category Tree Card
        // ============================================================
        let tc = self.layout.tree_card;
        let ti = self.layout.tree_inner;
        let tc_rad = pal.rad(tok.r_card, tc.w, tc.h, s);
        draw_card(surf, tc.x, tc.y, tc.w, tc.h, s, &tok);

        // Card header strip ("CATEGORIES" + count badge)
        let tc_hdr_h = self.px(30.0).max(22);
        let tc_hdr_fill_h = (tc_hdr_h + tc_rad).min((tc.h - px1).max(1));
        fill_rounded_rect(
            surf,
            tc.x + px1,
            tc.y + px1,
            (tc.w - 2 * px1).max(1),
            tc_hdr_fill_h,
            (tc_rad - px1).max(0),
            pal.table_header,
        );
        let tc_below_y = tc.y + px1 + tc_hdr_h;
        let tc_restore_h = (tc.y + px1 + tc_hdr_fill_h - tc_below_y).max(0);
        if tc_restore_h > 0 {
            surf.fill_rect(
                tc.x + px1,
                tc_below_y,
                (tc.w - 2 * px1).max(1),
                tc_restore_h,
                pal.tree,
            );
        }
        surf.fill_rect(
            tc.x + px1,
            tc.y + px1 + tc_hdr_h - px1,
            (tc.w - 2 * px1).max(1),
            px1,
            pal.line,
        );
        let cat_cnt = format!("{}", self.flat_pages.len());
        let cc_tw = text.measure_width(&cat_cnt, 9.5, s, FontRole::UiBold);
        let cc_w = cc_tw + self.px(12.0);
        let cc_h = self.px(17.0);
        let cc_x = tc.x + tc.w - self.px(10.0) - cc_w;
        let cc_y = tc.y + px1 + (tc_hdr_h - cc_h) / 2;
        if cc_x > tc.x + self.px(64.0) {
            let cc_r = pal.rad(tok.r_pill, cc_w, cc_h, s);
            fill_rounded_rect(surf, cc_x, cc_y, cc_w, cc_h, cc_r, pal.table);
            stroke_rounded_rect(surf, cc_x, cc_y, cc_w, cc_h, cc_r, px1, tok.border);
            let cc_by = text.optical_baseline_y(cc_y, cc_h, 9.5, s, FontRole::UiBold);
            surf.draw_text(
                text,
                cc_x + (cc_w - cc_tw) / 2,
                cc_by,
                cc_x + cc_w,
                &cat_cnt,
                9.5,
                s,
                FontRole::UiBold,
                pal.text_dim,
            );
        }
        let cat_hdr = i18n::tr("Categories").to_uppercase();
        let ch_by = text.optical_baseline_y(tc.y + px1, tc_hdr_h, 10.0, s, FontRole::UiBold);
        surf.draw_text(
            text,
            tc.x + self.px(12.0),
            ch_by,
            (cc_x - self.px(6.0)).max(tc.x + self.px(12.0)),
            &cat_hdr,
            10.0,
            s,
            FontRole::UiBold,
            pal.text_dim,
        );

        let vis_nodes = self.visible_tree_nodes();
        let tree_row_h = self.tree_row_h();
        let indent = self.px(14.0);
        let pill_margin_x = self.px(8.0);
        let pill_inset_y = self.px(2.0);
        let first_vis = (self.tree_scroll_y / tree_row_h).max(0) as usize;
        let max_vis = ((ti.h / tree_row_h) + 2) as usize;

        let end_vis = (first_vis + max_vis).min(vis_nodes.len());
        for (idx, &pid) in vis_nodes.iter().enumerate().take(end_vis).skip(first_vis) {
            let ry = ti.y + (idx as i32) * tree_row_h - self.tree_scroll_y;
            if ry + tree_row_h <= ti.y || ry >= ti.y + ti.h {
                continue;
            }
            // Skip partially clipped rows at very top/bottom of sidebar scroll viewport
            if ry < ti.y - self.px(2.0) || ry + tree_row_h > ti.y + ti.h + self.px(2.0) {
                continue;
            }

            let is_sel = pid == self.current_page;
            let is_hov = self.hover == HoverTarget::TreeRow(idx);
            let pill_x = ti.x + pill_margin_x;
            let pill_w = (ti.w - 2 * pill_margin_x).max(self.px(24.0));
            let pill_y = ry + pill_inset_y;
            let pill_h = (tree_row_h - 2 * pill_inset_y).max(self.px(16.0));
            let pill_r = pal.rad(tok.r_tile, pill_w, pill_h, s);

            if is_sel {
                fill_rounded_rect(surf, pill_x, pill_y, pill_w, pill_h, pill_r, pal.row_sel);
                stroke_rounded_rect(
                    surf,
                    pill_x,
                    pill_y,
                    pill_w,
                    pill_h,
                    pill_r,
                    px1,
                    pal.accent_border,
                );
                // Signature 4 lpx left accent indicator bar inset cleanly inside the active pill
                let bar_w = self.px(tok.accent_bar_w as f32).max(3);
                let bar_h = (pill_h - self.px(10.0)).max(self.px(10.0));
                let bar_y = pill_y + (pill_h - bar_h) / 2;
                let bar_r = pal.rad(bar_w, bar_w, bar_h, 1.0);
                fill_rounded_rect(
                    surf,
                    pill_x + self.px(4.0),
                    bar_y,
                    bar_w,
                    bar_h,
                    bar_r,
                    tok.accent,
                );
            } else if is_hov {
                fill_rounded_rect(surf, pill_x, pill_y, pill_w, pill_h, pill_r, pal.hover);
            }

            let fp = self.page(pid);
            let base_x = pill_x + self.px(10.0) + (fp.depth as i32) * indent;
            let chev_w = self.px(14.0);
            let cy = ry + tree_row_h / 2;

            if fp.has_children {
                let open = self.expanded.contains(&pid);
                let chev_col = if is_sel { tok.accent } else { pal.chevron };
                draw_chevron(surf, base_x + chev_w / 2, cy, s, open, chev_col);
            }

            // Vector micro-icon
            let ic_cx = base_x + chev_w + self.px(9.0);
            let ic_col = if is_sel {
                tok.accent
            } else if is_hov {
                pal.text
            } else {
                pal.text_dim
            };
            draw_category_icon(surf, ic_cx, cy, s, pid, ic_col);

            // Category label
            let tx = ic_cx + self.px(12.0);
            let max_tx = pill_x + pill_w - self.px(8.0);
            let role = if is_sel {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let fg = if is_sel {
                pal.row_sel_text
            } else if is_hov || fp.depth <= 1 {
                pal.text
            } else {
                mix_rgb(pal.text, pal.text_dim, 0.22)
            };
            let fp_name = i18n::tr(fp.name);
            let elided = text.elide_right(fp_name, (max_tx - tx).max(0), FONT_LOGICAL_PX, s, role);
            let row_by = text.optical_baseline_y(pill_y, pill_h, FONT_LOGICAL_PX, s, role);
            surf.draw_text(
                text,
                tx,
                row_by,
                max_tx,
                &elided,
                FONT_LOGICAL_PX,
                s,
                role,
                fg,
            );
        }

        // Sidebar sleek pill scrollbar
        if let Some(sb) = self.layout.tree_vscroll {
            let col = if self.hover == HoverTarget::TreeVThumb
                || matches!(self.drag, DragKind::TreeVScroll { .. })
            {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            let m = self.px(2.0).max(1);
            let vis_x = sb.track_x + m;
            let vis_w = (sb.track_w - 2 * m).max(3);
            let rad = pal.rad(tok.r_pill, vis_w, sb.thumb_h, s);
            fill_rounded_rect(surf, vis_x, sb.thumb_y, vis_w, sb.thumb_h, rad, col);
        }

        // Re-stroke elevated tree card border crisply
        stroke_rounded_rect(surf, tc.x, tc.y, tc.w, tc.h, tc_rad, px1, tok.border);

        // ============================================================
        // 4. Right Main Canvas: Page Header + Hero Cards + Spec Table
        // ============================================================
        self.render_page_header(surf, text, &pal);

        if self.layout.has_hero_cards {
            self.render_hero_cards(surf, text, &pal);
        }

        self.render_spec_table_card(surf, text, &pal, asc, lh);
    }

    fn effective_search_note(&self) -> String {
        let is_en = i18n::current_locale() == "en";
        if let Some(ref st) = self.find_state {
            if !self.note_text.is_empty() {
                return self.note_text.clone();
            }
            return if is_en {
                format!("{} match(es) across categories", st.hits.len())
            } else {
                format!("{}: {}", i18n::tr("Search"), st.hits.len())
            };
        }
        let q = self.find_text.trim().to_lowercase();
        if !q.is_empty() {
            let local_hits = self
                .current_rows
                .iter()
                .filter(|r| {
                    r.iter().any(|c| {
                        c.to_lowercase().contains(&q)
                            || i18n::tr_dyn(c).to_lowercase().contains(&q)
                    })
                })
                .count();
            if local_hits > 0 {
                return if is_en {
                    format!("{local_hits} match(es) on this page · Press Enter to search all")
                } else {
                    format!(
                        "{}: {local_hits} · {}",
                        i18n::tr("Find"),
                        i18n::tr("Press Enter to search all categories")
                    )
                };
            }
            return i18n::tr("Press Enter to search all categories").to_string();
        }
        self.note_text.clone()
    }

    fn render_search_box(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
    ) {
        let fe = self.layout.find_edit;
        let s = self.scale;
        let px1 = self.px_min1(1.0);
        let tok = pal.tok;
        let rad = pal.rad(tok.r_input, fe.w, fe.h, s);

        let focused = self.focus == FocusZone::FindEdit;
        let hovered = self.hover == HoverTarget::FindEdit;
        let bdr = if focused {
            pal.field_border_focus
        } else if hovered {
            pal.field_border_hover
        } else {
            pal.field_border
        };
        let bw = if focused {
            self.px(1.5).max(px1)
        } else {
            px1
        };

        fill_rounded_rect(surf, fe.x, fe.y, fe.w, fe.h, rad, pal.field);
        stroke_rounded_rect(surf, fe.x, fe.y, fe.w, fe.h, rad, bw, bdr);

        // Magnifying glass micro-icon on left
        let ic_col = if focused { tok.accent } else { pal.text_dim };
        draw_search_icon(surf, fe.x + self.px(15.0), fe.y + fe.h / 2, s, ic_col);

        let fe_tx = self.find_text_origin_x();
        let fe_by = text.optical_baseline_y(fe.y, fe.h, FONT_LOGICAL_PX, s, FontRole::UiRegular);
        let right_reserved = if self.layout.find_clear_btn.w > 0 {
            self.layout.find_clear_btn.w + self.px(10.0)
        } else if self.find_text.is_empty() && !focused && fe.w >= self.px(210.0) {
            self.px(54.0)
        } else {
            self.px(10.0)
        };
        let fe_max_x = (fe.x + fe.w - right_reserved).max(fe_tx);

        // Text selection highlight
        if focused {
            if let Some((lo, hi)) = self.find_selected_range() {
                let x0 = fe_tx
                    + text.measure_width(&self.find_text[..lo], FONT_LOGICAL_PX, s, FontRole::UiRegular);
                let x1 = fe_tx
                    + text.measure_width(&self.find_text[..hi], FONT_LOGICAL_PX, s, FontRole::UiRegular);
                let sx0 = x0.clamp(fe_tx, fe_max_x);
                let sx1 = x1.clamp(fe_tx, fe_max_x);
                if sx1 > sx0 {
                    let sel_h = (fe.h - self.px(10.0)).max(4);
                    fill_rounded_rect(
                        surf,
                        sx0,
                        fe.y + self.px(5.0),
                        sx1 - sx0,
                        sel_h,
                        pal.rad(3, sx1 - sx0, sel_h, s),
                        tok.accent_soft,
                    );
                }
            }
        }

        if self.find_text.is_empty() {
            let ph = text.elide_right(
                i18n::tr("Find across all specs..."),
                (fe_max_x - fe_tx).max(0),
                FONT_LOGICAL_PX,
                s,
                FontRole::UiRegular,
            );
            surf.draw_text(
                text,
                fe_tx,
                fe_by,
                fe_max_x,
                &ph,
                FONT_LOGICAL_PX,
                s,
                FontRole::UiRegular,
                pal.text_dim,
            );
            // Crisp "Ctrl+F" shortcut keycap pill on right when empty & unfocused
            if !focused && fe.w >= self.px(210.0) {
                let ktw = text.measure_width("Ctrl+F", 10.0, s, FontRole::UiBold);
                let kw = (ktw + self.px(12.0)).max(self.px(42.0));
                let kh = self.px(19.0);
                let kx = fe.x + fe.w - kw - self.px(7.0);
                let ky = fe.y + (fe.h - kh) / 2;
                let kr = pal.rad(5, kw, kh, s);
                fill_rounded_rect(
                    surf,
                    kx,
                    ky,
                    kw,
                    kh,
                    kr,
                    mix_rgb(pal.field, tok.border, 0.35),
                );
                stroke_rounded_rect(surf, kx, ky, kw, kh, kr, px1, tok.border);
                let k_by = text.optical_baseline_y(ky, kh, 10.0, s, FontRole::UiBold);
                surf.draw_text(
                    text,
                    kx + (kw - ktw) / 2,
                    k_by,
                    kx + kw,
                    "Ctrl+F",
                    10.0,
                    s,
                    FontRole::UiBold,
                    pal.text_dim,
                );
            }
        } else {
            surf.draw_text(
                text,
                fe_tx,
                fe_by,
                fe_max_x,
                &self.find_text,
                FONT_LOGICAL_PX,
                s,
                FontRole::UiRegular,
                pal.field_text,
            );
        }

        // Caret
        if focused {
            let cx = (fe_tx
                + text.measure_width(
                    &self.find_text[..self.find_cursor],
                    FONT_LOGICAL_PX,
                    s,
                    FontRole::UiRegular,
                ))
            .clamp(fe_tx, fe_max_x);
            surf.fill_rect(
                cx,
                fe.y + self.px(6.0),
                self.px(1.5).max(1),
                (fe.h - self.px(12.0)).max(4),
                tok.accent,
            );
        }

        // Clear '×' pill button when text is present
        if self.layout.find_clear_btn.w > 0 {
            let cb = self.layout.find_clear_btn;
            let cr = pal.rad(tok.r_pill, cb.w, cb.h, s);
            if self.hover == HoverTarget::FindClearBtn {
                fill_rounded_rect(surf, cb.x, cb.y, cb.w, cb.h, cr, pal.hover);
            }
            let x_col = if self.hover == HoverTarget::FindClearBtn {
                pal.text
            } else {
                pal.text_dim
            };
            surf.draw_x_mark(cb.x, cb.y, cb.w, cb.h, self.px(6.0), self.px(1.4).max(1), x_col);
        }
    }

    fn render_page_header(&self, surf: &mut ShmSurface, text: &mut TextEngine, pal: &Palette) {
        let ph = self.layout.page_header;
        let s = self.scale;
        let tok = pal.tok;
        let px1 = self.px_min1(1.0);
        let fp = self.current_page_def();
        let fp_title = i18n::tr(fp.name);

        let fp_elided = text.elide_right(fp_title, ph.w.max(0), 15.5, s, FontRole::UiBold);
        let title_w = text.measure_width(&fp_elided, 15.5, s, FontRole::UiBold);
        let ph_by = text.optical_baseline_y(ph.y, ph.h, 15.5, s, FontRole::UiBold);
        surf.draw_text(
            text,
            ph.x,
            ph_by,
            ph.x + ph.w,
            &fp_elided,
            15.5,
            s,
            FontRole::UiBold,
            pal.text,
        );

        let mut cur_x = ph.x + title_w + self.px(10.0);

        // Item count pill badge
        if !self.current_rows.is_empty() {
            let non_blank = self
                .current_rows
                .iter()
                .filter(|r| r.iter().any(|c| !c.is_empty()))
                .count();
            let badge_txt = i18n::format_items_count(i18n::current_locale(), non_blank);
            let btw = text.measure_width(&badge_txt, 10.5, s, FontRole::UiBold);
            let bw = btw + self.px(14.0);
            let bh = self.px(20.0);
            let by = ph.y + (ph.h - bh) / 2;
            if cur_x + bw < ph.x + ph.w {
                let br = pal.rad(tok.r_pill, bw, bh, s);
                fill_rounded_rect(surf, cur_x, by, bw, bh, br, tok.card2);
                stroke_rounded_rect(surf, cur_x, by, bw, bh, br, px1, tok.border);
                let b_by = text.optical_baseline_y(by, bh, 10.5, s, FontRole::UiBold);
                surf.draw_text(
                    text,
                    cur_x + (bw - btw) / 2,
                    b_by,
                    cur_x + bw,
                    &badge_txt,
                    10.5,
                    s,
                    FontRole::UiBold,
                    pal.text_dim,
                );
                cur_x += bw + self.px(10.0);
            }
        }

        // Right-aligned transient toast ("Copied to clipboard") OR category note
        if let Some((ref msg, _)) = self.toast {
            let tw = text.measure_width(msg, 11.0, s, FontRole::UiBold);
            let pill_w = tw + self.px(18.0);
            let pill_h = self.px(22.0);
            let pill_x = ph.x + ph.w - pill_w;
            let pill_y = ph.y + (ph.h - pill_h) / 2;
            if pill_x >= cur_x {
                let pr = pal.rad(tok.r_pill, pill_w, pill_h, s);
                let tone = if self.toast_error { tok.danger } else { tok.success };
                let bg = mix_rgb(tok.card, tone, if tok.is_light { 0.14 } else { 0.22 });
                let bdr = mix_rgb(tok.border, tone, 0.45);
                let fg = if tok.is_light {
                    mix_rgb(tone, (0, 0, 0), 0.30)
                } else {
                    mix_rgb(tone, (255, 255, 255), 0.22)
                };
                fill_rounded_rect(surf, pill_x, pill_y, pill_w, pill_h, pr, bg);
                stroke_rounded_rect(surf, pill_x, pill_y, pill_w, pill_h, pr, px1, bdr);
                let t_by = text.optical_baseline_y(pill_y, pill_h, 11.0, s, FontRole::UiBold);
                surf.draw_text(
                    text,
                    pill_x + (pill_w - tw) / 2,
                    t_by,
                    pill_x + pill_w,
                    msg,
                    11.0,
                    s,
                    FontRole::UiBold,
                    fg,
                );
            }
        } else if !self.note_text.is_empty() && !self.find_visible {
            let avail = ph.x + ph.w - cur_x;
            if avail > self.px(80.0) {
                let (n_asc, _, n_lh) = text.line_metrics(11.0, s, FontRole::UiRegular);
                let elided = text.elide_right(&self.note_text, avail, 11.0, s, FontRole::UiRegular);
                let nw = text.measure_width(&elided, 11.0, s, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    ph.x + ph.w - nw,
                    ph.y + (ph.h - n_lh) / 2 + n_asc,
                    ph.x + ph.w,
                    &elided,
                    11.0,
                    s,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
        }
    }

    fn render_hero_cards(&self, surf: &mut ShmSurface, text: &mut TextEngine, pal: &Palette) {
        let Some(ref cards) = self.hero_cards else {
            return;
        };
        let s = self.scale;
        let tok = pal.tok;
        let px1 = self.px_min1(1.0);

        let (lbl_asc, _, lbl_lh) = text.line_metrics(10.0, s, FontRole::UiBold);
        let (pri_asc, _, pri_lh) = text.line_metrics(12.5, s, FontRole::UiBold);
        let (sec_asc, _, sec_lh) = text.line_metrics(10.5, s, FontRole::UiRegular);

        for (i, (card, &r)) in cards.iter().zip(self.layout.hero_cards.iter()).enumerate() {
            if r.w <= 0 || r.h <= 0 {
                continue;
            }
            let hovered = self.hover == HoverTarget::HeroCard(i);
            let pressed = self.pressed_btn == HoverTarget::HeroCard(i);

            // Official Code C 12 lpx elevated card + dark 12% top specular rim (or Classic sharp)
            draw_card(surf, r.x, r.y, r.w, r.h, s, &tok);
            let card_r = pal.rad(tok.r_card, r.w, r.h, s);
            if pressed {
                fill_rounded_rect(
                    surf,
                    r.x + px1,
                    r.y + px1,
                    (r.w - 2 * px1).max(1),
                    (r.h - 2 * px1).max(1),
                    (card_r - px1).max(0),
                    tok.accent_soft,
                );
                stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, card_r, px1, tok.accent);
            } else if hovered {
                stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, card_r, px1, tok.border_strong);
            }

            let tint = match card.kind {
                HeroCardKind::OsKernel => tok.accent,
                HeroCardKind::Processor => {
                    if tok.is_light {
                        (14, 116, 144)
                    } else {
                        (56, 189, 248)
                    }
                }
                HeroCardKind::Memory => {
                    if tok.is_light {
                        mix_rgb(tok.success, (0, 0, 0), 0.22)
                    } else {
                        tok.success
                    }
                }
                HeroCardKind::Graphics => {
                    if tok.is_light {
                        (124, 58, 237)
                    } else {
                        (167, 139, 250)
                    }
                }
            };

            let pad_x = self.px(12.0);
            let pad_y = self.px(10.0);
            let badge_sz = self.px(20.0);
            let bx = r.x + pad_x;
            let by = r.y + pad_y;
            let br = pal.rad(6, badge_sz, badge_sz, s);
            let badge_bg = mix_rgb(tok.card, tint, if tok.is_light { 0.14 } else { 0.20 });
            fill_rounded_rect(surf, bx, by, badge_sz, badge_sz, br, badge_bg);
            draw_hero_icon(
                surf,
                bx + badge_sz / 2,
                by + badge_sz / 2,
                s,
                card.kind,
                tint,
            );

            // Top row label ("OS & KERNEL", etc.)
            let lx = bx + badge_sz + self.px(7.0);
            let max_x = r.x + r.w - pad_x;
            surf.draw_text(
                text,
                lx,
                by + (badge_sz - lbl_lh) / 2 + lbl_asc,
                max_x,
                &card.label,
                10.0,
                s,
                FontRole::UiBold,
                pal.text_dim,
            );

            // Subtle copy micro-icon in top-right corner when hovered
            if hovered && r.w >= self.px(140.0) {
                draw_copy_icon(surf, max_x - self.px(6.0), by + badge_sz / 2, s, pal.text_dim);
            }

            // Primary value (bold, bright)
            let pri_y = by + badge_sz + self.px(6.0);
            let text_w = (max_x - bx).max(0);
            let pri_txt = text.elide_right(&card.primary, text_w, 12.5, s, FontRole::UiBold);
            surf.draw_text(
                text,
                bx,
                pri_y + pri_asc,
                max_x,
                &pri_txt,
                12.5,
                s,
                FontRole::UiBold,
                pal.text,
            );

            // Secondary metadata (muted)
            let sec_y = pri_y + pri_lh + self.px(2.0);
            if sec_y + sec_lh <= r.y + r.h - self.px(4.0) {
                let sec_txt =
                    text.elide_right(&card.secondary, text_w, 10.5, s, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    bx,
                    sec_y + sec_asc,
                    max_x,
                    &sec_txt,
                    10.5,
                    s,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
        }
    }

    fn render_spec_table_card(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        asc: i32,
        lh: i32,
    ) {
        let tbl_o = self.layout.table_outer;
        let hdr = self.layout.table_header;
        let body = self.layout.table_body;
        let s = self.scale;
        let tok = pal.tok;
        let px1 = self.px_min1(1.0);
        let card_r = pal.rad(tok.r_card, tbl_o.w, tbl_o.h, s);

        // 1. Elevated 12 lpx card backdrop
        draw_card(surf, tbl_o.x, tbl_o.y, tbl_o.w, tbl_o.h, s, &tok);

        // 2. Rounded top header background strip (follows top 12 lpx corners seamlessly)
        let hdr_fill_h = (hdr.h + card_r).min(tbl_o.h - px1);
        fill_rounded_rect(
            surf,
            tbl_o.x + px1,
            tbl_o.y + px1,
            (tbl_o.w - 2 * px1).max(1),
            hdr_fill_h.max(1),
            (card_r - px1).max(0),
            pal.table_header,
        );
        // Restore card body color immediately below header line
        let below_hdr_y = hdr.y + hdr.h;
        let restore_h = (tbl_o.y + px1 + hdr_fill_h - below_hdr_y).max(0);
        if restore_h > 0 {
            surf.fill_rect(
                tbl_o.x + px1,
                below_hdr_y,
                (tbl_o.w - 2 * px1).max(1),
                restore_h,
                pal.table,
            );
        }

        // Empty-state message for container categories (Hardware Resources, Components, etc.)
        let cols = self.effective_columns();
        let is_kv_table = cols.len() == 2
            || cols.first().copied() == Some("Variable")
            || cols.first().copied() == Some("Resource");
        let cell_pad = self.px(12.0);
        let col_ws = self.rendered_col_widths();
        let row_h = self.table_row_h();
        let search_q = self.find_text.trim().to_lowercase();

        if self.current_rows.is_empty() {
            let msg = if self.current_page_def().columns.is_empty() {
                i18n::tr("Select a sub-category in the sidebar to inspect hardware and system details.")
            } else {
                i18n::tr("No items reported for this category.")
            };
            let elided = text.elide_right(msg, (body.w - 2 * cell_pad).max(0), FONT_LOGICAL_PX, s, FontRole::UiRegular);
            let tw = text.measure_width(&elided, FONT_LOGICAL_PX, s, FontRole::UiRegular);
            let tx = body.x + ((body.w - tw) / 2).max(cell_pad);
            let ty = body.y + (body.h - lh) / 2 + asc;
            surf.draw_text(
                text,
                tx,
                ty,
                body.x + body.w - cell_pad,
                &elided,
                FONT_LOGICAL_PX,
                s,
                FontRole::UiRegular,
                pal.text_dim,
            );
        } else {
            let first_row = (self.table_scroll_y / row_h).max(0) as usize;
            let max_rows = ((body.h / row_h) + 2) as usize;
            let row_sep = mix_rgb(pal.table, pal.border, 0.40);
            let match_bg = mix_rgb(pal.table, tok.accent, if tok.is_light { 0.08 } else { 0.14 });

            for ri in first_row..(first_row + max_rows).min(self.current_rows.len()) {
                let ry = body.y + (ri as i32) * row_h - self.table_scroll_y;
                if ry + row_h <= body.y || ry >= body.y + body.h {
                    continue;
                }
                let row = &self.current_rows[ri];
                let is_blank = row.iter().all(|c| c.is_empty());
                let is_sel = self.selected_rows.contains(&ri);
                let is_hov = self.hover == HoverTarget::TableRow(ri)
                    || self.hover == HoverTarget::RowCopyBtn(ri);
                let row_copy_btn = self
                    .layout
                    .row_copy_btn
                    .and_then(|(btn_ri, r)| (btn_ri == ri).then_some(r));
                let is_search_hit = !search_q.is_empty()
                    && !is_blank
                    && row.iter().any(|c| {
                        c.to_lowercase().contains(&search_q)
                            || i18n::tr_dyn(c).to_lowercase().contains(&search_q)
                    });

                let clip_y0 = ry.max(body.y);
                let clip_y1 = (ry + row_h).min(body.y + body.h);
                let clip_h = (clip_y1 - clip_y0).max(0);

                if clip_h > 0 {
                    let bg = if is_sel {
                        if self.focus == FocusZone::Table {
                            Some(pal.row_sel)
                        } else {
                            Some(pal.selected_inactive)
                        }
                    } else if is_hov && !is_blank {
                        Some(pal.hover)
                    } else if is_search_hit {
                        Some(match_bg)
                    } else if ri % 2 == 1 && !is_blank {
                        Some(pal.table_alt)
                    } else {
                        None
                    };
                    if let Some(bg_col) = bg {
                        surf.fill_rect(body.x, clip_y0, body.w, clip_h, bg_col);
                    }
                    // Active accent left marker for selected or search-matched rows
                    if is_sel && self.focus == FocusZone::Table {
                        let bar_w = self.px(3.0).max(2);
                        surf.fill_rect(body.x, clip_y0, bar_w, clip_h, tok.accent);
                    } else if is_search_hit {
                        let bar_w = self.px(2.0).max(2);
                        surf.fill_rect(body.x, clip_y0, bar_w, clip_h, mix_rgb(tok.accent, pal.table, 0.30));
                    }
                    // Subtle bottom row hairline divider
                    if !is_blank && ry + row_h > body.y && ry + row_h < body.y + body.h {
                        surf.fill_rect(
                            body.x + cell_pad,
                            ry + row_h - px1,
                            (body.w - 2 * cell_pad).max(0),
                            px1,
                            row_sep,
                        );
                    }
                }

                if is_blank {
                    continue;
                }
                // Only draw glyphs when row vertically fits inside body bounds
                if ry < body.y - self.px(2.0) || ry + row_h > body.y + body.h + self.px(3.0) {
                    continue;
                }

                let by = ry + (row_h - lh) / 2 + asc;
                let mut cx = body.x - self.table_scroll_x;
                let max_text_right = match row_copy_btn {
                    Some(br) => (br.x - self.px(8.0)).max(body.x),
                    None => body.x + body.w,
                };
                for (ci, &cw) in col_ws.iter().enumerate() {
                    let cell_left = cx.max(body.x);
                    let cell_right = (cx + cw).min(max_text_right);
                    if cell_right > cell_left + self.px(4.0) {
                        if let Some(val) = row.get(ci) {
                            if !val.is_empty() {
                                let tx = cx + cell_pad;
                                if val == secrets::HIDDEN || val == secrets::HIDDEN_PART {
                                    // Crisp `•••• (redacted)` pill badge!
                                    if tx >= body.x && tx + self.px(24.0) < cell_right {
                                        self.draw_redacted_pill(
                                            surf,
                                            text,
                                            tx,
                                            ry,
                                            row_h,
                                            cell_right - self.px(6.0),
                                            pal,
                                        );
                                    }
                                } else {
                                    let col_name = cols.get(ci).copied().unwrap_or("");
                                    let fg = if is_sel {
                                        pal.row_sel_text
                                    } else if is_kv_table && ci == 0 {
                                        pal.spec_key_text
                                    } else if matches!(col_name, "Status" | "State")
                                        && matches!(
                                            val.as_str(),
                                            "OK" | "Running" | "Listening" | "Active" | "Live"
                                        )
                                    {
                                        if tok.is_light {
                                            mix_rgb(tok.success, (0, 0, 0), 0.25)
                                        } else {
                                            tok.success
                                        }
                                    } else if val == secrets::NOT_AVAILABLE {
                                        pal.text_dim
                                    } else {
                                        pal.table_text
                                    };
                                    let cell_role = if is_kv_table && ci == 0 {
                                        FontRole::UiBold
                                    } else {
                                        FontRole::UiRegular
                                    };

                                    if tx >= body.x - cw {
                                        let disp_val = i18n::tr_dyn(val);
                                        draw_text_clipped_left(
                                            surf,
                                            text,
                                            tx,
                                            by,
                                            body.x,
                                            cell_right - self.px(6.0),
                                            disp_val.as_ref(),
                                            FONT_LOGICAL_PX,
                                            s,
                                            cell_role,
                                            fg,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    cx += cw;
                }

                // Inline "Copy" micro-pill button on hovered or selected row
                if let Some(br) = row_copy_btn {
                    let is_copy_hov = self.hover == HoverTarget::RowCopyBtn(ri);
                    let is_copy_prs = self.pressed_btn == HoverTarget::RowCopyBtn(ri);
                    let c_rad = pal.rad(tok.r_pill, br.w, br.h, s);
                    let (c_bg, c_bdr, c_fg) = if is_copy_prs {
                        (mix_rgb(tok.accent, (0, 0, 0), 0.16), tok.accent, tok.accent_ink)
                    } else if is_copy_hov {
                        (tok.accent, tok.accent, tok.accent_ink)
                    } else {
                        (pal.button, pal.accent_border, pal.text)
                    };
                    fill_rounded_rect(surf, br.x, br.y, br.w, br.h, c_rad, c_bg);
                    if !is_copy_hov && !is_copy_prs {
                        stroke_rounded_rect(surf, br.x, br.y, br.w, br.h, c_rad, px1, c_bdr);
                    }
                    let lbl = i18n::tr("Copy");
                    let ltw = text.measure_width(lbl, 10.0, s, FontRole::UiBold);
                    let ic_w = self.px(10.0);
                    let gap = self.px(4.0);
                    let tot = ic_w + gap + ltw;
                    let sx = br.x + (br.w - tot) / 2;
                    let ic_col = if is_copy_hov || is_copy_prs {
                        tok.accent_ink
                    } else {
                        tok.accent
                    };
                    draw_copy_icon(surf, sx + ic_w / 2, br.y + br.h / 2, s * 0.85, ic_col);
                    let c_by = text.optical_baseline_y(br.y, br.h, 10.0, s, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        sx + ic_w + gap,
                        c_by,
                        br.x + br.w - self.px(4.0),
                        lbl,
                        10.0,
                        s,
                        FontRole::UiBold,
                        c_fg,
                    );
                }
            }
        }

        // 3. Column header labels, vertical dividers, and bottom separator
        let (h_asc, _, h_lh) = text.line_metrics(11.0, s, FontRole::UiBold);
        let hdr_by = hdr.y + (hdr.h - h_lh) / 2 + h_asc;
        let mut hx = hdr.x - self.table_scroll_x;
        for (ci, (&col_name, &cw)) in cols.iter().zip(col_ws.iter()).enumerate() {
            let disp_col = i18n::tr_dyn(col_name);
            let cell_right = (hx + cw).min(hdr.x + hdr.w);
            if cell_right > hdr.x {
                draw_text_clipped_left(
                    surf,
                    text,
                    hx + cell_pad,
                    hdr_by,
                    hdr.x,
                    cell_right - self.px(4.0),
                    disp_col.as_ref(),
                    11.0,
                    s,
                    FontRole::UiBold,
                    pal.text_dim,
                );
                if let Some((sc, desc)) = self.sort {
                    if sc == ci {
                        let lw = text.measure_width(disp_col.as_ref(), 11.0, s, FontRole::UiBold);
                        let half = self.px(4.0).max(3);
                        let ax = hx + cell_pad + lw + self.px(7.0);
                        let ay = hdr.y + hdr.h / 2;
                        if ax + 2 * half < cell_right && ax > hdr.x {
                            // Solid triangle: up = ascending, down = descending.
                            for i in 0..half {
                                let (y, w) = if desc {
                                    (ay - half / 2 + i, 2 * (half - i))
                                } else {
                                    (ay - half / 2 + i, 2 * (i + 1))
                                };
                                surf.fill_rect(ax + half - w / 2, y, w.max(1), 1, tok.accent);
                            }
                        }
                    }
                }
            }
            let div_x = hx + cw - px1;
            if div_x > hdr.x && div_x < hdr.x + hdr.w && ci + 1 < cols.len() {
                surf.fill_rect(
                    div_x,
                    hdr.y + self.px(7.0),
                    px1,
                    (hdr.h - self.px(14.0)).max(2),
                    pal.line,
                );
            }
            hx += cw;
        }
        surf.fill_rect(
            tbl_o.x + px1,
            hdr.y + hdr.h - px1,
            (tbl_o.w - 2 * px1).max(1),
            px1,
            pal.line,
        );

        // 4. Modern pill scrollbars inside the Spec Table Card
        if let Some(sb) = self.layout.table_vscroll {
            let col = if self.hover == HoverTarget::TableVThumb
                || matches!(self.drag, DragKind::TableVScroll { .. })
            {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            let m = self.px(2.0).max(1);
            let vis_x = sb.track_x + m;
            let vis_w = (sb.track_w - 2 * m).max(3);
            let rad = pal.rad(tok.r_pill, vis_w, sb.thumb_h, s);
            fill_rounded_rect(surf, vis_x, sb.thumb_y, vis_w, sb.thumb_h, rad, col);
        }
        if self.layout.table_hscroll.h > 0 {
            let th = self.layout.table_hscroll;
            let total_w: i32 = col_ws.iter().sum();
            let thumb = self.hscroll_thumb(th, total_w, body.w, self.table_scroll_x);
            let col = if self.hover == HoverTarget::TableHThumb
                || matches!(self.drag, DragKind::TableHScroll { .. })
            {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            let rad = pal.rad(tok.r_pill, thumb.w, thumb.h, s);
            fill_rounded_rect(surf, thumb.x, thumb.y, thumb.w, thumb.h, rad, col);
        }

        // 5. Re-stroke card border crisply over everything
        stroke_rounded_rect(surf, tbl_o.x, tbl_o.y, tbl_o.w, tbl_o.h, card_r, px1, tok.border);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_redacted_pill(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        x: i32,
        row_y: i32,
        row_h: i32,
        max_x: i32,
        pal: &Palette,
    ) {
        let s = self.scale;
        let px1 = self.px_min1(1.0);
        let label = i18n::tr("•••• (redacted)");
        let tw = text.measure_width(label, 10.5, s, FontRole::UiBold);
        let lock_w = self.px(11.0);
        let pad_l = self.px(8.0);
        let pad_r = self.px(9.0);
        let gap = self.px(5.0);
        let full_w = pad_l + lock_w + gap + tw + pad_r;
        let avail = (max_x - x).max(0);
        if avail < self.px(28.0) {
            return;
        }
        let pw = full_w.min(avail);
        let ph = self.px(20.0).min(row_h - self.px(4.0)).max(14);
        let py = row_y + (row_h - ph) / 2;
        let rad = pal.rad(pal.tok.r_pill, pw, ph, s);

        fill_rounded_rect(surf, x, py, pw, ph, rad, pal.redacted_bg);
        stroke_rounded_rect(surf, x, py, pw, ph, rad, px1, pal.redacted_border);

        draw_lock_micro_icon(
            surf,
            x + pad_l + lock_w / 2,
            py + ph / 2,
            s,
            pal.redacted_fg,
        );
        let tx = x + pad_l + lock_w + gap;
        let elided = text.elide_right(label, (x + pw - pad_r - tx).max(0), 10.5, s, FontRole::UiBold);
        let p_by = text.optical_baseline_y(py, ph, 10.5, s, FontRole::UiBold);
        surf.draw_text(
            text,
            tx,
            p_by,
            x + pw - self.px(4.0),
            &elided,
            10.5,
            s,
            FontRole::UiBold,
            pal.redacted_fg,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_pill_button(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        r: IRect,
        label: &str,
        target: HoverTarget,
        primary: bool,
        icon: Option<HeaderIcon>,
        pal: &Palette,
    ) {
        if r.w <= 0 || r.h <= 0 {
            return;
        }
        let s = self.scale;
        let px1 = self.px_min1(1.0);
        let tok = pal.tok;
        let rad = pal.rad(tok.r_pill, r.w, r.h, s);

        let is_pressed = self.pressed_btn == target;
        let is_hover = self.hover == target;

        let (bg, bdr, fg) = if primary {
            let base = tok.accent;
            let bg = if is_pressed {
                mix_rgb(base, (0, 0, 0), 0.18)
            } else if is_hover {
                mix_rgb(base, (255, 255, 255), if tok.is_light { 0.08 } else { 0.14 })
            } else {
                base
            };
            (bg, bg, tok.accent_ink)
        } else if is_pressed {
            (pal.button_pressed, tok.accent, pal.text)
        } else if is_hover {
            (pal.button_hover, pal.button_border_hover, pal.text)
        } else {
            (pal.button, pal.button_border, pal.text)
        };

        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        if !primary {
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, px1, bdr);
        }

        let role = if primary || icon.is_some() {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let tw = text.measure_width(label, 11.5, s, role);
        let by = text.optical_baseline_y(r.y, r.h, 11.5, s, role);

        if let Some(ic) = icon {
            let ic_w = self.px(12.0);
            let gap = self.px(6.0);
            let total = ic_w + gap + tw;
            let start_x = r.x + (r.w - total) / 2;
            let ic_cx = start_x + ic_w / 2;
            let ic_cy = r.y + r.h / 2;
            let ic_col = if is_hover || is_pressed { tok.accent } else { pal.text_dim };
            match ic {
                HeaderIcon::Copy => draw_copy_icon(surf, ic_cx, ic_cy, s, ic_col),
                HeaderIcon::Export => draw_export_icon(surf, ic_cx, ic_cy, s, ic_col),
                HeaderIcon::Refresh => draw_refresh_icon(surf, ic_cx, ic_cy, s, ic_col),
            }
            surf.draw_text(
                text,
                start_x + ic_w + gap,
                by,
                r.x + r.w - self.px(6.0),
                label,
                11.5,
                s,
                role,
                fg,
            );
        } else {
            surf.draw_text(
                text,
                r.x + (r.w - tw) / 2,
                by,
                r.x + r.w - self.px(6.0),
                label,
                11.5,
                s,
                role,
                fg,
            );
        }
    }

    fn draw_more_button(&self, surf: &mut ShmSurface, r: IRect, pal: &Palette) {
        if r.w <= 0 || r.h <= 0 {
            return;
        }
        let s = self.scale;
        let px1 = self.px_min1(1.0);
        let rad = pal.rad(pal.tok.r_pill, r.w, r.h, s);
        let (bg, bdr) = if self.pressed_btn == HoverTarget::MoreBtn {
            (pal.button_pressed, pal.accent)
        } else if self.hover == HoverTarget::MoreBtn {
            (pal.button_hover, pal.button_border_hover)
        } else {
            (pal.button, pal.button_border)
        };
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, px1, bdr);
        let dot_col = if self.hover == HoverTarget::MoreBtn {
            pal.text
        } else {
            pal.text_dim
        };
        draw_more_dots_icon(surf, r.x + r.w / 2, r.y + r.h / 2, s, dot_col, pal.ui_style == UiStyle::Classic);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_checkbox(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        r: IRect,
        label: &str,
        checked: bool,
        hovered: bool,
        pal: &Palette,
    ) {
        let s = self.scale;
        let px1 = self.px_min1(1.0);
        let box_sz = self.px(15.0);
        let bx = r.x;
        let by = r.y + (r.h - box_sz) / 2;
        let rad = pal.rad(4, box_sz, box_sz, s);

        if checked {
            fill_rounded_rect(surf, bx, by, box_sz, box_sz, rad, pal.accent);
            draw_checkbox_tick(surf, bx, by, box_sz, s, pal.tok.accent_ink);
        } else {
            fill_rounded_rect(surf, bx, by, box_sz, box_sz, rad, pal.box_bg);
            let bdr = if hovered { pal.box_hover } else { pal.box_border };
            stroke_rounded_rect(surf, bx, by, box_sz, box_sz, rad, px1, bdr);
        }

        let tx = bx + box_sz + self.px(6.0);
        let ty = text.optical_baseline_y(r.y, r.h, 11.5, s, FontRole::UiRegular);
        surf.draw_text(
            text,
            tx,
            ty,
            r.x + r.w + self.px(8.0),
            label,
            11.5,
            s,
            FontRole::UiRegular,
            pal.text,
        );
    }

    // ------------------------------------------------------------ Menus & Dialogs

    pub fn more_menu_items() -> Vec<MenuItem> {
        vec![
            MenuItem::action("summary", i18n::tr("System Summary")),
            MenuItem::action("selectall", i18n::tr("Select All")).with_shortcut("Ctrl+A"),
            MenuItem::action("find", i18n::tr("Find")).with_shortcut("Ctrl+F"),
            MenuItem::Separator,
            MenuItem::action("export", i18n::tr("Export…")),
            MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"),
            MenuItem::Separator,
            MenuItem::action("about", i18n::tr("About System Information")),
            MenuItem::action("close", i18n::tr("Close")),
        ]
    }

    pub fn table_context_items(&self, row_idx: Option<usize>) -> Vec<MenuItem> {
        let mut items = vec![
            MenuItem::action("copy", i18n::tr("Copy")).with_shortcut("Ctrl+C"),
            MenuItem::action("copy_value", i18n::tr("Copy Value")),
            MenuItem::action("selectall", i18n::tr("Select All")).with_shortcut("Ctrl+A"),
        ];
        if self.current_page == PageId::RunningTasks {
            if let Some(ri) = row_idx {
                if let Some(pid) = self.current_rows.get(ri).and_then(|r| r.get(2)) {
                    items.push(MenuItem::Separator);
                    items.push(MenuItem::action(
                        format!("modules:{pid}"),
                        i18n::tr("Show loaded modules"),
                    ));
                }
            }
        }
        items
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open_more_menu(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        gc: u32,
        depth: u8,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut IconLoader,
    ) -> Option<String> {
        let root = conn.setup().roots[screen_num].root;
        let (win_rx, win_ry) = conn
            .translate_coordinates(win, root, 0, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (r.dst_x as i32, r.dst_y as i32))
            .unwrap_or((0, 0));

        let anchor = self.layout.btn_more;
        let ax = win_rx + anchor.x + anchor.w - self.px(180.0);
        let ay = win_ry + anchor.y + anchor.h + self.px(4.0);
        let items = Self::more_menu_items();
        let scale = self.scale;
        let light = self.light;

        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        };

        context_menu::show_context_menu_with_expose(
            conn,
            screen_num,
            text,
            icons,
            &items,
            ax,
            ay,
            scale,
            None,
            Some(light),
            Some(&mut repaint),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show_about(
        &self,
        conn: &RustConnection,
        screen_num: usize,
        parent: Window,
        gc: u32,
        depth: u8,
        surf: &ShmSurface,
        text: &mut TextEngine,
    ) {
        let mut repaint = || {
            let _ = surf.present(conn, parent, gc, depth);
            let _ = conn.flush();
        };
        let bullets = [
            i18n::tr("Reads hardware, kernel, and system state from /proc, /sys, udev, and read-only commands."),
            i18n::tr("Live instant search across all 39 categories or within the selected category."),
            i18n::tr("Click any Hero Hardware Card or double-click any spec row to copy to clipboard."),
            i18n::tr("Inspect shared libraries from Running Tasks (right-click > Show loaded modules)."),
            i18n::tr("Click a column header to sort list pages (again to reverse, a third time to reset)."),
            i18n::tr("Export the current category as plain text (JSON with --export FILE --json)."),
        ];
        let esc_desc = if i18n::current_locale() == "en" {
            "Clear and close search bar"
        } else {
            i18n::tr("Close Find")
        };
        let shortcuts = [
            ("Ctrl+C", i18n::tr("Copy selected rows or search text")),
            ("Ctrl+A", i18n::tr("Select all rows or search text")),
            ("Ctrl+F", i18n::tr("Focus live search box")),
            ("Esc", esc_desc),
            ("F5", i18n::tr("Refresh system information")),
        ];
        dialogs::show_about_dialog(
            conn,
            screen_num,
            parent,
            text,
            self.scale,
            self.light,
            &AboutInfo {
                app_name: i18n::tr(TITLE),
                version: "1.0.0",
                summary: i18n::tr("Read-only system information viewer for hardware, resources, and software environment."),
                bullets: &bullets,
                shortcuts: &shortcuts,
                footer: i18n::tr("Read-only, no root needed. Secret-looking values are redacted."),
            },
            &mut repaint,
        );
    }
}

#[derive(Debug, Clone, Copy)]
enum HeaderIcon {
    Copy,
    Export,
    Refresh,
}

/// Single-line editor state of the Export dialog's path field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathEdit {
    pub value: String,
    pub cursor: usize,
    /// Whole text selected (dialog opens like this; Ctrl+A); typing replaces it.
    pub all_selected: bool,
}

/// What a key press in the path field asks the dialog to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditOutcome {
    None,
    Redraw,
    Accept,
    Cancel,
}

impl PathEdit {
    pub fn new(value: &str) -> Self {
        Self {
            value: value.to_string(),
            cursor: value.len(),
            all_selected: !value.is_empty(),
        }
    }

    fn take_selection(&mut self) -> bool {
        if self.all_selected {
            self.all_selected = false;
            self.value.clear();
            self.cursor = 0;
            true
        } else {
            false
        }
    }

    /// Apply one key press (`ks` = keysym already shifted, `ctrl` = Control held).
    /// Control chords never insert text: Ctrl+A selects all, the rest are ignored.
    pub fn key(&mut self, ks: u32, ctrl: bool) -> EditOutcome {
        const XK_BACKSPACE: u32 = 0xff08;
        const XK_DELETE: u32 = 0xffff;
        const XK_HOME: u32 = 0xff50;
        const XK_LEFT: u32 = 0xff51;
        const XK_RIGHT: u32 = 0xff53;
        const XK_END: u32 = 0xff57;
        const XK_KP_ENTER: u32 = 0xff8d;
        match ks {
            XK_ESCAPE => return EditOutcome::Cancel,
            XK_RETURN | XK_KP_ENTER => return EditOutcome::Accept,
            _ => {}
        }
        if ctrl {
            if ks == u32::from('a') || ks == u32::from('A') {
                self.all_selected = !self.value.is_empty();
                self.cursor = self.value.len();
                return EditOutcome::Redraw;
            }
            return EditOutcome::None;
        }
        match ks {
            XK_BACKSPACE => {
                if !self.take_selection() {
                    let Some((prev, _)) = self.value[..self.cursor].char_indices().next_back()
                    else {
                        return EditOutcome::None;
                    };
                    self.value.replace_range(prev..self.cursor, "");
                    self.cursor = prev;
                }
            }
            XK_DELETE => {
                if !self.take_selection() {
                    let Some(ch) = self.value[self.cursor..].chars().next() else {
                        return EditOutcome::None;
                    };
                    self.value
                        .replace_range(self.cursor..self.cursor + ch.len_utf8(), "");
                }
            }
            XK_LEFT => {
                if self.all_selected {
                    self.all_selected = false;
                    self.cursor = 0;
                } else if let Some((prev, _)) = self.value[..self.cursor].char_indices().next_back()
                {
                    self.cursor = prev;
                }
            }
            XK_RIGHT => {
                if self.all_selected {
                    self.all_selected = false;
                    self.cursor = self.value.len();
                } else if let Some(ch) = self.value[self.cursor..].chars().next() {
                    self.cursor += ch.len_utf8();
                }
            }
            XK_HOME => {
                self.all_selected = false;
                self.cursor = 0;
            }
            XK_END => {
                self.all_selected = false;
                self.cursor = self.value.len();
            }
            _ => {
                let Some(ch) = keysym_to_char(ks) else {
                    return EditOutcome::None;
                };
                self.take_selection();
                self.value.insert(self.cursor, ch);
                self.cursor += ch.len_utf8();
            }
        }
        EditOutcome::Redraw
    }

    /// The path to write to, `~/` expanded; `None` when the field is blank.
    pub fn chosen_path(&self) -> Option<PathBuf> {
        let v = self.value.trim();
        if v.is_empty() {
            return None;
        }
        if let Some(rest) = v.strip_prefix("~/") {
            if let Some(home) = std::env::var_os("HOME") {
                return Some(PathBuf::from(home).join(rest));
            }
        }
        Some(PathBuf::from(v))
    }
}

/// Zero-flicker modernized C6 modal "Export As" dialog returning chosen file path.
#[allow(clippy::too_many_arguments)]
pub fn show_export_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    accent: &str,
    default_path: &str,
    on_parent_expose: &mut dyn FnMut(),
) -> Option<PathBuf> {
    let pal = Palette::for_mode(light, accent);
    let tok = pal.tok;
    let px = |v: f32| (v * scale).round() as i32;
    let px1 = px(1.0).max(1);
    let dlg_w = px(500.0).max(280) as u32;
    let dlg_h = px(164.0).max(110) as u32;

    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let (px0, py0, pw, ph) =
        window_geom::query_outer_geometry(conn, root, parent).unwrap_or((100, 100, 800, 600));
    let dx = px0 + (pw as i32 - dlg_w as i32) / 2;
    let dy = py0 + (ph as i32 - dlg_h as i32) / 2;
    let (cx, cy, cw, ch) =
        window_geom::clamp_to_workarea(conn, screen_num, dx, dy, dlg_w, dlg_h, dlg_w, dlg_h);

    let win = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        cx,
        cy,
        cw,
        ch,
        cw,
        ch,
        Some((cw, ch)),
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    )
    .ok()?;
    window_geom::set_window_title(conn, win.window, i18n::tr("Export System Information"));
    window_geom::set_wm_class(conn, win.window, "nfua-msinfo", "nfua-msinfo");

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut edit = PathEdit::new(default_path);
    let mut hovered_ok = false;
    let mut hovered_cancel = false;

    let pad = px(20.0);
    let save_lbl = i18n::tr("Save");
    let cancel_lbl = i18n::tr("Cancel");
    let ok_w = px(92.0).max(text.measure_width(save_lbl, 12.0, scale, FontRole::UiBold) + px(28.0));
    let cancel_w =
        px(92.0).max(text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + px(28.0));
    let btn_h = px(32.0);
    let cancel_r = IRect::new(cw as i32 - pad - cancel_w, ch as i32 - pad - btn_h, cancel_w, btn_h);
    let ok_r = IRect::new(cancel_r.x - px(10.0) - ok_w, cancel_r.y, ok_w, btn_h);
    let field_r = IRect::new(pad, px(54.0), cw as i32 - 2 * pad, px(34.0));

    let draw = |surf: &mut ShmSurface,
                text: &mut TextEngine,
                edit: &PathEdit,
                hov_ok: bool,
                hov_cancel: bool| {
        let (asc, _desc, lh) = text.line_metrics(FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let (b_asc, _, b_lh) = text.line_metrics(13.0, scale, FontRole::UiBold);
        surf.clear(pal.window);

        // Elevated C6 card filling dialog interior
        let m = px(8.0);
        draw_card(
            surf,
            m,
            m,
            cw as i32 - 2 * m,
            ch as i32 - 2 * m,
            scale,
            &tok,
        );

        surf.draw_text(
            text,
            pad,
            px(22.0) + b_asc,
            cw as i32 - pad,
            i18n::tr("Export System Information report to file:"),
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );

        // 10 lpx rounded (or Classic sharp) path field
        let f_rad = pal.rad(tok.r_input, field_r.w, field_r.h, scale);
        fill_rounded_rect(
            surf,
            field_r.x,
            field_r.y,
            field_r.w,
            field_r.h,
            f_rad,
            pal.field,
        );
        stroke_rounded_rect(
            surf,
            field_r.x,
            field_r.y,
            field_r.w,
            field_r.h,
            f_rad,
            px(1.5).max(px1),
            pal.field_border_focus,
        );
        let (value, cursor) = (edit.value.as_str(), edit.cursor);
        let fy = text.optical_baseline_y(field_r.y, field_r.h, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let fx = field_r.x + px(10.0);
        if edit.all_selected {
            let sw = text
                .measure_width(value, FONT_LOGICAL_PX, scale, FontRole::UiRegular)
                .min(field_r.w - px(20.0));
            surf.fill_rect(
                fx,
                field_r.y + px(7.0),
                sw.max(0),
                (field_r.h - px(14.0)).max(4),
                mix_rgb(pal.field, tok.accent, 0.35),
            );
        }
        surf.draw_text(
            text,
            fx,
            fy,
            field_r.x + field_r.w - px(10.0),
            value,
            FONT_LOGICAL_PX,
            scale,
            FontRole::UiRegular,
            pal.field_text,
        );
        let cur_x = (fx
            + text.measure_width(&value[..cursor], FONT_LOGICAL_PX, scale, FontRole::UiRegular))
        .clamp(field_r.x + px(8.0), field_r.x + field_r.w - px(8.0));
        surf.fill_rect(
            cur_x,
            field_r.y + px(7.0),
            px(1.5).max(1),
            (field_r.h - px(14.0)).max(4),
            tok.accent,
        );

        // Full-pill primary Save button
        let ok_rad = pal.rad(tok.r_pill, ok_r.w, ok_r.h, scale);
        let ok_bg = if hov_ok {
            mix_rgb(tok.accent, (255, 255, 255), if tok.is_light { 0.08 } else { 0.14 })
        } else {
            tok.accent
        };
        fill_rounded_rect(surf, ok_r.x, ok_r.y, ok_r.w, ok_r.h, ok_rad, ok_bg);
        let ok_by = text.optical_baseline_y(ok_r.y, ok_r.h, 12.0, scale, FontRole::UiBold);
        let sw = text.measure_width(save_lbl, 12.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            ok_r.x + (ok_r.w - sw) / 2,
            ok_by,
            ok_r.x + ok_r.w,
            save_lbl,
            12.0,
            scale,
            FontRole::UiBold,
            tok.accent_ink,
        );

        // Full-pill secondary Cancel button
        let can_rad = pal.rad(tok.r_pill, cancel_r.w, cancel_r.h, scale);
        fill_rounded_rect(
            surf,
            cancel_r.x,
            cancel_r.y,
            cancel_r.w,
            cancel_r.h,
            can_rad,
            if hov_cancel { pal.button_hover } else { pal.button },
        );
        stroke_rounded_rect(
            surf,
            cancel_r.x,
            cancel_r.y,
            cancel_r.w,
            cancel_r.h,
            can_rad,
            px1,
            if hov_cancel {
                pal.button_border_hover
            } else {
                pal.button_border
            },
        );
        let cw_txt = text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular);
        let can_by = text.optical_baseline_y(cancel_r.y, cancel_r.h, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            cancel_r.x + (cancel_r.w - cw_txt) / 2,
            can_by,
            cancel_r.x + cancel_r.w,
            cancel_lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        let _ = (asc, lh, b_lh);
    };

    draw(&mut surf, text, &edit, hovered_ok, hovered_cancel);
    let _ = conn.map_window(win.window);
    let _ = surf.present(conn, win.window, win.gc, win.depth);
    window_geom::raise_and_activate(conn, root, win.window);

    let mut chosen: Option<PathBuf> = None;
    let mut stashed: Option<Event> = None;
    'dlg: loop {
        let mut need_draw = false;
        while let Some(ev) = stashed.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            match ev {
                Event::Expose(e) => {
                    if e.window == win.window && e.count == 0 {
                        need_draw = true;
                    } else if e.window == parent && e.count == 0 {
                        on_parent_expose();
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.window == win.window && cm.type_ == win.wm_protocols {
                        let data = cm.data.as_data32();
                        if data[0] == win.wm_delete_window {
                            break 'dlg;
                        }
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let ho = ok_r.contains(m.event_x as i32, m.event_y as i32);
                    let hc = cancel_r.contains(m.event_x as i32, m.event_y as i32);
                    if ho != hovered_ok || hc != hovered_cancel {
                        hovered_ok = ho;
                        hovered_cancel = hc;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(b) if b.event == win.window && b.detail == 1 => {
                    let (bx, by) = (b.event_x as i32, b.event_y as i32);
                    if ok_r.contains(bx, by) {
                        chosen = edit.chosen_path();
                        break 'dlg;
                    } else if cancel_r.contains(bx, by) {
                        break 'dlg;
                    }
                }
                Event::KeyPress(k) if k.event == win.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let base = pkeys.shifted_keysym(k.detail, shift);
                    let ks = if ctrl {
                        base
                    } else {
                        text_keysym(conn, k.detail, u16::from(k.state), base)
                    };
                    match edit.key(ks, ctrl) {
                        EditOutcome::Cancel => break 'dlg,
                        EditOutcome::Accept => {
                            chosen = edit.chosen_path();
                            break 'dlg;
                        }
                        EditOutcome::Redraw => need_draw = true,
                        EditOutcome::None => {}
                    }
                }
                _ => {}
            }
        }
        if need_draw {
            draw(&mut surf, text, &edit, hovered_ok, hovered_cancel);
            let _ = surf.present(conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        // Sleep until the X server sends something (no fixed-rate spinning while open).
        // An event already read into x11rb's queue (e.g. during present) is handled first.
        stashed = match conn.poll_for_event() {
            Ok(ev) => ev,
            Err(_) => break 'dlg,
        };
        if stashed.is_none() && !wait_readable(conn.stream().as_raw_fd(), -1) {
            break 'dlg;
        }
    }

    surf.release(conn);
    let _ = conn.unmap_window(win.window);
    let _ = conn.destroy_window(win.window);
    let _ = conn.free_gc(win.gc);
    let _ = conn.sync();
    on_parent_expose();
    shm_surface::trim_heap();
    chosen
}

// ------------------------------------------------------------ Vector Micro-Icons & Primitives

fn draw_chevron(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, open: bool, col: Rgb) {
    let t = (1.3 * scale).round().max(1.0) as i32;
    let d = (3.2 * scale).round().max(2.0) as i32;
    if open {
        draw_thick_line(surf, cx - d, cy - d / 2, cx, cy + d / 2, t, col);
        draw_thick_line(surf, cx, cy + d / 2, cx + d, cy - d / 2, t, col);
    } else {
        draw_thick_line(surf, cx - d / 2, cy - d, cx + d / 2, cy, t, col);
        draw_thick_line(surf, cx + d / 2, cy, cx - d / 2, cy + d, t, col);
    }
}

fn draw_search_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let t = (1.3 * scale).round().max(1.0) as i32;
    let r = (4.2 * scale).round().max(3.0) as i32;
    let ox = cx - (1.2 * scale).round() as i32;
    let oy = cy - (1.2 * scale).round() as i32;
    stroke_rounded_rect(surf, ox - r, oy - r, r * 2, r * 2, r, t, col);
    let hx0 = ox + (r as f32 * 0.65).round() as i32;
    let hy0 = oy + (r as f32 * 0.65).round() as i32;
    let hx1 = ox + (r as f32 * 1.45).round() as i32;
    let hy1 = oy + (r as f32 * 1.45).round() as i32;
    draw_thick_line(surf, hx0, hy0, hx1, hy1, t, col);
}

fn draw_copy_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.2).max(1);
    let w = px(7.5).max(5);
    let h = px(8.5).max(6);
    let off = px(2.5).max(2);
    // Back sheet outline (top-left)
    surf.fill_rect(cx - w / 2 - off / 2, cy - h / 2 - off / 2, w - off / 2, t, col);
    surf.fill_rect(cx - w / 2 - off / 2, cy - h / 2 - off / 2, t, h - off / 2, col);
    // Front sheet
    let fx = cx - w / 2 + off / 2;
    let fy = cy - h / 2 + off / 2;
    stroke_rounded_rect(surf, fx, fy, w, h, px(1.5).max(1), t, col);
}

fn draw_export_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.3).max(1);
    let half = px(5.0).max(4);
    // Bottom tray
    let ty = cy + px(1.5);
    let th = px(3.5).max(3);
    surf.fill_rect(cx - half, ty + th - t, half * 2, t, col);
    surf.fill_rect(cx - half, ty, t, th, col);
    surf.fill_rect(cx + half - t, ty, t, th, col);
    // Upward arrow shaft + head
    let top_y = cy - px(5.0).max(4);
    let bot_y = cy + px(2.0);
    surf.fill_rect(cx - t / 2, top_y, t, (bot_y - top_y).max(2), col);
    let ah = px(3.0).max(2);
    draw_thick_line(surf, cx - ah, top_y + ah, cx, top_y, t, col);
    draw_thick_line(surf, cx, top_y, cx + ah, top_y + ah, t, col);
}

fn draw_refresh_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.3).max(1);
    let r = px(4.8).max(4);
    stroke_rounded_rect(surf, cx - r, cy - r, r * 2, r * 2, r, t, col);
    // Small arrowhead at top-right
    let ax = cx + r - px(1.0);
    let ay = cy - r + px(2.0);
    let ah = px(2.5).max(2);
    draw_thick_line(surf, ax - ah, ay, ax, ay, t, col);
    draw_thick_line(surf, ax, ay - ah, ax, ay, t, col);
}

fn draw_more_dots_icon(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    scale: f32,
    col: Rgb,
    sharp: bool,
) {
    let d = (2.2 * scale).round().max(2.0) as i32;
    let sp = (4.2 * scale).round().max(3.0) as i32;
    let r = if sharp { 0 } else { d / 2 };
    for dy in [-sp, 0, sp] {
        fill_rounded_rect(surf, cx - d / 2, cy + dy - d / 2, d, d, r, col);
    }
}

fn draw_monitor_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.3).max(1);
    let w = px(12.0).max(8);
    let h = px(8.5).max(6);
    let x = cx - w / 2;
    let y = cy - h / 2 - px(1.5);
    stroke_rounded_rect(surf, x, y, w, h, px(1.8).max(1), t, col);
    // Stand neck & base
    surf.fill_rect(cx - t / 2, y + h, t, px(2.5).max(2), col);
    surf.fill_rect(cx - px(3.5).max(2), y + h + px(2.5).max(2), px(7.0).max(4), t, col);
}

fn draw_cpu_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.2).max(1);
    let sz = px(8.0).max(6);
    let x = cx - sz / 2;
    let y = cy - sz / 2;
    stroke_rounded_rect(surf, x, y, sz, sz, px(1.5).max(1), t, col);
    // Inner core square
    let in_sz = (sz - px(4.0)).max(2);
    surf.fill_rect(cx - in_sz / 2, cy - in_sz / 2, in_sz, in_sz, col);
    // Pins
    let pin = px(2.0).max(1);
    let off = sz / 4;
    for d in [-off, off] {
        surf.fill_rect(cx + d - t / 2, y - pin, t, pin, col);
        surf.fill_rect(cx + d - t / 2, y + sz, t, pin, col);
        surf.fill_rect(x - pin, cy + d - t / 2, pin, t, col);
        surf.fill_rect(x + sz, cy + d - t / 2, pin, t, col);
    }
}

fn draw_ram_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.2).max(1);
    let w = px(12.0).max(8);
    let h = px(6.5).max(5);
    let x = cx - w / 2;
    let y = cy - h / 2 - px(1.0);
    stroke_rounded_rect(surf, x, y, w, h, px(1.2).max(1), t, col);
    // Memory chips + bottom pins
    let cw = px(2.0).max(1);
    for i in -1..=1 {
        let mx = cx + i * px(3.4).max(2);
        surf.fill_rect(mx - cw / 2, y + px(2.0).max(1), cw, (h - px(4.0)).max(1), col);
        surf.fill_rect(mx - t / 2, y + h, t, px(2.2).max(1), col);
    }
}

fn draw_gpu_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.2).max(1);
    let w = px(12.5).max(9);
    let h = px(7.5).max(5);
    let x = cx - w / 2;
    let y = cy - h / 2;
    stroke_rounded_rect(surf, x, y, w, h, px(1.5).max(1), t, col);
    // Dual fan rings
    let fr = px(2.0).max(1);
    stroke_rounded_rect(surf, cx - px(3.0) - fr, cy - fr, fr * 2, fr * 2, fr, t, col);
    stroke_rounded_rect(surf, cx + px(2.5) - fr, cy - fr, fr * 2, fr * 2, fr, t, col);
}

fn draw_disk_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.2).max(1);
    let w = px(11.0).max(8);
    let h = px(7.5).max(5);
    let x = cx - w / 2;
    let y = cy - h / 2;
    stroke_rounded_rect(surf, x, y, w, h, px(1.8).max(1), t, col);
    surf.fill_rect(x + t, cy + px(1.0), w - 2 * t, t, col);
    surf.fill_rect(x + w - px(3.5).max(2), cy - px(1.5), px(1.8).max(1), px(1.8).max(1), col);
}

fn draw_network_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.2).max(1);
    let r = px(5.0).max(4);
    stroke_rounded_rect(surf, cx - r, cy - r, r * 2, r * 2, r, t, col);
    surf.fill_rect(cx - r + t, cy - t / 2, r * 2 - 2 * t, t, col);
    surf.fill_rect(cx - t / 2, cy - r + t, t, r * 2 - 2 * t, col);
}

fn draw_speaker_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.3).max(1);
    let bx = cx - px(4.5).max(3);
    surf.fill_rect(bx, cy - px(2.0).max(1), px(3.0).max(2), px(4.0).max(3), col);
    draw_thick_line(surf, bx + px(2.5), cy - px(2.0), cx + px(1.0), cy - px(4.2), t, col);
    draw_thick_line(surf, bx + px(2.5), cy + px(2.0), cx + px(1.0), cy + px(4.2), t, col);
    surf.fill_rect(cx + px(1.0), cy - px(4.2), t, px(8.4).max(6), col);
    surf.fill_rect(cx + px(3.8), cy - px(2.2), t, px(4.4).max(3), col);
}

fn draw_terminal_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.2).max(1);
    let w = px(11.0).max(8);
    let h = px(9.0).max(7);
    let x = cx - w / 2;
    let y = cy - h / 2;
    stroke_rounded_rect(surf, x, y, w, h, px(1.8).max(1), t, col);
    surf.fill_rect(x + t, y + px(2.6).max(2), w - 2 * t, t, col);
    surf.fill_rect(x + px(2.5).max(2), y + px(5.2).max(4), px(4.5).max(3), t, col);
}

fn draw_layers_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.2).max(1);
    let w = px(10.0).max(7);
    let h = px(3.2).max(2);
    for dy in [-px(3.2), 0, px(3.2)] {
        stroke_rounded_rect(surf, cx - w / 2, cy + dy - h / 2, w, h, px(1.0).max(1), t, col);
    }
}

fn draw_warn_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.2).max(1);
    let r = px(5.0).max(4);
    draw_thick_line(surf, cx, cy - r, cx + r, cy + r - px(1.0), t, col);
    draw_thick_line(surf, cx, cy - r, cx - r, cy + r - px(1.0), t, col);
    surf.fill_rect(cx - r, cy + r - px(1.0), r * 2 + t, t, col);
    surf.fill_rect(cx - t / 2, cy - px(1.5), t, px(3.0).max(2), col);
}

fn draw_lock_micro_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let px = |v: f32| (v * scale).round() as i32;
    let t = px(1.1).max(1);
    let bw = px(7.5).max(5);
    let bh = px(5.5).max(4);
    let bx = cx - bw / 2;
    let by = cy - bh / 2 + px(1.6);
    fill_rounded_rect(surf, bx, by, bw, bh, px(1.2).max(1), col);
    let sw = px(4.8).max(3);
    let sh = px(4.0).max(3);
    stroke_rounded_rect(surf, cx - sw / 2, by - sh + t, sw, sh, sw / 2, t, col);
}

fn draw_hero_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, kind: HeroCardKind, col: Rgb) {
    match kind {
        HeroCardKind::OsKernel => draw_monitor_icon(surf, cx, cy, scale, col),
        HeroCardKind::Processor => draw_cpu_icon(surf, cx, cy, scale, col),
        HeroCardKind::Memory => draw_ram_icon(surf, cx, cy, scale, col),
        HeroCardKind::Graphics => draw_gpu_icon(surf, cx, cy, scale, col),
    }
}

fn draw_category_icon(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, id: PageId, col: Rgb) {
    match id {
        PageId::SystemSummary | PageId::Display => draw_monitor_icon(surf, cx, cy, scale, col),
        PageId::HardwareResources
        | PageId::ConflictsSharing
        | PageId::Dma
        | PageId::ForcedHardware
        | PageId::Io
        | PageId::Irqs
        | PageId::Memory => draw_cpu_icon(surf, cx, cy, scale, col),
        PageId::Components | PageId::Infrared | PageId::Input | PageId::Keyboard | PageId::PointingDevice | PageId::Ports | PageId::PortsSerial | PageId::Usb | PageId::Printing => {
            draw_layers_icon(surf, cx, cy, scale, col)
        }
        PageId::Multimedia | PageId::AudioCodecs | PageId::SoundDevice => {
            draw_speaker_icon(surf, cx, cy, scale, col)
        }
        PageId::Network | PageId::NetAdapter | PageId::NetProtocol | PageId::NetworkConnections => {
            draw_network_icon(surf, cx, cy, scale, col)
        }
        PageId::Storage | PageId::StorageDrives | PageId::StorageDisks => {
            draw_disk_icon(surf, cx, cy, scale, col)
        }
        PageId::ProblemDevices | PageId::ErrorReporting => draw_warn_icon(surf, cx, cy, scale, col),
        PageId::EnvironmentVariables => draw_lock_micro_icon(surf, cx, cy, scale, col),
        PageId::SoftwareEnvironment
        | PageId::SystemDrivers
        | PageId::PrintJobs
        | PageId::RunningTasks
        | PageId::LoadedModules
        | PageId::Services
        | PageId::ProgramGroups
        | PageId::StartupPrograms => draw_terminal_icon(surf, cx, cy, scale, col),
    }
}

fn draw_checkbox_tick(
    surf: &mut ShmSurface,
    bx: i32,
    by: i32,
    box_sz: i32,
    scale: f32,
    col: Rgb,
) {
    let t = (1.4 * scale).round().max(1.0) as i32;
    let x1 = bx + (box_sz as f32 * 0.22).round() as i32;
    let y1 = by + (box_sz as f32 * 0.52).round() as i32;
    let x2 = bx + (box_sz as f32 * 0.42).round() as i32;
    let y2 = by + (box_sz as f32 * 0.72).round() as i32;
    let x3 = bx + (box_sz as f32 * 0.78).round() as i32;
    let y3 = by + (box_sz as f32 * 0.28).round() as i32;
    draw_thick_line(surf, x1, y1, x2, y2, t, col);
    draw_thick_line(surf, x2, y2, x3, y3, t, col);
}

fn draw_thick_line(
    surf: &mut ShmSurface,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    t: i32,
    col: Rgb,
) {
    let dx = (x1 - x0).abs();
    let dy = (y1 - y0).abs();
    let steps = dx.max(dy).max(1);
    for i in 0..=steps {
        let x = x0 + ((x1 - x0) * i) / steps;
        let y = y0 + ((y1 - y0) * i) / steps;
        surf.fill_rect(x, y, t, t, col);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_clipped_left(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    origin_x: i32,
    baseline_y: i32,
    clip_min_x: i32,
    clip_max_x: i32,
    s_text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color_rgb: Rgb,
) {
    if origin_x >= clip_min_x {
        surf.draw_text(
            text,
            origin_x,
            baseline_y,
            clip_max_x,
            s_text,
            logical_px,
            scale,
            role,
            color_rgb,
        );
        return;
    }
    let mut x = origin_x;
    for (idx, ch) in s_text.char_indices() {
        let mut buf = [0u8; 4];
        let cs = ch.encode_utf8(&mut buf);
        let cw = text.measure_width(cs, logical_px, scale, role);
        if x + cw > clip_min_x {
            surf.draw_text(
                text,
                x.max(clip_min_x),
                baseline_y,
                clip_max_x,
                &s_text[idx..],
                logical_px,
                scale,
                role,
                color_rgb,
            );
            return;
        }
        x += cw;
    }
}

/// Printable character of a keysym (shared decoder: ASCII, Latin-1, Unicode keysyms and the
/// legacy Ukrainian Cyrillic block).
pub fn keysym_to_char(ks: u32) -> Option<char> {
    xkb::keysym_to_char(ks)
}

/// Decode one keycode's keysym row (`[g1 lower, g1 upper, g2 lower, g2 upper, …]`) under a core
/// key `state` (XKB group in bits 13-14, Shift, Caps Lock, AltGr on Mod5).
pub fn decode_typed_row(row: &[u32], state: u16) -> Option<char> {
    const KC: u8 = 8;
    let map = xkb::CoreKeymap::from_parts(KC, row.len(), row.to_vec());
    xkb::keysym_to_char(map.lookup(KC, state))
}

/// The character a key press types in the *active* layout group (Ukrainian included), if any.
/// The key's row is read on every press, so a layout added or reordered later still types right.
pub fn typed_char(conn: &RustConnection, keycode: u8, state: u16) -> Option<char> {
    if keycode < conn.setup().min_keycode {
        return None;
    }
    let rep = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    decode_typed_row(&rep.keysyms, state)
}

/// Keysym to feed a text field: the active layout's character when the key types one,
/// otherwise the layout-independent keysym (navigation / editing keys).
pub fn text_keysym(conn: &RustConnection, keycode: u8, state: u16, fallback: u32) -> u32 {
    typed_char(conn, keycode, state).map_or(fallback, xkb::char_to_keysym)
}

pub fn current_theme_mode() -> (bool, String) {
    let snap = theme::current_theme();
    (snap.apps_mode == ThemeMode::Light, snap.accent)
}

/// Parse plain numbers and sizes ("12.00 KB", "2368 kB", "-20") into a comparable value.
fn sort_number(v: &str) -> Option<f64> {
    let t = v.trim();
    if t.is_empty() {
        return None;
    }
    let (num, unit) = match t.find(' ') {
        Some(i) => (&t[..i], t[i + 1..].trim()),
        None => (t, ""),
    };
    let n: f64 = num.parse().ok()?;
    let mult = match unit.to_ascii_uppercase().as_str() {
        "" | "B" | "BYTES" => 1.0,
        "KB" | "KIB" => 1024.0,
        "MB" | "MIB" => 1024.0 * 1024.0,
        "GB" | "GIB" => 1024.0 * 1024.0 * 1024.0,
        "TB" | "TIB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some(n * mult)
}

/// Column sort order: numbers and sizes by value, text case-insensitively, empty cells last.
pub fn sort_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a.trim().is_empty(), b.trim().is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        _ => {}
    }
    match (sort_number(a), sort_number(b)) {
        (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a
            .to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b)),
    }
}

/// Block in `poll(2)` until `fd` is readable (or `timeout_ms` passes; `-1` = no timeout).
/// Returns `false` when the fd hung up / errored (e.g. the X server went away), so callers
/// stop instead of spinning on a dead connection. `EINTR` counts as "woken, look again".
pub fn wait_readable(fd: i32, timeout_ms: i32) -> bool {
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd on the stack, count 1.
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    !(rc > 0 && pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
        && pfd.revents & libc::POLLIN == 0)
}
