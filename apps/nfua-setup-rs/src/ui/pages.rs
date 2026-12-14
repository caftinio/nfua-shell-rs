//! The six pages, the step rail and the footer, drawn from a [`Wizard`] (read only). Every
//! clickable or scrollable place is recorded in the [`Frame`] the input handler works with.

use super::display;
use super::paint::{hex, mix, Painter, Rect, Rgb, PART_ESP, PART_LINUX, PART_OTHER, SPLIT_EXISTING};
use super::state::*;
use crate::plan::{PassphraseStrength, RootFs, KB_SWITCHES};
use crate::runner::STAGES;
use crate::shrink::ShrinkPreset;
use crate::system;
use nfua_common_rs::i18n::MsgKey;
use nfua_common_rs::text::{FontRole, TextEngine};

/// Logical window size.
pub const WIN_W: i32 = 920;
pub const WIN_H: i32 = 640;
pub const SIDEBAR_W: i32 = 210;
pub const NFUA_RELEASE_LABEL: &str = "26.04 Beta 6.0";
const CX: i32 = 242;
const CW: i32 = 646;
const CR: i32 = CX + CW;
const FOOT_Y: i32 = 584;
/// The disk page's header buttons (top right, beside the title).
pub const DISK_HDR_Y: i32 = 29;
pub const DISK_HDR_H: i32 = 30;
/// Centre line of the Manual mode hint, between the partition rows and the footer.
pub const MANUAL_HINT_CY: i32 = 568;
pub const MANUAL_HINT: &str = "Need to create, delete, or resize partitions? Click Edit partitions… then Refresh.";

/// What a click does.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    GoStep(usize),
    Next,
    Back,
    SetScale(f64),
    SetLight(bool),
    SetModern(bool),
    ToggleLiveDisplay,
    SetLocale(&'static str),
    ToggleLangExtras,
    OpenDropdown(Dropdown),
    Pick(Dropdown, usize),
    CloseDropdown,
    Focus(Field),
    SetTz(String),
    KbPreset(usize),
    SetSwitch(&'static str),
    SelectDisk(String),
    DiskPage(isize),
    SetMode(DiskMode),
    SetFs(RootFs),
    ShrinkDragStart,
    ShrinkPreset(ShrinkPreset),
    ToggleLuks2,
    ToggleShowLuks,
    SelectReplace(String),
    ToggleFormat(ManualSlot),
    /// "Edit partitions…": open the partition editor in the live user's session.
    OpenDiskMgmt,
    /// "Refresh": probe the disks again.
    RefreshDisks,
    ToggleShowPassword,
    ToggleAutologin,
    ToggleConfirm,
    Install,
    ToggleLog,
    CopyLog,
    Retry,
    BackToReview,
    Restart,
    Cancel,
    KeepLive,
    /// Swallows clicks (e.g. on a disabled control).
    None,
}

/// What the wheel scrolls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scroll {
    Lang,
    Tz,
    Dropdown,
    Disks,
    Replace,
    Review,
    Log,
}

/// Rendered text-input geometry in logical coordinates for pixel-exact mouse caret/drag mapping.
#[derive(Debug, Clone, Copy)]
pub struct InputGeom {
    pub field: Field,
    pub rect: Rect,
    pub text_x: f32,
    pub max_w: f32,
    pub font_size: f32,
    /// True when the field is currently rendered with masked bullets (`'•'`).
    pub masked: bool,
    /// First visible character index when horizontally scrolled.
    pub vis_start: usize,
}

/// Map a logical pointer X offset relative to `text_x` into a character index inside `raw_text`
/// (accounting for bullet masking when `masked == true` and horizontal scroll `vis_start`).
pub fn click_x_to_char_idx(
    text: &mut TextEngine,
    raw_text: &str,
    masked: bool,
    vis_start: usize,
    rel_x_logical: f32,
    font_size: f32,
    scale: f32,
) -> usize {
    let total_chars = raw_text.chars().count();
    let start = vis_start.min(total_chars);
    let shown: String = if masked { "•".repeat(total_chars) } else { raw_text.to_string() };
    let start_b = shown.char_indices().nth(start).map_or(shown.len(), |(b, _)| b);
    let vis = &shown[start_b..];
    if rel_x_logical <= 0.0 || vis.is_empty() {
        return start;
    }
    let rel_px = (rel_x_logical * scale).round() as i32;
    let mut prev_w = 0;
    for (idx, (byte_idx, ch)) in vis.char_indices().enumerate() {
        let next_b = byte_idx + ch.len_utf8();
        let next_w = text.measure_width(&vis[..next_b], font_size, scale, FontRole::UiRegular);
        if rel_px < (prev_w + next_w) / 2 {
            return start + idx;
        }
        prev_w = next_w;
    }
    total_chars
}

/// Rendered vertical scrollbar geometry in logical coordinates for mouse thumb-drag & track-jump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbarGeom {
    pub target: Scroll,
    pub sb: nfua_common_rs::scrollbar::VScrollbar,
    /// When true (`Scroll::Log`), state scroll counts UP from the bottom (`state = max - off`).
    pub inverted: bool,
}

impl ScrollbarGeom {
    fn offset_to_scroll(&self, off: i32) -> usize {
        let off = off.clamp(0, self.sb.max_scroll);
        if self.inverted {
            (self.sb.max_scroll - off) as usize
        } else {
            off as usize
        }
    }

    pub fn drag_to_scroll(&self, y: f32, grab: i32) -> usize {
        self.offset_to_scroll(self.sb.drag_scroll(y.round() as i32, grab))
    }
}

/// The clickable and scrollable places of one frame.
#[derive(Debug)]
pub struct Frame {
    pub hits: Vec<(Rect, Action)>,
    /// (area, target, largest offset).
    pub scrolls: Vec<(Rect, Scroll, usize)>,
    /// Interactive vertical scrollbars rendered this frame (last drawn wins on overlap).
    pub scrollbars: Vec<ScrollbarGeom>,
    /// Rendered text-input geometries for exact mouse caret/drag placement.
    pub inputs: Vec<InputGeom>,
    /// Rows the open list shows at once.
    pub dd_rows: usize,
    /// Rows the timezone list shows at once (populated in `page_region`, default 10).
    pub tz_rows: usize,
    /// Interactive dual-boot split bar bounds, when shown on the Disk step.
    pub shrink_slider: Option<Rect>,
}

impl Default for Frame {
    fn default() -> Self {
        Frame {
            hits: Vec::new(),
            scrolls: Vec::new(),
            scrollbars: Vec::new(),
            inputs: Vec::new(),
            dd_rows: 0,
            tz_rows: 10,
            shrink_slider: None,
        }
    }
}

impl Frame {
    fn hit(&mut self, r: Rect, a: Action) {
        self.hits.push((r, a));
    }

    /// The action at a logical point (the last one drawn wins).
    pub fn action_at(&self, x: f32, y: f32) -> Option<&Action> {
        self.hits.iter().rev().find(|(r, _)| r.contains(x, y)).map(|(_, a)| a)
    }

    pub fn scroll_at(&self, x: f32, y: f32) -> Option<(Scroll, usize)> {
        self.scrolls.iter().rev().find(|(r, _, _)| r.contains(x, y)).map(|(_, s, m)| (*s, *m))
    }

    pub fn scrollbar_press(&self, x: f32, y: f32) -> Option<(ScrollbarGeom, i32, Option<usize>)> {
        let (mx, my) = (x.round() as i32, y.round() as i32);
        for &g in self.scrollbars.iter().rev() {
            if let Some((grab, jumped)) = g.sb.on_press(mx, my) {
                return Some((g, grab, jumped.map(|off| g.offset_to_scroll(off))));
            }
        }
        None
    }

