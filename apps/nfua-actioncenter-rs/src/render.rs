//! 1:1 pixel-perfect Action Center panel & Floating Toast layout, hit-testing, and MIT-SHM renderer.
//! Mirrors `nfua-actioncenter/panel.py` and `nfua-actioncenter/toasts.py` at 100%-200%+ HiDPI.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::glass::PopupGlassCache;
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{self, mix_rgb, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, UiStyle};

use crate::icons::{self, blit_icon_pixmap, draw_circle, draw_icon, draw_rounded_rect};
use crate::look::{PanelLook, Rgb, ToastLook};
use crate::store::{Entry, Store};
use crate::system::{
    bt_device_line, media_art_path, BtSnapshot, MediaPlayer, MixerSnapshot, RoomGlance, SystemLoad,
    TileState, WifiSnapshot,
};

// Exact panel.py logical constants
pub const DEFAULT_PANEL_W: i32 = 396;
pub const HEADER_H: i32 = 84;
pub const COLL_H: i32 = 32;
pub const BOTTOM_PAD: i32 = 6;
pub const BOTTOM_PAD_MODERN: i32 = 12;
pub const HEAD_H: i32 = 40;
pub const SIDE: i32 = 8;
pub const SIDE_MODERN: i32 = 12;
pub const GROUP_H: i32 = 34;
pub const GROUP_GAP: i32 = 8;
pub const CARD_GAP: i32 = 2;
pub const CARD_GAP_MODERN: i32 = 6;
pub const PAD: i32 = 12;
pub const IMG: i32 = 40;
pub const BODY_LINES: usize = 3;
pub const BODY_LINES_OPEN: usize = 30;
pub const LINK_H: i32 = 22;
pub const BTN_H: i32 = 28;
pub const MORE_H: i32 = 26;
pub const STACK: usize = 2;
pub const TILE_GAP: i32 = 4;
pub const TILE_GAP_MODERN: i32 = 6;
pub const TILE_SIDE: i32 = 12;
pub const SL_H: i32 = 40;
pub const MIX_LABEL_H: i32 = 22;
pub const MIX_SINK_H: i32 = 28;
pub const MIX_APP_H: i32 = 34;
pub const MIX_APPS_MAX: usize = 6;
pub const MIX_SINKS_MAX: usize = 5;
pub const SUB_HEAD_H: i32 = 34;
pub const SUB_ROW_H: i32 = 42;
pub const SUB_FOOT_H: i32 = 30;
pub const SUB_ITEMS_MAX: usize = 6;
pub const MEDIA_H: i32 = 72;
pub const SB_W: i32 = 3;
pub const WHEEL_STEP: i32 = 60;
pub const SWIPE_START: i32 = 8;
pub const SWIPE_DISMISS: i32 = 110;

// Exact panel.py logical font sizes
pub const F_CLOCK: f32 = 28.0;
pub const F_HEAD: f32 = 14.0;
pub const F_TITLE: f32 = 13.0;
pub const F_BODY: f32 = 13.0;
pub const F_SMALL: f32 = 11.0;
pub const F_LINK: f32 = 13.0;
pub const F_TILE: f32 = 12.0;
pub const F_EMPTY: f32 = 13.0;

// Exact toasts.py logical constants
pub const TOAST_WIDTH: i32 = 372;
pub const TOAST_MARGIN: i32 = 12;
pub const TOAST_GAP: i32 = 8;
pub const TOAST_PAD: i32 = 14;
pub const TOAST_IMG: i32 = 48;
pub const TOAST_BTN_H: i32 = 30;
pub const TOAST_BTN_ROW_GAP: i32 = 6;
pub const TOAST_RADIUS: i32 = 8;
pub const TOAST_RADIUS_MODERN: i32 = 14;
pub const TOAST_HEAD: i32 = 34;
pub const TOAST_MAX_VISIBLE: usize = 3;
pub const TOAST_QUEUE_MAX: usize = 30;

pub const TF_APP: f32 = 12.0;
pub const TF_TITLE: f32 = 14.0;
pub const TF_BODY: f32 = 13.0;

