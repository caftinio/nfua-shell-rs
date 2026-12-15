//! Fast filesystem listing, natural sort, drive discovery, breadcrumbs, and icon resolution
//! for `nfua-filedialog-rs`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;

use nfua_common_rs::config;
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::Value;

use crate::fdcore::{glob_match, normalize_path, FileFilter};

// ---------------------------------------------------------------------------
// Directory Entry & Sorting
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortCol {
    Name,
    Date,
    Type,
    Size,
}

impl SortCol {
    /// Key used in `folders.json` (shared spelling with Explorer).
    pub fn as_key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Date => "date",
            Self::Type => "type",
            Self::Size => "size",
        }
    }

    /// Parse an Explorer / dialog sort key; columns the dialog does not have give `None`.
    pub fn from_key(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "name" => Some(Self::Name),
            "date" | "mtime" => Some(Self::Date),
            "type" | "kind" => Some(Self::Type),
            "size" => Some(Self::Size),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Details,
    List,
    Small,
    Medium,
    Large,
    XLarge,
}

impl ViewMode {
    pub fn from_str(s: &str) -> Self {
        match s {
            "list" => Self::List,
            "small" => Self::Small,
            "medium" => Self::Medium,
            "large" => Self::Large,
            "xlarge" => Self::XLarge,
            _ => Self::Details,
        }
    }

    /// Strict parse of an Explorer / dialog view key (`None` for unknown or `thispc`/`tiles`).
    pub fn from_key(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "details" => Some(Self::Details),
            "list" => Some(Self::List),
            "small" => Some(Self::Small),
            "medium" => Some(Self::Medium),
            "large" | "icons" => Some(Self::Large),
            "xlarge" => Some(Self::XLarge),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Details => "details",
            Self::List => "list",
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
            Self::XLarge => "xlarge",
        }
    }

    pub fn next_cycle(self) -> Self {
        match self {
            Self::List => Self::Details,
            Self::Details => Self::Small,
            Self::Small => Self::Medium,
            Self::Medium => Self::Large,
            Self::Large => Self::XLarge,
            Self::XLarge => Self::List,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DirEntryItem {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub mtime_text: String,
    pub type_label: String,
    pub size_text: String,
    pub icon_key: String,
    pub fallback_icon: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Dir(PathBuf),
    ThisPc,
    Recent,
    Network,
    Trash,
}

impl Location {
    pub fn current_dir(&self) -> Option<&Path> {
        match self {
            Self::Dir(p) => Some(p.as_path()),
            _ => None,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Dir(p) => p
                .file_name()
                .and_then(|s| s.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| p.display().to_string()),
            Self::ThisPc => i18n::tr("My PC").to_string(),
            Self::Recent => i18n::tr("Recent files").to_string(),
            Self::Network => i18n::t(MsgKey::Network).to_string(),
            Self::Trash => i18n::tr("Recycle Bin").to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DriveInfo {
    pub label: String,
    pub letter: Option<String>,
    pub mount_point: PathBuf,
    pub is_network: bool,
    pub is_os: bool,
    pub total_bytes: u64,
    pub avail_bytes: u64,
}

impl DriveInfo {
    pub fn display_name(&self) -> String {
        let base = if self.label == "Local Disk" && i18n::current_locale() != "en" {
            i18n::tr("Local Disk")
        } else {
            self.label.as_str()
        };
        if let Some(ref l) = self.letter {
            format!("{base} ({l}:)")
        } else {
            base.to_string()
        }
    }

    pub fn icon_key(&self) -> &'static str {
        if self.is_network {
            "drive_net"
        } else if self.is_os {
            "drive_os"
        } else {
            "drive"
        }
    }

    pub fn used_frac(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            let used = self.total_bytes.saturating_sub(self.avail_bytes);
            (used as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        }
    }
}

/// Read-only snapshot of Explorer's user settings (`pins`, `letters`, `show_hidden`).
#[derive(Debug, Clone)]
pub struct ExplorerPrefs {
    pub pins: Vec<PathBuf>,
    pub letters: HashMap<String, String>,
    pub show_hidden: bool,
}

impl ExplorerPrefs {
    pub fn load_readonly() -> Self {
        let cfg_path = paths::xdg_base(XdgKind::Config)
            .join("nfua")
            .join("explorer")
            .join("config.json");
        let map = config::read(&cfg_path);

        let mut letters = HashMap::new();
        letters.insert("/".to_string(), "C".to_string());
        if let Some(obj) = map.get("letters").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    if !s.is_empty() {
                        letters.insert(k.clone(), s.to_string());
                    }
                }
            }
        }

        let show_hidden = map
            .get("show_hidden")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let home = paths::home_dir();
        let default_pins = vec![
            home.join("Desktop"),
            home.join("Downloads"),
            home.join("Documents"),
            home.join("Pictures"),
        ];
        let pins = match map.get("pins").and_then(Value::as_array) {
            Some(arr) => {
                let mut out = Vec::new();
                for item in arr {
                    if let Some(s) = item.as_str() {
                        if s != "---" && !s.is_empty() {
                            let p = PathBuf::from(s);
                            if p.is_dir() {
                                out.push(p);
                            }
                        }
                    }
                }
                if out.is_empty() {
                    default_pins
                } else {
                    out
                }
            }
            None => default_pins,
        };

        Self {
            pins,
            letters,
            show_hidden,
        }
    }
}

// ---------------------------------------------------------------------------
// Per-Folder Sort & View (Explorer's `folders.json`, read-only)
// ---------------------------------------------------------------------------

/// How a folder wants to be shown. `sort` is `(column, ascending)`; `None` fields mean
/// "no preference" (dialog defaults apply).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FolderViewPref {
    pub sort: Option<(SortCol, bool)>,
    pub view: Option<ViewMode>,
}

impl FolderViewPref {
    /// Parse one `{"sort": "date", "desc": true, "view": "large"}` entry.
    pub fn from_json(v: &Value) -> Self {
        let Some(obj) = v.as_object() else {
            return Self::default();
        };
        let sort = obj
            .get("sort")
            .and_then(Value::as_str)
            .and_then(SortCol::from_key)
            .map(|col| {
                let desc = obj.get("desc").and_then(Value::as_bool).unwrap_or(false);
                (col, !desc)
            });
        let view = obj.get("view").and_then(Value::as_str).and_then(ViewMode::from_key);
        Self { sort, view }
    }

    /// Fields set in `over` win; the rest come from `self`.
    pub fn overlay(self, over: Self) -> Self {
        Self {
            sort: over.sort.or(self.sort),
            view: over.view.or(self.view),
        }
    }
}

/// Explorer's per-folder memory file under a config home (`$XDG_CONFIG_HOME`).
pub fn explorer_folders_file(config_home: &Path) -> PathBuf {
    config_home.join("nfua").join("explorer").join("folders.json")
}