    pub fn input_geom(&self, field: Field) -> Option<InputGeom> {
        self.inputs.iter().rev().find(|g| g.field == field).copied()
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_vscrollbar(
    p: &mut Painter,
    f: &mut Frame,
    target: Scroll,
    track_x: i32,
    track_y: i32,
    track_h: i32,
    vis_span: i32,
    total_span: i32,
    off: usize,
    max: usize,
    min_thumb: i32,
    inverted: bool,
) {
    if max == 0 || track_h <= 0 {
        return;
    }
    let track_w = 3;
    let max_i = max as i32;
    let thumb_h = ((track_h as f64) * (vis_span.max(1) as f64 / total_span.max(1) as f64))
        .round()
        .clamp(min_thumb.min(track_h).max(1) as f64, track_h as f64) as i32;
    let travel = (track_h - thumb_h).max(0);
    let frac = (off.min(max) as f64) / (max_i as f64);
    let thumb_y = track_y + ((travel as f64) * frac).round() as i32;
    let hit_w = 14;
    let hit_x = track_x + track_w - hit_w;
    let sb = nfua_common_rs::scrollbar::VScrollbar {
        track_x,
        track_y,
        track_w,
        track_h,
        hit_x,
        hit_w,
        thumb_y,
        thumb_h,
        max_scroll: max_i,
    };
    p.rfill(Rect::new(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h), 2, p.pal.border_strong);
    f.scrollbars.push(ScrollbarGeom { target, sb, inverted });
}

/// `ext4 · 150 GB · NFUA_ARENA`: file system, size and name (label, else partition name).
fn part_info(p: &crate::probe::PartInfo) -> String {
    let mut d = format!("{} · {}", if p.fstype.is_empty() { "empty" } else { p.fstype.as_str() }, human_size(p.size_bytes));
    let n = p.display_name();
    if !n.is_empty() {
        d += &format!(" · {n}");
    }
    d
}

/// Items of a dropdown list: (label, detail, selected).
pub fn dropdown_items(w: &Wizard, d: Dropdown) -> Vec<(String, String, bool)> {
    let part = part_info;
    match d {
        Dropdown::Language => Wizard::i18n_languages()
            .iter()
            .map(|l| {
                let det = if l.rtl {
                    format!("{} · {} · RTL", l.english_name, l.code)
                } else if l.native_name != l.english_name {
                    format!("{} · {}", l.english_name, l.code)
                } else {
                    l.code.to_string()
                };
                (l.native_name.to_string(), det, l.code == w.locale_code)
            })
            .collect(),
        Dropdown::KbMain => system::KEYBOARDS.iter().map(|k| (k.name.to_string(), k.code.to_string(), k.code == w.kb_main)).collect(),
        Dropdown::KbExtra => std::iter::once(("None".to_string(), "one layout".to_string(), w.kb_extra.is_none()))
            .chain(system::KEYBOARDS.iter().filter(|k| k.code != w.kb_main).map(|k| (k.name.to_string(), k.code.to_string(), w.kb_extra.as_deref() == Some(k.code))))
            .collect(),
        Dropdown::ShrinkPart => w.shrink_candidates().into_iter().map(|p| (p.path.clone(), part(p), w.shrink_part.as_deref() == Some(p.path.as_str()))).collect(),
        Dropdown::ShrinkEfi => w.esp_choices().into_iter().map(|p| (p.path.clone(), part(p), w.shrink_efi.as_deref() == Some(p.path.as_str()))).collect(),
        Dropdown::ManualRoot => w
            .manual_parts()
            .into_iter()
            .filter(|p| !p.is_esp && p.size_bytes >= crate::plan::MIN_ROOT_PART_BYTES)
            .map(|p| (p.path.clone(), part(p), w.manual_root.as_deref() == Some(p.path.as_str())))
            .collect(),
        Dropdown::ManualEfi => w.manual_parts().into_iter().filter(|p| p.is_esp).map(|p| (p.path.clone(), part(p), w.manual_efi.as_deref() == Some(p.path.as_str()))).collect(),
        Dropdown::ReplaceEfi => w.esp_choices().into_iter().map(|p| (p.path.clone(), part(p), w.efi_part.as_deref() == Some(p.path.as_str()))).collect(),
        Dropdown::ManualHome => std::iter::once(("None".to_string(), "/home stays on the system partition".to_string(), w.manual_home.is_none()))
            .chain(
                w.manual_parts()
                    .into_iter()
                    .filter(|p| !p.is_esp && w.manual_root.as_deref() != Some(p.path.as_str()))
                    .map(|p| (p.path.clone(), part(p), w.manual_home.as_deref() == Some(p.path.as_str()))),
            )
            .collect(),
    }
}

/// Apply a dropdown pick.
pub fn pick_dropdown(w: &mut Wizard, d: Dropdown, i: usize) {
    let items = dropdown_items(w, d);
    let Some((label, detail, _)) = items.get(i).cloned() else { return };
    match d {
        Dropdown::Language => {
            if let Some(l) = Wizard::i18n_languages().get(i) {
                w.set_locale(l.code);
            }
        }
        Dropdown::KbMain => w.set_kb_main(&detail),
        Dropdown::KbExtra => w.set_kb_extra(if i == 0 { None } else { Some(detail.as_str()) }),
        Dropdown::ShrinkPart => w.select_shrink(label),
        Dropdown::ShrinkEfi => w.shrink_efi = Some(label),
        Dropdown::ManualRoot => w.set_manual_root(label),
        Dropdown::ManualEfi => w.set_manual_efi(Some(label)),
        Dropdown::ReplaceEfi => w.efi_part = Some(label),
        Dropdown::ManualHome => w.set_manual_home(if i == 0 { None } else { Some(label) }),
    }
    w.confirm_erase = false;
    w.dropdown = None;
}

/// Draw the whole window.
pub fn render(w: &Wizard, p: &mut Painter) -> Frame {
    let mut f = Frame::default();
    let pal = p.pal;
    p.fill(0, 0, WIN_W, WIN_H, pal.bg);
    sidebar(w, p, &mut f);
    let mut anchor = None;
    match w.step {
        STEP_WELCOME => page_welcome(w, p, &mut f, &mut anchor),
        STEP_REGION => page_region(w, p, &mut f, &mut anchor),
        STEP_DISK => page_disk(w, p, &mut f, &mut anchor),
        STEP_ACCOUNT => page_account(w, p, &mut f),
        STEP_REVIEW => page_review(w, p, &mut f),
        _ => page_install(w, p, &mut f),
    }
    if w.step < STEP_INSTALL {
        footer(w, p, &mut f);
    }
    if let (Some(d), Some(a)) = (w.dropdown, anchor) {
        dropdown_overlay(w, p, &mut f, d, a);
    }
    f
}

// ---------------------------------------------------------------------------------- widgets

fn title(p: &mut Painter, t: &str, sub: &str) {
    let pal = p.pal;
    p.text(CX as f32, 44.0, t, 24.0, true, pal.text, CW as f32);
    p.text(CX as f32, 72.0, sub, 13.0, false, pal.dim, CW as f32);
}

fn label(p: &mut Painter, x: i32, cy: i32, t: &str) -> f32 {
    let pal = p.pal;
    let max_w = ((CR - x) as f32).clamp(1.0, 400.0);
    p.text(x as f32, cy as f32, t, 13.5, true, pal.text, max_w)
}

/// Localized step title for the left step rail.
pub fn step_title(w: &Wizard, i: usize) -> String {
    match i {
        STEP_WELCOME => w.tr(MsgKey::Language).to_string(),
        STEP_REGION => format!("{} & {}", w.tr(MsgKey::Region), w.tr(MsgKey::Keyboard)),
        STEP_DISK => w.tr(MsgKey::Storage).to_string(),
        STEP_ACCOUNT => w.tr(MsgKey::Accounts).to_string(),
        STEP_REVIEW => w.tr_s("Review & Confirm").to_string(),
        _ => w.tr(MsgKey::InstallNfua).to_string(),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Btn {
    Primary,
    Secondary,
    Danger,
}

fn button(p: &mut Painter, f: &mut Frame, r: Rect, t: &str, kind: Btn, enabled: bool, a: Action) {
    let pal = p.pal;
    let hov = enabled && p.hovered(r);
    let down = enabled && p.is_pressed(r);
    let rad = p.r(8);
    let (fill, fg, border) = match (kind, enabled) {
        (_, false) => (mix(pal.card, pal.bg, 0.4), pal.faint, pal.border),
        (Btn::Primary, true) => {
            let f = if down {
                mix(pal.accent, hex(0x000000), 0.18)
            } else if hov {
                mix(pal.accent, hex(0xffffff), 0.12)
            } else {
                pal.accent
            };
            (f, pal.on_accent, pal.accent)
        }
        (Btn::Secondary, true) => {
            let f = if down {
                mix(pal.card, pal.accent, 0.18)
            } else if hov {
                pal.card_hover
            } else {
                pal.card
            };
            (f, pal.text, if down { pal.accent_fg } else { pal.border_strong })
        }
        (Btn::Danger, true) => {
            let f = if down {
                mix(pal.danger, hex(0x000000), 0.16)
            } else if hov {
                mix(pal.danger_bg, pal.danger, 0.25)
            } else {
                pal.danger_bg
            };
            let text_c = if down { hex(0xffffff) } else { pal.danger };
            (f, text_c, pal.danger)
        }
    };
    p.rfill(r, rad, border);
    p.rfill(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), (rad - 1).max(0), fill);
    p.text_center(r, t, 13.5, true, fg);
    f.hit(r, if enabled { a } else { Action::None });
}

/// A selectable pill / segment.
fn pill(p: &mut Painter, f: &mut Frame, r: Rect, t: &str, on: bool, enabled: bool, a: Action) {
    let pal = p.pal;
    let hov = enabled && p.hovered(r);
    let down = enabled && p.is_pressed(r);
    let rad = if p.modern { r.h / 2 } else { 4 };
    if on {
        let fill = if down { mix(pal.accent, hex(0x000000), 0.16) } else { pal.accent };
        p.rfill(r, rad, fill);
        p.text_center(r, t, 13.0, true, pal.on_accent);
    } else {
        let border = if down { pal.accent_fg } else if hov { pal.border_strong } else { pal.border };
        let fill = if down { mix(pal.card, pal.accent, 0.16) } else if hov { pal.card_hover } else { pal.card };
        p.rfill(r, rad, border);
        p.rfill(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), (rad - 1).max(0), fill);
        p.text_center(r, t, 13.0, false, if enabled { pal.text } else { pal.faint });
    }
    f.hit(r, if enabled { a } else { Action::None });
}

fn radio(p: &mut Painter, cx: f32, cy: f32, on: bool, enabled: bool) {
    let pal = p.pal;
    if on {
        p.circle(cx, cy, 8.0, pal.accent);
        p.circle(cx, cy, 3.5, pal.on_accent);
    } else {
        p.ring(cx, cy, 8.0, 1.5, if enabled { pal.border_strong } else { pal.border });
    }
}

fn checkbox(p: &mut Painter, x: i32, cy: i32, on: bool, enabled: bool) {
    let pal = p.pal;
    let r = Rect::new(x, cy - 9, 18, 18);
    if on {
        p.rfill(r, 4, pal.accent);
        p.check(x as f32, (cy - 9) as f32, 18.0, 2.2, pal.on_accent);
    } else {
        p.rfill(r, 4, if enabled { pal.border_strong } else { pal.border });
        p.rfill(Rect::new(x + 1, cy - 8, 16, 16), 3, pal.input);
    }
}

/// A text input with caret, placeholder and validation mark.
#[allow(clippy::too_many_arguments)]
fn input(p: &mut Painter, f: &mut Frame, w: &Wizard, r: Rect, field: Field, placeholder: &str, masked: bool, status: Option<Result<(), String>>) {
    let pal = p.pal;
    let focused = w.focus == Some(field);
    let tf = w.field(field);
    let rad = p.r(8);
    let bad = matches!(&status, Some(Err(m)) if !m.is_empty());
    let border = if bad {
        pal.danger
    } else if focused {
        pal.accent_fg
    } else if p.hovered(r) {
        pal.border_strong
    } else {
        pal.border
    };
    p.rfill(r, rad, border);
    let b = if focused { 2 } else { 1 };
    p.rfill(Rect::new(r.x + b, r.y + b, r.w - 2 * b, r.h - 2 * b), (rad - b).max(0), pal.input);
    let tx = (r.x + 12) as f32;
    let cy = (r.y + r.h / 2) as f32;
    let right_pad = match (masked, matches!(status, Some(Ok(())))) {
        (true, true) => 66.0,
        (true, false) => 42.0,
        (false, true) => 32.0,
        _ => 12.0,
    };
    let max_w = (r.w as f32 - 12.0 - right_pad).max(20.0);
    let font_size = 13.5;
    let is_luks = matches!(field, Field::LuksPassphrase | Field::LuksConfirm);
    let revealed = if is_luks { w.show_luks_passphrase } else { w.show_password };
    let is_masked = masked && !revealed;
    let total_chars = tf.len();
    let shown: String = if is_masked { "•".repeat(total_chars) } else { tf.text.clone() };
    let char_byte = |s: &str, ci: usize| -> usize {
        s.char_indices().nth(ci).map_or(s.len(), |(b, _)| b)
    };
    let cursor = tf.cursor.min(total_chars);
    let mut vis_start = 0usize;
    if focused && p.text_w(&shown, font_size, false) > max_w {
        let cur_b = char_byte(&shown, cursor);
        while vis_start < cursor {
            let vb = char_byte(&shown, vis_start);
            if p.text_w(&shown[vb..cur_b], font_size, false) <= (max_w - 4.0).max(16.0) {
                break;
            }
            vis_start += 1;
        }
    }
    let vis_b = char_byte(&shown, vis_start);
    let vis_shown = &shown[vis_b..];

    f.inputs.push(InputGeom {
        field,
        rect: r,
        text_x: tx,
        max_w,
        font_size,
        masked: is_masked,
        vis_start,
    });

    if tf.text.is_empty() {
        p.text(tx, cy, placeholder, font_size, false, pal.faint, max_w);
    } else {
        if focused {
            if let Some((lo, hi)) = tf.sel_range() {
                let s_lo = lo.max(vis_start);
                let s_hi = hi.max(vis_start);
                if s_hi > s_lo {
                    let lo_b = char_byte(&shown, s_lo);
                    let hi_b = char_byte(&shown, s_hi);
                    let x0 = tx + p.text_w(&shown[vis_b..lo_b], font_size, false).min(max_w);
                    let x1 = tx + p.text_w(&shown[vis_b..hi_b], font_size, false).min(max_w);
                    let rx0 = (x0 - 1.0).round() as i32;
                    let rx1 = (x1 + 1.0).round() as i32;
                    if rx1 > rx0 {
                        p.blend(rx0, r.y + 6, rx1 - rx0, r.h - 12, pal.accent, 0.45);
                    }
                }
            }
            p.text_clipped(tx, cy, vis_shown, font_size, false, pal.text, max_w);
        } else {
            p.text(tx, cy, &shown, font_size, false, pal.text, max_w);
        }
    }
    if focused {
        let c_idx = cursor.max(vis_start);
        let c_b = char_byte(&shown, c_idx);
        let cx = tx + p.text_w(&shown[vis_b..c_b], font_size, false).min(max_w);
        p.line(cx, cy - 8.0, cx, cy + 8.0, 1.4, pal.text);
    }
    if masked {
        let er = Rect::new(r.x + r.w - 38, r.y + 3, 34, r.h - 6);
        if p.hovered(er) {
            p.rfill(er, 6, pal.card_hover);
        }
        p.eye((er.x + 17) as f32, cy, 18.0, revealed, pal.dim);
        f.hit(r, Action::Focus(field));
        f.hit(er, if is_luks { Action::ToggleShowLuks } else { Action::ToggleShowPassword });
    } else {
        f.hit(r, Action::Focus(field));
    }
    if let Some(Ok(())) = status {
        let x = if masked { r.x + r.w - 62 } else { r.x + r.w - 28 };
        p.check(x as f32, cy - 9.0, 18.0, 2.2, pal.success);
    }
}

/// A button that opens a dropdown.
#[allow(clippy::too_many_arguments)]
fn dropdown_button(p: &mut Painter, f: &mut Frame, w: &Wizard, r: Rect, d: Dropdown, main: &str, detail: &str, anchor: &mut Option<Rect>, enabled: bool) {
    let pal = p.pal;
    let open = w.dropdown == Some(d);
    let rad = p.r(8);
    let border = if open { pal.accent_fg } else if enabled && p.hovered(r) { pal.border_strong } else { pal.border };
    p.rfill(r, rad, border);
    p.rfill(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), (rad - 1).max(0), if enabled { pal.input } else { mix(pal.input, pal.bg, 0.5) });
    let cy = (r.y + r.h / 2) as f32;
    let mw = p.text((r.x + 12) as f32, cy, main, 14.0, false, if enabled { pal.text } else { pal.faint }, (r.w - 44) as f32);
    if !detail.is_empty() && mw + 24.0 < (r.w - 60) as f32 {
        p.text((r.x + 12) as f32 + mw + 8.0, cy, detail, 12.0, false, pal.faint, (r.w - 52) as f32 - mw - 8.0);
    }
    p.chevron_down((r.x + r.w - 18) as f32, cy, 4.5, pal.dim);
    f.hit(r, if !enabled { Action::None } else if open { Action::CloseDropdown } else { Action::OpenDropdown(d) });
    if open {
        *anchor = Some(r);
    }
}

fn dropdown_overlay(w: &Wizard, p: &mut Painter, f: &mut Frame, d: Dropdown, a: Rect) {
    let pal = p.pal;
    // clicks outside close the list
    f.hit(Rect::new(0, 0, WIN_W, WIN_H), Action::CloseDropdown);
    let items = dropdown_items(w, d);
    let row = 32;
    let rows = items.len().clamp(1, 9);
    let h = rows as i32 * row + 8;
    let width = a.w.max(260);
    let below = a.y + a.h + 4;
    let y = if below + h <= WIN_H - 8 { below } else { (a.y - 4 - h).max(8) };
    let x = a.x.min(WIN_W - width - 8);
    let r = Rect::new(x, y, width, h);
    // shadow
    p.rfill_alpha(Rect::new(x - 2, y + 2, width + 4, h + 6), p.r(10), hex(0x000000), if pal.light { 0.10 } else { 0.35 });
    p.card(r, pal.card, pal.border_strong);
    f.hit(r, Action::None);
    let max = items.len().saturating_sub(rows);
    let off = w.dd_scroll.min(max);
    f.scrolls.push((r, Scroll::Dropdown, max));
    f.dd_rows = rows;
    for (i, (main, det, sel)) in items.iter().enumerate().skip(off).take(rows) {
        let ry = y + 4 + (i - off) as i32 * row;
        let rr = Rect::new(x + 4, ry, width - 8, row);
        if *sel {
            p.rfill(rr, p.r(6), mix(pal.card, pal.accent, 0.22));
        } else if p.hovered(rr) {
            p.rfill(rr, p.r(6), pal.card_hover);
        }
        let cy = (ry + row / 2) as f32;
        let mw = p.text((x + 14) as f32, cy, main, 13.5, *sel, pal.text, (width - 40) as f32);
        let avail = (width - 44) as f32 - mw - 10.0;
        if !det.is_empty() && avail > 20.0 {
            p.text((x + 14) as f32 + mw + 10.0, cy, det, 12.0, false, pal.faint, avail);
        }
        if *sel {
            p.check((x + width - 30) as f32, cy - 8.0, 16.0, 2.0, pal.accent_fg);
        }
        f.hit(rr, Action::Pick(d, i));
    }
    if max > 0 {
        draw_vscrollbar(p, f, Scroll::Dropdown, x + width - 7, y + 6, h - 12, rows as i32, items.len() as i32, off, max, 24, false);
    }
}

// ---------------------------------------------------------------------------------- frame

fn sidebar(w: &Wizard, p: &mut Painter, f: &mut Frame) {
    let pal = p.pal;
    p.fill(0, 0, SIDEBAR_W, WIN_H, pal.sidebar);
    p.fill(SIDEBAR_W - 1, 0, 1, WIN_H, pal.border);
    p.emblem(22, 24, 36);
    let hdr = w.tr(MsgKey::InstallNfua);
    let hdr_sz = if p.text_w(hdr, 15.5, true) > 134.0 { 12.5 } else { 15.5 };
    p.text(70.0, 35.0, hdr, hdr_sz, true, pal.text, 136.0);
    p.text(70.0, 54.0, NFUA_RELEASE_LABEL, 12.0, false, pal.dim, 136.0);
    for i in 0..STEPS.len() {
        let name = step_title(w, i);
        let y = 100 + i as i32 * 48;
        let row = Rect::new(10, y, SIDEBAR_W - 20, 40);
        let active = w.step == i;
        let done = i < w.step || (i == STEP_INSTALL && w.install.phase == Phase::Done);
        let clickable = !active && w.can_go(i) && i < STEP_INSTALL;
        if active {
            p.rfill(row, p.r(8), mix(pal.sidebar, pal.accent, if pal.light { 0.14 } else { 0.22 }));
            p.fill(10, y + 8, 3, 24, pal.accent_fg);
        } else if clickable && p.hovered(row) {
            p.rfill(row, p.r(8), mix(pal.sidebar, pal.text, 0.06));
        }
        let (cx, cy) = (38.0, (y + 20) as f32);
        let failed = i == STEP_INSTALL && matches!(w.install.phase, Phase::Failed { .. });
        let finished = i == STEP_INSTALL && w.install.phase == Phase::Done;
        if failed {
            p.circle(cx, cy, 12.0, pal.danger);
            p.cross(cx - 8.0, cy - 8.0, 16.0, 2.2, hex(0xffffff));
        } else if (done && !active) || finished {
            p.circle(cx, cy, 12.0, pal.success);
            p.check(cx - 8.0, cy - 8.0, 16.0, 2.2, hex(0xffffff));
        } else if active {
            p.circle(cx, cy, 12.0, pal.accent);
            p.text_center(Rect::new(26, y + 8, 24, 24), &(i + 1).to_string(), 12.5, true, pal.on_accent);
        } else {
            p.ring(cx, cy, 12.0, 1.5, pal.border_strong);
            p.text_center(Rect::new(26, y + 8, 24, 24), &(i + 1).to_string(), 12.5, true, pal.faint);
        }
        let c = if active { pal.text } else if done || clickable { pal.dim } else { pal.faint };
        let step_sz = if p.text_w(&name, 13.5, active) > 138.0 { 11.5 } else { 13.5 };
        p.text(60.0, cy, &name, step_sz, active, c, 140.0);
        if clickable {
            f.hit(row, Action::GoStep(i));
        }
    }
    // firmware and mode at the bottom
    let mut y = WIN_H - 40;
    if w.dry_run {
        let r = Rect::new(16, y - 34, SIDEBAR_W - 32, 26);
        p.rfill(r, p.r(6), pal.warn_bg);
        p.text_center(r, "Dry run · nothing is written", 12.0, true, pal.warn);
    }
    let fw = if w.probe.uefi { "UEFI firmware" } else { "BIOS firmware" };
    p.circle(22.0, (y + 13) as f32, 3.5, pal.success);
    p.text(32.0, (y + 13) as f32, fw, 12.0, false, pal.dim, 160.0);
    y += 0;
    let _ = y;
}

fn footer(w: &Wizard, p: &mut Painter, f: &mut Frame) {
    let pal = p.pal;
    p.fill(SIDEBAR_W, FOOT_Y, WIN_W - SIDEBAR_W, 1, pal.border);
    let by = FOOT_Y + 12;
    let cancel_lbl = if w.confirm_cancel {
        w.tr_s("Exit installer?")
    } else {
        w.tr(MsgKey::Cancel)
    };
    let cw = (p.text_w(cancel_lbl, 13.5, true).ceil() as i32 + 26).clamp(88, 170);
    let left_end = if w.step > 0 {
        let back_lbl = w.tr(MsgKey::Back);
        let bw = (p.text_w(back_lbl, 13.5, true).ceil() as i32 + 28).clamp(96, 150);
        button(p, f, Rect::new(CX, by, bw, 36), back_lbl, Btn::Secondary, true, Action::Back);
        let gap = 24;
        let cancel_kind = if w.confirm_cancel { Btn::Danger } else { Btn::Secondary };
        button(p, f, Rect::new(CX + bw + gap, by, cw, 36), cancel_lbl, cancel_kind, true, Action::Cancel);
        CX + bw + gap + cw
    } else {
        let try_lbl = w.tr(MsgKey::TryLive);
        let tw = (p.text_w(try_lbl, 13.5, true).ceil() as i32 + 28).clamp(130, 260);
        button(p, f, Rect::new(CX, by, tw, 36), try_lbl, Btn::Secondary, true, Action::KeepLive);
        CX + tw
    };
    let block = w.blocker(w.step);
    let review = w.step == STEP_REVIEW;
    let next_lbl = if review { w.tr(MsgKey::InstallNfua) } else { w.tr(MsgKey::Next) };
    let nw = if review {
        (p.text_w(next_lbl, 13.5, true).ceil() as i32 + 32).clamp(176, 240)
    } else {
        (p.text_w(next_lbl, 13.5, true).ceil() as i32 + 32).clamp(128, 180)
    };
    let nr = Rect::new(CR - nw, by, nw, 36);
    if review {
        button(p, f, nr, next_lbl, Btn::Primary, block.is_none(), Action::Install);
    } else {
        button(p, f, nr, next_lbl, Btn::Primary, block.is_none(), Action::Next);
    }
    if let Some(msg) = block.filter(|m| !m.is_empty()) {
        let avail = nr.x - 14 - (left_end + 10);
        if avail >= 40 {
            p.text_right_max((nr.x - 14) as f32, (by + 18) as f32, &msg, 12.5, false, pal.dim, avail as f32);
        }
    }
}

// ---------------------------------------------------------------------------------- page 1

fn page_welcome(w: &Wizard, p: &mut Painter, f: &mut Frame, _anchor: &mut Option<Rect>) {
    let pal = p.pal;
    title(p, w.tr(MsgKey::WelcomeToNfua), w.tr_s("Pick your language and how NFUA OS looks. Everything can be changed later in Settings."));
    // hardware strip
    let strip = Rect::new(CX, 88, CW, 30);
    p.card(strip, pal.card, pal.border);
    let mut x = (CX + 14) as f32;
    let mut chips = w.hardware_chips();
    chips.sort_by_key(|(_, ok)| *ok);
    for (t, ok) in chips {
        let tw = p.text_w(&t, 12.5, !ok).min(220.0);
        if x + tw + 18.0 > CR as f32 - 8.0 {
            break;
        }
        p.circle(x + 4.0, 103.0, 4.0, if ok { pal.success } else { pal.danger });
        p.text(x + 14.0, 103.0, &t, 12.5, !ok, if ok { pal.text } else { pal.danger }, 220.0);
        x += tw + 34.0;
    }
    // language: flagship pills + search input + 50-language scrollable list
    let lang_lbl = w.tr(MsgKey::Language);
    let lw_lang = label(p, CX, 132, lang_lbl);
    let langs = w.languages_filtered();
    let active = w.active_locale_meta();
    let rtl_tag = if active.rtl { " · RTL" } else { "" };
    let status_lbl = format!(
        "{} · {}{} · {}/{}",
        active.native_name,
        active.code,
        rtl_tag,
        langs.len(),
        Wizard::i18n_languages().len()
    );
    p.text_right_max(CR as f32, 132.0, &status_lbl, 12.0, false, pal.accent_fg, (CW as f32 - lw_lang - 16.0).max(120.0));

    let mut qx = CX;
    for &code in LANG_FLAGSHIP_CODES {
        let Some(meta) = nfua_common_rs::i18n::find_locale(code) else { continue };
        let on = w.locale_code == meta.code;
        let tw = (p.text_w(meta.native_name, 13.0, on).ceil() as i32 + 22).max(52);
        if qx + tw > CR {
            break;
        }
        pill(p, f, Rect::new(qx, 144, tw, 28), meta.native_name, on, true, Action::SetLocale(meta.code));
        qx += tw + 6;
    }

    let extra_pack = crate::system::language_extra_pack(&w.locale_code);
    let compact = extra_pack.is_some();

    let search_ph = format!("{} (English, native, BCP-47, rtl)…", w.tr(MsgKey::Search));
    let search_y = if compact { 176 } else { 178 };
    let search_h = if compact { 26 } else { 28 };
    input(p, f, w, Rect::new(CX, search_y, CW, search_h), Field::LangFilter, &search_ph, false, None);

    let list = if compact { Rect::new(CX, 206, CW, 112) } else { Rect::new(CX, 212, CW, 124) };
    p.card(list, pal.card, pal.border);
    let row = if compact { 26 } else { 29 };
    let vis = ((list.h - 8) / row).max(1) as usize;
    let max = langs.len().saturating_sub(vis);
    let off = w.lang_scroll.min(max);
    f.scrolls.push((list, Scroll::Lang, max));
    if langs.is_empty() {
        p.text_center(list, w.tr_s("No language matches"), 13.0, false, pal.faint);
    }
    for (i, m) in langs.iter().enumerate().skip(off).take(vis) {
        let ry = list.y + 4 + (i - off) as i32 * row;
        let rr = Rect::new(list.x + 4, ry, list.w - 14, row);
        let sel = m.code == w.locale_code;
        if sel {
            p.rfill(rr, p.r(6), pal.accent);
        } else if p.hovered(rr) {
            p.rfill(rr, p.r(6), pal.card_hover);
        }
        let cy = (ry + row / 2) as f32;
        let fg = if sel { pal.on_accent } else { pal.text };
        let dim_fg = if sel { mix(pal.on_accent, pal.accent, 0.22) } else { pal.dim };
        if sel {
            p.check((rr.x + 8) as f32, cy - 8.0, 16.0, 2.0, pal.on_accent);
        } else {
            p.circle((rr.x + 16) as f32, cy, 3.0, pal.border_strong);
        }
        let badge_y = ry + (row - 19) / 2;
        let tag_w = (p.text_w(m.code, 11.0, sel).ceil() as i32 + 12).max(32);
        let tag_r = Rect::new(rr.x + rr.w - 8 - tag_w, badge_y, tag_w, 19);
        let tag_bg = if sel { mix(pal.accent, hex(0xffffff), 0.22) } else { mix(pal.card, pal.text, 0.08) };
        p.rfill(tag_r, p.r(4), tag_bg);
        p.text_center_pad(tag_r, m.code, 11.0, sel, fg, 4.0);
        let mut badge_left = tag_r.x;
        if m.rtl {
            let rtl_w = 34;
            let rtl_r = Rect::new(badge_left - 6 - rtl_w, badge_y, rtl_w, 19);
            let rtl_bg = if sel { mix(pal.accent, hex(0xffffff), 0.28) } else { pal.warn_bg };
            let rtl_fg = if sel { pal.on_accent } else { pal.warn };
            p.rfill(rtl_r, p.r(4), rtl_bg);
            p.text_center_pad(rtl_r, "RTL", 10.5, true, rtl_fg, 4.0);
            badge_left = rtl_r.x;
        }
        let max_text_right = (badge_left - 10) as f32;
        let nx = (rr.x + 30) as f32;
        let max_native = (max_text_right - nx).max(40.0);
        let nw = p.text(nx, cy, m.native_name, 13.0, sel, fg, max_native);
        if m.english_name != m.native_name {
            let ex = nx + nw + 10.0;
            if ex + 24.0 < max_text_right {
                p.text(ex, cy, m.english_name, 12.0, false, dim_fg, max_text_right - ex);
            }
        }
        f.hit(rr, Action::SetLocale(m.code));
    }
    if max > 0 {
        draw_vscrollbar(p, f, Scroll::Lang, list.x + list.w - 7, list.y + 6, list.h - 12, vis as i32, langs.len() as i32, off, max, 24, false);
    }

    if let Some(pack) = extra_pack {
        let ey = 335;
        let er = Rect::new(CX, ey - 12, CW, 24);
        let online = w.probe.online;
        if online && p.hovered(er) {
            p.rfill(er, p.r(6), mix(pal.bg, pal.text, 0.04));
        }
        checkbox(p, CX, ey, w.install_lang_extras && online, online);
        let lbl = if online {
            format!("{} {}", w.tr_s("Download"), pack.title)
        } else {
            format!("{} {} ({})", w.tr_s("Download"), pack.title, w.tr_s("requires internet"))
        };
        p.text((CX + 28) as f32, ey as f32, &lbl, 12.5, online, if online { pal.text } else { pal.faint }, (CW - 32) as f32);
        f.hit(er, if online { Action::ToggleLangExtras } else { Action::None });
    }

    // display scale
    let scale_lbl_y = if compact { 360 } else { 350 };
    let scale_pill_y = if compact { 373 } else { 364 };
    let scale_pill_h = if compact { 36 } else { 40 };
    let scale_lbl = w.tr(MsgKey::Display);
    let lw = label(p, CX, scale_lbl_y, scale_lbl);
    let det = match w.primary_monitor() {
        Some(m) => {
            let inch = display::diagonal_inches(m.mm_w, m.mm_h).map(|d| format!(" · {d:.0}\"")).unwrap_or_default();
            format!("{} · {}{inch} · {} {}", m.output, display::describe(m), w.tr_s("recommended"), pct(w.recommended_scale))
        }
        None => format!("{} {}", w.tr_s("recommended"), pct(w.recommended_scale)),
    };
    p.text(CX as f32 + lw + 12.0, scale_lbl_y as f32, &det, 12.0, false, pal.dim, CW as f32 - lw - 12.0);
    let n = SCALE_PILLS.len() as i32;
    let gap = 10;
    let pw = (CW - gap * (n - 1)) / n;
    for (i, s) in SCALE_PILLS.iter().enumerate() {
        let r = Rect::new(CX + i as i32 * (pw + gap), scale_pill_y, pw, scale_pill_h);
        let on = (w.scale - s).abs() < 0.01;
        let hov = p.hovered(r);
        let rad = p.r(10);
        if on {
            p.rfill(r, rad, pal.accent);
        } else {
            p.rfill(r, rad, if hov { pal.border_strong } else { pal.border });
            p.rfill(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), rad - 1, if hov { pal.card_hover } else { pal.card });
        }
        let fg = if on { pal.on_accent } else { pal.text };
        let rec = (w.recommended_scale - s).abs() < 0.01;
        if rec {
            p.text_center(Rect::new(r.x, r.y + 2, r.w, 18), &pct(*s), 14.5, true, fg);
            p.text_center(Rect::new(r.x, r.y + 19, r.w, 15), w.tr_s("Recommended"), 10.5, false, if on { pal.on_accent } else { pal.accent_fg });
        } else {
            p.text_center(r, &pct(*s), 14.5, true, fg);
        }
        f.hit(r, Action::SetScale(*s));
    }
    // appearance
    let app_lbl_y = if compact { 423 } else { 420 };
    let app_card_y = if compact { 435 } else { 434 };
    let app_card_h = if compact { 92 } else { 100 };
    let style_x = CX + 2 * 164;
    p.text(CX as f32, app_lbl_y as f32, w.tr(MsgKey::Themes), 13.5, true, pal.text, (style_x - CX - 12) as f32);
    p.text(style_x as f32, app_lbl_y as f32, w.tr(MsgKey::LayoutAndStyle), 13.5, true, pal.text, (CR - style_x) as f32);
    let cards: [(&str, &str, bool, Action); 4] = [
        (w.tr(MsgKey::Dark), w.tr_s("Easy on the eyes"), !w.light, Action::SetLight(false)),
        (w.tr(MsgKey::Light), w.tr_s("Bright and clear"), w.light, Action::SetLight(true)),
        (w.tr_s("Classic"), w.tr_s("Square, familiar"), !w.modern, Action::SetModern(false)),
        (w.tr_s("Modern"), w.tr_s("Rounded, airy"), w.modern, Action::SetModern(true)),
    ];
    for (i, (name, sub, on, a)) in cards.into_iter().enumerate() {
        let cx_card = CX + i as i32 * 164;
        let w_card = if i == 3 { CR - cx_card } else { 152 };
        let r = Rect::new(cx_card, app_card_y, w_card, app_card_h);
        look_card(p, f, r, i, name, sub, on, a);
    }
    // live display
    let ly = 550;
    let has = !w.monitors.is_empty();
    let row = Rect::new(CX, ly - 12, CW, 42);
    checkbox(p, CX, ly, w.apply_live_display && has, has);
    p.text((CX + 28) as f32, ly as f32, w.tr_s("Keep this display mode on the new system"), 13.5, true, if has { pal.text } else { pal.faint }, 520.0);
    let cap = match w.primary_monitor() {
        Some(m) if w.monitors.len() > 1 => format!("{} monitors: {} on {} and more, at {} — saved for your account", w.monitors.len(), display::describe(m), m.output, pct(w.scale)),
        Some(m) => format!("{} on {} at {} — saved for your account", display::describe(m), m.output, pct(w.scale)),
        None => w.tr_s("The live session reported no monitor").into(),
    };
    p.text((CX + 28) as f32, (ly + 18) as f32, &cap, 12.0, false, pal.dim, (CW - 28) as f32);
    f.hit(row, if has { Action::ToggleLiveDisplay } else { Action::None });
}