#[derive(Debug, Clone, Copy, Default)]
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
    pub fn right(&self) -> i32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }
    pub fn cx(&self) -> f32 {
        self.x as f32 + self.w as f32 * 0.5
    }
    pub fn cy(&self) -> f32 {
        self.y as f32 + self.h as f32 * 0.5
    }
    pub fn contains(&self, px: i32, py: i32) -> bool {
        self.w > 0 && self.h > 0 && px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
    pub fn expanded(&self, dx: i32, dy: i32) -> Self {
        Self::new(self.x - dx, self.y - dy, self.w + 2 * dx, self.h + 2 * dy)
    }
    pub fn intersect(self, other: Self) -> Option<Self> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 > x0 && y1 > y0 {
            Some(Self::new(x0, y0, x1 - x0, y1 - y0))
        } else {
            None
        }
    }
    pub fn to_phys(self, scale: f32) -> Self {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        Self::new(s(self.x), s(self.y), s(self.w), s(self.h))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubPanel {
    #[default]
    None,
    Wifi,
    Bluetooth,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelHit {
    Awake,
    AwakeDrop,
    Load,
    Speaker,
    Vol,
    MixChev,
    Sink(String),
    AppName(i32),
    AppVol(i32),
    Media,
    MediaPrev,
    MediaPlay,
    MediaNext,
    Manage,
    Undo,
    SearchPc,
    ClearAll,
    Scrollbar,
    Group(String),
    GroupClose(String),
    More(String),
    Card(u64),
    CardClose(u64),
    CardChev(u64),
    CardLink(u64, usize),
    CardBtn(u64, String),
    SubClose,
    SubPower,
    SubRefresh,
    SubAllSettings,
    WifiApRow(String),
    BtDevRow(String),
    Collapse,
    Edit,
    Tile(String),
    TileChev(String),
    Unpin(String),
    AddTile,
    Sun,
    Bri,
}

impl PanelHit {
    pub fn is_pointer_hand(&self) -> bool {
        !matches!(self, PanelHit::Group(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToastHit {
    Close,
    Options,
    Btn(String),
    Body,
}

// ---------------------------------------------------------------------------
// Time / Date formatting matching panel.py
// ---------------------------------------------------------------------------

pub fn fmt_hhmm(secs: i64) -> String {
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

pub fn now_hhmm() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    fmt_hhmm(secs)
}

pub fn now_date_line() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    const DAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let d = DAYS.get(tm.tm_wday as usize).copied().map(i18n::tr).unwrap_or("Day");
    let m = MONTHS.get(tm.tm_mon as usize).copied().map(i18n::tr).unwrap_or("Month");
    format!("{d}, {} {m}", tm.tm_mday)
}

pub fn fmt_entry_time(t: f64, now: f64) -> String {
    let ti = t as libc::time_t;
    let ni = now as libc::time_t;
    let mut lt: libc::tm = unsafe { std::mem::zeroed() };
    let mut ln: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&ti, &mut lt);
        libc::localtime_r(&ni, &mut ln);
    }
    if lt.tm_yday == ln.tm_yday && lt.tm_year == ln.tm_year {
        return format!("{:02}:{:02}", lt.tm_hour, lt.tm_min);
    }
    let mut midnight = ln;
    midnight.tm_hour = 0;
    midnight.tm_min = 0;
    midnight.tm_sec = 0;
    midnight.tm_isdst = -1;
    let mid_t = unsafe { libc::mktime(&mut midnight) } as f64;
    let days = (mid_t - t) / 86400.0;
    if days <= 1.0 {
        return i18n::tr("Yesterday").into();
    }
    if days <= 6.0 {
        const SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        return SHORT.get(lt.tm_wday as usize).copied().map(i18n::tr).unwrap_or("Day").into();
    }
    format!(
        "{:02}.{:02}.{:02}",
        lt.tm_mday,
        lt.tm_mon + 1,
        (lt.tm_year + 1900) % 100
    )
}

// ---------------------------------------------------------------------------
// Word wrapping & text measurement helpers (logical px)
// ---------------------------------------------------------------------------

pub fn text_w_logical(eng: &mut Option<TextEngine>, text: &str, px: f32, scale: f32, role: FontRole) -> f32 {
    if let Some(e) = eng.as_mut() {
        e.measure_width(text, px, scale, role) as f32 / scale
    } else {
        text.chars().count() as f32 * px * 0.55
    }
}

pub fn line_h_logical(eng: &mut Option<TextEngine>, px: f32, scale: f32, role: FontRole) -> f32 {
    if let Some(e) = eng.as_mut() {
        let (_, _, lh) = e.line_metrics(px, scale, role);
        (lh as f32 / scale).max(px + 2.0)
    } else {
        px + 4.0
    }
}

pub fn elide_logical(
    eng: &mut Option<TextEngine>,
    text: &str,
    max_w_logical: f32,
    px: f32,
    scale: f32,
    role: FontRole,
) -> String {
    if let Some(e) = eng.as_mut() {
        e.elide_right(text, (max_w_logical * scale).round() as i32, px, scale, role)
    } else {
        text.to_string()
    }
}

/// Word-wrap `text` into at most `max_lines` lines fitting `max_w_logical`, eliding the last line if truncated.
pub fn wrap_text(
    eng: &mut Option<TextEngine>,
    text: &str,
    px: f32,
    scale: f32,
    role: FontRole,
    max_w_logical: f32,
    max_lines: usize,
) -> (Vec<String>, bool) {
    if text.is_empty() || max_lines == 0 || max_w_logical <= 4.0 {
        return (Vec::new(), false);
    }
    let slice: String = text.chars().take(4000).collect();
    let norm = slice.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = Vec::new();
    let mut truncated = false;

    for para in norm.split('\n') {
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let mut rem = word;
            loop {
                let cand = if cur.is_empty() {
                    rem.to_string()
                } else {
                    format!("{cur} {rem}")
                };
                if text_w_logical(eng, &cand, px, scale, role) <= max_w_logical {
                    cur = cand;
                    break;
                }
                if !cur.is_empty() {
                    lines.push(std::mem::take(&mut cur));
                    if lines.len() > max_lines {
                        truncated = true;
                        break;
                    }
                    continue;
                }
                // Single word longer than line: split by chars
                let chars: Vec<char> = rem.chars().collect();
                let mut lo = 1usize;
                let mut hi = chars.len();
                while lo < hi {
                    let mid = (lo + hi).div_ceil(2);
                    let sub: String = chars[..mid].iter().collect();
                    if text_w_logical(eng, &sub, px, scale, role) <= max_w_logical {
                        lo = mid;
                    } else {
                        hi = mid - 1;
                    }
                }
                let head: String = chars[..lo].iter().collect();
                lines.push(head);
                let byte_cut = rem.char_indices().nth(lo).map(|(b, _)| b).unwrap_or(rem.len());
                rem = &rem[byte_cut..];
                if rem.is_empty() {
                    break;
                }
                if lines.len() > max_lines {
                    truncated = true;
                    cur = rem.to_string();
                    break;
                }
            }
            if lines.len() > max_lines {
                truncated = true;
                break;
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
        if lines.len() > max_lines {
            truncated = true;
            break;
        }
    }

    if lines.len() > max_lines {
        truncated = true;
        let combined = format!("{} {}", lines[max_lines - 1], lines[max_lines]);
        let mut elided = elide_logical(eng, &combined, max_w_logical, px, scale, role);
        if !elided.ends_with('\u{2026}') {
            elided = elide_logical(eng, &format!("{combined} \u{2026}"), max_w_logical, px, scale, role);
        }
        lines.truncate(max_lines - 1);
        lines.push(elided);
    }
    (lines, truncated)
}

#[derive(Clone, Copy)]
enum Align {
    Left,
    Center,
    Right,
}

#[allow(clippy::too_many_arguments)]
fn draw_text_in_rect(
    surf: &mut ShmSurface,
    eng: &mut Option<TextEngine>,
    r_logical: Rect,
    text: &str,
    px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
    align: Align,
) {
    if text.is_empty() {
        return;
    }
    let Some(e) = eng.as_mut() else {
        return;
    };
    let pr = r_logical.to_phys(scale);
    let baseline = e.optical_baseline_y(pr.y, pr.h, px, scale, role);
    let tw = e.measure_width(text, px, scale, role);
    let tx = match align {
        Align::Left => pr.x,
        Align::Center => pr.x + (pr.w - tw) / 2,
        Align::Right => pr.right() - tw,
    };
    surf.draw_text(e, tx, baseline, pr.right(), text, px, scale, role, color);
}

// ---------------------------------------------------------------------------
// Panel State & Layout
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum RowKind {
    Group {
        key: String,
        app: String,
        icon: String,
        desktop: String,
        n: usize,
    },
    More {
        key: String,
        title: String,
        expanded: bool,
    },
    Card {
        entry: Box<Entry>,
        title: String,
        body: Vec<String>,
        time_str: String,
        buttons: Vec<(String, String)>,
        more: bool,
        links: Vec<String>,
    },
}

#[derive(Debug, Clone)]
pub struct PanelRow {
    pub kind: RowKind,
    pub y: i32,
    pub h: i32,
}

#[derive(Debug, Clone)]
pub struct PanelRenderState<'a> {
    pub width: i32,
    pub height: i32,
    pub ui_style: UiStyle,
    pub tile_cols: i32,
    pub tile_h: i32,
    pub accent_tiles: bool,
    pub collapsed: bool,
    pub edit_tiles: bool,
    pub awake: bool,
    pub awake_until: f64,
    pub auto_focus_active: bool,
    pub load: &'a SystemLoad,
    pub glance: &'a RoomGlance,
    pub volume: Option<(f32, bool)>,
    pub brightness: Option<i32>,
    pub mixer_open: bool,
    pub mixer: &'a MixerSnapshot,
    pub sub_panel: SubPanel,
    pub wifi: &'a WifiSnapshot,
    pub bt: &'a BtSnapshot,
    pub media: Option<&'a MediaPlayer>,
    pub tiles: &'a [TileState],
    pub hidden_tile_count: usize,
    pub filter: &'a str,
    pub undo_n: usize,
    pub sel: Option<u64>,
    pub open_groups: &'a HashSet<String>,
    pub expanded: &'a HashSet<u64>,
    pub hover: &'a Option<PanelHit>,
    pub pressed: &'a Option<PanelHit>,
    pub drag: &'a Option<PanelHit>,
    pub sb_drag: bool,
    pub swipe: Option<(u64, i32)>,
    pub drag_tile_id: Option<&'a str>,
    pub screen_off_armed: bool,
    pub scroll: i32,
    pub now: f64,
}

#[derive(Debug, Clone, Default)]
pub struct PanelLayout {
    pub rows: Vec<PanelRow>,
    pub content_h: i32,
    pub vol_y: i32,
    pub mix_y: Option<i32>,
    pub mix_rows: Vec<(String, i32, Rect)>, // (kind: "label"|"none"|"sink:<name>"|"app:<id>", idx, rect)
    pub media_rect: Option<Rect>,
    pub media_btns: Vec<(PanelHit, Rect)>,
    pub head_y: i32,
    pub view_rect: Rect,
    pub list_top: i32,
    pub max_scroll: i32,
    pub scrollbar: Option<VScrollbar>,
    pub bottom_start: i32,
    pub sub_rect: Option<Rect>,
    pub sub_power_rect: Rect,
    pub sub_refresh_rect: Rect,
    pub sub_close_rect: Rect,
    pub sub_settings_rect: Rect,
    pub sub_rows: Vec<(String, Rect)>,
    pub coll_y: i32,
    pub bri_y: i32,
    pub tiles_y: i32,
    pub awake_rect: Rect,
    pub awake_drop_rect: Rect,
    pub focus_pill_rect: Option<Rect>,
    pub load_rect: Option<Rect>,
    pub speaker_rect: Rect,
    pub vol_track: Rect,
    pub mixchev_rect: Rect,
    pub manage_rect: Rect,
    pub clear_rect: Rect,
    pub undo_rect: Rect,
    pub searchpc_rect: Rect,
    pub collapse_rect: Rect,
    pub edit_rect: Option<Rect>,
    pub collapse_hidden: bool,
    pub sun_rect: Rect,
    pub bri_track: Rect,
    pub tile_rects: Vec<(Option<String>, Rect)>,
    pub hits: Vec<(PanelHit, Rect)>,
}

impl PanelLayout {
    pub fn hit_test(&self, lx: i32, ly: i32) -> Option<PanelHit> {
        for (h, r) in self.hits.iter().rev() {
            if r.contains(lx, ly) {
                return Some(h.clone());
            }
        }
        None
    }

    pub fn card_uids(&self) -> Vec<u64> {
        self.rows
            .iter()
            .filter_map(|r| match &r.kind {
                RowKind::Card { entry, .. } => Some(entry.uid),
                _ => None,
            })
            .collect()
    }
}

fn awake_label(awake: bool, awake_until: f64, now: f64) -> String {
    if !awake {
        return i18n::tr("Keep awake").into();
    }
    if awake_until > 0.0 {
        let mins = ((awake_until - now) / 60.0).ceil().max(1.0) as i64;
        return format!("{} · {mins}m", i18n::tr("Awake"));
    }
    i18n::tr("Awake").into()
}

fn load_text(load: &SystemLoad) -> String {
    let mut parts = Vec::new();
    if let Some(c) = load.cpu {
        parts.push(format!("CPU {c} %"));
    }
    if let Some(r) = load.ram {
        parts.push(format!("RAM {r} %"));
    }
    if let Some(g) = load.gpu {
        parts.push(format!("GPU {g} %"));
    }
    parts.join("    ")
}

fn shown_tile_slots<'a>(st: &'a PanelRenderState<'a>) -> Vec<Option<&'a TileState>> {
    let present: Vec<&TileState> = st.tiles.iter().filter(|t| t.present).collect();
    if st.edit_tiles {
        let mut out: Vec<Option<&TileState>> = present.into_iter().map(Some).collect();
        if st.hidden_tile_count > 0 {
            out.push(None);
        }
        out
    } else if st.collapsed {
        present
            .into_iter()
            .take(st.tile_cols as usize)
            .map(Some)
            .collect()
    } else {
        present.into_iter().map(Some).collect()
    }
}

pub fn compute_panel_layout(
    store: &Store,
    st: &PanelRenderState<'_>,
    eng: &mut Option<TextEngine>,
    scale: f32,
) -> PanelLayout {
    let mut lay = PanelLayout::default();
    let w = st.width;
    let h = st.height;
    let modern = st.ui_style.is_modern();
    let side = if modern { SIDE_MODERN } else { SIDE };
    let card_gap = if modern { CARD_GAP_MODERN } else { CARD_GAP };
    let tile_gap = if modern { TILE_GAP_MODERN } else { TILE_GAP };
    let bottom_pad = if modern { BOTTOM_PAD_MODERN } else { BOTTOM_PAD };

    // Header rects
    let albl = awake_label(st.awake, st.awake_until, st.now);
    let atw = text_w_logical(eng, &albl, F_SMALL, scale, FontRole::UiRegular);
    if modern {
        let aw = ((atw as i32) + 54).clamp(100, 172);
        lay.awake_rect = Rect::new(w - TILE_SIDE - aw, 10, aw, 28);
        lay.awake_drop_rect = Rect::new(lay.awake_rect.right() - 24, lay.awake_rect.y, 24, lay.awake_rect.h);
    } else {
        let aw = ((atw as i32) + 48).clamp(92, 160);
        lay.awake_rect = Rect::new(w - TILE_SIDE - aw, 10, aw, 24);
        lay.awake_drop_rect = Rect::new(lay.awake_rect.right() - 22, lay.awake_rect.y, 22, lay.awake_rect.h);
    }

    let ltxt = load_text(st.load);
    if !ltxt.is_empty() {
        let lf = if modern { F_SMALL } else { F_LINK };
        let lw = text_w_logical(eng, &ltxt, lf, scale, FontRole::UiRegular) as i32 + 4;
        lay.load_rect = Some(Rect::new(TILE_SIDE + 2, 58, lw, 20));
    }

    // Top blocks: optional Auto-Focus status pill + volume + optional mixer + optional media
    let mut y = HEADER_H;
    if st.auto_focus_active {
        let label = i18n::tr("Focus Mode active");
        let ftw = text_w_logical(eng, label, F_SMALL, scale, FontRole::UiBold).ceil() as i32;
        let max_pw = (w - 2 * TILE_SIDE).max(120);
        let pw = (ftw + 36).clamp(120, max_pw);
        lay.focus_pill_rect = Some(Rect::new(TILE_SIDE, y, pw, 24));
        y += 28;
    } else {
        lay.focus_pill_rect = None;
    }
    lay.vol_y = y;
    lay.speaker_rect = Rect::new(TILE_SIDE, y + (SL_H - 34) / 2, 34, 34);
    lay.vol_track = Rect::new(TILE_SIDE + 46, y, (w - TILE_SIDE - 46 - 90).max(40), SL_H);
    lay.mixchev_rect = Rect::new(w - TILE_SIDE - 28, y + (SL_H - 28) / 2, 28, 28);
    y += SL_H;

    if st.mixer_open {
        lay.mix_y = Some(y);
        let mut my = y;
        let mw = w - 2 * TILE_SIDE;
        if st.mixer.sinks.len() > 1 {
            lay.mix_rows.push(("label:Output".into(), 0, Rect::new(TILE_SIDE, my, mw, MIX_LABEL_H)));
            my += MIX_LABEL_H;
            for (i, sink) in st.mixer.sinks.iter().take(MIX_SINKS_MAX).enumerate() {
                lay.mix_rows.push((format!("sink:{}", sink.name), i as i32, Rect::new(TILE_SIDE, my, mw, MIX_SINK_H)));
                my += MIX_SINK_H;
            }
        }
        lay.mix_rows.push(("label:Apps".into(), 0, Rect::new(TILE_SIDE, my, mw, MIX_LABEL_H)));
        my += MIX_LABEL_H;
        if st.mixer.apps.is_empty() {
            lay.mix_rows.push(("none".into(), 0, Rect::new(TILE_SIDE, my, mw, MIX_SINK_H)));
            my += MIX_SINK_H;
        } else {
            for app in st.mixer.apps.iter().take(MIX_APPS_MAX) {
                lay.mix_rows.push((format!("app:{}", app.id), app.id, Rect::new(TILE_SIDE, my, mw, MIX_APP_H)));
                my += MIX_APP_H;
            }
        }
        y = my + 6;
    }

    if st.media.is_some() {
        y += 4;
        let mr = Rect::new(TILE_SIDE, y, w - 2 * TILE_SIDE, MEDIA_H);
        lay.media_rect = Some(mr);
        let bx = mr.right() - 6 - 3 * 36;
        let by = mr.y + (MEDIA_H - 34) / 2;
        lay.media_btns = vec![
            (PanelHit::MediaPrev, Rect::new(bx, by, 34, 34)),
            (PanelHit::MediaPlay, Rect::new(bx + 36, by, 34, 34)),
            (PanelHit::MediaNext, Rect::new(bx + 72, by, 34, 34)),
        ];
        y += MEDIA_H;
    }

    lay.head_y = y + 4;

    // Bottom blocks: tiles + brightness (omitted when unavailable) + collapse
    let mut slots = shown_tile_slots(st);
    let cols = st.tile_cols.max(1);
    let has_bri = st.brightness.is_some();
    let bri_h = if has_bri { SL_H + if modern { 8 } else { 6 } } else { 0 };
    let mut tile_rows = ((slots.len() as i32) + cols - 1).max(1) / cols;
    let mut eff_tile_h = st.tile_h;
    let mut grid_h = tile_rows * eff_tile_h + (tile_rows - 1).max(0) * tile_gap;

    // On short laptop workareas (e.g. 646 lpx tall), preserve >= 140 lpx for notifications.
    if st.sub_panel == SubPanel::None {
        const MIN_VIEW_H: i32 = 140;
        let max_bottom_start = h - (lay.head_y + HEAD_H + MIN_VIEW_H);
        let avail_grid = max_bottom_start - bottom_pad - bri_h - COLL_H;
        if grid_h > avail_grid && tile_rows > 0 {
            let min_tile_h = 44.min(st.tile_h);
            let fit_h = (avail_grid - (tile_rows - 1).max(0) * tile_gap) / tile_rows;
            if fit_h >= min_tile_h {
                eff_tile_h = fit_h.min(st.tile_h);
            } else if !st.edit_tiles {
                let mut rows = tile_rows;
                while rows > 1 {
                    rows -= 1;
                    let h_at_rows = (avail_grid - (rows - 1).max(0) * tile_gap) / rows;
                    if h_at_rows >= min_tile_h {
                        eff_tile_h = h_at_rows.min(st.tile_h);
                        break;
                    }
                    if rows == 1 {
                        eff_tile_h = h_at_rows.clamp(32, st.tile_h);
                    }
                }
                tile_rows = rows;
                slots.truncate((tile_rows * cols) as usize);
            } else {
                eff_tile_h = fit_h.max(32);
            }
            grid_h = tile_rows * eff_tile_h + (tile_rows - 1).max(0) * tile_gap;
        }
    }

    let tiles_y = h - bottom_pad - grid_h;
    let bri_y = tiles_y - bri_h;
    let coll_y = bri_y - COLL_H;
    lay.tiles_y = tiles_y;
    lay.bri_y = bri_y;
    lay.coll_y = coll_y;
    lay.bottom_start = coll_y;

    // Optional inline Wi-Fi / Bluetooth picker sub-panel docked right above coll_y
    if st.sub_panel != SubPanel::None {
        let row_count: usize = match st.sub_panel {
            SubPanel::Wifi => {
                if !st.wifi.powered || st.wifi.aps.is_empty() {
                    1
                } else {
                    st.wifi.aps.len().min(SUB_ITEMS_MAX)
                }
            }
            SubPanel::Bluetooth => {
                if !st.bt.powered || st.bt.devices.is_empty() {
                    1
                } else {
                    st.bt.devices.len().min(SUB_ITEMS_MAX)
                }
            }
            SubPanel::None => 0,
        };
        let sub_h = SUB_HEAD_H + (row_count as i32) * SUB_ROW_H + SUB_FOOT_H + 8;
        let sub_y = (coll_y - sub_h - 4).max(lay.head_y + HEAD_H + 16);
        let actual_h = (coll_y - 4 - sub_y).max(SUB_HEAD_H + SUB_FOOT_H + 8);
        let sr = Rect::new(TILE_SIDE, sub_y, w - 2 * TILE_SIDE, actual_h);
        lay.sub_rect = Some(sr);
        lay.bottom_start = sub_y - 4;
        lay.sub_close_rect = Rect::new(sr.right() - 28, sr.y + 4, 24, 26);
        lay.sub_refresh_rect = Rect::new(sr.right() - 56, sr.y + 4, 24, 26);
        lay.sub_power_rect = Rect::new(sr.right() - 126, sr.y + 5, 64, 24);
        let settings_w =
            120.max(text_w_logical(eng, i18n::tr("All settings"), F_LINK, scale, FontRole::UiRegular).ceil() as i32 + 12);
        lay.sub_settings_rect = Rect::new(sr.x + 8, sr.bottom() - SUB_FOOT_H + 2, settings_w, SUB_FOOT_H - 4);

        let mut ry = sr.y + SUB_HEAD_H;
        let max_ry = sr.bottom() - SUB_FOOT_H;
        match st.sub_panel {
            SubPanel::Wifi => {
                if st.wifi.powered {
                    for ap in st.wifi.aps.iter().take(SUB_ITEMS_MAX) {
                        if ry + SUB_ROW_H > max_ry + 2 {
                            break;
                        }
                        lay.sub_rows.push((
                            format!("wifi:{}", ap.ssid),
                            Rect::new(sr.x + 4, ry, sr.w - 8, SUB_ROW_H),
                        ));
                        ry += SUB_ROW_H;
                    }
                }
            }
            SubPanel::Bluetooth => {
                if st.bt.powered {
                    for dev in st.bt.devices.iter().take(SUB_ITEMS_MAX) {
                        if ry + SUB_ROW_H > max_ry + 2 {
                            break;
                        }
                        lay.sub_rows.push((
                            format!("bt:{}", dev.address),
                            Rect::new(sr.x + 4, ry, sr.w - 8, SUB_ROW_H),
                        ));
                        ry += SUB_ROW_H;
                    }
                }
            }
            SubPanel::None => {}
        }
    }

    let edit_on_bri = st.brightness.is_some();
    lay.collapse_hidden = st.edit_tiles && edit_on_bri;
    let coll_w = text_w_logical(eng, i18n::tr("Collapse"), F_LINK, scale, FontRole::UiRegular)
        .max(text_w_logical(eng, i18n::tr("Expand"), F_LINK, scale, FontRole::UiRegular))
        .max(text_w_logical(eng, i18n::tr("Done"), F_LINK, scale, FontRole::UiRegular))
        .ceil() as i32;
    lay.collapse_rect = if modern {
        Rect::new(w - TILE_SIDE - coll_w - 16, coll_y + 4, coll_w + 16, COLL_H - 6)
    } else {
        Rect::new(w - TILE_SIDE - coll_w - 4, coll_y + 4, coll_w + 4, COLL_H - 6)
    };

    let edit_w = text_w_logical(eng, i18n::tr("Edit"), F_LINK, scale, FontRole::UiRegular).ceil() as i32;
    if edit_on_bri {
        let done_w = text_w_logical(eng, i18n::tr("Done"), F_LINK, scale, FontRole::UiRegular).ceil() as i32;
        let ww = (edit_w + 20).max(done_w) + if modern { 12 } else { 4 };
        lay.edit_rect = Some(Rect::new(w - TILE_SIDE - ww, bri_y + (SL_H - 26) / 2, ww, 26));
    } else if !st.edit_tiles {
        let c = lay.collapse_rect;
        lay.edit_rect = Some(Rect::new(c.x - 24 - 20 - edit_w, c.y, edit_w + 24, c.h));
    }

    if has_bri {
        lay.sun_rect = Rect::new(TILE_SIDE, bri_y + (SL_H - 34) / 2, 34, 34);
        let bri_cut = if edit_on_bri { if modern { 32 } else { 24 } } else { 0 };
        lay.bri_track = Rect::new(
            TILE_SIDE + 46,
            bri_y,
            (w - TILE_SIDE - 46 - 90 - bri_cut).max(40),
            SL_H,
        );
    } else {
        lay.sun_rect = Rect::default();
        lay.bri_track = Rect::default();
    }

    let tw = (w - 2 * TILE_SIDE - (cols - 1) * tile_gap) / cols;
    for (i, slot) in slots.iter().enumerate() {
        let r = (i as i32) / cols;
        let c = (i as i32) % cols;
        let rect = Rect::new(
            TILE_SIDE + c * (tw + tile_gap),
            tiles_y + r * (eff_tile_h + tile_gap),
            tw,
            eff_tile_h,
        );
        lay.tile_rects.push((slot.map(|t| t.id.clone()), rect));
    }

    // List header rects
    lay.manage_rect = Rect::new(w - TILE_SIDE - 28, lay.head_y + 6, 28, 28);
    if modern {
        let clw = text_w_logical(eng, i18n::tr("Clear all"), F_SMALL, scale, FontRole::UiRegular).ceil() as i32;
        let pill_w = clw + 22;
        let pill_h = 26;
        lay.clear_rect = Rect::new(
            lay.manage_rect.x - 8 - pill_w,
            lay.head_y + (HEAD_H - pill_h) / 2,
            pill_w,
            pill_h,
        );
    } else {
        let clw = text_w_logical(eng, i18n::tr("Clear all"), F_LINK, scale, FontRole::UiRegular).ceil() as i32;
        lay.clear_rect = Rect::new(w - TILE_SIDE - 36 - clw - 2, lay.head_y, clw + 2, HEAD_H);
    }

    // Build notification rows (oldest group at top, newest group at bottom; within group oldest at top, newest at bottom)
    let vr_top = lay.head_y + HEAD_H;
    let vr_h = (lay.bottom_start - vr_top).max(0);
    lay.view_rect = Rect::new(0, vr_top, w, vr_h);

    let cw = w - 2 * side;
    let q = st.filter.to_lowercase();
    let groups = store.groups(st.now);
    let mut ry = 0i32;
    for (key, mut ents) in groups.into_iter().rev() {
        if !q.is_empty() {
            ents.retain(|e| {
                format!("{} {} {}", e.summary, e.body, e.app)
                    .to_lowercase()
                    .contains(&q)
            });
            if ents.is_empty() {
                continue;
            }
        }
        if !lay.rows.is_empty() {
            ry += GROUP_GAP;
        }
        let newest = &ents[0];
        let app_name = if newest.app.is_empty() {
            key.clone()
        } else {
            newest.app.clone()
        };
        lay.rows.push(PanelRow {
            kind: RowKind::Group {
                key: key.clone(),
                app: app_name.clone(),
                icon: newest.icon.clone(),
                desktop: newest.desktop.clone(),
                n: ents.len(),
            },
            y: ry,
            h: GROUP_H,
        });
        ry += GROUP_H;

        let mut show_ents: Vec<Entry> = ents.clone();
        if q.is_empty() && ents.len() > STACK {
            let is_open = st.open_groups.contains(&key);
            let title = if is_open {
                i18n::tr("Show less").to_string()
            } else {
                let n_older = ents.len() - STACK;
                show_ents = ents[..STACK].to_vec();
                if i18n::active_locale() == "en" {
                    format!("{n_older} older")
                } else {
                    format!("{} (+{n_older})", i18n::tr("Expand"))
                }
            };
            lay.rows.push(PanelRow {
                kind: RowKind::More {
                    key: key.clone(),
                    title,
                    expanded: is_open,
                },
                y: ry,
                h: MORE_H,
            });
            ry += MORE_H + card_gap;
        }

        for e in show_ents.into_iter().rev() {
            let tstr = fmt_entry_time(e.time, st.now);
            let has_img = !e.image.is_empty() || !e.image_icon.is_empty();
            let show_icon_box = has_img || modern;
            let tx = PAD + if show_icon_box { IMG + 12 } else { 0 };
            let tw_card = (cw - tx - PAD).max(40) as f32;
            let time_w = text_w_logical(eng, &tstr, F_SMALL, scale, FontRole::UiRegular);
            let tiw = (tw_card - time_w - 10.0).max(40.0);

            let mut summary = e.summary.replace('\n', " ").trim().to_string();
            let mut body = e.body.clone();
            if summary.is_empty() {
                if !body.is_empty() {
                    if let Some((a, b)) = body.split_once('\n') {
                        summary = a.to_string();
                        body = b.to_string();
                    } else {
                        summary = std::mem::take(&mut body);
                    }
                } else {
                    summary = app_name.clone();
                }
            }
            let title_elided = elide_logical(eng, &summary, tiw, F_TITLE, scale, FontRole::UiBold);
            let opened = st.expanded.contains(&e.uid);
            let max_bl = if opened { BODY_LINES_OPEN } else { BODY_LINES };
            let (body_lines, body_trunc) = if body.is_empty() {
                (Vec::new(), false)
            } else {
                wrap_text(eng, &body, F_BODY, scale, FontRole::UiRegular, tw_card, max_bl)
            };
            let title_trunc = title_elided != summary;
            let more = body_trunc || title_trunc || !e.links.is_empty();

            let lt = line_h_logical(eng, F_TITLE, scale, FontRole::UiBold);
            let lb = line_h_logical(eng, F_BODY, scale, FontRole::UiRegular);
            let mut ch = PAD as f32
                + lt
                + if body_lines.is_empty() {
                    0.0
                } else {
                    4.0 + body_lines.len() as f32 * lb
                }
                + PAD as f32;
            if opened && !e.links.is_empty() {
                ch += 4.0 + (e.links.len() as f32) * LINK_H as f32;
            }
            if show_icon_box {
                ch = ch.max((PAD + IMG + PAD) as f32);
            }
            if e.value.is_some() {
                ch += 8.0;
            }
            let buttons = e.non_default_buttons();
            if !buttons.is_empty() {
                ch += (BTN_H + 6) as f32;
            }
            let ch_i = ch.round() as i32;
            let links = e.links.clone();
            lay.rows.push(PanelRow {
                kind: RowKind::Card {
                    entry: Box::new(e),
                    title: title_elided,
                    body: body_lines,
                    time_str: tstr,
                    buttons,
                    more,
                    links,
                },
                y: ry,
                h: ch_i,
            });
            ry += ch_i + card_gap;
        }
    }
    lay.content_h = if lay.rows.is_empty() { 0 } else { ry + 8 };
    lay.max_scroll = (lay.content_h - lay.view_rect.h).max(0);
    let sb_margin = if modern { 3 } else { 1 };
    let min_thumb_lpx = VScrollbar::min_thumb_px(SB_W, lay.view_rect.h)
        .max(30)
        .min(lay.view_rect.h.max(0));
    lay.scrollbar = VScrollbar::compute(
        w - SB_W - sb_margin,
        lay.view_rect.y,
        SB_W,
        lay.view_rect.h,
        lay.view_rect.h,
        lay.content_h,
        st.scroll,
        min_thumb_lpx,
        16,
    );
    let clamped_scroll = st.scroll.clamp(0, lay.max_scroll);
    lay.list_top = lay.view_rect.y - clamped_scroll + (lay.view_rect.h - lay.content_h).max(0);

    // Undo / Search PC rects depend on whether rows exist
    if modern {
        let pill_h = 26;
        let pill_y = lay.head_y + (HEAD_H - pill_h) / 2;
        let uright = if !lay.rows.is_empty() {
            lay.clear_rect.x - 8
        } else {
            lay.manage_rect.x - 8
        };
        let uw = text_w_logical(eng, i18n::tr("Undo"), F_SMALL, scale, FontRole::UiRegular).ceil() as i32 + 20;
        lay.undo_rect = Rect::new(uright - uw, pill_y, uw, pill_h);

        let spw = text_w_logical(eng, i18n::tr("Search PC"), F_SMALL, scale, FontRole::UiRegular).ceil() as i32 + 20;
        lay.searchpc_rect = Rect::new(uright - spw, pill_y, spw, pill_h);
    } else {
        let uw = text_w_logical(eng, i18n::tr("Undo"), F_LINK, scale, FontRole::UiRegular).ceil() as i32;
        let uright = if !lay.rows.is_empty() {
            lay.clear_rect.x - 16
        } else {
            lay.clear_rect.right()
        };
        lay.undo_rect = Rect::new(uright - uw - 2, lay.head_y, uw + 2, HEAD_H);

        let spw = text_w_logical(eng, i18n::tr("Search PC"), F_LINK, scale, FontRole::UiRegular).ceil() as i32;
        lay.searchpc_rect = Rect::new(uright - spw - 2, lay.head_y, spw + 2, HEAD_H);
    }

    // Populate hit zones (back-to-front order so hit_test `.rev()` matches topmost element!)
    // 1. Scrollable list items (strictly clipped to view_rect so obscured scrolled cards
    //    behind the header or Quick Actions dock can never receive clicks or hover)
    let vr = lay.view_rect;
    for r in &lay.rows {
        let sy = lay.list_top + r.y;
        if sy + r.h <= vr.y || sy >= vr.bottom() {
            continue;
        }
        let mut push_clipped = |hit: PanelHit, rect: Rect| {
            if let Some(clipped) = rect.intersect(vr) {
                lay.hits.push((hit, clipped));
            }
        };
        match &r.kind {
            RowKind::Group { key, .. } => {
                push_clipped(PanelHit::Group(key.clone()), Rect::new(side, sy, cw, r.h));
                push_clipped(
                    PanelHit::GroupClose(key.clone()),
                    Rect::new(side + cw - 32, sy + 3, 28, 28),
                );
            }
            RowKind::More { key, .. } => {
                push_clipped(PanelHit::More(key.clone()), Rect::new(side, sy, cw, r.h));
            }
            RowKind::Card {
                entry,
                body,
                buttons,
                more,
                links,
                ..
            } => {
                let card = Rect::new(side, sy, cw, r.h);
                let uid = entry.uid;
                push_clipped(PanelHit::Card(uid), card);
                if *more {
                    push_clipped(
                        PanelHit::CardChev(uid),
                        Rect::new(card.right() - 62, card.y + 4, 28, 28),
                    );
                }
                push_clipped(
                    PanelHit::CardClose(uid),
                    Rect::new(card.right() - 32, card.y + 4, 28, 28),
                );
                if st.expanded.contains(&uid) && !links.is_empty() {
                    let has_img = !entry.image.is_empty() || !entry.image_icon.is_empty();
                    let show_icon_box = has_img || modern;
                    let tx = card.x + PAD + if show_icon_box { IMG + 12 } else { 0 };
                    let lt = line_h_logical(eng, F_TITLE, scale, FontRole::UiBold);
                    let lb = line_h_logical(eng, F_BODY, scale, FontRole::UiRegular);
                    let mut ly = card.y as f32
                        + PAD as f32
                        + lt
                        + if body.is_empty() {
                            0.0
                        } else {
                            4.0 + body.len() as f32 * lb
                        }
                        + 4.0;
                    if show_icon_box {
                        ly = ly.max((card.y + PAD + IMG + 4) as f32);
                    }
                    for i in 0..links.len() {
                        push_clipped(
                            PanelHit::CardLink(uid, i),
                            Rect::new(tx, ly as i32 + (i as i32) * LINK_H, card.right() - PAD - tx, LINK_H),
                        );
                    }
                }
                if !buttons.is_empty() {
                    for (i, br) in card_button_rects(card, buttons.len(), modern).into_iter().enumerate() {
                        push_clipped(PanelHit::CardBtn(uid, buttons[i].0.clone()), br);
                    }
                }
            }
        }
    }
    if let Some(ref sb) = lay.scrollbar {
        lay.hits.push((
            PanelHit::Scrollbar,
            Rect::new(sb.hit_x, sb.track_y, (w - sb.hit_x).max(sb.hit_w), sb.track_h),
        ));
    }

    // 2. Header controls
    if let Some(lr) = lay.load_rect {
        lay.hits.push((PanelHit::Load, lr));
    }
    lay.hits.push((PanelHit::Awake, lay.awake_rect));
    lay.hits.push((PanelHit::AwakeDrop, lay.awake_drop_rect));

    // 3. Volume + Mixer + Media
    if st.volume.is_some() {
        lay.hits.push((PanelHit::Speaker, lay.speaker_rect));
        lay.hits.push((PanelHit::Vol, lay.vol_track.expanded(6, 0)));
    }
    lay.hits.push((PanelHit::MixChev, lay.mixchev_rect));
    for (kind, id, r) in &lay.mix_rows {
        if let Some(sname) = kind.strip_prefix("sink:") {
            lay.hits.push((PanelHit::Sink(sname.to_string()), *r));
        } else if kind.starts_with("app:") {
            lay.hits.push((PanelHit::AppName(*id), Rect::new(r.x, r.y, 124, r.h)));
            let tr = app_track(*r);
            lay.hits.push((PanelHit::AppVol(*id), tr.expanded(6, 0)));
        }
    }
    if let Some(mr) = lay.media_rect {
        lay.hits.push((PanelHit::Media, mr));
        for (h, br) in &lay.media_btns {
            lay.hits.push((h.clone(), *br));
        }
    }

    // 4. List header controls
    lay.hits.push((PanelHit::Manage, lay.manage_rect));
    if st.undo_n > 0 {
        lay.hits.push((PanelHit::Undo, lay.undo_rect));
    } else if !st.filter.is_empty() {
        lay.hits.push((PanelHit::SearchPc, lay.searchpc_rect));
    }
    if !lay.rows.is_empty() {
        lay.hits.push((PanelHit::ClearAll, lay.clear_rect));
    }

    // 5. Bottom controls (+ optional Wi-Fi / Bluetooth picker sub-panel)
    if lay.sub_rect.is_some() {
        lay.hits.push((PanelHit::SubClose, lay.sub_close_rect));
        lay.hits.push((PanelHit::SubRefresh, lay.sub_refresh_rect));
        lay.hits.push((PanelHit::SubPower, lay.sub_power_rect));
        lay.hits.push((PanelHit::SubAllSettings, lay.sub_settings_rect));
        for (k, r) in &lay.sub_rows {
            if let Some(ssid) = k.strip_prefix("wifi:") {
                lay.hits.push((PanelHit::WifiApRow(ssid.to_string()), *r));
            } else if let Some(addr) = k.strip_prefix("bt:") {
                lay.hits.push((PanelHit::BtDevRow(addr.to_string()), *r));
            }
        }
    }
    if !lay.collapse_hidden {
        lay.hits.push((PanelHit::Collapse, lay.collapse_rect));
    }
    if let Some(er) = lay.edit_rect {
        lay.hits.push((PanelHit::Edit, er));
    }
    if st.brightness.is_some() {
        lay.hits.push((PanelHit::Sun, lay.sun_rect));
        lay.hits.push((PanelHit::Bri, lay.bri_track.expanded(6, 0)));
    }
    for (tid, r) in &lay.tile_rects {
        match tid {
            None => lay.hits.push((PanelHit::AddTile, *r)),
            Some(id) => {
                lay.hits.push((PanelHit::Tile(id.clone()), *r));
                if st.edit_tiles {
                    let ur = Rect::new(r.right() - 19, r.y + 1, 19, 19);
                    lay.hits.push((PanelHit::Unpin(id.clone()), ur));
                } else if id == "wifi" || id == "bluetooth" {
                    let cr = Rect::new(r.right() - 22, r.y + 2, 20, 22);
                    lay.hits.push((PanelHit::TileChev(id.clone()), cr));
                }
            }
        }
    }

    lay
}

pub fn card_button_rects(card: Rect, n: usize, modern: bool) -> Vec<Rect> {
    if n == 0 {
        return Vec::new();
    }
    let gap = if modern { 6 } else { 4 };
    let x0 = card.x + PAD;
    let bw = (card.w - 2 * PAD - ((n as i32) - 1) * gap) / (n as i32);
    let y = card.bottom() - PAD - BTN_H + 1;
    (0..n)
        .map(|i| Rect::new(x0 + (i as i32) * (bw + gap), y, bw, BTN_H))
        .collect()
}

pub fn app_track(r: Rect) -> Rect {
    Rect::new(r.x + 128, r.y, (r.w - 128 - 44).max(30), r.h)
}

fn load_app_icon_sz(
    icons: &mut IconLoader,
    icon_name: &str,
    desktop: &str,
    size_logical: f32,
    scale: f32,
) -> Option<IconPixmap> {
    let px = (size_logical * scale).round() as u32;
    let mut cands: Vec<&str> = Vec::new();
    if !icon_name.is_empty() {
        cands.push(icon_name.strip_prefix("file://").unwrap_or(icon_name));
    }
    if !desktop.is_empty() {
        cands.push(desktop);
    }
    if cands.is_empty() {
        return None;
    }
    icons.load_any(&cands, px)
}

fn load_app_icon_16(
    icons: &mut IconLoader,
    icon_name: &str,
    desktop: &str,
    scale: f32,
) -> Option<IconPixmap> {
    load_app_icon_sz(icons, icon_name, desktop, 16.0, scale)
}

fn load_entry_picture(
    icons: &mut IconLoader,
    store: &Store,
    e: &Entry,
    box_logical: i32,
    scale: f32,
) -> Option<IconPixmap> {
    let px = ((box_logical as f32) * scale).round() as u32;
    if let Some(p) = store.image_path(e) {
        if let Some(s) = p.to_str() {
            if let Some(pm) = icons.load(s, px) {
                return Some(pm.clone());
            }
        }
    }
    if !e.image_icon.is_empty() {
        let k = e.image_icon.strip_prefix("file://").unwrap_or(&e.image_icon);
        if let Some(pm) = icons.load(k, px) {
            return Some(pm.clone());
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn paint_slider(
    surf: &mut ShmSurface,
    tr_logical: Rect,
    val: f32,
    enabled: bool,
    hot: bool,
    grey: bool,
    look: &PanelLook,
    scale: f32,
) {
    let s = |v: f32| (v * scale).round() as i32;
    let cy_l = tr_logical.y as f32 + tr_logical.h as f32 * 0.5;
    let fill_x_l = tr_logical.x as f32 + tr_logical.w as f32 * val.clamp(0.0, 1.0);
    let tr_p = tr_logical.to_phys(scale);
    let cy_p = s(cy_l);
    let track_h = s(2.0).max(2);
    let fill_x_p = s(fill_x_l);
    surf.fill_rect(tr_p.x, cy_p - track_h / 2, tr_p.w, track_h, look.track);
    let safe_accent = theme::ensure_visible_on_bg(look.accent, look.bg, 3.5);
    let fill_col = if grey || !enabled {
        look.disabled
    } else {
        safe_accent
    };
    surf.fill_rect(
        tr_p.x,
        cy_p - track_h / 2,
        (fill_x_p - tr_p.x).max(0),
        track_h,
        fill_col,
    );
    let thumb_col = if grey || !enabled {
        look.disabled
    } else if hot {
        look.thumb_hot
    } else {
        safe_accent
    };
    draw_rounded_rect(
        surf,
        fill_x_p - s(4.0),
        cy_p - s(11.0),
        s(8.0),
        s(22.0),
        4.0 * scale,
        Some(thumb_col),
        None,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_slider_modern(
    surf: &mut ShmSurface,
    tr_logical: Rect,
    val: f32,
    enabled: bool,
    hot: bool,
    grey: bool,
    tok: &ModernTokens,
    scale: f32,
) {
    let s = |v: f32| (v * scale).round() as i32;
    let cy_l = tr_logical.y as f32 + tr_logical.h as f32 * 0.5;
    let fill_x_l = tr_logical.x as f32 + tr_logical.w as f32 * val.clamp(0.0, 1.0);
    let tr_p = tr_logical.to_phys(scale);
    let cy_p = s(cy_l);
    let track_h = s(6.0).max(4);
    let track_r = track_h / 2;
    let track_bg = mix_rgb(tok.card, tok.border_strong, 0.65);
    modern_ui::fill_rounded_rect(
        surf,
        tr_p.x,
        cy_p - track_h / 2,
        tr_p.w,
        track_h,
        track_r,
        track_bg,
    );
    let fill_col = if grey || !enabled {
        tok.muted
    } else {
        tok.accent
    };
    let fill_w = (s(fill_x_l) - tr_p.x).max(0);
    if fill_w > 0 {
        modern_ui::fill_rounded_rect(
            surf,
            tr_p.x,
            cy_p - track_h / 2,
            fill_w.max(track_h).min(tr_p.w),
            track_h,
            track_r,
            fill_col,
        );
    }
    // Circular white-ringed accent thumb
    let outer_r = if hot { 9.5 * scale } else { 8.5 * scale };
    let inner_r = if hot { 5.2 * scale } else { 4.6 * scale };
    let ring_border = if tok.is_light {
        tok.border_strong
    } else {
        mix_rgb(tok.canvas, (0, 0, 0), 0.4)
    };
    draw_circle(
        surf,
        fill_x_l * scale,
        cy_l * scale,
        outer_r,
        Some((255, 255, 255)),
        Some((ring_border, (1.0 * scale).max(1.0))),
    );
    draw_circle(surf, fill_x_l * scale, cy_l * scale, inner_r, Some(fill_col), None);
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn render_panel(
    surf: &mut ShmSurface,
    store: &Store,
    st: &PanelRenderState<'_>,
    lay: &PanelLayout,
    eng: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    look: &PanelLook,
    tok: &ModernTokens,
    scale: f32,
) {
    render_panel_with_glass(surf, store, st, lay, eng, icon_loader, look, tok, scale, None);
}

#[allow(clippy::too_many_arguments)]
pub fn render_panel_with_glass(
    surf: &mut ShmSurface,
    store: &Store,
    st: &PanelRenderState<'_>,
    lay: &PanelLayout,
    eng: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    look: &PanelLook,
    tok: &ModernTokens,
    scale: f32,
    glass_bg: Option<&PopupGlassCache>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let sf = |v: f32| v * scale;
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let edge_w = s(1).max(1);
    let modern = st.ui_style.is_modern();
    let side = if modern { SIDE_MODERN } else { SIDE };

    let use_glass = glass_bg.is_some_and(|g| g.blit_into(surf));
    if !use_glass {
        surf.clear(if modern { tok.canvas } else { look.bg });
    }

    // 1. Scrollable Notifications List (painted first; top header & bottom dock overpaint cleanly!)
    let vr = lay.view_rect;
    if lay.rows.is_empty() {
        let msg = if !st.filter.is_empty() {
            i18n::tr("No matching notifications. Enter searches the PC.")
        } else {
            i18n::tr("No new notifications")
        };
        draw_text_in_rect(
            surf,
            eng,
            Rect::new(0, vr.y + 8, st.width, 30),
            msg,
            F_EMPTY,
            scale,
            FontRole::UiRegular,
            if modern { tok.muted } else { look.dim },
            Align::Center,
        );
    } else {
        let cw = st.width - 2 * side;
        for row in &lay.rows {
            let y = lay.list_top + row.y;
            if y + row.h < vr.y || y > vr.bottom() {
                continue;
            }
            match &row.kind {
                RowKind::Group {
                    key,
                    app,
                    icon,
                    desktop,
                    n,
                } => {
                    let gx = side + 4;
                    if modern {
                        let box_r = Rect::new(side + 2, y + (GROUP_H - 22) / 2, 22, 22).to_phys(scale);
                        let r_ic = ModernTokens::radius_px(6, box_r.w, box_r.h, scale);
                        modern_ui::fill_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, r_ic, tok.card2);
                        modern_ui::stroke_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, r_ic, edge_w, tok.border);
                        if let Some(pm) = load_app_icon_sz(icon_loader, icon, desktop, 14.0, scale) {
                            let ix = box_r.x + (box_r.w - pm.w as i32) / 2;
                            let iy = box_r.y + (box_r.h - pm.h as i32) / 2;
                            blit_icon_pixmap(surf, ix, iy, &pm);
                        } else {
                            draw_icon(
                                surf,
                                "bell",
                                sf((side + 13) as f32),
                                sf(y as f32 + GROUP_H as f32 * 0.5),
                                12.0,
                                tok.accent,
                                scale,
                            );
                        }
                    } else if let Some(pm) = load_app_icon_16(icon_loader, icon, desktop, scale) {
                        let iy = y as f32 + (GROUP_H as f32 - 16.0) * 0.5;
                        blit_icon_pixmap(surf, s(gx), (iy * scale).round() as i32, &pm);
                    } else {
                        draw_icon(
                            surf,
                            "bell",
                            sf((gx + 8) as f32),
                            sf(y as f32 + GROUP_H as f32 * 0.5),
                            16.0,
                            look.dim,
                            scale,
                        );
                    }
                    let name = if *n > 1 {
                        format!("{app}  ({n})")
                    } else {
                        app.clone()
                    };
                    draw_text_in_rect(
                        surf,
                        eng,
                        Rect::new(if modern { side + 30 } else { gx + 24 }, y, cw - 70, GROUP_H),
                        &name,
                        F_HEAD,
                        scale,
                        if modern { FontRole::UiBold } else { FontRole::UiRegular },
                        if modern { tok.text } else { look.text },
                        Align::Left,
                    );
                    let hov = matches!(
                        st.hover,
                        Some(PanelHit::Group(k)) | Some(PanelHit::GroupClose(k)) if k == key
                    );
                    let cr = Rect::new(side + cw - 32, y + 3, 28, 28);
                    if hov && matches!(st.hover, Some(PanelHit::GroupClose(k)) if k == key) {
                        let pcr = cr.to_phys(scale);
                        if modern {
                            let r_cl = ModernTokens::radius_px(tok.r_pill, pcr.w, pcr.h, scale);
                            modern_ui::fill_rounded_rect(surf, pcr.x, pcr.y, pcr.w, pcr.h, r_cl, tok.hover);
                            modern_ui::stroke_rounded_rect(surf, pcr.x, pcr.y, pcr.w, pcr.h, r_cl, edge_w, tok.border);
                        } else {
                            surf.fill_rect(pcr.x, pcr.y, pcr.w, pcr.h, look.btn_hover);
                        }
                    }
                    let close_col = if hov {
                        if modern { tok.text } else { look.text }
                    } else if modern {
                        mix_rgb(tok.canvas, tok.muted, 0.55)
                    } else {
                        mix_rgb(look.bg, look.dim, 0.55)
                    };
                    draw_icon(
                        surf,
                        "close",
                        sf(cr.cx()),
                        sf(cr.cy()),
                        10.0,
                        close_col,
                        scale,
                    );
                }
                RowKind::More { key, title, expanded } => {
                    let mr = Rect::new(side, y, cw, row.h);
                    let pmr = mr.to_phys(scale);
                    let hov = matches!(st.hover, Some(PanelHit::More(k)) if k == key);
                    if modern {
                        let r_m = ModernTokens::radius_px(tok.r_input, pmr.w, pmr.h, scale);
                        modern_ui::fill_rounded_rect(
                            surf,
                            pmr.x,
                            pmr.y,
                            pmr.w,
                            pmr.h,
                            r_m,
                            if hov { tok.hover } else { tok.card2 },
                        );
                        modern_ui::stroke_rounded_rect(
                            surf,
                            pmr.x,
                            pmr.y,
                            pmr.w,
                            pmr.h,
                            r_m,
                            edge_w,
                            if hov { tok.border_strong } else { tok.border },
                        );
                    } else {
                        surf.fill_rect(
                            pmr.x,
                            pmr.y,
                            pmr.w,
                            pmr.h,
                            if hov { look.card_hover } else { look.more },
                        );
                    }
                    let icon_name = if *expanded {
                        "chevron_up"
                    } else {
                        "chevron_down"
                    };
                    draw_icon(
                        surf,
                        icon_name,
                        sf((mr.x + PAD + 5) as f32),
                        sf(mr.cy()),
                        9.0,
                        if modern { tok.muted } else { look.dim },
                        scale,
                    );
                    draw_text_in_rect(
                        surf,
                        eng,
                        Rect::new(mr.x + PAD + 18, mr.y, mr.w - PAD - 22, mr.h),
                        title,
                        F_SMALL,
                        scale,
                        FontRole::UiRegular,
                        if modern {
                            if hov { tok.text } else { tok.muted }
                        } else if hov {
                            look.text
                        } else {
                            look.dim
                        },
                        Align::Left,
                    );
                }
                RowKind::Card {
                    entry,
                    title,
                    body,
                    time_str,
                    buttons,
                    more,
                    links,
                } => {
                    let uid = entry.uid;
                    let dx = st
                        .swipe
                        .and_then(|(su, sdx)| if su == uid { Some(sdx) } else { None })
                        .unwrap_or(0);
                    let card = Rect::new(side + dx, y, cw, row.h);
                    let pcard = card.to_phys(scale);
                    let hov = matches!(
                        st.hover,
                        Some(PanelHit::Card(u))
                            | Some(PanelHit::CardClose(u))
                            | Some(PanelHit::CardChev(u))
                            | Some(PanelHit::CardBtn(u, _))
                            | Some(PanelHit::CardLink(u, _))
                            if *u == uid
                    );
                    let down = matches!(st.pressed, Some(PanelHit::Card(u)) if *u == uid)
                        && matches!(st.hover, Some(PanelHit::Card(u)) if *u == uid)
                        && dx == 0;
                    if modern {
                        let r_card = ModernTokens::radius_px(tok.r_card, pcard.w, pcard.h, scale);
                        if !hov && !down {
                            modern_ui::draw_card(surf, pcard.x, pcard.y, pcard.w, pcard.h, scale, tok);
                        } else {
                            let cbg = if down {
                                tok.card2
                            } else if tok.is_light {
                                tok.hover
                            } else {
                                mix_rgb(tok.card, tok.hover, 0.65)
                            };
                            modern_ui::fill_rounded_rect(surf, pcard.x, pcard.y, pcard.w, pcard.h, r_card, cbg);
                            modern_ui::stroke_rounded_rect(
                                surf,
                                pcard.x,
                                pcard.y,
                                pcard.w,
                                pcard.h,
                                r_card,
                                edge_w,
                                tok.border_strong,
                            );
                        }
                        if entry.urgency >= 2 {
                            let bar_w = s(3).max(2);
                            let bar_y = pcard.y + s(8);
                            let bar_h = (pcard.h - s(16)).max(s(8));
                            modern_ui::fill_rounded_rect(
                                surf,
                                pcard.x + s(4),
                                bar_y,
                                bar_w,
                                bar_h,
                                bar_w / 2,
                                tok.danger,
                            );
                        }
                    } else {
                        let bg = if down {
                            look.card_down
                        } else if hov {
                            look.card_hover
                        } else {
                            look.card
                        };
                        surf.fill_rect(pcard.x, pcard.y, pcard.w, pcard.h, bg);
                        if entry.urgency >= 2 {
                            surf.fill_rect(pcard.x, pcard.y, s(3).max(2), pcard.h, look.crit);
                        }
                    }
                    let has_img = !entry.image.is_empty() || !entry.image_icon.is_empty();
                    let show_icon_box = has_img || modern;
                    let mut tx = card.x + PAD;
                    if show_icon_box {
                        if modern {
                            let box_r = Rect::new(tx, card.y + PAD, IMG, IMG).to_phys(scale);
                            let r_ico = ModernTokens::radius_px(tok.r_input, box_r.w, box_r.h, scale);
                            modern_ui::fill_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, r_ico, tok.card2);
                            modern_ui::stroke_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, r_ico, edge_w, tok.border);
                            if has_img {
                                if let Some(pm) = load_entry_picture(icon_loader, store, entry, IMG - 6, scale) {
                                    let ix = box_r.x + (box_r.w - pm.w as i32) / 2;
                                    let iy = box_r.y + (box_r.h - pm.h as i32) / 2;
                                    blit_icon_pixmap(surf, ix, iy, &pm);
                                }
                            } else if let Some(pm) = load_app_icon_sz(icon_loader, &entry.icon, &entry.desktop, 22.0, scale) {
                                let ix = box_r.x + (box_r.w - pm.w as i32) / 2;
                                let iy = box_r.y + (box_r.h - pm.h as i32) / 2;
                                blit_icon_pixmap(surf, ix, iy, &pm);
                            } else {
                                draw_icon(
                                    surf,
                                    "bell",
                                    sf((tx + IMG / 2) as f32),
                                    sf((card.y + PAD + IMG / 2) as f32),
                                    18.0,
                                    if entry.urgency >= 2 { tok.danger } else { tok.accent },
                                    scale,
                                );
                            }
                        } else if let Some(pm) = load_entry_picture(icon_loader, store, entry, IMG, scale) {
                            let ix = s(tx) + (s(IMG) - pm.w as i32) / 2;
                            let iy = s(card.y + PAD) + (s(IMG) - pm.h as i32) / 2;
                            blit_icon_pixmap(surf, ix, iy, &pm);
                        }
                        tx += IMG + 12;
                    }
                    let lt = line_h_logical(eng, F_TITLE, scale, FontRole::UiBold);
                    let lb = line_h_logical(eng, F_BODY, scale, FontRole::UiRegular);
                    let right = card.right() - PAD;
                    let cy = card.y + PAD;
                    let fg_text = if modern { tok.text } else { look.text };
                    let fg_dim = if modern { tok.muted } else { look.dim };
                    draw_text_in_rect(
                        surf,
                        eng,
                        Rect::new(tx, cy, (right - tx).max(10), lt.round() as i32),
                        title,
                        F_TITLE,
                        scale,
                        FontRole::UiBold,
                        fg_text,
                        Align::Left,
                    );
                    let opened = st.expanded.contains(&uid);
                    if (hov || opened) && *more {
                        let vr_ = Rect::new(card.right() - 62, card.y + 4, 28, 28);
                        if matches!(st.hover, Some(PanelHit::CardChev(u)) if *u == uid) {
                            let pv = vr_.to_phys(scale);
                            if modern {
                                let rc = ModernTokens::radius_px(tok.r_pill, pv.w, pv.h, scale);
                                modern_ui::fill_rounded_rect(surf, pv.x, pv.y, pv.w, pv.h, rc, tok.hover);
                                modern_ui::stroke_rounded_rect(surf, pv.x, pv.y, pv.w, pv.h, rc, edge_w, tok.border);
                            } else {
                                surf.fill_rect(pv.x, pv.y, pv.w, pv.h, look.btn_hover);
                            }
                        }
                        draw_icon(
                            surf,
                            if opened { "chevron_up" } else { "chevron_down" },
                            sf(vr_.cx()),
                            sf(vr_.cy()),
                            10.0,
                            fg_text,
                            scale,
                        );
                    }
                    if hov {
                        let cr = Rect::new(card.right() - 32, card.y + 4, 28, 28);
                        if matches!(st.hover, Some(PanelHit::CardClose(u)) if *u == uid) {
                            let pc = cr.to_phys(scale);
                            if modern {
                                let rc = ModernTokens::radius_px(tok.r_pill, pc.w, pc.h, scale);
                                modern_ui::fill_rounded_rect(surf, pc.x, pc.y, pc.w, pc.h, rc, tok.hover);
                                modern_ui::stroke_rounded_rect(surf, pc.x, pc.y, pc.w, pc.h, rc, edge_w, tok.border);
                            } else {
                                surf.fill_rect(pc.x, pc.y, pc.w, pc.h, look.btn_hover);
                            }
                        }
                        draw_icon(surf, "close", sf(cr.cx()), sf(cr.cy()), 10.0, fg_text, scale);
                    } else if !(opened && *more) {
                        if entry.reminded {
                            let tw_ = text_w_logical(eng, time_str, F_SMALL, scale, FontRole::UiRegular);
                            draw_icon(
                                surf,
                                "clock",
                                sf(right as f32 - tw_ - 10.0),
                                sf(cy as f32 + lt * 0.5),
                                11.0,
                                fg_dim,
                                scale,
                            );
                        }
                        draw_text_in_rect(
                            surf,
                            eng,
                            Rect::new(tx, cy, (right - tx).max(10), lt.round() as i32),
                            time_str,
                            F_SMALL,
                            scale,
                            FontRole::UiRegular,
                            fg_dim,
                            Align::Right,
                        );
                    }

                    let mut by = cy as f32 + lt + 4.0;
                    for line in body {
                        draw_text_in_rect(
                            surf,
                            eng,
                            Rect::new(tx, by.round() as i32, (right - tx + 1).max(10), lb.round() as i32),
                            line,
                            F_BODY,
                            scale,
                            FontRole::UiRegular,
                            fg_dim,
                            Align::Left,
                        );
                        by += lb;
                    }
                    if opened && !links.is_empty() {
                        let mut ly = by + 4.0;
                        if show_icon_box {
                            ly = ly.max((card.y + PAD + IMG + 4) as f32);
                        }
                        for (i, url) in links.iter().enumerate() {
                            let lr = Rect::new(tx, ly.round() as i32 + (i as i32) * LINK_H, (right - tx).max(10), LINK_H);
                            let lh_ = matches!(st.hover, Some(PanelHit::CardLink(u, idx)) if *u == uid && *idx == i);
                            let shown = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
                            let el = elide_logical(eng, shown, lr.w as f32, F_BODY, scale, FontRole::UiRegular);
                            let url_col = if modern {
                                if lh_ { mix_rgb(tok.accent, (255, 255, 255), 0.25) } else { tok.accent }
                            } else if lh_ {
                                look.url_hover
                            } else {
                                look.url
                            };
                            draw_text_in_rect(
                                surf,
                                eng,
                                lr,
                                &el,
                                F_BODY,
                                scale,
                                FontRole::UiRegular,
                                url_col,
                                Align::Left,
                            );
                        }
                    }
                    if let Some(val) = entry.value {
                        let py = card.bottom() - PAD - 3 - if buttons.is_empty() { 0 } else { BTN_H + 6 };
                        let pr = Rect::new(card.x + PAD, py, card.w - 2 * PAD, if modern { 5 } else { 4 }).to_phys(scale);
                        if modern {
                            let rp = pr.h / 2;
                            modern_ui::fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, rp, tok.card2);
                            let fw = (pr.w * val.clamp(0, 100)) / 100;
                            if fw > 0 {
                                modern_ui::fill_rounded_rect(surf, pr.x, pr.y, fw.max(pr.h).min(pr.w), pr.h, rp, tok.accent);
                            }
                        } else {
                            surf.fill_rect(pr.x, pr.y, pr.w, pr.h, look.btn);
                            surf.fill_rect(pr.x, pr.y, (pr.w * val.clamp(0, 100)) / 100, pr.h, look.accent);
                        }
                    }
                    if !buttons.is_empty() {
                        for (i, br) in card_button_rects(card, buttons.len(), modern).into_iter().enumerate() {
                            let (bkey, blabel) = &buttons[i];
                            let bh = matches!(st.hover, Some(PanelHit::CardBtn(u, k)) if *u == uid && k == bkey);
                            let pbr = br.to_phys(scale);
                            if modern {
                                let r_btn = ModernTokens::radius_px(tok.r_pill, pbr.w, pbr.h, scale);
                                let (bbg, bfg, b_role) = if i == 0 {
                                    let c = if bh {
                                        mix_rgb(tok.accent, (255, 255, 255), 0.14)
                                    } else {
                                        tok.accent
                                    };
                                    (c, tok.accent_ink, FontRole::UiBold)
                                } else {
                                    (if bh { tok.hover } else { tok.card2 }, tok.text, FontRole::UiRegular)
                                };
                                modern_ui::fill_rounded_rect(surf, pbr.x, pbr.y, pbr.w, pbr.h, r_btn, bbg);
                                if i > 0 {
                                    modern_ui::stroke_rounded_rect(
                                        surf,
                                        pbr.x,
                                        pbr.y,
                                        pbr.w,
                                        pbr.h,
                                        r_btn,
                                        edge_w,
                                        if bh { tok.border_strong } else { tok.border },
                                    );
                                }
                                let lbl = i18n::tr_dyn(blabel);
                                let el = elide_logical(eng, &lbl, (br.w - 16).max(10) as f32, F_TILE, scale, b_role);
                                draw_text_in_rect(
                                    surf,
                                    eng,
                                    Rect::new(br.x + 8, br.y, (br.w - 16).max(4), br.h),
                                    &el,
                                    F_TILE,
                                    scale,
                                    b_role,
                                    bfg,
                                    Align::Center,
                                );
                            } else {
                                surf.fill_rect(pbr.x, pbr.y, pbr.w, pbr.h, if bh { look.btn_hover } else { look.btn });
                                let lbl = i18n::tr_dyn(blabel);
                                let el = elide_logical(eng, &lbl, (br.w - 12).max(10) as f32, F_BODY, scale, FontRole::UiRegular);
                                draw_text_in_rect(
                                    surf,
                                    eng,
                                    Rect::new(br.x + 6, br.y, (br.w - 12).max(4), br.h),
                                    &el,
                                    F_BODY,
                                    scale,
                                    FontRole::UiRegular,
                                    look.text,
                                    Align::Center,
                                );
                            }
                        }
                    }
                    if st.sel == Some(uid) {
                        if modern {
                            let r_card = ModernTokens::radius_px(tok.r_card, pcard.w, pcard.h, scale);
                            modern_ui::stroke_rounded_rect(surf, pcard.x, pcard.y, pcard.w, pcard.h, r_card, s(2).max(2), tok.accent);
                        } else {
                            surf.stroke_rect(pcard.x, pcard.y, pcard.w, pcard.h, s(1).max(1), look.text);
                        }
                    }
                }
            }
        }

        // Scrollbar
        if let Some(ref sb) = lay.scrollbar {
            let wide = matches!(st.hover, Some(PanelHit::Scrollbar)) || st.sb_drag;
            let sw = if wide { 6 } else { SB_W };
            if modern {
                let psb = Rect::new(st.width - sw - 3, sb.thumb_y, sw, sb.thumb_h).to_phys(scale);
                modern_ui::fill_rounded_rect(
                    surf,
                    psb.x,
                    psb.y,
                    psb.w,
                    psb.h,
                    psb.w / 2,
                    if wide { tok.muted } else { tok.border_strong },
                );
            } else {
                let psb = Rect::new(st.width - sw - 1, sb.thumb_y, sw, sb.thumb_h).to_phys(scale);
                surf.fill_rect(psb.x, psb.y, psb.w, psb.h, look.sb);
            }
        }
    }

    // 2. Top opaque/glass region (clips scrolled cards above view_rect cleanly!)
    if let Some(g) = glass_bg.filter(|_| use_glass) {
        g.blit_rect_into(surf, 0, 0, pw, s(vr.y));
    } else if modern {
        surf.fill_rect(0, 0, pw, s(vr.y), tok.canvas);
    } else {
        surf.fill_rect(edge_w, 0, pw - edge_w, s(vr.y), look.bg);
    }

    // Header: clock, date, room glance, system load, Keep Awake pill
    draw_text_in_rect(
        surf,
        eng,
        Rect::new(TILE_SIDE + 2, 6, 150, 34),
        &now_hhmm(),
        F_CLOCK,
        scale,
        if modern { FontRole::UiBold } else { FontRole::UiRegular },
        if modern { tok.text } else { look.text },
        Align::Left,
    );
    draw_text_in_rect(
        surf,
        eng,
        Rect::new(TILE_SIDE + 2, 38, 220, 18),
        &now_date_line(),
        F_LINK,
        scale,
        FontRole::UiRegular,
        if modern { tok.muted } else { look.dim },
        Align::Left,
    );
    if let Some(lr) = lay.load_rect {
        let ltxt = load_text(st.load);
        let hov_load = matches!(st.hover, Some(PanelHit::Load));
        let col = if modern {
            if hov_load { tok.text } else { tok.muted }
        } else if hov_load {
            look.text
        } else {
            look.dim
        };
        draw_text_in_rect(
            surf,
            eng,
            lr,
            &ltxt,
            if modern { F_SMALL } else { F_LINK },
            scale,
            FontRole::UiRegular,
            col,
            Align::Left,
        );
    }
    let mut gparts = Vec::new();
    if let Some(t) = st.glance.temp {
        gparts.push(format!("{t:.1} °C"));
    }
    if let Some(hm) = st.glance.hum {
        gparts.push(format!("{hm:.0} %"));
    }
    if let Some(c) = st.glance.co2 {
        gparts.push(format!("{c:.0} ppm"));
    }
    if !gparts.is_empty() {
        let warn = st.glance.co2.unwrap_or(0.0) >= 1000.0;
        let gcol = if modern {
            if warn { tok.warning } else { tok.muted }
        } else if warn {
            look.warn
        } else {
            look.dim
        };
        draw_text_in_rect(
            surf,
            eng,
            Rect::new(st.width - TILE_SIDE - 230, 38, 230, 18),
            &gparts.join("   "),
            F_LINK,
            scale,
            FontRole::UiRegular,
            gcol,
            Align::Right,
        );
    }

    // Keep Awake (Caffeine) pill
    let ar = lay.awake_rect;
    let dr = lay.awake_drop_rect;
    let hot_main = matches!(st.hover, Some(PanelHit::Awake));
    let hot_drop = matches!(st.hover, Some(PanelHit::AwakeDrop));
    let par = ar.to_phys(scale);
    let pill_fg = if modern {
        let r_pill = ModernTokens::radius_px(tok.r_pill, par.w, par.h, scale);
        let (pill_bg, pill_border, fg) = if st.awake {
            let bg = if hot_main || hot_drop {
                mix_rgb(tok.accent, (255, 255, 255), 0.12)
            } else {
                tok.accent
            };
            (bg, bg, tok.accent_ink)
        } else {
            (
                if hot_main || hot_drop { tok.hover } else { tok.card },
                if hot_main || hot_drop { tok.border_strong } else { tok.border },
                tok.text,
            )
        };
        modern_ui::fill_rounded_rect(surf, par.x, par.y, par.w, par.h, r_pill, pill_bg);
        modern_ui::stroke_rounded_rect(surf, par.x, par.y, par.w, par.h, r_pill, edge_w, pill_border);
        if hot_drop {
            let pdr = Rect::new(dr.x + 1, dr.y + 3, dr.w - 4, dr.h - 6).to_phys(scale);
            let r_dr = ModernTokens::radius_px(tok.r_pill, pdr.w, pdr.h, scale);
            modern_ui::fill_rounded_rect(
                surf,
                pdr.x,
                pdr.y,
                pdr.w,
                pdr.h,
                r_dr,
                mix_rgb(pill_bg, fg, 0.14),
            );
        }
        fg
    } else {
        let (pill_bg, fg) = if st.awake {
            (
                if hot_main || hot_drop { look.accent_hover } else { look.accent },
                look.on_accent,
            )
        } else {
            (
                if hot_main || hot_drop { look.tile_hover } else { look.tile },
                look.text,
            )
        };
        draw_rounded_rect(surf, par.x, par.y, par.w, par.h, 12.0 * scale, Some(pill_bg), None);
        if hot_drop {
            let pdr = Rect::new(dr.x + 1, dr.y + 2, dr.w - 3, dr.h - 4).to_phys(scale);
            draw_rounded_rect(
                surf,
                pdr.x,
                pdr.y,
                pdr.w,
                pdr.h,
                9.0 * scale,
                Some(if st.awake { look.accent_down } else { look.btn_hover }),
                None,
            );
        }
        fg
    };
    draw_icon(
        surf,
        "coffee",
        sf((ar.x + if modern { 16 } else { 14 }) as f32),
        sf(ar.cy()),
        13.0,
        pill_fg,
        scale,
    );
    let albl = awake_label(st.awake, st.awake_until, st.now);
    let albl_x = ar.x + if modern { 26 } else { 24 };
    draw_text_in_rect(
        surf,
        eng,
        Rect::new(albl_x, ar.y, (dr.x - albl_x).max(10), ar.h),
        &albl,
        F_SMALL,
        scale,
        FontRole::UiRegular,
        pill_fg,
        Align::Left,
    );
    draw_icon(
        surf,
        "chevron_down",
        sf(dr.cx()),
        sf(dr.cy()),
        9.0,
        pill_fg,
        scale,
    );

    // Optional Auto-Focus status pill ("Focus Mode active")
    if let Some(fr) = lay.focus_pill_rect {
        let pfr = fr.to_phys(scale);
        let fg = if modern {
            let r_pill = ModernTokens::radius_px(tok.r_pill, pfr.w, pfr.h, scale);
            let bg = tok.accent_soft;
            let fg = theme::ensure_visible_on_bg(tok.accent, bg, 4.5);
            modern_ui::fill_rounded_rect(surf, pfr.x, pfr.y, pfr.w, pfr.h, r_pill, bg);
            modern_ui::stroke_rounded_rect(surf, pfr.x, pfr.y, pfr.w, pfr.h, r_pill, edge_w, tok.accent);
            fg
        } else {
            draw_rounded_rect(surf, pfr.x, pfr.y, pfr.w, pfr.h, 12.0 * scale, Some(look.accent), None);
            look.on_accent
        };
        draw_icon(
            surf,
            "dnd",
            sf((fr.x + 14) as f32),
            sf(fr.cy()),
            12.0,
            fg,
            scale,
        );
        draw_text_in_rect(
            surf,
            eng,
            Rect::new(fr.x + 26, fr.y, (fr.w - 34).max(10), fr.h),
            i18n::tr("Focus Mode active"),
            F_SMALL,
            scale,
            FontRole::UiBold,
            fg,
            Align::Left,
        );
    }

    // Volume slider row
    let muted = st.volume.is_some_and(|(_, m)| m);
    if matches!(st.hover, Some(PanelHit::Speaker)) {
        let ps = lay.speaker_rect.to_phys(scale);
        if modern {
            let rp = ModernTokens::radius_px(tok.r_pill, ps.w, ps.h, scale);
            modern_ui::fill_rounded_rect(surf, ps.x, ps.y, ps.w, ps.h, rp, tok.hover);
            modern_ui::stroke_rounded_rect(surf, ps.x, ps.y, ps.w, ps.h, rp, edge_w, tok.border);
        } else {
            surf.fill_rect(ps.x, ps.y, ps.w, ps.h, look.tile_hover);
        }
    }
    draw_icon(
        surf,
        if muted { "speaker_off" } else { "speaker" },
        sf(lay.speaker_rect.cx()),
        sf(lay.speaker_rect.cy()),
        18.0,
        if st.volume.is_some() {
            if modern { tok.text } else { look.text }
        } else if modern {
            tok.muted
        } else {
            look.disabled
        },
        scale,
    );
    let vol_v = st.volume.map(|(v, _)| v.min(1.0)).unwrap_or(0.0);
    let vol_hot = matches!(st.hover, Some(PanelHit::Vol)) || matches!(st.drag, Some(PanelHit::Vol));
    if modern {
        paint_slider_modern(
            surf,
            lay.vol_track,
            vol_v,
            st.volume.is_some(),
            vol_hot,
            muted,
            tok,
            scale,
        );
    } else {
        paint_slider(
            surf,
            lay.vol_track,
            vol_v,
            st.volume.is_some(),
            vol_hot,
            muted,
            look,
            scale,
        );
    }
    if st.volume.is_some() {
        let vtxt = format!("{}", (vol_v * 100.0).round() as i32);
        draw_text_in_rect(
            surf,
            eng,
            Rect::new(lay.vol_track.right() + 8, lay.vol_y, 36, SL_H),
            &vtxt,
            F_HEAD,
            scale,
            FontRole::UiRegular,
            if modern { tok.text } else { look.text },
            Align::Right,
        );
    }
    if matches!(st.hover, Some(PanelHit::MixChev)) {
        let pc = lay.mixchev_rect.to_phys(scale);
        if modern {
            let rp = ModernTokens::radius_px(tok.r_pill, pc.w, pc.h, scale);
            modern_ui::fill_rounded_rect(surf, pc.x, pc.y, pc.w, pc.h, rp, tok.hover);
            modern_ui::stroke_rounded_rect(surf, pc.x, pc.y, pc.w, pc.h, rp, edge_w, tok.border);
        } else {
            surf.fill_rect(pc.x, pc.y, pc.w, pc.h, look.tile_hover);
        }
    }
    draw_icon(
        surf,
        if st.mixer_open { "chevron_up" } else { "chevron_down" },
        sf(lay.mixchev_rect.cx()),
        sf(lay.mixchev_rect.cy()),
        10.0,
        if modern { tok.text } else { look.text },
        scale,
    );

    // Optional Per-App Mixer
    if st.mixer_open {
        if modern {
            if let (Some((_, _, first_r)), Some((_, _, last_r))) =
                (lay.mix_rows.first(), lay.mix_rows.last())
            {
                let mbox = Rect::new(
                    TILE_SIDE,
                    first_r.y,
                    st.width - 2 * TILE_SIDE,
                    (last_r.bottom() - first_r.y + 4).max(20),
                )
                .to_phys(scale);
                let rm = ModernTokens::radius_px(tok.r_card, mbox.w, mbox.h, scale);
                modern_ui::fill_rounded_rect(surf, mbox.x, mbox.y, mbox.w, mbox.h, rm, tok.sidebar);
                modern_ui::stroke_rounded_rect(surf, mbox.x, mbox.y, mbox.w, mbox.h, rm, edge_w, tok.border);
            }
        }
        for (kind, id, r) in &lay.mix_rows {
            if let Some(lbl) = kind.strip_prefix("label:") {
                let lbl_tr = i18n::tr_dyn(lbl);
                draw_text_in_rect(
                    surf,
                    eng,
                    Rect::new(r.x + 8, r.y, r.w - 8, r.h),
                    &lbl_tr,
                    F_SMALL,
                    scale,
                    if modern { FontRole::UiBold } else { FontRole::UiRegular },
                    if modern { tok.muted } else { look.dim },
                    Align::Left,
                );
            } else if kind == "none" {
                draw_text_in_rect(
                    surf,
                    eng,
                    Rect::new(r.x + 8, r.y, r.w - 8, r.h),
                    i18n::tr("No app is playing sound"),
                    F_BODY,
                    scale,
                    FontRole::UiRegular,
                    if modern { tok.muted } else { look.disabled },
                    Align::Left,
                );
            } else if let Some(sname) = kind.strip_prefix("sink:") {
                if let Some(sink) = st.mixer.sinks.iter().find(|s| s.name == sname) {
                    if matches!(st.hover, Some(PanelHit::Sink(n)) if n == sname) {
                        let pr = r.to_phys(scale);
                        if modern {
                            let ri = ModernTokens::radius_px(tok.r_input, pr.w, pr.h, scale);
                            modern_ui::fill_rounded_rect(surf, pr.x + s(4), pr.y, (pr.w - s(8)).max(4), pr.h, ri, tok.hover);
                        } else {
                            surf.fill_rect(pr.x, pr.y, pr.w, pr.h, look.card_hover);
                        }
                    }
                    let cx = sf((r.x + 16) as f32);
                    let cy = sf(r.cy());
                    let ring_col = if modern {
                        if sink.default { tok.accent } else { tok.border_strong }
                    } else {
                        look.text
                    };
                    draw_circle(surf, cx, cy, sf(6.0), None, Some((ring_col, sf(1.2))));
                    if sink.default {
                        draw_circle(
                            surf,
                            cx,
                            cy,
                            sf(3.5),
                            Some(if modern { tok.accent } else { look.accent }),
                            None,
                        );
                    }
                    let el = elide_logical(eng, &sink.label, (r.w - 36) as f32, F_BODY, scale, FontRole::UiRegular);
                    draw_text_in_rect(
                        surf,
                        eng,
                        Rect::new(r.x + 30, r.y, r.w - 34, r.h),
                        &el,
                        F_BODY,
                        scale,
                        FontRole::UiRegular,
                        if modern { tok.text } else { look.text },
                        Align::Left,
                    );
                }
            } else if kind.starts_with("app:") {
                if let Some(app) = st.mixer.apps.iter().find(|a| a.id == *id) {
                    let el = elide_logical(eng, &app.name, 116.0, F_BODY, scale, FontRole::UiRegular);
                    let hov_app = matches!(st.hover, Some(PanelHit::AppName(aid)) if *aid == app.id);
                    let col = if app.muted {
                        if modern { tok.muted } else { look.disabled }
                    } else if hov_app {
                        if modern { tok.accent } else { look.link_hover }
                    } else if modern {
                        tok.text
                    } else {
                        look.text
                    };
                    draw_text_in_rect(
                        surf,
                        eng,
                        Rect::new(r.x + 8, r.y, 116, r.h),
                        &el,
                        F_BODY,
                        scale,
                        FontRole::UiRegular,
                        col,
                        Align::Left,
                    );
                    let tr = app_track(*r);
                    let v = app.volume.min(1.0);
                    let ahot = matches!(st.hover, Some(PanelHit::AppVol(aid)) if *aid == app.id)
                        || matches!(st.drag, Some(PanelHit::AppVol(aid)) if *aid == app.id);
                    if modern {
                        paint_slider_modern(surf, tr, v, true, ahot, app.muted, tok, scale);
                    } else {
                        paint_slider(surf, tr, v, true, ahot, app.muted, look, scale);
                    }
                    let ptxt = format!("{}", (v * 100.0).round() as i32);
                    draw_text_in_rect(
                        surf,
                        eng,
                        Rect::new(tr.right() + 6, r.y, 34, r.h),
                        &ptxt,
                        F_BODY,
                        scale,
                        FontRole::UiRegular,
                        if modern { tok.text } else { look.text },
                        Align::Right,
                    );
                }
            }
        }
    }

    // Optional Now Playing (MPRIS) card
    if let (Some(m), Some(mr)) = (st.media, lay.media_rect) {
        let pmr = mr.to_phys(scale);
        let mhov = matches!(st.hover, Some(PanelHit::Media));
        let ar = Rect::new(mr.x + 8, mr.y + 8, 56, 56);
        let par = ar.to_phys(scale);
        if modern {
            let r_m = ModernTokens::radius_px(tok.r_card, pmr.w, pmr.h, scale);
            if mhov {
                let mbg = if tok.is_light { tok.hover } else { mix_rgb(tok.card, tok.hover, 0.65) };
                modern_ui::fill_rounded_rect(surf, pmr.x, pmr.y, pmr.w, pmr.h, r_m, mbg);
                modern_ui::stroke_rounded_rect(surf, pmr.x, pmr.y, pmr.w, pmr.h, r_m, edge_w, tok.border_strong);
            } else {
                modern_ui::draw_card(surf, pmr.x, pmr.y, pmr.w, pmr.h, scale, tok);
            }
            let r_art = ModernTokens::radius_px(tok.r_input, par.w, par.h, scale);
            modern_ui::fill_rounded_rect(surf, par.x, par.y, par.w, par.h, r_art, tok.card2);
            modern_ui::stroke_rounded_rect(surf, par.x, par.y, par.w, par.h, r_art, edge_w, tok.border);
        } else {
            surf.fill_rect(pmr.x, pmr.y, pmr.w, pmr.h, if mhov { look.card_hover } else { look.card });
            surf.fill_rect(par.x, par.y, par.w, par.h, look.tile);
        }
        let mut drew_art = false;
        if let Some(art_p) = media_art_path(&m.art) {
            if let Some(art_s) = art_p.to_str() {
                let art_px = (56.0 * scale).round() as u32;
                if let Some(pm) = icon_loader.load(art_s, art_px) {
                    let ix = par.x + (par.w - pm.w as i32) / 2;
                    let iy = par.y + (par.h - pm.h as i32) / 2;
                    blit_icon_pixmap(surf, ix, iy, pm);
                    drew_art = true;
                }
            }
        }
        if !drew_art {
            draw_icon(
                surf,
                "note",
                sf(ar.cx()),
                sf(ar.cy()),
                26.0,
                if modern { tok.accent } else { look.dim },
                scale,
            );
        }
        let tx = ar.right() + 13;
        let bx0 = lay.media_btns.first().map(|(_, r)| r.x).unwrap_or(mr.right());
        let tw = (bx0 - tx - 8).max(20);
        let t_el = elide_logical(eng, &m.title, tw as f32, F_TITLE, scale, FontRole::UiBold);
        draw_text_in_rect(
            surf,
            eng,
            Rect::new(tx, mr.y + 14, tw, 20),
            &t_el,
            F_TITLE,
            scale,
            FontRole::UiBold,
            if modern { tok.text } else { look.text },
            Align::Left,
        );
        let sub = if !m.artist.is_empty() && !m.name.is_empty() {
            format!("{} · {}", m.artist, m.name)
        } else if !m.artist.is_empty() {
            m.artist.clone()
        } else {
            m.name.clone()
        };
        let s_el = elide_logical(eng, &sub, tw as f32, F_BODY, scale, FontRole::UiRegular);
        draw_text_in_rect(
            surf,
            eng,
            Rect::new(tx, mr.y + 36, tw, 20),
            &s_el,
            F_BODY,
            scale,
            FontRole::UiRegular,
            if modern { tok.muted } else { look.dim },
            Align::Left,
        );
        let playing = m.status == "Playing";
        for (h, rr) in &lay.media_btns {
            let (ok, ic) = match h {
                PanelHit::MediaPrev => (m.can_prev, "prev"),
                PanelHit::MediaNext => (m.can_next, "next"),
                _ => (m.can_play, if playing { "pause" } else { "play" }),
            };
            let pr = rr.to_phys(scale);
            let is_hov = ok && st.hover.as_ref() == Some(h);
            if modern {
                let rp = ModernTokens::radius_px(tok.r_pill, pr.w, pr.h, scale);
                if is_hov {
                    modern_ui::fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, rp, tok.hover);
                    modern_ui::stroke_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, rp, edge_w, tok.border_strong);
                } else if matches!(h, PanelHit::MediaPlay) && ok {
                    modern_ui::fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, rp, tok.card2);
                    modern_ui::stroke_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, rp, edge_w, tok.border);
                }
            } else if is_hov {
                surf.fill_rect(pr.x, pr.y, pr.w, pr.h, look.btn_hover);
            }
            draw_icon(
                surf,
                ic,
                sf(rr.cx()),
                sf(rr.cy()),
                14.0,
                if ok {
                    if modern { tok.text } else { look.text }
                } else if modern {
                    tok.muted
                } else {
                    look.disabled
                },
                scale,
            );
        }
    }

    // Notifications list header row
    let y0 = lay.head_y;
    if !st.filter.is_empty() {
        draw_icon(
            surf,
            "search",
            sf((TILE_SIDE + 9) as f32),
            sf(y0 as f32 + HEAD_H as f32 * 0.5),
            14.0,
            if modern { tok.accent } else { look.text },
            scale,
        );
        let el = elide_logical(eng, st.filter, 170.0, F_LINK, scale, FontRole::UiRegular);
        draw_text_in_rect(
            surf,
            eng,
            Rect::new(TILE_SIDE + 24, y0, 170, HEAD_H),
            &el,
            F_LINK,
            scale,
            FontRole::UiRegular,
            if modern { tok.text } else { look.text },
            Align::Left,
        );
    } else if lay.rows.iter().any(|r| matches!(r.kind, RowKind::Group { .. })) {
        draw_text_in_rect(
            surf,
            eng,
            Rect::new(TILE_SIDE + 2, y0, 170, HEAD_H),
            i18n::tr("Notifications"),
            F_LINK,
            scale,
            if modern { FontRole::UiBold } else { FontRole::UiRegular },
            if modern { tok.muted } else { look.dim },
            Align::Left,
        );
    }
    let hov_manage = matches!(st.hover, Some(PanelHit::Manage));
    if modern {
        let pm = lay.manage_rect.to_phys(scale);
        let r_m = ModernTokens::radius_px(tok.r_pill, pm.w, pm.h, scale);
        modern_ui::fill_rounded_rect(
            surf,
            pm.x,
            pm.y,
            pm.w,
            pm.h,
            r_m,
            if hov_manage { tok.hover } else { tok.card },
        );
        modern_ui::stroke_rounded_rect(
            surf,
            pm.x,
            pm.y,
            pm.w,
            pm.h,
            r_m,
            edge_w,
            if hov_manage { tok.border_strong } else { tok.border },
        );
    } else if hov_manage {
        let pm = lay.manage_rect.to_phys(scale);
        surf.fill_rect(pm.x, pm.y, pm.w, pm.h, look.tile_hover);
    }
    draw_icon(
        surf,
        "settings",
        sf(lay.manage_rect.cx()),
        sf(lay.manage_rect.cy()),
        15.0,
        if modern { tok.text } else { look.text },
        scale,
    );
    if st.undo_n > 0 {
        let hov_u = matches!(st.hover, Some(PanelHit::Undo));
        if modern {
            let pu = lay.undo_rect.to_phys(scale);
            let r_u = ModernTokens::radius_px(tok.r_pill, pu.w, pu.h, scale);
            modern_ui::fill_rounded_rect(
                surf,
                pu.x,
                pu.y,
                pu.w,
                pu.h,
                r_u,
                if hov_u { tok.accent } else { tok.accent_soft },
            );
            modern_ui::stroke_rounded_rect(surf, pu.x, pu.y, pu.w, pu.h, r_u, edge_w, tok.accent);
            draw_text_in_rect(
                surf,
                eng,
                lay.undo_rect,
                i18n::tr("Undo"),
                F_SMALL,
                scale,
                FontRole::UiBold,
                if hov_u { tok.accent_ink } else { tok.accent },
                Align::Center,
            );
        } else {
            let col = if hov_u { look.url_hover } else { look.url };
            draw_text_in_rect(surf, eng, lay.undo_rect, i18n::tr("Undo"), F_LINK, scale, FontRole::UiRegular, col, Align::Right);
        }
    } else if !st.filter.is_empty() {
        let hov_sp = matches!(st.hover, Some(PanelHit::SearchPc));
        if modern {
            let psp = lay.searchpc_rect.to_phys(scale);
            let r_sp = ModernTokens::radius_px(tok.r_pill, psp.w, psp.h, scale);
            modern_ui::fill_rounded_rect(
                surf,
                psp.x,
                psp.y,
                psp.w,
                psp.h,
                r_sp,
                if hov_sp { tok.accent } else { tok.accent_soft },
            );
            modern_ui::stroke_rounded_rect(surf, psp.x, psp.y, psp.w, psp.h, r_sp, edge_w, tok.accent);
            draw_text_in_rect(
                surf,
                eng,
                lay.searchpc_rect,
                i18n::tr("Search PC"),
                F_SMALL,
                scale,
                FontRole::UiBold,
                if hov_sp { tok.accent_ink } else { tok.accent },
                Align::Center,
            );
        } else {
            let col = if hov_sp { look.url_hover } else { look.url };
            draw_text_in_rect(
                surf,
                eng,
                lay.searchpc_rect,
                i18n::tr("Search PC"),
                F_LINK,
                scale,
                FontRole::UiRegular,
                col,
                Align::Right,
            );
        }
    }
    if !lay.rows.is_empty() {
        let hov_cl = matches!(st.hover, Some(PanelHit::ClearAll));
        if modern {
            let pcl = lay.clear_rect.to_phys(scale);
            let r_cl = ModernTokens::radius_px(tok.r_pill, pcl.w, pcl.h, scale);
            modern_ui::fill_rounded_rect(
                surf,
                pcl.x,
                pcl.y,
                pcl.w,
                pcl.h,
                r_cl,
                if hov_cl { tok.hover } else { tok.card },
            );
            modern_ui::stroke_rounded_rect(
                surf,
                pcl.x,
                pcl.y,
                pcl.w,
                pcl.h,
                r_cl,
                edge_w,
                if hov_cl { tok.border_strong } else { tok.border },
            );
            draw_text_in_rect(
                surf,
                eng,
                lay.clear_rect,
                i18n::tr("Clear all"),
                F_SMALL,
                scale,
                FontRole::UiRegular,
                tok.text,
                Align::Center,
            );
        } else {
            let col = if hov_cl { look.link_hover } else { look.link };
            draw_text_in_rect(
                surf,
                eng,
                lay.clear_rect,
                i18n::tr("Clear all"),
                F_LINK,
                scale,
                FontRole::UiRegular,
                col,
                Align::Right,
            );
        }
    }

    // 3. Bottom Quick Actions Dock (opaque/glass overpaint + subtle divider line)
    let bs_p = s(lay.bottom_start);
    if let Some(g) = glass_bg.filter(|_| use_glass) {
        g.blit_rect_into(surf, 0, bs_p, pw, ph - bs_p);
        let div_col = if tok.is_light { (24, 30, 42, 42) } else { (255, 255, 255, 40) };
        nfua_common_rs::glass::blend_rect_rgba(
            surf,
            if modern { s(TILE_SIDE) } else { edge_w },
            bs_p,
            if modern { pw - s(2 * TILE_SIDE) } else { pw - edge_w },
            edge_w,
            div_col,
        );
    } else if modern {
        surf.fill_rect(0, bs_p, pw, ph - bs_p, tok.canvas);
        surf.fill_rect(s(TILE_SIDE), bs_p, pw - s(2 * TILE_SIDE), edge_w, tok.border);
    } else {
        surf.fill_rect(edge_w, bs_p, pw - edge_w, ph - bs_p, look.bg);
        surf.fill_rect(edge_w, bs_p, pw - edge_w, edge_w, look.edge);
    }

    // Optional inline Wi-Fi AP / Bluetooth Device picker sub-panel
    if let Some(sr) = lay.sub_rect {
        let psr = sr.to_phys(scale);
        if modern {
            let r_sub = ModernTokens::radius_px(tok.r_card, psr.w, psr.h, scale);
            modern_ui::fill_rounded_rect(surf, psr.x, psr.y, psr.w, psr.h, r_sub, tok.sidebar);
            modern_ui::stroke_rounded_rect(surf, psr.x, psr.y, psr.w, psr.h, r_sub, edge_w, tok.border);
        } else {
            surf.fill_rect(psr.x, psr.y, psr.w, psr.h, look.card);
            surf.stroke_rect(psr.x, psr.y, psr.w, psr.h, edge_w, look.edge);
        }

        let (sub_title, powered) = match st.sub_panel {
            SubPanel::Wifi => (i18n::tr("Wi-Fi"), st.wifi.powered),
            SubPanel::Bluetooth => (i18n::tr("Bluetooth"), st.bt.powered),
            SubPanel::None => ("", false),
        };
        draw_text_in_rect(
            surf,
            eng,
            Rect::new(sr.x + 10, sr.y, 130, SUB_HEAD_H),
            sub_title,
            F_HEAD,
            scale,
            FontRole::UiBold,
            if modern { tok.text } else { look.text },
            Align::Left,
        );

        // Power toggle button
        let ppw = lay.sub_power_rect.to_phys(scale);
        let hov_pw = matches!(st.hover, Some(PanelHit::SubPower));
        if modern {
            let rp = ModernTokens::radius_px(tok.r_pill, ppw.w, ppw.h, scale);
            let bg = if powered {
                if hov_pw { mix_rgb(tok.accent, (255, 255, 255), 0.12) } else { tok.accent }
            } else if hov_pw {
                tok.hover
            } else {
                tok.card
            };
            modern_ui::fill_rounded_rect(surf, ppw.x, ppw.y, ppw.w, ppw.h, rp, bg);
            modern_ui::stroke_rounded_rect(surf, ppw.x, ppw.y, ppw.w, ppw.h, rp, edge_w, if powered { bg } else { tok.border });
        } else {
            let bg = if powered {
                if hov_pw { look.accent_hover } else { look.accent }
            } else if hov_pw {
                look.btn_hover
            } else {
                look.btn
            };
            surf.fill_rect(ppw.x, ppw.y, ppw.w, ppw.h, bg);
        }
        draw_text_in_rect(
            surf,
            eng,
            lay.sub_power_rect,
            if powered { i18n::tr("On") } else { i18n::tr("Off") },
            F_SMALL,
            scale,
            FontRole::UiBold,
            if powered {
                if modern { tok.accent_ink } else { look.on_accent }
            } else if modern {
                tok.text
            } else {
                look.text
            },
            Align::Center,
        );

        // Refresh button
        if matches!(st.hover, Some(PanelHit::SubRefresh)) {
            let pr = lay.sub_refresh_rect.to_phys(scale);
            if modern {
                let rp = ModernTokens::radius_px(tok.r_pill, pr.w, pr.h, scale);
                modern_ui::fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, rp, tok.hover);
            } else {
                surf.fill_rect(pr.x, pr.y, pr.w, pr.h, look.btn_hover);
            }
        }
        draw_text_in_rect(
            surf,
            eng,
            lay.sub_refresh_rect,
            "\u{21BB}",
            F_BODY,
            scale,
            FontRole::UiRegular,
            if modern { tok.text } else { look.text },
            Align::Center,
        );

        // Close button
        if matches!(st.hover, Some(PanelHit::SubClose)) {
            let pc = lay.sub_close_rect.to_phys(scale);
            if modern {
                let rp = ModernTokens::radius_px(tok.r_pill, pc.w, pc.h, scale);
                modern_ui::fill_rounded_rect(surf, pc.x, pc.y, pc.w, pc.h, rp, tok.hover);
            } else {
                surf.fill_rect(pc.x, pc.y, pc.w, pc.h, look.btn_hover);
            }
        }
        draw_icon(
            surf,
            "close",
            sf(lay.sub_close_rect.cx()),
            sf(lay.sub_close_rect.cy()),
            10.0,
            if modern { tok.text } else { look.text },
            scale,
        );

        // Sub-panel body rows
        if !powered {
            let msg = match st.sub_panel {
                SubPanel::Wifi => i18n::tr("Wi-Fi is off"),
                SubPanel::Bluetooth => i18n::tr("Bluetooth is off"),
                SubPanel::None => "",
            };
            draw_text_in_rect(
                surf,
                eng,
                Rect::new(sr.x + 12, sr.y + SUB_HEAD_H, sr.w - 24, SUB_ROW_H),
                msg,
                F_BODY,
                scale,
                FontRole::UiRegular,
                if modern { tok.muted } else { look.dim },
                Align::Left,
            );
        } else if lay.sub_rows.is_empty() {
            let msg = match st.sub_panel {
                SubPanel::Wifi => i18n::tr("No networks found"),
                SubPanel::Bluetooth => i18n::tr("No paired devices"),
                SubPanel::None => "",
            };
            draw_text_in_rect(
                surf,
                eng,
                Rect::new(sr.x + 12, sr.y + SUB_HEAD_H, sr.w - 24, SUB_ROW_H),
                msg,
                F_BODY,
                scale,
                FontRole::UiRegular,
                if modern { tok.muted } else { look.disabled },
                Align::Left,
            );
        } else {
            for (k, r) in &lay.sub_rows {
                let pr = r.to_phys(scale);
                if let Some(ssid) = k.strip_prefix("wifi:") {
                    if let Some(ap) = st.wifi.aps.iter().find(|a| a.ssid == ssid) {
                        let hov = matches!(st.hover, Some(PanelHit::WifiApRow(s)) if s == ssid);
                        if hov {
                            if modern {
                                let ri = ModernTokens::radius_px(tok.r_input, pr.w, pr.h, scale);
                                modern_ui::fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, ri, tok.hover);
                            } else {
                                surf.fill_rect(pr.x, pr.y, pr.w, pr.h, look.card_hover);
                            }
                        }
                        draw_icon(
                            surf,
                            "wifi",
                            sf((r.x + 16) as f32),
                            sf(r.cy()),
                            16.0,
                            if ap.active {
                                if modern { tok.accent } else { look.accent }
                            } else if modern {
                                tok.text
                            } else {
                                look.text
                            },
                            scale,
                        );
                        let btn_lbl = if ap.active {
                            i18n::tr("Disconnect")
                        } else {
                            i18n::tr("Connect")
                        };
                        let btn_w = 82.max(
                            text_w_logical(eng, btn_lbl, F_SMALL, scale, FontRole::UiRegular).ceil() as i32 + 16,
                        );
                        let tw = (r.w - 38 - btn_w - 8).max(40);
                        let name_el = elide_logical(eng, &ap.ssid, tw as f32, F_BODY, scale, FontRole::UiRegular);
                        draw_text_in_rect(
                            surf,
                            eng,
                            Rect::new(r.x + 34, r.y + 4, tw, 18),
                            &name_el,
                            F_BODY,
                            scale,
                            if ap.active { FontRole::UiBold } else { FontRole::UiRegular },
                            if modern { tok.text } else { look.text },
                            Align::Left,
                        );
                        let sub = format!(
                            "{}{} · {}%",
                            if ap.active { i18n::tr("Connected") } else { i18n::tr("Available") },
                            if ap.secure { i18n::tr(" · Secured") } else { "" },
                            ap.signal
                        );
                        draw_text_in_rect(
                            surf,
                            eng,
                            Rect::new(r.x + 34, r.y + 22, tw, 16),
                            &sub,
                            F_SMALL,
                            scale,
                            FontRole::UiRegular,
                            if ap.active {
                                if modern { tok.accent } else { look.link }
                            } else if modern {
                                tok.muted
                            } else {
                                look.dim
                            },
                            Align::Left,
                        );
                        let br = Rect::new(r.right() - btn_w - 4, r.y + (r.h - 24) / 2, btn_w, 24);
                        let pbr = br.to_phys(scale);
                        if modern {
                            let rb = ModernTokens::radius_px(tok.r_input, pbr.w, pbr.h, scale);
                            modern_ui::fill_rounded_rect(surf, pbr.x, pbr.y, pbr.w, pbr.h, rb, if hov { tok.card2 } else { tok.card });
                            modern_ui::stroke_rounded_rect(surf, pbr.x, pbr.y, pbr.w, pbr.h, rb, edge_w, tok.border);
                        } else {
                            surf.fill_rect(pbr.x, pbr.y, pbr.w, pbr.h, if hov { look.btn_hover } else { look.btn });
                        }
                        draw_text_in_rect(
                            surf,
                            eng,
                            br,
                            btn_lbl,
                            F_SMALL,
                            scale,
                            FontRole::UiRegular,
                            if modern { tok.text } else { look.text },
                            Align::Center,
                        );
                    }
                } else if let Some(addr) = k.strip_prefix("bt:") {
                    if let Some(dev) = st.bt.devices.iter().find(|d| d.address == addr) {
                        let hov = matches!(st.hover, Some(PanelHit::BtDevRow(a)) if a == addr);
                        if hov {
                            if modern {
                                let ri = ModernTokens::radius_px(tok.r_input, pr.w, pr.h, scale);
                                modern_ui::fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, ri, tok.hover);
                            } else {
                                surf.fill_rect(pr.x, pr.y, pr.w, pr.h, look.card_hover);
                            }
                        }
                        draw_icon(
                            surf,
                            "bluetooth",
                            sf((r.x + 16) as f32),
                            sf(r.cy()),
                            16.0,
                            if dev.connected {
                                if modern { tok.accent } else { look.accent }
                            } else if modern {
                                tok.text
                            } else {
                                look.text
                            },
                            scale,
                        );
                        let btn_lbl = if dev.connected {
                            i18n::tr("Disconnect")
                        } else {
                            i18n::tr("Connect")
                        };
                        let btn_w = 82.max(
                            text_w_logical(eng, btn_lbl, F_SMALL, scale, FontRole::UiRegular).ceil() as i32 + 16,
                        );
                        let tw = (r.w - 38 - btn_w - 8).max(40);
                        let name_el = elide_logical(eng, &dev.name, tw as f32, F_BODY, scale, FontRole::UiRegular);
                        draw_text_in_rect(
                            surf,
                            eng,
                            Rect::new(r.x + 34, r.y + 4, tw, 18),
                            &name_el,
                            F_BODY,
                            scale,
                            if dev.connected { FontRole::UiBold } else { FontRole::UiRegular },
                            if modern { tok.text } else { look.text },
                            Align::Left,
                        );
                        let line = bt_device_line(dev);
                        draw_text_in_rect(
                            surf,
                            eng,
                            Rect::new(r.x + 34, r.y + 22, tw, 16),
                            &line,
                            F_SMALL,
                            scale,
                            FontRole::UiRegular,
                            if dev.connected {
                                if modern { tok.accent } else { look.link }
                            } else if modern {
                                tok.muted
                            } else {
                                look.dim
                            },
                            Align::Left,
                        );
                        let br = Rect::new(r.right() - btn_w - 4, r.y + (r.h - 24) / 2, btn_w, 24);
                        let pbr = br.to_phys(scale);
                        if modern {
                            let rb = ModernTokens::radius_px(tok.r_input, pbr.w, pbr.h, scale);
                            modern_ui::fill_rounded_rect(surf, pbr.x, pbr.y, pbr.w, pbr.h, rb, if hov { tok.card2 } else { tok.card });
                            modern_ui::stroke_rounded_rect(surf, pbr.x, pbr.y, pbr.w, pbr.h, rb, edge_w, tok.border);
                        } else {
                            surf.fill_rect(pbr.x, pbr.y, pbr.w, pbr.h, if hov { look.btn_hover } else { look.btn });
                        }
                        draw_text_in_rect(
                            surf,
                            eng,
                            br,
                            btn_lbl,
                            F_SMALL,
                            scale,
                            FontRole::UiRegular,
                            if modern { tok.text } else { look.text },
                            Align::Center,
                        );
                    }
                }
            }
        }

        // Footer "All settings" link
        let hov_set = matches!(st.hover, Some(PanelHit::SubAllSettings));
        draw_text_in_rect(
            surf,
            eng,
            lay.sub_settings_rect,
            i18n::tr("All settings"),
            F_LINK,
            scale,
            FontRole::UiRegular,
            if modern {
                if hov_set { tok.accent } else { tok.muted }
            } else if hov_set {
                look.link_hover
            } else {
                look.link
            },
            Align::Left,
        );
    }

    // Collapse / Expand link
    if !lay.collapse_hidden {
        let lbl = if st.edit_tiles {
            i18n::tr("Done")
        } else if st.collapsed {
            i18n::tr("Expand")
        } else {
            i18n::tr("Collapse")
        };
        let hov_c = matches!(st.hover, Some(PanelHit::Collapse));
        if modern {
            if hov_c {
                let pc = lay.collapse_rect.to_phys(scale);
                let rc = ModernTokens::radius_px(tok.r_pill, pc.w, pc.h, scale);
                modern_ui::fill_rounded_rect(surf, pc.x, pc.y, pc.w, pc.h, rc, tok.hover);
            }
            draw_text_in_rect(
                surf,
                eng,
                lay.collapse_rect,
                lbl,
                F_SMALL,
                scale,
                FontRole::UiRegular,
                if hov_c { tok.text } else { tok.muted },
                Align::Center,
            );
        } else {
            let col = if hov_c { look.link_hover } else { look.link };
            draw_text_in_rect(surf, eng, lay.collapse_rect, lbl, F_LINK, scale, FontRole::UiRegular, col, Align::Right);
        }
    }

    // Edit link
    if let Some(er) = lay.edit_rect {
        let hov_e = matches!(st.hover, Some(PanelHit::Edit));
        let col = if modern {
            if hov_e { tok.text } else { tok.muted }
        } else if hov_e {
            look.link_hover
        } else {
            look.link
        };
        if modern && hov_e {
            let pe = er.to_phys(scale);
            let re = ModernTokens::radius_px(tok.r_pill, pe.w, pe.h, scale);
            modern_ui::fill_rounded_rect(surf, pe.x, pe.y, pe.w, pe.h, re, tok.hover);
        }
        if st.edit_tiles {
            draw_text_in_rect(
                surf,
                eng,
                er,
                i18n::tr("Done"),
                if modern { F_SMALL } else { F_LINK },
                scale,
                FontRole::UiRegular,
                col,
                if modern { Align::Center } else { Align::Right },
            );
        } else {
            let ic_off = if modern { 12 } else { 8 };
            let tx_off = if modern { 24 } else { 20 };
            draw_icon(
                surf,
                "pencil",
                sf((er.x + ic_off) as f32),
                sf(er.cy()),
                if modern { 12.5 } else { 14.0 },
                col,
                scale,
            );
            draw_text_in_rect(
                surf,
                eng,
                Rect::new(er.x + tx_off, er.y, (er.w - tx_off).max(4), er.h),
                i18n::tr("Edit"),
                if modern { F_SMALL } else { F_LINK },
                scale,
                FontRole::UiRegular,
                col,
                Align::Left,
            );
        }
    }

    // Brightness slider row (omitted completely when hardware brightness is unavailable)
    if let Some(b) = st.brightness {
        if matches!(st.hover, Some(PanelHit::Sun)) {
            let ps = lay.sun_rect.to_phys(scale);
            if modern {
                let rp = ModernTokens::radius_px(tok.r_pill, ps.w, ps.h, scale);
                modern_ui::fill_rounded_rect(surf, ps.x, ps.y, ps.w, ps.h, rp, tok.hover);
                modern_ui::stroke_rounded_rect(surf, ps.x, ps.y, ps.w, ps.h, rp, edge_w, tok.border);
            } else {
                surf.fill_rect(ps.x, ps.y, ps.w, ps.h, look.tile_hover);
            }
        }
        draw_icon(
            surf,
            "sun",
            sf(lay.sun_rect.cx()),
            sf(lay.sun_rect.cy()),
            18.0,
            if modern { tok.text } else { look.text },
            scale,
        );
        let bri_hot = matches!(st.hover, Some(PanelHit::Bri)) || matches!(st.drag, Some(PanelHit::Bri));
        if modern {
            paint_slider_modern(
                surf,
                lay.bri_track,
                b as f32 / 100.0,
                true,
                bri_hot,
                false,
                tok,
                scale,
            );
        } else {
            paint_slider(
                surf,
                lay.bri_track,
                b as f32 / 100.0,
                true,
                bri_hot,
                false,
                look,
                scale,
            );
        }
        draw_text_in_rect(
            surf,
            eng,
            Rect::new(lay.bri_track.right() + 8, lay.bri_y, 36, SL_H),
            &b.to_string(),
            F_HEAD,
            scale,
            FontRole::UiRegular,
            if modern { tok.text } else { look.text },
            Align::Right,
        );
    }

    // Tile grid
    let tile_map: HashMap<&str, &TileState> = st.tiles.iter().map(|t| (t.id.as_str(), t)).collect();
    for (tid_opt, r) in &lay.tile_rects {
        let pr = r.to_phys(scale);
        let Some(tid) = tid_opt else {
            // "+ Add" slot while editing
            let hot = matches!(st.hover, Some(PanelHit::AddTile));
            if modern {
                let r_t = ModernTokens::radius_px(tok.r_card, pr.w, pr.h, scale);
                modern_ui::fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, r_t, if hot { tok.hover } else { tok.card2 });
                modern_ui::stroke_rounded_rect(
                    surf,
                    pr.x,
                    pr.y,
                    pr.w,
                    pr.h,
                    r_t,
                    edge_w,
                    if hot { tok.accent } else { tok.border_strong },
                );
                draw_text_in_rect(surf, eng, *r, i18n::tr("+ Add"), F_TILE, scale, FontRole::UiRegular, tok.text, Align::Center);
            } else {
                surf.stroke_rect(pr.x, pr.y, pr.w, pr.h, s(1).max(1), if hot { look.text } else { look.disabled });
                draw_text_in_rect(surf, eng, *r, i18n::tr("+ Add"), F_TILE, scale, FontRole::UiRegular, look.text, Align::Center);
            }
            continue;
        };
        let Some(tl) = tile_map.get(tid.as_str()) else {
            continue;
        };
        let on = tl.on == Some(true) && (tl.toggle || tl.opens);
        let hov = matches!(st.hover, Some(PanelHit::Tile(id)) if id == tid);
        let down = matches!(st.pressed, Some(PanelHit::Tile(id)) if id == tid) && hov;
        let accent = on && st.accent_tiles;
        let is_caution = tid == "screen_off";
        let is_armed = is_caution && st.screen_off_armed && !st.edit_tiles;
        let (fg, icon_fg) = if modern {
            let r_tile = ModernTokens::radius_px(tok.r_card, pr.w, pr.h, scale);
            let (bg, border, text_col, ic_col) = if is_armed {
                let b = if down {
                    mix_rgb(tok.danger, (0, 0, 0), 0.16)
                } else if hov {
                    mix_rgb(tok.danger, (255, 255, 255), 0.10)
                } else {
                    tok.danger
                };
                let ink = theme::contrast_ink(b);
                (b, mix_rgb(b, (255, 255, 255), 0.18), ink, ink)
            } else if is_caution {
                let base_bg = mix_rgb(tok.card, tok.warning, if tok.is_light { 0.10 } else { 0.13 });
                let b = if down {
                    mix_rgb(tok.card2, tok.warning, 0.20)
                } else if hov {
                    mix_rgb(tok.hover, tok.warning, 0.22)
                } else {
                    base_bg
                };
                let brd = mix_rgb(
                    if hov { tok.border_strong } else { tok.border },
                    tok.warning,
                    if hov { 0.72 } else { 0.50 },
                );
                let ic = theme::ensure_visible_on_bg(tok.warning, b, 3.2);
                (b, brd, if !tl.available { tok.muted } else { tok.text }, ic)
            } else if accent {
                let b = if down {
                    mix_rgb(tok.accent, (0, 0, 0), 0.16)
                } else if hov {
                    mix_rgb(tok.accent, (255, 255, 255), 0.12)
                } else {
                    tok.accent
                };
                let ink = if !tl.available { tok.muted } else { tok.accent_ink };
                (b, mix_rgb(b, (255, 255, 255), 0.14), ink, ink)
            } else if on {
                let b = if down {
                    tok.card2
                } else if hov {
                    tok.hover
                } else {
                    tok.accent_soft
                };
                let ink = if !tl.available { tok.muted } else { tok.text };
                (b, tok.accent, ink, ink)
            } else {
                let b = if down {
                    tok.card2
                } else if hov {
                    tok.hover
                } else {
                    tok.card
                };
                let ink = if !tl.available { tok.muted } else { tok.text };
                (b, if hov { tok.border_strong } else { tok.border }, ink, ink)
            };
            modern_ui::fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, r_tile, bg);
            modern_ui::stroke_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, r_tile, edge_w, border);
            (text_col, ic_col)
        } else {
            let (bg, text_col, ic_col, caution_brd) = if is_armed {
                let danger = (0xc4, 0x2b, 0x1c);
                let b = if down {
                    mix_rgb(danger, (0, 0, 0), 0.16)
                } else if hov {
                    mix_rgb(danger, (255, 255, 255), 0.10)
                } else {
                    danger
                };
                (b, (255, 255, 255), (255, 255, 255), Some(mix_rgb(b, (255, 255, 255), 0.25)))
            } else if is_caution {
                let b = if down {
                    mix_rgb(look.tile_down, look.warn, 0.22)
                } else if hov {
                    mix_rgb(look.tile_hover, look.warn, 0.22)
                } else {
                    mix_rgb(look.tile, look.warn, 0.12)
                };
                let ic = theme::ensure_visible_on_bg(look.warn, b, 3.2);
                let ink = if !tl.available { look.disabled } else { look.text };
                (b, ink, ic, Some(mix_rgb(look.edge, look.warn, 0.55)))
            } else if accent {
                let b = if down {
                    look.accent_down
                } else if hov {
                    look.accent_hover
                } else {
                    look.accent
                };
                let ink = if !tl.available { look.disabled } else { look.on_accent };
                (b, ink, ink, None)
            } else if on {
                let b = if down {
                    look.tile_down
                } else if hov {
                    look.tile_hover
                } else {
                    look.btn_hover
                };
                let ink = if !tl.available { look.disabled } else { look.text };
                (b, ink, ink, None)
            } else {
                let b = if down {
                    look.tile_down
                } else if hov {
                    look.tile_hover
                } else {
                    look.tile
                };
                let ink = if !tl.available { look.disabled } else { look.text };
                (b, ink, ink, None)
            };
            surf.fill_rect(pr.x, pr.y, pr.w, pr.h, bg);
            if let Some(cb) = caution_brd {
                surf.stroke_rect(pr.x, pr.y, pr.w, pr.h, edge_w, cb);
            }
            (text_col, ic_col)
        };

        let avail_w = (r.w - 12).max(20) as f32;
        let tile_label = if is_armed {
            std::borrow::Cow::Borrowed(i18n::tr("Click again to turn screen off"))
        } else {
            i18n::tr_dyn(&tl.label)
        };
        if text_w_logical(eng, &tile_label, F_TILE, scale, FontRole::UiRegular) <= avail_w {
            draw_icon(
                surf,
                &tl.icon,
                sf((r.x + 20) as f32),
                sf((r.y + 19) as f32),
                18.0,
                icon_fg,
                scale,
            );
            draw_text_in_rect(
                surf,
                eng,
                Rect::new(r.x + 9, r.bottom() - 22, r.w - 12, 18),
                &tile_label,
                F_TILE,
                scale,
                FontRole::UiRegular,
                fg,
                Align::Left,
            );
        } else {
            let (lines, _) = wrap_text(eng, &tile_label, F_TILE, scale, FontRole::UiRegular, avail_w, 2);
            draw_icon(
                surf,
                &tl.icon,
                sf((r.x + 20) as f32),
                sf((r.y + 13) as f32),
                18.0,
                icon_fg,
                scale,
            );
            let lh = line_h_logical(eng, F_TILE, scale, FontRole::UiRegular);
            let y0 = r.bottom() as f32 - 4.0 - lines.len() as f32 * lh;
            for (li, ln) in lines.iter().enumerate() {
                draw_text_in_rect(
                    surf,
                    eng,
                    Rect::new(r.x + 9, (y0 + li as f32 * lh).round() as i32, r.w - 12, lh.round() as i32),
                    ln,
                    F_TILE,
                    scale,
                    FontRole::UiRegular,
                    fg,
                    Align::Left,
                );
            }
        }
        if !st.edit_tiles {
            if let Some(ref sub) = tl.sub {
                let sub_tr = i18n::tr_dyn(sub);
                draw_text_in_rect(
                    surf,
                    eng,
                    Rect::new(r.x + 36, r.y + 10, (r.w - 44).max(10), 18),
                    &sub_tr,
                    F_SMALL,
                    scale,
                    FontRole::UiRegular,
                    if tl.warn {
                        if modern { tok.warning } else { look.warn }
                    } else {
                        fg
                    },
                    Align::Right,
                );
            } else if tid == "wifi" || tid == "bluetooth" {
                let cr = Rect::new(r.right() - 22, r.y + 2, 20, 22);
                let hov_c = matches!(st.hover, Some(PanelHit::TileChev(id)) if id == tid);
                if hov_c {
                    let pcr = cr.to_phys(scale);
                    if modern {
                        let rc = ModernTokens::radius_px(tok.r_input, pcr.w, pcr.h, scale);
                        modern_ui::fill_rounded_rect(surf, pcr.x, pcr.y, pcr.w, pcr.h, rc, mix_rgb(tok.hover, fg, 0.12));
                    } else {
                        surf.fill_rect(pcr.x, pcr.y, pcr.w, pcr.h, look.btn_hover);
                    }
                }
                draw_text_in_rect(
                    surf,
                    eng,
                    cr,
                    "\u{203A}",
                    F_HEAD,
                    scale,
                    FontRole::UiRegular,
                    fg,
                    Align::Center,
                );
            }
        } else {
            if st.drag_tile_id == Some(tid.as_str()) {
                if modern {
                    let r_tile = ModernTokens::radius_px(tok.r_card, pr.w, pr.h, scale);
                    modern_ui::stroke_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, r_tile, s(2).max(2), tok.accent);
                } else {
                    surf.stroke_rect(pr.x, pr.y, pr.w, pr.h, s(2).max(2), look.text);
                }
            }
            let ur = Rect::new(r.right() - 19, r.y + 1, 19, 19);
            let pur = ur.to_phys(scale);
            let uhot = matches!(st.hover, Some(PanelHit::Unpin(id)) if id == tid);
            if modern {
                let ru = ModernTokens::radius_px(tok.r_pill, pur.w, pur.h, scale);
                modern_ui::fill_rounded_rect(
                    surf,
                    pur.x,
                    pur.y,
                    pur.w,
                    pur.h,
                    ru,
                    if uhot { tok.danger } else { tok.canvas },
                );
                modern_ui::stroke_rounded_rect(surf, pur.x, pur.y, pur.w, pur.h, ru, edge_w, tok.border_strong);
                draw_icon(
                    surf,
                    "close",
                    sf(ur.cx()),
                    sf(ur.cy()),
                    8.0,
                    if uhot { (255, 255, 255) } else { tok.text },
                    scale,
                );
            } else {
                surf.fill_rect(pur.x, pur.y, pur.w, pur.h, if uhot { look.btn_hover } else { look.bg });
                draw_icon(surf, "close", sf(ur.cx()), sf(ur.cy()), 8.0, look.text, scale);
            }
        }
    }

    // Outer frame border (Fresnel G2 rim is already drawn once by PopupGlassCache when glass is active)
    if !use_glass {
        if modern {
            let r_win = ModernTokens::radius_px(tok.r_window, pw, ph, scale);
            modern_ui::stroke_rounded_rect(surf, 0, 0, pw, ph, r_win, edge_w, tok.border_strong);
        } else {
            // Left 1px edge line over full height
            surf.fill_rect(0, 0, edge_w, ph, look.edge);
        }
    }
}

