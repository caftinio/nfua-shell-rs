//! App Guard views of the Advanced window: the shared sharp table, the status strip, and Live
//! Connections. Every cell and border is snapped from logical edges (`x0 = round(lx*s)`,
//! `x1 = round((lx+lw)*s)`), so neighbouring cells share edges without seams at 125/150/175 %.
//! Corners are 90° everywhere.

use nfua_common_rs::modern_ui::mix_rgb;
use nfua_common_rs::scrollbar::{HScrollbar, VScrollbar};
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::icons::FirewallIcons;
use crate::live::{bytes_text, LiveFilter, LiveLine, LiveState};
use crate::theme::{px, Palette, Rgb};
use crate::ui_adv::{AdvCursor, AdvDrag, AdvHit, AdvView};
use crate::{tr_tpl, tr_tpl_in};
use crate::ui_draw::{
    draw_hscrollbar, draw_search_box_clipped, draw_sort_triangle_clipped,
    draw_text_elided_cy_clipped, draw_triangle_clipped, draw_vscrollbar_clipped,
    fill_rect_clipped, snap_rect, PixelTarget, UiRect,
};

/// Which App Guard view a hit belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardTable {
    Live,
    Apps,
    Blocked,
}

/// Clicks inside the App Guard views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardHit {
    Sort(GuardTable, usize),
    Row(GuardTable, String),
    /// One-click verdict: (program, "allow" | "block" | "default").
    Verdict(String, String),
    Expand(String),
    Filter(LiveFilter),
    HideLoopback,
    Group,
    Pause,
    Search,
    Undo,
    Confirm(u64),
    Toolbar(String),
}

/// Sort and selection of the three views.
#[derive(Debug, Clone)]
pub struct GuardView {
    pub live_sort: (usize, bool),
    pub apps_sort: (usize, bool),
    pub blocked_sort: (usize, bool),
    pub selected_live: Option<String>,
    pub selected_rule: Option<String>,
    pub selected_event: Option<String>,
    pub search_focused: bool,
}

impl Default for GuardView {
    fn default() -> Self {
        Self {
            live_sort: (0, true),
            apps_sort: (0, true),
            blocked_sort: (0, false),
            selected_live: None,
            selected_rule: None,
            selected_event: None,
            search_focused: false,
        }
    }
}

/// A column: key, English and Ukrainian header, logical width, right-aligned numbers.
pub type Col = (&'static str, &'static str, &'static str, i32, bool);

pub const LIVE_COLUMNS: &[Col] = &[
    ("process", "Process", "Процес", 200, false),
    // Second, so the one-click switch of an app row is on screen without scrolling.
    ("verdict", "Verdict", "Рішення", 190, false),
    ("pid", "PID", "PID", 64, true),
    ("user", "User", "Користувач", 90, false),
    ("proto", "Protocol", "Протокол", 88, false),
    ("local", "Local address", "Локальна адреса", 150, false),
    ("remote", "Remote address", "Віддалена адреса", 180, false),
    ("host", "Remote host", "Віддалений вузол", 220, false),
    ("port", "Port", "Порт", 64, true),
    ("state", "State", "Стан", 96, false),
    ("sent", "Sent", "Надіслано", 84, true),
    ("recv", "Received", "Отримано", 84, true),
    ("up", "\u{2191}/s", "\u{2191}/с", 76, true),
    ("down", "\u{2193}/s", "\u{2193}/с", 76, true),
    ("path", "Path", "Шлях", 280, false),
];

/// One cell.
#[derive(Debug, Clone, Default)]
pub struct Cell {
    pub text: String,
    pub color: Option<Rgb>,
    /// An 8×8 verdict square before the text.
    pub square: Option<Rgb>,
    pub bold: bool,
    /// Expand chevron (grouped rows): `Some(expanded)`.
    pub chevron: Option<bool>,
    pub indent: i32,
}

impl Cell {
    pub fn t(s: impl Into<String>) -> Self {
        Cell { text: s.into(), ..Cell::default() }
    }
    pub fn c(s: impl Into<String>, color: Rgb) -> Self {
        Cell { text: s.into(), color: Some(color), ..Cell::default() }
    }
}

pub struct Row {
    pub key: String,
    pub cells: Vec<Cell>,
    pub selected: bool,
    /// One-click Allow/Block switch for this program (drawn over the switch column).
    pub switch: Option<(String, String)>,
}

/// Header text in the current language.
pub fn col_title(c: &Col) -> &'static str {
    col_title_in(nfua_common_rs::i18n::current_locale(), c)
}

/// Header text in `lang`.
pub fn col_title_in(lang: &str, c: &Col) -> &'static str {
    tr_tpl_in(lang, c.1, c.2)
}

/// Green allow, red block, grey default, amber blocked by nftables.
pub fn verdict_color(v: &str, pal: &Palette) -> Rgb {
    match v {
        "allow" => pal.tok.success,
        "block" => pal.tok.danger,
        "rules" => pal.tok.accent,
        "nft" => pal.tok.warning,
        _ => pal.tok.muted,
    }
}

pub fn verdict_text(v: &str) -> &'static str {
    verdict_text_in(nfua_common_rs::i18n::current_locale(), v)
}

/// Every verdict key a cell can show.
pub const VERDICTS: [&str; 5] = ["allow", "block", "rules", "nft", "default"];

pub fn verdict_text_in(lang: &str, v: &str) -> &'static str {
    match v {
        "allow" => tr_tpl_in(lang, "Allowed", "Дозволено"),
        "block" => tr_tpl_in(lang, "Blocked", "Заблоковано"),
        "rules" => tr_tpl_in(lang, "Host rules", "Правила вузлів"),
        "nft" => tr_tpl_in(lang, "Blocked by firewall", "Заблоковано брандмауером"),
        _ => tr_tpl_in(lang, "Default", "Типово"),
    }
}

/// Socket states the helper reports (TCP states, and Connected / Unconnected for UDP).
pub const STATE_NAMES: &[(&str, &str)] = &[
    ("Established", "Установлено"),
    ("Syn sent", "Надіслано SYN"),
    ("Syn received", "Отримано SYN"),
    ("Fin wait 1", "Очікування Fin 1"),
    ("Fin wait 2", "Очікування Fin 2"),
    ("Time wait", "Час очікування"),
    ("Closed", "Закрито"),
    ("Close wait", "Очікування закриття"),
    ("Last ack", "Останній ack"),
    ("Listening", "Прослуховування"),
    ("Closing", "Закриття"),
    ("New syn received", "Отримано новий SYN"),
    ("Unknown", "Невідомо"),
    ("Connected", "Підключено"),
    ("Unconnected", "Не підключено"),
];

/// A socket state in the current language; a state this list does not know stays as it came.
pub fn state_text(state: &str) -> String {
    state_text_in(nfua_common_rs::i18n::current_locale(), state)
}

pub fn state_text_in(lang: &str, state: &str) -> String {
    STATE_NAMES
        .iter()
        .find(|(en, _)| *en == state)
        .map_or_else(|| state.to_string(), |(en, uk)| tr_tpl_in(lang, en, uk).to_string())
}

/// Labels of the Allow | Block switch.
pub fn switch_labels_in(lang: &str) -> [(&'static str, &'static str); 2] {
    [("allow", tr_tpl_in(lang, "Allow", "Дозволити")), ("block", tr_tpl_in(lang, "Block", "Блокувати"))]
}

/// Measures text in physical px: `(text, logical pt, role)`.
pub type Measure<'a> = dyn FnMut(&str, f32, FontRole) -> i32 + 'a;

/// Physical width a cell needs for the widest of `words` (11.5 pt): 8 px padding on both sides
/// and, with `square`, the 8 px verdict square and its 6 px gap. Mirrors the row drawing code.
pub fn words_need(words: &[&str], square: bool, scale: f32, m: &mut Measure<'_>) -> i32 {
    let Some(widest) = words.iter().map(|w| m(w, 11.5, FontRole::UiRegular)).max() else {
        return 0;
    };
    let sq = if square { px(8, scale).max(4) + px(6, scale) } else { 0 };
    widest + px(8, scale) * 2 + sq
}

