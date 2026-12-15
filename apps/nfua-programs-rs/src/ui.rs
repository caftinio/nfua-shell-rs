//! Pixel-perfect 1:1 `appwiz.cpl` ("Uninstall a program") UI state, layout,
//! hit-testing, and zero-flicker MIT-SHM renderer.

use crate::icons::ProgramIcons;
use crate::inventory::{fmt_date, fmt_num, fmt_size, EnvCtx, Inventory, Program};
use crate::theme::Palette;
use crate::uninstall;
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect,
};
use nfua_common_rs::scrollbar::clamp_len;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use std::collections::HashSet;
use std::time::{Duration, Instant};

pub const DEFAULT_W_LOGICAL: u32 = 1060;
pub const DEFAULT_H_LOGICAL: u32 = 660;
pub const MIN_W_LOGICAL: u32 = 720;
pub const MIN_H_LOGICAL: u32 = 460;

pub const PROG_COLUMNS: &[&str] = &["Name", "Publisher", "Installed On", "Size", "Version", "Source"];
pub const PROG_DEFAULT_WIDTHS: &[i32] = &[225, 145, 92, 78, 120, 112];

pub const UPD_COLUMNS: &[&str] = &["Name", "Version", "Previous version", "Installed On", "Installed by"];
/// Name is wide enough for "Removed old kernels (<one kernel>)" in English and Ukrainian, bold.
pub const UPD_DEFAULT_WIDTHS: &[i32] = &[280, 170, 170, 96, 240];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewKind {
    Programs,
    Updates,
}

impl ViewKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Programs => "programs",
            Self::Updates => "updates",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFilter {
    All,
    Deb,
    Flatpak,
    Snap,
    AppImageAndFolder,
    Steam,
    Shell,
}