/// A theme / style card with a small preview.
#[allow(clippy::too_many_arguments)]
fn look_card(p: &mut Painter, f: &mut Frame, r: Rect, i: usize, name: &str, sub: &str, on: bool, a: Action) {
    let pal = p.pal;
    let hov = p.hovered(r);
    let rad = p.r(10);
    p.rfill(r, rad, if on { pal.accent_fg } else if hov { pal.border_strong } else { pal.border });
    let b = if on { 2 } else { 1 };
    p.rfill(Rect::new(r.x + b, r.y + b, r.w - 2 * b, r.h - 2 * b), rad - b, if hov && !on { pal.card_hover } else { pal.card });
    // preview
    let compact_card = r.h < 96;
    let pv = Rect::new(r.x + 10, r.y + 8, r.w - 20, if compact_card { 40 } else { 48 });
    let (light, modern) = match i {
        0 => (false, p.modern),
        1 => (true, p.modern),
        2 => (pal.light, false),
        _ => (pal.light, true),
    };
    let t = super::paint::Palette::new(light);
    let pr = if modern { 7 } else { 2 };
    p.rfill(pv, pr, t.bg);
    // a window
    let win = Rect::new(pv.x + 10, pv.y + 6, pv.w - 34, pv.h - 19);
    p.rfill(win, if modern { 6 } else { 1 }, t.border);
    p.rfill(Rect::new(win.x + 1, win.y + 1, win.w - 2, win.h - 2), if modern { 5 } else { 0 }, t.card);
    p.fill(win.x + 1, win.y + 1, win.w - 2, 6, if modern { t.card } else { t.sidebar });
    p.fill(win.x + 8, win.y + 11, win.w / 2, 3, t.text);
    p.fill(win.x + 8, win.y + 17, win.w / 3, 3, t.faint);
    p.rfill(Rect::new(win.x + win.w - 26, win.y + win.h - 9, 18, 6), if modern { 3 } else { 1 }, t.accent);
    // the taskbar
    if modern {
        p.rfill(Rect::new(pv.x + pv.w / 2 - 30, pv.y + pv.h - 11, 60, 8), 4, t.sidebar);
        for k in 0..3 {
            p.rfill(Rect::new(pv.x + pv.w / 2 - 20 + k * 14, pv.y + pv.h - 9, 6, 4), 2, if k == 0 { hex(0x38bdf8) } else { t.faint });
        }
    } else {
        p.fill(pv.x, pv.y + pv.h - 9, pv.w, 9, t.sidebar);
        p.fill(pv.x + 4, pv.y + pv.h - 7, 5, 5, hex(0x38bdf8));
    }
    let ty1 = if compact_card { r.y + 62 } else { r.y + 70 };
    let ty2 = if compact_card { r.y + 79 } else { r.y + 87 };
    p.text((r.x + 12) as f32, ty1 as f32, name, 13.5, true, pal.text, (r.w - 40) as f32);
    p.text((r.x + 12) as f32, ty2 as f32, sub, 11.5, false, pal.dim, (r.w - 20) as f32);
    if on {
        p.circle((r.x + r.w - 20) as f32, (ty1 + 2) as f32, 9.0, pal.accent);
        p.check((r.x + r.w - 27) as f32, (ty1 - 5) as f32, 14.0, 2.0, pal.on_accent);
    }
    f.hit(r, a);
}

// ---------------------------------------------------------------------------------- page 2

fn page_region(w: &Wizard, p: &mut Painter, f: &mut Frame, anchor: &mut Option<Rect>) {
    let pal = p.pal;
    let reg_title = format!("{} & {}", w.tr(MsgKey::Region), w.tr(MsgKey::Keyboard));
    title(p, &reg_title, w.tr_s("Your time zone and how you type."));
    // ---- time zone (left)
    let lw = 320;
    let tz_lbl_w = label(p, CX, 104, w.tr_s("Time zone"));
    let (city, _) = tz_parts(&w.timezone);
    p.text_right_max((CX + lw) as f32, 104.0, &city, 13.0, true, pal.accent_fg, (lw as f32 - tz_lbl_w - 10.0).max(80.0));
    let tz_ph = format!("{}…", w.tr(MsgKey::Search));
    input(p, f, w, Rect::new(CX, 118, lw, 36), Field::TzFilter, &tz_ph, false, None);
    let mut x = CX;
    let mut y = 164;
    for (tz, name) in TZ_QUICK {
        let cw = p.text_w(name, 12.5, false) as i32 + 24;
        if x + cw > CX + lw {
            x = CX;
            y += 34;
        }
        pill(p, f, Rect::new(x, y, cw, 28), name, w.timezone == *tz, true, Action::SetTz(tz.to_string()));
        x += cw + 6;
    }
    let ly = y + 38;
    let list = Rect::new(CX, ly, lw, FOOT_Y - 16 - ly);
    p.card(list, pal.card, pal.border);
    let zones = w.zones_filtered();
    let row = 30;
    let vis = ((list.h - 8) / row).max(1) as usize;
    f.tz_rows = vis;
    let max = zones.len().saturating_sub(vis);
    let off = w.tz_scroll.min(max);
    f.scrolls.push((list, Scroll::Tz, max));
    if zones.is_empty() {
        p.text_center(list, w.tr_s("No time zone matches"), 13.0, false, pal.faint);
    }
    for (i, z) in zones.iter().enumerate().skip(off).take(vis) {
        let ry = list.y + 4 + (i - off) as i32 * row;
        let rr = Rect::new(list.x + 4, ry, list.w - 14, row);
        let sel = *z == w.timezone;
        if sel {
            p.rfill(rr, p.r(6), pal.accent);
        } else if p.hovered(rr) {
            p.rfill(rr, p.r(6), pal.card_hover);
        }
        let (c, region) = tz_parts(z);
        let cy = (ry + row / 2) as f32;
        let fg = if sel { pal.on_accent } else { pal.text };
        let cw2 = p.text((rr.x + 10) as f32, cy, &c, 13.5, sel, fg, 170.0);
        let max_reg_w = ((rr.w - 20) as f32 - cw2 - 10.0).max(40.0);
        p.text_right_max(
            (rr.x + rr.w - 10) as f32,
            cy,
            &region,
            12.0,
            false,
            if sel { mix(pal.on_accent, pal.accent, 0.3) } else { pal.faint },
            max_reg_w,
        );
        f.hit(rr, Action::SetTz(z.to_string()));
    }
    if max > 0 {
        draw_vscrollbar(p, f, Scroll::Tz, list.x + list.w - 7, list.y + 6, list.h - 12, vis as i32, zones.len() as i32, off, max, 24, false);
    }
    // ---- keyboard (right)
    let rx = CX + lw + 26;
    let rw = CR - rx;
    label(p, rx, 104, w.tr(MsgKey::Keyboard));
    let half = (rw - 10) / 2;
    let dy = 120;
    p.text(rx as f32, (dy + 6) as f32, w.tr_s("Main layout"), 12.0, false, pal.dim, half as f32);
    p.text((rx + half + 10) as f32, (dy + 6) as f32, w.tr_s("Second layout (optional)"), 12.0, false, pal.dim, half as f32);
    dropdown_button(p, f, w, Rect::new(rx, dy + 18, half, 36), Dropdown::KbMain, &kb_name(&w.kb_main), "", anchor, true);
    let extra = w.kb_extra.as_deref().map(kb_name).unwrap_or_else(|| w.tr_s("None").into());
    dropdown_button(p, f, w, Rect::new(rx + half + 10, dy + 18, half, 36), Dropdown::KbExtra, &extra, "", anchor, true);
    let active = w.kb_preset_active();
    let py = dy + 62;
    for (i, (name, _, _)) in KB_PRESETS.iter().enumerate() {
        let r = Rect::new(rx, py + i as i32 * 34, rw, 28);
        pill(p, f, r, name, active == Some(i), true, Action::KbPreset(i));
    }
    let sub_y = py + KB_PRESETS.len() as i32 * 34 + 6;
    let sub_lines = p.wrap(
        w.tr_s("Pick any main & second layout above; add more anytime in Settings."),
        11.5,
        false,
        rw as f32,
    );
    let sub_shown = sub_lines.len().clamp(1, 2);
    for (i, l) in sub_lines.iter().take(sub_shown).enumerate() {
        p.text(rx as f32, (sub_y + i as i32 * 15) as f32, l, 11.5, false, pal.faint, rw as f32);
    }
    let sy = sub_y + sub_shown as i32 * 15 + 16;
    let two = w.kb_extra.is_some();
    label(p, rx, sy, w.tr_s("Switch layouts with"));
    let sw: Vec<&(&str, &str)> = KB_SWITCHES.iter().filter(|s| s.0 != "grp:caps_toggle").collect();
    for (i, (v, name)) in sw.iter().enumerate() {
        let r = Rect::new(rx + (i as i32 % 2) * (half + 10), sy + 14 + (i as i32 / 2) * 38, half, 32);
        let short = name.trim_end_matches(" (on release)");
        pill(p, f, r, short, two && w.kb_switch == *v, two, Action::SetSwitch(v));
    }
    let ty = sy + 14 + 2 * 38 + 18;
    label(p, rx, ty, w.tr_s("Try your keyboard"));
    input(p, f, w, Rect::new(rx, ty + 14, rw, 38), Field::TestTyping, w.tr_s("Type here to test…"), false, None);
    let hint = if !two {
        w.tr_s("One layout: nothing to switch.").to_string()
    } else if w.kb_switch.is_empty() {
        w.tr_s("No switch key: use the layout button on the taskbar.").to_string()
    } else if w.kb_switch.ends_with("_release") {
        w.tr_s("{key}: switches when you let go, so shortcuts like Ctrl+Shift+T never flip the layout.")
            .replace("{key}", switch_label(&w.kb_switch).trim_end_matches(" (on release)"))
    } else {
        w.tr_s("{key} switches layouts.").replace("{key}", switch_label(&w.kb_switch))
    };
    let lines = p.wrap(&hint, 12.0, false, rw as f32);
    for (i, l) in lines.iter().take(3).enumerate() {
        p.text(rx as f32, (ty + 66 + i as i32 * 16) as f32, l, 12.0, false, pal.dim, rw as f32);
    }
}

// ---------------------------------------------------------------------------------- page 3

/// The disk page's header: title, a note (or the subtitle), optional pager count, and the two editor buttons.
fn disk_header(w: &Wizard, p: &mut Painter, f: &mut Frame, pager: Option<&str>) {
    let pal = p.pal;
    let bw = |p: &mut Painter, t: &str| p.text_w(t, 13.0, true).ceil() as i32 + 28;
    let edit = w.tr_s("Edit partitions…");
    let refresh = w.tr(MsgKey::Refresh);
    let title_txt = w.tr_s("Disk & Partitions");
    let rr = Rect::new(CR - bw(p, refresh), DISK_HDR_Y, bw(p, refresh), DISK_HDR_H);
    let er = Rect::new(rr.x - 8 - bw(p, edit), DISK_HDR_Y, bw(p, edit), DISK_HDR_H);
    p.text(CX as f32, 44.0, title_txt, 24.0, true, pal.text, (er.x - CX - 16) as f32);
    let sub_max_w = if let Some(pg) = pager {
        let pw = p.text_right_max(CR as f32, 72.0, pg, 12.0, true, pal.accent_fg, 100.0);
        (CW as f32 - pw - 14.0).max(160.0)
    } else {
        CW as f32
    };
    match &w.disk_status {
        Some(note) => p.text(CX as f32, 72.0, note, 13.0, true, pal.accent_fg, sub_max_w),
        None => p.text(CX as f32, 72.0, w.tr_s("Where NFUA OS goes. Disks you start from or run on are locked."), 13.0, false, pal.dim, sub_max_w),
    };
    small_button(p, f, er, edit, Action::OpenDiskMgmt);
    small_button(p, f, rr, refresh, Action::RefreshDisks);
}

/// A compact secondary button (header rows).
fn small_button(p: &mut Painter, f: &mut Frame, r: Rect, t: &str, a: Action) {
    let pal = p.pal;
    let hov = p.hovered(r);
    let down = p.is_pressed(r);
    let rad = p.r(8);
    let border = if down { pal.accent_fg } else { pal.border_strong };
    let fill = if down { mix(pal.card, pal.accent, 0.18) } else if hov { pal.card_hover } else { pal.card };
    p.rfill(r, rad, border);
    p.rfill(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), (rad - 1).max(0), fill);
    p.text_center(r, t, 13.0, true, pal.text);
    f.hit(r, a);
}

fn draw_disk_card(w: &Wizard, p: &mut Painter, f: &mut Frame, d: &crate::probe::DiskInfo, r: Rect) {
    let pal = p.pal;
    let locked = w.disk_locked(d);
    let sel = w.disk.as_deref() == Some(d.path.as_str());
    let hov = locked.is_none() && p.hovered(r);
    let rad = p.r(10);
    p.rfill(r, rad, if sel { pal.accent_fg } else if hov { pal.border_strong } else { pal.border });
    let b = if sel { 2 } else { 1 };
    let bg = if sel { mix(pal.card, pal.accent, 0.12) } else if hov { pal.card_hover } else { pal.card };
    p.rfill(Rect::new(r.x + b, r.y + b, r.w - 2 * b, r.h - 2 * b), rad - b, bg);
    let size_txt = human_size(d.size_bytes);
    let size_max_w = ((r.w / 2 - 10).max(40)) as f32;
    let size_w = p.text_right_max((r.x + r.w - 12) as f32, (r.y + 17) as f32, &size_txt, 14.0, true, pal.text, size_max_w);
    let tl = transport_label(d);
    let natural_tw = p.text_w(tl, 11.0, true).ceil() as i32 + 12;
    let max_tw = (r.w - 24 - size_w.ceil() as i32 - 8).max(32);
    let tw = natural_tw.min(max_tw);
    let tr = Rect::new(r.x + 12, r.y + 8, tw, 18);
    p.rfill(tr, p.r(5), mix(bg, pal.accent_fg, 0.2));
    p.text_center_pad(tr, tl, 11.0, true, pal.accent_fg, 4.0);
    let model = if d.model.is_empty() { "Disk".to_string() } else { d.model.clone() };
    p.text((r.x + 12) as f32, (r.y + 39) as f32, &model, 13.0, true, pal.text, (r.w - 24) as f32);
    let mut bx = (r.x + 12) as f32;
    let path_w = p.text(bx, (r.y + 57) as f32, &d.path, 11.5, false, pal.dim, (r.w - 24) as f32);
    bx += path_w + 8.0;
    for bdg in disk_badges(d).iter().take(3) {
        let avail = (r.x + r.w - 8) as f32 - bx;
        if avail < 36.0 {
            break;
        }
        let natural_bw = p.text_w(bdg, 10.5, true) + 12.0;
        let bw = if natural_bw <= avail {
            natural_bw
        } else if avail >= 52.0 {
            avail
        } else {
            break;
        };
        let br = Rect::new(bx as i32, r.y + 49, bw as i32, 16);
        let c = match bdg.as_str() {
            "NTFS" => PART_OTHER,
            "Linux" => PART_LINUX,
            "EFI" => PART_ESP,
            "Live" => pal.dim,
            _ => PART_OTHER,
        };
        p.rfill(br, p.r(4), mix(bg, c, 0.25));
        p.text_center_pad(br, bdg, 10.5, true, if pal.light { mix(c, hex(0x000000), 0.35) } else { c }, 4.0);
        bx += bw + 5.0;
    }
    if let Some(why) = locked {
        p.rfill_alpha(r, rad, pal.bg, 0.55);
        let lw = (p.text_w(why, 11.0, true).ceil() as i32 + 30).min(r.w - 16);
        let lr = Rect::new((r.x + r.w - lw - 8).max(r.x + 8), r.y + r.h - 24, lw, 20);
        p.rfill(lr, p.r(5), pal.warn_bg);
        p.lock((lr.x + 5) as f32, (lr.y + 3) as f32, 13.0, pal.warn);
        p.text((lr.x + 22) as f32, (lr.y + 10) as f32, why, 11.0, true, pal.warn, (lw - 26).max(20) as f32);
        f.hit(r, Action::None);
    } else {
        f.hit(r, Action::SelectDisk(d.path.clone()));
    }
}

