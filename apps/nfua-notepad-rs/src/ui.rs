//! 1:1 pixel-perfect NFUA Notepad layout, glyph-accurate hit-testing, word wrap,
//! scrollbars, inline Find/Replace/GoTo/Path bars, 1-click Plain/Code Mode toggle,
//! monospace line-number gutter, syntax coloring, split Markdown preview,
//! and zero-flicker MIT-SHM rendering at 100%-200%+ HiDPI scaling.

use nfua_common_rs::i18n::{self, t, MsgKey};
use nfua_common_rs::modern_ui::{
    current_custom_colors, fill_rounded_rect, mix_rgb, stroke_rounded_rect,
};
use nfua_common_rs::scrollbar::clamp_len;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self as shell_theme, UiStyle};
use serde_json::{Map, Value};

use crate::doc::{Document, Pos};
use crate::fonts::EditorFont;
use crate::linelayout::{self, ColSpan, LineRef, LONG_LINE_BYTES};
use crate::markdown::render_markdown_preview;
use crate::menus::TOP_MENUS;
use crate::settings::NotepadSettings;
use crate::syntax::{
    detect_palette_kind, token_color_for_bg, tokenize_line_into, SyntaxLang, SyntaxPaletteKind,
    TokenKind, TokenSpan,
};

/// Exact CSS/Qt point-to-logical-pixel factor (`9pt = 12 logical px = 24 phys px @ 200%`).
pub const PT_TO_PX: f32 = 96.0 / 72.0;
pub const UI_PT: f32 = 9.0;
pub const UI_LOGICAL_PX: f32 = UI_PT * PT_TO_PX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarMode {
    None,
    Find,
    Replace,
    GoTo,
    OpenPath,
    SavePath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFocus {
    Editor,
    BarPrimary,
    BarSecondary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverTarget {
    None,
    MenuItem(usize),
    ModePlain,
    ModeCode,
    ModeCompactToggle,
    PreviewToggle,
    BarButton(BarBtn),
    VScrollThumb,
    HScrollThumb,
    PreviewScrollThumb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarBtn {
    FindNext,
    FindPrev,
    ReplaceOne,
    ReplaceAll,
    ToggleCase,
    ToggleWrap,
    Encoding,
    Confirm,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualRow {
    pub line: usize,
    pub col_start: usize,
    pub col_end: usize,
}

#[derive(Debug, Clone)]
pub struct UiState {
    pub bar_mode: BarMode,
    pub focus: InputFocus,
    pub find_query: String,
    pub repl_query: String,
    pub goto_input: String,
    /// The Go To field still holds its prefilled line number, shown selected:
    /// the first typed digit / paste replaces it instead of appending to it.
    pub goto_prefilled: bool,
    pub path_input: String,
    pub match_case: bool,
    pub wrap_around: bool,
    pub status_notice: Option<String>,
    pub scroll_row: usize,
    pub scroll_x: i32,
    pub active_menu: Option<usize>,
    pub hover: HoverTarget,
    pub caret_visible: bool,
    pub code_mode: bool,
    pub md_preview: bool,
    pub preview_scroll_px: i32,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            bar_mode: BarMode::None,
            focus: InputFocus::Editor,
            find_query: String::new(),
            repl_query: String::new(),
            goto_input: String::new(),
            goto_prefilled: false,
            path_input: String::new(),
            match_case: false,
            wrap_around: true,
            status_notice: None,
            scroll_row: 0,
            scroll_x: 0,
            active_menu: None,
            hover: HoverTarget::None,
            caret_visible: true,
            code_mode: false,
            md_preview: false,
            preview_scroll_px: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FrameLayout {
    pub menu_rects: [Rect; 5],
    pub menu_bar_rect: Rect,
    pub plain_pill_rect: Option<Rect>,
    pub code_pill_rect: Option<Rect>,
    pub mode_toggle_rect: Option<Rect>,
    pub preview_pill_rect: Option<Rect>,
    pub bar_primary_rect: Option<Rect>,
    pub bar_secondary_rect: Option<Rect>,
    pub bar_buttons: Vec<(Rect, BarBtn)>,
    pub editor_rect: Rect,
    pub preview_rect: Option<Rect>,
    pub preview_scroll_track: Option<Rect>,
    pub preview_scroll_thumb: Option<Rect>,
    pub preview_max_scroll: i32,
    pub text_x0: i32,
    pub gutter_w: i32,
    pub row_h: i32,
    pub visible_rows: usize,
    pub total_rows: usize,
    pub max_line_w: i32,
    pub vscroll_track: Option<Rect>,
    pub vscroll_thumb: Option<Rect>,
    pub hscroll_track: Option<Rect>,
    pub hscroll_thumb: Option<Rect>,
    pub status_cells: Vec<(Rect, &'static str)>,
    pub visual_rows: Vec<VisualRow>,
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub menu_bg: (u8, u8, u8),
    pub menu_fg: (u8, u8, u8),
    pub menu_border: (u8, u8, u8),
    pub menu_hover_bg: (u8, u8, u8),
    pub menu_hover_bdr: (u8, u8, u8),
    pub menu_press_bg: (u8, u8, u8),
    pub menu_press_bdr: (u8, u8, u8),
    pub ed_bg: (u8, u8, u8),
    pub ed_fg: (u8, u8, u8),
    pub sel_bg: (u8, u8, u8),
    pub sel_fg: (u8, u8, u8),
    pub find_match_bg: (u8, u8, u8),
    pub caret: (u8, u8, u8),
    pub line_bg: (u8, u8, u8),
    pub guide: (u8, u8, u8),
    pub gutter_bg: (u8, u8, u8),
    pub gutter_fg: (u8, u8, u8),
    pub gutter_cur: (u8, u8, u8),
    pub sb_track: (u8, u8, u8),
    pub sb_thumb: (u8, u8, u8),
    pub sb_hover: (u8, u8, u8),
    pub status_bg: (u8, u8, u8),
    pub status_fg: (u8, u8, u8),
    pub status_line: (u8, u8, u8),
    pub bar_bg: (u8, u8, u8),
    pub inp_bg: (u8, u8, u8),
    pub inp_bdr: (u8, u8, u8),
    pub btn_bg: (u8, u8, u8),
    pub btn_bdr: (u8, u8, u8),
    pub btn_hover_bg: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub dim: (u8, u8, u8),
    pub dlg_bg: (u8, u8, u8),
    pub dlg_top_bg: (u8, u8, u8),
    pub dlg_card_bg: (u8, u8, u8),
    pub dlg_pill_bg: (u8, u8, u8),
    pub dlg_pill_bdr: (u8, u8, u8),
    pub dlg_div: (u8, u8, u8),
    pub dlg_instr: (u8, u8, u8),
    pub style_tone: SyntaxPaletteKind,
}

fn color_is_light(rgb: (u8, u8, u8)) -> bool {
    (u32::from(rgb.0) * 299 + u32::from(rgb.1) * 587 + u32::from(rgb.2) * 114) >= 128_000
}

impl Palette {
    pub fn for_mode(dark: bool, accent: (u8, u8, u8)) -> Self {
        // Borders, check marks and headings are drawn in the accent: never let it blend into the
        // dialog surface (black accent in Dark, white accent in Light).
        let surface = if dark { (43, 43, 43) } else { (240, 240, 240) };
        let accent = shell_theme::ensure_visible_on_bg(accent, surface, 3.5);
        if dark {
            Self {
                menu_bg: (43, 43, 43),          // #2b2b2b
                menu_fg: (255, 255, 255),       // #ffffff
                menu_border: (60, 60, 60),      // #3c3c3c
                menu_hover_bg: (65, 65, 65),    // #414141
                menu_hover_bdr: (65, 65, 65),
                menu_press_bg: (85, 85, 85),    // #555555
                menu_press_bdr: (85, 85, 85),
                ed_bg: (30, 30, 30),            // #1e1e1e
                ed_fg: (255, 255, 255),         // #ffffff
                sel_bg: (0, 120, 215),          // #0078d7
                sel_fg: (255, 255, 255),
                find_match_bg: (97, 74, 24),
                caret: (255, 255, 255),
                line_bg: (40, 40, 40),          // #282828
                guide: (64, 64, 64),            // #404040
                gutter_bg: (30, 30, 30),        // #1e1e1e
                gutter_fg: (133, 133, 133),     // #858585
                gutter_cur: (198, 198, 198),    // #c6c6c6
                sb_track: (23, 23, 23),         // #171717
                sb_thumb: (77, 77, 77),         // #4d4d4d
                sb_hover: (122, 122, 122),      // #7a7a7a
                status_bg: (43, 43, 43),        // #2b2b2b
                status_fg: (255, 255, 255),
                status_line: (83, 83, 83),      // #535353
                bar_bg: (43, 43, 43),
                inp_bg: (30, 30, 30),
                inp_bdr: (155, 155, 155),
                btn_bg: (51, 51, 51),
                btn_bdr: (155, 155, 155),
                btn_hover_bg: (61, 61, 61),
                accent,
                dim: (154, 154, 154),
                dlg_bg: (36, 36, 36),
                dlg_top_bg: (43, 43, 43),
                dlg_card_bg: (28, 28, 28),
                dlg_pill_bg: (45, 45, 45),
                dlg_pill_bdr: (82, 82, 82),
                dlg_div: (64, 64, 64),
                dlg_instr: (126, 196, 255),
                style_tone: SyntaxPaletteKind::Dark,
            }
        } else {
            Self {
                menu_bg: (255, 255, 255),       // #ffffff
                menu_fg: (0, 0, 0),             // #000000
                menu_border: (213, 213, 213),   // #d5d5d5
                menu_hover_bg: (229, 243, 255), // #e5f3ff
                menu_hover_bdr: (204, 232, 255),// #cce8ff
                menu_press_bg: (204, 232, 255), // #cce8ff
                menu_press_bdr: (153, 209, 255),// #99d1ff
                ed_bg: (255, 255, 255),         // #ffffff
                ed_fg: (0, 0, 0),               // #000000
                sel_bg: (0, 120, 215),          // #0078d7
                sel_fg: (255, 255, 255),
                find_match_bg: (255, 236, 153),
                caret: (0, 0, 0),
                line_bg: (243, 243, 243),       // #f3f3f3
                guide: (211, 211, 211),         // #d3d3d3
                gutter_bg: (255, 255, 255),     // #ffffff
                gutter_fg: (35, 120, 147),      // #237893
                gutter_cur: (11, 33, 111),      // #0b216f
                sb_track: (240, 240, 240),      // #f0f0f0
                sb_thumb: (205, 205, 205),      // #cdcdcd
                sb_hover: (166, 166, 166),      // #a6a6a6
                status_bg: (240, 240, 240),     // #f0f0f0
                status_fg: (0, 0, 0),
                status_line: (215, 215, 215),   // #d7d7d7
                bar_bg: (240, 240, 240),
                inp_bg: (255, 255, 255),
                inp_bdr: (122, 122, 122),
                btn_bg: (225, 225, 225),
                btn_bdr: (173, 173, 173),
                btn_hover_bg: (229, 241, 251),
                accent,
                dim: (109, 109, 109),
                dlg_bg: (240, 240, 240),
                dlg_top_bg: (255, 255, 255),
                dlg_card_bg: (255, 255, 255),
                dlg_pill_bg: (230, 230, 230),
                dlg_pill_bdr: (190, 190, 190),
                dlg_div: (212, 212, 212),
                dlg_instr: (0, 51, 153),
                style_tone: SyntaxPaletteKind::Light,
            }
        }
    }

    /// Build a palette for `dark` and `accent`, applying `modern_colors` overrides when
    /// `ui_style` is `Modern` and the override brightness matches `dark` (Cozy Warm,
    /// Soft Pastel, and custom dark themes).
    pub fn with_modern_overrides(
        dark: bool,
        accent: (u8, u8, u8),
        ui_style: UiStyle,
        overrides: &Map<String, Value>,
    ) -> Self {
        let mut pal = Self::for_mode(dark, accent);
        if !ui_style.is_modern() || overrides.is_empty() {
            return pal;
        }
        let get = |k: &str| {
            overrides
                .get(k)
                .and_then(Value::as_str)
                .and_then(shell_theme::hex_to_rgb)
        };
        let override_light = get("canvas").or_else(|| get("card")).map(color_is_light);
        if let Some(ov_light) = override_light {
            if ov_light != !dark {
                return pal;
            }
        }
        let canvas = get("canvas").unwrap_or(pal.bar_bg);
        let card = get("card").unwrap_or(pal.ed_bg);
        let sidebar = get("sidebar").unwrap_or_else(|| mix_rgb(canvas, card, 0.35));
        let card2 = get("card2").unwrap_or_else(|| mix_rgb(card, canvas, 0.55));
        let hover = get("hover").unwrap_or(pal.menu_hover_bg);
        let border = get("border").unwrap_or(pal.menu_border);
        let border_strong = get("border_strong").unwrap_or(pal.inp_bdr);
        let text = shell_theme::ensure_visible_on_bg(get("text").unwrap_or(pal.ed_fg), card, 4.5);
        let muted = shell_theme::ensure_visible_on_bg(get("muted").unwrap_or(pal.dim), card, 4.5);

        let mut vis_acc = shell_theme::ensure_visible_on_bg(accent, card, 3.5);
        if shell_theme::contrast_ratio_rgb(vis_acc, canvas) < 3.5 {
            vis_acc = shell_theme::ensure_visible_on_bg(vis_acc, canvas, 3.5);
        }

        pal.ed_bg = card;
        pal.ed_fg = text;
        pal.caret = text;
        pal.gutter_bg = card;
        pal.gutter_fg = muted;
        pal.gutter_cur = text;
        pal.line_bg = card2;
        pal.guide = border;
        pal.menu_bg = card2;
        pal.menu_fg = text;
        pal.menu_border = border;
        pal.menu_hover_bg = hover;
        pal.menu_hover_bdr = border_strong;
        pal.menu_press_bg = mix_rgb(card, vis_acc, if dark { 0.24 } else { 0.16 });
        pal.menu_press_bdr = vis_acc;
        pal.sel_bg = vis_acc;
        pal.sel_fg = shell_theme::contrast_ink(vis_acc);
        pal.find_match_bg = if dark {
            mix_rgb(card, (217, 155, 38), 0.30)
        } else {
            mix_rgb(card, (255, 224, 102), 0.55)
        };
        pal.sb_track = sidebar;
        pal.sb_thumb = border_strong;
        pal.sb_hover = muted;
        pal.status_bg = canvas;
        pal.status_fg = text;
        pal.status_line = border;
        pal.bar_bg = canvas;
        pal.inp_bg = card;
        pal.inp_bdr = border_strong;
        pal.btn_bg = card2;
        pal.btn_bdr = border_strong;
        pal.btn_hover_bg = hover;
        pal.accent = vis_acc;
        pal.dim = muted;
        pal.dlg_bg = canvas;
        pal.dlg_top_bg = card;
        pal.dlg_card_bg = card;
        pal.dlg_pill_bg = card2;
        pal.dlg_pill_bdr = border;
        pal.dlg_div = border;
        pal.dlg_instr = shell_theme::ensure_visible_on_bg(vis_acc, card, 4.5);
        pal.style_tone = detect_palette_kind(card, canvas);
        pal
    }

    /// Resolve live Notepad palette from `shell/theme.json` (`ui_style` + `modern_colors`).
    pub fn current(dark: bool, accent: (u8, u8, u8)) -> Self {
        let ui_style = shell_theme::effective_ui_style("notepad");
        if !ui_style.is_modern() {
            return Self::for_mode(dark, accent);
        }
        let overrides = current_custom_colors();
        Self::with_modern_overrides(dark, accent, ui_style, &overrides)
    }

    pub fn token_color(&self, kind: TokenKind) -> (u8, u8, u8) {
        token_color_for_bg(kind, self.style_tone, self.ed_bg, self.line_bg)
    }
}

pub fn editor_logical_px(st: &NotepadSettings) -> f32 {
    (st.font_pt * (st.zoom as f32 / 100.0) * PT_TO_PX).max(4.0)
}

pub fn editor_row_height(ed_font: &mut EditorFont, st: &NotepadSettings, scale: f32) -> (i32, i32) {
    let lpx = editor_logical_px(st);
    let (asc, desc, _lh) = ed_font.line_metrics(lpx, scale);
    // Match Qt's QFontMetricsF::height() for Arial 11pt @ 200% (32px = asc + desc)
    let phys_px = (lpx * scale.max(0.5)).round() as i32;
    let row_h = (asc + desc).max(((phys_px as f32) * 1.10).round() as i32).max(8);
    (asc, row_h)
}

/// Status bar caret position, 1-based ("Ln 3, Col 7"; Ukrainian "Рядок 3, стовпець 7").
pub fn status_position_text(cur: Pos) -> String {
    let (line, col) = (cur.line + 1, cur.col + 1);
    if i18n::current_locale() == "uk" {
        format!("Рядок {line}, стовпець {col}")
    } else {
        format!("Ln {line}, Col {col}")
    }
}

/// Build the list of visual rows (1:1 with logical lines when wrap is off; wrapped at viewport
/// width when Word Wrap is on).
pub fn build_visual_rows(
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    scale: f32,
    wrap_width_px: i32,
) -> (Vec<VisualRow>, i32) {
    let lpx = editor_logical_px(st);
    let mut rows = Vec::with_capacity(doc.lines.len());
    let mut max_w = 0i32;

    if !st.wrap || wrap_width_px <= 32 {
        for (l, s) in doc.lines.iter().enumerate() {
            let lr = LineRef::new(doc, l, lpx, scale);
            rows.push(VisualRow {
                line: l,
                col_start: 0,
                col_end: linelayout::char_len(ed_font, &lr),
            });
            // Long lines are measured once per edit (cached), so they always count.
            if !s.is_empty() && (doc.lines.len() <= 4000 || s.len() > LONG_LINE_BYTES) {
                max_w = max_w.max(linelayout::line_width(ed_font, &lr));
            }
        }
        return (rows, max_w);
    }

    for l in 0..doc.lines.len() {
        let lr = LineRef::new(doc, l, lpx, scale);
        let w = linelayout::wrap_rows(ed_font, &lr, wrap_width_px, |col_start, col_end| {
            rows.push(VisualRow { line: l, col_start, col_end });
        });
        max_w = max_w.max(w);
    }
    (rows, max_w)
}

/// Find the visual row index containing `pos`.
pub fn visual_row_of(rows: &[VisualRow], pos: Pos) -> usize {
    for (idx, r) in rows.iter().enumerate() {
        if r.line == pos.line {
            let is_last_of_line = rows.get(idx + 1).is_none_or(|n| n.line != pos.line);
            if is_last_of_line || (pos.col >= r.col_start && pos.col < r.col_end) {
                return idx;
            }
        }
    }
    rows.len().saturating_sub(1)
}

/// Last caret column that still belongs to visual row `idx`. On a wrapped row
/// that continues on the next row, `col_end` is also the next row's first
/// column (and `visual_row_of` maps it there), so the caret stops one column
/// earlier. Otherwise End / Up / Down on a wrapped line jumped one row too far
/// and Up could get stuck at a row boundary.
pub fn row_caret_end(rows: &[VisualRow], idx: usize) -> usize {
    let Some(r) = rows.get(idx) else {
        return 0;
    };
    let continues = rows.get(idx + 1).is_some_and(|n| n.line == r.line);
    if continues && r.col_end > r.col_start {
        r.col_end - 1
    } else {
        r.col_end
    }
}

/// Hit-test physical `(px, py)` inside the editor viewport to exact document `Pos`.
pub fn hit_test_editor(
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    ui: &UiState,
    layout: &FrameLayout,
    scale: f32,
    pos: (i32, i32),
) -> Pos {
    let (px, py) = pos;
    if layout.visual_rows.is_empty() || doc.lines.is_empty() {
        return Pos::new(0, 0);
    }
    let rel_y = (py - layout.editor_rect.y).max(0);
    let vis_idx = (rel_y / layout.row_h.max(1)) as usize;
    let ridx = ui
        .scroll_row
        .saturating_add(vis_idx)
        .min(layout.visual_rows.len() - 1);
    let Some(&vrow) = layout.visual_rows.get(ridx) else {
        return Pos::new(0, 0);
    };
    if vrow.line >= doc.lines.len() {
        return doc.doc_end();
    }
    let lr = LineRef::new(doc, vrow.line, editor_logical_px(st), scale);
    let row_base_x = linelayout::col_x(ed_font, &lr, vrow.col_start);
    let target_x = if px < layout.gutter_w {
        row_base_x
    } else {
        (px - layout.text_x0 + ui.scroll_x).max(0).saturating_add(row_base_x)
    };
    let best_col = linelayout::col_at_x(ed_font, &lr, vrow.col_start, vrow.col_end, target_x)
        .min(row_caret_end(&layout.visual_rows, ridx));
    Pos::new(vrow.line, best_col.min(doc.line_char_len(vrow.line)))
}

/// Caret column on visual row `ridx` nearest to window x `want_x` (Up / Down keep the column
/// they started from by pixel, like a click on that row).
#[allow(clippy::too_many_arguments)]
pub fn row_col_at_window_x(
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    ui: &UiState,
    layout: &FrameLayout,
    scale: f32,
    ridx: usize,
    want_x: i32,
) -> Option<Pos> {
    let vr = *layout.visual_rows.get(ridx)?;
    if vr.line >= doc.lines.len() {
        return None;
    }
    let lr = LineRef::new(doc, vr.line, editor_logical_px(st), scale);
    let base = linelayout::col_x(ed_font, &lr, vr.col_start);
    let rel_x = (want_x - layout.text_x0 + ui.scroll_x).max(0).saturating_add(base);
    let col = linelayout::col_at_x(ed_font, &lr, vr.col_start, vr.col_end, rel_x)
        .min(row_caret_end(&layout.visual_rows, ridx));
    Some(Pos::new(vr.line, col))
}

/// Physical pixel `(x, y)` center of character boundary `pos` inside the window (for live tests & caret).
pub fn pos_to_xy(
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    ui: &UiState,
    layout: &FrameLayout,
    scale: f32,
    pos: Pos,
) -> (i32, i32) {
    if layout.visual_rows.is_empty() || doc.lines.is_empty() {
        return (layout.text_x0 - ui.scroll_x, layout.editor_rect.y);
    }
    let ridx = visual_row_of(&layout.visual_rows, pos);
    let Some(&vrow) = layout.visual_rows.get(ridx) else {
        return (layout.text_x0 - ui.scroll_x, layout.editor_rect.y);
    };
    let lr = LineRef::new(doc, vrow.line, editor_logical_px(st), scale);
    let x0 = linelayout::col_x(ed_font, &lr, vrow.col_start);
    let xc = linelayout::col_x(ed_font, &lr, pos.col);
    let x = layout.text_x0 - ui.scroll_x + (xc - x0);
    let y = layout.editor_rect.y + ((ridx as i32 - ui.scroll_row as i32) * layout.row_h);
    (x, y)
}

/// Text typed or pasted into the inline bar field of `mode`: the Go To field
/// keeps only ASCII digits (a line number), every other field takes it as is.
pub fn bar_input_filter(mode: BarMode, input: &str) -> String {
    if mode == BarMode::GoTo {
        input.chars().filter(char::is_ascii_digit).collect()
    } else {
        input.to_string()
    }
}

/// Ensure the caret is scrolled into view vertically and horizontally.
pub fn ensure_caret_visible(
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    ui: &mut UiState,
    layout: &FrameLayout,
    scale: f32,
) {
    if layout.visual_rows.is_empty() {
        ui.scroll_row = 0;
        ui.scroll_x = 0;
        return;
    }
    let ridx = visual_row_of(&layout.visual_rows, doc.cur);
    let vis = layout.visible_rows.max(1);
    if ridx < ui.scroll_row {
        ui.scroll_row = ridx;
    } else if ridx >= ui.scroll_row + vis {
        ui.scroll_row = ridx + 1 - vis;
    }
    let max_top = layout.visual_rows.len().saturating_sub(vis);
    ui.scroll_row = ui.scroll_row.min(max_top);

    if st.wrap {
        ui.scroll_x = 0;
    } else {
        let lr = LineRef::new(doc, doc.cur.line, editor_logical_px(st), scale);
        let cx = linelayout::col_x(ed_font, &lr, doc.cur.col);
        let view_w = (layout.editor_rect.w - (layout.text_x0 - layout.editor_rect.x) - (4.0 * scale).round() as i32).max(20);
        ui.scroll_x = caret_scroll_x(cx, ui.scroll_x, view_w, scale);
    }
}

/// Horizontal scroll offset that keeps a caret at pixel `cx` in view.
/// Never negative: `i32::saturating_sub` does not stop at 0, so the old
/// `cx.saturating_sub(margin)` left a gap before column 1 after End → Home.
pub fn caret_scroll_x(cx: i32, scroll_x: i32, view_w: i32, scale: f32) -> i32 {
    let scroll_x = scroll_x.max(0);
    if cx < scroll_x {
        (cx - (16.0 * scale).round() as i32).max(0)
    } else if cx > scroll_x + view_w - (12.0 * scale).round() as i32 {
        (cx - view_w + (24.0 * scale).round() as i32).max(0)
    } else {
        scroll_x
    }
}

/// Draw columns `c0..c1` of `line` (inside `span`), each tab-free run at its exact x, so tabs
/// land on their stops. `base_x` is the line x drawn at `x_origin`.
#[allow(clippy::too_many_arguments)]
fn draw_text_run_with_tabs(
    surf: &mut ShmSurface,
    ed_font: &mut EditorFont,
    x_origin: i32,
    baseline_y: i32,
    clip_min_x: i32,
    clip_max_x: i32,
    line: &str,
    span: &ColSpan,
    (c0, c1): (usize, usize),
    base_x: i32,
    lpx: f32,
    scale: f32,
    color: (u8, u8, u8),
) {
    if c0 >= c1 || clip_max_x <= clip_min_x {
        return;
    }
    let b0 = span.byte(c0);
    let slice = &line[b0..span.byte(c1)];
    let mut run_start_b = 0usize;
    let mut run_start_c = c0;
    let mut draw_run = |ed_font: &mut EditorFont, run: &str, col: usize| {
        let rx = x_origin + (span.x(col) - base_x);
        if rx < clip_max_x {
            ed_font.draw_line(surf, rx, baseline_y, clip_min_x, clip_max_x, run, lpx, scale, color);
        }
    };
    for (c_idx, (bidx, ch)) in slice.char_indices().enumerate() {
        if ch == '\t' {
            if bidx > run_start_b {
                draw_run(ed_font, &slice[run_start_b..bidx], run_start_c);
            }
            run_start_b = bidx + 1;
            run_start_c = c0 + c_idx + 1;
        }
    }
    if run_start_b < slice.len() {
        draw_run(ed_font, &slice[run_start_b..], run_start_c);
    }
}

struct EditorGeometry {
    ed_y: i32,
    avail_ed_h: i32,
    sb_size: i32,
    split_div_w: i32,
    pane_total_w: i32,
    preview_pane: Option<Rect>,
    gutter_w: i32,
    left_pad: i32,
    right_pad: i32,
    visual_rows: Vec<VisualRow>,
    max_line_w: i32,
    need_v: bool,
    need_h: bool,
    ed_h: i32,
    visible_rows: usize,
    ed_w: i32,
    editor_rect: Rect,
    text_x0: i32,
}

#[allow(clippy::too_many_arguments)]
fn compute_editor_geometry(
    text: &mut TextEngine,
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    ui: &UiState,
    w: i32,
    h: i32,
    scale: f32,
    row_h: i32,
    ed_lpx: f32,
    code_mode: bool,
    show_preview: bool,
) -> EditorGeometry {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let menu_h = s(23);
    let bar_h = match ui.bar_mode {
        BarMode::None => 0,
        BarMode::Find | BarMode::GoTo | BarMode::OpenPath | BarMode::SavePath => s(34),
        BarMode::Replace => s(66),
    };
    let status_h = if st.statusbar { s(22) } else { 0 };
    let ed_y = menu_h + bar_h;
    let avail_ed_h = (h - ed_y - status_h).max(row_h);
    let sb_size = s(17);
    let split_div_w = if show_preview { s(2).max(1) } else { 0 };
    let pane_total_w = if show_preview {
        ((w - split_div_w) / 2).max(40)
    } else {
        w
    };
    let preview_pane = if show_preview && w > pane_total_w + split_div_w + s(40) {
        Some(Rect::new(
            pane_total_w + split_div_w,
            ed_y,
            w - pane_total_w - split_div_w,
            avail_ed_h,
        ))
    } else {
        None
    };

    let gutter_w = if code_mode {
        let digits = doc.lines.len().max(10).to_string().len().max(3);
        let max_digit_w = ('0'..='9')
            .map(|d| {
                let mut buf = [0u8; 4];
                let sd = d.encode_utf8(&mut buf);
                text.measure_width(sd, ed_lpx, scale, FontRole::Mono)
            })
            .max()
            .unwrap_or_else(|| ed_font.measure_width("9", ed_lpx, scale));
        (max_digit_w * (digits as i32) + s(18)).min((pane_total_w / 3).max(s(24)))
    } else {
        0
    };
    let left_pad = if code_mode { s(8) } else { s(2).max(2) };
    let right_pad = s(2).max(2);

    let approx_vis = (avail_ed_h / row_h.max(1)).max(1) as usize;
    let need_v_est = doc.lines.len() > approx_vis;
    let est_vp_w = pane_total_w - if need_v_est { sb_size } else { 0 };
    let wrap_w = (est_vp_w - gutter_w - left_pad - right_pad).max(64);
    let (mut visual_rows, mut max_line_w) = build_visual_rows(ed_font, doc, st, scale, wrap_w);
    if st.wrap && !need_v_est && visual_rows.len() > approx_vis {
        // Few logical lines but wrapping into more rows than fit: the vertical scrollbar takes
        // its width from the rows, so wrap again inside it instead of under it.
        (visual_rows, max_line_w) =
            build_visual_rows(ed_font, doc, st, scale, (wrap_w - sb_size).max(64));
    }

    let need_v = visual_rows.len() > approx_vis;
    let vp_w_after_v = pane_total_w - if need_v { sb_size } else { 0 };
    let need_h = !st.wrap && max_line_w > (vp_w_after_v - gutter_w - left_pad - right_pad);
    let ed_h = (avail_ed_h - if need_h { sb_size } else { 0 }).max(row_h);
    let visible_rows = (ed_h / row_h.max(1)).max(1) as usize;
    let need_v = need_v || visual_rows.len() > visible_rows;
    let ed_w = (pane_total_w - if need_v { sb_size } else { 0 }).max(40);
    let editor_rect = Rect::new(0, ed_y, ed_w, ed_h);
    let text_x0 = gutter_w + left_pad;

    EditorGeometry {
        ed_y,
        avail_ed_h,
        sb_size,
        split_div_w,
        pane_total_w,
        preview_pane,
        gutter_w,
        left_pad,
        right_pad,
        visual_rows,
        max_line_w,
        need_v,
        need_h,
        ed_h,
        visible_rows,
        ed_w,
        editor_rect,
        text_x0,
    }
}

/// Recompute editor layout metrics (`visual_rows`, `editor_rect`, etc.) before handling queued
/// input so fast keyboard/mouse events between frames never index stale `FrameLayout` rows.
#[allow(clippy::too_many_arguments)]
pub fn refresh_layout(
    layout: &mut FrameLayout,
    text: &mut TextEngine,
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    ui: &UiState,
    win_w: i32,
    win_h: i32,
    scale: f32,
) {
    let (_ed_asc, row_h) = editor_row_height(ed_font, st, scale);
    let ed_lpx = editor_logical_px(st);
    let code_mode = ui.code_mode || st.super_mode;
    let show_preview = code_mode && ui.md_preview && doc.detected_lang().is_markdown();
    let geom = compute_editor_geometry(
        text,
        ed_font,
        doc,
        st,
        ui,
        win_w,
        win_h,
        scale,
        row_h,
        ed_lpx,
        code_mode,
        show_preview,
    );
    layout.editor_rect = geom.editor_rect;
    layout.preview_rect = geom.preview_pane;
    layout.text_x0 = geom.text_x0;
    layout.gutter_w = geom.gutter_w;
    layout.row_h = row_h;
    layout.visible_rows = geom.visible_rows;
    layout.total_rows = geom.visual_rows.len();
    layout.max_line_w = geom.max_line_w;
    layout.visual_rows = geom.visual_rows;
}

/// Compute layout and render the complete Notepad frame into `surf`.
#[allow(clippy::too_many_arguments)]
pub fn render_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    ed_font: &mut EditorFont,
    doc: &Document,
    st: &NotepadSettings,
    ui: &UiState,
    scale: f32,
    dark: bool,
    accent: (u8, u8, u8),
) -> FrameLayout {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let pal = Palette::current(dark, accent);

    let (ed_asc, row_h) = editor_row_height(ed_font, st, scale);
    let ed_lpx = editor_logical_px(st);
    let bdr_px = s(1).max(1);

    // 1. Menu Bar (23 logical px = 46 physical px at 200%, 1px bottom border)
    let menu_h = s(23);
    let menu_bar_rect = Rect::new(0, 0, w, menu_h);
    surf.fill_rect(0, 0, w, menu_h, pal.menu_bg);
    surf.fill_rect(0, menu_h - bdr_px, w, bdr_px, pal.menu_border);

    let mut menu_rects = [Rect::new(0, 0, 0, 0); 5];
    let mut mx = s(3);
    let pad_x = s(12);
    let menu_text_y = text.optical_baseline_y(0, menu_h - bdr_px, UI_LOGICAL_PX, scale, FontRole::UiRegular);
    for (i, label) in TOP_MENUS.iter().enumerate() {
        let disp = i18n::tr(label);
        let lw = text.measure_width(disp, UI_LOGICAL_PX, scale, FontRole::UiRegular);
        let iw = lw + pad_x * 2;
        let r = Rect::new(mx, 0, iw, menu_h - bdr_px);
        menu_rects[i] = r;
        let is_active = ui.active_menu == Some(i);
        let is_hover = ui.hover == HoverTarget::MenuItem(i);
        if is_active {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.menu_press_bg);
            surf.stroke_rect(r.x, r.y, r.w, r.h, bdr_px, pal.menu_press_bdr);
        } else if is_hover {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.menu_hover_bg);
            surf.stroke_rect(r.x, r.y, r.w, r.h, bdr_px, pal.menu_hover_bdr);
        }
        surf.draw_text(
            text,
            r.x + pad_x,
            menu_text_y,
            r.x + r.w - s(2),
            disp,
            UI_LOGICAL_PX,
            scale,
            FontRole::UiRegular,
            pal.menu_fg,
        );
        mx += iw;
    }

    // 1b. Right-aligned 1-click Plain / Code pill toggle (+ Markdown Preview pill when .md in Code mode)
    let code_mode = ui.code_mode || st.super_mode;
    let doc_lang = doc.detected_lang();
    let active_lang = if code_mode { doc_lang } else { SyntaxLang::PlainText };
    let show_preview = code_mode && ui.md_preview && doc_lang.is_markdown();

    let mut plain_pill_rect = None;
    let mut code_pill_rect = None;
    let mut mode_toggle_rect = None;
    let mut preview_pill_rect = None;

    let pill_lpx = 8.5 * PT_TO_PX;
    let pill_h = s(17).min((menu_h - bdr_px - s(4)).max(s(10)));
    let pill_y = ((menu_h - bdr_px) - pill_h) / 2;
    let pill_rad = pill_h / 2;
    let pill_ty = text.optical_baseline_y(pill_y, pill_h, pill_lpx, scale, FontRole::UiBold);

    let plain_lbl = i18n::tr("Plain");
    let code_lbl = i18n::tr("Code");
    let plain_w = text.measure_width(plain_lbl, pill_lpx, scale, FontRole::UiBold) + s(16);
    let code_w = text.measure_width(code_lbl, pill_lpx, scale, FontRole::UiBold) + s(16);
    let inner_pad = s(2);
    let seg_total_w = plain_w + code_w + inner_pad * 2;
    let mut right_cursor = w - s(8);

    if right_cursor - seg_total_w >= mx + s(8) {
        let cap_x = right_cursor - seg_total_w;
        let cap_r = Rect::new(cap_x, pill_y, seg_total_w, pill_h);
        fill_rounded_rect(surf, cap_r.x, cap_r.y, cap_r.w, cap_r.h, pill_rad, pal.dlg_pill_bg);
        stroke_rounded_rect(surf, cap_r.x, cap_r.y, cap_r.w, cap_r.h, pill_rad, bdr_px, pal.dlg_pill_bdr);

        let inner_h = (pill_h - inner_pad * 2).max(s(6));
        let inner_y = pill_y + inner_pad;
        let inner_rad = inner_h / 2;
        let p_rect = Rect::new(cap_x + inner_pad, inner_y, plain_w, inner_h);
        let c_rect = Rect::new(p_rect.x + plain_w, inner_y, code_w, inner_h);

        let plain_hov = ui.hover == HoverTarget::ModePlain;
        let code_hov = ui.hover == HoverTarget::ModeCode;

        if !code_mode {
            let active_bg = mix_rgb(pal.menu_bg, pal.ed_fg, if dark { 0.14 } else { 0.06 });
            fill_rounded_rect(surf, p_rect.x, p_rect.y, p_rect.w, p_rect.h, inner_rad, active_bg);
            stroke_rounded_rect(surf, p_rect.x, p_rect.y, p_rect.w, p_rect.h, inner_rad, bdr_px, pal.menu_border);
        } else if plain_hov {
            fill_rounded_rect(surf, p_rect.x, p_rect.y, p_rect.w, p_rect.h, inner_rad, pal.menu_hover_bg);
        }

        if code_mode {
            fill_rounded_rect(surf, c_rect.x, c_rect.y, c_rect.w, c_rect.h, inner_rad, pal.accent);
        } else if code_hov {
            fill_rounded_rect(surf, c_rect.x, c_rect.y, c_rect.w, c_rect.h, inner_rad, pal.menu_hover_bg);
            stroke_rounded_rect(surf, c_rect.x, c_rect.y, c_rect.w, c_rect.h, inner_rad, bdr_px, pal.accent);
        }

        let plain_fg = if !code_mode || plain_hov { pal.menu_fg } else { pal.dim };
        let code_fg = if code_mode {
            shell_theme::contrast_ink(pal.accent)
        } else if code_hov || doc.is_explicit_code_file() {
            shell_theme::ensure_visible_on_bg(pal.accent, pal.dlg_pill_bg, 3.5)
        } else {
            pal.dim
        };

        let p_tw = text.measure_width(plain_lbl, pill_lpx, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            p_rect.x + (p_rect.w - p_tw) / 2,
            pill_ty,
            p_rect.x + p_rect.w - s(2),
            plain_lbl,
            pill_lpx,
            scale,
            FontRole::UiBold,
            plain_fg,
        );
        let c_tw = text.measure_width(code_lbl, pill_lpx, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            c_rect.x + (c_rect.w - c_tw) / 2,
            pill_ty,
            c_rect.x + c_rect.w - s(2),
            code_lbl,
            pill_lpx,
            scale,
            FontRole::UiBold,
            code_fg,
        );

        plain_pill_rect = Some(p_rect);
        code_pill_rect = Some(c_rect);
        mode_toggle_rect = Some(cap_r);
        right_cursor = cap_x - s(8);
    } else {
        // Ultra-narrow window fallback: single compact toggle pill so it never collides with Help
        let lbl = if code_mode { code_lbl } else { plain_lbl };
        let cw = text.measure_width(lbl, pill_lpx, scale, FontRole::UiBold) + s(14);
        if right_cursor - cw >= mx + s(4) {
            let cr = Rect::new(right_cursor - cw, pill_y, cw, pill_h);
            let hov = ui.hover == HoverTarget::ModeCompactToggle;
            let bg = if code_mode {
                pal.accent
            } else if hov {
                pal.menu_hover_bg
            } else {
                pal.dlg_pill_bg
            };
            let fg = if code_mode {
                shell_theme::contrast_ink(pal.accent)
            } else {
                pal.menu_fg
            };
            fill_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, pill_rad, bg);
            stroke_rounded_rect(
                surf,
                cr.x,
                cr.y,
                cr.w,
                cr.h,
                pill_rad,
                bdr_px,
                if code_mode || hov { pal.accent } else { pal.dlg_pill_bdr },
            );
            let tw = text.measure_width(lbl, pill_lpx, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                cr.x + (cr.w - tw) / 2,
                pill_ty,
                cr.x + cr.w - s(2),
                lbl,
                pill_lpx,
                scale,
                FontRole::UiBold,
                fg,
            );
            mode_toggle_rect = Some(cr);
            right_cursor = cr.x - s(6);
        }
    }

    if code_mode && doc_lang.is_markdown() {
        let prev_lbl = i18n::tr("Preview");
        let pw = text.measure_width(prev_lbl, pill_lpx, scale, FontRole::UiBold) + s(18);
        if right_cursor - pw >= mx + s(6) {
            let pr = Rect::new(right_cursor - pw, pill_y, pw, pill_h);
            let hov = ui.hover == HoverTarget::PreviewToggle;
            let bg = if ui.md_preview {
                pal.accent
            } else if hov {
                pal.menu_hover_bg
            } else {
                pal.dlg_pill_bg
            };
            let fg = if ui.md_preview {
                shell_theme::contrast_ink(pal.accent)
            } else {
                pal.menu_fg
            };
            fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, pill_rad, bg);
            stroke_rounded_rect(
                surf,
                pr.x,
                pr.y,
                pr.w,
                pr.h,
                pill_rad,
                bdr_px,
                if ui.md_preview || hov { pal.accent } else { pal.dlg_pill_bdr },
            );
            let tw = text.measure_width(prev_lbl, pill_lpx, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                pr.x + (pr.w - tw) / 2,
                pill_ty,
                pr.x + pr.w - s(2),
                prev_lbl,
                pill_lpx,
                scale,
                FontRole::UiBold,
                fg,
            );
            preview_pill_rect = Some(pr);
        }
    }

    // 2. Inline Find / Replace / Go To / Open / Save Path bar (optional)
    let bar_h = match ui.bar_mode {
        BarMode::None => 0,
        BarMode::Find | BarMode::GoTo | BarMode::OpenPath | BarMode::SavePath => s(34),
        BarMode::Replace => s(66),
    };
    let bar_rect = (bar_h > 0).then(|| Rect::new(0, menu_h, w, bar_h));
    let mut bar_primary_rect = None;
    let mut bar_secondary_rect = None;
    let mut bar_buttons = Vec::new();

    if let Some(br) = bar_rect {
        surf.fill_rect(br.x, br.y, br.w, br.h, pal.bar_bg);
        surf.fill_rect(br.x, br.y + br.h - bdr_px, br.w, bdr_px, pal.menu_border);

        let draw_btn = |surf: &mut ShmSurface,
                        text: &mut TextEngine,
                        btns: &mut Vec<(Rect, BarBtn)>,
                        x: i32,
                        y: i32,
                        bw: i32,
                        bh: i32,
                        lbl: &str,
                        btn: BarBtn,
                        checked: Option<bool>| {
            let r = Rect::new(x, y, bw, bh);
            let hov = ui.hover == HoverTarget::BarButton(btn);
            let bg = if checked == Some(true) {
                pal.accent
            } else if hov {
                pal.btn_hover_bg
            } else {
                pal.btn_bg
            };
            let bdr = if hov || checked == Some(true) {
                pal.accent
            } else {
                pal.btn_bdr
            };
            let fg = if checked == Some(true) {
                shell_theme::contrast_ink(pal.accent)
            } else {
                pal.menu_fg
            };
            surf.fill_rect(r.x, r.y, r.w, r.h, bg);
            surf.stroke_rect(r.x, r.y, r.w, r.h, bdr_px, bdr);
            let tw = text.measure_width(lbl, UI_LOGICAL_PX, scale, FontRole::UiRegular);
            let tx = r.x + ((r.w - tw) / 2).max(s(4));
            let ty = text.optical_baseline_y(r.y, r.h, UI_LOGICAL_PX, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                tx,
                ty,
                r.x + r.w - s(2),
                lbl,
                UI_LOGICAL_PX,
                scale,
                FontRole::UiRegular,
                fg,
            );
            btns.push((r, btn));
        };

        let draw_input = |surf: &mut ShmSurface,
                          text: &mut TextEngine,
                          r: Rect,
                          val: &str,
                          focused: bool,
                          selected: bool| {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.inp_bg);
            surf.stroke_rect(
                r.x,
                r.y,
                r.w,
                r.h,
                bdr_px,
                if focused { pal.accent } else { pal.inp_bdr },
            );
            let ty = text.optical_baseline_y(r.y, r.h, UI_LOGICAL_PX, scale, FontRole::UiRegular);
            let sel = focused && selected && !val.is_empty();
            if sel {
                let tw = text.measure_width(val, UI_LOGICAL_PX, scale, FontRole::UiRegular);
                let sw = tw.min(r.w - s(10));
                surf.fill_rect(r.x + s(5), r.y + s(4), sw + s(2), r.h - s(8), pal.sel_bg);
            }
            let drawn = surf.draw_text(
                text,
                r.x + s(6),
                ty,
                r.x + r.w - s(6),
                val,
                UI_LOGICAL_PX,
                scale,
                FontRole::UiRegular,
                if sel { pal.sel_fg } else { pal.ed_fg },
            );
            if focused && ui.caret_visible && !sel {
                let cx = (r.x + s(6) + drawn).min(r.x + r.w - s(4));
                surf.fill_rect(cx, r.y + s(4), s(1).max(1), r.h - s(8), pal.caret);
            }
        };

        let r1_y = br.y + s(5);
        let bh = s(24);
        let lbl_y1 = text.optical_baseline_y(r1_y, bh, UI_LOGICAL_PX, scale, FontRole::UiRegular);

        match ui.bar_mode {
            BarMode::Find | BarMode::Replace => {
                let find_lbl = i18n::tr("Find what:");
                let repl_lbl = i18n::tr("Replace:");
                let next_lbl = i18n::tr("Find Next");
                let prev_lbl = i18n::tr("Previous");
                let case_lbl = i18n::tr("Match case");
                let wrap_lbl = i18n::tr("Wrap around");
                let repl_btn_lbl = i18n::tr("Replace");
                let repl_all_lbl = i18n::tr("Replace All");

                let mut meas = |txt: &str| {
                    text.measure_width(txt, UI_LOGICAL_PX, scale, FontRole::UiRegular)
                };
                let lbl_w = meas(find_lbl).max(if ui.bar_mode == BarMode::Replace {
                    meas(repl_lbl)
                } else {
                    0
                });
                let inp_x = s(88).max(s(10) + lbl_w + s(8));
                let next_w = s(74).max(meas(next_lbl) + s(16));
                let prev_w = s(66).max(meas(prev_lbl) + s(16));
                let case_w = s(84).max(meas(case_lbl) + s(16));
                let wrap_w = s(90).max(meas(wrap_lbl) + s(16));
                let gap = s(6);
                let buttons_w = next_w + prev_w + case_w + wrap_w + gap * 3 + s(8);
                let avail_for_inp = w - inp_x - buttons_w - s(44);
                let inp_w = s(220).min(avail_for_inp.max(s(110)));

                surf.draw_text(
                    text,
                    s(10),
                    lbl_y1,
                    inp_x - s(4),
                    find_lbl,
                    UI_LOGICAL_PX,
                    scale,
                    FontRole::UiRegular,
                    pal.menu_fg,
                );
                let inp1 = Rect::new(inp_x, r1_y, inp_w, bh);
                draw_input(surf, text, inp1, &ui.find_query, ui.focus == InputFocus::BarPrimary, false);
                bar_primary_rect = Some(inp1);

                let mut bx = inp1.x + inp1.w + s(8);
                draw_btn(surf, text, &mut bar_buttons, bx, r1_y, next_w, bh, next_lbl, BarBtn::FindNext, None);
                bx += next_w + gap;
                draw_btn(surf, text, &mut bar_buttons, bx, r1_y, prev_w, bh, prev_lbl, BarBtn::FindPrev, None);
                bx += prev_w + gap;
                draw_btn(
                    surf,
                    text,
                    &mut bar_buttons,
                    bx,
                    r1_y,
                    case_w,
                    bh,
                    case_lbl,
                    BarBtn::ToggleCase,
                    Some(ui.match_case),
                );
                bx += case_w + gap;
                draw_btn(
                    surf,
                    text,
                    &mut bar_buttons,
                    bx,
                    r1_y,
                    wrap_w,
                    bh,
                    wrap_lbl,
                    BarBtn::ToggleWrap,
                    Some(ui.wrap_around),
                );
                bx += wrap_w + s(8);

                if !ui.find_query.is_empty() && bx + s(32) < w - s(38) {
                    let cnt = doc.count_matches(&ui.find_query, ui.match_case);
                    let info = if cnt == 0 {
                        i18n::tr("No matches").to_string()
                    } else if cnt == 1 {
                        "1 match".to_string()
                    } else {
                        format!("{cnt} matches")
                    };
                    surf.draw_text(
                        text,
                        bx,
                        lbl_y1,
                        w - s(38),
                        &info,
                        UI_LOGICAL_PX,
                        scale,
                        FontRole::UiRegular,
                        pal.dim,
                    );
                }
                draw_btn(surf, text, &mut bar_buttons, w - s(32), r1_y, s(24), bh, "×", BarBtn::Close, None);

                if ui.bar_mode == BarMode::Replace {
                    let r2_y = br.y + s(36);
                    let lbl_y2 = text.optical_baseline_y(r2_y, bh, UI_LOGICAL_PX, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        s(10),
                        lbl_y2,
                        inp_x - s(4),
                        repl_lbl,
                        UI_LOGICAL_PX,
                        scale,
                        FontRole::UiRegular,
                        pal.menu_fg,
                    );
                    let inp2 = Rect::new(inp_x, r2_y, inp_w, bh);
                    draw_input(surf, text, inp2, &ui.repl_query, ui.focus == InputFocus::BarSecondary, false);
                    bar_secondary_rect = Some(inp2);

                    let repl_w = s(74).max(text.measure_width(repl_btn_lbl, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(16));
                    let repl_all_w = s(84).max(text.measure_width(repl_all_lbl, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(16));
                    let rx = inp2.x + inp2.w + s(8);
                    draw_btn(surf, text, &mut bar_buttons, rx, r2_y, repl_w, bh, repl_btn_lbl, BarBtn::ReplaceOne, None);
                    draw_btn(
                        surf,
                        text,
                        &mut bar_buttons,
                        rx + repl_w + gap,
                        r2_y,
                        repl_all_w,
                        bh,
                        repl_all_lbl,
                        BarBtn::ReplaceAll,
                        None,
                    );
                }
            }
            BarMode::GoTo => {
                let lbl = i18n::tr("Line number:");
                let btn_lbl = i18n::tr("Go To");
                let lbl_w = text.measure_width(lbl, UI_LOGICAL_PX, scale, FontRole::UiRegular);
                let btn_w = s(66).max(text.measure_width(btn_lbl, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(16));
                let inp_x = s(108).max(s(10) + lbl_w + s(8));
                surf.draw_text(
                    text,
                    s(10),
                    lbl_y1,
                    inp_x - s(4),
                    lbl,
                    UI_LOGICAL_PX,
                    scale,
                    FontRole::UiRegular,
                    pal.menu_fg,
                );
                let inp1 = Rect::new(inp_x, r1_y, s(120), bh);
                draw_input(surf, text, inp1, &ui.goto_input, ui.focus == InputFocus::BarPrimary, ui.goto_prefilled);
                bar_primary_rect = Some(inp1);
                let bx = inp1.x + inp1.w + s(8);
                draw_btn(surf, text, &mut bar_buttons, bx, r1_y, btn_w, bh, btn_lbl, BarBtn::Confirm, None);
                let hint = format!("1 .. {}", doc.lines.len());
                surf.draw_text(
                    text,
                    bx + btn_w + s(10),
                    lbl_y1,
                    w - s(38),
                    &hint,
                    UI_LOGICAL_PX,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
                draw_btn(surf, text, &mut bar_buttons, w - s(32), r1_y, s(24), bh, "×", BarBtn::Close, None);
            }
            BarMode::OpenPath | BarMode::SavePath => {
                let is_save = ui.bar_mode == BarMode::SavePath;
                let lbl = i18n::tr(if is_save { "Save As:" } else { "Open path:" });
                let lbl_w = text.measure_width(lbl, UI_LOGICAL_PX, scale, FontRole::UiRegular);
                let inp_x = s(96).max(s(10) + lbl_w + s(8));
                let ok_lbl = if is_save { t(MsgKey::Save) } else { t(MsgKey::Open) };
                let ok_w = s(72).max(text.measure_width(ok_lbl, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(16));
                let enc_lbl = if is_save {
                    format!("{} v", i18n::tr_dyn(doc.encoding.short_label()))
                } else {
                    String::new()
                };
                let enc_btn_w = if is_save {
                    s(118).max(text.measure_width(&enc_lbl, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(16))
                } else {
                    0
                };
                let enc_slot = if is_save { enc_btn_w + s(8) } else { 0 };
                surf.draw_text(
                    text,
                    s(10),
                    lbl_y1,
                    inp_x - s(4),
                    lbl,
                    UI_LOGICAL_PX,
                    scale,
                    FontRole::UiRegular,
                    pal.menu_fg,
                );
                let inp_w = (w - inp_x - enc_slot - ok_w - s(48)).max(s(100));
                let inp1 = Rect::new(inp_x, r1_y, inp_w, bh);
                draw_input(surf, text, inp1, &ui.path_input, ui.focus == InputFocus::BarPrimary, false);
                bar_primary_rect = Some(inp1);
                let mut next_x = inp1.x + inp1.w + s(8);
                if is_save {
                    draw_btn(
                        surf,
                        text,
                        &mut bar_buttons,
                        next_x,
                        r1_y,
                        enc_btn_w,
                        bh,
                        &enc_lbl,
                        BarBtn::Encoding,
                        None,
                    );
                    next_x += enc_slot;
                }
                draw_btn(surf, text, &mut bar_buttons, next_x, r1_y, ok_w, bh, ok_lbl, BarBtn::Confirm, None);
                draw_btn(surf, text, &mut bar_buttons, w - s(32), r1_y, s(24), bh, "×", BarBtn::Close, None);
            }
            BarMode::None => {}
        }
    }

    // 3. Status bar geometry (22 logical px = 44 physical px at 200%)
    let status_h = if st.statusbar { s(22) } else { 0 };
    let status_rect = (status_h > 0).then(|| Rect::new(0, h - status_h, w, status_h));

    // 4. Editor body geometry + optional Split Markdown Preview + scrollbars
    let geom = compute_editor_geometry(
        text,
        ed_font,
        doc,
        st,
        ui,
        w,
        h,
        scale,
        row_h,
        ed_lpx,
        code_mode,
        show_preview,
    );
    let ed_y = geom.ed_y;
    let avail_ed_h = geom.avail_ed_h;
    let sb_size = geom.sb_size;
    let split_div_w = geom.split_div_w;
    let pane_total_w = geom.pane_total_w;
    let preview_pane = geom.preview_pane;
    let gutter_w = geom.gutter_w;
    let left_pad = geom.left_pad;
    let right_pad = geom.right_pad;
    let visual_rows = geom.visual_rows;
    let max_line_w = geom.max_line_w;
    let need_v = geom.need_v;
    let need_h = geom.need_h;
    let ed_h = geom.ed_h;
    let visible_rows = geom.visible_rows;
    let ed_w = geom.ed_w;
    let editor_rect = geom.editor_rect;
    let text_x0 = geom.text_x0;

    // Fill editor background
    surf.fill_rect(0, ed_y, pane_total_w, avail_ed_h, pal.ed_bg);
    if gutter_w > 0 {
        surf.fill_rect(0, ed_y, gutter_w, ed_h, pal.gutter_bg);
        surf.fill_rect(gutter_w - bdr_px, ed_y, bdr_px, ed_h, pal.guide);
    }

    let (sel_a, sel_b) = doc.sel_range();
    let has_sel = sel_a != sel_b;
    let show_find_hi = matches!(ui.bar_mode, BarMode::Find | BarMode::Replace) && !ui.find_query.is_empty();

    let total_rows = visual_rows.len();
    let start_row = ui.scroll_row.min(total_rows.saturating_sub(1));
    let end_row = (start_row + visible_rows + 1).min(total_rows);
    let clip_right = ed_w;
    let mut tok_buf: Vec<TokenSpan> = Vec::new();
    let mut last_tok_line: Option<usize> = None;
    // Find hits of the line being drawn, limited to its on-screen columns.
    let mut find_buf: Vec<(usize, usize)> = Vec::new();
    let mut find_line: Option<usize> = None;

    for (vis_i, ridx) in (start_row..end_row).enumerate() {
        let vrow = visual_rows[ridx];
        let ry = ed_y + (vis_i as i32) * row_h;
        if ry >= ed_y + ed_h {
            break;
        }
        let draw_h = row_h.min(ed_y + ed_h - ry);
        let line_str = &doc.lines[vrow.line];
        let is_cur_line = vrow.line == doc.cur.line;

        if code_mode && is_cur_line {
            surf.fill_rect(gutter_w, ry, (ed_w - gutter_w).max(0), draw_h, pal.line_bg);
        }

        // Line number in Code Mode (crisp tabular monospace metrics on exact baseline)
        if gutter_w > 0 && vrow.col_start == 0 {
            let num_s = format!("{}", vrow.line + 1);
            let nw = text.measure_width(&num_s, ed_lpx, scale, FontRole::Mono);
            let nx = (gutter_w - s(8) - nw).max(s(2));
            let gcol = if is_cur_line { pal.gutter_cur } else { pal.gutter_fg };
            surf.draw_text(
                text,
                nx,
                ry + ed_asc,
                gutter_w - s(4),
                &num_s,
                ed_lpx,
                scale,
                FontRole::Mono,
                gcol,
            );
        }

        let lr = LineRef::new(doc, vrow.line, ed_lpx, scale);
        let base_col_x = linelayout::col_x(ed_font, &lr, vrow.col_start);
        let x_origin = text_x0 - ui.scroll_x;
        // Lay out only the columns that reach the screen (plus about an em either side for glyph
        // overhang): a multi-megabyte line costs the same as a short one here.
        let slack = (ed_lpx * scale).round() as i32 + 1;
        let lo_x = base_col_x.saturating_add(gutter_w - x_origin - slack);
        let hi_x = base_col_x.saturating_add(clip_right - x_origin + slack);
        let span = linelayout::visible_span(ed_font, &lr, vrow.col_start, vrow.col_end, lo_x, hi_x);
        // Window x of a column; columns outside `span` clamp to its edges, which are off screen.
        let sx = |col: usize| x_origin + (span.x(col) - base_col_x);

        // Indent guides in Code Mode
        if code_mode && vrow.col_start == 0 {
            let leading_spaces = line_str.bytes().take_while(|&c| c == b' ').count();
            if leading_spaces >= 4 {
                let step = 4usize;
                let mut col = span.first().max(step).div_ceil(step) * step;
                while col <= leading_spaces.min(span.last()) {
                    let gx = sx(col);
                    if gx >= gutter_w && gx < clip_right {
                        surf.fill_rect(gx, ry, 1, draw_h, pal.guide);
                    }
                    col += step;
                }
            }
        }

        // Find match soft highlights (behind selection)
        if show_find_hi {
            if find_line != Some(vrow.line) {
                // Gather once per line, from the first visible row to the last visible column:
                // a wrapped line would otherwise rescan from its start for every row.
                let last_row = (ridx..end_row)
                    .take_while(|&r| visual_rows[r].line == vrow.line)
                    .last()
                    .unwrap_or(ridx);
                let line_hi = if last_row == ridx { span.last() } else { visual_rows[last_row].col_end };
                find_buf.clear();
                doc.for_each_match_in_line(vrow.line, &ui.find_query, ui.match_case, |m0, m1| {
                    if m0 >= line_hi {
                        return false;
                    }
                    if m1 > vrow.col_start {
                        find_buf.push((m0, m1));
                    }
                    true
                });
                find_line = Some(vrow.line);
            }
            for &(m0, m1) in &find_buf {
                let c0 = m0.max(vrow.col_start);
                let c1 = m1.min(vrow.col_end);
                if let Some((c0, c1)) = span.clip(c0, c1) {
                    let hx0 = sx(c0).max(gutter_w);
                    let hx1 = sx(c1).min(clip_right);
                    if hx1 > hx0 {
                        surf.fill_rect(hx0, ry, hx1 - hx0, draw_h, pal.find_match_bg);
                    }
                }
            }
        }

        // Compute selection column span on this visual row
        let sel_cols: Option<(usize, usize)> = if has_sel && vrow.line >= sel_a.line && vrow.line <= sel_b.line {
            let sc0 = if vrow.line == sel_a.line {
                sel_a.col.max(vrow.col_start)
            } else {
                vrow.col_start
            };
            let sc1 = if vrow.line == sel_b.line {
                sel_b.col.min(vrow.col_end)
            } else {
                vrow.col_end
            };
            if sc0 < sc1 || (vrow.line < sel_b.line && sc0 == vrow.col_end) {
                Some((sc0, sc1))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((sc0, sc1)) = sel_cols {
            let sx0 = sx(sc0).max(gutter_w);
            let mut sx1 = sx(sc1).min(clip_right);
            // Trailing newline selection bar (classic Notepad shows a small block after EOL)
            if vrow.line < sel_b.line && sc1 == vrow.col_end {
                sx1 = (sx1 + s(6)).min(clip_right);
            }
            if sx1 > sx0 {
                surf.fill_rect(sx0, ry, sx1 - sx0, draw_h, pal.sel_bg);
            }
        }

        // Draw text (with 9-language syntax coloring in Code Mode, and white text over selection)
        if let Some(row_cols) = span.clip(vrow.col_start, vrow.col_end) {
            let baseline = ry + ed_asc;
            let run = |surf: &mut ShmSurface, ed_font: &mut EditorFont, a: usize, b: usize, color| {
                if let Some(cols) = span.clip(a, b) {
                    draw_text_run_with_tabs(
                        surf, ed_font, x_origin, baseline, gutter_w, clip_right, line_str, &span,
                        cols, base_col_x, ed_lpx, scale, color,
                    );
                }
            };
            // Very long lines are drawn plain: tokenizing megabytes per frame is not worth colors
            // nobody can take in on one line.
            if code_mode && active_lang.is_code() && line_str.len() <= LONG_LINE_BYTES {
                if last_tok_line != Some(vrow.line) {
                    tokenize_line_into(line_str, active_lang, &mut tok_buf);
                    last_tok_line = Some(vrow.line);
                }
                let mut cur_c = vrow.col_start;
                for &sp in &tok_buf {
                    let s0 = sp.start.max(vrow.col_start);
                    let s1 = sp.end.min(vrow.col_end);
                    if s0 >= s1 {
                        continue;
                    }
                    if s0 > cur_c {
                        run(surf, ed_font, cur_c, s0, pal.ed_fg);
                    }
                    run(surf, ed_font, s0, s1, pal.token_color(sp.kind));
                    cur_c = s1;
                }
                if cur_c < vrow.col_end {
                    run(surf, ed_font, cur_c, vrow.col_end, pal.ed_fg);
                }
            } else {
                run(surf, ed_font, row_cols.0, row_cols.1, pal.ed_fg);
            }

            // Overdraw selected text cleanly in white (`pal.sel_fg`)
            if let Some((sc0, sc1)) = sel_cols {
                run(surf, ed_font, sc0, sc1, pal.sel_fg);
            }
        }

        // Draw blinking I-beam caret when editor has focus
        if ui.focus == InputFocus::Editor && ui.caret_visible && vrow.line == doc.cur.line {
            let is_last_of_line = visual_rows.get(ridx + 1).is_none_or(|n| n.line != vrow.line);
            if doc.cur.col >= vrow.col_start
                && (doc.cur.col < vrow.col_end || (is_last_of_line && doc.cur.col <= vrow.col_end))
            {
                // A caret outside the laid-out span is off screen.
                if let Some(cx_line) = span.exact_x(doc.cur.col) {
                    let cx = x_origin + (cx_line - base_col_x);
                    let caret_w = s(1).max(1);
                    if cx >= gutter_w && cx < clip_right {
                        surf.fill_rect(cx, ry, caret_w, draw_h, pal.caret);
                    }
                }
            }
        }
    }

    // 5. Editor Scrollbars (17 logical px)
    let mut vscroll_track = None;
    let mut vscroll_thumb = None;
    if need_v {
        let track = Rect::new(ed_w, ed_y, sb_size, ed_h);
        surf.fill_rect(track.x, track.y, track.w, track.h, pal.sb_track);
        let max_scroll = total_rows.saturating_sub(visible_rows).max(1);
        let thumb_h = clamp_len(
            ((visible_rows as f32 / total_rows.max(1) as f32) * track.h as f32).round() as i32,
            s(24),
            track.h,
        );
        let avail_t = (track.h - thumb_h).max(0);
        let ty = track.y + ((ui.scroll_row.min(max_scroll) as f32 / max_scroll as f32) * avail_t as f32).round() as i32;
        let thumb = Rect::new(track.x + s(2), ty, (sb_size - s(4)).max(4), thumb_h);
        let tcol = if ui.hover == HoverTarget::VScrollThumb {
            pal.sb_hover
        } else {
            pal.sb_thumb
        };
        surf.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, tcol);
        vscroll_track = Some(track);
        vscroll_thumb = Some(thumb);
    }

    let mut hscroll_track = None;
    let mut hscroll_thumb = None;
    if need_h {
        let track = Rect::new(0, ed_y + ed_h, ed_w, sb_size);
        surf.fill_rect(track.x, track.y, track.w, track.h, pal.sb_track);
        let view_w = (ed_w - gutter_w - left_pad - right_pad).max(1);
        let content_w = max_line_w.max(view_w + 1);
        let max_scroll = (content_w - view_w).max(1);
        let thumb_w = clamp_len(
            ((view_w as f32 / content_w as f32) * track.w as f32).round() as i32,
            s(24),
            track.w,
        );
        let avail_t = (track.w - thumb_w).max(0);
        let tx = track.x + ((ui.scroll_x.min(max_scroll) as f32 / max_scroll as f32) * avail_t as f32).round() as i32;
        let thumb = Rect::new(tx, track.y + s(2), thumb_w, (sb_size - s(4)).max(4));
        let tcol = if ui.hover == HoverTarget::HScrollThumb {
            pal.sb_hover
        } else {
            pal.sb_thumb
        };
        surf.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, tcol);
        hscroll_track = Some(track);
        hscroll_thumb = Some(thumb);
        if need_v {
            surf.fill_rect(ed_w, ed_y + ed_h, sb_size, sb_size, pal.sb_track);
        }
    }

    // 5b. Split-Pane Rendered Markdown Preview (when .md + Code mode + Preview pill ON)
    let mut preview_scroll_track = None;
    let mut preview_scroll_thumb = None;
    let mut preview_max_scroll = 0;
    if let Some(pr) = preview_pane {
        surf.fill_rect(pane_total_w, ed_y, split_div_w, avail_ed_h, pal.menu_border);
        let mut pscroll = ui.preview_scroll_px;
        let pm = render_markdown_preview(
            surf,
            text,
            &doc.lines,
            pr,
            &mut pscroll,
            st.font_pt,
            st.zoom,
            scale,
            &pal,
            ui.hover == HoverTarget::PreviewScrollThumb,
        );
        preview_scroll_track = pm.scroll_track;
        preview_scroll_thumb = pm.scroll_thumb;
        preview_max_scroll = pm.max_scroll;
    }

    // 6. Status Bar (exact match to npui.py::StatusBar)
    let mut status_cells = Vec::new();
    if let Some(sr) = status_rect {
        surf.fill_rect(sr.x, sr.y, sr.w, sr.h, pal.status_bg);
        surf.fill_rect(sr.x, sr.y, sr.w, bdr_px, pal.status_line);

        let pos_txt = status_position_text(doc.cur);
        let zoom_txt = format!("{}%", st.zoom);
        let eol_txt = if doc.mixed_eol {
            format!("{} mixed", doc.default_eol.display_name())
        } else {
            doc.default_eol.display_name().to_string()
        };
        let enc_txt = i18n::tr_dyn(doc.encoding.short_label()).into_owned();
        let lang_txt = if code_mode {
            i18n::tr_dyn(doc_lang.display_name()).into_owned()
        } else {
            String::new()
        };

        let mut cell_specs: Vec<(&'static str, String, i32)> = vec![
            (
                "enc",
                enc_txt.clone(),
                s(120).max(text.measure_width(&enc_txt, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(24)),
            ),
            (
                "eol",
                eol_txt.clone(),
                s(120).max(text.measure_width(&eol_txt, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(24)),
            ),
            ("zoom", zoom_txt.clone(), s(50)),
            (
                "pos",
                pos_txt.clone(),
                s(150).max(text.measure_width(&pos_txt, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(24)),
            ),
        ];
        if !lang_txt.is_empty() {
            let lw = s(110).max(text.measure_width(&lang_txt, UI_LOGICAL_PX, scale, FontRole::UiRegular) + s(24));
            cell_specs.push(("lang", lang_txt, lw));
        }

        let mut cx = w - s(16);
        let st_ty = text.optical_baseline_y(sr.y, sr.h, UI_LOGICAL_PX, scale, FontRole::UiRegular);
        for (key, txt, cw) in cell_specs {
            cx -= cw;
            let cr = Rect::new(cx, sr.y, cw, sr.h);
            surf.fill_rect(cr.x, sr.y + s(3), bdr_px, sr.h - s(6), pal.status_line);
            surf.draw_text(
                text,
                cr.x + s(7),
                st_ty,
                cr.x + cr.w - s(2),
                &txt,
                UI_LOGICAL_PX,
                scale,
                FontRole::UiRegular,
                pal.status_fg,
            );
            status_cells.push((cr, key));
        }

        if let Some(ref notice) = ui.status_notice {
            let max_x = cx - s(12);
            if max_x > s(24) {
                surf.draw_text(
                    text,
                    s(10),
                    st_ty,
                    max_x,
                    notice,
                    UI_LOGICAL_PX,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
            }
        }
    }

    FrameLayout {
        menu_rects,
        menu_bar_rect,
        plain_pill_rect,
        code_pill_rect,
        mode_toggle_rect,
        preview_pill_rect,
        bar_primary_rect,
        bar_secondary_rect,
        bar_buttons,
        editor_rect,
        preview_rect: preview_pane,
        preview_scroll_track,
        preview_scroll_thumb,
        preview_max_scroll,
        text_x0,
        gutter_w,
        row_h,
        visible_rows,
        total_rows,
        max_line_w,
        vscroll_track,
        vscroll_thumb,
        hscroll_track,
        hscroll_thumb,
        status_cells,
        visual_rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(line: usize, col_start: usize, col_end: usize) -> VisualRow {
        VisualRow { line, col_start, col_end }
    }

    /// A newline-free multi-megabyte file used to lay out every character of the line on every
    /// frame (x per char, plus a cloned glyph bitmap per char while drawing) and ran the editor
    /// out of memory. Layout now follows the viewport; the per-line index stays a fraction of
    /// the text.
    #[test]
    fn multi_megabyte_single_line_renders_and_navigates_within_bounds() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let Some(mut ed_font) = EditorFont::new(None, "Regular", text.mode()) else {
            return;
        };
        let n = 8 * 1024 * 1024;
        let body = format!("{}Київ\t{}", "A".repeat(n / 2), "A".repeat(n / 2));
        let total = n + 5;
        let mut doc = Document::from_str(&body, None);
        let scale = 2.0;
        for wrap in [false, true] {
            let st = NotepadSettings { wrap, statusbar: true, ..Default::default() };
            let mut ui = UiState {
                bar_mode: BarMode::Find,
                find_query: "київ".into(),
                ..Default::default()
            };
            let mut surf = ShmSurface::new_offscreen(3200, 1800);
            let mut layout =
                render_frame(&mut surf, &mut text, &mut ed_font, &doc, &st, &ui, scale, false, (0, 120, 215));
            for target in [Pos::new(0, total), Pos::new(0, n / 2 + 2), Pos::new(0, 0)] {
                doc.set_cursor(target, false);
                ensure_caret_visible(&mut ed_font, &doc, &st, &mut ui, &layout, scale);
                layout =
                    render_frame(&mut surf, &mut text, &mut ed_font, &doc, &st, &ui, scale, false, (0, 120, 215));
                let (x, y) = pos_to_xy(&mut ed_font, &doc, &st, &ui, &layout, scale, target);
                assert!(x >= layout.text_x0 && x < layout.editor_rect.w, "caret off screen: {x} ({wrap})");
                let back = hit_test_editor(&mut ed_font, &doc, &st, &ui, &layout, scale, (x, y + 2));
                assert_eq!(back, target, "wrap={wrap}");
            }
            if wrap {
                assert!(layout.total_rows > 1000);
                assert!(layout.visual_rows.iter().all(|r| r.line == 0));
            } else {
                assert_eq!(layout.total_rows, 1);
                assert!(layout.max_line_w > 0);
            }
            let (lines, cps, rows) = ed_font.line_cache.footprint();
            assert_eq!(lines, 1);
            assert!(cps <= total / linelayout::CHECKPOINT_STRIDE + 1, "{cps}");
            assert!(rows <= 2 * layout.total_rows, "{rows}");
        }
        assert_eq!(doc.lines, vec![body]);
    }

    /// Scrollbar thumbs used `.clamp(s(24), track.h)`, which panics once the track is shorter
    /// than the minimum thumb (tiny window, Find bar open, 10 % zoom).
    #[test]
    fn render_frame_never_panics_on_tiny_windows() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let Some(mut ed_font) = EditorFont::new(None, "Regular", text.mode()) else {
            return;
        };
        let long = "слово ".repeat(400);
        let content = (0..300).map(|i| format!("{i} {long}")).collect::<Vec<_>>().join("\n");
        let doc = Document::from_str(&content, None);
        let empty = Document::from_str("", None);
        let ui = UiState {
            scroll_row: 10_000,
            scroll_x: 1_000_000,
            ..Default::default()
        };
        for (w, h) in [(1, 1), (40, 30), (320, 240), (320, 60), (90, 2160)] {
            for wrap in [false, true] {
                for zoom in [10, 100, 500] {
                    let st = NotepadSettings { wrap, zoom, super_mode: true, ..Default::default() };
                    for scale in [1.0, 2.0] {
                        for d in [&doc, &empty] {
                            let mut surf = ShmSurface::new_offscreen(w, h);
                            let l = render_frame(&mut surf, &mut text, &mut ed_font, d, &st, &ui, scale, true, (0, 120, 215));
                            for t in [l.vscroll_thumb, l.hscroll_thumb].into_iter().flatten() {
                                assert!(t.w >= 0 && t.h >= 0, "{w}x{h}: {t:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn caret_scroll_x_never_goes_negative_after_end_then_home() {
        // End on a long line scrolled far right, then Home (caret x = 0):
        // the old `saturating_sub` left scroll_x at -32 and a gap before column 1.
        assert_eq!(caret_scroll_x(0, 6104, 1960, 2.0), 0);
        assert_eq!(caret_scroll_x(10, 6104, 1960, 2.0), 0);
        assert_eq!(caret_scroll_x(5000, 6104, 1960, 2.0), 5000 - 32);
        // Caret already visible: no change; stale negative input is repaired.
        assert_eq!(caret_scroll_x(500, 100, 1960, 2.0), 100);
        assert_eq!(caret_scroll_x(10, -32, 1960, 2.0), 0);
        // Caret past the right edge scrolls just enough.
        assert_eq!(caret_scroll_x(3000, 0, 1960, 2.0), 3000 - 1960 + 48);
    }

    #[test]
    fn goto_field_accepts_digits_only_other_fields_take_everything() {
        assert_eq!(bar_input_filter(BarMode::GoTo, "a4x2-"), "42");
        assert_eq!(bar_input_filter(BarMode::GoTo, "Ї"), "");
        assert_eq!(bar_input_filter(BarMode::Find, "a4 Ї-"), "a4 Ї-");
        assert_eq!(bar_input_filter(BarMode::Replace, "x y"), "x y");
        assert_eq!(bar_input_filter(BarMode::SavePath, "/tmp/a b.txt"), "/tmp/a b.txt");
    }

    #[test]
    fn row_caret_end_stays_on_its_own_wrapped_row() {
        // One logical line wrapped into three rows + a short second line.
        let rows = [row(0, 0, 5), row(0, 5, 84), row(0, 84, 110), row(1, 0, 4)];
        assert_eq!(row_caret_end(&rows, 0), 4);
        assert_eq!(row_caret_end(&rows, 1), 83);
        assert_eq!(row_caret_end(&rows, 2), 110); // last row of its line
        assert_eq!(row_caret_end(&rows, 3), 4);
        assert_eq!(row_caret_end(&rows, 9), 0);
        // The column End / Up / Down put the caret at maps back to the same
        // row, so End is idempotent and Up can always leave a row.
        for idx in 0..rows.len() {
            let p = Pos::new(rows[idx].line, row_caret_end(&rows, idx));
            assert_eq!(visual_row_of(&rows, p), idx, "row {idx}");
        }
        // A one-column wrapped row keeps its only column.
        let narrow = [row(0, 0, 1), row(0, 1, 2)];
        assert_eq!(row_caret_end(&narrow, 0), 0);
        assert_eq!(visual_row_of(&narrow, Pos::new(0, 0)), 0);
    }

    #[test]
    fn cozy_warm_and_pastel_modern_colors_propagate_cleanly() {
        use nfua_common_rs::i18n::{t_for, MsgKey};
        use nfua_common_rs::themes_gallery::find_theme;

        for id in ["warm-cream", "latte-linen", "sakura-pastel", "sky-pastel"] {
            let preset = find_theme(id).expect(id);
            let acc = shell_theme::hex_to_rgb(preset.accent_hex).unwrap();
            let overrides = preset.modern_colors_map();
            let pal = Palette::with_modern_overrides(false, acc, UiStyle::Modern, &overrides);
            assert_eq!(pal.ed_bg, preset.card_bg, "{id}: editor bg");
            assert_eq!(pal.bar_bg, preset.surface_bg, "{id}: bar bg");
            assert_eq!(pal.status_bg, preset.surface_bg, "{id}: status bg");
            assert_eq!(pal.dlg_bg, preset.surface_bg, "{id}: dialog bg");
            assert_eq!(pal.dlg_card_bg, preset.card_bg, "{id}: dialog card");
            assert_eq!(pal.ed_fg, preset.text_fg, "{id}: editor fg");
            assert_eq!(pal.dim, preset.muted_fg, "{id}: muted fg");
            assert!(
                shell_theme::contrast_ratio_rgb(pal.ed_fg, pal.ed_bg) >= 4.5,
                "{id}: text contrast"
            );
            assert!(
                shell_theme::contrast_ratio_rgb(pal.accent, pal.ed_bg) >= 3.5,
                "{id}: accent contrast"
            );

            // Classic Sharp ignores modern_colors and keeps crisp classic Light.
            let classic = Palette::with_modern_overrides(false, acc, UiStyle::Classic, &overrides);
            assert_eq!(classic.ed_bg, (255, 255, 255));
            assert_eq!(classic.bar_bg, (240, 240, 240));

            // Pinned Dark ignores light Cozy/Pastel surface overrides.
            let pinned_dark = Palette::with_modern_overrides(true, acc, UiStyle::Modern, &overrides);
            assert_eq!(pinned_dark.ed_bg, (30, 30, 30));
        }

        for id in ["amber-dusk", "nordic-slate"] {
            let preset = find_theme(id).expect(id);
            let acc = shell_theme::hex_to_rgb(preset.accent_hex).unwrap();
            let overrides = preset.modern_colors_map();
            let pal = Palette::with_modern_overrides(true, acc, UiStyle::Modern, &overrides);
            assert_eq!(pal.ed_bg, preset.card_bg, "{id}: dark editor bg");
            assert_eq!(pal.bar_bg, preset.surface_bg, "{id}: dark bar bg");
            assert_eq!(pal.ed_fg, preset.text_fg, "{id}: dark text fg");

            let pinned_light = Palette::with_modern_overrides(false, acc, UiStyle::Modern, &overrides);
            assert_eq!(pinned_light.ed_bg, (255, 255, 255));
        }

        assert_eq!(t_for("en", MsgKey::Ok), "OK");
        assert_eq!(t_for("en", MsgKey::Cancel), "Cancel");
        assert_eq!(t_for("en", MsgKey::Save), "Save");
        assert_eq!(t_for("en", MsgKey::Open), "Open");
        assert_eq!(t_for("en", MsgKey::Dark), "Dark");
        assert_eq!(t_for("en", MsgKey::Light), "Light");
        assert_ne!(t_for("uk", MsgKey::Save), "Save");
    }

    #[test]
    fn gutter_caret_math_and_roundtrip_hit_testing() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let Some(mut ed_font) = EditorFont::new(None, "Regular", text.mode()) else {
            return;
        };
        let body = "fn alpha() {\n    let value = 42;\n    println!(\"hello\");\n}\n".repeat(4);
        let doc = Document::from_str(&body, Some(std::path::PathBuf::from("demo.rs")));
        let st = NotepadSettings::default();
        let mut surf = ShmSurface::new_offscreen(1600, 1000);

        let ui_plain = UiState { code_mode: false, ..Default::default() };
        let l_plain = render_frame(&mut surf, &mut text, &mut ed_font, &doc, &st, &ui_plain, 2.0, true, (0, 120, 215));
        assert_eq!(l_plain.gutter_w, 0);

        let ui_code = UiState { code_mode: true, ..Default::default() };
        let l_code = render_frame(&mut surf, &mut text, &mut ed_font, &doc, &st, &ui_code, 2.0, true, (0, 120, 215));
        assert!(l_code.gutter_w > 0, "Code mode must allocate line-number gutter");
        assert!(l_code.text_x0 > l_code.gutter_w);

        for pos in [
            Pos::new(0, 0),
            Pos::new(0, 5),
            Pos::new(1, 8),
            Pos::new(10, 12),
        ] {
            let (px_plain, py_plain) = pos_to_xy(&mut ed_font, &doc, &st, &ui_plain, &l_plain, 2.0, pos);
            let (px_code, py_code) = pos_to_xy(&mut ed_font, &doc, &st, &ui_code, &l_code, 2.0, pos);
            assert_eq!(px_code - px_plain, l_code.text_x0 - l_plain.text_x0, "caret shift equals gutter+pad diff for {pos:?}");
            assert_eq!(py_code, py_plain);
            let hit_code = hit_test_editor(
                &mut ed_font,
                &doc,
                &st,
                &ui_code,
                &l_code,
                2.0,
                (px_code, py_code + l_code.row_h / 2),
            );
            assert_eq!(hit_code, pos, "exact round-trip hit test in Code mode for {pos:?}");
        }

        // Clicking inside gutter while horizontally scrolled still hits start of line cleanly
        let ui_scrolled = UiState {
            code_mode: true,
            scroll_x: 120,
            ..Default::default()
        };
        let l_scr = render_frame(&mut surf, &mut text, &mut ed_font, &doc, &st, &ui_scrolled, 2.0, true, (0, 120, 215));
        let (_, py_line2) = pos_to_xy(&mut ed_font, &doc, &st, &ui_scrolled, &l_scr, 2.0, Pos::new(1, 0));
        let hit_gutter = hit_test_editor(
            &mut ed_font,
            &doc,
            &st,
            &ui_scrolled,
            &l_scr,
            2.0,
            (l_scr.gutter_w / 2, py_line2 + l_scr.row_h / 2),
        );
        assert_eq!(hit_gutter, Pos::new(1, 0));
    }

    #[test]
    fn toggle_pills_and_markdown_split_preview_layout() {
        let _guard = crate::tests::LocaleTestGuard::set("en");
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let Some(mut ed_font) = EditorFont::new(None, "Regular", text.mode()) else {
            return;
        };
        let md_doc = Document::from_str(
            "# Heading\n\nText with **bold** and `code`.\n\n- item 1\n---\n",
            Some(std::path::PathBuf::from("README.md")),
        );
        let st = NotepadSettings::default();
        let mut surf = ShmSurface::new_offscreen(1800, 1100);

        // Plain default on .md: Plain|Code pill present, no Preview pill, no split preview, no gutter
        let ui_plain = UiState::default();
        let l_plain = render_frame(&mut surf, &mut text, &mut ed_font, &md_doc, &st, &ui_plain, 2.0, false, (0, 120, 215));
        assert!(l_plain.plain_pill_rect.is_some());
        assert!(l_plain.code_pill_rect.is_some());
        assert!(l_plain.preview_pill_rect.is_none());
        assert!(l_plain.preview_rect.is_none());
        assert_eq!(l_plain.gutter_w, 0);
        let help_r = l_plain.menu_rects[4];
        let plain_r = l_plain.plain_pill_rect.unwrap();
        assert!(plain_r.x >= help_r.x + help_r.w, "toggle pill must never overlap Help");

        // Code mode on .md: Preview pill appears; preview pane stays hidden until toggled ON
        let ui_code = UiState { code_mode: true, md_preview: false, ..Default::default() };
        let l_code = render_frame(&mut surf, &mut text, &mut ed_font, &md_doc, &st, &ui_code, 2.0, false, (0, 120, 215));
        let prev_pill = l_code.preview_pill_rect.expect("Preview pill in Code mode on .md");
        assert!(prev_pill.x >= help_r.x + help_r.w && prev_pill.x + prev_pill.w <= plain_r.x);
        assert!(l_code.preview_rect.is_none());

        // Code mode + md_preview ON: split pane places editor on left, preview on right
        let ui_prev = UiState { code_mode: true, md_preview: true, ..Default::default() };
        let l_prev = render_frame(&mut surf, &mut text, &mut ed_font, &md_doc, &st, &ui_prev, 2.0, true, (0, 120, 215));
        let pr = l_prev.preview_rect.expect("split preview pane must exist");
        assert!(pr.x >= l_prev.editor_rect.x + l_prev.editor_rect.w);
        assert!(pr.w > 200 && pr.h > 200);

        // Ultra-narrow window never panics even with Code + Preview ON
        let mut tiny = ShmSurface::new_offscreen(120, 90);
        let l_tiny = render_frame(&mut tiny, &mut text, &mut ed_font, &md_doc, &st, &ui_prev, 1.0, true, (0, 120, 215));
        assert!(l_tiny.menu_bar_rect.w == 120);
    }

    #[test]
    fn uk_i18n_inline_bars_and_menubar_have_no_overlap() {
        let _guard = crate::tests::LocaleTestGuard::set("uk");
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let Some(mut ed_font) = EditorFont::new(None, "Regular", text.mode()) else {
            return;
        };
        let md_doc = Document::from_str(
            "# Heading\nalpha beta\n",
            Some(std::path::PathBuf::from("README.md")),
        );
        let st = NotepadSettings::default();
        let mut surf = ShmSurface::new_offscreen(1900, 1100);

        for mode in [
            BarMode::Find,
            BarMode::Replace,
            BarMode::GoTo,
            BarMode::OpenPath,
            BarMode::SavePath,
        ] {
            let ui = UiState {
                bar_mode: mode,
                code_mode: true,
                find_query: "alpha".to_string(),
                goto_input: "1".to_string(),
                path_input: "/tmp/test.txt".to_string(),
                ..Default::default()
            };
            let lay = render_frame(
                &mut surf,
                &mut text,
                &mut ed_font,
                &md_doc,
                &st,
                &ui,
                2.0,
                true,
                (0, 120, 215),
            );
            let help_r = lay.menu_rects[4];
            if let Some(prev) = lay.preview_pill_rect {
                assert!(
                    prev.x >= help_r.x + help_r.w,
                    "{mode:?}: Preview pill overlaps Help menu"
                );
            }
            if let Some(inp1) = lay.bar_primary_rect {
                for &(br, btn) in &lay.bar_buttons {
                    let overlap = inp1.x < br.x + br.w
                        && inp1.x + inp1.w > br.x
                        && inp1.y < br.y + br.h
                        && inp1.y + inp1.h > br.y;
                    assert!(!overlap, "{mode:?}: button {btn:?} overlaps primary input");
                }
            }
        }
    }
}