/// Keys a folder may be stored under: the normalized path as given, then its canonical form
/// (a symlinked or `..`-containing path still finds Explorer's entry).
pub fn folder_pref_keys(dir: &Path) -> Vec<String> {
    let mut keys = vec![normalize_path(dir).to_string_lossy().into_owned()];
    if let Ok(c) = fs::canonicalize(dir) {
        let c = c.to_string_lossy().into_owned();
        if !keys.contains(&c) {
            keys.push(c);
        }
    }
    keys
}

/// Look `dir` up in a `folders.json`-style map (read-only).
pub fn folder_pref_in(map: &serde_json::Map<String, Value>, dir: &Path) -> Option<FolderViewPref> {
    folder_pref_keys(dir)
        .iter()
        .find_map(|k| map.get(k))
        .map(FolderViewPref::from_json)
}

/// Explorer's saved sort / view for `dir` (never writes Explorer's file).
pub fn explorer_folder_pref(folders_file: &Path, dir: &Path) -> Option<FolderViewPref> {
    folder_pref_in(&config::read(folders_file), dir)
}

// ---------------------------------------------------------------------------
// File Type Labels & Formatting (1:1 with Explorer Details view)
// ---------------------------------------------------------------------------

pub fn classify_entry(name: &str, is_dir: bool) -> (String, String, &'static str) {
    if is_dir {
        return ("File folder".to_string(), "folder".to_string(), "folder");
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "txt" => ("Text Document".into(), "file_txt".into(), "text-x-generic"),
        "log" => ("Text Document".into(), "file_log".into(), "text-x-generic"),
        "md" | "markdown" => (
            "Markdown Source File".into(),
            "file_md".into(),
            "text-x-generic",
        ),
        "pdf" => ("PDF Document".into(), "file_pdf".into(), "application-pdf"),
        "csv" | "tsv" => ("CSV File".into(), "file_csv".into(), "text-x-generic"),
        "json" => ("JSON File".into(), "file_json".into(), "text-x-generic"),
        "xml" => ("XML Document".into(), "file_xml".into(), "text-x-generic"),
        "yml" | "yaml" | "toml" => ("YAML File".into(), "file_yaml".into(), "text-x-generic"),
        "ini" => ("Configuration Settings".into(), "file_ini".into(), "text-x-generic"),
        "cfg" | "conf" => ("Configuration File".into(), "file_cfg".into(), "text-x-generic"),
        "py" | "pyw" => ("Python File".into(), "file_py".into(), "text-x-script"),
        "rs" => ("Rust Source File".into(), "file_rs".into(), "text-x-script"),
        "c" => ("C Source File".into(), "file_c".into(), "text-x-csrc"),
        "cpp" | "cc" | "cxx" | "hpp" => ("C++ Source File".into(), "file_cpp".into(), "text-x-c++src"),
        "h" => ("C Header File".into(), "file_h".into(), "text-x-chdr"),
        "js" | "mjs" | "cjs" => ("JavaScript File".into(), "file_js".into(), "text-x-script"),
        "ts" | "tsx" => ("TypeScript File".into(), "file_ts".into(), "text-x-script"),
        "html" | "htm" => ("HTML Document".into(), "file_html".into(), "text-html"),
        "css" | "scss" => ("Cascading Style Sheet".into(), "file_css".into(), "text-css"),
        "sh" | "bash" | "zsh" => ("Shell Script".into(), "file_sh".into(), "text-x-script"),
        "go" => ("Go Source File".into(), "file_go".into(), "text-x-script"),
        "java" => ("Java Source File".into(), "file_java".into(), "text-x-script"),
        "sql" => ("SQL File".into(), "file_sql".into(), "text-x-generic"),
        "png" => ("PNG File".into(), "file_img".into(), "image-x-generic"),
        "jpg" | "jpeg" => ("JPG File".into(), "file_img".into(), "image-x-generic"),
        "gif" => ("GIF File".into(), "file_img".into(), "image-x-generic"),
        "webp" => ("WEBP File".into(), "file_img".into(), "image-x-generic"),
        "svg" => ("SVG Document".into(), "file_img".into(), "image-x-generic"),
        "bmp" => ("Bitmap image".into(), "file_img".into(), "image-x-generic"),
        "mp4" | "mkv" | "webm" | "avi" | "mov" => (
            format!("{} File", ext.to_ascii_uppercase()),
            "file_video".into(),
            "video-x-generic",
        ),
        "mp3" | "flac" | "wav" | "ogg" | "opus" | "m4a" | "aac" | "wma" | "aiff" | "mid" => (
            format!("{} Audio", ext.to_ascii_uppercase()),
            "qa_music".into(),
            "audio-x-generic",
        ),
        "zip" => ("Compressed (zipped) Folder".into(), "zip_folder".into(), "package-x-generic"),
        "7z" => ("7Z Archive".into(), "file_7z".into(), "package-x-generic"),
        "rar" => ("RAR Archive".into(), "file_rar".into(), "package-x-generic"),
        "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" => (
            "Archive".into(),
            "file_tar".into(),
            "package-x-generic",
        ),
        "doc" | "docx" | "odt" | "rtf" => ("Document".into(), "file_word".into(), "x-office-document"),
        "xls" | "xlsx" | "ods" => ("Spreadsheet".into(), "file_excel".into(), "x-office-spreadsheet"),
        "ppt" | "pptx" | "odp" => ("Presentation".into(), "file_ppt".into(), "x-office-presentation"),
        "deb" | "rpm" | "appimage" => ("Application".into(), "file_app".into(), "application-x-executable"),
        "ttf" | "otf" | "woff" | "woff2" => ("Font file".into(), "file_font".into(), "font-x-generic"),
        "" => ("File".into(), "file".into(), "text-x-generic"),
        other => (
            format!("{} File", other.to_ascii_uppercase()),
            "file".into(),
            "text-x-generic",
        ),
    }
}

pub fn format_date_us(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    let t = ts as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!(
        "{:02}/{:02}/{:04} {:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min
    )
}

/// Explorer-style KB rounding up (`1 KB`, `24 KB`, `1,234 KB`), empty string for folders.
pub fn format_size_kb(bytes: u64, is_dir: bool) -> String {
    if is_dir {
        return String::new();
    }
    let kb = if bytes == 0 { 0 } else { bytes.div_ceil(1024) };
    format!("{} KB", format_with_commas(kb))
}

