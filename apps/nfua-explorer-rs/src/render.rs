//! Pixel-perfect 1:1 NFUA File Explorer MIT-SHM renderer and hit-testing layout.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use nfua_common_rs::filmstrip;
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::paths;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;
use nfua_ui::widgets::{self, WidgetState};

use crate::archive_fs;
use crate::fs_ops::{self, DirEntryItem, DriveInfo, SortBy, ViewMode};
use crate::icons::ExplorerIcons;
use crate::status_info;
use crate::theme_pal::{ExplorerPalette, FramesSettings, Rgb};

/// Corner radius (logical px) of Modern address / search / filter fields.
const MODERN_FIELD_R: i32 = 8;

/// Scrollbar thumb: Classic = flat rect; Modern = rounded, slimmer pill.
fn draw_thumb(surf: &mut ShmSurface, pal: &ExplorerPalette, x: i32, y: i32, w: i32, h: i32, col: Rgb) {
    if pal.modern {
        let iw = (w - w / 3).max(2);
        widgets::draw_hover_pill(surf, x + (w - iw) / 2, y + 1, iw, (h - 2).max(iw), col, 999, 1.0);
    } else {
        surf.fill_rect(x, y, w, h, col);
    }
}

pub fn sp(logical: i32, scale: f32) -> i32 {
    ((logical as f32) * scale).round() as i32
}

#[derive(Debug, Clone)]
pub struct HitRect {
    pub id: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl HitRect {
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// Resolve a sidebar special-section label (`"qa"`, `"recent"`, `"pc"`, `"net"`, `"trash"`)
/// for an explicit BCP-47 `lang` tag, preserving `"My PC"` / `"Quick access"` / `"Recycle Bin"`
/// in English (`"en"`) for full compatibility with existing tests.
pub fn sidebar_special_label_for(lang: &str, kind: &str) -> &'static str {
    let resolved = i18n::resolve_locale(lang).code;
    if resolved == "en" {
        return match kind {
            "qa" => "Fast Access",
            "recent" => "Recent files",
            "pc" => "My PC",
            "net" => "Network",
            "trash" => "Recycle Bin",
            _ => "",
        };
    }
    match kind {
        "qa" => i18n::t_for(resolved, MsgKey::Home),
        "recent" => i18n::t_for(resolved, MsgKey::Recent),
        "pc" => i18n::t_for(resolved, MsgKey::ThisComputer),
        "net" => i18n::t_for(resolved, MsgKey::Network),
        "trash" => i18n::t_for(resolved, MsgKey::Trash),
        _ => "",
    }
}

/// Active-locale wrapper around [`sidebar_special_label_for`].
pub fn sidebar_special_label(kind: &str) -> &'static str {
    sidebar_special_label_for(&i18n::active_locale(), kind)
}

/// Resolve the display label for a pinned sidebar directory for an explicit `lang` tag
/// and explicit `home` directory, translating standard folders (`Home`, `Desktop`,
/// `Documents`, `Downloads`, `Pictures`, `Music`, `Videos`) via [`i18n::t_for`].
pub fn sidebar_pin_label_for(lang: &str, path: &Path, home: &Path) -> String {
    if path == home {
        return i18n::t_for(lang, MsgKey::Home).to_string();
    }
    if path == home.join("Desktop") {
        return i18n::t_for(lang, MsgKey::Desktop).to_string();
    }
    if path == home.join("Documents") {
        return i18n::t_for(lang, MsgKey::Documents).to_string();
    }
    if path == home.join("Downloads") {
        return i18n::t_for(lang, MsgKey::Downloads).to_string();
    }
    if path == home.join("Pictures") {
        return i18n::t_for(lang, MsgKey::Pictures).to_string();
    }
    if path == home.join("Music") {
        return i18n::t_for(lang, MsgKey::Music).to_string();
    }
    if path == home.join("Videos") {
        return i18n::t_for(lang, MsgKey::Videos).to_string();
    }
    let resolved = i18n::resolve_locale(lang).code;
    let fallback = if resolved == "en" {
        "Folder"
    } else {
        i18n::tr_locale(resolved, "Folder")
    };
    path.file_name()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| fallback.to_owned())
}

/// Active-locale wrapper around [`sidebar_pin_label_for`] using the user's home dir.
pub fn sidebar_pin_label(path: &Path) -> String {
    sidebar_pin_label_for(&i18n::active_locale(), path, &paths::home_dir())
}

pub fn menubar_tab_display(tname: &str) -> &str {
    if i18n::active_locale() == "en" {
        return tname;
    }
    match tname {
        "File" => i18n::tr("File"),
        "Home" => i18n::tr("Home"),
        "Computer" => i18n::tr("Computer"),
        "Share" => i18n::tr("Share"),
        "View" => i18n::tr("View"),
        _ => tname,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    ThisPc,
    QuickAccess,
    Recent,
    Network,
    /// One computer on the network, showing its shared folders (`\\\\host`).
    NetworkHost(String),
    Trash,
    Dir(PathBuf),
    Search {
        scope: Option<PathBuf>,
        query: String,
    },
    Archive {
        archive_path: PathBuf,
        inner_dir: String,
    },
}

impl Location {
    pub fn as_dir(&self) -> Option<&PathBuf> {
        match self {
            Self::Dir(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_archive(&self) -> Option<(&PathBuf, &str)> {
        match self {
            Self::Archive { archive_path, inner_dir } => Some((archive_path, inner_dir.as_str())),
            _ => None,
        }
    }

    /// The location of `entry`, a folder listed in `self`.
    pub fn folder_of_entry(&self, entry: &DirEntryItem) -> Self {
        match (self, &entry.archive_member) {
            (Self::Archive { archive_path, .. }, Some(member)) => Self::Archive {
                archive_path: archive_path.clone(),
                inner_dir: member.clone(),
            },
            _ => Self::Dir(entry.path.clone()),
        }
    }

    /// Text for the address bar; typing it again leads back here.
    pub fn address_text(&self) -> String {
        match self {
            Self::Dir(p) => p.display().to_string(),
            Self::Archive { archive_path, inner_dir } => {
                archive_fs::display_address(archive_path, inner_dir).display().to_string()
            }
            Self::NetworkHost(h) => format!("\\\\{h}"),
            _ => self.title(),
        }
    }

    /// Folders open in place in the Details view.
    pub fn has_tree(&self) -> bool {
        matches!(self, Self::Dir(_) | Self::Archive { .. })
    }

    pub fn is_search(&self) -> bool {
        matches!(self, Self::Search { .. })
    }

    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::ThisPc => "pc",
            Self::QuickAccess => "qa",
            Self::Recent => "recent",
            Self::Network => "net",
            Self::NetworkHost(_) => "nethost",
            Self::Trash => "trash",
            Self::Dir(_) => "dir",
            Self::Search { .. } => "search",
            Self::Archive { .. } => "zip",
        }
    }

    pub fn title(&self) -> String {
        match self {
            Self::ThisPc => sidebar_special_label("pc").into(),
            Self::QuickAccess => sidebar_special_label("qa").into(),
            Self::Recent => sidebar_special_label("recent").into(),
            Self::Network => sidebar_special_label("net").into(),
            Self::NetworkHost(h) => crate::netdisc::friendly_host(h),
            Self::Trash => sidebar_special_label("trash").into(),
            Self::Dir(p) => {
                if p == Path::new("/") {
                    format!("{} (C:)", i18n::tr("Local Disk"))
                } else {
                    p.file_name()
                        .and_then(|s| s.to_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| p.display().to_string())
                }
            }
            Self::Search { scope, query } => {
                let pc_lbl = sidebar_special_label("pc");
                let where_lbl = scope
                    .as_ref()
                    .and_then(|p| p.file_name().and_then(|s| s.to_str()))
                    .unwrap_or(pc_lbl);
                if i18n::active_locale() == "en" {
                    if query.trim().is_empty() {
                        format!("Search Results in {where_lbl}")
                    } else {
                        format!("Search Results in {where_lbl}: {}", query.trim())
                    }
                } else {
                    let sr = i18n::tr("Search Results");
                    if query.trim().is_empty() {
                        format!("{sr} ({where_lbl})")
                    } else {
                        format!("{sr} ({where_lbl}): {}", query.trim())
                    }
                }
            }
            Self::Archive { archive_path, inner_dir } => {
                if !inner_dir.is_empty() {
                    inner_dir
                        .rsplit('/')
                        .next()
                        .unwrap_or(inner_dir)
                        .to_string()
                } else {
                    archive_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| archive_path.display().to_string())
                }
            }
        }
    }

    pub fn title_with_drives(&self, local: &[DriveInfo], net: &[DriveInfo]) -> String {
        if let Self::Dir(p) = self {
            if let Some(d) = fs_ops::drive_at(p, local, net) {
                return d.display_name();
            }
        }
        self.title()
    }

    pub fn icon_name(&self) -> String {
        match self {
            Self::ThisPc => "this_pc".into(),
            Self::QuickAccess => "quick_access".into(),
            Self::Recent => "qa_recent".into(),
            Self::Network => "network".into(),
            Self::NetworkHost(_) => "this_pc".into(),
            Self::Trash => {
                if fs_ops::trash_is_nonempty() {
                    "trash_full".into()
                } else {
                    "trash_empty".into()
                }
            }
            Self::Dir(p) => fs_ops::icon_name_for(p, "", true),
            Self::Search { .. } => "this_pc".into(),
            Self::Archive { inner_dir, .. } => {
                if inner_dir.is_empty() {
                    "zip_folder".into()
                } else {
                    "folder".into()
                }
            }
        }
    }

    pub fn icon_with_drives(&self, local: &[DriveInfo], net: &[DriveInfo]) -> String {
        if let Self::Dir(p) = self {
            if let Some(d) = fs_ops::drive_at(p, local, net) {
                return d.icon_name().to_string();
            }
        }
        self.icon_name()
    }
}

#[derive(Debug, Clone)]
pub struct ExplorerTab {
    pub loc: Location,
    pub pre_search_loc: Option<Location>,
    pub view: ViewMode,
    pub sort: SortBy,
    pub sort_desc: bool,
    pub entries: Vec<DirEntryItem>,
    pub entry_depths: Vec<u8>,
    pub expanded_dirs: HashSet<PathBuf>,
    pub filtered: Vec<usize>,
    pub filter: String,
    pub quick_filter: String,
    pub quick_filter_open: bool,
    pub deep_search_active: bool,
    pub selected: HashSet<usize>,
    pub anchor: Option<usize>,
    pub focus_idx: Option<usize>,
    pub scroll: i32,
    pub back: Vec<Location>,
    pub fwd: Vec<Location>,
    pub last_load_ms: f64,
    /// The archive shown here is still being read; reload when its index is ready.
    pub archive_loading: bool,
    /// Why the archive shown here has nothing to show.
    pub load_error: Option<String>,
}

impl ExplorerTab {
    pub fn new(
        loc: Location,
        show_hidden: bool,
        view: ViewMode,
        sort: SortBy,
        sort_desc: bool,
        folders_first: bool,
    ) -> Self {
        let mut t = Self {
            loc: loc.clone(),
            pre_search_loc: None,
            view: if loc == Location::ThisPc { ViewMode::ThisPc } else { view },
            sort,
            sort_desc,
            entries: Vec::new(),
            entry_depths: Vec::new(),
            expanded_dirs: HashSet::new(),
            filtered: Vec::new(),
            filter: String::new(),
            quick_filter: String::new(),
            quick_filter_open: false,
            deep_search_active: loc.is_search(),
            selected: HashSet::new(),
            anchor: None,
            focus_idx: None,
            scroll: 0,
            back: Vec::new(),
            fwd: Vec::new(),
            last_load_ms: 0.0,
            archive_loading: false,
            load_error: None,
        };
        t.reload(show_hidden, folders_first);
        t
    }

    pub fn entry_depth(&self, idx: usize) -> u8 {
        self.entry_depths.get(idx).copied().unwrap_or(0)
    }

    pub fn is_expanded(&self, path: &Path) -> bool {
        self.expanded_dirs.contains(path)
    }

    pub fn parent_idx_of(&self, idx: usize) -> Option<usize> {
        let d = self.entry_depth(idx);
        if d == 0 {
            return None;
        }
        (0..idx).rev().find(|&i| self.entry_depth(i) < d)
    }

    pub fn expand_dir(&mut self, idx: usize, show_hidden: bool, folders_first: bool) -> bool {
        let Some(entry) = self.entries.get(idx) else {
            return false;
        };
        if !entry.is_dir || entry.is_symlink {
            return false;
        }
        let depth = self.entry_depth(idx);
        if depth >= 4 {
            return false;
        }
        let dir_path = entry.path.clone();
        if self.expanded_dirs.contains(&dir_path) {
            return false;
        }
        let children = match self.loc.folder_of_entry(entry) {
            Location::Archive { archive_path, inner_dir } => {
                let found =
                    archive_fs::list_for_window(&archive_path, &inner_dir, None, self.sort, self.sort_desc, folders_first);
                match found {
                    Some(Ok(items)) => items,
                    _ => return false,
                }
            }
            _ => fs_ops::list_directory(&dir_path, show_hidden, self.sort, self.sort_desc, folders_first).0,
        };
        self.expanded_dirs.insert(dir_path);
        if self.entry_depths.len() < self.entries.len() {
            self.entry_depths.resize(self.entries.len(), 0);
        }
        let sel_paths: HashSet<PathBuf> = self.selected_paths().into_iter().collect();
        let anchor_path = self.anchor.and_then(|i| self.entries.get(i)).map(|e| e.path.clone());
        let insert_at = idx + 1;
        let child_depth = depth + 1;
        let n_children = children.len();
        self.entries.splice(insert_at..insert_at, children);
        self.entry_depths
            .splice(insert_at..insert_at, std::iter::repeat_n(child_depth, n_children));
        self.apply_filter();
        self.restore_selection_by_paths(&sel_paths, anchor_path.as_deref());
        true
    }

    pub fn collapse_dir(&mut self, idx: usize) -> bool {
        let Some(entry) = self.entries.get(idx) else {
            return false;
        };
        let dir_path = entry.path.clone();
        if !self.expanded_dirs.remove(&dir_path) {
            return false;
        }
        if self.entry_depths.len() < self.entries.len() {
            self.entry_depths.resize(self.entries.len(), 0);
        }
        let base_depth = self.entry_depth(idx);
        let mut end = idx + 1;
        while end < self.entries.len() && self.entry_depth(end) > base_depth {
            if self.entries[end].is_dir {
                self.expanded_dirs.remove(&self.entries[end].path);
            }
            end += 1;
        }
        let sel_paths: HashSet<PathBuf> = self.selected_paths().into_iter().collect();
        let anchor_path = self.anchor.and_then(|i| self.entries.get(i)).map(|e| e.path.clone());
        if end > idx + 1 {
            self.entries.drain(idx + 1..end);
            self.entry_depths.drain(idx + 1..end);
        }
        self.apply_filter();
        self.restore_selection_by_paths(&sel_paths, anchor_path.as_deref());
        true
    }

    pub fn toggle_expand_dir(&mut self, idx: usize, show_hidden: bool, folders_first: bool) -> bool {
        let Some(entry) = self.entries.get(idx) else {
            return false;
        };
        if !entry.is_dir {
            return false;
        }
        if self.expanded_dirs.contains(&entry.path) {
            self.collapse_dir(idx)
        } else {
            self.expand_dir(idx, show_hidden, folders_first)
        }
    }

    fn reapply_expanded_dirs(&mut self, show_hidden: bool, folders_first: bool) {
        self.entry_depths = vec![0; self.entries.len()];
        if self.expanded_dirs.is_empty() || !self.loc.has_tree() {
            return;
        }
        let wanted = self.expanded_dirs.clone();
        self.expanded_dirs.clear();
        let mut i = 0;
        while i < self.entries.len() {
            let p = self.entries[i].path.clone();
            if self.entries[i].is_dir && wanted.contains(&p) {
                let _ = self.expand_dir(i, show_hidden, folders_first);
            }
            i += 1;
        }
    }

    pub fn reload(&mut self, show_hidden: bool, folders_first: bool) {
        self.reload_with_mapped(show_hidden, folders_first, &[]);
    }

    pub fn reload_with_mapped(
        &mut self,
        show_hidden: bool,
        folders_first: bool,
        mapped: &[crate::netmap::MappedEntry],
    ) {
        let sel_paths: HashSet<PathBuf> = self.selected_paths().into_iter().collect();
        let anchor_path: Option<PathBuf> = self
            .anchor
            .and_then(|i| self.entries.get(i))
            .map(|e| e.path.clone());

        // Enter in the search box looks through all folders of an archive.
        let archive_query = (self.deep_search_active && !self.filter.trim().is_empty())
            .then(|| self.filter.trim().to_string());
        self.deep_search_active = self.loc.is_search();
        self.archive_loading = false;
        self.load_error = None;
        match &self.loc {
            Location::ThisPc | Location::QuickAccess => {
                self.entries.clear();
                self.filtered.clear();
                self.last_load_ms = 0.0;
            }
            Location::Recent => {
                let t0 = std::time::Instant::now();
                self.entries = fs_ops::list_recent_files();
                self.last_load_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                self.apply_filter();
            }
            Location::Network => {
                let t0 = std::time::Instant::now();
                self.entries = fs_ops::list_network_entries(mapped);
                fs_ops::sort_entries(&mut self.entries, self.sort, self.sort_desc, folders_first);
                self.last_load_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                self.apply_filter();
            }
            Location::NetworkHost(host) => {
                let t0 = std::time::Instant::now();
                let (entries, view) = fs_ops::list_host_shares(host);
                self.entries = entries;
                if self.entries.is_empty() && !view.scanning {
                    self.load_error = view.error;
                }
                fs_ops::sort_entries(&mut self.entries, self.sort, self.sort_desc, folders_first);
                self.entry_depths = vec![0; self.entries.len()];
                self.last_load_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                self.apply_filter();
            }
            Location::Search { .. } => {
                // Keep search results intact; drop deleted files and refresh existing metadata in place.
                let refreshed: Vec<DirEntryItem> = self
                    .entries
                    .iter()
                    .filter_map(|e| fs_ops::entry_from_path(&e.path))
                    .collect();
                self.entries = refreshed;
                fs_ops::sort_entries(&mut self.entries, self.sort, self.sort_desc, folders_first);
                self.apply_filter();
            }
            Location::Trash => {
                self.entries = fs_ops::list_trash();
                self.last_load_ms = 0.5;
                self.apply_filter();
            }
            Location::Dir(p) => {
                let (entries, ms) =
                    fs_ops::list_directory(p, show_hidden, self.sort, self.sort_desc, folders_first);
                self.entries = entries;
                self.entry_depths = vec![0; self.entries.len()];
                self.last_load_ms = ms;
                self.reapply_expanded_dirs(show_hidden, folders_first);
                self.apply_filter();
            }
            Location::Archive { archive_path, inner_dir } => {
                let t0 = std::time::Instant::now();
                self.deep_search_active = archive_query.is_some();
                self.entries = match archive_fs::list_for_window(
                    archive_path,
                    inner_dir,
                    archive_query.as_deref(),
                    self.sort,
                    self.sort_desc,
                    folders_first,
                ) {
                    Some(Ok(items)) => items,
                    Some(Err(e)) => {
                        self.load_error = Some(e);
                        Vec::new()
                    }
                    None => {
                        self.archive_loading = true;
                        Vec::new()
                    }
                };
                self.entry_depths = vec![0; self.entries.len()];
                if !self.deep_search_active {
                    self.reapply_expanded_dirs(show_hidden, folders_first);
                }
                self.last_load_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                self.apply_filter();
            }
        }

        if !sel_paths.is_empty() || anchor_path.is_some() {
            self.restore_selection_by_paths(&sel_paths, anchor_path.as_deref());
        }
    }

    /// Show the archive once its index has arrived. `true` asks for a repaint.
    pub fn poll_archive(&mut self, show_hidden: bool, folders_first: bool) -> bool {
        let ready = match &self.loc {
            Location::Archive { archive_path, .. } if self.archive_loading => archive_fs::is_index_ready(archive_path),
            _ => false,
        };
        if ready {
            self.reload(show_hidden, folders_first);
        }
        ready
    }

    /// What an empty content area says.
    pub fn empty_message(&self, search_loading: bool) -> Cow<'_, str> {
        if let Some(e) = &self.load_error {
            Cow::Owned(crate::archive_text::localize(e))
        } else if self.archive_loading {
            Cow::Borrowed(i18n::tr("Opening the archive..."))
        } else if search_loading && self.loc.is_search() {
            Cow::Borrowed(i18n::tr("Searching..."))
        } else if self.loc.is_search() || !self.filter.is_empty() || !self.quick_filter.is_empty() {
            Cow::Borrowed(i18n::tr("No items match your search."))
        } else if self.loc == Location::Recent {
            Cow::Borrowed(i18n::tr("No recent files yet."))
        } else if self.loc == Location::Network {
            if crate::netdisc::is_scanning() {
                Cow::Borrowed(i18n::tr("Scanning network..."))
            } else {
                Cow::Borrowed(i18n::tr("No network locations found."))
            }
        } else if let Location::NetworkHost(h) = &self.loc {
            if crate::netdisc::cached_shares(h).scanning {
                Cow::Borrowed(i18n::tr("Looking for shared folders..."))
            } else {
                Cow::Borrowed(i18n::tr("No shared folders found."))
            }
        } else {
            Cow::Borrowed(i18n::tr("This folder is empty."))
        }
    }

    pub fn restore_selection_by_paths(
        &mut self,
        sel_paths: &HashSet<PathBuf>,
        anchor_path: Option<&Path>,
    ) {
        self.selected.clear();
        for &idx in &self.filtered {
            if let Some(e) = self.entries.get(idx) {
                if sel_paths.contains(&e.path) {
                    self.selected.insert(idx);
                }
            }
        }
        self.anchor = anchor_path.and_then(|ap| {
            self.filtered
                .iter()
                .copied()
                .find(|&idx| self.entries.get(idx).is_some_and(|e| e.path == ap))
        });
        self.focus_idx = self.anchor;
    }

    pub fn sort_preserving_selection(&mut self, folders_first: bool) {
        let sel_paths: HashSet<PathBuf> = self.selected_paths().into_iter().collect();
        let anchor_path: Option<PathBuf> = self
            .anchor
            .and_then(|i| self.entries.get(i))
            .map(|e| e.path.clone());
        if !self.expanded_dirs.is_empty() && self.entry_depths.len() == self.entries.len() {
            let mut top_only = Vec::new();
            for (e, d) in self.entries.drain(..).zip(self.entry_depths.drain(..)) {
                if d == 0 {
                    top_only.push(e);
                }
            }
            self.entries = top_only;
            fs_ops::sort_entries(&mut self.entries, self.sort, self.sort_desc, folders_first);
            self.reapply_expanded_dirs(false, folders_first);
        } else {
            fs_ops::sort_entries(&mut self.entries, self.sort, self.sort_desc, folders_first);
            self.entry_depths = vec![0; self.entries.len()];
        }
        self.apply_filter();
        self.restore_selection_by_paths(&sel_paths, anchor_path.as_deref());
    }

    pub fn navigate(
        &mut self,
        next: Location,
        show_hidden: bool,
        default_view: ViewMode,
        folders_first: bool,
        record: bool,
    ) {
        self.navigate_with_mapped(next, show_hidden, default_view, folders_first, record, &[]);
    }

    pub fn navigate_with_mapped(
        &mut self,
        next: Location,
        show_hidden: bool,
        default_view: ViewMode,
        folders_first: bool,
        record: bool,
        mapped: &[crate::netmap::MappedEntry],
    ) {
        if record && self.loc != next {
            self.back.push(self.loc.clone());
            if self.back.len() > 64 {
                self.back.remove(0);
            }
            self.fwd.clear();
        }
        if self.loc != next {
            self.expanded_dirs.clear();
        }
        self.loc = next.clone();
        if !next.is_search() {
            self.pre_search_loc = None;
            self.filter.clear();
        }
        self.deep_search_active = next.is_search();
        if next == Location::ThisPc {
            self.view = ViewMode::ThisPc;
        } else if self.view == ViewMode::ThisPc {
            self.view = if default_view == ViewMode::ThisPc {
                ViewMode::Details
            } else {
                default_view
            };
        }
        self.quick_filter.clear();
        self.quick_filter_open = false;
        self.scroll = 0;
        self.selected.clear();
        self.anchor = None;
        self.focus_idx = None;
        self.reload_with_mapped(show_hidden, folders_first, mapped);
    }

    pub fn apply_filter(&mut self) {
        let q_search = if self.loc.is_search() {
            String::new()
        } else {
            self.filter.trim().to_lowercase()
        };
        let q_local = self.quick_filter.trim().to_lowercase();
        if q_search.is_empty() && q_local.is_empty() {
            self.filtered = (0..self.entries.len()).collect();
        } else {
            self.filtered = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    (q_search.is_empty() || e.name_lower.contains(&q_search))
                        && (q_local.is_empty() || e.name_lower.contains(&q_local))
                })
                .map(|(i, _)| i)
                .collect();
        }
        self.selected.retain(|&idx| self.filtered.contains(&idx));
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for &idx in &self.filtered {
            if self.selected.contains(&idx) {
                if let Some(e) = self.entries.get(idx) {
                    out.push(e.path.clone());
                }
            }
        }
        out
    }

    /// Select the rows of these archive members (after a change to the archive), if listed.
    pub fn select_archive_members(&mut self, members: &[String]) {
        let hits: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.archive_member.as_ref().is_some_and(|m| members.contains(m)))
            .map(|(i, _)| i)
            .collect();
        if hits.is_empty() {
            return;
        }
        self.selected = hits.iter().copied().collect();
        self.anchor = hits.first().copied();
        self.focus_idx = self.anchor;
    }

    pub fn selected_entries(&self) -> Vec<&DirEntryItem> {
        let mut out = Vec::new();
        for &idx in &self.filtered {
            if self.selected.contains(&idx) {
                if let Some(e) = self.entries.get(idx) {
                    out.push(e);
                }
            }
        }
        out
    }
}

