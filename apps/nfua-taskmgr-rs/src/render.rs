//! Pixel-accurate 1:1 200% HiDPI renderer for `nfua-taskmgr-rs` matching C++/Qt6 `nfua-taskmgr`.
//!
//! Uses `FontRole::UiRegular` / `FontRole::UiBold` everywhere (zero dotted-zero monospace!),
//! exact Dark & Light palettes + 7-step heat-map from `theme_tm.rs`, antialiased `tiny-skia`
//! performance curves, draggable 17px scrollbars, and returns complete hit-test regions for
//! every interactive button, tab, menu, header, row, chevron, sidebar card, and scrollbar!

use std::collections::{HashMap, HashSet};

use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::modern_ui::mix_rgb;
use nfua_ui::widgets::{self, ButtonKind, WidgetState};
use nfua_common_rs::text::{FontRole, TextEngine};
use tiny_skia::{Color, Paint, PathBuilder, Pixmap, Stroke, Transform};

use crate::memtools::{self, FreeRamState, Str};
use crate::nvml::{GPU_HAS_CLOCK_GFX, GPU_HAS_CLOCK_MEM, GPU_HAS_ENGINES, GPU_HAS_FAN, GPU_HAS_PCIE, GPU_HAS_POWER, GPU_HAS_POWER_LIMIT, GPU_HAS_SHARED, GPU_HAS_TEMP, GPU_HAS_VRAM};
use crate::proc_tree::{self, FlattenedTreeRow, ProcTree};
use crate::telemetry::{
    fmt_bytes, fmt_epoch_local, fmt_hms, fmt_net_col, fmt_net_peak, fmt_net_rate, fmt_power_label,
    snap_net_peak_kbps,
    fmt_rate_bytes, fmt_total_bytes, fmt_uptime, nice_max, power_heat, CpuKind, ProcEntry,
    ProcGroup, ProcSection, Telemetry,
};
use crate::theme_tm::{
    ColumnWidths, Rgb, TableKind, TaskMgrConfig, TmPalette, COL_MAX_LOGICAL, COL_MIN_LOGICAL,
};

pub const PT_TO_PX: f32 = 96.0 / 72.0; // Exact Qt6 9pt @ 192 DPI = 24px Arial (uniform 2px hard-pixel stems!)
pub const PT_BIG: f32 = 15.0; // Exact C++ `theme.cpp:255` `@ptBig = g_pt + 6 = 15pt` uniform across ALL Perf pages!
pub const SEARCH_MAX_CHARS: usize = 48;

pub fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

/// Nearest character boundary for pointer offset `rel_x` given cumulative pixel widths
/// `cum_widths` (`cum_widths[0] == 0`, `cum_widths[k] == width of first k chars`).
pub fn nearest_char_boundary(rel_x: i32, cum_widths: &[i32]) -> usize {
    if cum_widths.len() <= 1 || rel_x <= cum_widths[0] {
        return 0;
    }
    for i in 1..cum_widths.len() {
        let mid = (cum_widths[i - 1] + cum_widths[i]) / 2;
        if rel_x < mid {
            return i - 1;
        }
    }
    cum_widths.len() - 1
}

/// Map pointer x coordinate inside the search box to the nearest character boundary index.
pub fn hit_search_char_index(ui: &UiState, text: &mut TextEngine, mx: i32, scale: f32) -> usize {
    let char_len = ui.search_char_len();
    if char_len == 0 {
        return 0;
    }
    let view_start = ui.search_view_start.min(char_len);
    let rel_x = mx - ui.search_text_x;
    if rel_x <= 0 {
        return view_start;
    }
    let vis_byte = char_to_byte_idx(&ui.search_text, view_start);
    let vis = &ui.search_text[vis_byte..];
    let vis_chars = char_len - view_start;
    let mut cum_widths = Vec::with_capacity(vis_chars + 1);
    cum_widths.push(0);
    for (i, _) in vis.char_indices().skip(1) {
        cum_widths.push(text.measure_width(&vis[..i], 9.0, scale * PT_TO_PX, FontRole::UiRegular));
    }
    cum_widths.push(text.measure_width(vis, 9.0, scale * PT_TO_PX, FontRole::UiRegular));
    (view_start + nearest_char_boundary(rel_x, &cum_widths)).min(char_len)
}

pub const TAB_NAMES: [&str; 7] = [
    "Processes",
    "Performance",
    "App history",
    "Startup",
    "Users",
    "Details",
    "Services",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainTab {
    Processes = 0,
    Performance = 1,
    AppHistory = 2,
    Startup = 3,
    Users = 4,
    Details = 5,
    Services = 6,
}

impl MainTab {
    pub fn from_name(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "performance" | "perf" => Self::Performance,
            "history" | "apphistory" | "app_history" => Self::AppHistory,
            "startup" => Self::Startup,
            "users" => Self::Users,
            "details" => Self::Details,
            "services" => Self::Services,
            _ => Self::Processes,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Self::Processes => "processes",
            Self::Performance => "performance",
            Self::AppHistory => "history",
            Self::Startup => "startup",
            Self::Users => "users",
            Self::Details => "details",
            Self::Services => "services",
        }
    }
    pub fn has_filter(self) -> bool {
        matches!(self, Self::Processes | Self::Startup | Self::Details | Self::Services)
    }
    pub fn table_kind(self) -> Option<TableKind> {
        match self {
            Self::Processes => Some(TableKind::Processes),
            Self::Performance => None,
            Self::AppHistory => Some(TableKind::AppHistory),
            Self::Startup => Some(TableKind::Startup),
            Self::Users => Some(TableKind::Users),
            Self::Details => Some(TableKind::Details),
            Self::Services => Some(TableKind::Services),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PerfItem {
    Cpu,
    Memory,
    Disk(usize),
    Net(usize),
    Gpu(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortCol {
    Name,
    Status,
    Cpu,
    Memory,
    Disk,
    Network,
    Gpu,
    Pid,
    User,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    Menu(usize),          // 0=File, 1=Options, 2=View
    Tab(MainTab),
    TabScrollLeft,
    TabScrollRight,
    SearchBox,
    SearchClear,
    SortCol(SortCol),
    AppHistSort(usize),   // 0=Name, 1=CPU time, 2=Network, 3=GPU time, 4=Last used
    ColHeader { tab: TableKind, col: usize },
    ColDivider { tab: TableKind, col: usize },
    AppHistRow { key: String, name: String },
    SectionToggle(ProcSection),
    GroupChevron(String),
    ProcTreeChevron(u32),
    ProcRow { key: String, pid: u32 },
    DetailRow { pid: u32 },
    StartupRow(usize),
    ServiceRow(usize),
    UserChevron(u32),
    UserGroupChevron(String),
    UserRow(u32),
    UserGroupRow { uid: u32, key: String, pid: u32 },
    UserProcRow { pid: u32 },
    FewerRow(u32),
    PerfSidebar { item: PerfItem, id: String, idx: usize },
    PerfSidebarBg,
    PerfSidebarScroll,
    PerfSideDivider,
    PerfGraphArea,
    GpuSlotCaption(usize),
    GpuSlotGraph(usize),
    ToggleFewer,
    FooterAction,         // End task / Enable / Disable
    FooterResmon,
    FooterServices,
    FooterSpanPill,
    FooterSpeedPill,
    ClearAppHistory,
    /// Memory page: "Free RAM".
    MemFreeRam,
    /// Memory page: "Trim Idle Apps...".
    MemTrimApps,
    ScrollbarTrack,
    HScrollbarTrack,
}

#[derive(Debug, Clone)]
pub struct HitRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub target: HitTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectableRow {
    ProcGroup { key: String, pid: u32, expandable: bool },
    ProcChild {
        pid: u32,
        group_key: String,
        parent_pid: Option<u32>,
        has_children: bool,
    },
    Detail { pid: u32 },
    Startup(usize),
    Service(usize),
    AppHist(String),
    User(u32),
    UserGroup { uid: u32, key: String, pid: u32 },
    UserProc { pid: u32 },
    Fewer(u32),
}

impl SelectableRow {
    pub fn pid(&self) -> Option<u32> {
        match self {
            Self::ProcGroup { pid, .. }
            | Self::ProcChild { pid, .. }
            | Self::Detail { pid }
            | Self::UserGroup { pid, .. }
            | Self::UserProc { pid }
            | Self::Fewer(pid) => (*pid > 0).then_some(*pid),
            Self::Startup(_) | Self::Service(_) | Self::AppHist(_) | Self::User(_) => None,
        }
    }
}

pub struct UiState {
    pub tab: MainTab,
    pub tab_scroll: usize,
    pub fewer: bool,
    /// `0` = normal, `1` = Sidebar Summary view, `2` = Graph summary view (graph-only mode)
    pub summary_mode: u8,
    pub show_side_graphs: bool,
    pub perf_sel: PerfItem,
    pub active_top_menu: Option<usize>,
    pub sort_col: SortCol,
    pub sort_asc: bool,
    pub app_hist_sort: usize,
    pub app_hist_asc: bool,
    pub search_text: String,
    pub search_focused: bool,
    pub search_cursor: usize,
    pub search_sel_anchor: Option<usize>,
    pub search_dragging: bool,
    pub search_text_x: i32,
    pub search_text_max_x: i32,
    pub search_view_start: usize,
    pub apps_expanded: bool,
    pub bg_expanded: bool,
    pub sys_expanded: bool,
    pub expanded_groups: HashSet<String>,
    /// PIDs of sub-parent processes folded inside expanded groups.
    pub collapsed_pids: HashSet<u32>,
    pub expanded_users: HashSet<u32>,
    pub users_auto_expanded: bool,
    pub expanded_user_groups: HashSet<String>,
    pub selected_proc_key: Option<String>,
    pub selected_pid: Option<u32>,
    pub selected_startup: Option<usize>,
    pub selected_service: Option<usize>,
    pub selected_user_uid: Option<u32>,
    pub selected_user_group: Option<String>,
    pub selected_app_hist: Option<String>,
    pub scroll_row: usize,
    pub perf_side_scroll: usize,
    pub hover_xy: (i32, i32),
    pub last_hover_target: Option<HitTarget>,
    pub dragging_scroll: bool,
    /// Pointer offset inside the thumb when a vertical thumb drag started.
    pub scroll_grab_off: i32,
    pub scroll_track_y: i32,
    pub scroll_track_h: i32,
    pub last_total_rows: usize,
    pub last_vis_rows: usize,
    pub last_vscroll: Option<VScrollbar>,
    pub perf_card_ids: Vec<String>,
    pub perf_side_y: i32,
    pub perf_card_h: i32,
    pub perf_total_cards: usize,
    pub perf_vis_cards: usize,
    pub drag_side_insert: Option<usize>,
    pub drag_gpu_slot: Option<usize>,
    pub drag_gpu_target: Option<usize>,
    pub col_widths: ColumnWidths,
    pub h_scroll: i32,
    pub last_table_total_w_log: i32,
    pub last_table_view_w_log: i32,
    pub dragging_hscroll: bool,
    /// Pointer offset inside the thumb when a horizontal thumb drag started.
    pub hscroll_grab_off: i32,
    pub hscroll_track_x: i32,
    pub hscroll_track_w: i32,
    pub active_col_drag: Option<(TableKind, usize)>,
    pub hover_col_divider: Option<(TableKind, usize)>,
    pub perf_side_w_log: Option<i32>,
    pub last_perf_side_w_px: i32,
    pub hover_perf_divider: bool,
    pub active_perf_div_drag: bool,
    pub dragging_perf_scroll: bool,
    pub perf_scroll_grab_off: i32,
    pub perf_scroll_track_y: i32,
    pub perf_scroll_track_h: i32,
    pub perf_scroll_thumb_y: i32,
    pub perf_scroll_thumb_h: i32,
    pub show_kernel_threads: bool,
    pub details_hidden_cols: HashSet<usize>,
    /// Ordered table rows from the last render (`None` = non-selectable spacer/section header)
    /// so `Up`/`Down` arrows step row selection and auto-scroll into view cleanly.
    pub rendered_rows: Vec<Option<SelectableRow>>,
    /// Memory page "Free RAM" button and its last result.
    pub free_ram: FreeRamState,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            tab: MainTab::Processes,
            tab_scroll: 0,
            fewer: false,
            summary_mode: 0,
            show_side_graphs: true,
            perf_sel: PerfItem::Cpu,
            active_top_menu: None,
            sort_col: SortCol::Name,
            sort_asc: true,
            app_hist_sort: 1, // CPU time descending (matches C++!)
            app_hist_asc: false,
            search_text: String::new(),
            search_focused: false,
            search_cursor: 0,
            search_sel_anchor: None,
            search_dragging: false,
            search_text_x: 0,
            search_text_max_x: 0,
            search_view_start: 0,
            apps_expanded: true,
            bg_expanded: true,
            sys_expanded: true,
            expanded_groups: HashSet::new(),
            collapsed_pids: HashSet::new(),
            expanded_users: HashSet::new(),
            users_auto_expanded: false,
            expanded_user_groups: HashSet::new(),
            selected_proc_key: None,
            selected_pid: None,
            selected_startup: None,
            selected_service: None,
            selected_user_uid: None,
            selected_user_group: None,
            selected_app_hist: None,
            scroll_row: 0,
            perf_side_scroll: 0,
            hover_xy: (-1, -1),
            last_hover_target: None,
            dragging_scroll: false,
            scroll_grab_off: 0,
            scroll_track_y: 0,
            scroll_track_h: 1,
            last_total_rows: 0,
            last_vis_rows: 1,
            last_vscroll: None,
            perf_card_ids: Vec::new(),
            perf_side_y: 0,
            perf_card_h: 124,
            perf_total_cards: 0,
            perf_vis_cards: 1,
            drag_side_insert: None,
            drag_gpu_slot: None,
            drag_gpu_target: None,
            col_widths: ColumnWidths::default(),
            h_scroll: 0,
            last_table_total_w_log: 0,
            last_table_view_w_log: 1043,
            dragging_hscroll: false,
            hscroll_grab_off: 0,
            hscroll_track_x: 0,
            hscroll_track_w: 1,
            active_col_drag: None,
            hover_col_divider: None,
            perf_side_w_log: None,
            last_perf_side_w_px: 250,
            hover_perf_divider: false,
            active_perf_div_drag: false,
            dragging_perf_scroll: false,
            perf_scroll_grab_off: 0,
            perf_scroll_track_y: 0,
            perf_scroll_track_h: 1,
            perf_scroll_thumb_y: 0,
            perf_scroll_thumb_h: 22,
            show_kernel_threads: false,
            details_hidden_cols: HashSet::new(),
            rendered_rows: Vec::new(),
            free_ram: FreeRamState::default(),
        }
    }
}

impl UiState {
    pub fn search_char_len(&self) -> usize {
        self.search_text.chars().count()
    }

    pub fn search_sel_range(&self) -> Option<(usize, usize)> {
        let len = self.search_char_len();
        let a = self.search_sel_anchor?.min(len);
        let c = self.search_cursor.min(len);
        if a == c {
            None
        } else if a < c {
            Some((a, c))
        } else {
            Some((c, a))
        }
    }

    pub fn search_selected_text(&self) -> Option<String> {
        let (lo, hi) = self.search_sel_range()?;
        let b0 = char_to_byte_idx(&self.search_text, lo);
        let b1 = char_to_byte_idx(&self.search_text, hi);
        Some(self.search_text[b0..b1].to_string())
    }

    pub fn search_clear(&mut self) {
        self.search_text.clear();
        self.search_cursor = 0;
        self.search_sel_anchor = None;
        self.search_dragging = false;
        self.search_view_start = 0;
    }

    pub fn search_delete_selection(&mut self) -> bool {
        let Some((lo, hi)) = self.search_sel_range() else {
            return false;
        };
        let b0 = char_to_byte_idx(&self.search_text, lo);
        let b1 = char_to_byte_idx(&self.search_text, hi);
        self.search_text.drain(b0..b1);
        self.search_cursor = lo;
        self.search_sel_anchor = None;
        self.search_view_start = self.search_view_start.min(lo);
        true
    }

    pub fn search_insert_char(&mut self, ch: char) -> bool {
        if ch.is_control() {
            return false;
        }
        self.search_delete_selection();
        let len = self.search_char_len();
        if len >= SEARCH_MAX_CHARS {
            return false;
        }
        let pos = self.search_cursor.min(len);
        let byte = char_to_byte_idx(&self.search_text, pos);
        self.search_text.insert(byte, ch);
        self.search_cursor = pos + 1;
        self.search_sel_anchor = None;
        true
    }

    pub fn search_insert_str(&mut self, s: &str) -> bool {
        let cleaned: String = s.chars().filter(|c| !c.is_control()).collect();
        if cleaned.is_empty() {
            return false;
        }
        let deleted = self.search_delete_selection();
        let len = self.search_char_len();
        let avail = SEARCH_MAX_CHARS.saturating_sub(len);
        if avail == 0 {
            return deleted;
        }
        let to_insert: String = cleaned.chars().take(avail).collect();
        let added = to_insert.chars().count();
        if added == 0 {
            return deleted;
        }
        let pos = self.search_cursor.min(len);
        let byte = char_to_byte_idx(&self.search_text, pos);
        self.search_text.insert_str(byte, &to_insert);
        self.search_cursor = pos + added;
        self.search_sel_anchor = None;
        true
    }

    pub fn search_backspace(&mut self) -> bool {
        if self.search_delete_selection() {
            return true;
        }
        let pos = self.search_cursor.min(self.search_char_len());
        if pos == 0 {
            return false;
        }
        let b0 = char_to_byte_idx(&self.search_text, pos - 1);
        let b1 = char_to_byte_idx(&self.search_text, pos);
        self.search_text.drain(b0..b1);
        self.search_cursor = pos - 1;
        self.search_sel_anchor = None;
        self.search_view_start = self.search_view_start.min(self.search_cursor);
        true
    }

    pub fn search_delete_forward(&mut self) -> bool {
        if self.search_delete_selection() {
            return true;
        }
        let len = self.search_char_len();
        let pos = self.search_cursor.min(len);
        if pos >= len {
            return false;
        }
        let b0 = char_to_byte_idx(&self.search_text, pos);
        let b1 = char_to_byte_idx(&self.search_text, pos + 1);
        self.search_text.drain(b0..b1);
        self.search_cursor = pos;
        self.search_sel_anchor = None;
        true
    }

    pub fn search_move_left(&mut self, extend: bool) {
        let len = self.search_char_len();
        let pos = self.search_cursor.min(len);
        if extend {
            if self.search_sel_anchor.is_none() {
                self.search_sel_anchor = Some(pos);
            }
            self.search_cursor = pos.saturating_sub(1);
            if self.search_sel_anchor == Some(self.search_cursor) {
                self.search_sel_anchor = None;
            }
        } else if let Some((lo, _)) = self.search_sel_range() {
            self.search_cursor = lo;
            self.search_sel_anchor = None;
        } else {
            self.search_cursor = pos.saturating_sub(1);
            self.search_sel_anchor = None;
        }
    }

    pub fn search_move_right(&mut self, extend: bool) {
        let len = self.search_char_len();
        let pos = self.search_cursor.min(len);
        if extend {
            if self.search_sel_anchor.is_none() {
                self.search_sel_anchor = Some(pos);
            }
            self.search_cursor = (pos + 1).min(len);
            if self.search_sel_anchor == Some(self.search_cursor) {
                self.search_sel_anchor = None;
            }
        } else if let Some((_, hi)) = self.search_sel_range() {
            self.search_cursor = hi;
            self.search_sel_anchor = None;
        } else {
            self.search_cursor = (pos + 1).min(len);
            self.search_sel_anchor = None;
        }
    }

    pub fn search_move_home(&mut self, extend: bool) {
        let len = self.search_char_len();
        let pos = self.search_cursor.min(len);
        if extend {
            if self.search_sel_anchor.is_none() {
                self.search_sel_anchor = Some(pos);
            }
            self.search_cursor = 0;
            if self.search_sel_anchor == Some(0) {
                self.search_sel_anchor = None;
            }
        } else {
            self.search_cursor = 0;
            self.search_sel_anchor = None;
        }
    }

    pub fn search_move_end(&mut self, extend: bool) {
        let len = self.search_char_len();
        let pos = self.search_cursor.min(len);
        if extend {
            if self.search_sel_anchor.is_none() {
                self.search_sel_anchor = Some(pos);
            }
            self.search_cursor = len;
            if self.search_sel_anchor == Some(len) {
                self.search_sel_anchor = None;
            }
        } else {
            self.search_cursor = len;
            self.search_sel_anchor = None;
        }
    }

    pub fn search_select_all(&mut self) {
        let len = self.search_char_len();
        if len > 0 {
            self.search_sel_anchor = Some(0);
            self.search_cursor = len;
        } else {
            self.search_sel_anchor = None;
            self.search_cursor = 0;
        }
    }

    pub fn search_select_word_at(&mut self, pos: usize) {
        let chars: Vec<char> = self.search_text.chars().collect();
        if chars.is_empty() {
            self.search_cursor = 0;
            self.search_sel_anchor = None;
            return;
        }
        let idx = pos.min(chars.len().saturating_sub(1));
        let classify = |c: char| -> u8 {
            if c.is_alphanumeric() || c == '_' {
                0
            } else if c.is_whitespace() {
                1
            } else {
                2
            }
        };
        let cls = classify(chars[idx]);
        let mut start = idx;
        while start > 0 && classify(chars[start - 1]) == cls {
            start -= 1;
        }
        let mut end = idx + 1;
        while end < chars.len() && classify(chars[end]) == cls {
            end += 1;
        }
        self.search_sel_anchor = Some(start);
        self.search_cursor = end;
        if start == end {
            self.search_sel_anchor = None;
        }
    }

    pub fn search_cut(&mut self) -> Option<String> {
        let sel = self.search_selected_text()?;
        self.search_delete_selection();
        Some(sel)
    }

    fn row_matches_selection(&self, row: &SelectableRow) -> bool {
        match row {
            SelectableRow::ProcGroup { key, .. } => {
                self.selected_proc_key.as_deref() == Some(key.as_str())
            }
            SelectableRow::ProcChild { pid, .. } => {
                self.selected_proc_key.is_none() && self.selected_pid == Some(*pid)
            }
            SelectableRow::Detail { pid } | SelectableRow::Fewer(pid) => {
                self.selected_pid == Some(*pid)
            }
            SelectableRow::Startup(i) => self.selected_startup == Some(*i),
            SelectableRow::Service(i) => self.selected_service == Some(*i),
            SelectableRow::AppHist(k) => self.selected_app_hist.as_deref() == Some(k.as_str()),
            SelectableRow::User(uid) => {
                self.selected_user_uid == Some(*uid) && self.selected_user_group.is_none()
            }
            SelectableRow::UserGroup { uid, key, .. } => {
                self.selected_user_uid == Some(*uid)
                    && self.selected_user_group.as_deref() == Some(key.as_str())
            }
            SelectableRow::UserProc { pid } => {
                self.selected_user_group.is_none() && self.selected_pid == Some(*pid)
            }
        }
    }

    fn apply_row_selection(&mut self, row: &SelectableRow) {
        match row {
            SelectableRow::ProcGroup { key, pid, .. } => {
                self.selected_proc_key = Some(key.clone());
                self.selected_pid = Some(*pid);
            }
            SelectableRow::ProcChild { pid, .. } => {
                self.selected_proc_key = None;
                self.selected_pid = Some(*pid);
            }
            SelectableRow::Detail { pid } => {
                self.selected_pid = Some(*pid);
            }
            SelectableRow::Fewer(pid) => {
                self.selected_pid = Some(*pid);
                self.selected_proc_key = None;
            }
            SelectableRow::Startup(i) => {
                self.selected_startup = Some(*i);
            }
            SelectableRow::Service(i) => {
                self.selected_service = Some(*i);
            }
            SelectableRow::AppHist(k) => {
                self.selected_app_hist = Some(k.clone());
            }
            SelectableRow::User(uid) => {
                self.selected_user_uid = Some(*uid);
                self.selected_user_group = None;
            }
            SelectableRow::UserGroup { uid, key, pid } => {
                self.selected_user_uid = Some(*uid);
                self.selected_user_group = Some(key.clone());
                self.selected_pid = Some(*pid);
            }
            SelectableRow::UserProc { pid } => {
                self.selected_user_group = None;
                self.selected_pid = Some(*pid);
            }
        }
    }

    /// Step keyboard selection by `delta` selectable rows (skipping section headers/spacers)
    /// and auto-scroll `scroll_row` so the newly selected row is visible.
    pub fn step_row_selection(&mut self, delta: isize) -> bool {
        let selectable: Vec<usize> = self
            .rendered_rows
            .iter()
            .enumerate()
            .filter_map(|(idx, r)| r.as_ref().map(|_| idx))
            .collect();
        if selectable.is_empty() {
            return false;
        }
        let cur_pos = selectable.iter().position(|&idx| {
            self.rendered_rows[idx]
                .as_ref()
                .is_some_and(|r| self.row_matches_selection(r))
        });
        let next_pos = match cur_pos {
            Some(p) => (p as isize + delta).clamp(0, (selectable.len() - 1) as isize) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    selectable.len() - 1
                }
            }
        };
        let row_idx = selectable[next_pos];
        if let Some(row) = self.rendered_rows[row_idx].clone() {
            self.apply_row_selection(&row);
        }
        let vis = self.last_vis_rows.max(1);
        if row_idx < self.scroll_row {
            self.scroll_row = row_idx;
        } else if row_idx >= self.scroll_row + vis {
            self.scroll_row = row_idx + 1 - vis;
        }
        let max_sc = self.last_total_rows.saturating_sub(vis);
        self.scroll_row = self.scroll_row.min(max_sc);
        true
    }

    /// Select a specific row index in `rendered_rows` and scroll it into view.
    fn select_rendered_index(&mut self, row_idx: usize) -> bool {
        let Some(Some(row)) = self.rendered_rows.get(row_idx).cloned() else {
            return false;
        };
        self.apply_row_selection(&row);
        let vis = self.last_vis_rows.max(1);
        if row_idx < self.scroll_row {
            self.scroll_row = row_idx;
        } else if row_idx >= self.scroll_row + vis {
            self.scroll_row = row_idx + 1 - vis;
        }
        let max_sc = self.last_total_rows.saturating_sub(vis);
        self.scroll_row = self.scroll_row.min(max_sc);
        true
    }

    /// Handle keyboard `Left` (`expand == false`) / `Right` (`expand == true`) tree folding
    /// on the Processes tab. Returns `true` when the key expanded, collapsed, or jumped to parent.
    pub fn handle_tree_key(&mut self, expand: bool) -> bool {
        if self.tab != MainTab::Processes || self.fewer {
            return false;
        }
        let cur_idx = self.rendered_rows.iter().position(|r| {
            r.as_ref().is_some_and(|row| self.row_matches_selection(row))
        });
        let Some(idx) = cur_idx else {
            return false;
        };
        let Some(row) = self.rendered_rows[idx].clone() else {
            return false;
        };
        match row {
            SelectableRow::ProcGroup { key, expandable, .. } => {
                if !expandable {
                    return false;
                }
                if expand {
                    if !self.expanded_groups.contains(&key) {
                        self.expanded_groups.insert(key);
                        true
                    } else {
                        self.step_row_selection(1)
                    }
                } else {
                    self.expanded_groups.remove(&key)
                }
            }
            SelectableRow::ProcChild {
                pid,
                group_key,
                parent_pid,
                has_children,
            } => {
                if expand {
                    if has_children && self.collapsed_pids.remove(&pid) {
                        true
                    } else if has_children {
                        self.step_row_selection(1)
                    } else {
                        false
                    }
                } else if has_children && !self.collapsed_pids.contains(&pid) {
                    self.collapsed_pids.insert(pid);
                    true
                } else {
                    // Jump cleanly to parent node (or parent group row).
                    if let Some(ppid) = parent_pid {
                        if let Some(pidx) = self.rendered_rows.iter().position(|r| {
                            matches!(r, Some(SelectableRow::ProcChild { pid: p, .. }) if *p == ppid)
                        }) {
                            return self.select_rendered_index(pidx);
                        }
                    }
                    if let Some(gidx) = self.rendered_rows.iter().position(|r| {
                        matches!(r, Some(SelectableRow::ProcGroup { key, .. }) if *key == group_key)
                    }) {
                        return self.select_rendered_index(gidx);
                    }
                    false
                }
            }
            _ => false,
        }
    }

    pub fn is_pid_visible_in_rendered_rows(&self, pid: u32) -> bool {
        pid > 0 && self.rendered_rows.iter().flatten().any(|r| r.pid() == Some(pid))
    }

    pub fn visible_selected_row(&self) -> Option<&SelectableRow> {
        self.rendered_rows
            .iter()
            .flatten()
            .find(|r| self.row_matches_selection(r))
    }

    pub fn visible_selected_pid(&self) -> Option<u32> {
        self.visible_selected_row().and_then(SelectableRow::pid)
    }

    pub fn visible_selected_proc_key(&self) -> Option<&str> {
        match self.visible_selected_row()? {
            SelectableRow::ProcGroup { key, .. } | SelectableRow::UserGroup { key, .. } => {
                Some(key.as_str())
            }
            _ => None,
        }
    }

    pub fn has_visible_selected_task(&self) -> bool {
        self.visible_selected_pid().is_some() || self.visible_selected_proc_key().is_some()
    }

    /// Toggle a process-tree parent node and move selection to the collapsed parent
    /// (or clear if not visible) whenever a descendant PID was selected.
    pub fn toggle_proc_tree_collapse(&mut self, pid: u32) {
        if self.collapsed_pids.remove(&pid) {
            return;
        }
        self.collapsed_pids.insert(pid);
        if self.selected_proc_key.is_some() {
            return;
        }
        let Some(sel_pid) = self.selected_pid else {
            return;
        };
        if sel_pid == pid {
            return;
        }
        let mut cur = sel_pid;
        let mut steps = 0usize;
        let mut is_descendant = false;
        while steps < 64 {
            let parent = self.rendered_rows.iter().flatten().find_map(|r| match r {
                SelectableRow::ProcChild {
                    pid: p,
                    parent_pid,
                    ..
                } if *p == cur => Some(*parent_pid),
                _ => None,
            });
            let Some(Some(ppid)) = parent else {
                break;
            };
            if ppid == pid {
                is_descendant = true;
                break;
            }
            cur = ppid;
            steps += 1;
        }
        if is_descendant {
            if self
                .rendered_rows
                .iter()
                .flatten()
                .any(|r| matches!(r, SelectableRow::ProcChild { pid: p, .. } if *p == pid))
            {
                self.selected_pid = Some(pid);
                self.selected_proc_key = None;
            } else if let Some(key) = self.rendered_rows.iter().flatten().find_map(|r| match r {
                SelectableRow::ProcGroup { key, pid: gp, .. } if *gp == pid => Some(key.clone()),
                _ => None,
            }) {
                self.selected_proc_key = Some(key);
                self.selected_pid = Some(pid);
            } else {
                self.selected_pid = None;
                self.selected_proc_key = None;
            }
        }
    }

    /// Toggle an app group and move child selection up to the collapsed group row.
    pub fn toggle_group_collapse(&mut self, group_key: &str) {
        if !self.expanded_groups.remove(group_key) {
            self.expanded_groups.insert(group_key.to_string());
            return;
        }
        if self.selected_proc_key.is_some() {
            return;
        }
        let Some(sel_pid) = self.selected_pid else {
            return;
        };
        let in_group = self.rendered_rows.iter().flatten().any(|r| {
            matches!(
                r,
                SelectableRow::ProcChild { pid, group_key: gk, .. }
                    if *pid == sel_pid && gk == group_key
            )
        });
        if in_group {
            if let Some(gpid) = self.rendered_rows.iter().flatten().find_map(|r| match r {
                SelectableRow::ProcGroup { key, pid, .. } if key == group_key => Some(*pid),
                _ => None,
            }) {
                self.selected_proc_key = Some(group_key.to_string());
                self.selected_pid = Some(gpid);
            } else {
                self.selected_proc_key = None;
                self.selected_pid = None;
            }
        }
    }

    pub fn collapse_all_groups(&mut self) {
        if self.selected_proc_key.is_none() {
            if let Some(sel_pid) = self.selected_pid {
                let gk = self.rendered_rows.iter().flatten().find_map(|r| match r {
                    SelectableRow::ProcChild { pid, group_key, .. } if *pid == sel_pid => {
                        Some(group_key.clone())
                    }
                    _ => None,
                });
                if let Some(group_key) = gk {
                    if let Some(gpid) = self.rendered_rows.iter().flatten().find_map(|r| match r {
                        SelectableRow::ProcGroup { key, pid, .. } if *key == group_key => Some(*pid),
                        _ => None,
                    }) {
                        self.selected_proc_key = Some(group_key);
                        self.selected_pid = Some(gpid);
                    } else {
                        self.selected_pid = None;
                    }
                }
            }
        }
        self.expanded_groups.clear();
        self.collapsed_pids.clear();
    }

    pub fn toggle_section_collapse(&mut self, sec: ProcSection, tel: &Telemetry) {
        let now_expanded = match sec {
            ProcSection::Apps => {
                self.apps_expanded = !self.apps_expanded;
                self.apps_expanded
            }
            ProcSection::Background => {
                self.bg_expanded = !self.bg_expanded;
                self.bg_expanded
            }
            ProcSection::System => {
                self.sys_expanded = !self.sys_expanded;
                self.sys_expanded
            }
        };
        if !now_expanded {
            let in_sec = tel.groups.iter().any(|g| {
                g.section == sec
                    && (self.selected_proc_key.as_deref() == Some(g.key.as_str())
                        || (self.selected_proc_key.is_none()
                            && self
                                .selected_pid
                                .is_some_and(|sp| g.children.iter().any(|c| c.pid == sp))))
            });
            if in_sec {
                self.selected_pid = None;
                self.selected_proc_key = None;
            }
        }
    }

    pub fn toggle_user_collapse(&mut self, uid: u32) {
        if !self.expanded_users.remove(&uid) {
            self.expanded_users.insert(uid);
            return;
        }
        if self.selected_user_uid == Some(uid) && self.selected_user_group.is_some() {
            self.selected_user_group = None;
            self.selected_pid = None;
        } else if self.selected_user_uid == Some(uid) {
            self.selected_pid = None;
        }
    }

    pub fn toggle_user_group_collapse(&mut self, group_key: &str) {
        if !self.expanded_user_groups.remove(group_key) {
            self.expanded_user_groups.insert(group_key.to_string());
            return;
        }
        if self.selected_user_group.is_none() {
            if let Some(sel_pid) = self.selected_pid {
                if self.rendered_rows.iter().flatten().any(|r| {
                    matches!(r, SelectableRow::UserProc { pid } if *pid == sel_pid)
                }) {
                    if let Some((uid, gpid)) = self.rendered_rows.iter().flatten().find_map(|r| match r {
                        SelectableRow::UserGroup { uid, key, pid } if key == group_key => {
                            Some((*uid, *pid))
                        }
                        _ => None,
                    }) {
                        self.selected_user_uid = Some(uid);
                        self.selected_user_group = Some(group_key.to_string());
                        self.selected_pid = Some(gpid);
                    } else {
                        self.selected_pid = None;
                    }
                }
            }
        }
    }
}

fn reconcile_processes_selection(tel: &Telemetry, ui: &mut UiState) {
    if ui.selected_pid.is_none() && ui.selected_proc_key.is_none() {
        return;
    }
    if ui.visible_selected_row().is_some() {
        return;
    }
    if ui.selected_proc_key.is_none() {
        if let Some(sel_pid) = ui.selected_pid {
            for g in &tel.groups {
                if !g.children.iter().any(|c| c.pid == sel_pid) {
                    continue;
                }
                let ppid_by_pid: HashMap<u32, u32> =
                    g.children.iter().map(|c| (c.pid, c.ppid)).collect();
                let mut cur = sel_pid;
                let mut steps = 0usize;
                while steps < 64 {
                    let Some(&ppid) = ppid_by_pid.get(&cur) else {
                        break;
                    };
                    if ppid == 0 || ppid == cur {
                        break;
                    }
                    if ui.rendered_rows.iter().flatten().any(|r| {
                        matches!(r, SelectableRow::ProcChild { pid, .. } if *pid == ppid)
                    }) {
                        ui.selected_pid = Some(ppid);
                        ui.selected_proc_key = None;
                        return;
                    }
                    cur = ppid;
                    steps += 1;
                }
                if let Some(gpid) = ui.rendered_rows.iter().flatten().find_map(|r| match r {
                    SelectableRow::ProcGroup { key, pid, .. } if *key == g.key => Some(*pid),
                    _ => None,
                }) {
                    ui.selected_proc_key = Some(g.key.clone());
                    ui.selected_pid = Some(gpid);
                    return;
                }
            }
        }
    }
    ui.selected_pid = None;
    ui.selected_proc_key = None;
}

#[derive(Clone)]
enum FlatProcRow<'a> {
    Spacer,
    Section { title: String, section: ProcSection, expanded: bool },
    Group { g: &'a ProcGroup, expanded: bool },
    Child { group_key: &'a str, row: FlattenedTreeRow<'a> },
}

fn pt_in(x: i32, y: i32, rx: i32, ry: i32, rw: i32, rh: i32) -> bool {
    x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

/// Crisp generic blue-header mini window icon matching `cpp_processes_dark.png`!
fn draw_generic_app_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, pal: &TmPalette) {
    let hdr = (sz / 4).max(2);
    let body = if pal.light { (252, 252, 252) } else { (236, 240, 246) };
    let bdr = if pal.light { (120, 145, 175) } else { (90, 128, 172) };
    let top = (0x32, 0x78, 0xc8);
    surf.fill_rect(x, y, sz, sz, body);
    surf.fill_rect(x, y, sz, hdr, top);
    surf.stroke_rect(x, y, sz, sz, 1, bdr);
}

/// Crisp 8-tooth gear icon matching `cpp_services_dark.png`!
fn draw_gear_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, col: Rgb) {
    let cx = x + sz / 2;
    let cy = y + sz / 2;
    let r_out = (sz as f32) * 0.44;
    let r_in = (sz as f32) * 0.30;
    let r_hole = (sz as f32) * 0.14;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    for dy in -(sz / 2)..=(sz / 2) {
        let py = cy + dy;
        if py < 0 || py >= bh { continue; }
        for dx in -(sz / 2)..=(sz / 2) {
            let px = cx + dx;
            if px < 0 || px >= bw { continue; }
            let d = ((dx * dx + dy * dy) as f32).sqrt();
            if d < r_hole || d > r_out { continue; }
            let ang = (dy as f32).atan2(dx as f32);
            let tooth = ((ang * 8.0).cos()) > 0.05;
            if d <= r_in || tooth {
                let off = ((py as usize) * (bw as usize) + (px as usize)) * 4;
                buf[off] = col.2;
                buf[off + 1] = col.1;
                buf[off + 2] = col.0;
                buf[off + 3] = 255;
            }
        }
    }
}