pub fn format_bytes_compact(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let f = bytes as f64;
    if f >= TB {
        format!("{:.2} TB", f / TB)
    } else if f >= GB {
        format!("{:.1} GB", f / GB)
    } else if f >= MB {
        format!("{:.1} MB", f / MB)
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

fn format_with_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(ac), Some(bc)) => {
                if ac.is_ascii_digit() && bc.is_ascii_digit() {
                    let mut an = 0u128;
                    let mut adigits = 0usize;
                    while let Some(c) = ai.peek().copied() {
                        if c.is_ascii_digit() {
                            an = an.saturating_mul(10).saturating_add((c as u8 - b'0') as u128);
                            adigits += 1;
                            ai.next();
                        } else {
                            break;
                        }
                    }
                    let mut bn = 0u128;
                    let mut bdigits = 0usize;
                    while let Some(c) = bi.peek().copied() {
                        if c.is_ascii_digit() {
                            bn = bn.saturating_mul(10).saturating_add((c as u8 - b'0') as u128);
                            bdigits += 1;
                            bi.next();
                        } else {
                            break;
                        }
                    }
                    let ord = an.cmp(&bn).then_with(|| adigits.cmp(&bdigits));
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                } else {
                    let al = ac.to_lowercase().next().unwrap_or(ac);
                    let bl = bc.to_lowercase().next().unwrap_or(bc);
                    ai.next();
                    bi.next();
                    let ord = al.cmp(&bl);
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
            }
        }
    }
}

pub struct SortOrder {
    pub col: SortCol,
    pub asc: bool,
}

pub fn list_directory(
    dir: &Path,
    show_hidden: bool,
    dirs_only: bool,
    type_filter: Option<&FileFilter>,
    typed_patterns: Option<&[String]>,
    search_query: &str,
    sort: SortOrder,
) -> Vec<DirEntryItem> {
    let SortOrder { col: sort_col, asc: sort_asc } = sort;
    let q = search_query.trim().to_lowercase();
    let mut items = Vec::with_capacity(64);
    if let Ok(rd) = fs::read_dir(dir) {
        for ent in rd.flatten() {
            let os_name = ent.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let path = ent.path();
            let meta = fs::metadata(&path).or_else(|_| ent.metadata()).ok();
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            if dirs_only && !is_dir {
                continue;
            }
            if !q.is_empty() && !name.to_lowercase().contains(&q) {
                continue;
            }
            if !is_dir {
                if let Some(pats) = typed_patterns {
                    if !pats.is_empty() && !pats.iter().any(|p| glob_match(name, p)) {
                        continue;
                    }
                } else if let Some(flt) = type_filter {
                    if !flt.matches(name) {
                        continue;
                    }
                }
            }
            let (size, mtime) = match meta {
                Some(m) => (if is_dir { 0 } else { m.len() }, m.mtime()),
                None => (0, 0),
            };
            let (type_label, icon_key, fallback_icon) = classify_entry(name, is_dir);
            let mtime_text = format_date_us(mtime);
            let size_text = format_size_kb(size, is_dir);
            items.push(DirEntryItem {
                name: name.to_string(),
                path,
                is_dir,
                size,
                mtime,
                mtime_text,
                type_label,
                size_text,
                icon_key,
                fallback_icon,
            });
        }
    }
    sort_entries(&mut items, sort_col, sort_asc);
    items
}

/// Recursive subfolder search triggered by pressing Enter in the file dialog's search box.
#[allow(clippy::too_many_arguments)]
pub fn search_directory_recursive(
    root: &Path,
    show_hidden: bool,
    dirs_only: bool,
    type_filter: Option<&FileFilter>,
    typed_patterns: Option<&[String]>,
    search_query: &str,
    sort_col: SortCol,
    sort_asc: bool,
) -> Vec<DirEntryItem> {
    let q = search_query.trim().to_lowercase();
    if q.is_empty() {
        return list_directory(
            root,
            show_hidden,
            dirs_only,
            type_filter,
            typed_patterns,
            "",
            SortOrder { col: sort_col, asc: sort_asc },
        );
    }

    const MAX_DEPTH: usize = 8;
    const MAX_RESULTS: usize = 500;
    const MAX_DIRS: usize = 2000;

    let mut items = Vec::with_capacity(64);
    let mut visited: HashSet<(u64, u64)> = HashSet::new();
    if let Ok(m) = fs::symlink_metadata(root) {
        visited.insert((m.dev(), m.ino()));
    }
    let mut queue = std::collections::VecDeque::new();
    queue.push_back((root.to_path_buf(), 0usize));
    let mut dirs_scanned = 0usize;

    while let Some((dir, depth)) = queue.pop_front() {
        if items.len() >= MAX_RESULTS || dirs_scanned >= MAX_DIRS {
            break;
        }
        dirs_scanned += 1;
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            if items.len() >= MAX_RESULTS {
                break;
            }
            let os_name = ent.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let path = ent.path();
            let lmeta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let is_link = lmeta.file_type().is_symlink();
            let meta = if is_link {
                fs::metadata(&path).ok()
            } else {
                Some(lmeta.clone())
            };
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);

            if is_dir
                && !is_link
                && depth < MAX_DEPTH
                && visited.insert((lmeta.dev(), lmeta.ino()))
            {
                queue.push_back((path.clone(), depth + 1));
            }

            if dirs_only && !is_dir {
                continue;
            }
            if !name.to_lowercase().contains(&q) {
                continue;
            }
            if !is_dir {
                if let Some(pats) = typed_patterns {
                    if !pats.is_empty() && !pats.iter().any(|p| glob_match(name, p)) {
                        continue;
                    }
                } else if let Some(flt) = type_filter {
                    if !flt.matches(name) {
                        continue;
                    }
                }
            }
            let (size, mtime) = match meta {
                Some(m) => (if is_dir { 0 } else { m.len() }, m.mtime()),
                None => (0, 0),
            };
            let (type_label, icon_key, fallback_icon) = classify_entry(name, is_dir);
            let mtime_text = format_date_us(mtime);
            let size_text = format_size_kb(size, is_dir);
            items.push(DirEntryItem {
                name: name.to_string(),
                path,
                is_dir,
                size,
                mtime,
                mtime_text,
                type_label,
                size_text,
                icon_key,
                fallback_icon,
            });
        }
    }
    sort_entries(&mut items, sort_col, sort_asc);
    items
}