// ---------------------------------------------------------------------------
// Toast Popup Layout & Rendering (1:1 toasts.py)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ToastLayout {
    pub width: i32,
    pub height: i32,
    pub tx: i32,
    pub title: Vec<String>,
    pub body: Vec<String>,
    pub has_img: bool,
    pub lt: f32,
    pub lb: f32,
    pub head_y: i32,
    pub buttons: Vec<(String, String)>,
    pub btn_rects: Vec<Rect>,
    pub btn_h: i32,
    pub options_rect: Rect,
    pub close_rect: Rect,
}

impl ToastLayout {
    pub fn hit_test(&self, lx: i32, ly: i32) -> Option<ToastHit> {
        if self.close_rect.contains(lx, ly) {
            return Some(ToastHit::Close);
        }
        if self.options_rect.contains(lx, ly) {
            return Some(ToastHit::Options);
        }
        for (i, r) in self.btn_rects.iter().enumerate() {
            if r.contains(lx, ly) {
                return Some(ToastHit::Btn(self.buttons[i].0.clone()));
            }
        }
        if lx >= 0 && lx < self.width && ly >= 0 && ly < self.height {
            Some(ToastHit::Body)
        } else {
            None
        }
    }
}

type PackedToastButtons = (Vec<Vec<(usize, i32, i32)>>, i32);

