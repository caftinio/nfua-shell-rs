//! Modern Code C (Soft Fluent) UI renderer and interactive state for `nfua-calc-rs`,
//! built on `nfua_common_rs::modern_ui` across Dark + Light themes at 100-200% HiDPI.

use std::time::{Duration, Instant};

use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;

use crate::bigmath::{fmt_number, fmt_sci_number, BigRat, DIVIDE_SIGN, MAX_DIGITS, MINUS_SIGN, TIMES_SIGN};
use crate::engine::{
    category_units, currency_name, currency_symbol, fmt_base, to_unsigned, ConverterState,
    CurrencyState, ProgrammerCalc, ScientificCalc, StandardCalc, BASE_ORDER, CATEGORIES,
    TRIG_BASES, WORD_ORDER,
};
use crate::icons::{draw_circle_outline, draw_icon, fill_circle};
use crate::settings::CalcSettings;

type KeyCell<'a> = (&'a str, &'a str, Option<&'a str>, BtnKind, f32);
type ProgToolItem<'a> = (&'a str, String, Option<&'a str>, i32, bool, bool);

// ===========================================================================
// Palette (NFUA OS Code C — Soft Fluent via `ModernTokens`)
// ===========================================================================

#[derive(Clone, Copy)]
pub struct Palette {
    pub tok: ModernTokens,
    pub num_hover: (u8, u8, u8),
    pub num_press: (u8, u8, u8),
    pub op_hover: (u8, u8, u8),
    pub op_press: (u8, u8, u8),
    pub eq_hover: (u8, u8, u8),
    pub eq_press: (u8, u8, u8),
    pub flat_press: (u8, u8, u8),
    pub disabled: (u8, u8, u8),
    pub key_disabled_bg: (u8, u8, u8),
    pub accent_light: (u8, u8, u8),
    pub track: (u8, u8, u8),
    pub danger_soft: (u8, u8, u8),
}

impl Palette {
    pub fn from_tokens(tok: ModernTokens) -> Self {
        let accent_text_seed = if tok.is_light {
            mix_rgb(tok.accent, (0, 0, 0), 0.12)
        } else {
            mix_rgb(tok.accent, (255, 255, 255), 0.18)
        };
        let mut accent_light = theme::ensure_visible_on_bg(accent_text_seed, tok.accent_soft, 4.5);
        if theme::contrast_ratio_rgb(accent_light, tok.card) < 4.5 {
            accent_light = theme::ensure_visible_on_bg(accent_light, tok.card, 4.5);
        }
        let ink_is_white = tok.accent_ink.0 > 128;
        let eq_hover_cand = mix_rgb(
            tok.accent,
            (255, 255, 255),
            if tok.is_light { 0.12 } else { 0.14 },
        );
        let eq_hover = if theme::contrast_ratio_rgb(tok.accent_ink, eq_hover_cand) >= 3.5 {
            eq_hover_cand
        } else {
            mix_rgb(
                tok.accent,
                if ink_is_white { (0, 0, 0) } else { (255, 255, 255) },
                0.10,
            )
        };
        let eq_press_cand = mix_rgb(
            tok.accent,
            (0, 0, 0),
            if tok.is_light { 0.14 } else { 0.18 },
        );
        let eq_press = if theme::contrast_ratio_rgb(tok.accent_ink, eq_press_cand) >= 3.5 {
            eq_press_cand
        } else {
            mix_rgb(
                tok.accent,
                if ink_is_white { (0, 0, 0) } else { (255, 255, 255) },
                0.10,
            )
        };
        if tok.is_light {
            Self {
                tok,
                num_hover: mix_rgb(tok.key_num, tok.hover, 0.85),
                num_press: mix_rgb(tok.key_num, tok.border_strong, 0.50),
                op_hover: mix_rgb(tok.key_op, tok.border, 0.65),
                op_press: mix_rgb(tok.key_op, tok.border_strong, 0.55),
                eq_hover,
                eq_press,
                flat_press: mix_rgb(tok.hover, tok.border_strong, 0.45),
                disabled: mix_rgb(tok.muted, tok.canvas, 0.45),
                key_disabled_bg: mix_rgb(tok.key_op, tok.canvas, 0.50),
                accent_light,
                track: tok.sidebar,
                danger_soft: mix_rgb(tok.card, tok.danger, 0.12),
            }
        } else {
            Self {
                tok,
                num_hover: tok.hover,
                num_press: mix_rgb(tok.hover, tok.card, 0.48),
                op_hover: mix_rgb(tok.key_op, tok.hover, 0.82),
                op_press: mix_rgb(tok.key_op, tok.canvas, 0.35),
                eq_hover,
                eq_press,
                flat_press: mix_rgb(tok.hover, tok.border_strong, 0.35),
                disabled: mix_rgb(tok.muted, tok.canvas, 0.48),
                key_disabled_bg: mix_rgb(tok.key_op, tok.canvas, 0.45),
                accent_light,
                track: tok.sidebar,
                danger_soft: mix_rgb(tok.card, tok.danger, 0.20),
            }
        }
    }

    pub fn for_mode_accent(dark: bool, accent: &str) -> Self {
        Self::from_tokens(ModernTokens::from_mode_accent(!dark, accent))
    }
}

// ===========================================================================
// Interactive regions & overlay state
// ===========================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HitAction {
    // Header
    MenuOpen,
    MenuClose,
    ToggleCompact,
    ToggleTheme,
    ToggleOverlayHistory,
    OpenProgLayouts,
    // Page keys
    Key(String),
    // Programmer specific
    SelectBase(String),
    ToggleBit(u32),
    SetShift(String),
    SetProgLayout(String),
    // Converter / Currency
    OpenUnitPicker(usize),
    PickUnit(usize, String),
    OpenCurPicker(usize),
    PickCur(usize, String),
    SwapValues,
    // Side panel
    SetDockTab(String),
    HistoryPick(usize),
    MemRecall(usize),
    MemMini(usize, String), // "mc" | "mplus" | "mminus"
    ClearSidePanel,
    // Nav
    NavMode(String),
    NavConv(String),
    SetTheme(String), // "auto" | "light" | "dark"
    NavAbout,
    // Context menu
    CtxCopy,
    CtxPaste,
    CtxAbout,
    // Overlay dismissal
    CloseOverlay,
    CloseAbout,
    // Passive popup body (absorb click so backdrop doesn't dismiss)
    PopupBody,
}

#[derive(Clone, Debug)]
pub struct HitRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub action: HitAction,
    pub enabled: bool,
    pub key_id: Option<String>,
}