pub fn list_recent_files(
    dirs_only: bool,
    type_filter: Option<&FileFilter>,
    search_query: &str,
) -> Vec<DirEntryItem> {
    if dirs_only {
        return Vec::new();
    }
    let q = search_query.trim().to_lowercase();
    let xbel = paths::xdg_base(XdgKind::Data).join("recently-used.xbel");
    let Ok(txt) = fs::read_to_string(&xbel) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in txt.lines() {
        if let Some(idx) = line.find("href=\"file://") {
            let rest = &line[idx + 6..];
            if let Some(end) = rest.find('"') {
                let uri = &rest[..end];
                if let Some(p) = crate::fdcore::path_from_uri(uri) {
                    if p.is_file() && seen.insert(p.clone()) {
                        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                            continue;
                        };
                        if !q.is_empty() && !name.to_lowercase().contains(&q) {
                            continue;
                        }
                        if let Some(flt) = type_filter {
                            if !flt.matches(name) {
                                continue;
                            }
                        }
                        let meta = fs::metadata(&p).ok();
                        let (size, mtime) = meta
                            .as_ref()
                            .map(|m| (m.len(), m.mtime()))
                            .unwrap_or((0, 0));
                        let (type_label, icon_key, fallback_icon) = classify_entry(name, false);
                        out.push(DirEntryItem {
                            name: name.to_string(),
                            path: p,
                            is_dir: false,
                            size,
                            mtime,
                            mtime_text: format_date_us(mtime),
                            type_label,
                            size_text: format_size_kb(size, false),
                            icon_key,
                            fallback_icon,
                        });
                    }
                }
            }
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.mtime));
    out.truncate(80);
    out
}

pub fn list_trash_entries(search_query: &str) -> Vec<DirEntryItem> {
    let files_dir = paths::xdg_base(XdgKind::Data).join("Trash").join("files");
    if !files_dir.is_dir() {
        return Vec::new();
    }
    list_directory(
        &files_dir,
        true,
        false,
        None,
        None,
        search_query,
        SortOrder { col: SortCol::Name, asc: true },
    )
}

pub fn sort_entries(items: &mut [DirEntryItem], col: SortCol, asc: bool) {
    items.sort_by(|a, b| {
        // Folders always come before files
        b.is_dir.cmp(&a.is_dir).then_with(|| {
            let ord = match col {
                SortCol::Name => natural_cmp(&a.name, &b.name),
                SortCol::Date => a
                    .mtime
                    .cmp(&b.mtime)
                    .then_with(|| natural_cmp(&a.name, &b.name)),
                SortCol::Type => a
                    .type_label
                    .to_lowercase()
                    .cmp(&b.type_label.to_lowercase())
                    .then_with(|| natural_cmp(&a.name, &b.name)),
                SortCol::Size => a
                    .size
                    .cmp(&b.size)
                    .then_with(|| natural_cmp(&a.name, &b.name)),
            };
            if asc {
                ord
            } else {
                ord.reverse()
            }
        })
    });
}

// ---------------------------------------------------------------------------
// Drives & Breadcrumbs
// ---------------------------------------------------------------------------

/// Fast mount enumeration from `/proc/mounts` without blocking `statvfs` calls on network mounts.
/// Call [`populate_drive_stats`] lazily only when the user actually navigates to `This PC`.
pub fn list_drives(prefs: &ExplorerPrefs) -> Vec<DriveInfo> {
    let mut local = Vec::new();
    let mut network = Vec::new();
    let Ok(txt) = fs::read_to_string("/proc/mounts") else {
        return local;
    };
    let mut seen = HashSet::new();
    for line in txt.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let dev = parts[0];
        let mp = parts[1].replace("\\040", " ");
        let fstype = parts[2];
        let is_net = matches!(fstype, "cifs" | "smb3" | "nfs" | "nfs4" | "sshfs");
        let keep = mp == "/"
            || mp.starts_with("/run/media/")
            || mp.starts_with("/media/")
            || mp.starts_with("/mnt/")
            || is_net;
        if !keep
            || matches!(
                fstype,
                "proc"
                    | "sysfs"
                    | "tmpfs"
                    | "devtmpfs"
                    | "autofs"
                    | "squashfs"
                    | "overlay"
                    | "fuse.portal"
            )
        {
            continue;
        }
        if !seen.insert(mp.clone()) {
            continue;
        }

        let raw_name = if mp == "/" {
            "Local Disk".to_string()
        } else {
            Path::new(&mp)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&mp)
                .to_string()
        };

        let letter = prefs
            .letters
            .get(&mp)
            .or_else(|| prefs.letters.get(&raw_name))
            .or_else(|| prefs.letters.get(dev))
            .cloned();

        let drive = DriveInfo {
            label: raw_name,
            letter,
            mount_point: PathBuf::from(&mp),
            is_network: is_net,
            is_os: mp == "/",
            total_bytes: 0,
            avail_bytes: 0,
        };
        if is_net {
            network.push(drive);
        } else {
            local.push(drive);
        }
    }
    // Sort: C: / root first, then by letter or name
    local.sort_by(|a, b| {
        b.is_os
            .cmp(&a.is_os)
            .then_with(|| a.letter.cmp(&b.letter))
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
    network.sort_by(|a, b| {
        a.letter
            .cmp(&b.letter)
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
    local.extend(network);
    local
}

/// Lazily query `statvfs` capacity telemetry when entering `This PC` view.
pub fn populate_drive_stats(drives: &mut [DriveInfo]) {
    for d in drives.iter_mut() {
        if d.total_bytes > 0 {
            continue;
        }
        let Ok(cpath) = CString::new(d.mount_point.as_os_str().as_bytes()) else {
            continue;
        };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } == 0 && st.f_blocks > 0 {
            let fr = st.f_frsize as u64;
            d.total_bytes = (st.f_blocks as u64).saturating_mul(fr);
            d.avail_bytes = (st.f_bavail as u64).saturating_mul(fr);
        }
    }
}

/// Build classic Explorer breadcrumb chain: `[(label, Location)]`.
pub fn build_breadcrumbs(loc: &Location, drives: &[DriveInfo]) -> Vec<(String, Location)> {
    match loc {
        Location::ThisPc => vec![(i18n::tr("My PC").to_string(), Location::ThisPc)],
        Location::Recent => vec![(i18n::tr("Recent files").to_string(), Location::Recent)],
        Location::Network => vec![(i18n::t(MsgKey::Network).to_string(), Location::Network)],
        Location::Trash => vec![(i18n::tr("Recycle Bin").to_string(), Location::Trash)],
        Location::Dir(dir) => {
            let norm = normalize_path(dir);
            // Find deepest matching drive mount point
            let best_drive = drives
                .iter()
                .filter(|d| norm.starts_with(&d.mount_point))
                .max_by_key(|d| d.mount_point.as_os_str().len());
            let mut crumbs = vec![(i18n::tr("My PC").to_string(), Location::ThisPc)];
            if let Some(drv) = best_drive {
                crumbs.push((drv.display_name(), Location::Dir(drv.mount_point.clone())));
                if let Ok(rel) = norm.strip_prefix(&drv.mount_point) {
                    let mut acc = drv.mount_point.clone();
                    for comp in rel.components() {
                        // Join the raw name: a lossy label must not become the crumb's path.
                        acc = acc.join(comp.as_os_str());
                        let s = comp.as_os_str().to_string_lossy().into_owned();
                        crumbs.push((s, Location::Dir(acc.clone())));
                    }
                }
            } else {
                crumbs.push(("/".to_string(), Location::Dir(PathBuf::from("/"))));
                let mut acc = PathBuf::from("/");
                for comp in norm.components() {
                    if let std::path::Component::Normal(os) = comp {
                        let s = os.to_string_lossy().into_owned();
                        acc = acc.join(os);
                        crumbs.push((s, Location::Dir(acc.clone())));
                    }
                }
            }
            crumbs
        }
    }
}

pub fn qa_icon_key(path: &Path) -> &'static str {
    let home = paths::home_dir();
    if path == home.join("Desktop") {
        "qa_desktop"
    } else if path == home.join("Downloads") {
        "qa_downloads"
    } else if path == home.join("Documents") {
        "qa_documents"
    } else if path == home.join("Pictures") {
        "qa_pictures"
    } else if path == home.join("Music") {
        "qa_music"
    } else if path == home.join("Videos") {
        "qa_videos"
    } else {
        "folder"
    }
}

pub fn qa_fallback_icon(path: &Path) -> &'static str {
    let home = paths::home_dir();
    if path == home.join("Desktop") {
        "user-desktop"
    } else if path == home.join("Downloads") {
        "folder-download"
    } else if path == home.join("Documents") {
        "folder-documents"
    } else if path == home.join("Pictures") {
        "folder-pictures"
    } else if path == home.join("Music") {
        "folder-music"
    } else if path == home.join("Videos") {
        "folder-videos"
    } else {
        "folder"
    }
}