/// Physical width of the Allow | Block switch drawn at `x + 6` px, with 6 px after it.
pub fn switch_need(lang: &str, scale: f32, m: &mut Measure<'_>) -> i32 {
    let bt = px(1, scale).max(1);
    let segs: i32 = switch_labels_in(lang).iter().map(|(_, l)| m(l, 10.5, FontRole::UiBold) + px(14, scale)).sum();
    px(6, scale) * 2 + segs - bt
}

/// Column of the socket state.
pub const STATE_COL: usize = 9;

/// Least physical width of each Live column, from the words its cells can hold in `lang`.
pub fn live_cell_needs(lang: &str, scale: f32, m: &mut Measure<'_>) -> Vec<i32> {
    let mut out = vec![0; LIVE_COLUMNS.len()];
    let verdicts: Vec<&str> = VERDICTS.iter().map(|v| verdict_text_in(lang, v)).collect();
    out[VERDICT_COL] = words_need(&verdicts, true, scale, m).max(switch_need(lang, scale, m));
    let states: Vec<String> = STATE_NAMES.iter().map(|(en, _)| state_text_in(lang, en)).collect();
    let states: Vec<&str> = states.iter().map(String::as_str).collect();
    out[STATE_COL] = words_need(&states, false, scale, m);
    out
}

/// Room a header needs beside its text (logical px): padding on both sides, the sort triangle
/// and a little headroom for the wider language.
pub const HEADER_ROOM: i32 = 8 * 2 + 10 + 6;

/// Physical column edges: the snapped logical widths, each widened where its header (`title`,
/// measured by `measure` in physical px) or the words its cells can hold (`cell_needs`,
/// physical px, missing = none) would not fit. Integer sums, so neighbouring cells share one
/// edge at every scale.
pub fn fit_edges(
    cols: &[Col],
    scale: f32,
    title: impl Fn(&Col) -> &'static str,
    mut measure: impl FnMut(&str) -> i32,
    cell_needs: &[i32],
) -> Vec<i32> {
    let widths: Vec<i32> = cols.iter().map(|c| c.3).collect();
    let snapped = snapped_edges(&widths, scale);
    let mut out = Vec::with_capacity(cols.len() + 1);
    let mut acc = 0;
    out.push(0);
    for (i, c) in cols.iter().enumerate() {
        let base = snapped[i + 1] - snapped[i];
        let need = measure(title(c)) + px(HEADER_ROOM, scale);
        acc += base.max(need).max(cell_needs.get(i).copied().unwrap_or(0));
        out.push(acc);
    }
    out
}

/// Logical column edges → physical, snapped once so cells share edges.
pub fn snapped_edges(widths: &[i32], scale: f32) -> Vec<i32> {
    let mut out = Vec::with_capacity(widths.len() + 1);
    let mut acc = 0i32;
    out.push(0);
    for w in widths {
        acc += *w;
        out.push((acc as f32 * scale).round() as i32);
    }
    out
}