/// Crisp user silhouette icon for the Users tab.
fn draw_user_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, col: Rgb) {
    let head_r = (sz as f32 * 0.22).round() as i32;
    let cx = x + sz / 2;
    let head_cy = y + (sz as f32 * 0.32).round() as i32;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    for dy in -head_r..=head_r {
        for dx in -head_r..=head_r {
            if dx * dx + dy * dy <= head_r * head_r {
                let px = cx + dx;
                let py = head_cy + dy;
                if px >= 0 && px < bw && py >= 0 && py < bh {
                    let off = ((py as usize) * (bw as usize) + (px as usize)) * 4;
                    buf[off] = col.2;
                    buf[off + 1] = col.1;
                    buf[off + 2] = col.0;
                    buf[off + 3] = 255;
                }
            }
        }
    }
    let sh_y = y + (sz as f32 * 0.58).round() as i32;
    let sh_h = (y + sz - sh_y - 1).max(2);
    let sh_w = (sz as f32 * 0.72).round() as i32;
    surf.fill_rect(cx - sh_w / 2, sh_y, sh_w, sh_h, col);
}

/// Relative sRGB luminance (0.0..=255.0).
#[inline]
fn rgb_luma(r: u8, g: u8, b: u8) -> f32 {
    0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32
}

/// Guard monochrome/symbolic icons against invisible low-contrast rendering on Light or Dark rows.
///
/// If all visible pixels (`alpha > 40`) are monochrome/low-saturation (`max_chroma < 28`) AND
/// their average luminance is too close to the row background (`avg_luma > 210` on Light row
/// `bg_luma > 180`, or `avg_luma < 55` on Dark row `bg_luma < 80`), returns a re-tinted copy in
/// crisp high-contrast theme ink (`#2B2B2B` on Light, `#E6E6E6` on Dark) while preserving exact
/// anti-aliased alpha. Full-color icons (`max_chroma >= 28`) and already-contrasting icons return
/// `None` so callers blit the original pixmap untouched with zero allocation.
pub(crate) fn contrast_guard_icon(
    ic: &nfua_common_rs::icon_loader::IconPixmap,
    bg: Rgb,
) -> Option<nfua_common_rs::icon_loader::IconPixmap> {
    let bg_luma = rgb_luma(bg.0, bg.1, bg.2);
    let check_light = bg_luma > 180.0;
    let check_dark = bg_luma < 80.0;
    if !check_light && !check_dark {
        return None;
    }

    let mut vis_count = 0u64;
    let mut sum_luma = 0.0f64;
    let mut max_chroma = 0u8;
    for px in ic.rgba.as_chunks::<4>().0 {
        if px[3] > 40 {
            let (r, g, b) = (px[0], px[1], px[2]);
            let chroma = r.max(g).max(b) - r.min(g).min(b);
            if chroma > max_chroma {
                max_chroma = chroma;
                if max_chroma >= 28 {
                    return None;
                }
            }
            sum_luma += rgb_luma(r, g, b) as f64;
            vis_count += 1;
        }
    }
    if vis_count == 0 {
        return None;
    }
    let avg_luma = (sum_luma / vis_count as f64) as f32;
    let target_rgb: Rgb = if check_light && avg_luma > 210.0 {
        (0x2B, 0x2B, 0x2B)
    } else if check_dark && avg_luma < 55.0 {
        (0xE6, 0xE6, 0xE6)
    } else {
        return None;
    };

    let mut rgba = ic.rgba.clone();
    for px in rgba.as_chunks_mut::<4>().0 {
        if px[3] > 0 {
            px[0] = target_rgb.0;
            px[1] = target_rgb.1;
            px[2] = target_rgb.2;
        }
    }
    Some(nfua_common_rs::icon_loader::IconPixmap {
        w: ic.w,
        h: ic.h,
        rgba,
    })
}

/// Draw real app icon via `IconLoader`, gear icon for `:service` / `Service Host:`, or C++ blue-header mini-window fallback!
#[allow(clippy::too_many_arguments)]
fn draw_item_icon(
    surf: &mut ShmSurface,
    icons: &mut IconLoader,
    icon_key: &str,
    name: &str,
    x: i32,
    y: i32,
    sz: i32,
    pal: &TmPalette,
) {
    if icon_key == ":service" || name.starts_with("Service Host:") {
        draw_gear_icon(surf, x, y, sz, pal.dim);
        return;
    }
    if !icon_key.is_empty() {
        if let Some(ic) = icons.load(icon_key, sz as u32) {
            if let Some(tinted) = contrast_guard_icon(ic, pal.bg) {
                surf.blit_icon(x, y, &tinted);
            } else {
                surf.blit_icon(x, y, ic);
            }
            return;
        }
    }
    draw_generic_app_icon(surf, x, y, sz, pal);
}

/// Geometry of the GPU page's bottom block: three rows of stat tiles plus the details table
/// (`Driver version:`, `Shared GPU memory:`, ...). All values are physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GpuStatsLayout {
    pub col2: i32,
    pub col3: i32,
    /// Details table origin: `pairs_x`, and `pairs_dy` below the top of the tiles.
    pub pairs_x: i32,
    pub pairs_dy: i32,
    /// Offset of the value column from `pairs_x` (unused when `right_align_pairs` is true).
    pub val_dx: i32,
    /// Row vertical step in physical pixels.
    pub pair_row: i32,
    /// Narrow pane: bit `i` puts label `i` above its value (word-wrapped at the pane edge);
    /// the other rows stay side by side.
    pub split: u32,
    /// Right-align 1-line pair values to the pane edge when a shared `val_dx` would force extra splits.
    pub right_align_pairs: bool,
    /// `false` when the pane is too narrow for the table even below the tiles.
    pub show_pairs: bool,
    /// Table moved below the tiles (too narrow for a third column).
    pub stacked: bool,
    /// Height reserved under the graphs (tiles + table + bottom padding).
    pub block_h: i32,
}

pub(crate) const GPU_PAIR_PT: f32 = 8.8;
pub(crate) const GPU_PAIR_ROW: i32 = 19;
const GPU_TILE_LBL_PT: f32 = 8.5;
/// Minimum Column 3 width (logical px) before stacking details below the tiles.
const GPU_COL3_MIN_LOG_W: i32 = 130;

struct GpuPairFlow {
    split: u32,
    val_dx: i32,
    lines: i32,
    right_align: bool,
}

/// Fit the details table into a column `max_w` wide.
/// `None` when a label or a single word of a value cannot fit at all.
fn gpu_pair_flow(text: &mut TextEngine, pairs: &[(&str, String)], max_w: i32, scale: f32) -> Option<GpuPairFlow> {
    let s = |v: i32| (v as f32 * scale).round() as i32;
    let px = scale * PT_TO_PX;
    let widths: Vec<(i32, i32)> = pairs
        .iter()
        .map(|(k, v)| {
            (
                text.measure_width(k, GPU_PAIR_PT, px, FontRole::UiRegular),
                text.measure_width(v, GPU_PAIR_PT, px, FontRole::UiRegular),
            )
        })
        .collect();
    let min_gap = s(6);

    // Prefer a single shared value column when every 1-line row can use it without extra splits;
    // otherwise right-align 1-line values to `max_w` so only genuinely long rows split.
    let mut shared_dx = None;
    for gap in [s(8), min_gap] {
        let cand = widths.iter().filter(|(k, v)| k + gap + v <= max_w).map(|(k, _)| k + gap).max().unwrap_or(0);
        let all_fit = widths
            .iter()
            .filter(|(k, v)| k + min_gap + v <= max_w)
            .all(|(k, v)| k + gap + v <= max_w && cand + v <= max_w);
        if all_fit {
            shared_dx = Some(cand);
            break;
        }
    }
    let (right_align, val_dx) = match shared_dx {
        Some(dx) => (false, dx),
        None => (true, 0),
    };

    let (mut split, mut lines) = (0u32, 0i32);
    for (i, ((_, v), (kw, vw))) in pairs.iter().zip(&widths).enumerate() {
        let fits_one_line = if right_align {
            kw + min_gap + vw <= max_w
        } else {
            kw + min_gap + vw <= max_w && val_dx + vw <= max_w
        };
        if fits_one_line {
            lines += 1;
            continue;
        }
        if *kw > max_w
            || v.split_whitespace()
                .any(|w| text.measure_width(w, GPU_PAIR_PT, px, FontRole::UiRegular) > max_w)
        {
            return None;
        }
        split |= 1 << i;
        let wrapped = wrap_words(text, v, max_w, GPU_PAIR_PT, px).len().max(1) as i32;
        lines += 1 + wrapped;
    }
    Some(GpuPairFlow { split, val_dx, lines, right_align })
}

/// Lay out the GPU stats block so every value and details row renders in full (never `...`).
/// Measures both tile labels and formatted values for col1/col2 so wide clock strings like
/// `2610 / 10501 MHz` always keep >= 16 lpx breathing gap before col3. Keeps the details table
/// in col3 unless col3 literally has < 130 lpx.
pub(crate) fn gpu_stats_layout(
    text: &mut TextEngine,
    scale: f32,
    rx: i32,
    rw: i32,
    tile_labels: [&str; 6],
    tile_values: [&str; 6],
    pairs: &[(&str, String)],
) -> GpuStatsLayout {
    let s = |v: i32| (v as f32 * scale).round() as i32;
    let px = scale * PT_TO_PX;
    let mut meas = |t: &str, pt: f32| text.measure_width(t, pt, px, FontRole::UiRegular);
    // Tile columns: [Utilization, GPU Temperature, Fan speed] then [memory, Power draw, Clock speeds].
    let c1_max = (0..3)
        .map(|i| meas(tile_labels[i], GPU_TILE_LBL_PT).max(meas(tile_values[i], PT_BIG)))
        .max()
        .unwrap_or(0);
    let c2_max = (3..6)
        .map(|i| meas(tile_labels[i], GPU_TILE_LBL_PT).max(meas(tile_values[i], PT_BIG)))
        .max()
        .unwrap_or(0);
    let tile_gap = s(16);
    let col2 = rx + s(116).max(c1_max + tile_gap);
    let col3 = col2 + s(164).max(c2_max + tile_gap);
    let key_w = pairs.iter().map(|(k, _)| meas(k, GPU_PAIR_PT)).max().unwrap_or(0);
    let val_w = pairs.iter().map(|(_, v)| meas(v, GPU_PAIR_PT)).max().unwrap_or(0);
    let val_dx = s(122).max(key_w + s(8));
    let right = rx + rw;
    let tiles_h = s(148);
    let mut l = GpuStatsLayout {
        col2,
        col3,
        pairs_x: col3,
        pairs_dy: 0,
        val_dx,
        pair_row: s(GPU_PAIR_ROW),
        split: 0,
        right_align_pairs: false,
        show_pairs: true,
        stacked: false,
        block_h: tiles_h,
    };
    if col3 + val_dx + val_w <= right {
        return l;
    }
    let col3_w = right - col3;
    if col3_w >= s(GPU_COL3_MIN_LOG_W) {
        if let Some(flow) = gpu_pair_flow(text, pairs, col3_w, scale) {
            let row_log = if flow.lines <= 6 {
                GPU_PAIR_ROW
            } else if flow.lines == 7 {
                18
            } else {
                17
            };
            l.pair_row = s(row_log);
            l.split = flow.split;
            l.val_dx = flow.val_dx;
            l.right_align_pairs = flow.right_align;
            let needed_h = (flow.lines - 1).max(0) * l.pair_row + s(28);
            l.block_h = tiles_h.max(needed_h);
            return l;
        }
    }
    // Truly ultra-narrow (< 130 lpx for col3): stack below the third tile row with clean bottom clearance.
    l.stacked = true;
    l.pairs_x = rx;
    l.pairs_dy = s(128);
    if rx + val_dx + val_w <= right {
        l.block_h = l.pairs_dy + (pairs.len() as i32) * l.pair_row + s(20);
        return l;
    }
    if let Some(flow) = gpu_pair_flow(text, pairs, rw, scale) {
        l.split = flow.split;
        l.val_dx = flow.val_dx;
        l.right_align_pairs = flow.right_align;
        l.block_h = l.pairs_dy + flow.lines * l.pair_row + s(20);
        return l;
    }
    l.stacked = false;
    l.pairs_x = col3;
    l.pairs_dy = 0;
    l.show_pairs = false;
    l
}

fn ellipsize(text: &mut TextEngine, s: &str, max_w: i32, pt: f32, scale: f32, role: FontRole) -> String {
    if text.measure_width(s, pt, scale, role) <= max_w {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len().min(64) + 3);
    for ch in s.chars() {
        let prev = out.len();
        out.push(ch);
        out.push_str("...");
        if text.measure_width(&out, pt, scale, role) > max_w {
            out.truncate(prev);
            break;
        }
        out.truncate(prev + ch.len_utf8());
    }
    out.push_str("...");
    out
}

/// Crisp right-aligned text helper (uses `FontRole::UiRegular` / `UiBold` — zero dotted zeros!).
#[allow(clippy::too_many_arguments)]
fn draw_text_right(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    right_x: i32,
    baseline_y: i32,
    min_x: i32,
    s: &str,
    pt: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) {
    let tw = text.measure_width(s, pt, scale, role);
    let x = (right_x - tw).max(min_x);
    surf.draw_text(text, x, baseline_y, right_x + 2, s, pt, scale, role, col);
}

/// Clamp horizontal span `[x, x + w)` strictly inside `[min_x, max_x)`.
fn clip_rect_x(x: i32, w: i32, min_x: i32, max_x: i32) -> Option<(i32, i32)> {
    let x0 = x.max(min_x);
    let x1 = (x + w).min(max_x);
    if x1 > x0 {
        Some((x0, x1 - x0))
    } else {
        None
    }
}

/// Left-aligned table cell text with strict column + viewport right clipping and clean ellipsizing.
#[allow(clippy::too_many_arguments)]
fn draw_cell_text_left(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    origin_x: i32,
    baseline_y: i32,
    col_right_x: i32,
    table_w: i32,
    s: &str,
    pt: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) {
    let clip_max = col_right_x.min(table_w);
    if clip_max <= 0 || origin_x >= clip_max || col_right_x <= origin_x {
        return;
    }
    let avail = col_right_x - origin_x;
    if text.measure_width(s, pt, scale, role) > avail {
        let disp = ellipsize(text, s, avail, pt, scale, role);
        surf.draw_text(text, origin_x, baseline_y, clip_max, &disp, pt, scale, role, col);
    } else {
        surf.draw_text(text, origin_x, baseline_y, clip_max, s, pt, scale, role, col);
    }
}

/// Right-aligned table cell text strictly clipped to `[min_x, col_right_x.min(table_w))`.
#[allow(clippy::too_many_arguments)]
fn draw_cell_text_right(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    right_x: i32,
    baseline_y: i32,
    min_x: i32,
    col_right_x: i32,
    table_w: i32,
    s: &str,
    pt: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) {
    let clip_max = col_right_x.min(table_w);
    if clip_max <= 0 || min_x >= clip_max || right_x <= min_x {
        return;
    }
    let tw = text.measure_width(s, pt, scale, role);
    let x = (right_x - tw).max(min_x);
    if x < clip_max {
        surf.draw_text(text, x, baseline_y, clip_max, s, pt, scale, role, col);
    }
}

struct TableColLayout {
    xs: Vec<i32>,
    ws: Vec<i32>,
    total_w_log: i32,
    view_w_log: i32,
    has_hscroll: bool,
}