// ---------------------------------------------------------------------------
// Icon Asset Resolver (Explorer PNG pack + IconLoader XDG fallback)
// ---------------------------------------------------------------------------

type ThumbKey = (PathBuf, u32);

/// Most queued thumbnail requests kept; older (long scrolled-past) ones are dropped.
const THUMB_QUEUE_CAP: usize = 96;
/// Decoded thumbnails kept in memory; entries not drawn in the current frame go first.
const THUMB_CACHE_CAP: usize = 320;

/// Pending thumbnail decodes, served newest-request-first.
///
/// Every frame re-requests the thumbnails it draws, which moves them to the top, so the items
/// on screen are always decoded before anything scrolled past. Requests not repeated in the
/// latest frame (scrolled off) and every request of a previous folder are dropped before the
/// decoder wastes time on them.
#[derive(Debug, Default)]
pub struct ThumbQueue {
    /// `(key, frame it was last requested in)`; the back is the most urgent.
    items: Vec<(ThumbKey, u64)>,
    frame: u64,
    scope: Option<PathBuf>,
    closed: bool,
}

impl ThumbQueue {
    /// Queue `key` (or move it to the top). Returns keys dropped to respect the cap.
    pub fn request(&mut self, key: ThumbKey) -> Vec<ThumbKey> {
        let frame = self.frame;
        if let Some(pos) = self.items.iter().position(|(k, _)| *k == key) {
            self.items.remove(pos);
        }
        self.items.push((key, frame));
        let over = self.items.len().saturating_sub(THUMB_QUEUE_CAP);
        self.items.drain(..over).map(|(k, _)| k).collect()
    }

    pub fn contains(&self, key: &ThumbKey) -> bool {
        self.items.iter().any(|(k, _)| k == key)
    }

    /// Start a new frame: requests not repeated during the previous frame are off-screen now.
    pub fn begin_frame(&mut self) -> Vec<ThumbKey> {
        let prev = self.frame;
        self.frame += 1;
        let mut dropped = Vec::new();
        self.items.retain(|(k, f)| {
            let keep = *f >= prev;
            if !keep {
                dropped.push(k.clone());
            }
            keep
        });
        dropped
    }

    /// The folder being shown changed: everything queued for the old one is stale.
    pub fn set_scope(&mut self, scope: Option<&Path>) -> Vec<ThumbKey> {
        if self.scope.as_deref() == scope {
            return Vec::new();
        }
        self.scope = scope.map(Path::to_path_buf);
        self.items.drain(..).map(|(k, _)| k).collect()
    }

