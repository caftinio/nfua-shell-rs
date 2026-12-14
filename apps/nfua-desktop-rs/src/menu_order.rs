//! Desktop right-click menu customization + real interactive 200% HiDPI Menu Arranger dialog.
//!
//! Persists to `~/.config/nfua/desktop/config.json` (`menu_order`, `menu_hidden`) AND
//! `~/.config/nfua/desktop/menu_order.json`, 1:1 with Python `nfua-desktop/menus.py`.

use std::collections::{HashMap, HashSet};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::config;
use nfua_common_rs::context_menu::MenuItem;
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode};
use nfua_common_rs::{window_geom, x11};
use serde_json::{Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, EventMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_HOME: u32 = 0xff50;
const XK_END: u32 = 0xff57;
const XK_KP_ENTER: u32 = 0xff8d;

pub const MENU_SEP: &str = "---";
pub const TOOL_EDIT: &str = "Edit this menu";
pub const TOOL_ARRANGE: &str = "Arrange this menu...";

#[derive(Debug, Clone, Default)]
pub struct MenuCustomization {
    pub order: HashMap<String, Vec<String>>,
    pub hidden: HashMap<String, Vec<String>>,
}

impl MenuCustomization {
    pub fn load_from(config_file: &Path) -> Self {
        let mut out = Self::default();
        let map = config::read(config_file);
        out.merge_from_map(&map);
        if let Some(dir) = config_file.parent() {
            let sidecar = dir.join("menu_order.json");
            if sidecar.is_file() {
                let smap = config::read(&sidecar);
                out.merge_from_map(&smap);
            }
        }
        out
    }

    fn merge_from_map(&mut self, map: &Map<String, Value>) {
        if let Some(obj) = map.get("menu_order").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    let list: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    if !list.is_empty() {
                        self.order.insert(k.clone(), list);
                    }
                }
            }
        }
        if let Some(obj) = map.get("menu_hidden").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    let list: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    self.hidden.insert(k.clone(), list);
                }
            }
        }
    }

    pub fn save_to(&self, config_file: &Path) -> Result<(), String> {
        let mut order_obj = Map::new();
        for (k, v) in &self.order {
            if !v.is_empty() {
                order_obj.insert(
                    k.clone(),
                    Value::Array(v.iter().cloned().map(Value::String).collect()),
                );
            }
        }
        let mut hidden_obj = Map::new();
        for (k, v) in &self.hidden {
            if !v.is_empty() {
                hidden_obj.insert(
                    k.clone(),
                    Value::Array(v.iter().cloned().map(Value::String).collect()),
                );
            }
        }

        let mut ch = Map::new();
        ch.insert("menu_order".into(), Value::Object(order_obj.clone()));
        ch.insert("menu_hidden".into(), Value::Object(hidden_obj.clone()));
        config::merge_write(config_file, &ch, &[], true).map_err(|e| e.to_string())?;

        if let Some(dir) = config_file.parent() {
            let sidecar: PathBuf = dir.join("menu_order.json");
            let mut root = Map::new();
            root.insert("menu_order".into(), Value::Object(order_obj));
            root.insert("menu_hidden".into(), Value::Object(hidden_obj));
            let _ = config::merge_write(&sidecar, &root, &[], true);
        }
        Ok(())
    }

    pub fn order_for(&self, kind: &str) -> &[String] {
        self.order.get(kind).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn hidden_for(&self, kind: &str) -> &[String] {
        self.hidden.get(kind).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn set_surface(&mut self, kind: &str, order: Vec<String>, hidden: Vec<String>) {
        if order.is_empty() {
            self.order.remove(kind);
        } else {
            self.order.insert(kind.to_string(), order);
        }
        if hidden.is_empty() {
            self.hidden.remove(kind);
        } else {
            self.hidden.insert(kind.to_string(), hidden);
        }
    }
}

fn canonical_key_for_action_id(id: &str, raw_label: &str) -> Option<&'static str> {
    match id {
        "refresh" => Some("Refresh"),
        "paste" | "item_paste_into" => Some("Paste"),
        "paste_shortcut" => Some("Paste shortcut"),
        "undo" => Some("Undo"),
        "redo" => Some("Redo"),
        "terminal" => Some("Open in Terminal"),
        "arrange_menu" | "item_arrange_menu" => Some(TOOL_ARRANGE),
        "item_edit_menu" => Some(TOOL_EDIT),
        "gpu_driver_settings" => Some("Graphics Driver Settings"),
        "gpu_tuning" => Some("GPU Tuning"),
        "next_bg" => Some("Next desktop background"),
        "display" => Some("Display settings"),
        "personalize" => Some("Personalize"),
        "item_open" => Some("Open"),
        "item_quick_look" => Some("Quick Look"),
        "set_wallpaper" => Some("Set as desktop background"),
        "item_edit_paint" => Some("Edit with Paint"),
        "item_edit_notepad" => Some("Edit with Notepad"),
        "item_extract_all" => Some("Extract All..."),
        "item_extract_here" => Some("Extract here"),
        "item_extract_folder" => {
            if raw_label.contains('"') {
                Some("Extract to")
            } else {
                Some("Extract each to its own folder")
            }
        }
        "item_iso_mount" => Some("Mount"),
        "item_iso_unmount" => Some("Unmount"),
        "item_iso_write_usb" => Some("Write to USB..."),
        "item_cut" => Some("Cut"),
        "item_copy" => Some("Copy"),
        "item_duplicate" => Some("Duplicate"),
        "item_create_link_in" => Some("Create link in..."),
        "item_create_shortcut" => Some("Create shortcut"),
        "item_delete" => Some("Delete"),
        "item_rename" => Some("Rename"),
        "item_copy_path" => Some("Copy as path"),
        "item_props" => Some("Properties"),
        _ => None,
    }
}

fn canonical_key_for_submenu(raw_label: &str) -> Option<&'static str> {
    if raw_label == i18n::t(MsgKey::View) {
        return Some("View");
    }
    if raw_label == i18n::t(MsgKey::SortBy) {
        return Some("Sort by");
    }
    if raw_label == i18n::t(MsgKey::OpenWith) {
        return Some("Open with");
    }
    const SUBMENU_KEYS: &[&str] = &[
        "View",
        "Sort by",
        "New",
        "Open with",
        "Actions",
        "Send to",
        "Rating",
        "Copy to",
        "Move to",
    ];
    SUBMENU_KEYS
        .iter()
        .copied()
        .find(|&canon| raw_label == canon || i18n::tr(canon) == raw_label)
}

pub fn menu_item_key(item: &MenuItem) -> Option<String> {
    let raw = match item {
        MenuItem::Separator => return None,
        MenuItem::Action { id, label, .. } => {
            let trimmed = label.trim();
            if let Some(canon) = canonical_key_for_action_id(id.as_str(), trimmed) {
                return Some(canon.to_string());
            }
            trimmed
        }
        MenuItem::Submenu { label, .. } => {
            let trimmed = label.trim();
            if let Some(canon) = canonical_key_for_submenu(trimmed) {
                return Some(canon.to_string());
            }
            trimmed
        }
    };
    let undo_tr = i18n::tr("Undo");
    if raw.starts_with("Undo ")
        || raw == "Undo"
        || raw.starts_with(&format!("{undo_tr} "))
        || raw == undo_tr
    {
        return Some("Undo".to_string());
    }
    let redo_tr = i18n::tr("Redo");
    if raw.starts_with("Redo ")
        || raw == "Redo"
        || raw.starts_with(&format!("{redo_tr} "))
        || raw == redo_tr
    {
        return Some("Redo".to_string());
    }
    if let Some((prefix, _)) = raw.split_once('"') {
        let p = prefix.trim();
        if !p.is_empty() {
            return Some(p.to_string());
        }
    }
    if raw == "Rename..." || raw == i18n::tr("Rename...") {
        return Some("Rename".to_string());
    }
    Some(raw.to_string())
}

pub fn default_menu_keys(items: &[MenuItem]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for it in items {
        if let Some(k) = menu_item_key(it) {
            if seen.insert(k.clone()) {
                out.push(k);
            }
        }
    }
    out
}