impl AdvView {
    /// Status strip: "App rules: On · 8 hooks · generation 41", or red when not enforced.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_guard_status<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        live: &LiveState,
        rect: UiRect,
        scale: f32,
        pal: &Palette,
    ) {
        let st = &live.status;
        let line_t = px(1, scale).max(1);
        let (bg, fg, msg) = if let Some(e) = &live.error {
            (mix_rgb(pal.tok.card, pal.tok.danger, 0.18), pal.tok.danger, format!("{} \u{2014} {e}", tr_tpl("App rules not enforced", "Правила програм не діють")))
        } else if st.not_enforced() {
            (
                mix_rgb(pal.tok.card, pal.tok.danger, 0.18),
                pal.tok.danger,
                format!("{} \u{2014} {}", tr_tpl("App rules not enforced", "Правила програм не діють"), st.error),
            )
        } else if !st.enabled || !st.firewall_enabled {
            (pal.tok.card2, pal.tok.muted, tr_tpl("App rules: Off", "Правила програм: вимкнено").to_string())
        } else {
            let mode = if st.mode == "deny" {
                tr_tpl("deny by default", "типово заборонено")
            } else {
                tr_tpl("allow by default", "типово дозволено")
            };
            (
                mix_rgb(pal.tok.card, pal.tok.success, 0.12),
                pal.tok.text,
                format!(
                    "{} \u{00b7} {} {} \u{00b7} {} {} \u{00b7} {mode}",
                    tr_tpl("App rules: On", "Правила програм: увімкнено"),
                    st.hooks.len(),
                    tr_tpl("hooks", "точок"),
                    tr_tpl("generation", "покоління"),
                    st.generation
                ),
            )
        };
        fill_rect_clipped(surf, rect, rect, bg);
        fill_rect_clipped(surf, UiRect::new(rect.x, rect.bottom() - line_t, rect.w, line_t), rect, pal.tok.border);
        // An 8×8 logical square, edges snapped (`round`, never truncation).
        let sq = snap_rect(12, 0, 8, 8, scale);
        let sqr = UiRect::new(rect.x + sq.x, rect.y + (rect.h - sq.h) / 2, sq.w, sq.h);
        fill_rect_clipped(surf, sqr, rect, if fg == pal.tok.text { pal.tok.success } else { fg });
        let tx = sqr.right() + px(8, scale);
        draw_text_elided_cy_clipped(surf, text, tx, rect.y, rect.h, (rect.right() - tx - px(10, scale)).max(0), rect, &msg, 11.5, scale, FontRole::UiRegular, fg);
    }

    /// Undo / confirm bar under the status strip; returns its height (0 when hidden).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_guard_bars<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        live: &LiveState,
        x: i32,
        y: i32,
        w: i32,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        let bh = px(30, scale);
        let mut cy = y;
        if let Some(p) = &live.status.pending {
            let r = UiRect::new(x, cy, w, bh);
            fill_rect_clipped(surf, r, r, mix_rgb(pal.tok.card, pal.tok.warning, 0.30));
            let left = p.deadline.saturating_sub(now_unix());
            let msg = format!("{} {left} s", tr_tpl("Keep these changes?", "Зберегти ці зміни?"));
            draw_text_elided_cy_clipped(surf, text, x + px(12, scale), cy, bh, w / 2, r, &msg, 11.5, scale, FontRole::UiBold, pal.tok.text);
            let lbl = tr_tpl("Keep", "Зберегти");
            let bw = text.measure_width(lbl, 11.5, scale, FontRole::UiBold) + px(24, scale);
            let br = UiRect::new(x + w - bw - px(10, scale), cy + px(4, scale), bw, bh - px(8, scale));
            fill_rect_clipped(surf, br, r, pal.tok.accent);
            draw_text_elided_cy_clipped(surf, text, br.x + px(12, scale), br.y, br.h, br.w, br, lbl, 11.5, scale, FontRole::UiBold, pal.tok.accent_ink);
            self.push_hit(br, r, AdvHit::Guard(GuardHit::Confirm(p.generation)), AdvCursor::Pointer);
            cy += bh;
        }
        if let Some((what, at)) = &live.undo_bar {
            if at.elapsed().as_secs() < 10 {
                let r = UiRect::new(x, cy, w, bh);
                fill_rect_clipped(surf, r, r, pal.tok.card2);
                draw_text_elided_cy_clipped(surf, text, x + px(12, scale), cy, bh, w * 2 / 3, r, what, 11.5, scale, FontRole::UiRegular, pal.tok.text);
                let lbl = tr_tpl("Undo", "Скасувати");
                let bw = text.measure_width(lbl, 11.5, scale, FontRole::UiBold) + px(24, scale);
                let br = UiRect::new(x + w - bw - px(10, scale), cy + px(4, scale), bw, bh - px(8, scale));
                fill_rect_clipped(surf, br, r, pal.tok.card);
                fill_rect_clipped(surf, UiRect::new(br.x, br.bottom() - px(1, scale).max(1), br.w, px(1, scale).max(1)), r, pal.tok.border_strong);
                draw_text_elided_cy_clipped(surf, text, br.x + px(12, scale), br.y, br.h, br.w, br, lbl, 11.5, scale, FontRole::UiBold, pal.tok.accent);
                self.push_hit(br, r, AdvHit::Guard(GuardHit::Undo), AdvCursor::Pointer);
                cy += bh;
            }
        }
        cy - y
    }

    /// A sharp pill toggle in a toolbar row; returns the x after it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn guard_pill<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        x: i32,
        y: i32,
        h: i32,
        clip: UiRect,
        label: &str,
        on: bool,
        hit: GuardHit,
        scale: f32,
        pal: &Palette,
    ) -> i32 {
        let w = pill_width(label, scale, &mut |t, pt, role| text.measure_width(t, pt, scale, role));
        let r = UiRect::new(x, y, w, h);
        let hov = r.intersect(clip).contains(self.hover_x, self.hover_y);
        let (bg, fg) = if on {
            (pal.tok.accent, pal.tok.accent_ink)
        } else if hov {
            (pal.tok.hover, pal.tok.text)
        } else {
            (pal.tok.card2, pal.tok.muted)
        };
        fill_rect_clipped(surf, r, clip, bg);
        let bt = px(1, scale).max(1);
        let bcol = if on { pal.tok.accent } else { pal.tok.border };
        fill_rect_clipped(surf, UiRect::new(r.x, r.y, r.w, bt), clip, bcol);
        fill_rect_clipped(surf, UiRect::new(r.x, r.bottom() - bt, r.w, bt), clip, bcol);
        fill_rect_clipped(surf, UiRect::new(r.x, r.y, bt, r.h), clip, bcol);
        fill_rect_clipped(surf, UiRect::new(r.right() - bt, r.y, bt, r.h), clip, bcol);
        draw_text_elided_cy_clipped(surf, text, r.x + px(10, scale), r.y, r.h, r.w - px(12, scale), clip, label, 11.0, scale, FontRole::UiRegular, fg);
        self.push_hit(r, clip, AdvHit::Guard(hit), AdvCursor::Pointer);
        x + w + px(6, scale)
    }

    /// The shared table: snapped columns, sortable headers, selection, switches, scrolling.
    /// Uses `scroll_y`/`scroll_x` of the view, so the wheel works as in the rule tables.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_guard_table<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        table: GuardTable,
        cols: &[Col],
        rows: &[Row],
        sort: (usize, bool),
        switch_col: Option<usize>,
        cell_needs: &[i32],
        rect: UiRect,
        scale: f32,
        pal: &Palette,
    ) {
        let line_t = px(1, scale).max(1);
        let hdr_h = px(28, scale);
        let row_h = px(26, scale);
        let sb_w = px(12, scale).max(8);
        fill_rect_clipped(surf, rect, rect, pal.tok.canvas);
        // A column is never narrower than its header or the fixed words of its cells.
        let edges = fit_edges(cols, scale, col_title, |t| text.measure_width(t, 11.0, scale, FontRole::UiBold), cell_needs);
        let content_w = *edges.last().unwrap_or(&0);
        let content_h = rows.len() as i32 * row_h;
        let body_w_no_v = rect.w.max(0);
        let body_h_no_h = (rect.h - hdr_h).max(0);
        let mut need_v = content_h > body_h_no_h;
        let mut need_h = content_w > if need_v { (body_w_no_v - sb_w).max(0) } else { body_w_no_v };
        if need_h && !need_v && content_h > (body_h_no_h - sb_w).max(0) {
            need_v = true;
        }
        if need_v && !need_h && content_w > (body_w_no_v - sb_w).max(0) {
            need_h = true;
        }
        let vsw = if need_v { sb_w } else { 0 };
        let hsh = if need_h { sb_w } else { 0 };
        let body = UiRect::new(
            rect.x,
            rect.y + hdr_h,
            (rect.w - vsw).max(0),
            (rect.h - hdr_h - hsh).max(0),
        );
        self.max_scroll_y = (content_h - body.h).max(0);
        self.max_scroll_x = (content_w - body.w).max(0);
        self.scroll_y = self.scroll_y.clamp(0, self.max_scroll_y);
        self.scroll_x = self.scroll_x.clamp(0, self.max_scroll_x);
        self.view_h = body.h;
        self.content_h = content_h;
        self.vscroll = None;
        self.vscroll_track = UiRect::default();
        self.vscroll_thumb = None;
        self.hscroll = None;
        self.hscroll_track = UiRect::default();
        self.hscroll_thumb = None;
        let ox = rect.x - self.scroll_x;

        // Header.
        let hdr = UiRect::new(rect.x, rect.y, body.w, hdr_h);
        fill_rect_clipped(surf, hdr, hdr, pal.tok.card2);
        fill_rect_clipped(surf, UiRect::new(hdr.x, hdr.bottom() - line_t, hdr.w, line_t), hdr, pal.tok.border);
        for (i, c) in cols.iter().enumerate() {
            let cell = UiRect::new(ox + edges[i], rect.y, edges[i + 1] - edges[i], hdr_h).intersect(hdr);
            if cell.is_empty() {
                continue;
            }
            let pad = px(8, scale);
            let tw = (edges[i + 1] - edges[i] - pad * 2 - px(10, scale)).max(0);
            let title = col_title(c);
            if c.4 {
                let mw = text.measure_width(title, 11.0, scale, FontRole::UiBold).min(tw);
                draw_text_elided_cy_clipped(surf, text, ox + edges[i + 1] - pad - mw, rect.y, hdr_h, tw, cell, title, 11.0, scale, FontRole::UiBold, pal.tok.text);
            } else {
                draw_text_elided_cy_clipped(surf, text, ox + edges[i] + pad, rect.y, hdr_h, tw, cell, title, 11.0, scale, FontRole::UiBold, pal.tok.text);
            }
            if sort.0 == i {
                let ts = px(7, scale).max(5);
                let tx = if c.4 {
                    ox + edges[i] + pad + ts / 2
                } else {
                    ox + edges[i + 1] - pad - ts / 2
                };
                draw_sort_triangle_clipped(surf, tx, rect.y + hdr_h / 2, cell, sort.1, ts, pal.tok.muted);
            }
            // Column divider (shared snapped edge).
            fill_rect_clipped(surf, UiRect::new(ox + edges[i + 1] - line_t, rect.y + px(6, scale), line_t, hdr_h - px(12, scale)), hdr, pal.tok.border);
            self.push_hit(cell, hdr, AdvHit::Guard(GuardHit::Sort(table, i)), AdvCursor::Pointer);
        }

        // Rows.
        let first = (self.scroll_y / row_h.max(1)) as usize;
        let mut y = body.y - (self.scroll_y % row_h.max(1));
        for row in rows.iter().skip(first) {
            if y >= body.bottom() {
                break;
            }
            let rr = UiRect::new(body.x, y, body.w, row_h).intersect(body);
            let hov = rr.contains(self.hover_x, self.hover_y);
            let bg = if row.selected {
                pal.tok.accent_soft
            } else if hov {
                pal.tok.hover
            } else {
                pal.tok.canvas
            };
            fill_rect_clipped(surf, rr, body, bg);
            fill_rect_clipped(surf, UiRect::new(body.x, y + row_h - line_t, body.w, line_t), body, pal.tok.border);
            self.push_hit(rr, body, AdvHit::Guard(GuardHit::Row(table, row.key.clone())), AdvCursor::Arrow);
            for (i, cell) in row.cells.iter().enumerate().take(cols.len()) {
                let cx0 = ox + edges[i];
                let cw = edges[i + 1] - edges[i];
                let clip = UiRect::new(cx0, y, cw, row_h).intersect(body);
                if clip.is_empty() {
                    continue;
                }
                let pad = px(8, scale) + px(cell.indent, scale);
                let mut tx = cx0 + pad;
                if let Some(exp) = cell.chevron {
                    let ts = px(8, scale).max(6);
                    draw_triangle_clipped(surf, tx + ts / 2, y + row_h / 2, clip, exp, ts, pal.tok.muted);
                    let hit = UiRect::new(tx - px(4, scale), y, ts + px(8, scale), row_h);
                    self.push_hit(hit, clip, AdvHit::Guard(GuardHit::Expand(row.key.clone())), AdvCursor::Pointer);
                    tx += ts + px(6, scale);
                }
                if let Some(sq) = cell.square {
                    let s = px(8, scale).max(4);
                    fill_rect_clipped(surf, UiRect::new(tx, y + (row_h - s) / 2, s, s), clip, sq);
                    tx += s + px(6, scale);
                }
                let fg = cell.color.unwrap_or(pal.tok.text);
                let role = if cell.bold { FontRole::UiBold } else { FontRole::UiRegular };
                let max_w = (cx0 + cw - px(8, scale) - tx).max(0);
                if cols[i].4 {
                    let mw = text.measure_width(&cell.text, 11.5, scale, role).min(max_w);
                    draw_text_elided_cy_clipped(surf, text, cx0 + cw - px(8, scale) - mw, y, row_h, max_w, clip, &cell.text, 11.5, scale, role, fg);
                } else {
                    draw_text_elided_cy_clipped(surf, text, tx, y, row_h, max_w, clip, &cell.text, 11.5, scale, role, fg);
                }
            }
            if let (Some(col), Some((program, current))) = (switch_col, &row.switch) {
                let cx0 = ox + edges[col];
                let cw = edges[col + 1] - edges[col];
                let clip = UiRect::new(cx0, y, cw, row_h).intersect(body);
                self.draw_verdict_switch(surf, text, program, current, cx0 + px(6, scale), y + px(3, scale), row_h - px(6, scale), clip, scale, pal);
            }
            y += row_h;
        }
        if rows.is_empty() {
            let msg = tr_tpl("Nothing to show", "Немає чого показати");
            draw_text_elided_cy_clipped(surf, text, body.x + px(14, scale), body.y, px(40, scale), body.w, body, msg, 11.5, scale, FontRole::UiRegular, pal.tok.muted);
        }
        let min_hit = (14.0 * scale).round() as i32;
        if need_v {
            let track = UiRect::new(rect.right() - sb_w, body.y, sb_w, body.h);
            self.vscroll_track = track;
            let min_thumb = (track.w * 2).max(24).min(track.h);
            self.vscroll = VScrollbar::compute(
                track.x, track.y, track.w, track.h,
                body.h, content_h, self.scroll_y, min_thumb, min_hit,
            );
            let hov = self.vscroll.is_some_and(|s| s.hit_track(self.hover_x, self.hover_y))
                || matches!(self.drag, Some(AdvDrag::VScroll { .. }));
            self.vscroll_thumb = draw_vscrollbar_clipped(
                surf, track, rect, content_h, body.h, self.scroll_y, hov, pal,
            );
        }
        if need_h {
            let htrack = UiRect::new(body.x, body.bottom(), body.w, sb_w);
            self.hscroll_track = htrack;
            let min_thumb = (htrack.h * 2).max(24).min(htrack.w);
            self.hscroll = HScrollbar::compute(
                htrack.x, htrack.y, htrack.w, htrack.h,
                body.w, content_w, self.scroll_x, min_thumb, min_hit,
            );
            let hov = self.hscroll.is_some_and(|s| s.hit_track(self.hover_x, self.hover_y))
                || matches!(self.drag, Some(AdvDrag::HScroll { .. }));
            self.hscroll_thumb = draw_hscrollbar(
                surf, htrack, content_w, body.w, self.scroll_x, hov, pal,
            );
        }
        if need_v && need_h {
            let corner = UiRect::new(rect.right() - sb_w, body.bottom(), sb_w, sb_w);
            fill_rect_clipped(surf, corner, rect, pal.tok.card2);
        }
    }

    /// Allow | Block segmented switch with sharp segments.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_verdict_switch<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        program: &str,
        current: &str,
        x: i32,
        y: i32,
        h: i32,
        clip: UiRect,
        scale: f32,
        pal: &Palette,
    ) {
        let mut cx = x;
        for (v, lbl) in switch_labels_in(nfua_common_rs::i18n::current_locale()) {
            let w = text.measure_width(lbl, 10.5, scale, FontRole::UiBold) + px(14, scale);
            let r = UiRect::new(cx, y, w, h);
            let on = current == v;
            let col = verdict_color(v, pal);
            fill_rect_clipped(surf, r, clip, if on { col } else { pal.tok.card2 });
            let bt = px(1, scale).max(1);
            for e in [
                UiRect::new(r.x, r.y, r.w, bt),
                UiRect::new(r.x, r.bottom() - bt, r.w, bt),
                UiRect::new(r.x, r.y, bt, r.h),
                UiRect::new(r.right() - bt, r.y, bt, r.h),
            ] {
                fill_rect_clipped(surf, e, clip, if on { col } else { pal.tok.border });
            }
            let tw = text.measure_width(lbl, 10.5, scale, FontRole::UiBold);
            let tx = r.x + ((r.w - tw) / 2).max(px(4, scale));
            draw_text_elided_cy_clipped(surf, text, tx, r.y, r.h, (r.w - px(4, scale)).max(0), clip, lbl, 10.5, scale, FontRole::UiBold, if on { (255, 255, 255) } else { pal.tok.muted });
            // A second click on the active segment goes back to Default.
            let target = if on { "default" } else { v };
            self.push_hit(r, clip, AdvHit::Guard(GuardHit::Verdict(program.to_string(), target.to_string())), AdvCursor::Pointer);
            cx += w - bt;
        }
    }

    /// Live Connections: status, bars, toolbar (pause, group, filters, search) and the table.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_live<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        live: &LiveState,
        gate: Option<&str>,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        scale: f32,
        pal: &Palette,
    ) {
        let strip_h = px(28, scale);
        self.draw_guard_status(surf, text, live, UiRect::new(x, y, w, strip_h), scale, pal);
        let mut cy = y + strip_h;
        cy += self.draw_guard_bars(surf, text, live, x, cy, w, scale, pal);

        let lang = nfua_common_rs::i18n::current_locale();
        let pills = live_pills_in(lang, live);
        let labels: Vec<&str> = pills.iter().map(|p| p.0).collect();
        let lay = toolbar_layout(&labels, x, cy, w, scale, &mut |t, pt, role| text.measure_width(t, pt, scale, role));
        let tb = UiRect::new(x, cy, w, lay.h);
        fill_rect_clipped(surf, tb, tb, pal.tok.canvas);
        for ((label, on, hit), r) in pills.into_iter().zip(&lay.pills) {
            self.guard_pill(surf, text, r.x, r.y, r.h, tb, label, on, hit, scale, pal);
        }
        if let Some(sr) = lay.search {
            draw_search_box_clipped(surf, text, icons, sr, tb, &live.search, tr_tpl("Search", "Пошук"), self.guard.search_focused, self.hover_x, self.hover_y, scale, pal);
            self.push_hit(sr, tb, AdvHit::Guard(GuardHit::Search), AdvCursor::Text);
        }
        cy += lay.h;

        let lines = live.lines(self.guard.live_sort.0, self.guard.live_sort.1);
        let rows: Vec<Row> = lines.iter().map(|l| live_row(live, l, &self.guard, gate.is_none(), pal)).collect();
        let table = UiRect::new(x, cy, w, (y + h - cy).max(0));
        let needs = live_cell_needs(lang, scale, &mut |t, pt, role| text.measure_width(t, pt, scale, role));
        self.draw_guard_table(surf, text, GuardTable::Live, LIVE_COLUMNS, &rows, self.guard.live_sort, Some(VERDICT_COL), &needs, table, scale, pal);
    }
}