    /// Most urgent request.
    pub fn pop(&mut self) -> Option<ThumbKey> {
        self.items.pop().map(|(k, _)| k)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

type SharedThumbQueue = std::sync::Arc<(std::sync::Mutex<ThumbQueue>, std::sync::Condvar)>;

pub struct AssetIcons {
    pub loader: IconLoader,
    icon_dirs: Vec<PathBuf>,
    /// Decoded thumbnails and the frame each was last drawn in.
    thumbs: HashMap<ThumbKey, (Option<IconPixmap>, u64)>,
    thumb_pending: HashSet<ThumbKey>,
    thumb_queue: SharedThumbQueue,
    thumb_frame: u64,
    /// Notified after every decoded thumbnail so the dialog loop can block in poll().
    thumb_wake: crate::wake::Wake,
    thumb_rx: mpsc::Receiver<(ThumbKey, Option<IconPixmap>)>,
}

impl Drop for AssetIcons {
    fn drop(&mut self) {
        let (lock, cv) = &*self.thumb_queue;
        if let Ok(mut q) = lock.lock() {
            q.closed = true;
        }
        cv.notify_all();
    }
}

impl AssetIcons {
    pub fn new() -> Self {
        let mut icon_dirs = Vec::new();
        if let Ok(v) = env::var("NFUA_FILEDIALOG_ICONS") {
            if !v.is_empty() {
                icon_dirs.push(PathBuf::from(v));
            }
        }
        if let Ok(v) = env::var("NFUA_FILEDIALOG_EXPLORER") {
            if !v.is_empty() {
                icon_dirs.push(PathBuf::from(v).join("icons"));
            }
        }
        let data_home = paths::xdg_base(XdgKind::Data);
        icon_dirs.push(data_home.join("nfua").join("nfua-explorer").join("icons"));
        icon_dirs.push(data_home.join("nfua").join("explorer").join("icons"));
        icon_dirs.push(PathBuf::from("/usr/local/share/nfua/explorer/icons"));
        icon_dirs.push(PathBuf::from("/usr/share/nfua/nfua-explorer/icons"));
        icon_dirs.push(PathBuf::from("/usr/share/nfua/explorer/icons"));

        // Discover sibling nfua-explorer/icons relative to the running binary's workspace parent
        if let Ok(exe) = env::current_exe() {
            let mut cur = exe.parent();
            for _ in 0..5 {
                if let Some(dir) = cur {
                    let sib = dir.join("nfua-explorer").join("icons");
                    if sib.is_dir() && !icon_dirs.contains(&sib) {
                        icon_dirs.push(sib);
                        break;
                    }
                    cur = dir.parent();
                } else {
                    break;
                }
            }
        }
        icon_dirs.retain(|d| d.is_dir());

        let thumb_queue: SharedThumbQueue = Default::default();
        let (res_tx, res_rx) = mpsc::channel::<(ThumbKey, Option<IconPixmap>)>();
        let thumb_wake = crate::wake::Wake::new();
        let thread_wake = thumb_wake.clone();
        let worker_queue = thumb_queue.clone();
        let _ = thread::Builder::new()
            .name("fd-thumbs".into())
            .spawn(move || {
                let (lock, cv) = &*worker_queue;
                loop {
                    let key = {
                        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if q.closed {
                                return;
                            }
                            if let Some(k) = q.pop() {
                                break k;
                            }
                            q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let pix = decode_image_thumb(&key.0, key.1);
                    if res_tx.send((key, pix)).is_err() {
                        return;
                    }
                    thread_wake.notify();
                }
            });

        Self {
            loader: IconLoader::new(),
            icon_dirs,
            thumbs: HashMap::new(),
            thumb_pending: HashSet::new(),
            thumb_queue,
            thumb_frame: 0,
            thumb_wake,
            thumb_rx: res_rx,
        }
    }

    /// Run `f` on the shared request queue, then forget the keys it dropped as "pending" so a
    /// later frame can ask for them again.
    fn with_queue(&mut self, f: impl FnOnce(&mut ThumbQueue) -> Vec<ThumbKey>) {
        let dropped = {
            let mut q = self.thumb_queue.0.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut q)
        };
        for k in dropped {
            self.thumb_pending.remove(&k);
        }
    }

    /// Call once per rendered frame, before drawing: thumbnails requested in the previous frame
    /// but not drawn again are dropped from the decode queue.
    pub fn begin_thumb_frame(&mut self) {
        self.thumb_frame += 1;
        self.with_queue(ThumbQueue::begin_frame);
    }

    /// The folder on screen (`None` outside folders). Changing it drops every queued request
    /// of the previous folder at once.
    pub fn set_thumb_scope(&mut self, dir: Option<&Path>) {
        self.with_queue(|q| q.set_scope(dir));
    }

    /// Requests still waiting for the decoder.
    #[cfg(test)]
    pub fn queued_thumbs(&self) -> usize {
        self.thumb_queue.0.lock().map(|q| q.len()).unwrap_or(0)
    }

    pub fn is_thumb_ext(path: &Path) -> bool {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico"
        )
    }

    /// Readable when a thumbnail finished decoding.
    pub fn thumb_wake(&self) -> &crate::wake::Wake {
        &self.thumb_wake
    }

    pub fn poll_thumbs(&mut self) -> bool {
        self.thumb_wake.drain();
        let mut got = false;
        while let Ok((key, pix)) = self.thumb_rx.try_recv() {
            self.thumb_pending.remove(&key);
            if self.thumbs.len() >= THUMB_CACHE_CAP {
                self.evict_thumbs();
            }
            self.thumbs.insert(key, (pix, self.thumb_frame));
            got = true;
        }
        got
    }

    /// Drop the least recently drawn thumbnails (never the ones of the current frame).
    fn evict_thumbs(&mut self) {
        let mut by_age: Vec<(u64, ThumbKey)> = self
            .thumbs
            .iter()
            .filter(|(_, (_, f))| *f < self.thumb_frame)
            .map(|(k, (_, f))| (*f, k.clone()))
            .collect();
        by_age.sort_by_key(|(f, _)| *f);
        let excess = self.thumbs.len().saturating_sub(THUMB_CACHE_CAP * 3 / 4);
        for (_, k) in by_age.into_iter().take(excess.max(1)) {
            self.thumbs.remove(&k);
        }
    }

    pub fn get_thumbnail(&mut self, path: &Path, max_px: u32) -> Option<&IconPixmap> {
        let sz = max_px.clamp(32, 256);
        let key = (path.to_path_buf(), sz);
        let frame = self.thumb_frame;
        if self.thumbs.contains_key(&key) {
            let entry = self.thumbs.get_mut(&key)?;
            entry.1 = frame;
            return entry.0.as_ref();
        }
        if self.thumb_pending.contains(&key) {
            // Still wanted (on screen): move it to the top of the queue.
            let k = key.clone();
            self.with_queue(|q| if q.contains(&k) { q.request(k) } else { Vec::new() });
            return None;
        }
        let ok_size = fs::metadata(path)
            .map(|m| m.is_file() && m.len() > 0 && m.len() <= 32 * 1024 * 1024)
            .unwrap_or(false);
        if ok_size {
            self.thumb_pending.insert(key.clone());
            self.with_queue(|q| q.request(key));
            self.thumb_queue.1.notify_one();
        } else {
            self.thumbs.insert(key, (None, frame));
        }
        None
    }

    pub fn load(&mut self, asset_key: &str, fallback_xdg: &str, size_px: u32) -> Option<&IconPixmap> {
        let sz = size_px.clamp(16, 256);
        if let Some(path) = self.find_asset_png(asset_key, sz) {
            let p_str = path.to_string_lossy().into_owned();
            if self.loader.load(&p_str, sz).is_some() {
                return self.loader.load(&p_str, sz);
            }
        }
        self.loader.load(fallback_xdg, sz)
    }

    fn find_asset_png(&self, key: &str, target_px: u32) -> Option<PathBuf> {
        const SIZES: &[u32] = &[16, 20, 24, 32, 40, 48, 64, 96, 128, 192, 256];
        let best_sz = SIZES
            .iter()
            .copied()
            .find(|&s| s >= target_px)
            .unwrap_or(256);
        let alt_sz = if best_sz == 32 { 48 } else { 32 };

        for root in &self.icon_dirs {
            if key == "folder" {
                let classic = root.join("folders").join("classic");
                for name in ["folder_full", "folder"] {
                    for s in [best_sz, alt_sz, 32, 48, 64] {
                        let p = classic.join(format!("{name}_{s}.png"));
                        if p.is_file() {
                            return Some(p);
                        }
                    }
                }
            } else if key == "zip_folder" {
                let classic = root.join("folders").join("classic");
                for s in [best_sz, alt_sz, 32, 48, 64, 24, 16] {
                    let p = classic.join(format!("zip_folder_{s}.png"));
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
            for s in [best_sz, alt_sz, 32, 48, 24, 16] {
                let p = root.join(format!("{key}_{s}.png"));
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        None
    }
}

fn decode_image_thumb(path: &Path, max_px: u32) -> Option<IconPixmap> {
    let img = image::open(path).ok()?;
    let thumb = img.thumbnail(max_px, max_px).to_rgba8();
    let (w, h) = thumb.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    Some(IconPixmap {
        w,
        h,
        rgba: thumb.into_raw(),
    })
}

/// Create a uniquely named new folder (`New folder`, `New folder (2)`, ...) in `dir`.
pub fn create_new_folder(dir: &Path) -> std::io::Result<PathBuf> {
    let mut cand = dir.join("New folder");
    let mut n = 2usize;
    while cand.symlink_metadata().is_ok() {
        cand = dir.join(format!("New folder ({n})"));
        n += 1;
    }
    fs::create_dir(&cand)?;
    Ok(cand)
}

/// Move a file or directory to `$XDG_DATA_HOME/Trash/{files,info}` (safe delete).
pub fn move_to_trash(src: &Path) -> std::io::Result<PathBuf> {
    let trash_root = paths::xdg_base(XdgKind::Data).join("Trash");
    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    fs::create_dir_all(&files_dir)?;
    fs::create_dir_all(&info_dir)?;

    let base = src
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("item");
    let mut dest_name = base.to_string();
    let mut n = 2usize;
    while files_dir.join(&dest_name).symlink_metadata().is_ok() {
        dest_name = format!("{base}.{n}");
        n += 1;
    }
    let dest = files_dir.join(&dest_name);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&now, &mut tm);
    }
    let stamp = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    let encoded_src = percent_encode_path(src);
    let info_txt = format!("[Trash Info]\nPath={encoded_src}\nDeletionDate={stamp}\n");
    fs::write(info_dir.join(format!("{dest_name}.trashinfo")), info_txt)?;
    if fs::rename(src, &dest).is_err() {
        let sm = fs::symlink_metadata(src)?;
        if sm.file_type().is_symlink() {
            let target = fs::read_link(src)?;
            std::os::unix::fs::symlink(target, &dest)?;
            fs::remove_file(src)?;
        } else if sm.file_type().is_dir() {
            copy_recursive(src, &dest)?;
            fs::remove_dir_all(src)?;
        } else {
            copy_recursive(src, &dest)?;
            fs::remove_file(src)?;
        }
    }
    Ok(dest)
}

const MAX_COPY_DEPTH: usize = 64;

pub fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    copy_recursive_depth(src, dst, 0)
}

fn copy_recursive_depth(src: &Path, dst: &Path, depth: usize) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if depth > MAX_COPY_DEPTH {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "directory nesting exceeds maximum copy depth",
        ));
    }
    let sm = fs::symlink_metadata(src)?;
    let ft = sm.file_type();
    if ft.is_symlink() {
        // Never follow symlinks when copying untrusted trees; preserve the link itself.
        let target = fs::read_link(src)?;
        if dst.symlink_metadata().is_ok() {
            return Err(Error::new(ErrorKind::AlreadyExists, "destination exists"));
        }
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(());
    }
    if ft.is_dir() {
        if let Ok(dm) = fs::symlink_metadata(dst) {
            if dm.file_type().is_symlink() || !dm.file_type().is_dir() {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "destination directory is a symlink or non-directory",
                ));
            }
        } else {
            fs::create_dir_all(dst)?;
        }
        for ent in fs::read_dir(src)? {
            let ent = ent?;
            copy_recursive_depth(&ent.path(), &dst.join(ent.file_name()), depth + 1)?;
        }
        return Ok(());
    }
    if !ft.is_file() {
        // Refuse FIFOs, sockets, and device nodes so copies can never hang or read devices.
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "refusing to copy non-regular special file",
        ));
    }
    let mut reader = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(src)?;
    let rmeta = reader.metadata()?;
    if !rmeta.file_type().is_file() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "source changed to non-regular file",
        ));
    }
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dst)?;
    std::io::copy(&mut reader, &mut writer)?;
    let mode = rmeta.permissions().mode() & 0o777;
    let _ = fs::set_permissions(dst, fs::Permissions::from_mode(mode));
    Ok(())
}