pub fn merge_order_keys(saved: &[String], defaults: &[String]) -> Vec<String> {
    if saved.is_empty() {
        return defaults.to_vec();
    }
    // Map localized labels back to their canonical default keys so legacy or cross-locale
    // configs never produce duplicate rows in the arranger list.
    let mut tr_to_canon: HashMap<String, String> = HashMap::with_capacity(defaults.len());
    for d in defaults {
        if d != MENU_SEP {
            let tr_d = i18n::tr_dyn(d).into_owned();
            tr_to_canon.entry(tr_d).or_insert_with(|| d.clone());
        }
    }
    let mut out: Vec<String> = Vec::with_capacity(saved.len().max(defaults.len()));
    let mut have: HashSet<String> = HashSet::new();
    for k in saved {
        if k == MENU_SEP {
            continue;
        }
        let canon = tr_to_canon.get(k).cloned().unwrap_or_else(|| k.clone());
        if have.insert(canon.clone()) {
            out.push(canon);
        }
    }
    let mut prev: Option<String> = None;
    for k in defaults {
        if k == MENU_SEP {
            continue;
        }
        if !have.contains(k) {
            let pos = prev
                .as_ref()
                .and_then(|pk| out.iter().position(|x| x == pk))
                .map(|i| i + 1)
                .unwrap_or(out.len());
            out.insert(pos, k.clone());
            have.insert(k.clone());
        }
        prev = Some(k.clone());
    }
    out
}

pub fn apply_menu_order(
    items: Vec<MenuItem>,
    order: &[String],
    hidden: &[String],
    show_tools: bool,
) -> Vec<MenuItem> {
    let mut hidden_set: HashSet<String> = HashSet::with_capacity(hidden.len() * 2);
    for h in hidden {
        hidden_set.insert(h.clone());
        hidden_set.insert(i18n::tr_dyn(h).into_owned());
    }
    let is_hidden = |k: &str| {
        hidden_set.contains(k) || hidden_set.contains(i18n::tr_dyn(k).as_ref())
    };
    let tool_edit_tr = i18n::tr(TOOL_EDIT);
    let tool_arrange_tr = i18n::tr(TOOL_ARRANGE);
    let is_tool = |k: &str, it: &MenuItem| {
        k == TOOL_EDIT
            || k == TOOL_ARRANGE
            || k == tool_edit_tr
            || k == tool_arrange_tr
            || matches!(
                it,
                MenuItem::Action { id, .. }
                    if id == "arrange_menu" || id == "item_arrange_menu" || id == "item_edit_menu"
            )
    };
    let is_arrange_tool = |k: &str, it: &MenuItem| {
        k == TOOL_ARRANGE
            || k == tool_arrange_tr
            || matches!(
                it,
                MenuItem::Action { id, .. } if id == "arrange_menu" || id == "item_arrange_menu"
            )
    };

    let mut fallback_arrange: Option<MenuItem> = None;

    if order.is_empty() {
        let mut filtered = Vec::with_capacity(items.len());
        for it in items {
            match &it {
                MenuItem::Separator => filtered.push(it),
                _ => {
                    if let Some(k) = menu_item_key(&it) {
                        if fallback_arrange.is_none() && is_arrange_tool(&k, &it) {
                            fallback_arrange = Some(it.clone());
                        }
                        if is_hidden(&k) && !(show_tools && is_tool(&k, &it)) {
                            continue;
                        }
                    }
                    filtered.push(it);
                }
            }
        }
        let mut out = collapse_separators(filtered);
        if out.is_empty() {
            if let Some(arr) = fallback_arrange {
                out.push(arr);
            }
        }
        return out;
    }

    let mut rank: HashMap<String, usize> = HashMap::new();
    let mut sep_positions: Vec<usize> = Vec::new();
    for (i, k) in order.iter().enumerate() {
        if k == MENU_SEP {
            sep_positions.push(i);
        } else {
            rank.entry(k.clone()).or_insert(i);
            let tr_k = i18n::tr_dyn(k).into_owned();
            rank.entry(tr_k).or_insert(i);
        }
    }

    let mut placed: Vec<(f64, usize, usize, bool, MenuItem)> = Vec::new();
    let mut last_rank = -1.0_f64;
    let mut orig_group: usize = 0;
    let mut prev_was_sep = false;

    for (orig_idx, it) in items.into_iter().enumerate() {
        if matches!(it, MenuItem::Separator) {
            if !prev_was_sep {
                orig_group += 1;
            }
            prev_was_sep = true;
            continue;
        }
        let key = menu_item_key(&it).unwrap_or_default();
        if fallback_arrange.is_none() && is_arrange_tool(&key, &it) {
            fallback_arrange = Some(it.clone());
        }
        if is_hidden(&key) && !(show_tools && is_tool(&key, &it)) {
            continue;
        }
        let found_rank = rank
            .get(key.as_str())
            .copied()
            .or_else(|| rank.get(i18n::tr_dyn(&key).as_ref()).copied());
        let (r, line_before) = if let Some(ri) = found_rank {
            last_rank = ri as f64;
            (ri as f64, false)
        } else {
            let synth = last_rank + 0.0001 * ((orig_idx + 1) as f64);
            (synth, prev_was_sep)
        };
        placed.push((r, orig_idx, orig_group, line_before, it));
        prev_was_sep = false;
    }

    placed.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });

    let use_orig_groups = sep_positions.is_empty();
    let mut out = Vec::with_capacity(placed.len() + sep_positions.len() + 8);
    let mut prev_rank: Option<f64> = None;
    let mut prev_group: Option<usize> = None;
    for (r, _, grp, line_before, it) in placed {
        if let Some(pr) = prev_rank {
            let need_sep = if use_orig_groups {
                line_before || prev_group.is_some_and(|pg| pg != grp)
            } else {
                line_before
                    || sep_positions
                        .iter()
                        .any(|&s| (s as f64) > pr && (s as f64) < r)
            };
            if need_sep {
                out.push(MenuItem::Separator);
            }
        }
        out.push(it);
        prev_rank = Some(r);
        prev_group = Some(grp);
    }

    let mut out = collapse_separators(out);
    if out.is_empty() {
        if let Some(arr) = fallback_arrange {
            out.push(arr);
        }
    }
    out
}

fn collapse_separators(items: Vec<MenuItem>) -> Vec<MenuItem> {
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        if matches!(it, MenuItem::Separator)
            && (out.is_empty() || matches!(out.last(), Some(MenuItem::Separator))) {
                continue;
            }
        out.push(it);
    }
    while matches!(out.last(), Some(MenuItem::Separator)) {
        out.pop();
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuArrangerOutcome {
    pub order: Vec<String>,
    pub hidden: Vec<String>,
    pub reset_default: bool,
}

/// Build the persisted outcome for the Menu Arranger dialog.
///
/// When the user only toggled visibility without changing order (or moved rows back
/// to match `default_keys`), `order` stays empty so the default menu order and every
/// natural separator remain completely untouched.
pub(crate) fn build_arranger_outcome(
    rows: &[(String, bool)],
    default_keys: &[String],
    is_reset: bool,
) -> MenuArrangerOutcome {
    if is_reset {
        return MenuArrangerOutcome {
            order: Vec::new(),
            hidden: Vec::new(),
            reset_default: true,
        };
    }
    let current_order: Vec<String> = rows.iter().map(|(k, _)| k.clone()).collect();
    let hidden: Vec<String> = rows
        .iter()
        .filter(|(_, visible)| !*visible)
        .map(|(k, _)| k.clone())
        .collect();
    let order = if current_order == default_keys {
        Vec::new()
    } else {
        current_order
    };
    MenuArrangerOutcome {
        order,
        hidden,
        reset_default: false,
    }
}

fn wait_x11_event(conn: &RustConnection, timeout_ms: i32) {
    let mut pfd = libc::pollfd {
        fd: conn.stream().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let _ = unsafe { libc::poll(&mut pfd, 1, timeout_ms.max(0)) };
}

fn sp(logical: i32, scale: f32) -> i32 {
    ((logical as f32) * scale).round() as i32
}

fn hit_rect(px: i32, py: i32, r: (i32, i32, i32, i32)) -> bool {
    r.2 > 0 && r.3 > 0 && px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3
}

fn blend_pixel_aa(surf: &mut ShmSurface, x: i32, y: i32, rgb: (u8, u8, u8), alpha: f32) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if x < 0 || y < 0 || x >= w || y >= h || alpha <= 0.0 {
        return;
    }
    let a = alpha.clamp(0.0, 1.0);
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
    let px = surf.pixels_mut();
    if idx + 3 >= px.len() {
        return;
    }
    let inv = 1.0 - a;
    px[idx] = (rgb.2 as f32 * a + px[idx] as f32 * inv).round() as u8;
    px[idx + 1] = (rgb.1 as f32 * a + px[idx + 1] as f32 * inv).round() as u8;
    px[idx + 2] = (rgb.0 as f32 * a + px[idx + 2] as f32 * inv).round() as u8;
    px[idx + 3] = 255;
}

fn fill_circle_aa(surf: &mut ShmSurface, cx: f32, cy: f32, radius: f32, rgb: (u8, u8, u8)) {
    let x0 = (cx - radius - 1.0).floor() as i32;
    let x1 = (cx + radius + 1.0).ceil() as i32;
    let y0 = (cy - radius - 1.0).floor() as i32;
    let y1 = (cy + radius + 1.0).ceil() as i32;
    for py in y0..=y1 {
        for px in x0..=x1 {
            let dx = px as f32 + 0.5 - cx;
            let dy = py as f32 + 0.5 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel_aa(surf, px, py, rgb, cov);
            }
        }
    }
}