fn compute_table_layout(
    ui: &mut UiState,
    tab: TableKind,
    table_w_px: i32,
    scale: f32,
) -> TableColLayout {
    let sc = scale.max(0.5);
    let view_w_log = ((table_w_px as f32) / sc).round().max(320.0) as i32;
    let mut widths_log = ui.col_widths.effective(tab, view_w_log);
    if tab == TableKind::Details && !ui.details_hidden_cols.is_empty() {
        for (i, w) in widths_log.iter_mut().enumerate() {
            if i > 0 && ui.details_hidden_cols.contains(&i) {
                *w = 0;
            }
        }
    }
    let total_w_log: i32 = widths_log.iter().copied().sum();
    let max_h = (total_w_log - view_w_log).max(0);
    ui.h_scroll = ui.h_scroll.clamp(0, max_h);
    ui.last_table_total_w_log = total_w_log;
    ui.last_table_view_w_log = view_w_log;
    let h_scroll_px = ((ui.h_scroll as f32) * sc).round() as i32;
    let mut xs = Vec::with_capacity(widths_log.len());
    let mut ws = Vec::with_capacity(widths_log.len());
    let mut cur_x = -h_scroll_px;
    for w_log in widths_log {
        let w_px = if w_log == 0 {
            0
        } else {
            ((w_log as f32) * sc).round().max(1.0) as i32
        };
        xs.push(cur_x);
        ws.push(w_px);
        cur_x += w_px;
    }
    TableColLayout {
        xs,
        ws,
        total_w_log,
        view_w_log,
        has_hscroll: total_w_log > view_w_log,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_col_divider_line(
    surf: &mut ShmSurface,
    ui: &UiState,
    pal: &TmPalette,
    tab: TableKind,
    col: usize,
    div_x: i32,
    hdr_y: i32,
    hdr_h: i32,
    table_w: i32,
) {
    if div_x > 0 && div_x <= table_w {
        if ui.active_col_drag == Some((tab, col)) {
            surf.fill_rect((div_x - 2).max(0), hdr_y, 2, hdr_h, pal.blue);
        } else if ui.hover_col_divider == Some((tab, col)) {
            surf.fill_rect((div_x - 2).max(0), hdr_y, 2, hdr_h, pal.border);
        } else {
            surf.fill_rect(div_x - 1, hdr_y, 1, hdr_h, pal.line);
        }
    }
}

fn push_col_divider_hits(
    tab: TableKind,
    layout: &TableColLayout,
    hdr_y: i32,
    hdr_h: i32,
    table_w: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let half_hit = ((5.0 * scale).round() as i32).max(4);
    for (i, (&cx, &cw)) in layout.xs.iter().zip(&layout.ws).enumerate() {
        let div_x = cx + cw;
        if div_x >= -half_hit && div_x <= table_w + half_hit {
            let hx0 = (div_x - half_hit).max(0);
            let hx1 = (div_x + half_hit + 1).min(table_w);
            if hx1 > hx0 {
                hits.push(HitRect {
                    x: hx0,
                    y: hdr_y,
                    w: hx1 - hx0,
                    h: hdr_h,
                    target: HitTarget::ColDivider { tab, col: i },
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Thumb `(start, length)` along a scrollbar track, in pixels. Shared by
/// painting and by thumb dragging so both always agree.
pub fn scrollbar_thumb(track_start: i32, track_len: i32, offset: i64, max_offset: i64, view: f64, total: f64) -> (i32, i32) {
    let len = if total > 0.0 {
        ((track_len as f64 * view / total).round() as i32).clamp(24.min(track_len), track_len.max(1))
    } else {
        track_len
    };
    let max = max_offset.max(1);
    let frac = offset.clamp(0, max) as f64 / max as f64;
    (track_start + ((track_len - len) as f64 * frac).round() as i32, len)
}

/// Scroll offset for a thumb drag: the thumb keeps the spot where it was
/// grabbed (`grab_off` px from its start) under the pointer, and the full
/// range is covered by the track length minus the thumb length, so the last
/// row is reachable without dragging past the track end.
pub fn scroll_offset_for_drag(pointer: i32, grab_off: i32, track_start: i32, track_len: i32, thumb_len: i32, max_offset: i64) -> i64 {
    let room = track_len - thumb_len;
    if max_offset <= 0 || room <= 0 {
        return 0;
    }
    let frac = ((pointer - grab_off - track_start) as f64 / room as f64).clamp(0.0, 1.0);
    (frac * max_offset as f64).round() as i64
}

#[allow(clippy::too_many_arguments)]
fn draw_hscrollbar(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    h_scroll: i32,
    total_w: i32,
    view_w: i32,
    pal: &TmPalette,
    hover_xy: (i32, i32),
    hits: &mut Vec<HitRect>,
) {
    surf.fill_rect(x, y, w, h, pal.scroll_bg);
    if total_w > view_w && w > 16 {
        let (thumb_x, thumb_w) = scrollbar_thumb(
            x,
            w,
            h_scroll as i64,
            (total_w - view_w) as i64,
            view_w as f64,
            total_w as f64,
        );
        let hov = pt_in(hover_xy.0, hover_xy.1, thumb_x, y, thumb_w, h);
        if pal.modern {
            let th = (h - h / 3).max(2);
            let col = if hov { pal.tok.muted } else { pal.tok.border_strong };
            widgets::draw_hover_pill(surf, thumb_x + 2, y + (h - th) / 2, (thumb_w - 4).max(4), th, col, 999, 1.0);
        } else {
            surf.fill_rect(
                thumb_x,
                y + 1,
                thumb_w,
                (h - 2).max(2),
                if hov { pal.scroll_hover } else { pal.scroll_handle },
            );
        }
        hits.push(HitRect {
            x,
            y,
            w,
            h,
            target: HitTarget::HScrollbarTrack,
        });
    }
}

/// Crisp optically-centered vector `▸` (collapsed) / `▾` (expanded) disclosure triangle
/// rendered via signed-distance subpixel coverage so edges stay razor-sharp at 100%-200% HiDPI.
fn draw_disclosure_triangle(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    size_px: f32,
    expanded: bool,
    col: Rgb,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let half = (size_px * 0.5).max(2.5);
    // Optical centroid offset so right-pointing `▸` and down-pointing `▾` visually center on `(cx, cy)`.
    let (v0, v1, v2) = if expanded {
        let oy = cy + half * 0.08;
        (
            (cx - half, oy - half * 0.52),
            (cx + half, oy - half * 0.52),
            (cx, oy + half * 0.62),
        )
    } else {
        let ox = cx + half * 0.08;
        (
            (ox - half * 0.52, cy - half),
            (ox + half * 0.62, cy),
            (ox - half * 0.52, cy + half),
        )
    };
    let min_x = (v0.0.min(v1.0).min(v2.0).floor() as i32 - 1).max(0);
    let max_x = (v0.0.max(v1.0).max(v2.0).ceil() as i32 + 1).min(bw - 1);
    let min_y = (v0.1.min(v1.1).min(v2.1).floor() as i32 - 1).max(0);
    let max_y = (v0.1.max(v1.1).max(v2.1).ceil() as i32 + 1).min(bh - 1);

    // Ensure consistent winding for inside test.
    let area = (v1.0 - v0.0) * (v2.1 - v0.1) - (v1.1 - v0.1) * (v2.0 - v0.0);
    let sign = if area >= 0.0 { 1.0 } else { -1.0 };

    for py in min_y..=max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            let e0 = ((v1.0 - v0.0) * (fy - v0.1) - (v1.1 - v0.1) * (fx - v0.0)) * sign;
            let e1 = ((v2.0 - v1.0) * (fy - v1.1) - (v2.1 - v1.1) * (fx - v1.0)) * sign;
            let e2 = ((v0.0 - v2.0) * (fy - v2.1) - (v0.1 - v2.1) * (fx - v2.0)) * sign;
            let inside = e0 >= 0.0 && e1 >= 0.0 && e2 >= 0.0;
            let d = sdf_segment(fx, fy, v0.0, v0.1, v1.0, v1.1)
                .min(sdf_segment(fx, fy, v1.0, v1.1, v2.0, v2.1))
                .min(sdf_segment(fx, fy, v2.0, v2.1, v0.0, v0.1));
            let signed_d = if inside { -d } else { d };
            let alpha = (0.5 - signed_d).clamp(0.0, 1.0);
            if alpha > 0.002 {
                blend_pixel_f(buf, bw, bh, px, py, col, alpha);
            }
        }
    }
}

/// Crisp `>` / `v` / `^` chevron drawn pixel-aligned.
fn draw_chevron(surf: &mut ShmSurface, cx: i32, cy: i32, sz: i32, dir: u8, col: Rgb) {
    // dir: 0=right (>), 1=down (v), 2=up (^)
    let half = (sz / 2).max(2);
    for i in 0..=half {
        match dir {
            0 => {
                surf.fill_rect(cx - half / 2 + i, cy - half + i, 2, 2, col);
                surf.fill_rect(cx - half / 2 + i, cy + half - i, 2, 2, col);
            }
            1 => {
                surf.fill_rect(cx - half + i, cy - half / 2 + i, 2, 2, col);
                surf.fill_rect(cx + half - i, cy - half / 2 + i, 2, 2, col);
            }
            _ => {
                surf.fill_rect(cx - half + i, cy + half / 2 - i, 2, 2, col);
                surf.fill_rect(cx + half - i, cy + half / 2 - i, 2, 2, col);
            }
        }
    }
}

#[inline]
fn blend_pixel_f(buf: &mut [u8], bw: i32, bh: i32, px: i32, py: i32, col: Rgb, alpha: f32) {
    if px < 0 || px >= bw || py < 0 || py >= bh || alpha <= 0.002 {
        return;
    }
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    let off = ((py as usize) * (bw as usize) + (px as usize)) * 4;
    buf[off] = (buf[off] as f32 * inv + col.2 as f32 * a).round() as u8;
    buf[off + 1] = (buf[off + 1] as f32 * inv + col.1 as f32 * a).round() as u8;
    buf[off + 2] = (buf[off + 2] as f32 * inv + col.0 as f32 * a).round() as u8;
    buf[off + 3] = 255;
}

#[inline]
fn sdf_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let wx = px - ax;
    let wy = py - ay;
    let len2 = vx * vx + vy * vy;
    let t = if len2 > 1e-6 {
        ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = wx - t * vx;
    let dy = wy - t * vy;
    (dx * dx + dy * dy).sqrt()
}

/// Crisp subpixel anti-aliased SDF circled up/down chevron for the footer details toggle.
#[allow(clippy::too_many_arguments)]
fn draw_sdf_circled_chevron(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    up: bool,
    ring_col: Rgb,
    chev_col: Rgb,
    fill_col: Option<Rgb>,
    scale: f32,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let ring_hw = (0.58 * scale).max(0.55);
    let chev_hw = (0.62 * scale).max(0.58);
    let cw = radius * 0.44;
    let ch = radius * 0.23;
    let (y_apex, y_legs) = if up {
        (cy - ch * 0.95, cy + ch * 0.95)
    } else {
        (cy + ch * 0.95, cy - ch * 0.95)
    };
    let pad = radius + ring_hw + 1.5;
    let x0 = (cx - pad).floor() as i32;
    let x1 = (cx + pad).ceil() as i32;
    let y0 = (cy - pad).floor() as i32;
    let y1 = (cy + pad).ceil() as i32;
    for py in y0..=y1 {
        let fy = py as f32 + 0.5;
        for px in x0..=x1 {
            let fx = px as f32 + 0.5;
            let dist_c = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
            if let Some(fc) = fill_col {
                let d_fill = dist_c - (radius - ring_hw * 0.5);
                let cov_fill = (0.5 - d_fill).clamp(0.0, 1.0);
                if cov_fill > 0.002 {
                    blend_pixel_f(buf, bw, bh, px, py, fc, cov_fill * 0.85);
                }
            }
            let d_ring = (dist_c - radius).abs() - ring_hw;
            let cov_ring = (0.5 - d_ring).clamp(0.0, 1.0);
            if cov_ring > 0.002 {
                blend_pixel_f(buf, bw, bh, px, py, ring_col, cov_ring);
            }
            let d_chev = sdf_segment(fx, fy, cx - cw, y_legs, cx, y_apex)
                .min(sdf_segment(fx, fy, cx, y_apex, cx + cw, y_legs))
                - chev_hw;
            let cov_chev = (0.5 - d_chev).clamp(0.0, 1.0);
            if cov_chev > 0.002 {
                blend_pixel_f(buf, bw, bh, px, py, chev_col, cov_chev);
            }
        }
    }
}

/// Crisp subpixel anti-aliased SDF downward dropdown chevron for the footer Span/Speed pills.
fn draw_sdf_dropdown_chevron(surf: &mut ShmSurface, cx: f32, cy: f32, col: Rgb, scale: f32) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let hw = 3.2 * scale;
    let hh = 1.85 * scale;
    let stroke_hw = (0.58 * scale).max(0.55);
    let ax = cx - hw;
    let ay = cy - hh * 0.55;
    let bx = cx;
    let by = cy + hh * 0.65;
    let dx = cx + hw;
    let dy = ay;
    let pad_x = hw + stroke_hw + 1.5;
    let pad_y = hh + stroke_hw + 1.5;
    let x0 = (cx - pad_x).floor() as i32;
    let x1 = (cx + pad_x).ceil() as i32;
    let y0 = (cy - pad_y).floor() as i32;
    let y1 = (cy + pad_y).ceil() as i32;
    for py in y0..=y1 {
        let fy = py as f32 + 0.5;
        for px in x0..=x1 {
            let fx = px as f32 + 0.5;
            let d = sdf_segment(fx, fy, ax, ay, bx, by)
                .min(sdf_segment(fx, fy, bx, by, dx, dy))
                - stroke_hw;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.002 {
                blend_pixel_f(buf, bw, bh, px, py, col, cov);
            }
        }
    }
}

/// Draw crisp Performance chart box + scrolling 1px grid + antialiased `tiny-skia` polyline & area fill!
#[allow(clippy::too_many_arguments)]
fn draw_perf_graph(
    surf: &mut ShmSurface,
    pal: &TmPalette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    samples: &[f32],
    span: usize,
    max_val: f32,
    col: Rgb,
    bg: Rgb,
    grid_cols: usize,
    grid_rows: usize,
    phase: usize,
    scale: f32,
    dashed: bool,
) {
    if w < 8 || h < 8 {
        return;
    }
    // Modern: remember what the rounded graph card sits on before painting over it.
    let outer = if pal.modern { widgets::outer_color(surf, x, y, w, h) } else { None };
    surf.fill_rect(x, y, w, h, bg);
    // 1 physical-pixel grid (`alpha = 46/255`), in the inner box the series is drawn in, so
    // every line runs straight through the empty part and the filled part alike, the rows sit on
    // the values the series draws there, and the columns scroll with the samples.
    let (iw, ih) = ((w - 2).max(2), (h - 2).max(2));
    for r in 1..grid_rows {
        surf.blend_rect(x + 1, y + 1 + grid_row_y(ih, r, grid_rows), iw, 1, col, 46);
    }
    for gx in grid_col_xs(iw, span, grid_cols, phase) {
        surf.blend_rect(x + 1 + gx, y + 1, 1, ih, col, 46);
    }

    draw_perf_series(surf, x, y, w, h, samples, span, max_val, col, scale, dashed);
    if pal.modern {
        // Titanium Neon: rounded graph card with a series-tinted hairline.
        let r = pal.box_radius(w, h, scale);
        if let Some(o) = outer {
            widgets::cut_corners(surf, x, y, w, h, r, o);
        }
        let t = widgets::hairline(scale);
        nfua_common_rs::modern_ui::stroke_rounded_rect(surf, x, y, w, h, r, t, mix_rgb(pal.border, col, 0.55));
        return;
    }
    // Crisp 1 physical-pixel cosmetic border matching C++ `QPen(color, 0)`!
    surf.stroke_rect(x, y, w, h, 1, col);
}

/// Row of the inner box (`ih` tall) for gridline `r` of `rows`: where the series draws the value
/// `1 - r / rows` (see `draw_perf_series_alpha`: `py = (ih - 1) - frac * (ih - 2)`).
pub(crate) fn grid_row_y(ih: i32, r: usize, rows: usize) -> i32 {
    (1.0 + (r as f64 / rows.max(1) as f64) * f64::from(ih - 2)).round() as i32
}

/// Columns of the inner box (`iw` wide) for the vertical gridlines: `cols` per width less a
/// tenth (the classic look), anchored at the newest sample (column `iw`) and moved left one
/// sample (`iw / (span - 1)`) per tick like the series. Each line is placed from the anchor on
/// its own, so rounding never adds up along the row.
pub(crate) fn grid_col_xs(iw: i32, span: usize, cols: usize, phase: usize) -> Vec<i32> {
    if cols == 0 || span < 2 || iw < 4 {
        return Vec::new();
    }
    let dx = f64::from(iw) / (span - 1) as f64;
    let step = f64::from(iw) / cols as f64 * 0.9;
    if step < 2.0 {
        return Vec::new();
    }
    let shift = (phase as f64 * dx) % step;
    (0..)
        .map(|k| (f64::from(iw) - shift - k as f64 * step).round() as i32)
        .skip_while(|gx| *gx >= iw)
        .take_while(|gx| *gx > 0)
        .collect()
}

/// Overlay a single antialiased `tiny-skia` polyline (+ optional soft pastel fill) inside a graph box.
#[allow(clippy::too_many_arguments)]
fn draw_perf_series(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    samples: &[f32],
    span: usize,
    max_val: f32,
    col: Rgb,
    scale: f32,
    dashed: bool,
) {
    draw_perf_series_alpha(surf, x, y, w, h, samples, span, max_val, col, scale, dashed, 40);
}

#[allow(clippy::too_many_arguments)]
fn draw_perf_series_alpha(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    samples: &[f32],
    span: usize,
    max_val: f32,
    col: Rgb,
    scale: f32,
    dashed: bool,
    fill_alpha: u8,
) {
    let span = span.max(2);
    let n = samples.len().min(span);
    if n >= 2 && max_val > 0.0 && w >= 4 && h >= 4 {
        let iw = (w - 2).max(2) as u32;
        let ih = (h - 2).max(2) as u32;
        if let Some(mut pm) = Pixmap::new(iw, ih) {
            let dx = (iw as f32) / (span - 1) as f32;
            let start = samples.len() - n;
            // When rendering 10x / 30m (up to 18,000 samples) into a narrow box, downsample
            // cleanly to <= 2 vertices per pixel while preserving the exact first & last points.
            let max_pts = (iw as usize * 2).max(2);
            let stride = if n > max_pts { (n / max_pts).max(1) } else { 1 };
            let mut area = PathBuilder::new();
            let mut line = PathBuilder::new();
            let mut first_x = 0.0f32;
            let mut last_x;
            let mut i = 0usize;
            loop {
                let px = (iw as f32) - ((n - 1 - i) as f32) * dx;
                // Peak-preserve within each stride bucket so short spikes never vanish at 10x/30m
                let v = if stride == 1 {
                    samples[start + i]
                } else {
                    let end_b = (i + stride).min(n);
                    let mut peak = samples[start + i];
                    for j in (i + 1)..end_b {
                        if samples[start + j] > peak {
                            peak = samples[start + j];
                        }
                    }
                    peak
                };
                let frac = (v / max_val).clamp(0.0, 1.0);
                let py = (ih as f32 - 1.0) - frac * (ih as f32 - 2.0);
                if i == 0 {
                    first_x = px;
                    area.move_to(px, py);
                    line.move_to(px, py);
                } else {
                    area.line_to(px, py);
                    line.line_to(px, py);
                }
                last_x = px;
                if i + 1 >= n {
                    break;
                }
                i = (i + stride).min(n - 1);
            }
            area.line_to(last_x, ih as f32);
            area.line_to(first_x, ih as f32);
            area.close();

            if !dashed && fill_alpha > 0 {
                if let Some(p) = area.finish() {
                    let mut paint = Paint::default();
                    paint.set_color(Color::from_rgba8(col.0, col.1, col.2, fill_alpha));
                    paint.anti_alias = false;
                    pm.fill_path(&p, &paint, tiny_skia::FillRule::Winding, Transform::identity(), None);
                }
            }
            if let Some(p) = line.finish() {
                let mut paint = Paint::default();
                paint.set_color(Color::from_rgba8(col.0, col.1, col.2, 255));
                paint.anti_alias = true;
                let mut stroke = Stroke {
                    width: (1.2 * scale).max(1.2),
                    ..Stroke::default()
                };
                if dashed {
                    stroke.dash = tiny_skia::StrokeDash::new(vec![4.0 * scale, 3.0 * scale], 0.0);
                }
                pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
            }
            // Alpha-composite premul tiny-skia pixmap over BGRA ShmSurface
            let src = pm.data();
            let bw = surf.width() as usize;
            let bh = surf.height() as usize;
            let dst = surf.pixels_mut();
            for py in 0..ih as usize {
                let dy = (y + 1) as usize + py;
                if dy >= bh { break; }
                for px in 0..iw as usize {
                    let dx_u = (x + 1) as usize + px;
                    if dx_u >= bw { break; }
                    let si = (py * iw as usize + px) * 4;
                    let a = src[si + 3] as u32;
                    if a == 0 { continue; }
                    let di = (dy * bw + dx_u) * 4;
                    if di + 2 < dst.len() {
                        let inv = 255 - a;
                        dst[di] = ((src[si + 2] as u32 * 255 + dst[di] as u32 * inv) / 255).min(255) as u8;
                        dst[di + 1] = ((src[si + 1] as u32 * 255 + dst[di + 1] as u32 * inv) / 255).min(255) as u8;
                        dst[di + 2] = ((src[si] as u32 * 255 + dst[di + 2] as u32 * inv) / 255).min(255) as u8;
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_scrollbar(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scroll_row: usize,
    total_rows: usize,
    vis_rows: usize,
    pal: &TmPalette,
    hover_xy: (i32, i32),
    hits: &mut Vec<HitRect>,
) -> Option<VScrollbar> {
    surf.fill_rect(x, y, w, h, pal.scroll_bg);
    if total_rows > vis_rows && h > 16 {
        let scale = (w as f32 / 17.0).max(1.0);
        let min_thumb = VScrollbar::min_thumb_px(w, h);
        let sb = VScrollbar::from_counts(
            x,
            y,
            w,
            h,
            vis_rows as i32,
            total_rows as i32,
            scroll_row as i32,
            min_thumb,
            w,
        )?;
        let hov = pt_in(hover_xy.0, hover_xy.1, x, sb.thumb_y, w, sb.thumb_h);
        if pal.modern {
            widgets::draw_scroll_thumb(surf, x + w / 6, sb.thumb_y + 2, w - w / 3, (sb.thumb_h - 4).max(4), &pal.tok, hov, scale);
        } else {
            surf.fill_rect(x + 1, sb.thumb_y, (w - 2).max(2), sb.thumb_h, if hov { pal.scroll_hover } else { pal.scroll_handle });
        }
        hits.push(HitRect {
            x,
            y,
            w,
            h,
            target: HitTarget::ScrollbarTrack,
        });
        return Some(sb);
    }
    None
}

/// Test helper: [`render_frame_into`] returning a newly allocated `Vec<HitRect>`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn render_frame_with(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    pal: &TmPalette,
    scale: f32,
) -> Vec<HitRect> {
    let mut hits: Vec<HitRect> = Vec::with_capacity(128);
    render_frame_into(surf, text, icons, tel, cfg, ui, pal, scale, &mut hits);
    hits
}

/// [`render_frame_with`] reusing a caller-provided hit-rect buffer (zero per-frame Vec allocation).
#[allow(clippy::too_many_arguments)]
pub fn render_frame_into(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    pal: &TmPalette,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let pal = *pal;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    hits.clear();
    ui.rendered_rows.clear();

    surf.fill_rect(0, 0, pw, ph, pal.bg);

    // Performance Summary View (`summary_mode == 1`: sidebar cards only) OR
    // Graph Summary View (`summary_mode == 2`: active live graph only, hiding chrome/sidebar/stats!)
    if !ui.fewer && ui.tab == MainTab::Performance && ui.summary_mode != 0 {
        render_performance(surf, text, tel, cfg, ui, &pal, 0, ph, scale, hits);
        return;
    }

    // -----------------------------------------------------------------
    // 1. Top Menu Bar (File | Options | View) — 24 logical px + crisp divider
    // -----------------------------------------------------------------
    let b1 = (scale.round() as i32).max(1);
    let menu_h = s(24);
    if pal.modern {
        // One Titanium Neon header block (menu bar + tab strip), no divider between them.
        surf.fill_rect(0, 0, pw, menu_h, pal.nav);
    } else {
        surf.fill_rect(0, 0, pw, menu_h, pal.bg);
        surf.fill_rect(0, menu_h - b1, pw, b1, pal.line);
    }
    let (ma, _, mlh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let mut mx = s(4);
    for (idx, key) in ["File", "Options", "View"].iter().enumerate() {
        let lbl = i18n::tr(key);
        let tw = text.measure_width(lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular);
        let mw = tw + s(16);
        let hov = ui.active_top_menu == Some(idx)
            || pt_in(ui.hover_xy.0, ui.hover_xy.1, mx, 0, mw, menu_h - b1);
        if hov && pal.modern {
            widgets::draw_hover_pill(surf, mx + s(1), s(2), mw - s(2), menu_h - s(4), pal.hover_soft, 6, scale);
        } else if hov {
            surf.fill_rect(mx, 0, mw, menu_h - b1, if pal.light { (0xcc, 0xe8, 0xff) } else { (0x41, 0x41, 0x41) });
        }
        surf.draw_text(text, mx + s(8), (menu_h - b1 - mlh) / 2 + ma, mx + mw, lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        hits.push(HitRect { x: mx, y: 0, w: mw, h: menu_h, target: HitTarget::Menu(idx) });
        mx += mw;
    }

    // -----------------------------------------------------------------
    // Fewer Details compact mode!
    // -----------------------------------------------------------------
    let foot_h = s(38);
    if ui.fewer {
        surf.fill_rect(0, menu_h, pw, 1, pal.line);
        let list_y = menu_h + s(4);
        let list_h = (ph - list_y - foot_h).max(1);
        let row_h = s(26);
        let mut y = list_y;
        let (ra, _, rlh) = text.line_metrics(9.5, scale * PT_TO_PX, FontRole::UiRegular);
        let apps: Vec<&ProcGroup> = tel.groups.iter().filter(|g| g.section == ProcSection::Apps).collect();
        let show_list: Vec<&ProcGroup> = if apps.is_empty() {
            tel.groups.iter().take(12).collect()
        } else {
            apps
        };
        let vis_rows = (list_h / row_h).max(1) as usize;
        ui.last_total_rows = show_list.len();
        ui.last_vis_rows = vis_rows;
        ui.rendered_rows = show_list
            .iter()
            .map(|g| Some(SelectableRow::Fewer(g.children.first().map(|c| c.pid).unwrap_or(0))))
            .collect();
        ui.scroll_row = ui.scroll_row.min(show_list.len().saturating_sub(vis_rows));
        for g in show_list.into_iter().skip(ui.scroll_row) {
            if y + row_h > list_y + list_h { break; }
            let pid = g.children.first().map(|c| c.pid).unwrap_or(0);
            let sel = ui.selected_pid == Some(pid);
            let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, y, pw, row_h);
            if sel {
                surf.fill_rect(0, y, pw, row_h, pal.sel_active);
            } else if hov {
                surf.fill_rect(0, y, pw, row_h, pal.hover);
            }
            draw_item_icon(
                surf,
                icons,
                &g.icon_key,
                &g.display_name,
                s(10),
                y + (row_h - s(16)) / 2,
                s(16),
                &pal,
            );
            let disp = i18n::tr_dyn(&g.display_name);
            surf.draw_text(text, s(34), y + (row_h - rlh) / 2 + ra, pw - s(16), &disp, 9.5, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            hits.push(HitRect { x: 0, y, w: pw, h: row_h, target: HitTarget::FewerRow(pid) });
            y += row_h;
        }
        render_footer(surf, text, &pal, cfg, ui, pw, ph, foot_h, scale, hits);
        return;
    }

    // -----------------------------------------------------------------
    // 2. Tab Strip (7 tabs) + Overflow `< | >` Scroll Buttons + Right-Aligned Search Box
    // -----------------------------------------------------------------
    let tab_y = menu_h;
    let tab_h = s(28);
    surf.fill_rect(0, tab_y, pw, tab_h, if pal.modern { pal.nav } else { pal.bg });
    surf.fill_rect(0, tab_y + tab_h - b1, pw, b1, pal.border);

    let (ta, _, tlh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let all_tabs = [
        MainTab::Processes,
        MainTab::Performance,
        MainTab::AppHistory,
        MainTab::Startup,
        MainTab::Users,
        MainTab::Details,
        MainTab::Services,
    ];
    let tab_widths: Vec<i32> = TAB_NAMES
        .iter()
        .map(|lbl| text.measure_width(i18n::tr(lbl), 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(20))
        .collect();
    let total_tabs_w: i32 = tab_widths.iter().sum::<i32>() + s(4);

    let search_w = if ui.tab.has_filter() {
        let want = s(170);
        if pw >= s(440) { want } else if pw >= s(320) { s(110) } else { 0 }
    } else {
        0
    };
    let search_reserve = if search_w > 0 { search_w + s(12) } else { s(4) };
    let avail_tabs_w = (pw - search_reserve).max(s(80));
    let tabs_overflow = total_tabs_w > avail_tabs_w;
    if !tabs_overflow {
        ui.tab_scroll = 0;
    } else {
        ui.tab_scroll = ui.tab_scroll.min(all_tabs.len().saturating_sub(1));
    }
    let arrow_btn_w = s(18);
    let arrows_total_w = if tabs_overflow { arrow_btn_w * 2 + s(2) } else { 0 };
    let tabs_clip_right = (pw - search_reserve - arrows_total_w).max(s(40));

    let mut tx = s(2);
    for (idx, t) in all_tabs.into_iter().enumerate().skip(ui.tab_scroll) {
        let lbl = i18n::tr(TAB_NAMES[idx]);
        let tw = tab_widths[idx];
        if tx >= tabs_clip_right {
            break;
        }
        let draw_w = tw.min(tabs_clip_right - tx);
        let act = ui.tab == t;
        let hov = !act && pt_in(ui.hover_xy.0, ui.hover_xy.1, tx, tab_y + s(2), draw_w, tab_h - s(2));
        let mut tab_ink = pal.text;
        if pal.modern {
            tab_ink = widgets::draw_tab_pill(surf, tx + s(1), tab_y + s(2), draw_w - s(2), tab_h - s(5), &pal.tok, act, hov, scale);
        } else if act {
            surf.fill_rect(tx, tab_y + s(2), draw_w, tab_h - s(2), pal.tab_sel);
            surf.fill_rect(tx, tab_y + s(2), draw_w, b1, pal.border);
            surf.fill_rect(tx, tab_y + s(2), b1, tab_h - s(2), pal.border);
            if tx + tw <= tabs_clip_right {
                surf.fill_rect(tx + draw_w - b1, tab_y + s(2), b1, tab_h - s(2), pal.border);
            }
            surf.fill_rect(tx + b1, tab_y + tab_h - b1, (draw_w - 2 * b1).max(1), b1, pal.tab_sel);
        } else if hov {
            surf.fill_rect(tx, tab_y + s(2), draw_w, tab_h - s(2) - b1, pal.hover_soft);
        }
        surf.draw_text(
            text,
            tx + s(10),
            tab_y + s(2) + (tab_h - s(2) - tlh) / 2 + ta,
            (tx + draw_w - s(2)).min(tabs_clip_right),
            lbl,
            9.0,
            scale * PT_TO_PX,
            FontRole::UiRegular,
            tab_ink,
        );
        hits.push(HitRect { x: tx, y: tab_y + s(2), w: draw_w, h: tab_h - s(2), target: HitTarget::Tab(t) });
        tx += tw;
    }

    if tabs_overflow {
        let ax = tabs_clip_right + s(1);
        let ay = tab_y + s(2);
        let ah = tab_h - s(3);
        let can_left = ui.tab_scroll > 0;
        let can_right = tx > tabs_clip_right || ui.tab_scroll + 1 < all_tabs.len();
        // Left `<` button
        let lhov = can_left && pt_in(ui.hover_xy.0, ui.hover_xy.1, ax, ay, arrow_btn_w, ah);
        if pal.modern {
            widgets::draw_button(surf, ax, ay, arrow_btn_w, ah, &pal.tok, ButtonKind::Subtle, WidgetState::hovered(lhov), scale);
        } else {
            surf.fill_rect(ax, ay, arrow_btn_w, ah, if lhov { pal.btn_hover } else { pal.btn_bg });
            surf.stroke_rect(ax, ay, arrow_btn_w, ah, 1, pal.border);
        }
        let lcol = if can_left { pal.text } else { pal.disabled };
        let lcx = ax + arrow_btn_w / 2;
        let lcy = ay + ah / 2;
        let tri = s(3).max(2);
        for d in 0..=tri {
            let h = d * 2 + 1;
            surf.fill_rect(lcx - tri / 2 + d, lcy - d, 1, h, lcol);
        }
        hits.push(HitRect { x: ax, y: ay, w: arrow_btn_w, h: ah, target: HitTarget::TabScrollLeft });
        // Right `>` button
        let rx_btn = ax + arrow_btn_w;
        let rhov = can_right && pt_in(ui.hover_xy.0, ui.hover_xy.1, rx_btn, ay, arrow_btn_w, ah);
        if pal.modern {
            widgets::draw_button(surf, rx_btn, ay, arrow_btn_w, ah, &pal.tok, ButtonKind::Subtle, WidgetState::hovered(rhov), scale);
        } else {
            surf.fill_rect(rx_btn, ay, arrow_btn_w, ah, if rhov { pal.btn_hover } else { pal.btn_bg });
            surf.stroke_rect(rx_btn, ay, arrow_btn_w, ah, 1, pal.border);
        }
        let rcol = if can_right { pal.text } else { pal.disabled };
        let rcx = rx_btn + arrow_btn_w / 2;
        for d in 0..=tri {
            let h = (tri - d) * 2 + 1;
            surf.fill_rect(rcx - tri / 2 + d, lcy - (tri - d), 1, h, rcol);
        }
        hits.push(HitRect { x: rx_btn, y: ay, w: arrow_btn_w, h: ah, target: HitTarget::TabScrollRight });
    }

    if search_w > 0 {
        let sx = pw - search_w - s(6);
        let sy = tab_y + s(2);
        let sh = tab_h - s(4);
        let has_query = !ui.search_text.is_empty();
        let clr_w = if has_query { sh.min(s(22)) } else { 0 };
        let clr_x = sx + search_w - clr_w - s(2);
        let (text_x, text_max_x, ink_col, hint_col) = if pal.modern {
            // Rounded Titanium Neon pill input.
            let st = WidgetState {
                focused: ui.search_focused,
                hovered: pt_in(ui.hover_xy.0, ui.hover_xy.1, sx, sy, search_w, sh),
                ..Default::default()
            };
            let (ink, hint) = widgets::draw_pill_input(surf, sx, sy, search_w, sh, &pal.tok, st, scale);
            let pad = (sh / 2).max(s(8));
            let tx = sx + pad;
            let tmax = if has_query { clr_x - s(2) } else { sx + search_w - pad };
            (tx, tmax.max(tx), ink, hint)
        } else {
            surf.fill_rect(sx, sy, search_w, sh, pal.field_bg);
            surf.stroke_rect(sx, sy, search_w, sh, 1, if ui.search_focused { pal.link } else { pal.btn_border });
            let tx = sx + s(6);
            let tmax = if has_query { clr_x - s(2) } else { sx + search_w - s(6) };
            (tx, tmax.max(tx), pal.text, pal.grey)
        };
        ui.search_text_x = text_x;
        ui.search_text_max_x = text_max_x;

        let baseline_y = sy + (sh - tlh) / 2 + ta;
        let caret_h = tlh.min((sh - s(4)).max(1)).max(s(10).min(sh));
        let caret_y = sy + (sh - caret_h) / 2;
        let caret_w = s(1).max(1);

        if !has_query {
            ui.search_view_start = 0;
            ui.search_cursor = 0;
            ui.search_sel_anchor = None;
            surf.draw_text(
                text,
                text_x,
                baseline_y,
                text_max_x,
                i18n::tr("Search name or PID"),
                9.0,
                scale * PT_TO_PX,
                FontRole::UiRegular,
                hint_col,
            );
            if ui.search_focused {
                surf.fill_rect(text_x, caret_y, caret_w, caret_h, ink_col);
            }
        } else {
            let char_len = ui.search_char_len();
            let cursor = ui.search_cursor.min(char_len);
            ui.search_cursor = cursor;
            let avail_w = (text_max_x - text_x).max(1);
            let full_w = text.measure_width(&ui.search_text, 9.0, scale * PT_TO_PX, FontRole::UiRegular);
            if full_w <= avail_w {
                ui.search_view_start = 0;
            } else {
                if cursor < ui.search_view_start {
                    ui.search_view_start = cursor;
                }
                while ui.search_view_start < cursor {
                    let b0 = char_to_byte_idx(&ui.search_text, ui.search_view_start);
                    let b1 = char_to_byte_idx(&ui.search_text, cursor);
                    let w = text.measure_width(
                        &ui.search_text[b0..b1],
                        9.0,
                        scale * PT_TO_PX,
                        FontRole::UiRegular,
                    );
                    if w <= (avail_w - caret_w - s(1)).max(1) {
                        break;
                    }
                    ui.search_view_start += 1;
                }
            }
            let view_start = ui.search_view_start.min(char_len);
            let vis_b0 = char_to_byte_idx(&ui.search_text, view_start);
            let vis = &ui.search_text[vis_b0..];
            let sel = ui.search_sel_range();

            if let Some((lo, hi)) = sel {
                let v_lo = lo.saturating_sub(view_start);
                let v_hi = hi.saturating_sub(view_start);
                if v_hi > v_lo {
                    let b_lo = char_to_byte_idx(vis, v_lo);
                    let b_hi = char_to_byte_idx(vis, v_hi);
                    let w0 = text.measure_width(&vis[..b_lo], 9.0, scale * PT_TO_PX, FontRole::UiRegular);
                    let w1 = text.measure_width(&vis[..b_hi], 9.0, scale * PT_TO_PX, FontRole::UiRegular);
                    let sel_x0 = (text_x + w0).min(text_max_x);
                    let sel_x1 = (text_x + w1).min(text_max_x);
                    let sel_bg = if pal.modern { pal.tok.accent } else { pal.link };
                    let sel_ink = if pal.modern {
                        pal.tok.accent_ink
                    } else {
                        nfua_common_rs::theme::contrast_ink(sel_bg)
                    };
                    if sel_x1 > sel_x0 {
                        surf.fill_rect(sel_x0, caret_y, sel_x1 - sel_x0, caret_h, sel_bg);
                    }
                    if b_lo > 0 && sel_x0 > text_x {
                        surf.draw_text(
                            text,
                            text_x,
                            baseline_y,
                            sel_x0,
                            &vis[..b_lo],
                            9.0,
                            scale * PT_TO_PX,
                            FontRole::UiRegular,
                            ink_col,
                        );
                    }
                    if sel_x1 > sel_x0 {
                        surf.draw_text(
                            text,
                            text_x + w0,
                            baseline_y,
                            sel_x1,
                            &vis[b_lo..b_hi],
                            9.0,
                            scale * PT_TO_PX,
                            FontRole::UiRegular,
                            sel_ink,
                        );
                    }
                    if b_hi < vis.len() && text_max_x > sel_x1 {
                        surf.draw_text(
                            text,
                            text_x + w1,
                            baseline_y,
                            text_max_x,
                            &vis[b_hi..],
                            9.0,
                            scale * PT_TO_PX,
                            FontRole::UiRegular,
                            ink_col,
                        );
                    }
                } else {
                    surf.draw_text(
                        text,
                        text_x,
                        baseline_y,
                        text_max_x,
                        vis,
                        9.0,
                        scale * PT_TO_PX,
                        FontRole::UiRegular,
                        ink_col,
                    );
                }
            } else {
                surf.draw_text(
                    text,
                    text_x,
                    baseline_y,
                    text_max_x,
                    vis,
                    9.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    ink_col,
                );
            }

            if ui.search_focused && cursor >= view_start {
                let b_cur = char_to_byte_idx(vis, cursor - view_start);
                let cur_w = text.measure_width(&vis[..b_cur], 9.0, scale * PT_TO_PX, FontRole::UiRegular);
                let caret_x = (text_x + cur_w).min((text_max_x - caret_w).max(text_x));
                surf.fill_rect(caret_x, caret_y, caret_w, caret_h, ink_col);
            }
        }
        hits.push(HitRect { x: sx, y: sy, w: search_w, h: sh, target: HitTarget::SearchBox });
        if has_query {
            let clr_hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, clr_x, sy, clr_w, sh);
            if clr_hov {
                if pal.modern {
                    widgets::draw_hover_pill(surf, clr_x, sy + s(2), clr_w, (sh - s(4)).max(1), pal.hover_soft, 999, scale);
                } else {
                    surf.fill_rect(clr_x, sy + s(1), clr_w, (sh - s(2)).max(1), pal.hover);
                }
            }
            let x_w = text.measure_width("×", 9.0, scale * PT_TO_PX, FontRole::UiRegular);
            let x_col = if clr_hov { pal.text } else { pal.dim };
            surf.draw_text(
                text,
                clr_x + ((clr_w - x_w) / 2).max(1),
                sy + (sh - tlh) / 2 + ta,
                clr_x + clr_w,
                "×",
                9.0,
                scale * PT_TO_PX,
                FontRole::UiRegular,
                x_col,
            );
            hits.push(HitRect { x: clr_x, y: sy, w: clr_w, h: sh, target: HitTarget::SearchClear });
        }
    }

    // -----------------------------------------------------------------
    // 3. Active Page Content
    // -----------------------------------------------------------------
    let body_y = tab_y + tab_h;
    let body_h = (ph - body_y - foot_h).max(1);
    match ui.tab {
        MainTab::Processes => render_processes(surf, text, icons, tel, cfg, ui, &pal, body_y, body_h, scale, hits),
        MainTab::Performance => render_performance(surf, text, tel, cfg, ui, &pal, body_y, body_h, scale, hits),
        MainTab::AppHistory => render_app_history(surf, text, icons, tel, ui, &pal, body_y, body_h, scale, hits),
        MainTab::Startup => render_startup(surf, text, icons, tel, ui, &pal, body_y, body_h, scale, hits),
        MainTab::Users => render_users(surf, text, icons, tel, cfg, ui, &pal, body_y, body_h, scale, hits),
        MainTab::Details => render_details(surf, text, icons, tel, ui, &pal, body_y, body_h, scale, hits),
        MainTab::Services => render_services(surf, text, tel, ui, &pal, body_y, body_h, scale, hits),
    }

    // -----------------------------------------------------------------
    // 4. Bottom Footer
    // -----------------------------------------------------------------
    render_footer(surf, text, &pal, cfg, ui, pw, ph, foot_h, scale, hits);
}

/// Sort quanta = the precision each column is shown with. Values that look
/// the same on screen compare equal, so the stable tie-break below decides
/// their order instead of sub-display jitter (0.012% vs 0.009% CPU) that
/// would reshuffle rows on every refresh tick.
pub(crate) const CPU_QUANTUM: f64 = 0.1; // "0.3%"
pub(crate) const MEM_KB_QUANTUM: f64 = 102.4; // "12.3 MB"
pub(crate) const DISK_BPS_QUANTUM: f64 = 0.1 * 1024.0 * 1024.0; // "0.1 MB/s"
pub(crate) const NET_BPS_QUANTUM: f64 = 0.1 * 1_000_000.0 / 8.0; // "0.1 Mbps"
pub(crate) const GPU_QUANTUM: f64 = 1.0; // "3%"

/// Compares two values by what the user sees (rounded to `quantum`).
pub(crate) fn cmp_shown(a: f64, b: f64, quantum: f64) -> std::cmp::Ordering {
    let qa = (a / quantum).round();
    let qb = (b / quantum).round();
    qa.partial_cmp(&qb).unwrap_or(std::cmp::Ordering::Equal)
}

pub(crate) fn directed(ord: std::cmp::Ordering, asc: bool) -> std::cmp::Ordering {
    if asc {
        ord
    } else {
        ord.reverse()
    }
}

/// Displayed status label for a process group (`"Suspended"`, `"Zombie"`, or `""` when running normally).
pub(crate) fn group_status_label(g: &ProcGroup) -> &'static str {
    if !g.children.is_empty() && g.children.iter().all(|c| c.status == "Suspended") {
        "Suspended"
    } else if g.children.iter().any(|c| c.status == "Zombie") {
        "Zombie"
    } else if g.children.iter().any(|c| c.status == "Suspended") {
        "Suspended"
    } else {
        ""
    }
}

/// Displayed status label for a single process row on the Processes tab.
pub(crate) fn proc_status_label(p: &ProcEntry) -> &'static str {
    match p.status.as_str() {
        "Suspended" => "Suspended",
        "Zombie" => "Zombie",
        _ => "",
    }
}

/// Footer pill of the chart span: `Span: 60s` / `Span: 5m`, Ukrainian `Проміжок: 60 с` / `5 хв`.
pub fn span_pill_label(span_secs: usize, uk: bool) -> String {
    match (span_secs < 120, uk) {
        (true, false) => format!("Span: {span_secs}s"),
        (false, false) => format!("Span: {}m", span_secs / 60),
        (true, true) => format!("Проміжок: {span_secs} с"),
        (false, true) => format!("Проміжок: {} хв", span_secs / 60),
    }
}

/// Format the X-axis time-span label directly from wall-clock `cfg.span` seconds.
pub fn fmt_span_label(span_secs: usize) -> String {
    if span_secs < 120 {
        format!("{span_secs} seconds")
    } else {
        format!("{} minutes", span_secs / 60)
    }
}

/// Primary sort key of a process group for the Processes / Users tabs.
pub(crate) fn cmp_group_metric(a: &ProcGroup, b: &ProcGroup, col: SortCol) -> std::cmp::Ordering {
    match col {
        SortCol::Status => group_status_label(a).cmp(group_status_label(b)),
        SortCol::Cpu => cmp_shown(a.cpu_pct as f64, b.cpu_pct as f64, CPU_QUANTUM),
        SortCol::Memory => cmp_shown(a.mem_kb as f64, b.mem_kb as f64, MEM_KB_QUANTUM),
        SortCol::Disk => cmp_shown(a.disk_bps, b.disk_bps, DISK_BPS_QUANTUM),
        SortCol::Network => cmp_shown(a.net_bps, b.net_bps, NET_BPS_QUANTUM),
        SortCol::Gpu => cmp_shown(a.gpu_pct as f64, b.gpu_pct as f64, GPU_QUANTUM),
        _ => cmp_group_name(a, b),
    }
}

/// Fixed tie-break (always A to Z, then by key) shared by every column.
pub(crate) fn cmp_group_name(a: &ProcGroup, b: &ProcGroup) -> std::cmp::Ordering {
    a.display_name
        .to_ascii_lowercase()
        .cmp(&b.display_name.to_ascii_lowercase())
        .then_with(|| a.key.cmp(&b.key))
}

fn push_group_and_tree<'a>(
    flat: &mut Vec<FlatProcRow<'a>>,
    g: &'a ProcGroup,
    ui: &UiState,
    q: &str,
) {
    let has_kids = g.children.len() > 1;
    let group_name_matched = !q.is_empty() && g.display_name.to_lowercase().contains(q);
    let auto_exp = proc_tree::group_should_auto_expand(&g.children, q);
    let expanded = has_kids && (ui.expanded_groups.contains(&g.key) || auto_exp);
    flat.push(FlatProcRow::Group { g, expanded });
    if expanded {
        let tree = ProcTree::build(&g.children, ui.sort_col, ui.sort_asc);
        let rows = tree.flatten(&ui.collapsed_pids, q, group_name_matched);
        for row in rows {
            flat.push(FlatProcRow::Child {
                group_key: g.key.as_str(),
                row,
            });
        }
    }
}

fn build_processes_flat<'a>(tel: &'a Telemetry, cfg: &TaskMgrConfig, ui: &UiState) -> Vec<FlatProcRow<'a>> {
    let q = ui.search_text.trim().to_lowercase();
    let filter_group = |g: &&ProcGroup| -> bool {
        if q.is_empty() {
            return true;
        }
        g.display_name.to_lowercase().contains(&q)
            || g.children.iter().any(|c| proc_tree::proc_matches_query(c, &q))
    };
    let cmp_group = |a: &&ProcGroup, b: &&ProcGroup| -> std::cmp::Ordering {
        directed(cmp_group_metric(a, b, ui.sort_col), ui.sort_asc).then_with(|| cmp_group_name(a, b))
    };

    let mut apps: Vec<&ProcGroup> = tel
        .groups
        .iter()
        .filter(|g| g.section == ProcSection::Apps && filter_group(g))
        .collect();
    let mut bgs: Vec<&ProcGroup> = tel
        .groups
        .iter()
        .filter(|g| g.section == ProcSection::Background && filter_group(g))
        .collect();
    let mut syss: Vec<&ProcGroup> = tel
        .groups
        .iter()
        .filter(|g| g.section == ProcSection::System && filter_group(g))
        .collect();
    apps.sort_by(cmp_group);
    bgs.sort_by(cmp_group);
    syss.sort_by(cmp_group);

    let mut flat: Vec<FlatProcRow> = Vec::with_capacity(apps.len() + bgs.len() + syss.len() + 16);
    if cfg.group_by_type {
        for (sec_idx, (title, sec, exp, list)) in [
            (
                format!("{} ({})", i18n::tr("Apps"), apps.len()),
                ProcSection::Apps,
                ui.apps_expanded,
                &apps,
            ),
            (
                format!("{} ({})", i18n::tr("Background processes"), bgs.len()),
                ProcSection::Background,
                ui.bg_expanded,
                &bgs,
            ),
            (
                format!("{} ({})", i18n::tr("System processes"), syss.len()),
                ProcSection::System,
                ui.sys_expanded,
                &syss,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            if sec_idx > 0 {
                // Clean vertical breathing room between Apps / Background / System matching C++ 1:1!
                flat.push(FlatProcRow::Spacer);
            }
            let effective_exp = exp || (!q.is_empty() && !list.is_empty());
            flat.push(FlatProcRow::Section {
                title,
                section: sec,
                expanded: effective_exp,
            });
            if effective_exp {
                for g in list {
                    push_group_and_tree(&mut flat, g, ui, &q);
                }
            }
        }
    } else {
        let mut all = apps;
        all.extend(bgs);
        all.extend(syss);
        all.sort_by(cmp_group);
        for g in all {
            push_group_and_tree(&mut flat, g, ui, &q);
        }
    }
    flat
}

#[allow(clippy::too_many_arguments)]
fn render_processes(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let sb_w = s(17);
    let table_w = (pw - sb_w).max(s(320));

    let layout = compute_table_layout(ui, TableKind::Processes, table_w, scale);
    let x_name = layout.xs[0];
    let c_name = layout.ws[0];
    let x_status = layout.xs[1];
    let c_status = layout.ws[1];
    let x_cpu = layout.xs[2];
    let c_cpu = layout.ws[2];
    let x_mem = layout.xs[3];
    let c_mem = layout.ws[3];
    let x_disk = layout.xs[4];
    let c_disk = layout.ws[4];
    let x_net = layout.xs[5];
    let c_net = layout.ws[5];
    let x_gpu = layout.xs[6];
    let c_gpu = layout.ws[6];
    let x_geng = layout.xs[7];
    let c_geng = layout.ws[7];
    let x_pwr = layout.xs[8];
    let c_pwr = layout.ws[8];
    let x_trd = layout.xs[9];
    let c_trd = layout.ws[9];

    // 2-row tall header (46 logical px) with aggregate totals!
    let hdr_h = s(46);
    surf.fill_rect(0, body_y, pw, hdr_h, pal.bg);
    surf.fill_rect(0, body_y + hdr_h - 1, pw, 1, pal.line);

    let (ba, _, _) = text.line_metrics(12.0, scale * PT_TO_PX, FontRole::UiRegular);
    let (la, _, _) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let cpu_tot = format!("{}%", tel.cpu_pct.round() as u32);
    let mem_tot = format!("{}%", tel.total_mem_pct());
    let disk_tot = format!("{}%", tel.total_disk_pct());
    let net_tot = format!("{}%", tel.total_net_pct());
    let gpu_tot = format!("{}%", tel.total_gpu_pct());

    type ProcColSpec<'a> = (i32, i32, &'a str, Option<&'a str>, bool, Option<SortCol>);
    let cols: [ProcColSpec<'_>; 10] = [
        (x_name, c_name, i18n::tr("Name"), None, false, Some(SortCol::Name)),
        (x_status, c_status, i18n::tr("Status"), None, false, Some(SortCol::Status)),
        (x_cpu, c_cpu, i18n::tr("CPU"), Some(cpu_tot.as_str()), true, Some(SortCol::Cpu)),
        (x_mem, c_mem, i18n::tr("Memory"), Some(mem_tot.as_str()), true, Some(SortCol::Memory)),
        (x_disk, c_disk, i18n::tr("Disk"), Some(disk_tot.as_str()), true, Some(SortCol::Disk)),
        (x_net, c_net, i18n::tr("Network"), Some(net_tot.as_str()), true, Some(SortCol::Network)),
        (x_gpu, c_gpu, i18n::tr("GPU"), Some(gpu_tot.as_str()), true, Some(SortCol::Gpu)),
        (x_geng, c_geng, i18n::tr("GPU engine"), None, false, None),
        (x_pwr, c_pwr, i18n::tr("Power usage"), None, false, None),
        (x_trd, c_trd, i18n::tr("Power usage trend"), None, false, None),
    ];

    for (col_idx, (cx, cw, title, tot, right_align, sort_col)) in cols.iter().copied().enumerate() {
        if cw <= 0 {
            continue;
        }
        if let Some((vx, vw)) = clip_rect_x(cx, cw, 0, table_w) {
            let hov = ui.hover_col_divider.is_none()
                && ui.active_col_drag.is_none()
                && pt_in(ui.hover_xy.0, ui.hover_xy.1, vx, body_y, vw, hdr_h);
            if hov {
                let hw = if cx + cw <= table_w { (vw - 1).max(0) } else { vw };
                surf.fill_rect(vx, body_y, hw, hdr_h - 1, pal.hover_soft);
            }
            if sort_col == Some(ui.sort_col) {
                let chev_x = cx + cw / 2;
                if chev_x > s(4) && chev_x < table_w - s(4) {
                    draw_chevron(
                        surf,
                        chev_x,
                        body_y + s(5),
                        s(6),
                        if ui.sort_asc { 2 } else { 1 },
                        pal.grey,
                    );
                }
            }
            if let Some(t) = tot {
                draw_cell_text_right(
                    surf,
                    text,
                    cx + cw - s(7),
                    body_y + s(8) + ba,
                    cx + s(2),
                    cx + cw - s(2),
                    table_w,
                    t,
                    12.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            if right_align {
                draw_cell_text_right(
                    surf,
                    text,
                    cx + cw - s(7),
                    body_y + s(28) + la,
                    cx + s(2),
                    cx + cw - s(2),
                    table_w,
                    title,
                    9.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.dim,
                );
            } else {
                draw_cell_text_left(
                    surf,
                    text,
                    cx + s(6),
                    body_y + s(28) + la,
                    cx + cw - s(4),
                    table_w,
                    title,
                    9.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.dim,
                );
            }
            if let Some(sc) = sort_col {
                hits.push(HitRect {
                    x: vx,
                    y: body_y,
                    w: vw,
                    h: hdr_h,
                    target: HitTarget::SortCol(sc),
                });
            } else {
                hits.push(HitRect {
                    x: vx,
                    y: body_y,
                    w: vw,
                    h: hdr_h,
                    target: HitTarget::ColHeader {
                        tab: TableKind::Processes,
                        col: col_idx,
                    },
                });
            }
        }
        draw_col_divider_line(
            surf,
            ui,
            pal,
            TableKind::Processes,
            col_idx,
            cx + cw,
            body_y,
            hdr_h,
            table_w,
        );
    }
    push_col_divider_hits(
        TableKind::Processes,
        &layout,
        body_y,
        hdr_h,
        table_w,
        scale,
        hits,
    );

    let flat = build_processes_flat(tel, cfg, ui);

    let hsb_h = if layout.has_hscroll { s(17) } else { 0 };
    let list_y = body_y + hdr_h;
    let list_h = (body_h - hdr_h - hsb_h).max(1);
    let row_h = s(22);
    let vis_rows = (list_h / row_h).max(1) as usize;
    let total_rows = flat.len();
    ui.last_total_rows = total_rows;
    ui.last_vis_rows = vis_rows;
    ui.rendered_rows = flat
        .iter()
        .map(|row| match row {
            FlatProcRow::Spacer | FlatProcRow::Section { .. } => None,
            FlatProcRow::Group { g, .. } => Some(SelectableRow::ProcGroup {
                key: g.key.clone(),
                pid: g.children.first().map(|c| c.pid).unwrap_or(0),
                expandable: g.children.len() > 1,
            }),
            FlatProcRow::Child { group_key, row } => Some(SelectableRow::ProcChild {
                pid: row.proc.pid,
                group_key: (*group_key).to_string(),
                parent_pid: row.parent_pid,
                has_children: row.has_children,
            }),
        })
        .collect();
    reconcile_processes_selection(tel, ui);
    ui.scroll_track_y = list_y;
    ui.scroll_track_h = list_h;
    ui.hscroll_track_x = 0;
    ui.hscroll_track_w = table_w;
    let min_thumb_px = VScrollbar::min_thumb_px(sb_w, list_h);
    let pre_sb = VScrollbar::from_counts(
        table_w,
        list_y,
        sb_w,
        list_h,
        vis_rows as i32,
        total_rows as i32,
        ui.scroll_row as i32,
        min_thumb_px,
        sb_w,
    );
    let mut scroll_clamped = ui.scroll_row as i32;
    VScrollbar::clamp_to_optional(&mut scroll_clamped, pre_sb.as_ref());
    ui.scroll_row = scroll_clamped.max(0) as usize;

    let (ra, _, rlh) = text.line_metrics(9.2, scale * PT_TO_PX, FontRole::UiRegular);
    let (sa, _, slh) = text.line_metrics(10.0, scale * PT_TO_PX, FontRole::UiRegular);
    let (ba_b, _, blh_b) = text.line_metrics(8.2, scale * PT_TO_PX, FontRole::UiRegular);
    let mem_tot_kb = (tel.mem_total_kb.max(1)) as f64;
    let name_col_r = (x_name + c_name).min(table_w);
    let guide_col = mix_rgb(pal.bg, pal.border, if pal.light { 0.72 } else { 0.58 });
    let badge_bg = if pal.light {
        mix_rgb(pal.bg, pal.border, 0.28)
    } else {
        mix_rgb(pal.bg, pal.border, 0.45)
    };
    let badge_bdr = mix_rgb(pal.bg, pal.border, if pal.light { 0.85 } else { 0.75 });
    let badge_pad_x = s(5).max(3);
    let badge_gap = s(5).max(3);
    let badge_h = (blh_b + s(4)).min(row_h - s(4)).max(blh_b);

    for (slot, row) in flat.iter().skip(ui.scroll_row).take(vis_rows + 1).enumerate() {
        let ry = list_y + (slot as i32) * row_h;
        if ry >= list_y + list_h {
            break;
        }
        let rh = row_h.min(list_y + list_h - ry);
        let base_y = ry + (row_h - rlh) / 2 + ra;
        match row {
            FlatProcRow::Spacer => {}
            FlatProcRow::Section {
                title,
                section,
                expanded,
            } => {
                draw_chevron(
                    surf,
                    s(12),
                    ry + row_h / 2,
                    s(6),
                    if *expanded { 1 } else { 0 },
                    pal.blue,
                );
                draw_cell_text_left(
                    surf,
                    text,
                    s(24),
                    ry + (row_h - slh) / 2 + sa,
                    table_w - s(8),
                    table_w,
                    title,
                    10.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.blue,
                );
                hits.push(HitRect {
                    x: 0,
                    y: ry,
                    w: table_w,
                    h: rh,
                    target: HitTarget::SectionToggle(*section),
                });
            }
            FlatProcRow::Group { g, expanded } => {
                let first_pid = g.children.first().map(|c| c.pid).unwrap_or(0);
                let sel = ui.selected_proc_key.as_deref() == Some(g.key.as_str());
                let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, table_w, rh);
                if let Some((bx, bw)) = clip_rect_x(x_name, c_name + c_status, 0, table_w) {
                    if sel {
                        surf.fill_rect(bx, ry, bw, rh, pal.sel_active);
                    } else if hov {
                        surf.fill_rect(bx, ry, bw, rh, pal.hover);
                    }
                }
                let chev_x = x_name + s(12);
                if g.children.len() > 1 {
                    let tri_sz = (6.5 * scale).max(6.0);
                    if chev_x - s(5) >= 0 && chev_x + s(5) < name_col_r {
                        draw_disclosure_triangle(
                            surf,
                            chev_x as f32,
                            (ry + row_h / 2) as f32,
                            tri_sz,
                            *expanded,
                            pal.grey,
                        );
                    }
                    if let Some((chx, chw)) = clip_rect_x(x_name, s(24), 0, name_col_r) {
                        hits.push(HitRect {
                            x: chx,
                            y: ry,
                            w: chw,
                            h: rh,
                            target: HitTarget::GroupChevron(g.key.clone()),
                        });
                    }
                }
                let ic_x = x_name + s(22);
                let ic_sz = s(16);
                if ic_x + ic_sz > 0 && ic_x + ic_sz <= name_col_r {
                    draw_item_icon(surf, icons, &g.icon_key, &g.display_name, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
                }
                let gname = i18n::tr_dyn(&g.display_name);
                let name_x0 = x_name + s(44);
                let name_limit_x = (x_status - s(6)).min(name_col_r - s(4));
                if g.children.len() > 1 {
                    let badge_txt = format!("({})", g.children.len());
                    let name_w = text.measure_width(&gname, 9.2, scale * PT_TO_PX, FontRole::UiRegular);
                    let badge_tw = text.measure_width(&badge_txt, 8.2, scale * PT_TO_PX, FontRole::UiRegular);
                    let nb = proc_tree::layout_name_and_badge(
                        name_x0,
                        name_limit_x,
                        name_w,
                        badge_tw,
                        badge_pad_x,
                        badge_gap,
                        s(28),
                    );
                    draw_cell_text_left(
                        surf,
                        text,
                        name_x0,
                        base_y,
                        nb.name_max_x,
                        table_w,
                        &gname,
                        9.2,
                        scale * PT_TO_PX,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    if let Some((bx, bw)) = nb.badge_rect {
                        if let Some((cbx, cbw)) = clip_rect_x(bx, bw, 0, name_col_r) {
                            let by = ry + (row_h - badge_h) / 2;
                            surf.fill_rect(cbx, by, cbw, badge_h, badge_bg);
                            surf.stroke_rect(cbx, by, cbw, badge_h, 1, badge_bdr);
                            let b_base_y = by + (badge_h - blh_b) / 2 + ba_b;
                            draw_cell_text_left(
                                surf,
                                text,
                                nb.badge_text_x,
                                b_base_y,
                                bx + bw - badge_pad_x + 2,
                                name_col_r,
                                &badge_txt,
                                8.2,
                                scale * PT_TO_PX,
                                FontRole::UiRegular,
                                pal.dim,
                            );
                        }
                    }
                } else {
                    draw_cell_text_left(
                        surf,
                        text,
                        name_x0,
                        base_y,
                        name_limit_x,
                        table_w,
                        &gname,
                        9.2,
                        scale * PT_TO_PX,
                        FontRole::UiRegular,
                        pal.text,
                    );
                }
                let g_st = group_status_label(g);
                if !g_st.is_empty() && c_status > 0 {
                    let st_disp = i18n::tr_dyn(g_st);
                    draw_cell_text_left(
                        surf,
                        text,
                        x_status + s(6),
                        base_y,
                        x_cpu - s(4),
                        table_w,
                        &st_disp,
                        9.0,
                        scale * PT_TO_PX,
                        FontRole::UiRegular,
                        pal.dim,
                    );
                }

                // Heat-map cells (1px right & bottom gap exactly like proctree.cpp line 747!)
                let heat_cells: [(i32, i32, f64, String, bool); 7] = [
                    (x_cpu, c_cpu, g.cpu_pct as f64 / 50.0, crate::telemetry::loc_units(format!("{:.1}%", g.cpu_pct)), true),
                    (x_mem, c_mem, (g.mem_kb as f64 / mem_tot_kb) * 4.0, crate::telemetry::loc_units(format!("{:.1} MB", g.mem_kb as f64 / 1024.0)), true),
                    (x_disk, c_disk, g.disk_bps / (60.0 * 1024.0 * 1024.0), crate::telemetry::loc_units(format!("{:.1} MB/s", g.disk_bps / (1024.0 * 1024.0))), true),
                    (x_net, c_net, g.net_bps / (6.0 * 1024.0 * 1024.0), fmt_net_col(g.net_bps, cfg.net_unit), true),
                    (x_gpu, c_gpu, g.gpu_pct as f64 / 70.0, format!("{}%", g.gpu_pct.round() as u32), true),
                    (x_pwr, c_pwr, power_heat(g.power_score), i18n::tr(fmt_power_label(g.power_score)).into(), false),
                    (x_trd, c_trd, power_heat(g.power_trend_score), i18n::tr(fmt_power_label(g.power_trend_score)).into(), false),
                ];
                // GPU engine column (0 heat base)
                let ge_bg = pal.heat_mod(pal.heat(0.0), sel, hov);
                if let Some((gx, gw)) = clip_rect_x(x_geng, (c_geng - 1).max(0), 0, table_w) {
                    surf.fill_rect(gx, ry, gw, (rh - 1).max(1), ge_bg);
                }
                if !g.gpu_engine.is_empty() {
                    let ge_disp = i18n::tr_dyn(&g.gpu_engine);
                    draw_cell_text_left(
                        surf,
                        text,
                        x_geng + s(6),
                        base_y,
                        x_pwr - s(4),
                        table_w,
                        &ge_disp,
                        9.0,
                        scale * PT_TO_PX,
                        FontRole::UiRegular,
                        pal.text,
                    );
                }
                for (cx, cw, hf, val, ralign) in heat_cells {
                    if cw <= 1 {
                        continue;
                    }
                    let cell_bg = pal.heat_mod(pal.heat(hf), sel, hov);
                    if let Some((bx, bw)) = clip_rect_x(cx, cw - 1, 0, table_w) {
                        surf.fill_rect(bx, ry, bw, (rh - 1).max(1), cell_bg);
                    }
                    if ralign {
                        draw_cell_text_right(
                            surf,
                            text,
                            cx + cw - s(7),
                            base_y,
                            cx + s(2),
                            cx + cw - s(2),
                            table_w,
                            &val,
                            9.2,
                            scale * PT_TO_PX,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    } else {
                        draw_cell_text_left(
                            surf,
                            text,
                            cx + s(6),
                            base_y,
                            cx + cw - s(4),
                            table_w,
                            &val,
                            9.0,
                            scale * PT_TO_PX,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    }
                }
                let row_hit_x = (x_name + s(24)).max(0).min(table_w);
                if table_w > row_hit_x {
                    hits.push(HitRect {
                        x: row_hit_x,
                        y: ry,
                        w: table_w - row_hit_x,
                        h: rh,
                        target: HitTarget::ProcRow {
                            key: g.key.clone(),
                            pid: first_pid,
                        },
                    });
                }
            }
            FlatProcRow::Child { row: tr, .. } => {
                let c = tr.proc;
                let sel = ui.selected_pid == Some(c.pid) && ui.selected_proc_key.is_none();
                let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, table_w, rh);
                if let Some((bx, bw)) = clip_rect_x(x_name, c_name + c_status, 0, table_w) {
                    if sel {
                        surf.fill_rect(bx, ry, bw, rh, pal.sel_active);
                    } else if hov {
                        surf.fill_rect(bx, ry, bw, rh, pal.hover);
                    }
                }

                // Subtle 1 phys px hairline tree guides + responsive depth indentation.
                let indent_step = s(14).max(10);
                let max_indent = (c_name - s(88)).max(0);
                let clamped_depth = tr.depth.min(8);
                let base_guide_x = x_name + s(18);
                let mid_y = ry + row_h / 2;

                // Vertical trunk lines for continuing ancestors (1 phys px wide).
                for d in 0..clamped_depth {
                    if (tr.ancestor_guides_mask & (1u64 << d)) != 0 {
                        let gx = base_guide_x + ((d as i32) * indent_step).min(max_indent);
                        if gx >= 0 && gx < name_col_r {
                            surf.fill_rect(gx, ry, 1, rh, guide_col);
                        }
                    }
                }
                // Current node connector: vertical stem + 1 phys px horizontal branch.
                let cur_gx = base_guide_x + ((clamped_depth as i32) * indent_step).min(max_indent);
                let stem_h = if tr.is_last_sibling {
                    (mid_y - ry + 1).clamp(1, rh)
                } else {
                    rh
                };
                if cur_gx >= 0 && cur_gx < name_col_r {
                    surf.fill_rect(cur_gx, ry, 1, stem_h, guide_col);
                }
                let branch_len = s(8).max(5);
                if let Some((hx, hw)) = clip_rect_x(cur_gx, branch_len, 0, name_col_r) {
                    if mid_y >= ry && mid_y < ry + rh {
                        surf.fill_rect(hx, mid_y, hw, 1, guide_col);
                    }
                }

                let mut cursor_x = cur_gx + branch_len + s(2);
                let mut child_chev_hit: Option<(i32, i32)> = None;
                if tr.has_children {
                    let chev_cx = cursor_x + s(5);
                    let tri_sz = (6.0 * scale).max(5.5);
                    if chev_cx - s(4) >= 0 && chev_cx + s(4) < name_col_r {
                        draw_disclosure_triangle(
                            surf,
                            chev_cx as f32,
                            mid_y as f32,
                            tri_sz,
                            tr.expanded,
                            pal.grey,
                        );
                    }
                    if let Some((chx, chw)) = clip_rect_x(cursor_x - s(2), s(16), 0, name_col_r) {
                        child_chev_hit = Some((chx, chw));
                    }
                    cursor_x += s(14);
                }

                let ic_x = cursor_x;
                let ic_sz = s(14);
                if ic_x + ic_sz > 0 && ic_x + ic_sz <= name_col_r {
                    draw_generic_app_icon(surf, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
                }
                let text_x0 = ic_x + ic_sz + s(5);
                let name_limit_x = (x_status - s(6)).min(name_col_r - s(4));
                let child_lbl = format!("{} ({})", c.name, c.pid);
                if tr.has_children {
                    let badge_txt = format!("({})", tr.descendant_count);
                    let name_w = text.measure_width(&child_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular);
                    let badge_tw = text.measure_width(&badge_txt, 8.2, scale * PT_TO_PX, FontRole::UiRegular);
                    let nb = proc_tree::layout_name_and_badge(
                        text_x0,
                        name_limit_x,
                        name_w,
                        badge_tw,
                        badge_pad_x,
                        badge_gap,
                        s(24),
                    );
                    draw_cell_text_left(
                        surf,
                        text,
                        text_x0,
                        base_y,
                        nb.name_max_x,
                        table_w,
                        &child_lbl,
                        9.0,
                        scale * PT_TO_PX,
                        FontRole::UiRegular,
                        if tr.matched_search { pal.text } else { pal.dim },
                    );
                    if let Some((bx, bw)) = nb.badge_rect {
                        if let Some((cbx, cbw)) = clip_rect_x(bx, bw, 0, name_col_r) {
                            let by = ry + (row_h - badge_h) / 2;
                            surf.fill_rect(cbx, by, cbw, badge_h, badge_bg);
                            surf.stroke_rect(cbx, by, cbw, badge_h, 1, badge_bdr);
                            let b_base_y = by + (badge_h - blh_b) / 2 + ba_b;
                            draw_cell_text_left(
                                surf,
                                text,
                                nb.badge_text_x,
                                b_base_y,
                                bx + bw - badge_pad_x + 2,
                                name_col_r,
                                &badge_txt,
                                8.2,
                                scale * PT_TO_PX,
                                FontRole::UiRegular,
                                pal.dim,
                            );
                        }
                    }
                } else {
                    draw_cell_text_left(
                        surf,
                        text,
                        text_x0,
                        base_y,
                        name_limit_x,
                        table_w,
                        &child_lbl,
                        9.0,
                        scale * PT_TO_PX,
                        FontRole::UiRegular,
                        if tr.matched_search { pal.text } else { pal.dim },
                    );
                }

                let c_st = proc_status_label(c);
                if !c_st.is_empty() && c_status > 0 {
                    let st_disp = i18n::tr_dyn(c_st);
                    draw_cell_text_left(
                        surf,
                        text,
                        x_status + s(6),
                        base_y,
                        x_cpu - s(4),
                        table_w,
                        &st_disp,
                        8.8,
                        scale * PT_TO_PX,
                        FontRole::UiRegular,
                        pal.dim,
                    );
                }
                let ge_bg = pal.heat_mod(pal.heat(0.0), sel, hov);
                if let Some((gx, gw)) = clip_rect_x(x_geng, (c_geng - 1).max(0), 0, table_w) {
                    surf.fill_rect(gx, ry, gw, (rh - 1).max(1), ge_bg);
                }
                if !c.gpu_engine.is_empty() {
                    let ge_disp = i18n::tr_dyn(&c.gpu_engine);
                    draw_cell_text_left(
                        surf,
                        text,
                        x_geng + s(6),
                        base_y,
                        x_pwr - s(4),
                        table_w,
                        &ge_disp,
                        8.8,
                        scale * PT_TO_PX,
                        FontRole::UiRegular,
                        pal.text,
                    );
                }
                for (cx, cw, hf, val, ralign) in [
                    (x_cpu, c_cpu, tr.display_cpu_pct as f64 / 50.0, crate::telemetry::loc_units(format!("{:.1}%", tr.display_cpu_pct)), true),
                    (x_mem, c_mem, (tr.display_mem_kb as f64 / mem_tot_kb) * 4.0, crate::telemetry::loc_units(format!("{:.1} MB", tr.display_mem_kb as f64 / 1024.0)), true),
                    (x_disk, c_disk, tr.display_disk_bps / (60.0 * 1024.0 * 1024.0), crate::telemetry::loc_units(format!("{:.1} MB/s", tr.display_disk_bps / (1024.0 * 1024.0))), true),
                    (x_net, c_net, tr.display_net_bps / (6.0 * 1024.0 * 1024.0), fmt_net_col(tr.display_net_bps, cfg.net_unit), true),
                    (x_gpu, c_gpu, tr.display_gpu_pct as f64 / 70.0, format!("{}%", tr.display_gpu_pct.round() as u32), true),
                    (x_pwr, c_pwr, power_heat(tr.display_power_score), i18n::tr(fmt_power_label(tr.display_power_score)).into(), false),
                    (x_trd, c_trd, power_heat(tr.display_power_trend_score), i18n::tr(fmt_power_label(tr.display_power_trend_score)).into(), false),
                ] {
                    if cw <= 1 {
                        continue;
                    }
                    let cell_bg = pal.heat_mod(pal.heat(hf), sel, hov);
                    if let Some((bx, bw)) = clip_rect_x(cx, cw - 1, 0, table_w) {
                        surf.fill_rect(bx, ry, bw, (rh - 1).max(1), cell_bg);
                    }
                    if ralign {
                        draw_cell_text_right(
                            surf,
                            text,
                            cx + cw - s(7),
                            base_y,
                            cx + s(2),
                            cx + cw - s(2),
                            table_w,
                            &val,
                            9.0,
                            scale * PT_TO_PX,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    } else {
                        draw_cell_text_left(
                            surf,
                            text,
                            cx + s(6),
                            base_y,
                            cx + cw - s(4),
                            table_w,
                            &val,
                            8.8,
                            scale * PT_TO_PX,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    }
                }
                hits.push(HitRect {
                    x: 0,
                    y: ry,
                    w: table_w,
                    h: rh,
                    target: HitTarget::DetailRow { pid: c.pid },
                });
                // Push child disclosure chevron hit rect AFTER row so reverse hit_at prioritizes it.
                if let Some((chx, chw)) = child_chev_hit {
                    hits.push(HitRect {
                        x: chx,
                        y: ry,
                        w: chw,
                        h: rh,
                        target: HitTarget::ProcTreeChevron(c.pid),
                    });
                }
            }
        }
    }

    ui.last_vscroll = draw_scrollbar(
        surf,
        table_w,
        list_y,
        sb_w,
        list_h,
        ui.scroll_row,
        total_rows,
        vis_rows,
        pal,
        ui.hover_xy,
        hits,
    );
    if layout.has_hscroll {
        draw_hscrollbar(
            surf,
            0,
            list_y + list_h,
            table_w,
            hsb_h,
            ui.h_scroll,
            layout.total_w_log,
            layout.view_w_log,
            pal,
            ui.hover_xy,
            hits,
        );
        surf.fill_rect(table_w, list_y + list_h, sb_w, hsb_h, pal.scroll_bg);
    }
}

/// Draw the CPU Overall or Logical Processors grid (shared between normal view and Graph Summary View).
#[allow(clippy::too_many_arguments)]
fn draw_cpu_graph_area(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    pal: &TmPalette,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    span: usize,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    if !cfg.cpu_per_core {
        let data = tel.cpu_hist.slice_last(span);
        draw_perf_graph(surf, pal, rx, ry, rw, rh, &data, span, 100.0, pal.cpu, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
        if cfg.show_kernel_times {
            let kdata = tel.cpu_kernel_hist.slice_last(span);
            draw_perf_series_alpha(surf, rx, ry, rw, rh, &kdata, span, 100.0, pal.cpu_kernel, scale, false, 76);
            pal.frame_box(surf, rx, ry, rw, rh, 1, pal.cpu, scale);
        }
        hits.push(HitRect { x: rx, y: ry, w: rw, h: rh, target: HitTarget::PerfGraphArea });
        return;
    }

    // Logical Processors mini-graph grid matching C++ `CoreGrid::paintEvent` (`perfwidgets.cpp:228-259`):
    // balanced symmetric columns with zero orphan tiles for 4/8/12/16/24/32/64 cores!
    let n = tel.core_hists.len().max(1);
    let cols = match n {
        1 => 1,
        2 => 2,
        3..=4 => 2,
        5..=6 => 3,
        7..=8 => 4,
        9 => 3,
        10..=16 => 4,
        17..=20 => 5,
        21..=24 => 6,
        25..=32 => 8,
        _ => ((n as f64).sqrt().ceil() as usize).clamp(1, n),
    };
    let rows = n.div_ceil(cols).max(1);
    let gap = s(4).max(2);
    let cw = ((rw - gap * (cols as i32 - 1)) / cols as i32).max(s(16));
    let ch = ((rh - gap * (rows as i32 - 1)) / rows as i32).max(s(14));
    let (ba, _, _) = text.line_metrics(7.8, scale * PT_TO_PX, FontRole::UiRegular);

    let mut p_idx = 0usize;
    let mut e_idx = 0usize;
    for i in 0..n {
        let col_i = (i % cols) as i32;
        let row_i = (i / cols) as i32;
        let gx = rx + col_i * (cw + gap);
        let gy = ry + row_i * (ch + gap);
        let w = if col_i + 1 == cols as i32 { (rx + rw - gx).max(cw) } else { cw };
        let h = if row_i + 1 == rows as i32 { (ry + rh - gy).max(ch) } else { ch };

        let cdata = tel
            .core_hists
            .get(i)
            .map(|r| r.slice_last(span))
            .unwrap_or_default();
        draw_perf_graph(surf, pal, gx, gy, w, h, &cdata, span, 100.0, pal.cpu, pal.graph_bg, 2, 4, tel.tick_phase, scale, false);
        if cfg.show_kernel_times {
            if let Some(kr) = tel.core_kernel_hists.get(i) {
                let kdata = kr.slice_last(span);
                draw_perf_series_alpha(surf, gx, gy, w, h, &kdata, span, 100.0, pal.cpu_kernel, scale, false, 80);
                pal.frame_box(surf, gx, gy, w, h, 1, pal.cpu, scale);
            }
        }

        // Core label badge (`CPU 0 (P)` / `CPU 8 (E)` on hybrid CPUs, `CPU 0` on homogeneous)
        let kind = tel
            .cpu_meta
            .core_kinds
            .get(i)
            .copied()
            .unwrap_or(CpuKind::Standard);
        let badge = if tel.cpu_meta.is_hybrid {
            match kind {
                CpuKind::Performance => {
                    let lbl = if w >= s(68) {
                        format!("CPU {i} (P)")
                    } else {
                        format!("P{p_idx}")
                    };
                    p_idx += 1;
                    lbl
                }
                CpuKind::Efficiency => {
                    let lbl = if w >= s(68) {
                        format!("CPU {i} (E)")
                    } else {
                        format!("E{e_idx}")
                    };
                    e_idx += 1;
                    lbl
                }
                CpuKind::Standard => format!("CPU {i}"),
            }
        } else if w >= s(52) {
            format!("CPU {i}")
        } else {
            format!("{i}")
        };
        if !badge.is_empty() && h >= s(16) {
            surf.draw_text(
                text,
                gx + s(4),
                gy + s(2) + ba,
                gx + w - s(3),
                &badge,
                7.8,
                scale * PT_TO_PX,
                FontRole::UiRegular,
                pal.grey,
            );
        }
    }
    hits.push(HitRect { x: rx, y: ry, w: rw, h: rh, target: HitTarget::PerfGraphArea });
}

/// Draw GPU 6-slot interactive graph grid (shared between normal view and Graph Summary View).
#[allow(clippy::too_many_arguments)]
fn draw_gpu_graphs_area(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &UiState,
    pal: &TmPalette,
    gi: usize,
    rx: i32,
    ry: i32,
    rw: i32,
    avail_h: i32,
    span: usize,
    scale: f32,
    hits: &mut Vec<HitRect>,
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let (cap_a, _, _) = text.line_metrics(8.6, scale * PT_TO_PX, FontRole::UiRegular);
    let slots = cfg.normalized_gpu_slots();
    let gap = s(10);
    let gw = ((rw - gap) / 2).max(s(40));
    let cap_h = s(16);
    let eng_h = ((avail_h - cap_h * 4 - s(24)) / 4).clamp(s(28), s(160));
    let sub_h = eng_h;
    let mut y = ry;

    let draw_gpu_slot = |surf: &mut ShmSurface,
                         text: &mut TextEngine,
                         hits: &mut Vec<HitRect>,
                         slot_idx: usize,
                         gx: i32,
                         gy: i32,
                         w: i32,
                         gh: i32| {
        let mid = slots.get(slot_idx).map(|s| s.as_str()).unwrap_or("3d");
        let (raw_caption, raw_top_right, max_v, data) = tel.gpu_metric_series(gi, mid, span);
        let caption = i18n::tr(raw_caption);
        let top_right = i18n::tr_dyn(&raw_top_right);
        let right_w = text.measure_width(&top_right, 8.6, scale * PT_TO_PX, FontRole::UiRegular);
        let cap_max_w = (w - right_w - s(22)).max(s(40));
        let cap_ell = ellipsize(text, caption, cap_max_w, 8.6, scale * PT_TO_PX, FontRole::UiRegular);
        let cap_tw = text.measure_width(&cap_ell, 8.6, scale * PT_TO_PX, FontRole::UiRegular);
        let btn_w = (cap_tw + s(16)).min((w - right_w - s(4)).max(s(24))).max(s(24));
        let cap_hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, gx - s(2), gy - s(1), btn_w + s(4), cap_h + s(1));
        if cap_hov {
            surf.fill_rect(gx - s(2), gy - s(1), btn_w + s(4), cap_h, pal.hover_soft);
        }
        let cap_col = if cap_hov { pal.text } else { pal.grey };
        surf.draw_text(text, gx, gy + cap_a, gx + cap_tw + s(2), &cap_ell, 8.6, scale * PT_TO_PX, FontRole::UiRegular, cap_col);
        draw_chevron(surf, gx + cap_tw + s(8), gy + cap_h / 2, s(5), 1, cap_col);
        draw_text_right(surf, text, gx + w, gy + cap_a, gx + w - right_w - s(4), &top_right, 8.6, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
        hits.push(HitRect {
            x: gx - s(2),
            y: gy - s(1),
            w: btn_w + s(4),
            h: cap_h + s(2),
            target: HitTarget::GpuSlotCaption(slot_idx),
        });

        let box_y = gy + cap_h;
        draw_perf_graph(surf, pal, gx, box_y, w, gh, &data, span, max_v, pal.gpu, pal.graph_bg, 4, 4, tel.tick_phase, scale, false);
        if ui.drag_gpu_target == Some(slot_idx) && ui.drag_gpu_slot != Some(slot_idx) {
            pal.frame_box(surf, gx, box_y, w, gh, 2, pal.link, scale);
        }
        hits.push(HitRect {
            x: gx,
            y: box_y,
            w,
            h: gh,
            target: HitTarget::GpuSlotGraph(slot_idx),
        });
    };

    for i in 0..4 {
        let gx = rx + ((i % 2) as i32) * (gw + gap);
        let gy = y + ((i / 2) as i32) * (eng_h + cap_h + s(6));
        draw_gpu_slot(surf, text, hits, i, gx, gy, gw, eng_h);
    }
    y += (eng_h + cap_h + s(6)) * 2 + s(2);
    draw_gpu_slot(surf, text, hits, 4, rx, y, rw, sub_h);
    y += sub_h + cap_h + s(6);
    draw_gpu_slot(surf, text, hits, 5, rx, y, rw, sub_h);
    y + sub_h + cap_h + s(4)
}

/// "Disk 0 (C:)" as the telemetry names a drive, with "Disk" in the active language (a name the
/// user gave the drive stays as it is).
pub(crate) fn disk_title(label: &str) -> String {
    match label.strip_prefix("Disk ") {
        Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => format!("{} {rest}", i18n::tr("Disk")),
        _ => label.to_string(),
    }
}

/// Logical height of the Memory page action row ("Free RAM", its result) when it cannot sit in
/// the header.
pub const MEM_ACTIONS_H: i32 = 32;

/// The Memory page header the action buttons share: its top, height, the right edge of the
/// "Memory" title and the left edge of the total ("62.7 GB") on the right.
struct MemHeader {
    y: i32,
    h: i32,
    title_right: i32,
    total_x: i32,
}

/// Memory page actions: "Free RAM", "Trim Idle Apps..." and the result line. They sit inline in
/// the header right after the "Memory" title while they fit before the total; otherwise (narrow
/// window, long Ukrainian labels) on their own row under the header. Returns where the
/// explanation box goes while the pointer is on "Free RAM" (drawn by the caller after the graph,
/// so nothing paints over it) and the extra height taken under the header (`0` inline).
#[allow(clippy::too_many_arguments)]
fn draw_memory_actions(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    ui: &UiState,
    pal: &TmPalette,
    rx: i32,
    rw: i32,
    head: &MemHeader,
    scale: f32,
    hits: &mut Vec<HitRect>,
) -> (Option<(i32, i32)>, i32) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let px = scale * PT_TO_PX;
    let uk = memtools::is_uk();
    let (fa, _, flh) = text.line_metrics(9.0, px, FontRole::UiRegular);
    let bh = s(24);
    // Wide enough for both labels, so the button never changes size while it runs.
    let label_w = text
        .measure_width(memtools::tr_in(Str::FreeRam, uk), 9.0, px, FontRole::UiRegular)
        .max(text.measure_width(memtools::tr_in(Str::Freeing, uk), 9.0, px, FontRole::UiRegular));
    let bw = label_w.max(s(66)) + s(28);
    let trim_label = memtools::tr_in(Str::TrimApps, uk);
    let tw = text.measure_width(trim_label, 9.0, px, FontRole::UiRegular).max(s(66)) + s(28);
    let inline_x = head.title_right + s(14);
    let inline = inline_x + bw + s(8) + tw + s(12) <= head.total_x;
    let (bx, by, line_right, extra_h) = if inline {
        (inline_x, head.y + (head.h - bh) / 2, head.total_x - s(12), 0)
    } else {
        (rx, head.y + head.h + s(2), rx + rw, s(MEM_ACTIONS_H))
    };
    let enabled = !ui.free_ram.running();
    let hovered = pt_in(ui.hover_xy.0, ui.hover_xy.1, bx, by, bw, bh);
    draw_push_button(surf, text, pal, bx, by, bw, bh, ui.free_ram.button_label(uk), enabled, enabled && hovered, scale);
    if enabled {
        hits.push(HitRect { x: bx, y: by, w: bw, h: bh, target: HitTarget::MemFreeRam });
    }
    let tx = bx + bw + s(8);
    let trim_hovered = pt_in(ui.hover_xy.0, ui.hover_xy.1, tx, by, tw, bh);
    draw_push_button(surf, text, pal, tx, by, tw, bh, trim_label, true, trim_hovered, scale);
    hits.push(HitRect { x: tx, y: by, w: tw, h: bh, target: HitTarget::MemTrimApps });
    let lx = tx + tw + s(12);
    if let Some((msg, is_err)) = ui.free_ram.status(uk) {
        let max_w = line_right - lx;
        if max_w > s(24) {
            let shown = ellipsize(text, &msg, max_w, 9.0, px, FontRole::UiRegular);
            let ink = if is_err { ERROR_INK } else { pal.text };
            surf.draw_text(text, lx, by + (bh - flh) / 2 + fa, line_right, &shown, 9.0, px, FontRole::UiRegular, ink);
        }
    }
    // The box keeps inside the page even when the button sits far right in the header.
    let tip_x = bx.min(rx + rw - rw.min(s(380))).max(rx);
    ((enabled && hovered).then_some((tip_x, by + bh + s(4))), extra_h)
}

/// Red of error lines (the same as the danger stripe of the confirmation dialog).
const ERROR_INK: Rgb = (0xd8, 0x3b, 0x3b);

/// A push button in the style of the footer's "End task" (hard 1 px frame, or the modern pill).
#[allow(clippy::too_many_arguments)]
fn draw_push_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &TmPalette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    enabled: bool,
    hovered: bool,
    scale: f32,
) {
    let px = scale * PT_TO_PX;
    let mut ink = if enabled { pal.text } else { pal.disabled };
    if pal.modern {
        let st = WidgetState { hovered, disabled: !enabled, ..Default::default() };
        ink = widgets::draw_button(surf, x, y, w, h, &pal.tok, ButtonKind::Secondary, st, scale);
    } else {
        surf.fill_rect(x, y, w, h, if hovered { pal.btn_hover } else { pal.btn_bg });
        surf.stroke_rect(x, y, w, h, border_px(scale), if enabled { pal.btn_border } else { pal.line });
    }
    let (fa, _, flh) = text.line_metrics(9.0, px, FontRole::UiRegular);
    let tw = text.measure_width(label, 9.0, px, FontRole::UiRegular);
    surf.draw_text(text, x + ((w - tw) / 2).max(0), y + (h - flh) / 2 + fa, x + w, label, 9.0, px, FontRole::UiRegular, ink);
}

/// Greedy word wrap to `max_w` pixels.
fn wrap_words(text: &mut TextEngine, s: &str, max_w: i32, pt: f32, px: f32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        let cand = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
        if cur.is_empty() || text.measure_width(&cand, pt, px, FontRole::UiRegular) <= max_w {
            cur = cand;
        } else {
            lines.push(std::mem::replace(&mut cur, word.to_string()));
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// A hard-edged explanation box (in-window tooltip: shown at once on hover, no timer).
#[allow(clippy::too_many_arguments)]
fn draw_hint_box(surf: &mut ShmSurface, text: &mut TextEngine, pal: &TmPalette, x: i32, y: i32, w: i32, msg: &str, scale: f32) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let px = scale * PT_TO_PX;
    let pad = s(8);
    let lines = wrap_words(text, msg, w - pad * 2, 9.0, px);
    let (fa, _, flh) = text.line_metrics(9.0, px, FontRole::UiRegular);
    let step = flh + s(2);
    let h = pad * 2 + step * lines.len() as i32;
    surf.fill_rect(x, y, w, h, pal.panel);
    surf.stroke_rect(x, y, w, h, border_px(scale), pal.border);
    for (i, l) in lines.iter().enumerate() {
        surf.draw_text(text, x + pad, y + pad + step * i as i32 + fa, x + w - pad, l, 9.0, px, FontRole::UiRegular, pal.text);
    }
}

/// A 1 logical px border at `scale`: `(1 * s).round()`, never thinner than one pixel.
fn border_px(scale: f32) -> i32 {
    (scale.round() as i32).max(1)
}

#[allow(clippy::too_many_arguments)]
fn render_performance(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    // Convert wall-clock span seconds (60s..30m) into exact sample count for active poll speed
    // (preserving previous active speed when Paused so the visible window freezes in place!).
    let span = cfg.chart_span_samples();

    // Clamp `ui.perf_sel` safely if a hot-unplugged USB drive, NIC, or GPU vanished!
    let active_sel = match ui.perf_sel {
        PerfItem::Disk(di) if di >= tel.disks.len() => PerfItem::Cpu,
        PerfItem::Net(ni) if ni >= tel.nets.len() => PerfItem::Cpu,
        PerfItem::Gpu(gi) if gi >= tel.gpus.len() => PerfItem::Cpu,
        ref other => other.clone(),
    };
    if active_sel != ui.perf_sel {
        ui.perf_sel = active_sel.clone();
    }

    // Graph Summary View (`summary_mode == 2`, matching C++ `summary == 2`):
    // Hides chrome, sidebar, headers, and stats — shows ONLY the active live graph!
    if ui.summary_mode == 2 {
        let pad = s(4);
        let gx = pad;
        let gy = body_y + pad;
        let gw = (pw - pad * 2).max(s(40));
        let gh = (body_h - pad * 2).max(s(40));
        match active_sel {
            PerfItem::Cpu => {
                draw_cpu_graph_area(surf, text, tel, cfg, pal, gx, gy, gw, gh, span, scale, hits);
            }
            PerfItem::Memory => {
                let data = tel.mem_hist.slice_last(span);
                draw_perf_graph(surf, pal, gx, gy, gw, gh, &data, span, 100.0, pal.mem, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
                hits.push(HitRect { x: gx, y: gy, w: gw, h: gh, target: HitTarget::PerfGraphArea });
            }
            PerfItem::Disk(di) => {
                if let Some(d) = tel.disks.get(di) {
                    let ah = ((gh * 3) / 5).max(s(30));
                    let rh = (gh - ah - s(6)).max(s(24));
                    let adata = d.history.slice_last(span);
                    draw_perf_graph(surf, pal, gx, gy, gw, ah, &adata, span, 100.0, pal.disk, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
                    let peak_bps = d.read_hist.max_last(span).max(d.write_hist.max_last(span));
                    let rate_max = if peak_bps < 1.0 { 100.0 * 1024.0 } else { nice_max(peak_bps * 1.05) };
                    let rd = d.read_hist.slice_last(span);
                    let wr = d.write_hist.slice_last(span);
                    let ry2 = gy + ah + s(6);
                    draw_perf_graph(surf, pal, gx, ry2, gw, rh, &rd, span, rate_max, pal.disk, pal.graph_bg, 4, 6, tel.tick_phase, scale, false);
                    draw_perf_series(surf, gx, ry2, gw, rh, &wr, span, rate_max, pal.disk, scale, true);
                    pal.frame_box(surf, gx, ry2, gw, rh, 1, pal.disk, scale);
                    hits.push(HitRect { x: gx, y: gy, w: gw, h: gh, target: HitTarget::PerfGraphArea });
                }
            }
            PerfItem::Net(ni) => {
                if let Some(n) = tel.nets.get(ni) {
                    let peak = snap_net_peak_kbps(n.rx_hist.max_last(span).max(n.tx_hist.max_last(span)).max(100.0));
                    let rx_d = n.rx_hist.slice_last(span);
                    let tx_d = n.tx_hist.slice_last(span);
                    draw_perf_graph(surf, pal, gx, gy, gw, gh, &rx_d, span, peak, pal.net, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
                    draw_perf_series(surf, gx, gy, gw, gh, &tx_d, span, peak, pal.net, scale, true);
                    pal.frame_box(surf, gx, gy, gw, gh, 1, pal.net, scale);
                    hits.push(HitRect { x: gx, y: gy, w: gw, h: gh, target: HitTarget::PerfGraphArea });
                }
            }
            PerfItem::Gpu(gi) => {
                let _ = draw_gpu_graphs_area(surf, text, tel, cfg, ui, pal, gi, gx, gy, gw, gh, span, scale, hits);
            }
        }
        return;
    }

    let summary = ui.summary_mode == 1;
    let narrow_side = !summary && (pw < s(560) || !ui.show_side_graphs);
    // Exact C++ SideList + sideScroll width (`tab_perf.cpp:1692`, `perfwidgets.cpp:644`):
    // SideList content = 232 (or 170 narrow), container = +18 right breathing room = 250 (or 188)!
    let side_right_gap = s(18);
    let side_w = if summary {
        pw
    } else if let Some(custom_log) = ui.perf_side_w_log {
        let min_w = s(140);
        let max_w = ((pw * 58) / 100).max(min_w).min(s(520));
        s(custom_log.clamp(140, 520)).clamp(min_w, max_w)
    } else if narrow_side {
        s(188).min((pw * 38) / 100).max(s(128))
    } else {
        s(250)
    };
    ui.last_perf_side_w_px = side_w;

    // Left sidebar (or full window in Summary View)
    surf.fill_rect(0, body_y, side_w, body_h, pal.bg);
    if !summary {
        if ui.hover_perf_divider || ui.active_perf_div_drag {
            let dw = s(2).max(2);
            surf.fill_rect(side_w - dw, body_y, dw, body_h, pal.link);
        } else {
            surf.fill_rect(side_w - 1, body_y, 1, body_h, pal.line);
        }
    }

    struct SideCard {
        id: String,
        item: PerfItem,
        title: String,
        line1: String,
        line2: String,
        compact_line: String,
        col: Rgb,
        data: Vec<f32>,
        data2: Option<Vec<f32>>,
        max_v: f32,
    }
    let mut cards: Vec<SideCard> = Vec::new();
    let cpu_sub = if tel.cpu_temp_c > 0 {
        crate::telemetry::loc_units(format!("{}% {:.2} GHz ({} °C)", tel.cpu_pct.round() as u32, tel.cpu_ghz, tel.cpu_temp_c))
    } else {
        crate::telemetry::loc_units(format!("{}% {:.2} GHz", tel.cpu_pct.round() as u32, tel.cpu_ghz))
    };
    cards.push(SideCard {
        id: "cpu".into(),
        item: PerfItem::Cpu,
        title: i18n::tr("CPU").into(),
        compact_line: cpu_sub.clone(),
        line1: cpu_sub,
        line2: String::new(),
        col: pal.cpu,
        data: tel.cpu_hist.slice_last(span),
        data2: None,
        max_v: 100.0,
    });
    let mem_sub = crate::telemetry::loc_units(format!(
        "{:.1}/{:.1} GB ({}%)",
        tel.mem_used_kb as f64 / (1024.0 * 1024.0),
        tel.mem_total_kb as f64 / (1024.0 * 1024.0),
        tel.total_mem_pct()
    ));
    cards.push(SideCard {
        id: "mem".into(),
        item: PerfItem::Memory,
        title: i18n::tr("Memory").into(),
        compact_line: mem_sub.clone(),
        line1: mem_sub,
        line2: String::new(),
        col: pal.mem,
        data: tel.mem_hist.slice_last(span),
        data2: None,
        max_v: 100.0,
    });
    // Multi-GPU cards (`GPU 0`, `GPU 1`, ...); empty on 0-GPU VMs!
    let gpu_slots = cfg.normalized_gpu_slots();
    for (gi, gs) in tel.gpus.iter().enumerate() {
        let g = &gs.sample;
        let (_, _, gmax, gdata) = tel.gpu_metric_series(gi, &gpu_slots[0], span);
        let util_max = g.util_3d.max(g.util_enc).max(g.util_dec);
        let g2 = if g.asleep {
            i18n::tr("Powered down").into()
        } else {
            let mut l = if (g.has & GPU_HAS_ENGINES) != 0 {
                format!("{}%", util_max.round() as u32)
            } else {
                "—".into()
            };
            if (g.has & GPU_HAS_TEMP) != 0 && g.temp_c > 0 {
                l.push_str(&format!(" ({} °C)", g.temp_c));
            }
            if (g.has & GPU_HAS_POWER) != 0 && g.power_w > 0.5 {
                l.push_str(&format!("  {} W", g.power_w.round() as i32));
            }
            l
        };
        cards.push(SideCard {
            id: g.id.clone(),
            item: PerfItem::Gpu(gi),
            title: format!("{} {gi}", i18n::tr("GPU")),
            compact_line: g.name.clone(),
            line1: g.name.clone(),
            line2: g2,
            col: pal.gpu,
            data: gdata,
            data2: None,
            max_v: gmax.max(1.0),
        });
    }
    for (i, n) in tel.nets.iter().enumerate() {
        let peak = snap_net_peak_kbps(n.rx_hist.max_last(span).max(n.tx_hist.max_last(span)).max(100.0));
        let s_str = fmt_net_rate(n.tx_bps, cfg.net_unit);
        let r_str = fmt_net_rate(n.rx_bps, cfg.net_unit);
        cards.push(SideCard {
            id: format!("net:{}", n.iface),
            item: PerfItem::Net(i),
            title: i18n::tr_dyn(&n.label).into_owned(),
            compact_line: format!("S: {s_str} R: {r_str}"),
            line1: format!("S: {s_str}"),
            line2: format!("R: {r_str}"),
            col: pal.net,
            data: n.rx_hist.slice_last(span),
            data2: Some(n.tx_hist.slice_last(span)),
            max_v: peak,
        });
    }
    for (i, d) in tel.disks.iter().enumerate() {
        let kind_disp = i18n::tr_dyn(&d.kind).into_owned();
        cards.push(SideCard {
            id: format!("disk:{}", d.dev),
            item: PerfItem::Disk(i),
            title: disk_title(&d.label),
            compact_line: kind_disp.clone(),
            line1: kind_disp,
            line2: format!("{}%", d.active_pct.round() as u32),
            col: pal.disk,
            data: d.history.slice_last(span),
            data2: None,
            max_v: 100.0,
        });
    }

    // Apply user's saved `[perf] order=...` from config.ini if present (exact C++ ordering!)
    if !cfg.perf_order.is_empty() {
        cards.sort_by_key(|c| {
            cfg.perf_order
                .iter()
                .position(|o| o == &c.id || (c.id == "gpu" && o == "gpu:0"))
                .unwrap_or(usize::MAX)
        });
    }

    // Exact C++ SideList metrics (`perfwidgets.cpp:54, 657-699`):
    // Normal / Summary: card_h = 62, mini-graph = (16, +8, 70, 45), title = 12pt, x = 98
    // Compact / Narrow (< 560px): card_h = 44, vertical 4px color bar at x = 6, title = 12pt, x = 18
    let show_graphs = !narrow_side;
    let card_h = s(if show_graphs { 62 } else { 44 });
    let top_pad = s(4);
    let vis_cards = ((body_h - top_pad) / card_h.max(1)).max(1) as usize;
    let card_w = (side_w - side_right_gap).max(s(96));
    let max_side_scroll = cards.len().saturating_sub(vis_cards);
    if ui.perf_side_scroll > max_side_scroll {
        ui.perf_side_scroll = max_side_scroll;
    }
    ui.perf_card_ids = cards.iter().map(|c| c.id.clone()).collect();
    ui.perf_side_y = body_y + top_pad;
    ui.perf_card_h = card_h;
    ui.perf_total_cards = cards.len();
    ui.perf_vis_cards = vis_cards;

    // Cover the entire sidebar pane so double-clicking or right-clicking empty space
    // below the last card toggles Summary view / opens the sidebar context menu.
    hits.push(HitRect {
        x: 0,
        y: body_y,
        w: side_w,
        h: body_h,
        target: HitTarget::PerfSidebarBg,
    });

    let (ca, _, clh) = text.line_metrics(12.0, scale * PT_TO_PX, FontRole::UiRegular);
    let (sa, _, slh) = text.line_metrics(8.8, scale * PT_TO_PX, FontRole::UiRegular);
    for (slot, c) in cards.iter().skip(ui.perf_side_scroll).take(vis_cards + 1).enumerate() {
        let orig_idx = ui.perf_side_scroll + slot;
        let cy = body_y + top_pad + (slot as i32) * card_h;
        if cy >= body_y + body_h { break; }
        let ch = card_h.min(body_y + body_h - cy);
        let selected = ui.perf_sel == c.item;
        let hovered = !selected && pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, cy, card_w, ch);
        if pal.modern && (selected || hovered) {
            let col = if selected { pal.side_sel } else { pal.side_hover };
            widgets::draw_hover_pill(surf, s(4), cy + s(2), card_w - s(6), ch - s(4), col, 10, scale);
            if selected {
                // Accent bar on the selected Performance card.
                let bw = s(3).max(2);
                widgets::draw_hover_pill(surf, s(4), cy + s(12), bw, (ch - s(24)).max(s(8)), pal.link, 999, scale);
            }
        } else if selected {
            surf.fill_rect(0, cy, card_w, ch, pal.side_sel);
        } else if hovered {
            surf.fill_rect(0, cy, card_w, ch, pal.side_hover);
        }
        let tx = if show_graphs {
            let gx = s(16);
            let gy = cy + s(8);
            let gw = s(70);
            let gh = (card_h - s(17)).max(s(24));
            if gy + gh <= body_y + body_h {
                draw_perf_graph(surf, pal, gx, gy, gw, gh, &c.data, span, c.max_v, c.col, pal.graph_bg, 0, 0, tel.tick_phase, scale, false);
                if let Some(ref d2) = c.data2 {
                    draw_perf_series(surf, gx, gy, gw, gh, d2, span, c.max_v, c.col, scale, true);
                    pal.frame_box(surf, gx, gy, gw, gh, 1, c.col, scale);
                }
            }
            s(98)
        } else {
            let bar_h = (ch - s(18)).max(s(12));
            surf.fill_rect(s(6), cy + s(9), s(4).max(3), bar_h, c.col);
            s(18)
        };
        let max_x = card_w - s(6);
        let max_tx_w = (max_x - tx).max(s(24));
        let t_ell = ellipsize(text, &c.title, max_tx_w, 12.0, scale * PT_TO_PX, FontRole::UiRegular);
        let ty = cy + s(if show_graphs { 5 } else { 3 });
        surf.draw_text(text, tx, ty + ca, max_x, &t_ell, 12.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        let l1_src = if show_graphs { &c.line1 } else { &c.compact_line };
        let l1_ell = ellipsize(text, l1_src, max_tx_w, 8.8, scale * PT_TO_PX, FontRole::UiRegular);
        let ly1 = ty + clh;
        surf.draw_text(text, tx, ly1 + sa, max_x, &l1_ell, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
        if show_graphs && !c.line2.is_empty() {
            let l2_ell = ellipsize(text, &c.line2, max_tx_w, 8.8, scale * PT_TO_PX, FontRole::UiRegular);
            surf.draw_text(text, tx, ly1 + slh + sa, max_x, &l2_ell, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
        }
        hits.push(HitRect {
            x: 0,
            y: cy,
            w: card_w,
            h: ch,
            target: HitTarget::PerfSidebar { item: c.item.clone(), id: c.id.clone(), idx: orig_idx },
        });
    }

    if cards.len() > vis_cards && body_h > s(32) {
        let sb_w = s(13).min((side_right_gap - s(3)).max(s(6)));
        let sb_x = side_w - sb_w - (if summary { s(2) } else { s(3) });
        surf.fill_rect(sb_x, body_y, sb_w, body_h, pal.scroll_bg);
        let thumb_h = nfua_common_rs::scrollbar::clamp_len(
            (body_h as f64 * vis_cards as f64 / cards.len().max(1) as f64).round() as i32,
            s(22),
            body_h,
        );
        let frac = (ui.perf_side_scroll.min(max_side_scroll.max(1)) as f64) / (max_side_scroll.max(1) as f64);
        let thumb_y = body_y + ((body_h - thumb_h) as f64 * frac).round() as i32;
        surf.fill_rect(sb_x + 1, thumb_y, (sb_w - 2).max(2), thumb_h, pal.scroll_handle);
        ui.perf_scroll_track_y = body_y;
        ui.perf_scroll_track_h = body_h.max(1);
        ui.perf_scroll_thumb_y = thumb_y;
        ui.perf_scroll_thumb_h = thumb_h;
        hits.push(HitRect {
            x: sb_x,
            y: body_y,
            w: sb_w,
            h: body_h,
            target: HitTarget::PerfSidebarScroll,
        });
    }

    if !summary {
        let grab_half = s(4).max(4);
        hits.push(HitRect {
            x: (side_w - grab_half).max(0),
            y: body_y,
            w: grab_half * 2,
            h: body_h,
            target: HitTarget::PerfSideDivider,
        });
    }

    if let Some(ins) = ui.drag_side_insert {
        if ins >= ui.perf_side_scroll {
            let rel = ins - ui.perf_side_scroll;
            let iy = (body_y + top_pad + (rel as i32) * card_h).clamp(body_y, body_y + (body_h - s(2)).max(0));
            let thick = s(2).max(2);
            surf.fill_rect(s(4), iy, card_w - s(8), thick, pal.link);
        }
    }

    if summary {
        return;
    }

    // -----------------------------------------------------------------
    // Right Detail Pane matching C++ (Uniform PT_BIG = 15.0pt EVERYWHERE!)
    // -----------------------------------------------------------------
    let rx = side_w + s(if narrow_side { 14 } else { 22 });
    let rw = (pw - rx - s(14)).max(s(160));
    let stacked_stats = rw < s(380);
    let mut y = body_y + s(12);
    let (h_a, _, _) = text.line_metrics(18.0, scale * PT_TO_PX, FontRole::UiRegular);
    let (m_a, _, _) = text.line_metrics(10.5, scale * PT_TO_PX, FontRole::UiRegular);
    let (cap_a, _, _) = text.line_metrics(8.8, scale * PT_TO_PX, FontRole::UiRegular);
    let (big_a, _, _) = text.line_metrics(PT_BIG, scale * PT_TO_PX, FontRole::UiRegular);
    let (lbl_a, _, _) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);

    let span_raw = fmt_span_label(cfg.span);
    let span_label = i18n::tr_dyn(&span_raw).into_owned();
    let chart_h = if stacked_stats {
        (body_h - s(350)).clamp(s(130), s(280))
    } else {
        (body_h - s(242)).max(s(140))
    };

    match active_sel {
        PerfItem::Cpu => {
            surf.draw_text(text, rx, y + h_a, rx + s(160), i18n::tr("CPU"), 18.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            let mdl_avail = (rw - s(70)).max(s(60));
            let mdl_ell = ellipsize(text, &tel.cpu_meta.model, mdl_avail, 10.5, scale * PT_TO_PX, FontRole::UiRegular);
            draw_text_right(surf, text, rx + rw, y + s(7) + m_a, rx + s(68), &mdl_ell, 10.5, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            y += s(34);
            let top_cap = if cfg.cpu_per_core {
                format!("{} ({span_label})", i18n::tr("% Utilization"))
            } else {
                i18n::tr("% Utilization").into()
            };
            surf.draw_text(text, rx, y + cap_a, rx + rw - s(48), &top_cap, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            draw_text_right(surf, text, rx + rw, y + cap_a, rx + s(140), "100%", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            y += s(16);
            draw_cpu_graph_area(surf, text, tel, cfg, pal, rx, y, rw, chart_h, span, scale, hits);
            y += chart_h + s(4);
            if !cfg.cpu_per_core {
                surf.draw_text(text, rx, y + cap_a, rx + s(180), &span_label, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + rw - s(40), "0", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(20);
            } else {
                y += s(12);
            }

            // Big metrics (Uniform PT_BIG = 15.0pt!)
            let l_util = i18n::tr("Utilization");
            let l_spd = i18n::tr("Speed");
            let l_procs = i18n::tr("Processes");
            let l_thr = i18n::tr("Threads");
            let l_hdl = i18n::tr("Handles");
            let l_up = i18n::tr("Up time");
            let mut meas_s = |s_str: &str| text.measure_width(s_str, 8.8, scale * PT_TO_PX, FontRole::UiRegular);
            let w_util = meas_s(l_util);
            let w_spd = meas_s(l_spd);
            let w_procs = meas_s(l_procs);
            let w_thr = meas_s(l_thr);
            let w_hdl = meas_s(l_hdl);
            let spd_dx = s(74).max(w_util + s(12));
            let thr_dx = s(72).max(w_procs + s(12));
            let hdl_dx = (thr_dx + s(62)).max(thr_dx + w_thr + s(12));
            let left_block_w = s(212)
                .max(spd_dx + w_spd.max(s(88)) + s(12))
                .max(hdl_dx + w_hdl.max(s(60)) + s(12));
            let big_right = if stacked_stats { rx + rw } else { rx + left_block_w };
            let spd_x = rx + if stacked_stats { s(112).max(w_util + s(12)).min(rw / 2) } else { spd_dx };
            surf.draw_text(text, rx, y + lbl_a, spd_x, l_util, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            surf.draw_text(text, rx, y + s(16) + big_a, spd_x, &format!("{}%", tel.cpu_pct.round() as u32), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            surf.draw_text(text, spd_x, y + lbl_a, big_right, l_spd, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            surf.draw_text(text, spd_x, y + s(16) + big_a, big_right, &crate::telemetry::loc_units(format!("{:.2} GHz", tel.cpu_ghz)), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

            let y2 = y + s(46);
            let thr_x = rx + if stacked_stats { s(112).max(w_procs + s(10)).min(rw / 2) } else { thr_dx };
            let hdl_x = rx + if stacked_stats { s(166).max(thr_x - rx + w_thr + s(10)).min((rw * 72) / 100) } else { hdl_dx };
            surf.draw_text(text, rx, y2 + lbl_a, thr_x, l_procs, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            surf.draw_text(text, rx, y2 + s(16) + big_a, thr_x, &tel.proc_count.to_string(), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            surf.draw_text(text, thr_x, y2 + lbl_a, hdl_x, l_thr, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            surf.draw_text(text, thr_x, y2 + s(16) + big_a, hdl_x, &tel.thread_count.to_string(), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            surf.draw_text(text, hdl_x, y2 + lbl_a, big_right, l_hdl, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            surf.draw_text(text, hdl_x, y2 + s(16) + big_a, big_right, &tel.handle_count.to_string(), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

            let y3 = y + s(92);
            surf.draw_text(text, rx, y3 + lbl_a, big_right, l_up, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            surf.draw_text(text, rx, y3 + s(16) + big_a, big_right, &fmt_uptime(tel.uptime_secs), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

            // Specs table (with hybrid P/E core summary & P/E clocks when hybrid!)
            let (spec_x, spec_y0) = if stacked_stats {
                (rx, y3 + s(48))
            } else {
                (rx + (left_block_w + s(12)).max(s(224)), y)
            };
            let cores_str = if tel.cpu_meta.is_hybrid {
                format!(
                    "{} ({} P-cores, {} E-cores)",
                    tel.cpu_meta.cores, tel.cpu_meta.p_cores, tel.cpu_meta.e_cores
                )
            } else {
                tel.cpu_meta.cores.to_string()
            };
            let base_spd_str = if tel.cpu_meta.base_ghz > 0.1 {
                crate::telemetry::loc_units(format!("{:.2} GHz", tel.cpu_meta.base_ghz))
            } else {
                "—".into()
            };
            let mut specs: Vec<(&str, String)> = vec![
                (i18n::tr("Base speed:"), base_spd_str),
                (i18n::tr("Sockets:"), tel.cpu_meta.sockets.to_string()),
                (i18n::tr("Cores:"), cores_str),
                (i18n::tr("Logical processors:"), tel.cpu_meta.logical.to_string()),
            ];
            if tel.cpu_meta.is_hybrid && tel.cpu_p_ghz > 0.0 && tel.cpu_e_ghz > 0.0 {
                specs.push((
                    i18n::tr("P / E clocks:"),
                    crate::telemetry::loc_units(format!("{:.2} / {:.2} GHz", tel.cpu_p_ghz, tel.cpu_e_ghz)),
                ));
            }
            specs.push((i18n::tr("Virtualization:"), i18n::tr_dyn(&tel.cpu_meta.virtualization).into_owned()));
            specs.push((i18n::tr("L1 cache:"), tel.cpu_meta.l1_cache.clone()));
            specs.push((i18n::tr("L2 cache:"), tel.cpu_meta.l2_cache.clone()));
            specs.push((i18n::tr("L3 cache:"), tel.cpu_meta.l3_cache.clone()));
            let max_spec_kw = specs
                .iter()
                .map(|(k, _)| text.measure_width(k, 9.0, scale * PT_TO_PX, FontRole::UiRegular))
                .max()
                .unwrap_or(0);
            let spec_val = spec_x + s(112).max(max_spec_kw + s(8));
            for (i, (k, v)) in specs.iter().enumerate() {
                let sy = spec_y0 + (i as i32) * s(18);
                if sy + s(14) > body_y + body_h { break; }
                surf.draw_text(text, spec_x, sy + lbl_a, spec_val - s(4), k, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                let v_ell = ellipsize(text, v, (rx + rw - spec_val).max(s(40)), 9.0, scale * PT_TO_PX, FontRole::UiRegular);
                surf.draw_text(text, spec_val, sy + lbl_a, rx + rw, &v_ell, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            }
        }
        PerfItem::Memory => {
            let tot_gb = tel.mem_total_kb as f64 / (1024.0 * 1024.0);
            let title = i18n::tr("Memory");
            let total = crate::telemetry::loc_units(format!("{tot_gb:.1} GB"));
            surf.draw_text(text, rx, y + h_a, rx + s(240), title, 18.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            draw_text_right(surf, text, rx + rw, y + s(7) + m_a, rx + s(120), &total, 10.5, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            let head = MemHeader {
                y,
                h: s(34),
                title_right: rx + text.measure_width(title, 18.0, scale * PT_TO_PX, FontRole::UiRegular).min(s(240)),
                total_x: (rx + rw - text.measure_width(&total, 10.5, scale * PT_TO_PX, FontRole::UiRegular)).max(rx + s(120)),
            };
            let (free_ram_tip, actions_h) = draw_memory_actions(surf, text, ui, pal, rx, rw, &head, scale, hits);
            y += head.h + actions_h;
            surf.draw_text(text, rx, y + cap_a, rx + s(240), i18n::tr("Memory usage"), 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            draw_text_right(surf, text, rx + rw, y + cap_a, rx + s(200), &crate::telemetry::loc_units(format!("{tot_gb:.1} GB")), 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            y += s(16);

            let mut detail_pairs: Vec<(&str, String)> = Vec::with_capacity(5);
            if !tel.dmi_speed.is_empty() {
                detail_pairs.push((i18n::tr("Speed:"), tel.dmi_speed.clone()));
            }
            if !tel.dmi_slots.is_empty() {
                detail_pairs.push((i18n::tr("Slots used:"), tel.dmi_slots.clone()));
            }
            if !tel.dmi_form.is_empty() {
                detail_pairs.push((i18n::tr("Form factor:"), tel.dmi_form.clone()));
            }
            let zram_str = if tel.zram_orig_kb > 0 {
                format!(
                    "{} -> {}",
                    fmt_bytes(tel.zram_orig_kb as f64 * 1024.0, 1),
                    fmt_bytes(tel.zram_used_kb as f64 * 1024.0, 1)
                )
            } else {
                i18n::tr("Nothing").into()
            };
            detail_pairs.push((i18n::tr("Compressed (zram):"), zram_str));
            let swap_str = if tel.swap_total_kb > 0 {
                format!(
                    "{} / {}",
                    fmt_bytes(tel.swap_used_kb as f64 * 1024.0, 1),
                    fmt_bytes(tel.swap_total_kb as f64 * 1024.0, 1)
                )
            } else {
                i18n::tr("None").into()
            };
            detail_pairs.push((i18n::tr("Swap in use:"), swap_str));

            let (in_use_kb_v, _mod_kb_v, standby_kb_v, free_kb_v) = tel.mem_composition_kb();
            let in_use_gb = in_use_kb_v as f64 / (1024.0 * 1024.0);
            let zram_badge = if tel.zram_used_kb >= 1024 * 1024 {
                crate::telemetry::loc_units(format!("{:.1} GB", tel.zram_used_kb as f64 / (1024.0 * 1024.0)))
            } else {
                crate::telemetry::loc_units(format!("{:.0} MB", tel.zram_used_kb as f64 / 1024.0))
            };
            let avail_gb = standby_kb_v.saturating_add(free_kb_v) as f64 / (1024.0 * 1024.0);
            let cache_gb = tel.mem_cached_kb as f64 / (1024.0 * 1024.0);
            let comm_gb = tel.mem_committed_kb as f64 / (1024.0 * 1024.0);
            let clim_gb = tel.mem_commit_limit_kb as f64 / (1024.0 * 1024.0);
            let paged_str = if tel.mem_sreclaim_kb >= 1024 * 1024 {
                crate::telemetry::loc_units(format!("{:.1} GB", tel.mem_sreclaim_kb as f64 / (1024.0 * 1024.0)))
            } else {
                crate::telemetry::loc_units(format!("{:.0} MB", tel.mem_sreclaim_kb as f64 / 1024.0))
            };
            let nonpaged_str = if tel.mem_sunreclaim_kb >= 1024 * 1024 {
                crate::telemetry::loc_units(format!("{:.1} GB", tel.mem_sunreclaim_kb as f64 / (1024.0 * 1024.0)))
            } else {
                crate::telemetry::loc_units(format!("{:.0} MB", tel.mem_sunreclaim_kb as f64 / 1024.0))
            };
            let mem_grid = [
                (i18n::tr("In use (Compressed)"), crate::telemetry::loc_units(format!("{in_use_gb:.1} GB ({zram_badge})"))),
                (i18n::tr("Available"), crate::telemetry::loc_units(format!("{avail_gb:.1} GB"))),
                (i18n::tr("Committed"), crate::telemetry::loc_units(format!("{comm_gb:.1}/{clim_gb:.1} GB"))),
                (i18n::tr("Cached"), crate::telemetry::loc_units(format!("{cache_gb:.1} GB"))),
                (i18n::tr("Paged pool"), paged_str),
                (i18n::tr("Non-paged pool"), nonpaged_str),
            ];
            let mcol1_w = mem_grid
                .iter()
                .step_by(2)
                .map(|(k, v)| {
                    text.measure_width(k, 8.8, scale * PT_TO_PX, FontRole::UiRegular)
                        .max(text.measure_width(v, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular))
                })
                .max()
                .unwrap_or(0);
            let mcol2_w = mem_grid
                .iter()
                .skip(1)
                .step_by(2)
                .map(|(k, v)| {
                    text.measure_width(k, 8.8, scale * PT_TO_PX, FontRole::UiRegular)
                        .max(text.measure_width(v, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular))
                })
                .max()
                .unwrap_or(0);
            let max_pair_kw = detail_pairs
                .iter()
                .map(|(k, _)| text.measure_width(k, 9.0, scale * PT_TO_PX, FontRole::UiRegular))
                .max()
                .unwrap_or(0);
            let sbs_col2_dx = s(172).max(mcol1_w + s(12));
            let sbs_pairs_dx = s(330).max(sbs_col2_dx + s(148).max(mcol2_w + s(12)));
            let sbs_pair_val_dx = s(126).max(max_pair_kw + s(10));
            let mem_side_by_side = rw >= s(640).max(sbs_pairs_dx + sbs_pair_val_dx + s(80));

            let bar_h = s(34);
            let stats_h = if mem_side_by_side {
                s(146)
            } else {
                s(144) + (detail_pairs.len() as i32) * s(19) + s(12)
            };
            let overhead = s(34 + 16 + 20 + 18 + 12) + actions_h + bar_h + stats_h;
            let m_ch = (body_h - overhead - s(12)).max(s(96));

            let data = tel.mem_hist.slice_last(span);
            draw_perf_graph(surf, pal, rx, y, rw, m_ch, &data, span, 100.0, pal.mem, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
            hits.push(HitRect { x: rx, y, w: rw, h: m_ch, target: HitTarget::PerfGraphArea });
            y += m_ch + s(4);
            surf.draw_text(text, rx, y + cap_a, rx + s(180), &span_label, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            draw_text_right(surf, text, rx + rw, y + cap_a, rx + rw - s(40), "0", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            y += s(20);

            surf.draw_text(text, rx, y + cap_a, rx + s(260), i18n::tr("Memory composition"), 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            y += s(18);
            surf.fill_rect(rx, y, rw, bar_h, pal.graph_bg);
            let (in_use_kb, mod_kb, standby_kb, free_kb) = tel.mem_composition_kb();
            let comp_tot = (in_use_kb + mod_kb + standby_kb + free_kb).max(1) as f64;
            let inner_w = (rw - 2).max(1) as f64;
            let segs = [
                (in_use_kb as f64, 150u8),
                (mod_kb as f64, 90u8),
                (standby_kb as f64, 40u8),
                (free_kb as f64, 0u8),
            ];
            let mut sx = (rx + 1) as f64;
            for (si, (val, alpha)) in segs.iter().enumerate() {
                let sw = inner_w * (*val / comp_tot);
                let px0 = sx.round() as i32;
                let px1 = (sx + sw).round() as i32;
                let seg_w = (px1 - px0).max(0);
                if *alpha > 0 && seg_w > 0 {
                    surf.blend_rect(px0, y + 1, seg_w, bar_h - 2, pal.mem, *alpha);
                }
                sx += sw;
                if si < 3 && sw > 0.5 {
                    let div_x = sx.round() as i32;
                    if div_x > rx && div_x < rx + rw - 1 {
                        surf.fill_rect(div_x, y + 1, 1, bar_h - 2, pal.mem);
                    }
                }
            }
            pal.frame_box(surf, rx, y, rw, bar_h, 1, pal.mem, scale);
            y += bar_h + s(14);

            let col2_dx = if mem_side_by_side { sbs_col2_dx } else { (rw / 2).max(mcol1_w + s(8)).clamp(s(170), s(260)) };
            let row_step = s(46);
            for (idx, (k, v)) in mem_grid.iter().enumerate() {
                let cx = rx + ((idx % 2) as i32) * col2_dx;
                let cy = y + ((idx / 2) as i32) * row_step;
                let max_x = if idx % 2 == 0 {
                    rx + col2_dx - s(6)
                } else if mem_side_by_side {
                    rx + sbs_pairs_dx - s(6)
                } else {
                    rx + rw
                };
                surf.draw_text(text, cx, cy + lbl_a, max_x, k, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, cx, cy + s(16) + big_a, max_x, v, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            }

            let (pair_x, pair_y0, pair_val_dx) = if mem_side_by_side {
                (rx + sbs_pairs_dx, y, sbs_pair_val_dx)
            } else {
                (rx, y + row_step * 3 + s(6), col2_dx.max(sbs_pair_val_dx))
            };
            for (i, (k, v)) in detail_pairs.iter().enumerate() {
                let sy = pair_y0 + (i as i32) * s(19);
                if sy + s(14) > body_y + body_h { break; }
                surf.draw_text(text, pair_x, sy + lbl_a, pair_x + pair_val_dx - s(6), k, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                let v_ell = ellipsize(text, v, (rx + rw - (pair_x + pair_val_dx)).max(s(40)), 9.0, scale * PT_TO_PX, FontRole::UiRegular);
                surf.draw_text(text, pair_x + pair_val_dx, sy + lbl_a, rx + rw, &v_ell, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            }
            // Drawn last, so it lies on top of the graph.
            if let Some((tx, ty)) = free_ram_tip {
                draw_hint_box(surf, text, pal, tx, ty, rw.min(s(380)), memtools::tr(Str::FreeRamTip), scale);
            }
        }
        PerfItem::Disk(di) => {
            if let Some(d) = tel.disks.get(di) {
                surf.draw_text(text, rx, y + h_a, rx + s(280), &disk_title(&d.label), 18.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                let mdl_ell = ellipsize(text, &d.model, (rw - s(160)).max(s(80)), 10.5, scale * PT_TO_PX, FontRole::UiRegular);
                draw_text_right(surf, text, rx + rw, y + s(7) + m_a, rx + s(150), &mdl_ell, 10.5, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                y += s(34);

                let l_act = i18n::tr("Active time");
                let l_avg = i18n::tr("Average response time");
                let l_rd = i18n::tr("Read speed");
                let l_wr = i18n::tr("Write speed");
                let mut meas_d = |s_str: &str| text.measure_width(s_str, 8.8, scale * PT_TO_PX, FontRole::UiRegular);
                let col1_w = meas_d(l_act).max(meas_d(l_rd));
                let col2_w = meas_d(l_avg).max(meas_d(l_wr));
                let col_b_dx = s(118).max(col1_w + s(12));
                let pairs_dx = s(266).max(col_b_dx + col2_w + s(14));

                let disk_stacked = rw < s(480).max(pairs_dx + s(180));
                let bottom_h = if disk_stacked { s(204) } else { s(108) };
                let chrome_h = s(34 + 16 + 22 + 16 + 22 + 10);
                let total_graph_h = (body_h - chrome_h - bottom_h).max(s(140));
                let active_h = ((total_graph_h * 3) / 5).max(s(80));
                let rate_h = (total_graph_h - active_h).max(s(56));

                // 1. Active time graph
                surf.draw_text(text, rx, y + cap_a, rx + s(240), l_act, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + s(200), "100%", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(16);
                let active_data = d.history.slice_last(span);
                draw_perf_graph(surf, pal, rx, y, rw, active_h, &active_data, span, 100.0, pal.disk, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
                hits.push(HitRect { x: rx, y, w: rw, h: active_h, target: HitTarget::PerfGraphArea });
                y += active_h + s(4);
                surf.draw_text(text, rx, y + cap_a, rx + s(180), &span_label, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + rw - s(40), "0", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(18);

                // 2. Disk transfer rate graph (solid Read + dashed Write, auto-scaled!)
                let peak_bps = d.read_hist.max_last(span).max(d.write_hist.max_last(span));
                let rate_max = if peak_bps < 1.0 {
                    100.0 * 1024.0
                } else {
                    nice_max(peak_bps * 1.05)
                };
                surf.draw_text(text, rx, y + cap_a, rx + s(260), i18n::tr("Disk transfer rate"), 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + s(180), &fmt_rate_bytes(rate_max as f64), 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(16);
                let rd_data = d.read_hist.slice_last(span);
                let wr_data = d.write_hist.slice_last(span);
                draw_perf_graph(surf, pal, rx, y, rw, rate_h, &rd_data, span, rate_max, pal.disk, pal.graph_bg, 4, 6, tel.tick_phase, scale, false);
                draw_perf_series(surf, rx, y, rw, rate_h, &wr_data, span, rate_max, pal.disk, scale, true);
                pal.frame_box(surf, rx, y, rw, rate_h, 1, pal.disk, scale);
                hits.push(HitRect { x: rx, y, w: rw, h: rate_h, target: HitTarget::PerfGraphArea });
                y += rate_h + s(4);
                surf.draw_text(text, rx, y + cap_a, rx + s(180), &span_label, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + rw - s(40), "0", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(20);

                // Left 2x2 big stats — UNIFORM PT_BIG = 15.0pt on BOTH rows!
                let col_b = rx + col_b_dx;
                let pairs_x = if disk_stacked { rx } else { rx + pairs_dx };
                let pairs_y0 = if disk_stacked { y + s(96) } else { y };
                surf.draw_text(text, rx, y + lbl_a, col_b - s(4), l_act, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, rx, y + s(15) + big_a, col_b - s(4), &format!("{}%", d.active_pct.round() as u32), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                surf.draw_text(text, col_b, y + lbl_a, if disk_stacked { rx + rw } else { pairs_x - s(6) }, l_avg, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, col_b, y + s(15) + big_a, if disk_stacked { rx + rw } else { pairs_x - s(6) }, &format!("{:.1} ms", d.avg_resp_ms), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

                let y2 = y + s(48);
                surf.draw_text(text, rx, y2 + lbl_a, col_b - s(4), l_rd, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, rx, y2 + s(15) + big_a, col_b - s(4), &fmt_rate_bytes(d.read_bps), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                surf.draw_text(text, col_b, y2 + lbl_a, if disk_stacked { rx + rw } else { pairs_x - s(6) }, l_wr, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, col_b, y2 + s(15) + big_a, if disk_stacked { rx + rw } else { pairs_x - s(6) }, &fmt_rate_bytes(d.write_bps), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

                let cap_str = fmt_bytes(d.capacity_bytes as f64, 0);
                let disk_pairs = [
                    (i18n::tr("Capacity:"), cap_str),
                    (i18n::tr("Device:"), format!("/dev/{}", d.dev)),
                    (i18n::tr("Mounted at:"), i18n::tr_dyn(&d.mounted_at).into_owned()),
                    (i18n::tr("System disk:"), if d.is_system { i18n::tr("Yes").into() } else { i18n::tr("No").into() }),
                    (i18n::tr("Type:"), i18n::tr_dyn(&d.kind).into_owned()),
                ];
                let max_dkw = disk_pairs
                    .iter()
                    .map(|(k, _)| text.measure_width(k, 9.0, scale * PT_TO_PX, FontRole::UiRegular))
                    .max()
                    .unwrap_or(0);
                let val_dx = s(92).max(max_dkw + s(8));
                for (i, (k, v)) in disk_pairs.iter().enumerate() {
                    let sy = pairs_y0 + (i as i32) * s(19);
                    if sy + s(14) > body_y + body_h { break; }
                    surf.draw_text(text, pairs_x, sy + lbl_a, pairs_x + val_dx - s(4), k, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                    let v_ell = ellipsize(text, v, (rx + rw - (pairs_x + val_dx)).max(s(60)), 9.0, scale * PT_TO_PX, FontRole::UiRegular);
                    surf.draw_text(text, pairs_x + val_dx, sy + lbl_a, rx + rw, &v_ell, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                }
            }
        }
        PerfItem::Net(ni) => {
            if let Some(n) = tel.nets.get(ni) {
                let net_title = i18n::tr_dyn(&n.label);
                surf.draw_text(text, rx, y + h_a, rx + s(240), &net_title, 18.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                draw_text_right(surf, text, rx + rw, y + s(7) + m_a, rx + s(160), &n.iface, 10.5, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                y += s(34);
                let l_send = i18n::tr("Send");
                let l_recv = i18n::tr("Receive");
                let send_w = text.measure_width(l_send, 8.8, scale * PT_TO_PX, FontRole::UiRegular);
                let recv_w = text.measure_width(l_recv, 8.8, scale * PT_TO_PX, FontRole::UiRegular);
                let recv_dx = s(118).max(send_w + s(14));
                let pairs_dx = s(238).max(recv_dx + recv_w.max(s(96)) + s(14));
                let net_stacked = rw < s(480).max(pairs_dx + s(190));
                let net_chart_h = if net_stacked {
                    (chart_h - s(52)).max(s(100))
                } else {
                    chart_h
                };
                let raw_peak = n.rx_hist.max_last(span).max(n.tx_hist.max_last(span)).max(100.0);
                let peak = snap_net_peak_kbps(raw_peak);
                surf.draw_text(text, rx, y + cap_a, rx + s(240), i18n::tr("Throughput"), 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + s(200), &fmt_net_peak(peak, cfg.net_unit), 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(16);
                let rx_d = n.rx_hist.slice_last(span);
                let tx_d = n.tx_hist.slice_last(span);
                draw_perf_graph(surf, pal, rx, y, rw, net_chart_h, &rx_d, span, peak, pal.net, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
                draw_perf_series(surf, rx, y, rw, net_chart_h, &tx_d, span, peak, pal.net, scale, true);
                pal.frame_box(surf, rx, y, rw, net_chart_h, 1, pal.net, scale);
                hits.push(HitRect { x: rx, y, w: rw, h: net_chart_h, target: HitTarget::PerfGraphArea });
                y += net_chart_h + s(4);
                surf.draw_text(text, rx, y + cap_a, rx + s(180), &span_label, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + rw - s(40), "0", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(20);
                let recv_x = rx + recv_dx;
                let pairs_x = if net_stacked { rx } else { rx + pairs_dx };
                let pairs_y0 = if net_stacked { y + s(48) } else { y };
                let recv_max_x = if net_stacked { rx + rw } else { pairs_x - s(6) };
                surf.draw_text(text, rx, y + lbl_a, recv_x - s(4), l_send, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, rx, y + s(16) + big_a, recv_x - s(4), &fmt_net_rate(n.tx_bps, cfg.net_unit), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                surf.draw_text(text, recv_x, y + lbl_a, recv_max_x, l_recv, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, recv_x, y + s(16) + big_a, recv_max_x, &fmt_net_rate(n.rx_bps, cfg.net_unit), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

                let link_str = if n.link_mbps >= 1000 && n.link_mbps % 1000 == 0 {
                    crate::telemetry::loc_units(format!("{} Gbps", n.link_mbps / 1000))
                } else if n.link_mbps >= 1000 && n.link_mbps % 100 == 0 {
                    crate::telemetry::loc_units(format!("{:.1} Gbps", n.link_mbps as f64 / 1000.0))
                } else if n.link_mbps > 0 {
                    crate::telemetry::loc_units(format!("{} Mbps", n.link_mbps))
                } else {
                    "—".into()
                };
                let mut pairs: Vec<(&str, String)> = vec![
                    (i18n::tr("Adapter:"), n.iface.clone()),
                    (i18n::tr("Connection type:"), n.conn_type.clone()),
                    (i18n::tr("Link speed:"), link_str),
                    (i18n::tr("IPv4 address:"), n.ipv4.clone()),
                ];
                if let Some(dbm) = n.signal_dbm {
                    pairs.push((i18n::tr("Signal strength:"), format!("{dbm} dBm")));
                }
                let max_nkw = pairs
                    .iter()
                    .map(|(k, _)| text.measure_width(k, 9.0, scale * PT_TO_PX, FontRole::UiRegular))
                    .max()
                    .unwrap_or(0);
                let val_x = pairs_x + s(108).max(max_nkw + s(8));
                let val_max_w = (rx + rw - val_x).max(s(60));
                for (i, (k, v)) in pairs.iter().enumerate() {
                    let sy = pairs_y0 + (i as i32) * s(19);
                    if sy + s(14) > body_y + body_h { break; }
                    surf.draw_text(text, pairs_x, sy + lbl_a, val_x - s(4), k, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                    let v_ell = ellipsize(text, v, val_max_w, 9.0, scale * PT_TO_PX, FontRole::UiRegular);
                    surf.draw_text(text, val_x, sy + lbl_a, rx + rw, &v_ell, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                }
            }
        }
        PerfItem::Gpu(gi) => {
            if let Some(gs) = tel.gpus.get(gi) {
                let g = &gs.sample;
                let title = format!("{} {gi}", i18n::tr("GPU"));
                surf.draw_text(text, rx, y + h_a, rx + s(180), &title, 18.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                let gname_ell = ellipsize(text, &g.name, (rw - s(130)).max(s(80)), 10.5, scale * PT_TO_PX, FontRole::UiRegular);
                draw_text_right(surf, text, rx + rw, y + s(7) + m_a, rx + s(120), &gname_ell, 10.5, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                y += s(30);

                let shared_pair = if g.is_nvml {
                    i18n::tr("Not used by the Linux driver").to_string()
                } else if (g.has & GPU_HAS_SHARED) != 0 {
                    let sh_used = g.shared_used_kb as f64 / (1024.0 * 1024.0);
                    let sh_tot_kb = if g.shared_total_kb > 0 { g.shared_total_kb } else { tel.mem_total_kb / 2 };
                    if sh_tot_kb > 0 {
                        crate::telemetry::loc_units(format!("{sh_used:.1}/{:.1} GB", sh_tot_kb as f64 / (1024.0 * 1024.0)))
                    } else {
                        crate::telemetry::loc_units(format!("{sh_used:.1} GB"))
                    }
                } else {
                    "—".to_string()
                };
                let pcie_pair = if (g.has & GPU_HAS_PCIE) != 0 && g.pcie_gen > 0 && g.pcie_width > 0 {
                    format!("Gen {} x{}", g.pcie_gen, g.pcie_width)
                } else {
                    "—".into()
                };
                let plim_pair = if (g.has & GPU_HAS_POWER_LIMIT) != 0 && g.power_limit_w > 0.0 {
                    format!("{:.0} W", g.power_limit_w)
                } else {
                    "—".into()
                };
                let gpu_pairs = [
                    (i18n::tr("Driver version:"), if g.driver.is_empty() { i18n::tr("System DRM").into() } else { g.driver.clone() }),
                    (i18n::tr("Shared GPU memory:"), shared_pair),
                    (i18n::tr("PCIe link:"), pcie_pair),
                    (i18n::tr("Power limit:"), plim_pair),
                ];
                // On an iGPU with no dedicated VRAM, show "Shared GPU memory" (never bogus "0.0/0.0 GB")!
                let (mem_lbl, mem_txt) = if !g.is_igpu && (g.vram_total_kb > 0 || (g.has & GPU_HAS_VRAM) != 0) {
                    let v_used = g.vram_used_kb as f64 / (1024.0 * 1024.0);
                    let v_tot = g.vram_total_kb as f64 / (1024.0 * 1024.0);
                    (i18n::tr("Dedicated GPU memory"), crate::telemetry::loc_units(format!("{v_used:.1}/{v_tot:.1} GB")))
                } else {
                    let sh_used = g.shared_used_kb as f64 / (1024.0 * 1024.0);
                    let sh_tot_kb = if g.shared_total_kb > 0 { g.shared_total_kb } else { tel.mem_total_kb / 2 };
                    let sh_tot = sh_tot_kb as f64 / (1024.0 * 1024.0);
                    if sh_tot_kb > 0 {
                        (i18n::tr("Shared GPU memory"), crate::telemetry::loc_units(format!("{sh_used:.1}/{sh_tot:.1} GB")))
                    } else {
                        (i18n::tr("Shared GPU memory"), "—".into())
                    }
                };
                // Bottom GPU telemetry values — UNIFORM PT_BIG = 15.0pt across ALL tiles;
                // formatted before `gpu_stats_layout` so wide strings like `2610 / 10501 MHz`
                // are measured and keep >= 16 lpx breathing gap before col3!
                let util_max = g.util_3d.max(g.util_enc).max(g.util_dec);
                let util_txt = if g.asleep {
                    i18n::tr("Asleep").into()
                } else if (g.has & GPU_HAS_ENGINES) != 0 {
                    format!("{}%", util_max.round() as u32)
                } else {
                    "—".into()
                };
                let temp_txt = if !g.asleep && (g.has & GPU_HAS_TEMP) != 0 && g.temp_c > 0 {
                    format!("{} °C", g.temp_c)
                } else {
                    "—".into()
                };
                let pwr_txt = if !g.asleep && (g.has & GPU_HAS_POWER) != 0 && g.power_w > 0.0 {
                    format!("{:.0} W", g.power_w)
                } else {
                    "—".into()
                };
                let fan_txt = if !g.asleep && (g.has & GPU_HAS_FAN) != 0 && g.fan_pct >= 0 {
                    format!("{}%", g.fan_pct)
                } else {
                    "—".into()
                };
                let clk_txt = if g.asleep {
                    "—".into()
                } else if g.clock_idle {
                    i18n::tr("Idle").into()
                } else if (g.has & GPU_HAS_CLOCK_GFX) != 0 && (g.has & GPU_HAS_CLOCK_MEM) == 0 {
                    crate::telemetry::loc_units(format!("{} MHz", g.clock_gfx_mhz))
                } else if (g.has & (GPU_HAS_CLOCK_GFX | GPU_HAS_CLOCK_MEM)) != 0 {
                    crate::telemetry::loc_units(format!("{} / {} MHz", g.clock_gfx_mhz, g.clock_mem_mhz))
                } else {
                    "—".into()
                };

                let l_g_util = i18n::tr("Utilization");
                let l_g_temp = i18n::tr("GPU Temperature");
                let l_g_fan = i18n::tr("Fan speed");
                let l_g_pwr = i18n::tr("Power draw");
                let l_g_clk = i18n::tr("Clock speeds");
                let tile_labels = [l_g_util, l_g_temp, l_g_fan, mem_lbl, l_g_pwr, l_g_clk];
                let tile_values = [
                    util_txt.as_str(),
                    temp_txt.as_str(),
                    fan_txt.as_str(),
                    mem_txt.as_str(),
                    pwr_txt.as_str(),
                    clk_txt.as_str(),
                ];
                let gl = gpu_stats_layout(text, scale, rx, rw, tile_labels, tile_values, &gpu_pairs);

                let bottom_stats_h = gl.block_h;
                let avail_g_h = (body_h - s(12 + 30 + 18) - bottom_stats_h).max(s(176));
                y = draw_gpu_graphs_area(surf, text, tel, cfg, ui, pal, gi, rx, y, rw, avail_g_h, span, scale, hits);

                // Time span footer under bottom GPU graph
                surf.draw_text(text, rx, y + cap_a, rx + s(120), &span_label, 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + rw - s(30), "0", 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(18);

                let (col2, col3) = (gl.col2, gl.col3);
                let c1_max_x = (col2 - s(4)).min(rx + rw);
                let c2_max_x = (col3 - s(4)).min(rx + rw);
                surf.draw_text(text, rx, y + lbl_a, c1_max_x, l_g_util, 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, rx, y + s(14) + big_a, c1_max_x, &util_txt, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                surf.draw_text(text, col2, y + lbl_a, c2_max_x, mem_lbl, 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, col2, y + s(14) + big_a, c2_max_x, &mem_txt, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

                let y2 = y + s(44);
                surf.draw_text(text, rx, y2 + lbl_a, c1_max_x, l_g_temp, 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, rx, y2 + s(14) + big_a, c1_max_x, &temp_txt, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                surf.draw_text(text, col2, y2 + lbl_a, c2_max_x, l_g_pwr, 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, col2, y2 + s(14) + big_a, c2_max_x, &pwr_txt, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

                let y3 = y + s(88);
                if y3 + s(32) <= body_y + body_h {
                    surf.draw_text(text, rx, y3 + lbl_a, c1_max_x, l_g_fan, 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                    surf.draw_text(text, rx, y3 + s(14) + big_a, c1_max_x, &fan_txt, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                    surf.draw_text(text, col2, y3 + lbl_a, c2_max_x, l_g_clk, 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                    surf.draw_text(text, col2, y3 + s(14) + big_a, c2_max_x, &clk_txt, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                }

                if gl.show_pairs {
                    // `gpu_stats_layout` guarantees every value fits: no ellipsis needed.
                    let (px0, vx) = (gl.pairs_x, gl.pairs_x + gl.val_dx);
                    let mut sy = y + gl.pairs_dy;
                    for (i, (k, v)) in gpu_pairs.iter().enumerate() {
                        if sy + s(14) > body_y + body_h { break; }
                        if gl.split & (1 << i) != 0 {
                            surf.draw_text(text, px0, sy + lbl_a, rx + rw, k, GPU_PAIR_PT, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                            sy += gl.pair_row;
                            for line in wrap_words(text, v, rx + rw - px0, GPU_PAIR_PT, scale * PT_TO_PX) {
                                if sy + s(14) > body_y + body_h { break; }
                                surf.draw_text(text, px0, sy + lbl_a, rx + rw, &line, GPU_PAIR_PT, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                                sy += gl.pair_row;
                            }
                        } else if gl.right_align_pairs {
                            let vw = text.measure_width(v, GPU_PAIR_PT, scale * PT_TO_PX, FontRole::UiRegular);
                            let k_max_x = (rx + rw - vw - s(4)).max(px0);
                            surf.draw_text(text, px0, sy + lbl_a, k_max_x, k, GPU_PAIR_PT, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                            draw_text_right(surf, text, rx + rw, sy + lbl_a, k_max_x, v, GPU_PAIR_PT, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                            sy += gl.pair_row;
                        } else {
                            surf.draw_text(text, px0, sy + lbl_a, vx - s(4), k, GPU_PAIR_PT, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                            surf.draw_text(text, vx, sy + lbl_a, rx + rw, v, GPU_PAIR_PT, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                            sy += gl.pair_row;
                        }
                    }
                }
            }
        }
    }
}

pub(crate) fn build_details_rows<'a>(tel: &'a Telemetry, ui: &UiState) -> Vec<&'a ProcEntry> {
    let q = ui.search_text.trim().to_lowercase();
    let mut rows: Vec<&ProcEntry> = tel
        .procs
        .iter()
        .filter(|p| {
            if !ui.show_kernel_threads && crate::telemetry::is_kernel_thread(p) {
                return false;
            }
            q.is_empty()
                || p.name.to_lowercase().contains(&q)
                || p.pid.to_string().contains(&q)
                || p.cmdline.to_lowercase().contains(&q)
        })
        .collect();
    rows.sort_by(|a, b| {
        let ord = match ui.sort_col {
            SortCol::Pid => a.pid.cmp(&b.pid),
            SortCol::Status => a.status.cmp(&b.status),
            SortCol::Cpu => cmp_shown(a.cpu_pct as f64, b.cpu_pct as f64, CPU_QUANTUM),
            SortCol::Memory => a.rss_anon_kb.cmp(&b.rss_anon_kb),
            SortCol::User => a.user.cmp(&b.user),
            _ => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
        };
        // Equal shown values keep a fixed order (name, then PID) so rows do
        // not swap places on every refresh tick.
        directed(ord, ui.sort_asc)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then(a.pid.cmp(&b.pid))
    });
    rows
}

#[allow(clippy::too_many_arguments)]
fn render_details(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let sb_w = s(17);
    let tw = (pw - sb_w).max(s(320));
    let hdr_h = s(26);

    let layout = compute_table_layout(ui, TableKind::Details, tw, scale);
    let x_name = layout.xs[0];
    let c_name = layout.ws[0];
    let x_pid = layout.xs[1];
    let c_pid = layout.ws[1];
    let x_stat = layout.xs[2];
    let c_stat = layout.ws[2];
    let x_user = layout.xs[3];
    let c_user = layout.ws[3];
    let x_cpu = layout.xs[4];
    let c_cpu = layout.ws[4];
    let x_mem = layout.xs[5];
    let c_mem = layout.ws[5];
    let x_thr = layout.xs[6];
    let c_thr = layout.ws[6];
    let x_pri = layout.xs[7];
    let c_pri = layout.ws[7];
    let x_cmd = layout.xs[8];
    let c_cmd = layout.ws[8];

    surf.fill_rect(0, body_y, pw, hdr_h, pal.bg);
    surf.fill_rect(0, body_y + hdr_h - 1, pw, 1, pal.line);
    let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    for (col_idx, (cx, cw, lbl, ralign, sc)) in [
        (x_name, c_name, i18n::tr("Name"), false, Some(SortCol::Name)),
        (x_pid, c_pid, i18n::tr("PID"), true, Some(SortCol::Pid)),
        (x_stat, c_stat, i18n::tr("Status"), false, Some(SortCol::Status)),
        (x_user, c_user, i18n::tr("User name"), false, Some(SortCol::User)),
        (x_cpu, c_cpu, i18n::tr("CPU"), true, Some(SortCol::Cpu)),
        (x_mem, c_mem, i18n::tr("Memory (private)"), true, Some(SortCol::Memory)),
        (x_thr, c_thr, i18n::tr("Threads"), true, None),
        (x_pri, c_pri, i18n::tr("Priority"), false, None),
        (x_cmd, c_cmd, i18n::tr("Command line"), false, None),
    ]
    .into_iter()
    .enumerate()
    {
        if cw == 0 {
            continue;
        }
        if let Some((vx, vw)) = clip_rect_x(cx, cw, 0, tw) {
            let hov = ui.hover_col_divider.is_none()
                && ui.active_col_drag.is_none()
                && pt_in(ui.hover_xy.0, ui.hover_xy.1, vx, body_y, vw, hdr_h);
            if hov {
                let hw = if cx + cw <= tw { (vw - 1).max(0) } else { vw };
                surf.fill_rect(vx, body_y, hw, hdr_h - 1, pal.hover_soft);
            }
            if sc == Some(ui.sort_col) {
                let chev_x = cx + cw / 2;
                if chev_x > s(4) && chev_x < tw - s(4) {
                    draw_chevron(
                        surf,
                        chev_x,
                        body_y + s(4),
                        s(5),
                        if ui.sort_asc { 2 } else { 1 },
                        pal.grey,
                    );
                }
            }
            if ralign {
                draw_cell_text_right(
                    surf,
                    text,
                    cx + cw - s(6),
                    body_y + (hdr_h - llh) / 2 + la,
                    cx + s(2),
                    cx + cw - s(2),
                    tw,
                    lbl,
                    9.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.dim,
                );
            } else {
                draw_cell_text_left(
                    surf,
                    text,
                    cx + s(6),
                    body_y + (hdr_h - llh) / 2 + la,
                    cx + cw - s(4),
                    tw,
                    lbl,
                    9.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.dim,
                );
            }
            if let Some(col) = sc {
                hits.push(HitRect {
                    x: vx,
                    y: body_y,
                    w: vw,
                    h: hdr_h,
                    target: HitTarget::SortCol(col),
                });
            } else {
                hits.push(HitRect {
                    x: vx,
                    y: body_y,
                    w: vw,
                    h: hdr_h,
                    target: HitTarget::ColHeader {
                        tab: TableKind::Details,
                        col: col_idx,
                    },
                });
            }
        }
        draw_col_divider_line(surf, ui, pal, TableKind::Details, col_idx, cx + cw, body_y, hdr_h, tw);
    }
    push_col_divider_hits(TableKind::Details, &layout, body_y, hdr_h, tw, scale, hits);

    let rows = build_details_rows(tel, ui);

    let hsb_h = if layout.has_hscroll { s(17) } else { 0 };
    let list_y = body_y + hdr_h;
    let list_h = (body_h - hdr_h - hsb_h).max(1);
    let row_h = s(22);
    let vis_rows = (list_h / row_h).max(1) as usize;
    ui.last_total_rows = rows.len();
    ui.last_vis_rows = vis_rows;
    ui.rendered_rows = rows.iter().map(|p| Some(SelectableRow::Detail { pid: p.pid })).collect();
    ui.scroll_track_y = list_y;
    ui.scroll_track_h = list_h;
    ui.hscroll_track_x = 0;
    ui.hscroll_track_w = tw;
    ui.scroll_row = ui.scroll_row.min(rows.len().saturating_sub(vis_rows));
    let name_col_r = (x_name + c_name).min(tw);

    for (slot, p) in rows.iter().skip(ui.scroll_row).take(vis_rows + 1).enumerate() {
        let ry = list_y + (slot as i32) * row_h;
        if ry >= list_y + list_h {
            break;
        }
        let rh = row_h.min(list_y + list_h - ry);
        let sel = ui.selected_pid == Some(p.pid);
        let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, tw, rh);
        if sel {
            surf.fill_rect(0, ry, tw, rh, pal.sel_active);
        } else if hov {
            surf.fill_rect(0, ry, tw, rh, pal.hover);
        }
        let ic_x = x_name + s(6);
        let ic_sz = s(16);
        if ic_x + ic_sz > 0 && ic_x + ic_sz <= name_col_r {
            draw_item_icon(surf, icons, &p.icon_key, &p.name, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
        }
        let by = ry + (row_h - llh) / 2 + la;
        if c_name > 0 {
            draw_cell_text_left(surf, text, x_name + s(26), by, x_name + c_name - s(4), tw, crate::telemetry::full_process_name(&p.name, &p.cmdline), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_pid > 0 {
            draw_cell_text_right(surf, text, x_pid + c_pid - s(6), by, x_pid + s(2), x_pid + c_pid - s(2), tw, &p.pid.to_string(), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_stat > 0 {
            let st_disp = i18n::tr_dyn(&p.status);
            draw_cell_text_left(surf, text, x_stat + s(6), by, x_stat + c_stat - s(4), tw, &st_disp, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_user > 0 {
            draw_cell_text_left(surf, text, x_user + s(6), by, x_user + c_user - s(4), tw, &p.user, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_cpu > 0 {
            draw_cell_text_right(surf, text, x_cpu + c_cpu - s(6), by, x_cpu + s(2), x_cpu + c_cpu - s(2), tw, &format!("{:.1}", p.cpu_pct), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_mem > 0 {
            draw_cell_text_right(surf, text, x_mem + c_mem - s(6), by, x_mem + s(2), x_mem + c_mem - s(2), tw, &format!("{} K", p.rss_anon_kb), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_thr > 0 {
            draw_cell_text_right(surf, text, x_thr + c_thr - s(6), by, x_thr + s(2), x_thr + c_thr - s(2), tw, &p.threads.to_string(), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_pri > 0 {
            let pri_disp = i18n::tr_dyn(&p.priority);
            draw_cell_text_left(surf, text, x_pri + s(6), by, x_pri + c_pri - s(4), tw, &pri_disp, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_cmd > 0 {
            draw_cell_text_left(surf, text, x_cmd + s(6), by, x_cmd + c_cmd - s(4), tw, &p.cmdline, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
        }
        hits.push(HitRect { x: 0, y: ry, w: tw, h: rh, target: HitTarget::DetailRow { pid: p.pid } });
    }
    ui.last_vscroll = draw_scrollbar(surf, tw, list_y, sb_w, list_h, ui.scroll_row, rows.len(), vis_rows, pal, ui.hover_xy, hits);
    if layout.has_hscroll {
        draw_hscrollbar(surf, 0, list_y + list_h, tw, hsb_h, ui.h_scroll, layout.total_w_log, layout.view_w_log, pal, ui.hover_xy, hits);
        surf.fill_rect(tw, list_y + list_h, sb_w, hsb_h, pal.scroll_bg);
    }
}

fn build_services_rows<'a>(tel: &'a Telemetry, ui: &UiState) -> Vec<(usize, &'a crate::telemetry::ServiceItem)> {
    let q = ui.search_text.trim().to_lowercase();
    tel.services
        .iter()
        .enumerate()
        .filter(|(_, sv)| {
            q.is_empty()
                || sv.name.to_lowercase().contains(&q)
                || sv.description.to_lowercase().contains(&q)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_services(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    tel: &Telemetry,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let sb_w = s(17);
    let tw = (pw - sb_w).max(s(320));
    let hdr_h = s(26);

    let layout = compute_table_layout(ui, TableKind::Services, tw, scale);
    let x_name = layout.xs[0];
    let c_name = layout.ws[0];
    let x_pid = layout.xs[1];
    let c_pid = layout.ws[1];
    let x_desc = layout.xs[2];
    let c_desc = layout.ws[2];
    let x_stat = layout.xs[3];
    let c_stat = layout.ws[3];
    let x_grp = layout.xs[4];
    let c_grp = layout.ws[4];
    let x_stype = layout.xs[5];
    let c_stype = layout.ws[5];

    surf.fill_rect(0, body_y, pw, hdr_h, pal.bg);
    surf.fill_rect(0, body_y + hdr_h - 1, pw, 1, pal.line);
    let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    for (col_idx, (cx, cw, lbl, ralign)) in [
        (x_name, c_name, i18n::tr("Name"), false),
        (x_pid, c_pid, i18n::tr("PID"), true),
        (x_desc, c_desc, i18n::tr("Description"), false),
        (x_stat, c_stat, i18n::tr("Status"), false),
        (x_grp, c_grp, i18n::tr("Group"), false),
        (x_stype, c_stype, i18n::tr("Startup type"), false),
    ]
    .into_iter()
    .enumerate()
    {
        if cw == 0 {
            continue;
        }
        if let Some((vx, vw)) = clip_rect_x(cx, cw, 0, tw) {
            let hov = ui.hover_col_divider.is_none()
                && ui.active_col_drag.is_none()
                && pt_in(ui.hover_xy.0, ui.hover_xy.1, vx, body_y, vw, hdr_h);
            if hov {
                let hw = if cx + cw <= tw { (vw - 1).max(0) } else { vw };
                surf.fill_rect(vx, body_y, hw, hdr_h - 1, pal.hover_soft);
            }
            if ralign {
                draw_cell_text_right(surf, text, cx + cw - s(6), body_y + (hdr_h - llh) / 2 + la, cx + s(2), cx + cw - s(2), tw, lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            } else {
                draw_cell_text_left(surf, text, cx + s(6), body_y + (hdr_h - llh) / 2 + la, cx + cw - s(4), tw, lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            }
            hits.push(HitRect {
                x: vx,
                y: body_y,
                w: vw,
                h: hdr_h,
                target: HitTarget::ColHeader {
                    tab: TableKind::Services,
                    col: col_idx,
                },
            });
        }
        draw_col_divider_line(surf, ui, pal, TableKind::Services, col_idx, cx + cw, body_y, hdr_h, tw);
    }
    push_col_divider_hits(TableKind::Services, &layout, body_y, hdr_h, tw, scale, hits);

    let rows = build_services_rows(tel, ui);

    let hsb_h = if layout.has_hscroll { s(17) } else { 0 };
    let list_y = body_y + hdr_h;
    let list_h = (body_h - hdr_h - hsb_h).max(1);
    let row_h = s(22);
    let vis_rows = (list_h / row_h).max(1) as usize;
    ui.last_total_rows = rows.len();
    ui.last_vis_rows = vis_rows;
    ui.rendered_rows = rows.iter().map(|(orig_i, _)| Some(SelectableRow::Service(*orig_i))).collect();
    ui.scroll_track_y = list_y;
    ui.scroll_track_h = list_h;
    ui.hscroll_track_x = 0;
    ui.hscroll_track_w = tw;
    ui.scroll_row = ui.scroll_row.min(rows.len().saturating_sub(vis_rows));
    let name_col_r = (x_name + c_name).min(tw);

    for (slot, (orig_i, sv)) in rows.iter().skip(ui.scroll_row).take(vis_rows + 1).enumerate() {
        let ry = list_y + (slot as i32) * row_h;
        if ry >= list_y + list_h {
            break;
        }
        let rh = row_h.min(list_y + list_h - ry);
        let sel = ui.selected_service == Some(*orig_i);
        let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, tw, rh);
        if sel {
            surf.fill_rect(0, ry, tw, rh, pal.sel_active);
        } else if hov {
            surf.fill_rect(0, ry, tw, rh, pal.hover);
        }
        let running = sv.status == "Running";
        let gcol = if running { pal.dim } else { pal.grey };
        let ic_x = x_name + s(6);
        let ic_sz = s(14);
        if ic_x + ic_sz > 0 && ic_x + ic_sz <= name_col_r {
            draw_gear_icon(surf, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, gcol);
        }
        let tcol = if running { pal.text } else { pal.grey };
        let by = ry + (row_h - llh) / 2 + la;
        draw_cell_text_left(surf, text, x_name + s(26), by, x_pid - s(4), tw, &sv.name, 9.0, scale * PT_TO_PX, FontRole::UiRegular, tcol);
        if let Some(pid) = sv.pid {
            draw_cell_text_right(surf, text, x_pid + c_pid - s(6), by, x_pid + s(2), x_pid + c_pid - s(2), tw, &pid.to_string(), 9.0, scale * PT_TO_PX, FontRole::UiRegular, tcol);
        }
        let sv_stat = i18n::tr_dyn(&sv.status);
        let sv_grp = i18n::tr_dyn(&sv.group);
        let sv_stype = i18n::tr_dyn(&sv.startup_type);
        draw_cell_text_left(surf, text, x_desc + s(6), by, x_stat - s(4), tw, &sv.description, 9.0, scale * PT_TO_PX, FontRole::UiRegular, tcol);
        draw_cell_text_left(surf, text, x_stat + s(6), by, x_grp - s(4), tw, &sv_stat, 9.0, scale * PT_TO_PX, FontRole::UiRegular, tcol);
        draw_cell_text_left(surf, text, x_grp + s(6), by, x_stype - s(4), tw, &sv_grp, 9.0, scale * PT_TO_PX, FontRole::UiRegular, tcol);
        draw_cell_text_left(surf, text, x_stype + s(6), by, x_stype + c_stype - s(4), tw, &sv_stype, 9.0, scale * PT_TO_PX, FontRole::UiRegular, tcol);
        hits.push(HitRect { x: 0, y: ry, w: tw, h: rh, target: HitTarget::ServiceRow(*orig_i) });
    }
    ui.last_vscroll = draw_scrollbar(surf, tw, list_y, sb_w, list_h, ui.scroll_row, rows.len(), vis_rows, pal, ui.hover_xy, hits);
    if layout.has_hscroll {
        draw_hscrollbar(surf, 0, list_y + list_h, tw, hsb_h, ui.h_scroll, layout.total_w_log, layout.view_w_log, pal, ui.hover_xy, hits);
        surf.fill_rect(tw, list_y + list_h, sb_w, hsb_h, pal.scroll_bg);
    }
}

fn build_startup_rows<'a>(tel: &'a Telemetry, ui: &UiState) -> Vec<(usize, &'a crate::telemetry::StartupItem)> {
    let q = ui.search_text.trim().to_lowercase();
    tel.startup
        .iter()
        .enumerate()
        .filter(|(_, it)| q.is_empty() || it.name.to_lowercase().contains(&q))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_startup(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let sb_w = s(17);
    let tw = (pw - sb_w).max(s(320));
    let hdr_h = s(26);

    let layout = compute_table_layout(ui, TableKind::Startup, tw, scale);
    let x_name = layout.xs[0];
    let c_name = layout.ws[0];
    let x_pub = layout.xs[1];
    let c_pub = layout.ws[1];
    let x_stat = layout.xs[2];
    let c_stat = layout.ws[2];
    let x_imp = layout.xs[3];
    let c_imp = layout.ws[3];

    surf.fill_rect(0, body_y, pw, hdr_h, pal.bg);
    surf.fill_rect(0, body_y + hdr_h - 1, pw, 1, pal.line);
    let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    for (col_idx, (cx, cw, lbl)) in [
        (x_name, c_name, i18n::tr("Name")),
        (x_pub, c_pub, i18n::tr("Publisher")),
        (x_stat, c_stat, i18n::tr("Status")),
        (x_imp, c_imp, i18n::tr("Startup impact")),
    ]
    .into_iter()
    .enumerate()
    {
        if cw == 0 {
            continue;
        }
        if let Some((vx, vw)) = clip_rect_x(cx, cw, 0, tw) {
            let hov = ui.hover_col_divider.is_none()
                && ui.active_col_drag.is_none()
                && pt_in(ui.hover_xy.0, ui.hover_xy.1, vx, body_y, vw, hdr_h);
            if hov {
                let hw = if cx + cw <= tw { (vw - 1).max(0) } else { vw };
                surf.fill_rect(vx, body_y, hw, hdr_h - 1, pal.hover_soft);
            }
            draw_cell_text_left(surf, text, cx + s(8), body_y + (hdr_h - llh) / 2 + la, cx + cw - s(4), tw, lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            hits.push(HitRect {
                x: vx,
                y: body_y,
                w: vw,
                h: hdr_h,
                target: HitTarget::ColHeader {
                    tab: TableKind::Startup,
                    col: col_idx,
                },
            });
        }
        draw_col_divider_line(surf, ui, pal, TableKind::Startup, col_idx, cx + cw, body_y, hdr_h, tw);
    }
    push_col_divider_hits(TableKind::Startup, &layout, body_y, hdr_h, tw, scale, hits);

    let rows = build_startup_rows(tel, ui);
    let hsb_h = if layout.has_hscroll { s(17) } else { 0 };
    let list_y = body_y + hdr_h;
    let list_h = (body_h - hdr_h - hsb_h).max(1);
    let row_h = s(24);
    let vis_rows = (list_h / row_h).max(1) as usize;
    ui.last_total_rows = rows.len();
    ui.last_vis_rows = vis_rows;
    ui.rendered_rows = rows.iter().map(|(orig_i, _)| Some(SelectableRow::Startup(*orig_i))).collect();
    ui.scroll_track_y = list_y;
    ui.scroll_track_h = list_h;
    ui.hscroll_track_x = 0;
    ui.hscroll_track_w = tw;
    ui.scroll_row = ui.scroll_row.min(rows.len().saturating_sub(vis_rows));
    let name_col_r = (x_name + c_name).min(tw);

    for (slot, (orig_i, it)) in rows.iter().skip(ui.scroll_row).take(vis_rows + 1).enumerate() {
        let ry = list_y + (slot as i32) * row_h;
        if ry >= list_y + list_h {
            break;
        }
        let rh = row_h.min(list_y + list_h - ry);
        let sel = ui.selected_startup == Some(*orig_i);
        let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, tw, rh);
        if sel {
            surf.fill_rect(0, ry, tw, rh, pal.sel_active);
        } else if hov {
            surf.fill_rect(0, ry, tw, rh, pal.hover);
        }
        let by = ry + (row_h - llh) / 2 + la;
        let col = if it.enabled { pal.text } else { pal.grey };
        let ic_x = x_name + s(8);
        let ic_sz = s(16);
        if ic_x + ic_sz > 0 && ic_x + ic_sz <= name_col_r {
            draw_item_icon(surf, icons, &it.icon_key, &it.name, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
        }
        let pub_disp = i18n::tr_dyn(&it.publisher);
        let imp_disp = i18n::tr_dyn(&it.impact);
        draw_cell_text_left(surf, text, x_name + s(30), by, x_pub - s(6), tw, &it.name, 9.0, scale * PT_TO_PX, FontRole::UiRegular, col);
        draw_cell_text_left(surf, text, x_pub + s(8), by, x_stat - s(6), tw, &pub_disp, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
        draw_cell_text_left(surf, text, x_stat + s(8), by, x_imp - s(6), tw, if it.enabled { i18n::tr("Enabled") } else { i18n::tr("Disabled") }, 9.0, scale * PT_TO_PX, FontRole::UiRegular, col);
        draw_cell_text_left(surf, text, x_imp + s(8), by, x_imp + c_imp - s(6), tw, &imp_disp, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
        hits.push(HitRect { x: 0, y: ry, w: tw, h: rh, target: HitTarget::StartupRow(*orig_i) });
    }
    ui.last_vscroll = draw_scrollbar(surf, tw, list_y, sb_w, list_h, ui.scroll_row, rows.len(), vis_rows, pal, ui.hover_xy, hits);
    if layout.has_hscroll {
        draw_hscrollbar(surf, 0, list_y + list_h, tw, hsb_h, ui.h_scroll, layout.total_w_log, layout.view_w_log, pal, ui.hover_xy, hits);
        surf.fill_rect(tw, list_y + list_h, sb_w, hsb_h, pal.scroll_bg);
    }
}

fn build_app_history_rows<'a>(tel: &'a Telemetry, ui: &UiState) -> Vec<(&'a String, &'a crate::telemetry::AppHistEntry)> {
    let mut rows: Vec<(&String, &crate::telemetry::AppHistEntry)> = tel.app_history.iter().collect();
    rows.sort_by(|(_, a), (_, b)| {
        let ord = match ui.app_hist_sort {
            0 => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
            2 => a
                .net_bytes
                .partial_cmp(&b.net_bytes)
                .unwrap_or(std::cmp::Ordering::Equal),
            3 => a
                .gpu_secs
                .partial_cmp(&b.gpu_secs)
                .unwrap_or(std::cmp::Ordering::Equal),
            4 => a.last_seen.cmp(&b.last_seen),
            _ => a
                .cpu_secs
                .partial_cmp(&b.cpu_secs)
                .unwrap_or(std::cmp::Ordering::Equal),
        };
        directed(ord, ui.app_hist_asc).then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    rows
}

#[allow(clippy::too_many_arguments)]
fn render_app_history(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let sb_w = s(17);
    let tw = (pw - sb_w).max(s(320));
    let top_h = s(46);
    let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let since_txt = if tel.app_history_since.is_empty() {
        i18n::tr("Resource usage since Task Manager started for the current user account and the system.").to_string()
    } else {
        memtools::tr_with(Str::UsageSince, &[("date", &tel.app_history_since)])
    };
    surf.draw_text(text, s(12), body_y + s(8) + la, pw - s(12), &since_txt, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
    let clr_lbl = i18n::tr("Delete usage history");
    let clr_w = text.measure_width(clr_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(8);
    surf.draw_text(text, s(12), body_y + s(27) + la, s(12) + clr_w, clr_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.link);
    hits.push(HitRect { x: s(10), y: body_y + s(24), w: clr_w, h: s(20), target: HitTarget::ClearAppHistory });

    let hy = body_y + top_h;
    let hdr_h = s(26);
    surf.fill_rect(0, hy, pw, hdr_h, pal.bg);
    surf.fill_rect(0, hy + hdr_h - 1, pw, 1, pal.line);

    let layout = compute_table_layout(ui, TableKind::AppHistory, tw, scale);
    let x_name = layout.xs[0];
    let c_name = layout.ws[0];
    let x_cpu = layout.xs[1];
    let c_cpu = layout.ws[1];
    let x_net = layout.xs[2];
    let c_net = layout.ws[2];
    let x_gpu = layout.xs[3];
    let c_gpu = layout.ws[3];
    let x_last = layout.xs[4];
    let c_last = layout.ws[4];

    for (col_idx, cx, cw, lbl) in [
        (0usize, x_name, c_name, i18n::tr("Name")),
        (1usize, x_cpu, c_cpu, i18n::tr("CPU time")),
        (2usize, x_net, c_net, i18n::tr("Network")),
        (3usize, x_gpu, c_gpu, i18n::tr("GPU time")),
        (4usize, x_last, c_last, i18n::tr("Last used")),
    ] {
        if let Some((vx, vw)) = clip_rect_x(cx, cw, 0, tw) {
            let hov = ui.hover_col_divider.is_none()
                && ui.active_col_drag.is_none()
                && pt_in(ui.hover_xy.0, ui.hover_xy.1, vx, hy, vw, hdr_h);
            if hov {
                let hw = if cx + cw <= tw { (vw - 1).max(0) } else { vw };
                surf.fill_rect(vx, hy, hw, hdr_h - 1, pal.hover_soft);
            }
            if ui.app_hist_sort == col_idx {
                let chev_x = cx + cw - s(14);
                if chev_x > cx + s(4) && chev_x > s(4) && chev_x < tw - s(4) {
                    draw_chevron(surf, chev_x, hy + s(8), s(6), if ui.app_hist_asc { 2 } else { 1 }, pal.grey);
                }
            }
            draw_cell_text_left(surf, text, cx + s(8), hy + (hdr_h - llh) / 2 + la, cx + cw - s(4), tw, lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            hits.push(HitRect { x: vx, y: hy, w: vw, h: hdr_h, target: HitTarget::AppHistSort(col_idx) });
        }
        draw_col_divider_line(surf, ui, pal, TableKind::AppHistory, col_idx, cx + cw, hy, hdr_h, tw);
    }
    push_col_divider_hits(TableKind::AppHistory, &layout, hy, hdr_h, tw, scale, hits);

    let rows = build_app_history_rows(tel, ui);

    let hsb_h = if layout.has_hscroll { s(17) } else { 0 };
    let list_y = hy + hdr_h;
    let list_h = (body_h - top_h - hdr_h - hsb_h).max(1);
    let row_h = s(22);
    let vis_rows = (list_h / row_h).max(1) as usize;
    ui.last_total_rows = rows.len();
    ui.last_vis_rows = vis_rows;
    ui.rendered_rows = rows.iter().map(|(k, _)| Some(SelectableRow::AppHist((*k).clone()))).collect();
    ui.scroll_track_y = list_y;
    ui.scroll_track_h = list_h;
    ui.hscroll_track_x = 0;
    ui.hscroll_track_w = tw;
    ui.scroll_row = ui.scroll_row.min(rows.len().saturating_sub(vis_rows));
    let name_col_r = (x_name + c_name).min(tw);

    for (slot, (k, r)) in rows.iter().skip(ui.scroll_row).take(vis_rows + 1).enumerate() {
        let ry = list_y + (slot as i32) * row_h;
        if ry >= list_y + list_h {
            break;
        }
        let rh = row_h.min(list_y + list_h - ry);
        let sel = ui.selected_app_hist.as_deref() == Some(k.as_str());
        let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, tw, rh);
        if sel {
            surf.fill_rect(0, ry, tw, rh, pal.sel_active);
        } else if hov {
            surf.fill_rect(0, ry, tw, rh, pal.hover);
        }
        let ic_x = x_name + s(8);
        let ic_sz = s(16);
        if ic_x + ic_sz > 0 && ic_x + ic_sz <= name_col_r {
            draw_item_icon(surf, icons, &r.icon, &r.name, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
        }
        let by = ry + (row_h - llh) / 2 + la;
        draw_cell_text_left(surf, text, x_name + s(30), by, x_cpu - s(8), tw, &r.name, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        draw_cell_text_right(surf, text, x_net - s(8), by, x_cpu + s(4), x_net - s(2), tw, &fmt_hms(r.cpu_secs), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        draw_cell_text_right(surf, text, x_gpu - s(8), by, x_net + s(4), x_gpu - s(2), tw, &fmt_total_bytes(r.net_bytes), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        draw_cell_text_right(surf, text, x_last - s(8), by, x_gpu + s(4), x_last - s(2), tw, &fmt_hms(r.gpu_secs), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        if r.last_seen > 0 {
            draw_cell_text_right(surf, text, x_last + c_last - s(8), by, x_last + s(4), x_last + c_last - s(2), tw, &fmt_epoch_local(r.last_seen), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        hits.push(HitRect {
            x: 0,
            y: ry,
            w: tw,
            h: rh,
            target: HitTarget::AppHistRow { key: (*k).clone(), name: r.name.clone() },
        });
    }
    ui.last_vscroll = draw_scrollbar(surf, tw, list_y, sb_w, list_h, ui.scroll_row, rows.len(), vis_rows, pal, ui.hover_xy, hits);
    if layout.has_hscroll {
        draw_hscrollbar(surf, 0, list_y + list_h, tw, hsb_h, ui.h_scroll, layout.total_w_log, layout.view_w_log, pal, ui.hover_xy, hits);
        surf.fill_rect(tw, list_y + list_h, sb_w, hsb_h, pal.scroll_bg);
    }
}

enum FlatUserRow<'a> {
    User(&'a crate::telemetry::UserRow),
    Group { uid: u32, g: &'a ProcGroup },
    Proc { proc: &'a ProcEntry },
}

pub(crate) fn sort_users(users: &[crate::telemetry::UserRow], sort_col: SortCol, sort_asc: bool) -> Vec<&crate::telemetry::UserRow> {
    let mut sorted: Vec<&crate::telemetry::UserRow> = users.iter().collect();
    sorted.sort_by(|a, b| {
        let ord = match sort_col {
            SortCol::Status => a.status.cmp(&b.status),
            SortCol::Cpu => cmp_shown(a.cpu_pct as f64, b.cpu_pct as f64, CPU_QUANTUM),
            SortCol::Memory => cmp_shown(a.mem_kb as f64, b.mem_kb as f64, MEM_KB_QUANTUM),
            SortCol::Disk => cmp_shown(a.disk_bps, b.disk_bps, DISK_BPS_QUANTUM),
            SortCol::Network => cmp_shown(a.net_bps, b.net_bps, NET_BPS_QUANTUM),
            SortCol::Gpu => cmp_shown(a.gpu_pct as f64, b.gpu_pct as f64, GPU_QUANTUM),
            _ => a.user.to_ascii_lowercase().cmp(&b.user.to_ascii_lowercase()),
        };
        directed(ord, sort_asc)
            .then_with(|| a.user.to_ascii_lowercase().cmp(&b.user.to_ascii_lowercase()))
            .then_with(|| a.uid.cmp(&b.uid))
    });
    sorted
}

fn build_users_flat<'a>(tel: &'a Telemetry, ui: &UiState) -> Vec<FlatUserRow<'a>> {
    let cmp_group = |a: &&ProcGroup, b: &&ProcGroup| -> std::cmp::Ordering {
        directed(cmp_group_metric(a, b, ui.sort_col), ui.sort_asc).then_with(|| cmp_group_name(a, b))
    };

    let sorted_users = sort_users(&tel.users, ui.sort_col, ui.sort_asc);
    let mut flat: Vec<FlatUserRow> = Vec::new();
    for u in sorted_users {
        flat.push(FlatUserRow::User(u));
        if ui.expanded_users.contains(&u.uid) {
            let mut groups: Vec<&ProcGroup> = u.groups.iter().collect();
            groups.sort_by(cmp_group);
            for g in groups {
                flat.push(FlatUserRow::Group { uid: u.uid, g });
                if g.children.len() > 1 && ui.expanded_user_groups.contains(&g.key) {
                    for c in &g.children {
                        flat.push(FlatUserRow::Proc { proc: c });
                    }
                }
            }
        }
    }
    flat
}

#[allow(clippy::too_many_arguments)]
fn render_users(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let sb_w = s(17);
    let tw = (pw - sb_w).max(s(320));
    let hdr_h = s(48);

    // Auto-expand logged-in users on first fill (matching C++ `view->expandToDepth(0)`)!
    if !ui.users_auto_expanded && !tel.users.is_empty() {
        for u in &tel.users {
            ui.expanded_users.insert(u.uid);
        }
        ui.users_auto_expanded = true;
    }

    let layout = compute_table_layout(ui, TableKind::Users, tw, scale);
    let x_user = layout.xs[0];
    let c_user = layout.ws[0];
    let x_status = layout.xs[1];
    let c_status = layout.ws[1];
    let x_cpu = layout.xs[2];
    let c_cpu = layout.ws[2];
    let x_mem = layout.xs[3];
    let c_mem = layout.ws[3];
    let x_disk = layout.xs[4];
    let c_disk = layout.ws[4];
    let x_net = layout.xs[5];
    let c_net = layout.ws[5];

    surf.fill_rect(0, body_y, pw, hdr_h, pal.bg);
    surf.fill_rect(0, body_y + hdr_h - 1, pw, 1, pal.line);

    let (tot_a, _, _) = text.line_metrics(12.0, scale * PT_TO_PX, FontRole::UiRegular);
    let (lbl_a, _, _) = text.line_metrics(8.8, scale * PT_TO_PX, FontRole::UiRegular);
    let (ra, _, rlh) = text.line_metrics(9.2, scale * PT_TO_PX, FontRole::UiRegular);

    let cols: [(i32, i32, &str, Option<String>, SortCol); 6] = [
        (x_user, c_user, i18n::tr("User"), None, SortCol::Name),
        (x_status, c_status, i18n::tr("Status"), None, SortCol::Status),
        (x_cpu, c_cpu, i18n::tr("CPU"), Some(format!("{}%", tel.cpu_pct.round() as u32)), SortCol::Cpu),
        (x_mem, c_mem, i18n::tr("Memory"), Some(format!("{}%", tel.total_mem_pct())), SortCol::Memory),
        (x_disk, c_disk, i18n::tr("Disk"), Some(format!("{}%", tel.total_disk_pct())), SortCol::Disk),
        (x_net, c_net, i18n::tr("Network"), Some(format!("{}%", tel.total_net_pct())), SortCol::Network),
    ];
    for (col_idx, (cx, cw, lbl, top_val, scol)) in cols.into_iter().enumerate() {
        if let Some((vx, vw)) = clip_rect_x(cx, cw, 0, tw) {
            let hov = ui.hover_col_divider.is_none()
                && ui.active_col_drag.is_none()
                && pt_in(ui.hover_xy.0, ui.hover_xy.1, vx, body_y, vw, hdr_h);
            if hov {
                let hw = if cx + cw <= tw { (vw - 1).max(0) } else { vw };
                surf.fill_rect(vx, body_y, hw, hdr_h - 1, pal.hover_soft);
            }
            if ui.sort_col == scol {
                let chev_x = cx + cw / 2;
                if chev_x > s(4) && chev_x < tw - s(4) {
                    draw_chevron(surf, chev_x, body_y + s(5), s(6), if ui.sort_asc { 2 } else { 1 }, pal.grey);
                }
            }
            if let Some(tv) = top_val {
                draw_cell_text_right(surf, text, cx + cw - s(8), body_y + s(11) + tot_a, cx + s(2), cx + cw - s(2), tw, &tv, 12.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                draw_cell_text_right(surf, text, cx + cw - s(8), body_y + s(31) + lbl_a, cx + s(2), cx + cw - s(2), tw, lbl, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            } else {
                draw_cell_text_left(surf, text, cx + s(8), body_y + s(31) + lbl_a, cx + cw - s(4), tw, lbl, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            }
            hits.push(HitRect { x: vx, y: body_y, w: vw, h: hdr_h, target: HitTarget::SortCol(scol) });
        }
        draw_col_divider_line(surf, ui, pal, TableKind::Users, col_idx, cx + cw, body_y, hdr_h, tw);
    }
    push_col_divider_hits(TableKind::Users, &layout, body_y, hdr_h, tw, scale, hits);

    let flat = build_users_flat(tel, ui);

    let hsb_h = if layout.has_hscroll { s(17) } else { 0 };
    let list_y = body_y + hdr_h;
    let list_h = (body_h - hdr_h - hsb_h).max(1);
    let row_h = s(22);
    let vis_rows = (list_h / row_h).max(1) as usize;
    ui.last_total_rows = flat.len();
    ui.last_vis_rows = vis_rows;
    ui.rendered_rows = flat
        .iter()
        .map(|row| match row {
            FlatUserRow::User(u) => Some(SelectableRow::User(u.uid)),
            FlatUserRow::Group { uid, g } => Some(SelectableRow::UserGroup {
                uid: *uid,
                key: g.key.clone(),
                pid: g.children.first().map(|c| c.pid).unwrap_or(0),
            }),
            FlatUserRow::Proc { proc } => Some(SelectableRow::UserProc { pid: proc.pid }),
        })
        .collect();
    ui.scroll_track_y = list_y;
    ui.scroll_track_h = list_h;
    ui.hscroll_track_x = 0;
    ui.hscroll_track_w = tw;
    ui.scroll_row = ui.scroll_row.min(flat.len().saturating_sub(vis_rows));

    let mem_tot_kb = (tel.mem_total_kb.max(1)) as f64;
    let user_col_r = (x_user + c_user).min(tw);
    for (slot, row) in flat.iter().skip(ui.scroll_row).take(vis_rows + 1).enumerate() {
        let ry = list_y + (slot as i32) * row_h;
        if ry >= list_y + list_h {
            break;
        }
        let rh = row_h.min(list_y + list_h - ry);
        let by = ry + (row_h - rlh) / 2 + ra;
        let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, tw, rh);

        match row {
            FlatUserRow::User(u) => {
                let sel = ui.selected_user_uid == Some(u.uid) && ui.selected_user_group.is_none();
                if let Some((bx, bw)) = clip_rect_x(x_user, c_user + c_status, 0, tw) {
                    if sel {
                        surf.fill_rect(bx, ry, bw, rh, pal.sel_active);
                    } else if hov {
                        surf.fill_rect(bx, ry, bw, rh, pal.hover);
                    }
                }
                let exp = ui.expanded_users.contains(&u.uid);
                let chev_x = x_user + s(12);
                if chev_x - s(4) >= 0 && chev_x + s(4) < user_col_r {
                    draw_chevron(surf, chev_x, ry + row_h / 2, s(6), if exp { 1 } else { 0 }, pal.grey);
                }
                if let Some((chx, chw)) = clip_rect_x(x_user, s(24), 0, user_col_r) {
                    hits.push(HitRect { x: chx, y: ry, w: chw, h: rh, target: HitTarget::UserChevron(u.uid) });
                }
                let ic_x = x_user + s(24);
                let ic_sz = s(16);
                if ic_x + ic_sz > 0 && ic_x + ic_sz <= user_col_r {
                    draw_user_icon(surf, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal.dim);
                }
                let u_stat = i18n::tr_dyn(&u.status);
                draw_cell_text_left(surf, text, x_user + s(46), by, x_status - s(6), tw, &format!("{} ({})", u.user, u.proc_count), 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                draw_cell_text_left(surf, text, x_status + s(6), by, x_cpu - s(4), tw, &u_stat, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                for (cx, cw, hf, val) in [
                    (x_cpu, c_cpu, u.cpu_pct as f64 / 50.0, crate::telemetry::loc_units(format!("{:.1}%", u.cpu_pct))),
                    (x_mem, c_mem, (u.mem_kb as f64 / mem_tot_kb) * 4.0, crate::telemetry::loc_units(format!("{:.1} MB", u.mem_kb as f64 / 1024.0))),
                    (x_disk, c_disk, u.disk_bps / (60.0 * 1024.0 * 1024.0), crate::telemetry::loc_units(format!("{:.1} MB/s", u.disk_bps / (1024.0 * 1024.0)))),
                    (x_net, c_net, u.net_bps / (6.0 * 1024.0 * 1024.0), fmt_net_col(u.net_bps, cfg.net_unit)),
                ] {
                    let bg = pal.heat_mod(pal.heat(hf), sel, hov);
                    if let Some((bx, bw)) = clip_rect_x(cx, (cw - 1).max(0), 0, tw) {
                        surf.fill_rect(bx, ry, bw, (rh - 1).max(1), bg);
                    }
                    draw_cell_text_right(surf, text, cx + cw - s(7), by, cx + s(2), cx + cw - s(2), tw, &val, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                }
                let row_hit_x = (x_user + s(24)).max(0).min(tw);
                if tw > row_hit_x {
                    hits.push(HitRect { x: row_hit_x, y: ry, w: tw - row_hit_x, h: rh, target: HitTarget::UserRow(u.uid) });
                }
            }
            FlatUserRow::Group { uid, g } => {
                let first_pid = g.children.first().map(|c| c.pid).unwrap_or(0);
                let sel = ui.selected_user_group.as_deref() == Some(g.key.as_str());
                if let Some((bx, bw)) = clip_rect_x(x_user, c_user + c_status, 0, tw) {
                    if sel {
                        surf.fill_rect(bx, ry, bw, rh, pal.sel_active);
                    } else if hov {
                        surf.fill_rect(bx, ry, bw, rh, pal.hover);
                    }
                }
                if g.children.len() > 1 {
                    let exp = ui.expanded_user_groups.contains(&g.key);
                    let chev_x = x_user + s(26);
                    if chev_x - s(4) >= 0 && chev_x + s(4) < user_col_r {
                        draw_chevron(surf, chev_x, ry + row_h / 2, s(6), if exp { 1 } else { 0 }, pal.grey);
                    }
                    if let Some((chx, chw)) = clip_rect_x(x_user + s(14), s(22), 0, user_col_r) {
                        hits.push(HitRect { x: chx, y: ry, w: chw, h: rh, target: HitTarget::UserGroupChevron(g.key.clone()) });
                    }
                }
                let ic_x = x_user + s(38);
                let ic_sz = s(16);
                if ic_x + ic_sz > 0 && ic_x + ic_sz <= user_col_r {
                    draw_item_icon(surf, icons, &g.icon_key, &g.display_name, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
                }
                let gname = i18n::tr_dyn(&g.display_name);
                let lbl = if g.children.len() > 1 {
                    format!("{gname} ({})", g.children.len())
                } else {
                    gname.into_owned()
                };
                draw_cell_text_left(surf, text, x_user + s(60), by, x_status - s(6), tw, &lbl, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                for (cx, cw, hf, val) in [
                    (x_cpu, c_cpu, g.cpu_pct as f64 / 50.0, crate::telemetry::loc_units(format!("{:.1}%", g.cpu_pct))),
                    (x_mem, c_mem, (g.mem_kb as f64 / mem_tot_kb) * 4.0, crate::telemetry::loc_units(format!("{:.1} MB", g.mem_kb as f64 / 1024.0))),
                    (x_disk, c_disk, g.disk_bps / (60.0 * 1024.0 * 1024.0), crate::telemetry::loc_units(format!("{:.1} MB/s", g.disk_bps / (1024.0 * 1024.0)))),
                    (x_net, c_net, g.net_bps / (6.0 * 1024.0 * 1024.0), fmt_net_col(g.net_bps, cfg.net_unit)),
                ] {
                    let bg = pal.heat_mod(pal.heat(hf), sel, hov);
                    if let Some((bx, bw)) = clip_rect_x(cx, (cw - 1).max(0), 0, tw) {
                        surf.fill_rect(bx, ry, bw, (rh - 1).max(1), bg);
                    }
                    draw_cell_text_right(surf, text, cx + cw - s(7), by, cx + s(2), cx + cw - s(2), tw, &val, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                }
                let row_hit_x = (x_user + s(36)).max(0).min(tw);
                if tw > row_hit_x {
                    hits.push(HitRect {
                        x: row_hit_x,
                        y: ry,
                        w: tw - row_hit_x,
                        h: rh,
                        target: HitTarget::UserGroupRow { uid: *uid, key: g.key.clone(), pid: first_pid },
                    });
                }
            }
            FlatUserRow::Proc { proc: c } => {
                let sel = ui.selected_pid == Some(c.pid) && ui.selected_user_group.is_none();
                if let Some((bx, bw)) = clip_rect_x(x_user, c_user + c_status, 0, tw) {
                    if sel {
                        surf.fill_rect(bx, ry, bw, rh, pal.sel_active);
                    } else if hov {
                        surf.fill_rect(bx, ry, bw, rh, pal.hover);
                    }
                }
                let ic_x = x_user + s(54);
                let ic_sz = s(14);
                if ic_x + ic_sz > 0 && ic_x + ic_sz <= user_col_r {
                    draw_item_icon(surf, icons, &c.icon_key, &c.name, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
                }
                draw_cell_text_left(surf, text, x_user + s(74), by, x_status - s(6), tw, &format!("{} ({})", c.name, c.pid), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
                for (cx, cw, hf, val) in [
                    (x_cpu, c_cpu, c.cpu_pct as f64 / 50.0, crate::telemetry::loc_units(format!("{:.1}%", c.cpu_pct))),
                    (x_mem, c_mem, (c.mem_kb as f64 / mem_tot_kb) * 4.0, crate::telemetry::loc_units(format!("{:.1} MB", c.mem_kb as f64 / 1024.0))),
                    (x_disk, c_disk, c.disk_bps / (60.0 * 1024.0 * 1024.0), crate::telemetry::loc_units(format!("{:.1} MB/s", c.disk_bps / (1024.0 * 1024.0)))),
                    (x_net, c_net, c.net_bps / (6.0 * 1024.0 * 1024.0), fmt_net_col(c.net_bps, cfg.net_unit)),
                ] {
                    let bg = pal.heat_mod(pal.heat(hf), sel, hov);
                    if let Some((bx, bw)) = clip_rect_x(cx, (cw - 1).max(0), 0, tw) {
                        surf.fill_rect(bx, ry, bw, (rh - 1).max(1), bg);
                    }
                    draw_cell_text_right(surf, text, cx + cw - s(7), by, cx + s(2), cx + cw - s(2), tw, &val, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                }
                hits.push(HitRect {
                    x: 0,
                    y: ry,
                    w: tw,
                    h: rh,
                    target: HitTarget::UserProcRow { pid: c.pid },
                });
            }
        }
    }
    ui.last_vscroll = draw_scrollbar(surf, tw, list_y, sb_w, list_h, ui.scroll_row, flat.len(), vis_rows, pal, ui.hover_xy, hits);
    if layout.has_hscroll {
        draw_hscrollbar(surf, 0, list_y + list_h, tw, hsb_h, ui.h_scroll, layout.total_w_log, layout.view_w_log, pal, ui.hover_xy, hits);
        surf.fill_rect(tw, list_y + list_h, sb_w, hsb_h, pal.scroll_bg);
    }
}

/// Auto-fit a single column `col` on table `tab` to fit its header and visible cell text cleanly with padding.
pub fn auto_fit_column(
    text: &mut TextEngine,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    tab: TableKind,
    col: usize,
    scale: f32,
) -> bool {
    if col >= tab.col_count() {
        return false;
    }
    let sc = scale.max(0.5);
    let s = |v: i32| ((v as f32) * sc).round() as i32;
    let mut meas = |txt: &str, pt: f32| -> i32 {
        if txt.is_empty() {
            0
        } else {
            text.measure_width(txt, pt, sc * PT_TO_PX, FontRole::UiRegular)
        }
    };
    let vis_n = ui.last_vis_rows.max(24) + 1;
    let pad = s(18);
    let mut max_px = s(COL_MIN_LOGICAL);

    match tab {
        TableKind::Processes => {
            let hdrs = [
                i18n::tr("Name"),
                i18n::tr("Status"),
                i18n::tr("CPU"),
                i18n::tr("Memory"),
                i18n::tr("Disk"),
                i18n::tr("Network"),
                i18n::tr("GPU"),
                i18n::tr("GPU engine"),
                i18n::tr("Power usage"),
                i18n::tr("Power usage trend"),
            ];
            max_px = max_px.max(meas(hdrs[col], 9.0) + pad);
            match col {
                2 => {
                    let tot = format!("{}%", tel.cpu_pct.round() as u32);
                    max_px = max_px.max(meas(&tot, 12.0) + pad);
                }
                3 => {
                    let tot = format!("{}%", tel.total_mem_pct());
                    max_px = max_px.max(meas(&tot, 12.0) + pad);
                }
                4 => {
                    let tot = format!("{}%", tel.total_disk_pct());
                    max_px = max_px.max(meas(&tot, 12.0) + pad);
                }
                5 => {
                    let tot = format!("{}%", tel.total_net_pct());
                    max_px = max_px.max(meas(&tot, 12.0) + pad);
                }
                6 => {
                    let g = tel.total_gpu_pct();
                    max_px = max_px.max(meas(&format!("{g}%"), 12.0) + pad);
                }
                _ => {}
            }
            let flat = build_processes_flat(tel, cfg, ui);
            for row in flat.iter().skip(ui.scroll_row).take(vis_n) {
                match row {
                    FlatProcRow::Group { g, .. } => {
                        let w = match col {
                            0 => {
                                let gname = i18n::tr_dyn(&g.display_name);
                                let badge_extra = if g.children.len() > 1 {
                                    s(16) + meas(&format!("({})", g.children.len()), 8.2)
                                } else {
                                    0
                                };
                                s(52) + meas(&gname, 9.2) + badge_extra
                            }
                            1 => pad + meas(&i18n::tr_dyn(group_status_label(g)), 9.0),
                            2 => pad + meas(&crate::telemetry::loc_units(format!("{:.1}%", g.cpu_pct)), 9.2),
                            3 => pad + meas(&crate::telemetry::loc_units(format!("{:.1} MB", g.mem_kb as f64 / 1024.0)), 9.2),
                            4 => pad + meas(&crate::telemetry::loc_units(format!("{:.1} MB/s", g.disk_bps / (1024.0 * 1024.0))), 9.2),
                            5 => pad + meas(&fmt_net_col(g.net_bps, cfg.net_unit), 9.2),
                            6 => pad + meas(&format!("{}%", g.gpu_pct.round() as u32), 9.2),
                            7 => pad + meas(&i18n::tr_dyn(&g.gpu_engine), 9.0),
                            8 => pad + meas(i18n::tr(fmt_power_label(g.power_score)), 9.0),
                            9 => pad + meas(i18n::tr(fmt_power_label(g.power_trend_score)), 9.0),
                            _ => 0,
                        };
                        max_px = max_px.max(w);
                    }
                    FlatProcRow::Child { row: tr, .. } => {
                        let c = tr.proc;
                        let w = match col {
                            0 => {
                                let indent = (tr.depth.min(8) as i32) * s(14);
                                let chev = if tr.has_children { s(14) } else { 0 };
                                let badge = if tr.has_children {
                                    s(16) + meas(&format!("({})", tr.descendant_count), 8.2)
                                } else {
                                    0
                                };
                                s(52) + indent + chev + meas(&format!("{} ({})", c.name, c.pid), 9.0) + badge
                            }
                            1 => pad + meas(&i18n::tr_dyn(proc_status_label(c)), 8.8),
                            2 => pad + meas(&crate::telemetry::loc_units(format!("{:.1}%", tr.display_cpu_pct)), 9.0),
                            3 => pad + meas(&crate::telemetry::loc_units(format!("{:.1} MB", tr.display_mem_kb as f64 / 1024.0)), 9.0),
                            4 => pad + meas(&crate::telemetry::loc_units(format!("{:.1} MB/s", tr.display_disk_bps / (1024.0 * 1024.0))), 9.0),
                            5 => pad + meas(&fmt_net_col(tr.display_net_bps, cfg.net_unit), 9.0),
                            6 => pad + meas(&format!("{}%", tr.display_gpu_pct.round() as u32), 9.0),
                            7 => pad + meas(&i18n::tr_dyn(&c.gpu_engine), 8.8),
                            8 => pad + meas(i18n::tr(fmt_power_label(tr.display_power_score)), 8.8),
                            9 => pad + meas(i18n::tr(fmt_power_label(tr.display_power_trend_score)), 8.8),
                            _ => 0,
                        };
                        max_px = max_px.max(w);
                    }
                    _ => {}
                }
            }
        }
        TableKind::AppHistory => {
            let hdrs = [
                i18n::tr("Name"),
                i18n::tr("CPU time"),
                i18n::tr("Network"),
                i18n::tr("GPU time"),
                i18n::tr("Last used"),
            ];
            max_px = max_px.max(meas(hdrs[col], 9.0) + s(28));
            let rows = build_app_history_rows(tel, ui);
            for (_, r) in rows.iter().skip(ui.scroll_row).take(vis_n) {
                let w = match col {
                    0 => s(40) + meas(&r.name, 9.0),
                    1 => pad + meas(&fmt_hms(r.cpu_secs), 9.0),
                    2 => pad + meas(&fmt_total_bytes(r.net_bytes), 9.0),
                    3 => pad + meas(&fmt_hms(r.gpu_secs), 9.0),
                    4 if r.last_seen > 0 => pad + meas(&fmt_epoch_local(r.last_seen), 9.0),
                    _ => 0,
                };
                max_px = max_px.max(w);
            }
        }
        TableKind::Startup => {
            let hdrs = [
                i18n::tr("Name"),
                i18n::tr("Publisher"),
                i18n::tr("Status"),
                i18n::tr("Startup impact"),
            ];
            max_px = max_px.max(meas(hdrs[col], 9.0) + pad);
            let rows = build_startup_rows(tel, ui);
            for (_, it) in rows.iter().skip(ui.scroll_row).take(vis_n) {
                let w = match col {
                    0 => s(40) + meas(&it.name, 9.0),
                    1 => pad + meas(&i18n::tr_dyn(&it.publisher), 9.0),
                    2 => pad + meas(if it.enabled { i18n::tr("Enabled") } else { i18n::tr("Disabled") }, 9.0),
                    3 => pad + meas(&i18n::tr_dyn(&it.impact), 9.0),
                    _ => 0,
                };
                max_px = max_px.max(w);
            }
        }
        TableKind::Users => {
            let hdrs = [
                i18n::tr("User"),
                i18n::tr("Status"),
                i18n::tr("CPU"),
                i18n::tr("Memory"),
                i18n::tr("Disk"),
                i18n::tr("Network"),
            ];
            max_px = max_px.max(meas(hdrs[col], 8.8) + pad);
            match col {
                2 => max_px = max_px.max(meas(&format!("{}%", tel.cpu_pct.round() as u32), 12.0) + pad),
                3 => max_px = max_px.max(meas(&format!("{}%", tel.total_mem_pct()), 12.0) + pad),
                4 => max_px = max_px.max(meas(&format!("{}%", tel.total_disk_pct()), 12.0) + pad),
                5 => max_px = max_px.max(meas(&format!("{}%", tel.total_net_pct()), 12.0) + pad),
                _ => {}
            }
            let flat = build_users_flat(tel, ui);
            for row in flat.iter().skip(ui.scroll_row).take(vis_n) {
                let w = match row {
                    FlatUserRow::User(u) => match col {
                        0 => s(54) + meas(&format!("{} ({})", u.user, u.proc_count), 9.2),
                        1 => pad + meas(&i18n::tr_dyn(&u.status), 9.2),
                        2 => pad + meas(&crate::telemetry::loc_units(format!("{:.1}%", u.cpu_pct)), 9.2),
                        3 => pad + meas(&crate::telemetry::loc_units(format!("{:.1} MB", u.mem_kb as f64 / 1024.0)), 9.2),
                        4 => pad + meas(&crate::telemetry::loc_units(format!("{:.1} MB/s", u.disk_bps / (1024.0 * 1024.0))), 9.2),
                        5 => pad + meas(&fmt_net_col(u.net_bps, cfg.net_unit), 9.2),
                        _ => 0,
                    },
                    FlatUserRow::Group { g, .. } => match col {
                        0 => {
                            let lbl = if g.children.len() > 1 {
                                format!("{} ({})", g.display_name, g.children.len())
                            } else {
                                g.display_name.clone()
                            };
                            s(68) + meas(&lbl, 9.2)
                        }
                        2 => pad + meas(&crate::telemetry::loc_units(format!("{:.1}%", g.cpu_pct)), 9.2),
                        3 => pad + meas(&crate::telemetry::loc_units(format!("{:.1} MB", g.mem_kb as f64 / 1024.0)), 9.2),
                        4 => pad + meas(&crate::telemetry::loc_units(format!("{:.1} MB/s", g.disk_bps / (1024.0 * 1024.0))), 9.2),
                        5 => pad + meas(&fmt_net_col(g.net_bps, cfg.net_unit), 9.2),
                        _ => 0,
                    },
                    FlatUserRow::Proc { proc: c } => match col {
                        0 => s(82) + meas(&format!("{} ({})", c.name, c.pid), 9.0),
                        2 => pad + meas(&crate::telemetry::loc_units(format!("{:.1}%", c.cpu_pct)), 9.0),
                        3 => pad + meas(&crate::telemetry::loc_units(format!("{:.1} MB", c.mem_kb as f64 / 1024.0)), 9.0),
                        4 => pad + meas(&crate::telemetry::loc_units(format!("{:.1} MB/s", c.disk_bps / (1024.0 * 1024.0))), 9.0),
                        5 => pad + meas(&fmt_net_col(c.net_bps, cfg.net_unit), 9.0),
                        _ => 0,
                    },
                };
                max_px = max_px.max(w);
            }
        }
        TableKind::Details => {
            let hdrs = [
                i18n::tr("Name"),
                i18n::tr("PID"),
                i18n::tr("Status"),
                i18n::tr("User name"),
                i18n::tr("CPU"),
                i18n::tr("Memory (private)"),
                i18n::tr("Threads"),
                i18n::tr("Priority"),
                i18n::tr("Command line"),
            ];
            max_px = max_px.max(meas(hdrs[col], 9.0) + pad);
            let rows = build_details_rows(tel, ui);
            for p in rows.iter().skip(ui.scroll_row).take(vis_n) {
                let w = match col {
                    0 => s(34) + meas(crate::telemetry::full_process_name(&p.name, &p.cmdline), 9.0),
                    1 => pad + meas(&p.pid.to_string(), 9.0),
                    2 => pad + meas(&i18n::tr_dyn(&p.status), 9.0),
                    3 => pad + meas(&p.user, 9.0),
                    4 => pad + meas(&format!("{:.1}", p.cpu_pct), 9.0),
                    5 => pad + meas(&format!("{} K", p.rss_anon_kb), 9.0),
                    6 => pad + meas(&p.threads.to_string(), 9.0),
                    7 => pad + meas(&i18n::tr_dyn(&p.priority), 9.0),
                    8 => pad + meas(&p.cmdline, 9.0),
                    _ => 0,
                };
                max_px = max_px.max(w);
            }
        }
        TableKind::Services => {
            let hdrs = [
                i18n::tr("Name"),
                i18n::tr("PID"),
                i18n::tr("Description"),
                i18n::tr("Status"),
                i18n::tr("Group"),
                i18n::tr("Startup type"),
            ];
            max_px = max_px.max(meas(hdrs[col], 9.0) + pad);
            let rows = build_services_rows(tel, ui);
            for (_, sv) in rows.iter().skip(ui.scroll_row).take(vis_n) {
                let w = match col {
                    0 => s(34) + meas(&sv.name, 9.0),
                    1 => sv.pid.map_or(0, |pid| pad + meas(&pid.to_string(), 9.0)),
                    2 => pad + meas(&sv.description, 9.0),
                    3 => pad + meas(&i18n::tr_dyn(&sv.status), 9.0),
                    4 => pad + meas(&i18n::tr_dyn(&sv.group), 9.0),
                    5 => pad + meas(&i18n::tr_dyn(&sv.startup_type), 9.0),
                    _ => 0,
                };
                max_px = max_px.max(w);
            }
        }
    }

    let fit_log = ((max_px as f32) / sc)
        .ceil()
        .clamp(COL_MIN_LOGICAL as f32, COL_MAX_LOGICAL as f32) as i32;
    let tw_log = ui.last_table_view_w_log.max(320);
    ui.col_widths.set_col(tab, col, fit_log, tw_log)
}

#[allow(clippy::too_many_arguments)]
fn render_footer(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &TmPalette,
    cfg: &TaskMgrConfig,
    ui: &UiState,
    pw: i32,
    ph: i32,
    foot_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let fy = ph - foot_h;
    surf.fill_rect(0, fy, pw, foot_h, if pal.modern { pal.canvas } else { pal.bg });
    surf.fill_rect(0, fy, pw, if pal.modern { widgets::hairline(scale) } else { 1 }, pal.line);

    let (fa, _, flh) = text.line_metrics(9.5, scale * PT_TO_PX, FontRole::UiRegular);
    let mid_y = fy + (foot_h - flh) / 2 + fa;

    // Left: crisp SDF circled up/down chevron + "Fewer details" / "More details"
    let mode_lbl = if ui.fewer {
        i18n::tr("More details")
    } else {
        i18n::tr("Fewer details")
    };
    let icon_d = s(16);
    let icon_gap = s(7);
    let mode_tw = text.measure_width(mode_lbl, 9.5, scale * PT_TO_PX, FontRole::UiRegular);
    let mw = icon_d + icon_gap + mode_tw + s(12);
    let mhov = pt_in(ui.hover_xy.0, ui.hover_xy.1, s(8), fy + s(4), mw, foot_h - s(8));
    let icx = (s(12) + icon_d / 2) as f32;
    let icy = (fy + foot_h / 2) as f32;
    let ring_col = if mhov { pal.link } else { pal.btn_border };
    let chev_col = if mhov { pal.link } else { pal.text };
    draw_sdf_circled_chevron(
        surf,
        icx,
        icy,
        7.25 * scale,
        !ui.fewer,
        ring_col,
        chev_col,
        mhov.then_some(pal.hover_soft),
        scale,
    );
    let mode_tx = s(12) + icon_d + icon_gap;
    surf.draw_text(
        text,
        mode_tx,
        mid_y,
        mode_tx + mode_tw + s(4),
        mode_lbl,
        9.5,
        scale * PT_TO_PX,
        FontRole::UiRegular,
        if mhov { pal.link } else { pal.text },
    );
    hits.push(HitRect { x: s(8), y: fy + s(4), w: mw, h: foot_h - s(8), target: HitTarget::ToggleFewer });

    if !ui.fewer && ui.tab == MainTab::Performance {
        let rx = s(12) + mw + s(12);
        let resmon_lbl = i18n::tr("Open Resource Monitor");
        let rw = text.measure_width(resmon_lbl, 9.5, scale * PT_TO_PX, FontRole::UiRegular) + s(12);
        surf.draw_text(text, rx, mid_y, rx + rw, resmon_lbl, 9.5, scale * PT_TO_PX, FontRole::UiRegular, pal.link);
        hits.push(HitRect { x: rx, y: fy + s(4), w: rw, h: foot_h - s(8), target: HitTarget::FooterResmon });

        // Right-aligned Span & Speed pills with crisp SDF downward dropdown chevrons.
        let sp_lbl = span_pill_label(cfg.span, i18n::current_locale() == "uk");
        let spd_name = ["2x", "1x", i18n::tr("Low"), i18n::tr("Pause"), "10x"][cfg.speed.min(4)];
        let spd_lbl = format!("{} {spd_name}", i18n::tr("Speed:"));
        let chev_slot = s(12);
        let tw1 = text.measure_width(&sp_lbl, 9.2, scale * PT_TO_PX, FontRole::UiRegular);
        let tw2 = text.measure_width(&spd_lbl, 9.2, scale * PT_TO_PX, FontRole::UiRegular);
        let w2 = tw2 + chev_slot + s(14);
        let w1 = tw1 + chev_slot + s(14);
        let x2 = pw - w2 - s(10);
        let x1 = x2 - w1 - s(8);
        let pill_cy = (fy + foot_h / 2) as f32;
        if pt_in(ui.hover_xy.0, ui.hover_xy.1, x1, fy + s(6), w1, foot_h - s(12)) {
            if pal.modern {
                widgets::draw_hover_pill(surf, x1, fy + s(6), w1, foot_h - s(12), pal.hover_soft, 999, scale);
            } else {
                surf.fill_rect(x1, fy + s(6), w1, foot_h - s(12), pal.hover_soft);
            }
        }
        surf.draw_text(text, x1 + s(7), mid_y, x1 + w1, &sp_lbl, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
        draw_sdf_dropdown_chevron(surf, (x1 + s(7) + tw1 + s(6)) as f32, pill_cy, pal.grey, scale);
        hits.push(HitRect { x: x1, y: fy + s(6), w: w1, h: foot_h - s(12), target: HitTarget::FooterSpanPill });

        if pt_in(ui.hover_xy.0, ui.hover_xy.1, x2, fy + s(6), w2, foot_h - s(12)) {
            if pal.modern {
                widgets::draw_hover_pill(surf, x2, fy + s(6), w2, foot_h - s(12), pal.hover_soft, 999, scale);
            } else {
                surf.fill_rect(x2, fy + s(6), w2, foot_h - s(12), pal.hover_soft);
            }
        }
        surf.draw_text(text, x2 + s(7), mid_y, x2 + w2, &spd_lbl, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
        draw_sdf_dropdown_chevron(surf, (x2 + s(7) + tw2 + s(6)) as f32, pill_cy, pal.grey, scale);
        hits.push(HitRect { x: x2, y: fy + s(6), w: w2, h: foot_h - s(12), target: HitTarget::FooterSpeedPill });
    } else if !ui.fewer && ui.tab == MainTab::Services {
        let sx = s(12) + mw + s(12);
        let svc_lbl = i18n::tr("Open Services");
        let sw = text.measure_width(svc_lbl, 9.5, scale * PT_TO_PX, FontRole::UiRegular) + s(12);
        surf.draw_text(text, sx, mid_y, sx + sw, svc_lbl, 9.5, scale * PT_TO_PX, FontRole::UiRegular, pal.link);
        hits.push(HitRect { x: sx, y: fy + s(4), w: sw, h: foot_h - s(8), target: HitTarget::FooterServices });
    } else if ui.fewer || matches!(ui.tab, MainTab::Processes | MainTab::Details | MainTab::Startup) {
        let (btn_lbl, enabled) = if !ui.fewer && ui.tab == MainTab::Startup {
            (i18n::tr("Disable / Enable"), ui.selected_startup.is_some())
        } else {
            (i18n::tr("End task"), ui.has_visible_selected_task())
        };
        let bw = text.measure_width(btn_lbl, 9.5, scale * PT_TO_PX, FontRole::UiRegular).max(s(66)) + s(28);
        let bh = s(24);
        let bx = pw - bw - s(10);
        let by = fy + (foot_h - bh) / 2;
        let bhov = enabled && pt_in(ui.hover_xy.0, ui.hover_xy.1, bx, by, bw, bh);
        let mut btn_ink = if enabled { pal.text } else { pal.disabled };
        if pal.modern {
            // Rounded accent pill "End task" (disabled = muted pill).
            let st = WidgetState { hovered: bhov, disabled: !enabled, ..Default::default() };
            btn_ink = widgets::draw_button(surf, bx, by, bw, bh, &pal.tok, ButtonKind::Primary, st, scale);
        } else {
            surf.fill_rect(bx, by, bw, bh, if bhov { pal.btn_hover } else { pal.btn_bg });
            surf.stroke_rect(bx, by, bw, bh, 1, if enabled { pal.btn_border } else { pal.line });
        }
        let tw = text.measure_width(btn_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular);
        surf.draw_text(
            text,
            bx + (bw - tw) / 2,
            by + (bh - flh) / 2 + fa,
            bx + bw,
            btn_lbl,
            9.0,
            scale * PT_TO_PX,
            FontRole::UiRegular,
            btn_ink,
        );
        if enabled {
            hits.push(HitRect { x: bx, y: by, w: bw, h: bh, target: HitTarget::FooterAction });
        }
    }
}

#[cfg(test)]
mod sdf_icon_tests {
    use super::*;

    #[test]
    fn sdf_footer_icons_render_antialiased_ring_and_chevrons() {
        let mut surf = ShmSurface::new_offscreen(120, 60);
        surf.fill_rect(0, 0, 120, 60, (255, 255, 255));
        draw_sdf_circled_chevron(&mut surf, 30.0, 30.0, 14.5, true, (0, 0, 0), (0, 0, 0), None, 2.0);
        draw_sdf_dropdown_chevron(&mut surf, 90.0, 30.0, (0, 0, 0), 2.0);

        let px = surf.pixels();
        let mut solid_circled = 0usize;
        let mut aa_circled = 0usize;
        for y in 10..50 {
            for x in 10..50 {
                let r = px[(y * 120 + x) * 4 + 2];
                if r == 0 {
                    solid_circled += 1;
                } else if r < 255 {
                    aa_circled += 1;
                }
            }
        }
        assert!(solid_circled > 40, "expected solid ring+chevron core pixels, got {solid_circled}");
        assert!(aa_circled > 20, "expected smooth AA edge pixels on circled chevron, got {aa_circled}");

        let mut solid_drop = 0usize;
        let mut aa_drop = 0usize;
        for y in 20..40 {
            for x in 75..105 {
                let r = px[(y * 120 + x) * 4 + 2];
                if r == 0 {
                    solid_drop += 1;
                } else if r < 255 {
                    aa_drop += 1;
                }
            }
        }
        assert!(solid_drop > 10, "expected solid dropdown chevron pixels, got {solid_drop}");
        assert!(aa_drop > 10, "expected smooth AA edge pixels on dropdown chevron, got {aa_drop}");
    }
}

#[cfg(test)]
mod perf_grid_tests {
    use super::*;

    /// Gridline columns of physical row `py` inside the box at `(x, w)`: pixels that differ from
    /// both neighbours on the left and right like a 1 px line does.
    fn line_cols(surf: &ShmSurface, x: i32, w: i32, py: i32) -> Vec<i32> {
        let px = surf.pixels();
        let sw = surf.width() as i32;
        let at = |cx: i32| {
            let i = ((py * sw + cx) * 4) as usize;
            (px[i], px[i + 1], px[i + 2])
        };
        (x + 2..x + w - 2).filter(|&cx| at(cx) != at(cx - 1) && at(cx - 1) == at(cx + 1)).collect()
    }

    #[test]
    fn grid_lines_run_straight_through_the_empty_and_filled_bands() {
        let pal = TmPalette::for_mode(false);
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            for phase in [0usize, 1, 7, 33, 59] {
                let s = |v: i32| (v as f32 * scale).round() as i32;
                let (x, y, w, h) = (s(10), s(10), s(611), s(173));
                let mut surf = ShmSurface::new_offscreen((w + s(20)) as u32, (h + s(20)) as u32);
                // A flat 40 % series filling the lower part of the box.
                let data = vec![40.0f32; 60];
                draw_perf_graph(&mut surf, &pal, x, y, w, h, &data, 60, 100.0, pal.mem, pal.graph_bg, 4, 10, phase, scale, false);
                let top = line_cols(&surf, x, w, y + s(12));
                let low = line_cols(&surf, x, w, y + h - s(6));
                assert!(top.len() >= 3, "{scale} {phase}: {top:?}");
                assert_eq!(top, low, "{scale} {phase}: gridlines of the empty band and the filled band");
            }
        }
    }

    #[test]
    fn grid_rows_sit_on_the_values_and_columns_scroll_with_the_samples() {
        for ih in [100, 171, 215, 344] {
            // Gridline r of 10 is the value (10 - r) * 10 %: where the series puts that value.
            for r in 1..10 {
                let frac = 1.0 - r as f32 / 10.0;
                let py = (ih as f32 - 1.0) - frac * (ih as f32 - 2.0);
                assert_eq!(grid_row_y(ih, r, 10), py.round() as i32, "{ih} {r}");
            }
        }
        for iw in [300, 609, 1219] {
            let dx = iw as f64 / 59.0;
            let c0 = grid_col_xs(iw, 60, 4, 0);
            let c1 = grid_col_xs(iw, 60, 4, 1);
            assert!(c0.iter().all(|&g| g > 0 && g < iw), "{iw}: {c0:?}");
            // One tick later every line moved left by one sample (whole pixels, rounding aside);
            // only a line that entered at the right edge is new.
            for &b in &c1 {
                if (b as f64 + dx) < (iw - 1) as f64 {
                    assert!(c0.iter().any(|&a| ((a - b) as f64 - dx).abs() <= 1.0), "{iw}: {b} came from nowhere {c0:?}");
                }
            }
        }
        assert!(grid_col_xs(300, 60, 0, 3).is_empty());
    }
}

#[cfg(test)]
mod proc_tree_render_tests {
    use super::*;

    fn mk_entry(pid: u32, ppid: u32, name: &str, cpu: f32, mem_kb: u64) -> ProcEntry {
        ProcEntry {
            pid,
            ppid,
            name: name.to_string(),
            group_key: "Chrome".to_string(),
            icon_key: "chrome".to_string(),
            cgroup_unit: String::new(),
            cmdline: format!("/opt/chrome/{name}"),
            exe_path: format!("/opt/chrome/{name}"),
            uid: 1000,
            user: "user".to_string(),
            status: "Running".to_string(),
            is_app: true,
            is_kthread: false,
            cpu_pct: cpu,
            mem_kb,
            rss_kb: mem_kb,
            rss_anon_kb: mem_kb,
            rss_shmem_kb: 0,
            vsize_kb: mem_kb * 2,
            disk_bps: 0.0,
            net_bps: 0.0,
            gpu_pct: 0.0,
            gpu_engine: String::new(),
            power_score: 0.0,
            power_trend_score: 0.0,
            threads: 2,
            nice: 0,
            start_ticks: 100,
            cpu_ticks: 50,
            priority: "Normal".to_string(),
        }
    }

    fn mk_telemetry_with_chrome_tree() -> Telemetry {
        let mut tel = Telemetry::new();
        tel.mem_total_kb = 16 * 1024 * 1024;
        let kids = vec![
            mk_entry(1000, 1, "chrome", 4.0, 200_000),
            mk_entry(1001, 1000, "chrome-zygote", 1.0, 50_000),
            mk_entry(1002, 1001, "chrome-renderer", 15.0, 300_000),
            mk_entry(1003, 1000, "chrome-gpu", 5.0, 100_000),
        ];
        tel.groups.push(ProcGroup {
            key: "app:Chrome".to_string(),
            display_name: "Chrome".to_string(),
            icon_key: "chrome".to_string(),
            section: ProcSection::Apps,
            cpu_pct: 25.0,
            mem_kb: 650_000,
            disk_bps: 0.0,
            net_bps: 0.0,
            gpu_pct: 0.0,
            gpu_engine: String::new(),
            power_score: 0.0,
            power_trend_score: 0.0,
            children: kids,
        });
        tel
    }

    #[test]
    fn disclosure_triangles_render_distinct_collapsed_and_expanded_shapes() {
        let mut surf = ShmSurface::new_offscreen(80, 40);
        surf.fill_rect(0, 0, 80, 40, (255, 255, 255));
        draw_disclosure_triangle(&mut surf, 20.0, 20.0, 12.0, false, (20, 20, 20));
        draw_disclosure_triangle(&mut surf, 60.0, 20.0, 12.0, true, (20, 20, 20));

        let px = surf.pixels();
        let count_ink = |x0: usize, x1: usize| -> usize {
            let mut n = 0;
            for y in 8..32 {
                for x in x0..x1 {
                    if px[(y * 80 + x) * 4 + 2] < 200 {
                        n += 1;
                    }
                }
            }
            n
        };
        assert!(count_ink(10, 30) > 25, "collapsed ▸ triangle must render crisp pixels");
        assert!(count_ink(50, 70) > 25, "expanded ▾ triangle must render crisp pixels");
    }

    #[test]
    fn expand_collapse_hit_testing_keyboard_navigation_and_search_auto_expand() {
        let tel = mk_telemetry_with_chrome_tree();
        let cfg = TaskMgrConfig::default();
        let pal = TmPalette::for_mode(false);
        let mut ui = UiState::default();
        let mut text = TextEngine::new(None).unwrap();
        let mut icons = IconLoader::new();
        let mut surf = ShmSurface::new_offscreen(1200, 700);

        // 1. Collapsed by default: GroupChevron present, no child rows yet
        let hits = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        let g_chev = hits
            .iter()
            .find(|h| matches!(&h.target, HitTarget::GroupChevron(k) if k == "app:Chrome"))
            .expect("collapsed multi-process group must expose GroupChevron hit rect");
        assert!(g_chev.w > 0 && g_chev.h > 0);
        assert!(
            !hits.iter().any(|h| matches!(h.target, HitTarget::ProcTreeChevron(_))),
            "collapsed group must not expose child chevrons"
        );

        // 2. Select group row and press Right -> expands group!
        ui.selected_proc_key = Some("app:Chrome".to_string());
        ui.selected_pid = Some(1000);
        assert!(ui.handle_tree_key(true), "Right on collapsed group must expand");
        assert!(ui.expanded_groups.contains("app:Chrome"));

        let hits_exp = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        // Sub-parents 1000 (chrome) and 1001 (chrome-zygote) expose ProcTreeChevron hit rects
        let chev_1001 = hits_exp
            .iter()
            .rev()
            .find(|h| h.target == HitTarget::ProcTreeChevron(1001))
            .expect("expanded sub-parent zygote (1001) must expose ProcTreeChevron");
        // Verify reverse hit-test priority: clicking the center of chev_1001 hits ProcTreeChevron, NOT DetailRow!
        let cx = chev_1001.x + chev_1001.w / 2;
        let cy = chev_1001.y + chev_1001.h / 2;
        let top_hit = hits_exp
            .iter()
            .rev()
            .find(|r| cx >= r.x && cx < r.x + r.w && cy >= r.y && cy < r.y + r.h)
            .unwrap();
        assert_eq!(top_hit.target, HitTarget::ProcTreeChevron(1001));

        // 3. Select zygote (1001) and press Left -> folds 1001 (hides renderer 1002); press Left again -> jumps to parent 1000!
        ui.selected_proc_key = None;
        ui.selected_pid = Some(1001);
        assert!(ui.handle_tree_key(false), "Left on expanded sub-parent must collapse it");
        assert!(ui.collapsed_pids.contains(&1001));
        let hits_sub_folded = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        assert!(
            !hits_sub_folded.iter().any(|h| h.target == HitTarget::DetailRow { pid: 1002 }),
            "folded sub-parent must hide grandchild 1002"
        );
        assert!(ui.handle_tree_key(false), "Left on already-collapsed child must jump to parent");
        assert_eq!(ui.selected_pid, Some(1000));

        // 4. Collapse whole group, then search for "renderer" -> auto-expands group AND zygote (1001) to show 1002!
        ui.expanded_groups.clear();
        ui.search_text = "renderer".to_string();
        let hits_search = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        assert!(
            hits_search.iter().any(|h| h.target == HitTarget::DetailRow { pid: 1002 }),
            "search query matching grandchild must auto-expand collapsed group and sub-parent"
        );
        // Clearing search restores collapsed state cleanly
        ui.search_clear();
        let hits_cleared = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        assert!(!hits_cleared.iter().any(|h| h.target == HitTarget::DetailRow { pid: 1002 }));
    }

    #[test]
    fn narrow_pane_zero_clipping_and_vscrollbar_min_thumb_and_clamp() {
        let mut tel = mk_telemetry_with_chrome_tree();
        // Add 40 extra groups to force vertical overflow and verify VScrollbar min_thumb_px >= 24 & clamp_to_optional.
        for i in 0..40u32 {
            let pid = 2000 + i;
            let p = mk_entry(pid, 1, &format!("very-long-background-worker-name-{i}"), 0.2, 10_000);
            tel.groups.push(ProcGroup {
                key: format!("app:Worker{i}"),
                display_name: format!("Very Long Application Display Name Number {i}"),
                icon_key: "app".to_string(),
                section: ProcSection::Background,
                cpu_pct: 0.2,
                mem_kb: 10_000,
                disk_bps: 0.0,
                net_bps: 0.0,
                gpu_pct: 0.0,
                gpu_engine: String::new(),
                power_score: 0.0,
                power_trend_score: 0.0,
                children: vec![p],
            });
        }
        let cfg = TaskMgrConfig::default();
        let pal = TmPalette::for_mode(true);
        let mut text = TextEngine::new(None).unwrap();
        let mut icons = IconLoader::new();

        for scale in [1.0f32, 1.5, 2.0] {
            let w = (420.0 * scale).round() as u32;
            let h = (320.0 * scale).round() as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            let mut ui = UiState::default();
            ui.expanded_groups.insert("app:Chrome".to_string());
            ui.scroll_row = 9999; // Oversized scroll offset must be clamped cleanly via VScrollbar::clamp_to_optional!

            let hits = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, scale);
            let sb = ui.last_vscroll.expect("overflowing process list must produce active VScrollbar");
            assert!(
                sb.thumb_h >= VScrollbar::MIN_THUMB_PX.min(sb.track_h),
                "scale={scale}: thumb_h={} must respect min_thumb_px >= 24",
                sb.thumb_h
            );
            assert!(ui.scroll_row <= sb.max_scroll as usize);
            // Every chevron hit rect must lie strictly within surface bounds (zero overflow clipping).
            for hr in &hits {
                if matches!(hr.target, HitTarget::GroupChevron(_) | HitTarget::ProcTreeChevron(_)) {
                    assert!(hr.x >= 0 && hr.x + hr.w <= w as i32, "chevron overflow at scale={scale}: {hr:?}");
                    assert!(hr.y >= 0 && hr.y + hr.h <= h as i32, "chevron y overflow at scale={scale}: {hr:?}");
                }
            }
        }
    }

    #[test]
    fn tm01_collapse_moves_child_selection_to_parent_and_blocks_hidden_pid_kill() {
        let tel = mk_telemetry_with_chrome_tree();
        let cfg = TaskMgrConfig::default();
        let pal = TmPalette::for_mode(false);
        let mut ui = UiState::default();
        ui.expanded_groups.insert("app:Chrome".to_string());
        let mut text = TextEngine::new(None).unwrap();
        let mut icons = IconLoader::new();
        let mut surf = ShmSurface::new_offscreen(1200, 700);

        // 1. Render expanded tree and select grandchild 1002 (child of 1001, child of 1000).
        let _ = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        ui.selected_proc_key = None;
        ui.selected_pid = Some(1002);
        let hits = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        assert!(ui.has_visible_selected_task());
        assert_eq!(ui.visible_selected_pid(), Some(1002));
        assert!(ui.is_pid_visible_in_rendered_rows(1002));
        assert!(hits.iter().any(|h| h.target == HitTarget::FooterAction));

        // 2. Collapse parent 1001 -> selection immediately moves to collapsed parent 1001.
        ui.toggle_proc_tree_collapse(1001);
        assert!(ui.collapsed_pids.contains(&1001));
        assert_eq!(ui.selected_pid, Some(1001));
        assert_eq!(ui.selected_proc_key, None);

        let hits_folded = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        assert!(!ui.is_pid_visible_in_rendered_rows(1002), "hidden child 1002 must not be in rendered_rows");
        assert_eq!(ui.visible_selected_pid(), Some(1001));
        assert!(hits_folded.iter().any(|h| h.target == HitTarget::FooterAction));

        // 3. Even if selected_pid were forcefully left at hidden 1002, visible validation MUST reject it.
        ui.selected_pid = Some(1002);
        ui.selected_proc_key = None;
        assert!(!ui.has_visible_selected_task());
        assert_eq!(ui.visible_selected_pid(), None);
        assert!(!ui.is_pid_visible_in_rendered_rows(1002));

        // Next render reconciles stale hidden child back to visible parent 1001.
        let _ = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        assert_eq!(ui.selected_pid, Some(1001));

        // 4. Collapsing the whole group moves child selection to the ProcGroup row.
        ui.toggle_group_collapse("app:Chrome");
        assert_eq!(ui.selected_proc_key.as_deref(), Some("app:Chrome"));
        assert_eq!(ui.selected_pid, Some(1000));
        let _ = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        assert!(!ui.is_pid_visible_in_rendered_rows(1001));
        assert!(!ui.is_pid_visible_in_rendered_rows(1002));
        assert_eq!(ui.visible_selected_pid(), Some(1000));

        // 5. Collapsing the Apps section clears selection and disables End task button.
        ui.toggle_section_collapse(ProcSection::Apps, &tel);
        assert_eq!(ui.selected_pid, None);
        assert_eq!(ui.selected_proc_key, None);
        let hits_sec_folded = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        assert!(!ui.has_visible_selected_task());
        assert!(!hits_sec_folded.iter().any(|h| h.target == HitTarget::FooterAction));
    }

    #[test]
    fn search_autoexpand_reveals_matches_inside_collapsed_sections() {
        let tel = mk_telemetry_with_chrome_tree();
        let cfg = TaskMgrConfig::default();
        let pal = TmPalette::for_mode(false);
        let mut ui = UiState {
            apps_expanded: false,
            bg_expanded: false,
            sys_expanded: false,
            ..UiState::default()
        };
        let mut text = TextEngine::new(None).unwrap();
        let mut icons = IconLoader::new();
        let mut surf = ShmSurface::new_offscreen(1200, 700);

        let hits_collapsed = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        assert!(!hits_collapsed.iter().any(|h| matches!(h.target, HitTarget::ProcRow { .. } | HitTarget::DetailRow { .. })));

        ui.search_text = "renderer".to_string();
        let hits_search = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        assert!(
            hits_search.iter().any(|h| h.target == HitTarget::DetailRow { pid: 1002 }),
            "search must reveal matching process inside collapsed section"
        );
        assert!(!ui.apps_expanded, "auto-expand must not mutate user's section collapse state");

        ui.search_clear();
        let hits_cleared = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, 1.0);
        assert!(!hits_cleared.iter().any(|h| h.target == HitTarget::DetailRow { pid: 1002 }));
    }
}
