//! Modern HiDPI renderer, crisp vector icon suite, and hit-testing engine for all 5 pages
//! of Backup and Restore (`nfua-backup-rs`).

use std::collections::HashSet;

use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::xcursor::CursorKind;
use serde_json::{Map, Value};

use crate::fmt_util::{
    fmt_date, fmt_datetime, fmt_int, fmt_num_dec, fmt_size, fmt_time, fmt_vtime, fmt_when_text,
};
use crate::profile_sync::ProfileSummary;
use crate::repo::{ChildEntry, VersionRow};
use crate::schedule;
use crate::settings::{BackupSettings, DAYS, DAY_NAMES, MY_FILES, SETTINGS_EXTRA};
use crate::theme::{mix_rgb, Palette, Rgb};

pub const DEFAULT_W_LOG: u32 = 900;
pub const DEFAULT_H_LOG: u32 = 640;
pub const MIN_W_LOG: u32 = 680;
pub const MIN_H_LOG: u32 = 480;

pub const PAGES: &[(&str, &str)] = &[
    ("home", "Back up"),
    ("what", "What to back up"),
    ("schedule", "Schedule"),
    ("restore", "Restore files"),
    ("versions", "Older versions"),
];

pub const CONFLICT_OPTIONS: &[(&str, &str)] = &[
    ("keep_both", "Keep both (the restored copy gets a new name)"),
    ("replace", "Replace the file that is there"),
    ("skip", "Skip it"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Home = 0,
    What = 1,
    Schedule = 2,
    Restore = 3,
    Versions = 4,
}

impl Page {
    pub fn key(self) -> &'static str {
        PAGES[self as usize].0
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "home" => Some(Self::Home),
            "what" => Some(Self::What),
            "schedule" => Some(Self::Schedule),
            "restore" => Some(Self::Restore),
            "versions" => Some(Self::Versions),
            _ => None,
        }
    }

    pub fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Home,
            1 => Self::What,
            2 => Self::Schedule,
            3 => Self::Restore,
            4 => Self::Versions,
            _ => Self::Home,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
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
pub enum UiHit {
    MenuBar(usize), // 0=File, 1=View, 2=Help
    NavItem(usize),
    // Page: Home
    BtnExportProfile,
    BtnImportProfile,
    LinkLocation,
    LinkType,
    LinkContents,
    LinkSchedule,
    BtnBackupNow,
    BtnStopBackup,
    BtnRestoreMyFiles,
    BtnRestoreSettingsHome,
    HomeScrollbarTrack,
    // Page: What
    ChkMyFile(usize),
    ChkSettings,
    ChkSettingsExtra(usize),
    ChkEverything,
    #[allow(dead_code)]
    CustomRow(usize),
    BtnAddFolder,
    #[allow(dead_code)]
    BtnRemoveFolder,
    RemoveCustomAt(usize),
    #[allow(dead_code)]
    ExcludeRow(usize),
    ExcludeInput,
    BtnAddExclude,
    #[allow(dead_code)]
    BtnRemoveExclude,
    RemoveExcludeAt(usize),
    BtnEstimate,
    PageScrollbarTrack,
    // Page: Schedule
    SchedMasterToggle,
    RadioSched(usize), // 0=off, 1=hourly, 2=daily, 3=weekly
    SchedTimeUp,
    SchedTimeDown,
    SchedTimeField,
    SchedDayCombo,
    SchedWaitUp,
    SchedWaitDown,
    SchedWaitField,
    ChkNotify,
    BtnSaveSchedule,
    SchedScrollbarTrack,
    // Page: Restore
    RestoreSearchInput,
    RestoreSearchClear,
    VersionListRow(usize),
    TreeToggle(usize),
    TreeRow(usize),
    ConflictCombo,
    BtnRestoreOriginal,
    BtnRestoreToFolder,
    BtnRestoreSettingsDate,
    BtnCancelRestore,
    // Page: Versions
    VersionsSearchInput,
    VersionsSearchClear,
    KeepSpinUp(usize), // 0=last, 1=daily, 2=weekly, 3=monthly
    KeepSpinDown(usize),
    KeepSpinField(usize),
    VersionTableRow(usize),
    BtnInspectVersion,
    BtnDeleteVersion,
}

#[derive(Debug, Clone)]
pub struct HitTarget {
    pub rect: Rect,
    pub hit: UiHit,
    pub cursor: CursorKind,
    pub enabled: bool,
}

/// Most rows a restore-filter search returns, and most entries it looks at.
pub const FILTER_MAX_HITS: usize = 2000;
pub const FILTER_MAX_VISITED: usize = 200_000;

/// Case-insensitive (Unicode, so Cyrillic names match too) restore-filter test on a tree
/// entry's display label or its path inside the snapshot. `needle` is already lower-case.
pub fn filter_matches(label: &str, rel: &str, needle: &str) -> bool {
    label.to_lowercase().contains(needle) || rel.to_lowercase().contains(needle)
}

/// Breadth-first search of a whole snapshot for the restore filter. `children(rel)` lists one
/// folder; `keep_going()` turning false aborts (newer text typed). Returns the matching rows
/// (paths shown flat) or `None` when aborted.
pub fn search_snapshot(
    needle: &str,
    children: &mut dyn FnMut(&str) -> Vec<ChildEntry>,
    keep_going: &dyn Fn() -> bool,
) -> Option<Vec<FlatTreeRow>> {
    let mut out = Vec::new();
    let mut queue = std::collections::VecDeque::from([String::new()]);
    let mut visited = 0usize;
    while let Some(dir) = queue.pop_front() {
        if !keep_going() {
            return None;
        }
        let kids = children(&dir);
        for n in AppState::build_tree_children(&dir, 0, &kids) {
            visited += 1;
            if filter_matches(&n.label, &n.rel, needle) && out.len() < FILTER_MAX_HITS {
                out.push(FlatTreeRow {
                    rel: n.rel.clone(),
                    label: n.label.clone(),
                    depth: 0,
                    is_dir: n.is_dir,
                    expanded: false,
                    size: n.size,
                    mtime: n.mtime,
                });
            }
            if n.is_dir {
                queue.push_back(n.rel);
            }
        }
        if out.len() >= FILTER_MAX_HITS || visited >= FILTER_MAX_VISITED {
            break;
        }
    }
    Some(out)
}

#[derive(Debug, Clone)]
pub struct TreeNode {
    pub rel: String,
    pub label: String,
    pub depth: usize,
    pub is_dir: bool,
    pub expanded: bool,
    pub loaded: bool,
    pub size: u64,
    pub mtime: Option<f64>,
    pub children: Vec<TreeNode>,
}

#[derive(Debug, Clone)]
pub struct FlatTreeRow {
    pub rel: String,
    pub label: String,
    pub depth: usize,
    pub is_dir: bool,
    pub expanded: bool,
    pub size: u64,
    pub mtime: Option<f64>,
}

/// Complete observable UI state for rendering and interaction.
pub struct AppState {
    pub page: Page,
    pub settings: BackupSettings,
    pub gate_text: Option<String>,
    pub remembered: Map<String, Value>,
    pub target_resolved: Result<String, String>,
    pub free_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub my_file_hints: Vec<String>,
    pub run_state: Map<String, Value>,
    pub running_pid: Option<u32>,
    pub child_running: bool,
    pub busy_restore: bool,
    /// A restore (unpack, plan or copy) runs on a worker and can be cancelled.
    pub restore_job: bool,
    pub last_message: String,

    // Home page
    pub home_scroll: i32,
    pub home_max_scroll: i32,
    pub profile_summary: Option<ProfileSummary>,
    pub profile_status: String,
    pub profile_status_is_error: bool,

    // What page
    pub what_scroll: i32,
    pub what_max_scroll: i32,
    pub custom_selected: Option<usize>,
    pub exclude_selected: Option<usize>,
    pub exclude_input: String,
    pub exclude_input_focused: bool,
    pub estimating: bool,
    pub estimate_text: String,

    // Schedule page (draft values before Save schedule)
    pub sched_scroll: i32,
    pub sched_max_scroll: i32,
    pub draft_schedule: String,
    pub draft_last_active_sched: String,
    pub draft_time_hour: u32,
    pub draft_time_min: u32,
    pub draft_day: String,
    pub draft_wait_minutes: i64,
    pub draft_notify: bool,

    // Restore page
    pub versions: Vec<VersionRow>,
    pub versions_ready: bool,
    pub selected_version: Option<usize>,
    pub tree_roots: Vec<TreeNode>,
    pub tree_selected: HashSet<String>,
    pub tree_scroll: i32,
    pub ver_list_scroll: i32,
    pub preview_text: String,
    pub preview_image: Option<IconPixmap>,
    pub preview_scroll: i32,
    pub conflict_idx: usize,
    pub restore_status: String,
    pub restore_filter: String,
    pub restore_filter_focused: bool,
    /// Whole-snapshot search result for the restore filter: (version name, needle, rows).
    pub filter_hits: Option<(String, String, Vec<FlatTreeRow>)>,
    /// A background search for the current filter text is still running.
    pub filter_searching: bool,

    // Older versions page
    pub table_selected: Option<usize>,
    pub table_scroll: i32,
    pub versions_filter: String,
    pub versions_filter_focused: bool,

    // Menubar / hover state
    pub hover_hit: Option<UiHit>,
    pub pressed_hit: Option<UiHit>,
    pub sb_drag: Option<(UiHit, i32)>,
    pub active_menu: Option<usize>,
    pub focused_spin: Option<UiHit>,
}

impl AppState {
    pub fn new(settings: BackupSettings, gate_text: Option<String>) -> Self {
        let (hh, mm) = parse_hh_mm(&settings.schedule_time);
        let last_active = if settings.schedule != "off" {
            settings.schedule.clone()
        } else {
            "daily".to_string()
        };
        Self {
            page: Page::Home,
            draft_schedule: settings.schedule.clone(),
            draft_last_active_sched: last_active,
            draft_time_hour: hh,
            draft_time_min: mm,
            draft_day: settings.schedule_day.clone(),
            draft_wait_minutes: settings.wait_minutes,
            draft_notify: settings.notify,
            settings,
            gate_text,
            remembered: Map::new(),
            target_resolved: Err("No backup location chosen yet.".to_string()),
            free_bytes: None,
            total_bytes: None,
            my_file_hints: vec![String::new(); MY_FILES.len()],
            run_state: Map::new(),
            running_pid: None,
            child_running: false,
            busy_restore: false,
            restore_job: false,
            last_message: String::new(),
            home_scroll: 0,
            home_max_scroll: 0,
            profile_summary: None,
            profile_status: String::new(),
            profile_status_is_error: false,
            what_scroll: 0,
            what_max_scroll: 0,
            custom_selected: None,
            exclude_selected: None,
            exclude_input: String::new(),
            exclude_input_focused: false,
            estimating: false,
            estimate_text: String::new(),
            sched_scroll: 0,
            sched_max_scroll: 0,
            versions: Vec::new(),
            versions_ready: false,
            selected_version: None,
            tree_roots: Vec::new(),
            tree_selected: HashSet::new(),
            tree_scroll: 0,
            ver_list_scroll: 0,
            preview_text: String::new(),
            preview_image: None,
            preview_scroll: 0,
            conflict_idx: 0,
            restore_status: String::new(),
            restore_filter: String::new(),
            restore_filter_focused: false,
            filter_hits: None,
            filter_searching: false,
            table_selected: None,
            table_scroll: 0,
            versions_filter: String::new(),
            versions_filter_focused: false,
            hover_hit: None,
            pressed_hit: None,
            sb_drag: None,
            active_menu: None,
            focused_spin: None,
        }
    }

    pub fn sync_draft_from_settings(&mut self) {
        let (hh, mm) = parse_hh_mm(&self.settings.schedule_time);
        self.draft_schedule = self.settings.schedule.clone();
        if self.settings.schedule != "off" {
            self.draft_last_active_sched = self.settings.schedule.clone();
        }
        self.draft_time_hour = hh;
        self.draft_time_min = mm;
        self.draft_day = self.settings.schedule_day.clone();
        self.draft_wait_minutes = self.settings.wait_minutes;
        self.draft_notify = self.settings.notify;
    }

    pub fn draft_time_str(&self) -> String {
        format!("{:02}:{:02}", self.draft_time_hour, self.draft_time_min)
    }

    pub fn is_busy_backup(&self) -> bool {
        self.running_pid.is_some() || self.child_running
    }

    pub fn can_backup_now(&self) -> bool {
        self.gate_text.is_none()
            && !self.is_busy_backup()
            && !self.settings.target.is_empty()
            && !self.busy_restore
    }

    pub fn can_mutate(&self) -> bool {
        self.gate_text.is_none() && !self.busy_restore
    }

    pub fn current_version(&self) -> Option<&VersionRow> {
        self.selected_version.and_then(|i| self.versions.get(i))
    }

    pub fn flatten_tree(&self) -> Vec<FlatTreeRow> {
        let mut out = Vec::new();
        fn rec(nodes: &[TreeNode], out: &mut Vec<FlatTreeRow>) {
            for n in nodes {
                out.push(FlatTreeRow {
                    rel: n.rel.clone(),
                    label: n.label.clone(),
                    depth: n.depth,
                    is_dir: n.is_dir,
                    expanded: n.expanded,
                    size: n.size,
                    mtime: n.mtime,
                });
                if n.is_dir && n.expanded {
                    rec(&n.children, out);
                }
            }
        }
        rec(&self.tree_roots, &mut out);
        out
    }

    /// Normalized needle of the restore filter (trimmed, Unicode lower-case), empty when off.
    pub fn restore_needle(&self) -> String {
        self.restore_filter.trim().to_lowercase()
    }

    /// Return tree rows visible in the Restore browser, applying `restore_filter` when active.
    ///
    /// With a filter, the whole-snapshot search result is used once it arrived for this
    /// version and text; until then the folders already opened are searched, so typing gives
    /// instant feedback.
    pub fn visible_tree_rows(&self) -> Vec<FlatTreeRow> {
        let needle = self.restore_needle();
        if needle.is_empty() {
            return self.flatten_tree();
        }
        if let (Some((ver, hit_needle, rows)), Some(cur)) = (&self.filter_hits, self.current_version()) {
            if *ver == cur.name && *hit_needle == needle {
                return rows.clone();
            }
        }
        let mut out = Vec::new();
        fn rec_filter(nodes: &[TreeNode], needle: &str, out: &mut Vec<FlatTreeRow>) {
            for n in nodes {
                if filter_matches(&n.label, &n.rel, needle) {
                    out.push(FlatTreeRow {
                        rel: n.rel.clone(),
                        label: n.label.clone(),
                        depth: 0,
                        is_dir: n.is_dir,
                        expanded: n.expanded,
                        size: n.size,
                        mtime: n.mtime,
                    });
                }
                if !n.children.is_empty() {
                    rec_filter(&n.children, needle, out);
                }
            }
        }
        rec_filter(&self.tree_roots, &needle, &mut out);
        out
    }

    /// Selected row of the version history, only while the versions filter still shows it:
    /// Delete / Browse never act on a version the user cannot see.
    pub fn table_selected_index(&self) -> Option<usize> {
        let idx = self.table_selected?;
        self.visible_versions().contains(&idx).then_some(idx)
    }

    pub fn table_selected_version(&self) -> Option<&VersionRow> {
        self.table_selected_index().and_then(|i| self.versions.get(i))
    }

    /// Return original indices into `self.versions` filtered by `versions_filter`.
    pub fn visible_versions(&self) -> Vec<usize> {
        let needle = self.versions_filter.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return (0..self.versions.len()).collect();
        }
        self.versions
            .iter()
            .enumerate()
            .filter(|(_, sn)| {
                let vtime = fmt_vtime(sn.time, &sn.name).to_ascii_lowercase();
                let status_label = match sn.status.as_str() {
                    "ok" => "complete",
                    "warnings" => "missing warnings",
                    _ => "",
                };
                let st_tr = match sn.status.as_str() {
                    "ok" => i18n::tr("Complete").to_lowercase(),
                    "warnings" => i18n::tr("Missing").to_lowercase(),
                    _ => String::new(),
                };
                vtime.contains(&needle)
                    || sn.name.to_ascii_lowercase().contains(&needle)
                    || status_label.contains(&needle)
                    || (!st_tr.is_empty() && st_tr.contains(&needle))
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub fn find_tree_node_mut(&mut self, rel: &str) -> Option<&mut TreeNode> {
        fn rec<'a>(nodes: &'a mut [TreeNode], rel: &str) -> Option<&'a mut TreeNode> {
            for n in nodes {
                if n.rel == rel {
                    return Some(n);
                }
                if let Some(found) = rec(&mut n.children, rel) {
                    return Some(found);
                }
            }
            None
        }
        rec(&mut self.tree_roots, rel)
    }

    pub fn build_tree_children(rel: &str, depth: usize, kids: &[ChildEntry]) -> Vec<TreeNode> {
        kids.iter()
            .map(|c| {
                let label = if rel.is_empty() {
                    if c.name == "home" {
                        "Home folder".to_string()
                    } else if c.name == "root" {
                        "Other folders".to_string()
                    } else {
                        c.name.clone()
                    }
                } else {
                    c.name.clone()
                };
                let child_rel = if rel.is_empty() {
                    c.name.clone()
                } else {
                    format!("{rel}/{}", c.name)
                };
                TreeNode {
                    rel: child_rel,
                    label,
                    depth,
                    is_dir: c.is_dir,
                    expanded: false,
                    loaded: false,
                    size: c.size,
                    mtime: c.mtime,
                    children: Vec::new(),
                }
            })
            .collect()
    }
}

fn parse_hh_mm(s: &str) -> (u32, u32) {
    let (h, m) = s.split_once(':').unwrap_or(("19", "00"));
    (
        h.parse::<u32>().unwrap_or(19).min(23),
        m.parse::<u32>().unwrap_or(0).min(59),
    )
}

#[derive(Debug, Default)]
pub struct LayoutInfo {
    pub hits: Vec<HitTarget>,
    pub menubar_rects: Vec<(i32, i32, i32, i32)>,
    pub sched_day_rect: Option<Rect>,
    pub conflict_rect: Option<Rect>,
    pub ver_list_rect: Option<Rect>,
    pub tree_rect: Option<Rect>,
    pub preview_rect: Option<Rect>,
    pub ver_table_rect: Option<Rect>,
    pub content_rect: Rect,
    pub active_sb: Option<(UiHit, VScrollbar)>,
}

impl LayoutInfo {
    pub fn hit_test(&self, x: i32, y: i32) -> Option<&HitTarget> {
        self.hits.iter().rev().find(|t| t.rect.contains(x, y))
    }
}

fn px(v: f32, scale: f32) -> i32 {
    (v * scale).round() as i32
}

fn px1(scale: f32) -> i32 {
    scale.round().max(1.0) as i32
}

/// Word-wrap text into lines that fit within `max_w` physical pixels.
///
/// A word wider than the whole line (a long path such as the "Goes back to:" target in the
/// restore preview) is broken between characters wherever it lands, not only when it starts
/// a paragraph; otherwise it overflowed the panel and was cut off at the window edge.
pub fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    max_w: i32,
) -> Vec<String> {
    let max_w = max_w.max(20);
    let mut measure = |t: &str| text.measure_width(t, logical_px, scale, role);
    wrap_lines_with(s, max_w, &mut measure)
}

/// Width-agnostic core of [`wrap_lines`]: `measure` returns the pixel width of a string.
pub fn wrap_lines_with(s: &str, max_w: i32, measure: &mut dyn FnMut(&str) -> i32) -> Vec<String> {
    let mut lines = Vec::new();
    for para in s.split('\n') {
        if para.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split(' ') {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if measure(&cand) <= max_w {
                cur = cand;
                continue;
            }
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            if measure(word) <= max_w {
                cur = word.to_string();
                continue;
            }
            let mut part = String::new();
            for ch in word.chars() {
                let mut test = part.clone();
                test.push(ch);
                if measure(&test) > max_w && !part.is_empty() {
                    lines.push(part);
                    part = ch.to_string();
                } else {
                    part = test;
                }
            }
            cur = part;
        }
        lines.push(cur);
    }
    lines
}

/// Render the entire window frame into `surf` and return hit-test layout.
fn display_my_file_name(folder: &str) -> &str {
    match folder {
        "Documents" => i18n::t(MsgKey::Documents),
        "Pictures" => i18n::t(MsgKey::Pictures),
        "Music" => i18n::t(MsgKey::Music),
        "Videos" => i18n::t(MsgKey::Videos),
        "Desktop" => i18n::t(MsgKey::Desktop),
        "Downloads" => i18n::t(MsgKey::Downloads),
        _ => folder,
    }
}

fn localized_count_items(count: usize) -> String {
    if i18n::current_locale() == "en" {
        if count == 1 {
            "1 item selected".to_string()
        } else {
            format!("{count} items selected")
        }
    } else if count == 1 {
        i18n::tr("1 item selected").to_string()
    } else {
        i18n::format_items_count(i18n::current_locale(), count)
    }
}

pub fn render_and_clamp(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
) -> LayoutInfo {
    let prev = (state.home_scroll, state.what_scroll, state.sched_scroll);
    let layout = render(surf, text, state, pal, scale);
    if (state.home_scroll, state.what_scroll, state.sched_scroll) != prev {
        return render(surf, text, state, pal, scale);
    }
    layout
}