fn pack_toast_buttons(
    buttons: &[(String, String)],
    eng: &mut Option<TextEngine>,
    scale: f32,
) -> PackedToastButtons {
    if buttons.is_empty() {
        return (Vec::new(), 0);
    }
    let avail = TOAST_WIDTH - 2 * TOAST_PAD;
    let gap = 4;
    let widths: Vec<i32> = buttons
        .iter()
        .map(|(_, lbl)| {
            let l_tr = i18n::tr_dyn(lbl);
            (text_w_logical(eng, &l_tr, TF_BODY, scale, FontRole::UiRegular).ceil() as i32 + 18)
                .min(avail)
        })
        .collect();
    let mut rows: Vec<Vec<(usize, i32)>> = Vec::new();
    let mut cur: Vec<(usize, i32)> = Vec::new();
    let mut cur_w = 0;
    for (idx, &w) in widths.iter().enumerate() {
        let need = if cur.is_empty() { w } else { cur_w + gap + w };
        if !cur.is_empty() && need > avail {
            rows.push(std::mem::take(&mut cur));
            cur.push((idx, w));
            cur_w = w;
        } else {
            cur.push((idx, w));
            cur_w = need;
        }
    }
    if !cur.is_empty() {
        rows.push(cur);
    }
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let m = row.len() as i32;
        let total_gap = (m - 1) * gap;
        let eq_w = (avail - total_gap) / m;
        let ws: Vec<i32> = if row.iter().all(|(_, w)| *w <= eq_w) {
            vec![eq_w; row.len()]
        } else {
            let sum_w: i32 = row.iter().map(|(_, w)| *w).sum();
            let extra = (avail - total_gap - sum_w).max(0);
            let mut v: Vec<i32> = row.iter().map(|(_, w)| w + extra / m).collect();
            let s2: i32 = v.iter().sum();
            if let Some(last) = v.last_mut() {
                *last += (avail - total_gap - s2).max(0);
            }
            v
        };
        let mut x = TOAST_PAD;
        let mut line = Vec::with_capacity(row.len());
        for ((idx, _), bw) in row.into_iter().zip(ws) {
            line.push((idx, x, bw));
            x += bw + gap;
        }
        out.push(line);
    }
    let total_h = (out.len() as i32) * TOAST_BTN_H
        + ((out.len() as i32) - 1).max(0) * TOAST_BTN_ROW_GAP;
    (out, total_h)
}