fn fill_pill_aa(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, rgb: (u8, u8, u8)) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = (h as f32 * 0.5).min(w as f32 * 0.5);
    let lx = x as f32 + r;
    let rx = (x + w) as f32 - r;
    let cy = y as f32 + h as f32 * 0.5;
    let x0 = x - 1;
    let x1 = x + w + 1;
    let y0 = y - 1;
    let y1 = y + h + 1;
    for py in y0..=y1 {
        for px in x0..=x1 {
            let fx = px as f32 + 0.5;
            let fy = py as f32 + 0.5;
            let clamped_x = fx.clamp(lx, rx);
            let dx = fx - clamped_x;
            let dy = fy - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel_aa(surf, px, py, rgb, cov);
            }
        }
    }
}

fn draw_drag_grip(
    surf: &mut ShmSurface,
    x: i32,
    ry: i32,
    row_h: i32,
    scale: f32,
    col: (u8, u8, u8),
) {
    let dot = sp(2, scale).max(2);
    let gap_x = sp(3, scale).max(2);
    let gap_y = sp(3, scale).max(2);
    let total_h = dot * 3 + gap_y * 2;
    let y0 = ry + (row_h - total_h) / 2;
    for r in 0..3 {
        for c in 0..2 {
            surf.fill_rect(x + c * (dot + gap_x), y0 + r * (dot + gap_y), dot, dot, col);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_switch(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    on: bool,
    accent: (u8, u8, u8),
    off_track: (u8, u8, u8),
    knob_col: (u8, u8, u8),
    scale: f32,
) {
    fill_pill_aa(surf, x, y, w, h, if on { accent } else { off_track });
    let inset = (2.0 * scale).max(2.0);
    let r = (h as f32 * 0.5 - inset).max(2.0);
    let cy = y as f32 + h as f32 * 0.5;
    let cx = if on {
        (x + w) as f32 - h as f32 * 0.5
    } else {
        x as f32 + h as f32 * 0.5
    };
    fill_circle_aa(surf, cx, cy, r, knob_col);
}

fn reorder_row(rows: &mut Vec<(String, bool)>, src_idx: usize, drop_idx: usize) -> Option<usize> {
    if src_idx >= rows.len() || rows.len() <= 1 {
        return None;
    }
    let clamped_drop = drop_idx.min(rows.len());
    let target = if clamped_drop > src_idx {
        clamped_drop - 1
    } else {
        clamped_drop
    }
    .min(rows.len() - 1);
    if target == src_idx {
        return None;
    }
    let item = rows.remove(src_idx);
    rows.insert(target, item);
    Some(target)
}

struct RowDrag {
    src_idx: usize,
    press_x: i32,
    press_y: i32,
    pointer_y: i32,
    offset_y: i32,
    active: bool,
    drop_idx: usize,
}

/// Interactive 200% HiDPI modal dialog to reorder / hide Desktop right-click menu entries.
#[allow(clippy::too_many_arguments)]
pub fn show_menu_arranger_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    initial_keys: &[String],
    default_keys: &[String],
    initial_hidden: &[String],
    repaint_parent: &mut dyn FnMut(),
) -> Option<MenuArrangerOutcome> {
    show_menu_arranger_dialog_titled(
        conn,
        screen_num,
        parent,
        text,
        scale,
        i18n::tr("Arrange menu — Desktop"),
        i18n::tr("Arrange Desktop right-click menu"),
        initial_keys,
        default_keys,
        initial_hidden,
        repaint_parent,
    )
}

const ARRANGER_LOGICAL_W: i32 = 480;
const ARRANGER_LOGICAL_H: i32 = 500;

fn intersect_rect(a: x11::Rect, b: x11::Rect) -> Option<x11::Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    if x1 > x0 && y1 > y0 {
        Some(x11::Rect {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        })
    } else {
        None
    }
}

/// Strictly clamp a candidate outer origin `(x, y)` and client size `(cw, ch)` with WM frame
/// margins `(frame_w, frame_h)` inside `wa` so the window can never clip past any edge.
pub(crate) fn clamp_outer_to_workarea(
    wa: x11::Rect,
    x: i32,
    y: i32,
    cw: u32,
    ch: u32,
    frame_w: i32,
    frame_h: i32,
) -> (i32, i32, u32, u32) {
    let wa_w = wa.width.max(1);
    let wa_h = wa.height.max(1);
    let fw = frame_w.max(0);
    let fh = frame_h.max(0);
    let max_x = wa.x + (wa_w - cw as i32 - fw).max(0);
    let max_y = wa.y + (wa_h - ch as i32 - fh).max(0);
    let clamped_x = x.clamp(wa.x, max_x);
    let clamped_y = y.clamp(wa.y, max_y);
    (clamped_x, clamped_y, cw, ch)
}

/// Compute centered, workarea-clamped initial client geometry `(x, y, w, h)` for the
/// Menu Arranger dialog at `scale`, reserving scaled WM frame margins so neither the
/// titlebar nor borders can ever clip off-screen (e.g. negative X at 200% HiDPI).
pub(crate) fn compute_arranger_placement(wa: x11::Rect, scale: f32) -> (i32, i32, u32, u32) {
    let eff_scale = if scale.is_finite() && scale >= 0.5 {
        scale
    } else {
        1.0
    };
    let w_req = sp(ARRANGER_LOGICAL_W, eff_scale).max(1) as u32;
    let h_req = sp(ARRANGER_LOGICAL_H, eff_scale).max(1) as u32;
    let wa_w = wa.width.max(1);
    let wa_h = wa.height.max(1);
    let raw_fw = sp(16, eff_scale).max(window_geom::WM_FRAME_MARGIN_W);
    let raw_fh = sp(36, eff_scale).max(window_geom::WM_FRAME_MARGIN_H);
    let frame_w = if wa_w > raw_fw + 64 { raw_fw } else { 0 };
    let frame_h = if wa_h > raw_fh + 64 { raw_fh } else { 0 };
    let avail_w = (wa_w - frame_w).max(1) as u32;
    let avail_h = (wa_h - frame_h).max(1) as u32;
    let cw = w_req.min(avail_w).max(1);
    let ch = h_req.min(avail_h).max(1);
    let cx = wa.x + (wa_w - cw as i32 - frame_w) / 2;
    let cy = wa.y + (wa_h - ch as i32 - frame_h) / 2;
    clamp_outer_to_workarea(wa, cx, cy, cw, ch, frame_w, frame_h)
}

fn visible_workarea(conn: &RustConnection, screen_num: usize) -> x11::Rect {
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let root_rect = conn
        .get_geometry(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|g| g.width > 0 && g.height > 0)
        .map(|g| x11::Rect {
            x: 0,
            y: 0,
            width: i32::from(g.width),
            height: i32::from(g.height),
        })
        .unwrap_or(x11::Rect {
            x: 0,
            y: 0,
            width: i32::from(screen.width_in_pixels),
            height: i32::from(screen.height_in_pixels),
        });
    let (mon, _) = x11::primary_monitor(conn, root, root_rect);
    let wa = x11::workarea(conn, root, mon);
    intersect_rect(wa, mon).unwrap_or(mon)
}

/// Interactive 200% HiDPI modal dialog with explicit window title and heading.
#[allow(clippy::too_many_arguments)]
pub fn show_menu_arranger_dialog_titled(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    win_title: &str,
    heading: &str,
    initial_keys: &[String],
    default_keys: &[String],
    initial_hidden: &[String],
    repaint_parent: &mut dyn FnMut(),
) -> Option<MenuArrangerOutcome> {
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let wa = visible_workarea(conn, screen_num);
    let (x, y, cw, ch) = compute_arranger_placement(wa, scale);
    let Ok(zfw) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        cw,
        ch,
        cw,
        ch,
        Some((cw, ch)),
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::STRUCTURE_NOTIFY,
    ) else {
        return None;
    };
    let win = zfw.window;
    let gc = zfw.gc;
    let depth = zfw.depth;
    let wm_delete = zfw.wm_delete_window;
    window_geom::set_window_title(conn, win, win_title);
    window_geom::set_wm_class(conn, win, "nfua-desktop", "NfuaDesktopDialog");
    if let (Ok(Ok(wt)), Ok(Ok(wd))) = (
        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE").map(|c| c.reply()),
        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DIALOG")
            .map(|c| c.reply()),
    ) {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            wt.atom,
            AtomEnum::ATOM,
            &[wd.atom],
        );
    }
    if parent != 0 && parent != root {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[parent],
        );
    }

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let pkeys = PhysicalKeys::from_connection(conn);

    let th = theme::current_theme();
    let light = th.apps_mode == ThemeMode::Light;
    let accent = theme::hex_to_rgb(&th.accent).unwrap_or((0, 120, 215));
    let bg = if light { (240, 240, 240) } else { (32, 32, 32) };
    // Switch tracks, drop line and the default button border: visible for any accent
    let accent = theme::ensure_visible_on_bg(accent, bg, 3.5);
    let field_bg = if light { (255, 255, 255) } else { (25, 25, 25) };
    let card_bg = if light { (248, 251, 255) } else { (42, 48, 56) };
    let slot_bg = if light { (235, 238, 242) } else { (20, 20, 20) };
    let row_hov = if light { (242, 246, 250) } else { (36, 36, 36) };
    let border = if light { (204, 204, 204) } else { (72, 72, 72) };
    let rule = if light { (215, 215, 215) } else { (56, 56, 56) };
    let btn_bg = if light { (225, 225, 225) } else { (51, 51, 51) };
    let btn_hov = if light { (229, 241, 251) } else { (68, 68, 68) };
    let btn_press = if light { (204, 228, 247) } else { (82, 82, 82) };
    let sel_bg = if light { (204, 232, 255) } else { (45, 76, 108) };
    let fg = if light { (0, 0, 0) } else { (240, 240, 240) };
    let dim = if light { (96, 96, 96) } else { (160, 160, 160) };
    let disabled = if light { (150, 150, 150) } else { (110, 110, 110) };
    let grip_col = if light { (164, 164, 164) } else { (112, 112, 112) };
    let grip_hi = if light { (110, 110, 110) } else { (176, 176, 176) };
    let sw_off = if light { (178, 178, 178) } else { (86, 86, 86) };
    let tag_bg = if light { (232, 232, 232) } else { (48, 48, 48) };

    let mut rows: Vec<(String, bool)> = initial_keys
        .iter()
        .map(|k| {
            let tr_k = i18n::tr_dyn(k);
            let hidden = initial_hidden.iter().any(|h| {
                h == k || h.as_str() == tr_k.as_ref() || i18n::tr_dyn(h).as_ref() == tr_k.as_ref()
            });
            (k.clone(), !hidden)
        })
        .collect();
    if rows.is_empty() {
        rows = default_keys.iter().map(|k| (k.clone(), true)).collect();
    }
    let mut sel: usize = 0;
    let mut scroll: usize = 0;
    let mut is_reset = false;
    let mut hover_id: u8 = 0;
    let mut pressed_btn: u8 = 0;
    let mut pressed_sw: Option<usize> = None;
    let mut hover_row: Option<usize> = None;
    let mut drag: Option<RowDrag> = None;
    let mut sb_drag: Option<(nfua_common_rs::scrollbar::VScrollbar, i32)> = None;
    let mut cur_sb: Option<nfua_common_rs::scrollbar::VScrollbar> = None;
    let mut last_auto_scroll = Instant::now();
    let mut need_draw = true;
    let mut mapped = false;
    let mut mapped_at: Option<Instant> = None;
    let mut user_interacted = false;
    type RowRect = (i32, i32, i32, i32);
    let mut row_rects: Vec<(usize, RowRect, RowRect)> = Vec::new();

    let mut outcome: Option<MenuArrangerOutcome> = None;

    'dlg: loop {
        let w = cw as i32;
        let h = ch as i32;
        let pad = sp(14, scale);
        let t1 = sp(1, scale).max(1);
        let head_y = pad;
        let sub_y = head_y + sp(21, scale);
        let list_x = pad;
        let list_y = sub_y + sp(22, scale);
        let up_lbl = i18n::tr("Move Up");
        let down_lbl = i18n::tr("Move Down");
        let hide_lbl = i18n::tr("Hide");
        let show_lbl = if i18n::current_locale() == "en" {
            "Show"
        } else {
            i18n::tr("Enable")
        };
        let reset_lbl = i18n::tr("Reset default");
        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let hidden_lbl = i18n::tr("Hidden");
        let btn_pad = sp(22, scale);
        let max_side_w = [up_lbl, down_lbl, hide_lbl, show_lbl, reset_lbl]
            .into_iter()
            .map(|lbl| text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + btn_pad)
            .max()
            .unwrap_or(0);
        let btn_col_w = sp(114, scale).max(max_side_w).min((w - pad * 4) / 2);
        let list_w = w - pad * 3 - btn_col_w;
        let list_h = h - list_y - sp(54, scale);
        let row_h = sp(28, scale);
        let vis_rows = (list_h / row_h).max(1) as usize;
        let max_scroll = rows.len().saturating_sub(vis_rows);
        if scroll > max_scroll {
            scroll = max_scroll;
        }
        if !rows.is_empty() && sel >= rows.len() {
            sel = rows.len() - 1;
        }

        let side_x = list_x + list_w + pad;
        let sbtn_h = sp(28, scale);
        let up_r = (side_x, list_y, btn_col_w, sbtn_h);
        let down_r = (side_x, list_y + sbtn_h + sp(8, scale), btn_col_w, sbtn_h);
        let toggle_r = (side_x, list_y + (sbtn_h + sp(8, scale)) * 2, btn_col_w, sbtn_h);
        let reset_r = (side_x, list_y + list_h - sbtn_h, btn_col_w, sbtn_h);

        let max_bot_w = [ok_lbl, cancel_lbl]
            .into_iter()
            .map(|lbl| text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + btn_pad)
            .max()
            .unwrap_or(0);
        let bbtn_w = sp(86, scale).max(max_bot_w).min((w - pad * 3) / 2);
        let bbtn_h = sp(28, scale);
        let bbtn_y = h - pad - bbtn_h;
        let cancel_r = (w - pad - bbtn_w, bbtn_y, bbtn_w, bbtn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - bbtn_w, bbtn_y, bbtn_w, bbtn_h);

        let can_up = !rows.is_empty() && sel > 0;
        let can_down = !rows.is_empty() && sel + 1 < rows.len();
        let can_toggle = !rows.is_empty();
        let button_at = |mx: i32, my: i32| -> u8 {
            if hit_rect(mx, my, up_r) {
                1
            } else if hit_rect(mx, my, down_r) {
                2
            } else if hit_rect(mx, my, toggle_r) {
                3
            } else if hit_rect(mx, my, reset_r) {
                4
            } else if hit_rect(mx, my, ok_r) {
                5
            } else if hit_rect(mx, my, cancel_r) {
                6
            } else {
                0
            }
        };
        let button_enabled = |bid: u8| -> bool {
            match bid {
                1 => can_up,
                2 => can_down,
                3 => can_toggle,
                4..=6 => true,
                _ => false,
            }
        };
        let drop_slot_for_y = |my: i32, cur_scroll: usize, n_rows: usize| -> usize {
            let rel_y = my - (list_y + t1);
            let raw_slot = if rel_y <= 0 {
                0isize
            } else {
                ((rel_y + row_h / 2) / row_h) as isize
            };
            (cur_scroll as isize + raw_slot).clamp(0, n_rows as isize) as usize
        };

        // Smooth rate-limited edge auto-scroll while actively dragging near list top/bottom
        if let Some(ref mut d) = drag {
            if d.active && max_scroll > 0 && last_auto_scroll.elapsed() >= Duration::from_millis(90) {
                let edge = sp(16, scale).max(row_h / 2);
                if d.pointer_y < list_y + edge && scroll > 0 {
                    scroll = scroll.saturating_sub(1);
                    d.drop_idx = drop_slot_for_y(d.pointer_y, scroll, rows.len());
                    last_auto_scroll = Instant::now();
                    need_draw = true;
                } else if d.pointer_y > list_y + list_h - edge && scroll < max_scroll {
                    scroll = (scroll + 1).min(max_scroll);
                    d.drop_idx = drop_slot_for_y(d.pointer_y, scroll, rows.len());
                    last_auto_scroll = Instant::now();
                    need_draw = true;
                }
            }
        }

        if need_draw {
            need_draw = false;
            row_rects.clear();
            surf.fill_rect(0, 0, w, h, bg);
            let (asc_b, _, _) = text.line_metrics(13.5, scale, FontRole::UiBold);
            surf.draw_text(text, pad, head_y + asc_b, w - pad, heading, 13.5, scale, FontRole::UiBold, fg);
            let (asc_s, _, _) = text.line_metrics(10.0, scale, FontRole::UiRegular);
            let sub_txt = text.elide_right(
                i18n::tr("Drag rows to reorder or toggle switches to hide. Shift+right-click shows all."),
                w - pad * 2,
                10.0,
                scale,
                FontRole::UiRegular,
            );
            surf.draw_text(
                text,
                pad,
                sub_y + asc_s,
                w - pad,
                &sub_txt,
                10.0,
                scale,
                FontRole::UiRegular,
                dim,
            );

            surf.fill_rect(list_x, list_y, list_w, list_h, field_bg);
            surf.stroke_rect(list_x, list_y, list_w, list_h, t1, border);
            let has_sb = rows.len() > vis_rows;
            let sb_w = if has_sb { sp(6, scale) } else { 0 };
            let inner_w = list_w - t1 * 2 - sb_w;
            let (asc_r, desc_r, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let (asc_t, desc_t, _) = text.line_metrics(9.5, scale, FontRole::UiRegular);

            let sw_w = sp(30, scale);
            let sw_h = sp(15, scale);
            let hidden_tw = text.measure_width(hidden_lbl, 9.5, scale, FontRole::UiRegular);
            let tag_pad_x = sp(5, scale);
            let tag_w = hidden_tw + tag_pad_x * 2;
            let tag_h = sp(16, scale);

            let active_drag_src = drag.as_ref().filter(|d| d.active).map(|d| d.src_idx);

            let draw_row_content = |surf: &mut ShmSurface,
                                    text: &mut TextEngine,
                                    rx: i32,
                                    ry: i32,
                                    rw: i32,
                                    label: &str,
                                    visible: bool,
                                    gcol: (u8, u8, u8),
                                    dimmed_slot: bool| {
                let grip_x = rx + sp(9, scale);
                draw_drag_grip(surf, grip_x, ry, row_h, scale, gcol);

                let sw_x = rx + rw - sp(10, scale) - sw_w;
                let sw_y = ry + (row_h - sw_h) / 2;
                let track_on = if dimmed_slot { sw_off } else { accent };
                let knob_col = theme::contrast_ink(if visible { track_on } else { sw_off });
                draw_pill_switch(surf, sw_x, sw_y, sw_w, sw_h, visible, track_on, sw_off, knob_col, scale);

                let right_limit = if !visible {
                    let tx_tag = sw_x - sp(8, scale) - tag_w;
                    let ty_tag = ry + (row_h - tag_h) / 2;
                    surf.fill_rect(tx_tag, ty_tag, tag_w, tag_h, tag_bg);
                    let tby = ty_tag + (tag_h + asc_t - desc_t) / 2;
                    surf.draw_text(
                        text,
                        tx_tag + tag_pad_x,
                        tby,
                        tx_tag + tag_w - 1,
                        hidden_lbl,
                        9.5,
                        scale,
                        FontRole::UiRegular,
                        disabled,
                    );
                    tx_tag - sp(6, scale)
                } else {
                    sw_x - sp(8, scale)
                };

                let tx = grip_x + sp(14, scale);
                let tcol = if dimmed_slot || !visible { disabled } else { fg };
                let max_lbl_w = (right_limit - tx).max(24);
                let tr_label = i18n::tr_dyn(label);
                let disp = text.elide_right(tr_label.as_ref(), max_lbl_w, 12.0, scale, FontRole::UiRegular);
                let by = ry + (row_h + asc_r - desc_r) / 2;
                surf.draw_text(text, tx, by, right_limit, &disp, 12.0, scale, FontRole::UiRegular, tcol);
            };

            for (vi, (idx, (label, visible))) in rows.iter().enumerate().skip(scroll).take(vis_rows).enumerate() {
                let ry = list_y + t1 + (vi as i32) * row_h;
                let rx = list_x + t1;
                let is_drag_src = active_drag_src == Some(idx);
                if is_drag_src {
                    surf.fill_rect(rx, ry, inner_w, row_h, slot_bg);
                } else if idx == sel {
                    surf.fill_rect(rx, ry, inner_w, row_h, sel_bg);
                } else if hover_row == Some(idx) && active_drag_src.is_none() {
                    surf.fill_rect(rx, ry, inner_w, row_h, row_hov);
                }

                let gcol = if is_drag_src {
                    disabled
                } else if idx == sel || hover_row == Some(idx) {
                    grip_hi
                } else {
                    grip_col
                };
                draw_row_content(&mut surf, text, rx, ry, inner_w, label, *visible, gcol, is_drag_src);

                // Subtle row divider hairline
                if vi + 1 < vis_rows && idx + 1 < rows.len() {
                    surf.fill_rect(rx + sp(8, scale), ry + row_h - t1, inner_w - sp(16, scale), t1, rule);
                }

                let sw_x = rx + inner_w - sp(10, scale) - sw_w;
                let sw_hit = (sw_x - sp(6, scale), ry, sw_w + sp(12, scale), row_h);
                row_rects.push((idx, (rx, ry, inner_w, row_h), sw_hit));
            }

            // Interactive scrollbar thumb when list overflows
            cur_sb = menu_order_scrollbar(list_x, list_y, list_w, list_h, t1, vis_rows, rows.len(), scroll, scale);
            if let Some(sb) = cur_sb {
                surf.fill_rect(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, border);
            }

            // Live drag-and-drop insertion indicator + floating elevated preview card
            if let Some(ref d) = drag {
                if d.active && d.src_idx < rows.len() {
                    let line_h = sp(2, scale).max(2);
                    let raw_line_y = list_y + t1 + ((d.drop_idx as i32 - scroll as i32) * row_h) - line_h / 2;
                    // `max` first: a list shorter than one line must not make `min > max` (clamp panics).
                    let line_y = raw_line_y.min(list_y + list_h - t1 - line_h).max(list_y + t1);
                    let lx = list_x + t1 + sp(4, scale);
                    let lw = inner_w - sp(8, scale);
                    surf.fill_rect(lx, line_y, lw, line_h, accent);
                    let cap = sp(4, scale).max(3);
                    surf.fill_rect(lx, line_y - (cap - line_h) / 2, cap, cap, accent);
                    surf.fill_rect(lx + lw - cap, line_y - (cap - line_h) / 2, cap, cap, accent);

                    let card_x = list_x + t1 + sp(4, scale);
                    let card_w = (inner_w - sp(8, scale)).max(60);
                    let card_min_y = list_y + t1;
                    let card_max_y = (list_y + list_h - t1 - row_h).max(card_min_y);
                    let card_y = (d.pointer_y - d.offset_y).min(card_max_y).max(card_min_y);
                    let sh = sp(3, scale).max(2);
                    surf.blend_rect(card_x + sh, card_y + sh, card_w, row_h, (0, 0, 0), 48);
                    surf.fill_rect(card_x, card_y, card_w, row_h, card_bg);
                    surf.stroke_rect(card_x, card_y, card_w, row_h, t1, accent);
                    let (ref dlabel, dvis) = rows[d.src_idx];
                    draw_row_content(&mut surf, text, card_x, card_y, card_w, dlabel, dvis, accent, false);
                }
            }

            let draw_btn = |surf: &mut ShmSurface,
                            text: &mut TextEngine,
                            r: (i32, i32, i32, i32),
                            lbl: &str,
                            bid: u8,
                            primary: bool,
                            en: bool| {
                let hov = hover_id == bid && (pressed_btn == 0 || pressed_btn == bid);
                let active = pressed_btn == bid && hover_id == bid && en;
                let bbg = if !en {
                    btn_bg
                } else if active {
                    btn_press
                } else if hov {
                    btn_hov
                } else {
                    btn_bg
                };
                let bbd = if !en {
                    border
                } else if primary || active {
                    accent
                } else {
                    border
                };
                let bw = if primary && en { sp(2, scale) } else { t1 };
                surf.fill_rect(r.0, r.1, r.2, r.3, bbg);
                surf.stroke_rect(r.0, r.1, r.2, r.3, bw, bbd);
                let tw = text.measure_width(lbl, 12.0, scale, FontRole::UiRegular);
                let tx = r.0 + (r.2 - tw) / 2;
                let by = r.1 + (r.3 + asc_r - desc_r) / 2;
                surf.draw_text(text, tx, by, r.0 + r.2 - 2, lbl, 12.0, scale, FontRole::UiRegular, if en { fg } else { disabled });
            };

            let toggle_lbl = if rows.get(sel).is_some_and(|r| r.1) {
                hide_lbl
            } else {
                show_lbl
            };
            draw_btn(&mut surf, text, up_r, up_lbl, 1, false, can_up);
            draw_btn(&mut surf, text, down_r, down_lbl, 2, false, can_down);
            draw_btn(&mut surf, text, toggle_r, toggle_lbl, 3, false, can_toggle);
            draw_btn(&mut surf, text, reset_r, reset_lbl, 4, false, true);

            surf.fill_rect(pad, bbtn_y - sp(10, scale), w - pad * 2, t1, rule);
            draw_btn(&mut surf, text, ok_r, ok_lbl, 5, true, true);
            draw_btn(&mut surf, text, cancel_r, cancel_lbl, 6, false, true);

            let _ = surf.present(conn, win, gc, depth);
            if !mapped {
                let _ = conn.map_window(win);
                let _ = surf.present(conn, win, gc, depth);
                mapped = true;
                mapped_at = Some(Instant::now());
            }
            let _ = conn.flush();
        }

        let mut moved = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::MapNotify(mn) if mn.window == win => {
                    if !user_interacted {
                        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(conn, root, win) {
                            let (fl, fr, ft, fb) = window_geom::read_frame_extents(conn, win);
                            let (fx, fy, _, _) =
                                clamp_outer_to_workarea(wa, ox, oy, ow, oh, fl + fr, ft + fb);
                            if fx != ox || fy != oy {
                                let _ = conn.configure_window(
                                    win,
                                    &ConfigureWindowAux::new().x(fx).y(fy),
                                );
                                let _ = conn.flush();
                            }
                        }
                    }
                }
                Event::ConfigureNotify(cn) if cn.window == win => {
                    if !user_interacted
                        && mapped_at.is_some_and(|t| t.elapsed() < Duration::from_millis(300))
                    {
                        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(conn, root, win) {
                            let (fl, fr, ft, fb) = window_geom::read_frame_extents(conn, win);
                            let (fx, fy, _, _) =
                                clamp_outer_to_workarea(wa, ox, oy, ow, oh, fl + fr, ft + fb);
                            if fx != ox || fy != oy {
                                let _ = conn.configure_window(
                                    win,
                                    &ConfigureWindowAux::new().x(fx).y(fy),
                                );
                                let _ = conn.flush();
                            }
                        }
                    }
                }
                Event::Expose(ex) => {
                    if ex.window == win {
                        let _ = surf.present(conn, win, gc, depth);
                        let _ = conn.flush();
                    } else if ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm) if cm.window == win && cm.data.as_data32()[0] == wm_delete => {
                    break 'dlg;
                }
                Event::MotionNotify(m) if m.event == win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if let Some((sb, grab)) = sb_drag {
                        let ns = sb.drag_scroll(my, grab) as usize;
                        if ns != scroll {
                            scroll = ns;
                            need_draw = true;
                        }
                        continue;
                    }
                    if let Some(ref mut d) = drag {
                        d.pointer_y = my;
                        if !d.active {
                            let thresh = sp(4, scale).max(4);
                            if (mx - d.press_x).abs() >= thresh || (my - d.press_y).abs() >= thresh {
                                d.active = true;
                                last_auto_scroll = Instant::now();
                            }
                        }
                        if d.active {
                            d.drop_idx = drop_slot_for_y(my, scroll, rows.len());
                            need_draw = true;
                        }
                        continue;
                    }
                    let nh = button_at(mx, my);
                    let n_row = if pressed_btn != 0 {
                        None
                    } else {
                        row_rects
                            .iter()
                            .find(|&&(_, rrect, _)| hit_rect(mx, my, rrect))
                            .map(|&(idx, _, _)| idx)
                    };
                    if nh != hover_id || n_row != hover_row {
                        hover_id = nh;
                        hover_row = n_row;
                        need_draw = true;
                    }
                }
                Event::ButtonRelease(br) if br.event == win && br.detail == 1 => {
                    let (mx, my) = (br.event_x as i32, br.event_y as i32);
                    if sb_drag.take().is_some() {
                        need_draw = true;
                        continue;
                    }
                    if pressed_btn != 0 {
                        let bid = pressed_btn;
                        pressed_btn = 0;
                        hover_id = button_at(mx, my);
                        need_draw = true;
                        if hover_id == bid && button_enabled(bid) {
                            match bid {
                                1 if sel > 0 && sel < rows.len() => {
                                    rows.swap(sel - 1, sel);
                                    sel -= 1;
                                    is_reset = false;
                                    moved = true;
                                }
                                2 if sel + 1 < rows.len() => {
                                    rows.swap(sel, sel + 1);
                                    sel += 1;
                                    is_reset = false;
                                    moved = true;
                                }
                                3 if sel < rows.len() => {
                                    rows[sel].1 = !rows[sel].1;
                                    is_reset = false;
                                }
                                4 => {
                                    rows = default_keys.iter().map(|k| (k.clone(), true)).collect();
                                    sel = 0;
                                    scroll = 0;
                                    is_reset = true;
                                    drag = None;
                                    sb_drag = None;
                                }
                                5 => {
                                    outcome = Some(build_arranger_outcome(&rows, default_keys, is_reset));
                                    break 'dlg;
                                }
                                6 => {
                                    break 'dlg;
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }
                    if let Some(sw_idx) = pressed_sw.take() {
                        if row_rects
                            .iter()
                            .any(|&(idx, _, sw_rect)| idx == sw_idx && hit_rect(mx, my, sw_rect))
                            && sw_idx < rows.len()
                        {
                            rows[sw_idx].1 = !rows[sw_idx].1;
                            is_reset = false;
                        }
                        need_draw = true;
                        continue;
                    }
                    if let Some(d) = drag.take() {
                        if d.active {
                            if let Some(new_sel) = reorder_row(&mut rows, d.src_idx, d.drop_idx) {
                                sel = new_sel;
                                is_reset = false;
                                moved = true;
                            }
                        }
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == win => {
                    user_interacted = true;
                    // 1 row per event: the 3x wheel driver sends 3 events per notch
                    if matches!(bp.detail, 4..=7) {
                        match bp.detail {
                            4 => scroll = scroll.saturating_sub(1),
                            5 => scroll = (scroll + 1).min(max_scroll),
                            _ => {}
                        }
                        if let Some(ref mut d) = drag {
                            if d.active {
                                d.drop_idx = drop_slot_for_y(d.pointer_y, scroll, rows.len());
                            }
                        }
                        need_draw = true;
                        continue;
                    }
                    if bp.detail != 1 {
                        continue;
                    }
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    let bid = button_at(mx, my);
                    if bid != 0 && button_enabled(bid) {
                        pressed_btn = bid;
                        hover_id = bid;
                        need_draw = true;
                    } else if let Some((sb, (grab, jumped))) =
                        cur_sb.and_then(|sb| sb.on_press(mx, my).map(|res| (sb, res)))
                    {
                        sb_drag = Some((sb, grab));
                        if let Some(ns) = jumped {
                            scroll = ns as usize;
                        }
                        need_draw = true;
                    } else {
                        for &(idx, rrect, sw_rect) in &row_rects {
                            if hit_rect(mx, my, rrect) {
                                sel = idx;
                                if hit_rect(mx, my, sw_rect) {
                                    pressed_sw = Some(idx);
                                } else {
                                    drag = Some(RowDrag {
                                        src_idx: idx,
                                        press_x: mx,
                                        press_y: my,
                                        pointer_y: my,
                                        offset_y: (my - rrect.1).clamp(0, row_h),
                                        active: false,
                                        drop_idx: idx,
                                    });
                                }
                                need_draw = true;
                                break;
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == win => {
                    user_interacted = true;
                    let ks = pkeys.group0_keysym(kp.detail);
                    let alt = (u16::from(kp.state) & 8) != 0;
                    if ks == XK_ESCAPE {
                        if drag.take().is_some()
                            || sb_drag.take().is_some()
                            || pressed_btn != 0
                            || pressed_sw.take().is_some()
                        {
                            pressed_btn = 0;
                            need_draw = true;
                        } else {
                            break 'dlg;
                        }
                    } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                        outcome = Some(build_arranger_outcome(&rows, default_keys, is_reset));
                        break 'dlg;
                    } else if ks == XK_UP {
                        if alt && sel > 0 && sel < rows.len() {
                            rows.swap(sel - 1, sel);
                            sel -= 1;
                            is_reset = false;
                        } else {
                            sel = sel.saturating_sub(1);
                        }
                        moved = true;
                        need_draw = true;
                    } else if ks == XK_DOWN {
                        if alt && sel + 1 < rows.len() {
                            rows.swap(sel, sel + 1);
                            sel += 1;
                            is_reset = false;
                        } else if sel + 1 < rows.len() {
                            sel += 1;
                        }
                        moved = true;
                        need_draw = true;
                    } else if ks == XK_HOME && !rows.is_empty() {
                        sel = 0;
                        moved = true;
                        need_draw = true;
                    } else if ks == XK_END && !rows.is_empty() {
                        sel = rows.len() - 1;
                        moved = true;
                        need_draw = true;
                    } else if ks == 0x20 && sel < rows.len() {
                        rows[sel].1 = !rows[sel].1;
                        is_reset = false;
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        if moved {
            if sel < scroll {
                scroll = sel;
            } else if sel >= scroll + vis_rows {
                scroll = sel + 1 - vis_rows;
            }
        }
        if !need_draw {
            let auto_scroll_tick = drag.as_ref().is_some_and(|d| d.active) && max_scroll > 0;
            wait_x11_event(conn, if auto_scroll_tick { 45 } else { 50 });
        }
    }

    surf.release(conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    shm_surface::trim_heap();
    repaint_parent();
    outcome
}

#[allow(clippy::too_many_arguments)]
fn menu_order_scrollbar(
    list_x: i32,
    list_y: i32,
    list_w: i32,
    list_h: i32,
    t1: i32,
    vis_rows: usize,
    total_rows: usize,
    scroll: usize,
    scale: f32,
) -> Option<nfua_common_rs::scrollbar::VScrollbar> {
    if total_rows <= vis_rows || vis_rows == 0 {
        return None;
    }
    let sb_w = sp(6, scale);
    let sb_x = list_x + list_w - t1 - sb_w + sp(1, scale);
    let track_y = list_y + t1 + sp(2, scale);
    let track_h = (list_h - t1 * 2 - sp(4, scale)).max(12);
    let thumb_w = (sb_w - sp(2, scale)).max(2);
    let min_hit = sp(14, scale).max(sb_w);
    nfua_common_rs::scrollbar::VScrollbar::from_counts(
        sb_x,
        track_y,
        thumb_w,
        track_h,
        vis_rows as i32,
        total_rows as i32,
        scroll as i32,
        sp(18, scale),
        min_hit,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reorder_row_drag_drop_indices() {
        let mk = || {
            vec![
                ("A".to_string(), true),
                ("B".to_string(), true),
                ("C".to_string(), false),
                ("D".to_string(), true),
            ]
        };

        let mut r = mk();
        assert_eq!(reorder_row(&mut r, 0, 2), Some(1));
        assert_eq!(r.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec!["B", "A", "C", "D"]);

        let mut r = mk();
        assert_eq!(reorder_row(&mut r, 0, 4), Some(3));
        assert_eq!(r.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec!["B", "C", "D", "A"]);

        let mut r = mk();
        assert_eq!(reorder_row(&mut r, 2, 0), Some(0));
        assert_eq!(r.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec!["C", "A", "B", "D"]);
        assert!(!r[0].1, "visibility flag must move with dragged row");

        // No-op drops onto own slot boundaries
        let mut r = mk();
        assert_eq!(reorder_row(&mut r, 1, 1), None);
        assert_eq!(reorder_row(&mut r, 1, 2), None);
    }

    #[test]
    fn test_arranger_placement_clamped_inside_workarea_at_100_and_200_scale() {
        // 100% scale on 1920x1080 with 40px bottom taskbar
        let wa_100 = x11::Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let (x1, y1, w1, h1) = compute_arranger_placement(wa_100, 1.0);
        assert_eq!((w1, h1), (480, 500));
        assert!(x1 >= wa_100.x && x1 >= 0, "100% x must not be negative: {x1}");
        assert!(y1 >= wa_100.y && y1 >= 0, "100% y must not be negative: {y1}");
        assert!(x1 + w1 as i32 <= wa_100.x + wa_100.width);
        assert!(y1 + h1 as i32 <= wa_100.y + wa_100.height);

        // 200% HiDPI on 4K 3840x2160 with 80px bottom taskbar
        let wa_200 = x11::Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2080,
        };
        let (x2, y2, w2, h2) = compute_arranger_placement(wa_200, 2.0);
        assert_eq!((w2, h2), (960, 1000));
        assert!(x2 >= wa_200.x && x2 >= 0, "200% x must not be negative: {x2}");
        assert!(y2 >= wa_200.y && y2 >= 0, "200% y must not be negative: {y2}");
        assert!(x2 + w2 as i32 <= wa_200.x + wa_200.width);
        assert!(y2 + h2 as i32 <= wa_200.y + wa_200.height);

        // Tight viewport at 200% (800x700 < 960x1000): old (screen_w - w_req)/2 gave negative X!
        let wa_tight = x11::Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 700,
        };
        let (xt, yt, wt, ht) = compute_arranger_placement(wa_tight, 2.0);
        assert!(xt >= 0, "tight 200% x must never be negative: {xt}");
        assert!(yt >= 0, "tight 200% y must never be negative: {yt}");
        assert!(xt + wt as i32 <= wa_tight.width);
        assert!(yt + ht as i32 <= wa_tight.height);

        // Left-docked taskbar / offset monitor workarea at 200%
        let wa_offset = x11::Rect {
            x: 80,
            y: 0,
            width: 3760,
            height: 2160,
        };
        let (xo, yo, wo, ho) = compute_arranger_placement(wa_offset, 2.0);
        assert!(xo >= wa_offset.x, "offset x must stay >= wa.x: {xo}");
        assert!(yo >= wa_offset.y);
        assert!(xo + wo as i32 <= wa_offset.x + wa_offset.width);
        assert!(yo + ho as i32 <= wa_offset.y + wa_offset.height);

        // Post-map WM drift clamp: negative X or off-right coordinates snap back inside workarea.
        let (cx, cy, _, _) = clamp_outer_to_workarea(wa_200, -48, -24, 960, 1000, 32, 72);
        assert_eq!((cx, cy), (0, 0));
        let (rx, ry, _, _) = clamp_outer_to_workarea(wa_100, 5000, 3000, 480, 500, 16, 36);
        assert_eq!(rx, 1920 - 480 - 16);
        assert_eq!(ry, 1040 - 500 - 36);
    }

    fn sample_desktop_menu() -> Vec<MenuItem> {
        vec![
            MenuItem::submenu(i18n::tr("View"), vec![]),
            MenuItem::submenu(i18n::tr("Sort by"), vec![]),
            MenuItem::action("refresh", i18n::tr("Refresh")),
            MenuItem::Separator,
            MenuItem::action("paste", i18n::tr("Paste")),
            MenuItem::action("paste_shortcut", i18n::tr("Paste shortcut")),
            MenuItem::Separator,
            MenuItem::action("undo", i18n::tr("Undo")),
            MenuItem::action("redo", i18n::tr("Redo")),
            MenuItem::Separator,
            MenuItem::action("terminal", i18n::tr("Open in Terminal")),
            MenuItem::action("arrange_menu", i18n::tr(TOOL_ARRANGE)),
            MenuItem::Separator,
            MenuItem::action("gpu_driver_settings", i18n::tr("Graphics Driver Settings")),
            MenuItem::action("gpu_tuning", i18n::tr("GPU Tuning")),
            MenuItem::Separator,
            MenuItem::submenu(i18n::tr("New"), vec![]),
            MenuItem::Separator,
            MenuItem::action("display", i18n::tr("Display settings")),
            MenuItem::action("personalize", i18n::t(MsgKey::Personalize)),
        ]
    }

    fn menu_signature(items: &[MenuItem]) -> Vec<String> {
        items
            .iter()
            .map(|it| match it {
                MenuItem::Separator => MENU_SEP.to_string(),
                _ => menu_item_key(it).unwrap_or_default(),
            })
            .collect()
    }

    fn assert_clean_separators(items: &[MenuItem]) {
        assert!(!matches!(items.first(), Some(MenuItem::Separator)), "leading separator");
        assert!(!matches!(items.last(), Some(MenuItem::Separator)), "trailing separator");
        for pair in items.windows(2) {
            assert!(
                !(matches!(pair[0], MenuItem::Separator) && matches!(pair[1], MenuItem::Separator)),
                "consecutive separators"
            );
        }
    }

    #[test]
    fn test_reordering_preserves_natural_group_separators() {
        let raw = sample_desktop_menu();
        let mut order = default_menu_keys(&raw);
        // Move "Open in Terminal" to the very top (no explicit MENU_SEP in order!)
        let idx = order.iter().position(|k| k == "Open in Terminal").unwrap();
        let moved = order.remove(idx);
        order.insert(0, moved);

        let arranged = apply_menu_order(raw, &order, &[], false);
        assert_clean_separators(&arranged);
        let sig = menu_signature(&arranged);
        assert_eq!(
            sig,
            vec![
                "Open in Terminal",
                "---",
                "View",
                "Sort by",
                "Refresh",
                "---",
                "Paste",
                "Paste shortcut",
                "---",
                "Undo",
                "Redo",
                "---",
                "Arrange this menu...",
                "---",
                "Graphics Driver Settings",
                "GPU Tuning",
                "---",
                "New",
                "---",
                "Display settings",
                "Personalize",
            ]
        );
    }

    #[test]
    fn test_hiding_one_item_preserves_all_remaining_separators_with_and_without_order() {
        let raw = sample_desktop_menu();
        let defaults = default_menu_keys(&raw);

        // 1. Hiding without reordering keeps `order` empty via build_arranger_outcome
        let rows: Vec<(String, bool)> = defaults
            .iter()
            .map(|k| (k.clone(), k != "Paste"))
            .collect();
        let outcome = build_arranger_outcome(&rows, &defaults, false);
        assert!(outcome.order.is_empty(), "unchanged order must stay empty");
        assert_eq!(outcome.hidden, vec!["Paste".to_string()]);
        assert!(!outcome.reset_default);

        let arranged_empty_order = apply_menu_order(raw.clone(), &outcome.order, &outcome.hidden, false);
        assert_clean_separators(&arranged_empty_order);

        // 2. Even with a pre-existing flat `order` (from older saved JSON without MENU_SEP),
        //    every natural separator MUST stay intact!
        let arranged_flat_order = apply_menu_order(raw, &defaults, &["Paste".to_string()], false);
        assert_clean_separators(&arranged_flat_order);
        assert_eq!(menu_signature(&arranged_flat_order), menu_signature(&arranged_empty_order));
        let sep_count = arranged_flat_order
            .iter()
            .filter(|it| matches!(it, MenuItem::Separator))
            .count();
        assert_eq!(sep_count, 6, "all 6 group separators must survive hiding 1 item");
    }

    #[test]
    fn test_explicit_menu_sep_still_works_identically() {
        let raw = sample_desktop_menu();
        // Full order with a single explicit MENU_SEP between Display settings and Refresh:
        // explicit MENU_SEP controls separator placement directly.
        let order = vec![
            "Personalize".to_string(),
            "Display settings".to_string(),
            MENU_SEP.to_string(),
            "Refresh".to_string(),
            "View".to_string(),
            "Sort by".to_string(),
            "Paste".to_string(),
            "Paste shortcut".to_string(),
            "Undo".to_string(),
            "Redo".to_string(),
            "Open in Terminal".to_string(),
            TOOL_ARRANGE.to_string(),
            "Graphics Driver Settings".to_string(),
            "GPU Tuning".to_string(),
            "New".to_string(),
        ];
        let arranged = apply_menu_order(raw, &order, &[], false);
        assert_clean_separators(&arranged);
        let sig = menu_signature(&arranged);
        assert_eq!(&sig[..5], &["Personalize", "Display settings", "---", "Refresh", "View"]);
        assert_eq!(
            arranged.iter().filter(|m| matches!(m, MenuItem::Separator)).count(),
            1,
            "explicit MENU_SEP order must emit only its explicit separator(s): {sig:?}"
        );
    }

    #[test]
    fn test_reset_default_restores_all_items_and_separators() {
        let raw = sample_desktop_menu();
        let defaults = default_menu_keys(&raw);
        let rows: Vec<(String, bool)> = defaults.iter().map(|k| (k.clone(), true)).collect();
        let reset = build_arranger_outcome(&rows, &defaults, true);
        assert!(reset.reset_default);
        assert!(reset.order.is_empty());
        assert!(reset.hidden.is_empty());

        let restored = apply_menu_order(raw.clone(), &reset.order, &reset.hidden, false);
        assert_eq!(menu_signature(&restored), menu_signature(&raw));
    }

    #[test]
    fn test_hiding_all_items_never_locks_out_user() {
        let raw = sample_desktop_menu();
        let all_keys = default_menu_keys(&raw);

        // Shift+right-click (show_tools = true) MUST show Arrange this menu...
        let shifted = apply_menu_order(raw.clone(), &all_keys, &all_keys, true);
        assert_eq!(menu_signature(&shifted), vec![TOOL_ARRANGE]);

        // Even normal right-click when EVERY item is hidden falls back to Arrange this menu...
        let fallback = apply_menu_order(raw, &all_keys, &all_keys, false);
        assert_eq!(menu_signature(&fallback), vec![TOOL_ARRANGE]);
    }

    #[test]
    fn test_ukrainian_labels_round_trip_with_separators_intact() {
        let _lg = crate::LocaleTestGuard::set("uk");
        let raw_uk = sample_desktop_menu();
        let defaults_uk = default_menu_keys(&raw_uk);
        assert!(defaults_uk.iter().any(|k| k == "View"));
        assert!(defaults_uk.iter().any(|k| k == "Display settings"));
        assert!(defaults_uk.iter().any(|k| k == "Personalize"));
        assert!(defaults_uk.iter().any(|k| k == TOOL_ARRANGE));

        // Reorder under Ukrainian locale (Personalize first, hide Paste shortcut)
        let mut custom_order = defaults_uk.clone();
        let p_idx = custom_order.iter().position(|k| k == "Personalize").unwrap();
        let p = custom_order.remove(p_idx);
        custom_order.insert(0, p);
        let hidden = vec!["Paste shortcut".to_string()];

        let arranged_uk = apply_menu_order(raw_uk, &custom_order, &hidden, false);
        assert_clean_separators(&arranged_uk);
        let sig_uk = menu_signature(&arranged_uk);
        assert_eq!(sig_uk[0], "Personalize");
        assert_eq!(sig_uk[1], "---");
        assert_eq!(sig_uk[2], "View");
        assert!(!sig_uk.iter().any(|k| k == "Paste shortcut"));
        assert!(
            arranged_uk.iter().filter(|m| matches!(m, MenuItem::Separator)).count() >= 6,
            "separators vanished under Ukrainian locale: {sig_uk:?}"
        );
    }

    #[test]
    fn test_menu_order_scrollbar_thumb_drag_and_track_jump() {
        for scale in [1.0f32, 1.5, 2.0] {
            let t1 = sp(1, scale).max(1);
            assert!(menu_order_scrollbar(14, 60, 300, 280, t1, 10, 10, 0, scale).is_none());
            let sb = menu_order_scrollbar(14, 60, 300, 280, t1, 8, 20, 0, scale).expect("scrollbar");
            assert_eq!(sb.max_scroll, 12);
            let (grab, jumped) = sb.on_press(sb.track_x + 1, sb.thumb_y + 2).expect("thumb press");
            assert_eq!(jumped, None);
            assert_eq!(sb.drag_scroll(sb.track_y + sb.track_h + 30, grab), 12);
            assert_eq!(sb.drag_scroll(sb.track_y - 30, grab), 0);
            let (_, jumped2) = sb.on_press(sb.hit_x + 1, sb.track_y + sb.track_h - 2).expect("track press");
            assert!(jumped2.unwrap() >= 6);
        }
    }
}