fn page_disk(w: &Wizard, p: &mut Painter, f: &mut Frame, anchor: &mut Option<Rect>) {
    let pal = p.pal;
    let disks = w.disks();
    let max_disk_scroll = disks.len().saturating_sub(3);
    let disk_off = w.disk_scroll.min(max_disk_scroll);
    let pager_txt = if disks.len() > 3 {
        Some(format!("{}–{} / {}", disk_off + 1, (disk_off + 3).min(disks.len()), disks.len()))
    } else {
        None
    };
    disk_header(w, p, f, pager_txt.as_deref());
    // disk cards: 1..=3 single row, 4+ 3-card horizontal paged strip
    if disks.len() <= 3 {
        let n = disks.len().max(1) as i32;
        let gap = 12;
        let cw = ((CW - gap * (n - 1)) / n).min(260);
        for (i, d) in disks.iter().enumerate() {
            let r = Rect::new(CX + i as i32 * (cw + gap), 92, cw, 72);
            draw_disk_card(w, p, f, d, r);
        }
    } else {
        let strip_rect = Rect::new(CX, 92, CW, 72);
        f.scrolls.push((strip_rect, Scroll::Disks, max_disk_scroll));
        let left_r = Rect::new(CX, 92, 24, 72);
        let right_r = Rect::new(CR - 24, 92, 24, 72);
        let can_prev = disk_off > 0;
        let can_next = disk_off + 3 < disks.len();
        let draw_pager_btn = |p: &mut Painter, f: &mut Frame, r: Rect, glyph: &str, enabled: bool, act: Action| {
            let hov = enabled && p.hovered(r);
            let rad = p.r(8);
            let border = if hov { pal.border_strong } else { pal.border };
            let fill = if !enabled {
                mix(pal.card, pal.bg, 0.45)
            } else if hov {
                pal.card_hover
            } else {
                pal.card
            };
            p.rfill(r, rad, border);
            p.rfill(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), (rad - 1).max(0), fill);
            p.text_center_pad(r, glyph, 16.0, true, if enabled { pal.text } else { pal.faint }, 2.0);
            f.hit(r, if enabled { act } else { Action::None });
        };
        draw_pager_btn(p, f, left_r, "<", can_prev, Action::DiskPage(-1));
        draw_pager_btn(p, f, right_r, ">", can_next, Action::DiskPage(1));
        let gap = 8;
        let cw = ((CW - 64) - 2 * gap) / 3; // 188 lpx each inside [CX + 32 .. CR - 32]
        for (i, d) in disks.iter().skip(disk_off).take(3).enumerate() {
            let r = Rect::new(CX + 32 + i as i32 * (cw + gap), 92, cw, 72);
            draw_disk_card(w, p, f, d, r);
        }
    }
    let Some(d) = w.selected_disk().cloned() else {
        p.text(CX as f32, 220.0, w.tr_s("No disk can take NFUA OS: every disk is locked or smaller than 16 GB."), 13.5, true, pal.danger, CW as f32);
        return;
    };
    // partition bar
    partition_bar(w, p, f, &d, Rect::new(CX, 172, CW, 26));
    // mode cards (4 across)
    let my = 228;
    let mgap = 8;
    let mw = (CW - 3 * mgap) / 4;
    let can_shrink = !w.shrink_candidates().is_empty();
    let can_replace = !w.replace_candidates().is_empty();
    let can_manual = !w.manual_parts().is_empty();
    let shrink_sub = if can_shrink {
        w.tr_s("Dual-boot split")
    } else if w.probe_enriching {
        w.tr_s("Scanning disks…")
    } else {
        w.tr_s("Need >= 40 GB part")
    };
    let modes = [
        (DiskMode::Erase, w.tr_s("Erase disk"), w.tr_s("Whole disk for NFUA OS"), true),
        (DiskMode::Shrink, w.tr_s("Install alongside"), shrink_sub, can_shrink),
        (DiskMode::Replace, w.tr_s("Replace partition"), if can_replace { w.tr_s("Format one partition") } else { w.tr_s("Need >= 15 GB part") }, can_replace),
        (DiskMode::Manual, w.tr_s("Manual"), if can_manual { w.tr_s("Custom partitions") } else { w.tr_s("No partitions") }, can_manual),
    ];
    for (i, (m, t, sub, ok)) in modes.into_iter().enumerate() {
        let x = CX + i as i32 * (mw + mgap);
        let w_card = if i == 3 { CR - x } else { mw };
        let r = Rect::new(x, my, w_card, 54);
        let on = w.mode == m;
        let hov = ok && p.hovered(r);
        let rad = p.r(10);
        p.rfill(r, rad, if on { pal.accent_fg } else if hov { pal.border_strong } else { pal.border });
        let b = if on { 2 } else { 1 };
        p.rfill(Rect::new(r.x + b, r.y + b, r.w - 2 * b, r.h - 2 * b), rad - b, if on { mix(pal.card, pal.accent, 0.12) } else if hov { pal.card_hover } else { pal.card });
        radio(p, (r.x + 14) as f32, (r.y + 18) as f32, on, ok);
        let max_tw = (r.w - 32) as f32;
        let t_sz = if p.text_w(t, 12.5, true) > max_tw { 11.0 } else { 12.5 };
        let s_sz = if p.text_w(sub, 10.5, false) > max_tw { 9.5 } else { 10.5 };
        p.text((r.x + 26) as f32, (r.y + 18) as f32, t, t_sz, true, if ok { pal.text } else { pal.faint }, max_tw);
        p.text((r.x + 26) as f32, (r.y + 38) as f32, sub, s_sz, false, if ok { pal.dim } else { pal.faint }, max_tw);
        f.hit(r, if ok { Action::SetMode(m) } else { Action::None });
    }
    let oy = my + 68;
    match w.mode {
        DiskMode::Erase => {
            label(p, CX, oy, w.tr_s("File system"));
            let fw = (CW - 12) / 2;
            fs_card(p, f, Rect::new(CX, oy + 14, fw, 54), RootFs::Btrfs, w.root_fs, "Btrfs", w.tr_s("Snapshots & Restore — Recommended"));
            fs_card(p, f, Rect::new(CX + fw + 12, oy + 14, fw, 54), RootFs::Ext4, w.root_fs, "Ext4", w.tr_s("Classic and simple, no snapshots"));
            let lost: Vec<String> = d.partitions.iter().map(|q| format!("{} ({})", q.path.trim_start_matches("/dev/"), part_name(q))).collect();
            let msg = if lost.is_empty() {
                format!("Everything on {} ({}, {}) will be erased.", d.path, if d.model.is_empty() { "disk" } else { &d.model }, human_size(d.size_bytes))
            } else {
                format!("Everything on {} ({}) will be erased, including: {}", d.path, human_size(d.size_bytes), lost.join(", "))
            };
            let max_lines = if w.encrypt_luks2 && w.other_disk_has_os() { 2 } else { 3 };
            let bh = danger_banner_lines(p, CX, oy + 74, CW, w.tr_s("This disk will be erased"), &msg, max_lines);
            let mut after_banner = oy + 74 + bh;
            if w.other_disk_has_os() {
                let ry = after_banner + 10;
                p.circle((CX + 6) as f32, ry as f32, 4.0, pal.success);
                p.text(
                    (CX + 16) as f32,
                    ry as f32,
                    w.tr_s("Other drives stay untouched and will appear in the boot menu."),
                    12.0,
                    true,
                    pal.success,
                    (CW - 18) as f32,
                );
                after_banner += 18;
            }
            let luks_y = (after_banner + 6).min(FOOT_Y - if w.encrypt_luks2 { 112 } else { 42 });
            luks_panel(w, p, f, luks_y, true, None);
        }
        DiskMode::Shrink => {
            let next_y = shrink_section(w, p, f, anchor, oy);
            let luks_y = (next_y + 4).min(FOOT_Y - 42);
            luks_panel(w, p, f, luks_y, false, Some(w.tr_s("Erase disk only (needs unencrypted /boot)")));
        }
        DiskMode::Replace => {
            let lw_rep = label(p, CX, oy, w.tr_s("Partition to replace"));
            fs_toggle(p, f, w, oy, CX + lw_rep.ceil() as i32 + 12);
            let cands = w.replace_candidates();
            let row = 27;
            let vis = 4usize;
            let max_scroll = cands.len().saturating_sub(vis);
            let off = w.replace_scroll.min(max_scroll);
            let visible_count = cands.len().min(vis);
            let list_h = if visible_count > 0 { visible_count as i32 * (row + 3) - 3 } else { row };
            let list_rect = Rect::new(CX, oy + 13, CW, list_h);
            f.scrolls.push((list_rect, Scroll::Replace, max_scroll));
            let row_w = if max_scroll > 0 { CW - 10 } else { CW };
            for (i, q) in cands.iter().skip(off).take(vis).enumerate() {
                let r = Rect::new(CX, oy + 13 + i as i32 * (row + 3), row_w, row);
                let on = w.replace_part.as_deref() == Some(q.path.as_str());
                let hov = p.hovered(r);
                p.rfill(r, p.r(8), if on { pal.danger } else if hov { pal.border_strong } else { pal.border });
                p.rfill(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), p.r(8) - 1, if on { pal.danger_bg } else if hov { pal.card_hover } else { pal.card });
                radio(p, (r.x + 18) as f32, (r.y + row / 2) as f32, on, true);
                let cy = (r.y + row / 2) as f32;
                p.fill(r.x + 34, r.y + 7, 4, row - 14, part_color(q));
                let path_w = p.text((r.x + 46) as f32, cy, &q.path, 12.5, true, pal.text, 148.0);
                let info_x = (r.x + 46) as f32 + path_w.max(100.0) + 10.0;
                let info = part_info(q);
                let right_txt = match (on, &q.os_hint) {
                    (true, Some(h)) if !h.is_empty() => Some((format!("{h} · {}", w.tr_s("Will be formatted")), true, pal.danger)),
                    (true, _) => Some((w.tr_s("Will be formatted").to_string(), true, pal.danger)),
                    (false, Some(h)) if !h.is_empty() => Some((h.clone(), false, pal.faint)),
                    _ => None,
                };
                if let Some((rt, bold, col)) = right_txt {
                    let max_rt = ((r.x + r.w - 14) as f32 - info_x - 100.0).clamp(80.0, 240.0);
                    let rw_drawn = p.text_right_max((r.x + r.w - 14) as f32, cy, &rt, 11.5, bold, col, max_rt);
                    let info_max = ((r.x + r.w - 14) as f32 - rw_drawn - 12.0 - info_x).max(60.0);
                    p.text(info_x, cy, &info, 12.0, false, pal.dim, info_max);
                } else {
                    let info_max = ((r.x + r.w - 14) as f32 - info_x).max(60.0);
                    p.text(info_x, cy, &info, 12.0, false, pal.dim, info_max);
                }
                f.hit(r, Action::SelectReplace(q.path.clone()));
            }
            if max_scroll > 0 {
                draw_vscrollbar(p, f, Scroll::Replace, CX + CW - 5, list_rect.y, list_h.max(24), vis as i32, cands.len() as i32, off, max_scroll, 20, false);
            }
            let ey = oy + 13 + visible_count as i32 * (row + 3) + 4;
            esp_note(w, p, f, anchor, ey);
            let luks_y = if w.probe.uefi { (ey + 33).max(oy + 160) } else { (ey + 4).max(oy + 132) };
            luks_panel(w, p, f, luks_y.min(468), false, Some(w.tr_s("Erase disk only (needs unencrypted /boot)")));
        }
        DiskMode::Manual => {
            let lw_man = label(p, CX, oy, w.tr_s("Partitions"));
            fs_toggle(p, f, w, oy, CX + lw_man.ceil() as i32 + 12);
            type ManualRow<'a> = (&'a str, Dropdown, Option<&'a String>, ManualSlot, bool, bool);
            let rows: [ManualRow<'_>; 3] = [
                ("System  /", Dropdown::ManualRoot, w.manual_root.as_ref(), ManualSlot::Root, w.manual_format_root, true),
                ("EFI  /boot/efi", Dropdown::ManualEfi, w.manual_efi.as_ref(), ManualSlot::Efi, w.manual_format_efi, w.probe.uefi),
                ("Home  /home", Dropdown::ManualHome, w.manual_home.as_ref(), ManualSlot::Home, w.manual_format_home, w.manual_home.is_some()),
            ];
            for (i, (name, dd, cur, slot, fmt, en)) in rows.into_iter().enumerate() {
                let y = oy + 12 + i as i32 * 34;
                p.text(CX as f32, (y + 14) as f32, name, 12.5, true, pal.text, 130.0);
                let main = cur.cloned().unwrap_or_else(|| if dd == Dropdown::ManualHome { w.tr_s("None").into() } else { w.tr_s("Choose…").into() });
                let info = cur.and_then(|c| w.probe.partition(c)).map(|(_, q)| part_info(q)).unwrap_or_default();
                let enabled = dd != Dropdown::ManualEfi || w.probe.uefi;
                dropdown_button(p, f, w, Rect::new(CX + 140, y, 330, 28), dd, &main, &info, anchor, enabled);
                let cb = Rect::new(CX + 480, y + 1, CR - (CX + 480), 26);
                let can_toggle = en && slot != ManualSlot::Root;
                checkbox(p, cb.x, y + 14, fmt && en, can_toggle);
                p.text((cb.x + 26) as f32, (y + 14) as f32, w.tr_s("Format partition"), 12.5, false, if en { if fmt { pal.danger } else { pal.text } } else { pal.faint }, (cb.w - 28).max(40) as f32);
                f.hit(cb, if can_toggle { Action::ToggleFormat(slot) } else { Action::None });
            }
            let mut next_y = oy + 12 + 3 * 34;
            if !w.manual_format_efi && w.probe.uefi {
                esp_note(w, p, f, anchor, next_y);
                next_y += 32;
            }
            luks_panel(w, p, f, next_y + 2, false, Some(w.tr_s("Erase disk only (needs unencrypted /boot)")));
            let hint = w.tr_s(MANUAL_HINT);
            if p.text_w(hint, 12.5, false) <= CW as f32 {
                p.text(CX as f32, MANUAL_HINT_CY as f32, hint, 12.5, false, pal.dim, CW as f32);
            } else if p.text_w(hint, 11.5, false) <= CW as f32 {
                p.text(CX as f32, MANUAL_HINT_CY as f32, hint, 11.5, false, pal.dim, CW as f32);
            } else {
                let ls = p.wrap(hint, 11.5, false, CW as f32);
                for (k, l) in ls.iter().take(2).enumerate() {
                    p.text(CX as f32, (MANUAL_HINT_CY - 8 + k as i32 * 15) as f32, l, 11.5, false, pal.dim, CW as f32);
                }
            }
        }
    }
}

/// Interactive visual dual-boot partition split slider, readouts, presets, warning, and EFI note.
/// Returns the bottom Y coordinate of the section so `luks_panel` sits cleanly below.
fn shrink_section(w: &Wizard, p: &mut Painter, f: &mut Frame, anchor: &mut Option<Rect>, oy: i32) -> i32 {
    let pal = p.pal;
    let cands = w.shrink_candidates();
    let label_w = label(p, CX, oy, w.tr_s("Dual-boot split"));
    let format_lbl_w = p.text_w(w.tr_s("Format as"), 12.0, false).ceil().min(140.0) as i32;
    let fs_toggle_total_w = format_lbl_w + 10 + 78 + 4 + 78;
    let fs_toggle_left = CR - fs_toggle_total_w;
    let dx = CX + label_w.ceil() as i32 + 10;
    let dw = (fs_toggle_left - 12 - dx).max(150);
    if cands.len() >= 2 {
        let (main, info) = match w.shrink_part.as_deref().and_then(|s| w.probe.partition(s)) {
            Some((_, q)) => (q.path.clone(), part_info(q)),
            None => (w.tr_s("Choose partition…").to_string(), String::new()),
        };
        dropdown_button(p, f, w, Rect::new(dx, oy - 13, dw, 26), Dropdown::ShrinkPart, &main, &info, anchor, true);
    } else if let Some((_, q)) = w.shrink_part.as_deref().and_then(|s| w.probe.partition(s)) {
        let tag = format!("{} · {}", q.path, crate::plan::gib(q.size_bytes));
        p.text(dx as f32, oy as f32, &tag, 12.0, false, pal.dim, dw as f32);
    }
    fs_toggle(p, f, w, oy, dx + dw + 8);

    let Some(bounds) = w.selected_shrink_bounds() else {
        p.text(CX as f32, (oy + 40) as f32, w.tr_s("No resizable NTFS or ext4 partition selected."), 13.0, false, pal.danger, CW as f32);
        return oy + 62;
    };
    let nfua_bytes = bounds.clamp_nfua(w.shrink_nfua_bytes);
    let existing_bytes = bounds.existing_for_nfua(nfua_bytes);
    let total = bounds.old_aligned_bytes.max(1) as f64;

    // Live GB readouts on both sides
    let ry = oy + 22;
    p.circle((CX + 5) as f32, ry as f32, 4.5, SPLIT_EXISTING);
    let right_txt = format!("NFUA OS ({}): {}", w.root_fs.as_str(), crate::plan::gib(nfua_bytes));
    let rw_drawn = p.text_right_max(CR as f32, ry as f32, &right_txt, 12.0, true, pal.accent_fg, 260.0);
    p.circle(CR as f32 - rw_drawn - 10.0, ry as f32, 4.5, pal.accent);
    let left_txt = format!(
        "Existing OS ({}): {}  (min {})",
        bounds.fs_type.display_label(),
        crate::plan::gib(existing_bytes),
        crate::plan::gib(bounds.min_existing_bytes)
    );
    let left_max = (CR as f32 - rw_drawn - 24.0 - (CX + 15) as f32).max(120.0);
    p.text((CX + 15) as f32, ry as f32, &left_txt, 12.0, true, pal.text, left_max);

    // Interactive split bar
    let bar = Rect::new(CX, oy + 34, CW, 30);
    f.shrink_slider = Some(bar);
    p.rfill(bar, p.r(6), pal.border_strong);
    let inner_w = (bar.w - 2) as f64;
    let left_frac = (existing_bytes as f64 / total).clamp(0.05, 0.95);
    let split_px = (inner_w * left_frac).round() as i32;
    let split_x = bar.x + 1 + split_px;

    let left_r = Rect::new(bar.x + 1, bar.y + 1, split_px.max(2), bar.h - 2);
    let right_r = Rect::new(split_x, bar.y + 1, (bar.x + bar.w - 1 - split_x).max(2), bar.h - 2);
    p.rfill(left_r, p.r(5), SPLIT_EXISTING);
    p.rfill(right_r, p.r(5), pal.accent);
    // Flatten the inner seam where the two halves meet
    if left_r.w > 8 && right_r.w > 8 {
        p.fill((split_x - 5).max(left_r.x), left_r.y, 5, left_r.h, SPLIT_EXISTING);
        p.fill(split_x, right_r.y, 5.min(right_r.w), right_r.h, pal.accent);
    }

    // Safe limit boundary ticks (min Existing OS on left, min 20 GiB NFUA on right)
    let min_ex_x = bar.x + 1 + (inner_w * (bounds.min_existing_bytes as f64 / total)).round() as i32;
    let max_ex_x = bar.x + 1 + (inner_w * ((bounds.old_aligned_bytes - bounds.min_nfua_bytes) as f64 / total)).round() as i32;
    for tx in [min_ex_x, max_ex_x] {
        if tx > bar.x + 4 && tx < bar.x + bar.w - 4 && (tx - split_x).abs() > 8 {
            p.blend(tx, bar.y + 3, 2, bar.h - 6, hex(0xffffff), 0.35);
        }
    }

    if left_r.w >= 110 {
        let lbl = format!("Existing · {}", crate::plan::gib(existing_bytes));
        p.text_center(left_r, &lbl, 11.5, true, hex(0xffffff));
    }
    if right_r.w >= 100 {
        let lbl = format!("NFUA OS · {}", crate::plan::gib(nfua_bytes));
        p.text_center(right_r, &lbl, 11.5, true, pal.on_accent);
    }

    // Draggable center handle
    let handle = Rect::new((split_x - 7).clamp(bar.x, bar.x + bar.w - 14), bar.y - 4, 14, bar.h + 8);
    let h_hov = p.hovered(handle) || p.hovered(bar);
    p.rfill(handle, p.r(5), if h_hov { pal.accent_fg } else { pal.border_strong });
    p.rfill(Rect::new(handle.x + 1, handle.y + 1, handle.w - 2, handle.h - 2), p.r(4), if pal.light { hex(0xffffff) } else { hex(0xeceff4) });
    for gx in [-2, 0, 2] {
        p.fill(handle.x + handle.w / 2 + gx, handle.y + 10, 1, handle.h - 20, hex(0x475569));
    }
    f.hit(Rect::new(bar.x, bar.y - 4, bar.w, bar.h + 8), Action::ShrinkDragStart);

    // Quick-snap presets
    let py = oy + 74;
    let active = bounds.active_preset(nfua_bytes);
    let mut px = CX;
    for (preset, title) in [
        (ShrinkPreset::Balanced, w.tr_s("Balanced split")),
        (ShrinkPreset::MaxNfua, w.tr_s("Max NFUA")),
        (ShrinkPreset::CompactNfua, w.tr_s("Compact NFUA")),
    ] {
        let pw = p.text_w(title, 12.0, active == Some(preset)).ceil() as i32 + 22;
        let pr = Rect::new(px, py, pw, 24);
        pill(p, f, pr, title, active == Some(preset), true, Action::ShrinkPreset(preset));
        px += pw + 8;
    }
    let used_note = format!("Used: {} (+10% safety buffer)", crate::plan::gib(bounds.used_bytes));
    let avail_used = (CR - px - 6) as f32;
    if avail_used >= 50.0 {
        p.text_right_max(CR as f32, (py + 12) as f32, &used_note, 11.5, false, pal.dim, avail_used);
    }

    // Clear warning note before install (wraps to 2 lines cleanly if needed)
    let wy = oy + 104;
    let warn_msg = w.tr_s("Existing OS files stay intact, but back up important data before resizing.");
    let warn_avail = (CW - 42) as f32;
    let (warn_sz, warn_lines) = if p.text_w(warn_msg, 11.5, false) <= warn_avail {
        (11.5, vec![warn_msg.to_string()])
    } else if p.text_w(warn_msg, 10.5, false) <= warn_avail {
        (10.5, vec![warn_msg.to_string()])
    } else {
        let mut ls = p.wrap(warn_msg, 11.0, false, warn_avail);
        ls.truncate(2);
        (11.0, ls)
    };
    let wh = if warn_lines.len() >= 2 { 38 } else { 28 };
    let wr = Rect::new(CX, wy, CW, wh);
    p.rfill(wr, p.r(7), pal.warn_bg);
    p.fill(wr.x, wr.y + 4, 3, wr.h - 8, pal.warn);
    p.circle((wr.x + 18) as f32, (wr.y + wr.h / 2) as f32, 7.5, pal.warn);
    p.text_center_pad(Rect::new(wr.x + 10, wr.y + (wr.h - 16) / 2, 16, 16), "!", 11.0, true, hex(0x1a1200), 2.0);
    if warn_lines.len() == 1 {
        p.text((wr.x + 32) as f32, (wr.y + wr.h / 2) as f32, &warn_lines[0], warn_sz, false, pal.text, warn_avail);
    } else {
        for (i, l) in warn_lines.iter().enumerate() {
            p.text((wr.x + 32) as f32, (wr.y + 11 + i as i32 * 15) as f32, l, warn_sz, false, pal.text, warn_avail);
        }
    }

    if w.probe.uefi {
        let ey = wy + wh + 6;
        esp_note(w, p, f, anchor, ey);
        ey + 28
    } else {
        wy + wh
    }
}

/// LUKS2 encryption toggle switch + passphrase/confirm inputs + real-time strength meter.
fn luks_panel(w: &Wizard, p: &mut Painter, f: &mut Frame, y: i32, enabled: bool, disabled_note: Option<&str>) {
    let pal = p.pal;
    let expanded = w.encrypt_luks2 && enabled;
    let h = if expanded { 108 } else { 36 };
    let card = Rect::new(CX, y, CW, h);
    let border = if expanded { pal.accent_fg } else { pal.border };
    p.card(card, pal.card, border);

    // Toggle switch row
    let row = Rect::new(card.x + 2, card.y + 2, card.w - 4, 32);
    let sw = Rect::new(card.x + 12, card.y + 8, 38, 20);
    let on = w.encrypt_luks2 && enabled;
    let track_c = if !enabled {
        pal.border
    } else if on {
        pal.accent
    } else if p.hovered(row) {
        pal.border_strong
    } else {
        mix(pal.card, pal.text, 0.16)
    };
    p.rfill(sw, 10, track_c);
    let knob_x = if on { sw.x + sw.w - 18 } else { sw.x + 2 };
    p.circle((knob_x + 8) as f32, (sw.y + 10) as f32, 7.5, if enabled { hex(0xffffff) } else { pal.faint });

    let cy = (card.y + 18) as f32;
    let right_w = if let Some(msg) = disabled_note {
        p.text_right_max((card.x + card.w - 12) as f32, cy, msg, 11.0, false, pal.faint, 245.0)
    } else {
        p.text_right_max(
            (card.x + card.w - 12) as f32,
            cy,
            "Argon2id · +1 GiB /boot",
            11.5,
            false,
            if on { pal.accent_fg } else { pal.dim },
            220.0,
        )
    };
    let left_max = (card.w as f32 - 72.0 - right_w - 14.0).max(160.0);
    p.text(
        (sw.x + sw.w + 10) as f32,
        cy,
        w.tr_s("Encrypt disk with LUKS2 (AES-256-XTS)"),
        12.5,
        true,
        if enabled { pal.text } else { pal.faint },
        left_max,
    );
    f.hit(row, if enabled { Action::ToggleLuks2 } else { Action::None });

    if !expanded {
        return;
    }

    let fw = (card.w - 36) / 2;
    let x1 = card.x + 12;
    let x2 = x1 + fw + 12;
    let ly = card.y + 42;
    let lw1 = p.text(x1 as f32, ly as f32, w.tr_s("Passphrase"), 11.5, true, pal.dim, (fw as f32 * 0.55).max(80.0));
    let p_st = w.luks_passphrase_status();
    if let Err(m) = &p_st {
        let short = if m.contains("ASCII") {
            w.tr_s("ASCII chars only")
        } else if m.contains("8 characters") {
            w.tr_s("Min 8 chars")
        } else if m.is_empty() {
            w.tr_s("Min 8 ASCII chars")
        } else {
            m.as_str()
        };
        let color = if m.is_empty() { pal.faint } else { pal.danger };
        p.text_right_max((x1 + fw) as f32, ly as f32, short, 11.0, false, color, (fw as f32 - lw1 - 10.0).max(80.0));
    }

    let lw2 = p.text(x2 as f32, ly as f32, w.tr_s("Confirm passphrase"), 11.5, true, pal.dim, (fw as f32 * 0.55).max(100.0));
    let c_st = w.luks_confirm_status();
    match &c_st {
        Err(m) if !m.is_empty() => {
            p.text_right_max((x2 + fw) as f32, ly as f32, m, 11.0, false, pal.danger, (fw as f32 - lw2 - 10.0).max(80.0));
        }
        Ok(()) => {
            p.text_right_max((x2 + fw) as f32, ly as f32, w.tr_s("Passphrases match"), 11.0, false, pal.success, (fw as f32 - lw2 - 10.0).max(80.0));
        }
        _ => {}
    }

    let iy = card.y + 51;
    input(p, f, w, Rect::new(x1, iy, fw, 30), Field::LuksPassphrase, w.tr_s("At least 8 ASCII characters"), true, Some(p_st));
    input(p, f, w, Rect::new(x2, iy, fw, 30), Field::LuksConfirm, w.tr_s("Confirm passphrase"), true, Some(c_st));

    // Real-time strength meter
    let my = card.y + 92;
    let strength = w.luks_strength();
    let active_c = match strength {
        PassphraseStrength::Weak => pal.danger,
        PassphraseStrength::Fair => pal.warn,
        PassphraseStrength::Strong => pal.accent_fg,
        PassphraseStrength::VeryStrong => pal.success,
    };
    let bars = if w.luks_passphrase.is_empty() { 0 } else { strength.level() };
    let seg_w = 42;
    for b in 0..4u8 {
        let bx = x1 + i32::from(b) * (seg_w + 4);
        let col = if b < bars { active_c } else { mix(pal.card, pal.text, 0.12) };
        p.rfill(Rect::new(bx, my - 3, seg_w, 6), 3, col);
    }
    let lbl = if w.luks_passphrase.is_empty() {
        format!("{}: —", w.tr_s("Strength"))
    } else {
        format!("{}: {}", w.tr_s("Strength"), w.tr_s(strength.label()))
    };
    let str_x = (x1 + 4 * (seg_w + 4) + 8) as f32;
    let str_w = p.text(str_x, my as f32, &lbl, 11.5, true, if w.luks_passphrase.is_empty() { pal.faint } else { active_c }, 200.0);
    let hint_max = ((card.x + card.w - 12) as f32 - (str_x + str_w + 10.0)).max(80.0);
    let luks_caps = w.caps_lock && matches!(w.focus, Some(Field::LuksPassphrase | Field::LuksConfirm));
    if luks_caps {
        p.text_right_max((card.x + card.w - 12) as f32, my as f32, w.tr_s("Caps Lock is on"), 11.5, true, pal.warn, hint_max);
    } else {
        p.text_right_max((card.x + card.w - 12) as f32, my as f32, w.tr_s("ASCII only · unlocked at boot"), 11.0, false, pal.faint, hint_max);
    }
}