pub fn compute_toast_layout(
    e: &Entry,
    eng: &mut Option<TextEngine>,
    scale: f32,
) -> ToastLayout {
    let has_img = !e.image.is_empty() || !e.image_icon.is_empty();
    let tx = TOAST_PAD + if has_img { TOAST_IMG + 12 } else { 0 };
    let tw = (TOAST_WIDTH - tx - TOAST_PAD) as f32;
    let mut summary = e.summary.replace('\n', " ").trim().to_string();
    let mut body = e.body.clone();
    if summary.is_empty() {
        if !body.is_empty() {
            if let Some((a, b)) = body.split_once('\n') {
                summary = a.to_string();
                body = b.to_string();
            } else {
                summary = std::mem::take(&mut body);
            }
        } else {
            summary = e.app.clone();
        }
    }
    let (title, _) = wrap_text(eng, &summary, TF_TITLE, scale, FontRole::UiBold, tw, 2);
    let (body_lines, _) = if body.is_empty() {
        (Vec::new(), false)
    } else {
        wrap_text(eng, &body, TF_BODY, scale, FontRole::UiRegular, tw, 3)
    };
    let lt = line_h_logical(eng, TF_TITLE, scale, FontRole::UiBold);
    let lb = line_h_logical(eng, TF_BODY, scale, FontRole::UiRegular);
    let head_y = TOAST_HEAD + 10;
    let mut h = head_y as f32
        + (title.len() as f32) * lt
        + if body_lines.is_empty() {
            0.0
        } else {
            4.0 + (body_lines.len() as f32) * lb
        };
    if has_img {
        h = h.max((head_y + TOAST_IMG) as f32);
    }
    let buttons = e.non_default_buttons();
    let (btn_rows, btn_h) = pack_toast_buttons(&buttons, eng, scale);
    if e.value.is_some() {
        h += 10.0;
    }
    if !btn_rows.is_empty() {
        h += 12.0 + btn_h as f32;
    }
    h += TOAST_PAD as f32;
    let height = h.round() as i32;

    let mut btn_rects = vec![Rect::default(); buttons.len()];
    let by0 = height - TOAST_PAD - btn_h;
    for (ri, row) in btn_rows.iter().enumerate() {
        let ry = by0 + (ri as i32) * (TOAST_BTN_H + TOAST_BTN_ROW_GAP);
        for &(idx, x, bw) in row {
            btn_rects[idx] = Rect::new(x, ry, bw, TOAST_BTN_H);
        }
    }

    ToastLayout {
        width: TOAST_WIDTH,
        height,
        tx,
        title,
        body: body_lines,
        has_img,
        lt,
        lb,
        head_y,
        buttons,
        btn_rects,
        btn_h,
        options_rect: Rect::new(TOAST_WIDTH - 66, 4, 28, 26),
        close_rect: Rect::new(TOAST_WIDTH - 36, 4, 28, 26),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_toast(
    surf: &mut ShmSurface,
    store: &Store,
    entry: &Entry,
    lay: &ToastLayout,
    more_queued: usize,
    pinned: bool,
    hover: &Option<ToastHit>,
    eng: &mut Option<TextEngine>,
    icon_loader: &mut IconLoader,
    look: &ToastLook,
    tok: &ModernTokens,
    ui_style: UiStyle,
    scale: f32,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let sf = |v: f32| v * scale;
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let bw = s(1).max(1);
    let crit = entry.urgency >= 2;
    let hov = hover.is_some();
    let modern = ui_style.is_modern();

    // Base fill (window shape clips corners cleanly in device pixels)
    if modern {
        let base_bg = if hov {
            if tok.is_light {
                tok.card2
            } else {
                mix_rgb(tok.card, tok.hover, 0.55)
            }
        } else {
            tok.card
        };
        surf.clear(base_bg);
    } else {
        surf.clear(if hov { look.bg_hover } else { look.bg });
    }

    // Header band
    let head_h = s(TOAST_HEAD);
    if modern {
        let head_bg = if crit { tok.danger } else { tok.sidebar };
        surf.fill_rect(0, 0, pw, head_h, head_bg);
        if !crit {
            surf.fill_rect(0, head_h - bw, pw, bw, tok.border);
        }
    } else {
        surf.fill_rect(0, 0, pw, head_h, if crit { look.crit } else { look.head });
    }

    let head_fg = if modern {
        if crit { (255, 255, 255) } else { tok.muted }
    } else if crit {
        look.on_accent
    } else {
        look.dim
    };
    if let Some(pm) = load_app_icon_16(icon_loader, &entry.icon, &entry.desktop, scale) {
        blit_icon_pixmap(
            surf,
            s(TOAST_PAD),
            ((TOAST_HEAD as f32 - 16.0) * 0.5 * scale).round() as i32,
            &pm,
        );
    } else {
        draw_icon(
            surf,
            "bell",
            sf((TOAST_PAD + 8) as f32),
            sf(TOAST_HEAD as f32 * 0.5),
            14.0,
            if modern && !crit { tok.accent } else { head_fg },
            scale,
        );
    }
    let pin_reserve = if pinned { 18 } else { 0 };
    let queue_reserve = if more_queued > 0 { 44 } else { 0 };
    let app_right = lay.options_rect.x - 6 - pin_reserve - queue_reserve;
    let app_w = (app_right - (TOAST_PAD + 24)).max(40);
    let app_el = elide_logical(eng, &entry.app, app_w as f32, TF_APP, scale, FontRole::UiRegular);
    draw_text_in_rect(
        surf,
        eng,
        Rect::new(TOAST_PAD + 24, 0, app_w, TOAST_HEAD),
        &app_el,
        TF_APP,
        scale,
        if modern { FontRole::UiBold } else { FontRole::UiRegular },
        if modern && !crit { tok.text } else { head_fg },
        Align::Left,
    );
    if more_queued > 0 {
        draw_text_in_rect(
            surf,
            eng,
            Rect::new(lay.options_rect.x - pin_reserve - 48, 0, 42, TOAST_HEAD),
            &format!("+{more_queued}"),
            TF_APP,
            scale,
            FontRole::UiRegular,
            head_fg,
            Align::Right,
        );
    }
    if pinned {
        // Subtle accent pin dot in the toast header so pinned state is immediately visible
        let dot_d = s(7).max(5);
        let dot_r = dot_d / 2;
        let dot_x = s(lay.options_rect.x - 11) - dot_r;
        let dot_y = (head_h - dot_d) / 2;
        let pin_col = if crit {
            (255, 255, 255)
        } else if modern {
            tok.accent
        } else {
            look.accent
        };
        modern_ui::fill_rounded_rect(surf, dot_x, dot_y, dot_d, dot_d, dot_r.max(1), pin_col);
    }
    let close_col = if modern {
        if crit {
            (255, 255, 255)
        } else if hov {
            tok.text
        } else {
            tok.muted
        }
    } else if crit {
        look.on_accent
    } else if hov {
        look.text
    } else {
        look.close
    };
    if matches!(hover, Some(ToastHit::Options)) {
        let po = lay.options_rect.to_phys(scale);
        if modern {
            let r_opt = ModernTokens::radius_px(tok.r_pill, po.w, po.h, scale);
            let obg = if crit {
                mix_rgb(tok.danger, (0, 0, 0), 0.22)
            } else {
                tok.hover
            };
            modern_ui::fill_rounded_rect(surf, po.x, po.y, po.w, po.h, r_opt, obg);
        } else {
            surf.fill_rect(po.x, po.y, po.w, po.h, look.close_hover);
        }
    }
    let opt_col = if pinned && !crit {
        if modern { tok.accent } else { look.accent }
    } else {
        close_col
    };
    draw_icon(
        surf,
        "settings",
        sf(lay.options_rect.cx()),
        sf(lay.options_rect.cy()),
        11.0,
        opt_col,
        scale,
    );
    if matches!(hover, Some(ToastHit::Close)) {
        let pc = lay.close_rect.to_phys(scale);
        if modern {
            let r_cl = ModernTokens::radius_px(tok.r_pill, pc.w, pc.h, scale);
            let cbg = if crit {
                mix_rgb(tok.danger, (0, 0, 0), 0.22)
            } else {
                tok.hover
            };
            modern_ui::fill_rounded_rect(surf, pc.x, pc.y, pc.w, pc.h, r_cl, cbg);
        } else {
            surf.fill_rect(pc.x, pc.y, pc.w, pc.h, look.close_hover);
        }
    }
    draw_icon(
        surf,
        "close",
        sf(lay.close_rect.cx()),
        sf(lay.close_rect.cy()),
        10.0,
        close_col,
        scale,
    );

    // Optional picture
    if lay.has_img {
        if modern {
            let box_r = Rect::new(TOAST_PAD, lay.head_y, TOAST_IMG, TOAST_IMG).to_phys(scale);
            let r_ico = ModernTokens::radius_px(tok.r_input, box_r.w, box_r.h, scale);
            modern_ui::fill_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, r_ico, tok.card2);
            modern_ui::stroke_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, r_ico, bw, tok.border);
            if let Some(pm) = load_entry_picture(icon_loader, store, entry, TOAST_IMG - 6, scale) {
                let ix = box_r.x + (box_r.w - pm.w as i32) / 2;
                let iy = box_r.y + (box_r.h - pm.h as i32) / 2;
                blit_icon_pixmap(surf, ix, iy, &pm);
            }
        } else if let Some(pm) = load_entry_picture(icon_loader, store, entry, TOAST_IMG, scale) {
            let ix = s(TOAST_PAD) + (s(TOAST_IMG) - pm.w as i32) / 2;
            let iy = s(lay.head_y) + (s(TOAST_IMG) - pm.h as i32) / 2;
            blit_icon_pixmap(surf, ix, iy, &pm);
        }
    }

    // Title & body
    let mut y = lay.head_y as f32;
    let tw = (TOAST_WIDTH - lay.tx - TOAST_PAD + 1).max(20);
    for line in &lay.title {
        draw_text_in_rect(
            surf,
            eng,
            Rect::new(lay.tx, y.round() as i32, tw, lay.lt.round() as i32),
            line,
            TF_TITLE,
            scale,
            FontRole::UiBold,
            if modern { tok.text } else { look.text },
            Align::Left,
        );
        y += lay.lt;
    }
    if !lay.body.is_empty() {
        y += 4.0;
        for line in &lay.body {
            draw_text_in_rect(
                surf,
                eng,
                Rect::new(lay.tx, y.round() as i32, tw, lay.lb.round() as i32),
                line,
                TF_BODY,
                scale,
                FontRole::UiRegular,
                if modern { tok.muted } else { look.dim },
                Align::Left,
            );
            y += lay.lb;
        }
    }

    // Progress bar
    if let Some(val) = entry.value {
        let py = lay.height
            - TOAST_PAD
            - 4
            - if lay.buttons.is_empty() { 0 } else { 12 + lay.btn_h };
        let pr = Rect::new(TOAST_PAD, py, TOAST_WIDTH - 2 * TOAST_PAD, if modern { 5 } else { 4 }).to_phys(scale);
        if modern {
            let rp = pr.h / 2;
            modern_ui::fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, rp, tok.card2);
            let fw = (pr.w * val.clamp(0, 100)) / 100;
            if fw > 0 {
                modern_ui::fill_rounded_rect(surf, pr.x, pr.y, fw.max(pr.h).min(pr.w), pr.h, rp, tok.accent);
            }
        } else {
            surf.fill_rect(pr.x, pr.y, pr.w, pr.h, look.track);
            surf.fill_rect(pr.x, pr.y, (pr.w * val.clamp(0, 100)) / 100, pr.h, look.accent);
        }
    }

    // Action buttons: Classic = 4px rounded; Modern = full-pill buttons!
    for (i, ((bkey, blabel), r)) in lay.buttons.iter().zip(lay.btn_rects.iter()).enumerate() {
        let bh = matches!(hover, Some(ToastHit::Btn(k)) if k == bkey);
        let pr = r.to_phys(scale);
        if modern {
            let r_btn = ModernTokens::radius_px(tok.r_pill, pr.w, pr.h, scale);
            let (bg, fg, role) = if i == 0 {
                let c = if bh {
                    mix_rgb(tok.accent, (255, 255, 255), 0.14)
                } else {
                    tok.accent
                };
                (c, tok.accent_ink, FontRole::UiBold)
            } else {
                (if bh { tok.hover } else { tok.card2 }, tok.text, FontRole::UiRegular)
            };
            modern_ui::fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, r_btn, bg);
            if i > 0 {
                modern_ui::stroke_rounded_rect(
                    surf,
                    pr.x,
                    pr.y,
                    pr.w,
                    pr.h,
                    r_btn,
                    bw,
                    if bh { tok.border_strong } else { tok.border },
                );
            }
            let lbl_tr = i18n::tr_dyn(blabel);
            let el = elide_logical(eng, &lbl_tr, (r.w - 16).max(10) as f32, TF_BODY, scale, role);
            draw_text_in_rect(
                surf,
                eng,
                Rect::new(r.x + 8, r.y, (r.w - 16).max(4), r.h),
                &el,
                TF_BODY,
                scale,
                role,
                fg,
                Align::Center,
            );
        } else {
            let bg = if i == 0 {
                if bh { look.accent_hover } else { look.accent }
            } else if bh {
                look.btn_hover
            } else {
                look.btn
            };
            draw_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, 4.0 * scale, Some(bg), None);
            let lbl_tr = i18n::tr_dyn(blabel);
            let el = elide_logical(eng, &lbl_tr, (r.w - 12).max(10) as f32, TF_BODY, scale, FontRole::UiRegular);
            draw_text_in_rect(
                surf,
                eng,
                Rect::new(r.x + 6, r.y, (r.w - 12).max(4), r.h),
                &el,
                TF_BODY,
                scale,
                FontRole::UiRegular,
                if i == 0 { look.on_accent } else { look.text },
                Align::Center,
            );
        }
    }

    // Rounded 1 logical px outer border matching X11 SHAPE corners
    if modern {
        let r_win = ModernTokens::radius_px(tok.r_window, pw, ph, scale);
        let border_col = if crit { tok.danger } else { tok.border_strong };
        modern_ui::stroke_rounded_rect(surf, 0, 0, pw, ph, r_win, bw, border_col);
    } else {
        let border_col = if crit { look.crit } else { look.edge };
        draw_rounded_rect(
            surf,
            0,
            0,
            pw,
            ph,
            (TOAST_RADIUS as f32) * scale,
            None,
            Some((border_col, 1.0 * scale)),
        );
    }
}