impl SourceFilter {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => i18n::tr("All sources"),
            Self::Deb => i18n::tr("APT packages"),
            Self::Flatpak => "Flatpak",
            Self::Snap => "Snap",
            Self::AppImageAndFolder => i18n::tr("AppImage & Folders"),
            Self::Steam => "Steam",
            Self::Shell => "NFUA OS",
        }
    }

    pub fn matches(self, kind: &str) -> bool {
        match self {
            Self::All => true,
            Self::Deb => kind == "deb",
            Self::Flatpak => kind == "flatpak",
            Self::Snap => kind == "snap",
            Self::AppImageAndFolder => kind == "appimage" || kind == "folder",
            Self::Steam => kind == "steam",
            Self::Shell => kind == "shell",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusArea {
    List,
    Search,
    Address,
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

    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    None,
    NavBack,
    NavForward,
    NavRecent,
    NavUp,
    AddressBar,
    AddressCrumb(String),
    AddressChevron(String),
    AddressRefresh,
    SearchBox,
    SearchClear,
    LeftLinkHome,
    LeftLinkPrograms,
    LeftLinkUpdates,
    CmdOrganize,
    CmdUninstall,
    CmdRepair,
    CmdSourceClear,
    CmdView,
    HeaderCol(usize),
    HeaderResize(usize),
    Row(usize),
    ScrollThumb,
    ScrollTrack,
    DetailsLink,
}

#[derive(Debug, Clone, Default)]
pub struct Layout {
    pub nav_back: Rect,
    pub nav_forward: Rect,
    pub nav_recent: Rect,
    pub nav_up: Rect,
    pub address: Rect,
    pub address_refresh: Rect,
    pub address_crumbs: Vec<(Rect, String, bool)>,   // (rect, place, usable)
    pub address_chevrons: Vec<(Rect, String)>,       // (rect, place)
    pub search: Rect,
    pub search_btn: Rect,
    pub left_pane: Rect,
    pub link_home: Rect,
    pub link_programs: Rect,
    pub link_updates: Rect,
    pub header_area: Rect,
    pub cmd_bar: Rect,
    pub cmd_organize: Rect,
    pub cmd_uninstall: Rect,
    pub cmd_repair: Rect,
    pub cmd_source_clear: Rect,
    pub cmd_view: Rect,
    pub list_card: Rect,
    pub table_header: Rect,
    pub table_body: Rect,
    pub col_rects: Vec<(usize, Rect)>,     // (logical col index, header rect)
    pub scroll_track: Rect,
    pub scroll_thumb: Rect,
    pub details: Rect,
    pub details_link: Rect,
    pub row_h: i32,
    pub visible_rows: usize,
}

pub struct History {
    pub items: Vec<ViewKind>,
    pub idx: usize,
}

impl History {
    pub fn new(first: ViewKind) -> Self {
        Self {
            items: vec![first],
            idx: 0,
        }
    }

    pub fn current(&self) -> ViewKind {
        self.items[self.idx]
    }

    pub fn visit(&mut self, v: ViewKind) {
        if v == self.current() {
            return;
        }
        self.items.truncate(self.idx + 1);
        self.items.push(v);
        self.idx = self.items.len() - 1;
    }

    pub fn can_back(&self) -> bool {
        self.idx > 0
    }

    pub fn can_forward(&self) -> bool {
        self.idx + 1 < self.items.len()
    }

    pub fn back(&mut self) -> ViewKind {
        if self.can_back() {
            self.idx -= 1;
        }
        self.current()
    }

    pub fn forward(&mut self) -> ViewKind {
        if self.can_forward() {
            self.idx += 1;
        }
        self.current()
    }

    pub fn jump(&mut self, index: usize) -> ViewKind {
        if index < self.items.len() {
            self.idx = index;
        }
        self.current()
    }
}

pub struct AppUi {
    pub view: ViewKind,
    pub history: History,
    pub focus: FocusArea,
    pub window_active: bool,
    pub can_leave_cp: bool,

    // Filters & settings
    pub show_tools: bool,
    pub show_system: bool,
    pub show_source_col: bool,
    pub max_also_removed: usize,
    pub source_filter: SourceFilter,
    pub search_text: String,
    /// Ctrl+A in the search box: the whole text is selected and the next key replaces it.
    pub search_all_selected: bool,
    pub address_text: String,
    /// The address bar enters edit mode with its whole path selected (typing replaces it).
    pub address_all_selected: bool,
    pub forced_keys: HashSet<String>,

    // Columns & sorting
    pub prog_widths_dp: Vec<i32>,
    pub upd_widths_dp: Vec<i32>,
    pub hidden_cols: HashSet<usize>, // indices into PROG_COLUMNS (1..=5)
    pub prog_sort_col: usize,
    pub prog_sort_asc: bool,
    pub upd_sort_col: usize,
    pub upd_sort_asc: bool,

    // Display list state
    pub filtered_prog_indices: Vec<usize>, // indices into inv.programs
    pub filtered_upd_indices: Vec<usize>,  // indices into inv.updates
    pub selected_key: Option<String>,
    pub selected_upd_idx: Option<usize>,
    pub scroll_px: i32,

    // Type-ahead search in list
    pub type_ahead: String,
    pub type_ahead_at: Option<Instant>,

    // Interactive hover / drag state
    pub hover: HitTarget,
    pub resizing_col: Option<(usize, i32, i32)>, // (col_idx, start_mouse_x, orig_width_dp)
    pub dragging_scroll: Option<(i32, i32)>,     // (start_mouse_y, start_scroll_px)

    // Status message override (e.g. during scan/simulation or error)
    pub status_override: Option<String>,
    pub warn_override: Option<String>,

    pub layout: Layout,
    pub dirty: bool,
}

impl AppUi {
    pub fn new(show_tools: bool, show_system: bool, max_also_removed: usize, show_source_col: bool) -> Self {
        let mut hidden_cols = HashSet::new();
        if !show_source_col {
            hidden_cols.insert(5); // Source column hidden by default for 1:1 5-col Python parity
        }
        Self {
            view: ViewKind::Programs,
            history: History::new(ViewKind::Programs),
            focus: FocusArea::List,
            window_active: true,
            can_leave_cp: true,
            show_tools,
            show_system,
            show_source_col,
            max_also_removed,
            source_filter: SourceFilter::All,
            search_text: String::new(),
            search_all_selected: false,
            address_text: String::new(),
            address_all_selected: false,
            forced_keys: HashSet::new(),
            prog_widths_dp: PROG_DEFAULT_WIDTHS.to_vec(),
            upd_widths_dp: UPD_DEFAULT_WIDTHS.to_vec(),
            hidden_cols,
            prog_sort_col: 0,
            prog_sort_asc: true,
            upd_sort_col: 3,
            upd_sort_asc: false,
            filtered_prog_indices: Vec::new(),
            filtered_upd_indices: Vec::new(),
            selected_key: None,
            selected_upd_idx: None,
            scroll_px: 0,
            type_ahead: String::new(),
            type_ahead_at: None,
            hover: HitTarget::None,
            resizing_col: None,
            dragging_scroll: None,
            status_override: None,
            warn_override: None,
            layout: Layout::default(),
            dirty: true,
        }
    }

    pub fn set_view(&mut self, view: ViewKind, record_history: bool, inv: &Inventory) {
        if record_history {
            self.history.visit(view);
        }
        if self.view != view {
            self.view = view;
            self.search_text.clear();
            self.search_all_selected = false;
            self.scroll_px = 0;
            self.focus = FocusArea::List;
            self.rebuild_filtered(inv);
        }
        self.dirty = true;
    }

    pub fn set_show_source_col(&mut self, on: bool) {
        self.show_source_col = on;
        if on {
            self.hidden_cols.remove(&5);
        } else {
            self.hidden_cols.insert(5);
        }
        self.dirty = true;
    }

    pub fn toggle_column(&mut self, col_idx: usize) {
        if col_idx == 0 || col_idx >= PROG_COLUMNS.len() {
            return;
        }
        if self.hidden_cols.contains(&col_idx) {
            self.hidden_cols.remove(&col_idx);
        } else {
            self.hidden_cols.insert(col_idx);
        }
        self.show_source_col = !self.hidden_cols.contains(&5);
        self.dirty = true;
    }

    pub fn visible_columns(&self) -> Vec<usize> {
        match self.view {
            ViewKind::Programs => (0..PROG_COLUMNS.len())
                .filter(|c| !self.hidden_cols.contains(c))
                .collect(),
            ViewKind::Updates => (0..UPD_COLUMNS.len()).collect(),
        }
    }

    pub fn rebuild_filtered(&mut self, inv: &Inventory) {
        let needle = self.search_text.trim().to_lowercase();

        // Programs view
        let mut progs: Vec<usize> = inv
            .programs
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                let tier_ok = self.forced_keys.contains(&p.key)
                    || if p.system {
                        self.show_system
                    } else if p.tool {
                        self.show_tools || self.show_system
                    } else {
                        true
                    };
                if !tier_ok {
                    return false;
                }
                if !self.source_filter.matches(&p.kind) {
                    return false;
                }
                if needle.is_empty() {
                    return true;
                }
                p.name.to_lowercase().contains(&needle)
                    || p.publisher.to_lowercase().contains(&needle)
                    || p.packages.iter().any(|n| n.to_lowercase().contains(&needle))
                    || p.source_short().to_lowercase().contains(&needle)
            })
            .map(|(i, _)| i)
            .collect();

        let col = self.prog_sort_col;
        let asc = self.prog_sort_asc;
        progs.sort_by(|&ai, &bi| {
            let a = &inv.programs[ai];
            let b = &inv.programs[bi];
            let ord = match col {
                0 => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                1 => a
                    .publisher
                    .to_lowercase()
                    .cmp(&b.publisher.to_lowercase())
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                2 => a
                    .installed
                    .unwrap_or(0)
                    .cmp(&b.installed.unwrap_or(0))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                3 => a
                    .shown_size()
                    .unwrap_or(0)
                    .cmp(&b.shown_size().unwrap_or(0))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                4 => natural_cmp(&a.version, &b.version)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                5 => a
                    .source_short()
                    .cmp(b.source_short())
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            };
            if asc { ord } else { ord.reverse() }
        });
        self.filtered_prog_indices = progs;

        // Clear selection if hidden
        if let Some(ref sk) = self.selected_key {
            let still_shown = self
                .filtered_prog_indices
                .iter()
                .any(|&i| inv.programs[i].key == *sk);
            if !still_shown {
                self.selected_key = None;
            }
        }

        // Updates view
        let mut upds: Vec<usize> = inv
            .updates
            .iter()
            .enumerate()
            .filter(|(_, u)| {
                if needle.is_empty() {
                    return true;
                }
                u.name.to_lowercase().contains(&needle)
                    || u.version.to_lowercase().contains(&needle)
                    || u.previous.to_lowercase().contains(&needle)
                    || u.installed_by.to_lowercase().contains(&needle)
            })
            .map(|(i, _)| i)
            .collect();

        let ucol = self.upd_sort_col;
        let uasc = self.upd_sort_asc;
        upds.sort_by(|&ai, &bi| {
            let a = &inv.updates[ai];
            let b = &inv.updates[bi];
            let ord = match ucol {
                0 => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                1 => natural_cmp(&a.version, &b.version),
                2 => natural_cmp(&a.previous, &b.previous),
                3 => a.when.unwrap_or(0).cmp(&b.when.unwrap_or(0)),
                4 => a.installed_by.to_lowercase().cmp(&b.installed_by.to_lowercase()),
                _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            };
            if uasc { ord } else { ord.reverse() }
        });
        self.filtered_upd_indices = upds;
        self.clamp_scroll();
        self.dirty = true;
    }

    pub fn selected_program<'a>(&self, inv: &'a Inventory) -> Option<&'a Program> {
        if self.view != ViewKind::Programs {
            return None;
        }
        let k = self.selected_key.as_deref()?;
        inv.get(k)
    }

    pub fn selected_row_index(&self, inv: &Inventory) -> Option<usize> {
        match self.view {
            ViewKind::Programs => {
                let k = self.selected_key.as_deref()?;
                self.filtered_prog_indices
                    .iter()
                    .position(|&i| inv.programs[i].key == k)
            }
            ViewKind::Updates => self.selected_upd_idx,
        }
    }

    /// Text shown in an empty list (None when rows are shown).
    pub fn empty_list_message(&self, inv: &Inventory) -> Option<&'static str> {
        if self.row_count() > 0 {
            return None;
        }
        let searching = !self.search_text.trim().is_empty();
        Some(match self.view {
            _ if searching => i18n::tr("No items match your search."),
            ViewKind::Programs if self.source_filter != SourceFilter::All => {
                i18n::tr("No programs from this source are installed.")
            }
            ViewKind::Programs if inv.programs.is_empty() => {
                i18n::tr("No programs are installed.")
            }
            ViewKind::Programs => {
                i18n::tr("No programs to show. Organize > Show system components lists more.")
            }
            ViewKind::Updates => i18n::tr("No updates are recorded in the package history."),
        })
    }

    pub fn row_count(&self) -> usize {
        match self.view {
            ViewKind::Programs => self.filtered_prog_indices.len(),
            ViewKind::Updates => self.filtered_upd_indices.len(),
        }
    }

    pub fn max_scroll_px(&self) -> i32 {
        max_scroll_for(self.row_count(), self.layout.row_h, self.layout.table_body.h)
    }

    /// Keep the scroll offset in range and on a whole row, so the top row is never cut
    /// (a cut top row used to paint as an empty band while dragging the scrollbar).
    pub fn clamp_scroll(&mut self) {
        let rh = self.layout.row_h.max(1);
        let snapped = (self.scroll_px.max(0) + rh / 2) / rh * rh;
        self.scroll_px = snapped.clamp(0, self.max_scroll_px());
    }

    pub fn ensure_row_visible(&mut self, row_idx: usize) {
        let rh = self.layout.row_h.max(1);
        let top = row_idx as i32 * rh;
        let bot = top + rh;
        if top < self.scroll_px {
            self.scroll_px = top;
        } else if bot > self.scroll_px + self.layout.table_body.h {
            // Round up to a whole row so the row ends up fully visible.
            let need = (bot - self.layout.table_body.h).max(0);
            self.scroll_px = (need + rh - 1) / rh * rh;
        }
        self.clamp_scroll();
    }

    pub fn center_row(&mut self, row_idx: usize) {
        let rh = self.layout.row_h.max(1);
        let target = row_idx as i32 * rh - (self.layout.table_body.h - rh) / 2;
        self.scroll_px = target.max(0);
        self.clamp_scroll();
    }

    pub fn select_row(&mut self, row_idx: usize, inv: &Inventory) {
        match self.view {
            ViewKind::Programs => {
                if let Some(&pi) = self.filtered_prog_indices.get(row_idx) {
                    self.selected_key = Some(inv.programs[pi].key.clone());
                    self.ensure_row_visible(row_idx);
                    self.dirty = true;
                }
            }
            ViewKind::Updates => {
                if row_idx < self.filtered_upd_indices.len() {
                    self.selected_upd_idx = Some(row_idx);
                    self.ensure_row_visible(row_idx);
                    self.dirty = true;
                }
            }
        }
    }

    pub fn move_selection(&mut self, delta: i32, inv: &Inventory) {
        let count = self.row_count();
        if count == 0 {
            return;
        }
        let cur = self.selected_row_index(inv);
        let next = match cur {
            Some(i) => (i as i32 + delta).clamp(0, count as i32 - 1) as usize,
            None => {
                if delta >= 0 { 0 } else { count - 1 }
            }
        };
        self.select_row(next, inv);
    }

    pub fn select_program_by_query(&mut self, query: &str, inv: &Inventory) -> Result<String, String> {
        let Some(p) = inv.find(query) else {
            return Err(format!("no installed program matches {query:?}"));
        };
        let key = p.key.clone();
        let name = p.name.clone();
        self.set_view(ViewKind::Programs, true, inv);
        self.search_text.clear();
        self.source_filter = SourceFilter::All;
        self.forced_keys.insert(key.clone());
        self.rebuild_filtered(inv);
        self.selected_key = Some(key);
        if let Some(ri) = self.selected_row_index(inv) {
            self.ensure_row_visible(ri);
        }
        self.focus = FocusArea::List;
        self.dirty = true;
        Ok(name)
    }

    pub fn handle_type_ahead(&mut self, ch: char, inv: &Inventory) {
        if !ch.is_alphanumeric() && ch != ' ' && ch != '-' && ch != '_' {
            return;
        }
        let now = Instant::now();
        let fresh = self
            .type_ahead_at
            .map(|t| now.duration_since(t) < Duration::from_secs(1))
            .unwrap_or(false);
        if !fresh {
            self.type_ahead.clear();
        }
        self.type_ahead.extend(ch.to_lowercase());
        self.type_ahead_at = Some(now);

        let count = self.row_count();
        if count == 0 {
            return;
        }
        let cur = self.selected_row_index(inv).map(|i| i as i32).unwrap_or(-1);
        // Char-based (not byte-based): Cyrillic letters are two bytes in UTF-8.
        let first_len = self.type_ahead.chars().next().map_or(0, char::len_utf8);
        let single = self.type_ahead.len() == first_len;
        let all_same = !single
            && self
                .type_ahead
                .chars()
                .all(|c| self.type_ahead.starts_with(c));
        let needle = if all_same {
            &self.type_ahead[..first_len]
        } else {
            self.type_ahead.as_str()
        };
        let start = if single || all_same {
            (cur + 1) as usize % count
        } else {
            cur.max(0) as usize
        };

        for off in 0..count {
            let idx = (start + off) % count;
            let row_name = match self.view {
                ViewKind::Programs => inv.programs[self.filtered_prog_indices[idx]].name.to_lowercase(),
                ViewKind::Updates => inv.updates[self.filtered_upd_indices[idx]].name.to_lowercase(),
            };
            if row_name.starts_with(needle) {
                self.select_row(idx, inv);
                break;
            }
        }
    }

    /// Type one character into the search box (replacing a Ctrl+A selection).
    pub fn search_type(&mut self, ch: char, inv: &Inventory) {
        if self.search_all_selected {
            self.search_text.clear();
            self.search_all_selected = false;
        }
        self.search_text.push(ch);
        self.rebuild_filtered(inv);
    }

    /// Backspace in the search box: clears a Ctrl+A selection, Ctrl+Backspace drops a word.
    pub fn search_backspace(&mut self, word: bool, inv: &Inventory) {
        if self.search_all_selected {
            self.search_text.clear();
            self.search_all_selected = false;
        } else if word {
            pop_word(&mut self.search_text);
        } else {
            self.search_text.pop();
        }
        self.rebuild_filtered(inv);
    }

    /// Ctrl+A in the search box.
    pub fn search_select_all(&mut self) {
        self.search_all_selected = !self.search_text.is_empty();
        self.dirty = true;
    }

    /// Type one character into the address bar (replacing the selected path).
    pub fn address_type(&mut self, ch: char) {
        if self.address_all_selected {
            self.address_text.clear();
            self.address_all_selected = false;
        }
        self.address_text.push(ch);
        self.dirty = true;
    }

    /// Backspace in the address bar.
    pub fn address_backspace(&mut self, word: bool) {
        if self.address_all_selected {
            self.address_text.clear();
            self.address_all_selected = false;
        } else if word {
            pop_word(&mut self.address_text);
        } else {
            self.address_text.pop();
        }
        self.dirty = true;
    }

    /// Move keyboard focus, dropping any text selection of the field being left.
    pub fn set_focus(&mut self, f: FocusArea) {
        if f != FocusArea::Search {
            self.search_all_selected = false;
        }
        if f != FocusArea::Address {
            self.address_all_selected = false;
        }
        self.focus = f;
        self.dirty = true;
    }

    pub fn start_address_edit(&mut self) {
        self.focus = FocusArea::Address;
        self.search_all_selected = false;
        self.address_all_selected = true;
        self.address_text = match self.view {
            ViewKind::Programs => "Control Panel\\Programs\\Uninstall a program".to_string(),
            ViewKind::Updates => {
                "Control Panel\\Programs\\Uninstall a program\\Installed Updates".to_string()
            }
        };
        self.dirty = true;
    }

    pub fn resolve_address(&self, text: &str) -> Option<&'static str> {
        let raw = text.trim().trim_matches('"').to_lowercase();
        if raw.is_empty() {
            return None;
        }
        let norm = raw
            .replace(['\\', '/', '>', '▸', '›'], "\n");
        let last = norm.lines().map(str::trim).rfind(|s| !s.is_empty())?;
        if last == i18n::tr("Installed Updates").to_lowercase() {
            return Some("updates");
        }
        if last == i18n::tr("Programs and Features").to_lowercase()
            || last == i18n::tr("Uninstall a program").to_lowercase()
            || last == i18n::tr("Installed Programs").to_lowercase()
        {
            return Some("programs");
        }
        if last == i18n::tr("Control Panel").to_lowercase()
            || last == i18n::tr("Control Panel Home").to_lowercase()
        {
            return Some("cp:home");
        }
        if last == i18n::tr("Programs").to_lowercase() {
            return Some("cp:programs");
        }
        match last {
            "installed updates" | "view installed updates" => Some("updates"),
            "programs and features"
            | "uninstall a program"
            | "uninstall or change a program"
            | "installed programs"
            | "add or remove programs"
            | "appwiz.cpl"
            | "nfua-programs" => Some("programs"),
            "control panel" | "control" | "control.exe" | "control panel home" => Some("cp:home"),
            "programs" => Some("cp:programs"),
            _ => None,
        }
    }

    // -----------------------------------------------------------------------
    // Layout & Hit-testing
    // -----------------------------------------------------------------------

    pub fn compute_layout(
        &mut self,
        w: i32,
        h: i32,
        scale: f32,
        text: &mut TextEngine,
        ctx: &EnvCtx,
        inv: &Inventory,
    ) {
        let px = |dp: i32| ((dp as f32) * scale).round() as i32;
        let b1 = (scale.round() as i32).max(1);
        let mut lo = Layout::default();

        // 1. Top Navigation Row (height 44dp = 8 + 28 + 8)
        let nav_bar_h = px(44);
        let ctrl_h = px(28);
        let nav_y = (nav_bar_h - ctrl_h) / 2;
        let mut nx = px(10);
        lo.nav_back = Rect::new(nx, nav_y, px(28), ctrl_h);
        nx += px(32);
        lo.nav_forward = Rect::new(nx, nav_y, px(28), ctrl_h);
        nx += px(32);
        lo.nav_recent = Rect::new(nx, nav_y, px(20), ctrl_h);
        nx += px(24);
        lo.nav_up = Rect::new(nx, nav_y, px(28), ctrl_h);
        nx += px(36);

        let search_w = px(264).min((w / 3).max(px(160)));
        let search_x = (w - px(12) - search_w).max(nx + px(120));
        lo.search = Rect::new(search_x, nav_y, search_w, ctrl_h);
        lo.search_btn = Rect::new(
            lo.search.x + lo.search.w - b1 - px(26),
            lo.search.y + b1,
            px(24),
            (ctrl_h - 2 * b1).max(1),
        );

        let addr_w = (search_x - px(10) - nx).max(px(110));
        lo.address = Rect::new(nx, nav_y, addr_w, ctrl_h);
        lo.address_refresh = Rect::new(
            lo.address.x + lo.address.w - b1 - px(26),
            lo.address.y + b1,
            px(24),
            (ctrl_h - 2 * b1).max(1),
        );

        // Breadcrumbs inside address bar
        let crumbs: &[(&str, &str)] = match self.view {
            ViewKind::Programs => &[
                ("Control Panel", "cp:home"),
                ("Programs", "cp:programs"),
                ("Programs and Features", "programs"),
            ],
            ViewKind::Updates => &[
                ("Control Panel", "cp:home"),
                ("Programs", "cp:programs"),
                ("Programs and Features", "programs"),
                ("Installed Updates", "updates"),
            ],
        };
        let mut cx = lo.address.x + px(28);
        let max_cx = lo.address_refresh.x - px(4);
        let cur_place = self.view.as_str();
        let inner_y = lo.address.y + b1;
        let inner_h = (ctrl_h - 2 * b1).max(1);
        for &(label, place) in crumbs {
            let disp = i18n::tr(label);
            let tw = text.measure_width(disp, 12.0, scale, FontRole::UiRegular);
            let cw = tw + px(10);
            if cx + cw > max_cx {
                break;
            }
            let usable = place != cur_place && (place == "programs" || place == "updates" || self.can_leave_cp);
            lo.address_crumbs
                .push((Rect::new(cx, inner_y, cw, inner_h), place.to_string(), usable));
            cx += cw;
            if place != "updates" && cx + px(16) <= max_cx {
                lo.address_chevrons
                    .push((Rect::new(cx, inner_y, px(16), inner_h), place.to_string()));
                cx += px(16);
            }
        }

        // 2. Body below nav bar: Sidebar + Right Content Canvas
        let body_y = nav_bar_h;
        let body_h = (h - body_y).max(px(120));
        let left_w = px(224);
        lo.left_pane = Rect::new(0, body_y, left_w, body_h);

        let lx = px(12);
        let lw = left_w - px(24);
        let pill_h = px(34);
        let sec_h = px(18);
        let mut ly = body_y + px(14) + sec_h + px(6);
        lo.link_programs = Rect::new(lx, ly, lw, pill_h);
        ly += pill_h + px(4);
        lo.link_updates = Rect::new(lx, ly, lw, pill_h);
        ly += pill_h + px(14);
        if self.can_leave_cp {
            ly += px(14) + sec_h + px(6);
            lo.link_home = Rect::new(lx, ly, lw, px(32));
        }

        // 3. Right pane with generous NFUA 5.0 padding
        let pad_x = px(18);
        let pad_y = px(14);
        let rx = left_w + pad_x;
        let rw = (w - rx - pad_x).max(px(260));

        // Page header: title + subtitle on left, app count & total size pill on right
        let head_h = px(56);
        lo.header_area = Rect::new(rx, body_y + pad_y, rw, head_h);

        // Action bar (Organize, Uninstall, Repair, Filter pill, View)
        let cmd_y = lo.header_area.y + head_h + px(8);
        let cmd_h = px(36);
        lo.cmd_bar = Rect::new(rx, cmd_y, rw, cmd_h);

        let mut bx = rx;
        let btn_h = px(30);
        let by = cmd_y + (cmd_h - btn_h) / 2;
        let org_w = text.measure_width(i18n::tr("Organize"), 12.0, scale, FontRole::UiRegular) + px(34);
        lo.cmd_organize = Rect::new(bx, by, org_w, btn_h);
        bx += org_w + px(8);

        if self.view == ViewKind::Programs {
            let un_w = text.measure_width(i18n::tr("Uninstall"), 12.0, scale, FontRole::UiBold) + px(32);
            lo.cmd_uninstall = Rect::new(bx, by, un_w, btn_h);
            bx += un_w + px(8);

            let repair_vis = self
                .selected_program(inv)
                .map(|p| uninstall::can_repair(ctx, p, inv))
                .unwrap_or(false);
            if repair_vis {
                let rep_w = text.measure_width(i18n::tr("Repair"), 12.0, scale, FontRole::UiRegular) + px(28);
                lo.cmd_repair = Rect::new(bx, by, rep_w, btn_h);
                bx += rep_w + px(8);
            }
            if self.source_filter != SourceFilter::All {
                let fl = format!("{}  ×", self.source_filter.label());
                let fw = text.measure_width(&fl, 11.5, scale, FontRole::UiBold) + px(22);
                lo.cmd_source_clear = Rect::new(bx, by, fw, btn_h);
            }
        }

        let view_w = text.measure_width(i18n::tr("View"), 12.0, scale, FontRole::UiRegular) + px(42);
        lo.cmd_view = Rect::new(rx + rw - view_w, by, view_w, btn_h);

        // 4. Bottom elevated details card (height 76dp)
        let det_h = px(76);
        let det_y = (h - pad_y - det_h).max(cmd_y + cmd_h + px(110));
        lo.details = Rect::new(rx, det_y, rw, det_h);

        // 5. Elevated List Card (between action bar and details card)
        let card_y = cmd_y + cmd_h + px(10);
        let card_h = (det_y - px(10) - card_y).max(px(96));
        lo.list_card = Rect::new(rx, card_y, rw, card_h);

        let inner_x = rx + b1;
        let inner_w = (rw - b1 * 2).max(px(120));
        let th_y = card_y + b1;
        let th_h = px(30);
        let sb_w = px(12);
        lo.table_header = Rect::new(inner_x, th_y, inner_w, th_h);

        let tb_y = th_y + th_h;
        let tb_h = (card_y + card_h - b1 - tb_y).max(px(34));
        lo.row_h = px(34).max(22);
        lo.visible_rows = (tb_h / lo.row_h).max(1) as usize;

        let need_scroll = (self.row_count() as i32 * lo.row_h) > tb_h;
        let content_w = if need_scroll { (inner_w - sb_w).max(px(100)) } else { inner_w };
        lo.table_body = Rect::new(inner_x, tb_y, content_w, tb_h);

        // Column header rects: strictly fit inside `content_w` so columns never
        // overlap the vertical scrollbar or leak past the table right border.
        let vis_cols = self.visible_columns();
        let widths_dp = match self.view {
            ViewKind::Programs => &self.prog_widths_dp,
            ViewKind::Updates => &self.upd_widths_dp,
        };
        let n_cols = vis_cols.len();
        if n_cols == 1 {
            lo.col_rects.push((vis_cols[0], Rect::new(inner_x, th_y, content_w, th_h)));
        } else if n_cols > 1 {
            let min_col_w = px(28).min((content_w / n_cols as i32).max(1)).max(1);
            let min_last_w = px(48).min((content_w / n_cols as i32).max(1)).max(min_col_w);
            let desired_non_last: Vec<i32> = vis_cols[..n_cols - 1]
                .iter()
                .map(|&cidx| px(widths_dp.get(cidx).copied().unwrap_or(100).max(40)).max(min_col_w))
                .collect();
            let avail_non_last = (content_w - min_last_w).max(min_col_w * (n_cols as i32 - 1));
            let sum_desired: i32 = desired_non_last.iter().sum();

            let mut col_x = inner_x;
            for (i, &cidx) in vis_cols.iter().enumerate() {
                let cw = if i + 1 == n_cols {
                    (inner_x + content_w - col_x).max(0)
                } else {
                    let raw = if sum_desired > avail_non_last && sum_desired > 0 {
                        ((desired_non_last[i] as i64 * avail_non_last as i64) / sum_desired as i64) as i32
                    } else {
                        desired_non_last[i]
                    };
                    let remaining_cols = (n_cols - 1 - i) as i32;
                    let max_here = (inner_x + content_w - min_last_w - remaining_cols * min_col_w - col_x).max(min_col_w);
                    raw.clamp(min_col_w, max_here)
                };
                lo.col_rects.push((cidx, Rect::new(col_x, th_y, cw, th_h)));
                col_x += cw;
            }
        }

        // Scrollbar track & thumb
        if need_scroll {
            lo.scroll_track = Rect::new(inner_x + content_w, tb_y, sb_w, tb_h);
            let total_h = (self.row_count() as i32 * lo.row_h).max(1);
            let max_scroll = max_scroll_for(self.row_count(), lo.row_h, tb_h).max(1);
            let min_thumb = px(28);
            // clamp_len: a track shorter than the minimum thumb can never panic.
            let thumb_h = clamp_len((tb_h as i64 * tb_h as i64 / total_h as i64) as i32, min_thumb, tb_h);
            let travel = (tb_h - thumb_h).max(0);
            let clamped = self.scroll_px.clamp(0, max_scroll);
            let thumb_y = tb_y + ((clamped as i64 * travel as i64) / max_scroll as i64) as i32;
            lo.scroll_thumb = Rect::new(inner_x + content_w + px(2), thumb_y, (sb_w - px(4)).max(4), thumb_h);
        }

        // Details homepage link rect (if selected program has http(s) homepage)
        if let Some(p) = self.selected_program(inv) {
            if p.homepage.starts_with("http://") || p.homepage.starts_with("https://") {
                let tx = lo.details.x + px(14 + 48 + 12);
                let help_lbl = if i18n::current_locale() == "en" {
                    format!("Help link: {}", p.homepage)
                } else {
                    format!("{}: {}", i18n::tr("Help"), p.homepage)
                };
                let lw = text.measure_width(&help_lbl, 11.5, scale, FontRole::UiRegular);
                lo.details_link = Rect::new(tx, lo.details.y + px(48), lw.min(rw - px(90)), px(16));
            }
        }

        self.layout = lo;
        self.clamp_scroll();
    }

    pub fn hit_test(&self, x: i32, y: i32, scale: f32) -> HitTarget {
        let lo = &self.layout;
        if lo.nav_back.contains(x, y) {
            return HitTarget::NavBack;
        }
        if lo.nav_forward.contains(x, y) {
            return HitTarget::NavForward;
        }
        if lo.nav_recent.contains(x, y) {
            return HitTarget::NavRecent;
        }
        if lo.nav_up.contains(x, y) {
            return HitTarget::NavUp;
        }
        if lo.search.contains(x, y) {
            if !self.search_text.is_empty() && lo.search_btn.contains(x, y) {
                return HitTarget::SearchClear;
            }
            return HitTarget::SearchBox;
        }
        if lo.address.contains(x, y) {
            if self.focus != FocusArea::Address {
                if lo.address_refresh.contains(x, y) {
                    return HitTarget::AddressRefresh;
                }
                for (r, place) in &lo.address_chevrons {
                    if r.contains(x, y) {
                        return HitTarget::AddressChevron(place.clone());
                    }
                }
                for (r, place, _) in &lo.address_crumbs {
                    if r.contains(x, y) {
                        return HitTarget::AddressCrumb(place.clone());
                    }
                }
            }
            return HitTarget::AddressBar;
        }
        if lo.link_programs.w > 0 && lo.link_programs.contains(x, y) {
            return HitTarget::LeftLinkPrograms;
        }
        if lo.link_updates.contains(x, y) {
            return HitTarget::LeftLinkUpdates;
        }
        if lo.link_home.w > 0 && lo.link_home.contains(x, y) {
            return HitTarget::LeftLinkHome;
        }
        if lo.cmd_organize.contains(x, y) {
            return HitTarget::CmdOrganize;
        }
        if lo.cmd_uninstall.w > 0 && lo.cmd_uninstall.contains(x, y) {
            return HitTarget::CmdUninstall;
        }
        if lo.cmd_repair.w > 0 && lo.cmd_repair.contains(x, y) {
            return HitTarget::CmdRepair;
        }
        if lo.cmd_source_clear.w > 0 && lo.cmd_source_clear.contains(x, y) {
            return HitTarget::CmdSourceClear;
        }
        if lo.cmd_view.contains(x, y) {
            return HitTarget::CmdView;
        }
        if lo.table_header.contains(x, y) {
            let grab = ((4.0 * scale).round() as i32).max(4);
            for (i, &(cidx, r)) in lo.col_rects.iter().enumerate() {
                let is_last = i + 1 == lo.col_rects.len();
                if !is_last && (x - (r.x + r.w)).abs() <= grab {
                    return HitTarget::HeaderResize(cidx);
                }
                if r.contains(x, y) {
                    return HitTarget::HeaderCol(cidx);
                }
            }
        }
        if lo.scroll_thumb.w > 0 && lo.scroll_thumb.contains(x, y) {
            return HitTarget::ScrollThumb;
        }
        if lo.scroll_track.w > 0 && lo.scroll_track.contains(x, y) {
            return HitTarget::ScrollTrack;
        }
        if lo.table_body.contains(x, y) {
            let rel_y = y - lo.table_body.y + self.scroll_px;
            let row = (rel_y / lo.row_h.max(1)) as usize;
            if row < self.row_count() {
                return HitTarget::Row(row);
            }
        }
        if lo.details_link.w > 0 && lo.details_link.contains(x, y) {
            return HitTarget::DetailsLink;
        }
        HitTarget::None
    }

    // -----------------------------------------------------------------------
    // Full atomic offscreen MIT-SHM render
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons_mgr: &mut ProgramIcons,
        pal: &Palette,
        scale: f32,
        ctx: &EnvCtx,
        inv: &Inventory,
    ) {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        if w <= 0 || h <= 0 {
            return;
        }
        let px = |dp: i32| ((dp as f32) * scale).round() as i32;
        let b1 = (scale.round() as i32).max(1);
        let b2 = px(2).max(2);

        self.compute_layout(w, h, scale, text, ctx, inv);
        let lo = self.layout.clone();

        // Background canvas
        surf.clear(pal.window);

        let nav_bar_h = px(44);
        let body_y = nav_bar_h;
        let body_h = (h - body_y).max(1);

        // --- 1. Top Navigation & Search Bar
        surf.fill_rect(0, 0, w, nav_bar_h, pal.pane);
        surf.fill_rect(0, nav_bar_h - b1, w, b1, pal.line);

        let draw_nav_btn = |surf: &mut ShmSurface,
                                icons_mgr: &mut ProgramIcons,
                                r: Rect,
                                enabled: bool,
                                hovered: bool,
                                glyph_name: &'static str| {
            let rad = pal.radius(pal.tok.r_pill, r.w, r.h, scale);
            if enabled && hovered {
                fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.cmd_hover);
                stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, b1, pal.cmd_border);
            } else if enabled {
                fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.tok.card);
                stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, b1, pal.line);
            }
            let gsz = px(16);
            let gx = r.x + (r.w - gsz) / 2;
            let gy = r.y + (r.h - gsz) / 2;
            icons_mgr.draw_glyph(
                surf,
                glyph_name,
                gx,
                gy,
                gsz,
                if enabled { pal.glyph } else { pal.glyph_dim },
            );
        };

        draw_nav_btn(
            surf,
            icons_mgr,
            lo.nav_back,
            self.history.can_back(),
            self.hover == HitTarget::NavBack,
            "back",
        );
        draw_nav_btn(
            surf,
            icons_mgr,
            lo.nav_forward,
            self.history.can_forward(),
            self.hover == HitTarget::NavForward,
            "forward",
        );
        draw_nav_btn(
            surf,
            icons_mgr,
            lo.nav_recent,
            self.history.items.len() > 1,
            self.hover == HitTarget::NavRecent,
            "down",
        );
        let can_up = self.view == ViewKind::Updates || self.can_leave_cp;
        draw_nav_btn(
            surf,
            icons_mgr,
            lo.nav_up,
            can_up,
            self.hover == HitTarget::NavUp,
            "up",
        );

        // Address bar
        let addr_rad = pal.radius(pal.tok.r_input, lo.address.w, lo.address.h, scale);
        let addr_bg = if self.focus == FocusArea::Address || pal.light {
            pal.tok.card
        } else {
            pal.tok.card2
        };
        fill_rounded_rect(surf, lo.address.x, lo.address.y, lo.address.w, lo.address.h, addr_rad, addr_bg);
        let (addr_border, addr_bw) = if self.focus == FocusArea::Address {
            (pal.accent, b2)
        } else {
            (pal.line, b1)
        };
        stroke_rounded_rect(
            surf,
            lo.address.x,
            lo.address.y,
            lo.address.w,
            lo.address.h,
            addr_rad,
            addr_bw,
            addr_border,
        );
        let app_ic_16 = icons_mgr.app_icon(px(16).max(16) as u32).clone();
        surf.blit_icon(
            lo.address.x + px(6),
            lo.address.y + (lo.address.h - app_ic_16.h as i32) / 2,
            &app_ic_16,
        );

        let (asc12, desc12, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let baseline_in = |r: Rect| r.y + (r.h + asc12 - desc12) / 2;

        if self.focus == FocusArea::Address {
            let tx = lo.address.x + px(28);
            let max_x = lo.address.x + lo.address.w - px(6);
            let by = baseline_in(lo.address);
            let sel = self.address_all_selected && !self.address_text.is_empty();
            if sel {
                let sw = text
                    .measure_width(&self.address_text, 12.0, scale, FontRole::UiRegular)
                    .min(max_x - tx);
                surf.fill_rect(tx, lo.address.y + px(5), sw, lo.address.h - px(10), pal.accent);
            }
            let drawn_w = surf.draw_text(
                text,
                tx,
                by,
                max_x,
                &self.address_text,
                12.0,
                scale,
                FontRole::UiRegular,
                if sel { pal.accent_ink } else { pal.text },
            );
            if !sel {
                let caret_x = (tx + drawn_w + b1).min(max_x - b1);
                surf.fill_rect(caret_x, lo.address.y + px(5), b1, lo.address.h - px(10), pal.accent);
            }
        } else {
            for (r, place, usable) in &lo.address_crumbs {
                let hovered = self.hover == HitTarget::AddressCrumb(place.clone()) && *usable;
                if hovered {
                    let crad = pal.radius(6, r.w, r.h, scale);
                    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, crad, pal.cmd_hover);
                }
                let lbl = match place.as_str() {
                    "cp:home" => i18n::tr("Control Panel"),
                    "cp:programs" => i18n::tr("Programs"),
                    "programs" => i18n::tr("Programs and Features"),
                    "updates" => i18n::tr("Installed Updates"),
                    other => other,
                };
                surf.draw_text(
                    text,
                    r.x + px(5),
                    baseline_in(*r),
                    r.x + r.w - px(2),
                    lbl,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    if *usable { pal.text_dim } else { pal.text },
                );
            }
            for (r, place) in &lo.address_chevrons {
                if self.hover == HitTarget::AddressChevron(place.clone()) {
                    let crad = pal.radius(6, r.w, r.h, scale);
                    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, crad, pal.cmd_hover);
                }
                let gsz = px(14);
                icons_mgr.draw_glyph(
                    surf,
                    "right",
                    r.x + (r.w - gsz) / 2,
                    r.y + (r.h - gsz) / 2,
                    gsz,
                    pal.glyph_faint,
                );
            }
            // Refresh button
            if self.hover == HitTarget::AddressRefresh {
                let rrad = pal.radius(6, lo.address_refresh.w, lo.address_refresh.h, scale);
                fill_rounded_rect(
                    surf,
                    lo.address_refresh.x,
                    lo.address_refresh.y,
                    lo.address_refresh.w,
                    lo.address_refresh.h,
                    rrad,
                    pal.cmd_hover,
                );
            }
            let gsz = px(15);
            icons_mgr.draw_glyph(
                surf,
                "refresh",
                lo.address_refresh.x + (lo.address_refresh.w - gsz) / 2,
                lo.address_refresh.y + (lo.address_refresh.h - gsz) / 2,
                gsz,
                pal.glyph,
            );
        }

        // Crisp pill Search box
        let search_rad = pal.radius(pal.tok.r_pill, lo.search.w, lo.search.h, scale);
        let search_bg = if self.focus == FocusArea::Search {
            pal.tok.card
        } else if self.hover == HitTarget::SearchBox || self.hover == HitTarget::SearchClear {
            pal.cmd_hover
        } else if pal.light {
            pal.tok.card
        } else {
            pal.tok.card2
        };
        fill_rounded_rect(surf, lo.search.x, lo.search.y, lo.search.w, lo.search.h, search_rad, search_bg);
        let (search_border, search_bw) = if self.focus == FocusArea::Search {
            (pal.accent, b2)
        } else if self.hover == HitTarget::SearchBox || self.hover == HitTarget::SearchClear {
            (pal.field_border_hover, b1)
        } else {
            (pal.line, b1)
        };
        stroke_rounded_rect(
            surf,
            lo.search.x,
            lo.search.y,
            lo.search.w,
            lo.search.h,
            search_rad,
            search_bw,
            search_border,
        );
        let stx = lo.search.x + px(12);
        let s_max_x = lo.search_btn.x - px(4);
        let s_base = baseline_in(lo.search);
        if self.search_text.is_empty() {
            let ph = if i18n::current_locale() == "en" {
                match self.view {
                    ViewKind::Programs => "Search programs…",
                    ViewKind::Updates => "Search updates…",
                }
            } else {
                i18n::tr("Search")
            };
            surf.draw_text(
                text,
                stx,
                s_base,
                s_max_x,
                ph,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            if self.focus == FocusArea::Search {
                surf.fill_rect(stx, lo.search.y + px(6), b1, lo.search.h - px(12), pal.accent);
            }
            let gsz = px(15);
            icons_mgr.draw_glyph(
                surf,
                "search",
                lo.search_btn.x + (lo.search_btn.w - gsz) / 2,
                lo.search_btn.y + (lo.search_btn.h - gsz) / 2,
                gsz,
                pal.glyph_faint,
            );
        } else {
            let sel = self.search_all_selected && self.focus == FocusArea::Search;
            if sel {
                let sw = text
                    .measure_width(&self.search_text, 12.0, scale, FontRole::UiRegular)
                    .min(s_max_x - stx);
                surf.fill_rect(stx, lo.search.y + px(6), sw, lo.search.h - px(12), pal.accent);
            }
            let dw = surf.draw_text(
                text,
                stx,
                s_base,
                s_max_x,
                &self.search_text,
                12.0,
                scale,
                FontRole::UiRegular,
                if sel { pal.accent_ink } else { pal.text },
            );
            if self.focus == FocusArea::Search && !sel {
                let cx = (stx + dw + b1).min(s_max_x - b1);
                surf.fill_rect(cx, lo.search.y + px(6), b1, lo.search.h - px(12), pal.accent);
            }
            if self.hover == HitTarget::SearchClear {
                let crad = pal.radius(pal.tok.r_pill, lo.search_btn.w, lo.search_btn.h, scale);
                fill_rounded_rect(
                    surf,
                    lo.search_btn.x,
                    lo.search_btn.y,
                    lo.search_btn.w,
                    lo.search_btn.h,
                    crad,
                    pal.cmd_hover,
                );
            }
            let gsz = px(15);
            icons_mgr.draw_glyph(
                surf,
                "clear",
                lo.search_btn.x + (lo.search_btn.w - gsz) / 2,
                lo.search_btn.y + (lo.search_btn.h - gsz) / 2,
                gsz,
                if self.hover == HitTarget::SearchClear {
                    pal.glyph
                } else {
                    pal.glyph_faint
                },
            );
        }

        // --- 2. Left Sidebar (Modern Nav Pills)
        surf.fill_rect(0, body_y, lo.left_pane.w, body_h, pal.pane);
        surf.fill_rect(lo.left_pane.w - b1, body_y, b1, body_h, pal.line);

        let sec_y = body_y + px(14);
        let sec_h = px(18);
        let (asc10, desc10, _) = text.line_metrics(10.5, scale, FontRole::UiBold);
        let prog_sec = i18n::tr("Programs").to_uppercase();
        surf.draw_text(
            text,
            lo.link_programs.x + px(10),
            sec_y + (sec_h + asc10 - desc10) / 2,
            lo.left_pane.w - px(10),
            &prog_sec,
            10.5,
            scale,
            FontRole::UiBold,
            pal.text_dim,
        );

        let visible_prog_count = inv
            .programs
            .iter()
            .filter(|p| {
                self.forced_keys.contains(&p.key)
                    || if p.system {
                        self.show_system
                    } else if p.tool {
                        self.show_tools || self.show_system
                    } else {
                        true
                    }
            })
            .count();

        draw_sidebar_nav_pill(
            surf,
            text,
            lo.link_programs,
            i18n::tr("Installed Programs"),
            Some(visible_prog_count),
            self.view == ViewKind::Programs,
            self.hover == HitTarget::LeftLinkPrograms,
            scale,
            pal,
        );
        draw_sidebar_nav_pill(
            surf,
            text,
            lo.link_updates,
            i18n::tr("Installed Updates"),
            Some(inv.updates.len()),
            self.view == ViewKind::Updates,
            self.hover == HitTarget::LeftLinkUpdates,
            scale,
            pal,
        );

        if lo.link_home.w > 0 {
            let div_y = lo.link_updates.y + lo.link_updates.h + px(14);
            surf.fill_rect(
                lo.link_home.x + px(6),
                div_y,
                lo.link_home.w - px(12),
                b1,
                pal.line,
            );
            let sys_y = div_y + px(12);
            let sys_sec = i18n::tr("System").to_uppercase();
            surf.draw_text(
                text,
                lo.link_home.x + px(10),
                sys_y + (sec_h + asc10 - desc10) / 2,
                lo.left_pane.w - px(10),
                &sys_sec,
                10.5,
                scale,
                FontRole::UiBold,
                pal.text_dim,
            );
            draw_sidebar_nav_pill(
                surf,
                text,
                lo.link_home,
                i18n::tr("Control Panel Home"),
                None,
                false,
                self.hover == HitTarget::LeftLinkHome,
                scale,
                pal,
            );
        }

        // --- 3. Modern Page Header (Title + Subtitle + App Count & Total Size Pill)
        let (title_txt, hint_txt) = match self.view {
            ViewKind::Programs => (
                i18n::tr("Programs and Features"),
                i18n::tr("Select a program to view details, repair, or uninstall."),
            ),
            ViewKind::Updates => (
                i18n::tr("Installed Updates"),
                i18n::tr("Package upgrades recorded in apt history, newest first (read-only)."),
            ),
        };

        // Summary count & total size pill on the right of header
        let is_en = i18n::current_locale() == "en";
        let summary_pill_text = match self.view {
            ViewKind::Programs => {
                let n = self.filtered_prog_indices.len();
                let total: u64 = self
                    .filtered_prog_indices
                    .iter()
                    .filter_map(|&i| inv.programs[i].shown_size())
                    .sum();
                let cnt_str = if is_en {
                    let noun = if n == 1 { "app" } else { "apps" };
                    format!("{} {noun}", fmt_num(n))
                } else {
                    i18n::format_items_count(i18n::current_locale(), n)
                };
                if total > 0 {
                    format!("{cnt_str}  ·  {}", fmt_size(total))
                } else {
                    cnt_str
                }
            }
            ViewKind::Updates => {
                let n = self.filtered_upd_indices.len();
                if is_en {
                    let noun = if n == 1 { "update" } else { "updates" };
                    format!("{} {noun}", fmt_num(n))
                } else {
                    i18n::format_items_count(i18n::current_locale(), n)
                }
            }
        };
        let pill_w = measure_pill_badge_width(text, &summary_pill_text, true, scale);
        let pill_h = px(26);
        let pill_x = lo.header_area.x + lo.header_area.w - pill_w;
        let pill_y = lo.header_area.y + px(4);
        let mut h_max_x = lo.header_area.x + lo.header_area.w;
        if pill_x > lo.header_area.x + px(180) {
            draw_pill_badge(
                surf,
                text,
                pill_x,
                pill_y,
                pill_h,
                &summary_pill_text,
                pal.info_bg,
                pal.info_fg,
                Some(pal.accent),
                scale,
                pal,
            );
            h_max_x = pill_x - px(12);
        }

        let (asc18, _, _) = text.line_metrics(18.5, scale, FontRole::UiBold);
        let title_elided = text.elide_right(title_txt, (h_max_x - lo.header_area.x).max(40), 18.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            lo.header_area.x,
            lo.header_area.y + px(2) + asc18,
            h_max_x,
            &title_elided,
            18.5,
            scale,
            FontRole::UiBold,
            pal.title_text,
        );
        let hint_elided = text.elide_right(hint_txt, lo.header_area.w.max(40), 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            lo.header_area.x,
            lo.header_area.y + px(34) + asc12,
            lo.header_area.x + lo.header_area.w,
            &hint_elided,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );

        // --- 4. Clear Uninstall / Repair Action Bar
        draw_action_pill(
            surf,
            text,
            icons_mgr,
            lo.cmd_organize,
            i18n::tr("Organize"),
            Some("down"),
            ActionButtonStyle::Secondary,
            true,
            self.hover == HitTarget::CmdOrganize,
            scale,
            pal,
        );

        if lo.cmd_uninstall.w > 0 {
            let enabled = self.selected_program(inv).is_some();
            draw_action_pill(
                surf,
                text,
                icons_mgr,
                lo.cmd_uninstall,
                i18n::tr("Uninstall"),
                None,
                ActionButtonStyle::Danger,
                enabled,
                enabled && self.hover == HitTarget::CmdUninstall,
                scale,
                pal,
            );
        }

        if lo.cmd_repair.w > 0 {
            draw_action_pill(
                surf,
                text,
                icons_mgr,
                lo.cmd_repair,
                i18n::tr("Repair"),
                None,
                ActionButtonStyle::AccentSoft,
                true,
                self.hover == HitTarget::CmdRepair,
                scale,
                pal,
            );
        }

        if lo.cmd_source_clear.w > 0 {
            let fl = format!("{}  ×", self.source_filter.label());
            draw_action_pill(
                surf,
                text,
                icons_mgr,
                lo.cmd_source_clear,
                &fl,
                None,
                ActionButtonStyle::AccentSoft,
                true,
                self.hover == HitTarget::CmdSourceClear,
                scale,
                pal,
            );
        }

        draw_action_pill(
            surf,
            text,
            icons_mgr,
            lo.cmd_view,
            i18n::tr("View"),
            Some("down"),
            ActionButtonStyle::Secondary,
            true,
            self.hover == HitTarget::CmdView,
            scale,
            pal,
        );

        // --- 5. Elevated List Card (Table Header + Generous Rows + Source Pills)
        draw_card(
            surf,
            lo.list_card.x,
            lo.list_card.y,
            lo.list_card.w,
            lo.list_card.h,
            scale,
            &pal.tok,
        );

        // Table Header strip inside top of elevated card
        let th_rad = pal.radius(pal.tok.r_card.saturating_sub(1), lo.table_header.w, lo.table_header.h * 2, scale);
        if th_rad > 0 {
            fill_rounded_rect(
                surf,
                lo.table_header.x,
                lo.table_header.y,
                lo.table_header.w,
                lo.table_header.h,
                th_rad,
                pal.header,
            );
            let half = lo.table_header.h / 2;
            surf.fill_rect(
                lo.table_header.x,
                lo.table_header.y + half,
                lo.table_header.w,
                lo.table_header.h - half,
                pal.header,
            );
        } else {
            surf.fill_rect(
                lo.table_header.x,
                lo.table_header.y,
                lo.table_header.w,
                lo.table_header.h,
                pal.header,
            );
        }
        surf.fill_rect(
            lo.table_header.x,
            lo.table_header.y + lo.table_header.h - b1,
            lo.table_header.w,
            b1,
            pal.header_line,
        );

        let col_names = match self.view {
            ViewKind::Programs => PROG_COLUMNS,
            ViewKind::Updates => UPD_COLUMNS,
        };
        let (sort_col, sort_asc) = match self.view {
            ViewKind::Programs => (self.prog_sort_col, self.prog_sort_asc),
            ViewKind::Updates => (self.upd_sort_col, self.upd_sort_asc),
        };
        let (asc11, desc11, _) = text.line_metrics(11.5, scale, FontRole::UiBold);
        for (idx, &(cidx, r)) in lo.col_rects.iter().enumerate() {
            if self.hover == HitTarget::HeaderCol(cidx) {
                surf.fill_rect(r.x + b1, r.y + b1, (r.w - b1 * 2).max(1), (r.h - b1 * 2).max(1), pal.cmd_hover);
            }
            let lbl = i18n::tr(col_names.get(cidx).copied().unwrap_or(""));
            let sort_reserve = if cidx == sort_col { px(16) } else { 0 };
            let elided = text.elide_right(lbl, (r.w - px(16) - sort_reserve).max(8), 11.5, scale, FontRole::UiBold);
            let tx = r.x + px(10);
            let lw = surf.draw_text(
                text,
                tx,
                r.y + (r.h + asc11 - desc11) / 2,
                r.x + r.w - px(6) - sort_reserve,
                &elided,
                11.5,
                scale,
                FontRole::UiBold,
                if cidx == sort_col { pal.text } else { pal.text_dim },
            );
            if cidx == sort_col {
                let ssz = px(9).max(8);
                let sx = (tx + lw + px(5)).min(r.x + r.w - ssz - px(4));
                icons_mgr.draw_glyph(
                    surf,
                    if sort_asc { "sort_asc" } else { "sort_desc" },
                    sx,
                    r.y + (r.h - ssz) / 2,
                    ssz,
                    pal.accent,
                );
            }
            if idx + 1 < lo.col_rects.len() {
                surf.fill_rect(r.x + r.w - b1, r.y + px(6), b1, (r.h - px(12)).max(1), pal.header_line);
            }
        }

        // --- 6. Table Body & Generous Rows
        let rh = lo.row_h.max(1);
        let first_row = (self.scroll_px / rh).max(0) as usize;
        let max_rows = (lo.table_body.h / rh + 2) as usize;
        let last_row = (first_row + max_rows).min(self.row_count());
        let icon_sz = px(20).max(16) as u32;
        let sel_row = self.selected_row_index(inv);

        for ri in first_row..last_row {
            let ry = lo.table_body.y + (ri as i32) * rh - self.scroll_px;
            if ry + rh <= lo.table_body.y || ry >= lo.table_body.y + lo.table_body.h {
                continue;
            }
            // Clip vertically inside table_body
            let draw_y0 = ry.max(lo.table_body.y);
            let draw_y1 = (ry + rh).min(lo.table_body.y + lo.table_body.h);
            let draw_h = draw_y1 - draw_y0;
            if draw_h <= 0 {
                continue;
            }
            let is_sel = sel_row == Some(ri);
            let is_hov = self.hover == HitTarget::Row(ri);
            let row_bg = if is_sel {
                if self.window_active {
                    pal.row_selected
                } else {
                    pal.row_selected_inactive
                }
            } else if is_hov {
                pal.row_hover
            } else if ri % 2 == 1 {
                pal.row_alt
            } else {
                pal.list_bg
            };

            let pad_row = px(4);
            let pill_r = Rect::new(
                lo.table_body.x + pad_row,
                draw_y0 + px(1),
                (lo.table_body.w - pad_row * 2).max(1),
                (draw_h - px(2)).max(1),
            );
            let rrad = pal.radius(pal.tok.r_input, pill_r.w, pill_r.h, scale);
            if is_sel || is_hov {
                fill_rounded_rect(surf, pill_r.x, pill_r.y, pill_r.w, pill_r.h, rrad, row_bg);
            } else if row_bg != pal.list_bg {
                surf.fill_rect(lo.table_body.x, draw_y0, lo.table_body.w, draw_h, row_bg);
            }
            // A row cut at the top is skipped; a row cut at the bottom is drawn and clipped by the details card below.
            if ry < lo.table_body.y {
                continue;
            }
            if is_sel && self.window_active {
                let bar_w = px(3).max(3);
                let bar_h = (rh - px(12)).max(px(10));
                let bar_rad = if pal.corners.is_sharp() { 0 } else { bar_w / 2 };
                fill_rounded_rect(
                    surf,
                    pill_r.x + px(2),
                    ry + (rh - bar_h) / 2,
                    bar_w,
                    bar_h,
                    bar_rad,
                    pal.accent,
                );
            }

            let row_fg = if is_sel { pal.row_selected_text } else { pal.text };
            let dim_fg = if is_sel { pal.row_selected_text } else { pal.text_dim };
            let r_rect = Rect::new(lo.table_body.x, ry, lo.table_body.w, rh);
            let row_base = baseline_in(r_rect);

            match self.view {
                ViewKind::Programs => {
                    let p = &inv.programs[self.filtered_prog_indices[ri]];
                    let shielded = !p.reasons().is_empty();
                    let gap = p.cpu_gap.is_some();
                    let size_str = p.shown_size().map(fmt_size).unwrap_or_default();
                    let date_str = p.installed.map(fmt_date).unwrap_or_default();
                    for &(cidx, cr) in &lo.col_rects {
                        match cidx {
                            0 => {
                                let ic = icons_mgr
                                    .program_icon(&p.icon, icon_sz, p.system, shielded, gap)
                                    .clone();
                                let ix = cr.x + px(12);
                                let iy = ry + (rh - ic.h as i32) / 2;
                                surf.blit_icon(ix, iy, &ic);
                                let tx = ix + ic.w as i32 + px(8);
                                let max_w = (cr.x + cr.w - px(6) - tx).max(4);
                                let role = if is_sel { FontRole::UiBold } else { FontRole::UiRegular };
                                let el = text.elide_right(&p.name, max_w, 12.5, scale, role);
                                let (a125, d125, _) = text.line_metrics(12.5, scale, role);
                                surf.draw_text(
                                    text,
                                    tx,
                                    ry + (rh + a125 - d125) / 2,
                                    cr.x + cr.w - px(6),
                                    &el,
                                    12.5,
                                    scale,
                                    role,
                                    row_fg,
                                );
                            }
                            3 => {
                                // Right-aligned Size
                                if !size_str.is_empty() {
                                    let sw = text.measure_width(&size_str, 12.0, scale, FontRole::UiRegular);
                                    let tx = (cr.x + cr.w - px(10) - sw).max(cr.x + px(4));
                                    surf.draw_text(
                                        text,
                                        tx,
                                        row_base,
                                        cr.x + cr.w - px(6),
                                        &size_str,
                                        12.0,
                                        scale,
                                        FontRole::UiRegular,
                                        row_fg,
                                    );
                                }
                            }
                            5 => {
                                // Clean semantic Source Badge Pill (APT, Flatpak, Snap, AppImage, etc.)
                                let src = i18n::tr(p.source_short());
                                let (sbg, sfg, sdot) = pal.source_pill_colors(p.kind.as_str());
                                let badge_h = px(22).min((rh - px(6)).max(16));
                                let need_w = measure_pill_badge_width(text, src, sdot.is_some(), scale);
                                let avail_w = (cr.w - px(14)).max(24);
                                if need_w <= avail_w {
                                    draw_pill_badge(
                                        surf,
                                        text,
                                        cr.x + px(8),
                                        ry + (rh - badge_h) / 2,
                                        badge_h,
                                        src,
                                        sbg,
                                        sfg,
                                        sdot,
                                        scale,
                                        pal,
                                    );
                                } else {
                                    let need_no_dot = measure_pill_badge_width(text, src, false, scale);
                                    if need_no_dot <= avail_w {
                                        draw_pill_badge(
                                            surf,
                                            text,
                                            cr.x + px(8),
                                            ry + (rh - badge_h) / 2,
                                            badge_h,
                                            src,
                                            sbg,
                                            sfg,
                                            None,
                                            scale,
                                            pal,
                                        );
                                    } else {
                                        let el = text.elide_right(src, avail_w, 11.0, scale, FontRole::UiBold);
                                        surf.draw_text(
                                            text,
                                            cr.x + px(8),
                                            row_base,
                                            cr.x + cr.w - px(6),
                                            &el,
                                            11.0,
                                            scale,
                                            FontRole::UiBold,
                                            sfg,
                                        );
                                    }
                                }
                            }
                            _ => {
                                let cell = match cidx {
                                    1 => p.publisher.as_str(),
                                    2 => date_str.as_str(),
                                    4 => p.version.as_str(),
                                    _ => "",
                                };
                                if !cell.is_empty() {
                                    let tx = cr.x + px(10);
                                    let max_w = (cr.x + cr.w - px(6) - tx).max(4);
                                    let el = text.elide_right(cell, max_w, 12.0, scale, FontRole::UiRegular);
                                    surf.draw_text(
                                        text,
                                        tx,
                                        row_base,
                                        cr.x + cr.w - px(6),
                                        &el,
                                        12.0,
                                        scale,
                                        FontRole::UiRegular,
                                        dim_fg,
                                    );
                                }
                            }
                        }
                    }
                }
                ViewKind::Updates => {
                    let u = &inv.updates[self.filtered_upd_indices[ri]];
                    let date_str = u.when.map(fmt_date).unwrap_or_default();
                    for &(cidx, cr) in &lo.col_rects {
                        match cidx {
                            0 => {
                                let ic = icons_mgr
                                    .program_icon("", icon_sz, true, false, false)
                                    .clone();
                                let ix = cr.x + px(12);
                                let iy = ry + (rh - ic.h as i32) / 2;
                                surf.blit_icon(ix, iy, &ic);
                                let tx = ix + ic.w as i32 + px(8);
                                let max_w = (cr.x + cr.w - px(6) - tx).max(4);
                                let role = if is_sel { FontRole::UiBold } else { FontRole::UiRegular };
                                let el = text.elide_right(&u.name, max_w, 12.5, scale, role);
                                let (a125, d125, _) = text.line_metrics(12.5, scale, role);
                                surf.draw_text(
                                    text,
                                    tx,
                                    ry + (rh + a125 - d125) / 2,
                                    cr.x + cr.w - px(6),
                                    &el,
                                    12.5,
                                    scale,
                                    role,
                                    row_fg,
                                );
                            }
                            _ => {
                                let cell = match cidx {
                                    1 => u.version.as_str(),
                                    2 => u.previous.as_str(),
                                    3 => date_str.as_str(),
                                    4 => u.installed_by.as_str(),
                                    _ => "",
                                };
                                if !cell.is_empty() {
                                    let tx = cr.x + px(10);
                                    let max_w = (cr.x + cr.w - px(6) - tx).max(4);
                                    let el = text.elide_right(cell, max_w, 12.0, scale, FontRole::UiRegular);
                                    surf.draw_text(
                                        text,
                                        tx,
                                        row_base,
                                        cr.x + cr.w - px(6),
                                        &el,
                                        12.0,
                                        scale,
                                        FontRole::UiRegular,
                                        dim_fg,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        // Empty list: say why instead of showing a blank card.
        if let Some(msg) = self.empty_list_message(inv) {
            let mw = text.measure_width(msg, 12.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                lo.table_body.x + ((lo.table_body.w - mw) / 2).max(px(12)),
                lo.table_body.y + px(26) + asc12,
                lo.table_body.x + lo.table_body.w - px(8),
                msg,
                12.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }

        // Slim rounded scrollbar thumb
        if lo.scroll_track.w > 0 {
            let thumb_col = if self.dragging_scroll.is_some() || self.hover == HitTarget::ScrollThumb {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            let srad = pal.radius(pal.tok.r_pill, lo.scroll_thumb.w, lo.scroll_thumb.h, scale);
            fill_rounded_rect(
                surf,
                lo.scroll_thumb.x,
                lo.scroll_thumb.y,
                lo.scroll_thumb.w,
                lo.scroll_thumb.h,
                srad,
                thumb_col,
            );
        }

        // Re-stroke elevated list card border last so rounded corners stay crisp over scrolled rows
        let list_rad = pal.radius(pal.tok.r_card, lo.list_card.w, lo.list_card.h, scale);
        stroke_rounded_rect(
            surf,
            lo.list_card.x,
            lo.list_card.y,
            lo.list_card.w,
            lo.list_card.h,
            list_rad,
            b1,
            pal.line,
        );

        // --- 7. Bottom Elevated Details Card
        draw_card(
            surf,
            lo.details.x,
            lo.details.y,
            lo.details.w,
            lo.details.h,
            scale,
            &pal.tok,
        );

        let ic48 = px(48).max(32) as u32;
        let det_ix = lo.details.x + px(14);
        let det_iy = lo.details.y + (lo.details.h - ic48 as i32) / 2;
        let det_tx = det_ix + ic48 as i32 + px(12);
        let det_max_x = lo.details.x + lo.details.w - px(14);
        let det_w = (det_max_x - det_tx).max(40);
        let line_step = px(18);
        let (asc13, _, _) = text.line_metrics(13.0, scale, FontRole::UiBold);
        let mut dy = lo.details.y + px(11) + asc13;

        match self.view {
            ViewKind::Updates => {
                let app_ic = icons_mgr.app_icon(ic48).clone();
                surf.blit_icon(det_ix, det_iy, &app_ic);
                surf.draw_text(
                    text,
                    det_tx,
                    dy,
                    det_max_x,
                    i18n::tr("Currently installed updates"),
                    13.0,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                dy += line_step;
                let n = self.filtered_upd_indices.len();
                let cnt = if is_en {
                    format!("{} update{} installed", fmt_num(n), if n == 1 { "" } else { "s" })
                } else {
                    format!(
                        "{}: {}",
                        i18n::tr("Installed Updates"),
                        i18n::format_items_count(i18n::current_locale(), n)
                    )
                };
                surf.draw_text(
                    text,
                    det_tx,
                    dy,
                    det_max_x,
                    &cnt,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
            ViewKind::Programs => {
                if let Some(p) = self.selected_program(inv) {
                    let why = p.reasons();
                    let ic = icons_mgr
                        .program_icon(&p.icon, ic48, p.system, !why.is_empty(), p.cpu_gap.is_some())
                        .clone();
                    surf.blit_icon(det_ix, det_iy, &ic);

                    // Line 1: Bold Name + Source pill + Publisher
                    let src_lbl = i18n::tr(p.source_short());
                    let (sbg, sfg, sdot) = pal.source_pill_colors(p.kind.as_str());
                    let badge_w = measure_pill_badge_width(text, src_lbl, sdot.is_some(), scale);
                    let badge_h = px(20);
                    let name_max = (det_w - badge_w - px(14)).max(60);
                    let title_l1 = if p.publisher.is_empty() {
                        p.name.clone()
                    } else {
                        format!("{}  ·  {}", p.name, p.publisher)
                    };
                    let l1 = text.elide_right(&title_l1, name_max, 13.0, scale, FontRole::UiBold);
                    let nw = surf.draw_text(
                        text,
                        det_tx,
                        dy,
                        det_tx + name_max,
                        &l1,
                        13.0,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    let bx = det_tx + nw + px(10);
                    if bx + badge_w <= det_max_x {
                        draw_pill_badge(
                            surf,
                            text,
                            bx,
                            dy - asc13 + (px(18) - badge_h) / 2,
                            badge_h,
                            src_lbl,
                            sbg,
                            sfg,
                            sdot,
                            scale,
                            pal,
                        );
                    }
                    dy += line_step;

                    // Line 2: facts
                    let line2 = if let Some(ref ov) = self.status_override {
                        ov.clone()
                    } else {
                        let mut facts = Vec::new();
                        if !p.version.is_empty() {
                            let ver_lbl = if is_en {
                                "Product version:".to_string()
                            } else {
                                format!("{}:", i18n::tr("Version"))
                            };
                            facts.push(format!("{ver_lbl} {}", p.version));
                        }
                        if let Some(sz) = p.shown_size().filter(|&s| s > 0) {
                            facts.push(format!("{} {}", i18n::tr("Size:"), fmt_size(sz)));
                        }
                        if let Some(ref also) = p.also {
                            if !also.is_empty() {
                                if is_en {
                                    facts.push(format!(
                                        "with {} other package{}",
                                        also.len(),
                                        if also.len() == 1 { "" } else { "s" }
                                    ));
                                } else {
                                    facts.push(format!(
                                        "+{}",
                                        i18n::format_items_count(i18n::current_locale(), also.len())
                                    ));
                                }
                            }
                        }
                        facts.push(package_fact(p));
                        facts.join("   ·   ")
                    };
                    let l2 = text.elide_right(&line2, det_w, 11.5, scale, FontRole::UiRegular);
                    surf.draw_text(text, det_tx, dy, det_max_x, &l2, 11.5, scale, FontRole::UiRegular, pal.text_dim);
                    dy += line_step;

                    // Line 3: Warning / Protected or Help link or summary
                    let mut warns = Vec::new();
                    if let Some(ref g) = p.cpu_gap {
                        warns.push(g.clone());
                    }
                    if !why.is_empty() {
                        let localized_why: Vec<String> =
                            why.iter().map(|w| i18n::tr_dyn(w).into_owned()).collect();
                        if is_en {
                            warns.push(format!("Protected: {}", localized_why.join("; ")));
                        } else {
                            warns.push(localized_why.join("; "));
                        }
                    }
                    if let Some(ref wov) = self.warn_override {
                        warns.push(wov.clone());
                    }
                    if !warns.is_empty() {
                        let wline = text.elide_right(&warns.join("  ·  "), det_w, 11.5, scale, FontRole::UiBold);
                        surf.draw_text(text, det_tx, dy, det_max_x, &wline, 11.5, scale, FontRole::UiBold, pal.warn);
                    } else if !p.homepage.is_empty() {
                        let help_pref = if is_en {
                            "Help link: ".to_string()
                        } else {
                            format!("{}: ", i18n::tr("Help"))
                        };
                        let pref_w = surf.draw_text(
                            text,
                            det_tx,
                            dy,
                            det_max_x,
                            &help_pref,
                            11.5,
                            scale,
                            FontRole::UiRegular,
                            pal.text_dim,
                        );
                        let url_el = text.elide_right(&p.homepage, (det_w - pref_w).max(20), 11.5, scale, FontRole::UiRegular);
                        let is_url = p.homepage.starts_with("http://") || p.homepage.starts_with("https://");
                        let uw = surf.draw_text(
                            text,
                            det_tx + pref_w,
                            dy,
                            det_max_x,
                            &url_el,
                            11.5,
                            scale,
                            FontRole::UiRegular,
                            if is_url { pal.link } else { pal.text },
                        );
                        if is_url && self.hover == HitTarget::DetailsLink {
                            surf.fill_rect(det_tx + pref_w, dy + px(2), uw, b1, pal.link);
                        }
                    } else if !p.summary.is_empty() {
                        let s3 = text.elide_right(&p.summary, det_w, 11.5, scale, FontRole::UiRegular);
                        surf.draw_text(text, det_tx, dy, det_max_x, &s3, 11.5, scale, FontRole::UiRegular, pal.text_dim);
                    }
                } else {
                    let app_ic = icons_mgr.app_icon(ic48).clone();
                    surf.blit_icon(det_ix, det_iy, &app_ic);
                    let total: u64 = self
                        .filtered_prog_indices
                        .iter()
                        .filter_map(|&i| inv.programs[i].shown_size())
                        .sum();
                    let sz_txt = if total > 0 {
                        fmt_size(total)
                    } else {
                        i18n::tr("0 bytes").to_string()
                    };
                    let line1 = if is_en {
                        format!("Currently installed programs   ·   Total size: {sz_txt}")
                    } else {
                        format!(
                            "{}   ·   {} {sz_txt}",
                            i18n::tr("Installed Programs"),
                            i18n::tr("Total size:")
                        )
                    };
                    surf.draw_text(
                        text,
                        det_tx,
                        dy,
                        det_max_x,
                        &line1,
                        13.0,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    dy += line_step;
                    let n = self.filtered_prog_indices.len();
                    let line2 = self.status_override.clone().unwrap_or_else(|| {
                        if is_en {
                            format!("{} program{} installed", fmt_num(n), if n == 1 { "" } else { "s" })
                        } else {
                            i18n::format_items_count(i18n::current_locale(), n)
                        }
                    });
                    surf.draw_text(
                        text,
                        det_tx,
                        dy,
                        det_max_x,
                        &line2,
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    if let Some(ref wov) = self.warn_override {
                        dy += line_step;
                        surf.draw_text(text, det_tx, dy, det_max_x, wov, 11.5, scale, FontRole::UiRegular, pal.warn);
                    }
                }
            }
        }

        self.dirty = false;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionButtonStyle {
    Secondary,
    AccentSoft,
    Danger,
}

fn measure_pill_badge_width(text: &mut TextEngine, label: &str, has_dot: bool, scale: f32) -> i32 {
    let px = |dp: f32| (dp * scale).round() as i32;
    let pad_x = px(9.0);
    let dot_sz = px(6.0).max(5);
    let dot_gap = px(5.0);
    let tw = text.measure_width(label, 11.0, scale, FontRole::UiBold);
    pad_x * 2 + tw + if has_dot { dot_sz + dot_gap } else { 0 }
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    h: i32,
    label: &str,
    bg: (u8, u8, u8),
    fg: (u8, u8, u8),
    dot: Option<(u8, u8, u8)>,
    scale: f32,
    pal: &Palette,
) -> i32 {
    let px = |dp: f32| (dp * scale).round() as i32;
    let pad_x = px(9.0);
    let dot_sz = px(6.0).max(5);
    let dot_gap = px(5.0);
    let tw = text.measure_width(label, 11.0, scale, FontRole::UiBold);
    let w = pad_x * 2 + tw + if dot.is_some() { dot_sz + dot_gap } else { 0 };
    let rad = pal.radius(pal.tok.r_pill, w, h, scale);
    let bw = px(1.0).max(1);
    fill_rounded_rect(surf, x, y, w, h, rad, bg);
    let bdr = mix_rgb(bg, dot.unwrap_or(fg), 0.28);
    stroke_rounded_rect(surf, x, y, w, h, rad, bw, bdr);

    let mut tx = x + pad_x;
    if let Some(dc) = dot {
        let dot_rad = if pal.corners.is_sharp() { 0 } else { dot_sz / 2 };
        fill_rounded_rect(surf, tx, y + (h - dot_sz) / 2, dot_sz, dot_sz, dot_rad, dc);
        tx += dot_sz + dot_gap;
    }
    let (asc, desc, _) = text.line_metrics(11.0, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        tx,
        y + (h + asc - desc) / 2,
        x + w - px(4.0),
        label,
        11.0,
        scale,
        FontRole::UiBold,
        fg,
    );
    w
}

#[allow(clippy::too_many_arguments)]
fn draw_action_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_mgr: &mut ProgramIcons,
    r: Rect,
    label: &str,
    arrow_glyph: Option<&'static str>,
    style: ActionButtonStyle,
    enabled: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) {
    let px = |dp: f32| (dp * scale).round() as i32;
    let bw = px(1.0).max(1);
    let rad = pal.radius(pal.tok.r_pill, r.w, r.h, scale);
    let role = match style {
        ActionButtonStyle::Danger => FontRole::UiBold,
        ActionButtonStyle::AccentSoft => FontRole::UiBold,
        ActionButtonStyle::Secondary => FontRole::UiRegular,
    };
    let (bg, bdr_opt, fg) = if !enabled {
        (pal.tok.card2, Some(pal.line), pal.disabled_text)
    } else {
        match style {
            ActionButtonStyle::Danger => {
                let bg = if hovered { pal.danger_hover } else { pal.danger };
                (bg, None, nfua_common_rs::theme::contrast_ink(bg))
            }
            ActionButtonStyle::AccentSoft => {
                let bg = if hovered { pal.cmd_hover } else { pal.accent_soft };
                (bg, Some(pal.accent), pal.text)
            }
            ActionButtonStyle::Secondary => {
                let bg = if hovered { pal.cmd_hover } else { pal.tok.card };
                let bdr = if hovered { pal.border } else { pal.line };
                (bg, Some(bdr), pal.text)
            }
        }
    };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if let Some(bdr) = bdr_opt {
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bdr);
    }

    let tw = text.measure_width(label, 12.0, scale, role);
    let gsz = px(14.0);
    let gap = if arrow_glyph.is_some() { px(4.0) } else { 0 };
    let total_w = tw + gap + if arrow_glyph.is_some() { gsz } else { 0 };
    let start_x = r.x + (r.w - total_w) / 2;
    let (asc, desc, _) = text.line_metrics(12.0, scale, role);
    surf.draw_text(
        text,
        start_x,
        r.y + (r.h + asc - desc) / 2,
        r.x + r.w - px(4.0),
        label,
        12.0,
        scale,
        role,
        fg,
    );
    if let Some(g) = arrow_glyph {
        icons_mgr.draw_glyph(
            surf,
            g,
            start_x + tw + gap,
            r.y + (r.h - gsz) / 2,
            gsz,
            if enabled { pal.arrow } else { pal.arrow_dim },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_sidebar_nav_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    label: &str,
    badge_count: Option<usize>,
    active: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) {
    let px = |dp: f32| (dp * scale).round() as i32;
    let rad = pal.radius(pal.tok.r_input, rect.w, rect.h, scale);
    let bw = px(1.0).max(1);
    if active {
        fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, pal.accent_soft);
        let bdr = mix_rgb(pal.line, pal.accent, if pal.light { 0.30 } else { 0.45 });
        stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, bw, bdr);
        let bar_w = px(pal.tok.accent_bar_w as f32).max(3);
        let bar_h = (rect.h - px(12.0)).max(px(10.0));
        let bar_rad = if pal.corners.is_sharp() { 0 } else { bar_w / 2 };
        fill_rounded_rect(
            surf,
            rect.x + px(3.0),
            rect.y + (rect.h - bar_h) / 2,
            bar_w,
            bar_h,
            bar_rad,
            pal.accent,
        );
    } else if hovered {
        fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, pal.cmd_hover);
    }

    let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
    let fg = if active || hovered { pal.text } else { pal.text_dim };

    let mut right_clip = rect.x + rect.w - px(10.0);
    if let Some(cnt) = badge_count {
        let cs = cnt.to_string();
        let tw = text.measure_width(&cs, 10.5, scale, FontRole::UiBold);
        let cw = tw + px(12.0);
        let ch = px(18.0);
        let cx = rect.x + rect.w - cw - px(8.0);
        let cy = rect.y + (rect.h - ch) / 2;
        let bg = if active { pal.accent } else { pal.tok.card2 };
        let cfg = if active { pal.accent_ink } else { pal.text_dim };
        let brad = pal.radius(pal.tok.r_pill, cw, ch, scale);
        fill_rounded_rect(surf, cx, cy, cw, ch, brad, bg);
        let (asc, _, _) = text.line_metrics(10.5, scale, FontRole::UiBold);
        let cap_h = (asc as f32 * 0.72).round() as i32;
        surf.draw_text(
            text,
            cx + (cw - tw) / 2,
            cy + (ch + cap_h) / 2,
            cx + cw,
            &cs,
            10.5,
            scale,
            FontRole::UiBold,
            cfg,
        );
        right_clip = cx - px(6.0);
    }

    let (asc, desc, _) = text.line_metrics(12.5, scale, role);
    let el = text.elide_right(label, (right_clip - (rect.x + px(14.0))).max(20), 12.5, scale, role);
    surf.draw_text(
        text,
        rect.x + px(14.0),
        rect.y + (rect.h + asc - desc) / 2,
        right_clip,
        &el,
        12.5,
        scale,
        role,
        fg,
    );
}

/// Ctrl+Backspace: drop trailing spaces, then the last word.
fn pop_word(s: &mut String) {
    while s.ends_with(char::is_whitespace) {
        s.pop();
    }
    while s.chars().last().is_some_and(|c| !c.is_whitespace()) {
        s.pop();
    }
}

/// Natural ("logical") comparison: runs of digits compare by value, the rest case-insensitively.
/// `9.0` sorts before `10.0`, `157.0.8103` after `18.19841`, like the file manager's name order.
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = ai.peek().copied().filter(char::is_ascii_digit) {
                    na.push(c);
                    ai.next();
                }
                let mut nb = String::new();
                while let Some(c) = bi.peek().copied().filter(char::is_ascii_digit) {
                    nb.push(c);
                    bi.next();
                }
                let ta = na.trim_start_matches('0');
                let tb = nb.trim_start_matches('0');
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(x), Some(y)) => {
                let ord = x.to_lowercase().cmp(y.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

/// Largest scroll offset for `rows` rows of `row_h` in a body `body_h` tall, rounded up to a whole
/// row so the last row can be scrolled fully into view.
pub fn max_scroll_for(rows: usize, row_h: i32, body_h: i32) -> i32 {
    let rh = row_h.max(1);
    let over = rows as i32 * rh - body_h;
    if over <= 0 {
        0
    } else {
        (over + rh - 1) / rh * rh
    }
}

/// Details-bar fact naming the package(s): "Package: xterm", "System component: package libfoo".
pub fn package_fact(p: &Program) -> String {
    let raw_what = p.kind_label();
    let is_en = i18n::current_locale() == "en";
    let mut what = i18n::tr_dyn(&raw_what).into_owned();
    if p.kind == "deb" && !p.packages.is_empty() {
        let names = p.packages.join(", ");
        if raw_what == "Package" {
            if is_en {
                let plural = if p.packages.len() == 1 { "" } else { "s" };
                what = format!("Package{plural}: {names}");
            } else {
                what = format!("{}: {names}", i18n::tr("Package"));
            }
        } else if is_en {
            what.push_str(&format!(": package {names}"));
        } else {
            what.push_str(&format!(": {}: {names}", i18n::tr("Package").to_lowercase()));
        }
    }
    what
}

#[cfg(test)]
mod qa_regression_tests {
    use super::*;
    use crate::inventory::Inventory;
    use std::cmp::Ordering;

    fn inv_with(names: &[(&str, &str)]) -> Inventory {
        let mut inv = Inventory::new();
        for (i, (name, ver)) in names.iter().enumerate() {
            let mut p = Program::new(format!("deb:p{i}"), "deb", *name);
            p.version = ver.to_string();
            p.packages = vec![format!("p{i}")];
            inv.add(p);
        }
        inv
    }

    fn ui_for(inv: &Inventory, body_rows: i32) -> AppUi {
        let mut ui = AppUi::new(false, false, 30, false);
        ui.layout.row_h = 42;
        ui.layout.table_body = Rect::new(0, 0, 800, 42 * body_rows + 20);
        ui.rebuild_filtered(inv);
        ui
    }

    fn shown_names(ui: &AppUi, inv: &Inventory) -> Vec<String> {
        ui.filtered_prog_indices.iter().map(|&i| inv.programs[i].name.clone()).collect()
    }

    #[test]
    fn version_column_sorts_numerically_not_as_text() {
        assert_eq!(natural_cmp("9.0", "10.0"), Ordering::Less);
        assert_eq!(natural_cmp("18.19841.1", "157.0.8103.78-1"), Ordering::Less);
        assert_eq!(natural_cmp("1.2.10", "1.2.9"), Ordering::Greater);
        assert_eq!(natural_cmp("2.0", "2.0"), Ordering::Equal);
        assert_eq!(natural_cmp("", "0.1"), Ordering::Less);
        assert_eq!(natural_cmp("App 007", "app 7"), natural_cmp("App 007", "app 7")); // total, no panic
        let inv = inv_with(&[("A", "157.0.8103.78-1"), ("B", "18.19841.1"), ("C", "9.1"), ("D", "")]);
        let mut ui = ui_for(&inv, 10);
        ui.prog_sort_col = 4;
        ui.prog_sort_asc = true;
        ui.rebuild_filtered(&inv);
        assert_eq!(shown_names(&ui, &inv), ["D", "C", "B", "A"]);
    }

    #[test]
    fn scrolling_is_row_snapped_and_last_row_reachable() {
        // 30 rows of 42 px in a body of 10 rows + 20 px.
        assert_eq!(max_scroll_for(30, 42, 42 * 10 + 20), 20 * 42);
        assert_eq!(max_scroll_for(5, 42, 42 * 10), 0);
        let names: Vec<(String, String)> = (0..30).map(|i| (format!("Prog {i:02}"), String::new())).collect();
        let refs: Vec<(&str, &str)> = names.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let inv = inv_with(&refs);
        let mut ui = ui_for(&inv, 10);
        // Scrollbar drag lands between rows: snapped to a whole row.
        for raw in [1, 20, 22, 63, 400, 841, 5000] {
            ui.scroll_px = raw;
            ui.clamp_scroll();
            assert_eq!(ui.scroll_px % 42, 0, "raw {raw} -> {}", ui.scroll_px);
            assert!(ui.scroll_px <= ui.max_scroll_px());
        }
        // End: the last row is fully visible and the offset is still whole rows.
        ui.select_row(29, &inv);
        assert_eq!(ui.scroll_px % 42, 0);
        let bottom = 30 * 42 - ui.scroll_px;
        assert!(bottom <= ui.layout.table_body.h, "last row cut: {bottom}");
        // Top row hit-test matches the row drawn at the top edge.
        ui.layout.table_header = Rect::new(0, -50, 0, 0);
        assert_eq!(ui.hit_test(5, 1, 2.0), HitTarget::Row((ui.scroll_px / 42) as usize));
    }

    #[test]
    fn type_ahead_with_cyrillic_letters_does_not_panic() {
        let inv = inv_with(&[("Яблуко", ""), ("Ялинка", ""), ("Їжак", ""), ("Zeta", "")]);
        let mut ui = ui_for(&inv, 10);
        // Same letter twice cycles (this sliced a 2-byte letter at byte 1 and panicked).
        ui.handle_type_ahead('я', &inv);
        ui.handle_type_ahead('я', &inv);
        assert!(ui.selected_key.is_some());
        // Upper-case Cyrillic input matches lower-cased names.
        ui.type_ahead_at = None;
        ui.handle_type_ahead('Ї', &inv);
        assert_eq!(ui.selected_program(&inv).map(|p| p.name.as_str()), Some("Їжак"));
    }

    #[test]
    fn ctrl_a_in_search_replaces_text_on_next_key() {
        let inv = inv_with(&[("Google Chrome", ""), ("Htop", "")]);
        let mut ui = ui_for(&inv, 10);
        ui.set_focus(FocusArea::Search);
        for ch in "chrome".chars() {
            ui.search_type(ch, &inv);
        }
        assert_eq!(ui.row_count(), 1);
        ui.search_select_all();
        assert!(ui.search_all_selected);
        for ch in "htop".chars() {
            ui.search_type(ch, &inv);
        }
        assert_eq!(ui.search_text, "htop");
        assert_eq!(shown_names(&ui, &inv), ["Htop"]);
        // Ctrl+A then Backspace clears everything.
        ui.search_select_all();
        ui.search_backspace(false, &inv);
        assert_eq!(ui.search_text, "");
        assert_eq!(ui.row_count(), 2);
        // Ctrl+A on an empty box selects nothing; leaving the box drops the selection.
        ui.search_select_all();
        assert!(!ui.search_all_selected);
        ui.search_type('g', &inv);
        ui.search_select_all();
        ui.set_focus(FocusArea::List);
        assert!(!ui.search_all_selected);
        // Ctrl+Backspace removes the last word.
        ui.search_text = "google chr".into();
        ui.search_backspace(true, &inv);
        assert_eq!(ui.search_text, "google ");
    }

    #[test]
    fn typing_into_address_bar_replaces_the_path() {
        let inv = inv_with(&[("A", "")]);
        let mut ui = ui_for(&inv, 10);
        ui.start_address_edit();
        assert!(ui.address_all_selected);
        for ch in "appwiz.cpl".chars() {
            ui.address_type(ch);
        }
        assert_eq!(ui.address_text, "appwiz.cpl");
        assert_eq!(ui.resolve_address(&ui.address_text), Some("programs"));
        ui.start_address_edit();
        ui.address_backspace(false);
        assert_eq!(ui.address_text, "");
    }

    #[test]
    fn empty_search_says_no_items_match() {
        let _guard = crate::test_locale_guard("en");
        let inv = inv_with(&[("Htop", "")]);
        let mut ui = ui_for(&inv, 10);
        assert_eq!(ui.empty_list_message(&inv), None);
        ui.search_text = "zzz".into();
        ui.rebuild_filtered(&inv);
        assert_eq!(ui.empty_list_message(&inv), Some("No items match your search."));
        ui.search_text.clear();
        ui.source_filter = SourceFilter::Snap;
        ui.rebuild_filtered(&inv);
        assert!(ui.empty_list_message(&inv).is_some());
    }

    #[test]
    fn details_package_fact_has_no_doubled_word() {
        let _guard = crate::test_locale_guard("en");
        let inv = inv_with(&[("xterm", "")]);
        assert_eq!(package_fact(&inv.programs[0]), "Package: p0");
        let mut p = inv.programs[0].clone();
        p.packages.push("p9".into());
        assert_eq!(package_fact(&p), "Packages: p0, p9");
        p.system = true;
        assert_eq!(package_fact(&p), "System component: package p0, p9");
    }

    #[test]
    fn modern_render_supports_dark_light_and_corner_styles() {
        use crate::theme::CornerStyle;
        use nfua_common_rs::theme::ThemeMode;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons_mgr = ProgramIcons::new();
        let mut inv = Inventory::new();
        for (i, (kind, name)) in [
            ("deb", "Notes App"),
            ("flatpak", "Vector Studio"),
            ("snap", "Chat Client"),
            ("appimage", "Image Tool"),
        ]
        .iter()
        .enumerate()
        {
            let mut p = Program::new(format!("{kind}:p{i}"), *kind, *name);
            p.version = "1.2.3".into();
            p.publisher = "Example".into();
            p.size = Some(4_200_000);
            inv.add(p);
        }
        let ctx = EnvCtx {
            root: String::new(),
            bin: String::new(),
            home: "/tmp/nonexistent".into(),
            shell_dir: "/tmp/nonexistent/shell".into(),
            xdg_config_home: "/tmp/nonexistent/.config".into(),
            xdg_data_home: "/tmp/nonexistent/.local/share".into(),
        };
        let mut ui = AppUi::new(false, false, 10, true);
        ui.rebuild_filtered(&inv);
        ui.select_row(0, &inv);
        let mut surf = ShmSurface::new_offscreen(1040, 660);
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            for corner in [CornerStyle::Rounded, CornerStyle::Sharp] {
                let pal = Palette::for_mode_corners(mode, "#0078d7", corner);
                ui.render(&mut surf, &mut text, &mut icons_mgr, &pal, 1.0, &ctx, &inv);
                assert!(ui.layout.list_card.w > 0 && ui.layout.list_card.h > 0);
                assert!(ui.layout.row_h >= 30);
                assert!(ui.layout.col_rects.iter().any(|(c, _)| *c == 5));
            }
        }
    }

    #[test]
    fn columns_never_overflow_table_or_scrollbar_across_scales_and_widths() {
        let mut inv = Inventory::new();
        for i in 0..40 {
            let mut p = Program::new("dpkg", format!("pkg-{i:02}"), format!("Program {i:02}"));
            p.version = "1.2.3-4ubuntu1".into();
            p.publisher = "Example Publisher".into();
            inv.add(p);
            inv.updates.push(crate::inventory::UpdateRow {
                name: format!("very-long-package-name-for-update-{i:02}"),
                version: "2.4.0-1".into(),
                previous: "2.3.9-1".into(),
                when: None,
                installed_by: "apt-get".into(),
            });
        }
        let mut text = TextEngine::new(None).unwrap();
        let ctx = EnvCtx {
            root: String::new(),
            bin: String::new(),
            home: "/tmp/nonexistent".into(),
            shell_dir: "/tmp/nonexistent/shell".into(),
            xdg_config_home: "/tmp/nonexistent/.config".into(),
            xdg_data_home: "/tmp/nonexistent/.local/share".into(),
        };
        let mut ui = AppUi::new(false, false, 10, true);
        for view in [ViewKind::Programs, ViewKind::Updates] {
            ui.set_view(view, false, &inv);
            for scale in [1.0_f32, 1.25, 1.5, 2.0] {
                for lpx_w in [900, 1120, 1600] {
                    let win_w = (lpx_w as f32 * scale).round() as i32;
                    let win_h = (680.0 * scale).round() as i32;
                    ui.compute_layout(win_w, win_h, scale, &mut text, &ctx, &inv);
                    let sum_w: i32 = ui.layout.col_rects.iter().map(|(_, r)| r.w).sum();
                    assert_eq!(
                        sum_w, ui.layout.table_body.w,
                        "view={view:?} scale={scale} lpx_w={lpx_w}: col sum {sum_w} != table_body.w {}",
                        ui.layout.table_body.w
                    );
                    let body_right = ui.layout.table_body.x + ui.layout.table_body.w;
                    for (cidx, cr) in &ui.layout.col_rects {
                        assert!(
                            cr.x + cr.w <= body_right,
                            "col {cidx} right {} > body_right {body_right} (scale={scale}, lpx_w={lpx_w})",
                            cr.x + cr.w
                        );
                        if ui.layout.scroll_track.w > 0 {
                            assert!(
                                cr.x + cr.w <= ui.layout.scroll_track.x,
                                "col {cidx} overlaps scrollbar at {}",
                                ui.layout.scroll_track.x
                            );
                        }
                    }
                }
            }
        }
    }
}