/// Full inline file/folder rename editor state (char-indexed for safe UTF-8 / Cyrillic editing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineRename {
    pub idx: usize,
    pub text: String,
    /// Caret position in Unicode scalar values (`0..=self.char_len()`).
    pub cursor: usize,
    /// Selection anchor in Unicode scalar values; active selection is `min..max`.
    pub sel_anchor: usize,
}

impl InlineRename {
    /// Start inline rename on `idx`: selects stem-only for files with an extension,
    /// and the entire name for folders (or dot-files without a second dot).
    pub fn start(idx: usize, name: &str, is_dir: bool) -> Self {
        let total = name.chars().count();
        let sel_end = if is_dir {
            total
        } else {
            match name.rfind('.') {
                Some(dot_b) if dot_b > 0 => name[..dot_b].chars().count(),
                _ => total,
            }
        };
        Self {
            idx,
            text: name.to_string(),
            cursor: sel_end,
            sel_anchor: 0,
        }
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn char_to_byte(&self, ci: usize) -> usize {
        self.text
            .char_indices()
            .nth(ci)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn sel_range(&self) -> (usize, usize) {
        let len = self.char_len();
        let a = self.sel_anchor.min(len);
        let b = self.cursor.min(len);
        if a <= b { (a, b) } else { (b, a) }
    }

    pub fn has_selection(&self) -> bool {
        let (a, b) = self.sel_range();
        a < b
    }

    pub fn selected_text(&self) -> &str {
        let (a, b) = self.sel_range();
        if a >= b {
            return "";
        }
        let ba = self.char_to_byte(a);
        let bb = self.char_to_byte(b);
        &self.text[ba..bb]
    }

    pub fn delete_selection(&mut self) -> bool {
        let (a, b) = self.sel_range();
        if a >= b {
            return false;
        }
        let ba = self.char_to_byte(a);
        let bb = self.char_to_byte(b);
        self.text.replace_range(ba..bb, "");
        self.cursor = a;
        self.sel_anchor = a;
        true
    }

    pub fn insert_char(&mut self, ch: char) -> bool {
        if ch == '/' || ch == '\0' || ch == '\r' || ch == '\n' {
            return false;
        }
        self.delete_selection();
        let b = self.char_to_byte(self.cursor);
        self.text.insert(b, ch);
        self.cursor += 1;
        self.sel_anchor = self.cursor;
        true
    }

    pub fn insert_str(&mut self, s: &str) -> bool {
        let cleaned: String = s
            .chars()
            .filter(|&c| c != '/' && c != '\0' && c != '\r' && c != '\n')
            .collect();
        if cleaned.is_empty() {
            return false;
        }
        self.delete_selection();
        let b = self.char_to_byte(self.cursor);
        let added = cleaned.chars().count();
        self.text.insert_str(b, &cleaned);
        self.cursor += added;
        self.sel_anchor = self.cursor;
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let b0 = self.char_to_byte(self.cursor - 1);
        let b1 = self.char_to_byte(self.cursor);
        self.text.replace_range(b0..b1, "");
        self.cursor -= 1;
        self.sel_anchor = self.cursor;
        true
    }

    pub fn backspace_word(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let chars: Vec<char> = self.text.chars().collect();
        let mut p = self.cursor.min(chars.len());
        while p > 0 && !chars[p - 1].is_alphanumeric() {
            p -= 1;
        }
        while p > 0 && chars[p - 1].is_alphanumeric() {
            p -= 1;
        }
        let b0 = self.char_to_byte(p);
        let b1 = self.char_to_byte(self.cursor);
        self.text.replace_range(b0..b1, "");
        self.cursor = p;
        self.sel_anchor = p;
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        let len = self.char_len();
        if self.cursor >= len {
            return false;
        }
        let b0 = self.char_to_byte(self.cursor);
        let b1 = self.char_to_byte(self.cursor + 1);
        self.text.replace_range(b0..b1, "");
        self.sel_anchor = self.cursor;
        true
    }

    pub fn delete_word_forward(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        let chars: Vec<char> = self.text.chars().collect();
        let n = chars.len();
        if self.cursor >= n {
            return false;
        }
        let mut p = self.cursor;
        while p < n && (chars[p].is_alphanumeric() || chars[p] == '_' || chars[p] == '-') {
            p += 1;
        }
        while p < n && !(chars[p].is_alphanumeric() || chars[p] == '_' || chars[p] == '-') {
            p += 1;
        }
        let b0 = self.char_to_byte(self.cursor);
        let b1 = self.char_to_byte(p);
        self.text.replace_range(b0..b1, "");
        self.sel_anchor = self.cursor;
        true
    }

    pub fn move_left(&mut self, extend: bool) {
        if !extend && self.has_selection() {
            let (a, _) = self.sel_range();
            self.cursor = a;
            self.sel_anchor = a;
            return;
        }
        self.cursor = self.cursor.saturating_sub(1);
        if !extend {
            self.sel_anchor = self.cursor;
        }
    }

    pub fn move_word_left(&mut self, extend: bool) {
        let chars: Vec<char> = self.text.chars().collect();
        let mut p = self.cursor.min(chars.len());
        while p > 0 && !(chars[p - 1].is_alphanumeric() || chars[p - 1] == '_' || chars[p - 1] == '-') {
            p -= 1;
        }
        while p > 0 && (chars[p - 1].is_alphanumeric() || chars[p - 1] == '_' || chars[p - 1] == '-') {
            p -= 1;
        }
        self.cursor = p;
        if !extend {
            self.sel_anchor = p;
        }
    }

    pub fn move_right(&mut self, extend: bool) {
        let len = self.char_len();
        if !extend && self.has_selection() {
            let (_, b) = self.sel_range();
            self.cursor = b;
            self.sel_anchor = b;
            return;
        }
        self.cursor = (self.cursor + 1).min(len);
        if !extend {
            self.sel_anchor = self.cursor;
        }
    }

    pub fn move_word_right(&mut self, extend: bool) {
        let chars: Vec<char> = self.text.chars().collect();
        let n = chars.len();
        let mut p = self.cursor.min(n);
        while p < n && (chars[p].is_alphanumeric() || chars[p] == '_' || chars[p] == '-') {
            p += 1;
        }
        while p < n && !(chars[p].is_alphanumeric() || chars[p] == '_' || chars[p] == '-') {
            p += 1;
        }
        self.cursor = p;
        if !extend {
            self.sel_anchor = p;
        }
    }

    pub fn move_home(&mut self, extend: bool) {
        self.cursor = 0;
        if !extend {
            self.sel_anchor = 0;
        }
    }

    pub fn move_end(&mut self, extend: bool) {
        let len = self.char_len();
        self.cursor = len;
        if !extend {
            self.sel_anchor = len;
        }
    }

    pub fn select_all(&mut self) {
        self.sel_anchor = 0;
        self.cursor = self.char_len();
    }

    pub fn select_word_at(&mut self, ci: usize) {
        let (wa, wb) = line_edit_word_bounds(&self.text, ci);
        self.sel_anchor = wa;
        self.cursor = wb;
    }

    pub fn set_cursor_at(&mut self, ci: usize, extend: bool) {
        let clamped = ci.min(self.char_len());
        self.cursor = clamped;
        if !extend {
            self.sel_anchor = clamped;
        }
    }

    /// Apply a 1st / 2nd / 3rd mouse press at char index `ci`.
    /// Returns `true` when pointer drag selection should be armed (single click / Shift+click).
    pub fn apply_mouse_click(&mut self, ci: usize, shift: bool, click_count: u8) -> bool {
        match click_count {
            2 if !shift => {
                self.select_word_at(ci);
                false
            }
            3 if !shift => {
                self.select_all();
                false
            }
            _ => {
                self.set_cursor_at(ci, shift);
                true
            }
        }
    }
}

/// Wrap an icon-grid label onto up to 2 centered lines.
/// Prefers breaking after spaces / hyphens / underscores when reasonable,
/// falls back to character wrapping (so long filenames like `Snip_20261107_231430_2.png`
/// wrap cleanly onto 2 lines instead of truncating on line 1), and elides with `"..."`
/// ONLY at the end of line 2 when line 2 still exceeds `max_w`.
pub fn wrap_icon_label<F>(label: &str, max_w: i32, mut measure: F) -> Vec<String>
where
    F: FnMut(&str) -> i32,
{
    if label.is_empty() || max_w <= 0 {
        return vec![String::new()];
    }
    if measure(label) <= max_w {
        return vec![label.to_string()];
    }

    // Find maximum character prefix that fits on line 1
    let mut fit_byte = 0usize;
    let mut first_end = 0usize;
    for (idx, (b, ch)) in label.char_indices().enumerate() {
        let end = b + ch.len_utf8();
        if idx == 0 {
            first_end = end;
        }
        if measure(&label[..end]) <= max_w {
            fit_byte = end;
        } else {
            break;
        }
    }
    if fit_byte == 0 {
        fit_byte = first_end.max(1);
    }

    // Prefer a clean break (space, hyphen, underscore) in the latter 65% of line 1
    let line1_cand = &label[..fit_byte];
    let mut break_byte = fit_byte;
    let min_keep = fit_byte / 3;
    if let Some(pos) = line1_cand.rfind([' ', '-', '_']) {
        let ch = line1_cand[pos..].chars().next().unwrap_or(' ');
        let keep_end = if ch == ' ' { pos } else { pos + ch.len_utf8() };
        if keep_end >= min_keep && keep_end < fit_byte {
            break_byte = keep_end;
        }
    }

    let line1 = label[..break_byte].trim_end().to_string();
    let rest_raw = &label[break_byte..];
    let rest = rest_raw.trim_start();
    if rest.is_empty() {
        return vec![line1];
    }

    if measure(rest) <= max_w {
        return vec![line1, rest.to_string()];
    }

    // Elide ONLY the end of line 2 with "..."
    let ell = "...";
    let mut best = ell.to_string();
    for (b, ch) in rest.char_indices() {
        let end = b + ch.len_utf8();
        let cand = format!("{}{ell}", &rest[..end]);
        if measure(&cand) <= max_w {
            best = cand;
        } else {
            break;
        }
    }
    vec![line1, best]
}

/// Reusable single-line text editor state (used by Address Bar edit mode, allowing `/` paths).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineEditState {
    pub text: String,
    pub cursor: usize,
    pub sel_anchor: usize,
}

impl LineEditState {
    pub fn from_selected(text: String) -> Self {
        let len = text.chars().count();
        Self {
            text,
            cursor: len,
            sel_anchor: 0,
        }
    }

    pub fn from_end(text: String) -> Self {
        let len = text.chars().count();
        Self {
            text,
            cursor: len,
            sel_anchor: len,
        }
    }