pub fn save_surface_png(surface: &ShmSurface, path: &Path) -> Result<(), String> {
    if surface.width() == 0 || surface.height() == 0 {
        return Err("surface not allocated".into());
    }
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let file = std::fs::File::create(path).map_err(|e| format!("create png: {e}"))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), surface.width(), surface.height());
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| format!("png header: {e}"))?;
    let bgra = surface.pixels();
    let mut rgba = vec![0u8; bgra.len()];
    for (dst, src) in rgba
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(bgra.as_chunks::<4>().0.iter())
    {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 255;
    }
    writer
        .write_image_data(&rgba)
        .map_err(|e| format!("png write: {e}"))
}

/// Apply device-pixel rounded SHAPE mask to the Action Center drawer window (`radius_px == 0` restores sharp rect).
pub fn shape_panel_window(
    conn: &x11rb::rust_connection::RustConnection,
    win: x11rb::protocol::xproto::Window,
    w_phys: i32,
    h_phys: i32,
    radius_px: i32,
) {
    icons::apply_round_shape(conn, win, w_phys, h_phys, radius_px);
}

/// Apply device-pixel rounded SHAPE mask to a toast window (`8 lpx` Classic, `14 lpx` Modern).
pub fn shape_toast_window(
    conn: &x11rb::rust_connection::RustConnection,
    win: x11rb::protocol::xproto::Window,
    w_phys: i32,
    h_phys: i32,
    scale: f32,
    modern: bool,
) {
    let r_lpx = if modern { TOAST_RADIUS_MODERN } else { TOAST_RADIUS };
    let r_px = ModernTokens::radius_px(r_lpx, w_phys, h_phys, scale);
    icons::apply_round_shape(conn, win, w_phys, h_phys, r_px);
}