pub fn render(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
) -> LayoutInfo {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let mut layout = LayoutInfo::default();
    let b1 = px1(scale);

    let mb_h = px(24.0, scale);
    let max_nav_txt_w = PAGES
        .iter()
        .map(|&(_, title)| text.measure_width(i18n::tr(title), 12.0, scale, FontRole::UiBold))
        .max()
        .unwrap_or(0);
    let nav_w = (max_nav_txt_w + px(54.0, scale))
        .max(px(196.0, scale))
        .min(px(270.0, scale));

    // 1. Canvas background
    surf.clear(pal.window);

    // 2. Right Content Area (painted before sidebar & menubar so scrolled cards never bleed)
    let cx = nav_w;
    let cy = mb_h;
    let cw = (w - cx).max(0);
    let ch = (h - cy).max(0);
    layout.content_rect = Rect::new(cx, cy, cw, ch);

    match state.page {
        Page::Home => {
            render_page_home(surf, text, state, pal, scale, b1, layout.content_rect, &mut layout)
        }
        Page::What => {
            render_page_what(surf, text, state, pal, scale, b1, layout.content_rect, &mut layout)
        }
        Page::Schedule => render_page_schedule(
            surf,
            text,
            state,
            pal,
            scale,
            b1,
            layout.content_rect,
            &mut layout,
        ),
        Page::Restore => render_page_restore(
            surf,
            text,
            state,
            pal,
            scale,
            b1,
            layout.content_rect,
            &mut layout,
        ),
        Page::Versions => render_page_versions(
            surf,
            text,
            state,
            pal,
            scale,
            b1,
            layout.content_rect,
            &mut layout,
        ),
    }

    // 3. Left Navigation Sidebar (196 logical px wide, rounded nav pills + left accent bar)
    let nav_y = mb_h;
    let nav_h = (h - nav_y).max(0);
    surf.fill_rect(0, nav_y, nav_w, nav_h, pal.nav);
    surf.fill_rect(nav_w - b1, nav_y, b1, nav_h, pal.line);

    // Keep exact vertical cadence: top pad 10 lpx, stride 30 lpx per item
    let item_stride = px(30.0, scale);
    let pill_inset_x = px(8.0, scale);
    let pill_inset_y = px(1.0, scale);
    let pill_rx = pal.radius(6.0, scale);
    let mut ny = nav_y + px(10.0, scale);

    for (idx, &(_, title)) in PAGES.iter().enumerate() {
        let hit_rect = Rect::new(pill_inset_x, ny, nav_w - pill_inset_x * 2, item_stride);
        let pill_rect = Rect::new(
            pill_inset_x,
            ny + pill_inset_y,
            nav_w - pill_inset_x * 2,
            (item_stride - pill_inset_y * 2).max(4),
        );
        let is_sel = state.page as usize == idx;
        let is_hov = matches!(state.hover_hit, Some(UiHit::NavItem(i)) if i == idx);

        if is_sel {
            fill_rounded_rect_bordered(
                surf,
                pill_rect,
                pill_rx,
                pal.nav_sel,
                pal.nav_sel_border,
                if pal.light { b1 } else { 0 },
            );
            // Left accent indicator bar
            let ind_w = px(3.0, scale).max(2);
            let ind_h = px(14.0, scale);
            let ind_r = Rect::new(
                pill_rect.x + px(2.0, scale),
                pill_rect.y + (pill_rect.h - ind_h) / 2,
                ind_w,
                ind_h,
            );
            fill_rounded_rect(surf, ind_r, pal.radius(999.0, scale), pal.accent);
        } else if is_hov {
            fill_rounded_rect(surf, pill_rect, pill_rx, pal.nav_hover);
        }

        let icon_sz = px(14.0, scale);
        let icon_x = pill_rect.x + px(12.0, scale);
        let icon_y = pill_rect.y + (pill_rect.h - icon_sz) / 2;
        let icon_col = if is_sel {
            pal.accent
        } else if is_hov {
            pal.text
        } else {
            pal.text_dim
        };
        let stroke = (scale * 1.35).max(1.2);
        match idx {
            0 => draw_icon_shield_check(
                surf,
                icon_x + icon_sz / 2,
                icon_y + icon_sz / 2,
                icon_sz,
                icon_col,
                stroke,
            ),
            1 => draw_icon_folder(surf, icon_x, icon_y, icon_sz, icon_col, stroke),
            2 => draw_icon_clock(
                surf,
                icon_x + icon_sz / 2,
                icon_y + icon_sz / 2,
                icon_sz,
                icon_col,
                stroke,
            ),
            3 => draw_icon_restore(
                surf,
                icon_x + icon_sz / 2,
                icon_y + icon_sz / 2,
                icon_sz,
                icon_col,
                stroke,
            ),
            _ => draw_icon_layers(surf, icon_x, icon_y, icon_sz, icon_col, stroke),
        }

        let txt_x = icon_x + icon_sz + px(9.0, scale);
        let txt_col = if is_sel { pal.nav_sel_text } else { pal.text };
        let role = if is_sel {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let avail_w = (pill_rect.x + pill_rect.w - txt_x - px(6.0, scale)).max(20);
        let disp_title = i18n::tr(title);
        let shown = text.elide_right(disp_title, avail_w, 12.0, scale, role);
        draw_text_vcenter(surf, text, &shown, txt_x, pill_rect.y, pill_rect.h, 12.0, scale, role, txt_col);

        layout.hits.push(HitTarget {
            rect: hit_rect,
            hit: UiHit::NavItem(idx),
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        ny += item_stride;
    }

    // Subtle sidebar footer status indicator (if tall enough)
    let footer_h = px(54.0, scale);
    let footer_y = h - footer_h - px(12.0, scale);
    if footer_y > ny + px(16.0, scale) {
        let foot_r = Rect::new(pill_inset_x, footer_y, nav_w - pill_inset_x * 2, footer_h);
        fill_rounded_rect_bordered(surf, foot_r, pal.radius(7.0, scale), pal.box_bg, pal.box_line, b1);
        let (dot_col, st_title, st_sub) = if state.is_busy_backup() {
            (pal.accent, i18n::tr("Backing up"), i18n::tr("In progress"))
        } else if state.settings.target.is_empty() {
            (pal.amber, i18n::tr("Setup needed"), i18n::tr("No drive chosen"))
        } else if state.target_resolved.is_err() {
            (pal.amber, i18n::tr("Drive offline"), i18n::tr("Reconnect drive"))
        } else if state
            .run_state
            .get("last")
            .and_then(Value::as_object)
            .and_then(|l| l.get("done"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            (
                pal.good,
                i18n::tr("Protected"),
                if state.settings.schedule != "off" {
                    i18n::tr("Auto schedule on")
                } else {
                    i18n::tr("Manual backups")
                },
            )
        } else {
            (pal.accent, i18n::tr("Ready"), i18n::tr("Destination set"))
        };
        let dot_r = px(4.0, scale).max(3);
        let dot_cx = foot_r.x + px(12.0, scale) + dot_r;
        let dot_cy = foot_r.y + px(18.0, scale);
        fill_circle_aa(surf, dot_cx as f32, dot_cy as f32, dot_r as f32, dot_col);
        let tx = dot_cx + dot_r + px(8.0, scale);
        let tw = (foot_r.x + foot_r.w - tx - px(8.0, scale)).max(20);
        let s1 = text.elide_right(st_title, tw, 11.5, scale, FontRole::UiBold);
        draw_text_top(surf, text, &s1, tx, foot_r.y + px(11.0, scale), 11.5, scale, FontRole::UiBold, pal.text);
        let s2 = text.elide_right(st_sub, tw, 10.5, scale, FontRole::UiRegular);
        draw_text_top(surf, text, &s2, tx, foot_r.y + px(28.0, scale), 10.5, scale, FontRole::UiRegular, pal.text_dim);
    }

    // 4. Top Menubar (painted last so scrolled content is cleanly masked)
    surf.fill_rect(0, 0, w, mb_h, pal.menubar);
    surf.fill_rect(0, mb_h - b1, w, b1, pal.line);
    let menu_labels = [
        i18n::tr("File"),
        i18n::t(MsgKey::View),
        i18n::t(MsgKey::Help),
    ];
    let mut mx = px(6.0, scale);
    for (idx, lbl) in menu_labels.iter().enumerate() {
        let tw = text.measure_width(lbl, 12.0, scale, FontRole::UiRegular);
        let pad_x = px(8.0, scale);
        let rw = tw + pad_x * 2;
        let rect = Rect::new(mx, 0, rw, mb_h - b1);
        let active = state.active_menu == Some(idx)
            || matches!(state.hover_hit, Some(UiHit::MenuBar(i)) if i == idx);
        if active {
            let pill = Rect::new(rect.x, px(2.0, scale), rect.w, (rect.h - px(4.0, scale)).max(4));
            fill_rounded_rect(surf, pill, pal.radius(4.0, scale), pal.hover);
        }
        draw_text_vcenter(
            surf,
            text,
            lbl,
            rect.x + pad_x,
            rect.y,
            rect.h,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        layout.menubar_rects.push((rect.x, rect.y, rect.w, mb_h));
        layout.hits.push(HitTarget {
            rect,
            hit: UiHit::MenuBar(idx),
            cursor: CursorKind::Arrow,
            enabled: true,
        });
        mx += rw + px(2.0, scale);
    }

    layout
}

#[allow(clippy::too_many_arguments)]
fn draw_page_header(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &AppState,
    pal: &Palette,
    scale: f32,
    b1: i32,
    area: Rect,
    title: &str,
    subtitle: Option<&str>,
    y_start: i32,
) -> (i32, i32, i32) {
    let m = px(20.0, scale);
    let x = area.x + m;
    let max_w = (area.w - m * 2).max(40);
    let mut y = y_start + px(14.0, scale);

    let (_, _, h1_lh) = text.line_metrics(19.0, scale, FontRole::UiBold);
    if in_view(y, h1_lh, area) {
        draw_text_top(surf, text, title, x, y, 19.0, scale, FontRole::UiBold, pal.heading);
    }
    y += h1_lh + px(3.0, scale);

    if let Some(sub) = subtitle {
        let (_, _, sub_lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let lines = wrap_lines(text, sub, 11.5, scale, FontRole::UiRegular, max_w);
        for ln in lines {
            if in_view(y, sub_lh, area) {
                draw_text_top(surf, text, &ln, x, y, 11.5, scale, FontRole::UiRegular, pal.text_dim);
            }
            y += sub_lh + px(2.0, scale);
        }
    }
    y += px(8.0, scale);

    if let Some(ref gate) = state.gate_text {
        let gate_disp = i18n::tr_dyn(gate);
        let (_, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let pad_x = px(12.0, scale);
        let pad_y = px(8.0, scale);
        let lines = wrap_lines(text, &gate_disp, 11.5, scale, FontRole::UiRegular, (max_w - pad_x * 2).max(40));
        let bh = lines.len() as i32 * (lh + px(2.0, scale)) + pad_y * 2;
        if in_view(y, bh, area) {
            let br = Rect::new(x, y, max_w, bh);
            fill_rounded_rect_bordered(surf, br, pal.radius(7.0, scale), pal.danger_bg, pal.danger_border, b1);
            let mut gy = y + pad_y;
            for ln in &lines {
                draw_text_top(surf, text, ln, x + pad_x, gy, 11.5, scale, FontRole::UiRegular, pal.warn);
                gy += lh + px(2.0, scale);
            }
        }
        y += bh + px(10.0, scale);
    }
    (x, y, max_w)
}

// =========================================================================
// Page 1: Back up (Home / Overview)
// =========================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeroKind {
    Running,
    SetupNeeded,
    Offline,
    Protected,
    Ready,
    Failed,
}

#[allow(clippy::too_many_arguments)]
fn render_page_home(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    b1: i32,
    area: Rect,
    layout: &mut LayoutInfo,
) {
    let sb_w = px(12.0, scale);
    let view = if state.home_max_scroll > 0 {
        Rect::new(area.x, area.y, (area.w - sb_w).max(100), area.h)
    } else {
        area
    };
    let scroll = state.home_scroll.max(0);

    let (x, mut y, max_w) = draw_page_header(
        surf,
        text,
        state,
        pal,
        scale,
        b1,
        view,
        i18n::tr("Back up"),
        None,
        area.y - scroll,
    );

    let card_rx = pal.radius(10.0, scale);
    let pad_x = px(16.0, scale);
    let pad_y = px(13.0, scale);
    let card_gap = px(10.0, scale);
    let (_, _, h2_lh) = text.line_metrics(13.0, scale, FontRole::UiBold);
    let (_, _, hero_lh) = text.line_metrics(15.0, scale, FontRole::UiBold);
    let (_, _, body_lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let s = &state.settings;
    let busy = state.is_busy_backup();
    let narrow = max_w < px(520.0, scale);

    // ---------------------------------------------------------------------
    // Card 0: Portable OS Profile (1-File Home)
    // ---------------------------------------------------------------------
    y = render_portable_profile_card(
        surf,
        text,
        state,
        pal,
        scale,
        b1,
        view,
        x,
        y,
        max_w,
        pad_x,
        pad_y,
        card_rx,
        layout,
    ) + card_gap;

    // ---------------------------------------------------------------------
    // Card 1: Hero Backup Status Card
    // ---------------------------------------------------------------------
    let last_obj = state.run_state.get("last").and_then(Value::as_object);
    let next_str = schedule::next_run(s, None).map(fmt_datetime);

    let (hero_kind, badge_text, headline, subline) = if busy {
        let run_obj = state.run_state.get("running").and_then(Value::as_object);
        let phase = run_obj
            .and_then(|r| r.get("phase"))
            .and_then(Value::as_str)
            .unwrap_or("starting");
        let pct = run_obj
            .and_then(|r| r.get("percent"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .clamp(0.0, 100.0);
        let sub = if phase == "waiting" {
            let raw = run_obj
                .and_then(|r| r.get("why"))
                .and_then(Value::as_str)
                .unwrap_or("Waiting for conditions to clear...");
            i18n::tr_dyn(raw).into_owned()
        } else if phase == "starting" || phase == "counting" {
            i18n::tr("Scanning folders and counting files...").to_string()
        } else {
            let mut t = if i18n::current_locale() == "en" {
                format!("Backing up: {}%", fmt_num_dec(pct, 0))
            } else {
                format!("{}: {}%", i18n::tr("Backing up"), fmt_num_dec(pct, 0))
            };
            if let Some(rate) = run_obj.and_then(|r| r.get("rate")).and_then(Value::as_str) {
                if !rate.is_empty() {
                    t.push_str(&format!("  ·  {rate}"));
                }
            }
            if let Some(eta) = run_obj.and_then(|r| r.get("eta")).and_then(Value::as_str) {
                if !eta.is_empty() && eta != "0:00:00" {
                    if i18n::current_locale() == "en" {
                        t.push_str(&format!("  ·  {eta} remaining"));
                    } else {
                        t.push_str(&format!("  ·  {eta}"));
                    }
                }
            }
            t
        };
        (
            HeroKind::Running,
            i18n::tr("Backing up"),
            i18n::tr("Backup in progress").to_string(),
            sub,
        )
    } else if s.target.is_empty() {
        (
            HeroKind::SetupNeeded,
            i18n::tr("Setup needed"),
            i18n::tr("Choose a backup drive to get started").to_string(),
            i18n::tr("Pick an external drive or folder to keep your files and settings safe.")
                .to_string(),
        )
    } else if let Err(ref why) = state.target_resolved {
        (
            HeroKind::Offline,
            i18n::tr("Drive offline"),
            i18n::tr("Backup destination is not connected").to_string(),
            i18n::tr_dyn(why).into_owned(),
        )
    } else if let Some(l) = last_obj {
        if l.get("done").and_then(Value::as_bool).unwrap_or(false) {
            let fin = l.get("finished").and_then(Value::as_f64);
            let when = if fin.is_some_and(|t| t > 0.0) {
                fmt_when_text(fin)
            } else {
                i18n::tr("Never").to_string()
            };
            let wcnt = l.get("warnings").and_then(Value::as_u64).unwrap_or(0);
            let mut sub = if i18n::current_locale() == "en" {
                format!("Last backup: {when}")
            } else {
                format!("{}: {when}", i18n::tr("Backup"))
            };
            if wcnt > 0 {
                if i18n::current_locale() == "en" {
                    sub.push_str(&format!(" ({wcnt} unreadable)"));
                } else {
                    sub.push_str(&format!(" ({wcnt} — {})", i18n::tr("some files could not be read")));
                }
            }
            if let Some(ref nxt) = next_str {
                if i18n::current_locale() == "en" {
                    sub.push_str(&format!("  ·  Next: {nxt}"));
                } else {
                    sub.push_str(&format!("  ·  {}: {nxt}", i18n::t(MsgKey::Next)));
                }
            }
            (
                HeroKind::Protected,
                i18n::tr("Protected"),
                i18n::tr("Your files are backed up").to_string(),
                sub,
            )
        } else {
            let fin = l.get("finished").and_then(Value::as_f64);
            let when = if fin.is_some_and(|t| t > 0.0) {
                fmt_when_text(fin)
            } else {
                i18n::tr("Never").to_string()
            };
            let why = i18n::tr_dyn(
                l.get("why")
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown error"),
            );
            (
                HeroKind::Failed,
                i18n::tr("Needs attention"),
                i18n::tr("Last backup did not finish").to_string(),
                format!("{when}: {why}"),
            )
        }
    } else {
        let sub = match next_str {
            Some(ref nxt) => {
                if i18n::current_locale() == "en" {
                    format!("Destination connected  ·  Next scheduled: {nxt}")
                } else {
                    format!(
                        "{}  ·  {}: {nxt}",
                        i18n::tr("Destination set"),
                        i18n::t(MsgKey::Next)
                    )
                }
            }
            None => i18n::tr("Destination connected. Click Back up now to create your first snapshot.")
                .to_string(),
        };
        (
            HeroKind::Ready,
            i18n::tr("Ready"),
            i18n::tr("Ready for your first backup").to_string(),
            sub,
        )
    };

    let (tone_fg, tone_bg, tone_border) = match hero_kind {
        HeroKind::Protected => (pal.good, pal.good_bg, pal.good_border),
        HeroKind::SetupNeeded | HeroKind::Offline => (pal.amber, pal.amber_bg, pal.amber_border),
        HeroKind::Failed => (pal.warn, pal.danger_bg, pal.danger_border),
        HeroKind::Running | HeroKind::Ready => (pal.accent, pal.accent_bg, pal.accent_border),
    };

    let icon_box = px(46.0, scale);
    let cta_h = px(32.0, scale);
    let cta_label = if busy {
        i18n::tr("Stop backup")
    } else if s.target.is_empty() {
        i18n::tr("Choose destination...")
    } else {
        i18n::tr("Back up now")
    };
    let cta_w = (text.measure_width(cta_label, 12.0, scale, FontRole::UiBold) + px(28.0, scale))
        .max(px(116.0, scale));

    let text_col_x = x + pad_x + icon_box + px(14.0, scale);
    let text_col_w = if narrow {
        (x + max_w - pad_x - text_col_x).max(120)
    } else {
        (x + max_w - pad_x - cta_w - px(14.0, scale) - text_col_x).max(120)
    };
    let badge_h = px(19.0, scale);
    let head_lines = wrap_lines(text, &headline, 15.0, scale, FontRole::UiBold, text_col_w);
    let sub_lines = wrap_lines(text, &subline, 11.5, scale, FontRole::UiRegular, text_col_w);
    let text_block_h = badge_h
        + px(5.0, scale)
        + head_lines.len() as i32 * (hero_lh + px(2.0, scale))
        + px(2.0, scale)
        + sub_lines.len() as i32 * (body_lh + px(2.0, scale));
    let top_row_h = icon_box.max(text_block_h);

    let msg_lines = if !state.last_message.is_empty() {
        wrap_lines(
            text,
            &state.last_message,
            11.5,
            scale,
            FontRole::UiRegular,
            (max_w - pad_x * 2 - px(16.0, scale)).max(80),
        )
    } else {
        Vec::new()
    };

    let mut hero_h = pad_y + top_row_h;
    if narrow {
        hero_h += px(10.0, scale) + cta_h;
    }
    if busy {
        hero_h += px(12.0, scale) + px(8.0, scale);
    }
    if !msg_lines.is_empty() {
        hero_h += px(10.0, scale) + msg_lines.len() as i32 * (body_lh + px(2.0, scale)) + px(12.0, scale);
    }
    hero_h += pad_y;

    let hero_r = Rect::new(x, y, max_w, hero_h);
    if in_view(hero_r.y, hero_r.h, view) {
        fill_rounded_rect_bordered(surf, hero_r, card_rx, pal.box_bg, pal.box_line, b1);

        // Large status icon badge
        let ib_y = hero_r.y + pad_y + (top_row_h - icon_box) / 2;
        let ib_r = Rect::new(hero_r.x + pad_x, ib_y, icon_box, icon_box);
        fill_rounded_rect_bordered(surf, ib_r, pal.radius(10.0, scale), tone_bg, tone_border, b1);
        let ic_cx = ib_r.x + ib_r.w / 2;
        let ic_cy = ib_r.y + ib_r.h / 2;
        let ic_sz = px(24.0, scale);
        let ic_stroke = (scale * 2.0).max(1.8);
        match hero_kind {
            HeroKind::Protected | HeroKind::Ready => {
                draw_icon_shield_check(surf, ic_cx, ic_cy, ic_sz, tone_fg, ic_stroke)
            }
            HeroKind::SetupNeeded | HeroKind::Offline | HeroKind::Failed => {
                draw_icon_shield_alert(surf, ic_cx, ic_cy, ic_sz, tone_fg, ic_stroke)
            }
            HeroKind::Running => draw_icon_sync(surf, ic_cx, ic_cy, ic_sz, tone_fg, ic_stroke),
        }

        // Badge + Headline + Subtitle
        let mut ty = hero_r.y + pad_y + (top_row_h - text_block_h).max(0) / 2;
        draw_pill_badge(surf, text, pal, scale, b1, text_col_x, ty, badge_h, badge_text, tone_fg, tone_bg, tone_border);
        ty += badge_h + px(5.0, scale);
        for ln in &head_lines {
            draw_text_top(surf, text, ln, text_col_x, ty, 15.0, scale, FontRole::UiBold, pal.heading);
            ty += hero_lh + px(2.0, scale);
        }
        ty += px(2.0, scale);
        for ln in &sub_lines {
            draw_text_top(surf, text, ln, text_col_x, ty, 11.5, scale, FontRole::UiRegular, pal.text_dim);
            ty += body_lh + px(2.0, scale);
        }

        // Primary CTA button (or Stop backup)
        let cta_r = if narrow {
            Rect::new(hero_r.x + pad_x, hero_r.y + pad_y + top_row_h + px(10.0, scale), cta_w, cta_h)
        } else {
            Rect::new(
                hero_r.x + hero_r.w - pad_x - cta_w,
                hero_r.y + pad_y + (top_row_h - cta_h) / 2,
                cta_w,
                cta_h,
            )
        };
        if busy {
            let stop_en = state.running_pid.is_some() && state.gate_text.is_none();
            draw_danger_button(
                surf,
                text,
                pal,
                scale,
                b1,
                cta_r,
                cta_label,
                stop_en,
                state.hover_hit == Some(UiHit::BtnStopBackup),
                state.pressed_hit == Some(UiHit::BtnStopBackup),
            );
            layout.hits.push(HitTarget {
                rect: clip_rect(cta_r, view),
                hit: UiHit::BtnStopBackup,
                cursor: CursorKind::Pointer,
                enabled: stop_en,
            });
        } else if s.target.is_empty() {
            let can_pick = state.gate_text.is_none();
            draw_button(
                surf,
                text,
                pal,
                scale,
                b1,
                cta_r,
                cta_label,
                true,
                can_pick,
                state.hover_hit == Some(UiHit::LinkLocation),
                state.pressed_hit == Some(UiHit::LinkLocation),
            );
            layout.hits.push(HitTarget {
                rect: clip_rect(cta_r, view),
                hit: UiHit::LinkLocation,
                cursor: CursorKind::Pointer,
                enabled: can_pick,
            });
        } else {
            let can_now = state.can_backup_now();
            draw_button(
                surf,
                text,
                pal,
                scale,
                b1,
                cta_r,
                cta_label,
                true,
                can_now,
                state.hover_hit == Some(UiHit::BtnBackupNow),
                state.pressed_hit == Some(UiHit::BtnBackupNow),
            );
            layout.hits.push(HitTarget {
                rect: clip_rect(cta_r, view),
                hit: UiHit::BtnBackupNow,
                cursor: CursorKind::Pointer,
                enabled: can_now,
            });
        }

        // Live progress bar while running
        let mut extra_y = hero_r.y + pad_y + top_row_h;
        if narrow {
            extra_y += px(10.0, scale) + cta_h;
        }
        if busy {
            extra_y += px(12.0, scale);
            let run_obj = state.run_state.get("running").and_then(Value::as_object);
            let pct = run_obj
                .and_then(|r| r.get("percent"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .clamp(0.0, 100.0);
            let bar_h = px(8.0, scale).max(6);
            let bar_r = Rect::new(hero_r.x + pad_x, extra_y, hero_r.w - pad_x * 2, bar_h);
            let bar_rx = pal.radius(999.0, scale);
            fill_rounded_rect(surf, bar_r, bar_rx, pal.bar_bg);
            let fill_w = ((bar_r.w as f64) * (pct / 100.0)).round() as i32;
            if fill_w > 0 {
                let fw = fill_w.max(bar_h).min(bar_r.w);
                fill_rounded_rect(surf, Rect::new(bar_r.x, bar_r.y, fw, bar_h), bar_rx, pal.accent);
            }
            extra_y += bar_h;
        }

        // Optional status notice inside hero
        if !msg_lines.is_empty() {
            extra_y += px(10.0, scale);
            let notice_h = msg_lines.len() as i32 * (body_lh + px(2.0, scale)) + px(12.0, scale);
            let nr = Rect::new(hero_r.x + pad_x, extra_y, hero_r.w - pad_x * 2, notice_h);
            fill_rounded_rect_bordered(surf, nr, pal.radius(6.0, scale), pal.amber_bg, pal.amber_border, b1);
            let mut my = nr.y + px(6.0, scale);
            for ln in &msg_lines {
                draw_text_top(surf, text, ln, nr.x + px(8.0, scale), my, 11.5, scale, FontRole::UiRegular, pal.amber);
                my += body_lh + px(2.0, scale);
            }
        }
    }
    y += hero_h + card_gap;

    // ---------------------------------------------------------------------
    // Card 2: Destination & Storage Card
    // ---------------------------------------------------------------------
    let sm_btn_h = px(26.0, scale);
    let dest_title = i18n::tr("Destination & Storage");
    let loc_btn_lbl = i18n::tr("Change location...");
    let type_btn_lbl = i18n::tr("Change type...");
    let loc_btn_w = text.measure_width(loc_btn_lbl, 11.5, scale, FontRole::UiRegular) + px(20.0, scale);
    let type_btn_w = text.measure_width(type_btn_lbl, 11.5, scale, FontRole::UiRegular) + px(20.0, scale);
    let ic_sz_d = px(15.0, scale);
    let dest_title_w = text.measure_width(dest_title, 13.0, scale, FontRole::UiBold);
    let narrow_dest = narrow
        || (pad_x * 2 + ic_sz_d + px(8.0, scale) + dest_title_w + px(12.0, scale) + loc_btn_w + px(8.0, scale) + type_btn_w
            > max_w);
    let dest_h = if narrow_dest {
        px(132.0, scale)
    } else {
        px(102.0, scale)
    };
    let dest_r = Rect::new(x, y, max_w, dest_h);
    if in_view(dest_r.y, dest_r.h, view) {
        fill_rounded_rect_bordered(surf, dest_r, card_rx, pal.box_bg, pal.box_line, b1);
        let dx = dest_r.x + pad_x;
        let mut dy = dest_r.y + pad_y;

        // Title + Type pill badge
        draw_icon_drive(surf, dx, dy + (sm_btn_h - ic_sz_d) / 2, ic_sz_d, pal.text_dim, (scale * 1.35).max(1.2));
        let title_x = dx + ic_sz_d + px(8.0, scale);
        draw_text_vcenter(surf, text, dest_title, title_x, dy, sm_btn_h, 13.0, scale, FontRole::UiBold, pal.heading);
        let badge_x = title_x + dest_title_w + px(10.0, scale);
        let (kind_lbl, k_fg, k_bg, k_bd) = if s.kind == "encrypted" {
            (i18n::tr("Encrypted archive"), pal.accent, pal.accent_bg, pal.accent_border)
        } else {
            (i18n::tr("Plain folders"), pal.text_dim, pal.chip_bg, pal.chip_border)
        };
        let kb_h = px(20.0, scale);
        let kb_w = text.measure_width(kind_lbl, 10.5, scale, FontRole::UiBold) + px(14.0, scale);
        let right_edge_top = if narrow_dest {
            dest_r.x + dest_r.w - pad_x
        } else {
            dest_r.x + dest_r.w - pad_x - loc_btn_w - type_btn_w - px(16.0, scale)
        };
        if badge_x + kb_w <= right_edge_top {
            draw_pill_badge(surf, text, pal, scale, b1, badge_x, dy + (sm_btn_h - kb_h) / 2, kb_h, kind_lbl, k_fg, k_bg, k_bd);
        }

        // Action buttons (Change location... / Change type...)
        let (b_loc_r, b_type_r) = if narrow_dest {
            let by_btns = dy + sm_btn_h + px(6.0, scale);
            (
                Rect::new(dx, by_btns, loc_btn_w, sm_btn_h),
                Rect::new(dx + loc_btn_w + px(8.0, scale), by_btns, type_btn_w, sm_btn_h),
            )
        } else {
            let bx_type = dest_r.x + dest_r.w - pad_x - type_btn_w;
            let bx_loc = bx_type - px(8.0, scale) - loc_btn_w;
            (
                Rect::new(bx_loc, dy, loc_btn_w, sm_btn_h),
                Rect::new(bx_type, dy, type_btn_w, sm_btn_h),
            )
        };
        draw_button_sized(
            surf,
            text,
            pal,
            scale,
            b1,
            b_loc_r,
            loc_btn_lbl,
            11.5,
            false,
            true,
            state.hover_hit == Some(UiHit::LinkLocation),
            state.pressed_hit == Some(UiHit::LinkLocation),
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(b_loc_r, view),
            hit: UiHit::LinkLocation,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        draw_button_sized(
            surf,
            text,
            pal,
            scale,
            b1,
            b_type_r,
            type_btn_lbl,
            11.5,
            false,
            true,
            state.hover_hit == Some(UiHit::LinkType),
            state.pressed_hit == Some(UiHit::LinkType),
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(b_type_r, view),
            hit: UiHit::LinkType,
            cursor: CursorKind::Pointer,
            enabled: true,
        });

        dy += sm_btn_h + px(if narrow_dest { 38.0 } else { 8.0 }, scale);

        // Path text
        let loc_val = if s.target.is_empty() {
            i18n::tr("No backup destination selected yet").to_string()
        } else if let Some(lbl) = state
            .remembered
            .get("label")
            .and_then(Value::as_str)
            .filter(|l| !l.is_empty())
        {
            format!("{lbl}   ({})", s.target)
        } else {
            s.target.clone()
        };
        let path_w = (dest_r.w - pad_x * 2).max(60);
        let path_shown = text.elide_right(&loc_val, path_w, 12.0, scale, FontRole::UiRegular);
        draw_text_top(
            surf,
            text,
            &path_shown,
            dx,
            dy,
            12.0,
            scale,
            FontRole::UiRegular,
            if s.target.is_empty() { pal.text_dim } else { pal.text },
        );
        dy += body_lh + px(8.0, scale);

        // Storage capacity bar
        let bar_h = px(7.0, scale).max(5);
        let bar_r = Rect::new(dx, dy, path_w, bar_h);
        let cap_rx = pal.radius(999.0, scale);
        fill_rounded_rect(surf, bar_r, cap_rx, pal.bar_bg);

        let (left_cap, right_cap) = match (state.free_bytes, state.total_bytes) {
            (Some(free), Some(total)) if total > 0 => {
                let used = total.saturating_sub(free);
                let used_ratio = (used as f64 / total as f64).clamp(0.0, 1.0);
                let fill_col = if used_ratio > 0.92 {
                    pal.warn
                } else if used_ratio > 0.80 {
                    pal.amber
                } else {
                    pal.accent
                };
                let fw = ((bar_r.w as f64) * used_ratio).round() as i32;
                if fw > 0 {
                    let fw_clamped = fw.max(bar_h).min(bar_r.w);
                    fill_rounded_rect(surf, Rect::new(bar_r.x, bar_r.y, fw_clamped, bar_h), cap_rx, fill_col);
                }
                if i18n::current_locale() == "en" {
                    (
                        format!("{} free of {}", fmt_size(free), fmt_size(total)),
                        format!("{}% used", (used_ratio * 100.0).round() as u32),
                    )
                } else {
                    (
                        format!("{}: {} / {}", i18n::tr("Free"), fmt_size(free), fmt_size(total)),
                        format!("{}: {}%", i18n::tr("Used"), (used_ratio * 100.0).round() as u32),
                    )
                }
            }
            (Some(free), _) => {
                if i18n::current_locale() == "en" {
                    (format!("{} free", fmt_size(free)), String::new())
                } else {
                    (format!("{}: {}", i18n::tr("Free"), fmt_size(free)), String::new())
                }
            }
            _ => (
                if s.target.is_empty() {
                    i18n::tr("Choose a drive to see available storage space").to_string()
                } else {
                    i18n::tr("Storage info unavailable while drive is disconnected").to_string()
                },
                String::new(),
            ),
        };
        dy += bar_h + px(5.0, scale);
        draw_text_top(surf, text, &left_cap, dx, dy, 11.0, scale, FontRole::UiRegular, pal.text_dim);
        if !right_cap.is_empty() {
            let rw = text.measure_width(&right_cap, 11.0, scale, FontRole::UiBold);
            draw_text_top(
                surf,
                text,
                &right_cap,
                dx + path_w - rw,
                dy,
                11.0,
                scale,
                FontRole::UiBold,
                pal.text_dim,
            );
        }
    }
    y += dest_h + card_gap;

    // ---------------------------------------------------------------------
    // Card 3: 2-Column Summary Cards (Included Folders | Schedule)
    // ---------------------------------------------------------------------
    let sum_h = px(114.0, scale);
    let col_gap = px(10.0, scale);
    let (inc_r, sch_r, sum_total_h) = if narrow {
        let r1 = Rect::new(x, y, max_w, sum_h);
        let r2 = Rect::new(x, y + sum_h + card_gap, max_w, sum_h);
        (r1, r2, sum_h * 2 + card_gap)
    } else {
        let half_w = (max_w - col_gap) / 2;
        let r1 = Rect::new(x, y, half_w, sum_h);
        let r2 = Rect::new(x + half_w + col_gap, y, max_w - half_w - col_gap, sum_h);
        (r1, r2, sum_h)
    };

    // Left Summary Card: Included Folders
    if in_view(inc_r.y, inc_r.h, view) {
        fill_rounded_rect_bordered(surf, inc_r, card_rx, pal.box_bg, pal.box_line, b1);
        let ix = inc_r.x + pad_x;
        let mut iy = inc_r.y + pad_y;
        let hdr_h = px(24.0, scale);
        let ic_sz = px(14.0, scale);
        draw_icon_folder(surf, ix, iy + (hdr_h - ic_sz) / 2, ic_sz, pal.accent, (scale * 1.35).max(1.2));
        let edit_lbl = i18n::tr("Edit folders");
        let edit_w = text.measure_width(edit_lbl, 11.0, scale, FontRole::UiRegular) + px(18.0, scale);
        let edit_r = Rect::new(inc_r.x + inc_r.w - pad_x - edit_w, iy, edit_w, hdr_h);
        let inc_title_avail = (edit_r.x - (ix + ic_sz + px(7.0, scale)) - px(8.0, scale)).max(30);
        let inc_title_shown = text.elide_right(i18n::tr("What's included"), inc_title_avail, 13.0, scale, FontRole::UiBold);
        draw_text_vcenter(surf, text, &inc_title_shown, ix + ic_sz + px(7.0, scale), iy, hdr_h, 13.0, scale, FontRole::UiBold, pal.heading);
        draw_button_sized(
            surf,
            text,
            pal,
            scale,
            b1,
            edit_r,
            edit_lbl,
            11.0,
            false,
            true,
            state.hover_hit == Some(UiHit::LinkContents),
            state.pressed_hit == Some(UiHit::LinkContents),
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(edit_r, view),
            hit: UiHit::LinkContents,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        iy += hdr_h + px(10.0, scale);

        // Build folder pills
        let mut pills: Vec<String> = Vec::new();
        if s.everything {
            pills.push(i18n::tr("Entire Home folder").to_string());
        } else {
            for f in &s.my_files {
                pills.push(display_my_file_name(f).to_string());
            }
            if s.settings {
                pills.push(i18n::t(MsgKey::Settings).to_string());
            }
        }
        if !s.custom.is_empty() {
            if i18n::current_locale() == "en" {
                pills.push(format!("+{} custom", s.custom.len()));
            } else {
                pills.push(format!("+{} {}", s.custom.len(), i18n::tr("Custom").to_lowercase()));
            }
        }
        if pills.is_empty() {
            draw_text_top(surf, text, i18n::tr("Nothing selected yet"), ix, iy + px(2.0, scale), 11.5, scale, FontRole::UiRegular, pal.text_dim);
        } else {
            let chip_h = px(22.0, scale);
            let chip_gap_x = px(5.0, scale);
            let chip_gap_y = px(5.0, scale);
            let max_cx = inc_r.x + inc_r.w - pad_x;
            let mut cx = ix;
            let mut cy = iy;
            let mut row = 0;
            for (pi, pill) in pills.iter().enumerate() {
                let pw = text.measure_width(pill, 11.0, scale, FontRole::UiRegular) + px(14.0, scale);
                if cx + pw > max_cx && cx > ix {
                    row += 1;
                    if row >= 2 {
                        let rem = pills.len() - pi;
                        let more = if i18n::current_locale() == "en" {
                            format!("+{rem} more")
                        } else {
                            format!("+{rem} {}", i18n::tr("More").to_lowercase())
                        };
                        let mw = text.measure_width(&more, 11.0, scale, FontRole::UiRegular) + px(14.0, scale);
                        if cx + mw <= max_cx {
                            draw_chip(surf, text, pal, scale, b1, Rect::new(cx, cy, mw, chip_h), &more);
                        }
                        break;
                    }
                    cx = ix;
                    cy += chip_h + chip_gap_y;
                }
                let draw_w = pw.min(max_cx - cx);
                if draw_w > px(24.0, scale) {
                    draw_chip(surf, text, pal, scale, b1, Rect::new(cx, cy, draw_w, chip_h), pill);
                }
                cx += draw_w + chip_gap_x;
            }
        }
    }

    // Right Summary Card: Schedule
    if in_view(sch_r.y, sch_r.h, view) {
        fill_rounded_rect_bordered(surf, sch_r, card_rx, pal.box_bg, pal.box_line, b1);
        let sx = sch_r.x + pad_x;
        let mut sy = sch_r.y + pad_y;
        let hdr_h = px(24.0, scale);
        let ic_sz = px(14.0, scale);
        draw_icon_clock(
            surf,
            sx + ic_sz / 2,
            sy + hdr_h / 2,
            ic_sz,
            if s.schedule != "off" { pal.good } else { pal.text_dim },
            (scale * 1.35).max(1.2),
        );
        let cfg_lbl = i18n::tr("Configure");
        let cfg_w = text.measure_width(cfg_lbl, 11.0, scale, FontRole::UiRegular) + px(18.0, scale);
        let cfg_r = Rect::new(sch_r.x + sch_r.w - pad_x - cfg_w, sy, cfg_w, hdr_h);
        let sch_title_avail = (cfg_r.x - (sx + ic_sz + px(7.0, scale)) - px(8.0, scale)).max(30);
        let sch_title_shown = text.elide_right(i18n::tr("Schedule"), sch_title_avail, 13.0, scale, FontRole::UiBold);
        draw_text_vcenter(surf, text, &sch_title_shown, sx + ic_sz + px(7.0, scale), sy, hdr_h, 13.0, scale, FontRole::UiBold, pal.heading);
        draw_button_sized(
            surf,
            text,
            pal,
            scale,
            b1,
            cfg_r,
            cfg_lbl,
            11.0,
            false,
            true,
            state.hover_hit == Some(UiHit::LinkSchedule),
            state.pressed_hit == Some(UiHit::LinkSchedule),
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(cfg_r, view),
            hit: UiHit::LinkSchedule,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        sy += hdr_h + px(10.0, scale);

        let (s_lbl, s_fg, s_bg, s_bd) = if s.schedule != "off" {
            (i18n::tr("Automatic"), pal.good, pal.good_bg, pal.good_border)
        } else {
            (i18n::tr("Manual only"), pal.text_dim, pal.chip_bg, pal.chip_border)
        };
        let sb_h = px(20.0, scale);
        draw_pill_badge(surf, text, pal, scale, b1, sx, sy, sb_h, s_lbl, s_fg, s_bg, s_bd);
        sy += sb_h + px(7.0, scale);

        let sched_w = (sch_r.w - pad_x * 2).max(60);
        let desc_short = if s.schedule == "off" {
            i18n::tr("Back up only when you click Back up now").to_string()
        } else {
            schedule::describe_display(s)
        };
        let shown_d = text.elide_right(&desc_short, sched_w, 11.5, scale, FontRole::UiRegular);
        draw_text_top(surf, text, &shown_d, sx, sy, 11.5, scale, FontRole::UiRegular, pal.text);
        if let Some(ref nxt) = next_str {
            sy += body_lh + px(3.0, scale);
            let ntxt = if i18n::current_locale() == "en" {
                format!("Next run: {nxt}")
            } else {
                format!("{}: {nxt}", i18n::t(MsgKey::Next))
            };
            let shown_n = text.elide_right(&ntxt, sched_w, 11.0, scale, FontRole::UiRegular);
            draw_text_top(surf, text, &shown_n, sx, sy, 11.0, scale, FontRole::UiRegular, pal.text_dim);
        }
    }
    y += sum_total_h + card_gap;

    // ---------------------------------------------------------------------
    // Card 4: Quick Restore Card
    // ---------------------------------------------------------------------
    let tile_h = px(54.0, scale);
    let qr_inner_h = if narrow {
        tile_h * 2 + px(8.0, scale)
    } else {
        tile_h
    };
    let qr_h = pad_y + h2_lh + px(10.0, scale) + qr_inner_h + pad_y;
    let qr_r = Rect::new(x, y, max_w, qr_h);
    if in_view(qr_r.y, qr_r.h, view) {
        fill_rounded_rect_bordered(surf, qr_r, card_rx, pal.box_bg, pal.box_line, b1);
        let qx = qr_r.x + pad_x;
        let mut qy = qr_r.y + pad_y;
        let ic_sz = px(14.0, scale);
        draw_icon_restore(surf, qx + ic_sz / 2, qy + h2_lh / 2, ic_sz, pal.accent, (scale * 1.35).max(1.2));
        draw_text_top(surf, text, i18n::tr("Quick Restore"), qx + ic_sz + px(7.0, scale), qy, 13.0, scale, FontRole::UiBold, pal.heading);
        qy += h2_lh + px(10.0, scale);

        let inner_w = qr_r.w - pad_x * 2;
        let (t1, t2) = if narrow {
            (
                Rect::new(qx, qy, inner_w, tile_h),
                Rect::new(qx, qy + tile_h + px(8.0, scale), inner_w, tile_h),
            )
        } else {
            let tw = (inner_w - col_gap) / 2;
            (
                Rect::new(qx, qy, tw, tile_h),
                Rect::new(qx + tw + col_gap, qy, inner_w - tw - col_gap, tile_h),
            )
        };

        draw_restore_action_tile(
            surf,
            text,
            pal,
            scale,
            b1,
            t1,
            i18n::tr("Restore my files..."),
            i18n::tr("Browse snapshots and bring back files"),
            true,
            true,
            state.hover_hit == Some(UiHit::BtnRestoreMyFiles),
            state.pressed_hit == Some(UiHit::BtnRestoreMyFiles),
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(t1, view),
            hit: UiHit::BtnRestoreMyFiles,
            cursor: CursorKind::Pointer,
            enabled: true,
        });

        let can_mut = state.can_mutate();
        draw_restore_action_tile(
            surf,
            text,
            pal,
            scale,
            b1,
            t2,
            i18n::tr("Restore settings..."),
            i18n::tr("Roll back desktop & app configuration"),
            false,
            can_mut,
            state.hover_hit == Some(UiHit::BtnRestoreSettingsHome),
            state.pressed_hit == Some(UiHit::BtnRestoreSettingsHome),
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(t2, view),
            hit: UiHit::BtnRestoreSettingsHome,
            cursor: CursorKind::Pointer,
            enabled: can_mut,
        });
    }
    y += qr_h + px(14.0, scale);

    let total_content_h = y - (area.y - scroll);
    state.home_max_scroll = (total_content_h - area.h).max(0);
    if state.home_scroll > state.home_max_scroll {
        state.home_scroll = state.home_max_scroll;
    }

    if state.home_max_scroll > 0 {
        let sb_rect = Rect::new(area.x + area.w - sb_w, area.y, sb_w, area.h);
        let active = state.hover_hit == Some(UiHit::HomeScrollbarTrack)
            || matches!(state.sb_drag, Some((UiHit::HomeScrollbarTrack, _)));
        if let Some(sb) = draw_vscrollbar(
            surf,
            pal,
            scale,
            sb_rect,
            state.home_scroll,
            state.home_max_scroll,
            area.h,
            active,
        ) {
            layout.active_sb = Some((UiHit::HomeScrollbarTrack, sb));
            layout.hits.push(HitTarget {
                rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                hit: UiHit::HomeScrollbarTrack,
                cursor: CursorKind::Arrow,
                enabled: true,
            });
        }
    }
}

/// Sleek elevated NFUA OS 5.0 "Portable OS Profile (1-File Home)" card at the top of
/// the Home page, honoring Dark/Light + Cozy Warm `modern_colors` + Rounded/Sharp `UiStyle`.
#[allow(clippy::too_many_arguments)]
fn render_portable_profile_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &AppState,
    pal: &Palette,
    scale: f32,
    b1: i32,
    view: Rect,
    x: i32,
    y: i32,
    max_w: i32,
    pad_x: i32,
    pad_y: i32,
    card_rx: i32,
    layout: &mut LayoutInfo,
) -> i32 {
    let (_, _, title_lh) = text.line_metrics(14.0, scale, FontRole::UiBold);
    let (_, _, body_lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let (_, _, meta_lh) = text.line_metrics(11.0, scale, FontRole::UiBold);

    let ps = state.profile_summary.as_ref();
    let sec_count = ps.map(|s| s.section_count).unwrap_or(0);
    let ready_badge = if i18n::current_locale() == "en" {
        if sec_count == 1 {
            "1 section ready".to_string()
        } else {
            format!("{sec_count} sections ready")
        }
    } else if sec_count == 1 {
        i18n::tr("1 section ready").to_string()
    } else {
        format!("{} ({sec_count})", i18n::tr("Section"))
    };

    let title = i18n::tr("Portable OS Profile (1-File Home)");
    let subtitle = i18n::tr("Carry your NFUA OS theme, wallpaper, layout, shortcuts, and locale anywhere in 1 file.");
    let meta_line = if let Some(s) = ps {
        let style_lbl = if s.ui_style == "modern" {
            i18n::tr("Rounded")
        } else {
            i18n::tr("Sharp")
        };
        if i18n::current_locale() == "en" {
            format!(
                "Theme: {} ({style_lbl})  ·  Language: {}  ·  Wallpaper: {}",
                s.theme_name, s.language, s.wallpaper_mode
            )
        } else {
            format!(
                "{}: {} ({style_lbl})  ·  {}: {}  ·  {}: {}",
                i18n::tr("Theme"),
                s.theme_name,
                i18n::t(MsgKey::Language),
                s.language,
                i18n::tr("Wallpaper"),
                s.wallpaper_mode
            )
        }
    } else {
        i18n::tr("Captures shell theme, frames, desktop, taskbar, Start menu, WM, locale & shortcuts.").to_string()
    };

    let icon_sz = px(42.0, scale);
    let text_x = x + pad_x + icon_sz + px(14.0, scale);
    let text_w = (x + max_w - pad_x - text_x).max(120);

    let badge_h = px(19.0, scale);
    let badge_w = text.measure_width(&ready_badge, 10.5, scale, FontRole::UiBold) + px(14.0, scale);
    let title_w = text.measure_width(title, 14.0, scale, FontRole::UiBold);
    let inline_badge = title_w + px(10.0, scale) + badge_w <= text_w;

    let title_lines = wrap_lines(text, title, 14.0, scale, FontRole::UiBold, text_w);
    let sub_lines = wrap_lines(text, subtitle, 11.5, scale, FontRole::UiRegular, text_w);
    let meta_lines = wrap_lines(text, &meta_line, 11.0, scale, FontRole::UiBold, text_w);

    let mut top_h = title_lines.len() as i32 * (title_lh + px(2.0, scale));
    if !inline_badge {
        top_h += px(4.0, scale) + badge_h;
    }
    top_h += px(3.0, scale)
        + sub_lines.len() as i32 * (body_lh + px(2.0, scale))
        + px(3.0, scale)
        + meta_lines.len() as i32 * (meta_lh + px(2.0, scale));
    let top_row_h = icon_sz.max(top_h);

    let btn_h = px(30.0, scale);
    let exp_lbl = i18n::tr("Export Home Profile…");
    let imp_lbl = i18n::tr("Import Profile…");
    let exp_w = (text.measure_width(exp_lbl, 11.5, scale, FontRole::UiBold) + px(26.0, scale))
        .max(px(146.0, scale));
    let imp_w = (text.measure_width(imp_lbl, 11.5, scale, FontRole::UiRegular) + px(24.0, scale))
        .max(px(116.0, scale));
    let btn_gap = px(8.0, scale);
    let stack_btns = exp_w + btn_gap + imp_w > (max_w - pad_x * 2);

    let status_lines = if !state.profile_status.is_empty() {
        wrap_lines(
            text,
            &state.profile_status,
            11.0,
            scale,
            FontRole::UiRegular,
            (max_w - pad_x * 2 - px(16.0, scale)).max(80),
        )
    } else {
        Vec::new()
    };

    let mut card_h = pad_y + top_row_h + px(11.0, scale);
    if stack_btns {
        card_h += btn_h * 2 + px(6.0, scale);
    } else {
        card_h += btn_h;
    }
    if !status_lines.is_empty() {
        card_h += px(10.0, scale)
            + status_lines.len() as i32 * (body_lh + px(2.0, scale))
            + px(10.0, scale);
    }
    card_h += pad_y;

    let card_r = Rect::new(x, y, max_w, card_h);
    if in_view(card_r.y, card_r.h, view) {
        let card_bg = mix_rgb(pal.box_bg, pal.accent, if pal.light { 0.04 } else { 0.08 });
        fill_rounded_rect_bordered(surf, card_r, card_rx, card_bg, pal.accent_border, b1);

        // Icon badge
        let ib_y = card_r.y + pad_y + (top_row_h - icon_sz) / 2;
        let ib_r = Rect::new(card_r.x + pad_x, ib_y, icon_sz, icon_sz);
        fill_rounded_rect_bordered(
            surf,
            ib_r,
            pal.radius(10.0, scale),
            pal.accent_bg,
            pal.accent_border,
            b1,
        );
        draw_icon_home_profile(
            surf,
            ib_r.x + ib_r.w / 2,
            ib_r.y + ib_r.h / 2,
            px(21.0, scale),
            pal.accent,
            (scale * 1.75).max(1.5),
        );

        // Title + Ready badge + Subtitle + Summary
        let mut ty = card_r.y + pad_y + (top_row_h - top_h).max(0) / 2;
        for (i, ln) in title_lines.iter().enumerate() {
            draw_text_top(surf, text, ln, text_x, ty, 14.0, scale, FontRole::UiBold, pal.heading);
            if i == 0 && inline_badge {
                let bx = text_x + text.measure_width(ln, 14.0, scale, FontRole::UiBold) + px(10.0, scale);
                draw_pill_badge(
                    surf,
                    text,
                    pal,
                    scale,
                    b1,
                    bx,
                    ty + (title_lh - badge_h) / 2,
                    badge_h,
                    &ready_badge,
                    pal.accent,
                    pal.accent_bg,
                    pal.accent_border,
                );
            }
            ty += title_lh + px(2.0, scale);
        }
        if !inline_badge {
            ty += px(2.0, scale);
            draw_pill_badge(
                surf,
                text,
                pal,
                scale,
                b1,
                text_x,
                ty,
                badge_h,
                &ready_badge,
                pal.accent,
                pal.accent_bg,
                pal.accent_border,
            );
            ty += badge_h + px(2.0, scale);
        }
        ty += px(3.0, scale);
        for ln in &sub_lines {
            draw_text_top(surf, text, ln, text_x, ty, 11.5, scale, FontRole::UiRegular, pal.text_dim);
            ty += body_lh + px(2.0, scale);
        }
        ty += px(3.0, scale);
        for ln in &meta_lines {
            draw_text_top(surf, text, ln, text_x, ty, 11.0, scale, FontRole::UiBold, pal.text);
            ty += meta_lh + px(2.0, scale);
        }

        // Pill action buttons row
        let mut by = card_r.y + pad_y + top_row_h + px(11.0, scale);
        let btn_x0 = if !stack_btns && exp_w + btn_gap + imp_w <= text_w {
            text_x
        } else {
            card_r.x + pad_x
        };
        let (r_exp, r_imp) = if stack_btns {
            let full_w = (card_r.w - pad_x * 2).max(120);
            (
                Rect::new(card_r.x + pad_x, by, full_w, btn_h),
                Rect::new(card_r.x + pad_x, by + btn_h + px(6.0, scale), full_w, btn_h),
            )
        } else {
            (
                Rect::new(btn_x0, by, exp_w, btn_h),
                Rect::new(btn_x0 + exp_w + btn_gap, by, imp_w, btn_h),
            )
        };

        draw_pill_button(
            surf,
            text,
            pal,
            scale,
            b1,
            r_exp,
            exp_lbl,
            true,
            true,
            state.hover_hit == Some(UiHit::BtnExportProfile),
            state.pressed_hit == Some(UiHit::BtnExportProfile),
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(r_exp, view),
            hit: UiHit::BtnExportProfile,
            cursor: CursorKind::Pointer,
            enabled: true,
        });

        let can_mut = state.can_mutate();
        draw_pill_button(
            surf,
            text,
            pal,
            scale,
            b1,
            r_imp,
            imp_lbl,
            false,
            can_mut,
            state.hover_hit == Some(UiHit::BtnImportProfile),
            state.pressed_hit == Some(UiHit::BtnImportProfile),
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(r_imp, view),
            hit: UiHit::BtnImportProfile,
            cursor: CursorKind::Pointer,
            enabled: can_mut,
        });

        if !stack_btns {
            let right_note = i18n::tr("Zero secrets · portable ~/");
            let rn_w = text.measure_width(right_note, 10.5, scale, FontRole::UiRegular);
            let rn_x = card_r.x + card_r.w - pad_x - rn_w;
            if rn_x > r_imp.x + r_imp.w + px(12.0, scale) {
                draw_text_vcenter(
                    surf,
                    text,
                    right_note,
                    rn_x,
                    by,
                    btn_h,
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
            by += btn_h;
        } else {
            by += btn_h * 2 + px(6.0, scale);
        }

        if !status_lines.is_empty() {
            by += px(10.0, scale);
            let nh = status_lines.len() as i32 * (body_lh + px(2.0, scale)) + px(10.0, scale);
            let nr = Rect::new(card_r.x + pad_x, by, card_r.w - pad_x * 2, nh);
            let (nbg, nbd, nfg) = if state.profile_status_is_error {
                (pal.danger_bg, pal.danger_border, pal.warn)
            } else {
                (pal.good_bg, pal.good_border, pal.good)
            };
            fill_rounded_rect_bordered(surf, nr, pal.radius(6.0, scale), nbg, nbd, b1);
            let mut sy = nr.y + px(5.0, scale);
            for ln in &status_lines {
                draw_text_top(surf, text, ln, nr.x + px(8.0, scale), sy, 11.0, scale, FontRole::UiRegular, nfg);
                sy += body_lh + px(2.0, scale);
            }
        }
    }

    y + card_h
}

#[allow(clippy::too_many_arguments)]
fn draw_restore_action_tile(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    title: &str,
    desc: &str,
    is_files: bool,
    enabled: bool,
    hover: bool,
    pressed: bool,
) {
    let bg = if !enabled {
        pal.box_disabled_bg
    } else if pressed {
        pal.pressed
    } else if hover {
        pal.card_elevated_hover
    } else {
        pal.card_elevated
    };
    let border = if !enabled {
        pal.box_line
    } else if hover {
        pal.accent
    } else {
        pal.box_line
    };
    fill_rounded_rect_bordered(surf, r, pal.radius(7.0, scale), bg, border, b1);

    let badge_sz = px(32.0, scale);
    let bx = r.x + px(10.0, scale);
    let by = r.y + (r.h - badge_sz) / 2;
    let badge_bg = if enabled { pal.accent_bg } else { pal.chip_bg };
    let icon_col = if enabled { pal.accent } else { pal.text_disabled };
    fill_rounded_rect(surf, Rect::new(bx, by, badge_sz, badge_sz), pal.radius(7.0, scale), badge_bg);
    let ic_sz = px(15.0, scale);
    let stroke = (scale * 1.45).max(1.3);
    if is_files {
        draw_icon_restore(surf, bx + badge_sz / 2, by + badge_sz / 2, ic_sz, icon_col, stroke);
    } else {
        draw_icon_sliders(
            surf,
            bx + (badge_sz - ic_sz) / 2,
            by + (badge_sz - ic_sz) / 2,
            ic_sz,
            icon_col,
            stroke,
        );
    }

    let chev_w = px(16.0, scale);
    let tx = bx + badge_sz + px(10.0, scale);
    let tw = (r.x + r.w - tx - chev_w - px(8.0, scale)).max(20);
    let (_, _, t_lh) = text.line_metrics(12.5, scale, FontRole::UiBold);
    let (_, _, d_lh) = text.line_metrics(10.5, scale, FontRole::UiRegular);
    let blk_h = t_lh + px(2.0, scale) + d_lh;
    let ty = r.y + (r.h - blk_h) / 2;
    let s1 = text.elide_right(title, tw, 12.5, scale, FontRole::UiBold);
    let s2 = text.elide_right(desc, tw, 10.5, scale, FontRole::UiRegular);
    draw_text_top(
        surf,
        text,
        &s1,
        tx,
        ty,
        12.5,
        scale,
        FontRole::UiBold,
        if enabled { pal.heading } else { pal.text_disabled },
    );
    draw_text_top(
        surf,
        text,
        &s2,
        tx,
        ty + t_lh + px(2.0, scale),
        10.5,
        scale,
        FontRole::UiRegular,
        if enabled { pal.text_dim } else { pal.text_disabled },
    );

    draw_icon_chevron_right(
        surf,
        r.x + r.w - px(14.0, scale),
        r.y + r.h / 2,
        px(8.0, scale),
        if hover && enabled { pal.accent } else { pal.text_dim },
        (scale * 1.4).max(1.2),
    );
}

// =========================================================================
// Page 2: What to back up (Scrollable modern cards)
// =========================================================================

#[allow(clippy::too_many_arguments)]
fn render_page_what(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    b1: i32,
    area: Rect,
    layout: &mut LayoutInfo,
) {
    let sb_w = px(12.0, scale);
    let view = Rect::new(area.x, area.y, (area.w - sb_w).max(100), area.h);
    let scroll = state.what_scroll.max(0);

    let card_rx = pal.radius(10.0, scale);
    let pad_x = px(16.0, scale);
    let pad_y = px(13.0, scale);
    let card_gap = px(10.0, scale);
    let (_, _, h2_lh) = text.line_metrics(13.0, scale, FontRole::UiBold);
    let (_, _, body_lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let btn_h = px(28.0, scale);

    let (x, mut y, max_w) = draw_page_header(
        surf,
        text,
        state,
        pal,
        scale,
        b1,
        view,
        i18n::tr("What to back up"),
        Some(i18n::tr("Choose which folders, settings, and exclusions are included in each snapshot.")),
        area.y - scroll,
    );

    let everything = state.settings.everything;

    // Card 1: Back up entire Home folder toggle
    let tog_w = px(38.0, scale);
    let tog_h = px(20.0, scale);
    let all_sub = i18n::tr("Includes everything in your home folder (caches, trash, game libraries, and VM disks are skipped).");
    let all_sub_w = (max_w - pad_x * 2 - tog_w - px(16.0, scale)).max(80);
    let all_sub_lines = wrap_lines(text, all_sub, 11.5, scale, FontRole::UiRegular, all_sub_w);
    let all_h = pad_y
        + h2_lh
        + px(3.0, scale)
        + all_sub_lines.len() as i32 * (body_lh + px(2.0, scale))
        + pad_y;
    let all_r = Rect::new(x, y, max_w, all_h);
    if in_view(all_r.y, all_r.h, view) {
        let bd = if everything { pal.accent_border } else { pal.box_line };
        fill_rounded_rect_bordered(surf, all_r, card_rx, pal.box_bg, bd, b1);
        let mut ty = all_r.y + pad_y;
        draw_text_top(surf, text, i18n::tr("Back up entire Home folder"), all_r.x + pad_x, ty, 13.0, scale, FontRole::UiBold, pal.heading);
        ty += h2_lh + px(3.0, scale);
        for ln in &all_sub_lines {
            draw_text_top(surf, text, ln, all_r.x + pad_x, ty, 11.5, scale, FontRole::UiRegular, pal.text_dim);
            ty += body_lh + px(2.0, scale);
        }
        let tr = Rect::new(
            all_r.x + all_r.w - pad_x - tog_w,
            all_r.y + (all_r.h - tog_h) / 2,
            tog_w,
            tog_h,
        );
        draw_pill_switch(surf, pal, scale, tr, everything, true, state.hover_hit == Some(UiHit::ChkEverything));
        layout.hits.push(HitTarget {
            rect: clip_rect(all_r, view),
            hit: UiHit::ChkEverything,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }
    y += all_h + card_gap;

    // Card 2: Personal folders (MY_FILES) as rounded toggle cards
    let cols = if max_w >= px(520.0, scale) { 3 } else { 2 };
    let rows_cnt = (MY_FILES.len() as i32 + cols - 1) / cols;
    let tile_h = px(50.0, scale);
    let tile_gap = px(8.0, scale);
    let my_h = pad_y + h2_lh + px(10.0, scale) + rows_cnt * tile_h + (rows_cnt - 1) * tile_gap + pad_y;
    let my_r = Rect::new(x, y, max_w, my_h);
    if in_view(my_r.y, my_r.h, view) {
        fill_rounded_rect_bordered(surf, my_r, card_rx, pal.box_bg, pal.box_line, b1);
        let mut cy = my_r.y + pad_y;
        let pf_lbl = i18n::tr("Personal folders");
        draw_text_top(surf, text, pf_lbl, my_r.x + pad_x, cy, 13.0, scale, FontRole::UiBold, pal.heading);
        if everything {
            let tw = text.measure_width(pf_lbl, 13.0, scale, FontRole::UiBold);
            let badge_lbl = i18n::tr("Included via Entire Home");
            let bw = text.measure_width(badge_lbl, 10.5, scale, FontRole::UiBold) + px(14.0, scale);
            let bx = my_r.x + pad_x + tw + px(10.0, scale);
            if bx + bw <= my_r.x + my_r.w - pad_x {
                draw_pill_badge(
                    surf,
                    text,
                    pal,
                    scale,
                    b1,
                    bx,
                    cy - px(1.0, scale),
                    px(19.0, scale),
                    badge_lbl,
                    pal.accent,
                    pal.accent_bg,
                    pal.accent_border,
                );
            }
        }
        cy += h2_lh + px(10.0, scale);

        let inner_w = my_r.w - pad_x * 2;
        let cell_w = (inner_w - tile_gap * (cols - 1)) / cols;
        for (i, &folder) in MY_FILES.iter().enumerate() {
            let r_idx = (i as i32) / cols;
            let c_idx = (i as i32) % cols;
            let fx = my_r.x + pad_x + c_idx * (cell_w + tile_gap);
            let fy = cy + r_idx * (tile_h + tile_gap);
            let fr = Rect::new(fx, fy, cell_w, tile_h);
            let checked = everything || state.settings.my_files.iter().any(|f| f == folder);
            let enabled = !everything;
            let hov = enabled && state.hover_hit == Some(UiHit::ChkMyFile(i));

            let bg = if !enabled {
                pal.box_disabled_bg
            } else if hov {
                pal.card_elevated_hover
            } else {
                pal.card_elevated
            };
            let bd = if checked && enabled {
                pal.accent_border
            } else if hov {
                pal.button_border_hover
            } else {
                pal.box_line
            };
            if in_view(fr.y, fr.h, view) {
                fill_rounded_rect_bordered(surf, fr, pal.radius(7.0, scale), bg, bd, b1);
                let ic_sz = px(15.0, scale);
                let ic_x = fr.x + px(10.0, scale);
                let ic_y = fr.y + (fr.h - ic_sz) / 2;
                let ic_col = if !enabled {
                    pal.text_disabled
                } else if checked {
                    pal.accent
                } else {
                    pal.text_dim
                };
                draw_icon_folder(surf, ic_x, ic_y, ic_sz, ic_col, (scale * 1.4).max(1.2));

                let sw_w = px(32.0, scale);
                let sw_h = px(18.0, scale);
                let sw_r = Rect::new(fr.x + fr.w - px(10.0, scale) - sw_w, fr.y + (fr.h - sw_h) / 2, sw_w, sw_h);
                draw_pill_switch(surf, pal, scale, sw_r, checked, enabled, hov);

                let tx = ic_x + ic_sz + px(8.0, scale);
                let tw = (sw_r.x - tx - px(6.0, scale)).max(20);
                let hint = state.my_file_hints.get(i).map(String::as_str).unwrap_or("");
                let (_, _, t_lh) = text.line_metrics(12.0, scale, FontRole::UiBold);
                let (_, _, h_lh) = text.line_metrics(10.0, scale, FontRole::UiRegular);
                let ty = if hint.is_empty() {
                    fr.y + (fr.h - t_lh) / 2
                } else {
                    fr.y + (fr.h - t_lh - h_lh - px(1.0, scale)) / 2
                };
                let shown_f = text.elide_right(display_my_file_name(folder), tw, 12.0, scale, FontRole::UiBold);
                draw_text_top(
                    surf,
                    text,
                    &shown_f,
                    tx,
                    ty,
                    12.0,
                    scale,
                    FontRole::UiBold,
                    if enabled { pal.text } else { pal.text_disabled },
                );
                if !hint.is_empty() {
                    let shown_h = text.elide_right(hint, tw, 10.0, scale, FontRole::UiRegular);
                    draw_text_top(
                        surf,
                        text,
                        &shown_h,
                        tx,
                        ty + t_lh + px(1.0, scale),
                        10.0,
                        scale,
                        FontRole::UiRegular,
                        if enabled { pal.text_dim } else { pal.text_disabled },
                    );
                }

                layout.hits.push(HitTarget {
                    rect: clip_rect(fr, view),
                    hit: UiHit::ChkMyFile(i),
                    cursor: CursorKind::Pointer,
                    enabled,
                });
            }
        }
    }
    y += my_h + card_gap;

    // Card 3: Program & Desktop Settings
    let chk_h = px(24.0, scale);
    let extra_rows = SETTINGS_EXTRA.len().div_ceil(2) as i32;
    let set_title = i18n::tr("Program & desktop settings");
    let set_sub = i18n::tr("Includes ~/.config, app launchers, fonts, and sign-in dotfiles.");
    let set_sub_w = (max_w - pad_x * 2 - tog_w - px(16.0, scale)).max(80);
    let set_sub_lines = wrap_lines(text, set_sub, 11.5, scale, FontRole::UiRegular, set_sub_w);
    let set_hdr_h = h2_lh + px(3.0, scale) + set_sub_lines.len() as i32 * (body_lh + px(2.0, scale));
    let set_h = pad_y + set_hdr_h + px(12.0, scale) + extra_rows * (chk_h + px(6.0, scale)) + pad_y;
    let set_r = Rect::new(x, y, max_w, set_h);
    if in_view(set_r.y, set_r.h, view) {
        fill_rounded_rect_bordered(surf, set_r, card_rx, pal.box_bg, pal.box_line, b1);
        let sy = set_r.y + pad_y;
        let set_en = !everything;
        draw_text_top(
            surf,
            text,
            set_title,
            set_r.x + pad_x,
            sy,
            13.0,
            scale,
            FontRole::UiBold,
            if set_en { pal.heading } else { pal.text_disabled },
        );
        let mut ssy = sy + h2_lh + px(3.0, scale);
        for ln in &set_sub_lines {
            draw_text_top(
                surf,
                text,
                ln,
                set_r.x + pad_x,
                ssy,
                11.5,
                scale,
                FontRole::UiRegular,
                if set_en { pal.text_dim } else { pal.text_disabled },
            );
            ssy += body_lh + px(2.0, scale);
        }
        let set_sw_r = Rect::new(
            set_r.x + set_r.w - pad_x - tog_w,
            sy + (set_hdr_h - tog_h) / 2,
            tog_w,
            tog_h,
        );
        draw_pill_switch(
            surf,
            pal,
            scale,
            set_sw_r,
            everything || state.settings.settings,
            set_en,
            state.hover_hit == Some(UiHit::ChkSettings),
        );
        let master_hit_r = Rect::new(set_r.x + pad_x, sy, set_r.w - pad_x * 2, set_hdr_h);
        layout.hits.push(HitTarget {
            rect: clip_rect(master_hit_r, view),
            hit: UiHit::ChkSettings,
            cursor: CursorKind::Pointer,
            enabled: set_en,
        });

        let div_y = sy + set_hdr_h + px(7.0, scale);
        surf.fill_rect(set_r.x + pad_x, div_y, set_r.w - pad_x * 2, b1, pal.line);

        let ex_y = div_y + px(8.0, scale);
        let col2_w = (set_r.w - pad_x * 2 - px(12.0, scale)) / 2;
        let extra_en = state.settings.settings && !everything;
        for (i, &(k, _, title)) in SETTINGS_EXTRA.iter().enumerate() {
            let row = (i / 2) as i32;
            let col = (i % 2) as i32;
            let cx = set_r.x + pad_x + col * (col2_w + px(12.0, scale));
            let cy = ex_y + row * (chk_h + px(6.0, scale));
            let checked = state.settings.settings_extra.iter().any(|x| x == k);
            let rr = Rect::new(cx, cy, col2_w, chk_h);
            if in_view(rr.y, rr.h, view) {
                draw_checkbox(
                    surf,
                    text,
                    pal,
                    scale,
                    b1,
                    rr,
                    i18n::tr(title),
                    checked,
                    extra_en,
                    state.hover_hit == Some(UiHit::ChkSettingsExtra(i)),
                );
                layout.hits.push(HitTarget {
                    rect: clip_rect(rr, view),
                    hit: UiHit::ChkSettingsExtra(i),
                    cursor: CursorKind::Pointer,
                    enabled: extra_en,
                });
            }
        }
    }
    y += set_h + card_gap;

    // Card 4: Additional custom folders (modern rows with inline remove pills)
    let row_item_h = px(30.0, scale);
    let add_f_lbl = i18n::tr("+ Add folder...");
    let add_f_w = text.measure_width(add_f_lbl, 11.5, scale, FontRole::UiBold) + px(22.0, scale);
    let cust_empty_lines = if state.settings.custom.is_empty() {
        wrap_lines(
            text,
            i18n::tr("No additional folders added. Click \"+ Add folder...\" to include custom paths."),
            11.5,
            scale,
            FontRole::UiRegular,
            (max_w - pad_x * 2).max(80),
        )
    } else {
        Vec::new()
    };
    let cust_body_h = if state.settings.custom.is_empty() {
        (cust_empty_lines.len() as i32 * (body_lh + px(2.0, scale))).max(px(24.0, scale))
    } else {
        (state.settings.custom.len() as i32) * (row_item_h + px(6.0, scale)) - px(6.0, scale)
    };
    let cust_h = pad_y + btn_h + px(10.0, scale) + cust_body_h + pad_y;
    let cust_r = Rect::new(x, y, max_w, cust_h);
    if in_view(cust_r.y, cust_r.h, view) {
        fill_rounded_rect_bordered(surf, cust_r, card_rx, pal.box_bg, pal.box_line, b1);
        let mut cy = cust_r.y + pad_y;
        draw_text_vcenter(surf, text, i18n::tr("Additional folders"), cust_r.x + pad_x, cy, btn_h, 13.0, scale, FontRole::UiBold, pal.heading);
        let add_btn_r = Rect::new(cust_r.x + cust_r.w - pad_x - add_f_w, cy, add_f_w, btn_h);
        draw_button_sized(
            surf,
            text,
            pal,
            scale,
            b1,
            add_btn_r,
            add_f_lbl,
            11.5,
            false,
            true,
            state.hover_hit == Some(UiHit::BtnAddFolder),
            state.pressed_hit == Some(UiHit::BtnAddFolder),
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(add_btn_r, view),
            hit: UiHit::BtnAddFolder,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        cy += btn_h + px(10.0, scale);

        if state.settings.custom.is_empty() {
            for ln in &cust_empty_lines {
                draw_text_top(
                    surf,
                    text,
                    ln,
                    cust_r.x + pad_x,
                    cy,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                cy += body_lh + px(2.0, scale);
            }
        } else {
            let rm_w = px(26.0, scale);
            for (idx, path) in state.settings.custom.iter().enumerate() {
                let rr = Rect::new(cust_r.x + pad_x, cy, cust_r.w - pad_x * 2, row_item_h);
                if in_view(rr.y, rr.h, view) {
                    fill_rounded_rect_bordered(surf, rr, pal.radius(6.0, scale), pal.card_elevated, pal.box_line, b1);
                    let ic_sz = px(13.0, scale);
                    draw_icon_folder(surf, rr.x + px(10.0, scale), rr.y + (rr.h - ic_sz) / 2, ic_sz, pal.accent, (scale * 1.3).max(1.2));
                    let tx = rr.x + px(10.0, scale) + ic_sz + px(8.0, scale);
                    let rm_r = Rect::new(rr.x + rr.w - rm_w - px(4.0, scale), rr.y + px(3.0, scale), rm_w, rr.h - px(6.0, scale));
                    let avail = (rm_r.x - tx - px(8.0, scale)).max(20);
                    let shown = text.elide_right(path, avail, 11.5, scale, FontRole::UiRegular);
                    draw_text_vcenter(surf, text, &shown, tx, rr.y, rr.h, 11.5, scale, FontRole::UiRegular, pal.text);

                    let hov_rm = state.hover_hit == Some(UiHit::RemoveCustomAt(idx));
                    if hov_rm {
                        fill_rounded_rect(surf, rm_r, pal.radius(5.0, scale), pal.danger_bg);
                    }
                    surf.draw_x_mark(
                        rm_r.x,
                        rm_r.y,
                        rm_r.w,
                        rm_r.h,
                        px(7.0, scale),
                        (b1 * 2).min(px(2.0, scale)).max(1),
                        if hov_rm { pal.warn } else { pal.text_dim },
                    );
                    layout.hits.push(HitTarget {
                        rect: clip_rect(rm_r, view),
                        hit: UiHit::RemoveCustomAt(idx),
                        cursor: CursorKind::Pointer,
                        enabled: true,
                    });
                }
                cy += row_item_h + px(6.0, scale);
            }
        }
    }
    y += cust_h + card_gap;

    // Card 5: Exclusions (input + wrapped chips with inline remove)
    let hint = i18n::tr("Skip matching names or paths, e.g. *.iso or Downloads/old/ (leading / is from home).");
    let hint_lines = wrap_lines(text, hint, 11.5, scale, FontRole::UiRegular, max_w - pad_x * 2);
    // Pre-calculate exclusion chip rows
    let chip_h = px(24.0, scale);
    let chip_gap = px(6.0, scale);
    let chip_rm_w = px(18.0, scale);
    let inner_ex_w = (max_w - pad_x * 2).max(80);
    let mut chip_positions: Vec<(usize, i32, i32, i32)> = Vec::new();
    let mut cx_rel = 0;
    let mut cy_rel = 0;
    for (idx, pat) in state.settings.excludes.iter().enumerate() {
        let tw = text.measure_width(pat, 11.5, scale, FontRole::UiRegular);
        let cw = (tw + px(14.0, scale) + chip_rm_w).min(inner_ex_w);
        if cx_rel > 0 && cx_rel + cw > inner_ex_w {
            cx_rel = 0;
            cy_rel += chip_h + chip_gap;
        }
        chip_positions.push((idx, cx_rel, cy_rel, cw));
        cx_rel += cw + chip_gap;
    }
    let chips_block_h = if state.settings.excludes.is_empty() {
        px(20.0, scale)
    } else {
        cy_rel + chip_h
    };
    let ex_h = pad_y
        + h2_lh
        + px(4.0, scale)
        + hint_lines.len() as i32 * (body_lh + px(2.0, scale))
        + px(8.0, scale)
        + btn_h
        + px(10.0, scale)
        + chips_block_h
        + pad_y;
    let ex_r = Rect::new(x, y, max_w, ex_h);
    if in_view(ex_r.y, ex_r.h, view) {
        fill_rounded_rect_bordered(surf, ex_r, card_rx, pal.box_bg, pal.box_line, b1);
        let mut ey = ex_r.y + pad_y;
        let ex_x = ex_r.x + pad_x;
        draw_text_top(surf, text, i18n::tr("Exclusions"), ex_x, ey, 13.0, scale, FontRole::UiBold, pal.heading);
        ey += h2_lh + px(4.0, scale);
        for ln in &hint_lines {
            draw_text_top(surf, text, ln, ex_x, ey, 11.5, scale, FontRole::UiRegular, pal.text_dim);
            ey += body_lh + px(2.0, scale);
        }
        ey += px(8.0, scale);

        let add_lbl = i18n::tr("Add");
        let add_e_w = (text.measure_width(add_lbl, 11.5, scale, FontRole::UiBold) + px(22.0, scale))
            .max(px(72.0, scale));
        let edit_w = (inner_ex_w - add_e_w - px(8.0, scale)).max(80);
        let edit_r = Rect::new(ex_x, ey, edit_w, btn_h);
        let add_e_r = Rect::new(edit_r.x + edit_r.w + px(8.0, scale), ey, add_e_w, btn_h);
        draw_text_input_placeholder(
            surf,
            text,
            pal,
            scale,
            b1,
            edit_r,
            &state.exclude_input,
            i18n::tr("Add pattern (e.g. *.iso, build/)..."),
            false,
            state.exclude_input_focused,
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(edit_r, view),
            hit: UiHit::ExcludeInput,
            cursor: CursorKind::Text,
            enabled: true,
        });
        draw_button_sized(
            surf,
            text,
            pal,
            scale,
            b1,
            add_e_r,
            add_lbl,
            11.5,
            true,
            true,
            state.hover_hit == Some(UiHit::BtnAddExclude),
            state.pressed_hit == Some(UiHit::BtnAddExclude),
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(add_e_r, view),
            hit: UiHit::BtnAddExclude,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        ey += btn_h + px(10.0, scale);

        if state.settings.excludes.is_empty() {
            draw_text_top(surf, text, i18n::tr("No custom exclusions configured."), ex_x, ey, 11.5, scale, FontRole::UiRegular, pal.text_dim);
        } else {
            for (idx, rx_off, ry_off, cw) in chip_positions {
                let cr = Rect::new(ex_x + rx_off, ey + ry_off, cw, chip_h);
                if in_view(cr.y, cr.h, view) {
                    fill_rounded_rect_bordered(surf, cr, pal.radius(6.0, scale), pal.chip_bg, pal.chip_border, b1);
                    let pat = &state.settings.excludes[idx];
                    let shown = text.elide_right(pat, (cr.w - chip_rm_w - px(10.0, scale)).max(16), 11.5, scale, FontRole::UiRegular);
                    draw_text_vcenter(surf, text, &shown, cr.x + px(8.0, scale), cr.y, cr.h, 11.5, scale, FontRole::UiRegular, pal.text);

                    let rm_r = Rect::new(cr.x + cr.w - chip_rm_w - px(2.0, scale), cr.y + px(2.0, scale), chip_rm_w, cr.h - px(4.0, scale));
                    let hov = state.hover_hit == Some(UiHit::RemoveExcludeAt(idx));
                    if hov {
                        fill_rounded_rect(surf, rm_r, pal.radius(4.0, scale), pal.danger_bg);
                    }
                    surf.draw_x_mark(
                        rm_r.x,
                        rm_r.y,
                        rm_r.w,
                        rm_r.h,
                        px(5.0, scale),
                        b1.max(1),
                        if hov { pal.warn } else { pal.text_dim },
                    );
                    layout.hits.push(HitTarget {
                        rect: clip_rect(rm_r, view),
                        hit: UiHit::RemoveExcludeAt(idx),
                        cursor: CursorKind::Pointer,
                        enabled: true,
                    });
                }
            }
        }
    }
    y += ex_h + card_gap;

    // Card 6: Size Estimate Bar
    let est_lbl = if state.estimating {
        i18n::tr("Estimating...")
    } else {
        i18n::tr("Estimate backup size")
    };
    let est_w = (text.measure_width(est_lbl, 11.5, scale, FontRole::UiRegular) + px(24.0, scale))
        .max(px(152.0, scale));
    let est_txt_w = (max_w - pad_x * 2 - est_w - px(12.0, scale)).max(80);
    let est_lines = if state.estimate_text.is_empty() {
        wrap_lines(
            text,
            i18n::tr("Calculate how many files and bytes the next backup will copy."),
            11.5,
            scale,
            FontRole::UiRegular,
            est_txt_w,
        )
    } else {
        wrap_lines(text, &state.estimate_text, 11.5, scale, FontRole::UiRegular, est_txt_w)
    };
    let est_text_h = est_lines.len() as i32 * (body_lh + px(2.0, scale));
    let est_card_h = pad_y + btn_h.max(est_text_h) + pad_y;
    let est_card_r = Rect::new(x, y, max_w, est_card_h);
    if in_view(est_card_r.y, est_card_r.h, view) {
        fill_rounded_rect_bordered(surf, est_card_r, card_rx, pal.box_bg, pal.box_line, b1);
        let est_r = Rect::new(
            est_card_r.x + pad_x,
            est_card_r.y + (est_card_r.h - btn_h) / 2,
            est_w,
            btn_h,
        );
        let est_en = !state.estimating;
        draw_button_sized(
            surf,
            text,
            pal,
            scale,
            b1,
            est_r,
            est_lbl,
            11.5,
            false,
            est_en,
            state.hover_hit == Some(UiHit::BtnEstimate),
            state.pressed_hit == Some(UiHit::BtnEstimate),
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(est_r, view),
            hit: UiHit::BtnEstimate,
            cursor: CursorKind::Pointer,
            enabled: est_en,
        });

        let mut ety = est_card_r.y + (est_card_r.h - est_text_h) / 2;
        let etx = est_r.x + est_r.w + px(12.0, scale);
        let no_room_tr = i18n::tr(" NOT ENOUGH ROOM.").trim();
        let col = if state.estimate_text.contains("NOT ENOUGH ROOM")
            || (!no_room_tr.is_empty() && state.estimate_text.contains(no_room_tr))
        {
            pal.warn
        } else if state.estimate_text.is_empty() {
            pal.text_dim
        } else {
            pal.text
        };
        for ln in &est_lines {
            draw_text_top(surf, text, ln, etx, ety, 11.5, scale, FontRole::UiRegular, col);
            ety += body_lh + px(2.0, scale);
        }
    }
    y += est_card_h + px(18.0, scale);

    let total_content_h = y - (area.y - scroll);
    state.what_max_scroll = (total_content_h - area.h).max(0);
    if state.what_scroll > state.what_max_scroll {
        state.what_scroll = state.what_max_scroll;
    }

    if state.what_max_scroll > 0 {
        let sb_rect = Rect::new(area.x + area.w - sb_w, area.y, sb_w, area.h);
        let active = state.hover_hit == Some(UiHit::PageScrollbarTrack)
            || matches!(state.sb_drag, Some((UiHit::PageScrollbarTrack, _)));
        if let Some(sb) = draw_vscrollbar(
            surf,
            pal,
            scale,
            sb_rect,
            state.what_scroll,
            state.what_max_scroll,
            area.h,
            active,
        ) {
            layout.active_sb = Some((UiHit::PageScrollbarTrack, sb));
            layout.hits.push(HitTarget {
                rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                hit: UiHit::PageScrollbarTrack,
                cursor: CursorKind::Arrow,
                enabled: true,
            });
        }
    }
}

// =========================================================================
// Page 3: Schedule (Master toggle + segmented pills + clean timing cards)
// =========================================================================

#[allow(clippy::too_many_arguments)]
fn render_page_schedule(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    b1: i32,
    area: Rect,
    layout: &mut LayoutInfo,
) {
    let sb_w = px(12.0, scale);
    let view = if state.sched_max_scroll > 0 {
        Rect::new(area.x, area.y, (area.w - sb_w).max(100), area.h)
    } else {
        area
    };
    let scroll = state.sched_scroll.max(0);

    let (x, mut y, max_w) = draw_page_header(
        surf,
        text,
        state,
        pal,
        scale,
        b1,
        view,
        i18n::tr("Schedule"),
        Some(i18n::tr("Run backups automatically on a user timer. Scheduled backups wait while Game Mode or power saving is on, or while the backup drive is away.")),
        area.y - scroll,
    );

    let card_rx = pal.radius(10.0, scale);
    let pad_x = px(16.0, scale);
    let pad_y = px(14.0, scale);
    let card_gap = px(10.0, scale);
    let (_, _, h2_lh) = text.line_metrics(13.0, scale, FontRole::UiBold);
    let (_, _, body_lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let sched_on = state.draft_schedule != "off";

    // Card 1: Master Toggle + Segmented Frequency Pills
    let tog_w = px(42.0, scale);
    let tog_h = px(22.0, scale);
    let seg_h = px(32.0, scale);
    let status_sub = if sched_on {
        i18n::tr("Enabled — backups run automatically in the background.")
    } else {
        i18n::tr("Disabled — backups only run when you click Back up now.")
    };
    let status_sub_lines = wrap_lines(
        text,
        status_sub,
        11.5,
        scale,
        FontRole::UiRegular,
        (max_w - pad_x * 2 - tog_w - px(12.0, scale)).max(80),
    );
    let master_hdr_h = h2_lh + px(3.0, scale) + status_sub_lines.len() as i32 * (body_lh + px(2.0, scale));
    let c1_h = pad_y + master_hdr_h + px(14.0, scale) + body_lh + px(6.0, scale) + seg_h + pad_y;
    let c1_r = Rect::new(x, y, max_w, c1_h);
    if in_view(c1_r.y, c1_r.h, view) {
        let bd = if sched_on { pal.accent_border } else { pal.box_line };
        fill_rounded_rect_bordered(surf, c1_r, card_rx, pal.box_bg, bd, b1);

        let mut cy = c1_r.y + pad_y;
        let cx = c1_r.x + pad_x;
        draw_text_top(surf, text, i18n::tr("Automatic backups"), cx, cy, 13.5, scale, FontRole::UiBold, pal.heading);
        let mut sy_sub = cy + h2_lh + px(3.0, scale);
        for ln in &status_sub_lines {
            draw_text_top(surf, text, ln, cx, sy_sub, 11.5, scale, FontRole::UiRegular, pal.text_dim);
            sy_sub += body_lh + px(2.0, scale);
        }

        let tr = Rect::new(
            c1_r.x + c1_r.w - pad_x - tog_w,
            cy + (master_hdr_h - tog_h) / 2,
            tog_w,
            tog_h,
        );
        draw_pill_switch(surf, pal, scale, tr, sched_on, true, state.hover_hit == Some(UiHit::SchedMasterToggle));
        layout.hits.push(HitTarget {
            rect: clip_rect(Rect::new(cx, cy, c1_r.w - pad_x * 2, master_hdr_h), view),
            hit: UiHit::SchedMasterToggle,
            cursor: CursorKind::Pointer,
            enabled: true,
        });

        cy += master_hdr_h + px(10.0, scale);
        surf.fill_rect(cx, cy, c1_r.w - pad_x * 2, b1, pal.line);
        cy += px(8.0, scale);

        draw_text_top(surf, text, i18n::tr("Frequency"), cx, cy, 11.5, scale, FontRole::UiBold, pal.text_dim);
        cy += body_lh + px(5.0, scale);

        // Segmented Frequency Pills: Hourly | Daily | Weekly
        let seg_track_r = Rect::new(cx, cy, c1_r.w - pad_x * 2, seg_h);
        fill_rounded_rect_bordered(surf, seg_track_r, pal.radius(7.0, scale), pal.seg_track, pal.box_line, b1);

        let freqs = [
            (1usize, "hourly", i18n::tr("Every hour")),
            (2usize, "daily", i18n::tr("Daily")),
            (3usize, "weekly", i18n::tr("Weekly")),
        ];
        let inset = px(3.0, scale);
        let seg_inner_w = seg_track_r.w - inset * 2;
        let seg_w = seg_inner_w / 3;
        for (i, &(radio_idx, key, label)) in freqs.iter().enumerate() {
            let sx = seg_track_r.x + inset + (i as i32) * seg_w;
            let sw = if i == 2 {
                seg_track_r.x + seg_track_r.w - inset - sx
            } else {
                seg_w
            };
            let sr = Rect::new(sx, seg_track_r.y + inset, sw, seg_track_r.h - inset * 2);
            let is_sel = state.draft_schedule == key;
            let is_hov = state.hover_hit == Some(UiHit::RadioSched(radio_idx));
            if is_sel {
                fill_rounded_rect_bordered(surf, sr, pal.radius(5.0, scale), pal.seg_active, pal.accent_border, b1);
            } else if is_hov {
                fill_rounded_rect(surf, sr, pal.radius(5.0, scale), pal.nav_hover);
            }
            let role = if is_sel { FontRole::UiBold } else { FontRole::UiRegular };
            let fg = if is_sel {
                pal.accent
            } else if sched_on {
                pal.text
            } else {
                pal.text_dim
            };
            let shown_seg = text.elide_right(label, (sr.w - px(8.0, scale)).max(16), 12.0, scale, role);
            let tw = text.measure_width(&shown_seg, 12.0, scale, role);
            draw_text_vcenter(surf, text, &shown_seg, sr.x + (sr.w - tw) / 2, sr.y, sr.h, 12.0, scale, role, fg);
            layout.hits.push(HitTarget {
                rect: clip_rect(sr, view),
                hit: UiHit::RadioSched(radio_idx),
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }
    y += c1_h + card_gap;

    // Card 2: Timing & Smart Conditions
    let row_h = px(44.0, scale);
    let c2_h = pad_y + row_h * 4 + pad_y;
    let c2_r = Rect::new(x, y, max_w, c2_h);
    if in_view(c2_r.y, c2_r.h, view) {
        fill_rounded_rect_bordered(surf, c2_r, card_rx, pal.box_bg, pal.box_line, b1);
        let cx = c2_r.x + pad_x;
        let inner_w = c2_r.w - pad_x * 2;
        let wait_unit = if i18n::current_locale() == "en" {
            "minutes".to_string()
        } else {
            i18n::tr("Minutes").to_lowercase()
        };
        let wait_sample = format!("1440 {wait_unit}");
        let max_day_w = DAY_NAMES
            .iter()
            .map(|&d| text.measure_width(i18n::tr(d), 11.5, scale, FontRole::UiRegular))
            .max()
            .unwrap_or(0)
            + px(36.0, scale);
        let max_wait_w = text.measure_width(&wait_sample, 12.0, scale, FontRole::UiRegular) + px(40.0, scale);
        let ctrl_w = px(148.0, scale)
            .max(max_day_w)
            .max(max_wait_w)
            .min((inner_w / 2).max(px(148.0, scale)));
        let spin_h = px(28.0, scale);
        let mut ry = c2_r.y + pad_y;

        // Row 1: Run time
        let time_en = sched_on;
        let time_sub = if state.draft_schedule == "hourly" {
            i18n::tr("Minute of each hour (24-hour clock)")
        } else {
            i18n::tr("Preferred start time (24-hour clock)")
        };
        draw_setting_row_labels(surf, text, pal, scale, cx, ry, row_h, inner_w - ctrl_w - px(12.0, scale), i18n::tr("Run time"), time_sub, time_en);
        let time_rect = Rect::new(cx + inner_w - ctrl_w, ry + (row_h - spin_h) / 2, ctrl_w, spin_h);
        let (up_r, dn_r) = draw_spinbox(
            surf,
            text,
            pal,
            scale,
            b1,
            time_rect,
            &state.draft_time_str(),
            time_en,
            state.focused_spin == Some(UiHit::SchedTimeField),
            state.hover_hit == Some(UiHit::SchedTimeUp),
            state.hover_hit == Some(UiHit::SchedTimeDown),
            state.pressed_hit == Some(UiHit::SchedTimeUp),
            state.pressed_hit == Some(UiHit::SchedTimeDown),
        );
        layout.hits.push(HitTarget { rect: clip_rect(time_rect, view), hit: UiHit::SchedTimeField, cursor: CursorKind::Arrow, enabled: time_en });
        layout.hits.push(HitTarget { rect: clip_rect(up_r, view), hit: UiHit::SchedTimeUp, cursor: CursorKind::Pointer, enabled: time_en });
        layout.hits.push(HitTarget { rect: clip_rect(dn_r, view), hit: UiHit::SchedTimeDown, cursor: CursorKind::Pointer, enabled: time_en });
        ry += row_h;
        surf.fill_rect(cx, ry, inner_w, b1, pal.line);

        // Row 2: Day of week
        let day_en = state.draft_schedule == "weekly";
        draw_setting_row_labels(surf, text, pal, scale, cx, ry, row_h, inner_w - ctrl_w - px(12.0, scale), i18n::tr("Day of week"), i18n::tr("Used when schedule is set to Weekly"), day_en);
        let day_idx = DAYS.iter().position(|&d| d == state.draft_day.as_str()).unwrap_or(0);
        let day_rect = Rect::new(cx + inner_w - ctrl_w, ry + (row_h - spin_h) / 2, ctrl_w, spin_h);
        draw_combobox(surf, text, pal, scale, b1, day_rect, i18n::tr(DAY_NAMES[day_idx]), day_en, state.hover_hit == Some(UiHit::SchedDayCombo));
        layout.sched_day_rect = Some(day_rect);
        layout.hits.push(HitTarget { rect: clip_rect(day_rect, view), hit: UiHit::SchedDayCombo, cursor: CursorKind::Pointer, enabled: day_en });
        ry += row_h;
        surf.fill_rect(cx, ry, inner_w, b1, pal.line);

        // Row 3: Wait up to
        draw_setting_row_labels(
            surf,
            text,
            pal,
            scale,
            cx,
            ry,
            row_h,
            inner_w - ctrl_w - px(12.0, scale),
            i18n::tr("Wait up to"),
            i18n::tr("Wait for backup drive, Game Mode, or power saving"),
            true,
        );
        let wait_rect = Rect::new(cx + inner_w - ctrl_w, ry + (row_h - spin_h) / 2, ctrl_w, spin_h);
        let wait_txt = format!("{} {wait_unit}", state.draft_wait_minutes);
        let (wup_r, wdn_r) = draw_spinbox(
            surf,
            text,
            pal,
            scale,
            b1,
            wait_rect,
            &wait_txt,
            true,
            state.focused_spin == Some(UiHit::SchedWaitField),
            state.hover_hit == Some(UiHit::SchedWaitUp),
            state.hover_hit == Some(UiHit::SchedWaitDown),
            state.pressed_hit == Some(UiHit::SchedWaitUp),
            state.pressed_hit == Some(UiHit::SchedWaitDown),
        );
        layout.hits.push(HitTarget { rect: clip_rect(wait_rect, view), hit: UiHit::SchedWaitField, cursor: CursorKind::Arrow, enabled: true });
        layout.hits.push(HitTarget { rect: clip_rect(wup_r, view), hit: UiHit::SchedWaitUp, cursor: CursorKind::Pointer, enabled: true });
        layout.hits.push(HitTarget { rect: clip_rect(wdn_r, view), hit: UiHit::SchedWaitDown, cursor: CursorKind::Pointer, enabled: true });
        ry += row_h;
        surf.fill_rect(cx, ry, inner_w, b1, pal.line);

        // Row 4: Notifications toggle
        draw_setting_row_labels(
            surf,
            text,
            pal,
            scale,
            cx,
            ry,
            row_h,
            inner_w - tog_w - px(12.0, scale),
            i18n::tr("Backup notifications"),
            i18n::tr("Show a notification when a backup finishes or fails"),
            true,
        );
        let n_sw_r = Rect::new(cx + inner_w - tog_w, ry + (row_h - tog_h) / 2, tog_w, tog_h);
        draw_pill_switch(surf, pal, scale, n_sw_r, state.draft_notify, true, state.hover_hit == Some(UiHit::ChkNotify));
        layout.hits.push(HitTarget {
            rect: clip_rect(Rect::new(cx, ry, inner_w, row_h), view),
            hit: UiHit::ChkNotify,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }
    y += c2_h + card_gap;

    // Card 3: Human-readable Summary & Save Bar
    let mut preview_s = state.settings.clone();
    preview_s.schedule = state.draft_schedule.clone();
    preview_s.schedule_time = state.draft_time_str();
    preview_s.schedule_day = state.draft_day.clone();
    preview_s.wait_minutes = state.draft_wait_minutes;
    preview_s.notify = state.draft_notify;

    let dirty = preview_s.schedule != state.settings.schedule
        || preview_s.schedule_time != state.settings.schedule_time
        || preview_s.schedule_day != state.settings.schedule_day
        || preview_s.wait_minutes != state.settings.wait_minutes
        || preview_s.notify != state.settings.notify;

    let save_lbl = i18n::tr("Save schedule");
    let save_w = (text.measure_width(save_lbl, 12.0, scale, FontRole::UiBold) + px(28.0, scale))
        .max(px(128.0, scale));
    let save_h = px(32.0, scale);
    let sum_txt_w = (max_w - pad_x * 2 - save_w - px(16.0, scale)).max(120);
    let summary_main = schedule::describe_display(&preview_s);
    let summary_next = schedule::next_run(&preview_s, None)
        .map(|nxt| {
            if i18n::current_locale() == "en" {
                format!("Next scheduled run: {}", fmt_datetime(nxt))
            } else {
                format!("{}: {}", i18n::t(MsgKey::Next), fmt_datetime(nxt))
            }
        })
        .unwrap_or_else(|| i18n::tr("Timer inactive while automatic backups are off.").to_string());
    let main_lines = wrap_lines(text, &summary_main, 12.5, scale, FontRole::UiBold, sum_txt_w);
    let next_lines = wrap_lines(text, &summary_next, 11.5, scale, FontRole::UiRegular, sum_txt_w);
    let txt_h = main_lines.len() as i32 * (h2_lh + px(2.0, scale))
        + px(2.0, scale)
        + next_lines.len() as i32 * (body_lh + px(2.0, scale))
        + if dirty { px(24.0, scale) } else { 0 };
    let c3_h = pad_y + txt_h.max(save_h) + pad_y;
    let c3_r = Rect::new(x, y, max_w, c3_h);
    if in_view(c3_r.y, c3_r.h, view) {
        fill_rounded_rect_bordered(
            surf,
            c3_r,
            card_rx,
            pal.box_bg,
            if dirty { pal.amber_border } else { pal.box_line },
            b1,
        );
        let mut sy = c3_r.y + (c3_r.h - txt_h) / 2;
        let sx = c3_r.x + pad_x;
        for ln in &main_lines {
            draw_text_top(surf, text, ln, sx, sy, 12.5, scale, FontRole::UiBold, pal.heading);
            sy += h2_lh + px(2.0, scale);
        }
        sy += px(2.0, scale);
        for ln in &next_lines {
            draw_text_top(surf, text, ln, sx, sy, 11.5, scale, FontRole::UiRegular, pal.text_dim);
            sy += body_lh + px(2.0, scale);
        }
        if dirty {
            sy += px(4.0, scale);
            draw_pill_badge(
                surf,
                text,
                pal,
                scale,
                b1,
                sx,
                sy,
                px(19.0, scale),
                i18n::tr("Unsaved changes"),
                pal.amber,
                pal.amber_bg,
                pal.amber_border,
            );
        }

        let btn_r = Rect::new(
            c3_r.x + c3_r.w - pad_x - save_w,
            c3_r.y + (c3_r.h - save_h) / 2,
            save_w,
            save_h,
        );
        let can_save = state.can_mutate();
        draw_button(
            surf,
            text,
            pal,
            scale,
            b1,
            btn_r,
            save_lbl,
            true,
            can_save,
            state.hover_hit == Some(UiHit::BtnSaveSchedule),
            state.pressed_hit == Some(UiHit::BtnSaveSchedule),
        );
        layout.hits.push(HitTarget {
            rect: clip_rect(btn_r, view),
            hit: UiHit::BtnSaveSchedule,
            cursor: CursorKind::Pointer,
            enabled: can_save,
        });
    }
    y += c3_h + px(16.0, scale);

    let total_content_h = y - (area.y - scroll);
    state.sched_max_scroll = (total_content_h - area.h).max(0);
    if state.sched_scroll > state.sched_max_scroll {
        state.sched_scroll = state.sched_max_scroll;
    }
    if state.sched_max_scroll > 0 {
        let sb_rect = Rect::new(area.x + area.w - sb_w, area.y, sb_w, area.h);
        let active = state.hover_hit == Some(UiHit::SchedScrollbarTrack)
            || matches!(state.sb_drag, Some((UiHit::SchedScrollbarTrack, _)));
        if let Some(sb) = draw_vscrollbar(
            surf,
            pal,
            scale,
            sb_rect,
            state.sched_scroll,
            state.sched_max_scroll,
            area.h,
            active,
        ) {
            layout.active_sb = Some((UiHit::SchedScrollbarTrack, sb));
            layout.hits.push(HitTarget {
                rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                hit: UiHit::SchedScrollbarTrack,
                cursor: CursorKind::Arrow,
                enabled: true,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_setting_row_labels(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    x: i32,
    y: i32,
    row_h: i32,
    max_w: i32,
    title: &str,
    sub: &str,
    enabled: bool,
) {
    let (_, _, t_lh) = text.line_metrics(12.5, scale, FontRole::UiBold);
    let (_, _, s_lh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
    let blk_h = t_lh + px(2.0, scale) + s_lh;
    let ty = y + (row_h - blk_h) / 2;
    let max_w = max_w.max(40);
    let s1 = text.elide_right(title, max_w, 12.5, scale, FontRole::UiBold);
    let s2 = text.elide_right(sub, max_w, 11.0, scale, FontRole::UiRegular);
    draw_text_top(
        surf,
        text,
        &s1,
        x,
        ty,
        12.5,
        scale,
        FontRole::UiBold,
        if enabled { pal.text } else { pal.text_disabled },
    );
    draw_text_top(
        surf,
        text,
        &s2,
        x,
        ty + t_lh + px(2.0, scale),
        11.0,
        scale,
        FontRole::UiRegular,
        if enabled { pal.text_dim } else { pal.text_disabled },
    );
}

// =========================================================================
// Page 4: Restore files (Timeline cards + Search + Breadcrumb + Preview)
// =========================================================================

#[allow(clippy::too_many_arguments)]
fn render_page_restore(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    b1: i32,
    area: Rect,
    layout: &mut LayoutInfo,
) {
    let (x, mut y, max_w) = draw_page_header(
        surf,
        text,
        state,
        pal,
        scale,
        b1,
        area,
        i18n::tr("Restore files"),
        None,
        area.y,
    );
    let (_, _, body_lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let card_rx = pal.radius(10.0, scale);
    let m_bot = px(14.0, scale);

    // Top search / filter + selection badge bar
    let bar_h = px(30.0, scale);
    let sel_cnt = state.tree_selected.len();
    let sel_badge = if sel_cnt == 0 {
        i18n::tr("All files in snapshot").to_string()
    } else {
        localized_count_items(sel_cnt)
    };
    let sel_bw = text.measure_width(&sel_badge, 11.0, scale, FontRole::UiBold) + px(18.0, scale);
    let search_w = (max_w - sel_bw - px(10.0, scale)).max(px(160.0, scale));
    let search_r = Rect::new(x, y, search_w, bar_h);
    draw_search_input(
        surf,
        text,
        pal,
        scale,
        b1,
        search_r,
        &state.restore_filter,
        i18n::tr("Filter files or folders in this snapshot..."),
        state.restore_filter_focused,
        state.hover_hit == Some(UiHit::RestoreSearchClear),
        |clr_r| {
            layout.hits.push(HitTarget {
                rect: clr_r,
                hit: UiHit::RestoreSearchClear,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        },
    );
    layout.hits.push(HitTarget {
        rect: Rect::new(
            search_r.x,
            search_r.y,
            if state.restore_filter.is_empty() {
                search_r.w
            } else {
                (search_r.w - px(24.0, scale)).max(20)
            },
            search_r.h,
        ),
        hit: UiHit::RestoreSearchInput,
        cursor: CursorKind::Text,
        enabled: true,
    });

    let sb_h = px(22.0, scale);
    let (s_fg, s_bg, s_bd) = if sel_cnt > 0 {
        (pal.accent, pal.accent_bg, pal.accent_border)
    } else {
        (pal.text_dim, pal.chip_bg, pal.chip_border)
    };
    draw_pill_badge(
        surf,
        text,
        pal,
        scale,
        b1,
        x + max_w - sel_bw,
        y + (bar_h - sb_h) / 2,
        sb_h,
        &sel_badge,
        s_fg,
        s_bg,
        s_bd,
    );
    y += bar_h + px(10.0, scale);

    // Reserve bottom restore action card
    let btn_h = px(30.0, scale);
    let combo_h = px(26.0, scale);
    let bot_pad = px(12.0, scale);
    let bot_card_h = bot_pad + combo_h + px(9.0, scale) + btn_h + px(7.0, scale) + body_lh + bot_pad;
    let split_h = (area.y + area.h - y - bot_card_h - px(10.0, scale) - m_bot).max(px(160.0, scale));

    let sp_gap = px(8.0, scale);
    let left_w = ((max_w as f32) * 0.27).round().max(px(160.0, scale) as f32) as i32;
    let right_w = ((max_w as f32) * 0.26).round().max(px(140.0, scale) as f32) as i32;
    let mid_w = (max_w - left_w - right_w - sp_gap * 2).max(px(150.0, scale));

    let left_rect = Rect::new(x, y, left_w, split_h);
    let mid_rect = Rect::new(left_rect.x + left_rect.w + sp_gap, y, mid_w, split_h);
    let right_rect = Rect::new(
        mid_rect.x + mid_rect.w + sp_gap,
        y,
        (max_w - left_w - mid_w - sp_gap * 2).max(px(100.0, scale)),
        split_h,
    );

    layout.ver_list_rect = Some(left_rect);
    layout.tree_rect = Some(mid_rect);
    layout.preview_rect = Some(right_rect);

    let pane_hdr_h = px(28.0, scale);

    // 1. Left Pane: Snapshot Timeline Cards
    fill_rounded_rect_bordered(surf, left_rect, card_rx, pal.box_bg, pal.box_line, b1);
    let left_body = Rect::new(
        left_rect.x + b1,
        left_rect.y + pane_hdr_h,
        left_rect.w - b1 * 2,
        (left_rect.h - pane_hdr_h - b1).max(1),
    );
    let snap_card_h = px(44.0, scale);
    let snap_gap = px(4.0, scale);
    let snap_pad = px(6.0, scale);
    let total_snap_h = if state.versions.is_empty() {
        0
    } else {
        snap_pad * 2 + (state.versions.len() as i32) * (snap_card_h + snap_gap) - snap_gap
    };
    let max_vl_scroll = (total_snap_h - left_body.h).max(0);
    state.ver_list_scroll = state.ver_list_scroll.clamp(0, max_vl_scroll);

    if state.versions.is_empty() {
        let empty_msg = if state.versions_ready {
            i18n::tr("No snapshots found")
        } else {
            i18n::tr("Loading snapshots...")
        };
        let ew = text.measure_width(empty_msg, 11.5, scale, FontRole::UiRegular);
        draw_text_vcenter(
            surf,
            text,
            empty_msg,
            left_body.x + ((left_body.w - ew) / 2).max(px(8.0, scale)),
            left_body.y,
            left_body.h.min(px(80.0, scale)),
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    } else {
        let mut ly = left_body.y + snap_pad - state.ver_list_scroll;
        for (idx, sn) in state.versions.iter().enumerate() {
            let rr = Rect::new(left_body.x + snap_pad, ly, (left_body.w - snap_pad * 2).max(20), snap_card_h);
            if rr.y >= left_body.y && rr.y + rr.h <= left_body.y + left_body.h {
                let is_sel = state.selected_version == Some(idx);
                let is_hov = state.hover_hit == Some(UiHit::VersionListRow(idx));
                let bg = if is_sel {
                    pal.selected
                } else if is_hov {
                    pal.hover_list
                } else {
                    pal.card_elevated
                };
                let bd = if is_sel { pal.accent_border } else { pal.box_line };
                fill_rounded_rect_bordered(surf, rr, pal.radius(6.0, scale), bg, bd, b1);

                // Timeline dot
                let dot_r = px(3.5, scale).max(3);
                let dot_cx = rr.x + px(11.0, scale);
                let dot_cy = rr.y + px(15.0, scale);
                let dot_col = if is_sel {
                    pal.accent
                } else if idx == 0 {
                    pal.good
                } else {
                    pal.text_dim
                };
                fill_circle_aa(surf, dot_cx as f32, dot_cy as f32, dot_r as f32, dot_col);

                let tx = dot_cx + dot_r + px(7.0, scale);
                let avail_w = (rr.x + rr.w - tx - px(6.0, scale)).max(20);
                let with_secs = snapshot_needs_seconds(&state.versions, idx);
                let date_lbl = sn
                    .time
                    .map(|t| format!("{}  {}", fmt_date(t), fmt_time(t, with_secs)))
                    .unwrap_or_else(|| sn.name.clone());
                let shown_d = text.elide_right(&date_lbl, avail_w, 11.5, scale, FontRole::UiBold);
                draw_text_top(surf, text, &shown_d, tx, rr.y + px(7.0, scale), 11.5, scale, FontRole::UiBold, pal.text);

                let meta = if i18n::current_locale() == "en" {
                    format!("{} files · {}", fmt_int(sn.files as i64), fmt_size(sn.bytes))
                } else {
                    format!(
                        "{}: {} · {}",
                        i18n::tr("Files"),
                        fmt_int(sn.files as i64),
                        fmt_size(sn.bytes)
                    )
                };
                let shown_m = text.elide_right(&meta, avail_w, 10.5, scale, FontRole::UiRegular);
                draw_text_top(surf, text, &shown_m, tx, rr.y + px(24.0, scale), 10.5, scale, FontRole::UiRegular, pal.text_dim);

                layout.hits.push(HitTarget {
                    rect: clip_rect(rr, left_body),
                    hit: UiHit::VersionListRow(idx),
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
            ly += snap_card_h + snap_gap;
        }
    }
    // Pane 1 Header
    let snap_hdr = if i18n::current_locale() == "en" {
        format!("Snapshots ({})", state.versions.len())
    } else {
        format!("{} ({})", i18n::tr("Snapshot"), state.versions.len())
    };
    draw_pane_header(
        surf,
        text,
        pal,
        scale,
        b1,
        left_rect,
        pane_hdr_h,
        &snap_hdr,
    );

    // 2. Middle Pane: Breadcrumb + File Browser
    fill_rounded_rect_bordered(surf, mid_rect, card_rx, pal.box_bg, pal.box_line, b1);
    let mid_body = Rect::new(
        mid_rect.x + b1,
        mid_rect.y + pane_hdr_h,
        mid_rect.w - b1 * 2,
        (mid_rect.h - pane_hdr_h - b1).max(1),
    );
    let flat = state.visible_tree_rows();
    let row_h = px(25.0, scale);
    let total_tree_h = (flat.len() as i32) * row_h + px(8.0, scale);
    let max_t_scroll = (total_tree_h - mid_body.h).max(0);
    state.tree_scroll = state.tree_scroll.clamp(0, max_t_scroll);

    if flat.is_empty() {
        let msg = if !state.restore_filter.trim().is_empty() && state.filter_searching {
            i18n::tr("Searching this snapshot...")
        } else if !state.restore_filter.trim().is_empty() {
            i18n::tr("No files match your filter")
        } else if state.versions.is_empty() {
            i18n::tr("Pick a snapshot to browse files")
        } else {
            i18n::tr("Loading files...")
        };
        let mw = text.measure_width(msg, 11.5, scale, FontRole::UiRegular);
        draw_text_vcenter(
            surf,
            text,
            msg,
            mid_body.x + ((mid_body.w - mw) / 2).max(px(8.0, scale)),
            mid_body.y,
            mid_body.h.min(px(80.0, scale)),
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    } else {
        let indent_step = px(16.0, scale);
        let filtering = !state.restore_filter.trim().is_empty();
        let mut ty = mid_body.y + px(4.0, scale) - state.tree_scroll;
        for (idx, node) in flat.iter().enumerate() {
            let rr = Rect::new(mid_body.x + px(4.0, scale), ty, (mid_body.w - px(8.0, scale)).max(20), row_h);
            if rr.y >= mid_body.y && rr.y + rr.h <= mid_body.y + mid_body.h {
                let is_sel = state.tree_selected.contains(&node.rel);
                let is_hov = state.hover_hit == Some(UiHit::TreeRow(idx));
                if is_sel {
                    fill_rounded_rect(surf, rr, pal.radius(5.0, scale), pal.selected);
                } else if is_hov {
                    fill_rounded_rect(surf, rr, pal.radius(5.0, scale), pal.hover_list);
                }

                let ix = rr.x + px(6.0, scale) + (node.depth as i32) * indent_step;
                let arrow_box = px(14.0, scale);
                let mut tog_rect_opt: Option<Rect> = None;
                if node.is_dir && !filtering {
                    if node.expanded {
                        draw_icon_chevron_down(
                            surf,
                            ix + px(4.0, scale),
                            rr.y + rr.h / 2,
                            px(7.0, scale),
                            pal.text_dim,
                            (scale * 1.3).max(1.1),
                        );
                    } else {
                        draw_icon_chevron_right(
                            surf,
                            ix + px(4.0, scale),
                            rr.y + rr.h / 2,
                            px(7.0, scale),
                            pal.text_dim,
                            (scale * 1.3).max(1.1),
                        );
                    }
                    tog_rect_opt = Some(Rect::new(ix - px(2.0, scale), rr.y, arrow_box + px(4.0, scale), rr.h));
                }

                let ic_x = ix + if filtering { 0 } else { arrow_box };
                let ic_sz = px(13.0, scale);
                let ic_y = rr.y + (rr.h - ic_sz) / 2;
                if node.is_dir {
                    draw_icon_folder(surf, ic_x, ic_y, ic_sz, pal.accent, (scale * 1.3).max(1.1));
                } else {
                    draw_icon_file(surf, ic_x, ic_y, ic_sz, pal.text_dim, (scale * 1.2).max(1.1));
                }

                let size_txt = if node.is_dir {
                    String::new()
                } else {
                    fmt_size(node.size)
                };
                let size_w = if size_txt.is_empty() {
                    0
                } else {
                    text.measure_width(&size_txt, 10.5, scale, FontRole::UiRegular) + px(10.0, scale)
                };

                let txt_x = ic_x + ic_sz + px(6.0, scale);
                let avail_w = (rr.x + rr.w - txt_x - size_w - px(6.0, scale)).max(20);
                let disp_lbl = if filtering {
                    node.rel.replace('/', " › ")
                } else if node.depth == 0 && (node.rel == "home" || node.rel == "root") {
                    i18n::tr_dyn(&node.label).into_owned()
                } else {
                    node.label.clone()
                };
                let shown = text.elide_right(&disp_lbl, avail_w, 12.0, scale, FontRole::UiRegular);
                draw_text_vcenter(surf, text, &shown, txt_x, rr.y, rr.h, 12.0, scale, FontRole::UiRegular, pal.text);

                if !size_txt.is_empty() {
                    let sx = rr.x + rr.w - size_w + px(4.0, scale);
                    draw_text_vcenter(surf, text, &size_txt, sx, rr.y, rr.h, 10.5, scale, FontRole::UiRegular, pal.text_dim);
                }

                layout.hits.push(HitTarget {
                    rect: clip_rect(rr, mid_body),
                    hit: UiHit::TreeRow(idx),
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
                if let Some(tog_r) = tog_rect_opt {
                    layout.hits.push(HitTarget {
                        rect: clip_rect(tog_r, mid_body),
                        hit: UiHit::TreeToggle(idx),
                        cursor: CursorKind::Pointer,
                        enabled: true,
                    });
                }
            }
            ty += row_h;
        }
    }
    let breadcrumb = if let (1, Some(rel)) = (state.tree_selected.len(), state.tree_selected.iter().next()) {
        let home_lbl = i18n::t(MsgKey::Home);
        if rel == "home" {
            home_lbl.to_string()
        } else if let Some(rest) = rel.strip_prefix("home/") {
            format!("{home_lbl} › {}", rest.replace('/', " › "))
        } else {
            rel.replace('/', " › ")
        }
    } else if state.tree_selected.len() > 1 {
        localized_count_items(state.tree_selected.len())
    } else {
        i18n::tr("Snapshot contents").to_string()
    };
    draw_pane_header(surf, text, pal, scale, b1, mid_rect, pane_hdr_h, &breadcrumb);

    // 3. Right Pane: Preview & Inspector
    fill_rounded_rect_bordered(surf, right_rect, card_rx, pal.box_bg, pal.box_line, b1);
    let right_body = Rect::new(
        right_rect.x + b1,
        right_rect.y + pane_hdr_h,
        right_rect.w - b1 * 2,
        (right_rect.h - pane_hdr_h - b1).max(1),
    );
    let pad_p = px(10.0, scale);
    let pw = (right_body.w - pad_p * 2).max(20);
    if state.preview_text.is_empty() && state.preview_image.is_none() {
        let hint_lines = wrap_lines(
            text,
            i18n::tr("Select a file or folder to view details and preview its contents."),
            11.5,
            scale,
            FontRole::UiRegular,
            pw,
        );
        let mut hy = right_body.y + px(24.0, scale);
        for ln in &hint_lines {
            let lw = text.measure_width(ln, 11.5, scale, FontRole::UiRegular);
            draw_text_top(
                surf,
                text,
                ln,
                right_body.x + ((right_body.w - lw) / 2).max(pad_p),
                hy,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            hy += body_lh + px(2.0, scale);
        }
    } else {
        let mut py = right_body.y + pad_p - state.preview_scroll;
        if !state.preview_text.is_empty() {
            for ln in wrap_lines(text, &state.preview_text, 11.5, scale, FontRole::UiRegular, pw) {
                if py >= right_body.y && py + body_lh <= right_body.y + right_body.h {
                    draw_text_top(surf, text, &ln, right_body.x + pad_p, py, 11.5, scale, FontRole::UiRegular, pal.text);
                }
                py += body_lh + px(2.0, scale);
            }
        }
        if let Some(ref img) = state.preview_image {
            if py >= right_body.y && py < right_body.y + right_body.h - pad_p {
                let max_iw = pw.min(px(220.0, scale)) as u32;
                let dst_w = img.w.min(max_iw).max(1);
                let dst_h = ((img.h as u64 * dst_w as u64) / img.w.max(1) as u64).max(1) as i32;
                let avail_h = (right_body.y + right_body.h - py - pad_p).max(1);
                let final_h = dst_h.min(avail_h);
                if final_h > 4 {
                    let mut bgra = vec![0u8; img.rgba.len()];
                    for (src_px, dst_px) in img.rgba.as_chunks::<4>().0.iter().zip(bgra.as_chunks_mut::<4>().0.iter_mut()) {
                        dst_px[0] = src_px[2];
                        dst_px[1] = src_px[1];
                        dst_px[2] = src_px[0];
                        dst_px[3] = src_px[3];
                    }
                    surf.blit_bgra_scaled(
                        &bgra,
                        img.w,
                        img.h,
                        right_body.x + pad_p,
                        py,
                        dst_w,
                        final_h as u32,
                        true,
                    );
                }
            }
        }
    }
    draw_pane_header(surf, text, pal, scale, b1, right_rect, pane_hdr_h, i18n::tr("Preview"));

    y += split_h + px(10.0, scale);

    // Bottom Restore Action Card
    let bot_r = Rect::new(x, y, max_w, bot_card_h);
    fill_rounded_rect_bordered(surf, bot_r, card_rx, pal.box_bg, pal.box_line, b1);
    let bx = bot_r.x + px(14.0, scale);
    let bw = (bot_r.w - px(28.0, scale)).max(80);
    let mut by = bot_r.y + bot_pad;

    // Conflict policy row
    let conf_lbl = i18n::tr("If a file already exists:");
    let conf_lw = text.measure_width(conf_lbl, 11.5, scale, FontRole::UiRegular) + px(10.0, scale);
    draw_text_vcenter(surf, text, conf_lbl, bx, by, combo_h, 11.5, scale, FontRole::UiRegular, pal.text_dim);
    let conf_rect = Rect::new(bx + conf_lw, by, (bw - conf_lw).max(120), combo_h);
    let conf_text = i18n::tr(
        CONFLICT_OPTIONS
            .get(state.conflict_idx)
            .map(|(_, t)| *t)
            .unwrap_or(CONFLICT_OPTIONS[0].1),
    );
    draw_combobox(
        surf,
        text,
        pal,
        scale,
        b1,
        conf_rect,
        conf_text,
        true,
        state.hover_hit == Some(UiHit::ConflictCombo),
    );
    layout.conflict_rect = Some(conf_rect);
    layout.hits.push(HitTarget {
        rect: conf_rect,
        hit: UiHit::ConflictCombo,
        cursor: CursorKind::Pointer,
        enabled: true,
    });
    by += combo_h + px(9.0, scale);

    // Restore buttons row (prominent accent Restore selected + secondary actions)
    let can_mut = state.can_mutate();
    let orig_lbl = if state.tree_selected.is_empty() {
        i18n::tr("Restore snapshot")
    } else {
        i18n::tr("Restore selected")
    };
    let to_lbl = i18n::tr("Restore to folder...");
    let set_lbl = i18n::tr("Restore settings...");
    let btn_gap = px(8.0, scale);
    let mw_orig = (text.measure_width(orig_lbl, 11.5, scale, FontRole::UiBold) + px(22.0, scale))
        .max(px(144.0, scale));
    let mw_to = (text.measure_width(to_lbl, 11.5, scale, FontRole::UiRegular) + px(22.0, scale))
        .max(px(148.0, scale));
    let mw_set = (text.measure_width(set_lbl, 11.5, scale, FontRole::UiRegular) + px(22.0, scale))
        .max(px(154.0, scale));
    let sum_btn_w = mw_orig + mw_to + mw_set + btn_gap * 2;
    let (w_orig, w_to, w_set) = if sum_btn_w <= bw {
        (mw_orig, mw_to, mw_set)
    } else {
        let avail_b = (bw - btn_gap * 2).max(90);
        let w1 = (mw_orig * avail_b) / (mw_orig + mw_to + mw_set).max(1);
        let w2 = (mw_to * avail_b) / (mw_orig + mw_to + mw_set).max(1);
        (w1, w2, avail_b - w1 - w2)
    };

    let b_orig = Rect::new(bx, by, w_orig, btn_h);
    let b_to = Rect::new(b_orig.x + b_orig.w + btn_gap, by, w_to, btn_h);
    let b_set = Rect::new(b_to.x + b_to.w + btn_gap, by, w_set, btn_h);

    // While a restore runs, its Cancel button takes the place of the three actions.
    let cancel_lbl = i18n::t(MsgKey::Cancel);
    let b_cancel = Rect::new(
        bx,
        by,
        (text.measure_width(cancel_lbl, 11.5, scale, FontRole::UiBold) + px(22.0, scale))
            .max(px(144.0, scale))
            .min(bw),
        btn_h,
    );
    let row: Vec<(Rect, &str, bool, UiHit)> = if state.restore_job {
        vec![(b_cancel, cancel_lbl, true, UiHit::BtnCancelRestore)]
    } else {
        vec![
            (b_orig, orig_lbl, true, UiHit::BtnRestoreOriginal),
            (b_to, to_lbl, false, UiHit::BtnRestoreToFolder),
            (b_set, set_lbl, false, UiHit::BtnRestoreSettingsDate),
        ]
    };
    for (rect, label, is_primary, hit) in row {
        let can_mut = can_mut || hit == UiHit::BtnCancelRestore;
        draw_button_sized(
            surf,
            text,
            pal,
            scale,
            b1,
            rect,
            label,
            11.5,
            is_primary,
            can_mut,
            state.hover_hit.as_ref() == Some(&hit),
            state.pressed_hit.as_ref() == Some(&hit),
        );
        layout.hits.push(HitTarget {
            rect,
            hit,
            cursor: CursorKind::Pointer,
            enabled: can_mut,
        });
    }
    by += btn_h + px(7.0, scale);

    if !state.restore_status.is_empty() {
        let shown = text.elide_right(&state.restore_status, bw, 11.0, scale, FontRole::UiRegular);
        draw_text_top(surf, text, &shown, bx, by, 11.0, scale, FontRole::UiRegular, pal.text_dim);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pane_header(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    pane_r: Rect,
    hdr_h: i32,
    title: &str,
) {
    let inner_x = pane_r.x + b1;
    let inner_w = (pane_r.w - b1 * 2).max(1);
    surf.fill_rect(inner_x, pane_r.y + hdr_h - b1, inner_w, b1, pal.line);
    let shown = text.elide_right(title, (inner_w - px(16.0, scale)).max(20), 11.5, scale, FontRole::UiBold);
    draw_text_vcenter(surf, text, &shown, inner_x + px(9.0, scale), pane_r.y + b1, hdr_h - b1, 11.5, scale, FontRole::UiBold, pal.text_dim);
}

// =========================================================================
// Page 5: Older versions (Compact Retention Card + Filterable History)
// =========================================================================

#[allow(clippy::too_many_arguments)]
fn render_page_versions(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    b1: i32,
    area: Rect,
    layout: &mut LayoutInfo,
) {
    let (x, mut y, max_w) = draw_page_header(
        surf,
        text,
        state,
        pal,
        scale,
        b1,
        area,
        i18n::tr("Older versions"),
        Some(i18n::tr("Each snapshot is a full copy of that date; unchanged files are shared automatically.")),
        area.y,
    );
    let card_rx = pal.radius(10.0, scale);
    let pad_x = px(16.0, scale);
    let pad_y = px(12.0, scale);
    let (_, _, h2_lh) = text.line_metrics(13.0, scale, FontRole::UiBold);
    let btn_h = px(28.0, scale);
    let m_bot = px(14.0, scale);

    // Card 1: Automatic Retention Policy (compact 2x2 grid)
    let spin_h = px(28.0, scale);
    let row_gap = px(10.0, scale);
    let ret_h = pad_y + h2_lh + px(10.0, scale) + spin_h * 2 + row_gap + pad_y;
    let ret_r = Rect::new(x, y, max_w, ret_h);
    fill_rounded_rect_bordered(surf, ret_r, card_rx, pal.box_bg, pal.box_line, b1);

    let rx = ret_r.x + pad_x;
    let mut ry = ret_r.y + pad_y;
    let ret_title = i18n::tr("Automatic retention");
    draw_text_top(surf, text, ret_title, rx, ry, 13.0, scale, FontRole::UiBold, pal.heading);
    let note = i18n::tr("Applied automatically after each backup");
    let ret_tw = text.measure_width(ret_title, 13.0, scale, FontRole::UiBold);
    let note_w = text.measure_width(note, 11.0, scale, FontRole::UiRegular);
    if ret_r.w - pad_x * 2 > ret_tw + note_w + px(16.0, scale) {
        draw_text_top(surf, text, note, ret_r.x + ret_r.w - pad_x - note_w, ry + px(1.0, scale), 11.0, scale, FontRole::UiRegular, pal.text_dim);
    }
    ry += h2_lh + px(10.0, scale);

    let keeps = if i18n::current_locale() == "en" {
        [
            (i18n::tr("Newest versions"), format!("{} versions", state.settings.keep_last)),
            (i18n::tr("One per day"), format!("{} days", state.settings.keep_daily)),
            (i18n::tr("One per week"), format!("{} weeks", state.settings.keep_weekly)),
            (i18n::tr("One per month"), format!("{} months", state.settings.keep_monthly)),
        ]
    } else {
        [
            (i18n::tr("Newest versions"), state.settings.keep_last.to_string()),
            (i18n::tr("One per day"), format!("{} {}", state.settings.keep_daily, i18n::tr("Days").to_lowercase())),
            (i18n::tr("One per week"), format!("{} {}", state.settings.keep_weekly, i18n::tr("Weeks").to_lowercase())),
            (i18n::tr("One per month"), state.settings.keep_monthly.to_string()),
        ]
    };
    let col_gap = px(20.0, scale);
    let col_w = (ret_r.w - pad_x * 2 - col_gap) / 2;
    let spin_w = px(124.0, scale).min((col_w / 2).max(px(90.0, scale)));

    for (idx, (lbl, val)) in keeps.iter().enumerate() {
        let r_i = (idx / 2) as i32;
        let c_i = (idx % 2) as i32;
        let cx = rx + c_i * (col_w + col_gap);
        let cy = ry + r_i * (spin_h + row_gap);
        let lbl_avail = (col_w - spin_w - px(8.0, scale)).max(30);
        let shown_l = text.elide_right(lbl, lbl_avail, 12.0, scale, FontRole::UiRegular);
        draw_text_vcenter(surf, text, &shown_l, cx, cy, spin_h, 12.0, scale, FontRole::UiRegular, pal.text_dim);

        let sr = Rect::new(cx + col_w - spin_w, cy, spin_w, spin_h);
        let (up_r, dn_r) = draw_spinbox(
            surf,
            text,
            pal,
            scale,
            b1,
            sr,
            val,
            true,
            state.focused_spin == Some(UiHit::KeepSpinField(idx)),
            state.hover_hit == Some(UiHit::KeepSpinUp(idx)),
            state.hover_hit == Some(UiHit::KeepSpinDown(idx)),
            state.pressed_hit == Some(UiHit::KeepSpinUp(idx)),
            state.pressed_hit == Some(UiHit::KeepSpinDown(idx)),
        );
        layout.hits.push(HitTarget { rect: sr, hit: UiHit::KeepSpinField(idx), cursor: CursorKind::Arrow, enabled: true });
        layout.hits.push(HitTarget { rect: up_r, hit: UiHit::KeepSpinUp(idx), cursor: CursorKind::Pointer, enabled: true });
        layout.hits.push(HitTarget { rect: dn_r, hit: UiHit::KeepSpinDown(idx), cursor: CursorKind::Pointer, enabled: true });
    }
    y += ret_h + px(10.0, scale);

    // Card 2: Filterable Snapshot History Timeline Table
    let footer_h = px(46.0, scale);
    let tbl_card_h = (area.y + area.h - y - m_bot).max(px(180.0, scale));
    let tbl_card = Rect::new(x, y, max_w, tbl_card_h);
    fill_rounded_rect_bordered(surf, tbl_card, card_rx, pal.box_bg, pal.box_line, b1);

    let top_bar_h = px(42.0, scale);
    let col_hdr_h = px(26.0, scale);
    let tx = tbl_card.x + pad_x;
    let tw = tbl_card.w - pad_x * 2;

    // Top bar: Snapshot count + Filter input
    let visible = state.visible_versions();
    let hist_title = if i18n::current_locale() == "en" {
        format!("Snapshot history ({})", visible.len())
    } else {
        format!("{} ({})", i18n::tr("History"), visible.len())
    };
    let hist_tw = text.measure_width(&hist_title, 13.0, scale, FontRole::UiBold);
    draw_text_vcenter(surf, text, &hist_title, tx, tbl_card.y, top_bar_h, 13.0, scale, FontRole::UiBold, pal.heading);

    let search_w = px(210.0, scale).min((tw - hist_tw - px(16.0, scale)).max(px(120.0, scale)));
    let search_h = px(26.0, scale);
    let search_r = Rect::new(
        tbl_card.x + tbl_card.w - pad_x - search_w,
        tbl_card.y + (top_bar_h - search_h) / 2,
        search_w,
        search_h,
    );
    draw_search_input(
        surf,
        text,
        pal,
        scale,
        b1,
        search_r,
        &state.versions_filter,
        i18n::tr("Filter by date or status..."),
        state.versions_filter_focused,
        state.hover_hit == Some(UiHit::VersionsSearchClear),
        |clr_r| {
            layout.hits.push(HitTarget {
                rect: clr_r,
                hit: UiHit::VersionsSearchClear,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        },
    );
    layout.hits.push(HitTarget {
        rect: Rect::new(
            search_r.x,
            search_r.y,
            if state.versions_filter.is_empty() {
                search_r.w
            } else {
                (search_r.w - px(24.0, scale)).max(20)
            },
            search_r.h,
        ),
        hit: UiHit::VersionsSearchInput,
        cursor: CursorKind::Text,
        enabled: true,
    });

    let hdr_y = tbl_card.y + top_bar_h;
    surf.fill_rect(tbl_card.x + b1, hdr_y, tbl_card.w - b1 * 2, b1, pal.line);

    let st_comp_lbl = i18n::tr("Complete");
    let st_unk_lbl = i18n::tr("Unknown");
    let hdr_status = i18n::tr("Status");
    let hdr_files = i18n::tr("Files");
    let hdr_size = i18n::tr("Size");
    let hdr_new = i18n::tr("New Data");
    let mut col_res_w = px(102.0, scale)
        .max(text.measure_width(st_comp_lbl, 10.5, scale, FontRole::UiBold) + px(22.0, scale))
        .max(text.measure_width(st_unk_lbl, 10.5, scale, FontRole::UiBold) + px(22.0, scale))
        .max(text.measure_width(hdr_status, 11.0, scale, FontRole::UiBold) + px(14.0, scale));
    let mut col_files_w = px(62.0, scale)
        .max(text.measure_width(hdr_files, 11.0, scale, FontRole::UiBold) + px(12.0, scale));
    let mut col_size_w = px(78.0, scale)
        .max(text.measure_width(hdr_size, 11.0, scale, FontRole::UiBold) + px(14.0, scale));
    let mut col_new_w = px(94.0, scale)
        .max(text.measure_width(hdr_new, 11.0, scale, FontRole::UiBold) + px(14.0, scale));
    let min_date_w = px(130.0, scale).min(tw / 3).max(24);
    let fixed_cap = (tw - min_date_w).max(0);
    let fixed_sum = col_res_w + col_files_w + col_size_w + col_new_w;
    if fixed_sum > fixed_cap && fixed_sum > 0 {
        col_res_w = ((col_res_w as i64 * fixed_cap as i64) / fixed_sum as i64) as i32;
        col_files_w = ((col_files_w as i64 * fixed_cap as i64) / fixed_sum as i64) as i32;
        col_size_w = ((col_size_w as i64 * fixed_cap as i64) / fixed_sum as i64) as i32;
        col_new_w = (fixed_cap - col_res_w - col_files_w - col_size_w).max(0);
    }
    let col_date_w = (tw - col_res_w - col_files_w - col_size_w - col_new_w).max(0);
    let cols = [
        (i18n::tr("Date & Time"), col_date_w),
        (hdr_status, col_res_w),
        (hdr_files, col_files_w),
        (hdr_size, col_size_w),
        (hdr_new, col_new_w),
    ];

    let mut cx = tx;
    for &(cname, cw) in &cols {
        let shown = text.elide_right(cname, (cw - px(6.0, scale)).max(16), 11.0, scale, FontRole::UiBold);
        draw_text_vcenter(surf, text, &shown, cx, hdr_y, col_hdr_h, 11.0, scale, FontRole::UiBold, pal.text_dim);
        cx += cw;
    }
    surf.fill_rect(tbl_card.x + b1, hdr_y + col_hdr_h, tbl_card.w - b1 * 2, b1, pal.line);

    let body_clip = Rect::new(
        tbl_card.x + b1,
        hdr_y + col_hdr_h + b1,
        tbl_card.w - b1 * 2,
        (tbl_card.h - top_bar_h - col_hdr_h - footer_h - b1 * 2).max(1),
    );
    layout.ver_table_rect = Some(body_clip);

    let row_h = px(34.0, scale);
    let total_rows_h = (visible.len() as i32) * row_h + px(8.0, scale);
    let max_tbl_scroll = (total_rows_h - body_clip.h).max(0);
    state.table_scroll = state.table_scroll.clamp(0, max_tbl_scroll);

    if visible.is_empty() {
        let empty = if !state.versions_filter.trim().is_empty() {
            i18n::tr("No snapshots match your filter.")
        } else if state.versions_ready {
            i18n::tr("No backups recorded on this destination yet.")
        } else {
            i18n::tr("Reading backup snapshots...")
        };
        let ew = text.measure_width(empty, 12.0, scale, FontRole::UiRegular);
        draw_text_vcenter(
            surf,
            text,
            empty,
            body_clip.x + ((body_clip.w - ew) / 2).max(px(12.0, scale)),
            body_clip.y,
            body_clip.h.min(px(80.0, scale)),
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    } else {
        let latest_lbl = i18n::tr("Latest");
        let latest_pill_w = text.measure_width(latest_lbl, 10.5, scale, FontRole::UiBold) + px(14.0, scale);
        let mut vry = body_clip.y + px(4.0, scale) - state.table_scroll;
        for orig_idx in visible {
            let sn = &state.versions[orig_idx];
            let rr = Rect::new(tbl_card.x + px(8.0, scale), vry, tbl_card.w - px(16.0, scale), row_h - px(2.0, scale));
            if rr.y >= body_clip.y && rr.y + rr.h <= body_clip.y + body_clip.h {
                let is_sel = state.table_selected == Some(orig_idx);
                let is_hov = state.hover_hit == Some(UiHit::VersionTableRow(orig_idx));
                if is_sel {
                    fill_rounded_rect_bordered(surf, rr, pal.radius(6.0, scale), pal.selected, pal.accent_border, b1);
                } else if is_hov {
                    fill_rounded_rect(surf, rr, pal.radius(6.0, scale), pal.hover_list);
                }

                // Column 0: Date & Time (+ Latest pill on orig_idx == 0)
                let mut col_x = tx;
                let date_str = fmt_vtime(sn.time, &sn.name);
                let latest_w = if orig_idx == 0 { latest_pill_w + px(6.0, scale) } else { 0 };
                let shown_d = text.elide_right(&date_str, (col_date_w - latest_w - px(8.0, scale)).max(24), 11.5, scale, FontRole::UiBold);
                draw_text_vcenter(surf, text, &shown_d, col_x, rr.y, rr.h, 11.5, scale, FontRole::UiBold, pal.text);
                if orig_idx == 0 {
                    let dw = text.measure_width(&shown_d, 11.5, scale, FontRole::UiBold);
                    let bh = px(18.0, scale);
                    if dw + latest_w < col_date_w {
                        draw_pill_badge(
                            surf,
                            text,
                            pal,
                            scale,
                            b1,
                            col_x + dw + px(6.0, scale),
                            rr.y + (rr.h - bh) / 2,
                            bh,
                            latest_lbl,
                            pal.accent,
                            pal.accent_bg,
                            pal.accent_border,
                        );
                    }
                }
                col_x += col_date_w;

                // Column 1: Status Pill Badge
                let (st_txt, st_fg, st_bg, st_bd) = match sn.status.as_str() {
                    "ok" => (st_comp_lbl.to_string(), pal.good, pal.good_bg, pal.good_border),
                    "warnings" => {
                        let s = if i18n::current_locale() == "en" {
                            format!("{} missing", sn.warnings)
                        } else {
                            format!("{} — {}", sn.warnings, i18n::tr("Missing").to_lowercase())
                        };
                        (s, pal.amber, pal.amber_bg, pal.amber_border)
                    }
                    _ => (st_unk_lbl.to_string(), pal.text_dim, pal.chip_bg, pal.chip_border),
                };
                let bh = px(19.0, scale);
                draw_pill_badge(surf, text, pal, scale, b1, col_x, rr.y + (rr.h - bh) / 2, bh, &st_txt, st_fg, st_bg, st_bd);
                col_x += col_res_w;

                // Columns 2..4: Files, Size, New Data
                let num_vals = [
                    (fmt_int(sn.files as i64), col_files_w),
                    (fmt_size(sn.bytes), col_size_w),
                    (fmt_size(sn.bytes_new), col_new_w),
                ];
                for (val, cw) in num_vals {
                    let shown = text.elide_right(&val, (cw - px(6.0, scale)).max(16), 11.5, scale, FontRole::UiRegular);
                    draw_text_vcenter(surf, text, &shown, col_x, rr.y, rr.h, 11.5, scale, FontRole::UiRegular, pal.text);
                    col_x += cw;
                }

                layout.hits.push(HitTarget {
                    rect: clip_rect(rr, body_clip),
                    hit: UiHit::VersionTableRow(orig_idx),
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
            vry += row_h;
        }
    }

    // Footer action bar inside card
    let foot_y = tbl_card.y + tbl_card.h - footer_h;
    surf.fill_rect(tbl_card.x + b1, foot_y, tbl_card.w - b1 * 2, b1, pal.line);

    let inspect_en = state.table_selected_index().is_some();
    let insp_lbl = i18n::tr("Browse files...");
    let insp_w = (text.measure_width(insp_lbl, 11.5, scale, FontRole::UiRegular) + px(22.0, scale))
        .max(px(130.0, scale));
    let insp_r = Rect::new(tx, foot_y + (footer_h - btn_h) / 2, insp_w, btn_h);
    draw_button_sized(
        surf,
        text,
        pal,
        scale,
        b1,
        insp_r,
        insp_lbl,
        11.5,
        false,
        inspect_en,
        state.hover_hit == Some(UiHit::BtnInspectVersion),
        state.pressed_hit == Some(UiHit::BtnInspectVersion),
    );
    layout.hits.push(HitTarget {
        rect: insp_r,
        hit: UiHit::BtnInspectVersion,
        cursor: CursorKind::Pointer,
        enabled: inspect_en,
    });

    let del_lbl = i18n::tr("Delete version...");
    let del_w = (text.measure_width(del_lbl, 11.5, scale, FontRole::UiBold) + px(22.0, scale))
        .max(px(132.0, scale));
    let del_r = Rect::new(
        tbl_card.x + tbl_card.w - pad_x - del_w,
        foot_y + (footer_h - btn_h) / 2,
        del_w,
        btn_h,
    );
    // Greyed like "Browse files..." while no visible row is picked (it used to stay red and
    // enabled, then answered "Pick one version in the list first").
    let can_del = state.can_mutate() && state.table_selected_index().is_some();
    draw_danger_button(
        surf,
        text,
        pal,
        scale,
        b1,
        del_r,
        del_lbl,
        can_del,
        state.hover_hit == Some(UiHit::BtnDeleteVersion),
        state.pressed_hit == Some(UiHit::BtnDeleteVersion),
    );
    layout.hits.push(HitTarget {
        rect: del_r,
        hit: UiHit::BtnDeleteVersion,
        cursor: CursorKind::Pointer,
        enabled: can_del,
    });
}

/// True when another snapshot falls in the same local minute as `versions[idx]`: the Restore
/// list then shows seconds, otherwise two such snapshots looked identical ("12:31 AM" twice).
pub fn snapshot_needs_seconds(versions: &[VersionRow], idx: usize) -> bool {
    let minute = |v: &VersionRow| v.time.filter(|t| t.is_finite() && *t > 0.0).map(|t| (t / 60.0).floor() as i64);
    let Some(m) = versions.get(idx).and_then(minute) else {
        return false;
    };
    versions
        .iter()
        .enumerate()
        .any(|(i, v)| i != idx && minute(v) == Some(m))
}

// =========================================================================
// Shared Modern Widget Primitives
// =========================================================================

fn in_view(y: i32, h: i32, view: Rect) -> bool {
    y + h > view.y && y < view.y + view.h
}

fn clip_rect(r: Rect, view: Rect) -> Rect {
    let x1 = r.x.max(view.x);
    let y1 = r.y.max(view.y);
    let x2 = (r.x + r.w).min(view.x + view.w);
    let y2 = (r.y + r.h).min(view.y + view.h);
    Rect::new(x1, y1, (x2 - x1).max(0), (y2 - y1).max(0))
}

#[allow(clippy::too_many_arguments)]
pub fn draw_text_top(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    top_y: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: Rgb,
) {
    let (asc, _, _) = text.line_metrics(logical_px, scale, role);
    let clip_x = surf.width() as i32;
    surf.draw_text(text, x, top_y + asc, clip_x, s, logical_px, scale, role, rgb);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_text_vcenter(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    y: i32,
    h: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: Rgb,
) {
    let baseline = text.optical_baseline_y(y, h, logical_px, scale, role);
    let clip_x = surf.width() as i32;
    surf.draw_text(text, x, baseline, clip_x, s, logical_px, scale, role, rgb);
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    x: i32,
    y: i32,
    h: i32,
    label: &str,
    fg: Rgb,
    bg: Rgb,
    border: Rgb,
) {
    let tw = text.measure_width(label, 10.5, scale, FontRole::UiBold);
    let w = tw + px(14.0, scale);
    let r = Rect::new(x, y, w, h);
    fill_rounded_rect_bordered(surf, r, pal.radius(999.0, scale), bg, border, b1);
    draw_text_vcenter(surf, text, label, r.x + px(7.0, scale), r.y, r.h, 10.5, scale, FontRole::UiBold, fg);
}

#[allow(clippy::too_many_arguments)]
fn draw_chip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    label: &str,
) {
    fill_rounded_rect_bordered(surf, r, pal.radius(5.0, scale), pal.chip_bg, pal.chip_border, b1);
    let shown = text.elide_right(label, (r.w - px(10.0, scale)).max(12), 11.0, scale, FontRole::UiRegular);
    let tw = text.measure_width(&shown, 11.0, scale, FontRole::UiRegular);
    draw_text_vcenter(
        surf,
        text,
        &shown,
        r.x + ((r.w - tw) / 2).max(px(5.0, scale)),
        r.y,
        r.h,
        11.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
}

fn draw_pill_switch(
    surf: &mut ShmSurface,
    pal: &Palette,
    scale: f32,
    r: Rect,
    checked: bool,
    enabled: bool,
    hover: bool,
) {
    let track_col = if !enabled {
        pal.box_disabled
    } else if checked {
        if hover { pal.accent_hover } else { pal.accent }
    } else if hover {
        mix_rgb(pal.toggle_off, pal.text, 0.14)
    } else {
        pal.toggle_off
    };
    fill_rounded_rect(surf, r, r.h / 2, track_col);
    let pad = px(2.5, scale).max(2);
    let knob_r = ((r.h - pad * 2) as f32 * 0.5).max(3.0);
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let cx = if checked {
        (r.x + r.w - pad) as f32 - knob_r
    } else {
        (r.x + pad) as f32 + knob_r
    };
    let knob_col = if !enabled {
        pal.text_dim
    } else if checked {
        pal.toggle_knob
    } else {
        pal.toggle_off_knob
    };
    fill_circle_aa(surf, cx, cy, knob_r, knob_col);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    label: &str,
    default_btn: bool,
    enabled: bool,
    hover: bool,
    pressed: bool,
) {
    draw_button_sized(surf, text, pal, scale, b1, r, label, 12.0, default_btn, enabled, hover, pressed);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_pill_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    label: &str,
    default_btn: bool,
    enabled: bool,
    hover: bool,
    pressed: bool,
) {
    draw_button_inner(
        surf,
        text,
        pal,
        scale,
        b1,
        r,
        label,
        11.5,
        default_btn,
        enabled,
        hover,
        pressed,
        pal.radius(999.0, scale),
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_button_sized(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    label: &str,
    font_px: f32,
    default_btn: bool,
    enabled: bool,
    hover: bool,
    pressed: bool,
) {
    draw_button_inner(
        surf,
        text,
        pal,
        scale,
        b1,
        r,
        label,
        font_px,
        default_btn,
        enabled,
        hover,
        pressed,
        pal.radius(6.0, scale),
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_button_inner(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    label: &str,
    font_px: f32,
    default_btn: bool,
    enabled: bool,
    hover: bool,
    pressed: bool,
    rx: i32,
) {
    let (bg, border, fg, role) = if default_btn && enabled {
        let b = if pressed {
            pal.accent_pressed
        } else if hover {
            pal.accent_hover
        } else {
            pal.accent
        };
        (b, b, pal.accent_ink, FontRole::UiBold)
    } else {
        let b = if !enabled {
            pal.box_disabled_bg
        } else if pressed {
            pal.pressed
        } else if hover {
            pal.button_hover
        } else {
            pal.button
        };
        let bd = if !enabled {
            pal.button_border_disabled
        } else if hover {
            pal.button_border_hover
        } else {
            pal.button_border
        };
        let f = if enabled { pal.text } else { pal.text_disabled };
        (b, bd, f, FontRole::UiRegular)
    };
    fill_rounded_rect_bordered(surf, r, rx, bg, border, if default_btn && enabled { 0 } else { b1 });
    let shown = text.elide_right(label, (r.w - px(10.0, scale)).max(16), font_px, scale, role);
    let tw = text.measure_width(&shown, font_px, scale, role);
    let tx = r.x + ((r.w - tw) / 2).max(px(5.0, scale));
    draw_text_vcenter(surf, text, &shown, tx, r.y, r.h, font_px, scale, role, fg);
}

#[allow(clippy::too_many_arguments)]
fn draw_danger_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    label: &str,
    enabled: bool,
    hover: bool,
    pressed: bool,
) {
    let rx = pal.radius(6.0, scale);
    let (bg, border, fg) = if !enabled {
        (pal.box_disabled_bg, pal.button_border_disabled, pal.text_disabled)
    } else if pressed {
        (pal.warn, pal.warn, (0xff, 0xff, 0xff))
    } else if hover {
        (mix_rgb(pal.danger_bg, pal.warn, 0.22), pal.warn, pal.warn)
    } else {
        (pal.danger_bg, pal.danger_border, pal.warn)
    };
    fill_rounded_rect_bordered(surf, r, rx, bg, border, b1);
    let shown = text.elide_right(label, (r.w - px(10.0, scale)).max(16), 11.5, scale, FontRole::UiBold);
    let tw = text.measure_width(&shown, 11.5, scale, FontRole::UiBold);
    let tx = r.x + ((r.w - tw) / 2).max(px(5.0, scale));
    draw_text_vcenter(surf, text, &shown, tx, r.y, r.h, 11.5, scale, FontRole::UiBold, fg);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_checkbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    label: &str,
    checked: bool,
    enabled: bool,
    hover: bool,
) {
    let box_sz = px(15.0, scale);
    let by = r.y + (r.h - box_sz) / 2;
    let br = Rect::new(r.x, by, box_sz, box_sz);
    let (fill, border, check_col) = if !enabled {
        (
            if checked { pal.box_disabled } else { pal.box_disabled_bg },
            pal.box_disabled,
            pal.window,
        )
    } else if checked {
        let fill = if hover { pal.accent_hover } else { pal.accent };
        (fill, pal.accent, nfua_common_rs::theme::contrast_ink(fill))
    } else {
        (
            pal.box_ctrl_bg,
            if hover { pal.accent } else { pal.box_border },
            pal.accent_ink,
        )
    };
    fill_rounded_rect_bordered(surf, br, pal.radius(4.0, scale), fill, border, b1);
    if checked {
        draw_checkmark(surf, br.x, br.y, box_sz, (scale * 1.8).max(1.5), check_col);
    }
    let fg = if enabled { pal.text } else { pal.text_disabled };
    let tx = r.x + box_sz + px(8.0, scale);
    let avail = (r.x + r.w - tx).max(20);
    let shown = text.elide_right(label, avail, 12.0, scale, FontRole::UiRegular);
    draw_text_vcenter(surf, text, &shown, tx, r.y, r.h, 12.0, scale, FontRole::UiRegular, fg);
}

fn draw_checkmark(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, stroke: f32, rgb: Rgb) {
    let x0 = x as f32 + sz as f32 * 0.22;
    let y0 = y as f32 + sz as f32 * 0.52;
    let x1 = x as f32 + sz as f32 * 0.43;
    let y1 = y as f32 + sz as f32 * 0.72;
    let x2 = x as f32 + sz as f32 * 0.78;
    let y2 = y as f32 + sz as f32 * 0.28;
    draw_line_aa(surf, x0, y0, x1, y1, stroke, rgb);
    draw_line_aa(surf, x1, y1, x2, y2, stroke, rgb);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_radio(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    label: &str,
    checked: bool,
    enabled: bool,
    hover: bool,
) {
    let sz = px(15.0, scale);
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let cx = r.x as f32 + sz as f32 * 0.5;
    let rad = sz as f32 * 0.5;
    let border = if !enabled {
        pal.box_disabled
    } else if checked || hover {
        pal.accent
    } else {
        pal.box_border
    };
    let bg = if enabled { pal.box_ctrl_bg } else { pal.box_disabled_bg };
    fill_circle_aa(surf, cx, cy, rad, bg);
    stroke_circle_aa(surf, cx, cy, rad, (b1 as f32 * 1.2).max(1.2), border);
    if checked {
        fill_circle_aa(
            surf,
            cx,
            cy,
            (rad - scale * 3.5).max(2.5),
            if enabled { pal.accent } else { pal.box_disabled },
        );
    }
    let fg = if enabled { pal.text } else { pal.text_disabled };
    let tx = r.x + sz + px(8.0, scale);
    draw_text_vcenter(surf, text, label, tx, r.y, r.h, 12.0, scale, FontRole::UiRegular, fg);
}

/// Draw modern rounded spinbox with crisp stepper buttons.
/// Returns `(up_button_rect, down_button_rect)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_spinbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    val_text: &str,
    enabled: bool,
    focused: bool,
    up_hover: bool,
    dn_hover: bool,
    up_pressed: bool,
    dn_pressed: bool,
) -> (Rect, Rect) {
    let rx = pal.radius(6.0, scale);
    let bw = px(22.0, scale);
    let bg = if enabled { pal.field } else { pal.box_disabled_bg };
    let border = if focused && enabled {
        pal.field_border_focus
    } else if !enabled {
        pal.button_border_disabled
    } else {
        pal.field_border
    };
    fill_rounded_rect_bordered(surf, r, rx, bg, border, b1);

    let bx = r.x + r.w - bw;
    let half_h = r.h / 2;
    let up_r = Rect::new(bx, r.y, bw, half_h);
    let dn_r = Rect::new(bx, r.y + half_h, bw, r.h - half_h);

    let up_bg = if !enabled {
        bg
    } else if up_pressed {
        pal.pressed
    } else if up_hover {
        pal.button_hover
    } else {
        pal.button
    };
    let dn_bg = if !enabled {
        bg
    } else if dn_pressed {
        pal.pressed
    } else if dn_hover {
        pal.button_hover
    } else {
        pal.button
    };
    if enabled && (up_hover || up_pressed) {
        let ir = Rect::new(
            up_r.x + b1 * 2,
            up_r.y + b1 * 2,
            (up_r.w - b1 * 4).max(2),
            (up_r.h - b1 * 3).max(2),
        );
        fill_rounded_rect(surf, ir, pal.radius(3.0, scale), up_bg);
    }
    if enabled && (dn_hover || dn_pressed) {
        let ir = Rect::new(
            dn_r.x + b1 * 2,
            dn_r.y + b1,
            (dn_r.w - b1 * 4).max(2),
            (dn_r.h - b1 * 3).max(2),
        );
        fill_rounded_rect(surf, ir, pal.radius(3.0, scale), dn_bg);
    }

    let div_col = if enabled { pal.line } else { pal.button_border_disabled };
    surf.fill_rect(bx, r.y + b1, b1, (r.h - b1 * 2).max(1), div_col);
    surf.fill_rect(bx, r.y + half_h, bw - b1, b1, div_col);

    let tri_h = px(4.0, scale).max(3);
    let arrow_col = if enabled { pal.text } else { pal.text_disabled };
    draw_solid_triangle_v(surf, up_r.x + up_r.w / 2, up_r.y + (up_r.h - tri_h) / 2, tri_h, true, arrow_col);
    draw_solid_triangle_v(surf, dn_r.x + dn_r.w / 2, dn_r.y + (dn_r.h - tri_h) / 2 + b1, tri_h, false, arrow_col);

    let fg = if enabled { pal.field_text } else { pal.text_disabled };
    let shown = text.elide_right(val_text, (r.w - bw - px(14.0, scale)).max(16), 12.0, scale, FontRole::UiRegular);
    draw_text_vcenter(surf, text, &shown, r.x + px(8.0, scale), r.y, r.h, 12.0, scale, FontRole::UiRegular, fg);
    // Re-stroke rounded outline cleanly over inner fills
    stroke_rounded_rect(surf, r, rx, b1, border);
    (up_r, dn_r)
}

fn draw_solid_triangle_v(surf: &mut ShmSurface, cx: i32, top_y: i32, h: i32, up: bool, rgb: Rgb) {
    for row in 0..h {
        let k = if up { row } else { h - 1 - row };
        let w = 2 * (k + 1);
        surf.fill_rect(cx - k - 1, top_y + row, w, 1, rgb);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_combobox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    val_text: &str,
    enabled: bool,
    hover: bool,
) {
    let bg = if enabled { pal.field } else { pal.box_disabled_bg };
    let border = if !enabled {
        pal.button_border_disabled
    } else if hover {
        pal.button_border_hover
    } else {
        pal.field_border
    };
    fill_rounded_rect_bordered(surf, r, pal.radius(6.0, scale), bg, border, b1);
    let fg = if enabled { pal.field_text } else { pal.text_disabled };
    let arrow_w = px(20.0, scale);
    let shown = text.elide_right(val_text, (r.w - arrow_w - px(12.0, scale)).max(16), 11.5, scale, FontRole::UiRegular);
    draw_text_vcenter(surf, text, &shown, r.x + px(8.0, scale), r.y, r.h, 11.5, scale, FontRole::UiRegular, fg);
    draw_icon_chevron_down(
        surf,
        r.x + r.w - arrow_w / 2 - px(2.0, scale),
        r.y + r.h / 2,
        px(7.0, scale),
        if enabled { pal.text_dim } else { pal.text_disabled },
        (scale * 1.3).max(1.2),
    );
}

#[allow(clippy::too_many_arguments)]
pub fn draw_text_input(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    val: &str,
    password_mask: bool,
    focused: bool,
) {
    draw_text_input_placeholder(surf, text, pal, scale, b1, r, val, "", password_mask, focused);
}

#[allow(clippy::too_many_arguments)]
fn draw_text_input_placeholder(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    val: &str,
    placeholder: &str,
    password_mask: bool,
    focused: bool,
) {
    let border = if focused { pal.field_border_focus } else { pal.field_border };
    let stroke = if focused { (b1 * 2).min(px(2.0, scale)).max(1) } else { b1 };
    fill_rounded_rect_bordered(surf, r, pal.radius(6.0, scale), pal.field, border, stroke);
    let tx = r.x + px(8.0, scale);
    let max_w = (r.w - px(16.0, scale)).max(10);
    if val.is_empty() && !placeholder.is_empty() {
        let shown = text.elide_right(placeholder, max_w, 11.5, scale, FontRole::UiRegular);
        draw_text_vcenter(surf, text, &shown, tx, r.y, r.h, 11.5, scale, FontRole::UiRegular, pal.text_disabled);
        if focused {
            surf.fill_rect(tx, r.y + px(5.0, scale), b1.max(1), (r.h - px(10.0, scale)).max(4), pal.field_text);
        }
        return;
    }
    let bullets;
    let display: &str = if password_mask {
        bullets = "•".repeat(val.chars().count());
        &bullets
    } else {
        val
    };
    let mut shown = text.elide_right(display, max_w, 11.5, scale, FontRole::UiRegular);
    draw_text_vcenter(surf, text, &shown, tx, r.y, r.h, 11.5, scale, FontRole::UiRegular, pal.field_text);
    if focused {
        let cw = text.measure_width(&shown, 11.5, scale, FontRole::UiRegular);
        let cx = (tx + cw).min(r.x + r.w - px(6.0, scale));
        surf.fill_rect(cx, r.y + px(5.0, scale), b1.max(1), (r.h - px(10.0, scale)).max(4), pal.field_text);
    }
    // A shown password must not linger in a freed buffer.
    crate::secret::wipe_string(&mut shown);
}

#[allow(clippy::too_many_arguments)]
fn draw_search_input<F: FnMut(Rect)>(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    b1: i32,
    r: Rect,
    val: &str,
    placeholder: &str,
    focused: bool,
    clear_hover: bool,
    mut on_clear_rect: F,
) {
    let border = if focused { pal.field_border_focus } else { pal.field_border };
    let stroke = if focused { (b1 * 2).min(px(2.0, scale)).max(1) } else { b1 };
    fill_rounded_rect_bordered(surf, r, pal.radius(6.0, scale), pal.field, border, stroke);

    let ic_sz = px(12.0, scale);
    draw_icon_search(
        surf,
        r.x + px(14.0, scale),
        r.y + r.h / 2,
        ic_sz,
        if focused { pal.accent } else { pal.text_dim },
        (scale * 1.3).max(1.2),
    );

    let tx = r.x + px(26.0, scale);
    let clr_w = if val.is_empty() { 0 } else { px(22.0, scale) };
    let max_w = (r.x + r.w - tx - clr_w - px(8.0, scale)).max(16);

    if val.is_empty() {
        let shown = text.elide_right(placeholder, max_w, 11.5, scale, FontRole::UiRegular);
        draw_text_vcenter(surf, text, &shown, tx, r.y, r.h, 11.5, scale, FontRole::UiRegular, pal.text_disabled);
        if focused {
            surf.fill_rect(tx, r.y + px(5.0, scale), b1.max(1), (r.h - px(10.0, scale)).max(4), pal.field_text);
        }
    } else {
        let shown = text.elide_right(val, max_w, 11.5, scale, FontRole::UiRegular);
        draw_text_vcenter(surf, text, &shown, tx, r.y, r.h, 11.5, scale, FontRole::UiRegular, pal.field_text);
        if focused {
            let cw = text.measure_width(&shown, 11.5, scale, FontRole::UiRegular);
            let cx = (tx + cw).min(r.x + r.w - clr_w - px(4.0, scale));
            surf.fill_rect(cx, r.y + px(5.0, scale), b1.max(1), (r.h - px(10.0, scale)).max(4), pal.field_text);
        }
        let clr_r = Rect::new(r.x + r.w - clr_w - px(2.0, scale), r.y + px(3.0, scale), clr_w, r.h - px(6.0, scale));
        if clear_hover {
            fill_rounded_rect(surf, clr_r, pal.radius(4.0, scale), pal.hover);
        }
        surf.draw_x_mark(clr_r.x, clr_r.y, clr_r.w, clr_r.h, px(5.0, scale), b1.max(1), pal.text_dim);
        on_clear_rect(clr_r);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_vscrollbar(
    surf: &mut ShmSurface,
    pal: &Palette,
    scale: f32,
    r: Rect,
    scroll: i32,
    max_scroll: i32,
    viewport_h: i32,
    hover: bool,
) -> Option<VScrollbar> {
    let min_hit_w = (16.0 * scale).round().max(16.0) as i32;
    let sb = VScrollbar::compute(
        r.x,
        r.y,
        r.w,
        r.h,
        viewport_h,
        viewport_h + max_scroll,
        scroll,
        VScrollbar::min_thumb_px(r.w, r.h),
        min_hit_w,
    )?;
    surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
    let m = px(3.0, scale).max(2);
    let hw = (sb.track_w - m * 2).max(3);
    let hr = Rect::new(
        sb.track_x + m,
        sb.thumb_y + px(2.0, scale),
        hw,
        (sb.thumb_h - px(4.0, scale)).max(6),
    );
    fill_rounded_rect(
        surf,
        hr,
        hw / 2,
        if hover {
            pal.scroll_handle_hover
        } else {
            pal.scroll_handle
        },
    );
    Some(sb)
}

// =========================================================================
// Crisp Anti-Aliased Rounded Rect & Vector Drawing Engine
// =========================================================================

#[inline]
fn blend_px(buf: &mut [u8], stride: usize, size: (i32, i32), pos: (i32, i32), rgb: Rgb, alpha: f32) {
    let (bw, bh) = size;
    let (px, py) = pos;
    if px < 0 || py < 0 || px >= bw || py >= bh || alpha <= 0.002 {
        return;
    }
    let off = ((py as usize) * stride + px as usize) * 4;
    if off + 3 >= buf.len() {
        return;
    }
    if alpha >= 0.996 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
    } else {
        let a = (alpha * 255.0).round() as u32;
        let inv = 255 - a;
        buf[off] = ((rgb.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
        buf[off + 1] = ((rgb.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
        buf[off + 2] = ((rgb.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
        buf[off + 3] = 255;
    }
}

pub fn fill_rounded_rect(surf: &mut ShmSurface, r: Rect, rx: i32, fill: Rgb) {
    fill_rounded_rect_bordered(surf, r, rx, fill, fill, 0);
}

pub fn stroke_rounded_rect(surf: &mut ShmSurface, r: Rect, rx: i32, stroke: i32, border: Rgb) {
    if r.w <= 0 || r.h <= 0 || stroke <= 0 {
        return;
    }
    let rad = rx.clamp(0, (r.w / 2).min(r.h / 2));
    if rad == 0 {
        surf.stroke_rect(r.x, r.y, r.w, r.h, stroke, border);
        return;
    }
    let cr = (rad + stroke).min(r.w / 2).min(r.h / 2);
    // Straight edges
    surf.fill_rect(r.x + cr, r.y, (r.w - cr * 2).max(0), stroke, border);
    surf.fill_rect(r.x + cr, r.y + r.h - stroke, (r.w - cr * 2).max(0), stroke, border);
    surf.fill_rect(r.x, r.y + cr, stroke, (r.h - cr * 2).max(0), border);
    surf.fill_rect(r.x + r.w - stroke, r.y + cr, stroke, (r.h - cr * 2).max(0), border);

    // 4 AA corner squares
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let cx = r.x as f32 + r.w as f32 * 0.5;
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let rf = rad as f32;
    let hx = r.w as f32 * 0.5 - rf;
    let hy = r.h as f32 * 0.5 - rf;
    let sf = stroke as f32;
    let corners = [
        (r.x, r.x + cr, r.y, r.y + cr),
        (r.x + r.w - cr, r.x + r.w, r.y, r.y + cr),
        (r.x, r.x + cr, r.y + r.h - cr, r.y + r.h),
        (r.x + r.w - cr, r.x + r.w, r.y + r.h - cr, r.y + r.h),
    ];
    for (x0, x1, y0, y1) in corners {
        for py in y0.max(0)..y1.min(bh) {
            for px in x0.max(0)..x1.min(bw) {
                let qx = ((px as f32 + 0.5) - cx).abs() - hx;
                let qy = ((py as f32 + 0.5) - cy).abs() - hy;
                let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - rf;
                let outer = (0.5 - d).clamp(0.0, 1.0);
                let inner = (0.5 - (d + sf)).clamp(0.0, 1.0);
                let a = (outer - inner).clamp(0.0, 1.0);
                if a > 0.002 {
                    blend_px(buf, stride, (bw, bh), (px, py), border, a);
                }
            }
        }
    }
}

pub fn fill_rounded_rect_bordered(
    surf: &mut ShmSurface,
    r: Rect,
    rx: i32,
    fill: Rgb,
    border: Rgb,
    stroke: i32,
) {
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    let rad = rx.clamp(0, (r.w / 2).min(r.h / 2));
    if rad == 0 {
        surf.fill_rect(r.x, r.y, r.w, r.h, fill);
        if stroke > 0 {
            surf.stroke_rect(r.x, r.y, r.w, r.h, stroke, border);
        }
        return;
    }
    let st = stroke.max(0);
    let cr = (rad + st).min(r.w / 2).min(r.h / 2);

    // Fast straight middle bands (zero overlap with corner squares)
    let mid_w = (r.w - cr * 2).max(0);
    let mid_h = (r.h - cr * 2).max(0);
    if mid_w > 0 && cr > 0 {
        if st > 0 {
            surf.fill_rect(r.x + cr, r.y, mid_w, st.min(cr), border);
            surf.fill_rect(r.x + cr, r.y + r.h - st.min(cr), mid_w, st.min(cr), border);
        }
        let inner_cap = (cr - st).max(0);
        if inner_cap > 0 {
            surf.fill_rect(r.x + cr, r.y + st, mid_w, inner_cap, fill);
            surf.fill_rect(r.x + cr, r.y + r.h - cr, mid_w, inner_cap, fill);
        }
    }
    if mid_h > 0 {
        if st > 0 {
            surf.fill_rect(r.x, r.y + cr, st.min(r.w), mid_h, border);
            surf.fill_rect(r.x + r.w - st.min(r.w), r.y + cr, st.min(r.w), mid_h, border);
        }
        let inner_w = (r.w - st * 2).max(0);
        if inner_w > 0 {
            surf.fill_rect(r.x + st, r.y + cr, inner_w, mid_h, fill);
        }
    }

    // 4 AA corner squares
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let cx = r.x as f32 + r.w as f32 * 0.5;
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let rf = rad as f32;
    let hx = r.w as f32 * 0.5 - rf;
    let hy = r.h as f32 * 0.5 - rf;
    let sf = st as f32;
    let corners = [
        (r.x, r.x + cr, r.y, r.y + cr),
        (r.x + r.w - cr, r.x + r.w, r.y, r.y + cr),
        (r.x, r.x + cr, r.y + r.h - cr, r.y + r.h),
        (r.x + r.w - cr, r.x + r.w, r.y + r.h - cr, r.y + r.h),
    ];
    for (x0, x1, y0, y1) in corners {
        for py in y0.max(0)..y1.min(bh) {
            for px in x0.max(0)..x1.min(bw) {
                let qx = ((px as f32 + 0.5) - cx).abs() - hx;
                let qy = ((py as f32 + 0.5) - cy).abs() - hy;
                let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - rf;
                let outer = (0.5 - d).clamp(0.0, 1.0);
                if outer <= 0.002 {
                    continue;
                }
                if st == 0 {
                    blend_px(buf, stride, (bw, bh), (px, py), fill, outer);
                } else {
                    let inner = (0.5 - (d + sf)).clamp(0.0, 1.0);
                    let col = if inner >= 0.996 {
                        fill
                    } else if inner <= 0.004 {
                        border
                    } else {
                        mix_rgb(border, fill, inner)
                    };
                    blend_px(buf, stride, (bw, bh), (px, py), col, outer);
                }
            }
        }
    }
}

fn fill_circle_aa(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let x0 = ((cx - r - 1.5).floor() as i32).max(0);
    let x1 = ((cx + r + 1.5).ceil() as i32).min(bw);
    let y0 = ((cy - r - 1.5).floor() as i32).max(0);
    let y1 = ((cy + r + 1.5).ceil() as i32).min(bh);
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = dx.hypot(dy);
            let a = (r + 0.5 - dist).clamp(0.0, 1.0);
            if a > 0.002 {
                blend_px(buf, stride, (bw, bh), (px, py), rgb, a);
            }
        }
    }
}

fn stroke_circle_aa(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, thick: f32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let half = thick * 0.5;
    let outer_r = r + half;
    let x0 = ((cx - outer_r - 1.5).floor() as i32).max(0);
    let x1 = ((cx + outer_r + 1.5).ceil() as i32).min(bw);
    let y0 = ((cy - outer_r - 1.5).floor() as i32).max(0);
    let y1 = ((cy + outer_r + 1.5).ceil() as i32).min(bh);
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx.hypot(dy) - r).abs();
            let a = (half + 0.5 - dist).clamp(0.0, 1.0);
            if a > 0.002 {
                blend_px(buf, stride, (bw, bh), (px, py), rgb, a);
            }
        }
    }
}

fn draw_line_aa(surf: &mut ShmSurface, x0: f32, y0: f32, x1: f32, y1: f32, thick: f32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let half = (thick * 0.5).max(0.5);
    let pad = half + 1.5;
    let min_x = ((x0.min(x1) - pad).floor() as i32).max(0);
    let max_x = ((x0.max(x1) + pad).ceil() as i32).min(bw);
    let min_y = ((y0.min(y1) - pad).floor() as i32).max(0);
    let max_y = ((y0.max(y1) + pad).ceil() as i32).min(bh);
    let vx = x1 - x0;
    let vy = y1 - y0;
    let len2 = vx * vx + vy * vy;
    for py in min_y..max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..max_x {
            let fx = px as f32 + 0.5;
            let t = if len2 < 1e-6 {
                0.0
            } else {
                (((fx - x0) * vx + (fy - y0) * vy) / len2).clamp(0.0, 1.0)
            };
            let dx = fx - (x0 + t * vx);
            let dy = fy - (y0 + t * vy);
            let dist = dx.hypot(dy);
            let a = (half + 0.5 - dist).clamp(0.0, 1.0);
            if a > 0.002 {
                blend_px(buf, stride, (bw, bh), (px, py), rgb, a);
            }
        }
    }
}

fn draw_polyline_aa(surf: &mut ShmSurface, pts: &[(f32, f32)], closed: bool, thick: f32, rgb: Rgb) {
    if pts.len() < 2 {
        return;
    }
    for w in pts.windows(2) {
        draw_line_aa(surf, w[0].0, w[0].1, w[1].0, w[1].1, thick, rgb);
    }
    if closed {
        let a = pts[pts.len() - 1];
        let b = pts[0];
        draw_line_aa(surf, a.0, a.1, b.0, b.1, thick, rgb);
    }
}

// =========================================================================
// Crisp Vector Micro-Icons
// =========================================================================

fn draw_shield_outline(surf: &mut ShmSurface, cx: i32, cy: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fcx = cx as f32;
    let fcy = cy as f32;
    let r = sz as f32 * 0.46;
    let pts = [
        (fcx, fcy - r),
        (fcx + r * 0.85, fcy - r * 0.58),
        (fcx + r * 0.80, fcy + r * 0.14),
        (fcx + r * 0.42, fcy + r * 0.68),
        (fcx, fcy + r),
        (fcx - r * 0.42, fcy + r * 0.68),
        (fcx - r * 0.80, fcy + r * 0.14),
        (fcx - r * 0.85, fcy - r * 0.58),
    ];
    draw_polyline_aa(surf, &pts, true, stroke, rgb);
}

fn draw_icon_shield_check(surf: &mut ShmSurface, cx: i32, cy: i32, sz: i32, rgb: Rgb, stroke: f32) {
    draw_shield_outline(surf, cx, cy, sz, rgb, stroke);
    let fcx = cx as f32;
    let fcy = cy as f32;
    let r = sz as f32 * 0.46;
    let p0 = (fcx - r * 0.36, fcy + r * 0.02);
    let p1 = (fcx - r * 0.08, fcy + r * 0.30);
    let p2 = (fcx + r * 0.40, fcy - r * 0.24);
    draw_line_aa(surf, p0.0, p0.1, p1.0, p1.1, stroke, rgb);
    draw_line_aa(surf, p1.0, p1.1, p2.0, p2.1, stroke, rgb);
}

fn draw_icon_shield_alert(surf: &mut ShmSurface, cx: i32, cy: i32, sz: i32, rgb: Rgb, stroke: f32) {
    draw_shield_outline(surf, cx, cy, sz, rgb, stroke);
    let fcx = cx as f32;
    let fcy = cy as f32;
    let r = sz as f32 * 0.46;
    draw_line_aa(surf, fcx, fcy - r * 0.34, fcx, fcy + r * 0.12, stroke * 1.05, rgb);
    fill_circle_aa(surf, fcx, fcy + r * 0.42, (stroke * 0.62).max(1.2), rgb);
}

fn draw_icon_sync(surf: &mut ShmSurface, cx: i32, cy: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fcx = cx as f32;
    let fcy = cy as f32;
    let r = sz as f32 * 0.36;
    // Two opposing arcs approximated cleanly with polylines
    let mut top_arc = Vec::new();
    let mut bot_arc = Vec::new();
    for i in 0..=8 {
        let a1 = std::f32::consts::PI * (1.15 + 0.72 * (i as f32 / 8.0));
        top_arc.push((fcx + r * a1.cos(), fcy + r * a1.sin()));
        let a2 = std::f32::consts::PI * (0.15 + 0.72 * (i as f32 / 8.0));
        bot_arc.push((fcx + r * a2.cos(), fcy + r * a2.sin()));
    }
    draw_polyline_aa(surf, &top_arc, false, stroke, rgb);
    draw_polyline_aa(surf, &bot_arc, false, stroke, rgb);
    let ah = r * 0.42;
    if let Some(&(ex, ey)) = top_arc.last() {
        draw_line_aa(surf, ex, ey, ex - ah, ey - ah * 0.2, stroke, rgb);
        draw_line_aa(surf, ex, ey, ex + ah * 0.15, ey - ah, stroke, rgb);
    }
    if let Some(&(ex, ey)) = bot_arc.last() {
        draw_line_aa(surf, ex, ey, ex + ah, ey + ah * 0.2, stroke, rgb);
        draw_line_aa(surf, ex, ey, ex - ah * 0.15, ey + ah, stroke, rgb);
    }
}

fn draw_icon_folder(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fx = x as f32;
    let fy = y as f32;
    let s = sz as f32;
    let pts = [
        (fx + s * 0.08, fy + s * 0.22),
        (fx + s * 0.38, fy + s * 0.22),
        (fx + s * 0.48, fy + s * 0.34),
        (fx + s * 0.92, fy + s * 0.34),
        (fx + s * 0.92, fy + s * 0.84),
        (fx + s * 0.08, fy + s * 0.84),
    ];
    draw_polyline_aa(surf, &pts, true, stroke, rgb);
}

fn draw_icon_file(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fx = x as f32;
    let fy = y as f32;
    let s = sz as f32;
    let pts = [
        (fx + s * 0.20, fy + s * 0.10),
        (fx + s * 0.62, fy + s * 0.10),
        (fx + s * 0.84, fy + s * 0.32),
        (fx + s * 0.84, fy + s * 0.90),
        (fx + s * 0.20, fy + s * 0.90),
    ];
    draw_polyline_aa(surf, &pts, true, stroke, rgb);
    draw_line_aa(surf, fx + s * 0.60, fy + s * 0.12, fx + s * 0.60, fy + s * 0.33, stroke * 0.9, rgb);
    draw_line_aa(surf, fx + s * 0.60, fy + s * 0.33, fx + s * 0.82, fy + s * 0.33, stroke * 0.9, rgb);
}

fn draw_icon_clock(surf: &mut ShmSurface, cx: i32, cy: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fcx = cx as f32;
    let fcy = cy as f32;
    let r = sz as f32 * 0.42;
    stroke_circle_aa(surf, fcx, fcy, r, stroke, rgb);
    draw_line_aa(surf, fcx, fcy, fcx, fcy - r * 0.56, stroke, rgb);
    draw_line_aa(surf, fcx, fcy, fcx + r * 0.46, fcy + r * 0.22, stroke, rgb);
}

fn draw_icon_restore(surf: &mut ShmSurface, cx: i32, cy: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fcx = cx as f32;
    let fcy = cy as f32;
    let r = sz as f32 * 0.38;
    let mut arc = Vec::new();
    // 260-degree arc ending at upper-left for counter-clockwise restore arrow
    for i in 0..=14 {
        let ang = std::f32::consts::PI * (-0.75 + 1.45 * (i as f32 / 14.0));
        arc.push((fcx + r * ang.cos(), fcy + r * ang.sin()));
    }
    draw_polyline_aa(surf, &arc, false, stroke, rgb);
    if let Some(&(sx, sy)) = arc.first() {
        let ah = r * 0.48;
        draw_line_aa(surf, sx, sy, sx + ah, sy - ah * 0.12, stroke, rgb);
        draw_line_aa(surf, sx, sy, sx - ah * 0.10, sy - ah, stroke, rgb);
    }
}

fn draw_icon_layers(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fx = x as f32;
    let fy = y as f32;
    let s = sz as f32;
    let top = [
        (fx + s * 0.50, fy + s * 0.12),
        (fx + s * 0.90, fy + s * 0.34),
        (fx + s * 0.50, fy + s * 0.56),
        (fx + s * 0.10, fy + s * 0.34),
    ];
    draw_polyline_aa(surf, &top, true, stroke, rgb);
    let mid = [
        (fx + s * 0.12, fy + s * 0.54),
        (fx + s * 0.50, fy + s * 0.74),
        (fx + s * 0.88, fy + s * 0.54),
    ];
    draw_polyline_aa(surf, &mid, false, stroke, rgb);
    let bot = [
        (fx + s * 0.12, fy + s * 0.72),
        (fx + s * 0.50, fy + s * 0.90),
        (fx + s * 0.88, fy + s * 0.72),
    ];
    draw_polyline_aa(surf, &bot, false, stroke, rgb);
}

fn draw_icon_drive(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fx = x as f32;
    let fy = y as f32;
    let s = sz as f32;
    let pts = [
        (fx + s * 0.16, fy + s * 0.22),
        (fx + s * 0.84, fy + s * 0.22),
        (fx + s * 0.94, fy + s * 0.58),
        (fx + s * 0.94, fy + s * 0.82),
        (fx + s * 0.06, fy + s * 0.82),
        (fx + s * 0.06, fy + s * 0.58),
    ];
    draw_polyline_aa(surf, &pts, true, stroke, rgb);
    draw_line_aa(surf, fx + s * 0.10, fy + s * 0.58, fx + s * 0.90, fy + s * 0.58, stroke, rgb);
    fill_circle_aa(surf, fx + s * 0.76, fy + s * 0.70, (stroke * 0.85).max(1.2), rgb);
}

fn draw_icon_sliders(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fx = x as f32;
    let fy = y as f32;
    let s = sz as f32;
    let y1 = fy + s * 0.30;
    let y2 = fy + s * 0.70;
    draw_line_aa(surf, fx + s * 0.10, y1, fx + s * 0.90, y1, stroke, rgb);
    draw_line_aa(surf, fx + s * 0.10, y2, fx + s * 0.90, y2, stroke, rgb);
    fill_circle_aa(surf, fx + s * 0.34, y1, s * 0.13, rgb);
    fill_circle_aa(surf, fx + s * 0.68, y2, s * 0.13, rgb);
}

fn draw_icon_search(surf: &mut ShmSurface, cx: i32, cy: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fcx = cx as f32 - sz as f32 * 0.08;
    let fcy = cy as f32 - sz as f32 * 0.08;
    let r = sz as f32 * 0.32;
    stroke_circle_aa(surf, fcx, fcy, r, stroke, rgb);
    let h0 = r * 0.72;
    let h1 = r * 1.45;
    draw_line_aa(surf, fcx + h0, fcy + h0, fcx + h1, fcy + h1, stroke * 1.1, rgb);
}

fn draw_icon_chevron_right(surf: &mut ShmSurface, cx: i32, cy: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fcx = cx as f32;
    let fcy = cy as f32;
    let h = sz as f32 * 0.42;
    let w = sz as f32 * 0.25;
    draw_line_aa(surf, fcx - w, fcy - h, fcx + w, fcy, stroke, rgb);
    draw_line_aa(surf, fcx + w, fcy, fcx - w, fcy + h, stroke, rgb);
}

fn draw_icon_home_profile(surf: &mut ShmSurface, cx: i32, cy: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fcx = cx as f32;
    let fcy = cy as f32;
    let r = sz as f32 * 0.44;
    let roof = [
        (fcx - r, fcy - r * 0.05),
        (fcx, fcy - r * 0.90),
        (fcx + r, fcy - r * 0.05),
    ];
    draw_polyline_aa(surf, &roof, false, stroke, rgb);
    let walls = [
        (fcx - r * 0.72, fcy - r * 0.25),
        (fcx - r * 0.72, fcy + r * 0.85),
        (fcx + r * 0.72, fcy + r * 0.85),
        (fcx + r * 0.72, fcy - r * 0.25),
    ];
    draw_polyline_aa(surf, &walls, false, stroke, rgb);
    let door = [
        (fcx - r * 0.24, fcy + r * 0.85),
        (fcx - r * 0.24, fcy + r * 0.22),
        (fcx + r * 0.24, fcy + r * 0.22),
        (fcx + r * 0.24, fcy + r * 0.85),
    ];
    draw_polyline_aa(surf, &door, false, stroke * 0.9, rgb);
}

fn draw_icon_chevron_down(surf: &mut ShmSurface, cx: i32, cy: i32, sz: i32, rgb: Rgb, stroke: f32) {
    let fcx = cx as f32;
    let fcy = cy as f32;
    let w = sz as f32 * 0.42;
    let h = sz as f32 * 0.24;
    draw_line_aa(surf, fcx - w, fcy - h, fcx, fcy + h, stroke, rgb);
    draw_line_aa(surf, fcx, fcy + h, fcx + w, fcy - h, stroke, rgb);
}