/// What a partition holds, preferring any detected OS name from `os-prober`.
fn part_name(q: &crate::probe::PartInfo) -> String {
    if let Some(os) = detected_os_hint(q) {
        return os.to_string();
    }
    if q.is_esp {
        "EFI".into()
    } else if q.fstype == "ntfs" || q.fstype == "ntfs3" {
        "NTFS".into()
    } else if part_kind(q) == "linux" {
        format!("Linux {}", q.fstype)
    } else if q.fstype.is_empty() {
        "empty".into()
    } else {
        q.fstype.clone()
    }
}

fn part_color(q: &crate::probe::PartInfo) -> Rgb {
    match part_kind(q) {
        "efi" => PART_ESP,
        "linux" => PART_LINUX,
        _ => PART_OTHER,
    }
}

/// The selected disk as a proportional bar, with a legend.
fn partition_bar(w: &Wizard, p: &mut Painter, f: &mut Frame, d: &crate::probe::DiskInfo, r: Rect) {
    let pal = p.pal;
    let total = d.size_bytes.max(1) as f64;
    let used: u64 = d.partitions.iter().map(|q| q.size_bytes).sum();
    let free = d.size_bytes.saturating_sub(used);
    let mut segs: Vec<(Option<&crate::probe::PartInfo>, u64)> = d.partitions.iter().map(|q| (Some(q), q.size_bytes)).collect();
    if free as f64 / total > 0.004 {
        segs.push((None, free));
    }
    let erased = w.erased_paths();
    let whole = erased.contains(&d.path);
    p.rfill(r, p.r(6), pal.border);
    let min_w = 6.0;
    let avail = r.w as f64 - 2.0 - (segs.len().saturating_sub(1)) as f64 * 2.0;
    // proportional widths, small partitions get a visible minimum
    let raw: Vec<f64> = segs.iter().map(|s| (s.1 as f64 / total * avail).max(min_w)).collect();
    let k = avail / raw.iter().sum::<f64>().max(1.0);
    let mut x = r.x as f64 + 1.0;
    for (i, (part, size)) in segs.iter().enumerate() {
        let sw = raw[i] * k;
        let sr = Rect::new(x.round() as i32, r.y + 1, ((x + sw).round() - x.round()) as i32, r.h - 2);
        let c = part.map_or(pal.free, part_color);
        let rad = if i == 0 || i == segs.len() - 1 { p.r(5) } else { 0 };
        p.rfill(sr, rad, c);
        let marked = whole || part.is_some_and(|q| erased.contains(&q.path));
        if marked {
            // diagonal stripes: this goes
            let step = 11;
            let mut sx = sr.x - sr.h;
            while sx < sr.x + sr.w {
                let x0 = (sx.max(sr.x)) as f32;
                let y0 = (sr.y + sr.h - (x0 as i32 - sx)) as f32;
                let x1 = ((sx + sr.h).min(sr.x + sr.w)) as f32;
                let y1 = (sr.y + sr.h - (x1 as i32 - sx)) as f32;
                p.line(x0, y0, x1, y1, 1.6, mix(c, pal.danger, 0.55));
                sx += step;
            }
        }
        if sr.w >= 34 {
            let full = match part {
                Some(q) => format!("{} · {}", q.path.trim_start_matches("/dev/"), human_size(*size)),
                None => format!("Free · {}", human_size(*size)),
            };
            let short = human_size(*size);
            let chosen = if p.text_w(&full, 11.0, true) + 12.0 <= sr.w as f32 {
                Some(full)
            } else if p.text_w(&short, 11.0, true) + 10.0 <= sr.w as f32 {
                Some(short)
            } else {
                None
            };
            if let Some(t) = chosen {
                let fg = if part.is_none() { if pal.light { pal.dim } else { hex(0xc9d1dc) } } else { hex(0x0b0f14) };
                let tw = p.text_w(&t, 11.0, true).min((sr.w - 8).max(1) as f32);
                if marked {
                    let pw = ((tw.ceil() as i32) + 10).min((sr.w - 4).max(0));
                    if pw > 0 {
                        p.rfill(Rect::new(sr.x + (sr.w - pw) / 2, sr.y + 5, pw, sr.h - 10), 4, c);
                    }
                }
                p.text_center_pad(sr, &t, 11.0, true, fg, 4.0);
            }
        }
        if let Some(q) = part {
            if w.mode == DiskMode::Replace && w.replace_candidates().iter().any(|c| c.path == q.path) {
                f.hit(sr, Action::SelectReplace(q.path.clone()));
            }
        }
        x += sw + 2.0;
    }
    if whole {
        p.rstroke(r, p.r(6), 2.0, pal.danger);
    }
    // legend (measure right "Striped: ..." label first so items never collide)
    let ly = r.y + r.h + 13;
    let right_start = if !erased.is_empty() {
        let t = if whole { "Striped: erased".to_string() } else { format!("Striped: formatted ({})", erased.len()) };
        let rw = p.text_right_max(r.x as f32 + r.w as f32, ly as f32, &t, 11.5, true, pal.danger, 220.0);
        r.x as f32 + r.w as f32 - rw - 10.0
    } else {
        r.x as f32 + r.w as f32
    };
    let mut lx = r.x as f32;
    let sum = |kind: &str| -> u64 { d.partitions.iter().filter(|q| part_kind(q) == kind).map(|q| q.size_bytes).sum() };
    let items: [(Rgb, &str, u64); 4] = [(PART_ESP, "EFI", sum("efi")), (PART_LINUX, "Linux", sum("linux")), (PART_OTHER, "NTFS / other", sum("other")), (pal.free, "Free", free)];
    for (c, t, sz) in items {
        if sz == 0 {
            continue;
        }
        let s = format!("{t} {}", human_size(sz));
        let need = 15.0 + p.text_w(&s, 11.5, false);
        if lx + need > right_start {
            break;
        }
        p.rfill(Rect::new(lx as i32, ly - 5, 10, 10), 2, c);
        let tw = p.text(lx + 15.0, ly as f32, &s, 11.5, false, pal.dim, (right_start - (lx + 15.0)).max(1.0));
        lx += 15.0 + tw + 15.0;
    }
}

fn fs_card(p: &mut Painter, f: &mut Frame, r: Rect, fs: RootFs, cur: RootFs, t: &str, sub: &str) {
    let pal = p.pal;
    let on = fs == cur;
    let hov = p.hovered(r);
    let rad = p.r(10);
    p.rfill(r, rad, if on { pal.accent_fg } else if hov { pal.border_strong } else { pal.border });
    let b = if on { 2 } else { 1 };
    p.rfill(Rect::new(r.x + b, r.y + b, r.w - 2 * b, r.h - 2 * b), rad - b, if on { mix(pal.card, pal.accent, 0.12) } else if hov { pal.card_hover } else { pal.card });
    radio(p, (r.x + 20) as f32, (r.y + 20) as f32, on, true);
    p.text((r.x + 36) as f32, (r.y + 20) as f32, t, 14.0, true, pal.text, (r.w - 44) as f32);
    p.text((r.x + 36) as f32, (r.y + 40) as f32, sub, 12.0, false, if fs == RootFs::Btrfs { pal.accent_fg } else { pal.dim }, (r.w - 44) as f32);
    f.hit(r, Action::SetFs(fs));
}

/// Compact Btrfs / Ext4 switch at the right of a section label.
fn fs_toggle(p: &mut Painter, f: &mut Frame, w: &Wizard, cy: i32, left_limit: i32) {
    let pal = p.pal;
    let lbl = w.tr_s("Format as");
    let pills_left = CR - 160;
    let max_lbl_w = (pills_left - 10 - left_limit).clamp(40, 140) as f32;
    p.text_right_max((pills_left - 10) as f32, cy as f32, lbl, 12.0, false, pal.dim, max_lbl_w);
    pill(p, f, Rect::new(CR - 160, cy - 13, 78, 26), "Btrfs", w.root_fs == RootFs::Btrfs, true, Action::SetFs(RootFs::Btrfs));
    pill(p, f, Rect::new(CR - 78, cy - 13, 78, 26), "Ext4", w.root_fs == RootFs::Ext4, true, Action::SetFs(RootFs::Ext4));
}

/// The kept EFI partition, badged.
fn esp_note(w: &Wizard, p: &mut Painter, f: &mut Frame, anchor: &mut Option<Rect>, y: i32) {
    let pal = p.pal;
    if !w.probe.uefi {
        return;
    }
    let (esp, dd) = match w.mode {
        DiskMode::Manual => (w.manual_efi.clone(), None),
        DiskMode::Shrink => (w.shrink_efi.clone(), Some(Dropdown::ShrinkEfi)),
        _ => (w.efi_part.clone(), Some(Dropdown::ReplaceEfi)),
    };
    let h = 28;
    let r = Rect::new(CX, y, CW, h);
    p.rfill(r, p.r(8), mix(pal.card, PART_ESP, 0.18));
    let br = Rect::new(r.x + 10, r.y + (h - 18) / 2, 36, 18);
    p.rfill(br, p.r(4), PART_ESP);
    p.text_center_pad(br, "EFI", 11.0, true, hex(0x1a1200), 4.0);
    if let Some(d) = dd {
        if w.esp_choices().len() >= 2 {
            let (main, info) = match esp.as_deref().and_then(|e| w.probe.partition(e)) {
                Some((_, q)) => (q.path.clone(), part_info(q)),
                None => (w.tr_s("Choose…").to_string(), String::new()),
            };
            dropdown_button(p, f, w, Rect::new(r.x + 56, r.y + 2, 235, r.h - 4), d, &main, &info, anchor, true);
            let efi_msg = w.tr_s("Existing EFI — kept untouched, NOT formatted");
            let efi_max = (r.w - 56 - 235 - 22) as f32;
            let efi_sz = if p.text_w(efi_msg, 12.0, true) > efi_max { 11.0 } else { 12.0 };
            p.text((r.x + 56 + 235 + 12) as f32, (r.y + h / 2) as f32, efi_msg, efi_sz, true, pal.text, efi_max);
            return;
        }
    }
    let t = match esp {
        Some(e) => {
            let size = w.probe.partition(&e).map(|(_, q)| human_size(q.size_bytes)).unwrap_or_default();
            format!("{e} ({size}) — {}", w.tr_s("Existing EFI — kept untouched, NOT formatted"))
        }
        None => w.tr_s("No EFI partition found: choose Erase disk or Manual").into(),
    };
    let max_w = (r.w - 66) as f32;
    let sz = if p.text_w(&t, 12.0, true) > max_w { 11.0 } else { 12.0 };
    p.text((r.x + 56) as f32, (r.y + h / 2) as f32, &t, sz, true, pal.text, max_w);
}

fn warn_banner(p: &mut Painter, x: i32, y: i32, w: i32, head: &str, body: &str) -> i32 {
    let pal = p.pal;
    let lines = p.wrap(body, 12.5, false, (w - 54) as f32);
    let shown = lines.len().clamp(1, 3);
    let h = 38 + shown as i32 * 17 + 6;
    let r = Rect::new(x, y, w, h);
    p.rfill(r, p.r(10), mix(pal.warn, pal.border, 0.45));
    p.rfill(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), p.r(10) - 1, pal.warn_bg);
    p.fill(r.x + 1, r.y + 8, 3, r.h - 16, pal.warn);
    p.circle((r.x + 24) as f32, (r.y + 20) as f32, 10.0, pal.warn);
    p.text_center_pad(Rect::new(r.x + 14, r.y + 10, 20, 20), "!", 13.0, true, hex(0x1a1200), 2.0);
    p.text((r.x + 42) as f32, (r.y + 20) as f32, head, 14.0, true, pal.warn, (r.w - 54) as f32);
    for (i, l) in lines.iter().take(shown).enumerate() {
        let t = if i + 1 == shown && lines.len() > shown { format!("{l} …") } else { l.clone() };
        p.text((r.x + 42) as f32, (r.y + 40 + i as i32 * 17) as f32, &t, 12.5, false, pal.text, (r.w - 54) as f32);
    }
    h
}

fn danger_banner(p: &mut Painter, x: i32, y: i32, w: i32, head: &str, body: &str) -> i32 {
    danger_banner_lines(p, x, y, w, head, body, 3)
}

fn danger_banner_lines(p: &mut Painter, x: i32, y: i32, w: i32, head: &str, body: &str, max_lines: usize) -> i32 {
    let pal = p.pal;
    let lines = p.wrap(body, 12.5, false, (w - 54) as f32);
    let shown = lines.len().clamp(1, max_lines.max(1));
    let h = 38 + shown as i32 * 17 + 6;
    let r = Rect::new(x, y, w, h);
    p.rfill(r, p.r(10), pal.danger_border);
    p.rfill(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), p.r(10) - 1, pal.danger_bg);
    p.fill(r.x + 1, r.y + 8, 3, r.h - 16, pal.danger);
    p.circle((r.x + 24) as f32, (r.y + 20) as f32, 10.0, pal.danger);
    p.text_center_pad(Rect::new(r.x + 14, r.y + 10, 20, 20), "!", 13.0, true, hex(0xffffff), 2.0);
    p.text((r.x + 42) as f32, (r.y + 20) as f32, head, 14.0, true, pal.danger, (r.w - 54) as f32);
    for (i, l) in lines.iter().take(shown).enumerate() {
        let t = if i + 1 == shown && lines.len() > shown { format!("{l} …") } else { l.clone() };
        p.text((r.x + 42) as f32, (r.y + 40 + i as i32 * 17) as f32, &t, 12.5, false, pal.text, (r.w - 54) as f32);
    }
    h
}

// ---------------------------------------------------------------------------------- page 4

fn page_account(w: &Wizard, p: &mut Painter, f: &mut Frame) {
    let pal = p.pal;
    title(p, w.tr(MsgKey::Accounts), w.tr_s("The first account is an administrator. Root stays locked."));
    let fw = 392;
    type AccountFieldSpec<'a> = (&'a str, Field, &'a str, bool, Option<Result<(), String>>);
    let fields: [AccountFieldSpec<'_>; 5] = [
        (w.tr_s("Full name"), Field::FullName, "Anna Smith", false, if w.full_name.is_empty() { None } else { Some(w.full_name_status()) }),
        (w.tr_s("User name"), Field::Username, "anna", false, Some(w.username_status())),
        (w.tr_s("Computer name"), Field::Hostname, "anna-pc", false, Some(w.hostname_status())),
        (w.tr_s("Password"), Field::Password, w.tr_s("Any length — you decide"), true, Some(w.password_status())),
        (w.tr_s("Confirm password"), Field::Confirm, w.tr_s("Type it again"), true, Some(w.confirm_status())),
    ];
    for (i, (name, fld, ph, masked, st)) in fields.into_iter().enumerate() {
        let y = 96 + i as i32 * 72;
        let lw = p.text(CX as f32, (y + 8) as f32, name, 13.0, true, pal.text, 200.0);
        let max_right = (fw as f32 - lw - 10.0).max(80.0);
        let caps_warn = w.caps_lock && w.focus == Some(fld) && matches!(fld, Field::Password | Field::Confirm);
        match &st {
            Some(Err(m)) if !m.is_empty() => {
                p.text_right_max((CX + fw) as f32, (y + 8) as f32, m, 12.0, false, pal.danger, max_right);
            }
            _ if caps_warn => {
                p.text_right_max((CX + fw) as f32, (y + 8) as f32, w.tr_s("Caps Lock is on"), 12.0, true, pal.warn, max_right);
            }
            Some(Ok(())) if fld == Field::Confirm => {
                p.text_right_max((CX + fw) as f32, (y + 8) as f32, w.tr_s("Passwords match"), 12.0, false, pal.success, max_right);
            }
            _ => {
                let hint = match fld {
                    Field::Username if !w.full_name.is_empty() && w.username.is_empty() => w.tr_s("Use Latin letters a–z"),
                    Field::Username if w.username.is_empty() => w.tr_s("Made from your name"),
                    Field::Hostname if w.hostname.is_empty() => w.tr_s("Shown on the network"),
                    _ => "",
                };
                if !hint.is_empty() {
                    p.text_right_max((CX + fw) as f32, (y + 8) as f32, hint, 12.0, false, pal.faint, max_right);
                }
            }
        }
        input(p, f, w, Rect::new(CX, y + 20, fw, 38), fld, ph, masked, st);
    }
    let ay = 96 + 5 * 72 + 6;
    let row = Rect::new(CX, ay - 12, fw, 26);
    checkbox(p, CX, ay, w.autologin, true);
    p.text((CX + 28) as f32, ay as f32, w.tr_s("Log in automatically"), 13.5, false, pal.text, 300.0);
    f.hit(row, Action::ToggleAutologin);
    // the account card (y = 116..476, flush with Log in automatically)
    let cx = CX + fw + 24;
    let cr = Rect::new(cx, 116, CR - cx, 360);
    p.card(cr, pal.card, pal.border);
    let initials: String = w.full_name.text.split_whitespace().filter_map(|s| s.chars().next()).take(2).flat_map(char::to_uppercase).collect();
    let ccx = (cr.x + cr.w / 2) as f32;
    p.circle(ccx, (cr.y + 54) as f32, 32.0, mix(pal.accent, pal.card, 0.15));
    if initials.is_empty() {
        p.emblem(ccx as i32 - 14, cr.y + 40, 28);
    } else {
        p.text_center(Rect::new(cr.x, cr.y + 22, cr.w, 64), &initials, 22.0, true, pal.on_accent);
    }
    let name = if w.full_name.text.trim().is_empty() { w.tr_s("Your name").to_string() } else { w.full_name.text.trim().to_string() };
    p.text_center(Rect::new(cr.x + 8, cr.y + 96, cr.w - 16, 22), &name, 15.0, true, pal.text);
    let who = if w.username.is_empty() { "user@computer".to_string() } else { format!("{}@{}", w.username.text, if w.hostname.is_empty() { "computer" } else { &w.hostname.text }) };
    p.text_center(Rect::new(cr.x + 8, cr.y + 118, cr.w - 16, 18), &who, 12.0, false, pal.dim);
    let admin_lbl = w.tr_s("Administrator");
    let admin_w = (p.text_w(admin_lbl, 11.5, true).ceil() as i32 + 24).clamp(96, cr.w - 24);
    let br = Rect::new(ccx as i32 - admin_w / 2, cr.y + 144, admin_w, 22);
    p.rfill(br, p.r(11), mix(pal.card, pal.accent, 0.2));
    p.text_center_pad(br, admin_lbl, 11.5, true, pal.accent_fg, 6.0);
    let notes = [
        w.tr_s("Can install apps and change system settings."),
        w.tr_s("Your password unlocks admin tasks."),
        w.tr_s("Forgot it? Reset from the NFUA OS USB."),
    ];
    let mut ny = cr.y + 190;
    let max_ny = cr.y + cr.h - 14;
    for n in notes {
        for l in p.wrap(n, 12.0, false, (cr.w - 32) as f32) {
            if ny > max_ny {
                break;
            }
            p.text((cr.x + 16) as f32, ny as f32, &l, 12.0, false, pal.dim, (cr.w - 32) as f32);
            ny += 17;
        }
        ny += 6;
    }
}

// ---------------------------------------------------------------------------------- page 5