/// Width of a toolbar pill: its label (11 pt) and 10 px on both sides.
pub fn pill_width(label: &str, scale: f32, m: &mut Measure<'_>) -> i32 {
    m(label, 11.0, FontRole::UiRegular) + px(20, scale)
}

/// The Live toolbar pills in `lang`: label, pressed, what a click does. After the second one
/// (Group by app) the filters start, with a wider gap.
pub fn live_pills_in(lang: &str, live: &LiveState) -> Vec<(&'static str, bool, GuardHit)> {
    let pause = if live.paused { tr_tpl_in(lang, "Resume", "Продовжити") } else { tr_tpl_in(lang, "Pause", "Пауза") };
    let mut out = vec![
        (pause, live.paused, GuardHit::Pause),
        (tr_tpl_in(lang, "Group by app", "Групувати за програмою"), live.group_by_app, GuardHit::Group),
    ];
    for (f, en, uk) in [
        (LiveFilter::All, "All", "Усі"),
        (LiveFilter::Allowed, "Allowed", "Дозволені"),
        (LiveFilter::Blocked, "Blocked", "Заблоковані"),
        (LiveFilter::Tcp, "TCP", "TCP"),
        (LiveFilter::Udp, "UDP", "UDP"),
        (LiveFilter::Mine, "This user", "Цей користувач"),
    ] {
        out.push((tr_tpl_in(lang, en, uk), live.filter == f, GuardHit::Filter(f)));
    }
    out.push((tr_tpl_in(lang, "Hide loopback", "Сховати loopback"), live.hide_loopback, GuardHit::HideLoopback));
    out
}

