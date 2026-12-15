//! Main Device Manager UI state, tree builder, NFUA 5.0 (Titanium Neon + Clean Light)
//! layout & MIT-SHM renderer at 100%-200% HiDPI.

use std::borrow::Cow;
use std::collections::HashSet;

use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{fill_rounded_rect, mix_rgb as modern_mix, stroke_rounded_rect};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::devctl;
use crate::drivers::{self, CheckResult, DriversState, FirmwareState};
use crate::hw::{self, Device, Scan};
use crate::icons::{Badge, IconCache};
use crate::theme::{Palette, Rgb, ON_STATUS};

// ---------------------------------------------------------------------------
// Shared anti-aliased shape & text drawing helpers
// ---------------------------------------------------------------------------

#[inline]
pub(crate) fn px(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

#[inline]
pub(crate) fn fill_round_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    rgb: Rgb,
) {
    fill_rounded_rect(surf, x, y, w, h, radius.max(0), rgb);
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn stroke_round_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    thickness: i32,
    rgb: Rgb,
) {
    stroke_rounded_rect(surf, x, y, w, h, radius.max(0), thickness.max(1), rgb);
}

pub(crate) fn fill_circle(surf: &mut ShmSurface, cx: f32, cy: f32, radius: f32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let x0 = (cx - radius - 1.0).floor().max(0.0) as i32;
    let y0 = (cy - radius - 1.0).floor().max(0.0) as i32;
    let x1 = (cx + radius + 1.0).ceil().min(bw as f32) as i32;
    let y1 = (cy + radius + 1.0).ceil().min(bh as f32) as i32;
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        let dy2 = dy * dy;
        for px_i in x0..x1 {
            let dx = (px_i as f32 + 0.5) - cx;
            let dist = (dx * dx + dy2).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.01 {
                let off = ((py as usize) * (bw as usize) + (px_i as usize)) * 4;
                if off + 3 < buf.len() {
                    if cov >= 0.999 {
                        buf[off] = rgb.2;
                        buf[off + 1] = rgb.1;
                        buf[off + 2] = rgb.0;
                        buf[off + 3] = 255;
                    } else {
                        let a = (cov * 255.0).round() as u32;
                        let inv = 255 - a;
                        buf[off] = ((rgb.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
                        buf[off + 1] =
                            ((rgb.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
                        buf[off + 2] =
                            ((rgb.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
                        buf[off + 3] = 255;
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_ellipsized(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    baseline_y: i32,
    max_w: i32,
    raw: &str,
    lpx: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
) -> i32 {
    if max_w <= 4 || raw.is_empty() {
        return 0;
    }
    let full_w = text.measure_width(raw, lpx, scale, role);
    if full_w <= max_w {
        return surf.draw_text(text, x, baseline_y, x + max_w, raw, lpx, scale, role, color);
    }
    let ell = "...";
    let ew = text.measure_width(ell, lpx, scale, role);
    if ew >= max_w {
        return 0;
    }
    let target = max_w - ew;
    let chars: Vec<char> = raw.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let sub: String = chars[..mid].iter().collect();
        if text.measure_width(&sub, lpx, scale, role) <= target {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut clipped: String = chars[..lo].iter().collect();
    while clipped.ends_with(' ') {
        clipped.pop();
    }
    clipped.push_str(ell);
    surf.draw_text(
        text,
        x,
        baseline_y,
        x + max_w,
        &clipped,
        lpx,
        scale,
        role,
        color,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_status_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    y: i32,
    h: i32,
    max_w: i32,
    label: &str,
    fg: Rgb,
    bg: Rgb,
    bdr: Rgb,
    scale: f32,
) -> i32 {
    let b1 = px(1, scale).max(1);
    let dot_r = (2.8 * scale).max(2.2);
    let pad_l = px(8, scale);
    let dot_gap = px(5, scale);
    let pad_r = px(9, scale);
    let tw = text.measure_width(label, 10.5, scale, FontRole::UiBold);
    let pw = (pad_l + (dot_r * 2.0).round() as i32 + dot_gap + tw + pad_r).min(max_w);
    if pw < px(32, scale) {
        return 0;
    }
    let rad = pal.pill_rad(pw, h, scale);
    fill_round_rect(surf, x, y, pw, h, rad, bg);
    stroke_round_rect(surf, x, y, pw, h, rad, b1, bdr);
    let dcx = x as f32 + pad_l as f32 + dot_r;
    let dcy = y as f32 + h as f32 * 0.5;
    fill_circle(surf, dcx, dcy, dot_r, fg);
    let tx = x + pad_l + (dot_r * 2.0).round() as i32 + dot_gap;
    let baseline = text.optical_baseline_y(y, h, 10.5, scale, FontRole::UiBold);
    draw_ellipsized(
        surf,
        text,
        tx,
        baseline,
        (x + pw - px(4, scale) - tx).max(0),
        label,
        10.5,
        scale,
        FontRole::UiBold,
        fg,
    );
    pw
}

#[allow(clippy::too_many_arguments)]
fn draw_count_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    y: i32,
    h: i32,
    label: &str,
    fg: Rgb,
    bg: Rgb,
    bdr: Rgb,
    scale: f32,
) -> i32 {
    let tw = text.measure_width(label, 10.0, scale, FontRole::UiBold);
    let pw = tw + px(12, scale);
    let rad = pal.pill_rad(pw, h, scale);
    fill_round_rect(surf, x, y, pw, h, rad, bg);
    stroke_round_rect(surf, x, y, pw, h, rad, px(1, scale).max(1), bdr);
    let baseline = text.optical_baseline_y(y, h, 10.0, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        x + (pw - tw) / 2,
        baseline,
        x + pw - px(3, scale),
        label,
        10.0,
        scale,
        FontRole::UiBold,
        fg,
    );
    pw
}

// ---------------------------------------------------------------------------
// Data Model & Tree Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Type,
    Connection,
    Resources,
    Drivers,
}

impl ViewMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Type => "type",
            Self::Connection => "connection",
            Self::Resources => "resources",
            Self::Drivers => "drivers",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Type => i18n::tr("By Type"),
            Self::Connection => i18n::tr("Connection"),
            Self::Resources => i18n::tr("Resources"),
            Self::Drivers => i18n::tr("Drivers"),
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Type => i18n::tr("Devices by type"),
            Self::Connection => i18n::tr("Devices by connection"),
            Self::Resources => i18n::tr("Resources by type"),
            Self::Drivers => i18n::tr("Drivers & Firmware"),
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "type" => Some(Self::Type),
            "connection" => Some(Self::Connection),
            "resources" => Some(Self::Resources),
            "drivers" => Some(Self::Drivers),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RowKey {
    Root,
    Cat(String),
    Res(String),
    Dev(String),
    ResDev(String, String, String),
}

#[derive(Debug, Clone)]
pub struct TreeRow {
    pub key: RowKey,
    pub depth: usize,
    pub label: String,
    pub icon_key: String,
    pub badge: Badge,
    pub ghost: bool,
    pub has_children: bool,
    pub expanded: bool,
    pub dev_id: Option<String>,
    pub tooltip: String,
    pub child_count: Option<usize>,
    pub issue_count: usize,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px_i: i32, py_i: i32) -> bool {
        px_i >= self.x && px_i < self.x + self.w && py_i >= self.y && py_i < self.y + self.h
    }
}

#[derive(Debug, Clone)]
pub struct ToolButton {
    pub id: &'static str,
    pub enabled: bool,
    pub tip: String,
    pub rect: Rect,
}

#[derive(Debug, Clone, Default)]
pub struct LayoutHits {
    pub menubar_rects: [(i32, i32, i32, i32); 4],
    pub tool_buttons: Vec<ToolButton>,
    pub view_pills: Vec<(ViewMode, Rect)>,
    pub hidden_pill: Rect,
    pub inspector_pill: Rect,
    pub filter_box: Rect,
    pub filter_clear: Rect,
    pub tree_card: Rect,
    pub tree_rect: Rect,
    pub tree_content_x: i32,
    pub row_h: i32,
    pub indent: i32,
    pub scroll_track: Rect,
    pub scroll_thumb: Rect,
    pub drivers_vscroll: Option<VScrollbar>,
    pub status_rect: Rect,
    pub visible_rows: usize,
    pub inspector_props_btn: Rect,
    pub inspector_props_enabled: bool,
    pub inspector_toggle_btn: Rect,
    pub inspector_toggle_enabled: bool,
}

pub const MENU_TITLES: [&str; 4] = ["File", "Action", "View", "Help"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriversHitAction {
    RefreshAll,
    RefreshFirmware,
    SelectChoice(String, String),
    SwitchDriver(String, String),
    RollbackDriver(String),
    UpdateFirmware(String),
}

pub struct AppUi {
    pub view: ViewMode,
    pub last_tree_view: ViewMode,
    pub show_hidden: bool,
    pub show_inspector: bool,
    pub rows: Vec<TreeRow>,
    pub expanded: HashSet<RowKey>,
    pub selected: usize,
    pub scroll: usize,
    pub hover_menu: Option<usize>,
    pub active_menu: Option<usize>,
    pub hover_tool: Option<usize>,
    pub pressed_tool: Option<usize>,
    pub hover_row: Option<usize>,
    pub hover_scroll: bool,
    pub hover_view_pill: Option<usize>,
    pub hover_hidden_pill: bool,
    pub hover_inspector_pill: bool,
    pub hover_filter_box: bool,
    pub hover_filter_clear: bool,
    pub hover_inspector_props: bool,
    pub hover_inspector_toggle: bool,
    pub dragging_scroll: bool,
    pub drag_scroll_offset: i32,
    pub window_focused: bool,
    pub status_msg: String,
    pub filter_open: bool,
    pub filter_text: String,
    /// Devices that really match the filter (ancestor rows shown for context are not counted).
    pub filter_match_count: usize,
    pub hits: LayoutHits,
    pub initialized_expand: bool,
    pub drivers_state: Option<DriversState>,
    pub firmware_state: Option<FirmwareState>,
    pub drivers_check: Option<CheckResult>,
    pub drivers_selected_choice: Option<(String, String)>,
    pub drivers_scroll: i32,
    pub drivers_max_scroll: i32,
    pub drivers_hits: Vec<(DriversHitAction, Rect)>,
}

impl AppUi {
    pub fn new(view: ViewMode, show_hidden: bool) -> Self {
        let last_tree = if view == ViewMode::Drivers {
            ViewMode::Type
        } else {
            view
        };
        let mut expanded = HashSet::new();
        expanded.insert(RowKey::Root);
        Self {
            view,
            last_tree_view: last_tree,
            show_hidden,
            show_inspector: true,
            rows: Vec::new(),
            expanded,
            selected: 0,
            scroll: 0,
            hover_menu: None,
            active_menu: None,
            hover_tool: None,
            pressed_tool: None,
            hover_row: None,
            hover_scroll: false,
            hover_view_pill: None,
            hover_hidden_pill: false,
            hover_inspector_pill: false,
            hover_filter_box: false,
            hover_filter_clear: false,
            hover_inspector_props: false,
            hover_inspector_toggle: false,
            dragging_scroll: false,
            drag_scroll_offset: 0,
            window_focused: true,
            status_msg: String::new(),
            filter_open: false,
            filter_text: String::new(),
            filter_match_count: 0,
            hits: LayoutHits::default(),
            initialized_expand: false,
            drivers_state: None,
            firmware_state: None,
            drivers_check: None,
            drivers_selected_choice: None,
            drivers_scroll: 0,
            drivers_max_scroll: 0,
            drivers_hits: Vec::new(),
        }
    }

    pub fn ensure_drivers_loaded(&mut self) {
        if self.drivers_state.is_none() {
            self.refresh_drivers();
        }
    }

    pub fn refresh_drivers(&mut self) {
        let st = drivers::collect_state();
        if self.drivers_selected_choice.is_none() {
            if let Some(d) = st.display_device().or_else(|| st.devices.first()) {
                let pick = d
                    .in_use
                    .clone()
                    .or_else(|| d.choices.first().map(|c| c.package.clone()));
                if let Some(pkg) = pick {
                    self.drivers_selected_choice = Some((d.id.clone(), pkg));
                }
            }
        }
        self.drivers_state = Some(st);
        self.firmware_state = Some(drivers::collect_firmware());
        self.drivers_check = Some(drivers::check_readiness());
    }

    pub fn selected_row(&self) -> Option<&TreeRow> {
        self.rows.get(self.selected)
    }

    pub fn selected_device_id(&self) -> Option<&str> {
        self.rows
            .get(self.selected)
            .and_then(|r| r.dev_id.as_deref())
    }

    pub fn selected_device<'a>(&self, scan: &'a Scan) -> Option<&'a Device> {
        self.selected_device_id().and_then(|id| scan.devices.get(id))
    }

    pub fn rebuild_rows(&mut self, scan: &Scan, keep_selection: bool) {
        let prev_key = if keep_selection {
            self.rows.get(self.selected).map(|r| r.key.clone())
        } else {
            None
        };
        self.rows.clear();

        let tree_view = if self.view == ViewMode::Drivers {
            self.last_tree_view
        } else {
            self.view
        };

        let filter_q_raw = self.filter_text.trim();
        let filter_q = filter_q_raw.to_ascii_lowercase();
        let filter_q_uni = filter_q_raw.to_lowercase();
        let filtering = self.filter_open && !filter_q.is_empty();
        self.filter_match_count = 0;

        let matches_dev = |d: &Device| -> bool {
            if !filtering {
                return true;
            }
            d.name.to_lowercase().contains(&filter_q_uni)
                || d.category_name().to_ascii_lowercase().contains(&filter_q)
                || i18n::tr_dyn(d.category_name()).to_lowercase().contains(&filter_q_uni)
                || d.driver.to_ascii_lowercase().contains(&filter_q)
                || d.manufacturer.to_lowercase().contains(&filter_q_uni)
                || d.devpath
                    .as_deref()
                    .map(|p| p.to_ascii_lowercase().contains(&filter_q))
                    .unwrap_or(false)
                || d.hwids
                    .iter()
                    .any(|h| h.to_ascii_lowercase().contains(&filter_q))
        };

        if !self.initialized_expand {
            self.expanded.insert(RowKey::Root);
            if tree_view == ViewMode::Type {
                for (cat_key, devs) in scan.categories(self.show_hidden) {
                    if devs.iter().any(|d| d.problem.is_some()) {
                        self.expanded.insert(RowKey::Cat(cat_key));
                    }
                }
            } else if tree_view == ViewMode::Connection {
                self.expanded.insert(RowKey::Dev("computer".into()));
            }
            self.initialized_expand = true;
        }

        let (total_devs, _, total_probs, _) = scan.counts(self.show_hidden);
        let root_open = filtering || self.expanded.contains(&RowKey::Root);
        self.rows.push(TreeRow {
            key: RowKey::Root,
            depth: 0,
            label: scan.host.clone(),
            icon_key: "computer".into(),
            badge: Badge::None,
            ghost: false,
            has_children: true,
            expanded: root_open,
            dev_id: None,
            tooltip: String::new(),
            child_count: Some(total_devs),
            issue_count: total_probs,
        });

        if root_open {
            match tree_view {
                ViewMode::Type | ViewMode::Drivers => {
                    for (cat_key, devs) in scan.categories(self.show_hidden) {
                        let filtered: Vec<&Device> =
                            devs.into_iter().filter(|d| matches_dev(d)).collect();
                        if filtered.is_empty() {
                            continue;
                        }
                        let rk = RowKey::Cat(cat_key.clone());
                        let is_open = filtering || self.expanded.contains(&rk);
                        let cat_issues = filtered.iter().filter(|d| d.problem.is_some()).count();
                        self.rows.push(TreeRow {
                            key: rk,
                            depth: 1,
                            label: hw::category_name(&cat_key).to_string(),
                            icon_key: cat_key.clone(),
                            badge: Badge::None,
                            ghost: false,
                            has_children: true,
                            expanded: is_open,
                            dev_id: None,
                            tooltip: String::new(),
                            child_count: Some(filtered.len()),
                            issue_count: cat_issues,
                        });
                        if filtering {
                            self.filter_match_count += filtered.len();
                        }
                        if is_open {
                            for d in filtered {
                                self.rows.push(device_row(d, 2, false, false, None, 0));
                            }
                        }
                    }
                }
                ViewMode::Connection => {
                    if let Some(comp) = scan.devices.get("computer") {
                        self.push_conn_subtree(scan, comp, 1, filtering, &matches_dev);
                    }
                }
                ViewMode::Resources => {
                    for (kind, entries) in scan.resources_by_type(self.show_hidden) {
                        let filtered: Vec<(String, &Device)> = entries
                            .into_iter()
                            .filter(|(txt, d)| {
                                !filtering
                                    || matches_dev(d)
                                    || txt.to_ascii_lowercase().contains(&filter_q)
                            })
                            .collect();
                        if filtered.is_empty() {
                            continue;
                        }
                        if filtering {
                            self.filter_match_count += filtered.len();
                        }
                        let rk = RowKey::Res(kind.clone());
                        let is_open = filtering || self.expanded.contains(&rk);
                        let res_issues = filtered
                            .iter()
                            .filter(|(_, d)| d.problem.is_some())
                            .count();
                        self.rows.push(TreeRow {
                            key: rk,
                            depth: 1,
                            label: hw::resource_group_name(&kind).to_string(),
                            icon_key: "system".into(),
                            badge: Badge::None,
                            ghost: false,
                            has_children: true,
                            expanded: is_open,
                            dev_id: None,
                            tooltip: String::new(),
                            child_count: Some(filtered.len()),
                            issue_count: res_issues,
                        });
                        if is_open {
                            for (txt, d) in filtered {
                                let label = if kind == "IRQ" {
                                    format!("(PCI) {txt}  {}", d.name)
                                } else {
                                    format!("[{txt}]  {}", d.name)
                                };
                                self.rows.push(TreeRow {
                                    key: RowKey::ResDev(d.id.clone(), kind.clone(), txt),
                                    depth: 2,
                                    label,
                                    icon_key: d.icon_key().to_string(),
                                    badge: badge_of(d),
                                    ghost: false,
                                    has_children: false,
                                    expanded: false,
                                    dev_id: Some(d.id.clone()),
                                    tooltip: if d.problem.is_some() {
                                        d.status_text().to_string()
                                    } else {
                                        String::new()
                                    },
                                    child_count: None,
                                    issue_count: 0,
                                });
                            }
                        }
                    }
                }
            }
        }

        if let Some(pk) = prev_key {
            if let Some(idx) = self.rows.iter().position(|r| r.key == pk) {
                self.selected = idx;
            } else {
                self.selected = self.selected.min(self.rows.len().saturating_sub(1));
            }
        } else {
            self.selected = 0;
        }
        self.clamp_scroll();
    }

    fn push_conn_subtree<F>(
        &mut self,
        scan: &Scan,
        dev: &Device,
        depth: usize,
        filtering: bool,
        matches_dev: &F,
    ) where
        F: Fn(&Device) -> bool,
    {
        let kids = scan.children(&dev.id, self.show_hidden);
        if filtering && !subtree_matches(scan, dev, self.show_hidden, matches_dev) {
            return;
        }
        if filtering && matches_dev(dev) {
            self.filter_match_count += 1;
        }
        let has_kids = !kids.is_empty();
        let rk = RowKey::Dev(dev.id.clone());
        let is_open = has_kids && (filtering || self.expanded.contains(&rk));
        let kid_count = if has_kids { Some(kids.len()) } else { None };
        let kid_issues = kids.iter().filter(|k| k.problem.is_some()).count();
        self.rows
            .push(device_row(dev, depth, has_kids, is_open, kid_count, kid_issues));
        if is_open {
            for k in kids {
                self.push_conn_subtree(scan, k, depth + 1, filtering, matches_dev);
            }
        }
    }

    pub fn select_device(&mut self, scan: &Scan, dev_id: &str) -> bool {
        let Some(dev) = scan.devices.get(dev_id) else {
            return false;
        };
        if dev.hidden && !self.show_hidden {
            self.show_hidden = true;
        }
        self.expanded.insert(RowKey::Root);
        match self.view {
            ViewMode::Type | ViewMode::Drivers => {
                self.expanded.insert(RowKey::Cat(dev.category.clone()));
            }
            ViewMode::Connection => {
                let mut cur = scan.shown_parent(dev, self.show_hidden);
                let mut guard = 0;
                while let Some(pid) = cur {
                    self.expanded.insert(RowKey::Dev(pid.clone()));
                    if pid == "computer" || guard > 32 {
                        break;
                    }
                    cur = scan
                        .devices
                        .get(&pid)
                        .and_then(|d| scan.shown_parent(d, self.show_hidden));
                    guard += 1;
                }
            }
            ViewMode::Resources => {
                if let Some((rk, _)) = dev.resources.first() {
                    self.expanded.insert(RowKey::Res(rk.clone()));
                }
            }
        }
        self.rebuild_rows(scan, false);
        if let Some(idx) = self
            .rows
            .iter()
            .position(|r| r.dev_id.as_deref() == Some(dev_id))
        {
            self.selected = idx;
            self.ensure_selected_visible();
            return true;
        }
        false
    }

    pub fn toggle_expand_at(&mut self, scan: &Scan, idx: usize) {
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        if !row.has_children {
            return;
        }
        if self.expanded.contains(&row.key) {
            self.expanded.remove(&row.key);
        } else {
            self.expanded.insert(row.key);
        }
        self.rebuild_rows(scan, true);
    }

    pub fn expand_at(&mut self, scan: &Scan, idx: usize, open: bool) {
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        if !row.has_children {
            return;
        }
        if open {
            self.expanded.insert(row.key);
        } else {
            self.expanded.remove(&row.key);
        }
        self.rebuild_rows(scan, true);
    }

    pub fn expand_recursive(&mut self, scan: &Scan, idx: usize) {
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        match row.key {
            RowKey::Root => {
                self.expanded.insert(RowKey::Root);
                for (k, _) in scan.categories(self.show_hidden) {
                    self.expanded.insert(RowKey::Cat(k));
                }
                for (k, _) in scan.resources_by_type(self.show_hidden) {
                    self.expanded.insert(RowKey::Res(k));
                }
                for id in scan.devices.keys() {
                    self.expanded.insert(RowKey::Dev(id.clone()));
                }
            }
            RowKey::Cat(k) => {
                self.expanded.insert(RowKey::Cat(k));
            }
            RowKey::Res(k) => {
                self.expanded.insert(RowKey::Res(k));
            }
            RowKey::Dev(id) => {
                let mut stack = vec![id];
                while let Some(cur) = stack.pop() {
                    self.expanded.insert(RowKey::Dev(cur.clone()));
                    for kid in scan.children(&cur, self.show_hidden) {
                        stack.push(kid.id.clone());
                    }
                }
            }
            RowKey::ResDev(_, _, _) => {}
        }
        self.rebuild_rows(scan, true);
    }

    pub fn ensure_selected_visible(&mut self) {
        let vis = self.hits.visible_rows.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + vis {
            self.scroll = self.selected + 1 - vis;
        }
        self.clamp_scroll();
    }

    pub fn clamp_scroll(&mut self) {
        let vis = self.hits.visible_rows.max(1);
        let max_s = self.rows.len().saturating_sub(vis);
        if self.scroll > max_s {
            self.scroll = max_s;
        }
    }

    /// Recompute hover state for menubar / toolbar / view pills / filter box / tree / inspector.
    pub fn update_hover(&mut self, pointer: Option<(i32, i32)>) -> bool {
        let (hm, ht, hr, hs, hvp, hhp, hip, hfb, hfc, hipr, hitg) = match pointer {
            Some((x, y)) => (
                self.hits
                    .menubar_rects
                    .iter()
                    .position(|&(rx, ry, rw, rh)| x >= rx && x < rx + rw && y >= ry && y < ry + rh),
                self.hits
                    .tool_buttons
                    .iter()
                    .position(|b| b.enabled && b.rect.contains(x, y)),
                self.row_at(x, y),
                self.hits.scroll_thumb.w > 0 && self.hits.scroll_thumb.contains(x, y),
                self.hits
                    .view_pills
                    .iter()
                    .position(|(_, r)| r.contains(x, y)),
                self.hits.hidden_pill.w > 0 && self.hits.hidden_pill.contains(x, y),
                self.hits.inspector_pill.w > 0 && self.hits.inspector_pill.contains(x, y),
                self.hits.filter_box.w > 0 && self.hits.filter_box.contains(x, y),
                self.hits.filter_clear.w > 0 && self.hits.filter_clear.contains(x, y),
                self.hits.inspector_props_enabled && self.hits.inspector_props_btn.contains(x, y),
                self.hits.inspector_toggle_enabled && self.hits.inspector_toggle_btn.contains(x, y),
            ),
            None => (
                None, None, None, false, None, false, false, false, false, false, false,
            ),
        };
        let changed = hm != self.hover_menu
            || ht != self.hover_tool
            || hr != self.hover_row
            || hs != self.hover_scroll
            || hvp != self.hover_view_pill
            || hhp != self.hover_hidden_pill
            || hip != self.hover_inspector_pill
            || hfb != self.hover_filter_box
            || hfc != self.hover_filter_clear
            || hipr != self.hover_inspector_props
            || hitg != self.hover_inspector_toggle;
        self.hover_menu = hm;
        self.hover_tool = ht;
        self.hover_row = hr;
        self.hover_scroll = hs;
        self.hover_view_pill = hvp;
        self.hover_hidden_pill = hhp;
        self.hover_inspector_pill = hip;
        self.hover_filter_box = hfb;
        self.hover_filter_clear = hfc;
        self.hover_inspector_props = hipr;
        self.hover_inspector_toggle = hitg;
        changed
    }

    // -----------------------------------------------------------------------
    // Paint (NFUA OS 5.0 — C6 Titanium Neon + Clean Light)
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut IconCache,
        pal: &Palette,
        scale: f32,
        scan: &Scan,
        helper_installed: Option<bool>,
        working: Option<&str>,
    ) {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let b1 = px(1, scale).max(1);
        let lpx = 12.0f32;
        let pad = px(12, scale);

        surf.clear(pal.window);

        let (total_devs, total_cats, total_probs, _) = scan.counts(self.show_hidden);
        let sel_dev = self.selected_device(scan);
        let (dis_on, dis_word, dis_tip, assess_opt) = devctl::action_info(
            &scan.src,
            sel_dev.and_then(|d| d.devpath.as_deref()),
            helper_installed,
            working,
        );

        // ================================================================ 1. Menubar Header Strip
        let mb_h = px(28, scale);
        surf.fill_rect(0, 0, w, mb_h, pal.chrome);
        let mut mx = px(8, scale);
        let mitem_h = px(22, scale);
        let mitem_y = (mb_h - mitem_h) / 2;
        for (i, &title) in MENU_TITLES.iter().enumerate() {
            let lbl = i18n::tr(title);
            let tw = text.measure_width(lbl, lpx, scale, FontRole::UiRegular);
            let item_w = tw + px(16, scale);
            let r = (mx, mitem_y, item_w, mitem_h);
            self.hits.menubar_rects[i] = r;
            let mr = pal.rad(6, item_w, mitem_h, scale);
            if self.active_menu == Some(i) {
                fill_round_rect(surf, mx, mitem_y, item_w, mitem_h, mr, pal.accent_soft);
                stroke_round_rect(surf, mx, mitem_y, item_w, mitem_h, mr, b1, pal.accent_border);
            } else if self.hover_menu == Some(i) {
                fill_round_rect(surf, mx, mitem_y, item_w, mitem_h, mr, pal.hover);
            }
            let m_base = text.optical_baseline_y(mitem_y, mitem_h, lpx, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                mx + px(8, scale),
                m_base,
                mx + item_w - px(4, scale),
                lbl,
                lpx,
                scale,
                FontRole::UiRegular,
                if self.active_menu == Some(i) {
                    pal.accent
                } else {
                    pal.text
                },
            );
            mx += item_w + px(2, scale);
        }

        // Right side of Menubar: Hardware Health Summary Pills
        if w - mx >= px(180, scale) {
            let mut sx = w - pad;
            let sp_h = px(20, scale);
            let sp_y = (mb_h - sp_h) / 2;
            if total_probs > 0 {
                let issue_lbl = if i18n::current_locale() == "en" {
                    format!(
                        "{} issue{}",
                        total_probs,
                        if total_probs == 1 { "" } else { "s" }
                    )
                } else {
                    format!("{}: {total_probs}", i18n::tr("Issue"))
                };
                let pw = text.measure_width(&issue_lbl, 10.5, scale, FontRole::UiBold) + px(24, scale);
                if sx - pw > mx + px(16, scale) {
                    sx -= pw;
                    draw_status_pill(
                        surf,
                        text,
                        pal,
                        sx,
                        sp_y,
                        sp_h,
                        pw,
                        &issue_lbl,
                        pal.warn_fg,
                        pal.warn_bg,
                        pal.warn_border,
                        scale,
                    );
                    sx -= px(6, scale);
                }
            } else {
                let ok_lbl = i18n::tr("All healthy");
                let pw = text.measure_width(ok_lbl, 10.5, scale, FontRole::UiBold) + px(24, scale);
                if sx - pw > mx + px(16, scale) {
                    sx -= pw;
                    draw_status_pill(
                        surf,
                        text,
                        pal,
                        sx,
                        sp_y,
                        sp_h,
                        pw,
                        ok_lbl,
                        pal.ok_fg,
                        pal.ok_bg,
                        pal.ok_border,
                        scale,
                    );
                    sx -= px(6, scale);
                }
            }
            let tot_lbl = if i18n::current_locale() == "en" {
                format!("{total_devs} devices · {total_cats} groups")
            } else {
                format!(
                    "{}: {total_devs} · {}: {total_cats}",
                    i18n::tr("Devices"),
                    i18n::tr("Category")
                )
            };
            let ttw = text.measure_width(&tot_lbl, 10.0, scale, FontRole::UiBold) + px(14, scale);
            if sx - ttw > mx + px(12, scale) {
                draw_count_badge(
                    surf,
                    text,
                    pal,
                    sx - ttw,
                    sp_y,
                    sp_h,
                    &tot_lbl,
                    pal.badge_fg,
                    pal.badge_bg,
                    pal.badge_border,
                    scale,
                );
            }
        }

        // ================================================================ 2. Modern Toolbar + Always-Visible Search/Filter Bar
        let tb_y = mb_h;
        let tb_h = px(40, scale);
        let ic_sz = px(16, scale);
        let btn_sz = px(28, scale);
        let btn_y = tb_y + (tb_h - btn_sz) / 2;
        surf.fill_rect(0, tb_y, w, tb_h, pal.chrome);
        surf.fill_rect(0, tb_y, w, b1, modern_mix(pal.line, pal.chrome, 0.45));

        let show_dev_btns = sel_dev.is_some() && self.view != ViewMode::Drivers;
        self.hits.tool_buttons.clear();
        let mut tx = pad;
        let sep_gap = px(7, scale);

        let mut push_btn = |surf: &mut ShmSurface,
                            icons: &mut IconCache,
                            tx: &mut i32,
                            id: &'static str,
                            icon: &'static str,
                            enabled: bool,
                            tip: String| {
            let idx = self.hits.tool_buttons.len();
            let r = Rect::new(*tx, btn_y, btn_sz, btn_sz);
            let trad = pal.tile_rad(r.w, r.h, scale);
            if enabled {
                if self.pressed_tool == Some(idx) {
                    fill_round_rect(surf, r.x, r.y, r.w, r.h, trad, pal.pressed);
                    stroke_round_rect(surf, r.x, r.y, r.w, r.h, trad, b1, pal.accent_border);
                } else if self.hover_tool == Some(idx) {
                    fill_round_rect(surf, r.x, r.y, r.w, r.h, trad, pal.button_hover);
                    stroke_round_rect(surf, r.x, r.y, r.w, r.h, trad, b1, pal.tb_hover_border);
                } else {
                    fill_round_rect(surf, r.x, r.y, r.w, r.h, trad, pal.card2);
                    stroke_round_rect(surf, r.x, r.y, r.w, r.h, trad, b1, pal.border);
                }
            } else {
                fill_round_rect(surf, r.x, r.y, r.w, r.h, trad, pal.chrome);
                stroke_round_rect(
                    surf,
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    trad,
                    b1,
                    modern_mix(pal.border, pal.chrome, 0.55),
                );
            }
            let glyph = icons.tool(icon, ic_sz as u32, enabled, pal).clone();
            glyph.blit_to(surf, r.x + (r.w - ic_sz) / 2, r.y + (r.h - ic_sz) / 2);
            self.hits.tool_buttons.push(ToolButton {
                id,
                enabled,
                tip,
                rect: r,
            });
            *tx += btn_sz + px(4, scale);
        };
        let draw_sep = |surf: &mut ShmSurface, tx: &mut i32| {
            *tx += px(2, scale);
            surf.fill_rect(*tx, tb_y + px(8, scale), b1, tb_h - px(16, scale), pal.line);
            *tx += sep_gap;
        };

        push_btn(surf, icons, &mut tx, "back", "back", false, i18n::tr("Back").into());
        push_btn(
            surf,
            icons,
            &mut tx,
            "forward",
            "forward",
            false,
            i18n::tr("Forward").into(),
        );
        draw_sep(surf, &mut tx);
        push_btn(
            surf,
            icons,
            &mut tx,
            "properties",
            "properties",
            sel_dev.is_some() && self.view != ViewMode::Drivers,
            i18n::tr("Opens the properties dialog box for the current selection.").into(),
        );
        push_btn(
            surf,
            icons,
            &mut tx,
            "help",
            "help",
            true,
            i18n::tr("About Device Manager").into(),
        );
        draw_sep(surf, &mut tx);
        push_btn(
            surf,
            icons,
            &mut tx,
            "scan",
            "scan",
            true,
            i18n::tr("Scan for changed or new hardware").into(),
        );
        if show_dev_btns {
            draw_sep(surf, &mut tx);
            push_btn(
                surf,
                icons,
                &mut tx,
                "update",
                "update",
                false,
                i18n::tr("No other driver or firmware is offered for this device.").into(),
            );
            push_btn(
                surf,
                icons,
                &mut tx,
                "disable",
                if dis_word == "Enable" {
                    "enable"
                } else {
                    "disable"
                },
                dis_on,
                i18n::tr_dyn(&dis_tip).into_owned(),
            );
            push_btn(
                surf,
                icons,
                &mut tx,
                "uninstall",
                "uninstall",
                false,
                i18n::tr(devctl::READ_ONLY_TIP).into(),
            );
        }

        // Inline Rounded Search / Filter Box on the right side of the Toolbar
        self.hits.filter_box = Rect::default();
        self.hits.filter_clear = Rect::default();
        let avail_search = w - pad - tx - px(10, scale);
        let search_h = px(28, scale);
        let search_y = tb_y + (tb_h - search_h) / 2;
        if avail_search >= px(100, scale) {
            let sw = avail_search.clamp(px(140, scale), px(340, scale));
            let fbox = Rect::new(w - pad - sw, search_y, sw, search_h);
            self.hits.filter_box = fbox;
            let s_rad = pal.input_rad(fbox.w, fbox.h, scale);
            let s_bg = if self.filter_open {
                modern_mix(pal.field, pal.accent, 0.06)
            } else if self.hover_filter_box {
                pal.hover
            } else {
                pal.field
            };
            fill_round_rect(surf, fbox.x, fbox.y, fbox.w, fbox.h, s_rad, s_bg);
            stroke_round_rect(
                surf,
                fbox.x,
                fbox.y,
                fbox.w,
                fbox.h,
                s_rad,
                if self.filter_open {
                    px(2, scale).max(2)
                } else {
                    b1
                },
                if self.filter_open {
                    pal.field_border_focus
                } else if self.hover_filter_box {
                    pal.border_strong
                } else {
                    pal.border
                },
            );

            // Search icon (reuses scan lens / magnifying cue)
            let has_text = !self.filter_text.trim().is_empty();
            let count_txt = if self.filter_open && has_text {
                let n = self.filter_match_count;
                if i18n::current_locale() == "en" {
                    format!("{n} match{}", if n == 1 { "" } else { "es" })
                } else {
                    format!("{}: {n}", i18n::tr("Found"))
                }
            } else {
                String::new()
            };
            let clear_w = if self.filter_open || !self.filter_text.is_empty() {
                px(24, scale)
            } else {
                0
            };
            let count_w = if !count_txt.is_empty() && sw >= px(210, scale) {
                text.measure_width(&count_txt, 10.0, scale, FontRole::UiBold) + px(14, scale)
            } else {
                0
            };
            let badge_w = if !self.filter_open && self.filter_text.is_empty() && sw >= px(210, scale)
            {
                let kw = text.measure_width("Ctrl+F", 9.5, scale, FontRole::UiBold) + px(12, scale);
                let kh = px(18, scale);
                let kx = fbox.x + fbox.w - kw - px(6, scale);
                let ky = fbox.y + (fbox.h - kh) / 2;
                let krad = pal.rad(5, kw, kh, scale);
                fill_round_rect(surf, kx, ky, kw, kh, krad, pal.card2);
                stroke_round_rect(surf, kx, ky, kw, kh, krad, b1, pal.border);
                let k_tw = text.measure_width("Ctrl+F", 9.5, scale, FontRole::UiBold);
                let k_base = text.optical_baseline_y(ky, kh, 9.5, scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    kx + (kw - k_tw) / 2,
                    k_base,
                    kx + kw - px(4, scale),
                    "Ctrl+F",
                    9.5,
                    scale,
                    FontRole::UiBold,
                    pal.text_dim,
                );
                kw + px(8, scale)
            } else {
                0
            };

            // Magnifier vector cue on left inside input
            let lens_r = (3.6 * scale).max(3.0);
            let lens_cx = fbox.x + px(13, scale);
            let lens_cy = fbox.y + fbox.h / 2 - px(1, scale);
            stroke_round_rect(
                surf,
                lens_cx - lens_r.round() as i32,
                lens_cy - lens_r.round() as i32,
                (lens_r * 2.0).round() as i32,
                (lens_r * 2.0).round() as i32,
                lens_r.round() as i32,
                px(1, scale).max(1),
                pal.text_dim,
            );
            surf.fill_rect(
                lens_cx + px(3, scale),
                lens_cy + px(3, scale),
                px(4, scale),
                px(2, scale).max(2),
                pal.text_dim,
            );

            let text_x = fbox.x + px(24, scale);
            let right_reserve = clear_w + count_w + badge_w + px(6, scale);
            let text_max_w = (fbox.w - (text_x - fbox.x) - right_reserve).max(px(24, scale));
            let f_base = text.optical_baseline_y(fbox.y, fbox.h, 11.5, scale, FontRole::UiRegular);

            if self.filter_text.is_empty() {
                let ph = if text_max_w >= px(160, scale) {
                    i18n::tr("Filter devices, drivers, IDs...")
                } else {
                    i18n::tr("Filter devices...")
                };
                draw_ellipsized(
                    surf,
                    text,
                    text_x,
                    f_base,
                    text_max_w,
                    ph,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                if self.filter_open {
                    surf.fill_rect(
                        text_x,
                        fbox.y + px(6, scale),
                        b1,
                        fbox.h - px(12, scale),
                        pal.accent,
                    );
                }
            } else {
                let drawn = draw_ellipsized(
                    surf,
                    text,
                    text_x,
                    f_base,
                    text_max_w,
                    &self.filter_text,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.field_text,
                );
                if self.filter_open {
                    let cx = (text_x + drawn + px(1, scale)).min(text_x + text_max_w);
                    surf.fill_rect(
                        cx,
                        fbox.y + px(6, scale),
                        b1,
                        fbox.h - px(12, scale),
                        pal.accent,
                    );
                }
            }

            if count_w > 0 {
                let ch = px(18, scale);
                let cx = fbox.x + fbox.w - clear_w - count_w;
                let cy = fbox.y + (fbox.h - ch) / 2;
                let (cfg, cbg, cbdr) = if self.filter_match_count == 0 {
                    (pal.warn_fg, pal.warn_bg, pal.warn_border)
                } else {
                    (pal.accent, pal.accent_soft, pal.accent_border)
                };
                draw_count_badge(surf, text, pal, cx, cy, ch, &count_txt, cfg, cbg, cbdr, scale);
            }

            if clear_w > 0 {
                let cr = Rect::new(fbox.x + fbox.w - clear_w, fbox.y, clear_w, fbox.h);
                self.hits.filter_clear = cr;
                if self.hover_filter_clear {
                    let csz = px(18, scale);
                    let cx0 = cr.x + (cr.w - csz) / 2;
                    let cy0 = cr.y + (cr.h - csz) / 2;
                    fill_round_rect(
                        surf,
                        cx0,
                        cy0,
                        csz,
                        csz,
                        pal.pill_rad(csz, csz, scale),
                        pal.hover,
                    );
                }
                surf.draw_x_mark(
                    cr.x + (cr.w - px(8, scale)) / 2,
                    cr.y + (cr.h - px(8, scale)) / 2,
                    px(8, scale),
                    px(8, scale),
                    px(1, scale),
                    b1,
                    if self.hover_filter_clear {
                        pal.text
                    } else {
                        pal.text_dim
                    },
                );
            }
        }

        // ================================================================ 3. View & Inspector Pill Strip
        let mut content_y = tb_y + tb_h;
        self.hits.view_pills.clear();
        self.hits.hidden_pill = Rect::default();
        self.hits.inspector_pill = Rect::default();

        if h >= px(220, scale) {
            let vs_h = px(34, scale);
            surf.fill_rect(0, content_y, w, vs_h, pal.chrome);
            surf.fill_rect(0, content_y + vs_h - b1, w, b1, pal.line);

            let ph = px(24, scale);
            let py = content_y + (vs_h - ph) / 2;
            let mut vx = pad;

            for (vi, vm) in [
                ViewMode::Type,
                ViewMode::Connection,
                ViewMode::Resources,
                ViewMode::Drivers,
            ]
            .into_iter()
            .enumerate()
            {
                let lbl = vm.label();
                let active = self.view == vm;
                let hov = !active && self.hover_view_pill == Some(vi);
                let role = if active {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                };
                let pw = text.measure_width(lbl, 11.5, scale, role) + px(18, scale);
                if vx + pw > w - pad {
                    break;
                }
                let pr = Rect::new(vx, py, pw, ph);
                self.hits.view_pills.push((vm, pr));
                let rad = pal.pill_rad(pr.w, pr.h, scale);
                let bg = if active {
                    pal.accent
                } else if hov {
                    pal.button_hover
                } else {
                    pal.card2
                };
                fill_round_rect(surf, pr.x, pr.y, pr.w, pr.h, rad, bg);
                if !active {
                    stroke_round_rect(
                        surf,
                        pr.x,
                        pr.y,
                        pr.w,
                        pr.h,
                        rad,
                        b1,
                        if hov { pal.border_strong } else { pal.border },
                    );
                }
                let p_tw = text.measure_width(lbl, 11.5, scale, role);
                let p_base = text.optical_baseline_y(pr.y, pr.h, 11.5, scale, role);
                surf.draw_text(
                    text,
                    pr.x + ((pr.w - p_tw) / 2).max(px(4, scale)),
                    p_base,
                    pr.x + pr.w - px(4, scale),
                    lbl,
                    11.5,
                    scale,
                    role,
                    if active { pal.accent_text } else { pal.text },
                );
                vx += pw + px(6, scale);
            }

            // Right-side pills: `Details` (Inspector toggle) + `Hidden` toggle
            let mut rx = w - pad;
            if self.view != ViewMode::Drivers && w >= px(640, scale) {
                let d_lbl = i18n::tr("Details");
                let d_role = if self.show_inspector {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                };
                let dw = text.measure_width(d_lbl, 11.5, scale, d_role) + px(18, scale);
                if rx - dw > vx + px(16, scale) {
                    rx -= dw;
                    let dr = Rect::new(rx, py, dw, ph);
                    self.hits.inspector_pill = dr;
                    let drad = pal.pill_rad(dr.w, dr.h, scale);
                    fill_round_rect(
                        surf,
                        dr.x,
                        dr.y,
                        dr.w,
                        dr.h,
                        drad,
                        if self.show_inspector {
                            pal.accent_soft
                        } else if self.hover_inspector_pill {
                            pal.button_hover
                        } else {
                            pal.card2
                        },
                    );
                    stroke_round_rect(
                        surf,
                        dr.x,
                        dr.y,
                        dr.w,
                        dr.h,
                        drad,
                        b1,
                        if self.show_inspector {
                            pal.accent_border
                        } else if self.hover_inspector_pill {
                            pal.border_strong
                        } else {
                            pal.border
                        },
                    );
                    let d_tw = text.measure_width(d_lbl, 11.5, scale, d_role);
                    let d_base = text.optical_baseline_y(dr.y, dr.h, 11.5, scale, d_role);
                    surf.draw_text(
                        text,
                        dr.x + ((dr.w - d_tw) / 2).max(px(4, scale)),
                        d_base,
                        dr.x + dr.w - px(4, scale),
                        d_lbl,
                        11.5,
                        scale,
                        d_role,
                        if self.show_inspector {
                            pal.accent
                        } else {
                            pal.text_dim
                        },
                    );
                    rx -= px(6, scale);
                }
            }

            if self.view != ViewMode::Drivers {
                let h_lbl = i18n::tr("Hidden");
                let h_role = if self.show_hidden {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                };
                let hw_p = text.measure_width(h_lbl, 11.5, scale, h_role) + px(18, scale);
                if rx - hw_p > vx + px(8, scale) {
                    rx -= hw_p;
                    let hr = Rect::new(rx, py, hw_p, ph);
                    self.hits.hidden_pill = hr;
                    let hrad = pal.pill_rad(hr.w, hr.h, scale);
                    fill_round_rect(
                        surf,
                        hr.x,
                        hr.y,
                        hr.w,
                        hr.h,
                        hrad,
                        if self.show_hidden {
                            pal.accent_soft
                        } else if self.hover_hidden_pill {
                            pal.button_hover
                        } else {
                            pal.card2
                        },
                    );
                    stroke_round_rect(
                        surf,
                        hr.x,
                        hr.y,
                        hr.w,
                        hr.h,
                        hrad,
                        b1,
                        if self.show_hidden {
                            pal.accent_border
                        } else if self.hover_hidden_pill {
                            pal.border_strong
                        } else {
                            pal.border
                        },
                    );
                    let h_tw = text.measure_width(h_lbl, 11.5, scale, h_role);
                    let h_base = text.optical_baseline_y(hr.y, hr.h, 11.5, scale, h_role);
                    surf.draw_text(
                        text,
                        hr.x + ((hr.w - h_tw) / 2).max(px(4, scale)),
                        h_base,
                        hr.x + hr.w - px(4, scale),
                        h_lbl,
                        11.5,
                        scale,
                        h_role,
                        if self.show_hidden {
                            pal.accent
                        } else {
                            pal.text_dim
                        },
                    );
                }
            }

            content_y += vs_h;
        } else {
            surf.fill_rect(0, content_y - b1, w, b1, pal.line);
        }

        // ================================================================ 4. Modern Status Bar
        let sb_h = px(24, scale);
        let sb_y = (h - sb_h).max(content_y);
        self.hits.status_rect = Rect::new(0, sb_y, w, h - sb_y);
        surf.fill_rect(0, sb_y, w, h - sb_y, pal.chrome);
        surf.fill_rect(0, sb_y, w, b1, pal.line);

        let status_text: Cow<'_, str> = if !self.status_msg.is_empty() {
            i18n::tr_dyn(&self.status_msg)
        } else if let Some(ti) = self.hover_tool {
            self.hits
                .tool_buttons
                .get(ti)
                .map(|b| i18n::tr_dyn(&b.tip))
                .unwrap_or_default()
        } else if let Some(ri) = self.hover_row {
            self.rows
                .get(ri)
                .map(|r| i18n::tr_dyn(&r.tooltip))
                .unwrap_or_default()
        } else if self.hover_inspector_toggle && !dis_tip.is_empty() {
            i18n::tr_dyn(&dis_tip)
        } else {
            Cow::Borrowed("")
        };
        let hint_str = i18n::tr("Ctrl+F Filter  ·  F5 Scan  ·  Enter Properties");
        let hint_w = if w >= px(640, scale) {
            text.measure_width(hint_str, 10.5, scale, FontRole::UiRegular) + px(16, scale)
        } else {
            0
        };
        if !status_text.is_empty() {
            let st_base = text.optical_baseline_y(sb_y, sb_h, 11.0, scale, FontRole::UiRegular);
            draw_ellipsized(
                surf,
                text,
                pad,
                st_base,
                (w - pad * 2 - hint_w).max(px(40, scale)),
                &status_text,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }
        if hint_w > 0 {
            let hw_txt = text.measure_width(hint_str, 10.5, scale, FontRole::UiRegular);
            let h_base = text.optical_baseline_y(sb_y, sb_h, 10.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                w - pad - hw_txt,
                h_base,
                w - pad,
                hint_str,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_faint,
            );
        }

        // ================================================================ 5. Main Workspace
        let area_h = (sb_y - content_y).max(1);
        self.hits.inspector_props_btn = Rect::default();
        self.hits.inspector_props_enabled = false;
        self.hits.inspector_toggle_btn = Rect::default();
        self.hits.inspector_toggle_enabled = false;

        if self.view == ViewMode::Drivers {
            self.hits.tree_rect = Rect::new(0, content_y, w, area_h);
            self.hits.tree_card = self.hits.tree_rect;
            self.hits.scroll_track = Rect::default();
            self.hits.scroll_thumb = Rect::default();
            self.hits.drivers_vscroll = None;
            // Keep menubar, toolbar, pill strip, and status bar intact on any scroll offset.
            let saved = save_rows_outside(surf, content_y, sb_y);
            self.render_drivers_view(surf, text, pal, scale, scan, 0, content_y, w, area_h);
            restore_rows_outside(surf, &saved, content_y, sb_y);
            clip_hits_to_band(&mut self.drivers_hits, content_y, sb_y);
            return;
        }

        let ws_pad_x = pad;
        let ws_pad_y = px(10, scale);
        let ws_x = ws_pad_x;
        let ws_y = content_y + ws_pad_y;
        let ws_w = (w - ws_pad_x * 2).max(px(120, scale));
        let ws_h = (area_h - ws_pad_y * 2).max(px(64, scale));
        let split_gap = px(12, scale);

        let show_insp = self.show_inspector && ws_w >= px(640, scale);
        let insp_w = if show_insp {
            ((ws_w as f32 * 0.34).round() as i32).clamp(px(270, scale), px(370, scale))
        } else {
            0
        };
        let tree_card_w = if insp_w > 0 {
            (ws_w - insp_w - split_gap).max(px(240, scale))
        } else {
            ws_w
        };
        let card = Rect::new(ws_x, ws_y, tree_card_w, ws_h);
        self.hits.tree_card = card;

        // ---- 5A. Elevated Hardware Tree Card
        pal.draw_card(surf, card.x, card.y, card.w, card.h, scale);
        let card_rad = pal.card_rad(card.w, card.h, scale);

        let card_hdr_h = px(32, scale).min((card.h / 3).max(px(22, scale)));
        fill_round_rect(
            surf,
            card.x + b1,
            card.y + b1,
            (card.w - b1 * 2).max(0),
            (card_hdr_h - b1).max(0),
            (card_rad - b1).max(0),
            pal.card2,
        );
        surf.fill_rect(
            card.x + b1,
            card.y + card_hdr_h / 2,
            (card.w - b1 * 2).max(0),
            (card_hdr_h - card_hdr_h / 2 - b1).max(0),
            pal.card2,
        );
        surf.fill_rect(
            card.x + b1,
            card.y + card_hdr_h - b1,
            (card.w - b1 * 2).max(0),
            b1,
            pal.line,
        );
        let card_meta = if self.filter_open && !self.filter_text.trim().is_empty() {
            if i18n::current_locale() == "en" {
                format!(
                    "{} match{}",
                    self.filter_match_count,
                    if self.filter_match_count == 1 { "" } else { "es" }
                )
            } else {
                format!("{}: {}", i18n::tr("Found"), self.filter_match_count)
            }
        } else if self.show_hidden {
            if i18n::current_locale() == "en" {
                format!("{total_devs} devices · Hidden shown")
            } else {
                format!("{}: {total_devs} · {}", i18n::tr("Devices"), i18n::tr("Show hidden devices"))
            }
        } else if i18n::current_locale() == "en" {
            format!("{total_devs} devices")
        } else {
            format!("{}: {total_devs}", i18n::tr("Devices"))
        };
        let cm_w = text.measure_width(&card_meta, 10.5, scale, FontRole::UiRegular);
        let hdr_title_max = (card.w - cm_w - px(42, scale)).max(px(80, scale));
        let chdr_base = text.optical_baseline_y(card.y, card_hdr_h, 12.0, scale, FontRole::UiBold);
        draw_ellipsized(
            surf,
            text,
            card.x + px(14, scale),
            chdr_base,
            hdr_title_max,
            self.view.title(),
            12.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        if card.w > cm_w + px(150, scale) {
            let cm_base = text.optical_baseline_y(card.y, card_hdr_h, 10.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                card.x + card.w - px(14, scale) - cm_w,
                cm_base,
                card.x + card.w - px(12, scale),
                &card_meta,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }

        // Inner tree viewport
        let vp_x = card.x + b1;
        let vp_y = card.y + card_hdr_h;
        let vp_w_raw = (card.w - b1 * 2).max(1);
        let vp_h = (card.h - card_hdr_h - px(4, scale)).max(1);
        let row_h = px(28, scale).max(24);
        let indent = px(20, scale);
        self.hits.row_h = row_h;
        self.hits.indent = indent;
        self.hits.tree_content_x = card.x + px(8, scale);

        let vis = (vp_h / row_h).max(1) as usize;
        self.hits.visible_rows = vis;
        self.clamp_scroll();

        let need_sb = self.rows.len() > vis;
        let sb_w = if need_sb { px(12, scale) } else { 0 };
        let content_w = (vp_w_raw - sb_w - if need_sb { px(2, scale) } else { 0 }).max(1);
        self.hits.tree_rect = Rect::new(vp_x, vp_y, content_w, vp_h);

        let vp_bot = vp_y + vp_h;
        let row_ins = px(6, scale);
        let row_sep = modern_mix(pal.card, pal.line, 0.42);
        let bar_w = px(3, scale).max(3);

        let start = self.scroll;
        for (vi, row) in self.rows.iter().skip(start).take(vis + 1).enumerate() {
            let idx = start + vi;
            let ry = vp_y + vi as i32 * row_h;
            if ry >= vp_bot {
                break;
            }
            let draw_h = row_h.min(vp_bot - ry);
            let is_sel = idx == self.selected;
            let is_hov = self.hover_row == Some(idx);
            let is_cat_header = matches!(
                row.key,
                RowKey::Root | RowKey::Cat(_) | RowKey::Res(_)
            );

            // Row hover / selection pill
            let pr_x = vp_x + row_ins;
            let pr_w = (content_w - row_ins * 2).max(8);
            let pr_y = ry + px(2, scale);
            let pr_h = (draw_h - px(4, scale)).max(2);
            let row_rad = pal.rad(7, pr_w, row_h - px(4, scale), scale);

            if is_sel {
                let fill = if self.window_focused {
                    pal.tree_sel
                } else {
                    pal.selected_inactive
                };
                fill_round_rect(surf, pr_x, pr_y, pr_w, pr_h, row_rad, fill);
                if self.window_focused && draw_h >= px(16, scale) {
                    stroke_round_rect(surf, pr_x, pr_y, pr_w, pr_h, row_rad, b1, pal.accent_border);
                    let bh = (pr_h - px(8, scale)).max(px(8, scale));
                    let by = pr_y + (pr_h - bh) / 2;
                    fill_round_rect(
                        surf,
                        pr_x + px(2, scale),
                        by,
                        bar_w,
                        bh,
                        pal.pill_rad(bar_w, bh, scale),
                        pal.accent,
                    );
                }
            } else if is_hov {
                fill_round_rect(surf, pr_x, pr_y, pr_w, pr_h, row_rad, pal.hover_list);
            } else if is_cat_header && draw_h >= row_h {
                surf.fill_rect(
                    vp_x + px(10, scale),
                    ry + row_h - b1,
                    (content_w - px(20, scale)).max(0),
                    b1,
                    row_sep,
                );
            }

            let base_x = self.hits.tree_content_x;
            let x_item = base_x + (row.depth as i32 + 1) * indent;

            // Branch chevron
            if row.has_children {
                let chev = icons.chevron(row.expanded, ic_sz as u32, pal).clone();
                let cx = base_x + row.depth as i32 * indent + (indent - ic_sz) / 2;
                let cy = ry + (row_h - ic_sz) / 2;
                chev.blit_to_clipped(surf, cx, cy, vp_bot);
            }

            // Row icon
            let ic = icons
                .device(&row.icon_key, ic_sz as u32, row.badge, row.ghost, pal)
                .clone();
            let ix = x_item + px(2, scale);
            let iy = ry + (row_h - ic_sz) / 2;
            ic.blit_to_clipped(surf, ix, iy, vp_bot);

            let tx_lbl = ix + ic_sz + px(7, scale);
            let row_right = vp_x + content_w - px(10, scale);
            let baseline = text.optical_baseline_y(ry, row_h, lpx, scale, FontRole::UiRegular);

            // Compute right-hand status pill or category badges BEFORE drawing text so text ellipsizes cleanly!
            let mut right_used = 0i32;
            if draw_h >= row_h - px(4, scale) {
                let badge_h = px(20, scale);
                let badge_y = ry + (row_h - badge_h) / 2;

                if let Some(cnt) = row.child_count {
                    // Category / Root / Parent device count badge (+ optional issue badge)
                    let cnt_str = cnt.to_string();
                    let mut rx_b = row_right;
                    if row.issue_count > 0 && row_right - tx_lbl >= px(160, scale) {
                        let iss_lbl = if i18n::current_locale() == "en" {
                            format!(
                                "{} issue{}",
                                row.issue_count,
                                if row.issue_count == 1 { "" } else { "s" }
                            )
                        } else {
                            format!("{}: {}", i18n::tr("Issue"), row.issue_count)
                        };
                        let iss_w = text.measure_width(&iss_lbl, 10.0, scale, FontRole::UiBold)
                            + px(12, scale);
                        if rx_b - iss_w > tx_lbl + px(40, scale) {
                            rx_b -= iss_w;
                            draw_count_badge(
                                surf,
                                text,
                                pal,
                                rx_b,
                                badge_y,
                                badge_h,
                                &iss_lbl,
                                pal.warn_fg,
                                pal.warn_bg,
                                pal.warn_border,
                                scale,
                            );
                            rx_b -= px(6, scale);
                            right_used += iss_w + px(6, scale);
                        }
                    }
                    let cw = text.measure_width(&cnt_str, 10.0, scale, FontRole::UiBold)
                        + px(12, scale);
                    if rx_b - cw > tx_lbl + px(28, scale) {
                        draw_count_badge(
                            surf,
                            text,
                            pal,
                            rx_b - cw,
                            badge_y,
                            badge_h,
                            &cnt_str,
                            if is_sel { pal.accent } else { pal.badge_fg },
                            if is_sel { pal.accent_soft } else { pal.badge_bg },
                            if is_sel {
                                pal.accent_border
                            } else {
                                pal.badge_border
                            },
                            scale,
                        );
                        right_used += cw + px(8, scale);
                    }
                } else if row.dev_id.is_some() && row_right - tx_lbl >= px(170, scale) {
                    // Device Status Indicator Pill (Enabled / Disabled / Warning)
                    let (st_lbl, st_fg, st_bg, st_bdr) = match row.badge {
                        Badge::Disabled => (i18n::tr("Disabled"), pal.dis_fg, pal.dis_bg, pal.dis_border),
                        Badge::Warning => (i18n::tr("Warning"), pal.warn_fg, pal.warn_bg, pal.warn_border),
                        Badge::None => (i18n::tr("Enabled"), pal.ok_fg, pal.ok_bg, pal.ok_border),
                    };
                    let est_w =
                        text.measure_width(st_lbl, 10.5, scale, FontRole::UiBold) + px(24, scale);
                    if row_right - est_w > tx_lbl + px(50, scale) {
                        let drawn_w = draw_status_pill(
                            surf,
                            text,
                            pal,
                            row_right - est_w,
                            badge_y,
                            badge_h,
                            est_w,
                            st_lbl,
                            st_fg,
                            st_bg,
                            st_bdr,
                            scale,
                        );
                        right_used += drawn_w + px(10, scale);
                    }
                }
            }

            // Row label
            let fg = if is_sel && self.window_focused {
                pal.tree_sel_text
            } else if row.ghost {
                pal.text_dim
            } else {
                pal.tree_text
            };
            let role = if is_cat_header || is_sel {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let max_lbl_w = (row_right - right_used - tx_lbl).max(16);
            if baseline <= vp_bot {
                let disp_row_lbl: Cow<'_, str> = if matches!(row.key, RowKey::Root) {
                    Cow::Borrowed(&row.label)
                } else {
                    i18n::tr_dyn(&row.label)
                };
                draw_ellipsized(
                    surf,
                    text,
                    tx_lbl,
                    baseline,
                    max_lbl_w,
                    &disp_row_lbl,
                    lpx,
                    scale,
                    role,
                    fg,
                );
            }
        }

        // Slim rounded vertical scrollbar inside tree card
        if need_sb {
            let sx = card.x + card.w - sb_w - px(3, scale);
            let sy = vp_y + px(4, scale);
            let sh = (vp_h - px(8, scale)).max(4);
            self.hits.scroll_track = Rect::new(sx, sy, sb_w, sh);
            let tr_rad = pal.pill_rad(sb_w, sh, scale);
            fill_round_rect(surf, sx, sy, sb_w, sh, tr_rad, pal.scroll_track);
            let (thumb_off, handle_h) =
                scroll_thumb_geom(sh, vis, self.rows.len(), self.scroll, px(24, scale));
            let ty = sy + thumb_off;
            let tw = (sb_w - px(4, scale)).max(4);
            let thumb = Rect::new(sx + (sb_w - tw) / 2, ty, tw, handle_h);
            self.hits.scroll_thumb = thumb;
            let col = if self.dragging_scroll || self.hover_scroll {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            fill_round_rect(
                surf,
                thumb.x,
                thumb.y,
                thumb.w,
                thumb.h,
                pal.pill_rad(thumb.w, thumb.h, scale),
                col,
            );
        } else {
            self.hits.scroll_track = Rect::default();
            self.hits.scroll_thumb = Rect::default();
            self.hits.drivers_vscroll = None;
        }

        // Crisp card border cleanup
        stroke_round_rect(surf, card.x, card.y, card.w, card.h, card_rad, b1, pal.border);

        // ---- 5B. Elevated Device Properties Inspector Card
        if insp_w > 0 {
            let ir = Rect::new(card.x + card.w + split_gap, card.y, insp_w, card.h);
            self.render_inspector_card(
                surf,
                text,
                icons,
                pal,
                scale,
                scan,
                ir,
                sel_dev,
                dis_on,
                dis_word,
                &dis_tip,
                assess_opt.as_ref(),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_inspector_card(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut IconCache,
        pal: &Palette,
        scale: f32,
        scan: &Scan,
        ir: Rect,
        sel_dev: Option<&Device>,
        dis_on: bool,
        dis_word: &str,
        dis_tip: &str,
        assess: Option<&devctl::Assessment>,
    ) {
        let b1 = px(1, scale).max(1);
        pal.draw_card(surf, ir.x, ir.y, ir.w, ir.h, scale);
        let card_rad = pal.card_rad(ir.w, ir.h, scale);
        let ip = px(16, scale);
        let ix = ir.x + ip;
        let iw = (ir.w - ip * 2).max(px(100, scale));
        let mut iy = ir.y + ip;
        let max_y = ir.y + ir.h - ip;

        if let Some(dev) = sel_dev {
            // Header: 32px icon tile + Device title + Category
            let tile_sz = px(44, scale);
            let ic_sz = px(28, scale);
            fill_round_rect(
                surf,
                ix,
                iy,
                tile_sz,
                tile_sz,
                pal.tile_rad(tile_sz, tile_sz, scale),
                pal.card2,
            );
            stroke_round_rect(
                surf,
                ix,
                iy,
                tile_sz,
                tile_sz,
                pal.tile_rad(tile_sz, tile_sz, scale),
                b1,
                pal.border,
            );
            let ic = icons
                .device(dev.icon_key(), ic_sz as u32, badge_of(dev), dev.faded || dev.hidden, pal)
                .clone();
            ic.blit_to(surf, ix + (tile_sz - ic_sz) / 2, iy + (tile_sz - ic_sz) / 2);

            let tx = ix + tile_sz + px(12, scale);
            let tw = (iw - tile_sz - px(12, scale)).max(px(60, scale));
            let title_lines =
                crate::props_dialog::wrap_lines(text, &dev.name, tw, 13.5, scale, FontRole::UiBold);
            let mut ty = iy + px(14, scale);
            for ln in title_lines.iter().take(2) {
                draw_ellipsized(surf, text, tx, ty, tw, ln, 13.5, scale, FontRole::UiBold, pal.text);
                ty += px(18, scale);
            }
            draw_ellipsized(
                surf,
                text,
                tx,
                ty + px(2, scale),
                tw,
                &i18n::tr_dyn(dev.category_name()),
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );

            iy = (iy + tile_sz).max(ty + px(6, scale)) + px(12, scale);

            // Status Indicator Pill + Manufacturer / Subsystem chip
            let st_h = px(22, scale);
            let (st_lbl, st_fg, st_bg, st_bdr) = match badge_of(dev) {
                Badge::Disabled => (i18n::tr("Disabled"), pal.dis_fg, pal.dis_bg, pal.dis_border),
                Badge::Warning => (i18n::tr("Warning"), pal.warn_fg, pal.warn_bg, pal.warn_border),
                Badge::None => (i18n::tr("Enabled"), pal.ok_fg, pal.ok_bg, pal.ok_border),
            };
            let sw = draw_status_pill(surf, text, pal, ix, iy, st_h, iw, st_lbl, st_fg, st_bg, st_bdr, scale);
            if !dev.subsystem.is_empty() && sw + px(54, scale) < iw {
                let sub_lbl = dev.subsystem.to_ascii_uppercase();
                draw_count_badge(
                    surf,
                    text,
                    pal,
                    ix + sw + px(6, scale),
                    iy,
                    st_h,
                    &sub_lbl,
                    pal.badge_fg,
                    pal.badge_bg,
                    pal.badge_border,
                    scale,
                );
            }
            iy += st_h + px(12, scale);

            // Subcard with key hardware & driver properties
            let drv = hw::driver_info(scan, dev);
            let mut kv: Vec<(&str, String, bool)> = vec![
                (i18n::tr("Status"), i18n::tr_dyn(dev.status_text()).into_owned(), false),
                (
                    i18n::tr("Manufacturer"),
                    if dev.manufacturer.is_empty() {
                        i18n::tr("Unknown").into()
                    } else {
                        i18n::tr_dyn(&dev.manufacturer).into_owned()
                    },
                    false,
                ),
                (
                    i18n::tr("Driver"),
                    if drv.none {
                        i18n::tr("No driver loaded").into()
                    } else if !drv.module.is_empty() && drv.module != drv.name {
                        format!("{} ({})", drv.name, drv.module)
                    } else {
                        drv.name.clone()
                    },
                    false,
                ),
            ];
            if !drv.none && !drv.version.is_empty() {
                kv.push((i18n::tr("Version"), drv.version.clone(), false));
            }
            if !dev.location.is_empty() {
                kv.push((i18n::tr("Location"), dev.location.clone(), false));
            }
            if !dev.resources.is_empty() {
                let res_val = if i18n::current_locale() == "en" {
                    format!(
                        "{} assigned ({})",
                        dev.resources.len(),
                        dev.resources[0].0
                    )
                } else {
                    format!(
                        "{} ({})",
                        dev.resources.len(),
                        i18n::tr_dyn(&dev.resources[0].0)
                    )
                };
                kv.push((i18n::tr("Resources"), res_val, false));
            }
            if let Some(hwid) = dev.hwids.first() {
                kv.push((i18n::tr("Hardware ID"), hwid.clone(), true));
            }

            let btn_h = px(32, scale);
            let btn_gap = px(10, scale);
            let sub_pad = px(11, scale);
            let row_step = px(20, scale);
            let safety_reserve = if assess.is_some_and(|a| !a.can || !a.risks.is_empty()) {
                px(54, scale)
            } else {
                0
            };
            let max_kv_h = (max_y - iy - btn_h - safety_reserve - px(20, scale)).max(row_step * 2);
            let fit_rows = ((max_kv_h - sub_pad * 2) / row_step).max(1) as usize;
            let show_rows = kv.len().min(fit_rows);
            let sub_h = sub_pad * 2 + show_rows as i32 * row_step;

            if iy + sub_h + btn_h + px(12, scale) <= max_y {
                pal.draw_subcard(surf, ix, iy, iw, sub_h, scale);
                let kw = kv
                    .iter()
                    .take(show_rows)
                    .map(|(k, _, _)| text.measure_width(k, 11.0, scale, FontRole::UiBold))
                    .max()
                    .unwrap_or(0)
                    + px(10, scale);
                let col2 = ix + sub_pad + kw.clamp(px(92, scale), (iw * 46 / 100).max(px(92, scale)));
                let val_w = (ix + iw - sub_pad - col2).max(px(40, scale));
                let mut ry = iy + sub_pad;
                for (k, v, is_mono) in kv.iter().take(show_rows) {
                    draw_ellipsized(
                        surf,
                        text,
                        ix + sub_pad,
                        ry + px(13, scale),
                        (col2 - ix - sub_pad - px(6, scale)).max(px(36, scale)),
                        k,
                        11.0,
                        scale,
                        FontRole::UiBold,
                        pal.text_dim,
                    );
                    let role = if *is_mono {
                        FontRole::Mono
                    } else {
                        FontRole::UiRegular
                    };
                    draw_ellipsized(
                        surf,
                        text,
                        col2,
                        ry + px(13, scale),
                        val_w,
                        v,
                        11.0,
                        scale,
                        role,
                        pal.text,
                    );
                    ry += row_step;
                }
                iy += sub_h + px(10, scale);
            }

            // Full-Control Safety / Problem Notice Card (if applicable)
            if let Some(a) = assess {
                let notice = if !a.can && !a.blocked.is_empty() {
                    Some((
                        format!("{}: {}", i18n::tr("Protected"), i18n::tr_dyn(&a.blocked)),
                        pal.danger_bg,
                        pal.danger_border,
                        pal.danger_fg,
                    ))
                } else if !a.risks.is_empty() {
                    let first = a.risks.iter().find(|r| r.red).unwrap_or(&a.risks[0]);
                    let bg = if first.red { pal.danger_bg } else { pal.warn_bg };
                    let bdr = if first.red {
                        pal.danger_border
                    } else {
                        pal.warn_border
                    };
                    let fg = if first.red { pal.danger_fg } else { pal.warn_fg };
                    Some((
                        format!("{}: {}", i18n::tr("Caution"), i18n::tr_dyn(&first.text)),
                        bg,
                        bdr,
                        fg,
                    ))
                } else {
                    None
                };

                if let Some((msg, bg, bdr, fg)) = notice {
                    let nlines = crate::props_dialog::wrap_lines(
                        text,
                        &msg,
                        iw - px(20, scale),
                        10.5,
                        scale,
                        FontRole::UiRegular,
                    );
                    let show_n = nlines.len().clamp(1, 2);
                    let nh = show_n as i32 * px(14, scale) + px(12, scale);
                    if iy + nh + btn_h + px(10, scale) <= max_y {
                        let nrad = pal.tile_rad(iw, nh, scale);
                        fill_round_rect(surf, ix, iy, iw, nh, nrad, bg);
                        stroke_round_rect(surf, ix, iy, iw, nh, nrad, b1, bdr);
                        for (li, line) in nlines.iter().take(show_n).enumerate() {
                            draw_ellipsized(
                                surf,
                                text,
                                ix + px(10, scale),
                                iy + px(15, scale) + li as i32 * px(14, scale),
                                iw - px(20, scale),
                                line,
                                10.5,
                                scale,
                                FontRole::UiRegular,
                                fg,
                            );
                        }
                        iy += nh + px(10, scale);
                    }
                }
            }

            // Primary Action Pills (`Properties` + `Disable`/`Enable`)
            if iy + btn_h <= max_y {
                let props_lbl = i18n::tr("Properties");
                let dis_disp = i18n::tr_dyn(dis_word);
                let ptw = text.measure_width(props_lbl, 11.5, scale, FontRole::UiBold);
                let ttw = text.measure_width(&dis_disp, 11.5, scale, FontRole::UiBold);
                let avail_btns = (iw - btn_gap).max(px(80, scale));
                let half = avail_btns / 2;
                let p_need = ptw + px(18, scale);
                let t_need = ttw + px(18, scale);
                let bw = if p_need <= half && t_need <= avail_btns - half {
                    half
                } else {
                    let sum = (p_need + t_need).max(1);
                    ((p_need as i64 * avail_btns as i64 / sum as i64) as i32)
                        .clamp(px(64, scale), (avail_btns - px(64, scale)).max(px(64, scale)))
                };
                let pr = Rect::new(ix, iy, bw, btn_h);
                let tr = Rect::new(ix + bw + btn_gap, iy, iw - bw - btn_gap, btn_h);
                self.hits.inspector_props_btn = pr;
                self.hits.inspector_props_enabled = true;
                self.hits.inspector_toggle_btn = tr;
                self.hits.inspector_toggle_enabled = dis_on;

                let prad = pal.pill_rad(pr.w, pr.h, scale);
                let p_bg = if self.hover_inspector_props {
                    pal.accent_border
                } else {
                    pal.accent
                };
                fill_round_rect(surf, pr.x, pr.y, pr.w, pr.h, prad, p_bg);
                let pr_base = text.optical_baseline_y(pr.y, pr.h, 11.5, scale, FontRole::UiBold);
                draw_ellipsized(
                    surf,
                    text,
                    pr.x + ((pr.w - ptw) / 2).max(px(6, scale)),
                    pr_base,
                    (pr.w - px(12, scale)).max(8),
                    props_lbl,
                    11.5,
                    scale,
                    FontRole::UiBold,
                    pal.accent_text,
                );

                let trad = pal.pill_rad(tr.w, tr.h, scale);
                let turning_on = dis_word == "Enable";
                let (t_bg, t_bdr, t_fg) = if !dis_on {
                    (pal.chrome, pal.border, pal.disabled_text)
                } else if turning_on {
                    let solid = if pal.light {
                        (0x16, 0xa3, 0x4a)
                    } else {
                        (0x15, 0x80, 0x3d)
                    };
                    let hov = if pal.light {
                        (0x15, 0x80, 0x3d)
                    } else {
                        (0x16, 0xa3, 0x4a)
                    };
                    (
                        if self.hover_inspector_toggle { hov } else { solid },
                        solid,
                        ON_STATUS,
                    )
                } else {
                    (
                        if self.hover_inspector_toggle {
                            modern_mix(pal.danger_bg, pal.card2, 0.25)
                        } else {
                            pal.danger_bg
                        },
                        if self.hover_inspector_toggle {
                            pal.danger_fg
                        } else {
                            pal.danger_border
                        },
                        pal.danger_fg,
                    )
                };
                fill_round_rect(surf, tr.x, tr.y, tr.w, tr.h, trad, t_bg);
                stroke_round_rect(surf, tr.x, tr.y, tr.w, tr.h, trad, b1, t_bdr);
                let tr_base = text.optical_baseline_y(tr.y, tr.h, 11.5, scale, FontRole::UiBold);
                draw_ellipsized(
                    surf,
                    text,
                    tr.x + ((tr.w - ttw) / 2).max(px(6, scale)),
                    tr_base,
                    (tr.w - px(12, scale)).max(8),
                    &dis_disp,
                    11.5,
                    scale,
                    FontRole::UiBold,
                    t_fg,
                );
            } else if !dis_tip.is_empty() {
                // Narrow vertical fallback: leave hits disabled cleanly.
            }
        } else if let Some(row) = self.selected_row().cloned() {
            // Category / Root summary card
            let tile_sz = px(44, scale);
            let ic_sz = px(28, scale);
            fill_round_rect(
                surf,
                ix,
                iy,
                tile_sz,
                tile_sz,
                pal.tile_rad(tile_sz, tile_sz, scale),
                pal.card2,
            );
            stroke_round_rect(
                surf,
                ix,
                iy,
                tile_sz,
                tile_sz,
                pal.tile_rad(tile_sz, tile_sz, scale),
                b1,
                pal.border,
            );
            let ic = icons
                .device(&row.icon_key, ic_sz as u32, row.badge, false, pal)
                .clone();
            ic.blit_to(surf, ix + (tile_sz - ic_sz) / 2, iy + (tile_sz - ic_sz) / 2);

            let tx = ix + tile_sz + px(12, scale);
            let tw = (iw - tile_sz - px(12, scale)).max(px(60, scale));
            let row_disp_lbl: Cow<'_, str> = if matches!(row.key, RowKey::Root) {
                Cow::Borrowed(&row.label)
            } else {
                i18n::tr_dyn(&row.label)
            };
            draw_ellipsized(
                surf,
                text,
                tx,
                iy + px(18, scale),
                tw,
                &row_disp_lbl,
                14.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let sub_lbl = if matches!(row.key, RowKey::Root) {
                i18n::tr("Local Computer")
            } else {
                i18n::tr("Hardware Category")
            };
            draw_ellipsized(
                surf,
                text,
                tx,
                iy + px(36, scale),
                tw,
                sub_lbl,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            iy += tile_sz + px(14, scale);

            let n_cnt = row.child_count.unwrap_or(0);
            let cnt_str = if i18n::current_locale() == "en" {
                format!("{n_cnt} device{}", if n_cnt == 1 { "" } else { "s" })
            } else {
                format!("{}: {n_cnt}", i18n::tr("Devices"))
            };
            let st_h = px(22, scale);
            let cw = draw_count_badge(
                surf,
                text,
                pal,
                ix,
                iy,
                st_h,
                &cnt_str,
                pal.badge_fg,
                pal.badge_bg,
                pal.badge_border,
                scale,
            );
            if row.issue_count > 0 {
                let iss = if i18n::current_locale() == "en" {
                    format!(
                        "{} issue{}",
                        row.issue_count,
                        if row.issue_count == 1 { "" } else { "s" }
                    )
                } else {
                    format!("{}: {}", i18n::tr("Issue"), row.issue_count)
                };
                draw_status_pill(
                    surf,
                    text,
                    pal,
                    ix + cw + px(6, scale),
                    iy,
                    st_h,
                    iw - cw - px(6, scale),
                    &iss,
                    pal.warn_fg,
                    pal.warn_bg,
                    pal.warn_border,
                    scale,
                );
            } else {
                draw_status_pill(
                    surf,
                    text,
                    pal,
                    ix + cw + px(6, scale),
                    iy,
                    st_h,
                    iw - cw - px(6, scale),
                    i18n::tr("All working"),
                    pal.ok_fg,
                    pal.ok_bg,
                    pal.ok_border,
                    scale,
                );
            }
            iy += st_h + px(16, scale);

            let hint = i18n::tr("Select any hardware device in the tree to view its status, driver details, bus resources, and full-control actions.");
            let lines =
                crate::props_dialog::wrap_lines(text, hint, iw - px(16, scale), 11.5, scale, FontRole::UiRegular);
            let box_h = lines.len() as i32 * px(16, scale) + px(20, scale);
            if iy + box_h <= max_y {
                pal.draw_subcard(surf, ix, iy, iw, box_h, scale);
                let mut hy = iy + px(22, scale);
                for ln in &lines {
                    surf.draw_text(
                        text,
                        ix + px(10, scale),
                        hy,
                        ix + iw - px(10, scale),
                        ln,
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    hy += px(16, scale);
                }
            }
        }

        stroke_round_rect(surf, ir.x, ir.y, ir.w, ir.h, card_rad, b1, pal.border);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_drivers_view(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        scan: &Scan,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        self.drivers_hits.clear();
        self.hits.drivers_vscroll = None;
        self.hits.scroll_track = Rect::default();
        self.hits.scroll_thumb = Rect::default();
        let m = px(14, scale);
        let sb_w = px(10, scale).max(8);
        let b1 = px(1, scale).max(1);
        let lpx = 12.0f32;
        let sm_px = 11.0f32;
        surf.fill_rect(x, y, w, h, pal.window);

        let view_top = y;
        let view_bot = y + h;
        let mut cy = y + m - self.drivers_scroll;
        let bx = x + m;
        let bw = (w - 2 * m - sb_w - px(4, scale)).max(px(240, scale));

        let draw_btn = |surf: &mut ShmSurface,
                        text: &mut TextEngine,
                        r: Rect,
                        label: &str,
                        enabled: bool,
                        primary: bool| {
            if r.y + r.h < view_top || r.y > view_bot {
                return;
            }
            let rad = pal.pill_rad(r.w, r.h, scale);
            let bg = if !enabled {
                pal.chrome
            } else if primary {
                pal.accent
            } else {
                pal.card2
            };
            let border = if !enabled {
                pal.button_border_disabled
            } else if primary {
                pal.accent
            } else {
                pal.button_border
            };
            let fg = if !enabled {
                pal.disabled_text
            } else if primary {
                pal.accent_text
            } else {
                pal.text
            };
            fill_round_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
            if !primary || !enabled {
                stroke_round_rect(surf, r.x, r.y, r.w, r.h, rad, b1, border);
            }
            let role = if primary && enabled {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let tw = text.measure_width(label, sm_px, scale, role);
            let tx = r.x + ((r.w - tw) / 2).max(px(6, scale));
            let ty = text.optical_baseline_y(r.y, r.h, sm_px, scale, role);
            draw_ellipsized(
                surf,
                text,
                tx,
                ty,
                (r.w - 12).max(8),
                label,
                sm_px,
                scale,
                role,
                fg,
            );
        };

        // Header bar: Drivers & Firmware + Refresh + Check Firmware Updates
        let hdr_h = px(32, scale);
        if cy + hdr_h >= view_top && cy <= view_bot {
            let ref_lbl = i18n::tr("Refresh");
            let fw_lbl = i18n::tr("Check Firmware Updates");
            let ref_btn_w =
                (text.measure_width(ref_lbl, sm_px, scale, FontRole::UiRegular) + px(22, scale))
                    .max(px(82, scale));
            let fw_btn_w =
                (text.measure_width(fw_lbl, sm_px, scale, FontRole::UiRegular) + px(22, scale))
                    .max(px(158, scale));
            let btn_h = px(26, scale);
            let fw_r = Rect::new(bx + bw - fw_btn_w, cy + px(2, scale), fw_btn_w, btn_h);
            let ref_r = Rect::new(fw_r.x - px(8, scale) - ref_btn_w, cy + px(2, scale), ref_btn_w, btn_h);
            draw_ellipsized(
                surf,
                text,
                bx,
                cy + px(20, scale),
                (ref_r.x - px(10, scale) - bx).max(px(80, scale)),
                i18n::tr("Drivers & Firmware"),
                15.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let gated = drivers::change_gate().is_some();
            draw_btn(surf, text, ref_r, ref_lbl, true, false);
            draw_btn(surf, text, fw_r, fw_lbl, !gated, false);
            self.drivers_hits.push((DriversHitAction::RefreshAll, ref_r));
            if !gated {
                self.drivers_hits.push((DriversHitAction::RefreshFirmware, fw_r));
            }
        }
        cy += hdr_h + px(8, scale);

        // Gate / readiness banner
        let gate_msg = drivers::change_gate().or_else(|| {
            self.drivers_check
                .as_ref()
                .and_then(|c| c.hold.clone())
        });
        if let Some(ref banner) = gate_msg {
            let bh = px(28, scale);
            if cy + bh >= view_top && cy <= view_bot {
                let rad = pal.tile_rad(bw, bh, scale);
                fill_round_rect(surf, bx, cy, bw, bh, rad, pal.warn_bg);
                stroke_round_rect(surf, bx, cy, bw, bh, rad, b1, pal.warn_border);
                draw_ellipsized(
                    surf,
                    text,
                    bx + px(12, scale),
                    cy + px(18, scale),
                    bw - px(24, scale),
                    &i18n::tr_dyn(banner),
                    sm_px,
                    scale,
                    FontRole::UiRegular,
                    pal.warn_fg,
                );
            }
            cy += bh + px(10, scale);
        }

        let can_mutate = drivers::change_gate().is_none()
            && self
                .drivers_check
                .as_ref()
                .map(|c| c.hold.is_none())
                .unwrap_or(false);

        // Section 1: Distro Driver Manager
        let st_opt = self.drivers_state.clone();
        if let Some(ref st) = st_opt {
            if !st.devices.is_empty() {
                for dev in &st.devices {
                    let row_h = px(24, scale);
                    let choices_h = (dev.choices.len() as i32 * row_h).max(row_h);
                    let mut info_rows: Vec<(&str, String)> = vec![
                        (i18n::tr("Driver in use:"), i18n::tr_dyn(&dev.in_use_label).into_owned()),
                        (i18n::tr("Variable refresh:"), i18n::tr_dyn(&st.vrr.note).into_owned()),
                        (i18n::tr("Kernel builds:"), i18n::tr_dyn(&st.dkms.note).into_owned()),
                    ];
                    if let Some(ref ld) = dev.loaded {
                        let kind = match ld.open {
                            Some(true) => i18n::tr("open kernel module"),
                            Some(false) => i18n::tr("proprietary kernel module"),
                            None => i18n::tr("Loaded"),
                        };
                        info_rows.insert(1, (i18n::tr("Loaded module:"), format!("{} ({kind})", ld.version)));
                    }
                    if let Some(ref prev) = dev.previous {
                        info_rows.push((
                            i18n::tr("Previous driver:"),
                            format!("{} ({})", prev.label, prev.date),
                        ));
                    }
                    let kw = info_rows
                        .iter()
                        .map(|(k, _)| text.measure_width(k, sm_px, scale, FontRole::UiBold))
                        .max()
                        .unwrap_or(0)
                        + px(24, scale);
                    let col2_off = kw.clamp(px(136, scale), (bw * 44 / 100).max(px(136, scale)));
                    let col2 = bx + col2_off;
                    let val_w = (bx + bw - px(14, scale) - col2).max(px(80, scale));
                    let info_lines: Vec<(&str, Vec<String>)> = info_rows
                        .into_iter()
                        .map(|(k, v)| {
                            let mut lines = crate::props_dialog::wrap_lines(
                                text,
                                &v,
                                val_w,
                                sm_px,
                                scale,
                                FontRole::UiRegular,
                            );
                            if lines.is_empty() {
                                lines.push(String::new());
                            }
                            (k, lines)
                        })
                        .collect();
                    let meta_rows: usize = info_lines.iter().map(|(_, l)| l.len()).sum();
                    let box_h = px(36, scale)
                        + meta_rows as i32 * px(18, scale)
                        + choices_h
                        + px(50, scale);
                    if cy + box_h >= view_top && cy <= view_bot {
                        pal.draw_card(surf, bx, cy, bw, box_h, scale);
                        let title = if dev.model.is_empty() {
                            format!("{}: {}", i18n::tr("Device"), dev.id)
                        } else if dev.display {
                            format!("{}: {}", i18n::tr("Display adapter"), dev.model)
                        } else {
                            dev.model.clone()
                        };
                        surf.draw_text(
                            text,
                            bx + px(14, scale),
                            cy + px(21, scale),
                            bx + bw - px(14, scale),
                            &title,
                            13.0,
                            scale,
                            FontRole::UiBold,
                            pal.text,
                        );
                        let mut ry = cy + px(40, scale);
                        for (k, lines) in &info_lines {
                            draw_ellipsized(
                                surf,
                                text,
                                bx + px(14, scale),
                                ry,
                                (col2 - bx - px(20, scale)).max(px(40, scale)),
                                k,
                                sm_px,
                                scale,
                                FontRole::UiBold,
                                pal.text_dim,
                            );
                            for line in lines {
                                surf.draw_text(
                                    text,
                                    col2,
                                    ry,
                                    bx + bw - px(14, scale),
                                    line,
                                    sm_px,
                                    scale,
                                    FontRole::UiRegular,
                                    pal.text,
                                );
                                ry += px(18, scale);
                            }
                        }
                        ry += px(6, scale);
                        let sel_pkg = self
                            .drivers_selected_choice
                            .as_ref()
                            .filter(|(did, _)| did == &dev.id)
                            .map(|(_, p)| p.as_str())
                            .or(dev.in_use.as_deref());
                        for ch in &dev.choices {
                            let cr = Rect::new(
                                bx + px(12, scale),
                                ry - px(12, scale),
                                bw - px(24, scale),
                                row_h,
                            );
                            let is_sel = sel_pkg == Some(ch.package.as_str());
                            if is_sel {
                                let rr_rad = pal.rad(6, cr.w, cr.h, scale);
                                fill_round_rect(
                                    surf,
                                    cr.x,
                                    cr.y,
                                    cr.w,
                                    cr.h,
                                    rr_rad,
                                    pal.accent_soft,
                                );
                            }
                            let rad = px(13, scale);
                            let r_cx = cr.x as f32 + px(10, scale) as f32;
                            let r_cy = cr.y as f32 + cr.h as f32 * 0.5;
                            let rf = rad as f32 * 0.5;
                            fill_circle(
                                surf,
                                r_cx,
                                r_cy,
                                rf,
                                if is_sel { pal.accent } else { pal.border },
                            );
                            fill_circle(
                                surf,
                                r_cx,
                                r_cy,
                                (rf - 1.5 * scale).max(2.0),
                                pal.field,
                            );
                            if is_sel {
                                fill_circle(surf, r_cx, r_cy, (rf * 0.48).max(2.0), pal.accent);
                            }

                            let mut tags = Vec::new();
                            if ch.in_use {
                                tags.push(i18n::tr("in use"));
                            }
                            if ch.recommended {
                                tags.push(i18n::tr("recommended"));
                            }
                            if ch.installed && !ch.in_use {
                                tags.push(i18n::tr("Installed"));
                            }
                            let ch_lbl = i18n::tr_dyn(&ch.label);
                            let lbl = if tags.is_empty() {
                                format!("{} — {ch_lbl}", ch.package)
                            } else {
                                format!("{} — {ch_lbl} ({})", ch.package, tags.join(", "))
                            };
                            draw_ellipsized(
                                surf,
                                text,
                                cr.x + px(22, scale),
                                ry + px(2, scale),
                                (bx + bw - px(14, scale) - (cr.x + px(22, scale))).max(px(40, scale)),
                                &lbl,
                                sm_px,
                                scale,
                                if ch.in_use {
                                    FontRole::UiBold
                                } else {
                                    FontRole::UiRegular
                                },
                                pal.text,
                            );
                            self.drivers_hits.push((
                                DriversHitAction::SelectChoice(dev.id.clone(), ch.package.clone()),
                                cr,
                            ));
                            ry += row_h;
                        }

                        // Action pill buttons: Switch Driver... & Roll Back Driver...
                        let btn_y = cy + box_h - px(38, scale);
                        let btn_h = px(26, scale);
                        let sw_lbl = i18n::tr("Switch Driver...");
                        let rb_lbl = i18n::tr("Roll Back Driver...");
                        let sw_w = (text.measure_width(sw_lbl, sm_px, scale, FontRole::UiBold) + px(22, scale))
                            .max(px(130, scale));
                        let rb_w = (text.measure_width(rb_lbl, sm_px, scale, FontRole::UiRegular) + px(22, scale))
                            .max(px(140, scale));
                        let sw_r = Rect::new(bx + px(14, scale), btn_y, sw_w, btn_h);
                        let rb_r =
                            Rect::new(sw_r.x + sw_r.w + px(8, scale), btn_y, rb_w, btn_h);
                        let target_pkg = sel_pkg.map(str::to_string);
                        let can_switch = can_mutate
                            && target_pkg.is_some()
                            && target_pkg.as_deref() != dev.in_use.as_deref();
                        let can_rb = can_mutate
                            && dev
                                .previous
                                .as_ref()
                                .map(|p| p.offered)
                                .unwrap_or(false);
                        draw_btn(surf, text, sw_r, sw_lbl, can_switch, true);
                        draw_btn(surf, text, rb_r, rb_lbl, can_rb, false);
                        if let Some(pkg) = target_pkg {
                            if can_switch {
                                self.drivers_hits.push((
                                    DriversHitAction::SwitchDriver(dev.id.clone(), pkg),
                                    sw_r,
                                ));
                            }
                        }
                        if can_rb {
                            self.drivers_hits.push((
                                DriversHitAction::RollbackDriver(dev.id.clone()),
                                rb_r,
                            ));
                        }
                    }
                    cy += box_h + px(12, scale);
                }
            } else {
                // Fallback: show display adapters from sysfs scan
                let gpus: Vec<&Device> = scan
                    .visible(false)
                    .into_iter()
                    .filter(|d| d.category == "display")
                    .collect();
                for gpu in gpus {
                    let box_h = px(128, scale);
                    if cy + box_h >= view_top && cy <= view_bot {
                        pal.draw_card(surf, bx, cy, bw, box_h, scale);
                        let title = format!("{}: {}", i18n::tr("Display adapter"), gpu.name);
                        surf.draw_text(
                            text,
                            bx + px(14, scale),
                            cy + px(21, scale),
                            bx + bw - px(14, scale),
                            &title,
                            lpx,
                            scale,
                            FontRole::UiBold,
                            pal.text,
                        );
                        let di = hw::driver_info(scan, gpu);
                        let rows = [
                            (i18n::tr("Driver in use:"), if gpu.driver.is_empty() { i18n::tr("(none)") } else { &gpu.driver }),
                            (i18n::tr("Kernel module:"), if di.module.is_empty() { i18n::tr("Built-in") } else { &di.module }),
                            (i18n::tr("Loaded version:"), if di.version.is_empty() { i18n::tr("Unknown") } else { &di.version }),
                            (i18n::tr("Provider:"), if di.provider.is_empty() { i18n::tr("Unknown") } else { &di.provider }),
                        ];
                        let kw = rows
                            .iter()
                            .map(|(k, _)| text.measure_width(k, sm_px, scale, FontRole::UiBold))
                            .max()
                            .unwrap_or(0)
                            + px(24, scale);
                        let col2 = bx + kw.clamp(px(130, scale), (bw * 44 / 100).max(px(130, scale)));
                        let mut ry = cy + px(40, scale);
                        for (k, v) in rows {
                            draw_ellipsized(
                                surf,
                                text,
                                bx + px(14, scale),
                                ry,
                                (col2 - bx - px(20, scale)).max(px(40, scale)),
                                k,
                                sm_px,
                                scale,
                                FontRole::UiBold,
                                pal.text_dim,
                            );
                            draw_ellipsized(
                                surf,
                                text,
                                col2,
                                ry,
                                (bx + bw - px(14, scale) - col2).max(px(40, scale)),
                                v,
                                sm_px,
                                scale,
                                FontRole::UiRegular,
                                pal.text,
                            );
                            ry += px(18, scale);
                        }
                    }
                    cy += box_h + px(12, scale);
                }
                for err in &st.errors {
                    if cy + px(20, scale) >= view_top && cy <= view_bot {
                        surf.draw_text(text, bx, cy + px(12, scale), bx + bw, &i18n::tr_dyn(err), sm_px, scale, FontRole::UiRegular, pal.text_dim);
                    }
                    cy += px(20, scale);
                }
            }
        }

        // Section 2: Firmware (`fwupd`)
        let fw_hdr_h = px(26, scale);
        if cy + fw_hdr_h >= view_top && cy <= view_bot {
            surf.draw_text(
                text,
                bx,
                cy + px(17, scale),
                bx + bw,
                i18n::tr("Firmware (fwupd)"),
                13.5,
                scale,
                FontRole::UiBold,
                pal.text,
            );
        }
        cy += fw_hdr_h + px(6, scale);

        let fw_opt = self.firmware_state.clone();
        if let Some(ref fw) = fw_opt {
            if let Some(ref err) = fw.error {
                let bh = px(34, scale);
                if cy + bh >= view_top && cy <= view_bot {
                    pal.draw_card(surf, bx, cy, bw, bh, scale);
                    surf.draw_text(
                        text,
                        bx + px(12, scale),
                        cy + px(21, scale),
                        bx + bw - px(12, scale),
                        &i18n::tr_dyn(err),
                        sm_px,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                }
                cy += bh + px(8, scale);
            } else if fw.devices.is_empty() {
                if cy + px(22, scale) >= view_top && cy <= view_bot {
                    surf.draw_text(
                        text,
                        bx,
                        cy + px(14, scale),
                        bx + bw,
                        i18n::tr("No fwupd firmware devices reported."),
                        sm_px,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                }
                cy += px(26, scale);
            } else {
                let fw_can_update = drivers::change_gate().is_none();
                let ub_lbl = i18n::tr("Update Firmware...");
                let ub_w = (text.measure_width(ub_lbl, sm_px, scale, FontRole::UiBold) + px(22, scale))
                    .max(px(126, scale));
                for fd in &fw.devices {
                    let row_h = px(46, scale);
                    if cy + row_h >= view_top && cy <= view_bot {
                        pal.draw_card(surf, bx, cy, bw, row_h, scale);
                        let title = if fd.vendor.is_empty() {
                            fd.name.clone()
                        } else {
                            format!("{} ({})", fd.name, fd.vendor)
                        };
                        let right_pad = if fd.updates.is_empty() {
                            px(14, scale)
                        } else {
                            ub_w + px(20, scale)
                        };
                        draw_ellipsized(
                            surf,
                            text,
                            bx + px(12, scale),
                            cy + px(18, scale),
                            (bw - px(12, scale) - right_pad).max(px(40, scale)),
                            &title,
                            sm_px,
                            scale,
                            FontRole::UiBold,
                            pal.text,
                        );
                        let ver = if fd.version.is_empty() { "?" } else { &fd.version };
                        let mut sub = format!("{}: {ver}", i18n::tr("Version"));
                        if let Some(u) = fd.updates.first() {
                            sub.push_str(&format!("  ->  {}: {}", i18n::tr("Update available"), u.version));
                        } else if fd.updatable {
                            sub.push_str(i18n::tr("  (up to date)"));
                        }
                        if fd.risk.as_deref() == Some("boot-keys") {
                            sub.push_str(i18n::tr("  [boot signature list]"));
                        }
                        draw_ellipsized(
                            surf,
                            text,
                            bx + px(12, scale),
                            cy + px(35, scale),
                            (bw - px(12, scale) - right_pad).max(px(40, scale)),
                            &sub,
                            sm_px,
                            scale,
                            FontRole::UiRegular,
                            pal.text_dim,
                        );
                        if !fd.updates.is_empty() {
                            let ub_h = px(26, scale);
                            let ub_r = Rect::new(
                                bx + bw - ub_w - px(12, scale),
                                cy + (row_h - ub_h) / 2,
                                ub_w,
                                ub_h,
                            );
                            draw_btn(surf, text, ub_r, ub_lbl, fw_can_update, true);
                            if fw_can_update {
                                self.drivers_hits.push((
                                    DriversHitAction::UpdateFirmware(fd.id.clone()),
                                    ub_r,
                                ));
                            }
                        }
                    }
                    cy += row_h + px(8, scale);
                }
            }
        }

        let total_content_h = (cy + self.drivers_scroll - y) + m;
        self.drivers_max_scroll = (total_content_h - h).max(0);
        if self.drivers_scroll > self.drivers_max_scroll {
            self.drivers_scroll = self.drivers_max_scroll;
        }
        if self.drivers_max_scroll > 0 && h > px(24, scale) {
            let sx = x + w - sb_w - px(4, scale);
            let sy = y + px(4, scale);
            let sh = (h - px(8, scale)).max(1);
            let min_thumb = px(24, scale).min(sh);
            let min_hit = (14.0 * scale).round() as i32;
            if let Some(sb) = VScrollbar::compute(
                sx, sy, sb_w, sh, h, total_content_h, self.drivers_scroll, min_thumb, min_hit,
            ) {
                let tr_rad = pal.pill_rad(sb.track_w, sb.track_h, scale);
                fill_round_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, tr_rad, pal.scroll_track);
                let thumb = Rect::new(sb.track_x + b1, sb.thumb_y, (sb.track_w - b1 * 2).max(2), sb.thumb_h);
                let hov = self.dragging_scroll || self.hover_scroll;
                let th_rad = pal.pill_rad(thumb.w, thumb.h, scale);
                fill_round_rect(
                    surf,
                    thumb.x,
                    thumb.y,
                    thumb.w,
                    thumb.h,
                    th_rad,
                    if hov { pal.scroll_handle_hover } else { pal.scroll_handle },
                );
                self.hits.scroll_track = Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h);
                self.hits.scroll_thumb = thumb;
                self.hits.drivers_vscroll = Some(sb);
            }
        }
    }

    pub fn row_at(&self, x: i32, y: i32) -> Option<usize> {
        if self.view == ViewMode::Drivers || !self.hits.tree_rect.contains(x, y) {
            return None;
        }
        if self.hits.scroll_track.w > 0 && x >= self.hits.scroll_track.x {
            return None;
        }
        let rel = (y - self.hits.tree_rect.y) / self.hits.row_h.max(1);
        let idx = self.scroll + rel.max(0) as usize;
        if idx < self.rows.len() {
            Some(idx)
        } else {
            None
        }
    }

    pub fn is_on_chevron(&self, idx: usize, x: i32) -> bool {
        let Some(row) = self.rows.get(idx) else {
            return false;
        };
        if !row.has_children {
            return false;
        }
        let x0 = self.hits.tree_content_x + row.depth as i32 * self.hits.indent;
        let x1 = x0 + self.hits.indent;
        x >= x0 && x < x1
    }
}

fn badge_of(d: &Device) -> Badge {
    match &d.problem {
        Some((22, _)) => Badge::Disabled,
        Some(_) => Badge::Warning,
        None => Badge::None,
    }
}

fn device_row(
    d: &Device,
    depth: usize,
    has_children: bool,
    expanded: bool,
    child_count: Option<usize>,
    issue_count: usize,
) -> TreeRow {
    TreeRow {
        key: RowKey::Dev(d.id.clone()),
        depth,
        label: d.name.clone(),
        icon_key: d.icon_key().to_string(),
        badge: badge_of(d),
        ghost: d.faded || d.hidden,
        has_children,
        expanded,
        dev_id: Some(d.id.clone()),
        tooltip: if d.problem.is_some() {
            d.status_text().to_string()
        } else {
            String::new()
        },
        child_count,
        issue_count,
    }
}

/// Tree scrollbar thumb `(offset_from_track_top, height)`. Panic-free on very short windows:
/// the minimum thumb height is capped to the track (`area_h.max(1)`).
pub(crate) fn scroll_thumb_geom(
    area_h: i32,
    vis: usize,
    rows: usize,
    scroll: usize,
    min_h: i32,
) -> (i32, i32) {
    let raw = (area_h.max(0) as f64 * vis as f64 / rows.max(1) as f64).round() as i32;
    let handle_h = nfua_common_rs::scrollbar::clamp_len(raw, min_h, area_h);
    let max_s = rows.saturating_sub(vis).max(1) as f64;
    let off = ((area_h - handle_h).max(0) as f64 * (scroll.min(rows) as f64 / max_s).min(1.0))
        .round() as i32;
    (off, handle_h)
}

/// Copy of the pixel rows above `top` and from `bottom` down (BGRA, stride = width * 4).
pub(crate) fn save_rows_outside(surf: &ShmSurface, top: i32, bottom: i32) -> (Vec<u8>, Vec<u8>) {
    let stride = surf.width() as usize * 4;
    let h = surf.height() as usize;
    let top = (top.max(0) as usize).min(h);
    let bottom = (bottom.max(0) as usize).clamp(top, h);
    let px_buf = surf.pixels();
    (
        px_buf[..top * stride].to_vec(),
        px_buf[bottom * stride..h * stride].to_vec(),
    )
}

/// Put back rows saved by [`save_rows_outside`] (same surface size, same band).
pub(crate) fn restore_rows_outside(
    surf: &mut ShmSurface,
    saved: &(Vec<u8>, Vec<u8>),
    top: i32,
    bottom: i32,
) {
    let stride = surf.width() as usize * 4;
    let h = surf.height() as usize;
    let top = (top.max(0) as usize).min(h);
    let bottom = (bottom.max(0) as usize).clamp(top, h);
    let px_buf = surf.pixels_mut();
    if saved.0.len() == top * stride {
        px_buf[..top * stride].copy_from_slice(&saved.0);
    }
    if saved.1.len() == (h - bottom) * stride {
        px_buf[bottom * stride..h * stride].copy_from_slice(&saved.1);
    }
}

/// Clip every hit rect to the visible band `[top, bottom)`; rects fully outside are dropped.
pub(crate) fn clip_hits_to_band<T>(hits: &mut Vec<(T, Rect)>, top: i32, bottom: i32) {
    hits.retain_mut(|(_, r)| {
        let y0 = r.y.max(top);
        let y1 = (r.y + r.h).min(bottom);
        if y1 <= y0 {
            return false;
        }
        r.y = y0;
        r.h = y1 - y0;
        true
    });
}

fn subtree_matches<F>(scan: &Scan, dev: &Device, show_hidden: bool, matches_dev: &F) -> bool
where
    F: Fn(&Device) -> bool,
{
    if matches_dev(dev) {
        return true;
    }
    for kid in scan.children(&dev.id, show_hidden) {
        if subtree_matches(scan, kid, show_hidden, matches_dev) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::theme::ThemeMode;

    #[test]
    fn test_short_window_scrollbar_never_panics() {
        let (off, h) = scroll_thumb_geom(800, 20, 100, 0, 48);
        assert_eq!((off, h), (0, 160));
        let (off_end, _) = scroll_thumb_geom(800, 20, 100, 80, 48);
        assert_eq!(off_end, 800 - 160);
        assert_eq!(scroll_thumb_geom(800, 2, 1000, 0, 48).1, 48);
        for area_h in [-5, 0, 1, 10, 47] {
            let (o, th) = scroll_thumb_geom(area_h, 2, 100, 0, 48);
            assert!(o >= 0 && th >= 1 && th <= area_h.max(1));
        }
    }

    #[test]
    fn modern_tree_card_category_badges_status_pills_and_inspector_render() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconCache::new();
        let tmp = std::env::temp_dir().join(format!("nfua-devmgr-ui-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("sys/devices/pci0000:00/0000:01:00.0")).unwrap();
        std::fs::create_dir_all(tmp.join("sys/devices/pci0000:00/0000:02:00.0")).unwrap();
        std::fs::create_dir_all(tmp.join("sys/devices/pci0000:00/0000:04:00.0")).unwrap();
        std::fs::create_dir_all(tmp.join("sys/bus/pci/drivers/drm")).unwrap();
        std::fs::create_dir_all(tmp.join("sys/bus/pci/drivers/r8169")).unwrap();
        let _ = std::os::unix::fs::symlink(
            tmp.join("sys/bus/pci/drivers/drm"),
            tmp.join("sys/devices/pci0000:00/0000:01:00.0/driver"),
        );
        let _ = std::os::unix::fs::symlink(
            tmp.join("sys/bus/pci/drivers/r8169"),
            tmp.join("sys/devices/pci0000:00/0000:02:00.0/driver"),
        );
        std::fs::create_dir_all(tmp.join("etc")).unwrap();
        std::fs::write(tmp.join("etc/hostname"), "nfua-workstation\n").unwrap();
        std::fs::create_dir_all(tmp.join("var/lib/nfua-devmgr")).unwrap();
        std::fs::write(
            tmp.join("var/lib/nfua-devmgr/disabled.json"),
            "{\"disabled\":{\"/devices/pci0000:00/0000:02:00.0\":\"Disabled by user\"}}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.join("udev-db.txt"),
            "P: /devices/pci0000:00/0000:01:00.0\nE: SUBSYSTEM=pci\nE: PCI_CLASS=030000\nE: PCI_ID=1234:1111\nE: PCI_SLOT_NAME=0000:01:00.0\nE: ID_VENDOR_FROM_DATABASE=DisplayVendor\nE: ID_MODEL_FROM_DATABASE=Standard Display Controller\nE: DRIVER=drm\n\n\
             P: /devices/pci0000:00/0000:02:00.0\nE: SUBSYSTEM=pci\nE: PCI_CLASS=020000\nE: PCI_ID=1234:2222\nE: PCI_SLOT_NAME=0000:02:00.0\nE: ID_VENDOR_FROM_DATABASE=NetVendor\nE: ID_MODEL_FROM_DATABASE=Gigabit Network Adapter\nE: DRIVER=r8169\n\n\
             P: /devices/pci0000:00/0000:04:00.0\nE: SUBSYSTEM=pci\nE: PCI_CLASS=048000\nE: PCI_ID=dead:beef\nE: PCI_SLOT_NAME=0000:04:00.0\nE: ID_VENDOR_FROM_DATABASE=OtherVendor\nE: ID_MODEL_FROM_DATABASE=Mystery Peripheral\n\n",
        )
        .unwrap();
        let scan = Scan::run(hw::Source::new(tmp.clone()));

        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let pal = Palette::for_mode_style(mode, "#3898ff", false);
            for scale in [1.0f32, 2.0] {
                let mut ui = AppUi::new(ViewMode::Type, false);
                ui.rebuild_rows(&scan, false);
                ui.expanded.insert(RowKey::Cat("display".into()));
                ui.expanded.insert(RowKey::Cat("net".into()));
                ui.rebuild_rows(&scan, false);
                let dev_idx = ui
                    .rows
                    .iter()
                    .position(|r| {
                        r.label.contains("Standard Display Controller") && r.dev_id.is_some()
                    })
                    .expect("gpu row");
                ui.selected = dev_idx;

                let mut surf = ShmSurface::new_offscreen(
                    (960.0 * scale) as u32,
                    (600.0 * scale) as u32,
                );
                ui.render(
                    &mut surf,
                    &mut text,
                    &mut icons,
                    &pal,
                    scale,
                    &scan,
                    Some(true),
                    None,
                );

                assert_eq!(ui.hits.view_pills.len(), 4);
                assert!(ui.hits.filter_box.w > 80);
                assert!(ui.hits.tree_card.w > 200);
                assert!(ui.hits.inspector_props_enabled);
                assert!(ui.hits.inspector_props_btn.w > 60);

                // Category header chevron hit-test accounts for tree_content_x inside the card
                let cat_idx = ui
                    .rows
                    .iter()
                    .position(|r| r.key == RowKey::Cat("display".into()))
                    .unwrap();
                let cat_chev_x = ui.hits.tree_content_x
                    + ui.rows[cat_idx].depth as i32 * ui.hits.indent
                    + 2;
                assert!(ui.is_on_chevron(cat_idx, cat_chev_x));
                assert!(!ui.is_on_chevron(cat_idx, cat_chev_x + ui.hits.indent + 8));

                // Category rows carry non-zero child counts and issue counts
                assert_eq!(ui.rows[cat_idx].child_count, Some(1));
                let warn_cat_idx = ui
                    .rows
                    .iter()
                    .position(|r| r.key == RowKey::Cat("other".into()))
                    .unwrap();
                assert_eq!(ui.rows[warn_cat_idx].issue_count, 1);
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn drivers_view_scrollbar_supports_thumb_drag_and_track_click() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconCache::new();
        let pal = Palette::for_mode(ThemeMode::Dark, "#2563eb");
        let tmp = std::env::temp_dir().join(format!(
            "nfua-devmgr-drivers-sb-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("sys/devices")).unwrap();
        let scan = Scan::run(hw::Source::new(tmp.clone()));
        let mut ui = AppUi::new(ViewMode::Drivers, false);
        let dev_txt = "\
== /sys/devices/pci0000:00/0000:01:00.0 ==
modalias : pci:v000010DEd00002782sv000010DEsd00002782bc03sc00i00
vendor   : NVIDIA Corporation
model    : AD104 [GeForce RTX 4070 Ti]
driver   : nvidia-driver-595-open - distro non-free
driver   : nvidia-driver-580 - distro non-free
";
        let mut devs = drivers::parse_ubuntu_drivers_devices(dev_txt);
        devs[0].display = true;
        ui.drivers_state = Some(drivers::DriversState {
            tools: std::collections::BTreeMap::new(),
            devices: devs,
            installed: Vec::new(),
            errors: Vec::new(),
            vrr: drivers::VrrState { off: true, file: None, note: "Off.".into() },
            dkms: drivers::DkmsState { present: false, modules: Vec::new(), note: "None.".into() },
            vaapi: drivers::VaapiState {
                package: drivers::VAAPI_PKG.into(),
                installed: false,
                available: false,
                candidate: None,
            },
            history: Vec::new(),
        });
        let mut surf = ShmSurface::new_offscreen(760, 320);
        ui.render(&mut surf, &mut text, &mut icons, &pal, 1.0, &scan, Some(true), None);
        let sb = ui
            .hits
            .drivers_vscroll
            .expect("overflowing Drivers view must populate interactive VScrollbar");
        let (grab, jump) = sb
            .on_press(sb.track_x + sb.track_w / 2, sb.thumb_y + 2)
            .expect("press on thumb");
        assert!(jump.is_none());
        let dragged = sb.drag_scroll(sb.track_y + sb.track_h + 200, grab);
        assert_eq!(dragged, sb.max_scroll);
        assert!(dragged > 0);
        ui.drivers_scroll = dragged;
        ui.render(&mut surf, &mut text, &mut icons, &pal, 1.0, &scan, Some(true), None);
        let sb2 = ui.hits.drivers_vscroll.expect("vscroll at bottom");
        let (_, jumped) = sb2
            .on_press(sb2.track_x + sb2.track_w / 2, sb2.track_y + 2)
            .expect("track click above thumb");
        assert!(jumped.expect("page up") < sb2.max_scroll);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