fn page_review(w: &Wizard, p: &mut Painter, f: &mut Frame) {
    let pal = p.pal;
    title(p, w.tr_s("Review & Confirm"), w.tr_s("Nothing has been written yet. Check everything, then install."));
    match w.review() {
        Err(errs) => {
            let wrapped: Vec<Vec<String>> = errs
                .iter()
                .map(|e| p.wrap(e, 12.5, false, (CW - 70) as f32))
                .collect();
            let content_h: i32 = wrapped
                .iter()
                .map(|ls| ls.len().max(1) as i32 * 18 + 4)
                .sum();
            let h = (60 + content_h).clamp(80, FOOT_Y - 96 - 42);
            let r = Rect::new(CX, 96, CW, h);
            p.rfill(r, p.r(10), pal.danger_border);
            p.rfill(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), p.r(10) - 1, pal.danger_bg);
            p.circle((r.x + 26) as f32, (r.y + 24) as f32, 11.0, pal.danger);
            p.text_center_pad(Rect::new(r.x + 15, r.y + 13, 22, 22), "!", 14.0, true, hex(0xffffff), 2.0);
            p.text((r.x + 46) as f32, (r.y + 24) as f32, w.tr_s("The installer can't continue yet"), 15.0, true, pal.danger, (r.w - 60) as f32);
            let mut y = r.y + 54;
            for lines in &wrapped {
                for (k, l) in lines.iter().enumerate() {
                    if y > r.y + r.h - 12 {
                        break;
                    }
                    if k == 0 {
                        p.circle((r.x + 50) as f32, y as f32, 2.5, pal.danger);
                    }
                    p.text((r.x + 60) as f32, y as f32, l, 12.5, false, pal.text, (r.w - 70) as f32);
                    y += 18;
                }
                y += 4;
            }
            p.text(CX as f32, (r.y + r.h + 22) as f32, w.tr_s("Go Back and fix these. Nothing was changed on any disk."), 13.0, false, pal.dim, CW as f32);
        }
        Ok(steps) => {
            let destructive: Vec<&crate::plan::PlanSummaryStep> = steps.iter().filter(|s| s.destructive).collect();
            let shrink_mode = match w.target_mode() {
                Some(crate::plan::TargetMode::ShrinkAndInstallAlong {
                    source_part,
                    new_existing_bytes,
                    nfua_alloc_bytes,
                    ..
                }) => Some((source_part, new_existing_bytes, nfua_alloc_bytes)),
                _ => None,
            };
            let mut y = 94;
            if !destructive.is_empty() {
                let body = loss_summary(w);
                let head = format!("{}: {}", w.tr_s("Will be erased"), w.erased_paths().join(", "));
                let bh = danger_banner(p, CX, y, CW, &head, &body);
                y += bh + 10;
            } else if let Some((ref src, new_ex, nfua_b)) = shrink_mode {
                let head = format!(
                    "{}: {src} -> {} {} + {} NFUA OS",
                    w.tr_s("Partition resize"),
                    crate::plan::gib(new_ex),
                    w.tr_s("existing"),
                    crate::plan::gib(nfua_b)
                );
                let body = w.tr_s("Existing OS files are preserved, but back up important data before resizing. Never power off during resize.");
                let bh = warn_banner(p, CX, y, CW, &head, body);
                y += bh + 10;
            }
            // two summary cards
            let half = (CW - 12) / 2;
            let a = w.account();
            let r = w.region();
            let kb = keyboard_summary(&r);
            let (city, _) = tz_parts(&r.timezone);
            let lang = Wizard::locale_label(&r.locale);
            let look = format!(
                "{} · {} · {}",
                pct(w.scale),
                if w.light { w.tr(MsgKey::Light) } else { w.tr(MsgKey::Dark) },
                if w.modern { w.tr_s("Modern") } else { w.tr_s("Classic") }
            );
            let mode = match w.primary_monitor() {
                Some(m) if w.oobe().apply_live_display => format!("{} ({})", display::describe(m), w.tr_s("kept")),
                _ => w.tr_s("chosen at first sign-in").into(),
            };
            summary_card(
                p,
                Rect::new(CX, y, half, 130),
                w.tr(MsgKey::Region),
                &[
                    (w.tr(MsgKey::Language), lang),
                    (w.tr_s("Time zone"), city),
                    (w.tr(MsgKey::Keyboard), kb),
                    (w.tr(MsgKey::Appearance), look),
                    (w.tr(MsgKey::Display), mode),
                ],
            );
            summary_card(
                p,
                Rect::new(CX + half + 12, y, half, 130),
                w.tr_s("Account"),
                &[
                    (w.tr_s("Name"), if a.full_name.is_empty() { "—".into() } else { a.full_name.clone() }),
                    (w.tr_s("User"), format!("{} ({})", a.username, w.tr_s("administrator"))),
                    (w.tr_s("Computer"), a.hostname.clone()),
                    (w.tr_s("Sign-in"), if a.autologin { w.tr_s("Automatic").into() } else { w.tr_s("With password").into() }),
                    (w.tr_s("Files"), format!("{}{} · /home/{}", w.root_fs.as_str(), if w.encrypt_luks2 { " · LUKS2" } else { "" }, a.username)),
                ],
            );
            y += 140;
            // the plan, step by step
            let list = Rect::new(CX, y, CW, (FOOT_Y - 56 - y).max(72));
            p.card(list, pal.card, pal.border);
            let line = 16;
            let detail_w = (list.w - 170).max(120) as f32;
            let step_lines: Vec<Vec<String>> = steps
                .iter()
                .map(|s| p.wrap(&s.detail, 12.0, false, detail_w))
                .collect();
            let step_heights: Vec<i32> = step_lines
                .iter()
                .map(|ls| ls.len().clamp(1, 3) as i32 * line + 4)
                .collect();
            let avail_h = (list.h - 16).max(line);
            let mut tail_h = 0;
            let mut max_off = steps.len();
            while max_off > 0 {
                let next_h = tail_h + step_heights[max_off - 1];
                if next_h > avail_h && max_off < steps.len() {
                    break;
                }
                tail_h = next_h;
                max_off -= 1;
            }
            let off = w.review_scroll.min(max_off);
            f.scrolls.push((list, Scroll::Review, max_off));
            let bottom = list.y + list.h - 8;
            let mut ry = list.y + 8 + line / 2;
            for (s, lines) in steps.iter().zip(step_lines.iter()).skip(off) {
                let c = if s.destructive { pal.danger } else { pal.success };
                if ry > bottom {
                    break;
                }
                p.circle((list.x + 16) as f32, ry as f32, 3.5, c);
                p.text((list.x + 28) as f32, ry as f32, &s.title, 12.5, true, if s.destructive { pal.danger } else { pal.text }, 118.0);
                for (k, l) in lines.iter().enumerate() {
                    if ry > bottom {
                        break;
                    }
                    let more = k == 2 && lines.len() > 3;
                    p.text((list.x + 150) as f32, ry as f32, &if more { format!("{l} …") } else { l.clone() }, 12.0, false, if s.destructive { pal.text } else { pal.dim }, detail_w);
                    ry += line;
                    if k == 2 {
                        break;
                    }
                }
                ry += 4;
            }
            if max_off > 0 {
                let total_h: i32 = step_heights.iter().sum::<i32>().max(1);
                draw_vscrollbar(p, f, Scroll::Review, list.x + list.w - 7, list.y + 8, (list.h - 16).max(24), avail_h, total_h, off, max_off, 24, false);
            }
            // the confirmation (wraps cleanly to 2 lines or steps down to 11.5 pt for long locales)
            let t = if !destructive.is_empty() {
                w.tr_s("I confirm the highlighted disk/partition may be erased")
            } else if shrink_mode.is_some() {
                w.tr_s("I have backed up important data and confirm resizing the partition")
            } else {
                w.tr_s("I am ready to install NFUA OS")
            };
            let rr = Rect::new(CX, FOOT_Y - 44, CW, 36);
            if p.hovered(rr) {
                p.rfill(rr, p.r(6), mix(pal.bg, pal.text, 0.04));
            }
            let cy = rr.y + rr.h / 2;
            checkbox(p, CX + 6, cy, w.confirm_erase, true);
            let fg = if (destructive.is_empty() && shrink_mode.is_none()) || w.confirm_erase { pal.text } else { pal.danger };
            let avail_t = (CW - 40) as f32;
            if p.text_w(t, 13.5, true) <= avail_t {
                p.text((CX + 34) as f32, cy as f32, t, 13.5, true, fg, avail_t);
            } else if p.text_w(t, 11.5, true) <= avail_t {
                p.text((CX + 34) as f32, cy as f32, t, 11.5, true, fg, avail_t);
            } else {
                let ls = p.wrap(t, 11.5, true, avail_t);
                for (k, l) in ls.iter().take(2).enumerate() {
                    p.text((CX + 34) as f32, (rr.y + 11 + k as i32 * 15) as f32, l, 11.5, true, fg, avail_t);
                }
            }
            f.hit(rr, Action::ToggleConfirm);
        }
    }
}

/// What the install takes away, in plain words.
fn loss_summary(w: &Wizard) -> String {
    let named = |path: &str| -> String {
        match w.probe.partition(path) {
            Some((_, q)) => format!("{} ({}, {})", path, part_name(q), human_size(q.size_bytes)),
            None => path.to_string(),
        }
    };
    match w.target_mode() {
        Some(crate::plan::TargetMode::EraseDisk { disk }) => {
            let Some(d) = w.probe.disk(&disk) else { return disk };
            let parts: Vec<String> = d.partitions.iter().map(part_name).collect();
            let model = if d.model.is_empty() { "this disk".to_string() } else { d.model.clone() };
            if parts.is_empty() {
                format!("All of {model} ({}) is used for NFUA OS.", human_size(d.size_bytes))
            } else {
                format!("All of {model} ({}) is lost: {}. Copy anything you need first.", human_size(d.size_bytes), parts.join(", "))
            }
        }
        Some(crate::plan::TargetMode::ShrinkAndInstallAlong { source_part, new_existing_bytes, nfua_alloc_bytes, .. }) => {
            format!(
                "{source_part} is resized to {} and {} is allocated for NFUA OS.",
                crate::plan::gib(new_existing_bytes),
                crate::plan::gib(nfua_alloc_bytes)
            )
        }
        Some(crate::plan::TargetMode::ReplacePartition { root_part, .. }) => {
            format!("{} is formatted. Every other partition and the EFI partition stay as they are.", named(&root_part))
        }
        Some(crate::plan::TargetMode::Manual { .. }) => {
            let list: Vec<String> = w.erased_paths().iter().map(|p| named(p)).collect();
            format!("Formatted: {}. Everything else stays as it is.", list.join(", "))
        }
        None => String::new(),
    }
}

fn summary_card(p: &mut Painter, r: Rect, head: &str, rows: &[(&str, String)]) {
    let pal = p.pal;
    p.card(r, pal.card, pal.border);
    p.text((r.x + 14) as f32, (r.y + 18) as f32, head, 13.5, true, pal.text, (r.w - 28) as f32);
    for (i, (k, v)) in rows.iter().enumerate() {
        let cy = (r.y + 42 + i as i32 * 18) as f32;
        p.text((r.x + 14) as f32, cy, k, 12.0, false, pal.faint, 104.0);
        p.text((r.x + 124) as f32, cy, v, 12.5, false, pal.text, (r.w - 136) as f32);
    }
}

// ---------------------------------------------------------------------------------- page 6

fn fmt_eta(s: u32) -> String {
    if s >= 3600 {
        format!("{}:{:02}:{:02} left", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02} left", s / 60, s % 60)
    }
}

fn draw_install_progress_bar(p: &mut Painter, bar: Rect, percent: f32) {
    let pal = p.pal;
    let rad = bar.h / 2;
    p.rfill(bar, rad, mix(pal.card, pal.text, 0.1));
    let pct = percent.clamp(0.0, 100.0);
    if pct <= 0.0 {
        return;
    }
    let fill_w = ((bar.w as f32) * pct / 100.0).round() as i32;
    let clamped_w = fill_w.clamp(bar.h, bar.w);
    p.rfill(Rect::new(bar.x, bar.y, clamped_w, bar.h), rad, pal.accent);
    // Keep any top highlight strictly inside the horizontal straight segment `[x + rad + 2 .. right - rad - 2)`
    // so none of the 4 `r = bar.h / 2` end-cap curves ever get squared corners poking out.
    let inner_w = clamped_w - 2 * rad - 4;
    if inner_w > 0 && bar.h >= 6 {
        p.fill(
            bar.x + rad + 2,
            bar.y + 1,
            inner_w,
            2,
            mix(pal.accent, hex(0xffffff), 0.16),
        );
    }
}

fn page_install(w: &Wizard, p: &mut Painter, f: &mut Frame) {
    let pal = p.pal;
    let v = &w.install;
    match &v.phase {
        Phase::Done => return page_done(w, p, f),
        Phase::Failed { stage, error } => return page_failed(w, p, f, stage, error),
        _ => {}
    }
    title(p, w.tr(MsgKey::InstallNfua), if w.dry_run { w.tr_s("Dry run: every step is walked through, nothing is written.") } else { w.tr_s("This takes a while. You can keep using the live session.") });
    let card = Rect::new(CX, 94, CW, 96);
    p.card(card, pal.card, pal.border);
    let stage_title = if !w.probe.uefi && v.stage_idx == 4 {
        std::borrow::Cow::Borrowed(w.tr_s("Checking boot setup"))
    } else {
        nfua_common_rs::i18n::tr_dyn_locale(&w.locale_code, v.stage.as_str())
    };
    let pct_txt = format!("{:.0} %", v.percent);
    let pct_w = p.text_right_max((card.x + card.w - 18) as f32, (card.y + 24) as f32, &pct_txt, 16.0, true, pal.accent_fg, 100.0);
    p.text((card.x + 18) as f32, (card.y + 24) as f32, &stage_title, 16.0, true, pal.text, (card.w as f32 - 36.0 - pct_w - 14.0).max(160.0));
    let bar = Rect::new(card.x + 18, card.y + 44, card.w - 36, 10);
    draw_install_progress_bar(p, bar, v.percent);
    let rate = match (v.speed_mbs, v.eta_secs) {
        (Some(s), Some(e)) => format!("{s:.0} MB/s · {}", fmt_eta(e)),
        (Some(s), None) => format!("{s:.0} MB/s"),
        _ => String::new(),
    };
    let rate_w = if !rate.is_empty() {
        p.text_right_max((card.x + card.w - 18) as f32, (card.y + 74) as f32, &rate, 12.5, true, pal.text, 220.0)
    } else {
        0.0
    };
    let det_max = if rate_w > 0.0 {
        (card.w as f32 - 36.0 - rate_w - 14.0).max(160.0)
    } else {
        (card.w - 36) as f32
    };
    p.text((card.x + 18) as f32, (card.y + 74) as f32, &v.detail, 12.5, false, pal.dim, det_max);
    // checklist or log
    let top = 204;
    let lt = if v.show_log { w.tr_s("Hide log") } else { w.tr_s("Show log") };
    let lw_btn = (p.text_w(lt, 13.5, true).ceil() as i32 + 28).clamp(110, 190);
    let toggle = Rect::new(CR - lw_btn, FOOT_Y + 12, lw_btn, 34);
    button(p, f, toggle, lt, Btn::Secondary, true, Action::ToggleLog);
    p.fill(SIDEBAR_W, FOOT_Y, WIN_W - SIDEBAR_W, 1, pal.border);
    let max_foot_w = (toggle.x - CX - 14).max(120);
    if v.close_blocked_notice {
        let notice = w.tr_s("Cannot close while installing — wait for installation to finish.");
        let pill_w = (p.text_w(notice, 12.0, true).ceil() as i32 + 38).min(max_foot_w);
        let pr = Rect::new(CX, FOOT_Y + 14, pill_w, 30);
        p.rfill(pr, p.r(8), mix(pal.warn, pal.border, 0.35));
        p.rfill(Rect::new(pr.x + 1, pr.y + 1, pr.w - 2, pr.h - 2), (p.r(8) - 1).max(0), pal.warn_bg);
        p.circle((pr.x + 15) as f32, (pr.y + pr.h / 2) as f32, 7.0, pal.warn);
        p.text_center_pad(Rect::new(pr.x + 8, pr.y + (pr.h - 14) / 2, 14, 14), "!", 10.5, true, hex(0x1a1200), 1.0);
        p.text((pr.x + 28) as f32, (pr.y + pr.h / 2) as f32, notice, 12.0, true, pal.warn, (pr.w - 36).max(60) as f32);
    } else {
        let foot_msg = w.tr_s("Please keep the computer on and plugged in.");
        p.text(CX as f32, (FOOT_Y + 29) as f32, foot_msg, 12.5, false, pal.dim, max_foot_w as f32);
    }
    let area = Rect::new(CX, top, CW, FOOT_Y - 14 - top);
    if v.show_log {
        log_view(p, f, &v.log, v.log_scroll, area);
    } else {
        checklist(p, v, &w.locale_code, w.probe.uefi, area);
    }
}

fn checklist(p: &mut Painter, v: &InstallView, locale_code: &str, uefi: bool, area: Rect) {
    let pal = p.pal;
    let half = (area.w - 12) / 2;
    let rows = STAGES.len().div_ceil(2);
    let rh = (area.h / rows as i32).min(52);
    for (i, (raw_name, _)) in STAGES.iter().enumerate() {
        let raw = if !uefi && i == 4 { "Checking boot setup" } else { *raw_name };
        let name = nfua_common_rs::i18n::tr_dyn_locale(locale_code, raw);
        let col = i / rows;
        let rowi = (i % rows) as i32;
        let r = Rect::new(area.x + col as i32 * (half + 12), area.y + rowi * rh, half, rh - 8);
        let done = i < v.stage_idx || v.phase == Phase::Done;
        let cur = i == v.stage_idx && v.phase == Phase::Running;
        p.rfill(r, p.r(8), if cur { mix(pal.card, pal.accent, 0.14) } else { pal.card });
        let cy = (r.y + r.h / 2) as f32;
        if done {
            p.circle((r.x + 20) as f32, cy, 10.0, pal.success);
            p.check((r.x + 13) as f32, cy - 7.0, 14.0, 2.0, hex(0xffffff));
        } else if cur {
            p.ring((r.x + 20) as f32, cy, 10.0, 2.0, pal.accent_fg);
            p.circle((r.x + 20) as f32, cy, 4.0, pal.accent_fg);
        } else {
            p.ring((r.x + 20) as f32, cy, 10.0, 1.5, pal.border_strong);
        }
        p.text((r.x + 40) as f32, cy, &name, 13.0, cur, if done || cur { pal.text } else { pal.faint }, (r.w - 50) as f32);
    }
}

fn log_view(p: &mut Painter, f: &mut Frame, log: &[String], scroll: usize, area: Rect) {
    let pal = p.pal;
    p.card(area, if pal.light { hex(0xf7f8fa) } else { hex(0x0d0f13) }, pal.border);
    f.hit(area, Action::None);
    let row = 17;
    let vis = ((area.h - 16) / row).max(1) as usize;
    let text_w = (area.w - 28).max(40) as f32;
    let mut visual: Vec<(String, bool)> = Vec::with_capacity(log.len());
    for entry in log {
        let is_warn = entry.contains("warning");
        for wl in p.wrap_mono(entry, 11.5, text_w) {
            visual.push((wl, is_warn));
        }
    }
    let max = visual.len().saturating_sub(vis);
    // scroll counts visual lines up from the newest
    let off = max.saturating_sub(scroll.min(max));
    f.scrolls.push((area, Scroll::Log, max));
    for (i, (l, is_warn)) in visual.iter().skip(off).take(vis).enumerate() {
        let c = if *is_warn { pal.warn } else { pal.dim };
        p.mono((area.x + 12) as f32, (area.y + 10 + row / 2 + i as i32 * row) as f32, l, 11.5, c, text_w);
    }
    if max > 0 {
        draw_vscrollbar(p, f, Scroll::Log, area.x + area.w - 7, area.y + 8, (area.h - 16).max(24), vis as i32, visual.len() as i32, off, max, 24, true);
    }
    if visual.is_empty() {
        p.text_center(area, "No output yet", 13.0, false, pal.faint);
    }
}

fn page_failed(w: &Wizard, p: &mut Painter, f: &mut Frame, stage: &str, error: &str) {
    let pal = p.pal;
    title(
        p,
        w.tr_s("The installation did not finish"),
        w.tr_s("See the error and log below. You can go back to change settings or retry."),
    );
    let lines = p.wrap(error, 12.5, false, (CW - 70) as f32);
    let shown = lines.len().clamp(1, 6);
    let r = Rect::new(CX, 94, CW, 78 + shown as i32 * 17);
    p.rfill(r, p.r(10), pal.danger_border);
    p.rfill(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), p.r(10) - 1, pal.danger_bg);
    p.circle((r.x + 28) as f32, (r.y + 28) as f32, 13.0, pal.danger);
    p.cross((r.x + 18) as f32, (r.y + 18) as f32, 20.0, 2.6, hex(0xffffff));
    p.text((r.x + 52) as f32, (r.y + 22) as f32, w.tr_s("Installation failed"), 16.0, true, pal.danger, (r.w - 70) as f32);
    let tr_stage = nfua_common_rs::i18n::tr_dyn_locale(&w.locale_code, stage);
    p.text((r.x + 52) as f32, (r.y + 42) as f32, &format!("{}: {tr_stage}", w.tr_s("Failed step")), 12.5, true, pal.text, (r.w - 70) as f32);
    for (i, l) in lines.iter().take(shown).enumerate() {
        let line_txt = if i + 1 == shown && lines.len() > shown {
            format!("{l} …")
        } else {
            l.clone()
        };
        p.text((r.x + 52) as f32, (r.y + 66 + i as i32 * 17) as f32, &line_txt, 12.5, false, pal.text, (r.w - 70) as f32);
    }
    let ly = r.y + r.h + 22;
    p.text(CX as f32, ly as f32, w.tr_s("Log"), 13.0, true, pal.text, 100.0);
    let copy_lbl = if w.install.log_copied { w.tr_s("Copied") } else { w.tr_s("Copy log") };
    let copy_w = (p.text_w(copy_lbl, 12.5, true).ceil() as i32 + 24).clamp(84, 150);
    small_button(p, f, Rect::new(CR - copy_w, ly - 11, copy_w, 22), copy_lbl, Action::CopyLog);
    log_view(p, f, &w.install.log, w.install.log_scroll, Rect::new(CX, ly + 14, CW, FOOT_Y - 14 - ly - 14));
    p.fill(SIDEBAR_W, FOOT_Y, WIN_W - SIDEBAR_W, 1, pal.border);
    let back_lbl = w.tr(MsgKey::Back);
    let bw = (p.text_w(back_lbl, 13.5, true).ceil() as i32 + 28).clamp(110, 170);
    button(p, f, Rect::new(CX, FOOT_Y + 12, bw, 36), back_lbl, Btn::Secondary, true, Action::BackToReview);
    let retry_lbl = w.tr_s("Retry");
    let rw_btn = (p.text_w(retry_lbl, 13.5, true).ceil() as i32 + 28).clamp(110, 190);
    button(p, f, Rect::new(CR - rw_btn, FOOT_Y + 12, rw_btn, 36), retry_lbl, Btn::Primary, true, Action::Retry);
    p.text(CX as f32 + (bw + 16) as f32, (FOOT_Y + 30) as f32, w.tr_s("Partitions already made stay as they are."), 12.0, false, pal.dim, (CR - rw_btn - CX - bw - 26).max(60) as f32);
}