/// Where the Live toolbar puts its pills and the search box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolbarLayout {
    pub pills: Vec<UiRect>,
    pub search: Option<UiRect>,
    /// Height of the whole toolbar.
    pub h: i32,
}

/// Lay the pills out left to right and start a new row where the next one would not fit, so
/// a longer language never pushes a pill out of the pane. The search box (up to 200 px) goes
/// at the right end of the last row, or on a row of its own when less than 120 px is left.
pub fn toolbar_layout(labels: &[&str], x: i32, y: i32, w: i32, scale: f32, m: &mut Measure<'_>) -> ToolbarLayout {
    let ph = px(24, scale);
    let margin_y = px(7, scale);
    let row_gap = px(6, scale);
    let left = x + px(10, scale);
    let right = x + w - px(10, scale);
    let mut row = 0;
    let mut cx = left;
    let row_y = |row: i32| y + margin_y + row * (ph + row_gap);
    let mut pills = Vec::with_capacity(labels.len());
    for (i, l) in labels.iter().enumerate() {
        let pw = pill_width(l, scale, m);
        // The filters start a little apart from Pause and Group by app.
        if i == 2 {
            cx += px(6, scale);
        }
        if cx + pw > right && cx > left {
            row += 1;
            cx = left;
        }
        pills.push(UiRect::new(cx, row_y(row), pw, ph));
        cx += pw + px(6, scale);
    }
    let full = px(200, scale).min((right - left).max(0));
    let mut search = None;
    if full > px(80, scale) {
        let room = right - cx;
        if room < px(120, scale) && !pills.is_empty() {
            row += 1;
        }
        let sw = if room >= px(120, scale) { full.min(room) } else { full };
        search = Some(UiRect::new(right - sw, row_y(row), sw, ph));
    }
    ToolbarLayout { pills, search, h: margin_y * 2 + (row + 1) * ph + row * row_gap }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The key of an app row in grouped mode.
pub fn app_key(path: &str) -> String {
    format!("app:{path}")
}

/// The verdict column carries the one-click switch on app rows.
pub const VERDICT_COL: usize = 1;

fn live_row(live: &LiveState, line: &LiveLine, gv: &GuardView, can_edit: bool, pal: &Palette) -> Row {
    match line {
        LiveLine::App(a) => {
            let mut name = Cell::t(format!("{} ({})", a.name, a.count));
            name.bold = true;
            name.chevron = Some(a.expanded);
            name.square = Some(verdict_color(&a.verdict, pal));
            let mut cells = vec![name];
            cells.extend((1..LIVE_COLUMNS.len()).map(|_| Cell::default()));
            cells[10] = Cell::t(bytes_text(Some(a.sent)));
            cells[11] = Cell::t(bytes_text(Some(a.recv)));
            cells[12] = Cell::t(bytes_text(Some(a.up)));
            cells[13] = Cell::t(bytes_text(Some(a.down)));
            let switch = (can_edit && !a.path.is_empty()).then(|| (a.path.clone(), live.verdict_of(&a.path).to_string()));
            if switch.is_none() {
                cells[VERDICT_COL] = Cell { square: Some(verdict_color(&a.verdict, pal)), ..Cell::t(verdict_text(&a.verdict)) };
            }
            cells[14] = path_cell(&a.path, a.deleted, a.replaced, pal);
            let key = app_key(&a.path);
            Row { selected: gv.selected_live.as_deref() == Some(key.as_str()), key, cells, switch }
        }
        LiveLine::Conn(k) => {
            let Some(c) = live.conns.get(k) else {
                return Row { key: k.clone(), cells: Vec::new(), selected: false, switch: None };
            };
            let host = live.hosts.get(&c.remote).cloned().unwrap_or_default();
            let indent = if live.group_by_app { 22 } else { 0 };
            let cells = vec![
                Cell { indent, ..Cell::t(c.display()) },
                Cell { square: Some(verdict_color(&c.verdict, pal)), ..Cell::t(verdict_text(&c.verdict)) },
                Cell::t(c.pid.to_string()),
                Cell::t(LiveState::user_name(c.uid)),
                Cell::t(c.proto.clone()),
                Cell::t(format!("{}:{}", bracket(&c.local), c.lport)),
                Cell::t(c.remote.clone()),
                Cell::c(host, pal.tok.muted),
                Cell::t(c.rport.to_string()),
                Cell::t(state_text(&c.state)),
                Cell::t(bytes_text(c.sent)),
                Cell::t(bytes_text(c.recv)),
                Cell::t(bytes_text(c.up_rate)),
                Cell::t(bytes_text(c.down_rate)),
                path_cell(&c.path, c.deleted, c.replaced, pal),
            ];
            Row { selected: gv.selected_live.as_deref() == Some(k.as_str()), key: k.clone(), cells, switch: None }
        }
    }
}

fn bracket(a: &str) -> String {
    if a.contains(':') {
        format!("[{a}]")
    } else {
        a.to_string()
    }
}

/// A path; red "(deleted)" or amber "(changed on disk)".
pub fn path_cell(path: &str, deleted: bool, replaced: bool, pal: &Palette) -> Cell {
    if deleted {
        Cell::c(format!("{path} {}", tr_tpl("(deleted)", "(видалено)")), pal.tok.danger)
    } else if replaced {
        Cell::c(format!("{path} {}", tr_tpl("(changed on disk)", "(змінено на диску)")), pal.tok.warning)
    } else {
        Cell::c(path.to_string(), pal.tok.muted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapped_edges_share_boundaries_at_every_scale() {
        let w: Vec<i32> = LIVE_COLUMNS.iter().map(|c| c.3).collect();
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let e = snapped_edges(&w, s);
            assert_eq!(e[0], 0);
            let total: i32 = w.iter().sum();
            assert_eq!(*e.last().unwrap(), (total as f32 * s).round() as i32, "scale {s}");
            for pair in e.windows(2) {
                assert!(pair[1] > pair[0], "no zero-width column at {s}");
            }
        }
    }

    const SCALES: [f32; 5] = [1.0, 1.25, 1.5, 1.75, 2.0];
    const LANGS: [&str; 2] = ["en", "uk"];

    fn engine() -> Option<TextEngine> {
        let mut t = TextEngine::new(None)?;
        t.set_mode(nfua_common_rs::text::TextMode::HardPixel);
        Some(t)
    }

    /// Every table with the words its cells can hold, per language.
    #[allow(clippy::type_complexity)]
    fn tables() -> Vec<(&'static str, &'static [Col], fn(&str, f32, &mut Measure<'_>) -> Vec<i32>, Vec<(usize, bool, fn(&str) -> Vec<String>)>, Option<usize>)> {
        use crate::ui_apps_guard as ag;
        use crate::ui_blocked as bl;
        vec![
            (
                "live",
                LIVE_COLUMNS,
                live_cell_needs,
                vec![
                    (VERDICT_COL, true, |l| VERDICTS.iter().map(|v| verdict_text_in(l, v).to_string()).collect()),
                    (STATE_COL, false, |l| STATE_NAMES.iter().map(|(e, _)| state_text_in(l, e)).collect()),
                ],
                Some(VERDICT_COL),
            ),
            (
                "apps",
                ag::APPS_COLUMNS,
                ag::apps_cell_needs,
                vec![(ag::IDENTITY_COL, true, |l| ["ok", "replaced", "missing", "deleted"].iter().map(|h| ag::health_text_in(l, h).to_string()).collect())],
                Some(ag::SWITCH_COL),
            ),
            (
                "blocked",
                bl::BLOCKED_COLUMNS,
                bl::blocked_cell_needs,
                vec![
                    (bl::HOOK_COL, false, |l| ["create", "connect", "send"].iter().map(|h| bl::hook_text_in(l, h).to_string()).collect()),
                    (bl::REASON_COL, false, |l| ["app", "rule", "default", "mptcp", "raw"].iter().map(|r| bl::reason_text_in(l, r).to_string()).collect()),
                ],
                None,
            ),
        ]
    }

    #[test]
    fn headers_and_cell_words_fit_in_both_languages_at_every_scale() {
        let Some(mut text) = engine() else {
            return;
        };
        for (name, cols, needs_of, words, switch_col) in tables() {
            for lang in LANGS {
                for scale in SCALES {
                    let mut m = |t: &str, pt: f32, role: FontRole| text.measure_width(t, pt, scale, role);
                    let needs = needs_of(lang, scale, &mut m);
                    let switch = switch_need(lang, scale, &mut m);
                    let e = fit_edges(cols, scale, |c| col_title_in(lang, c), |t| m(t, 11.0, FontRole::UiBold), &needs);
                    for (i, c) in cols.iter().enumerate() {
                        assert!(e[i + 1] > e[i], "{name} {lang} {scale}: column {} has no width", c.0);
                        // The drawing code leaves 2×8 px padding and 10 px for the sort triangle.
                        let room = e[i + 1] - e[i] - px(8, scale) * 2 - px(10, scale);
                        let title = col_title_in(lang, c);
                        let need = m(title, 11.0, FontRole::UiBold);
                        assert!(need <= room, "{name} {lang} {scale}: header {title} clips: {need} > {room}");
                    }
                    for (col, square, list) in &words {
                        let cw = e[col + 1] - e[*col];
                        // As drawn: 8 px padding, the verdict square and its gap, 8 px at the end.
                        let sq = if *square { px(8, scale).max(4) + px(6, scale) } else { 0 };
                        let room = cw - px(8, scale) * 2 - sq;
                        for w in list(lang) {
                            let need = m(&w, 11.5, FontRole::UiRegular);
                            assert!(need <= room, "{name} {lang} {scale}: {w} clips in column {col}: {need} > {room}");
                        }
                    }
                    if let Some(col) = switch_col {
                        let cw = e[col + 1] - e[col];
                        assert!(switch <= cw, "{name} {lang} {scale}: the switch ({switch}) overflows its column ({cw})");
                    }
                }
            }
        }
    }

    #[test]
    fn the_switch_need_matches_the_drawn_segments() {
        let Some(mut text) = engine() else {
            return;
        };
        for lang in LANGS {
            for scale in SCALES {
                let bt = px(1, scale).max(1);
                let mut end = px(6, scale);
                for (_, l) in switch_labels_in(lang) {
                    end += text.measure_width(l, 10.5, scale, FontRole::UiBold) + px(14, scale) - bt;
                }
                let drawn = end + bt + px(6, scale);
                assert_eq!(switch_need(lang, scale, &mut |t, pt, r| text.measure_width(t, pt, scale, r)), drawn, "{lang} {scale}");
            }
        }
    }

    #[test]
    fn fitted_edges_keep_wide_columns_and_share_boundaries() {
        // A header of 0 px keeps the snapped logical width; a long one widens only its column.
        let e = fit_edges(LIVE_COLUMNS, 1.5, col_title, |_| 0, &[]);
        let w: Vec<i32> = LIVE_COLUMNS.iter().map(|c| c.3).collect();
        assert_eq!(e, snapped_edges(&w, 1.5));
        let e2 = fit_edges(LIVE_COLUMNS, 1.5, col_title, |t| if t == col_title(&LIVE_COLUMNS[4]) { 500 } else { 0 }, &[]);
        assert_eq!(e2[4], e[4]);
        assert_eq!(e2[5] - e2[4], 500 + px(HEADER_ROOM, 1.5));
        assert_eq!(e2[6] - e2[5], e[6] - e[5]);
        // A cell need widens its column the same way, and a smaller one changes nothing.
        let mut needs = vec![0; LIVE_COLUMNS.len()];
        needs[STATE_COL] = 400;
        needs[2] = 1;
        let e3 = fit_edges(LIVE_COLUMNS, 1.5, col_title, |_| 0, &needs);
        assert_eq!(e3[STATE_COL + 1] - e3[STATE_COL], 400);
        assert_eq!(e3[3] - e3[2], e[3] - e[2]);
    }

    /// Physical x and width of the middle pane of a new Advanced window in `lang`.
    fn default_middle(lang: &str, scale: f32) -> (i32, i32) {
        use nfua_common_rs::scrollbar::clamp_len;
        let (tree, actions) = crate::ui_adv::default_pane_widths(lang);
        let w = px(1220, scale);
        let split = px(2, scale).max(2);
        let left = clamp_len(px(tree, scale), px(150, scale), w / 2);
        let right = clamp_len(px(actions, scale), px(160, scale), w / 3);
        let mid_x = left + split;
        (mid_x, w - mid_x - right - split)
    }

    fn assert_toolbar_ok(lay: &ToolbarLayout, x: i32, w: i32, what: &str) {
        let mut all: Vec<UiRect> = lay.pills.clone();
        all.extend(lay.search);
        for (i, r) in all.iter().enumerate() {
            assert!(r.x >= x && r.right() <= x + w, "{what}: {r:?} leaves the pane {x}+{w}");
            assert!(r.bottom() <= lay.h, "{what}: {r:?} below the toolbar ({})", lay.h);
            for o in &all[i + 1..] {
                assert!(r.intersect(*o).is_empty(), "{what}: {r:?} overlaps {o:?}");
            }
        }
    }

    #[test]
    fn live_toolbar_keeps_every_pill_and_the_search_box_in_the_pane() {
        let Some(mut text) = engine() else {
            return;
        };
        let mut live = LiveState::default();
        for lang in LANGS {
            for scale in SCALES {
                for paused in [false, true] {
                    live.paused = paused;
                    let labels: Vec<&str> = live_pills_in(lang, &live).iter().map(|p| p.0).collect();
                    let mut m = |t: &str, pt: f32, r: FontRole| text.measure_width(t, pt, scale, r);
                    let (x, w) = default_middle(lang, scale);
                    let lay = toolbar_layout(&labels, x, 0, w, scale, &mut m);
                    assert_toolbar_ok(&lay, x, w, &format!("{lang} {scale} paused={paused}"));
                    assert_eq!(lay.pills.len(), labels.len());
                    let sr = lay.search.expect("search box");
                    assert!(sr.w >= px(120, scale), "{lang} {scale}: search {sr:?}");
                    // Each pill is as wide as its label needs.
                    for (r, l) in lay.pills.iter().zip(&labels) {
                        assert_eq!(r.w, pill_width(l, scale, &mut m), "{lang} {scale}: {l}");
                    }
                    // A narrow pane only adds rows.
                    let narrow = px(300, scale);
                    let lay = toolbar_layout(&labels, x, 0, narrow, scale, &mut m);
                    assert_toolbar_ok(&lay, x, narrow, &format!("{lang} {scale} narrow"));
                }
            }
        }
        // English fits on one row at 100 %: the toolbar keeps its 38 px.
        let labels: Vec<&str> = live_pills_in("en", &LiveState::default()).iter().map(|p| p.0).collect();
        let (x, w) = default_middle("en", 1.0);
        let lay = toolbar_layout(&labels, x, 0, w, 1.0, &mut |t, pt, r| text.measure_width(t, pt, 1.0, r));
        assert_eq!(lay.h, 38);
    }

    #[test]
    fn apps_toolbar_fits_the_default_pane_in_both_languages() {
        let Some(mut text) = engine() else {
            return;
        };
        for lang in LANGS {
            for scale in SCALES {
                for can_edit in [true, false] {
                    let need = crate::ui_apps_guard::apps_toolbar_need(lang, can_edit, scale, &mut |t, pt, r| text.measure_width(t, pt, scale, r));
                    let (_, w) = default_middle(lang, scale);
                    assert!(need <= w, "{lang} {scale} edit={can_edit}: {need} > {w}");
                }
            }
        }
    }

    #[test]
    fn action_labels_are_never_cut_in_either_language() {
        use crate::ui_adv::{action_item_layout, action_label_width, default_pane_widths, AdvNode};
        use crate::ui_draw::wrap_lines;
        let Some(mut text) = engine() else {
            return;
        };
        let mut live = LiveState::default();
        let mut v = AdvView::new(true);
        v.guard.selected_live = Some("k1".into());
        v.guard.selected_rule = Some("r1".into());
        v.guard.selected_event = Some("e1".into());
        for lang in LANGS {
            let pane = default_pane_widths(lang).1;
            for scale in SCALES {
                // The actions pane: 8 px padding on both sides of each item.
                let lbl_w = action_label_width(px(pane, scale) - px(8, scale) * 2, scale);
                for node in [AdvNode::Live, AdvNode::AppAccess, AdvNode::Blocked] {
                    v.node = node;
                    for paused in [false, true] {
                        live.paused = paused;
                        for (_, title, items) in v.guard_action_sections_in(lang, &live, true) {
                            // Section titles (11.5 pt bold) sit after the triangle.
                            let tw = px(pane, scale) - px(8, scale) * 2 - px(28, scale);
                            let need = text.measure_width(&title, 11.5, scale, FontRole::UiBold);
                            assert!(need <= tw, "{lang} {scale}: section {title} {need} > {tw}");
                            for (_, label, _, _) in items {
                                let (one, h) = action_item_layout(&mut text, label, lbl_w, scale);
                                let lines = if one { vec![label.to_string()] } else { wrap_lines(&mut text, label, lbl_w, 12.0, scale, FontRole::UiRegular) };
                                assert_eq!(lines.join(" ").split_whitespace().collect::<Vec<_>>(), label.split_whitespace().collect::<Vec<_>>(), "{lang} {scale}: {label}");
                                for l in &lines {
                                    let lw = text.measure_width(l, 12.0, scale, FontRole::UiRegular);
                                    assert!(lw <= lbl_w, "{lang} {scale}: '{l}' of {label} is {lw} > {lbl_w}");
                                }
                                assert!(h >= px(28, scale) && lines.len() <= 2, "{lang} {scale}: {label} takes {} lines", lines.len());
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn socket_states_and_match_kinds_are_translated() {
        assert_eq!(state_text_in("uk", "Unconnected"), "Не підключено");
        assert_eq!(state_text_in("en", "Unconnected"), "Unconnected");
        assert_eq!(state_text_in("uk", "Established"), "Установлено");
        // Something new from the helper is shown as it came.
        assert_eq!(state_text_in("uk", "Half open"), "Half open");
        for (en, _) in STATE_NAMES {
            assert_ne!(state_text_in("uk", en), *en, "{en}");
        }
        use crate::ui_apps_guard::match_text_in;
        assert_eq!(match_text_in("uk", "exe"), "Файл програми");
        assert_ne!(match_text_in("uk", "exe+children"), match_text_in("en", "exe+children"));
    }

    #[test]
    fn columns_have_ukrainian_headers() {
        // Russian-only letters are checked for the whole crate in `lib.rs`.
        let tables: [&[Col]; 3] = [LIVE_COLUMNS, crate::ui_apps_guard::APPS_COLUMNS, crate::ui_blocked::BLOCKED_COLUMNS];
        for c in tables.into_iter().flatten() {
            assert!(!c.2.is_empty(), "{}", c.0);
            assert!(c.2 != c.1 || c.1 == "PID", "{} is not translated", c.0);
        }
    }
}

/// `(key, label, icon, enabled)` of one action; sections are `(key, title, items)`.
pub type GuardAction = (&'static str, &'static str, &'static str, bool);
pub type GuardSection = (&'static str, String, Vec<GuardAction>);

impl AdvView {
    /// Actions of the App Guard views; the selection gets its own section.
    pub(crate) fn guard_action_sections(&self, live: &LiveState, can_edit: bool) -> Vec<GuardSection> {
        self.guard_action_sections_in(nfua_common_rs::i18n::current_locale(), live, can_edit)
    }

    /// [`Self::guard_action_sections`] in `lang`.
    pub(crate) fn guard_action_sections_in(&self, lang: &str, live: &LiveState, can_edit: bool) -> Vec<GuardSection> {
        use crate::ui_adv::AdvNode;
        let tr_tpl = |en: &'static str, uk: &'static str| tr_tpl_in(lang, en, uk);
        let mut out: Vec<GuardSection> = Vec::new();
        match self.node {
            AdvNode::Live => {
                let pause = if live.paused { tr_tpl("Resume", "Продовжити") } else { tr_tpl("Pause", "Пауза") };
                out.push((
                    "ag_live",
                    tr_tpl("Live Connections", "Активні з'єднання").to_string(),
                    vec![
                        ("ag_pause", pause, "refresh", true),
                        ("ag_options", tr_tpl("App Guard options\u{2026}", "Параметри App Guard\u{2026}"), "properties", true),
                        ("help", nfua_common_rs::i18n::tr_locale(lang, "Help"), "help", true),
                    ],
                ));
                if let Some(sel) = &self.guard.selected_live {
                    let is_app = sel.starts_with("app:");
                    let mut items: Vec<GuardAction> = vec![
                        ("ag_block", tr_tpl("Block app", "Заблокувати програму"), "delete", can_edit),
                        ("ag_allow", tr_tpl("Allow app", "Дозволити програму"), "inbound", can_edit),
                    ];
                    if !is_app {
                        items.push(("ag_block_host", tr_tpl("Block app \u{2192} this host", "Заблокувати програмі \u{2192} цей вузол"), "host", can_edit));
                        items.push(("ag_block_port", tr_tpl("Block app \u{2192} this port", "Заблокувати програмі \u{2192} цей порт"), "filter", can_edit));
                    }
                    items.push(("ag_close", tr_tpl("Close connection", "Розірвати з'єднання"), "close_conn", can_edit));
                    items.push(("ag_open_location", tr_tpl("Open file location", "Відкрити розташування файлу"), "export", true));
                    items.push(("ag_props", tr_tpl("Properties", "Властивості"), "properties", true));
                    out.push(("ag_sel", tr_tpl("Selected", "Вибране").to_string(), items));
                }
            }
            AdvNode::AppAccess => {
                out.push((
                    "ag_apps",
                    tr_tpl("App Network Access", "Доступ програм до мережі").to_string(),
                    vec![
                        ("ag_add", tr_tpl("Add app\u{2026}", "Додати програму\u{2026}"), "new", can_edit),
                        ("ag_options", tr_tpl("App Guard options\u{2026}", "Параметри App Guard\u{2026}"), "properties", true),
                        ("ag_undo", tr_tpl("Undo last change", "Скасувати останню зміну"), "undo", can_edit),
                        ("ag_refresh", tr_tpl("Refresh", "Оновити"), "refresh", true),
                    ],
                ));
                if self.guard.selected_rule.is_some() {
                    out.push((
                        "ag_sel",
                        tr_tpl("Selected", "Вибране").to_string(),
                        vec![
                            ("ag_allow", tr_tpl("Allow app", "Дозволити програму"), "inbound", can_edit),
                            ("ag_block", tr_tpl("Block app", "Заблокувати програму"), "delete", can_edit),
                            ("ag_host_rule", tr_tpl("Add host or port rule\u{2026}", "Додати правило вузла або порту\u{2026}"), "host", can_edit),
                            ("ag_remove", tr_tpl("Remove", "Видалити"), "delete", can_edit),
                            ("ag_open_location", tr_tpl("Open file location", "Відкрити розташування файлу"), "export", true),
                            ("ag_props", tr_tpl("Properties", "Властивості"), "properties", true),
                        ],
                    ));
                }
            }
            _ => {
                out.push((
                    "ag_blocked",
                    tr_tpl("Blocked Activity", "Заблокована активність").to_string(),
                    vec![
                        ("ag_clear", tr_tpl("Clear list", "Очистити список"), "delete", true),
                        ("ag_pause", if live.paused { tr_tpl("Resume", "Продовжити") } else { tr_tpl("Pause", "Пауза") }, "refresh", true),
                        ("ag_options", tr_tpl("App Guard options\u{2026}", "Параметри App Guard\u{2026}"), "properties", true),
                    ],
                ));
                if self.guard.selected_event.is_some() {
                    out.push((
                        "ag_sel",
                        tr_tpl("Selected", "Вибране").to_string(),
                        vec![
                            ("ag_allow", tr_tpl("Allow app", "Дозволити програму"), "inbound", can_edit),
                            ("ag_open_location", tr_tpl("Open file location", "Відкрити розташування файлу"), "export", true),
                        ],
                    ));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;
    use crate::live::{demo_mock_live, demo_rules_json, demo_status_json, parse_rules, parse_status};
    use crate::model::{demo_mock_state, Settings};
    use crate::ui_adv::AdvNode;
    use crate::ui_draw::MemSurface;

    fn live() -> LiveState {
        let mut l = LiveState {
            status: parse_status(&demo_status_json()),
            rules: parse_rules(&demo_rules_json()),
            ..LiveState::default()
        };
        l.apply(demo_mock_live());
        l.expanded.insert("/usr/lib/browser/browser".into());
        l
    }

    fn render(node: AdvNode, l: &LiveState, gate: Option<&str>, scale: f32, light: bool) -> (AdvView, MemSurface) {
        let mut text = TextEngine::new(None).expect("fonts");
        let mut icons = FirewallIcons::new();
        let st = demo_mock_state(true);
        let pal = Palette::from_mode(light, "#0078d7");
        let mut surf = MemSurface::new(px(1220, scale) as u32, px(680, scale) as u32);
        let mut v = AdvView::new(true);
        v.select_node(node);
        v.render(&mut surf, &mut text, &mut icons, &st, l, &Settings::default(), gate, None, scale, &pal);
        (v, surf)
    }

    fn guard_hits(v: &AdvView) -> Vec<(UiRect, GuardHit)> {
        v.hits
            .iter()
            .filter_map(|h| if let AdvHit::Guard(g) = &h.hit { Some((h.rect, g.clone())) } else { None })
            .collect()
    }

    #[test]
    fn three_views_render_at_every_scale_without_escaping_their_pane() {
        if TextEngine::new(None).is_none() {
            return;
        }
        let l = live();
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            for node in [AdvNode::Live, AdvNode::AppAccess, AdvNode::Blocked] {
                let (v, surf) = render(node, &l, None, scale, scale < 1.6);
                let hits = guard_hits(&v);
                assert!(!hits.is_empty(), "{node:?} at {scale}");
                let mid = v.middle_rect;
                for (r, g) in &hits {
                    assert!(
                        r.x >= mid.x && r.right() <= mid.right() && r.y >= mid.y && r.bottom() <= mid.bottom(),
                        "{node:?} {g:?} {r:?} escaped {mid:?} at {scale}"
                    );
                }
                let rows = hits.iter().filter(|(_, g)| matches!(g, GuardHit::Row(..))).count();
                let sorts = hits.iter().filter(|(_, g)| matches!(g, GuardHit::Sort(..))).count();
                assert!(sorts >= 4, "{node:?} {scale}: {sorts} headers");
                match node {
                    AdvNode::Live => {
                        // 4 apps, one expanded with its 3 connections.
                        assert_eq!(rows, 7, "{scale}");
                        let switches = hits.iter().filter(|(_, g)| matches!(g, GuardHit::Verdict(..))).count();
                        assert_eq!(switches, 4 * 2, "{scale}");
                    }
                    AdvNode::AppAccess => {
                        assert_eq!(rows, 4, "{scale}");
                        // Host-rule rows have no one-click switch.
                        let switches = hits.iter().filter(|(_, g)| matches!(g, GuardHit::Verdict(..))).count();
                        assert_eq!(switches, 3 * 2, "{scale}");
                    }
                    _ => assert_eq!(rows, 3, "{scale}"),
                }
                // Hard pixels: no half-tone alpha in the frame.
                assert!(surf.pixels().as_chunks::<4>().0.iter().all(|p| p[3] == 255));
            }
        }
    }

    #[test]
    fn read_only_sessions_get_no_switches() {
        if TextEngine::new(None).is_none() {
            return;
        }
        let l = live();
        for node in [AdvNode::Live, AdvNode::AppAccess] {
            let (v, _) = render(node, &l, Some("Read-only session"), 1.0, true);
            assert!(!guard_hits(&v).iter().any(|(_, g)| matches!(g, GuardHit::Verdict(..))), "{node:?}");
            assert!(!guard_hits(&v).iter().any(|(_, g)| matches!(g, GuardHit::Toolbar(k) if k == "ag_add")));
        }
    }

    #[test]
    fn not_enforced_shows_a_red_strip() {
        if TextEngine::new(None).is_none() {
            return;
        }
        let mut l = live();
        l.status.error = "lockdown=confidentiality refuses BPF".into();
        let pal = Palette::from_mode(true, "#0078d7");
        let (v, surf) = render(AdvNode::Live, &l, None, 1.0, true);
        let mid = v.middle_rect;
        // The strip sits under the 32 px title of the middle pane.
        let p = surf.pixel_rgb(mid.x + 3, mid.y + 32 + 3);
        assert_eq!(p, mix_rgb(pal.tok.card, pal.tok.danger, 0.18));
    }

    #[test]
    fn grouped_rows_and_their_switch_target() {
        if TextEngine::new(None).is_none() {
            return;
        }
        let l = live();
        let (v, _) = render(AdvNode::Live, &l, None, 1.5, false);
        let targets: Vec<(String, String)> = guard_hits(&v)
            .into_iter()
            .filter_map(|(_, g)| if let GuardHit::Verdict(p, t) = g { Some((p, t)) } else { None })
            .collect();
        // Browser is allowed by a rule: its Allow segment goes back to Default, Block blocks.
        assert!(targets.contains(&("/usr/lib/browser/browser".into(), "default".into())));
        assert!(targets.contains(&("/usr/lib/browser/browser".into(), "block".into())));
        assert!(targets.contains(&("/usr/bin/ssh".into(), "allow".into())));
    }

    #[test]
    fn guard_table_scrollbars_wire_thumb_drag_and_track_click() {
        if TextEngine::new(None).is_none() {
            return;
        }
        let mut l = live();
        let base = l.conns.values().next().expect("demo conn").clone();
        for i in 0..40 {
            let mut c = base.clone();
            c.key = format!("extra-{i}");
            c.path = format!("/usr/bin/extra-app-{i}");
            c.comm = format!("extra-app-{i}");
            l.conns.insert(c.key.clone(), c);
        }
        let (mut v, _) = render(AdvNode::Live, &l, None, 1.0, false);
        let vsb = v.vscroll.expect("guard table must populate interactive VScrollbar");
        assert!(v.begin_drag(vsb.track_x + vsb.track_w / 2, vsb.thumb_y + 2));
        // Dragging smoothly even far off-track horizontally must update scroll_y and clamp cleanly.
        assert!(v.update_drag(-200, vsb.track_y + vsb.track_h, 1.0));
        assert_eq!(v.scroll_y, v.max_scroll_y);
        assert!(v.scroll_y > 0);
        v.end_drag();
        // Re-render at bottom scroll so thumb moves to bottom, then track-click above thumb jumps up.
        let mut text = TextEngine::new(None).expect("fonts");
        let mut icons = FirewallIcons::new();
        let st = demo_mock_state(true);
        let pal = Palette::from_mode(false, "#0078d7");
        let mut surf = MemSurface::new(1220, 680);
        v.render(&mut surf, &mut text, &mut icons, &st, &l, &Settings::default(), None, None, 1.0, &pal);
        let vsb2 = v.vscroll.expect("vscroll at bottom");
        assert!(vsb2.thumb_y > vsb2.track_y + 4);
        assert!(v.begin_drag(vsb2.track_x + vsb2.track_w / 2, vsb2.track_y + 2));
        assert!(v.scroll_y < v.max_scroll_y);
        v.end_drag();
    }
}