impl HitRect {
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PopupKind {
    None,
    SciTrig,
    SciFunc,
    ProgBitwise,
    ProgBitshift,
    ProgLayouts,
    ConvUnits(usize),
    CurPicker(usize),
    ContextMenu(i32, i32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CalcScrollTarget {
    Side,
    Nav,
    Popup,
}

pub struct AppState {
    pub mode: String, // "standard" | "scientific" | "programmer" | "converter" | "currency"
    pub theme_pref: String, // "auto" | "light" | "dark"
    pub dark: bool,
    pub accent: String,
    pub compact: bool,
    pub std_calc: StandardCalc,
    pub sci_calc: ScientificCalc,
    pub prog_calc: ProgrammerCalc,
    pub conv: ConverterState,
    pub cur: CurrencyState,
    pub sci_second: bool,
    pub trig_second: bool,
    pub trig_hyp: bool,
    pub prog_pad_index: usize, // 0 = keypad, 1 = bits
    pub prog_layout_pref: String,
    pub prog_cur_layout: String,
    pub dock_tab: String, // "history" | "memory"
    pub overlay_panel: Option<String>, // Some("history") | Some("memory")
    pub nav_open: bool,
    pub about_open: bool,
    pub popup: PopupKind,
    pub cur_search: String,
    pub nav_scroll: i32,
    pub side_scroll: i32,
    pub popup_scroll: i32,
    pub sb_side: Option<VScrollbar>,
    pub sb_nav: Option<VScrollbar>,
    pub sb_popup: Option<VScrollbar>,
    pub sb_drag: Option<(CalcScrollTarget, i32)>,
    pub mouse_pos: (i32, i32),
    pub pressed_key: Option<String>,
    pub flash_key: Option<(String, Instant)>,
    pub last_display_rect: (i32, i32, i32, i32),
    pub last_popup_anchor: (i32, i32, i32, i32),
    pub clip_has_content: bool,
}

pub fn category_label(cat: &str) -> &'static str {
    match cat {
        "Volume" => i18n::tr("Volume (measurement)"),
        "Length" => i18n::tr("Length"),
        "Weight and mass" => i18n::tr("Weight and mass"),
        "Temperature" => i18n::tr("Temperature"),
        "Energy" => i18n::tr("Energy"),
        "Area" => i18n::tr("Area"),
        "Speed" => i18n::tr("Speed"),
        "Time" => i18n::tr("Time"),
        "Power" => i18n::tr("Power (physics)"),
        "Data" => i18n::tr("Data"),
        "Pressure" => i18n::tr("Pressure"),
        "Angle" => i18n::tr("Angle"),
        _ => i18n::tr("Converter"),
    }
}

impl AppState {
    pub fn from_settings(st: &CalcSettings, dark: bool) -> Self {
        let mut std_calc = StandardCalc::new();
        let mut sci_calc = ScientificCalc::new();
        sci_calc.angle = st.sci_angle.clone();
        let mut prog_calc = ProgrammerCalc::new();
        prog_calc.set_word(&st.prog_word);
        prog_calc.set_base(&st.prog_base);
        prog_calc.shift_mode = st.prog_shift.clone();
        let mut conv = ConverterState::new(&st.category);
        for (cat, (a, b)) in &st.units {
            let names: Vec<&str> = category_units(cat).into_iter().map(|(n, _)| n).collect();
            if names.contains(&a.as_str()) && names.contains(&b.as_str()) {
                conv.units.insert(cat.clone(), (a.clone(), b.clone()));
            }
        }
        let mut cur = CurrencyState::new();
        cur.src = st.cur_from.clone();
        cur.dst = st.cur_to.clone();
        if let Some(rec) = crate::engine::load_rates_cache(&crate::settings::rates_cache_file()) {
            cur.set_rates(Some(rec));
        }
        let _ = &mut std_calc;
        let cur_layout = if st.prog_layout == "auto" {
            "narrow".to_string()
        } else {
            st.prog_layout.clone()
        };
        Self {
            mode: st.mode.clone(),
            theme_pref: st.theme.clone(),
            dark,
            accent: theme::current_theme().accent,
            compact: false,
            std_calc,
            sci_calc,
            prog_calc,
            conv,
            cur,
            sci_second: false,
            trig_second: false,
            trig_hyp: false,
            prog_pad_index: 0,
            prog_layout_pref: st.prog_layout.clone(),
            prog_cur_layout: cur_layout,
            dock_tab: st.dock_tab.clone(),
            overlay_panel: None,
            nav_open: false,
            about_open: false,
            popup: PopupKind::None,
            cur_search: String::new(),
            nav_scroll: 0,
            side_scroll: 0,
            popup_scroll: 0,
            sb_side: None,
            sb_nav: None,
            sb_popup: None,
            sb_drag: None,
            mouse_pos: (-100, -100),
            pressed_key: None,
            flash_key: None,
            last_display_rect: (0, 0, 0, 0),
            last_popup_anchor: (0, 0, 0, 0),
            clip_has_content: false,
        }
    }

    pub fn sync_to_settings(&self, st: &mut CalcSettings) {
        st.mode = self.mode.clone();
        st.theme = self.theme_pref.clone();
        st.category = self.conv.category.clone();
        st.units = self.conv.units.clone();
        st.prog_word = self.prog_calc.word.clone();
        st.prog_base = self.prog_calc.base.clone();
        st.prog_shift = self.prog_calc.shift_mode.clone();
        st.prog_layout = self.prog_layout_pref.clone();
        st.sci_angle = self.sci_calc.angle.clone();
        st.cur_from = self.cur.src.clone();
        st.cur_to = self.cur.dst.clone();
        st.dock_tab = self.dock_tab.clone();
    }

    pub fn title(&self) -> &str {
        match self.mode.as_str() {
            "standard" => i18n::tr("Standard"),
            "scientific" => i18n::tr("Scientific"),
            "programmer" => i18n::tr("Programmer"),
            "currency" => i18n::tr("Currency"),
            "converter" => category_label(&self.conv.category),
            _ => i18n::tr("Standard"),
        }
    }

    pub fn has_history(&self) -> bool {
        matches!(self.mode.as_str(), "standard" | "scientific")
    }

    pub fn min_size_logical(&self) -> (i32, i32) {
        if self.compact {
            return (240, 320);
        }
        match self.mode.as_str() {
            "scientific" => (340, 620),
            "currency" => (320, 560),
            "programmer" => {
                let lay = if self.prog_layout_pref == "auto" {
                    "narrow"
                } else {
                    self.prog_layout_pref.as_str()
                };
                let w = match lay {
                    "wide" => 560,
                    "bits" => 960,
                    _ => 340,
                };
                (w, 520)
            }
            _ => (320, 500),
        }
    }

    pub fn dock_width(&self, win_w: i32, scale: f32) -> i32 {
        let min_d = px(260.0, scale);
        let max_d = px(380.0, scale);
        ((win_w as f32) * 0.32).round().clamp(min_d as f32, max_d as f32) as i32
    }

    pub fn is_docked(&self, win_w: i32, scale: f32) -> bool {
        if self.compact || !matches!(self.mode.as_str(), "standard" | "scientific" | "programmer") {
            return false;
        }
        let (min_w_l, _) = self.min_size_logical();
        let min_w = px(min_w_l as f32, scale);
        let dw = self.dock_width(win_w, scale);
        win_w >= px(600.0, scale) && win_w - dw >= min_w
    }

    pub fn update_prog_layout_for_width(&mut self, main_w: i32, scale: f32) {
        if self.prog_layout_pref == "auto" {
            let lay = if main_w >= px(960.0, scale) {
                "bits"
            } else if main_w >= px(560.0, scale) {
                "wide"
            } else {
                "narrow"
            };
            self.prog_cur_layout = lay.to_string();
        } else {
            self.prog_cur_layout = self.prog_layout_pref.clone();
        }
    }

    pub fn trigger_flash(&mut self, key: &str) {
        self.flash_key = Some((key.to_string(), Instant::now() + Duration::from_millis(110)));
    }

    pub fn active_flash_key(&mut self) -> Option<&str> {
        if let Some((_, until)) = &self.flash_key {
            if Instant::now() >= *until {
                self.flash_key = None;
            }
        }
        self.flash_key.as_ref().map(|(k, _)| k.as_str())
    }

    pub fn copy_text(&self) -> String {
        match self.mode.as_str() {
            "standard" => self.std_calc.copy_text(),
            "scientific" => self.sci_calc.copy_text(),
            "programmer" => self.prog_calc.copy_text(),
            "converter" => self.conv.entry.clone(),
            "currency" => self.cur.entry.clone(),
            _ => "0".into(),
        }
    }

    pub fn paste_text(&mut self, text: &str) -> bool {
        match self.mode.as_str() {
            "standard" => {
                if let Some(v) = crate::engine::parse_pasted(text) {
                    self.std_calc.set_value(v, None);
                    true
                } else {
                    false
                }
            }
            "scientific" => {
                if let Some(v) = crate::engine::parse_pasted(text) {
                    self.sci_calc.set_value(v, None);
                    true
                } else {
                    false
                }
            }
            "programmer" => {
                if let Some(v) = self.prog_calc.parse(text) {
                    self.prog_calc.set_value(v, None);
                    true
                } else {
                    false
                }
            }
            "converter" => {
                if let Some(v) = crate::engine::parse_pasted(text) {
                    if v.neg && !v.is_zero() && !self.conv.negative_allowed() {
                        return false;
                    }
                    self.conv.set_value(&v);
                    true
                } else {
                    false
                }
            }
            "currency" => {
                if let Some(v) = crate::engine::parse_pasted(text) {
                    self.cur.set_value(&v)
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    pub fn current_display(&self) -> String {
        match self.mode.as_str() {
            "standard" => self.std_calc.display(),
            "scientific" => self.sci_calc.display(),
            "programmer" => self.prog_calc.display(),
            "converter" => self.conv.input_text(),
            "currency" => self.cur.input_text(),
            _ => "0".into(),
        }
    }

    pub fn current_expression(&self) -> String {
        match self.mode.as_str() {
            "standard" => self.std_calc.expression(),
            "scientific" => self.sci_calc.expression(),
            "programmer" => self.prog_calc.expression(),
            _ => String::new(),
        }
    }

    pub fn history_len(&self) -> usize {
        match self.mode.as_str() {
            "standard" => self.std_calc.history.items.len(),
            "scientific" => self.sci_calc.history.items.len(),
            "programmer" => self.prog_calc.history.items.len(),
            _ => 0,
        }
    }

    pub fn memory_len(&self) -> usize {
        match self.mode.as_str() {
            "standard" => self.std_calc.memory.items.len(),
            "scientific" => self.sci_calc.memory.items.len(),
            "programmer" => self.prog_calc.memory.items.len(),
            _ => 0,
        }
    }

    pub fn act_key(&mut self, name: &str, win_w: i32, scale: f32) {
        match self.mode.as_str() {
            "standard" => self.act_standard(name, win_w, scale),
            "scientific" => self.act_scientific(name, win_w, scale),
            "programmer" => self.act_programmer(name, win_w, scale),
            "converter" => self.act_converter(name),
            "currency" => self.act_currency(name),
            _ => {}
        }
    }

    fn act_standard(&mut self, name: &str, win_w: i32, scale: f32) {
        if let Some(ch) = name.chars().next() {
            if name.len() == 1 && ch.is_ascii_digit() {
                self.std_calc.digit(ch);
                return;
            }
        }
        match name {
            "point" => self.std_calc.point(),
            "add" => self.std_calc.operator("+"),
            "sub" => self.std_calc.operator("-"),
            "mul" => self.std_calc.operator("*"),
            "div" => self.std_calc.operator("/"),
            "eq" => self.std_calc.equals(),
            "pct" => self.std_calc.percent(),
            "ce" => self.std_calc.clear_entry(),
            "clr" => self.std_calc.clear(),
            "bs" => self.std_calc.backspace(),
            "neg" => self.std_calc.negate(),
            "sqrt" | "sqr" | "recip" => self.std_calc.apply_unary(name),
            "ms" => self.std_calc.mem_store(),
            "mplus" => self.std_calc.mem_add(1, 0),
            "mminus" => self.std_calc.mem_add(-1, 0),
            "mr" => self.std_calc.mem_recall(0),
            "mc" => self.std_calc.memory.clear(None),
            "mlist" => {
                if self.is_docked(win_w, scale) {
                    self.dock_tab = "memory".into();
                } else {
                    self.overlay_panel = Some("memory".into());
                    self.side_scroll = 0;
                }
            }
            _ => {}
        }
    }

    fn act_scientific(&mut self, raw_name: &str, win_w: i32, scale: f32) {
        let mut name = raw_name.to_string();
        if self.sci_second {
            let mapped = match name.as_str() {
                "sqr" => Some("cube"),
                "sqrt" => Some("cbrt"),
                "pow" => Some("root"),
                "exp10" => Some("pow2"),
                "log" => Some("logb"),
                "ln" => Some("powe"),
                _ => None,
            };
            if let Some(m) = mapped {
                name = m.to_string();
                self.sci_second = false;
            }
        }
        if let Some(ch) = name.chars().next() {
            if name.len() == 1 && ch.is_ascii_digit() {
                self.sci_calc.digit(ch);
                return;
            }
        }
        match name.as_str() {
            "point" => self.sci_calc.point(),
            "add" => self.sci_calc.operator("+"),
            "sub" => self.sci_calc.operator("-"),
            "mul" => self.sci_calc.operator("*"),
            "div" => self.sci_calc.operator("/"),
            "mod" => self.sci_calc.operator("MOD"),
            "pow" => self.sci_calc.operator("POW"),
            "root" => self.sci_calc.operator("ROOT"),
            "logb" => self.sci_calc.operator("LOGB"),
            "eq" => self.sci_calc.equals(),
            "clr" => {
                if self.sci_calc.entering() {
                    self.sci_calc.clear_entry();
                } else {
                    self.sci_calc.clear();
                }
            }
            "ce" => self.sci_calc.clear_entry(),
            "clear" => self.sci_calc.clear(),
            "bs" => self.sci_calc.backspace(),
            "neg" => self.sci_calc.negate(),
            "exp" => self.sci_calc.exp_key(),
            "lpar" => self.sci_calc.open_paren(),
            "rpar" => self.sci_calc.close_paren(),
            "pi" | "e" | "rand" => self.sci_calc.constant(&name),
            "second" => self.sci_second = !self.sci_second,
            "angle" => {
                self.sci_calc.angle = match self.sci_calc.angle.as_str() {
                    "DEG" => "RAD".into(),
                    "RAD" => "GRAD".into(),
                    _ => "DEG".into(),
                };
            }
            "DEG" | "RAD" | "GRAD" => self.sci_calc.angle = name,
            "fe" => self.sci_calc.fe = !self.sci_calc.fe,
            "trig" => {
                self.popup = if self.popup == PopupKind::SciTrig {
                    PopupKind::None
                } else {
                    PopupKind::SciTrig
                };
            }
            "func" => {
                self.popup = if self.popup == PopupKind::SciFunc {
                    PopupKind::None
                } else {
                    PopupKind::SciFunc
                };
            }
            "trig_2nd" => self.trig_second = !self.trig_second,
            "trig_hyp" => self.trig_hyp = !self.trig_hyp,
            "ms" => self.sci_calc.mem_store(),
            "mplus" => self.sci_calc.mem_add(1, 0),
            "mminus" => self.sci_calc.mem_add(-1, 0),
            "mr" => self.sci_calc.mem_recall(0),
            "mc" => self.sci_calc.memory.clear(None),
            "mlist" => {
                if self.is_docked(win_w, scale) {
                    self.dock_tab = "memory".into();
                } else {
                    self.overlay_panel = Some("memory".into());
                    self.side_scroll = 0;
                }
            }
            other => {
                self.sci_calc.apply(other);
                if matches!(self.popup, PopupKind::SciTrig | PopupKind::SciFunc) {
                    self.popup = PopupKind::None;
                }
            }
        }
    }

    fn act_programmer(&mut self, name: &str, win_w: i32, scale: f32) {
        if let Some(w) = name.strip_prefix("w:") {
            self.prog_calc.set_word(w);
            return;
        }
        if let Some(b) = name.strip_prefix("b:") {
            self.prog_calc.set_base(b);
            return;
        }
        if let Some(w) = name.strip_prefix("wsel_") {
            self.prog_calc.set_word(w);
            return;
        }
        if let Some(ch) = name.chars().next() {
            if name.len() == 1 && "0123456789ABCDEF".contains(ch) {
                self.prog_calc.digit(ch);
                return;
            }
        }
        match name {
            "add" => self.prog_calc.operator("+"),
            "sub" => self.prog_calc.operator("-"),
            "mul" => self.prog_calc.operator("*"),
            "div" => self.prog_calc.operator("/"),
            "mod" => self.prog_calc.operator("MOD"),
            "AND" | "OR" | "XOR" | "NAND" | "NOR" => {
                self.prog_calc.operator(name);
                if self.popup == PopupKind::ProgBitwise {
                    self.popup = PopupKind::None;
                }
            }
            "NOT" => {
                self.prog_calc.bit_not();
                if self.popup == PopupKind::ProgBitwise {
                    self.popup = PopupKind::None;
                }
            }
            "lsh" | "rsh" => {
                if matches!(self.prog_calc.shift_mode.as_str(), "rotate" | "rotate_carry") {
                    self.prog_calc.rotate(name == "lsh");
                } else {
                    self.prog_calc.operator(if name == "lsh" { "LSH" } else { "RSH" });
                }
            }
            "neg" => self.prog_calc.negate(),
            "lpar" => self.prog_calc.open_paren(),
            "rpar" => self.prog_calc.close_paren(),
            "eq" => self.prog_calc.equals(),
            "clr" => {
                if self.prog_calc.entering() {
                    self.prog_calc.clear_entry();
                } else {
                    self.prog_calc.clear();
                }
            }
            "ce" => self.prog_calc.clear_entry(),
            "clear" => self.prog_calc.clear(),
            "bs" => self.prog_calc.backspace(),
            "keypad_full" => self.prog_pad_index = 0,
            "keypad_bits" => self.prog_pad_index = 1,
            "word" => {
                let idx = WORD_ORDER
                    .iter()
                    .position(|&w| w == self.prog_calc.word)
                    .unwrap_or(0);
                self.prog_calc.set_word(WORD_ORDER[(idx + 1) % 4]);
            }
            "ms" => self.prog_calc.mem_store(),
            "mlist" => {
                if self.is_docked(win_w, scale) {
                    self.dock_tab = "memory".into();
                } else {
                    self.overlay_panel = Some("memory".into());
                    self.side_scroll = 0;
                }
            }
            "bitwise" => {
                self.popup = if self.popup == PopupKind::ProgBitwise {
                    PopupKind::None
                } else {
                    PopupKind::ProgBitwise
                };
            }
            "bitshift" => {
                self.popup = if self.popup == PopupKind::ProgBitshift {
                    PopupKind::None
                } else {
                    PopupKind::ProgBitshift
                };
            }
            _ => {}
        }
    }

    fn act_converter(&mut self, name: &str) {
        if let Some(ch) = name.chars().next() {
            if name.len() == 1 && ch.is_ascii_digit() {
                self.conv.digit(ch);
                return;
            }
        }
        match name {
            "point" => self.conv.point(),
            "bs" => self.conv.backspace(),
            "ce" => self.conv.clear_entry(),
            "neg" => self.conv.negate(),
            "swap" => self.conv.swap(),
            _ => {}
        }
    }

    fn act_currency(&mut self, name: &str) {
        if let Some(ch) = name.chars().next() {
            if name.len() == 1 && ch.is_ascii_digit() {
                self.cur.digit(ch);
                return;
            }
        }
        match name {
            "point" => self.cur.point(),
            "bs" => self.cur.backspace(),
            "ce" => self.cur.clear_entry(),
            "swap" => self.cur.swap(),
            "update" => {
                self.cur.status = "updating".into();
            }
            _ => {}
        }
    }
}

// ===========================================================================
// Drawing helpers matching `ui.py` sizing & quantization
// ===========================================================================

pub fn px(v: f32, scale: f32) -> i32 {
    (v * scale).round().max(1.0) as i32
}

fn quantize_logical(logical: f32) -> f32 {
    logical.floor().max(6.0)
}

/// One laid-out line of the currency rate / status card.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InfoLine {
    pub text: String,
    pub size: f32,
    pub role: FontRole,
}

/// Greedy word wrap of `s` into lines no wider than `max_w` physical pixels.
pub(crate) fn wrap_words(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        let cand = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
        if cur.is_empty() || text.measure_width(&cand, logical_px, scale, role) <= max_w {
            cur = cand;
        } else {
            out.push(std::mem::take(&mut cur));
            cur = word.to_string();
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Lays out the currency card text (rate line + status lines) inside `max_w` pixels and
/// at most `max_lines` lines: long status messages wrap instead of being cut mid-word,
/// and anything that still does not fit ends with an ellipsis.
pub(crate) fn currency_info_lines(
    text: &mut TextEngine,
    rate_l: &str,
    sub1: &str,
    sub2: &str,
    max_w: i32,
    scale: f32,
    max_lines: usize,
) -> Vec<InfoLine> {
    let mut lines: Vec<InfoLine> = Vec::new();
    if !rate_l.is_empty() {
        let sz = fit_logical_size(text, rate_l, max_w, 12.5, 9.0, scale, FontRole::UiBold);
        lines.push(InfoLine { text: rate_l.to_string(), size: sz, role: FontRole::UiBold });
    }
    let role = FontRole::UiRegular;
    for sub in [sub1, sub2] {
        if sub.is_empty() {
            continue;
        }
        let sz = fit_logical_size(text, sub, max_w, 11.5, 10.0, scale, role);
        if text.measure_width(sub, sz, scale, role) <= max_w {
            lines.push(InfoLine { text: sub.to_string(), size: sz, role });
        } else {
            for part in wrap_words(text, sub, max_w, sz, scale, role) {
                lines.push(InfoLine { text: part, size: sz, role });
            }
        }
    }
    let max_lines = max_lines.max(1);
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        if let Some(last) = lines.last_mut() {
            let more = format!("{}\u{2026}", last.text.trim_end_matches(['.', ',', ' ']));
            last.text = text.elide_right(&more, max_w, last.size, scale, last.role);
        }
    }
    for ln in &mut lines {
        if text.measure_width(&ln.text, ln.size, scale, ln.role) > max_w {
            ln.text = text.elide_right(&ln.text, max_w, ln.size, scale, ln.role);
        }
    }
    lines
}

fn fit_logical_size(
    text: &mut TextEngine,
    s: &str,
    max_width_phys: i32,
    start_logical: f32,
    min_logical: f32,
    scale: f32,
    role: FontRole,
) -> f32 {
    let mut sz = quantize_logical(start_logical);
    let min_l = min_logical.max(6.0);
    while sz > min_l {
        let widest = s
            .split('\n')
            .map(|line| text.measure_width(line, sz, scale, role))
            .max()
            .unwrap_or(0);
        if widest <= max_width_phys {
            break;
        }
        let step = ((sz / 12.0).floor()).max(1.0);
        sz -= step;
    }
    sz.max(min_l)
}

fn wrap_fit(
    text: &mut TextEngine,
    s: &str,
    max_size: (i32, i32),
    start_logical: f32,
    min_logical: f32,
    scale: f32,
    role: FontRole,
) -> (f32, String) {
    let (max_w_phys, max_h_phys) = max_size;
    let sz = fit_logical_size(text, s, max_w_phys, start_logical, min_logical, scale, role);
    if text.measure_width(s, sz, scale, role) <= max_w_phys || !s.contains(' ') {
        return (sz, s.to_string());
    }
    let parts: Vec<&str> = s.split(' ').collect();
    let half = parts.len().div_ceil(2);
    let two = format!("{}\n{}", parts[..half].join(" "), parts[half..].join(" "));
    let cap = if max_h_phys > 0 {
        ((max_h_phys as f32 / scale) / 2.3).max(6.0)
    } else {
        start_logical
    };
    let sz2 = fit_logical_size(text, &two, max_w_phys, start_logical.min(cap), 6.0, scale, role);
    (sz2, two)
}

fn elide_left(text: &mut TextEngine, s: &str, max_w_phys: i32, logical_px: f32, scale: f32, role: FontRole) -> String {
    if text.measure_width(s, logical_px, scale, role) <= max_w_phys {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    for start in 1..chars.len() {
        let cand = format!("…{}", chars[start..].iter().collect::<String>());
        if text.measure_width(&cand, logical_px, scale, role) <= max_w_phys {
            return cand;
        }
    }
    "…".to_string()
}

#[allow(clippy::too_many_arguments)]
fn draw_centered_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    col: (u8, u8, u8),
) {
    let lines: Vec<&str> = s.split('\n').collect();
    if lines.len() == 1 {
        let line = lines[0];
        let tw = text.measure_width(line, logical_px, scale, role);
        let tx = rx + (rw - tw) / 2;
        let by = text.optical_baseline_y(ry, rh, logical_px, scale, role);
        surf.draw_text(text, tx, by, rx + rw, line, logical_px, scale, role, col);
        return;
    }
    let (asc, _desc, lh) = text.line_metrics(logical_px, scale, role);
    let total_h = lh * (lines.len() as i32);
    let top = ry + (rh - total_h) / 2;
    for (idx, line) in lines.iter().enumerate() {
        let tw = text.measure_width(line, logical_px, scale, role);
        let tx = rx + (rw - tw) / 2;
        let by = top + (idx as i32) * lh + asc;
        surf.draw_text(text, tx, by, rx + rw, line, logical_px, scale, role, col);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_aligned_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    col: (u8, u8, u8),
    right_align: bool,
) {
    let lines: Vec<&str> = s.split('\n').collect();
    if lines.len() == 1 {
        let line = lines[0];
        let tw = text.measure_width(line, logical_px, scale, role);
        let tx = if right_align {
            (rx + rw - tw).max(rx)
        } else {
            rx
        };
        let by = text.optical_baseline_y(ry, rh, logical_px, scale, role);
        surf.draw_text(text, tx, by, rx + rw + 2, line, logical_px, scale, role, col);
        return;
    }
    let (asc, _desc, lh) = text.line_metrics(logical_px, scale, role);
    let total_h = lh * (lines.len() as i32);
    let top = ry + (rh - total_h) / 2;
    for (idx, line) in lines.iter().enumerate() {
        let tw = text.measure_width(line, logical_px, scale, role);
        let tx = if right_align {
            (rx + rw - tw).max(rx)
        } else {
            rx
        };
        let by = top + (idx as i32) * lh + asc;
        surf.draw_text(text, tx, by, rx + rw + 2, line, logical_px, scale, role, col);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BtnKind {
    Num,
    Op,
    Eq,
    Flat,
    Pill,
}

#[allow(clippy::too_many_arguments)]
fn draw_key_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    label: &str,
    icon: Option<&str>,
    kind: BtnKind,
    ratio: f32,
    maxpx: Option<f32>,
    fit_ref: Option<&str>,
    enabled: bool,
    checked_bar: bool,
    custom_fg: Option<(u8, u8, u8)>,
    hover: bool,
    down: bool,
) {
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let rad = match kind {
        BtnKind::Num | BtnKind::Op | BtnKind::Eq => {
            ModernTokens::radius_px(pal.tok.r_tile, rw, rh, scale)
        }
        BtnKind::Flat => ModernTokens::radius_px(8, rw, rh, scale),
        BtnKind::Pill => ModernTokens::radius_px(pal.tok.r_pill, rw, rh, scale),
    };

    let bg = if !enabled {
        match kind {
            BtnKind::Num | BtnKind::Op | BtnKind::Eq => Some(pal.key_disabled_bg),
            BtnKind::Flat | BtnKind::Pill => None,
        }
    } else {
        match kind {
            BtnKind::Num => Some(if down {
                pal.num_press
            } else if hover {
                pal.num_hover
            } else {
                pal.tok.key_num
            }),
            BtnKind::Op => Some(if checked_bar {
                if down {
                    pal.op_press
                } else {
                    pal.tok.accent_soft
                }
            } else if down {
                pal.op_press
            } else if hover {
                pal.op_hover
            } else {
                pal.tok.key_op
            }),
            BtnKind::Eq => Some(if down {
                pal.eq_press
            } else if hover {
                pal.eq_hover
            } else {
                pal.tok.accent
            }),
            BtnKind::Flat | BtnKind::Pill => {
                if checked_bar {
                    Some(if down { pal.flat_press } else { pal.tok.accent_soft })
                } else if down {
                    Some(pal.flat_press)
                } else if hover {
                    Some(pal.tok.hover)
                } else {
                    None
                }
            }
        }
    };

    let border_col = match kind {
        BtnKind::Num => Some(if enabled && (hover || down) {
            pal.tok.border_strong
        } else {
            pal.tok.border
        }),
        BtnKind::Op => Some(if checked_bar && enabled {
            pal.tok.accent
        } else if enabled && (hover || down) {
            pal.tok.border_strong
        } else {
            pal.tok.border
        }),
        BtnKind::Eq => Some(if enabled {
            let base = bg.unwrap_or(pal.tok.accent);
            if pal.tok.is_light {
                mix_rgb(base, (0, 0, 0), 0.10)
            } else {
                mix_rgb(base, (255, 255, 255), 0.16)
            }
        } else {
            pal.tok.border
        }),
        BtnKind::Flat => {
            if checked_bar && enabled {
                Some(pal.tok.accent)
            } else {
                None
            }
        }
        BtnKind::Pill => {
            if checked_bar && enabled {
                Some(pal.tok.accent)
            } else if enabled && (hover || down) {
                Some(pal.tok.border)
            } else {
                None
            }
        }
    };

    let fg = if !enabled {
        pal.disabled
    } else if let Some(c) = custom_fg {
        c
    } else if kind == BtnKind::Eq {
        pal.tok.accent_ink
    } else if checked_bar && matches!(kind, BtnKind::Op | BtnKind::Flat | BtnKind::Pill) {
        pal.accent_light
    } else {
        pal.tok.text
    };

    if let Some(c) = bg {
        fill_rounded_rect(surf, rx, ry, rw, rh, rad, c);
    }
    if let Some(bc) = border_col {
        stroke_rounded_rect(surf, rx, ry, rw, rh, rad, bw, bc);
    }
    if checked_bar && matches!(kind, BtnKind::Op | BtnKind::Flat) {
        let ind_h = px(2.5, scale).max(2);
        let ind_w = (rw * 44 / 100)
            .max(px(12.0, scale))
            .min((rw - px(8.0, scale)).max(4));
        let ind_x = rx + (rw - ind_w) / 2;
        let ind_y = ry + rh - ind_h - px(2.0, scale);
        fill_rounded_rect(surf, ind_x, ind_y, ind_w, ind_h, ind_h / 2, pal.tok.accent);
    }
    if let Some(ic) = icon {
        draw_icon(surf, ic, rx, ry, rw, rh, scale, fg);
    }
    if !label.is_empty() {
        let role = match kind {
            BtnKind::Num | BtnKind::Eq => FontRole::UiBold,
            BtnKind::Op | BtnKind::Flat | BtnKind::Pill => {
                if checked_bar {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                }
            }
        };
        let lines = label.matches('\n').count() + 1;
        let logical_h = (rh as f32) / scale;
        let logical_w = (rw as f32) / scale;
        let mut sz = (logical_h / lines as f32).min(logical_w * 1.6) * ratio;
        if let Some(mp) = maxpx {
            sz = sz.min(mp);
        }
        let fit_s = fit_ref.unwrap_or(label);
        let fitted = fit_logical_size(
            text,
            fit_s,
            (rw - px(8.0, scale)).max(8),
            sz,
            7.0,
            scale,
            role,
        );
        draw_centered_text(surf, text, rx, ry, rw, rh, label, fitted, scale, role, fg);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_memory_strip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    px0: i32,
    mem_y: i32,
    pw: i32,
    mem_h: i32,
    has_mem: bool,
    err: bool,
    docked: bool,
    mx: i32,
    my: i32,
    pressed: Option<&str>,
    flash: Option<&str>,
    hits: &mut Vec<HitRect>,
) {
    let pad_x = px(10.0, scale);
    let sx = px0 + pad_x;
    let sw = (pw - 2 * pad_x).max(32);
    let sh = (mem_h - px(4.0, scale)).max(px(24.0, scale));
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let r_track = ModernTokens::radius_px(pal.tok.r_tile, sw, sh, scale);
    fill_rounded_rect(surf, sx, mem_y, sw, sh, r_track, pal.track);
    stroke_rounded_rect(surf, sx, mem_y, sw, sh, r_track, bw, pal.tok.border);

    let items = [
        ("mc", "MC", has_mem && !err),
        ("mr", "MR", has_mem && !err),
        ("mplus", "M+", !err),
        ("mminus", "M−", !err),
        ("ms", "MS", !err),
        ("mlist", "M˅", has_mem && !docked),
    ];
    let pad_in = px(3.0, scale);
    let gap = px(2.0, scale);
    let inner_w = (sw - 2 * pad_in - 5 * gap).max(12);
    let bh = (sh - 2 * pad_in).max(8);
    let by = mem_y + pad_in;
    for (i, (id, lab, en)) in items.iter().enumerate() {
        let bx = sx + pad_in + (inner_w * i as i32) / 6 + (i as i32) * gap;
        let bx2 = sx + pad_in + (inner_w * (i as i32 + 1)) / 6 + (i as i32) * gap;
        let item_w = (bx2 - bx).max(1);
        let hov = *en && mx >= bx && mx < bx + item_w && my >= by && my < by + bh;
        let down = *en && (pressed == Some(*id) || flash == Some(*id));
        if hov || down {
            let r_item = ModernTokens::radius_px(7, item_w, bh, scale);
            fill_rounded_rect(
                surf,
                bx,
                by,
                item_w,
                bh,
                r_item,
                if down { pal.flat_press } else { pal.tok.hover },
            );
        }
        let fg = if *en { pal.tok.text } else { pal.disabled };
        let fsz = fit_logical_size(
            text,
            lab,
            (item_w - px(4.0, scale)).max(8),
            12.5,
            8.0,
            scale,
            FontRole::UiBold,
        );
        draw_centered_text(surf, text, bx, by, item_w, bh, lab, fsz, scale, FontRole::UiBold, fg);
        if *id == "mlist" && *en {
            let dot_r = px(2.5, scale).max(2);
            fill_circle(
                surf,
                bx + item_w - px(5.0, scale),
                by + px(5.0, scale),
                dot_r,
                pal.tok.accent,
            );
        }
        hits.push(HitRect {
            x: bx,
            y: mem_y,
            w: item_w,
            h: sh,
            action: HitAction::Key((*id).into()),
            enabled: *en,
            key_id: Some((*id).into()),
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_display(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    big: f32,
    small: f32,
    value_text: &str,
    expr_text: &str,
) -> (i32, i32, i32, i32) {
    let margin_x = px(10.0, scale);
    let margin_t = px(4.0, scale);
    let margin_b = px(6.0, scale);
    let cx = rx + margin_x;
    let cy = ry + margin_t;
    let cw = (rw - 2 * margin_x).max(24);
    let ch = (rh - margin_t - margin_b).max(28);

    draw_card(surf, cx, cy, cw, ch, scale, &pal.tok);

    let pad_x = px(16.0, scale);
    let pad_t = px(8.0, scale);
    let pad_b = px(8.0, scale);
    let ix = cx + pad_x;
    let iy = cy + pad_t;
    let iw = (cw - 2 * pad_x).max(16);
    let ih = (ch - pad_t - pad_b).max(16);

    let (_, _, expr_h) = text.line_metrics(small, scale, FontRole::UiRegular);
    if !expr_text.is_empty() {
        let elided = elide_left(text, expr_text, iw, small, scale, FontRole::UiRegular);
        draw_aligned_text(
            surf,
            text,
            ix,
            iy,
            iw,
            expr_h,
            &elided,
            small,
            scale,
            FontRole::UiRegular,
            pal.tok.muted,
            true,
        );
    }

    let min_h = px(small + big * 0.72 + 24.0, scale) as f32;
    let grow = ((cw as f32) / (340.0 * scale))
        .min((ch as f32) / (min_h * 1.45))
        .clamp(1.0, 2.0);
    let max_val_logical =
        ((big * grow).min(((ch as f32 / scale) - (small + 20.0)) * 0.92)).max(small);
    let vr_y = iy + expr_h;
    let vr_h = (ih - expr_h).max(12);
    let (vsz, vtxt) = wrap_fit(
        text,
        value_text,
        (iw, vr_h),
        max_val_logical,
        small,
        scale,
        FontRole::UiBold,
    );
    draw_aligned_text(
        surf,
        text,
        ix,
        vr_y,
        iw,
        vr_h,
        &vtxt,
        vsz,
        scale,
        FontRole::UiBold,
        pal.tok.text,
        true,
    );

    (cx, cy, cw, ch)
}

fn subscript_num(n: usize) -> String {
    n.to_string()
        .chars()
        .map(|c| match c {
            '0' => '₀', '1' => '₁', '2' => '₂', '3' => '₃', '4' => '₄',
            '5' => '₅', '6' => '₆', '7' => '₇', '8' => '₈', '9' => '₉',
            other => other,
        })
        .collect()
}

// ===========================================================================
// Main render function (atomic full-frame SHM paint)
// ===========================================================================

/// Width of the header's History button (labelled on wide windows, icon only on narrow ones).
fn history_pill_width(text: &mut TextEngine, labeled: bool, scale: f32) -> i32 {
    if labeled {
        text.measure_width(i18n::tr("History"), 12.0, scale, FontRole::UiBold) + px(38.0, scale)
    } else {
        px(32.0, scale)
    }
}

/// Right edge of the space for the mode tabs. It depends on the window width only: every mode
/// reserves the same room for the theme, History and utility buttons, so neither the labels nor
/// the tab positions change when another mode is picked.
fn mode_tabs_right(st: &AppState, text: &mut TextEngine, w: i32, scale: f32) -> i32 {
    let step = px(32.0, scale) + px(5.0, scale);
    let dock_w = st.dock_width(w, scale);
    // Same rule as `is_docked` with the widest of the three modes' default minimum widths.
    let reserved = if w >= px(600.0, scale) && w - dock_w >= px(340.0, scale) {
        dock_w
    } else {
        history_pill_width(text, w >= px(480.0, scale), scale) + px(5.0, scale)
    };
    w - px(10.0, scale) - 2 * step - reserved
}

pub fn render(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    scale: f32,
) -> Vec<HitRect> {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if w < 4 || h < 4 {
        return Vec::new();
    }
    let pal = Palette::for_mode_accent(st.dark, &st.accent);
    let mut hits: Vec<HitRect> = Vec::with_capacity(96);
    st.sb_side = None;
    st.sb_nav = None;
    st.sb_popup = None;

    surf.clear(pal.tok.canvas);

    let docked = st.is_docked(w, scale);
    let dock_w = if docked { st.dock_width(w, scale) } else { 0 };
    let main_w = w - dock_w;

    if st.mode == "programmer" {
        st.update_prog_layout_for_width(main_w, scale);
    }

    let flash_owned = st.active_flash_key().map(|s| s.to_string());
    let flash_ref = flash_owned.as_deref();
    let pressed_owned = st.pressed_key.clone();
    let pressed_ref = pressed_owned.as_deref();
    let overlay_blocking =
        st.nav_open || st.about_open || st.popup != PopupKind::None || st.overlay_panel.is_some();
    let (mx, my) = if overlay_blocking { (-100, -100) } else { st.mouse_pos };
    let mut tooltip: Option<(i32, i32, &'static str)> = None;

    // -----------------------------------------------------------------------
    // Header (48 logical px — Code C Segmented Pill Mode Bar + Pill Actions)
    // -----------------------------------------------------------------------
    let hdr_h = px(48.0, scale);
    let pad_x = px(10.0, scale);
    let btn_sz = px(32.0, scale);
    let hy = (hdr_h - btn_sz) / 2;
    let gap = px(5.0, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let mut hx = pad_x;

    if !st.compact {
        let hov = mx >= hx && mx < hx + btn_sz && my >= hy && my < hy + btn_sz;
        let down = pressed_ref == Some("menu");
        draw_key_button(
            surf, text, &pal, scale, hx, hy, btn_sz, btn_sz, "", Some("menu"),
            BtnKind::Pill, 0.36, None, None, true, false, None, hov, down,
        );
        hits.push(HitRect {
            x: hx, y: hy, w: btn_sz, h: btn_sz,
            action: HitAction::MenuOpen, enabled: true, key_id: Some("menu".into()),
        });
        hx += btn_sz + gap;
    } else if st.mode == "standard" {
        let hov = mx >= hx && mx < hx + btn_sz && my >= hy && my < hy + btn_sz;
        let down = pressed_ref == Some("ontop");
        draw_key_button(
            surf, text, &pal, scale, hx, hy, btn_sz, btn_sz, "", Some("offtop"),
            BtnKind::Pill, 0.36, None, None, true, true, None, hov, down,
        );
        hits.push(HitRect {
            x: hx, y: hy, w: btn_sz, h: btn_sz,
            action: HitAction::ToggleCompact, enabled: true, key_id: Some("ontop".into()),
        });
        if hov && !overlay_blocking {
            tooltip = Some((
                hx + btn_sz / 2,
                hy + btn_sz + px(4.0, scale),
                i18n::tr("Back to full view (Alt+Down)"),
            ));
        }
        hx += btn_sz + gap;
    }

    // Right-aligned header pills (Theme toggle, History toggle, Keep-on-top / Layouts)
    let mut right_x = main_w - pad_x;

    // 1. Crisp 1-click Sun / Moon Light <-> Dark theme toggle pill
    if right_x - btn_sz >= hx {
        right_x -= btn_sz;
        let tbx = right_x;
        let hov = mx >= tbx && mx < tbx + btn_sz && my >= hy && my < hy + btn_sz;
        let down = pressed_ref == Some("theme_toggle");
        let icon = if st.dark { "sun" } else { "moon" };
        draw_key_button(
            surf, text, &pal, scale, tbx, hy, btn_sz, btn_sz, "", Some(icon),
            BtnKind::Pill, 0.36, None, None, true, false, None, hov, down,
        );
        hits.push(HitRect {
            x: tbx, y: hy, w: btn_sz, h: btn_sz,
            action: HitAction::ToggleTheme, enabled: true, key_id: Some("theme_toggle".into()),
        });
        if hov && !overlay_blocking {
            let tip = if st.dark {
                i18n::tr("Switch to Light theme")
            } else {
                i18n::tr("Switch to Dark theme")
            };
            tooltip = Some((tbx + btn_sz / 2, hy + btn_sz + px(4.0, scale), tip));
        }
        right_x -= gap;
    }

    // 2. History toggle pill (when narrow / undocked)
    if !st.compact && st.has_history() && !docked {
        let hist_active = st.overlay_panel.as_deref() == Some("history");
        let labeled = main_w >= px(480.0, scale);
        let h_w = history_pill_width(text, labeled, scale);
        if right_x - h_w >= hx {
            right_x -= h_w;
            let hbx = right_x;
            let hov = mx >= hbx && mx < hbx + h_w && my >= hy && my < hy + btn_sz;
            let down = pressed_ref == Some("history");
            if labeled {
                let rad = ModernTokens::radius_px(pal.tok.r_pill, h_w, btn_sz, scale);
                let bg = if hist_active {
                    pal.tok.accent_soft
                } else if down {
                    pal.flat_press
                } else if hov {
                    pal.tok.hover
                } else {
                    pal.track
                };
                let bcol = if hist_active {
                    pal.tok.accent
                } else if hov || down {
                    pal.tok.border_strong
                } else {
                    pal.tok.border
                };
                let fg = if hist_active { pal.accent_light } else { pal.tok.text };
                fill_rounded_rect(surf, hbx, hy, h_w, btn_sz, rad, bg);
                stroke_rounded_rect(surf, hbx, hy, h_w, btn_sz, rad, bw, bcol);
                draw_icon(surf, "history", hbx + px(6.0, scale), hy, px(22.0, scale), btn_sz, scale, fg);
                draw_aligned_text(
                    surf, text, hbx + px(28.0, scale), hy, h_w - px(34.0, scale), btn_sz,
                    i18n::tr("History"), 12.0, scale, FontRole::UiBold, fg, false,
                );
            } else {
                draw_key_button(
                    surf, text, &pal, scale, hbx, hy, btn_sz, btn_sz, "", Some("history"),
                    BtnKind::Pill, 0.36, None, None, true, hist_active, None, hov, down,
                );
            }
            hits.push(HitRect {
                x: hbx, y: hy, w: h_w, h: btn_sz,
                action: HitAction::ToggleOverlayHistory, enabled: true, key_id: Some("history".into()),
            });
            if hov && !overlay_blocking {
                tooltip = Some((
                    hbx + h_w / 2,
                    hy + btn_sz + px(4.0, scale),
                    i18n::tr("History (Ctrl+H)"),
                ));
            }
            right_x -= gap;
        }
    }

    // 3. Mode-specific utility pill (Keep-on-top in Standard, Layouts in Programmer)
    if !st.compact && st.mode == "standard" && right_x - btn_sz >= hx {
        right_x -= btn_sz;
        let obx = right_x;
        let hov = mx >= obx && mx < obx + btn_sz && my >= hy && my < hy + btn_sz;
        let down = pressed_ref == Some("ontop");
        draw_key_button(
            surf, text, &pal, scale, obx, hy, btn_sz, btn_sz, "", Some("ontop"),
            BtnKind::Pill, 0.36, None, None, true, false, None, hov, down,
        );
        hits.push(HitRect {
            x: obx, y: hy, w: btn_sz, h: btn_sz,
            action: HitAction::ToggleCompact, enabled: true, key_id: Some("ontop".into()),
        });
        if hov && !overlay_blocking {
            tooltip = Some((
                obx + btn_sz / 2,
                hy + btn_sz + px(4.0, scale),
                i18n::tr("Keep on top (Alt+Up)"),
            ));
        }
        right_x -= gap;
    } else if !st.compact && st.mode == "programmer" && right_x - btn_sz >= hx {
        right_x -= btn_sz;
        let lbx = right_x;
        let hov = mx >= lbx && mx < lbx + btn_sz && my >= hy && my < hy + btn_sz;
        let down = pressed_ref == Some("layouts");
        let active = st.popup == PopupKind::ProgLayouts;
        draw_key_button(
            surf, text, &pal, scale, lbx, hy, btn_sz, btn_sz, "", Some("layouts"),
            BtnKind::Pill, 0.36, None, None, true, active, None, hov, down,
        );
        hits.push(HitRect {
            x: lbx, y: hy, w: btn_sz, h: btn_sz,
            action: HitAction::OpenProgLayouts, enabled: true, key_id: Some("layouts".into()),
        });
        if active {
            st.last_popup_anchor = (lbx, hy + btn_sz, btn_sz, btn_sz);
        }
        if hov && !overlay_blocking {
            tooltip = Some((
                lbx + btn_sz / 2,
                hy + btn_sz + px(4.0, scale),
                i18n::tr("Programmer layout"),
            ));
        }
        right_x -= gap;
    }

    // Center: Segmented Pill Mode Bar (`Standard | Scientific | Programmer`) or Converter Title
    let mode_tabs =
        !st.compact && matches!(st.mode.as_str(), "standard" | "scientific" | "programmer");
    if mode_tabs {
        right_x = right_x.min(mode_tabs_right(st, text, w, scale));
    }
    let avail_center = (right_x - hx).max(0);
    if mode_tabs {
        let seg_items_full = [
            ("standard", i18n::tr("Standard"), "mode_standard"),
            ("scientific", i18n::tr("Scientific"), "mode_scientific"),
            ("programmer", i18n::tr("Programmer"), "mode_programmer"),
        ];
        let sci_short = if i18n::tr("Scientific") == "Scientific" {
            "Sci"
        } else {
            i18n::tr("Scientific")
        };
        let seg_items_short = [
            ("standard", i18n::tr("Std"), "mode_standard"),
            ("scientific", sci_short, "mode_scientific"),
            ("programmer", i18n::tr("Prog"), "mode_programmer"),
        ];
        let seg_font = 11.5f32;
        let seg_pad = px(14.0, scale);
        let track_in = px(3.0, scale);
        let full_ws: [i32; 3] = [
            text.measure_width(seg_items_full[0].1, seg_font, scale, FontRole::UiBold) + seg_pad,
            text.measure_width(seg_items_full[1].1, seg_font, scale, FontRole::UiBold) + seg_pad,
            text.measure_width(seg_items_full[2].1, seg_font, scale, FontRole::UiBold) + seg_pad,
        ];
        let full_total = full_ws[0] + full_ws[1] + full_ws[2] + 2 * track_in;

        let short_pad = px(12.0, scale);
        let short_ws: [i32; 3] = [
            text.measure_width(seg_items_short[0].1, seg_font, scale, FontRole::UiBold) + short_pad,
            text.measure_width(seg_items_short[1].1, seg_font, scale, FontRole::UiBold) + short_pad,
            text.measure_width(seg_items_short[2].1, seg_font, scale, FontRole::UiBold) + short_pad,
        ];
        let short_total = short_ws[0] + short_ws[1] + short_ws[2] + 2 * track_in;

        if avail_center >= short_total {
            let use_full = avail_center >= full_total;
            let items = if use_full { &seg_items_full } else { &seg_items_short };
            let ws = if use_full { full_ws } else { short_ws };
            let total_w = if use_full { full_total } else { short_total };
            let seg_h = px(30.0, scale);
            let seg_y = (hdr_h - seg_h) / 2;
            let seg_x = hx + ((avail_center - total_w) / 2).max(0);
            let r_track = ModernTokens::radius_px(pal.tok.r_pill, total_w, seg_h, scale);
            fill_rounded_rect(surf, seg_x, seg_y, total_w, seg_h, r_track, pal.track);
            stroke_rounded_rect(surf, seg_x, seg_y, total_w, seg_h, r_track, bw, pal.tok.border);

            let inner_h = (seg_h - 2 * track_in).max(8);
            let inner_y = seg_y + track_in;
            let mut sx = seg_x + track_in;
            for (idx, (id, lab, kid)) in items.iter().enumerate() {
                let sw = ws[idx];
                let active = st.mode == *id;
                let hov = mx >= sx && mx < sx + sw && my >= inner_y && my < inner_y + inner_h;
                let down = pressed_ref == Some(*kid);
                let r_seg = ModernTokens::radius_px(pal.tok.r_pill, sw, inner_h, scale);
                if active {
                    fill_rounded_rect(surf, sx, inner_y, sw, inner_h, r_seg, pal.tok.accent);
                } else if down {
                    fill_rounded_rect(surf, sx, inner_y, sw, inner_h, r_seg, pal.flat_press);
                } else if hov {
                    fill_rounded_rect(surf, sx, inner_y, sw, inner_h, r_seg, pal.tok.hover);
                }
                let fg = if active {
                    pal.tok.accent_ink
                } else if hov {
                    pal.tok.text
                } else {
                    pal.tok.muted
                };
                let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
                let ssz = fit_logical_size(text, lab, (sw - px(6.0, scale)).max(8), seg_font, 8.5, scale, role);
                draw_centered_text(surf, text, sx, inner_y, sw, inner_h, lab, ssz, scale, role, fg);
                hits.push(HitRect {
                    x: sx, y: seg_y, w: sw, h: seg_h,
                    action: HitAction::NavMode((*id).into()),
                    enabled: true,
                    key_id: Some((*kid).into()),
                });
                sx += sw;
            }
        } else if avail_center > px(24.0, scale) {
            let title = st.title().to_string();
            let tsz = fit_logical_size(text, &title, avail_center, 16.0, 11.0, scale, FontRole::UiBold);
            draw_aligned_text(
                surf, text, hx + px(4.0, scale), 0, avail_center - px(4.0, scale), hdr_h,
                &title, tsz, scale, FontRole::UiBold, pal.tok.text, false,
            );
        }
    } else if avail_center > px(24.0, scale) {
        let title = st.title().to_string();
        let tsz = fit_logical_size(text, &title, avail_center, 17.0, 11.0, scale, FontRole::UiBold);
        let tw = text.measure_width(&title, tsz, scale, FontRole::UiBold);
        draw_aligned_text(
            surf, text, hx + px(4.0, scale), 0, tw + px(6.0, scale), hdr_h,
            &title, tsz, scale, FontRole::UiBold, pal.tok.text, false,
        );
        if !st.compact && st.mode == "converter" {
            let badge = i18n::tr("Converter");
            let bw_badge = text.measure_width(badge, 10.5, scale, FontRole::UiBold) + px(14.0, scale);
            let bx = hx + px(12.0, scale) + tw;
            if bx + bw_badge <= right_x {
                let bh_badge = px(22.0, scale);
                let by_badge = (hdr_h - bh_badge) / 2;
                let rb = ModernTokens::radius_px(pal.tok.r_pill, bw_badge, bh_badge, scale);
                fill_rounded_rect(surf, bx, by_badge, bw_badge, bh_badge, rb, pal.tok.accent_soft);
                draw_centered_text(
                    surf, text, bx, by_badge, bw_badge, bh_badge, badge, 10.5, scale,
                    FontRole::UiBold, pal.accent_light,
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // Active Page body
    // -----------------------------------------------------------------------
    let page_y = hdr_h;
    let page_h = (h - hdr_h).max(100);
    let overlay_top = match st.mode.as_str() {
        "standard" => render_standard(
            surf, text, st, &pal, scale, 0, page_y, main_w, page_h, docked, mx, my,
            pressed_ref, flash_ref, &mut hits,
        ),
        "scientific" => render_scientific(
            surf, text, st, &pal, scale, 0, page_y, main_w, page_h, docked, mx, my,
            pressed_ref, flash_ref, &mut hits,
        ),
        "programmer" => render_programmer(
            surf, text, st, &pal, scale, 0, page_y, main_w, page_h, docked, mx, my,
            pressed_ref, flash_ref, &mut hits,
        ),
        "converter" => render_converter(
            surf, text, st, &pal, scale, 0, page_y, main_w, page_h, mx, my,
            pressed_ref, flash_ref, &mut hits,
        ),
        "currency" => render_currency(
            surf, text, st, &pal, scale, 0, page_y, main_w, page_h, mx, my,
            pressed_ref, flash_ref, &mut hits,
        ),
        _ => page_y,
    };

    // -----------------------------------------------------------------------
    // Docked Side Panel (right column)
    // -----------------------------------------------------------------------
    if docked {
        render_side_panel(
            surf, text, st, &pal, scale, main_w, 0, dock_w, h, true,
            if overlay_blocking { (-100, -100) } else { st.mouse_pos },
            &mut hits,
        );
    }

    // -----------------------------------------------------------------------
    // Overlay Side Panel (narrow History / Memory drawer)
    // -----------------------------------------------------------------------
    if let Some(ref tab) = st.overlay_panel.clone() {
        let prev_tab = st.dock_tab.clone();
        st.dock_tab = tab.clone();
        surf.blend_rect(0, 0, main_w, overlay_top, (0, 0, 0), 80);
        hits.push(HitRect {
            x: 0, y: 0, w: main_w, h: overlay_top,
            action: HitAction::CloseOverlay, enabled: true, key_id: None,
        });
        render_side_panel(
            surf, text, st, &pal, scale, 0, overlay_top, main_w, h - overlay_top, false,
            st.mouse_pos, &mut hits,
        );
        st.dock_tab = prev_tab;
    }

    // -----------------------------------------------------------------------
    // Popups (Trig / Func / Bitwise / Bitshift / Layouts / Units / Currency / ContextMenu)
    // -----------------------------------------------------------------------
    if st.popup != PopupKind::None {
        hits.push(HitRect {
            x: 0, y: 0, w, h,
            action: HitAction::CloseOverlay, enabled: true, key_id: None,
        });
        render_popup(surf, text, st, &pal, scale, w, h, &mut hits);
    }

    // -----------------------------------------------------------------------
    // Navigation Drawer (256 logical px wide over dim shade)
    // -----------------------------------------------------------------------
    if st.nav_open {
        surf.blend_rect(0, 0, w, h, (0, 0, 0), 100);
        hits.push(HitRect {
            x: 0, y: 0, w, h,
            action: HitAction::MenuClose, enabled: true, key_id: None,
        });
        render_nav(surf, text, st, &pal, scale, w, h, &mut hits);
    }

    // -----------------------------------------------------------------------
    // Help / About Modal (F1 or Nav -> About)
    // -----------------------------------------------------------------------
    if st.about_open {
        surf.blend_rect(0, 0, w, h, (0, 0, 0), 140);
        hits.push(HitRect {
            x: 0, y: 0, w, h,
            action: HitAction::CloseAbout, enabled: true, key_id: None,
        });
        render_about(surf, text, &pal, scale, w, h, st.mouse_pos, &mut hits);
    }

    // -----------------------------------------------------------------------
    // Hover tooltip (floating Soft Fluent pill above page body)
    // -----------------------------------------------------------------------
    if let Some((anchor_cx, tip_y, tip_txt)) = tooltip {
        let tpad_x = px(10.0, scale);
        let tpad_y = px(5.0, scale);
        let tw = text.measure_width(tip_txt, 11.5, scale, FontRole::UiRegular);
        let (_, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let box_w = tw + 2 * tpad_x;
        let box_h = lh + 2 * tpad_y;
        let margin = px(6.0, scale);
        let bx = (anchor_cx - box_w / 2).clamp(margin, (w - box_w - margin).max(margin));
        let by = tip_y.clamp(margin, (h - box_h - margin).max(margin));
        let r_tip = ModernTokens::radius_px(8, box_w, box_h, scale);
        fill_rounded_rect(surf, bx, by, box_w, box_h, r_tip, pal.tok.card2);
        stroke_rounded_rect(surf, bx, by, box_w, box_h, r_tip, bw, pal.tok.border_strong);
        draw_centered_text(
            surf, text, bx, by, box_w, box_h, tip_txt, 11.5, scale, FontRole::UiRegular, pal.tok.text,
        );
    }

    hits
}

// ===========================================================================
// Standard Page
// ===========================================================================

#[allow(clippy::too_many_arguments)]
fn render_standard(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    px0: i32,
    py0: i32,
    pw: i32,
    ph: i32,
    docked: bool,
    mx: i32,
    my: i32,
    pressed: Option<&str>,
    flash: Option<&str>,
    hits: &mut Vec<HitRect>,
) -> i32 {
    let mem_h = if st.compact { 0 } else { px(36.0, scale) };
    let rem = (ph - mem_h).max(100);
    let disp_min = px(13.5 + 44.0 * 0.72 + 28.0, scale);
    let disp_h = (rem * 3 / 13).max(disp_min);
    let key_h = (rem - disp_h).max(80);

    let val_raw = st.std_calc.display();
    let val_txt = if st.std_calc.error.is_some() {
        i18n::tr_dyn(&val_raw).into_owned()
    } else {
        val_raw
    };
    let expr_txt = st.std_calc.expression();
    st.last_display_rect =
        draw_display(surf, text, pal, scale, px0, py0, pw, disp_h, 44.0, 13.5, &val_txt, &expr_txt);

    let mem_y = py0 + disp_h;
    let err = st.std_calc.error.is_some();
    let has_mem = !st.std_calc.memory.items.is_empty();

    if !st.compact {
        draw_memory_strip(
            surf, text, pal, scale, px0, mem_y, pw, mem_h, has_mem, err, docked,
            mx, my, pressed, flash, hits,
        );
    }

    let kp_y = mem_y + mem_h + px(2.0, scale);
    let rows: [[KeyCell<'_>; 4]; 6] = [
        [
            ("pct", "%", None, BtnKind::Op, 0.32),
            ("ce", "CE", None, BtnKind::Op, 0.28),
            ("clr", "C", None, BtnKind::Op, 0.30),
            ("bs", "", Some("backspace"), BtnKind::Op, 0.36),
        ],
        [
            ("recip", "1/x", None, BtnKind::Op, 0.30),
            ("sqr", "x²", None, BtnKind::Op, 0.32),
            ("sqrt", "²√x", None, BtnKind::Op, 0.32),
            ("div", DIVIDE_SIGN, None, BtnKind::Op, 0.36),
        ],
        [
            ("7", "7", None, BtnKind::Num, 0.36),
            ("8", "8", None, BtnKind::Num, 0.36),
            ("9", "9", None, BtnKind::Num, 0.36),
            ("mul", TIMES_SIGN, None, BtnKind::Op, 0.36),
        ],
        [
            ("4", "4", None, BtnKind::Num, 0.36),
            ("5", "5", None, BtnKind::Num, 0.36),
            ("6", "6", None, BtnKind::Num, 0.36),
            ("sub", MINUS_SIGN, None, BtnKind::Op, 0.36),
        ],
        [
            ("1", "1", None, BtnKind::Num, 0.36),
            ("2", "2", None, BtnKind::Num, 0.36),
            ("3", "3", None, BtnKind::Num, 0.36),
            ("add", "+", None, BtnKind::Op, 0.36),
        ],
        [
            ("neg", "±", None, BtnKind::Num, 0.36),
            ("0", "0", None, BtnKind::Num, 0.36),
            ("point", ".", None, BtnKind::Num, 0.36),
            ("eq", "=", None, BtnKind::Eq, 0.38),
        ],
    ];
    let pad_x = px(10.0, scale);
    let pad_b = px(10.0, scale);
    let gap = px(if st.compact { 4.0 } else { 6.0 }, scale);
    let inner_w = (pw - 2 * pad_x - 3 * gap).max(16);
    let inner_h = (key_h - px(2.0, scale) - pad_b - 5 * gap).max(24);
    for (r, row) in rows.iter().enumerate() {
        let by = kp_y + (inner_h * r as i32) / 6 + (r as i32) * gap;
        let by2 = kp_y + (inner_h * (r as i32 + 1)) / 6 + (r as i32) * gap;
        let bh = (by2 - by).max(1);
        for (c, (id, lab, icon, kind, ratio)) in row.iter().enumerate() {
            let bx = px0 + pad_x + (inner_w * c as i32) / 4 + (c as i32) * gap;
            let bx2 = px0 + pad_x + (inner_w * (c as i32 + 1)) / 4 + (c as i32) * gap;
            let bw = (bx2 - bx).max(1);
            let en = if err {
                matches!(*id, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "ce" | "clr" | "bs" | "eq")
            } else {
                true
            };
            let maxpx = if lab.chars().count() <= 1 { 36.0 } else { 26.0 };
            let hov = en && mx >= bx && mx < bx + bw && my >= by && my < by + bh;
            let down = en && (pressed == Some(*id) || flash == Some(*id));
            draw_key_button(
                surf, text, pal, scale, bx, by, bw, bh, lab, *icon, *kind, *ratio, Some(maxpx),
                None, en, false, None, hov, down,
            );
            hits.push(HitRect {
                x: bx, y: by, w: bw, h: bh,
                action: HitAction::Key((*id).into()), enabled: en, key_id: Some((*id).into()),
            });
        }
    }
    mem_y
}

// ===========================================================================
// Scientific Page
// ===========================================================================

/// Label slot of a dropdown pill: wide enough for the bold (active) label, so the
/// chevron never overlaps the text and the pill keeps one width in both states.
pub(crate) fn drop_label_width(text: &mut TextEngine, label: &str, scale: f32) -> i32 {
    let regular = text.measure_width(label, 13.0, scale, FontRole::UiRegular);
    let bold = text.measure_width(label, 13.0, scale, FontRole::UiBold);
    regular.max(bold)
}

/// Full width of a dropdown pill (icon + label + chevron + padding).
fn drop_button_width(text: &mut TextEngine, label: &str, scale: f32) -> i32 {
    drop_label_width(text, label, scale) + px(58.0, scale)
}

#[allow(clippy::too_many_arguments)]
fn draw_drop_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rh: i32,
    max_w: i32,
    label: &str,
    lead_icon: &str,
    enabled: bool,
    active: bool,
    hover: bool,
    down: bool,
) -> i32 {
    let nat_tw = drop_label_width(text, label, scale);
    let nat_w = nat_tw + px(58.0, scale);
    let w = nat_w.min(max_w.max(px(64.0, scale)));
    let text_avail = (w - px(54.0, scale)).max(16);
    let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
    let fsz = fit_logical_size(text, label, text_avail, 13.0, 9.0, scale, role);
    let tw = text.measure_width(label, fsz, scale, role).min(text_avail);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_pill, w, rh, scale);
    let bg = if !enabled {
        pal.key_disabled_bg
    } else if active {
        pal.tok.accent_soft
    } else if down {
        pal.flat_press
    } else if hover {
        pal.tok.hover
    } else {
        pal.tok.key_op
    };
    let bcol = if !enabled {
        pal.tok.border
    } else if active {
        pal.tok.accent
    } else if hover || down {
        pal.tok.border_strong
    } else {
        pal.tok.border
    };
    let fg = if !enabled {
        pal.disabled
    } else if active {
        pal.accent_light
    } else {
        pal.tok.text
    };
    fill_rounded_rect(surf, rx, ry, w, rh, rad, bg);
    stroke_rounded_rect(surf, rx, ry, w, rh, rad, bw, bcol);
    draw_icon(surf, lead_icon, rx + px(8.0, scale), ry, px(22.0, scale), rh, scale, fg);
    draw_aligned_text(
        surf, text, rx + px(32.0, scale), ry, tw + px(4.0, scale), rh, label, fsz, scale,
        role, fg, false,
    );
    draw_icon(
        surf, "chevron", rx + px(32.0, scale) + tw + px(4.0, scale), ry, px(16.0, scale), rh,
        scale, fg,
    );
    w
}

#[allow(clippy::too_many_arguments)]
fn render_drop_tools_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    px0: i32,
    pw: i32,
    pad_x: i32,
    gap: i32,
    row_y: i32,
    row_h: i32,
    err: bool,
    mx: i32,
    my: i32,
    pressed: Option<&str>,
    tools: &[(&str, &str, &str, PopupKind)],
    hits: &mut Vec<HitRect>,
) {
    let mut tx = px0 + pad_x;
    let avail = (pw - 2 * pad_x - (tools.len().saturating_sub(1) as i32) * gap).max(128);
    let nat_ws: Vec<i32> = tools
        .iter()
        .map(|(_, lab, _, _)| drop_button_width(text, lab, scale))
        .collect();
    let nat_sum: i32 = nat_ws.iter().sum();
    for (idx, &(id, lab, ic, ref pk)) in tools.iter().enumerate() {
        let cap_w = if nat_sum <= avail {
            nat_ws[idx]
        } else {
            ((avail as i64 * nat_ws[idx] as i64) / nat_sum.max(1) as i64) as i32
        };
        let hov = !err && mx >= tx && mx < tx + cap_w && my >= row_y && my < row_y + row_h;
        let down = !err && pressed == Some(id);
        let active = st.popup == *pk;
        let w_used = draw_drop_button(
            surf, text, pal, scale, tx, row_y, row_h, cap_w, lab, ic, !err, active, hov, down,
        );
        if active {
            st.last_popup_anchor = (tx, row_y + row_h + px(4.0, scale), w_used, row_h);
        }
        hits.push(HitRect {
            x: tx, y: row_y, w: w_used, h: row_h,
            action: HitAction::Key(id.into()), enabled: !err, key_id: Some(id.into()),
        });
        tx += w_used + gap;
    }
}

#[allow(clippy::too_many_arguments)]
fn render_scientific(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    px0: i32,
    py0: i32,
    pw: i32,
    ph: i32,
    docked: bool,
    mx: i32,
    my: i32,
    pressed: Option<&str>,
    flash: Option<&str>,
    hits: &mut Vec<HitRect>,
) -> i32 {
    let ang_h = px(32.0, scale);
    let mem_h = px(34.0, scale);
    let tools_h = px(34.0, scale);
    let rem = (ph - ang_h - mem_h - tools_h).max(120);
    let disp_min = px(13.5 + 42.0 * 0.72 + 26.0, scale);
    let disp_h = (rem * 3 / 13).max(disp_min);
    let key_h = (rem - disp_h).max(100);

    let val_raw = st.sci_calc.display();
    let val_txt = if st.sci_calc.error.is_some() {
        i18n::tr_dyn(&val_raw).into_owned()
    } else {
        val_raw
    };
    let expr_txt = st.sci_calc.expression();
    st.last_display_rect =
        draw_display(surf, text, pal, scale, px0, py0, pw, disp_h, 42.0, 13.5, &val_txt, &expr_txt);

    let pad_x = px(10.0, scale);
    let pad_b = px(10.0, scale);
    let gap = px(5.0, scale);
    let err = st.sci_calc.error.is_some();
    let has_mem = !st.sci_calc.memory.items.is_empty();

    // Angle + F-E rounded pill toggles
    let ang_y = py0 + disp_h;
    let pill_h = (ang_h - px(4.0, scale)).max(px(22.0, scale));
    let bw_stroke = (1.0 * scale).round().max(1.0) as i32;
    let mut ax = px0 + pad_x;
    for (id, lab, chk) in [
        ("angle", st.sci_calc.angle.as_str(), false),
        ("fe", "F-E", st.sci_calc.fe),
    ] {
        let bw = px(58.0, scale);
        let hov = mx >= ax && mx < ax + bw && my >= ang_y && my < ang_y + pill_h;
        let down = pressed == Some(id) || flash == Some(id);
        let rad = ModernTokens::radius_px(pal.tok.r_pill, bw, pill_h, scale);
        let bg = if chk {
            pal.tok.accent_soft
        } else if down {
            pal.flat_press
        } else if hov {
            pal.tok.hover
        } else {
            pal.tok.key_op
        };
        let bcol = if chk {
            pal.tok.accent
        } else if hov || down {
            pal.tok.border_strong
        } else {
            pal.tok.border
        };
        let fg = if chk { pal.accent_light } else { pal.tok.text };
        fill_rounded_rect(surf, ax, ang_y, bw, pill_h, rad, bg);
        stroke_rounded_rect(surf, ax, ang_y, bw, pill_h, rad, bw_stroke, bcol);
        draw_centered_text(
            surf, text, ax, ang_y, bw, pill_h, lab, 12.5, scale, FontRole::UiBold, fg,
        );
        hits.push(HitRect {
            x: ax, y: ang_y, w: bw, h: pill_h,
            action: HitAction::Key(id.into()), enabled: true, key_id: Some(id.into()),
        });
        ax += bw + gap;
    }

    // Compact rounded Memory strip
    let mem_y = ang_y + ang_h;
    draw_memory_strip(
        surf, text, pal, scale, px0, mem_y, pw, mem_h, has_mem, err, docked,
        mx, my, pressed, flash, hits,
    );

    // Tools row: Trigonometry + Function rounded pills
    let tools_y = mem_y + mem_h;
    let th = (tools_h - px(4.0, scale)).max(px(24.0, scale));
    let tools = [
        ("trig", i18n::tr("Trigonometry"), "trig", PopupKind::SciTrig),
        ("func", i18n::tr("Function"), "function", PopupKind::SciFunc),
    ];
    render_drop_tools_row(
        surf, text, st, pal, scale, px0, pw, pad_x, gap, tools_y, th, err, mx, my, pressed,
        &tools, hits,
    );

    // 7x5 keypad
    let kp_y = tools_y + tools_h;
    let clr_lab = if st.sci_calc.entering() { "CE" } else { "C" };
    let lpar_lab = if st.sci_calc.open_parens() > 0 {
        format!("({}", subscript_num(st.sci_calc.open_parens()))
    } else {
        "(".to_string()
    };
    let s2 = st.sci_second;
    let rows: [[KeyCell<'_>; 5]; 7] = [
        [
            ("second", "2nd", None, BtnKind::Op, 0.30),
            ("pi", "π", None, BtnKind::Op, 0.36),
            ("e", "e", None, BtnKind::Op, 0.36),
            ("clr", clr_lab, None, BtnKind::Op, if clr_lab.len() <= 1 { 0.36 } else { 0.30 }),
            ("bs", "", Some("backspace"), BtnKind::Op, 0.36),
        ],
        [
            ("sqr", if s2 { "x³" } else { "x²" }, None, BtnKind::Op, 0.30),
            ("recip", "1/x", None, BtnKind::Op, 0.30),
            ("abs", "|x|", None, BtnKind::Op, 0.30),
            ("exp", "exp", None, BtnKind::Op, 0.30),
            ("mod", "mod", None, BtnKind::Op, 0.30),
        ],
        [
            ("sqrt", if s2 { "∛x" } else { "²√x" }, None, BtnKind::Op, 0.30),
            ("lpar", &lpar_lab, None, BtnKind::Op, 0.36),
            ("rpar", ")", None, BtnKind::Op, 0.36),
            ("fact", "n!", None, BtnKind::Op, 0.30),
            ("div", DIVIDE_SIGN, None, BtnKind::Op, 0.36),
        ],
        [
            ("pow", if s2 { "ʸ√x" } else { "xʸ" }, None, BtnKind::Op, 0.30),
            ("7", "7", None, BtnKind::Num, 0.36),
            ("8", "8", None, BtnKind::Num, 0.36),
            ("9", "9", None, BtnKind::Num, 0.36),
            ("mul", TIMES_SIGN, None, BtnKind::Op, 0.36),
        ],
        [
            ("exp10", if s2 { "2ˣ" } else { "10ˣ" }, None, BtnKind::Op, 0.30),
            ("4", "4", None, BtnKind::Num, 0.36),
            ("5", "5", None, BtnKind::Num, 0.36),
            ("6", "6", None, BtnKind::Num, 0.36),
            ("sub", MINUS_SIGN, None, BtnKind::Op, 0.36),
        ],
        [
            ("log", if s2 { "logᵧx" } else { "log" }, None, BtnKind::Op, 0.30),
            ("1", "1", None, BtnKind::Num, 0.36),
            ("2", "2", None, BtnKind::Num, 0.36),
            ("3", "3", None, BtnKind::Num, 0.36),
            ("add", "+", None, BtnKind::Op, 0.36),
        ],
        [
            ("ln", if s2 { "eˣ" } else { "ln" }, None, BtnKind::Op, 0.30),
            ("neg", "±", None, BtnKind::Num, 0.36),
            ("0", "0", None, BtnKind::Num, 0.36),
            ("point", ".", None, BtnKind::Num, 0.36),
            ("eq", "=", None, BtnKind::Eq, 0.38),
        ],
    ];
    let inner_w = (pw - 2 * pad_x - 4 * gap).max(20);
    let inner_h = (key_h - pad_b - 6 * gap).max(28);
    for (r, row) in rows.iter().enumerate() {
        let by = kp_y + (inner_h * r as i32) / 7 + (r as i32) * gap;
        let by2 = kp_y + (inner_h * (r as i32 + 1)) / 7 + (r as i32) * gap;
        let bh = (by2 - by).max(1);
        for (c, (id, lab, icon, kind, ratio)) in row.iter().enumerate() {
            let bx = px0 + pad_x + (inner_w * c as i32) / 5 + (c as i32) * gap;
            let bx2 = px0 + pad_x + (inner_w * (c as i32 + 1)) / 5 + (c as i32) * gap;
            let bw = (bx2 - bx).max(1);
            let en = if err {
                matches!(*id, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "clr" | "bs" | "eq")
            } else {
                true
            };
            let chk = *id == "second" && st.sci_second;
            let maxpx = if lab.chars().count() <= 1 { 34.0 } else { 24.0 };
            let hov = en && mx >= bx && mx < bx + bw && my >= by && my < by + bh;
            let down = en && (pressed == Some(*id) || flash == Some(*id));
            draw_key_button(
                surf, text, pal, scale, bx, by, bw, bh, lab, *icon, *kind, *ratio, Some(maxpx),
                None, en, chk, None, hov, down,
            );
            hits.push(HitRect {
                x: bx, y: by, w: bw, h: bh,
                action: HitAction::Key((*id).into()), enabled: en, key_id: Some((*id).into()),
            });
        }
    }
    mem_y
}

// ===========================================================================
// Programmer Page
// ===========================================================================

#[allow(clippy::too_many_arguments)]
fn render_programmer(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    px0: i32,
    py0: i32,
    pw: i32,
    ph: i32,
    docked: bool,
    mx: i32,
    my: i32,
    pressed: Option<&str>,
    flash: Option<&str>,
    hits: &mut Vec<HitRect>,
) -> i32 {
    let pad_x = px(10.0, scale);
    let pad_b = px(10.0, scale);
    let row_h = px(25.0, scale);
    let bin_txt = if st.prog_calc.error.is_some() {
        String::new()
    } else {
        st.prog_calc.in_base("BIN")
    };
    let bin_lines = if text.measure_width(&bin_txt, 10.0, scale, FontRole::UiRegular)
        > (pw - px(90.0, scale)).max(40)
    {
        2
    } else {
        1
    };
    let bases_h = row_h * (3 + bin_lines) + px(14.0, scale);
    let wide = st.prog_cur_layout != "narrow";
    let tool_h = px(34.0, scale);
    let tool2_h = if wide { 0 } else { px(34.0, scale) };
    let rem = (ph - bases_h - tool_h - tool2_h).max(120);
    let disp_min = px(13.5 + 38.0 * 0.72 + 24.0, scale);
    let disp_h = (rem * 2 / 12).max(disp_min);
    let pad_h = (rem - disp_h).max(100);

    let val_raw = st.prog_calc.display();
    let val_txt = if st.prog_calc.error.is_some() {
        i18n::tr_dyn(&val_raw).into_owned()
    } else {
        val_raw
    };
    let expr_txt = st.prog_calc.expression();
    st.last_display_rect =
        draw_display(surf, text, pal, scale, px0, py0, pw, disp_h, 38.0, 13.5, &val_txt, &expr_txt);

    // BaseRows: HEX / DEC / OCT / BIN inside a rounded Soft Fluent card
    let bases_y = py0 + disp_h;
    let bx_card = px0 + pad_x;
    let bw_card = (pw - 2 * pad_x).max(32);
    let bh_card = (bases_h - px(6.0, scale)).max(24);
    let bw_stroke = (1.0 * scale).round().max(1.0) as i32;
    let r_bases = ModernTokens::radius_px(pal.tok.r_card, bw_card, bh_card, scale);
    fill_rounded_rect(surf, bx_card, bases_y, bw_card, bh_card, r_bases, pal.track);
    stroke_rounded_rect(surf, bx_card, bases_y, bw_card, bh_card, r_bases, bw_stroke, pal.tok.border);

    let row_inset = px(4.0, scale);
    for (i, b) in BASE_ORDER.iter().enumerate() {
        let ry = bases_y + px(4.0, scale) + (i as i32) * row_h;
        let rh = row_h * if i == 3 { bin_lines } else { 1 };
        let active = st.prog_calc.base == *b;
        let rrx = bx_card + row_inset;
        let rrw = (bw_card - 2 * row_inset).max(16);
        let hov = mx >= rrx && mx < rrx + rrw && my >= ry && my < ry + rh;
        let r_row = ModernTokens::radius_px(7, rrw, rh, scale);
        if active {
            fill_rounded_rect(surf, rrx, ry, rrw, rh, r_row, pal.tok.accent_soft);
        } else if hov {
            fill_rounded_rect(surf, rrx, ry, rrw, rh, r_row, pal.tok.hover);
        }
        if active {
            let bar_w = px(pal.tok.accent_bar_w as f32, scale).max(3);
            let bar_h = (rh - px(8.0, scale)).max(4);
            fill_rounded_rect(
                surf,
                rrx + px(3.0, scale),
                ry + (rh - bar_h) / 2,
                bar_w,
                bar_h,
                bar_w / 2,
                pal.tok.accent,
            );
        }
        draw_aligned_text(
            surf, text, rrx + px(13.0, scale), ry, px(40.0, scale), row_h, b, 12.5, scale,
            if active { FontRole::UiBold } else { FontRole::UiRegular },
            if active { pal.accent_light } else { pal.tok.muted },
            false,
        );
        let txt = if st.prog_calc.error.is_some() {
            String::new()
        } else {
            st.prog_calc.in_base(b)
        };
        let vx = rrx + px(56.0, scale);
        let vw = (rrw - px(64.0, scale)).max(20);
        let (sz, shown) = if i == 3 && bin_lines == 2 {
            wrap_fit(text, &txt, (vw, rh), 14.0, 9.5, scale, FontRole::UiRegular)
        } else {
            (fit_logical_size(text, &txt, vw, 14.0, 7.0, scale, FontRole::UiRegular), txt)
        };
        draw_aligned_text(
            surf, text, vx, ry, vw, rh, &shown, sz, scale,
            if active { FontRole::UiBold } else { FontRole::UiRegular },
            pal.tok.text, false,
        );
        hits.push(HitRect {
            x: rrx, y: ry, w: rrw, h: rh,
            action: HitAction::SelectBase((*b).into()), enabled: true, key_id: None,
        });
    }

    let gap = px(5.0, scale);
    let err = st.prog_calc.error.is_some();
    let has_mem = !st.prog_calc.memory.items.is_empty();

    // Tool row 1 (rounded segmented strip)
    let tool_y = bases_y + bases_h;
    let t1_h = (tool_h - px(4.0, scale)).max(px(24.0, scale));
    let mut tool_items: Vec<ProgToolItem<'_>> = Vec::new();
    if st.prog_cur_layout != "bits" {
        tool_items.push(("keypad_full", String::new(), Some("keypad"), 1, true, st.prog_pad_index == 0));
        tool_items.push(("keypad_bits", String::new(), Some("bits"), 1, true, st.prog_pad_index == 1));
    }
    if !wide {
        tool_items.push(("word", st.prog_calc.word.clone(), None, 2, !err, false));
    } else {
        for wd in WORD_ORDER {
            let id = match wd {
                "QWORD" => "wsel_QWORD",
                "DWORD" => "wsel_DWORD",
                "WORD" => "wsel_WORD",
                _ => "wsel_BYTE",
            };
            tool_items.push((id, wd.to_string(), None, 2, !err, st.prog_calc.word == wd));
        }
    }
    tool_items.push(("ms", "MS".into(), None, 1, !err, false));
    tool_items.push(("mlist", "M˅".into(), None, 1, has_mem && !docked, false));

    let total_wt: i32 = tool_items.iter().map(|x| x.3).sum();
    let t_gap = px(4.0, scale);
    let avail_tw = (pw - 2 * pad_x - (tool_items.len() as i32 - 1) * t_gap).max(20);
    let mut cur_wt = 0i32;
    for (i, (id, lab, icon, wt, en, chk)) in tool_items.iter().enumerate() {
        let bx = px0 + pad_x + (avail_tw * cur_wt) / total_wt + (i as i32) * t_gap;
        cur_wt += *wt;
        let bx2 = px0 + pad_x + (avail_tw * cur_wt) / total_wt + (i as i32) * t_gap;
        let bw = (bx2 - bx).max(1);
        let hov = *en && mx >= bx && mx < bx + bw && my >= tool_y && my < tool_y + t1_h;
        let down = *en && (pressed == Some(*id) || flash == Some(*id));
        draw_key_button(
            surf, text, pal, scale, bx, tool_y, bw, t1_h, lab, *icon,
            BtnKind::Flat, 0.44, Some(13.0), None, *en, *chk, None, hov, down,
        );
        hits.push(HitRect {
            x: bx, y: tool_y, w: bw, h: t1_h,
            action: HitAction::Key((*id).into()), enabled: *en, key_id: Some((*id).into()),
        });
    }

    // Tool row 2 (narrow only: Bitwise + Bit shift pill dropdowns)
    if !wide {
        let t2y = tool_y + tool_h;
        let t2h = (tool2_h - px(4.0, scale)).max(px(24.0, scale));
        let tools2 = [
            ("bitwise", i18n::tr("Bitwise"), "bitwise", PopupKind::ProgBitwise),
            ("bitshift", i18n::tr("Bit shift"), "bitshift", PopupKind::ProgBitshift),
        ];
        render_drop_tools_row(
            surf, text, st, pal, scale, px0, pw, pad_x, gap, t2y, t2h, err, mx, my, pressed,
            &tools2, hits,
        );
    }

    // Padrow: keypad and/or bitpad
    let pad_y = tool_y + tool_h + tool2_h;
    let both = st.prog_cur_layout == "bits";
    let (kp_x, kp_w, bp_x, bp_w) = if both {
        let kw = (pw - gap) * 7 / 13;
        (px0, kw, px0 + kw + gap, pw - kw - gap)
    } else if st.prog_pad_index == 0 {
        (px0, pw, 0, 0)
    } else {
        (0, 0, px0, pw)
    };

    if kp_w > 0 {
        let rot = matches!(st.prog_calc.shift_mode.as_str(), "rotate" | "rotate_carry");
        let lsh_lab = if rot { "RoL" } else { "<<" };
        let rsh_lab = if rot { "RoR" } else { ">>" };
        let clr_lab = if st.prog_calc.entering() { "CE" } else { "C" };
        let lpar_lab = if st.prog_calc.open_parens() > 0 {
            format!("({}", st.prog_calc.open_parens())
        } else {
            "(".to_string()
        };
        let rows: [[KeyCell<'_>; 5]; 6] = [
            [
                ("A", "A", None, BtnKind::Num, 0.36),
                ("lsh", lsh_lab, None, BtnKind::Op, 0.30),
                ("rsh", rsh_lab, None, BtnKind::Op, 0.30),
                ("clr", clr_lab, None, BtnKind::Op, 0.30),
                ("bs", "", Some("backspace"), BtnKind::Op, 0.36),
            ],
            [
                ("B", "B", None, BtnKind::Num, 0.36),
                ("lpar", &lpar_lab, None, BtnKind::Op, 0.36),
                ("rpar", ")", None, BtnKind::Op, 0.36),
                ("mod", "%", None, BtnKind::Op, 0.36),
                ("div", DIVIDE_SIGN, None, BtnKind::Op, 0.36),
            ],
            [
                ("C", "C", None, BtnKind::Num, 0.36),
                ("7", "7", None, BtnKind::Num, 0.36),
                ("8", "8", None, BtnKind::Num, 0.36),
                ("9", "9", None, BtnKind::Num, 0.36),
                ("mul", TIMES_SIGN, None, BtnKind::Op, 0.36),
            ],
            [
                ("D", "D", None, BtnKind::Num, 0.36),
                ("4", "4", None, BtnKind::Num, 0.36),
                ("5", "5", None, BtnKind::Num, 0.36),
                ("6", "6", None, BtnKind::Num, 0.36),
                ("sub", MINUS_SIGN, None, BtnKind::Op, 0.36),
            ],
            [
                ("E", "E", None, BtnKind::Num, 0.36),
                ("1", "1", None, BtnKind::Num, 0.36),
                ("2", "2", None, BtnKind::Num, 0.36),
                ("3", "3", None, BtnKind::Num, 0.36),
                ("add", "+", None, BtnKind::Op, 0.36),
            ],
            [
                ("F", "F", None, BtnKind::Num, 0.36),
                ("neg", "±", None, BtnKind::Num, 0.36),
                ("0", "0", None, BtnKind::Num, 0.36),
                ("point", ".", None, BtnKind::Num, 0.36),
                ("eq", "=", None, BtnKind::Eq, 0.38),
            ],
        ];
        let ncols = if wide { 7 } else { 5 };
        let col_off = if wide { 2 } else { 0 };
        let kp_left = pad_x;
        let kp_right = if both { px(4.0, scale) } else { pad_x };
        let inner_w = (kp_w - kp_left - kp_right - (ncols - 1) * gap).max(20);
        let inner_h = (pad_h - pad_b - 5 * gap).max(24);

        if wide {
            let bitwise = ["AND", "OR", "NOT", "NAND", "NOR", "XOR"];
            for (r, op_name) in bitwise.iter().enumerate() {
                let by = pad_y + (inner_h * r as i32) / 6 + (r as i32) * gap;
                let by2 = pad_y + (inner_h * (r as i32 + 1)) / 6 + (r as i32) * gap;
                let bh = (by2 - by).max(1);
                let bx = kp_x + kp_left;
                let bx2 = kp_x + kp_left + inner_w / ncols;
                let bw = (bx2 - bx).max(1);
                let hov = !err && mx >= bx && mx < bx + bw && my >= by && my < by + bh;
                let down = !err && (pressed == Some(*op_name) || flash == Some(*op_name));
                draw_key_button(
                    surf, text, pal, scale, bx, by, bw, bh, op_name, None,
                    BtnKind::Op, 0.30, Some(15.0), Some("NAND"), !err, false, None, hov, down,
                );
                hits.push(HitRect {
                    x: bx, y: by, w: bw, h: bh,
                    action: HitAction::Key((*op_name).into()), enabled: !err,
                    key_id: Some((*op_name).into()),
                });
            }
            let shifts = [
                ("arithmetic", i18n::tr("Arithmetic\nshift")),
                ("logical", i18n::tr("Logical\nshift")),
                ("rotate", i18n::tr("Rotate\ncircular")),
                ("rotate_carry", i18n::tr("Rotate\nthrough carry")),
            ];
            let shift_fit_ref = shifts
                .iter()
                .map(|(_, l)| *l)
                .max_by_key(|l| {
                    l.split('\n')
                        .map(|part| text.measure_width(part, 13.0, scale, FontRole::UiRegular))
                        .max()
                        .unwrap_or(0)
                });
            let shift_inner_h = (pad_h - pad_b - 3 * gap).max(24);
            let bx = kp_x + kp_left + inner_w / ncols + gap;
            let bx2 = kp_x + kp_left + (inner_w * 2) / ncols + gap;
            let bw = (bx2 - bx).max(1);
            for (i, (sm, lab)) in shifts.iter().enumerate() {
                let by = pad_y + (shift_inner_h * i as i32) / 4 + (i as i32) * gap;
                let by2 = pad_y + (shift_inner_h * (i as i32 + 1)) / 4 + (i as i32) * gap;
                let bh = (by2 - by).max(1);
                let chk = st.prog_calc.shift_mode == *sm;
                let hov = mx >= bx && mx < bx + bw && my >= by && my < by + bh;
                draw_key_button(
                    surf, text, pal, scale, bx, by, bw, bh, lab, None,
                    BtnKind::Op, 0.25, Some(13.0), shift_fit_ref, true, chk,
                    None, hov, false,
                );
                hits.push(HitRect {
                    x: bx, y: by, w: bw, h: bh,
                    action: HitAction::SetShift((*sm).into()), enabled: true, key_id: None,
                });
            }
        }

        for (r, row) in rows.iter().enumerate() {
            let by = pad_y + (inner_h * r as i32) / 6 + (r as i32) * gap;
            let by2 = pad_y + (inner_h * (r as i32 + 1)) / 6 + (r as i32) * gap;
            let bh = (by2 - by).max(1);
            for (c, (id, lab, icon, kind, ratio)) in row.iter().enumerate() {
                let col = c as i32 + col_off;
                let bx = kp_x + kp_left + (inner_w * col) / ncols + col * gap;
                let bx2 = kp_x + kp_left + (inner_w * (col + 1)) / ncols + col * gap;
                let bw = (bx2 - bx).max(1);
                let en = if *id == "point" {
                    false
                } else if id.len() == 1 && "23456789ABCDEF".contains(id) {
                    st.prog_calc.digit_allowed(id.chars().next().unwrap())
                } else if err {
                    matches!(*id, "0" | "1" | "clr" | "bs" | "eq")
                } else {
                    true
                };
                let maxpx = if lab.chars().count() <= 1 { 34.0 } else { 24.0 };
                let hov = en && mx >= bx && mx < bx + bw && my >= by && my < by + bh;
                let down = en && (pressed == Some(*id) || flash == Some(*id));
                draw_key_button(
                    surf, text, pal, scale, bx, by, bw, bh, lab, *icon, *kind, *ratio, Some(maxpx),
                    None, en, false, None, hov, down,
                );
                hits.push(HitRect {
                    x: bx, y: by, w: bw, h: bh,
                    action: HitAction::Key((*id).into()), enabled: en, key_id: Some((*id).into()),
                });
            }
        }
    }

    if bp_w > 0 {
        let bp_left = if both { px(4.0, scale) } else { pad_x };
        render_bitpad(
            surf, text, st, pal, scale,
            bp_x + bp_left, pad_y, (bp_w - bp_left - pad_x).max(24), (pad_h - pad_b).max(40),
            mx, my, hits,
        );
    }

    bases_y + bases_h
}

#[allow(clippy::too_many_arguments)]
fn render_bitpad(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &AppState,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    mx: i32,
    my: i32,
    hits: &mut Vec<HitRect>,
) {
    draw_card(surf, rx, ry, rw, rh, scale, &pal.tok);

    let bits_avail = st.prog_calc.bits();
    let u = to_unsigned(st.prog_calc.value, bits_avail);
    let pad_in = px(10.0, scale);
    let ix = rx + pad_in;
    let iy = ry + pad_in;
    let iw = (rw - 2 * pad_in).max(20);
    let ih = (rh - 2 * pad_in).max(40);
    let row_h = (ih / 4).min(px(76.0, scale)).max(px(28.0, scale));
    let y0 = iy + ((ih - 4 * row_h) / 2).max(0);
    let ngap = px(10.0, scale).max(iw / 24);
    let cell = ((iw - px(8.0, scale) - 3 * ngap) / 16).max(6);
    let x0 = ix + (iw - (16 * cell + 3 * ngap)) / 2;
    let bit_h = (row_h / 2).min(px(34.0, scale)).max(px(16.0, scale));

    let fb = quantize_logical(((row_h as f32 / scale) * 0.30).min(18.0));
    let fl = quantize_logical(((row_h as f32 / scale) * 0.19).min(10.5));
    let cell_inset = px(1.0, scale);

    for i in 0..64u32 {
        let row = 3 - (i / 16) as i32;
        let col = 15 - (i % 16) as i32;
        let grp = col / 4;
        let bx = x0 + col * cell + grp * ngap;
        let by = y0 + row * row_h + px(4.0, scale);
        let en = i < bits_avail;
        let on = if en { (u >> i) & 1 } else { 0 };
        let hov = en && mx >= bx && mx < bx + cell && my >= by && my < by + bit_h;
        let tw = (cell - 2 * cell_inset).max(4);
        let r_bit = ModernTokens::radius_px(6, tw, bit_h, scale);
        if on != 0 {
            fill_rounded_rect(
                surf, bx + cell_inset, by, tw, bit_h, r_bit,
                if hov { pal.tok.hover } else { pal.tok.accent_soft },
            );
        } else if hov {
            fill_rounded_rect(surf, bx + cell_inset, by, tw, bit_h, r_bit, pal.tok.hover);
        }
        let fg = if !en {
            pal.disabled
        } else if on != 0 {
            pal.accent_light
        } else {
            pal.tok.text
        };
        draw_centered_text(
            surf, text, bx, by, cell, bit_h, if on != 0 { "1" } else { "0" }, fb, scale,
            if on != 0 { FontRole::UiBold } else { FontRole::UiRegular }, fg,
        );
        if i % 4 == 0 {
            let lbl = i.to_string();
            let lw_box = px(30.0, scale);
            draw_aligned_text(
                surf, text, bx + cell - lw_box, by + bit_h + px(2.0, scale), lw_box,
                px(16.0, scale), &lbl, fl, scale, FontRole::UiRegular,
                if en { pal.tok.muted } else { pal.disabled }, true,
            );
        }
        hits.push(HitRect {
            x: bx, y: by, w: cell, h: bit_h,
            action: HitAction::ToggleBit(i), enabled: en, key_id: None,
        });
    }
}

// ===========================================================================
// Converter & Currency Pages
// ===========================================================================

#[allow(clippy::too_many_arguments)]
fn draw_unit_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rh: i32,
    max_w: i32,
    label: &str,
    enabled: bool,
    hover: bool,
    down: bool,
) -> i32 {
    let fsz = fit_logical_size(
        text,
        label,
        (max_w - px(44.0, scale)).max(24),
        13.5,
        9.5,
        scale,
        FontRole::UiBold,
    );
    let tw = text.measure_width(label, fsz, scale, FontRole::UiBold);
    let w = (tw + px(42.0, scale)).min(max_w.max(px(64.0, scale)));
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_pill, w, rh, scale);
    let bg = if !enabled {
        pal.key_disabled_bg
    } else if down {
        pal.flat_press
    } else if hover {
        pal.tok.hover
    } else {
        pal.tok.key_op
    };
    let bcol = if enabled && (hover || down) {
        pal.tok.border_strong
    } else {
        pal.tok.border
    };
    let fg = if enabled { pal.tok.text } else { pal.disabled };
    fill_rounded_rect(surf, rx, ry, w, rh, rad, bg);
    stroke_rounded_rect(surf, rx, ry, w, rh, rad, bw, bcol);
    draw_aligned_text(
        surf, text, rx + px(12.0, scale), ry, (w - px(34.0, scale)).max(12), rh, label, fsz, scale,
        FontRole::UiBold, fg, false,
    );
    draw_icon(
        surf, "chevron", rx + w - px(22.0, scale), ry, px(16.0, scale), rh,
        scale, fg,
    );
    w
}

#[allow(clippy::too_many_arguments)]
fn render_converter(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    px0: i32,
    py0: i32,
    pw: i32,
    ph: i32,
    mx: i32,
    my: i32,
    pressed: Option<&str>,
    flash: Option<&str>,
    hits: &mut Vec<HitRect>,
) -> i32 {
    let pad_x = px(10.0, scale);
    let top_pad = px(4.0, scale);
    let card_gap = px(8.0, scale);
    let unit_h = px(30.0, scale);
    let card_in_pad = px(10.0, scale);
    let rem = (ph - top_pad - 2 * card_gap).max(200);
    let card_h = (rem * 5 / 22).max(px(90.0, scale));
    let kp_h = (rem - 2 * card_h).max(120);

    let vals = [st.conv.input_text(), st.conv.output_text()];
    let units = [
        i18n::tr_dyn(st.conv.src()).into_owned(),
        i18n::tr_dyn(st.conv.dst()).into_owned(),
    ];
    let cw = (pw - 2 * pad_x).max(32);
    let cx = px0 + pad_x;
    let mut y = py0 + top_pad;
    for i in 0..2 {
        draw_card(surf, cx, y, cw, card_h, scale, &pal.tok);
        let val_h = (card_h - unit_h - 2 * card_in_pad).max(26);
        let role = if i == 0 { FontRole::UiBold } else { FontRole::UiRegular };
        let max_l = 40.0f32.min((val_h as f32 / scale) * 0.85);
        let sz = fit_logical_size(text, &vals[i], (cw - px(28.0, scale)).max(20), max_l, 14.0, scale, role);
        draw_aligned_text(
            surf, text, cx + px(14.0, scale), y + px(6.0, scale), cw - px(28.0, scale), val_h,
            &vals[i], sz, scale, role, if i == 0 { pal.tok.text } else { pal.tok.muted }, false,
        );
        if i == 0 {
            st.last_display_rect = (cx, y, cw, card_h);
        } else {
            hits.push(HitRect {
                x: cx, y, w: cw, h: val_h + px(6.0, scale),
                action: HitAction::SwapValues, enabled: true, key_id: None,
            });
        }

        let uy = y + card_h - card_in_pad - unit_h;
        let ux = cx + px(12.0, scale);
        let sw_sz = px(32.0, scale);
        let max_uw = if i == 0 {
            (cw - px(24.0, scale) - sw_sz - px(8.0, scale)).max(64)
        } else {
            (cw - px(24.0, scale)).max(64)
        };
        let est_uw = (text.measure_width(&units[i], 13.5, scale, FontRole::UiBold) + px(42.0, scale)).min(max_uw);
        let hov = mx >= ux && mx < ux + est_uw && my >= uy && my < uy + unit_h;
        let used = draw_unit_button(
            surf, text, pal, scale, ux, uy, unit_h, max_uw, &units[i], true, hov, false,
        );
        if st.popup == PopupKind::ConvUnits(i) {
            st.last_popup_anchor = (ux, uy, used, unit_h);
        }
        hits.push(HitRect {
            x: ux, y: uy, w: used, h: unit_h,
            action: HitAction::OpenUnitPicker(i), enabled: true, key_id: None,
        });
        if i == 0 {
            let sx = cx + cw - px(12.0, scale) - sw_sz;
            let shov = mx >= sx && mx < sx + sw_sz && my >= uy && my < uy + unit_h;
            let sdown = pressed == Some("swap");
            draw_key_button(
                surf, text, pal, scale, sx, uy, sw_sz, unit_h, "", Some("swap"),
                BtnKind::Pill, 0.36, None, None, true, false, None, shov, sdown,
            );
            hits.push(HitRect {
                x: sx, y: uy, w: sw_sz, h: unit_h,
                action: HitAction::SwapValues, enabled: true, key_id: Some("swap".into()),
            });
        }
        y += card_h + card_gap;
    }

    render_conv_keypad(
        surf, text, pal, scale, px0, y, pw, kp_h, st.conv.negative_allowed(), false,
        mx, my, pressed, flash, hits,
    );
    py0
}

#[allow(clippy::too_many_arguments)]
fn render_currency(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    px0: i32,
    py0: i32,
    pw: i32,
    ph: i32,
    mx: i32,
    my: i32,
    pressed: Option<&str>,
    flash: Option<&str>,
    hits: &mut Vec<HitRect>,
) -> i32 {
    let pad_x = px(10.0, scale);
    let top_pad = px(4.0, scale);
    let card_gap = px(6.0, scale);
    let unit_h = px(30.0, scale);
    let card_in_pad = px(8.0, scale);
    let info_h = px(66.0, scale);
    let rem = (ph - top_pad - 3 * card_gap - info_h).max(180);
    let card_h = (rem * 5 / 22).max(px(82.0, scale));
    let kp_h = (rem - 2 * card_h).max(120);

    let sym_fmt = |code: &str, amt: String| -> String {
        if amt.is_empty() {
            return amt;
        }
        let sym = currency_symbol(code);
        if sym.is_empty() {
            amt
        } else if sym.chars().count() == 1 {
            format!("{sym}{amt}")
        } else {
            format!("{sym} {amt}")
        }
    };
    let vals = [
        sym_fmt(&st.cur.src, st.cur.input_text()),
        if st.cur.available() {
            sym_fmt(&st.cur.dst, st.cur.output_text())
        } else {
            String::new()
        },
    ];
    let names = [
        i18n::tr_dyn(currency_name(&st.cur.src)).into_owned(),
        i18n::tr_dyn(currency_name(&st.cur.dst)).into_owned(),
    ];
    let has_rec = st.cur.rec.is_some();
    let cw = (pw - 2 * pad_x).max(32);
    let cx = px0 + pad_x;
    let mut y = py0 + top_pad;
    for i in 0..2 {
        draw_card(surf, cx, y, cw, card_h, scale, &pal.tok);
        let val_h = (card_h - unit_h - 2 * card_in_pad).max(24);
        let role = if i == 0 { FontRole::UiBold } else { FontRole::UiRegular };
        let max_l = 38.0f32.min((val_h as f32 / scale) * 0.85);
        let sz = fit_logical_size(text, &vals[i], (cw - px(28.0, scale)).max(20), max_l, 14.0, scale, role);
        draw_aligned_text(
            surf, text, cx + px(14.0, scale), y + px(5.0, scale), cw - px(28.0, scale), val_h,
            &vals[i], sz, scale, role, if i == 0 { pal.tok.text } else { pal.tok.muted }, false,
        );
        if i == 0 {
            st.last_display_rect = (cx, y, cw, card_h);
        } else if st.cur.available() {
            hits.push(HitRect {
                x: cx, y, w: cw, h: val_h + px(5.0, scale),
                action: HitAction::SwapValues, enabled: true, key_id: None,
            });
        }

        let uy = y + card_h - card_in_pad - unit_h;
        let ux = cx + px(12.0, scale);
        let sw_sz = px(32.0, scale);
        let max_uw = if i == 0 {
            (cw - px(24.0, scale) - sw_sz - px(8.0, scale)).max(64)
        } else {
            (cw - px(24.0, scale)).max(64)
        };
        let est_uw = (text.measure_width(&names[i], 13.5, scale, FontRole::UiBold) + px(42.0, scale)).min(max_uw);
        let hov = has_rec && mx >= ux && mx < ux + est_uw && my >= uy && my < uy + unit_h;
        let used = draw_unit_button(
            surf, text, pal, scale, ux, uy, unit_h, max_uw, &names[i], has_rec, hov, false,
        );
        if st.popup == PopupKind::CurPicker(i) {
            st.last_popup_anchor = (ux, uy, used, unit_h);
        }
        hits.push(HitRect {
            x: ux, y: uy, w: used, h: unit_h,
            action: HitAction::OpenCurPicker(i), enabled: has_rec, key_id: None,
        });
        if i == 0 {
            let sx = cx + cw - px(12.0, scale) - sw_sz;
            let avail = st.cur.available();
            let shov = avail && mx >= sx && mx < sx + sw_sz && my >= uy && my < uy + unit_h;
            draw_key_button(
                surf, text, pal, scale, sx, uy, sw_sz, unit_h, "", Some("swap"),
                BtnKind::Pill, 0.36, None, None, avail, false, None, shov, false,
            );
            hits.push(HitRect {
                x: sx, y: uy, w: sw_sz, h: unit_h,
                action: HitAction::SwapValues, enabled: avail, key_id: Some("swap".into()),
            });
        }
        y += card_h + card_gap;
    }

    // Compact rounded rate info card + Update rates pill
    let bw_stroke = (1.0 * scale).round().max(1.0) as i32;
    let r_info = ModernTokens::radius_px(pal.tok.r_tile, cw, info_h, scale);
    fill_rounded_rect(surf, cx, y, cw, info_h, r_info, pal.track);
    stroke_rounded_rect(surf, cx, y, cw, info_h, r_info, bw_stroke, pal.tok.border);

    let link_txt = i18n::tr("Update rates");
    let upd_w = text.measure_width(link_txt, 11.5, scale, FontRole::UiBold) + px(22.0, scale);
    let upd_h = px(28.0, scale);
    let upd_x = cx + cw - px(10.0, scale) - upd_w;
    let upd_y = y + (info_h - upd_h) / 2;
    let can_upd = st.cur.status != "updating";
    let lhov = can_upd && mx >= upd_x && mx < upd_x + upd_w && my >= upd_y && my < upd_y + upd_h;
    let r_upd = ModernTokens::radius_px(pal.tok.r_pill, upd_w, upd_h, scale);
    let ubg = if !can_upd {
        pal.key_disabled_bg
    } else if lhov {
        pal.tok.accent
    } else {
        pal.tok.accent_soft
    };
    let ufg = if !can_upd {
        pal.disabled
    } else if lhov {
        pal.tok.accent_ink
    } else {
        pal.accent_light
    };
    fill_rounded_rect(surf, upd_x, upd_y, upd_w, upd_h, r_upd, ubg);
    stroke_rounded_rect(
        surf, upd_x, upd_y, upd_w, upd_h, r_upd, bw_stroke,
        if can_upd { pal.tok.accent } else { pal.tok.border },
    );
    draw_centered_text(
        surf, text, upd_x, upd_y, upd_w, upd_h, link_txt, 11.5, scale, FontRole::UiBold, ufg,
    );
    hits.push(HitRect {
        x: upd_x, y: upd_y, w: upd_w, h: upd_h,
        action: HitAction::Key("update".into()), enabled: can_upd, key_id: Some("update".into()),
    });

    let ix = cx + px(12.0, scale);
    let iw = (upd_x - ix - px(8.0, scale)).max(40);
    let line_h = px(18.0, scale);
    let rate_l = st.cur.rate_line();
    let upd_l = if let Some(ref rec) = st.cur.rec {
        if !rec.date.is_empty() {
            let upd_word = i18n::tr("Updated (cached)").split_whitespace().next().unwrap_or("Updated");
            format!("{upd_word} {}", rec.date)
        } else {
            i18n::tr("Updated (cached)").to_string()
        }
    } else {
        String::new()
    };
    let err_l = match st.cur.status.as_str() {
        "updating" => i18n::tr("Updating rates..."),
        "failed" => {
            if st.cur.rec.is_some() {
                i18n::tr(crate::engine::CURRENCY_ERR_UPDATE)
            } else {
                i18n::tr(crate::engine::CURRENCY_ERR_NONE)
            }
        }
        _ => {
            if st.cur.rec.is_none() {
                i18n::tr(crate::engine::CURRENCY_ERR_NONE)
            } else {
                ""
            }
        }
    };
    let sub1 = if !upd_l.is_empty() { upd_l.as_str() } else { err_l };
    let sub2 = if !upd_l.is_empty() { err_l } else { "" };
    let lines = currency_info_lines(
        text, &rate_l, sub1, sub2, iw, scale, ((info_h - px(8.0, scale)) / line_h).max(1) as usize,
    );
    let block_h = line_h * lines.len() as i32;
    let mut ly = y + (info_h - block_h) / 2;
    for ln in &lines {
        let col = if ln.role == FontRole::UiBold { pal.tok.text } else { pal.tok.muted };
        draw_aligned_text(surf, text, ix, ly, iw, line_h, &ln.text, ln.size, scale, ln.role, col, false);
        ly += line_h;
    }
    y += info_h + card_gap;

    render_conv_keypad(surf, text, pal, scale, px0, y, pw, kp_h, false, true, mx, my, pressed, flash, hits);
    py0
}

#[allow(clippy::too_many_arguments)]
fn render_conv_keypad(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    px0: i32,
    py0: i32,
    pw: i32,
    ph: i32,
    allow_neg: bool,
    is_currency: bool,
    mx: i32,
    my: i32,
    pressed: Option<&str>,
    flash: Option<&str>,
    hits: &mut Vec<HitRect>,
) {
    let rows: [[KeyCell<'_>; 3]; 5] = [
        [
            ("", "", None, BtnKind::Flat, 0.36),
            ("ce", "CE", None, BtnKind::Op, 0.28),
            ("bs", "", Some("backspace"), BtnKind::Op, 0.36),
        ],
        [
            ("7", "7", None, BtnKind::Num, 0.36),
            ("8", "8", None, BtnKind::Num, 0.36),
            ("9", "9", None, BtnKind::Num, 0.36),
        ],
        [
            ("4", "4", None, BtnKind::Num, 0.36),
            ("5", "5", None, BtnKind::Num, 0.36),
            ("6", "6", None, BtnKind::Num, 0.36),
        ],
        [
            ("1", "1", None, BtnKind::Num, 0.36),
            ("2", "2", None, BtnKind::Num, 0.36),
            ("3", "3", None, BtnKind::Num, 0.36),
        ],
        [
            ("neg", if allow_neg { "±" } else { "" }, None, BtnKind::Num, 0.36),
            ("0", "0", None, BtnKind::Num, 0.36),
            ("point", ".", None, BtnKind::Num, 0.36),
        ],
    ];
    let pad_x = px(10.0, scale);
    let pad_b = px(10.0, scale);
    let gap = px(6.0, scale);
    let inner_w = (pw - 2 * pad_x - 2 * gap).max(16);
    let inner_h = (ph - pad_b - 4 * gap).max(24);
    for (r, row) in rows.iter().enumerate() {
        let by = py0 + (inner_h * r as i32) / 5 + (r as i32) * gap;
        let by2 = py0 + (inner_h * (r as i32 + 1)) / 5 + (r as i32) * gap;
        let bh = (by2 - by).max(1);
        for (c, (id, lab, icon, kind, ratio)) in row.iter().enumerate() {
            if id.is_empty() {
                continue;
            }
            if *id == "neg" && is_currency {
                continue;
            }
            let bx = px0 + pad_x + (inner_w * c as i32) / 3 + (c as i32) * gap;
            let bx2 = px0 + pad_x + (inner_w * (c as i32 + 1)) / 3 + (c as i32) * gap;
            let bw = (bx2 - bx).max(1);
            let en = if *id == "neg" { allow_neg } else { true };
            let maxpx = if lab.chars().count() <= 1 { 36.0 } else { 26.0 };
            let hov = en && mx >= bx && mx < bx + bw && my >= by && my < by + bh;
            let down = en && (pressed == Some(*id) || flash == Some(*id));
            draw_key_button(
                surf, text, pal, scale, bx, by, bw, bh, lab, *icon, *kind, *ratio, Some(maxpx),
                None, en, false, None, hov, down,
            );
            hits.push(HitRect {
                x: bx, y: by, w: bw, h: bh,
                action: HitAction::Key((*id).into()), enabled: en, key_id: Some((*id).into()),
            });
        }
    }
}

// ===========================================================================
// Side Panel (Docked History/Memory OR Narrow Overlay)
// ===========================================================================

#[allow(clippy::too_many_arguments)]
fn render_side_panel(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    docked: bool,
    mouse: (i32, i32),
    hits: &mut Vec<HitRect>,
) {
    let bw = (1.0 * scale).round().max(1.0) as i32;
    surf.fill_rect(rx, ry, rw, rh, pal.tok.sidebar);
    if !docked {
        // Absorb clicks on overlay body
        hits.push(HitRect {
            x: rx, y: ry, w: rw, h: rh,
            action: HitAction::PopupBody, enabled: true, key_id: None,
        });
    }

    let tab = if !st.has_history() { "memory" } else { st.dock_tab.as_str() };
    let hdr_h = if docked { px(48.0, scale) } else { px(42.0, scale) };
    let list_y = ry + hdr_h;
    let bottom_h = px(48.0, scale);
    let list_h = (rh - hdr_h - bottom_h).max(40);

    // Collect items
    let is_hist = tab == "history";
    let hist_items = match st.mode.as_str() {
        "standard" => &st.std_calc.history.items,
        "scientific" => &st.sci_calc.history.items,
        _ => &st.prog_calc.history.items,
    };
    let mem_items: &[BigRat] = match st.mode.as_str() {
        "standard" => &st.std_calc.memory.items,
        "scientific" => &st.sci_calc.memory.items,
        _ => &st.prog_calc.memory.items,
    };
    let count = if is_hist { hist_items.len() } else { mem_items.len() };

    if count == 0 {
        let msg = if is_hist {
            i18n::tr("There's no history yet")
        } else {
            i18n::tr("There's nothing saved in memory")
        };
        let mpad = px(16.0, scale);
        let msz = fit_logical_size(
            text, msg, (rw - 2 * mpad).max(32), 13.5, 10.0, scale, FontRole::UiRegular,
        );
        draw_aligned_text(
            surf, text, rx + mpad, list_y + px(10.0, scale), (rw - 2 * mpad).max(32),
            px(28.0, scale), msg, msz, scale, FontRole::UiRegular, pal.tok.muted, false,
        );
    } else {
        let card_pad_x = px(10.0, scale);
        let card_gap = px(8.0, scale);
        let card_h = px(if is_hist { 68.0 } else { 76.0 }, scale);
        let stride = card_h + card_gap;
        let total_h = (count as i32) * stride + px(4.0, scale);
        let max_scroll = (total_h - list_h).max(0);
        let scroll = st.side_scroll.clamp(0, max_scroll);
        let cx = rx + card_pad_x;
        let cw = (rw - 2 * card_pad_x - if max_scroll > 0 { px(6.0, scale) } else { 0 }).max(28);

        for i in 0..count {
            let iy = list_y + px(4.0, scale) + (i as i32) * stride - scroll;
            if iy + card_h <= list_y || iy >= list_y + list_h {
                continue;
            }
            let vis_top = iy.max(list_y);
            let vis_bot = (iy + card_h).min(list_y + list_h);
            let hov = mouse.0 >= cx && mouse.0 < cx + cw && mouse.1 >= vis_top && mouse.1 < vis_bot;

            let r_card = ModernTokens::radius_px(pal.tok.r_card, cw, card_h, scale);
            let card_bg = if hov {
                if pal.tok.is_light { pal.tok.hover } else { pal.tok.card2 }
            } else {
                pal.tok.card
            };
            let card_bcol = if hov { pal.tok.border_strong } else { pal.tok.border };
            fill_rounded_rect(surf, cx, iy, cw, card_h, r_card, card_bg);
            stroke_rounded_rect(surf, cx, iy, cw, card_h, r_card, bw, card_bcol);

            let ix = cx + px(12.0, scale);
            let iw = (cw - px(24.0, scale)).max(20);
            let inner_t = iy + px(8.0, scale);
            let inner_b = iy + card_h - px(8.0, scale);
            if is_hist {
                let it = &hist_items[i];
                let (_, _, eh) = text.line_metrics(12.5, scale, FontRole::UiRegular);
                let ex = elide_left(text, &it.expr, iw, 12.5, scale, FontRole::UiRegular);
                draw_aligned_text(
                    surf, text, ix, inner_t, iw, eh, &ex, 12.5, scale,
                    FontRole::UiRegular, pal.tok.muted, true,
                );
                let rsz = fit_logical_size(text, &it.result, iw, 19.0, 10.0, scale, FontRole::UiBold);
                draw_aligned_text(
                    surf, text, ix, inner_t + eh + px(2.0, scale), iw,
                    (inner_b - inner_t - eh - px(2.0, scale)).max(12),
                    &it.result, rsz, scale, FontRole::UiBold, pal.tok.text, true,
                );
                hits.push(HitRect {
                    x: cx, y: vis_top, w: cw, h: vis_bot - vis_top,
                    action: HitAction::HistoryPick(i), enabled: true, key_id: None,
                });
            } else {
                let v = &mem_items[i];
                let txt = match st.mode.as_str() {
                    "scientific" => fmt_sci_number(v, false),
                    "programmer" => fmt_base(v.to_i128_trunc().unwrap_or(0), st.prog_calc.radix(), st.prog_calc.bits(), true),
                    _ => fmt_number(v, MAX_DIGITS, true),
                };
                let rsz = fit_logical_size(text, &txt, iw, 19.0, 10.0, scale, FontRole::UiBold);
                draw_aligned_text(
                    surf, text, ix, inner_t, iw, px(26.0, scale), &txt, rsz, scale,
                    FontRole::UiBold, pal.tok.text, true,
                );
                hits.push(HitRect {
                    x: cx, y: vis_top, w: cw, h: vis_bot - vis_top,
                    action: HitAction::MemRecall(i), enabled: true, key_id: None,
                });
                let mbw = px(36.0, scale);
                let mbh = px(24.0, scale);
                let mgap = px(4.0, scale);
                let mut mbx = ix + iw - 3 * (mbw + mgap) + mgap;
                let mby = inner_b - mbh;
                let r_mini = ModernTokens::radius_px(6, mbw, mbh, scale);
                for (mname, mlab) in [("mc", "MC"), ("mplus", "M+"), ("mminus", "M−")] {
                    let bhov = mouse.0 >= mbx && mouse.0 < mbx + mbw && mouse.1 >= mby && mouse.1 < mby + mbh;
                    let mbg = if bhov {
                        pal.tok.hover
                    } else if hov {
                        pal.tok.key_op
                    } else {
                        pal.track
                    };
                    let mbcol = if bhov { pal.tok.border_strong } else { pal.tok.border };
                    fill_rounded_rect(surf, mbx, mby, mbw, mbh, r_mini, mbg);
                    stroke_rounded_rect(surf, mbx, mby, mbw, mbh, r_mini, bw, mbcol);
                    draw_centered_text(
                        surf, text, mbx, mby, mbw, mbh, mlab, 11.0, scale,
                        FontRole::UiBold, if hov || bhov { pal.tok.text } else { pal.tok.muted },
                    );
                    if mby >= vis_top && mby + mbh <= vis_bot {
                        hits.push(HitRect {
                            x: mbx, y: mby, w: mbw, h: mbh,
                            action: HitAction::MemMini(i, mname.into()), enabled: true, key_id: None,
                        });
                    }
                    mbx += mbw + mgap;
                }
            }
        }

        // Interactive rounded scrollbar if scrollable
        st.side_scroll = scroll;
        let sb_w = px(5.0, scale).max(4);
        let min_thumb = px(24.0, scale);
        let min_hit_w = (14.0 * scale).round() as i32;
        st.sb_side = VScrollbar::compute(
            rx + rw - sb_w - px(3.0, scale),
            list_y,
            sb_w,
            list_h,
            list_h,
            total_h,
            scroll,
            min_thumb,
            min_hit_w,
        );
        if let Some(sb) = st.sb_side {
            let dragging = matches!(st.sb_drag, Some((CalcScrollTarget::Side, _)));
            let hovered = sb.hit_track(mouse.0, mouse.1);
            if dragging || hovered {
                let tr_col = mix_rgb(pal.tok.sidebar, pal.tok.border_strong, 0.25);
                fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, sb.track_w / 2, tr_col);
            }
            let th_col = if dragging {
                pal.tok.accent
            } else if hovered {
                mix_rgb(pal.tok.border_strong, pal.tok.accent, 0.5)
            } else {
                pal.tok.border_strong
            };
            fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, sb.track_w / 2, th_col);
        }
    }

    // Mask top header & bottom Clear bar so scrolled cards never bleed
    surf.fill_rect(rx, ry, rw, hdr_h, pal.tok.sidebar);
    surf.fill_rect(rx, list_y + list_h, rw, (ry + rh - (list_y + list_h)).max(0), pal.tok.sidebar);

    // Panel edge divider
    if docked {
        surf.fill_rect(rx, ry, bw, rh, pal.tok.border);
    } else {
        surf.fill_rect(rx, ry, rw, bw, pal.tok.border_strong);
    }

    // Header content (docked segmented tabs OR overlay title + close pill)
    if docked {
        let tabs: Vec<(&str, &str)> = if st.has_history() {
            vec![("history", i18n::tr("History")), ("memory", i18n::tr("Memory"))]
        } else {
            vec![("memory", i18n::tr("Memory"))]
        };
        let pad_x = px(10.0, scale);
        let seg_h = px(30.0, scale);
        let seg_y = ry + (hdr_h - seg_h) / 2;
        let seg_x = rx + pad_x;
        let seg_w = (rw - 2 * pad_x).max(40);
        let r_track = ModernTokens::radius_px(pal.tok.r_pill, seg_w, seg_h, scale);
        fill_rounded_rect(surf, seg_x, seg_y, seg_w, seg_h, r_track, pal.tok.canvas);
        stroke_rounded_rect(surf, seg_x, seg_y, seg_w, seg_h, r_track, bw, pal.tok.border);

        let inset = px(3.0, scale);
        let iw = (seg_w - 2 * inset).max(16);
        let ih = (seg_h - 2 * inset).max(8);
        let iy = seg_y + inset;
        let ntabs = tabs.len() as i32;
        for (idx, (id, lab)) in tabs.iter().enumerate() {
            let tx = seg_x + inset + (iw * idx as i32) / ntabs;
            let tx2 = seg_x + inset + (iw * (idx as i32 + 1)) / ntabs;
            let tw = (tx2 - tx).max(1);
            let active = tab == *id;
            let hov = mouse.0 >= tx && mouse.0 < tx + tw && mouse.1 >= iy && mouse.1 < iy + ih;
            let r_seg = ModernTokens::radius_px(pal.tok.r_pill, tw, ih, scale);
            if active {
                fill_rounded_rect(surf, tx, iy, tw, ih, r_seg, pal.tok.accent);
            } else if hov {
                fill_rounded_rect(surf, tx, iy, tw, ih, r_seg, pal.tok.hover);
            }
            let fg = if active {
                pal.tok.accent_ink
            } else if hov {
                pal.tok.text
            } else {
                pal.tok.muted
            };
            let t_role = if active { FontRole::UiBold } else { FontRole::UiRegular };
            let tsz = fit_logical_size(text, lab, (tw - px(8.0, scale)).max(12), 12.5, 9.0, scale, t_role);
            draw_centered_text(
                surf, text, tx, iy, tw, ih, lab, tsz, scale,
                t_role, fg,
            );
            hits.push(HitRect {
                x: tx, y: seg_y, w: tw, h: seg_h,
                action: HitAction::SetDockTab((*id).into()), enabled: true, key_id: None,
            });
        }
    } else {
        let title = if is_hist { i18n::tr("History") } else { i18n::tr("Memory") };
        draw_aligned_text(
            surf, text, rx + px(14.0, scale), ry, rw - px(54.0, scale), hdr_h,
            title, 14.5, scale, FontRole::UiBold, pal.tok.text, false,
        );
        let csz = px(28.0, scale);
        let cx_btn = rx + rw - px(10.0, scale) - csz;
        let cy_btn = ry + (hdr_h - csz) / 2;
        let chov = mouse.0 >= cx_btn && mouse.0 < cx_btn + csz && mouse.1 >= cy_btn && mouse.1 < cy_btn + csz;
        if chov {
            let rc = ModernTokens::radius_px(pal.tok.r_pill, csz, csz, scale);
            fill_rounded_rect(surf, cx_btn, cy_btn, csz, csz, rc, pal.tok.hover);
            stroke_rounded_rect(surf, cx_btn, cy_btn, csz, csz, rc, bw, pal.tok.border);
        }
        surf.draw_x_mark(
            cx_btn, cy_btn, csz, csz, px(9.0, scale), bw.max(2),
            if chov { pal.tok.text } else { pal.tok.muted },
        );
        hits.push(HitRect {
            x: cx_btn, y: cy_btn, w: csz, h: csz,
            action: HitAction::CloseOverlay, enabled: true, key_id: None,
        });
    }

    // Clear pill button at bottom right (when non-empty)
    if count > 0 {
        let clear_lab = i18n::tr("Clear");
        let clear_h = px(32.0, scale);
        let clear_w = text.measure_width(clear_lab, 12.5, scale, FontRole::UiBold) + px(42.0, scale);
        let trx = rx + rw - px(10.0, scale) - clear_w;
        let try_y = ry + rh - (bottom_h + clear_h) / 2;
        let thov = mouse.0 >= trx && mouse.0 < trx + clear_w && mouse.1 >= try_y && mouse.1 < try_y + clear_h;
        let r_clr = ModernTokens::radius_px(pal.tok.r_pill, clear_w, clear_h, scale);
        let cbg = if thov { pal.danger_soft } else { pal.tok.card };
        let cbcol = if thov { pal.tok.danger } else { pal.tok.border };
        let cfg = if thov { pal.tok.danger } else { pal.tok.text };
        fill_rounded_rect(surf, trx, try_y, clear_w, clear_h, r_clr, cbg);
        stroke_rounded_rect(surf, trx, try_y, clear_w, clear_h, r_clr, bw, cbcol);
        draw_icon(surf, "trash", trx + px(8.0, scale), try_y, px(22.0, scale), clear_h, scale, cfg);
        draw_aligned_text(
            surf, text, trx + px(30.0, scale), try_y, clear_w - px(38.0, scale), clear_h,
            clear_lab, 12.5, scale, FontRole::UiBold, cfg, false,
        );
        hits.push(HitRect {
            x: trx, y: try_y, w: clear_w, h: clear_h,
            action: HitAction::ClearSidePanel, enabled: true, key_id: None,
        });
    }
}

// ===========================================================================
// Popups
// ===========================================================================

#[allow(clippy::too_many_arguments)]
fn draw_popup_card(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
    pal: &Palette,
) {
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let r = ModernTokens::radius_px(pal.tok.r_card, w, h, scale);
    fill_rounded_rect(surf, x, y, w, h, r, pal.tok.card);
    stroke_rounded_rect(surf, x, y, w, h, r, bw, pal.tok.border_strong);
}

#[allow(clippy::too_many_arguments)]
fn render_popup(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    win_w: i32,
    win_h: i32,
    hits: &mut Vec<HitRect>,
) {
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let (ax, ay, _, _) = st.last_popup_anchor;
    let (mx, my) = st.mouse_pos;
    let gap = px(5.0, scale);
    let pad = px(8.0, scale);

    let clamp_box = |x: i32, y: i32, w: i32, h: i32| -> (i32, i32, i32, i32) {
        let cw = w.min(win_w - 8).max(40);
        let ch = h.min(win_h - 8).max(40);
        let cx = x.clamp(4, (win_w - cw - 4).max(4));
        let cy = y.clamp(4, (win_h - ch - 4).max(4));
        (cx, cy, cw, ch)
    };

    match st.popup {
        PopupKind::None => {}
        PopupKind::SciTrig => {
            let (x, y, w, h) = clamp_box(ax, ay, px(330.0, scale), px(3.0 * 46.0 + 26.0, scale));
            draw_popup_card(surf, x, y, w, h, scale, pal);
            hits.push(HitRect { x, y, w, h, action: HitAction::PopupBody, enabled: true, key_id: None });

            let iw = (w - 2 * pad - 2 * gap).max(12);
            let ih = (h - 2 * pad - 2 * gap).max(12);
            let cell_h = (ih / 3).max(12);
            for (c, (id, lab, chk)) in [
                ("trig_2nd", "2nd", st.trig_second),
                ("trig_hyp", "hyp", st.trig_hyp),
            ]
            .iter()
            .enumerate()
            {
                let bx = x + pad + (iw * c as i32) / 3 + (c as i32) * gap;
                let bx2 = x + pad + (iw * (c as i32 + 1)) / 3 + (c as i32) * gap;
                let bwid = (bx2 - bx).max(1);
                let by = y + pad;
                let hov = mx >= bx && mx < bx + bwid && my >= by && my < by + cell_h;
                draw_key_button(
                    surf, text, pal, scale, bx, by, bwid, cell_h, lab, None,
                    BtnKind::Op, 0.32, Some(14.5), None, true, *chk, None, hov, false,
                );
                hits.push(HitRect {
                    x: bx, y: by, w: bwid, h: cell_h,
                    action: HitAction::Key((*id).into()), enabled: true, key_id: Some((*id).into()),
                });
            }
            for (i, base) in TRIG_BASES.iter().enumerate() {
                let r = 1 + (i / 3) as i32;
                let c = (i % 3) as i32;
                let bx = x + pad + (iw * c) / 3 + c * gap;
                let bx2 = x + pad + (iw * (c + 1)) / 3 + c * gap;
                let bwid = (bx2 - bx).max(1);
                let by = y + pad + r * (cell_h + gap);
                let act_name = format!(
                    "{}{base}{}",
                    if st.trig_second { "a" } else { "" },
                    if st.trig_hyp { "h" } else { "" }
                );
                let lab = match (st.trig_second, st.trig_hyp) {
                    (false, false) => base.to_string(),
                    (true, false) => format!("{base}⁻¹"),
                    (false, true) => format!("{base}h"),
                    (true, true) => format!("{base}h⁻¹"),
                };
                let hov = mx >= bx && mx < bx + bwid && my >= by && my < by + cell_h;
                draw_key_button(
                    surf, text, pal, scale, bx, by, bwid, cell_h, &lab, None,
                    BtnKind::Op, 0.30, Some(14.5), None, true, false, None, hov, false,
                );
                hits.push(HitRect {
                    x: bx, y: by, w: bwid, h: cell_h,
                    action: HitAction::Key(act_name), enabled: true, key_id: None,
                });
            }
        }
        PopupKind::SciFunc => {
            let (x, y, w, h) = clamp_box(ax, ay, px(304.0, scale), px(2.0 * 46.0 + 22.0, scale));
            draw_popup_card(surf, x, y, w, h, scale, pal);
            hits.push(HitRect { x, y, w, h, action: HitAction::PopupBody, enabled: true, key_id: None });

            let funcs = [
                ("abs", "|x|"), ("floor", "⌊x⌋"), ("ceil", "⌈x⌉"),
                ("rand", "rand"), ("dms", "→dms"), ("degrees", "→deg"),
            ];
            let iw = (w - 2 * pad - 2 * gap).max(12);
            let ih = (h - 2 * pad - gap).max(12);
            let cell_h = (ih / 2).max(12);
            for (i, (id, lab)) in funcs.iter().enumerate() {
                let r = (i / 3) as i32;
                let c = (i % 3) as i32;
                let bx = x + pad + (iw * c) / 3 + c * gap;
                let bx2 = x + pad + (iw * (c + 1)) / 3 + c * gap;
                let bwid = (bx2 - bx).max(1);
                let by = y + pad + r * (cell_h + gap);
                let hov = mx >= bx && mx < bx + bwid && my >= by && my < by + cell_h;
                draw_key_button(
                    surf, text, pal, scale, bx, by, bwid, cell_h, lab, None,
                    BtnKind::Op, 0.32, Some(14.5), None, true, false, None, hov, false,
                );
                hits.push(HitRect {
                    x: bx, y: by, w: bwid, h: cell_h,
                    action: HitAction::Key((*id).into()), enabled: true, key_id: None,
                });
            }
        }
        PopupKind::ProgBitwise => {
            let (x, y, w, h) = clamp_box(ax, ay, px(304.0, scale), px(108.0, scale));
            draw_popup_card(surf, x, y, w, h, scale, pal);
            hits.push(HitRect { x, y, w, h, action: HitAction::PopupBody, enabled: true, key_id: None });

            let ops = ["AND", "OR", "NOT", "NAND", "NOR", "XOR"];
            let iw = (w - 2 * pad - 2 * gap).max(12);
            let ih = (h - 2 * pad - gap).max(12);
            let cell_h = (ih / 2).max(12);
            for (i, name) in ops.iter().enumerate() {
                let r = (i / 3) as i32;
                let c = (i % 3) as i32;
                let bx = x + pad + (iw * c) / 3 + c * gap;
                let bx2 = x + pad + (iw * (c + 1)) / 3 + c * gap;
                let bwid = (bx2 - bx).max(1);
                let by = y + pad + r * (cell_h + gap);
                let hov = mx >= bx && mx < bx + bwid && my >= by && my < by + cell_h;
                draw_key_button(
                    surf, text, pal, scale, bx, by, bwid, cell_h, name, None,
                    BtnKind::Op, 0.36, Some(14.5), None, true, false, None, hov, false,
                );
                hits.push(HitRect {
                    x: bx, y: by, w: bwid, h: cell_h,
                    action: HitAction::Key((*name).into()), enabled: true, key_id: None,
                });
            }
        }
        PopupKind::ProgBitshift => {
            let rows = [
                ("arithmetic", i18n::tr("Arithmetic shift")),
                ("logical", i18n::tr("Logical shift")),
                ("rotate", i18n::tr("Rotate circular shift")),
                ("rotate_carry", i18n::tr("Rotate through carry circular shift")),
            ];
            let rh = px(38.0, scale);
            let max_lw = rows
                .iter()
                .map(|(_, lab)| text.measure_width(lab, 13.5, scale, FontRole::UiBold))
                .max()
                .unwrap_or(0);
            let mw = (max_lw + px(58.0, scale)).max(px(324.0, scale));
            let (x, y, w, h) = clamp_box(ax, ay, mw, rh * 4 + 2 * pad);
            draw_popup_card(surf, x, y, w, h, scale, pal);
            hits.push(HitRect { x, y, w, h, action: HitAction::PopupBody, enabled: true, key_id: None });
            for (i, (id, lab)) in rows.iter().enumerate() {
                let ry = y + pad + (i as i32) * rh;
                let hov = mx >= x + pad && mx < x + w - pad && my >= ry && my < ry + rh;
                draw_radio_row(
                    surf, text, pal, scale, x + pad, ry, w - 2 * pad, rh, lab,
                    st.prog_calc.shift_mode == *id, hov,
                );
                hits.push(HitRect {
                    x: x + pad, y: ry, w: w - 2 * pad, h: rh,
                    action: HitAction::SetShift((*id).into()), enabled: true, key_id: None,
                });
            }
        }
        PopupKind::ProgLayouts => {
            let rows = [
                ("auto", i18n::tr("Automatic (by width)")),
                ("narrow", i18n::tr("Narrow (compact)")),
                ("wide", i18n::tr("Wide: bitwise and shift keys")),
                ("bits", i18n::tr("Wide with bit keypad")),
            ];
            let rh = px(38.0, scale);
            let max_lw = rows
                .iter()
                .map(|(_, lab)| text.measure_width(lab, 13.5, scale, FontRole::UiBold))
                .max()
                .unwrap_or(0);
            let mw = (max_lw + px(58.0, scale)).max(px(304.0, scale));
            let (x, y, w, h) = clamp_box(ax, ay, mw, rh * 4 + 2 * pad);
            draw_popup_card(surf, x, y, w, h, scale, pal);
            hits.push(HitRect { x, y, w, h, action: HitAction::PopupBody, enabled: true, key_id: None });
            for (i, (id, lab)) in rows.iter().enumerate() {
                let ry = y + pad + (i as i32) * rh;
                let hov = mx >= x + pad && mx < x + w - pad && my >= ry && my < ry + rh;
                draw_radio_row(
                    surf, text, pal, scale, x + pad, ry, w - 2 * pad, rh, lab,
                    st.prog_layout_pref == *id, hov,
                );
                hits.push(HitRect {
                    x: x + pad, y: ry, w: w - 2 * pad, h: rh,
                    action: HitAction::SetProgLayout((*id).into()), enabled: true, key_id: None,
                });
            }
        }
        PopupKind::ConvUnits(which) => {
            let names: Vec<&str> = category_units(&st.conv.category).into_iter().map(|(n, _)| n).collect();
            let cur = if which == 0 { st.conv.src() } else { st.conv.dst() };
            let rh = px(34.0, scale);
            let vis = names.len().min(10) as i32;
            let max_uw = names
                .iter()
                .map(|n| text.measure_width(&i18n::tr_dyn(n), 14.0, scale, FontRole::UiBold))
                .max()
                .unwrap_or(0);
            let want_w = (max_uw + px(48.0, scale)).clamp(px(240.0, scale), px(360.0, scale));
            let (x, y, w, h) = clamp_box(
                ax, ay - rh * 2,
                want_w.min((win_w - px(20.0, scale)).max(px(240.0, scale))),
                vis * rh + 2 * pad,
            );
            draw_popup_card(surf, x, y, w, h, scale, pal);
            hits.push(HitRect { x, y, w, h, action: HitAction::PopupBody, enabled: true, key_id: None });
            let list_y = y + pad;
            let list_h = (h - 2 * pad).max(rh);
            let total_h = (names.len() as i32) * rh;
            let max_scroll = (total_h - list_h).max(0);
            let scroll = st.popup_scroll.clamp(0, max_scroll);
            let rx_in = x + px(6.0, scale);
            let rw_in = (w - px(12.0, scale) - if max_scroll > 0 { px(8.0, scale) } else { 0 }).max(24);
            for (i, &name) in names.iter().enumerate() {
                let iy = list_y + (i as i32) * rh - scroll;
                if iy + rh <= list_y || iy >= list_y + list_h {
                    continue;
                }
                let vt = iy.max(list_y);
                let vb = (iy + rh).min(list_y + list_h);
                let vh = (vb - vt).max(1);
                let selected = name == cur;
                let hov = mx >= rx_in && mx < rx_in + rw_in && my >= vt && my < vb;
                let r_row = ModernTokens::radius_px(8, rw_in, vh, scale);
                if selected {
                    fill_rounded_rect(surf, rx_in, vt, rw_in, vh, r_row, pal.tok.accent_soft);
                } else if hov {
                    fill_rounded_rect(surf, rx_in, vt, rw_in, vh, r_row, pal.tok.hover);
                }
                if selected {
                    let bar_w = px(pal.tok.accent_bar_w as f32, scale).max(3);
                    let bar_h = (vh - px(12.0, scale)).max(4);
                    fill_rounded_rect(
                        surf, rx_in + px(3.0, scale), vt + (vh - bar_h) / 2, bar_w, bar_h,
                        bar_w / 2, pal.tok.accent,
                    );
                }
                let u_label = i18n::tr_dyn(name);
                let u_role = if selected { FontRole::UiBold } else { FontRole::UiRegular };
                let u_w = (rw_in - px(20.0, scale)).max(16);
                let usz = fit_logical_size(text, &u_label, u_w, 14.0, 9.5, scale, u_role);
                draw_aligned_text(
                    surf, text, rx_in + px(14.0, scale), vt, u_w, vh,
                    &u_label, usz, scale,
                    u_role,
                    if selected { pal.accent_light } else { pal.tok.text }, false,
                );
                hits.push(HitRect {
                    x: rx_in, y: vt, w: rw_in, h: vh,
                    action: HitAction::PickUnit(which, name.to_string()), enabled: true, key_id: None,
                });
            }
            st.popup_scroll = scroll;
            let sb_w = px(5.0, scale).max(4);
            st.sb_popup = VScrollbar::compute(
                x + w - sb_w - px(3.0, scale),
                list_y,
                sb_w,
                list_h,
                list_h,
                total_h,
                scroll,
                px(24.0, scale),
                (14.0 * scale).round() as i32,
            );
            if let Some(sb) = st.sb_popup {
                let dragging = matches!(st.sb_drag, Some((CalcScrollTarget::Popup, _)));
                let hovered = sb.hit_track(mx, my);
                if dragging || hovered {
                    let tr_col = mix_rgb(pal.tok.card, pal.tok.border_strong, 0.25);
                    fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, sb.track_w / 2, tr_col);
                }
                let th_col = if dragging {
                    pal.tok.accent
                } else if hovered {
                    mix_rgb(pal.tok.border_strong, pal.tok.accent, 0.5)
                } else {
                    pal.tok.border_strong
                };
                fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, sb.track_w / 2, th_col);
            }
            let r_pop = ModernTokens::radius_px(pal.tok.r_card, w, h, scale);
            stroke_rounded_rect(surf, x, y, w, h, r_pop, bw, pal.tok.border_strong);
        }
        PopupKind::CurPicker(which) => {
            let all = st.cur.codes();
            let q = st.cur_search.trim().to_lowercase();
            let shown: Vec<String> = all
                .into_iter()
                .filter(|c| {
                    let en_name = currency_name(c);
                    q.is_empty()
                        || en_name.to_lowercase().contains(&q)
                        || i18n::tr_dyn(en_name).to_lowercase().contains(&q)
                        || c.to_lowercase() == q
                })
                .collect();
            let cur = if which == 0 { &st.cur.src } else { &st.cur.dst };
            let rh = px(34.0, scale);
            let search_h = px(34.0, scale);
            let (x, y, w, h) = clamp_box(
                ax, ay - rh * 2,
                px(280.0, scale).max((win_w - px(20.0, scale)).min(px(360.0, scale))),
                10 * rh + px(54.0, scale),
            );
            draw_popup_card(surf, x, y, w, h, scale, pal);
            hits.push(HitRect { x, y, w, h, action: HitAction::PopupBody, enabled: true, key_id: None });

            // Rounded search input box (10 lpx)
            let sx = x + pad;
            let sy = y + pad;
            let sw = (w - 2 * pad).max(24);
            let r_in = ModernTokens::radius_px(pal.tok.r_input, sw, search_h, scale);
            fill_rounded_rect(surf, sx, sy, sw, search_h, r_in, pal.tok.canvas);
            stroke_rounded_rect(surf, sx, sy, sw, search_h, r_in, bw, pal.tok.accent);
            let (stxt, scol) = if st.cur_search.is_empty() {
                (i18n::tr("Search currency..."), pal.tok.muted)
            } else {
                (st.cur_search.as_str(), pal.tok.text)
            };
            draw_aligned_text(
                surf, text, sx + px(12.0, scale), sy, sw - px(24.0, scale), search_h,
                stxt, 13.5, scale, FontRole::UiRegular, scol, false,
            );

            let list_y = sy + search_h + px(6.0, scale);
            let list_h = (y + h - pad - list_y).max(rh);
            let total_h = (shown.len() as i32) * rh;
            let max_scroll = (total_h - list_h).max(0);
            let scroll = st.popup_scroll.clamp(0, max_scroll);
            let rx_in = x + px(6.0, scale);
            let rw_in = (w - px(12.0, scale) - if max_scroll > 0 { px(8.0, scale) } else { 0 }).max(24);
            for (i, code) in shown.iter().enumerate() {
                let iy = list_y + (i as i32) * rh - scroll;
                if iy + rh <= list_y || iy >= list_y + list_h {
                    continue;
                }
                let vt = iy.max(list_y);
                let vb = (iy + rh).min(list_y + list_h);
                let vh = (vb - vt).max(1);
                let selected = code == cur;
                let hov = mx >= rx_in && mx < rx_in + rw_in && my >= vt && my < vb;
                let r_row = ModernTokens::radius_px(8, rw_in, vh, scale);
                if selected {
                    fill_rounded_rect(surf, rx_in, vt, rw_in, vh, r_row, pal.tok.accent_soft);
                } else if hov {
                    fill_rounded_rect(surf, rx_in, vt, rw_in, vh, r_row, pal.tok.hover);
                }
                if selected {
                    let bar_w = px(pal.tok.accent_bar_w as f32, scale).max(3);
                    let bar_h = (vh - px(12.0, scale)).max(4);
                    fill_rounded_rect(
                        surf, rx_in + px(3.0, scale), vt + (vh - bar_h) / 2, bar_w, bar_h,
                        bar_w / 2, pal.tok.accent,
                    );
                }
                let cname = i18n::tr_dyn(currency_name(code));
                let crole = if selected { FontRole::UiBold } else { FontRole::UiRegular };
                let cw_avail = (rw_in - px(20.0, scale)).max(16);
                let csz = fit_logical_size(text, &cname, cw_avail, 14.0, 9.5, scale, crole);
                draw_aligned_text(
                    surf, text, rx_in + px(14.0, scale), vt, cw_avail, vh,
                    &cname, csz, scale,
                    crole,
                    if selected { pal.accent_light } else { pal.tok.text }, false,
                );
                hits.push(HitRect {
                    x: rx_in, y: vt, w: rw_in, h: vh,
                    action: HitAction::PickCur(which, code.clone()), enabled: true, key_id: None,
                });
            }
            st.popup_scroll = scroll;
            let sb_w = px(5.0, scale).max(4);
            st.sb_popup = VScrollbar::compute(
                x + w - sb_w - px(3.0, scale),
                list_y,
                sb_w,
                list_h,
                list_h,
                total_h,
                scroll,
                px(24.0, scale),
                (14.0 * scale).round() as i32,
            );
            if let Some(sb) = st.sb_popup {
                let dragging = matches!(st.sb_drag, Some((CalcScrollTarget::Popup, _)));
                let hovered = sb.hit_track(mx, my);
                if dragging || hovered {
                    let tr_col = mix_rgb(pal.tok.card, pal.tok.border_strong, 0.25);
                    fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, sb.track_w / 2, tr_col);
                }
                let th_col = if dragging {
                    pal.tok.accent
                } else if hovered {
                    mix_rgb(pal.tok.border_strong, pal.tok.accent, 0.5)
                } else {
                    pal.tok.border_strong
                };
                fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, sb.track_w / 2, th_col);
            }
            let r_pop = ModernTokens::radius_px(pal.tok.r_card, w, h, scale);
            stroke_rounded_rect(surf, x, y, w, h, r_pop, bw, pal.tok.border_strong);
        }
        PopupKind::ContextMenu(cx, cy) => {
            let items = [
                (i18n::tr("Copy"), HitAction::CtxCopy, true),
                (i18n::tr("Paste"), HitAction::CtxPaste, st.clip_has_content),
                (i18n::tr("About / Shortcuts (F1)"), HitAction::CtxAbout, true),
            ];
            let rh = px(32.0, scale);
            let cpad = px(6.0, scale);
            let max_lw = items
                .iter()
                .map(|(lab, _, _)| text.measure_width(lab, 13.5, scale, FontRole::UiRegular))
                .max()
                .unwrap_or(0);
            let mw = (max_lw + px(34.0, scale)).max(px(208.0, scale));
            let mh = rh * (items.len() as i32) + 2 * cpad;
            let (x, y, w, h) = clamp_box(cx, cy, mw, mh);
            draw_popup_card(surf, x, y, w, h, scale, pal);
            hits.push(HitRect { x, y, w, h, action: HitAction::PopupBody, enabled: true, key_id: None });
            let rx_in = x + cpad;
            let rw_in = (w - 2 * cpad).max(16);
            for (i, (lab, act, en)) in items.into_iter().enumerate() {
                let ry = y + cpad + (i as i32) * rh;
                let hov = en && mx >= rx_in && mx < rx_in + rw_in && my >= ry && my < ry + rh;
                if hov {
                    let r_row = ModernTokens::radius_px(8, rw_in, rh, scale);
                    fill_rounded_rect(surf, rx_in, ry, rw_in, rh, r_row, pal.tok.hover);
                }
                draw_aligned_text(
                    surf, text, rx_in + px(10.0, scale), ry, rw_in - px(16.0, scale), rh,
                    lab, 13.5, scale, FontRole::UiRegular,
                    if en { pal.tok.text } else { pal.disabled }, false,
                );
                hits.push(HitRect {
                    x: rx_in, y: ry, w: rw_in, h: rh,
                    action: act, enabled: en, key_id: None,
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_radio_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    label: &str,
    checked: bool,
    hover: bool,
) {
    let r_row = ModernTokens::radius_px(8, rw, rh, scale);
    if checked {
        fill_rounded_rect(surf, rx, ry, rw, rh, r_row, pal.tok.accent_soft);
    } else if hover {
        fill_rounded_rect(surf, rx, ry, rw, rh, r_row, pal.tok.hover);
    }
    let lw = scale.round().max(1.0) as i32;
    let rad = px(7.0, scale);
    let cx = rx + px(16.0, scale);
    let cy = ry + rh / 2;
    draw_circle_outline(
        surf, cx, cy, rad, lw,
        if checked { pal.tok.accent } else { pal.tok.muted },
    );
    if checked {
        fill_circle(surf, cx, cy, px(3.5, scale), pal.tok.accent);
    }
    let rrole = if checked { FontRole::UiBold } else { FontRole::UiRegular };
    let rmax_w = (rw - px(38.0, scale)).max(24);
    let rsz = fit_logical_size(text, label, rmax_w, 13.5, 9.5, scale, rrole);
    draw_aligned_text(
        surf, text, rx + px(34.0, scale), ry, rmax_w, rh,
        label, rsz, scale,
        rrole,
        if checked { pal.accent_light } else { pal.tok.text }, false,
    );
}

// ===========================================================================
// Navigation Drawer (Code C Sidebar + Segmented Theme Selector + About)
// ===========================================================================

enum NavRow {
    Head(&'static str),
    Mode(&'static str, &'static str),
    Conv(&'static str),
}

#[allow(clippy::too_many_arguments)]
fn render_nav(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    pal: &Palette,
    scale: f32,
    win_w: i32,
    win_h: i32,
    hits: &mut Vec<HitRect>,
) {
    let nw = px(256.0, scale).min(win_w);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    surf.fill_rect(0, 0, nw, win_h, pal.tok.sidebar);
    surf.fill_rect(nw - bw, 0, bw, win_h, pal.tok.border_strong);
    hits.push(HitRect {
        x: 0, y: 0, w: nw, h: win_h,
        action: HitAction::PopupBody, enabled: true, key_id: None,
    });

    let (mx, my) = st.mouse_pos;
    let hdr_h = px(48.0, scale);
    let pad_x = px(10.0, scale);
    let btn_sz = px(32.0, scale);
    let btn_y = (hdr_h - btn_sz) / 2;
    let hov = mx >= pad_x && mx < pad_x + btn_sz && my >= btn_y && my < btn_y + btn_sz;

    let mut rows = vec![
        NavRow::Head("Calculator"),
        NavRow::Mode("Standard", "calc"),
        NavRow::Mode("Scientific", "sci"),
        NavRow::Mode("Programmer", "code"),
        NavRow::Head("Converter"),
        NavRow::Mode("Currency", "money"),
    ];
    for c in CATEGORIES {
        rows.push(NavRow::Conv(c));
    }

    let theme_h = px(64.0, scale);
    let about_h = px(42.0, scale);
    let footer_h = theme_h + about_h + px(10.0, scale);
    let list_top = hdr_h;
    let list_bot = (win_h - footer_h).max(list_top + 40);
    let list_h = list_bot - list_top;

    let head_h = px(30.0, scale);
    let item_h = px(38.0, scale);
    let total_h: i32 = rows
        .iter()
        .map(|r| if matches!(r, NavRow::Head(_)) { head_h } else { item_h })
        .sum();
    let max_scroll = (total_h - list_h).max(0);
    let scroll = st.nav_scroll.clamp(0, max_scroll);

    let row_x = px(8.0, scale);
    let row_w = (nw - px(16.0, scale) - if max_scroll > 0 { px(6.0, scale) } else { 0 }).max(24);
    let mut cy = list_top - scroll;
    for row in &rows {
        let rh = if matches!(row, NavRow::Head(_)) { head_h } else { item_h };
        let vt = cy.max(list_top);
        let vb = (cy + rh).min(list_bot);
        if vb > vt {
            match row {
                NavRow::Head(lbl) => {
                    draw_aligned_text(
                        surf, text, px(16.0, scale), cy, nw - px(24.0, scale), rh,
                        i18n::tr(lbl), 12.0, scale, FontRole::UiBold, pal.tok.muted, false,
                    );
                }
                NavRow::Mode(lbl, ic) => {
                    let low = lbl.to_ascii_lowercase();
                    let disp = i18n::tr(lbl);
                    let sel = st.mode == low;
                    let rhov = mx >= row_x && mx < row_x + row_w && my >= vt && my < vb;
                    let r_item = ModernTokens::radius_px(pal.tok.r_tile, row_w, rh, scale);
                    if sel {
                        fill_rounded_rect(surf, row_x, cy + px(1.0, scale), row_w, rh - px(2.0, scale), r_item, pal.tok.accent_soft);
                    } else if rhov {
                        fill_rounded_rect(surf, row_x, cy + px(1.0, scale), row_w, rh - px(2.0, scale), r_item, pal.tok.hover);
                    }
                    if sel {
                        let bar_w = px(pal.tok.accent_bar_w as f32, scale).max(3);
                        let bar_h = (rh - px(16.0, scale)).max(4);
                        fill_rounded_rect(
                            surf, row_x + px(3.0, scale), cy + (rh - bar_h) / 2, bar_w, bar_h,
                            bar_w / 2, pal.tok.accent,
                        );
                    }
                    let fg = if sel { pal.accent_light } else { pal.tok.text };
                    draw_icon(surf, ic, row_x + px(10.0, scale), cy, px(28.0, scale), rh, scale, fg);
                    let nrole = if sel { FontRole::UiBold } else { FontRole::UiRegular };
                    let nw_avail = (row_w - px(52.0, scale)).max(24);
                    let nsz = fit_logical_size(text, disp, nw_avail, 14.0, 10.0, scale, nrole);
                    draw_aligned_text(
                        surf, text, row_x + px(46.0, scale), cy, nw_avail, rh,
                        disp, nsz, scale, nrole, fg, false,
                    );
                    hits.push(HitRect {
                        x: row_x, y: vt, w: row_w, h: vb - vt,
                        action: HitAction::NavMode(low), enabled: true, key_id: None,
                    });
                }
                NavRow::Conv(cat) => {
                    let disp = category_label(cat);
                    let sel = st.mode == "converter" && st.conv.category == *cat;
                    let rhov = mx >= row_x && mx < row_x + row_w && my >= vt && my < vb;
                    let r_item = ModernTokens::radius_px(pal.tok.r_tile, row_w, rh, scale);
                    if sel {
                        fill_rounded_rect(surf, row_x, cy + px(1.0, scale), row_w, rh - px(2.0, scale), r_item, pal.tok.accent_soft);
                    } else if rhov {
                        fill_rounded_rect(surf, row_x, cy + px(1.0, scale), row_w, rh - px(2.0, scale), r_item, pal.tok.hover);
                    }
                    if sel {
                        let bar_w = px(pal.tok.accent_bar_w as f32, scale).max(3);
                        let bar_h = (rh - px(16.0, scale)).max(4);
                        fill_rounded_rect(
                            surf, row_x + px(3.0, scale), cy + (rh - bar_h) / 2, bar_w, bar_h,
                            bar_w / 2, pal.tok.accent,
                        );
                    }
                    let fg = if sel { pal.accent_light } else { pal.tok.text };
                    draw_icon(surf, "ruler", row_x + px(10.0, scale), cy, px(28.0, scale), rh, scale, fg);
                    let crole = if sel { FontRole::UiBold } else { FontRole::UiRegular };
                    let cw_avail = (row_w - px(52.0, scale)).max(24);
                    let csz = fit_logical_size(text, disp, cw_avail, 14.0, 10.0, scale, crole);
                    draw_aligned_text(
                        surf, text, row_x + px(46.0, scale), cy, cw_avail, rh,
                        disp, csz, scale, crole, fg, false,
                    );
                    hits.push(HitRect {
                        x: row_x, y: vt, w: row_w, h: vb - vt,
                        action: HitAction::NavConv((*cat).to_string()), enabled: true, key_id: None,
                    });
                }
            }
        }
        cy += rh;
    }

    // Interactive rounded scrollbar if needed
    st.nav_scroll = scroll;
    let sb_w = px(5.0, scale).max(4);
    st.sb_nav = VScrollbar::compute(
        nw - sb_w - px(3.0, scale),
        list_top,
        sb_w,
        list_h,
        list_h,
        total_h,
        scroll,
        px(24.0, scale),
        (14.0 * scale).round() as i32,
    );
    if let Some(sb) = st.sb_nav {
        let dragging = matches!(st.sb_drag, Some((CalcScrollTarget::Nav, _)));
        let hovered = sb.hit_track(mx, my);
        if dragging || hovered {
            let tr_col = mix_rgb(pal.tok.sidebar, pal.tok.border_strong, 0.25);
            fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, sb.track_w / 2, tr_col);
        }
        let th_col = if dragging {
            pal.tok.accent
        } else if hovered {
            mix_rgb(pal.tok.border_strong, pal.tok.accent, 0.5)
        } else {
            pal.tok.border_strong
        };
        fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, sb.track_w / 2, th_col);
    }

    // Header + Footer background mask so scrolled nav rows never bleed
    surf.fill_rect(0, list_bot, nw - bw, win_h - list_bot, pal.tok.sidebar);
    surf.fill_rect(0, 0, nw - bw, list_top, pal.tok.sidebar);

    // Top hamburger close pill + Drawer title
    draw_key_button(
        surf, text, pal, scale, pad_x, btn_y, btn_sz, btn_sz, "", Some("menu"),
        BtnKind::Pill, 0.36, None, None, true, false, None, hov, false,
    );
    draw_aligned_text(
        surf, text, pad_x + btn_sz + px(10.0, scale), 0, nw - pad_x - btn_sz - px(16.0, scale), hdr_h,
        i18n::tr("Calculator"), 15.0, scale, FontRole::UiBold, pal.tok.text, false,
    );
    hits.push(HitRect {
        x: pad_x, y: btn_y, w: btn_sz, h: btn_sz,
        action: HitAction::MenuClose, enabled: true, key_id: Some("nav_menu".into()),
    });

    // Footer separator + Segmented Theme Pill Selector (Auto / Light / Dark)
    surf.fill_rect(px(12.0, scale), list_bot, nw - px(24.0, scale), bw, pal.tok.border);
    let ty = list_bot + px(6.0, scale);
    let tpad = px(12.0, scale);
    let lbl_h = px(18.0, scale);
    draw_aligned_text(
        surf, text, tpad, ty, nw - 2 * tpad, lbl_h,
        i18n::tr("Theme"), 12.0, scale, FontRole::UiBold, pal.tok.muted, false,
    );
    let pill_y = ty + lbl_h + px(6.0, scale);
    let pill_h = px(30.0, scale);
    let track_w = (nw - 2 * tpad).max(36);
    let r_track = ModernTokens::radius_px(pal.tok.r_pill, track_w, pill_h, scale);
    fill_rounded_rect(surf, tpad, pill_y, track_w, pill_h, r_track, pal.tok.canvas);
    stroke_rounded_rect(surf, tpad, pill_y, track_w, pill_h, r_track, bw, pal.tok.border);

    let pin = px(3.0, scale);
    let pills_avail = (track_w - 2 * pin).max(24);
    let inner_ph = (pill_h - 2 * pin).max(8);
    let inner_py = pill_y + pin;
    let pills = [
        ("auto", i18n::tr("Auto"), "theme_auto"),
        ("light", i18n::tr("Light"), "theme_light"),
        ("dark", i18n::tr("Dark"), "theme_dark"),
    ];
    for (i, (id, lab, kid)) in pills.iter().enumerate() {
        let bx = tpad + pin + (pills_avail * i as i32) / 3;
        let bx2 = tpad + pin + (pills_avail * (i as i32 + 1)) / 3;
        let pwid = (bx2 - bx).max(1);
        let active = st.theme_pref == *id;
        let phov = mx >= bx && mx < bx + pwid && my >= pill_y && my < pill_y + pill_h;
        let r_seg = ModernTokens::radius_px(pal.tok.r_pill, pwid, inner_ph, scale);
        if active {
            fill_rounded_rect(surf, bx, inner_py, pwid, inner_ph, r_seg, pal.tok.accent);
        } else if phov {
            fill_rounded_rect(surf, bx, inner_py, pwid, inner_ph, r_seg, pal.tok.hover);
        }
        let fg = if active {
            pal.tok.accent_ink
        } else if phov {
            pal.tok.text
        } else {
            pal.tok.muted
        };
        let trole = if active { FontRole::UiBold } else { FontRole::UiRegular };
        let tsz = fit_logical_size(text, lab, (pwid - px(6.0, scale)).max(12), 12.0, 9.0, scale, trole);
        draw_centered_text(
            surf, text, bx, inner_py, pwid, inner_ph, lab, tsz, scale,
            trole, fg,
        );
        hits.push(HitRect {
            x: bx, y: pill_y, w: pwid, h: pill_h,
            action: HitAction::SetTheme((*id).into()), enabled: true, key_id: Some((*kid).into()),
        });
    }

    // Footer separator + About / Shortcuts
    let about_sep_y = list_bot + theme_h + px(4.0, scale);
    surf.fill_rect(px(12.0, scale), about_sep_y, nw - px(24.0, scale), bw, pal.tok.border);
    let ay = about_sep_y + px(4.0, scale);
    let ah = (about_h - px(6.0, scale)).max(24);
    let ahov = mx >= row_x && mx < row_x + row_w && my >= ay && my < ay + ah;
    if ahov {
        let r_ab = ModernTokens::radius_px(pal.tok.r_tile, row_w, ah, scale);
        fill_rounded_rect(surf, row_x, ay, row_w, ah, r_ab, pal.tok.hover);
    }
    draw_icon(surf, "info", row_x + px(10.0, scale), ay, px(28.0, scale), ah, scale, pal.tok.text);
    let about_lbl = i18n::tr("About (F1)");
    let about_avail = (row_w - px(52.0, scale)).max(24);
    let about_sz = fit_logical_size(text, about_lbl, about_avail, 13.5, 10.0, scale, FontRole::UiRegular);
    draw_aligned_text(
        surf, text, row_x + px(46.0, scale), ay, about_avail, ah,
        about_lbl, about_sz, scale, FontRole::UiRegular, pal.tok.text, false,
    );
    hits.push(HitRect {
        x: row_x, y: ay, w: row_w, h: ah,
        action: HitAction::NavAbout, enabled: true, key_id: None,
    });
}

// ===========================================================================
// Help / About Dialog
// ===========================================================================

#[allow(clippy::too_many_arguments)]
fn render_about(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    win_w: i32,
    win_h: i32,
    mouse: (i32, i32),
    hits: &mut Vec<HitRect>,
) {
    let dw = px(384.0, scale).min(win_w - px(16.0, scale)).max(240);
    let dh = px(432.0, scale).min(win_h - px(16.0, scale)).max(260);
    let x = (win_w - dw) / 2;
    let y = (win_h - dh) / 2;
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let r_mod = ModernTokens::radius_px(pal.tok.r_window, dw, dh, scale);

    fill_rounded_rect(surf, x, y, dw, dh, r_mod, pal.tok.card);
    stroke_rounded_rect(surf, x, y, dw, dh, r_mod, bw, pal.tok.border_strong);
    hits.push(HitRect { x, y, w: dw, h: dh, action: HitAction::PopupBody, enabled: true, key_id: None });

    let pad = px(18.0, scale);
    let logo_sz = px(32.0, scale);
    // Canonical NFUA 3x3 sharp-corner emblem (Rule #1: strict 90 deg sharp corners)
    surf.draw_nfua_logo_3x3(x + pad, y + pad, logo_sz);

    let title_lbl = i18n::tr("NFUA OS Calculator");
    let title_avail = (dw - pad * 2 - logo_sz - px(12.0, scale)).max(40);
    let title_sz = fit_logical_size(text, title_lbl, title_avail, 16.0, 11.5, scale, FontRole::UiBold);
    draw_aligned_text(
        surf, text, x + pad + logo_sz + px(12.0, scale), y + pad, title_avail,
        px(20.0, scale), title_lbl, title_sz, scale, FontRole::UiBold, pal.tok.text, false,
    );
    let sub_lbl = i18n::tr("Native Rust Engine · Soft Fluent");
    let sub_sz = fit_logical_size(text, sub_lbl, title_avail, 12.0, 9.5, scale, FontRole::UiRegular);
    draw_aligned_text(
        surf, text, x + pad + logo_sz + px(12.0, scale), y + pad + px(20.0, scale),
        title_avail, px(16.0, scale), sub_lbl, sub_sz, scale,
        FontRole::UiRegular, pal.tok.muted, false,
    );

    let mut cy = y + pad + logo_sz + px(14.0, scale);
    surf.fill_rect(x + pad, cy, dw - 2 * pad, bw, pal.tok.border);
    cy += px(10.0, scale);

    draw_aligned_text(
        surf, text, x + pad, cy, dw - 2 * pad, px(20.0, scale),
        i18n::tr("Keyboard Shortcuts"), 13.5, scale, FontRole::UiBold, pal.tok.text, false,
    );
    cy += px(24.0, scale);

    let shortcuts = [
        ("Alt+1 / 2 / 3", "Standard / Scientific / Programmer"),
        ("Alt+Up / Down", "Compact Keep-on-Top / Normal"),
        ("Ctrl+C / Ctrl+V", "Copy / Paste number"),
        ("Ctrl+H / Shift+D", "Toggle / Clear History"),
        ("Ctrl+M / R / L", "Memory Store / Recall / Clear"),
        ("Ctrl+P / Q", "Memory Add (M+) / Subtract (M−)"),
        ("Esc / Del / BS", "Clear / Clear Entry / Backspace"),
        ("F9  ·  @ / q / r", "Negate (±) · √x / x² / 1/x"),
        ("F2..F4 / F12", "DWORD / WORD / BYTE / QWORD"),
        ("F5..F8", "HEX / DEC / OCT / BIN"),
        ("F3 / F4 / F5 (Sci)", "DEG / RAD / GRAD"),
    ];
    let row_h = px(22.0, scale);
    let key_col = px(118.0, scale);
    let btn_area = px(52.0, scale);
    let desc_w = (dw - 2 * pad - key_col - px(4.0, scale)).max(40);
    for (k, desc) in shortcuts {
        if cy + row_h > y + dh - btn_area {
            break;
        }
        let kl = i18n::tr(k);
        let dl = i18n::tr(desc);
        let ksz = fit_logical_size(text, kl, key_col, 11.0, 8.5, scale, FontRole::UiBold);
        draw_aligned_text(
            surf, text, x + pad, cy, key_col, row_h, kl, ksz, scale,
            FontRole::UiBold, pal.accent_light, false,
        );
        let dsz = fit_logical_size(text, dl, desc_w, 11.0, 8.5, scale, FontRole::UiRegular);
        draw_aligned_text(
            surf, text, x + pad + key_col + px(4.0, scale), cy,
            desc_w, row_h, dl, dsz, scale,
            FontRole::UiRegular, pal.tok.text, false,
        );
        cy += row_h;
    }

    let ok_lbl = i18n::tr("Close");
    let ok_w = (text.measure_width(ok_lbl, 13.5, scale, FontRole::UiBold) + px(32.0, scale))
        .max(px(92.0, scale));
    let ok_h = px(34.0, scale);
    let ok_x = x + dw - pad - ok_w;
    let ok_y = y + dh - pad - ok_h;
    let hov = mouse.0 >= ok_x && mouse.0 < ok_x + ok_w && mouse.1 >= ok_y && mouse.1 < ok_y + ok_h;
    let r_ok = ModernTokens::radius_px(pal.tok.r_pill, ok_w, ok_h, scale);
    fill_rounded_rect(
        surf, ok_x, ok_y, ok_w, ok_h, r_ok,
        if hov { pal.eq_hover } else { pal.tok.accent },
    );
    draw_centered_text(
        surf, text, ok_x, ok_y, ok_w, ok_h, ok_lbl, 13.5, scale,
        FontRole::UiBold, pal.tok.accent_ink,
    );
    hits.push(HitRect {
        x: ok_x, y: ok_y, w: ok_w, h: ok_h,
        action: HitAction::CloseAbout, enabled: true, key_id: None,
    });
}