fn page_done(w: &Wizard, p: &mut Painter, f: &mut Frame) {
    let pal = p.pal;
    if w.install.show_log {
        log_view(p, f, &w.install.log, w.install.log_scroll, Rect::new(CX, 60, CW, FOOT_Y - 74));
    } else {
        let card = Rect::new(CX, 60, CW, 420);
        p.card(card, pal.card, pal.border);
        // a calm glow behind the emblem
        let ccx = card.x + card.w / 2;
        p.circle(ccx as f32, (card.y + 78) as f32, 52.0, mix(pal.card, hex(0x38bdf8), 0.12));
        p.emblem(ccx - 36, card.y + 42, 72);
        let finish_lbl = w.tr(MsgKey::Finish);
        let fw = (p.text_w(finish_lbl, 11.5, true).ceil() as i32 + 22).clamp(64, 150);
        let fr = Rect::new(card.x + card.w - fw - 14, card.y + 14, fw, 22);
        p.rfill(fr, p.r(6), mix(pal.card, pal.success, 0.22));
        p.text_center(fr, finish_lbl, 11.5, true, pal.success);
        p.text_center(Rect::new(card.x, card.y + 136, card.w, 34), w.tr_s("NFUA OS is installed!"), 26.0, true, pal.text);
        let sub = if w.dry_run { w.tr_s("Dry run complete — nothing was written to any disk.") } else { w.tr_s("Restart and remove the USB stick when the screen goes dark.") };
        p.text_center(Rect::new(card.x, card.y + 170, card.w, 22), sub, 13.5, false, pal.dim);
        let a = w.account();
        let luks_tag = if w.encrypt_luks2 { " · LUKS2" } else { "" };
        let disk = match w.target_mode() {
            Some(crate::plan::TargetMode::EraseDisk { disk }) => {
                let d = w.probe.disk(&disk);
                format!("{disk}{} · {}{luks_tag}", d.map(|d| format!(" ({})", human_size(d.size_bytes))).unwrap_or_default(), w.root_fs.as_str())
            }
            Some(crate::plan::TargetMode::ShrinkAndInstallAlong { source_part, nfua_alloc_bytes, .. }) => {
                format!("Dual-boot beside {source_part} ({}) · {}{luks_tag}", crate::plan::gib(nfua_alloc_bytes), w.root_fs.as_str())
            }
            Some(crate::plan::TargetMode::ReplacePartition { root_part, .. }) | Some(crate::plan::TargetMode::Manual { root_part, .. }) => {
                format!("{root_part} · {}{luks_tag}", w.root_fs.as_str())
            }
            None => "—".into(),
        };
        let rows = [
            (w.tr_s("Installed on"), disk),
            (w.tr(MsgKey::Accounts), format!("{} · {}@{}", if a.full_name.is_empty() { a.username.clone() } else { a.full_name.clone() }, a.username, a.hostname)),
            (w.tr(MsgKey::Appearance), format!("{} · {} · {}", pct(w.scale), if w.light { w.tr(MsgKey::Light) } else { w.tr(MsgKey::Dark) }, if w.modern { w.tr_s("Modern") } else { w.tr_s("Classic") })),
            (w.tr(MsgKey::Keyboard), keyboard_summary(&w.region())),
        ];
        let key_right = card.x + 216;
        for (i, (k, v)) in rows.iter().enumerate() {
            let cy = (card.y + 222 + i as i32 * 26) as f32;
            p.text_right_max(key_right as f32, cy, k, 12.5, false, pal.faint, 130.0);
            p.text((key_right + 14) as f32, cy, v, 13.0, true, pal.text, (card.x + card.w - (key_right + 14) - 24) as f32);
        }
        let restart_lbl = if w.confirm_restart {
            w.tr_s("Confirm restart?")
        } else {
            w.tr(MsgKey::RestartNow)
        };
        let live_lbl = w.tr_s("Keep testing");
        let bw1 = (p.text_w(restart_lbl, 13.5, true).ceil() as i32 + 32).clamp(160, 270);
        let bw2 = (p.text_w(live_lbl, 13.5, true).ceil() as i32 + 32).clamp(160, 270);
        let total_bw = bw1 + 16 + bw2;
        let bx1 = ccx - total_bw / 2;
        let restart_kind = if w.confirm_restart { Btn::Danger } else { Btn::Primary };
        button(p, f, Rect::new(bx1, card.y + card.h - 64, bw1, 42), restart_lbl, restart_kind, true, Action::Restart);
        button(p, f, Rect::new(bx1 + bw1 + 16, card.y + card.h - 64, bw2, 42), live_lbl, Btn::Secondary, true, Action::KeepLive);
    }
    let lt = if w.install.show_log { w.tr_s("Hide log") } else { w.tr_s("Show log") };
    let lw_btn = (p.text_w(lt, 13.5, true).ceil() as i32 + 28).clamp(110, 190);
    let toggle = Rect::new(CR - lw_btn, FOOT_Y + 12, lw_btn, 34);
    p.fill(SIDEBAR_W, FOOT_Y, WIN_W - SIDEBAR_W, 1, pal.border);
    if w.install.show_log {
        let copy_lbl = if w.install.log_copied { w.tr_s("Copied") } else { w.tr_s("Copy log") };
        let cw_btn = (p.text_w(copy_lbl, 13.5, true).ceil() as i32 + 28).clamp(100, 170);
        button(p, f, Rect::new(toggle.x - 10 - cw_btn, FOOT_Y + 12, cw_btn, 34), copy_lbl, Btn::Secondary, true, Action::CopyLog);
    }
    button(p, f, toggle, lt, Btn::Secondary, true, Action::ToggleLog);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::paint::Palette;
    use crate::ui::state::tests::demo;
    use nfua_common_rs::shm_surface::ShmSurface;
    use nfua_common_rs::text::TextEngine;

    fn overlaps(a: Rect, b: Rect) -> bool {
        a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
    }

    fn find(f: &Frame, a: &Action) -> Rect {
        f.hits.iter().find(|(_, x)| x == a).map(|(r, _)| *r).unwrap_or_else(|| panic!("{a:?} not drawn"))
    }

    /// Step 3 in every mode, look, LUKS2 state and scale: the header buttons sit right of the
    /// title, above the subtitle, inside the content column, and touch nothing else; the Manual
    /// hint sits between the partition rows and the footer.
    #[test]
    fn disk_page_header_and_hint_layout() {
        let Some(mut text) = TextEngine::new(None) else { return };
        for s in [1.0f32, 2.0] {
            for (light, modern) in [(false, false), (true, true)] {
                for encrypt in [false, true] {
                    for mode in [DiskMode::Erase, DiskMode::Shrink, DiskMode::Replace, DiskMode::Manual] {
                        for status in [None, Some("Partition editor opened. When you are done, click Refresh to see the changes.")] {
                            let mut w = demo();
                            w.step = STEP_DISK;
                            w.light = light;
                            w.modern = modern;
                            w.encrypt_luks2 = encrypt;
                            w.set_mode(mode);
                            assert_eq!(w.mode, mode);
                            w.disk_status = status.map(String::from);
                            let mut surf = ShmSurface::new_offscreen((WIN_W as f32 * s) as u32, (WIN_H as f32 * s) as u32);
                            let mut p = Painter { surf: &mut surf, text: &mut text, s, pal: Palette::new(light), modern, pointer: None, pressed: None, clip_y: None };
                            let f = render(&w, &mut p);
                            let ctx = format!("{mode:?} s={s} light={light} enc={encrypt} status={}", status.is_some());
                            let edit = find(&f, &Action::OpenDiskMgmt);
                            let refresh = find(&f, &Action::RefreshDisks);
                            for (r, _) in &f.hits {
                                assert!(r.x >= 0 && r.y >= 0 && r.x + r.w <= WIN_W && r.y + r.h <= WIN_H, "{ctx}: {r:?} outside the window");
                            }
                            if mode == DiskMode::Shrink {
                                assert!(f.shrink_slider.is_some(), "{ctx}: shrink slider missing");
                            }
                            // header row: right-aligned, beside the title, above the subtitle line
                            assert_eq!(refresh.x + refresh.w, CR, "{ctx}");
                            assert!(edit.x + edit.w + 8 <= refresh.x, "{ctx}");
                            assert!(edit.x >= CX && edit.y >= 20 && edit.y + edit.h <= 62, "{ctx}: {edit:?}");
                            assert!(CX as f32 + p.text_w("Disk & Partitions", 24.0, true) + 16.0 <= edit.x as f32, "{ctx}: title runs into the buttons");
                            for (r, t) in [(edit, "Edit partitions…"), (refresh, "Refresh")] {
                                assert!(p.text_w(t, 13.0, true) + 20.0 <= r.w as f32, "{ctx}: {t} is clipped");
                            }
                            for (r, a) in &f.hits {
                                if matches!(a, Action::OpenDiskMgmt | Action::RefreshDisks) {
                                    continue;
                                }
                                assert!(!overlaps(*r, edit) && !overlaps(*r, refresh), "{ctx}: {a:?} {r:?} overlaps a header button");
                            }
                            // everything of the page proper starts below the subtitle
                            let page: Vec<&(Rect, Action)> = f.hits.iter().filter(|(r, a)| r.x >= CX && r.y < FOOT_Y && !matches!(a, Action::OpenDiskMgmt | Action::RefreshDisks)).collect();
                            assert!(page.iter().all(|(r, _)| r.y >= 90), "{ctx}");
                            if mode == DiskMode::Manual {
                                let hint = Rect::new(CX, MANUAL_HINT_CY - 9, p.text_w(MANUAL_HINT, 12.5, false).ceil() as i32, 18);
                                assert!(hint.w <= CW, "{ctx}: the hint is cut");
                                assert!(hint.y + hint.h <= FOOT_Y, "{ctx}: the hint reaches the footer");
                                for (r, a) in &page {
                                    assert!(!overlaps(*r, hint), "{ctx}: {a:?} {r:?} overlaps the hint");
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Manual with the ESP formatted (no EFI note) and the Replace EFI picker (2+ ESPs) keep the
    /// same header and hint clear too.
    #[test]
    fn disk_page_variants_stay_clear() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut w = demo();
        w.step = STEP_DISK;
        w.set_mode(DiskMode::Manual);
        w.toggle_manual_format(ManualSlot::Efi);
        w.manual_home = w.manual_parts().iter().find(|q| !q.is_esp && Some(&q.path) != w.manual_root.as_ref()).map(|q| q.path.clone());
        let mut surf = ShmSurface::new_offscreen(WIN_W as u32, WIN_H as u32);
        let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: false, pointer: None, pressed: None, clip_y: None };
        let f = render(&w, &mut p);
        let hint = Rect::new(CX, MANUAL_HINT_CY - 9, CW, 18);
        assert!(f.hits.iter().filter(|(r, _)| r.x >= CX && r.y < FOOT_Y).all(|(r, _)| !overlaps(*r, hint)));
        // the dropdown opened from a Manual row still draws over the page, header buttons included
        w.dropdown = Some(Dropdown::ManualRoot);
        let f = render(&w, &mut p);
        assert_eq!(f.action_at((CR - 10) as f32, (DISK_HDR_Y + 5) as f32), Some(&Action::CloseDropdown));
    }

    #[test]
    fn shrink_and_luks_review_and_done_render_cleanly() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut w = demo();
        w.set_locale("uk_UA.UTF-8");

        // Erase mode enables LUKS2 + passphrase inputs cleanly
        w.set_mode(DiskMode::Erase);
        w.toggle_luks2();
        w.edit(Field::LuksPassphrase, |t| t.set("ValidPass!2026"));
        w.edit(Field::LuksConfirm, |t| t.set("ValidPass!2026"));
        w.edit(Field::FullName, |t| t.set("Anna Smith"));
        w.edit(Field::Password, |t| t.set("secret pass"));
        w.edit(Field::Confirm, |t| t.set("secret pass"));
        w.step = STEP_DISK;
        let mut surf = ShmSurface::new_offscreen(WIN_W as u32, WIN_H as u32);
        let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
        let f_erase = render(&w, &mut p);
        find(&f_erase, &Action::ToggleLuks2);
        find(&f_erase, &Action::Focus(Field::LuksPassphrase));

        // Shrink mode keeps dual-boot controls cleanly while disabling LUKS2 toggle
        w.set_mode(DiskMode::Shrink);
        assert!(!w.encrypt_luks2);
        let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
        let f = render(&w, &mut p);
        assert!(f.shrink_slider.is_some());
        find(&f, &Action::ShrinkPreset(ShrinkPreset::Balanced));
        find(&f, &Action::ShrinkPreset(ShrinkPreset::MaxNfua));
        find(&f, &Action::ShrinkPreset(ShrinkPreset::CompactNfua));
        assert!(!f.hits.iter().any(|(_, a)| *a == Action::ToggleLuks2), "LUKS2 toggle must be inactive in Shrink mode");

        // Review step renders shrink banner + confirm checkbox
        w.step = STEP_REVIEW;
        w.reached = STEP_REVIEW;
        let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(true), modern: false, pointer: None, pressed: None, clip_y: None };
        let f = render(&w, &mut p);
        find(&f, &Action::ToggleConfirm);

        // Done step renders cleanly with dual-boot
        w.confirm_erase = true;
        w.install.phase = Phase::Done;
        w.step = STEP_INSTALL;
        let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
        let f = render(&w, &mut p);
        find(&f, &Action::Restart);
    }

    #[test]
    fn install_progress_bar_corners_stay_smooth_and_symmetric() {
        let Some(mut text) = TextEngine::new(None) else { return };
        for s in [1.0f32, 2.0] {
            for pct in [1.0f32, 15.0, 50.0, 100.0, 120.0] {
                let mut surf = ShmSurface::new_offscreen((400.0 * s) as u32, (60.0 * s) as u32);
                let pal = Palette::new(false);
                surf.clear(pal.card);
                let bar = Rect::new(20, 20, 320, 10);
                {
                    let mut p = Painter {
                        surf: &mut surf,
                        text: &mut text,
                        s,
                        pal,
                        modern: true,
                        pointer: None,
                        pressed: None,
                        clip_y: None,
                    };
                    draw_install_progress_bar(&mut p, bar, pct);
                }
                let px_x = (bar.x as f32 * s).round() as usize;
                let px_y = (bar.y as f32 * s).round() as usize;
                let px_h = ((bar.h as f32) * s).round() as usize;
                let px_w = ((bar.w as f32) * s).round() as usize;
                let stride = surf.width() as usize;
                let buf = surf.pixels();
                let is_bg = |x: usize, y: usize| -> bool {
                    let o = (y * stride + x) * 4;
                    (buf[o + 2], buf[o + 1], buf[o]) == pal.card
                };
                // Outer extreme corner pixels at top-left, bottom-left (and at 100%: top-right, bottom-right)
                // must stay background (curved r = h/2, NEVER squared corners poking out).
                assert!(is_bg(px_x, px_y), "top-left pixel must be curved background at s={s} pct={pct}");
                assert!(is_bg(px_x, px_y + px_h - 1), "bottom-left pixel must be curved background at s={s} pct={pct}");
                assert!(is_bg(px_x + px_w - 1, px_y), "top-right track pixel must not overflow at s={s} pct={pct}");
                assert!(is_bg(px_x + px_w - 1, px_y + px_h - 1), "bottom-right track pixel must not overflow at s={s} pct={pct}");
                // Symmetrical top vs bottom corner background pixels on the left cap at y=px_y and y=px_y+px_h-1
                for dx in 0..(px_h / 2) {
                    assert_eq!(
                        is_bg(px_x + dx, px_y),
                        is_bg(px_x + dx, px_y + px_h - 1),
                        "top/bottom left cap asymmetry at dx={dx} s={s} pct={pct}"
                    );
                }
                // Never spill outside bar.x + bar.w (even when pct > 100.0)
                assert!(is_bg(px_x + px_w, px_y + px_h / 2), "overflowed past bar.w at pct={pct}");
            }
        }
    }

    #[test]
    fn step1_welcome_50_languages_and_live_chrome_render_cleanly() {
        let Some(mut text) = TextEngine::new(None) else { return };
        for s in [1.0f32, 2.0] {
            for (light, modern) in [(false, false), (true, true)] {
                for code in ["en", "uk", "de", "ja", "ar"] {
                    let mut w = demo();
                    w.step = STEP_WELCOME;
                    w.light = light;
                    w.modern = modern;
                    w.set_locale(code);
                    let mut surf = ShmSurface::new_offscreen((WIN_W as f32 * s) as u32, (WIN_H as f32 * s) as u32);
                    let mut p = Painter {
                        surf: &mut surf,
                        text: &mut text,
                        s,
                        pal: Palette::new(light),
                        modern,
                        pointer: None,
                        pressed: None,
                        clip_y: None,
                    };
                    let f = render(&w, &mut p);
                    let ctx = format!("lang={code} s={s} light={light} modern={modern}");

                    // All 7 flagship pills present
                    for flag in LANG_FLAGSHIP_CODES {
                        find(&f, &Action::SetLocale(flag));
                    }
                    // Search box, scrollable language list, Live/Cancel/Next buttons present
                    find(&f, &Action::Focus(Field::LangFilter));
                    find(&f, &Action::KeepLive);
                    find(&f, &Action::Next);
                    assert!(f.scrolls.iter().any(|(_, sc, max)| *sc == Scroll::Lang && *max == 107), "{ctx}: expected 111-row scroll (max=107)");

                    // Conditional language extras checkbox enabled ONLY for CJK / complex scripts when online
                    let has_extras_hit = f.hits.iter().any(|(_, a)| *a == Action::ToggleLangExtras);
                    assert_eq!(
                        has_extras_hit,
                        w.probe.online && crate::system::language_extra_pack(code).is_some(),
                        "{ctx}: offline extras checkbox should be disabled"
                    );
                    if crate::system::language_extra_pack(code).is_some() {
                        w.probe.online = true;
                        let mut p_on = Painter {
                            surf: &mut surf,
                            text: &mut text,
                            s,
                            pal: Palette::new(light),
                            modern,
                            pointer: None,
                            pressed: None,
                            clip_y: None,
                        };
                        let f_on = render(&w, &mut p_on);
                        assert!(
                            f_on.hits.iter().any(|(_, a)| *a == Action::ToggleLangExtras),
                            "{ctx}: online extras checkbox must be enabled"
                        );
                    }

                    // Every hit rect stays strictly inside window bounds and content hits stay above footer
                    for (r, a) in &f.hits {
                        assert!(r.x >= 0 && r.y >= 0 && r.x + r.w <= WIN_W && r.y + r.h <= WIN_H, "{ctx}: {a:?} {r:?} out of bounds");
                        if r.x >= CX && !matches!(a, Action::KeepLive | Action::Next) {
                            assert!(r.y + r.h <= FOOT_Y, "{ctx}: {a:?} {r:?} crosses footer");
                        }
                    }

                    // No interactive page controls overlap each other
                    for i in 0..f.hits.len() {
                        for j in (i + 1)..f.hits.len() {
                            let (ri, ai) = &f.hits[i];
                            let (rj, aj) = &f.hits[j];
                            if matches!(ai, Action::GoStep(_)) || matches!(aj, Action::GoStep(_)) {
                                continue;
                            }
                            assert!(!overlaps(*ri, *rj), "{ctx}: {ai:?} {ri:?} overlaps {aj:?} {rj:?}");
                        }
                    }
                }
            }
        }

        // Scroll through all 111 languages cleanly (including RTL scripts)
        let mut w = demo();
        w.step = STEP_WELCOME;
        let mut surf = ShmSurface::new_offscreen(WIN_W as u32, WIN_H as u32);
        let mut seen_codes = std::collections::HashSet::new();
        for off in 0..=107 {
            w.lang_scroll = off;
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: false, pointer: None, pressed: None, clip_y: None };
            let f = render(&w, &mut p);
            for (_, a) in &f.hits {
                if let Action::SetLocale(c) = a {
                    seen_codes.insert(*c);
                }
            }
        }
        assert_eq!(seen_codes.len(), 111, "all 111 languages reachable via scroll");
    }

    fn make_disk(idx: usize, transport: &str, size_gb: u64, live: bool, active: bool) -> crate::probe::DiskInfo {
        let path = if transport == "nvme" {
            format!("/dev/nvme{idx}n1")
        } else if transport == "mmc" {
            format!("/dev/mmcblk{idx}")
        } else {
            let ch = (b'a' + (idx as u8 % 26)) as char;
            format!("/dev/sd{ch}")
        };
        let name = path.trim_start_matches("/dev/").to_string();
        let part_sep = if transport == "nvme" || transport == "mmc" { "p" } else { "" };
        crate::probe::DiskInfo {
            path: path.clone(),
            name: name.clone(),
            model: format!("Test Drive Model {idx} ({transport})"),
            size_bytes: size_gb * 1_000_000_000,
            transport: transport.into(),
            removable: transport == "usb",
            is_live_media: live,
            is_active_root: active,
            pttype: "gpt".into(),
            partitions: vec![
                crate::probe::PartInfo {
                    path: format!("{path}{part_sep}1"),
                    name: format!("{name}{part_sep}1"),
                    size_bytes: 512 * 1024 * 1024,
                    fstype: "vfat".into(),
                    is_esp: true,
                    ..Default::default()
                },
                crate::probe::PartInfo {
                    path: format!("{path}{part_sep}2"),
                    name: format!("{name}{part_sep}2"),
                    size_bytes: (size_gb.saturating_sub(2)).max(1) * 1_000_000_000,
                    fstype: "ext4".into(),
                    used_bytes: Some(10 * 1_000_000_000),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    /// 1..=8 disks: card width >= 180 lpx, zero pill/size overlap, path & lock badges strictly inside card,
    /// and 3-card horizontal paging with `<` / `>` controls for 4..=8 disks.
    #[test]
    fn disk_cards_1_to_8_zero_overlap_and_paging() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let specs = [
            ("nvme", 1500, false, false),
            ("sata", 2000, false, false),
            ("usb", 16, true, false),
            ("mmc", 64, false, false),
            ("sata", 8, false, false),   // Too small
            ("nvme", 1000, false, true), // In use
            ("scsi", 4000, false, false),
            ("nvme", 512, false, false),
        ];
        for n in 1..=8usize {
            let mut w = demo();
            w.probe.disks = specs[..n]
                .iter()
                .enumerate()
                .map(|(i, &(tr, gb, live, active))| make_disk(i, tr, gb, live, active))
                .collect();
            w.probe.live_disk = w.probe.disks.iter().find(|d| d.is_live_media).map(|d| d.path.clone());
            w.probe.active_root_disk = w.probe.disks.iter().find(|d| d.is_active_root).map(|d| d.path.clone());
            w.disk = w.selectable_disks().first().map(|d| d.path.clone());
            w.disk_scroll = 0;
            w.step = STEP_DISK;

            let mut surf = ShmSurface::new_offscreen(WIN_W as u32, WIN_H as u32);
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
            let f = render(&w, &mut p);

            // Collect disk card rects at y=92, h=72 excluding the 24px pager arrows
            let card_rects: Vec<&(Rect, Action)> = f
                .hits
                .iter()
                .filter(|(r, _)| r.y == 92 && r.h == 72 && r.w > 24)
                .collect();
            assert_eq!(card_rects.len(), n.min(3), "n={n}: expected {} visible cards", n.min(3));

            for (idx, (r, _)) in card_rects.iter().enumerate() {
                assert!(r.w >= 180, "n={n}: card {idx} too narrow ({} lpx)", r.w);
                assert!(r.x >= CX && r.x + r.w <= CR, "n={n}: card {idx} {r:?} out of [CX..CR]");
                // Verify pill + size non-overlap math inside every visible card
                let d = &w.probe.disks[w.disk_scroll + idx];
                let size_txt = human_size(d.size_bytes);
                let size_max_w = ((r.w / 2 - 10).max(40)) as f32;
                let size_w = p.text_w(&size_txt, 14.0, true).min(size_max_w);
                let tl = transport_label(d);
                let natural_tw = p.text_w(tl, 11.0, true).ceil() as i32 + 12;
                let max_tw = (r.w - 24 - size_w.ceil() as i32 - 8).max(32);
                let tw = natural_tw.min(max_tw);
                let pill_right = (r.x + 12 + tw) as f32;
                let size_left = (r.x + r.w - 12) as f32 - size_w;
                assert!(
                    pill_right + 7.0 <= size_left,
                    "n={n} disk {}: pill_right={pill_right} overlaps size_left={size_left} (w={})",
                    d.path,
                    r.w
                );
                if let Some(why) = w.disk_locked(d) {
                    let lw = (p.text_w(why, 11.0, true).ceil() as i32 + 30).min(r.w - 16);
                    let lx = (r.x + r.w - lw - 8).max(r.x + 8);
                    assert!(lx >= r.x + 8 && lx + lw <= r.x + r.w - 8, "n={n}: lock badge overflows card {r:?}");
                }
            }
            for i in 0..card_rects.len() {
                for j in (i + 1)..card_rects.len() {
                    assert!(!overlaps(card_rects[i].0, card_rects[j].0), "n={n}: cards {i} and {j} overlap");
                }
            }

            if n <= 3 {
                assert!(!f.scrolls.iter().any(|(_, sc, _)| *sc == Scroll::Disks), "n={n}: unexpected Disks scroll");
                assert!(!f.hits.iter().any(|(_, a)| matches!(a, Action::DiskPage(_))), "n={n}: unexpected DiskPage button");
            } else {
                assert!(
                    f.scrolls.iter().any(|(sr, sc, max)| *sc == Scroll::Disks && *max == n - 3 && *sr == Rect::new(CX, 92, CW, 72)),
                    "n={n}: missing Disks scroll"
                );
                // At scroll=0: left `<` disabled (Action::None), right `>` enabled (Action::DiskPage(1))
                assert_eq!(f.action_at((CX + 12) as f32, 128.0), Some(&Action::None), "n={n}: left arrow should be disabled at offset 0");
                assert_eq!(f.action_at((CR - 12) as f32, 128.0), Some(&Action::DiskPage(1)), "n={n}: right arrow should advance at offset 0");

                // Page forward to the end and verify left enables while right disables
                w.scroll_disks((n - 3) as isize);
                assert_eq!(w.disk_scroll, n - 3);
                let mut p2 = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
                let f_end = render(&w, &mut p2);
                assert_eq!(f_end.action_at((CX + 12) as f32, 128.0), Some(&Action::DiskPage(-1)), "n={n}: left arrow should enable at end");
                assert_eq!(f_end.action_at((CR - 12) as f32, 128.0), Some(&Action::None), "n={n}: right arrow should disable at end");
            }
        }
    }

    /// Full matrix across all 6 steps, all 4 disk modes, LUKS2, 6 Replace candidates, 2 ESPs,
    /// `Done` + `show_log` hitbox shielding, Shrink dropdown vs "Format as", LUKS2 header budget,
    /// `esp_note` full "NOT formatted" room, and `Painter::wrap` on long paths & CJK.
    #[test]
    fn all_pages_hitboxes_and_zero_overlap_matrix() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut w = demo();
        // Add a second disk with a second ESP + 6 Replace candidates (and 2 Shrink candidates) on the selected disk
        let mut big = crate::probe::DiskInfo {
            path: "/dev/nvme0n1".into(),
            name: "nvme0n1".into(),
            model: "NVMe 2TB Stress".into(),
            size_bytes: 2_000_000_000_000,
            transport: "nvme".into(),
            pttype: "gpt".into(),
            ..Default::default()
        };
        big.partitions.push(crate::probe::PartInfo {
            path: "/dev/nvme0n1p1".into(),
            name: "nvme0n1p1".into(),
            size_bytes: 512 * 1024 * 1024,
            fstype: "vfat".into(),
            is_esp: true,
            ..Default::default()
        });
        for i in 2..=7 {
            big.partitions.push(crate::probe::PartInfo {
                path: format!("/dev/nvme0n1p{i}"),
                name: format!("nvme0n1p{i}"),
                size_bytes: 200 * 1_000_000_000,
                fstype: if i % 2 == 0 { "ntfs" } else { "ext4" }.into(),
                os_hint: Some(format!("Existing OS {i}")),
                used_bytes: Some(40 * 1_000_000_000),
                ..Default::default()
            });
        }
        let esp2_disk = make_disk(1, "sata", 500, false, false);
        w.probe.disks = vec![big, esp2_disk];
        w.probe.live_disk = None;
        w.probe.active_root_disk = None;
        w.probe.uefi = true;
        w.select_disk("/dev/nvme0n1");
        w.edit(Field::FullName, |t| t.set("Anna Smith"));
        w.edit(Field::Password, |t| t.set("secret pass"));
        w.edit(Field::Confirm, |t| t.set("secret pass"));
        w.reached = STEP_REVIEW;

        let mut surf = ShmSurface::new_offscreen(WIN_W as u32, WIN_H as u32);

        // 1. Step 0 Welcome (no duplicate Cancel button next to Try Live; 4th Look card reaches CR)
        w.step = STEP_WELCOME;
        {
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
            let f = render(&w, &mut p);
            let keep_live_count = f.hits.iter().filter(|(_, a)| *a == Action::KeepLive).count();
            assert_eq!(keep_live_count, 1, "Step 0 must have a single Try Live button, no duplicate Cancel");
            let modern_card = find(&f, &Action::SetModern(true));
            assert_eq!(modern_card.x + modern_card.w, CR, "4th look card must end flush at CR");
        }

        // 2. Step 1 Region: populates `f.tz_rows` and zero overlapping interactive hits
        w.step = STEP_REGION;
        {
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
            let f = render(&w, &mut p);
            assert!(f.tz_rows >= 5 && f.tz_rows <= 20, "expected populated tz_rows, got {}", f.tz_rows);
            for (r, a) in &f.hits {
                assert!(r.x >= 0 && r.y >= 0 && r.x + r.w <= WIN_W && r.y + r.h <= WIN_H, "Region {a:?} {r:?} OOB");
            }
        }

        // 3. Step 2 Disk: all 4 modes + LUKS2 + 6 Replace candidates + 2 ESPs + Shrink dropdown vs "Format as"
        w.step = STEP_DISK;
        for mode in [DiskMode::Erase, DiskMode::Shrink, DiskMode::Replace, DiskMode::Manual] {
            w.set_mode(mode);
            if mode == DiskMode::Erase {
                w.encrypt_luks2 = true;
            }
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
            let f = render(&w, &mut p);
            for (r, a) in &f.hits {
                assert!(r.x >= 0 && r.y >= 0 && r.x + r.w <= WIN_W && r.y + r.h <= WIN_H, "{mode:?}: {a:?} {r:?} OOB");
            }
            if mode == DiskMode::Shrink {
                let dd = find(&f, &Action::OpenDropdown(Dropdown::ShrinkPart));
                let btrfs = find(&f, &Action::SetFs(RootFs::Btrfs));
                let fmt_w = p.text_w(w.tr_s("Format as"), 12.0, false).ceil() as i32;
                assert!(
                    dd.x + dd.w + 8 <= btrfs.x - 10 - fmt_w,
                    "ShrinkPart dropdown {dd:?} collides with 'Format as' (width={fmt_w}) left of {btrfs:?}"
                );
                let efi_dd = find(&f, &Action::OpenDropdown(Dropdown::ShrinkEfi));
                assert_eq!(efi_dd.w, 235, "ESP dropdown narrowed to 235px");
                let efi_avail = (CR - (efi_dd.x + efi_dd.w + 12) - 10) as f32;
                assert!(efi_avail >= 320.0, "ESP note must have >=320px for 'NOT formatted', got {efi_avail}");
                for loc in ["en", "uk", "de", "fr"] {
                    let msg = nfua_common_rs::i18n::tr_locale(loc, "Existing EFI — kept untouched, NOT formatted");
                    assert!(
                        p.text_w(msg, 11.0, true) <= efi_avail + 4.0,
                        "ESP note clipped in {loc}: {msg:?} width={} > avail={efi_avail}",
                        p.text_w(msg, 11.0, true)
                    );
                }
            }
            if mode == DiskMode::Replace {
                assert_eq!(w.replace_candidates().len(), 6);
                assert!(
                    f.scrolls.iter().any(|(_, sc, max)| *sc == Scroll::Replace && *max == 2),
                    "Replace mode with 6 candidates must expose Scroll::Replace with max=2"
                );
                let rows: Vec<_> = f.hits.iter().filter(|(r, a)| matches!(a, Action::SelectReplace(_)) && r.y >= 296).collect();
                assert_eq!(rows.len(), 4, "Replace list renders 4 visible rows at a time");
            }
            // Verify LUKS2 header left/right non-overlap invariant
            let right_w = p.text_w(w.tr_s("Erase disk only (needs unencrypted /boot)"), 11.0, false).min(245.0);
            let left_max = (CW as f32 - 72.0 - right_w - 14.0).max(160.0);
            assert!(
                (CX + 60) as f32 + left_max + 10.0 <= (CR - 12) as f32 - right_w,
                "LUKS2 header left label overlaps disabled_note"
            );
        }

        // 4. Step 3 Account + Step 4 Review
        for step in [STEP_ACCOUNT, STEP_REVIEW] {
            w.step = step;
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(true), modern: false, pointer: None, pressed: None, clip_y: None };
            let f = render(&w, &mut p);
            for (r, a) in &f.hits {
                assert!(r.x >= 0 && r.y >= 0 && r.x + r.w <= WIN_W && r.y + r.h <= WIN_H, "step={step}: {a:?} {r:?} OOB");
            }
        }

        // 5. Step 5 Install Running (with close_blocked_notice), Failed (long error), and Done + show_log hitbox shield
        w.step = STEP_INSTALL;
        w.install.phase = Phase::Running;
        w.install.close_blocked_notice = true;
        w.install.log = (0..40)
            .map(|i| format!("[Copying system files] /tmp/nfua-setup-root-0123456789abcdef/usr/lib/module-{i:02}/very-long-filename.ko"))
            .collect();
        {
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
            let f = render(&w, &mut p);
            find(&f, &Action::ToggleLog);
        }

        w.install.phase = Phase::Done;
        w.install.show_log = true;
        {
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
            let f = render(&w, &mut p);
            assert!(!f.hits.iter().any(|(_, a)| *a == Action::Restart), "Done+show_log must NOT register Restart");
            assert!(!f.hits.iter().any(|(_, a)| *a == Action::KeepLive), "Done+show_log must NOT register KeepLive");
            // Clicking anywhere inside the log area (including where Restart/Try Live normally sit!) returns Action::None
            assert_eq!(f.action_at((CX + CW / 2) as f32, 437.0), Some(&Action::None));
            assert_eq!(f.action_at((CX + 200) as f32, 437.0), Some(&Action::None));
            find(&f, &Action::ToggleLog);
        }

        // 6. Painter::wrap breaks long /tmp/... paths & CJK cleanly
        {
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
            let long_path = "/tmp/nfua-setup-root-abcdef0123456789/boot/efi/EFI/nfua/grubx64.efi";
            let wrapped = p.wrap(long_path, 12.0, false, 160.0);
            assert!(wrapped.len() >= 3 && wrapped.concat() == long_path);
            let cjk = "パーティションのサイズ変更中は電源を切らないでください";
            let wrapped_cjk = p.wrap(cjk, 12.0, false, 120.0);
            assert!(wrapped_cjk.len() >= 2 && wrapped_cjk.concat() == cjk);
        }
    }

    #[test]
    fn i18n_review_step_and_norwegian_pack_sanity() {
        let mut w = demo();
        for (loc, not_continue) in [("en", "Continue"), ("uk", "Продовжити"), ("de", "Weiter"), ("fr", "Continuer")] {
            w.set_locale(loc);
            let st = step_title(&w, STEP_REVIEW);
            assert_ne!(st, not_continue, "STEP_REVIEW title in {loc} must not be Continue");
            assert!(!st.trim().is_empty());
        }
        // Verify new static installer phrases translate cleanly in Ukrainian and German
        for key in [
            "Weak",
            "Fair",
            "Strong",
            "Very Strong",
            "Preparing",
            "Partitioning",
            "Formatting",
            "Mounting",
            "Checking EFI partition",
            "Creating user account",
            "Removing live session",
            "Applying hardware defaults",
            "Installing boot loader",
            "Finishing",
            "Format partition",
            "Balanced split",
            "Scanning disks…",
            "Use Latin letters a–z",
        ] {
            for loc in ["uk", "de"] {
                let tr = nfua_common_rs::i18n::tr_dyn_locale(loc, key);
                assert_ne!(tr.as_ref(), key, "missing {loc} translation for {key:?}");
            }
        }
        // Verify Norwegian ("no") resolves `nb.nfualang` via packs.rs alias
        let dir = std::env::temp_dir().join(format!("nfua-setup-nb-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let raw = nfua_common_rs::i18n::packs::encode_raw_pack(&[
            ("Review & Confirm", "Se over og bekreft"),
            ("Format partition", "Formater partisjon"),
        ]);
        std::fs::write(dir.join("nb.nfualang"), &raw).unwrap();
        let prev = std::env::var_os("NFUA_LOCALE_PACKS_DIR");
        unsafe {
            std::env::set_var("NFUA_LOCALE_PACKS_DIR", &dir);
        }
        nfua_common_rs::i18n::packs::clear_missing_pack_cache();
        assert!(nfua_common_rs::i18n::packs::has_external_pack("no"), "no must find nb.nfualang");
        assert_eq!(nfua_common_rs::i18n::tr_locale("no", "Review & Confirm"), "Se over og bekreft");
        assert_eq!(nfua_common_rs::i18n::tr_locale("no", "Format partition"), "Formater partisjon");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("NFUA_LOCALE_PACKS_DIR", v),
                None => std::env::remove_var("NFUA_LOCALE_PACKS_DIR"),
            }
        }
        nfua_common_rs::i18n::packs::clear_missing_pack_cache();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ux_bundle_cancel_gap_copy_log_and_fullname_error() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut w = demo();
        let mut surf = ShmSurface::new_offscreen(WIN_W as u32, WIN_H as u32);

        // Steps 2-5: Cancel sits >= 24 lpx right of Back and uses Action::Cancel
        for step in [STEP_REGION, STEP_DISK, STEP_ACCOUNT, STEP_REVIEW] {
            w.step = step;
            w.reached = STEP_REVIEW;
            w.confirm_cancel = false;
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
            let f = render(&w, &mut p);
            let back = find(&f, &Action::Back);
            let cancel = find(&f, &Action::Cancel);
            assert!(cancel.x - (back.x + back.w) >= 24, "step={step}: cancel too close to back");
        }

        // FullName invalid keeps red border (danger color on the input border pixel)
        w.step = STEP_ACCOUNT;
        w.edit(Field::FullName, |t| t.set("Bad:Name"));
        w.focus = Some(Field::Password);
        w.caps_lock = true;
        {
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: false, pointer: None, pressed: None, clip_y: None };
            let f = render(&w, &mut p);
            let fn_r = find(&f, &Action::Focus(Field::FullName));
            let o = ((fn_r.y as u32 * surf.width() + (fn_r.x + 20) as u32) * 4) as usize;
            let b = &surf.pixels()[o..o + 3];
            assert_eq!((b[2], b[1], b[0]), Palette::new(false).danger, "FullName error must render red border");
        }

        // Failed view and Done+show_log both render CopyLog
        w.step = STEP_INSTALL;
        w.install.log = vec!["line 1".into(), "line 2".into()];
        w.install.phase = Phase::Failed { stage: "Preparing".into(), error: "boom".into() };
        {
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
            let f = render(&w, &mut p);
            find(&f, &Action::CopyLog);
        }
        w.install.phase = Phase::Done;
        w.install.show_log = true;
        {
            let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
            let f = render(&w, &mut p);
            find(&f, &Action::CopyLog);
        }
    }

    #[test]
    fn click_x_maps_to_char_index_normal_ukrainian_and_masked() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let scale = 2.0;
        let font_size = 13.5;

        // Plain mixed ASCII + Ukrainian text
        let sample = "Привіт W";
        assert_eq!(click_x_to_char_idx(&mut text, sample, false, 0, -4.0, font_size, scale), 0);
        assert_eq!(click_x_to_char_idx(&mut text, sample, false, 0, 0.0, font_size, scale), 0);
        let total_chars = sample.chars().count();
        for ci in 0..=total_chars {
            let byte = sample.char_indices().nth(ci).map_or(sample.len(), |(b, _)| b);
            let x_lpx = text.measure_width(&sample[..byte], font_size, scale, FontRole::UiRegular) as f32 / scale;
            assert_eq!(
                click_x_to_char_idx(&mut text, sample, false, 0, x_lpx, font_size, scale),
                ci,
                "boundary ci={ci} at x={x_lpx}"
            );
        }
        assert_eq!(click_x_to_char_idx(&mut text, sample, false, 0, 9999.0, font_size, scale), total_chars);

        // Masked password field (narrow 'i' vs wide 'W' all render as equal-width bullets '•')
        let secret = "iWiWiW";
        let bullets = "•".repeat(secret.chars().count());
        for ci in 0..=secret.len() {
            let byte = bullets.char_indices().nth(ci).map_or(bullets.len(), |(b, _)| b);
            let x_lpx = text.measure_width(&bullets[..byte], font_size, scale, FontRole::UiRegular) as f32 / scale;
            assert_eq!(
                click_x_to_char_idx(&mut text, secret, true, 0, x_lpx, font_size, scale),
                ci,
                "masked boundary ci={ci} at x={x_lpx}"
            );
        }

        // Frame records InputGeom for every rendered input on Account step
        let mut w = demo();
        w.step = STEP_ACCOUNT;
        w.focus = Some(Field::Password);
        w.field_mut(Field::Password).set("Pass1234!");
        let mut surf = ShmSurface::new_offscreen(WIN_W as u32, WIN_H as u32);
        let mut p = Painter { surf: &mut surf, text: &mut text, s: 1.0, pal: Palette::new(false), modern: true, pointer: None, pressed: None, clip_y: None };
        let f = render(&w, &mut p);
        let pg = f.input_geom(Field::Password).expect("Password InputGeom recorded");
        assert!(pg.masked, "Password should be masked by default");
        let fn_g = f.input_geom(Field::FullName).expect("FullName InputGeom recorded");
        assert!(!fn_g.masked);
    }

    #[test]
    fn installer_scrollbars_support_thumb_drag_and_track_jump() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut surf = ShmSurface::new_offscreen(WIN_W as u32, WIN_H as u32);
        let mut render_f = |w: &Wizard| -> Frame {
            let mut p = Painter {
                surf: &mut surf,
                text: &mut text,
                s: 1.0,
                pal: Palette::new(false),
                modern: true,
                pointer: None,
                pressed: None,
                clip_y: None,
            };
            render(w, &mut p)
        };

        // 1. Language list scrollbar (step 0)
        let mut w = demo();
        w.step = STEP_WELCOME;
        let f = render_f(&w);
        let lang_g = f.scrollbars.iter().find(|g| g.target == Scroll::Lang).copied().expect("Lang scrollbar");
        let (g, grab, jumped) = f.scrollbar_press(lang_g.sb.track_x as f32 + 1.0, lang_g.sb.thumb_y as f32 + 2.0).expect("Lang thumb press");
        assert_eq!(g.target, Scroll::Lang);
        assert_eq!(jumped, None);
        assert_eq!(g.drag_to_scroll((lang_g.sb.track_y + lang_g.sb.track_h + 50) as f32, grab), lang_g.sb.max_scroll as usize);
        let (_, _, jumped2) = f.scrollbar_press(lang_g.sb.hit_x as f32 + 1.0, (lang_g.sb.track_y + lang_g.sb.track_h - 2) as f32).expect("Lang track press");
        assert!(jumped2.unwrap() > 0);

        // 2. Timezone list + Dropdown scrollbars (step 1)
        w.step = STEP_REGION;
        w.dropdown = Some(Dropdown::KbMain);
        let f = render_f(&w);
        assert!(f.scrollbars.iter().any(|g| g.target == Scroll::Tz), "Tz scrollbar");
        let dd_g = f.scrollbars.iter().find(|g| g.target == Scroll::Dropdown).copied().expect("Dropdown scrollbar");
        let (g, grab, _) = f.scrollbar_press(dd_g.sb.track_x as f32 + 1.0, dd_g.sb.thumb_y as f32 + 2.0).expect("Dropdown thumb press");
        assert_eq!(g.target, Scroll::Dropdown);
        assert_eq!(g.drag_to_scroll((dd_g.sb.track_y + dd_g.sb.track_h) as f32, grab), dd_g.sb.max_scroll as usize);

        // 3. Log scrollbar is inverted (drag to top = oldest = max_scroll, bottom = newest = 0)
        w.dropdown = None;
        w.step = STEP_INSTALL;
        w.install.phase = Phase::Running;
        w.install.show_log = true;
        w.install.log = (0..60).map(|i| format!("step log line {i}")).collect();
        let f = render_f(&w);
        let log_g = f.scrollbars.iter().find(|g| g.target == Scroll::Log).copied().expect("Log scrollbar");
        assert!(log_g.inverted);
        let (_, grab, _) = f.scrollbar_press(log_g.sb.track_x as f32 + 1.0, log_g.sb.thumb_y as f32 + 2.0).expect("Log thumb press");
        assert_eq!(log_g.drag_to_scroll(log_g.sb.track_y as f32 - 50.0, grab), log_g.sb.max_scroll as usize);
        assert_eq!(log_g.drag_to_scroll((log_g.sb.track_y + log_g.sb.track_h + 50) as f32, grab), 0);
    }
}