    pub fn set_text_end(&mut self, text: String) {
        let len = text.chars().count();
        self.text = text;
        self.cursor = len;
        self.sel_anchor = len;
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn char_to_byte(&self, ci: usize) -> usize {
        self.text
            .char_indices()
            .nth(ci)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn sel_range(&self) -> (usize, usize) {
        let len = self.char_len();
        let a = self.sel_anchor.min(len);
        let b = self.cursor.min(len);
        if a <= b { (a, b) } else { (b, a) }
    }

    pub fn has_selection(&self) -> bool {
        let (a, b) = self.sel_range();
        a < b
    }

    pub fn selected_text(&self) -> &str {
        let (a, b) = self.sel_range();
        if a >= b {
            return "";
        }
        &self.text[self.char_to_byte(a)..self.char_to_byte(b)]
    }

    pub fn delete_selection(&mut self) -> bool {
        let (a, b) = self.sel_range();
        if a >= b {
            return false;
        }
        let ba = self.char_to_byte(a);
        let bb = self.char_to_byte(b);
        self.text.replace_range(ba..bb, "");
        self.cursor = a;
        self.sel_anchor = a;
        true
    }

    pub fn insert_char(&mut self, ch: char) -> bool {
        if ch == '\0' || ch == '\r' || ch == '\n' {
            return false;
        }
        self.delete_selection();
        let b = self.char_to_byte(self.cursor);
        self.text.insert(b, ch);
        self.cursor += 1;
        self.sel_anchor = self.cursor;
        true
    }

    pub fn insert_str(&mut self, s: &str) -> bool {
        let cleaned: String = s
            .chars()
            .filter(|&c| c != '\0' && c != '\r' && c != '\n')
            .collect();
        if cleaned.is_empty() {
            return false;
        }
        self.delete_selection();
        let b = self.char_to_byte(self.cursor);
        let added = cleaned.chars().count();
        self.text.insert_str(b, &cleaned);
        self.cursor += added;
        self.sel_anchor = self.cursor;
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let b0 = self.char_to_byte(self.cursor - 1);
        let b1 = self.char_to_byte(self.cursor);
        self.text.replace_range(b0..b1, "");
        self.cursor -= 1;
        self.sel_anchor = self.cursor;
        true
    }

    pub fn backspace_word(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let chars: Vec<char> = self.text.chars().collect();
        let mut p = self.cursor.min(chars.len());
        while p > 0 && !chars[p - 1].is_alphanumeric() {
            p -= 1;
        }
        while p > 0 && chars[p - 1].is_alphanumeric() {
            p -= 1;
        }
        let b0 = self.char_to_byte(p);
        let b1 = self.char_to_byte(self.cursor);
        self.text.replace_range(b0..b1, "");
        self.cursor = p;
        self.sel_anchor = p;
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        let len = self.char_len();
        if self.cursor >= len {
            return false;
        }
        let b0 = self.char_to_byte(self.cursor);
        let b1 = self.char_to_byte(self.cursor + 1);
        self.text.replace_range(b0..b1, "");
        self.sel_anchor = self.cursor;
        true
    }

    pub fn move_left(&mut self, extend: bool) {
        if !extend && self.has_selection() {
            let (a, _) = self.sel_range();
            self.cursor = a;
            self.sel_anchor = a;
            return;
        }
        self.cursor = self.cursor.saturating_sub(1);
        if !extend {
            self.sel_anchor = self.cursor;
        }
    }

    pub fn move_right(&mut self, extend: bool) {
        let len = self.char_len();
        if !extend && self.has_selection() {
            let (_, b) = self.sel_range();
            self.cursor = b;
            self.sel_anchor = b;
            return;
        }
        self.cursor = (self.cursor + 1).min(len);
        if !extend {
            self.sel_anchor = self.cursor;
        }
    }

    pub fn move_home(&mut self, extend: bool) {
        self.cursor = 0;
        if !extend {
            self.sel_anchor = 0;
        }
    }

    pub fn move_end(&mut self, extend: bool) {
        let len = self.char_len();
        self.cursor = len;
        if !extend {
            self.sel_anchor = len;
        }
    }

    pub fn select_all(&mut self) {
        self.sel_anchor = 0;
        self.cursor = self.char_len();
    }
}

/// Map an X pixel coordinate inside a single-line text box to the nearest character boundary.
pub fn line_edit_cursor_from_x(
    text: &mut TextEngine,
    s: &str,
    text_x: i32,
    scroll_x: i32,
    mx: i32,
    scale: f32,
) -> usize {
    let target = (mx - text_x + scroll_x).max(0);
    let mut prev_w = 0i32;
    let mut ci = 0usize;
    for (b_idx, ch) in s.char_indices() {
        let end = b_idx + ch.len_utf8();
        let w = text.measure_width(&s[..end], FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let mid = prev_w + (w - prev_w) / 2;
        if target < mid {
            return ci;
        }
        prev_w = w;
        ci += 1;
    }
    ci
}

/// Return `(start_char, end_char)` of the word/token around character index `ci`.
pub fn line_edit_word_bounds(s: &str, ci: usize) -> (usize, usize) {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    if n == 0 {
        return (0, 0);
    }
    let idx = ci.min(n - 1);
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    let target_word = is_word(chars[idx]);
    let mut start = idx;
    while start > 0 && is_word(chars[start - 1]) == target_word {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < n && is_word(chars[end]) == target_word {
        end += 1;
    }
    (start, end)
}

#[cfg(test)]
mod line_edit_mouse_tests {
    use super::*;

    #[test]
    fn search_box_click_drag_word_select_and_partial_replace() {
        let mut text = TextEngine::new(None).expect("text engine");
        let s = "hello world";
        let tx = 100;
        let full_w = text.measure_width(s, FONT_LOGICAL_PX, 2.0, FontRole::UiRegular);
        let hello_w = text.measure_width("hello", FONT_LOGICAL_PX, 2.0, FontRole::UiRegular);
        assert_eq!(line_edit_cursor_from_x(&mut text, s, tx, 0, tx - 10, 2.0), 0);
        assert_eq!(line_edit_cursor_from_x(&mut text, s, tx, 0, tx + full_w + 20, 2.0), 11);
        let mid_idx = line_edit_cursor_from_x(&mut text, s, tx, 0, tx + hello_w, 2.0);
        assert_eq!(mid_idx, 5);
        assert_eq!(line_edit_word_bounds(s, 1), (0, 5));
        assert_eq!(line_edit_word_bounds(s, 7), (6, 11));

        let mut ed = LineEditState::from_end(s.to_string());
        // Simulate click at char 6 ('w') and drag to char 11 (end)
        ed.sel_anchor = 6;
        ed.cursor = 11;
        assert_eq!(ed.selected_text(), "world");
        ed.insert_str("nfua");
        assert_eq!(ed.text, "hello nfua");
    }

    #[test]
    fn inline_rename_mouse_drag_double_triple_click_shift_and_word_nav() {
        let mut text = TextEngine::new(None).expect("text engine");
        let mut ren = InlineRename::start(0, "summer photo.png", false);
        assert_eq!(ren.selected_text(), "summer photo");

        let rect = (100, 200, 260, 28);
        let pad_x = sp(5, 2.0);
        let summer_w = text.measure_width("summer ", FONT_LOGICAL_PX, 2.0, FontRole::UiRegular);
        let ci_photo = rename_cursor_from_click(&mut text, &ren, rect, rect.0 + pad_x + summer_w, 2.0);
        assert_eq!(ci_photo, 7);

        // Single click places caret and arms drag selection
        assert!(ren.apply_mouse_click(ci_photo, false, 1));
        assert_eq!((ren.sel_anchor, ren.cursor), (7, 7));

        // Drag to end of "photo"
        ren.cursor = 12;
        assert_eq!(ren.selected_text(), "photo");

        // Shift+click extends selection to end of filename
        assert!(ren.apply_mouse_click(16, true, 1));
        assert_eq!(ren.selected_text(), "photo.png");

        // Double-click selects word "summer"
        assert!(!ren.apply_mouse_click(2, false, 2));
        assert_eq!(ren.selected_text(), "summer");

        // Triple-click selects entire filename including extension
        assert!(!ren.apply_mouse_click(2, false, 3));
        assert_eq!(ren.selected_text(), "summer photo.png");

        // Ctrl+Left/Right word navigation & delete_word_forward
        ren.move_home(false);
        ren.move_word_right(false);
        assert_eq!(ren.cursor, 7);
        assert!(ren.delete_word_forward());
        assert_eq!(ren.text, "summer png");
    }
}

/// Compute `(scroll_x, clip_right)` and draw a focused single-line editable field with
/// selection highlight, per-glyph contrast, and caret.
#[allow(clippy::too_many_arguments)]
fn draw_line_edit_field(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    ed: &LineEditState,
    tx: i32,
    box_y: i32,
    box_h: i32,
    max_tw: i32,
    thick1: i32,
    scale: f32,
) -> i32 {
    let clip_right = tx + max_tw;
    let cur_b = ed.char_to_byte(ed.cursor);
    let cur_px = text.measure_width(
        &ed.text[..cur_b],
        FONT_LOGICAL_PX,
        scale,
        FontRole::UiRegular,
    );
    let scroll_x = if cur_px > max_tw - sp(4, scale) {
        (cur_px - (max_tw - sp(4, scale))).max(0)
    } else {
        0
    };
    let (sel_a, sel_b) = ed.sel_range();
    let baseline = text.optical_baseline_y(box_y, box_h, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    if sel_a < sel_b {
        let ba = ed.char_to_byte(sel_a);
        let bb = ed.char_to_byte(sel_b);
        let x0 = tx + text.measure_width(&ed.text[..ba], FONT_LOGICAL_PX, scale, FontRole::UiRegular) - scroll_x;
        let x1 = tx + text.measure_width(&ed.text[..bb], FONT_LOGICAL_PX, scale, FontRole::UiRegular) - scroll_x;
        let cx0 = x0.max(tx);
        let cx1 = x1.min(clip_right);
        if cx1 > cx0 {
            surf.fill_rect(cx0, box_y + sp(2, scale), cx1 - cx0, (box_h - sp(4, scale)).max(2), pal.accent);
        }
    }
    let mut cur_x = tx - scroll_x;
    for (ci, ch) in ed.text.chars().enumerate() {
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let cw = text.measure_width(s, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        if cur_x + cw > tx && cur_x < clip_right {
            let col = if ci >= sel_a && ci < sel_b {
                pal.on_accent
            } else {
                pal.text
            };
            surf.draw_text(text, cur_x, baseline, clip_right, s, FONT_LOGICAL_PX, scale, FontRole::UiRegular, col);
        }
        cur_x += cw;
        if cur_x >= clip_right {
            break;
        }
    }
    let caret_x = (tx + cur_px - scroll_x).clamp(tx, clip_right - thick1);
    let caret_col = if sel_a < sel_b && ed.cursor > sel_a && ed.cursor <= sel_b {
        pal.on_accent
    } else {
        pal.text
    };
    let cap_h = text.cap_height_phys(FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let (caret_y, caret_h) = nfua_common_rs::text::caret_rect(baseline, cap_h);
    surf.fill_rect(caret_x, caret_y, thick1, caret_h, caret_col);
    scroll_x
}

pub struct RenderState<'a> {
    pub tabs: &'a [ExplorerTab],
    pub active_tab: usize,
    pub pins: &'a [PathBuf],
    pub local_drives: &'a [DriveInfo],
    pub net_drives: &'a [DriveInfo],
    pub collapsed_groups: &'a HashSet<String>,
    pub nav_visible: bool,
    pub nav_width_log: i32,
    pub nav_scroll: i32,
    pub col_widths_log: [i32; 4],
    pub native_frame: bool,
    pub maximized: bool,
    pub active_window: bool,
    pub frames: &'a FramesSettings,
    pub hover_id: Option<&'a str>,
    pub open_menu_tab: Option<&'a str>,
    pub selected_drive_key: Option<&'a str>,
    pub cut_paths: &'a HashSet<PathBuf>,
    pub show_ext: bool,
    pub folder_previews: bool,
    pub qa_expanded: bool,
    pub pc_expanded: bool,
    pub addr_editing: bool,
    pub addr_edit: &'a LineEditState,
    pub search_focused: bool,
    pub search_edit: &'a LineEditState,
    pub search_loading: bool,
    pub quick_filter_open: bool,
    pub quick_filter: &'a str,
    pub type_ahead_badge: Option<&'a str>,
    pub inline_rename: Option<&'a InlineRename>,
    pub dragging_zoom: bool,
    pub dragging_nav_scroll: bool,
    pub dragging_content_scroll: bool,
    pub rubber_band: Option<(i32, i32, i32, i32)>,
    pub status_notice: Option<&'a str>,
    pub show_col_tags: bool,
    pub show_col_rating: bool,
    pub qat_props: bool,
    pub qat_new_folder: bool,
    pub show_ribbon: bool,
    pub details_pane: Option<&'a crate::panels_ui::DetailsPaneState>,
    pub secondary_tab: Option<&'a ExplorerTab>,
    pub active_pane: usize,
    pub ntfs_banner: Option<&'a crate::panels_ui::NtfsBannerInfo>,
    pub quick_look: Option<&'a crate::quicklook::QuickLookState>,
    pub autoscroll_anchor: Option<(i32, i32)>,
}

#[derive(Default)]
pub struct LayoutOutput {
    pub hits: Vec<HitRect>,
    pub menubar_rects: Vec<(String, i32, i32, i32, i32)>,
    pub content_rect: (i32, i32, i32, i32),
    pub pane2_content_rect: Option<(i32, i32, i32, i32)>,
    pub details_pane_rect: Option<(i32, i32, i32, i32)>,
    pub nav_rect: (i32, i32, i32, i32),
    pub nav_sb_rect: (i32, i32, i32, i32),
    pub nav_sb: Option<VScrollbar>,
    pub nav_max_scroll: i32,
    pub content_sb_rect: (i32, i32, i32, i32),
    pub content_sb: Option<VScrollbar>,
    pub pane2_sb: Option<VScrollbar>,
    pub splitter_rect: (i32, i32, i32, i32),
    pub addr_rect: (i32, i32, i32, i32),
    pub addr_text_x: i32,
    pub addr_scroll_x: i32,
    pub search_rect: (i32, i32, i32, i32),
    pub search_text_x: i32,
    pub search_scroll_x: i32,
    pub slider_rect: (i32, i32, i32, i32),
    pub rename_rect: Option<(i32, i32, i32, i32)>,
    pub item_rects: Vec<(usize, i32, i32, i32, i32)>,
    /// Filename-label rect per visible item `(idx, x, y, w, h)`: the only place a slow second
    /// click may start inline rename (never the icon / thumbnail body or the empty tile area).
    pub label_rects: Vec<(usize, i32, i32, i32, i32)>,
    /// Details-view file-drag rects `(idx, x, y, w, h)` covering the full `Name` column
    /// `[icon_x .. name_col_right]` (past the expand chevron, up to the `Date modified` divider).
    /// Empty in non-Details views.
    pub details_drag_rects: Vec<(usize, i32, i32, i32, i32)>,
    pub pane2_item_rects: Vec<(usize, i32, i32, i32, i32)>,
    pub max_scroll: i32,
    pub pane2_max_scroll: i32,
    pub visible_cols: i32,
    pub visible_rows: i32,
    pub pane2_visible_cols: i32,
    pub pane2_visible_rows: i32,
    pub title_h_px: i32,
    /// Height of the frameless caption drag zone (title bar + menu tab row); 0 with a native frame.
    pub caption_h_px: i32,
    pub quicklook_rect: Option<(i32, i32, i32, i32)>,
    pub quicklook_sb: Option<VScrollbar>,
    pub quicklook_max_scroll: usize,
    pub quicklook_page_rows: usize,
}

const FONT_LOGICAL_PX: f32 = 12.0; // 9pt @ 96 DPI -> 24px @ 200% HiDPI

#[allow(clippy::too_many_arguments)]
fn draw_vcentered(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    box_y: i32,
    box_h: i32,
    clip_max_x: i32,
    scale: f32,
    col: Rgb,
) -> i32 {
    let baseline = text.optical_baseline_y(box_y, box_h, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    surf.draw_text(text, x, baseline, clip_max_x, s, FONT_LOGICAL_PX, scale, FontRole::UiRegular, col)
}

/// The inline rename belongs to the currently active pane (`secondary_tab` when `active_pane == 1`,
/// otherwise `tabs[active_tab]`), so the inactive pane never gets a phantom rename box.
fn active_rename<'a>(st: &RenderState<'a>, tab: &ExplorerTab) -> Option<&'a InlineRename> {
    let target = if st.active_pane == 1 {
        st.secondary_tab
            .or_else(|| st.tabs.get(st.active_tab.min(st.tabs.len().saturating_sub(1))))
    } else {
        st.tabs.get(st.active_tab.min(st.tabs.len().saturating_sub(1)))
    };
    st.inline_rename
        .filter(|_| target.is_some_and(|t| std::ptr::eq(t, tab)))
}

/// Compute horizontal pixel scroll offset inside an inline rename box so the caret stays visible.
fn rename_scroll_x(text: &mut TextEngine, rename: &InlineRename, inner_w: i32, scale: f32) -> i32 {
    let cur_b = rename.char_to_byte(rename.cursor);
    let cur_px = text.measure_width(&rename.text[..cur_b], FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let pad = sp(4, scale);
    if cur_px > inner_w - pad {
        (cur_px - (inner_w - pad)).max(0)
    } else {
        0
    }
}

/// Map a mouse X coordinate inside `rename_rect` back to the nearest char index in `rename.text`.
pub fn rename_cursor_from_click(
    text: &mut TextEngine,
    rename: &InlineRename,
    rename_rect: (i32, i32, i32, i32),
    mx: i32,
    scale: f32,
) -> usize {
    let pad_x = sp(4, scale);
    let inner_w = (rename_rect.2 - pad_x * 2).max(16);
    let scroll_x = rename_scroll_x(text, rename, inner_w, scale);
    let rel_x = (mx - (rename_rect.0 + pad_x) + scroll_x).max(0);
    let mut best_ci = 0usize;
    let mut best_dist = rel_x;
    let mut prev_w = 0i32;
    for (ci, (b, ch)) in rename.text.char_indices().enumerate() {
        let end = b + ch.len_utf8();
        let w = text.measure_width(&rename.text[..end], FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let d_cur = (rel_x - w).abs();
        if d_cur <= best_dist {
            best_dist = d_cur;
            best_ci = ci + 1;
        }
        if prev_w > rel_x {
            break;
        }
        prev_w = w;
    }
    best_ci
}

/// Compute the grid icon-view inline rename box `(x, y, w, h)`.
///
/// The box always stays inside its own tile: it is the tile width minus a small inset, and a
/// long name may only borrow the gutter between tiles (at most `sp(2)` per side, so it never
/// covers a neighbouring tile). Long names scroll horizontally inside the box instead of
/// widening it. The box is also clamped inside the visible pane `rx..rx+usable_w`.
#[allow(clippy::too_many_arguments)]
pub fn grid_inline_rename_rect(
    cx: i32,
    bw: i32,
    lbl_y: i32,
    rx: i32,
    ry: i32,
    usable_w: i32,
    rh: i32,
    measured_text_w: i32,
    scale: f32,
) -> (i32, i32, i32, i32) {
    let margin = sp(2, scale);
    let base_w = (bw - margin * 2).max(sp(24, scale));
    // Longest allowed: the tile plus half of the gutter on each side (cell pitch = bw + sp(4)).
    let max_w = bw + margin * 2;
    let needed_w = measured_text_w + sp(14, scale);
    let mut want_w = if needed_w <= base_w { base_w } else { max_w };
    let pane_w = (usable_w - margin * 2).max(sp(24, scale));
    want_w = want_w.min(pane_w);
    let centered = cx + (bw - want_w) / 2;
    let bx = centered.clamp(rx + margin, (rx + usable_w - want_w - margin).max(rx + margin));
    let bh = sp(22, scale);
    // Align vertically right over the first label line (line_h = 16 -> center at lbl_y + 8)
    let by = (lbl_y - sp(3, scale)).clamp(ry + margin, (ry + rh - bh - margin).max(ry + margin));
    (bx, by, want_w, bh)
}

/// Draw a crisp visible inline rename text box with accent border, selection highlight,
/// horizontal scrolling, and vertical caret, and record `out.rename_rect`.
#[allow(clippy::too_many_arguments)]
fn draw_inline_rename_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    rename: &InlineRename,
    rect: (i32, i32, i32, i32),
    out: &mut LayoutOutput,
) {
    let (bx, by, bw, bh) = rect;
    let thick1 = sp(1, scale).max(1);
    let pad_x = sp(4, scale);
    let inner_x = bx + pad_x;
    let inner_w = (bw - pad_x * 2).max(sp(16, scale));
    let clip_right = inner_x + inner_w;

    surf.fill_rect(bx, by, bw, bh, pal.edit_bg);
    surf.stroke_rect(bx, by, bw, bh, thick1, pal.accent);

    let scroll_x = rename_scroll_x(text, rename, inner_w, scale);
    let (sel_a, sel_b) = rename.sel_range();
    let baseline = text.optical_baseline_y(by, bh, FONT_LOGICAL_PX, scale, FontRole::UiRegular);

    // Selection highlight rectangle (clipped strictly inside the edit box)
    if sel_a < sel_b {
        let ba = rename.char_to_byte(sel_a);
        let bb = rename.char_to_byte(sel_b);
        let x0 = inner_x + text.measure_width(&rename.text[..ba], FONT_LOGICAL_PX, scale, FontRole::UiRegular) - scroll_x;
        let x1 = inner_x + text.measure_width(&rename.text[..bb], FONT_LOGICAL_PX, scale, FontRole::UiRegular) - scroll_x;
        let cx0 = x0.max(inner_x);
        let cx1 = x1.min(clip_right);
        if cx1 > cx0 {
            surf.fill_rect(cx0, by + thick1 + sp(1, scale), cx1 - cx0, (bh - thick1 * 2 - sp(2, scale)).max(2), pal.accent);
        }
    }

    // Draw characters segment-by-segment respecting scroll_x & selection color
    let mut cur_x = inner_x - scroll_x;
    for (ci, ch) in rename.text.chars().enumerate() {
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let cw = text.measure_width(s, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        if cur_x + cw > inner_x && cur_x < clip_right {
            let col = if ci >= sel_a && ci < sel_b {
                pal.on_accent
            } else {
                pal.edit_text
            };
            surf.draw_text(text, cur_x, baseline, clip_right, s, FONT_LOGICAL_PX, scale, FontRole::UiRegular, col);
        }
        cur_x += cw;
        if cur_x >= clip_right {
            break;
        }
    }

    // Crisp vertical caret at `rename.cursor`
    let cur_b = rename.char_to_byte(rename.cursor);
    let caret_x = (inner_x + text.measure_width(&rename.text[..cur_b], FONT_LOGICAL_PX, scale, FontRole::UiRegular) - scroll_x)
        .clamp(inner_x, clip_right - thick1);
    let caret_col = if sel_a < sel_b && rename.cursor > sel_a && rename.cursor <= sel_b {
        pal.on_accent
    } else {
        pal.edit_text
    };
    let cap_h = text.cap_height_phys(FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let (caret_y, caret_h) = nfua_common_rs::text::caret_rect(baseline, cap_h);
    surf.fill_rect(caret_x, caret_y, thick1, caret_h, caret_col);

    out.rename_rect = Some(rect);
}

fn draw_line_simple(surf: &mut ShmSurface, x0: i32, y0: i32, x1: i32, y1: i32, thick: i32, c: Rgb) {
    let dx = (x1 - x0).abs();
    let dy = (y1 - y0).abs();
    let steps = dx.max(dy).max(1);
    let half = thick / 2;
    let t = thick.max(1);
    for i in 0..=steps {
        let x = x0 + (x1 - x0) * i / steps;
        let y = y0 + (y1 - y0) * i / steps;
        surf.fill_rect(x - half, y - half, t, t, c);
    }
}

/// Blend a single pixel into `ShmSurface`'s BGRA8888 buffer with alpha `0..=255`.
#[inline]
fn blend_px_bgra(surf: &mut ShmSurface, x: i32, y: i32, col: Rgb, alpha: u8) {
    if alpha == 0 || x < 0 || y < 0 {
        return;
    }
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if x >= w || y >= h {
        return;
    }
    let idx = ((y * w + x) * 4) as usize;
    let pix = surf.pixels_mut();
    if idx + 3 >= pix.len() {
        return;
    }
    if alpha == 255 {
        pix[idx] = col.2;
        pix[idx + 1] = col.1;
        pix[idx + 2] = col.0;
        pix[idx + 3] = 255;
        return;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    pix[idx] = ((col.2 as u32 * a + pix[idx] as u32 * inv + 127) / 255) as u8;
    pix[idx + 1] = ((col.1 as u32 * a + pix[idx + 1] as u32 * inv + 127) / 255) as u8;
    pix[idx + 2] = ((col.0 as u32 * a + pix[idx + 2] as u32 * inv + 127) / 255) as u8;
    pix[idx + 3] = 255;
}

/// Exact Euclidean distance from `(px, py)` to the line segment `(ax, ay)-(bx, by)`.
#[inline]
fn sdf_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 1e-6 {
        (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (px - (ax + dx * t)).hypot(py - (ay + dy * t))
}

/// Exact signed distance from `(px, py)` to a filled triangle `(v0, v1, v2)` (negative inside).
#[inline]
fn sdf_triangle(
    px: f32,
    py: f32,
    v0: (f32, f32),
    v1: (f32, f32),
    v2: (f32, f32),
) -> f32 {
    let d0 = sdf_segment(px, py, v0.0, v0.1, v1.0, v1.1);
    let d1 = sdf_segment(px, py, v1.0, v1.1, v2.0, v2.1);
    let d2 = sdf_segment(px, py, v2.0, v2.1, v0.0, v0.1);
    let dist = d0.min(d1).min(d2);
    let c0 = (v1.0 - v0.0) * (py - v0.1) - (v1.1 - v0.1) * (px - v0.0);
    let c1 = (v2.0 - v1.0) * (py - v1.1) - (v2.1 - v1.1) * (px - v1.0);
    let c2 = (v0.0 - v2.0) * (py - v2.1) - (v0.1 - v2.1) * (px - v2.0);
    let inside = (c0 >= 0.0 && c1 >= 0.0 && c2 >= 0.0) || (c0 <= 0.0 && c1 <= 0.0 && c2 <= 0.0);
    if inside { -dist } else { dist }
}

/// Exact distance from `(px, py)` to a clockwise circular arc starting at `start_ang`
/// and sweeping `sweep` radians (`0 < sweep < TAU`), yielding circular round caps at both ends.
#[inline]
fn sdf_arc(
    px: f32,
    py: f32,
    cx: f32,
    cy: f32,
    r: f32,
    start_ang: f32,
    sweep: f32,
) -> f32 {
    let dx = px - cx;
    let dy = py - cy;
    let mut rel = (dy.atan2(dx) - start_ang) % std::f32::consts::TAU;
    if rel < 0.0 {
        rel += std::f32::consts::TAU;
    }
    if rel <= sweep {
        (dx.hypot(dy) - r).abs()
    } else {
        let sx = cx + r * start_ang.cos();
        let sy = cy + r * start_ang.sin();
        let end_ang = start_ang + sweep;
        let ex = cx + r * end_ang.cos();
        let ey = cy + r * end_ang.sin();
        (px - sx).hypot(py - sy).min((px - ex).hypot(py - ey))
    }
}

pub(crate) fn draw_chevron(surf: &mut ShmSurface, cx: i32, cy: i32, dir: char, sz: i32, thick: i32, c: Rgb) {
    let half_t = (thick as f32 * 0.58).max(0.6);
    let fcx = cx as f32 + 0.5;
    let fcy = cy as f32 + 0.5;
    let fsz = (sz as f32).max(2.0);
    let fh = (fsz * 0.52).max(1.2);
    let (p0, p1, p2) = match dir {
        'r' => ((fcx - fh, fcy - fsz), (fcx + fh, fcy), (fcx - fh, fcy + fsz)),
        'l' => ((fcx + fh, fcy - fsz), (fcx - fh, fcy), (fcx + fh, fcy + fsz)),
        'd' => ((fcx - fsz, fcy - fh), (fcx, fcy + fh), (fcx + fsz, fcy - fh)),
        'u' => ((fcx - fsz, fcy + fh), (fcx, fcy - fh), (fcx + fsz, fcy + fh)),
        _ => return,
    };
    let pad = (half_t + 1.5).ceil() as i32;
    let min_x = p0.0.min(p1.0).min(p2.0).floor() as i32 - pad;
    let max_x = p0.0.max(p1.0).max(p2.0).ceil() as i32 + pad;
    let min_y = p0.1.min(p1.1).min(p2.1).floor() as i32 - pad;
    let max_y = p0.1.max(p1.1).max(p2.1).ceil() as i32 + pad;
    for py in min_y..=max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            let d = sdf_segment(fx, fy, p0.0, p0.1, p1.0, p1.1)
                .min(sdf_segment(fx, fy, p1.0, p1.1, p2.0, p2.1))
                - half_t;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.004 {
                blend_px_bgra(surf, px, py, c, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Exact 3x3 H-grid Help button from `widgets.py` (`HELP_GRID` + `HELP_CELLS`, strict 90° sharp squares).
fn draw_help_h(surf: &mut ShmSurface, x: i32, y: i32, px: i32, c: Rgb) {
    const HELP_CELLS: &[(i32, i32)] = &[
        (0, 0),
        (2, 0),
        (0, 1),
        (1, 1),
        (2, 1),
        (0, 2),
        (2, 2),
    ];
    let (sq, gap) = match px {
        16 => (4, 1),
        20 => (5, 2),
        24 => (6, 2),
        32 => (8, 2),
        40 => (10, 3),
        48 => (12, 4),
        64 => (16, 5),
        _ => ((px / 4).max(1), ((px as f32 * 0.075).round() as i32).max(1)),
    };
    let total = 3 * sq + 2 * gap;
    let off = (px - total) / 2;
    for &(col, row) in HELP_CELLS {
        surf.fill_rect(
            x + off + col * (sq + gap),
            y + off + row * (sq + gap),
            sq,
            sq,
            c,
        );
    }
}

/// Strip Unicode BiDi override/isolate control characters (`U+202A..=U+202E`, `U+2066..=U+2069`)
/// so filenames like `report_\u{202E}fdp.sh` can never visually spoof `report_hs.pdf`.
pub fn sanitize_display_filename(raw: &str) -> String {
    if !raw
        .chars()
        .any(|c| matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
    {
        return raw.to_string();
    }
    raw.chars()
        .filter(|&c| !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        .collect()
}

fn is_always_visible_exec_ext(ext: &str) -> bool {
    ext.eq_ignore_ascii_case("desktop")
        || ext.eq_ignore_ascii_case("appimage")
        || ext.eq_ignore_ascii_case("sh")
        || ext.eq_ignore_ascii_case("run")
        || ext.eq_ignore_ascii_case("py")
}

pub(crate) fn display_entry_name(e: &DirEntryItem, show_ext: bool) -> String {
    let clean = sanitize_display_filename(&e.name);
    if e.is_dir || show_ext {
        return clean;
    }
    if let Some(dot) = clean.rfind('.') {
        if dot > 0 {
            let ext = &clean[dot + 1..];
            if is_always_visible_exec_ext(ext) {
                return clean;
            }
            return clean[..dot].to_string();
        }
    }
    clean
}

pub fn build_breadcrumbs(
    loc: &Location,
    local_drives: &[DriveInfo],
    net_drives: &[DriveInfo],
) -> Vec<(String, Location)> {
    match loc {
        Location::ThisPc => vec![(sidebar_special_label("pc").into(), Location::ThisPc)],
        Location::QuickAccess => vec![(sidebar_special_label("qa").into(), Location::QuickAccess)],
        Location::Recent => vec![(sidebar_special_label("recent").into(), Location::Recent)],
        Location::Network => vec![(sidebar_special_label("net").into(), Location::Network)],
        Location::NetworkHost(h) => vec![
            (sidebar_special_label("net").into(), Location::Network),
            (crate::netdisc::friendly_host(h), Location::NetworkHost(h.clone())),
        ],
        Location::Trash => vec![(sidebar_special_label("trash").into(), Location::Trash)],
        Location::Dir(path) => {
            let norm = fs_ops::normalize_path(path);
            let mut crumbs = vec![(sidebar_special_label("pc").into(), Location::ThisPc)];
            if let Some(drv) = fs_ops::drive_for(&norm, local_drives, net_drives) {
                let mp = drv
                    .mount_point
                    .as_deref()
                    .map(fs_ops::normalize_path)
                    .unwrap_or_else(|| PathBuf::from("/"));
                crumbs.push((drv.display_name(), Location::Dir(mp.clone())));
                if let Ok(rel) = norm.strip_prefix(&mp) {
                    let mut cur = mp;
                    for comp in rel.components() {
                        let s = comp.as_os_str().to_string_lossy().into_owned();
                        if s.is_empty() {
                            continue;
                        }
                        cur = cur.join(&s);
                        crumbs.push((s, Location::Dir(cur.clone())));
                    }
                }
            } else {
                let mut cur = PathBuf::from("/");
                crumbs.push(("/".into(), Location::Dir(cur.clone())));
                for comp in norm.components().skip(1) {
                    let s = comp.as_os_str().to_string_lossy().into_owned();
                    cur = cur.join(&s);
                    crumbs.push((s, Location::Dir(cur.clone())));
                }
            }
            crumbs
        }
        Location::Search { scope, query } => {
            let mut crumbs = if let Some(dir) = scope {
                build_breadcrumbs(&Location::Dir(dir.clone()), local_drives, net_drives)
            } else {
                vec![(sidebar_special_label("pc").into(), Location::ThisPc)]
            };
            let lbl = if query.trim().is_empty() {
                i18n::tr("Search Results").to_owned()
            } else {
                format!("{}: {}", i18n::tr("Search"), query.trim())
            };
            crumbs.push((lbl, loc.clone()));
            crumbs
        }
        Location::Archive { archive_path, inner_dir } => {
            let mut crumbs = build_breadcrumbs(&archive_parent(archive_path), local_drives, net_drives);
            let arc_name = archive_path
                .file_name()
                .and_then(|s| s.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| archive_path.display().to_string());
            crumbs.push((
                arc_name,
                Location::Archive {
                    archive_path: archive_path.clone(),
                    inner_dir: String::new(),
                },
            ));
            let norm_inner = archive_fs::normalize_inner_dir(inner_dir);
            if !norm_inner.is_empty() {
                let mut acc = String::new();
                for seg in norm_inner.split('/') {
                    if !acc.is_empty() {
                        acc.push('/');
                    }
                    acc.push_str(seg);
                    crumbs.push((
                        seg.to_string(),
                        Location::Archive {
                            archive_path: archive_path.clone(),
                            inner_dir: acc.clone(),
                        },
                    ));
                }
            }
            crumbs
        }
    }
}

/// The folder that holds an archive: on the disk, or inside another archive.
pub fn archive_parent(archive_path: &Path) -> Location {
    match archive_fs::nested_origin(archive_path) {
        Some((outer, member)) => Location::Archive {
            archive_path: outer,
            inner_dir: archive_fs::split_member(&member).0.to_string(),
        },
        None => Location::Dir(archive_path.parent().unwrap_or(Path::new("/")).to_path_buf()),
    }
}

/// Size column of the Details view: empty for folders, whose size is not known.
pub(crate) fn size_cell_text(e: &DirEntryItem) -> String {
    if e.is_dir {
        String::new()
    } else {
        fs_ops::fmt_kb(e.size)
    }
}

/// The window manager owns the floating clip. Match its radius on the
/// inside of Explorer's one-logical-pixel client border.
pub fn render_window(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
    radius: i32,
) -> LayoutOutput {
    let layout = render_explorer(surf, text, icons, pal, scale, st);
    if !st.native_frame && !st.maximized {
        nfua_ui::math_ui::paint_csd_corners(surf, radius, sp(1, scale).max(1), pal.window_frame);
    }
    layout
}

pub fn render_explorer(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
) -> LayoutOutput {
    // Thumbnails requested during this paint are the visible ones: stamp them with a fresh
    // frame, then drop queued work for cells that are no longer painted (scrolled away).
    icons.begin_thumb_frame();
    let out = render_explorer_frame(surf, text, icons, pal, scale, st);
    icons.end_thumb_frame();
    out
}

fn render_explorer_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
) -> LayoutOutput {
    let mut out = LayoutOutput::default();
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if w <= 8 || h <= 8 {
        return out;
    }

    let tab = &st.tabs[st.active_tab.min(st.tabs.len().saturating_sub(1))];
    let full = st.native_frame || st.maximized;
    let m = if full { 0 } else { sp(1, scale).max(1) };

    if m > 0 {
        surf.fill_rect(0, 0, w, h, pal.window_frame);
    }

    let ix = m;
    let iw = w - m * 2;
    let mut y = m;

    let px16 = sp(16, scale) as u32;
    let thick1 = sp(1, scale).max(1);

    // ------------------------------------------------------------------
    // 1. Custom Frameless Title Bar (27px logical) when !native_frame
    // ------------------------------------------------------------------
    let title_h = if st.native_frame { 0 } else { sp(27, scale) };
    out.title_h_px = title_h;
    if title_h > 0 {
        let title_bg = if st.active_window {
            if st.frames.title_follow_accent {
                pal.accent
            } else if let Some(c) = st.frames.title_active {
                c
            } else {
                pal.title
            }
        } else {
            pal.title
        };
        let fg_active = if st.active_window
            && (st.frames.title_follow_accent || st.frames.title_active.is_some())
        {
            if crate::theme_pal::is_light_rgb(title_bg) {
                (0, 0, 0)
            } else {
                (255, 255, 255)
            }
        } else {
            pal.text
        };
        let fg = if st.active_window { fg_active } else { pal.title_inactive };
        surf.fill_rect(ix, y, iw, title_h, title_bg);

        let loc_icon = tab.loc.icon_with_drives(st.local_drives, st.net_drives);
        if let Some(pix) = icons.load(&loc_icon, px16) {
            surf.blit_icon(ix + sp(4, scale), y + sp(6, scale), &pix);
        }
        let show_qat = tab.loc != Location::ThisPc;
        let title_x = if show_qat {
            surf.fill_rect(ix + sp(25, scale), y + sp(7, scale), thick1, sp(14, scale), pal.qat_line);
            let mut qx = ix + sp(33, scale);

            if st.qat_props {
                // QAT: Properties button
                let q_props = (qx, y + sp(3, scale), sp(22, scale), sp(21, scale));
                if st.hover_id == Some("qat:props") {
                    pal.fill_highlight(surf, q_props.0, q_props.1, q_props.2, q_props.3, pal.tab_hover, 6, 0, scale);
                }
                surf.fill_rect(qx + sp(5, scale), y + sp(7, scale), sp(11, scale), sp(13, scale), pal.qat_sheet);
                let tt = sp(2, scale).max(1);
                draw_line_simple(surf, qx + sp(7, scale), y + sp(13, scale), qx + sp(10, scale), y + sp(16, scale), tt, pal.qat_tick);
                draw_line_simple(surf, qx + sp(10, scale), y + sp(16, scale), qx + sp(15, scale), y + sp(10, scale), tt, pal.qat_tick);
                out.hits.push(HitRect { id: "qat:props".into(), x: q_props.0, y: q_props.1, w: q_props.2, h: q_props.3 });
                qx += sp(22, scale);
            }

            if st.qat_new_folder {
                // QAT: New folder button
                let can_new = tab.loc.as_dir().is_some();
                let q_new = (qx, y + sp(3, scale), sp(22, scale), sp(21, scale));
                if can_new && st.hover_id == Some("qat:newfolder") {
                    pal.fill_highlight(surf, q_new.0, q_new.1, q_new.2, q_new.3, pal.tab_hover, 6, 0, scale);
                }
                if let Some(pix) = icons.load("folder", px16) {
                    surf.blit_icon(qx + sp(3, scale), y + sp(6, scale), &pix);
                }
                out.hits.push(HitRect { id: "qat:newfolder".into(), x: q_new.0, y: q_new.1, w: q_new.2, h: q_new.3 });
                qx += sp(22, scale);
            }

            // QAT customize dropdown button
            let q_cust = (qx, y + sp(3, scale), sp(16, scale), sp(21, scale));
            if st.hover_id == Some("qat:customize") {
                pal.fill_highlight(surf, q_cust.0, q_cust.1, q_cust.2, q_cust.3, pal.tab_hover, 6, 0, scale);
            }
            surf.fill_rect(qx + sp(5, scale), y + sp(11, scale), sp(6, scale), thick1, fg);
            draw_chevron(surf, qx + sp(8, scale), y + sp(15, scale), 'd', sp(3, scale), thick1, fg);
            out.hits.push(HitRect { id: "qat:customize".into(), x: q_cust.0, y: q_cust.1, w: q_cust.2, h: q_cust.3 });
            surf.fill_rect(qx + sp(18, scale), y + sp(7, scale), thick1, sp(14, scale), pal.qat_line);

            qx + sp(26, scale)
        } else {
            ix + sp(26, scale)
        };

        // Title text
        let btn_w = sp(46, scale);
        let title_max = (ix + iw - btn_w * 3 - sp(8, scale) - title_x).max(0);
        let title_str = text.elide_right(
            &tab.loc.title_with_drives(st.local_drives, st.net_drives),
            title_max,
            FONT_LOGICAL_PX,
            scale,
            FontRole::UiRegular,
        );
        draw_vcentered(surf, text, &title_str, title_x, y, title_h, title_x + title_max, scale, fg);

        // Caption buttons: Min, Max, Close
        for (idx, bname) in ["min", "max", "close"].iter().enumerate() {
            let bx = ix + iw - btn_w * (3 - idx as i32);
            let id = format!("btn:{bname}");
            let hov = st.hover_id == Some(id.as_str());
            if hov {
                let hcol = if *bname == "close" { pal.close_hover } else { pal.tab_hover };
                surf.fill_rect(bx, y, btn_w, title_h, hcol);
            }
            let cx = bx + btn_w / 2;
            let cy = y + title_h / 2;
            let gcol = if *bname == "close" && hov { theme::contrast_ink(pal.close_hover) } else { fg };
            match *bname {
                "min" => {
                    surf.fill_rect(cx - sp(5, scale), cy, sp(10, scale), thick1, gcol);
                }
                "max" => {
                    surf.stroke_rect(cx - sp(5, scale), cy - sp(5, scale), sp(10, scale), sp(10, scale), thick1, gcol);
                }
                _ => {
                    draw_line_simple(surf, cx - sp(5, scale), cy - sp(5, scale), cx + sp(5, scale), cy + sp(5, scale), thick1, gcol);
                    draw_line_simple(surf, cx + sp(5, scale), cy - sp(5, scale), cx - sp(5, scale), cy + sp(5, scale), thick1, gcol);
                }
            }
            out.hits.push(HitRect { id, x: bx, y, w: btn_w, h: title_h });
        }
        y += title_h;
    }

    // ------------------------------------------------------------------
    // 2. Menubar / Ribbon Tab Row (24px logical)
    // ------------------------------------------------------------------
    if st.show_ribbon {
        let tab_h = sp(24, scale);
        surf.fill_rect(ix, y, iw, tab_h, pal.tabrow);
        surf.fill_rect(ix, y + tab_h - thick1, iw, thick1, pal.tabrow_line);

        let menu_tabs: &[&str] = if tab.loc == Location::ThisPc {
            &["File", "Computer", "View"]
        } else {
            &["File", "Home", "Share", "View"]
        };
        let mut mx = ix;
        for &tname in menu_tabs {
            let disp = menubar_tab_display(tname);
            let lbl_w = text.measure_width(disp.as_ref(), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            let tw = if tname == "File" {
                sp(55, scale).max(lbl_w + sp(20, scale))
            } else {
                lbl_w + sp(23, scale)
            };
            let id = format!("tab:{tname}");
            let hov = st.hover_id == Some(id.as_str()) || st.open_menu_tab == Some(tname);
            if pal.modern && tname == "File" {
                widgets::draw_hover_pill(surf, mx + sp(1, scale), y + sp(2, scale), tw - sp(2, scale), tab_h - sp(4, scale), if hov { pal.file_hover } else { pal.file }, 6, scale);
            } else if tname == "File" {
                surf.fill_rect(mx, y, tw, tab_h, if hov { pal.file_hover } else { pal.file });
            } else if hov && pal.modern {
                widgets::draw_hover_pill(surf, mx + sp(1, scale), y + sp(2, scale), tw - sp(2, scale), tab_h - sp(4, scale), pal.tab_hover, 6, scale);
            } else if hov {
                surf.fill_rect(mx, y, tw, tab_h, pal.tab_hover);
            }
            let tcol = if tname == "File" { theme::contrast_ink(pal.file) } else { pal.text };
            draw_vcentered(surf, text, disp, mx + (tw - lbl_w) / 2, y, tab_h, mx + tw, scale, tcol);
            out.hits.push(HitRect { id, x: mx, y, w: tw, h: tab_h });
            out.menubar_rects.push((tname.to_string(), mx, y, tw, tab_h));
            mx += tw;
        }

        // Right-aligned Help button (? — strict 90° 3x3 H-grid in accent color)
        let help_w = sp(24, scale);
        let help_x = ix + iw - help_w;
        let help_col = theme::ensure_visible_on_bg(
            if st.hover_id == Some("tab:?") { pal.help_hover } else { pal.accent },
            pal.tabrow,
            3.0,
        );
        let h_sz = sp(16, scale);
        draw_help_h(surf, help_x + (help_w - h_sz) / 2, y + (tab_h - h_sz) / 2, h_sz, help_col);
        out.hits.push(HitRect { id: "tab:?".into(), x: help_x, y, w: help_w, h: tab_h });
        y += tab_h;
    }
    // Empty space of the title bar and the menu tab row is window caption (drag / double-click).
    out.caption_h_px = if st.native_frame { 0 } else { y };

    // ------------------------------------------------------------------
    // 3. Chrome / Address / Search Row (37px logical)
    // ------------------------------------------------------------------
    let chrome_h = sp(37, scale);
    surf.fill_rect(ix, y, iw, chrome_h, pal.chrome);
    surf.fill_rect(ix, y + chrome_h - thick1, iw, thick1, pal.chrome_line);

    let addr_tab = if st.active_pane == 1 {
        st.secondary_tab.unwrap_or(tab)
    } else {
        tab
    };
    let mut bx = ix + sp(5, scale);
    let can_back = !addr_tab.back.is_empty();
    let can_fwd = !addr_tab.fwd.is_empty();
    let can_up = match &addr_tab.loc {
        Location::ThisPc => false,
        Location::Dir(p) => p != Path::new("/"),
        _ => true,
    };
    let nav_btns = [
        ("nav:back", sp(29, scale), can_back),
        ("nav:fwd", sp(29, scale), can_fwd),
        ("nav:recent", sp(16, scale), can_back || can_fwd),
        ("nav:up", sp(25, scale), can_up),
    ];
    let arrow_thick = (scale * 1.25).round() as i32;
    for (id, bw, enabled) in nav_btns {
        let col = if !enabled {
            pal.disabled
        } else if st.hover_id == Some(id) {
            pal.arrow_hover
        } else {
            pal.text
        };
        let cx = bx + bw / 2;
        let cy = y + chrome_h / 2;
        match id {
            "nav:back" => {
                draw_line_simple(surf, cx - sp(6, scale), cy, cx + sp(6, scale), cy, arrow_thick, col);
                draw_line_simple(surf, cx - sp(1, scale), cy - sp(5, scale), cx - sp(6, scale), cy, arrow_thick, col);
                draw_line_simple(surf, cx - sp(6, scale), cy, cx - sp(1, scale), cy + sp(5, scale), arrow_thick, col);
            }
            "nav:fwd" => {
                draw_line_simple(surf, cx - sp(6, scale), cy, cx + sp(6, scale), cy, arrow_thick, col);
                draw_line_simple(surf, cx + sp(1, scale), cy - sp(5, scale), cx + sp(6, scale), cy, arrow_thick, col);
                draw_line_simple(surf, cx + sp(6, scale), cy, cx + sp(1, scale), cy + sp(5, scale), arrow_thick, col);
            }
            "nav:up" => {
                draw_line_simple(surf, cx, cy - sp(6, scale), cx, cy + sp(6, scale), arrow_thick, col);
                draw_line_simple(surf, cx - sp(5, scale), cy - sp(1, scale), cx, cy - sp(6, scale), arrow_thick, col);
                draw_line_simple(surf, cx, cy - sp(6, scale), cx + sp(5, scale), cy - sp(1, scale), arrow_thick, col);
            }
            _ => {
                draw_chevron(surf, cx, cy, 'd', sp(3, scale), thick1, col);
            }
        }
        out.hits.push(HitRect { id: id.into(), x: bx, y, w: bw, h: chrome_h });
        bx += bw;
    }

    let box_h = sp(22, scale);
    let box_y = y + (chrome_h - box_h) / 2;
    let avail_w = (ix + iw - sp(12, scale) - bx - sp(1, scale)).max(sp(200, scale));
    let search_w = ((avail_w - sp(12, scale)) / 5).clamp(sp(120, scale), sp(330, scale));
    let addr_x = bx + sp(1, scale);
    let addr_w = (avail_w - sp(12, scale) - search_w).max(sp(120, scale));
    let search_x = addr_x + addr_w + sp(12, scale);

    out.addr_rect = (addr_x, box_y, addr_w, box_h);
    out.search_rect = (search_x, box_y, search_w, box_h);

    // Draw Address Bar
    if pal.modern {
        let hov = st.hover_id.is_some_and(|h| h.starts_with("addr") || h.starts_with("crumb"));
        let ws = WidgetState { focused: st.addr_editing, hovered: hov, ..Default::default() };
        widgets::draw_input(surf, addr_x, box_y, addr_w, box_h, &pal.tok, ws, MODERN_FIELD_R, scale);
    } else {
        surf.fill_rect(addr_x, box_y, addr_w, box_h, pal.nav);
        surf.stroke_rect(addr_x, box_y, addr_w, box_h, thick1, if st.addr_editing { pal.field_focus } else { pal.border });
    }
    let ref_w = sp(22, scale);
    let drop_w = sp(18, scale);
    let ref_x = addr_x + addr_w - ref_w;
    let drop_x = ref_x - drop_w - thick1;
    if pal.modern {
        surf.fill_rect(ref_x - thick1, box_y + sp(4, scale), thick1, box_h - sp(8, scale), pal.border);
    } else {
        surf.fill_rect(ref_x - thick1, box_y, thick1, box_h, pal.border);
    }

    if let Some(pix) = icons.load(&addr_tab.loc.icon_with_drives(st.local_drives, st.net_drives), px16) {
        surf.blit_icon(addr_x + sp(4, scale), box_y + sp(3, scale), &pix);
    }

    if st.addr_editing {
        let tx = addr_x + sp(26, scale);
        let max_tw = (drop_x - tx - sp(4, scale)).max(sp(16, scale));
        out.addr_text_x = tx;
        out.addr_scroll_x = draw_line_edit_field(surf, text, pal, st.addr_edit, tx, box_y, box_h, max_tw, thick1, scale);
        out.hits.push(HitRect {
            id: "addr:edit".into(),
            x: addr_x,
            y: box_y,
            w: (drop_x - addr_x).max(0),
            h: box_h,
        });
    } else {
        let crumbs = build_breadcrumbs(&addr_tab.loc, st.local_drives, st.net_drives);
        let mut cx = addr_x + sp(24, scale);
        let chev_w = sp(15, scale);
        // Reserve trailing clickable whitespace for entering edit mode even on deep paths.
        let reserve_edit = sp(32, scale).min(((drop_x - cx) / 4).max(0));
        let limit_x = (drop_x - sp(4, scale) - reserve_edit).max(cx + chev_w + sp(24, scale)).min(drop_x);
        let widths: Vec<i32> = crumbs
            .iter()
            .map(|(label, _)| text.measure_width(label, FONT_LOGICAL_PX, scale, FontRole::UiRegular) + sp(8, scale))
            .collect();
        let mut start_idx = 0usize;
        let max_span = (limit_x - cx - chev_w).max(sp(24, scale));
        while crumbs.len().saturating_sub(start_idx) > 1 {
            let total: i32 = widths[start_idx..].iter().map(|&w| w + chev_w).sum();
            if total <= max_span {
                break;
            }
            start_idx += 1;
        }
        if start_idx > 0 {
            if st.hover_id == Some("crumb_overflow") {
                if pal.modern {
                    widgets::draw_hover_pill(surf, cx, box_y + sp(3, scale), chev_w, box_h - sp(6, scale), pal.crumb_hover, 6, scale);
                } else {
                    surf.fill_rect(cx, box_y + thick1, chev_w, box_h - thick1 * 2, pal.crumb_hover);
                }
            }
            draw_vcentered(surf, text, "\u{00ab}", cx + sp(3, scale), box_y, box_h, cx + chev_w, scale, pal.text);
            out.hits.push(HitRect { id: "crumb_overflow".into(), x: cx, y: box_y, w: chev_w, h: box_h });
        } else {
            if st.hover_id == Some("crumb_root") {
                if pal.modern {
                    widgets::draw_hover_pill(surf, cx, box_y + sp(3, scale), chev_w, box_h - sp(6, scale), pal.crumb_near, 6, scale);
                } else {
                    surf.fill_rect(cx, box_y + thick1, chev_w, box_h - thick1 * 2, pal.crumb_near);
                }
            }
            draw_chevron(surf, cx + chev_w / 2, box_y + box_h / 2, 'r', sp(3, scale), thick1, pal.text);
            out.hits.push(HitRect { id: "crumb_root".into(), x: cx, y: box_y, w: chev_w, h: box_h });
        }
        cx += chev_w;
        for i in start_idx..crumbs.len() {
            let (label, _) = &crumbs[i];
            let avail = (limit_x - cx).max(0);
            if avail <= sp(8, scale) {
                break;
            }
            let lw = widths[i].min(avail);
            let cid = format!("crumb:{i}");
            if st.hover_id == Some(cid.as_str()) {
                if pal.modern {
                    widgets::draw_hover_pill(surf, cx, box_y + sp(3, scale), lw, box_h - sp(6, scale), pal.crumb_hover, 6, scale);
                } else {
                    surf.fill_rect(cx, box_y + thick1, lw, box_h - thick1 * 2, pal.crumb_hover);
                }
            }
            let drawn = text.elide_right(label, (lw - sp(8, scale)).max(0), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &drawn, cx + sp(4, scale), box_y, box_h, cx + lw, scale, pal.text);
            out.hits.push(HitRect { id: cid, x: cx, y: box_y, w: lw, h: box_h });
            cx += lw;
            if cx + chev_w <= limit_x {
                let ch_id = format!("crumb_chev:{i}");
                if st.hover_id == Some(ch_id.as_str()) {
                    surf.fill_rect(cx, box_y + thick1, chev_w, box_h - thick1 * 2, pal.crumb_near);
                }
                draw_chevron(surf, cx + chev_w / 2, box_y + box_h / 2, 'r', sp(3, scale), thick1, pal.text);
                out.hits.push(HitRect { id: ch_id, x: cx, y: box_y, w: chev_w, h: box_h });
                cx += chev_w;
            }
        }
        if cx < drop_x {
            out.hits.push(HitRect { id: "addr:edit".into(), x: cx, y: box_y, w: drop_x - cx, h: box_h });
        }
    }

    if st.hover_id == Some("addr:drop") {
        surf.fill_rect(drop_x, box_y + thick1, drop_w, box_h - thick1 * 2, pal.crumb_near);
    }
    draw_chevron(surf, drop_x + drop_w / 2, box_y + box_h / 2, 'd', sp(3, scale), thick1, pal.text);
    out.hits.push(HitRect { id: "addr:drop".into(), x: drop_x, y: box_y, w: drop_w, h: box_h });

    if st.hover_id == Some("addr:refresh") {
        if pal.modern {
            widgets::draw_hover_pill(surf, ref_x + sp(1, scale), box_y + sp(3, scale), ref_w - sp(4, scale), box_h - sp(6, scale), pal.crumb_near, 6, scale);
        } else {
            surf.fill_rect(ref_x, box_y + thick1, ref_w - thick1, box_h - thick1 * 2, pal.crumb_near);
        }
    }
    draw_refresh_glyph(surf, ref_x + ref_w / 2, box_y + box_h / 2, sp(5, scale), thick1, pal.text);
    out.hits.push(HitRect { id: "addr:refresh".into(), x: ref_x, y: box_y, w: ref_w, h: box_h });

    // Draw Search Box
    if pal.modern {
        let hov = st.hover_id.is_some_and(|h| h.starts_with("search"));
        let ws = WidgetState { focused: st.search_focused, hovered: hov, ..Default::default() };
        widgets::draw_input(surf, search_x, box_y, search_w, box_h, &pal.tok, ws, MODERN_FIELD_R, scale);
    } else {
        surf.fill_rect(search_x, box_y, search_w, box_h, pal.nav);
        surf.stroke_rect(search_x, box_y, search_w, box_h, thick1, if st.search_focused { pal.field_focus } else { pal.border });
    }
    // Push "search:box" BEFORE "search:go" and "search:clear" so reverse hit-testing hits buttons first!
    out.hits.push(HitRect { id: "search:box".into(), x: search_x, y: box_y, w: search_w, h: box_h });
    out.search_text_x = search_x + sp(7, scale);
    out.search_scroll_x = 0;
    if tab.filter.is_empty() {
        let search_txt_max = (search_w - sp(28, scale)).max(0);
        let ph = format!("{} {}", i18n::t(MsgKey::Search), tab.loc.title_with_drives(st.local_drives, st.net_drives));
        let ph_e = text.elide_right(&ph, search_txt_max, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, &ph_e, search_x + sp(7, scale), box_y, box_h, search_x + search_w - sp(22, scale), scale, pal.disabled);
        if st.search_focused {
            surf.fill_rect(search_x + sp(7, scale), box_y + sp(3, scale), thick1, box_h - sp(6, scale), pal.text);
        }
        let gx = search_x + search_w - sp(13, scale);
        let gy = box_y + box_h / 2;
        draw_search_glyph(surf, gx, gy, sp(4, scale), thick1, pal.search_glyph);
    } else {
        let btn_w = sp(20, scale);
        let clear_x = search_x + search_w - btn_w;
        let go_x = clear_x - btn_w;
        let tx = search_x + sp(7, scale);
        let search_txt_max = (go_x - tx - sp(3, scale)).max(sp(16, scale));
        if st.search_focused {
            out.search_scroll_x = draw_line_edit_field(surf, text, pal, st.search_edit, tx, box_y, box_h, search_txt_max, thick1, scale);
        } else {
            let q_e = text.elide_right(&tab.filter, search_txt_max, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            let _ = draw_vcentered(surf, text, &q_e, tx, box_y, box_h, go_x - sp(2, scale), scale, pal.text);
        }
        if st.hover_id == Some("search:go") {
            surf.fill_rect(go_x, box_y + thick1, btn_w, box_h - thick1 * 2, pal.crumb_near);
        }
        draw_search_glyph(surf, go_x + btn_w / 2, box_y + box_h / 2, sp(4, scale), thick1, pal.text);
        out.hits.push(HitRect {
            id: "search:go".into(),
            x: go_x,
            y: box_y,
            w: btn_w,
            h: box_h,
        });

        if st.hover_id == Some("search:clear") {
            surf.fill_rect(clear_x, box_y + thick1, btn_w - thick1, box_h - thick1 * 2, pal.crumb_near);
        }
        let cx = clear_x + btn_w / 2;
        let cy = box_y + box_h / 2;
        let cs = sp(4, scale);
        draw_line_simple(surf, cx - cs, cy - cs, cx + cs, cy + cs, thick1, pal.text);
        draw_line_simple(surf, cx + cs, cy - cs, cx - cs, cy + cs, thick1, pal.text);
        out.hits.push(HitRect {
            id: "search:clear".into(),
            x: clear_x,
            y: box_y,
            w: btn_w,
            h: box_h,
        });
    }
    y += chrome_h;

    // ------------------------------------------------------------------
    // 4. Main Body (Navigation Pane + Splitter + Content Pane)
    // ------------------------------------------------------------------
    let status_h = sp(22, scale);
    let body_y = y;
    let body_h = (h - m - status_h - body_y).max(sp(80, scale));
    let nav_w = if st.nav_visible {
        sp(st.nav_width_log.clamp(120, 420), scale)
    } else {
        0
    };
    let split_w = if st.nav_visible { sp(3, scale) } else { 0 };
    let content_x = ix + nav_w + split_w;
    let content_w = (iw - nav_w - split_w).max(sp(120, scale));

    out.nav_rect = (ix, body_y, nav_w, body_h);
    out.splitter_rect = (ix + nav_w, body_y, split_w, body_h);

    // ---- 4A. Left Navigation Pane (scrollable to very last item + crisp thin scrollbar)
    if st.nav_visible {
        surf.fill_rect(ix, body_y, nav_w, body_h, pal.nav);
        surf.fill_rect(ix + nav_w, body_y, split_w, body_h, pal.splitter);
        let row_h = sp(24, scale);
        let top_pad = sp(2, scale);
        let bot_pad = sp(4, scale);
        let sep_gap = sp(12, scale);

        struct NavRow {
            id: String,
            label: String,
            icon_name: String,
            depth: i32,
            is_current: bool,
            pinned: bool,
            y_off: i32,
        }

        let mut rows: Vec<NavRow> = Vec::with_capacity(32);
        let mut cy_off = top_pad;
        let mut push_row = |id: String, label: String, icon_name: String, depth: i32, is_current: bool, pinned: bool, gap_before: i32| {
            cy_off += gap_before;
            rows.push(NavRow {
                id,
                label,
                icon_name,
                depth,
                is_current,
                pinned,
                y_off: cy_off,
            });
            cy_off += row_h;
        };

        push_row("navitem:qa".into(), sidebar_special_label("qa").into(), "quick_access".into(), 0, tab.loc == Location::QuickAccess, false, 0);
        if st.qa_expanded {
            for (i, p) in st.pins.iter().enumerate() {
                if !p.is_dir() {
                    continue;
                }
                let lbl = sidebar_pin_label(p);
                let ic = fs_ops::qa_icon_name(p).to_string();
                let is_cur = tab.loc == Location::Dir(p.clone());
                push_row(format!("navpin:{i}"), lbl, ic, 1, is_cur, true, 0);
            }
        }
        push_row("navitem:recent".into(), sidebar_special_label("recent").into(), "qa_recent".into(), 0, tab.loc == Location::Recent, false, 0);
        push_row("navitem:pc".into(), sidebar_special_label("pc").into(), "this_pc".into(), 0, tab.loc == Location::ThisPc, false, sep_gap);
        if st.pc_expanded {
            for (i, d) in st.local_drives.iter().chain(st.net_drives.iter()).enumerate() {
                let is_cur = d.mount_point.as_ref().map(|mp| tab.loc == Location::Dir(mp.clone())).unwrap_or(false);
                push_row(format!("navdrv:{i}"), d.display_name(), d.icon_name().into(), 1, is_cur, false, 0);
            }
        }
        push_row("navitem:net".into(), sidebar_special_label("net").into(), "network".into(), 0, tab.loc == Location::Network, false, 0);
        let tr_icon = if fs_ops::trash_is_nonempty() { "trash_full" } else { "trash_empty" };
        push_row("navitem:trash".into(), sidebar_special_label("trash").into(), tr_icon.into(), 0, tab.loc == Location::Trash, false, 0);

        let total_nav_h = cy_off + bot_pad;
        out.nav_max_scroll = (total_nav_h - body_h).max(0);
        let nav_scroll = st.nav_scroll.clamp(0, out.nav_max_scroll);
        let need_nav_sb = out.nav_max_scroll > 0;
        let nav_sb_w = if need_nav_sb { sp(8, scale) } else { 0 };
        let inner_nav_w = (nav_w - nav_sb_w).max(0);

        for r in &rows {
            let ry = body_y + r.y_off - nav_scroll;
            if ry < body_y || ry + row_h > body_y + body_h {
                continue;
            }
            let hov = st.hover_id == Some(r.id.as_str());
            let nav_inset = if pal.modern { sp(4, scale) } else { 0 };
            if r.is_current {
                pal.fill_highlight(surf, ix, ry, inner_nav_w, row_h, if hov { pal.nav_current_hover } else { pal.nav_current }, 6, nav_inset, scale);
            } else if hov {
                pal.fill_highlight(surf, ix, ry, inner_nav_w, row_h, pal.nav_hover, 6, nav_inset, scale);
            }
            let icon_x = ix + sp(26 + if r.depth >= 1 { 6 } else { 0 } + 10 * (r.depth - 1).max(0), scale);
            if let Some(pix) = icons.load(&r.icon_name, px16) {
                surf.blit_icon(icon_x, ry + (row_h - px16 as i32) / 2, &pix);
            }
            let mut right_x = ix + inner_nav_w - sp(4, scale);
            if r.pinned {
                let pin_id = format!("unpin:{}", r.id);
                let pin_box = (ix + inner_nav_w - sp(25, scale), ry + sp(2, scale), sp(20, scale), row_h - sp(4, scale));
                if st.hover_id == Some(pin_id.as_str()) {
                    surf.fill_rect(pin_box.0, pin_box.1, pin_box.2, pin_box.3, pal.unpin);
                    let cx = pin_box.0 + pin_box.2 / 2;
                    let cy = pin_box.1 + pin_box.3 / 2;
                    let cs = sp(3, scale);
                    draw_line_simple(surf, cx - cs, cy - cs, cx + cs, cy + cs, thick1, theme::contrast_ink(pal.unpin));
                    draw_line_simple(surf, cx + cs, cy - cs, cx - cs, cy + cs, thick1, theme::contrast_ink(pal.unpin));
                } else if let Some(pix) = icons.load("pin", sp(12, scale) as u32) {
                    surf.blit_icon(ix + inner_nav_w - sp(21, scale), ry + (row_h - sp(12, scale)) / 2, &pix);
                }
                out.hits.push(HitRect { id: pin_id, x: pin_box.0, y: pin_box.1, w: pin_box.2, h: pin_box.3 });
                right_x = ix + inner_nav_w - sp(28, scale);
            }
            let tx = icon_x + sp(17 + if r.depth > 0 { 1 } else { 0 }, scale);
            let lbl = text.elide_right(&r.label, (right_x - tx).max(0), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &lbl, tx, ry, row_h, right_x, scale, pal.text);
            out.hits.push(HitRect { id: r.id.clone(), x: ix, y: ry, w: (right_x - ix).max(0), h: row_h });
        }

        if need_nav_sb {
            let sbx = ix + nav_w - nav_sb_w;
            let min_thumb = VScrollbar::min_thumb_px(nav_sb_w, body_h).max(sp(24, scale));
            if let Some(sb) = VScrollbar::compute(
                sbx,
                body_y,
                nav_sb_w,
                body_h,
                body_h,
                total_nav_h,
                nav_scroll,
                min_thumb,
                sp(16, scale).max(16),
            ) {
                surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
                let hcol = if st.hover_id == Some("nav:scroll") || st.dragging_nav_scroll {
                    pal.scroll_handle_hover
                } else {
                    pal.scroll_handle
                };
                draw_thumb(
                    surf,
                    pal,
                    sb.track_x + thick1,
                    sb.thumb_y,
                    (sb.track_w - thick1 * 2).max(2),
                    sb.thumb_h,
                    hcol,
                );
                out.nav_sb = Some(sb);
                out.nav_sb_rect = (sb.hit_x, sb.track_y, sb.hit_w, sb.track_h);
                out.hits.push(HitRect {
                    id: "nav:scroll".into(),
                    x: sb.hit_x,
                    y: sb.track_y,
                    w: sb.hit_w,
                    h: sb.track_h,
                });
            }
        }
    }

    // ---- 4B. Folder Tab Strip (shown when 2+ tabs open, 30px logical)
    let mut pane_y = body_y;
    let mut pane_h = body_h;
    if st.tabs.len() > 1 {
        let strip_h = sp(30, scale);
        surf.fill_rect(content_x, pane_y, content_w, strip_h, pal.nav);
        let mut tx = content_x;
        let max_tab_w = sp(200, scale);
        let min_tab_w = sp(110, scale);
        let per_w = ((content_w - sp(34, scale)) / st.tabs.len() as i32).clamp(min_tab_w, max_tab_w);
        for (i, t) in st.tabs.iter().enumerate() {
            let active = i == st.active_tab;
            let tid = format!("ftab:{i}");
            let hov = st.hover_id == Some(tid.as_str());
            let bg = if active {
                pal.bg
            } else if hov {
                pal.ftab_hover
            } else {
                pal.ftab
            };
            if pal.modern {
                // Rounded tab pill; the active one carries the accent underline.
                let (py, ph) = (pane_y + sp(3, scale), strip_h - sp(6, scale));
                widgets::draw_tab_pill(surf, tx + sp(2, scale), py, per_w - sp(4, scale), ph, &pal.tok, active, hov, scale);
            } else {
                surf.fill_rect(tx, pane_y, per_w - thick1, strip_h, bg);
                if active {
                    surf.fill_rect(tx, pane_y, per_w - thick1, sp(2, scale), pal.accent);
                }
            }
            if let Some(pix) = icons.load(&t.loc.icon_with_drives(st.local_drives, st.net_drives), px16) {
                surf.blit_icon(tx + sp(8, scale), pane_y + (strip_h - px16 as i32) / 2, &pix);
            }
            let close_w = sp(20, scale);
            let close_x = tx + per_w - close_w - sp(4, scale);
            let close_id = format!("ftab_close:{i}");
            if st.hover_id == Some(close_id.as_str()) {
                pal.fill_highlight(surf, close_x, pane_y + sp(5, scale), close_w, strip_h - sp(10, scale), pal.hover, 999, 0, scale);
            }
            let ccx = close_x + close_w / 2;
            let ccy = pane_y + strip_h / 2;
            let cs = sp(3, scale);
            draw_line_simple(surf, ccx - cs, ccy - cs, ccx + cs, ccy + cs, thick1, pal.ftab_close);
            draw_line_simple(surf, ccx + cs, ccy - cs, ccx - cs, ccy + cs, thick1, pal.ftab_close);
            out.hits.push(HitRect { id: close_id, x: close_x, y: pane_y, w: close_w, h: strip_h });

            let lbl_x = tx + sp(28, scale);
            let lbl = text.elide_right(
                &t.loc.title_with_drives(st.local_drives, st.net_drives),
                (close_x - lbl_x - sp(4, scale)).max(0),
                FONT_LOGICAL_PX,
                scale,
                FontRole::UiRegular,
            );
            draw_vcentered(surf, text, &lbl, lbl_x, pane_y, strip_h, close_x, scale, if active { pal.text } else { pal.ftab_text });
            out.hits.push(HitRect { id: tid, x: tx, y: pane_y, w: close_x - tx, h: strip_h });
            tx += per_w;
        }
        let plus_w = sp(28, scale);
        let plus_x = tx.min(content_x + content_w - plus_w);
        if st.hover_id == Some("ftab:new") {
            pal.fill_highlight(surf, plus_x, pane_y + sp(2, scale), plus_w, strip_h - sp(4, scale), pal.ftab_hover, 999, 0, scale);
        }
        let pcx = plus_x + plus_w / 2;
        let pcy = pane_y + strip_h / 2;
        let ps = sp(5, scale);
        surf.fill_rect(pcx - ps, pcy, ps * 2 + thick1, thick1, pal.ftab_plus);
        surf.fill_rect(pcx, pcy - ps, thick1, ps * 2 + thick1, pal.ftab_plus);
        out.hits.push(HitRect { id: "ftab:new".into(), x: plus_x, y: pane_y, w: plus_w, h: strip_h });

        pane_y += strip_h;
        pane_h = (pane_h - strip_h).max(sp(40, scale));
    }

    // ---- 4B-2. Local Quick-Filter Bar (Ctrl+I, 28px logical)
    if st.quick_filter_open {
        let qf_h = sp(28, scale);
        surf.fill_rect(content_x, pane_y, content_w, qf_h, pal.chrome);
        surf.fill_rect(content_x, pane_y + qf_h - thick1, content_w, thick1, pal.chrome_line);
        let filter_lbl = i18n::tr("Filter:");
        let lbl_x = content_x + sp(10, scale);
        let lbl_w = draw_vcentered(surf, text, filter_lbl, lbl_x, pane_y, qf_h, content_x + content_w, scale, pal.dim);
        let fx = lbl_x + lbl_w + sp(8, scale);
        let close_w = sp(24, scale);
        let fw = (content_w - (fx - content_x) - close_w - sp(12, scale)).max(sp(80, scale));
        let fy = pane_y + sp(3, scale);
        let fh = qf_h - sp(6, scale);
        if pal.modern {
            let ws = WidgetState { focused: true, ..Default::default() };
            widgets::draw_input(surf, fx, fy, fw, fh, &pal.tok, ws, MODERN_FIELD_R, scale);
        } else {
            surf.fill_rect(fx, fy, fw, fh, pal.nav);
            surf.stroke_rect(fx, fy, fw, fh, thick1, pal.field_focus);
        }
        let qph = i18n::tr("Type to filter current folder (Esc to close)");
        let qdisp = if st.quick_filter.is_empty() {
            qph
        } else {
            st.quick_filter
        };
        let qcol = if st.quick_filter.is_empty() { pal.disabled } else { pal.text };
        let qx = fx + sp(6, scale);
        let qtext_x = if st.quick_filter.is_empty() { qx + thick1 + sp(2, scale) } else { qx };
        let qel = text.elide_right(qdisp, (fx + fw - sp(4, scale) - qtext_x).max(0), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let qw = draw_vcentered(surf, text, &qel, qtext_x, fy, fh, fx + fw - sp(4, scale), scale, qcol);
        let caret_x = if st.quick_filter.is_empty() { qx } else { qx + qw + thick1 };
        let qbase = text.optical_baseline_y(fy, fh, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let qcap = text.cap_height_phys(FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let (qcy, qch) = nfua_common_rs::text::caret_rect(qbase, qcap);
        surf.fill_rect(caret_x.min(fx + fw - sp(4, scale)), qcy, thick1, qch, pal.text);
        let cx_btn = fx + fw + sp(4, scale);
        if st.hover_id == Some("qfilter:close") {
            pal.fill_highlight(surf, cx_btn, fy, close_w, fh, pal.hover, 999, 0, scale);
        }
        let ccx = cx_btn + close_w / 2;
        let ccy = fy + fh / 2;
        let cs = sp(4, scale);
        draw_line_simple(surf, ccx - cs, ccy - cs, ccx + cs, ccy + cs, thick1, pal.text);
        draw_line_simple(surf, ccx + cs, ccy - cs, ccx - cs, ccy + cs, thick1, pal.text);
        out.hits.push(HitRect { id: "qfilter:close".into(), x: cx_btn, y: fy, w: close_w, h: fh });
        pane_y += qf_h;
        pane_h = (pane_h - qf_h).max(sp(40, scale));
    }

    // ---- 4B-3. Optional Details / Preview Pane on right side (Alt+P)
    let mut main_content_w = content_w;
    if let Some(dp) = st.details_pane.filter(|d| d.visible) {
        let dp_w = sp(dp.width_log, scale)
            .min((content_w * 2) / 5)
            .max(sp(180, scale));
        if content_w - dp_w >= sp(220, scale) {
            main_content_w = content_w - dp_w;
            let dp_rect = (content_x + main_content_w, pane_y, dp_w, pane_h);
            out.details_pane_rect = Some(dp_rect);
            crate::panels_ui::render_details_pane(
                surf,
                text,
                icons,
                pal,
                scale,
                dp,
                st.hover_id,
                dp_rect,
                &mut out.hits,
            );
        }
    }

    // ---- 4B-4. Optional NTFS Fast Startup Warning Banner
    if let Some(nb) = st.ntfs_banner {
        let ban_h = sp(30, scale);
        let ban_bg = if pal.light { (255, 244, 206) } else { (66, 52, 18) };
        let ban_border = if pal.light { (216, 173, 56) } else { (160, 122, 34) };
        let ban_fg = if pal.light { (60, 44, 0) } else { (252, 232, 178) };
        surf.fill_rect(content_x, pane_y, main_content_w, ban_h, ban_bg);
        surf.fill_rect(content_x, pane_y + ban_h - thick1, main_content_w, thick1, ban_border);

        let close_w = sp(24, scale);
        let dm_lbl = i18n::tr("Open Disk Management");
        let dtw = text.measure_width(dm_lbl.as_ref(), 11.0, scale, FontRole::UiRegular);
        let dm_w = sp(154, scale).max(dtw + sp(16, scale));
        let close_x = content_x + main_content_w - close_w - sp(4, scale);
        let dm_x = close_x - dm_w - sp(6, scale);
        let dm_y = pane_y + sp(4, scale);
        let dm_h = ban_h - sp(8, scale);

        let msg_w = (dm_x - content_x - sp(16, scale)).max(sp(60, scale));
        let msg_el = text.elide_right(&nb.message, msg_w, 11.5, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, &msg_el, content_x + sp(10, scale), pane_y, ban_h, dm_x - sp(6, scale), scale, ban_fg);

        surf.fill_rect(dm_x, dm_y, dm_w, dm_h, if st.hover_id == Some("ntfs:diskmgmt") { pal.button_hover } else { pal.button });
        surf.stroke_rect(dm_x, dm_y, dm_w, dm_h, thick1, ban_border);
        draw_vcentered(surf, text, dm_lbl, dm_x + (dm_w - dtw) / 2, dm_y, dm_h, dm_x + dm_w - 2, scale, pal.text);
        out.hits.push(HitRect { id: "ntfs:diskmgmt".into(), x: dm_x, y: dm_y, w: dm_w, h: dm_h });

        if st.hover_id == Some("ntfs:dismiss") {
            surf.fill_rect(close_x, dm_y, close_w, dm_h, pal.hover);
        }
        let ccx = close_x + close_w / 2;
        let ccy = pane_y + ban_h / 2;
        let cs = sp(4, scale);
        draw_line_simple(surf, ccx - cs, ccy - cs, ccx + cs, ccy + cs, thick1, ban_fg);
        draw_line_simple(surf, ccx + cs, ccy - cs, ccx - cs, ccy + cs, thick1, ban_fg);
        out.hits.push(HitRect { id: "ntfs:dismiss".into(), x: close_x, y: dm_y, w: close_w, h: dm_h });

        pane_y += ban_h;
        pane_h = (pane_h - ban_h).max(sp(40, scale));
    }

    // ---- 4C. Content Pane (Single or Dual-Pane Split View)
    if let Some(tab2) = st.secondary_tab {
        let div_w = sp(3, scale).max(2);
        let ind_h = sp(2, scale).max(2);
        let p1_w = ((main_content_w - div_w) / 2).max(sp(120, scale));
        let p2_x = content_x + p1_w + div_w;
        let p2_w = (main_content_w - p1_w - div_w).max(sp(120, scale));

        // Top active-pane accent indicators
        surf.fill_rect(
            content_x,
            pane_y,
            p1_w,
            ind_h,
            if st.active_pane == 0 { pal.accent } else { pal.rule },
        );
        surf.fill_rect(
            p2_x,
            pane_y,
            p2_w,
            ind_h,
            if st.active_pane == 1 { pal.accent } else { pal.rule },
        );
        surf.fill_rect(content_x + p1_w, pane_y, div_w, pane_h, pal.splitter);

        let p1_y = pane_y + ind_h;
        let p1_h = (pane_h - ind_h).max(sp(40, scale));
        out.content_rect = (content_x, p1_y, p1_w, p1_h);

        // Render Primary Pane (Pane 0)
        if tab.loc == Location::ThisPc || tab.view == ViewMode::ThisPc {
            render_this_pc(surf, text, icons, pal, scale, st, (content_x, p1_y, p1_w, p1_h), &mut out);
        } else if tab.loc == Location::QuickAccess {
            render_quick_access_page(surf, text, icons, pal, scale, st, (content_x, p1_y, p1_w, p1_h), &mut out);
        } else if tab.view == ViewMode::Details {
            render_details_view(surf, text, icons, pal, scale, st, tab, (content_x, p1_y, p1_w, p1_h), &mut out);
        } else if tab.view == ViewMode::Tiles {
            render_tiles_view(surf, text, icons, pal, scale, st, tab, (content_x, p1_y, p1_w, p1_h), &mut out);
        } else {
            render_icon_view(surf, text, icons, pal, scale, st, tab, (content_x, p1_y, p1_w, p1_h), &mut out);
        }

        // Secondary Pane compact path header bar
        let hdr_h = sp(24, scale);
        let p2_hdr_y = pane_y + ind_h;
        surf.fill_rect(p2_x, p2_hdr_y, p2_w, hdr_h, pal.chrome);
        surf.fill_rect(p2_x, p2_hdr_y + hdr_h - thick1, p2_w, thick1, pal.chrome_line);
        let p2_title = tab2.loc.title_with_drives(st.local_drives, st.net_drives);
        let p2_path_str = tab2
            .loc
            .as_dir()
            .map(|p| p.display().to_string())
            .unwrap_or(p2_title);
        let p2_el = text.elide_right(&p2_path_str, p2_w - sp(16, scale), 11.5, scale, FontRole::UiRegular);
        draw_vcentered(
            surf,
            text,
            &p2_el,
            p2_x + sp(8, scale),
            p2_hdr_y,
            hdr_h,
            p2_x + p2_w - sp(6, scale),
            scale,
            if st.active_pane == 1 { pal.text } else { pal.dim },
        );
        out.hits.push(HitRect {
            id: "pane2:header".into(),
            x: p2_x,
            y: p2_hdr_y,
            w: p2_w,
            h: hdr_h,
        });

        let p2_body_y = p2_hdr_y + hdr_h;
        let p2_body_h = (pane_h - ind_h - hdr_h).max(sp(40, scale));
        let p2_rect = (p2_x, p2_body_y, p2_w, p2_body_h);
        out.pane2_content_rect = Some(p2_rect);

        let mut out2 = LayoutOutput::default();
        if tab2.loc == Location::ThisPc || tab2.view == ViewMode::ThisPc {
            render_this_pc(surf, text, icons, pal, scale, st, p2_rect, &mut out2);
        } else if tab2.loc == Location::QuickAccess {
            render_quick_access_page(surf, text, icons, pal, scale, st, p2_rect, &mut out2);
        } else if tab2.view == ViewMode::Details {
            render_details_view(surf, text, icons, pal, scale, st, tab2, p2_rect, &mut out2);
        } else if tab2.view == ViewMode::Tiles {
            render_tiles_view(surf, text, icons, pal, scale, st, tab2, p2_rect, &mut out2);
        } else {
            render_icon_view(surf, text, icons, pal, scale, st, tab2, p2_rect, &mut out2);
        }
        for mut h in out2.hits {
            h.id = format!("pane2:{}", h.id);
            out.hits.push(h);
        }
        if out2.rename_rect.is_some() {
            out.rename_rect = out2.rename_rect;
        }
        out.pane2_item_rects = out2.item_rects;
        out.pane2_max_scroll = out2.max_scroll;
        out.pane2_sb = out2.content_sb;
        out.pane2_visible_cols = out2.visible_cols;
        out.pane2_visible_rows = out2.visible_rows;
    } else {
        out.content_rect = (content_x, pane_y, main_content_w, pane_h);
        if tab.loc == Location::ThisPc || tab.view == ViewMode::ThisPc {
            render_this_pc(surf, text, icons, pal, scale, st, (content_x, pane_y, main_content_w, pane_h), &mut out);
        } else if tab.loc == Location::QuickAccess {
            render_quick_access_page(surf, text, icons, pal, scale, st, (content_x, pane_y, main_content_w, pane_h), &mut out);
        } else if tab.view == ViewMode::Details {
            render_details_view(surf, text, icons, pal, scale, st, tab, (content_x, pane_y, main_content_w, pane_h), &mut out);
        } else if tab.view == ViewMode::Tiles {
            render_tiles_view(surf, text, icons, pal, scale, st, tab, (content_x, pane_y, main_content_w, pane_h), &mut out);
        } else {
            render_icon_view(surf, text, icons, pal, scale, st, tab, (content_x, pane_y, main_content_w, pane_h), &mut out);
        }
    }

    // Type-ahead floating prefix badge (bottom-right of content pane)
    if let Some(ta) = st.type_ahead_badge {
        if !ta.is_empty() {
            let label = if i18n::active_locale() == "en" {
                format!("Jump: {ta}")
            } else {
                format!("{}: {ta}", i18n::tr("Search"))
            };
            let tw = text.measure_width(&label, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            let bw = tw + sp(16, scale);
            let bh = sp(24, scale);
            let bx = (content_x + content_w - bw - sp(16, scale)).max(content_x + sp(8, scale));
            let by = (pane_y + pane_h - bh - sp(10, scale)).max(pane_y + sp(4, scale));
            surf.fill_rect(bx, by, bw, bh, pal.nav);
            surf.stroke_rect(bx, by, bw, bh, thick1, pal.accent);
            draw_vcentered(surf, text, &label, bx + sp(8, scale), by, bh, bx + bw - sp(4, scale), scale, pal.text);
        }
    }

    // Rubber-band selection rectangle overlay
    if let Some((rx, ry, rw, rh)) = st.rubber_band {
        if rw > 2 || rh > 2 {
            let x0 = rx.max(content_x);
            let y0 = ry.max(pane_y);
            let x1 = (rx + rw.max(thick1)).min(content_x + main_content_w);
            let y1 = (ry + rh.max(thick1)).min(pane_y + pane_h);
            if x1 > x0 && y1 > y0 {
                surf.blend_rect(x0, y0, x1 - x0, y1 - y0, pal.accent, 55);
                surf.stroke_rect(x0, y0, x1 - x0, y1 - y0, thick1, pal.accent);
            }
        }
    }

    // Middle-click autoscroll circular anchor badge
    if let Some((ax, ay)) = st.autoscroll_anchor {
        draw_autoscroll_anchor(surf, pal, ax, ay, (content_x, pane_y, main_content_w, pane_h), scale);
    }

    // ------------------------------------------------------------------
    // 5. Status Bar (22px logical)
    // ------------------------------------------------------------------
    let sy = h - m - status_h;
    surf.fill_rect(ix, sy, iw, status_h, pal.status);

    let status_tab = if st.active_pane == 1 {
        st.secondary_tab.unwrap_or(tab)
    } else {
        tab
    };
    let total_count = if status_tab.loc == Location::ThisPc {
        st.local_drives.len() + st.net_drives.len()
    } else if status_tab.loc == Location::QuickAccess {
        st.pins.iter().filter(|p| p.is_dir()).count()
    } else {
        status_tab.filtered.len()
    };
    let folder_file_bytes = if matches!(status_tab.loc, Location::ThisPc | Location::QuickAccess) {
        None
    } else {
        let mut has_file = false;
        let mut sum: u64 = 0;
        for &idx in &status_tab.filtered {
            if let Some(e) = status_tab.entries.get(idx) {
                if !e.is_dir {
                    has_file = true;
                    sum = sum.saturating_add(e.size);
                }
            }
        }
        has_file.then_some(sum)
    };
    let sel_entries = if status_tab.loc == Location::ThisPc { Vec::new() } else { status_tab.selected_entries() };
    let free = match &status_tab.loc {
        Location::Dir(p) if sel_entries.is_empty() => icons.status.free_space(p),
        _ => None,
    };
    let dims = match sel_entries[..] {
        [e] => icons.status.dimensions(e),
        _ => None,
    };
    let mut segs = status_info::segments(total_count, folder_file_bytes, &sel_entries, free, dims);
    if st.status_notice.is_some() {
        // A message needs the room more than the details do.
        segs.truncate(if sel_entries.is_empty() { 1 } else { 2 });
    }

    let mut sx = ix + sp(14, scale);
    let status_max_x = ix + iw - sp(180, scale);
    for (n, seg) in segs.iter().enumerate() {
        // A part that does not fit is left out instead of cut in the middle.
        let seg_w = text.measure_width(seg, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        if n > 0 && sx + seg_w > status_max_x {
            break;
        }
        let tw = draw_vcentered(surf, text, seg, sx, sy, status_h, status_max_x, scale, pal.dim);
        sx += tw + sp(10, scale);
        surf.fill_rect(sx, sy + sp(5, scale), thick1, sp(13, scale), pal.status_line);
        sx += sp(11, scale);
    }

    if let Some(notice) = st.status_notice {
        draw_vcentered(surf, text, notice, sx, sy, status_h, status_max_x, scale, pal.link);
    }

    if tab.loc != Location::ThisPc {
        let btn_w = sp(21, scale);
        let large_x = ix + iw - sp(23, scale);
        let details_x = ix + iw - sp(44, scale);
        let slider_w = sp(110, scale);
        let slider_x = ix + iw - sp(52, scale) - slider_w;
        out.slider_rect = (slider_x, sy, slider_w, status_h);

        let groove_y = sy + status_h / 2;
        surf.fill_rect(slider_x + sp(4, scale), groove_y, slider_w - sp(8, scale), thick1, pal.slider_groove);
        let step_frac = match tab.view {
            ViewMode::Details => 0.0,
            ViewMode::List => 0.2,
            ViewMode::SmallIcons => 0.4,
            ViewMode::MediumIcons => 0.6,
            ViewMode::LargeIcons => 0.8,
            ViewMode::ExtraLargeIcons => 1.0,
            ViewMode::Tiles => 0.5,
            ViewMode::ThisPc => 0.0,
        };
        let handle_w = sp(8, scale);
        let handle_h = sp(14, scale);
        let hx = slider_x + sp(4, scale) + ((slider_w - sp(8, scale) - handle_w) as f32 * step_frac).round() as i32;
        let hcol = if st.hover_id == Some("status:slider") || st.dragging_zoom {
            pal.slider_handle_hover
        } else {
            pal.slider_handle
        };
        surf.fill_rect(hx, sy + (status_h - handle_h) / 2, handle_w, handle_h, hcol);
        out.hits.push(HitRect { id: "status:slider".into(), x: slider_x, y: sy, w: slider_w, h: status_h });

        let det_on = tab.view == ViewMode::Details;
        if det_on {
            surf.fill_rect(details_x, sy + thick1, btn_w, status_h - thick1 * 2, pal.toggle_on);
            surf.stroke_rect(details_x, sy + thick1, btn_w, status_h - thick1 * 2, thick1, pal.toggle_on_edge);
        } else if st.hover_id == Some("status:details") {
            surf.fill_rect(details_x, sy + thick1, btn_w, status_h - thick1 * 2, pal.toggle_hover);
        }
        let dcx = details_x + btn_w / 2;
        let dcy = sy + status_h / 2;
        for dy in [-4, -1, 2, 5] {
            surf.fill_rect(dcx - sp(5, scale), dcy + sp(dy, scale), sp(2, scale), thick1, pal.text);
            surf.fill_rect(dcx - sp(2, scale), dcy + sp(dy, scale), sp(7, scale), thick1, pal.text);
        }
        out.hits.push(HitRect { id: "status:details".into(), x: details_x, y: sy, w: btn_w, h: status_h });

        let lg_on = tab.view == ViewMode::LargeIcons;
        if lg_on {
            surf.fill_rect(large_x, sy + thick1, btn_w, status_h - thick1 * 2, pal.toggle_on);
            surf.stroke_rect(large_x, sy + thick1, btn_w, status_h - thick1 * 2, thick1, pal.toggle_on_edge);
        } else if st.hover_id == Some("status:large") {
            surf.fill_rect(large_x, sy + thick1, btn_w, status_h - thick1 * 2, pal.toggle_hover);
        }
        let lcx = large_x + btn_w / 2;
        let lcy = sy + status_h / 2;
        let sq = sp(4, scale);
        surf.stroke_rect(lcx - sp(5, scale), lcy - sp(5, scale), sq, sq, thick1, pal.text);
        surf.stroke_rect(lcx + sp(1, scale), lcy - sp(5, scale), sq, sq, thick1, pal.text);
        surf.stroke_rect(lcx - sp(5, scale), lcy + sp(1, scale), sq, sq, thick1, pal.text);
        surf.stroke_rect(lcx + sp(1, scale), lcy + sp(1, scale), sq, sq, thick1, pal.text);
        out.hits.push(HitRect { id: "status:large".into(), x: large_x, y: sy, w: btn_w, h: status_h });
    }

    if let Some(ql) = st.quick_look {
        crate::quicklook::render_quick_look_overlay(
            surf,
            text,
            icons,
            pal,
            scale,
            ql,
            st.hover_id,
            (ix, m, iw, (h - m * 2).max(1)),
            &mut out,
        );
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn render_this_pc(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
    rect: (i32, i32, i32, i32),
    out: &mut LayoutOutput,
) {
    let (rx, ry, rw, rh) = rect;
    surf.fill_rect(rx, ry, rw, rh, pal.pc_bg);

    let thick1 = sp(1, scale).max(1);
    let head_h = sp(28, scale);
    let tile_w = sp(249, scale);
    let tile_h = sp(53, scale);
    let pitch_x = sp(252, scale);
    let pitch_y = sp(58, scale);
    let left_pad = sp(18, scale);
    let cols = ((rw - left_pad - sp(8, scale)) / pitch_x).max(1);
    out.visible_cols = cols;
    out.visible_rows = ((rh - head_h) / pitch_y).max(1);
    let px48 = sp(48, scale) as u32;

    let groups: [(&str, &[DriveInfo]); 2] = [
        ("Devices and drives", st.local_drives),
        ("Network locations", st.net_drives),
    ];

    let mut cy = ry;
    for (gname, drives) in groups {
        if drives.is_empty() {
            continue;
        }
        let collapsed = st.collapsed_groups.contains(gname);
        let gid = format!("pcgroup:{gname}");
        let h_cy = cy + sp(15, scale);
        draw_chevron(surf, rx + sp(14, scale), h_cy, if collapsed { 'r' } else { 'd' }, sp(3, scale), thick1, pal.group_chevron);
        let htxt = format!("{} ({})", i18n::tr(gname), drives.len());
        let hcol = if st.hover_id == Some(gid.as_str()) { pal.group_hover } else { pal.text };
        let htw = draw_vcentered(surf, text, &htxt, rx + sp(25, scale), cy + sp(3, scale), sp(24, scale), rx + rw - sp(8, scale), scale, hcol);
        let line_x = rx + sp(25, scale) + htw + sp(8, scale);
        let line_w = (rx + rw - line_x - sp(6, scale)).max(0);
        if line_w > 0 {
            surf.fill_rect(line_x, h_cy, line_w, thick1, pal.group_line);
        }
        out.hits.push(HitRect { id: gid, x: rx, y: cy, w: rw, h: head_h });
        cy += head_h;

        if collapsed {
            continue;
        }

        for (i, d) in drives.iter().enumerate() {
            let col = i as i32 % cols;
            let row = i as i32 / cols;
            let tx = rx + left_pad + col * pitch_x;
            let ty = cy + row * pitch_y;
            if ty + tile_h > ry + rh {
                continue;
            }
            let did = format!("pctile:{}", d.key);
            let is_sel = st.selected_drive_key == Some(d.key.as_str());
            let is_hov = st.hover_id == Some(did.as_str());
            if is_sel {
                pal.fill_highlight(surf, tx, ty, tile_w, tile_h, pal.selfocus, 8, 0, scale);
            } else if is_hov {
                pal.fill_highlight(surf, tx, ty, tile_w, tile_h, pal.hover, 8, 0, scale);
            }

            if let Some(pix) = icons.load(d.icon_name(), px48) {
                surf.blit_icon(tx + sp(3, scale), ty + sp(3, scale), &pix);
            }
            let label_x = tx + sp(56, scale);
            let max_lw = sp(190, scale);
            let ddisp = d.display_name();
            let dname = text.elide_right(&ddisp, max_lw, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &dname, label_x, ty + sp(1, scale), sp(18, scale), label_x + max_lw, scale, pal.text);

            if let (Some(tot), Some(free)) = (d.total_bytes, d.free_bytes) {
                if tot > 0 {
                    let bar_x = tx + sp(55, scale);
                    let bar_y = ty + sp(19, scale);
                    let bar_w = sp(190, scale);
                    let bar_h = sp(15, scale);
                    surf.fill_rect(bar_x, bar_y, bar_w, bar_h, pal.progress_border);
                    surf.fill_rect(bar_x + thick1, bar_y + thick1, bar_w - thick1 * 2, bar_h - thick1 * 2, pal.progress_track);
                    let inner_w = bar_w - thick1 * 2;
                    let fill_w = ((inner_w as f32) * d.used_frac()).round() as i32;
                    if fill_w > 0 {
                        let fcol = if d.is_almost_full() { pal.bar_full } else { pal.bar };
                        surf.fill_rect(bar_x + thick1, bar_y + thick1, fill_w, bar_h - thick1 * 2, fcol);
                    }
                    let sub = if i18n::active_locale() == "en" {
                        format!("{} free of {}", fs_ops::fmt_size(free), fs_ops::fmt_size(tot))
                    } else {
                        format!("{} {} / {}", i18n::tr("Free space:"), fs_ops::fmt_size(free), fs_ops::fmt_size(tot))
                    };
                    draw_vcentered(surf, text, &sub, label_x, ty + sp(35, scale), sp(17, scale), label_x + max_lw, scale, pal.dim);
                }
            } else if d.locked {
                let (s1, s2) = fs_ops::encrypted_subtitle_lines(d);
                let s1e = text.elide_right(&s1, max_lw, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                let s2e = text.elide_right(&s2, max_lw, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                draw_vcentered(surf, text, &s1e, label_x, ty + sp(18, scale), sp(17, scale), label_x + max_lw, scale, pal.dim);
                draw_vcentered(surf, text, &s2e, label_x, ty + sp(35, scale), sp(17, scale), label_x + max_lw, scale, pal.note);
            } else if d.kind == "disconnected" {
                let disc_lbl = i18n::tr("Disconnected");
                draw_vcentered(surf, text, disc_lbl, label_x, ty + sp(18, scale), sp(17, scale), label_x + max_lw, scale, pal.dim);
            }

            out.hits.push(HitRect { id: did, x: tx, y: ty, w: tile_w, h: tile_h });
        }
        let rows = (drives.len() as i32 + cols - 1) / cols;
        cy += rows * pitch_y - (pitch_y - tile_h) + sp(6, scale);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_quick_access_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
    rect: (i32, i32, i32, i32),
    out: &mut LayoutOutput,
) {
    let (rx, ry, rw, rh) = rect;
    surf.fill_rect(rx, ry, rw, rh, pal.bg);
    let thick1 = sp(1, scale).max(1);

    let freq_lbl = i18n::tr("Frequent folders");
    let hw = draw_vcentered(surf, text, freq_lbl, rx + sp(20, scale), ry + sp(6, scale), sp(24, scale), rx + rw, scale, pal.text);
    surf.fill_rect(rx + sp(28, scale) + hw, ry + sp(18, scale), (rw - sp(44, scale) - hw).max(0), thick1, pal.group_line);

    let tile_w = sp(220, scale);
    let tile_h = sp(54, scale);
    let cols = ((rw - sp(24, scale)) / (tile_w + sp(8, scale))).max(1);
    let px48 = sp(48, scale) as u32;
    for (i, p) in st.pins.iter().enumerate() {
        if !p.is_dir() {
            continue;
        }
        let col = i as i32 % cols;
        let row = i as i32 / cols;
        let tx = rx + sp(20, scale) + col * (tile_w + sp(8, scale));
        let ty = ry + sp(38, scale) + row * (tile_h + sp(8, scale));
        let id = format!("qatile:{i}");
        if st.hover_id == Some(id.as_str()) {
            pal.fill_highlight(surf, tx, ty, tile_w, tile_h, pal.hover, 8, 0, scale);
        }
        if let Some(pix) = icons.load(fs_ops::qa_icon_name(p), px48) {
            surf.blit_icon(tx + sp(4, scale), ty + sp(3, scale), &pix);
        }
        let nm = sidebar_pin_label(p);
        draw_vcentered(surf, text, &nm, tx + sp(58, scale), ty + sp(6, scale), sp(20, scale), tx + tile_w - sp(6, scale), scale, pal.text);
        let par = p.parent().map(|x| x.display().to_string()).unwrap_or_default();
        let par_e = text.elide_right(&par, tile_w - sp(64, scale), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, &par_e, tx + sp(58, scale), ty + sp(26, scale), sp(18, scale), tx + tile_w - sp(6, scale), scale, pal.dim);
        out.hits.push(HitRect { id, x: tx, y: ty, w: tile_w, h: tile_h });
    }
}

/// Computed horizontal column layout for Details view, strictly bounded by
/// `content_right = rx + (rw - sb_w).max(0)` so zero header, highlight, or
/// cell pixels can ever paint underneath or past the vertical scrollbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetailsColumnLayout {
    pub content_x: i32,
    pub usable_w: i32,
    pub content_right: i32,
    pub sb_w: i32,
    pub c0: i32,
    pub c1: i32,
    pub c2: i32,
    pub c3: i32,
    pub c_tags: i32,
    pub c_rating: i32,
    pub c4: i32,
}

#[allow(clippy::too_many_arguments)]
pub fn compute_details_columns(
    rx: i32,
    rw: i32,
    need_sb: bool,
    col_widths_log: [i32; 4],
    show_col_tags: bool,
    show_col_rating: bool,
    show_in_folder: bool,
    scale: f32,
) -> DetailsColumnLayout {
    let sb_w = if need_sb { sp(17, scale) } else { 0 };
    let usable_w = (rw - sb_w).max(0);
    let content_right = rx + usable_w;

    let mut c0 = sp(col_widths_log[0], scale);
    let c1 = sp(col_widths_log[1], scale);
    let c2 = sp(col_widths_log[2], scale);
    let c3 = sp(col_widths_log[3], scale);
    let c_tags = if show_col_tags { sp(130, scale) } else { 0 };
    let c_rating = if show_col_rating { sp(92, scale) } else { 0 };
    let extra_w = c_tags + c_rating + if show_in_folder { sp(180, scale) } else { 0 };

    // Shrink the Name column (down to 150 lpx) whenever total columns exceed
    // usable_w so Date Modified / Type / Size stay cleanly visible inside
    // content_right with comfortable right padding before the scrollbar.
    let overflow = (c0 + c1 + c2 + c3 + extra_w) - usable_w;
    if overflow > 0 {
        c0 = (c0 - overflow).max(sp(150, scale));
    }

    let c4 = if show_in_folder {
        (usable_w - (c0 + c1 + c2 + c3 + c_tags + c_rating)).max(sp(140, scale))
    } else {
        0
    };

    DetailsColumnLayout {
        content_x: rx,
        usable_w,
        content_right,
        sb_w,
        c0,
        c1,
        c2,
        c3,
        c_tags,
        c_rating,
        c4,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_details_view(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
    tab: &ExplorerTab,
    rect: (i32, i32, i32, i32),
    out: &mut LayoutOutput,
) {
    let (rx, ry, rw, rh) = rect;
    surf.fill_rect(rx, ry, rw, rh, pal.bg);

    let thick1 = sp(1, scale).max(1);
    let head_h = sp(25, scale);
    let row_h = sp(22, scale);
    let px16 = sp(16, scale) as u32;

    let total_rows = tab.filtered.len() as i32;
    let list_h = (rh - head_h).max(row_h);
    let visible_rows = (list_h / row_h).max(1);
    out.visible_cols = 1;
    out.visible_rows = visible_rows;
    let need_sb = total_rows > visible_rows;
    out.max_scroll = (total_rows - visible_rows).max(0);

    let show_in_folder = matches!(tab.loc, Location::Search { .. } | Location::Recent);
    let cl = compute_details_columns(
        rx,
        rw,
        need_sb,
        st.col_widths_log,
        st.show_col_tags,
        st.show_col_rating,
        show_in_folder,
        scale,
    );
    let sb_w = cl.sb_w;
    let usable_w = cl.usable_w;
    let content_right = cl.content_right;
    let (c0, c1, c2, c3, c_tags, c_rating, c4) =
        (cl.c0, cl.c1, cl.c2, cl.c3, cl.c_tags, cl.c_rating, cl.c4);

    let mut cols: Vec<(usize, &str, i32, bool)> = vec![
        (0, i18n::t(MsgKey::Name), c0, true),
        (1, i18n::t(MsgKey::DateModified), c1, true),
        (2, i18n::tr("Type"), c2, true),
        (3, i18n::tr("Size"), c3, true),
    ];
    if st.show_col_tags {
        cols.push((5, i18n::tr("Tags"), c_tags, true));
    }
    if st.show_col_rating {
        cols.push((6, i18n::tr("Rating"), c_rating, true));
    }
    if show_in_folder {
        cols.push((4, i18n::tr("In folder"), c4, false));
    }

    let mut hx = rx;
    // Empty header background hit so right-clicking anywhere on the header opens column chooser
    out.hits.push(HitRect { id: "col_header_bg".into(), x: rx, y: ry, w: usable_w, h: head_h });
    for (ci, title, cw, sortable) in &cols {
        let ci = *ci;
        let cw = *cw;
        let clamped_w = cw.min((content_right - hx).max(0));
        if clamped_w <= 0 {
            break;
        }
        let hid = format!("col:{ci}");
        if st.hover_id == Some(hid.as_str()) {
            surf.fill_rect(hx, ry, clamped_w, head_h, pal.head_hover);
        }
        let is_sorted = *sortable && tab.sort as usize == ci;
        let hdr_tx = hx + sp(6, scale);
        let hdr_right_pad = if is_sorted { sp(16, scale) } else { sp(6, scale) };
        let hdr_clip = (hx + clamped_w - hdr_right_pad).min(content_right);
        if hdr_clip > hdr_tx {
            let hdr_el = text.elide_right(title, hdr_clip - hdr_tx, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &hdr_el, hdr_tx, ry, head_h, hdr_clip, scale, pal.head_text);
        }
        if is_sorted {
            let sx = hx + clamped_w - sp(12, scale);
            let sy = ry + head_h / 2;
            let tri = sp(3, scale);
            if sx - tri >= hx && sx + tri < content_right {
                if tab.sort_desc {
                    for row in 0..=tri {
                        surf.fill_rect(sx - row, sy - tri / 2 + row, row * 2 + 1, 1, pal.head_text);
                    }
                } else {
                    for row in 0..=tri {
                        surf.fill_rect(sx - (tri - row), sy - tri / 2 + row, (tri - row) * 2 + 1, 1, pal.head_text);
                    }
                }
            }
        }
        surf.fill_rect(hx + clamped_w - thick1, ry + sp(2, scale), thick1, head_h - sp(4, scale), pal.head_line);
        out.hits.push(HitRect { id: hid, x: hx, y: ry, w: clamped_w, h: head_h });
        if ci < 4 {
            // Draggable column divider hit zone centered on right edge of resizable columns 0..=3,
            // strictly clamped to content_right so it never overlaps the vertical scrollbar.
            let div_w = sp(7, scale).max(6);
            let div_x0 = (hx + clamped_w - div_w / 2).max(rx);
            let div_x1 = (hx + clamped_w + (div_w - div_w / 2)).min(content_right);
            if div_x1 > div_x0 {
                out.hits.push(HitRect {
                    id: format!("col_div:{ci}"),
                    x: div_x0,
                    y: ry,
                    w: div_x1 - div_x0,
                    h: head_h,
                });
            }
        }
        hx += clamped_w;
    }

    if tab.filtered.is_empty() {
        let msg = tab.empty_message(st.search_loading);
        let mw = text.measure_width(msg.as_ref(), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, msg.as_ref(), rx + (usable_w - mw) / 2, ry + head_h + sp(20, scale), sp(24, scale), content_right, scale, pal.empty_text);
        return;
    }

    let start_row = tab.scroll.clamp(0, out.max_scroll) as usize;
    let mut row_y = ry + head_h;
    for &idx in tab.filtered.iter().skip(start_row) {
        if row_y + row_h > ry + rh {
            break;
        }
        let e = &tab.entries[idx];
        let depth = tab.entry_depth(idx) as i32;
        let indent_px = depth * sp(16, scale);
        let rid = format!("row:{idx}");
        let exp_id = format!("exp:{idx}");
        let is_sel = tab.selected.contains(&idx);
        let is_hov = st.hover_id == Some(rid.as_str()) || st.hover_id == Some(exp_id.as_str());
        let is_cut = st.cut_paths.contains(&e.path);

        if is_sel {
            pal.fill_highlight(surf, rx, row_y, usable_w, row_h, if st.active_window { pal.selfocus } else { pal.sel }, 4, 0, scale);
        } else if is_hov {
            pal.fill_highlight(surf, rx, row_y, usable_w, row_h, pal.hover, 4, 0, scale);
        }

        let name_col_right = (rx + c0).min(content_right);
        let chev_cx = rx + sp(8, scale) + indent_px;
        let is_expanded = e.is_dir && tab.is_expanded(&e.path);
        if chev_cx + sp(3, scale) < name_col_right {
            if e.is_dir && tab.loc.has_tree() {
                let dir_ch = if is_expanded { 'd' } else { 'r' };
                let ccol = if st.hover_id == Some(exp_id.as_str()) {
                    let row_bg = if !is_sel {
                        pal.hover
                    } else if st.active_window {
                        pal.selfocus
                    } else {
                        pal.sel
                    };
                    theme::ensure_visible_on_bg(pal.accent, row_bg, 3.0)
                } else {
                    pal.chevron_closed
                };
                draw_chevron(surf, chev_cx, row_y + row_h / 2, dir_ch, sp(3, scale), thick1, ccol);
            } else if e.is_dir {
                draw_chevron(surf, chev_cx, row_y + row_h / 2, 'r', sp(3, scale), thick1, pal.chevron_closed);
            }
        }

        let ic_x = rx + sp(22, scale) + indent_px;
        if let Some(pix) = icons.load(&e.icon_name, px16) {
            if ic_x + px16 as i32 <= name_col_right {
                surf.blit_icon(ic_x, row_y + (row_h - px16 as i32) / 2, &pix);
            }
        }

        let name_x = rx + sp(44, scale) + indent_px;
        let name_clip_r = name_col_right - sp(4, scale);
        let name_max_w = (name_clip_r - name_x).max(0);
        let drag_x0 = ic_x.min(name_col_right);
        let txt_col = if is_cut { pal.disabled } else { pal.text };
        let dim_col = if is_cut { pal.disabled } else { pal.dim };

        let drag_x1 = if let Some(ren) = active_rename(st, tab).filter(|r| r.idx == idx) {
            let max_bw = (content_right - (name_x - sp(2, scale))).max(0);
            let bw = name_max_w.max(sp(140, scale)).min(max_bw);
            if bw > sp(16, scale) {
                draw_inline_rename_box(
                    surf,
                    text,
                    pal,
                    scale,
                    ren,
                    (name_x - sp(2, scale), row_y + thick1, bw, row_h - thick1 * 2),
                    out,
                );
            }
            (name_x + bw).min(name_col_right)
        } else {
            if name_clip_r > name_x {
                let disp_name = display_entry_name(e, st.show_ext);
                let n_e = text.elide_right(&disp_name, name_max_w, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                draw_vcentered(surf, text, &n_e, name_x, row_y, row_h, name_clip_r, scale, txt_col);
                let nw = text.measure_width(&n_e, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                let lw = (nw + sp(4, scale)).min((name_col_right - (name_x - sp(2, scale))).max(0));
                out.label_rects.push((idx, name_x - sp(2, scale), row_y, lw, row_h));
            }
            name_col_right
        };
        if drag_x1 > drag_x0 {
            out.details_drag_rects.push((idx, drag_x0, row_y, drag_x1 - drag_x0, row_h));
        }

        let x1 = rx + c0;
        let col1_right = (x1 + c1).min(content_right);
        let dt_tx = x1 + sp(6, scale);
        let dt_clip_r = col1_right - sp(4, scale);
        if dt_tx < dt_clip_r {
            let dt = fs_ops::fmt_mtime(e.mtime);
            let dt_e = text.elide_right(&dt, dt_clip_r - dt_tx, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &dt_e, dt_tx, row_y, row_h, dt_clip_r, scale, dim_col);
        }

        let x2 = x1 + c1;
        let col2_right = (x2 + c2).min(content_right);
        let ty_tx = x2 + sp(6, scale);
        let ty_clip_r = col2_right - sp(4, scale);
        if ty_tx < ty_clip_r {
            let kind_disp = i18n::tr_dyn(&e.kind_label);
            let ty_e = text.elide_right(kind_disp.as_ref(), ty_clip_r - ty_tx, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &ty_e, ty_tx, row_y, row_h, ty_clip_r, scale, dim_col);
        }

        let x3 = x2 + c2;
        let col3_right = (x3 + c3).min(content_right);
        let sz_left = x3 + sp(4, scale);
        let sz_clip_r = col3_right - sp(4, scale);
        if sz_left < sz_clip_r {
            let sz_raw = size_cell_text(e);
            if !sz_raw.is_empty() {
                let sz_avail = (col3_right - sp(8, scale) - sz_left).max(0);
                let sz_s = text.elide_right(&sz_raw, sz_avail, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                let sw_px = text.measure_width(&sz_s, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                let sz_x = (col3_right - sp(8, scale) - sw_px).max(sz_left);
                draw_vcentered(surf, text, &sz_s, sz_x, row_y, row_h, sz_clip_r, scale, dim_col);
            }
        }

        let mut next_x = x3 + c3;
        if st.show_col_tags {
            let col_t_right = (next_x + c_tags).min(content_right);
            let t_tx = next_x + sp(6, scale);
            let t_clip_r = col_t_right - sp(4, scale);
            if t_tx < t_clip_r {
                let tags_s = fs_ops::get_tags(&e.path).join(", ");
                if !tags_s.is_empty() {
                    let te = text.elide_right(&tags_s, t_clip_r - t_tx, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                    draw_vcentered(surf, text, &te, t_tx, row_y, row_h, t_clip_r, scale, dim_col);
                }
            }
            next_x += c_tags;
        }
        if st.show_col_rating {
            let col_r_right = (next_x + c_rating).min(content_right);
            let r_tx = next_x + sp(6, scale);
            let r_clip_r = col_r_right - sp(4, scale);
            if r_tx < r_clip_r {
                let r = fs_ops::get_rating(&e.path);
                if r > 0 {
                    let stars = "\u{2605}".repeat(r as usize);
                    draw_vcentered(surf, text, &stars, r_tx, row_y, row_h, r_clip_r, scale, (240, 185, 25));
                }
            }
            next_x += c_rating;
        }
        if show_in_folder {
            let rem_w = (content_right - next_x).max(0);
            if rem_w > sp(20, scale) {
                let par = e
                    .path
                    .parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                let par_e = text.elide_right(&par, (rem_w - sp(10, scale)).max(0), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                draw_vcentered(surf, text, &par_e, next_x + sp(6, scale), row_y, row_h, content_right - sp(4, scale), scale, dim_col);
            }
        }

        out.hits.push(HitRect { id: rid, x: rx, y: row_y, w: usable_w, h: row_h });
        if e.is_dir && tab.loc.has_tree() {
            // Pushed AFTER `row:{idx}` so reverse hit-testing catches chevron clicks first
            out.hits.push(HitRect {
                id: exp_id,
                x: rx + indent_px,
                y: row_y,
                w: sp(20, scale),
                h: row_h,
            });
        }
        out.item_rects.push((idx, rx, row_y, usable_w, row_h));
        row_y += row_h;
    }

    if need_sb {
        let sbx = rx + rw - sb_w;
        let min_thumb = VScrollbar::min_thumb_px(sb_w, list_h).max(sp(24, scale));
        if let Some(sb) = VScrollbar::from_counts(
            sbx,
            ry + head_h,
            sb_w,
            list_h,
            visible_rows,
            total_rows,
            tab.scroll,
            min_thumb,
            sp(16, scale).max(16),
        ) {
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
            let hcol = if st.hover_id == Some("scroll:thumb")
                || st.hover_id == Some("pane2:scroll:thumb")
                || st.dragging_content_scroll
            {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            draw_thumb(surf, pal, sb.track_x + thick1, sb.thumb_y, (sb.track_w - thick1 * 2).max(2), sb.thumb_h, hcol);
            out.content_sb = Some(sb);
            out.content_sb_rect = (sb.hit_x, sb.track_y, sb.hit_w, sb.track_h);
            out.hits.push(HitRect {
                id: "scroll:thumb".into(),
                x: sb.hit_x,
                y: sb.track_y,
                w: sb.hit_w,
                h: sb.track_h,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_icon_view(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
    tab: &ExplorerTab,
    rect: (i32, i32, i32, i32),
    out: &mut LayoutOutput,
) {
    let (rx, ry, rw, rh) = rect;
    surf.fill_rect(rx, ry, rw, rh, pal.bg);

    let thick1 = sp(1, scale).max(1);
    let icon_log = tab.view.icon_logical_px();
    let icon_px = sp(icon_log, scale) as u32;
    let (cell_w_log, cell_h_log) = tab.view.cell_logical_size();
    let cell_w = sp(cell_w_log, scale);
    let cell_h = sp(cell_h_log, scale);
    let pad = sp(10, scale);
    let compact = tab.view.is_compact_icon_list();

    if tab.filtered.is_empty() {
        let msg = tab.empty_message(st.search_loading);
        let mw = text.measure_width(msg.as_ref(), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, msg.as_ref(), rx + (rw - mw) / 2, ry + sp(26, scale), sp(24, scale), rx + rw, scale, pal.empty_text);
        return;
    }

    let sb_w_full = sp(10, scale);
    let cols_no_sb = ((rw - pad * 2) / cell_w).max(1);
    let vis_rows = ((rh - pad) / cell_h).max(1);
    let total_rows_probe = ((tab.filtered.len() as i32) + cols_no_sb - 1) / cols_no_sb;
    let need_sb = total_rows_probe > vis_rows;
    let sb_w = if need_sb { sb_w_full } else { 0 };
    let usable_w = (rw - sb_w).max(0);
    let content_right = rx + usable_w;
    let cols = ((usable_w - pad * 2) / cell_w).max(1);
    out.visible_cols = cols;
    out.visible_rows = vis_rows;
    let total_rows = ((tab.filtered.len() as i32) + cols - 1) / cols;
    out.max_scroll = (total_rows - vis_rows).max(0);

    let start_row = tab.scroll.clamp(0, out.max_scroll);
    let start_idx = (start_row * cols) as usize;
    let mut deferred_rename: Option<(i32, i32, i32, i32)> = None;

    for (pos, &idx) in tab.filtered.iter().skip(start_idx).enumerate() {
        let (col, row) = if tab.view == ViewMode::List {
            // Python QListView.Flow.TopToBottom for List mode
            let r = pos as i32 % vis_rows;
            let c = pos as i32 / vis_rows;
            if c >= cols {
                break;
            }
            (c, r)
        } else {
            let c = pos as i32 % cols;
            let r = pos as i32 / cols;
            (c, r)
        };
        let cx = rx + pad + col * cell_w;
        let cy = ry + pad + row * cell_h;
        if cy + cell_h > ry + rh + sp(12, scale) {
            break;
        }
        let e = &tab.entries[idx];
        let rid = format!("row:{idx}");
        let is_sel = tab.selected.contains(&idx);
        let is_hov = st.hover_id == Some(rid.as_str());
        let is_cut = st.cut_paths.contains(&e.path);
        let txt_col = if is_cut { pal.disabled } else { pal.text };
        let max_cell_w = (content_right - cx).max(0);
        if max_cell_w <= 0 {
            continue;
        }
        let bw = (cell_w - sp(4, scale)).min(max_cell_w).max(0);
        let bh = (cell_h - sp(4, scale)).max(sp(18, scale));

        if is_sel {
            pal.fill_highlight(surf, cx, cy, bw, bh, if is_hov { pal.cell_sel_hover } else { pal.selfocus }, 6, 0, scale);
        } else if is_hov {
            pal.fill_highlight(surf, cx, cy, bw, bh, pal.hover, 6, 0, scale);
        }

        if compact {
            // Compact horizontal row: 16px icon on left, single-line label on right
            if let Some(p) = icons.load(&e.icon_name, icon_px) {
                surf.blit_icon(cx + sp(4, scale), cy + (bh - p.h as i32) / 2, &p);
            }
            let tx = cx + sp(26, scale);
            let max_tw = (bw - sp(30, scale)).max(sp(24, scale));
            if active_rename(st, tab).is_some_and(|r| r.idx == idx) {
                // Stay inside this cell (List / Small icons columns sit side by side).
                let rbw = (cx + bw - (tx - sp(2, scale))).min((rx + usable_w - tx).max(sp(24, scale)));
                deferred_rename = Some((tx - sp(2, scale), cy, rbw.max(sp(24, scale)), bh));
            } else {
                let disp = display_entry_name(e, st.show_ext);
                let lbl = text.elide_right(&disp, max_tw, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                draw_vcentered(surf, text, &lbl, tx, cy, bh, cx + bw - sp(4, scale), scale, txt_col);
                let lw = text.measure_width(&lbl, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                out.label_rects.push((idx, tx - sp(2, scale), cy, lw + sp(4, scale), bh));
            }
        } else {
            // Grid icon cell (Medium 48px, Large 96px, ExtraLarge 256px) with 2-line centered wrapped label
            let pix = if e.is_dir && e.icon_name == "folder" && icon_log >= 48 && st.folder_previews {
                icons
                    .load_folder_preview(&e.path, e.mtime, icon_px)
                    .or_else(|| icons.load(&e.icon_name, icon_px))
            } else if e.is_video && icon_log >= 48 {
                // Widescreen filmstrip across the whole cell (minus a hair of padding), centered
                // over the icon area, instead of a 16:9 frame cramped into the square icon box.
                let strip_w = filmstrip::strip_width_for_cell(bw.max(0) as u32, icon_px, scale);
                icons.load_thumb(&e.path, strip_w).or_else(|| icons.load(&e.icon_name, icon_px))
            } else if (e.is_image || e.name_lower.ends_with(".pdf")) && icon_log >= 48 {
                icons.load_thumb(&e.path, icon_px).or_else(|| icons.load(&e.icon_name, icon_px))
            } else {
                icons.load(&e.icon_name, icon_px)
            };
            if let Some(p) = pix {
                let px_x = cx + (bw - p.w as i32) / 2;
                let px_y = cy + sp(6, scale) + (icon_px as i32 - p.h as i32) / 2;
                surf.blit_icon(px_x, px_y, &p);
            }

            let lbl_y = cy + sp(10, scale) + icon_px as i32;
            let lbl_max_w = (bw - sp(8, scale)).max(sp(32, scale));
            if let Some(ren) = active_rename(st, tab).filter(|r| r.idx == idx) {
                let text_w = text.measure_width(&ren.text, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                deferred_rename = Some(grid_inline_rename_rect(
                    cx, bw, lbl_y, rx, ry, usable_w, rh, text_w, scale,
                ));
            } else {
                let disp = display_entry_name(e, st.show_ext);
                let lines = wrap_icon_label(&disp, lbl_max_w, |s| {
                    text.measure_width(s, FONT_LOGICAL_PX, scale, FontRole::UiRegular)
                });
                let line_h = sp(16, scale);
                let mut lbl_box: Option<(i32, i32, i32, i32)> = None;
                for (li, line) in lines.iter().take(2).enumerate() {
                    let lw = text.measure_width(line, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                    let lx = cx + (bw - lw) / 2;
                    let ly = lbl_y + (li as i32) * line_h;
                    draw_vcentered(surf, text, line, lx, ly, line_h, cx + bw - sp(2, scale), scale, txt_col);
                    lbl_box = Some(match lbl_box {
                        None => (lx, ly, lx + lw, ly + line_h),
                        Some((x0, y0, x1, _)) => (x0.min(lx), y0, x1.max(lx + lw), ly + line_h),
                    });
                }
                if let Some((x0, y0, x1, y1)) = lbl_box {
                    let p = sp(2, scale);
                    let lx0 = (x0 - p).max(cx);
                    let lx1 = (x1 + p).min(cx + bw);
                    out.label_rects.push((idx, lx0, y0, (lx1 - lx0).max(1), y1 - y0));
                }
            }
        }
        out.hits.push(HitRect { id: rid, x: cx, y: cy, w: cell_w.min(max_cell_w), h: cell_h });
        out.item_rects.push((idx, cx, cy, bw, bh));
    }

    // Draw active inline rename box LAST so adjacent cells never paint over it
    if let (Some(ren), Some(rrect)) = (active_rename(st, tab), deferred_rename) {
        draw_inline_rename_box(surf, text, pal, scale, ren, rrect, out);
    }

    if need_sb && out.max_scroll > 0 {
        let sbx = rx + rw - sb_w;
        let min_thumb = VScrollbar::min_thumb_px(sb_w, rh).max(sp(24, scale));
        if let Some(sb) = VScrollbar::from_counts(
            sbx,
            ry,
            sb_w,
            rh,
            vis_rows,
            total_rows,
            tab.scroll,
            min_thumb,
            sp(16, scale).max(16),
        ) {
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
            let hcol = if st.hover_id == Some("scroll:thumb")
                || st.hover_id == Some("pane2:scroll:thumb")
                || st.dragging_content_scroll
            {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            draw_thumb(surf, pal, sb.track_x + thick1, sb.thumb_y, (sb.track_w - thick1 * 2).max(2), sb.thumb_h, hcol);
            out.content_sb = Some(sb);
            out.content_sb_rect = (sb.hit_x, sb.track_y, sb.hit_w, sb.track_h);
            out.hits.push(HitRect {
                id: "scroll:thumb".into(),
                x: sb.hit_x,
                y: sb.track_y,
                w: sb.hit_w,
                h: sb.track_h,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_tiles_view(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
    tab: &ExplorerTab,
    rect: (i32, i32, i32, i32),
    out: &mut LayoutOutput,
) {
    let (rx, ry, rw, rh) = rect;
    surf.fill_rect(rx, ry, rw, rh, pal.bg);

    let thick1 = sp(1, scale).max(1);
    let icon_px = sp(48, scale) as u32;
    let tile_w = sp(252, scale);
    let tile_h = sp(64, scale);
    let pad = sp(10, scale);
    let vis_rows = ((rh - pad) / tile_h).max(1);
    let cols_probe = ((rw - pad * 2) / tile_w).max(1);
    let total_rows_probe = ((tab.filtered.len() as i32) + cols_probe - 1) / cols_probe;
    let need_sb = total_rows_probe > vis_rows;
    let sb_w = if need_sb { sp(10, scale) } else { 0 };
    let usable_w = (rw - sb_w).max(0);
    let content_right = rx + usable_w;
    let cols = ((usable_w - pad * 2) / tile_w).max(1);
    out.visible_cols = cols;
    out.visible_rows = vis_rows;
    let total_rows = ((tab.filtered.len() as i32) + cols - 1) / cols;
    out.max_scroll = (total_rows - vis_rows).max(0);

    if tab.filtered.is_empty() {
        let msg = tab.empty_message(st.search_loading);
        let mw = text.measure_width(msg.as_ref(), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, msg.as_ref(), rx + (rw - mw) / 2, ry + sp(26, scale), sp(24, scale), rx + rw, scale, pal.empty_text);
        return;
    }

    let start_row = tab.scroll.clamp(0, out.max_scroll);
    let start_idx = (start_row * cols) as usize;
    for (pos, &idx) in tab.filtered.iter().skip(start_idx).enumerate() {
        let col = pos as i32 % cols;
        let row = pos as i32 / cols;
        let cx = rx + pad + col * tile_w;
        let cy = ry + pad + row * tile_h;
        if cy + tile_h > ry + rh + sp(12, scale) {
            break;
        }
        let e = &tab.entries[idx];
        let rid = format!("row:{idx}");
        let is_sel = tab.selected.contains(&idx);
        let is_hov = st.hover_id == Some(rid.as_str());
        let max_tile_w = (content_right - cx).max(0);
        if max_tile_w <= 0 {
            continue;
        }
        let bw = (tile_w - sp(6, scale)).min(max_tile_w).max(0);
        let bh = tile_h - sp(6, scale);
        if is_sel {
            pal.fill_highlight(surf, cx, cy, bw, bh, if is_hov { pal.cell_sel_hover } else { pal.selfocus }, 6, 0, scale);
        } else if is_hov {
            pal.fill_highlight(surf, cx, cy, bw, bh, pal.hover, 6, 0, scale);
        }

        let pix = if e.is_dir && e.icon_name == "folder" && st.folder_previews {
            icons
                .load_folder_preview(&e.path, e.mtime, icon_px)
                .or_else(|| icons.load(&e.icon_name, icon_px))
        } else if e.is_image || e.is_video || e.name_lower.ends_with(".pdf") {
            icons.load_thumb(&e.path, icon_px).or_else(|| icons.load(&e.icon_name, icon_px))
        } else {
            icons.load(&e.icon_name, icon_px)
        };
        if let Some(p) = pix {
            let py = cy + (bh - p.h as i32) / 2;
            surf.blit_icon(cx + sp(6, scale), py, &p);
        }

        let tx = cx + sp(62, scale);
        let max_tw = (cx + bw - tx - sp(6, scale)).max(0);
        let disp = display_entry_name(e, st.show_ext);
        if let Some(ren) = active_rename(st, tab).filter(|r| r.idx == idx) {
            draw_inline_rename_box(
                surf,
                text,
                pal,
                scale,
                ren,
                (tx - sp(2, scale), cy + sp(4, scale), (cx + bw - (tx - sp(2, scale))).max(sp(24, scale)), sp(22, scale)),
                out,
            );
        } else {
            let lbl = text.elide_right(&disp, max_tw, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &lbl, tx, cy + sp(6, scale), sp(18, scale), cx + bw - sp(4, scale), scale, pal.text);
            let lw = text.measure_width(&lbl, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            out.label_rects.push((idx, tx - sp(2, scale), cy + sp(6, scale), lw + sp(4, scale), sp(18, scale)));
        }
        let kind_disp = i18n::tr_dyn(&e.kind_label);
        let kind_e = text.elide_right(kind_disp.as_ref(), max_tw, 11.0, scale, FontRole::UiRegular);
        let kind_base = text.optical_baseline_y(cy + sp(24, scale), sp(16, scale), 11.0, scale, FontRole::UiRegular);
        surf.draw_text(text, tx, kind_base, cx + bw - sp(4, scale), &kind_e, 11.0, scale, FontRole::UiRegular, pal.dim);
        if !e.is_dir {
            let sz_s = fs_ops::fmt_size(e.size);
            let sz_base = text.optical_baseline_y(cy + sp(40, scale), sp(16, scale), 11.0, scale, FontRole::UiRegular);
            surf.draw_text(text, tx, sz_base, cx + bw - sp(4, scale), &sz_s, 11.0, scale, FontRole::UiRegular, pal.dim);
        }
        // Use full tile pitch (tile_w x tile_h) to eliminate dead 6px hit-test gaps between tiles!
        out.hits.push(HitRect { id: rid, x: cx, y: cy, w: tile_w.min(max_tile_w), h: tile_h });
        out.item_rects.push((idx, cx, cy, bw, bh));
    }

    if need_sb && out.max_scroll > 0 {
        let sbx = rx + rw - sb_w;
        let min_thumb = VScrollbar::min_thumb_px(sb_w, rh).max(sp(24, scale));
        if let Some(sb) = VScrollbar::from_counts(
            sbx,
            ry,
            sb_w,
            rh,
            vis_rows,
            total_rows,
            tab.scroll,
            min_thumb,
            sp(16, scale).max(16),
        ) {
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
            let hcol = if st.hover_id == Some("scroll:thumb")
                || st.hover_id == Some("pane2:scroll:thumb")
                || st.dragging_content_scroll
            {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            draw_thumb(surf, pal, sb.track_x + thick1, sb.thumb_y, (sb.track_w - thick1 * 2).max(2), sb.thumb_h, hcol);
            out.content_sb = Some(sb);
            out.content_sb_rect = (sb.hit_x, sb.track_y, sb.hit_w, sb.track_h);
            out.hits.push(HitRect {
                id: "scroll:thumb".into(),
                x: sb.hit_x,
                y: sb.track_y,
                w: sb.hit_w,
                h: sb.track_h,
            });
        }
    }
}

/// Subpixel anti-aliased SDF clockwise circular refresh arrow with tangent-aligned triangular head.
pub(crate) fn draw_refresh_glyph(surf: &mut ShmSurface, cx: i32, cy: i32, r: i32, thick: i32, c: Rgb) {
    let fr = (r as f32).max(2.5);
    let half_t = (thick as f32 * 0.62).max(0.65);
    let fcx = cx as f32 + 0.5;
    let fcy = cy as f32 + 0.5;
    // Clockwise 282-degree arc from ~+29 deg (4 o'clock) to ~-49 deg (1:30 o'clock),
    // leaving a crisp gap at the right/top-right with the arrowhead pointing along the clockwise tangent.
    let start_ang = 0.50_f32;
    let sweep = 4.92_f32;
    let end_ang = start_ang + sweep;
    let tip_x = fcx + fr * end_ang.cos();
    let tip_y = fcy + fr * end_ang.sin();
    // Unit clockwise tangent and outward radial normal at arc end
    let tx = -end_ang.sin();
    let ty = end_ang.cos();
    let nx = end_ang.cos();
    let ny = end_ang.sin();
    let head_len = (fr * 0.56).max(2.6);
    let head_half_w = (fr * 0.34).max(1.8);
    let v0 = (tip_x + tx * (head_len * 0.62), tip_y + ty * (head_len * 0.62));
    let v1 = (
        tip_x - tx * (head_len * 0.38) - nx * head_half_w,
        tip_y - ty * (head_len * 0.38) - ny * head_half_w,
    );
    let v2 = (
        tip_x - tx * (head_len * 0.38) + nx * head_half_w,
        tip_y - ty * (head_len * 0.38) + ny * head_half_w,
    );

    let reach = (fr + head_half_w + half_t + 2.0).ceil() as i32;
    let min_x = cx - reach;
    let max_x = cx + reach;
    let min_y = cy - reach;
    let max_y = cy + reach;
    for py in min_y..=max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            let d_arc = sdf_arc(fx, fy, fcx, fcy, fr, start_ang, sweep) - half_t;
            let d_tri = sdf_triangle(fx, fy, v0, v1, v2);
            let d = d_arc.min(d_tri);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.004 {
                blend_px_bgra(surf, px, py, c, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Subpixel anti-aliased SDF magnifying glass (union of circular ring + 45-degree capsule handle).
pub(crate) fn draw_search_glyph(surf: &mut ShmSurface, cx: i32, cy: i32, r: i32, thick: i32, c: Rgb) {
    let fr = (r as f32).max(2.5);
    let half_t = (thick as f32 * 0.62).max(0.65);
    // Optically center lens + handle together inside the box.
    let rad = fr * 0.88;
    let ocx = cx as f32 + 0.5 - fr * 0.24;
    let ocy = cy as f32 + 0.5 - fr * 0.24;
    let inv_sqrt2 = std::f32::consts::FRAC_1_SQRT_2;
    let hx0 = ocx + rad * inv_sqrt2;
    let hy0 = ocy + rad * inv_sqrt2;
    let handle_len = fr * 0.92;
    let hx1 = hx0 + handle_len * inv_sqrt2;
    let hy1 = hy0 + handle_len * inv_sqrt2;

    let pad = (half_t + 2.0).ceil() as i32;
    let min_x = (ocx - rad).min(hx1).floor() as i32 - pad;
    let max_x = (ocx + rad).max(hx1).ceil() as i32 + pad;
    let min_y = (ocy - rad).min(hy1).floor() as i32 - pad;
    let max_y = (ocy + rad).max(hy1).ceil() as i32 + pad;
    for py in min_y..=max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            let d_ring = ((fx - ocx).hypot(fy - ocy) - rad).abs() - half_t;
            let d_handle = sdf_segment(fx, fy, hx0, hy0, hx1, hy1) - half_t;
            let d = d_ring.min(d_handle);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.004 {
                blend_px_bgra(surf, px, py, c, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Subpixel anti-aliased circular autoscroll anchor badge (`r = 12 lpx`):
/// theme-aware translucent disc, subtle crisp border, center dot, and up/down SDF triangles.
pub(crate) fn draw_autoscroll_anchor(
    surf: &mut ShmSurface,
    pal: &ExplorerPalette,
    cx: i32,
    cy: i32,
    clip: (i32, i32, i32, i32),
    scale: f32,
) {
    let sc = scale.max(0.5);
    let r = (12.0 * sc).max(6.0);
    let border_w = (1.1 * sc).max(1.0);
    let dot_r = (2.1 * sc).max(1.5);
    let fcx = cx as f32 + 0.5;
    let fcy = cy as f32 + 0.5;

    let up_tip = (fcx, fcy - 8.6 * sc);
    let up_l = (fcx - 3.3 * sc, fcy - 4.7 * sc);
    let up_r = (fcx + 3.3 * sc, fcy - 4.7 * sc);
    let dn_tip = (fcx, fcy + 8.6 * sc);
    let dn_l = (fcx - 3.3 * sc, fcy + 4.7 * sc);
    let dn_r = (fcx + 3.3 * sc, fcy + 4.7 * sc);

    let (disc_col, disc_alpha, border_col, border_alpha, glyph_col, glyph_alpha) = if pal.light {
        ((250, 250, 252), 218_u8, (108, 112, 122), 205_u8, (48, 52, 60), 238_u8)
    } else {
        ((38, 42, 48), 222_u8, (152, 160, 174), 192_u8, (232, 236, 244), 238_u8)
    };

    let (clip_x, clip_y, clip_w, clip_h) = clip;
    let clip_x1 = clip_x + clip_w.max(0);
    let clip_y1 = clip_y + clip_h.max(0);
    let reach = (r + 2.0).ceil() as i32;
    let min_x = (cx - reach).max(clip_x);
    let max_x = (cx + reach).min(clip_x1 - 1);
    let min_y = (cy - reach).max(clip_y);
    let max_y = (cy + reach).min(clip_y1 - 1);

    for py in min_y..=max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            let dist = (fx - fcx).hypot(fy - fcy);
            let cov_disc = (0.5 - (dist - r)).clamp(0.0, 1.0);
            if cov_disc <= 0.004 {
                continue;
            }
            blend_px_bgra(surf, px, py, disc_col, (cov_disc * disc_alpha as f32).round() as u8);

            let d_ring = (dist - (r - border_w * 0.5)).abs() - border_w * 0.5;
            let cov_ring = (0.5 - d_ring).clamp(0.0, 1.0);
            if cov_ring > 0.004 {
                blend_px_bgra(surf, px, py, border_col, (cov_ring * border_alpha as f32).round() as u8);
            }

            let d_dot = dist - dot_r;
            let d_up = sdf_triangle(fx, fy, up_tip, up_l, up_r);
            let d_dn = sdf_triangle(fx, fy, dn_tip, dn_l, dn_r);
            let d_glyph = d_dot.min(d_up).min(d_dn);
            let cov_glyph = (0.5 - d_glyph).clamp(0.0, 1.0);
            if cov_glyph > 0.004 {
                blend_px_bgra(surf, px, py, glyph_col, (cov_glyph * glyph_alpha as f32).round() as u8);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn entry(name: &str, is_dir: bool) -> DirEntryItem {
        DirEntryItem {
            name: name.to_string(),
            name_lower: name.to_ascii_lowercase(),
            path: PathBuf::from(format!("/tmp/{name}")),
            is_dir,
            ..Default::default()
        }
    }

    #[test]
    fn display_entry_name_strips_bidi_and_keeps_exec_extensions() {
        // BiDi RLO spoofing (`report_\u{202E}fdp.sh` visually spoofing `report_hs.pdf`)
        let spoof = entry("report_\u{202E}fdp.sh", false);
        assert_eq!(display_entry_name(&spoof, false), "report_fdp.sh");
        assert_eq!(display_entry_name(&spoof, true), "report_fdp.sh");

        // All BiDi override and isolate ranges stripped
        assert_eq!(
            sanitize_display_filename("a\u{202A}b\u{202B}c\u{202C}d\u{202D}e\u{202E}f\u{2066}g\u{2067}h\u{2068}i\u{2069}j"),
            "abcdefghij"
        );

        // Dangerous executable extensions are NEVER stripped even when show_ext == false
        for name in [
            "Invoice.pdf.desktop",
            "Tool.AppImage",
            "install.sh",
            "setup.run",
            "payload.py",
        ] {
            assert_eq!(
                display_entry_name(&entry(name, false), false),
                name,
                "must never hide extension for {name}"
            );
        }

        // Benign document extensions still respect show_ext == false
        assert_eq!(display_entry_name(&entry("notes.txt", false), false), "notes");
        assert_eq!(display_entry_name(&entry("notes.txt", false), true), "notes.txt");
    }
}