fn percent_encode_path(path: &Path) -> String {
    let mut out = String::new();
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(n: &str) -> ThumbKey {
        (PathBuf::from(format!("/pics/{n}.png")), 96)
    }

    #[test]
    fn visible_thumbnails_decode_before_scrolled_past_ones() {
        let mut q = ThumbQueue::default();
        q.set_scope(Some(Path::new("/pics")));
        // Frame 1: rows 0-27 on screen
        q.begin_frame();
        for i in 0..28 {
            q.request(k(&format!("a{i}")));
        }
        // Frame 2: user scrolled; rows 1000-1027 on screen now
        q.begin_frame();
        for i in 0..28 {
            q.request(k(&format!("b{i}")));
        }
        // Newest requests first: the items on screen now
        assert_eq!(q.pop(), Some(k("b27")));
        // Frame 3: still at rows 1000-1027, the old rows are not drawn any more -> dropped
        let dropped = q.begin_frame();
        assert_eq!(dropped.len(), 28, "old screen's requests purged");
        assert!(dropped.contains(&k("a0")));
        for i in 0..27 {
            q.request(k(&format!("b{i}")));
        }
        let mut order = Vec::new();
        while let Some(x) = q.pop() {
            order.push(x);
        }
        assert_eq!(order.len(), 27);
        assert!(order.iter().all(|(p, _)| p.to_string_lossy().contains("/b")));

        // Re-requesting a queued item moves it to the top
        q.begin_frame();
        q.request(k("x"));
        q.request(k("y"));
        q.request(k("x"));
        assert_eq!(q.len(), 2);
        assert_eq!(q.pop(), Some(k("x")));
    }

    #[test]
    fn switching_folders_drops_the_old_folders_requests_at_once() {
        let mut q = ThumbQueue::default();
        assert!(q.set_scope(Some(Path::new("/old"))).is_empty());
        q.begin_frame();
        for i in 0..50 {
            q.request(k(&format!("old{i}")));
        }
        assert!(q.set_scope(Some(Path::new("/old"))).is_empty(), "same folder keeps its queue");
        let dropped = q.set_scope(Some(Path::new("/new")));
        assert_eq!(dropped.len(), 50);
        assert!(q.is_empty());
        assert_eq!(q.set_scope(None).len(), 0);
    }

    #[test]
    fn queue_is_bounded_and_drops_the_oldest_requests() {
        let mut q = ThumbQueue::default();
        q.begin_frame();
        let mut dropped = Vec::new();
        for i in 0..(THUMB_QUEUE_CAP + 10) {
            dropped.extend(q.request(k(&format!("i{i}"))));
        }
        assert_eq!(q.len(), THUMB_QUEUE_CAP);
        assert_eq!(dropped.len(), 10);
        assert_eq!(dropped[0], k("i0"));
        assert_eq!(q.pop(), Some(k(&format!("i{}", THUMB_QUEUE_CAP + 9))));
    }

    #[test]
    fn asset_icons_decode_only_what_is_still_on_screen() {
        let dir = std::env::temp_dir().join(format!("nfua-fd-thumbq-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([200, 30, 30, 255]));
        let mut paths = Vec::new();
        for i in 0..40 {
            let p = dir.join(format!("img{i:02}.png"));
            img.save(&p).unwrap();
            paths.push(p);
        }
        let mut icons = AssetIcons::new();
        icons.set_thumb_scope(Some(&dir));
        icons.begin_thumb_frame();
        for p in &paths {
            assert!(icons.get_thumbnail(p, 48).is_none());
        }
        // Next frame shows only the last 4; switching folder right after drops the rest
        icons.begin_thumb_frame();
        for p in &paths[36..] {
            let _ = icons.get_thumbnail(p, 48);
        }
        icons.begin_thumb_frame();
        assert!(icons.queued_thumbs() <= 4, "queued {}", icons.queued_thumbs());
        // Keep drawing the visible four until they are decoded
        let t0 = std::time::Instant::now();
        loop {
            icons.poll_thumbs();
            let ready = paths[36..].iter().filter(|p| icons.get_thumbnail(p, 48).is_some()).count();
            if ready == 4 {
                break;
            }
            assert!(t0.elapsed() < std::time::Duration::from_secs(10), "visible thumbs never decoded");
            std::thread::sleep(std::time::Duration::from_millis(5));
            icons.begin_thumb_frame();
        }
        icons.set_thumb_scope(Some(Path::new("/elsewhere")));
        assert_eq!(icons.queued_thumbs(), 0);
        drop(icons);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_pref_parsing_matches_explorer_keys() {
        let p = FolderViewPref::from_json(&serde_json::json!({"sort": "date", "desc": true, "view": "large"}));
        assert_eq!(p.sort, Some((SortCol::Date, false)));
        assert_eq!(p.view, Some(ViewMode::Large));
        let p = FolderViewPref::from_json(&serde_json::json!({"sort": "size"}));
        assert_eq!(p.sort, Some((SortCol::Size, true)), "missing desc = ascending");
        assert_eq!(p.view, None);
        // Explorer-only columns / views fall back to dialog defaults
        let p = FolderViewPref::from_json(&serde_json::json!({"sort": "rating", "desc": true, "view": "tiles"}));
        assert_eq!(p, FolderViewPref::default());
        assert_eq!(FolderViewPref::from_json(&serde_json::json!("junk")), FolderViewPref::default());
        for c in [SortCol::Name, SortCol::Date, SortCol::Type, SortCol::Size] {
            assert_eq!(SortCol::from_key(c.as_key()), Some(c));
        }
        let e = FolderViewPref { sort: Some((SortCol::Date, false)), view: Some(ViewMode::Large) };
        let o = FolderViewPref { sort: Some((SortCol::Name, true)), view: None };
        assert_eq!(e.overlay(o), FolderViewPref { sort: Some((SortCol::Name, true)), view: Some(ViewMode::Large) });
        assert_eq!(
            explorer_folders_file(Path::new("/x/cfg")),
            PathBuf::from("/x/cfg/nfua/explorer/folders.json")
        );
        assert_eq!(explorer_folder_pref(Path::new("/nonexistent/folders.json"), Path::new("/tmp")), None);
    }
    use std::ffi::OsStr;

    #[test]
    fn breadcrumbs_keep_raw_non_utf8_names_in_their_paths() {
        let _guard = crate::test_locale_guard("en");
        // A folder named with invalid UTF-8 shows a lossy label, but clicking the crumb must
        // navigate to the real folder, not to a path containing U+FFFD.
        let raw = OsStr::from_bytes(b"bad\xffname");
        let dir = PathBuf::from("/srv").join(raw).join("inner");
        let drives = vec![DriveInfo {
            label: "Data".into(),
            letter: None,
            mount_point: PathBuf::from("/srv"),
            is_network: false,
            is_os: false,
            total_bytes: 0,
            avail_bytes: 0,
        }];
        let crumbs = build_breadcrumbs(&Location::Dir(dir.clone()), &drives);
        let labels: Vec<&str> = crumbs.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, ["My PC", "Data", "bad\u{fffd}name", "inner"]);
        assert_eq!(crumbs[2].1, Location::Dir(PathBuf::from("/srv").join(raw)));
        assert_eq!(crumbs[3].1, Location::Dir(dir.clone()));
        // Same without a matching drive (falls back to "/")
        let crumbs = build_breadcrumbs(&Location::Dir(dir.clone()), &[]);
        assert_eq!(crumbs.last().map(|c| &c.1), Some(&Location::Dir(dir)));
        assert!(!crumbs.is_empty());
    }

    #[test]
    fn size_formatting_and_natural_sort_survive_extremes() {
        assert_eq!(format_with_commas(0), "0");
        assert_eq!(format_with_commas(1_234_567), "1,234,567");
        assert_eq!(format_with_commas(u64::MAX), "18,446,744,073,709,551,615");
        assert_eq!(format_size_kb(0, false), "0 KB");
        assert_eq!(format_size_kb(1, false), "1 KB");
        assert!(!format_size_kb(u64::MAX, false).is_empty());
        assert_eq!(format_size_kb(5, true), "");
        assert!(format_bytes_compact(u64::MAX).ends_with(" TB"));
        use std::cmp::Ordering::*;
        assert_eq!(natural_cmp("file2", "file10"), Less);
        assert_eq!(natural_cmp("", ""), Equal);
        assert_eq!(natural_cmp("", "a"), Less);
        // 60-digit runs saturate instead of overflowing
        let big = "9".repeat(60);
        assert_eq!(natural_cmp(&big, &big), Equal);
        assert_eq!(natural_cmp(&format!("{big}0"), &big), Greater);
        assert_eq!(natural_cmp("Ünïcode", "ünïcode"), Equal);
    }

    #[test]
    fn zip_classifies_as_zip_folder_not_tar() {
        let (type_label, icon_key, gtk_icon) = classify_entry("archive.zip", false);
        assert_eq!(type_label, "Compressed (zipped) Folder");
        assert_eq!(icon_key, "zip_folder");
        assert_ne!(icon_key, "file_tar");
        assert_eq!(gtk_icon, "package-x-generic");
    }

    #[test]
    fn find_asset_png_resolves_zip_folder_in_folders_classic() {
        let tmp_root = env::temp_dir().join(format!(
            "nfua_fd_zip_icon_test_{}_{}",
            std::process::id(),
            0
        ));
        let _ = fs::remove_dir_all(&tmp_root);
        let classic = tmp_root.join("folders").join("classic");
        fs::create_dir_all(&classic).expect("create_dir_all");
        let expected = classic.join("zip_folder_48.png");
        fs::write(&expected, b"png").expect("write");

        let mut icons = AssetIcons::new();
        icons.icon_dirs = vec![tmp_root.clone()];
        let found = icons.find_asset_png("zip_folder", 48);
        assert_eq!(found, Some(expected));
        let _ = fs::remove_dir_all(&tmp_root);
    }
}
