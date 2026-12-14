//! The wizard's model: every choice of the six pages, the rules that enable "Next", the plan it
//! builds and the install progress. No X11 here, so all of it is unit tested.

use crate::plan::{
    self, validate_plan, AccountConfig, InstallPlan, MonitorMode, OobeConfig, PlanSummaryStep, RegionConfig, RootFs,
    TargetMode, KB_SWITCHES, MIN_ROOT_PART_BYTES,
};
use crate::probe::{DiskInfo, PartInfo, SystemProbe};
use crate::runner::{ProgressEvent, STAGES};
use crate::system;

/// The six steps of the rail.
pub const STEPS: [&str; 6] = ["Welcome & Look", "Region & Keyboard", "Disk & Partitions", "Your Account", "Review & Confirm", "Installing"];
pub const STEP_WELCOME: usize = 0;
pub const STEP_REGION: usize = 1;
pub const STEP_DISK: usize = 2;
pub const STEP_ACCOUNT: usize = 3;
pub const STEP_REVIEW: usize = 4;
pub const STEP_INSTALL: usize = 5;

/// Scales on the first page.
pub const SCALE_PILLS: [f64; 4] = [1.0, 1.25, 1.5, 2.0];

/// Time zones offered as one-click picks.
pub const TZ_QUICK: &[(&str, &str)] = &[
    ("Europe/Kyiv", "Kyiv"),
    ("America/New_York", "New York"),
    ("Europe/London", "London"),
    ("Europe/Berlin", "Berlin"),
    ("Etc/UTC", "UTC"),
];

/// Keyboard quick presets: (label, main layout, second layout).
pub const KB_PRESETS: &[(&str, &str, Option<&str>)] = &[
    ("English (US) only", "us", None),
    ("English (US) + Ukrainian", "us", Some("ua")),
];

/// The two languages first in the list and as quick picks.
pub const LANG_QUICK: &[&str] = &["en_US.UTF-8", "uk_UA.UTF-8"];

/// Flagship quick-pick language codes on Step 1 (canonical BCP-47 tags from `nfua_common_rs::i18n`).
pub const LANG_FLAGSHIP_CODES: &[&str] = &["en", "uk", "de", "fr", "es", "pl", "ja"];

/// Number of visible rows in the Step 1 scrollable 50-language list.
pub const LANG_LIST_VISIBLE_ROWS: usize = 4;

/// System requirements (README 6): disk and RAM as the kernel counts it.
pub const REQ_DISK_GB: f64 = 18.0;
pub const REQ_RAM_GIB: f64 = 2.8;

/// Character range `[lo, hi)` of the word (or whitespace / punctuation run) containing `char_idx`.
pub fn word_bounds_at(s: &str, char_idx: usize) -> (usize, usize) {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    if n == 0 {
        return (0, 0);
    }
    let idx = char_idx.min(n - 1);
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let target_word = is_word(chars[idx]);
    let target_ws = chars[idx].is_whitespace();
    let same_class = |c: char| {
        if target_word {
            is_word(c)
        } else if target_ws {
            c.is_whitespace()
        } else {
            !is_word(c) && !c.is_whitespace()
        }
    };
    let mut lo = idx;
    while lo > 0 && same_class(chars[lo - 1]) {
        lo -= 1;
    }
    let mut hi = idx + 1;
    while hi < n && same_class(chars[hi]) {
        hi += 1;
    }
    (lo, hi)
}

/// A one-line text input with caret and selection support.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TextField {
    pub text: String,
    /// Caret position in characters.
    pub cursor: usize,
    /// Selection anchor in characters when a selection or mouse drag is active.
    pub sel_anchor: Option<usize>,
    /// True when the entire non-empty text is selected (kept in sync with `sel_anchor`).
    pub all: bool,
}

impl TextField {
    pub fn with(t: &str) -> Self {
        TextField { text: t.into(), cursor: t.chars().count(), sel_anchor: None, all: false }
    }

    pub fn set(&mut self, t: &str) {
        self.text = t.into();
        self.cursor = t.chars().count();
        self.sel_anchor = None;
        self.all = false;
    }

    fn byte(&self, ci: usize) -> usize {
        self.text.char_indices().nth(ci).map_or(self.text.len(), |(b, _)| b)
    }

    pub fn len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Active selection range `(lo, hi)` in characters, if non-empty.
    pub fn sel_range(&self) -> Option<(usize, usize)> {
        let n = self.len();
        let cur = self.cursor.min(n);
        if let Some(a) = self.sel_anchor {
            let a = a.min(n);
            if a != cur {
                return Some((a.min(cur), a.max(cur)));
            }
        }
        if self.all && n > 0 {
            return Some((0, n));
        }
        None
    }

    fn sync_all(&mut self) {
        let n = self.len();
        self.cursor = self.cursor.min(n);
        if let Some(a) = self.sel_anchor {
            self.sel_anchor = Some(a.min(n));
        }
        self.all = n > 0 && self.sel_range() == Some((0, n));
    }

    /// Currently selected slice, if any.
    pub fn selected_text(&self) -> Option<&str> {
        let (lo, hi) = self.sel_range()?;
        let lo_b = self.byte(lo);
        let hi_b = self.byte(hi);
        Some(&self.text[lo_b..hi_b])
    }

    /// Clear any active selection without moving the caret.
    pub fn clear_selection(&mut self) {
        self.sel_anchor = None;
        self.all = false;
    }

    /// Delete the active selection and place the caret at its start. Returns `true` if deleted.
    pub fn delete_selection(&mut self) -> bool {
        let Some((lo, hi)) = self.sel_range() else {
            return false;
        };
        let lo_b = self.byte(lo);
        let hi_b = self.byte(hi);
        self.text.replace_range(lo_b..hi_b, "");
        self.cursor = lo;
        self.sel_anchor = None;
        self.all = false;
        true
    }

    pub fn insert(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        self.delete_selection();
        if self.len() >= 128 {
            return;
        }
        let cur = self.cursor.min(self.len());
        let b = self.byte(cur);
        self.text.insert(b, ch);
        self.cursor = cur + 1;
        self.clear_selection();
    }

    /// Insert a single-line string (replaces selection, drops control chars, obeys 128-char cap).
    pub fn insert_str(&mut self, s: &str) {
        let filtered: String = s.chars().filter(|c| !c.is_control()).collect();
        if filtered.is_empty() && !s.is_empty() {
            return;
        }
        self.delete_selection();
        let mut cur = self.cursor.min(self.len());
        for ch in filtered.chars() {
            if self.len() >= 128 {
                break;
            }
            let b = self.byte(cur);
            self.text.insert(b, ch);
            cur += 1;
        }
        self.cursor = cur;
        self.clear_selection();
    }

    pub fn backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
        let cur = self.cursor.min(self.len());
        if cur > 0 {
            let b = self.byte(cur - 1);
            self.text.remove(b);
            self.cursor = cur - 1;
            self.clear_selection();
        }
    }

    pub fn delete(&mut self) {
        if self.delete_selection() {
            return;
        }
        let n = self.len();
        let cur = self.cursor.min(n);
        if cur < n {
            let b = self.byte(cur);
            self.text.remove(b);
            self.cursor = cur;
            self.clear_selection();
        }
    }

    /// Move the caret to `pos` (in characters), optionally extending the selection.
    pub fn move_cursor(&mut self, pos: usize, extend_sel: bool) {
        let n = self.len();
        let cur = self.cursor.min(n);
        let next = pos.min(n);
        if extend_sel {
            if self.sel_anchor.is_none() {
                let anchor = if self.all && n > 0 {
                    if next == 0 { n } else { 0 }
                } else {
                    cur
                };
                self.sel_anchor = Some(anchor);
            }
            self.cursor = next;
            if self.sel_anchor == Some(self.cursor) {
                self.sel_anchor = None;
            }
            self.sync_all();
        } else {
            self.cursor = next;
            self.clear_selection();
        }
    }

    pub fn move_left(&mut self, extend_sel: bool) {
        let cur = self.cursor.min(self.len());
        if extend_sel {
            self.move_cursor(cur.saturating_sub(1), true);
        } else if let Some((lo, _)) = self.sel_range() {
            self.move_cursor(lo, false);
        } else {
            self.move_cursor(cur.saturating_sub(1), false);
        }
    }

    pub fn move_right(&mut self, extend_sel: bool) {
        let n = self.len();
        let cur = self.cursor.min(n);
        if extend_sel {
            self.move_cursor((cur + 1).min(n), true);
        } else if let Some((_, hi)) = self.sel_range() {
            self.move_cursor(hi, false);
        } else {
            self.move_cursor((cur + 1).min(n), false);
        }
    }

    pub fn move_home(&mut self, extend_sel: bool) {
        self.move_cursor(0, extend_sel);
    }

    pub fn move_end(&mut self, extend_sel: bool) {
        self.move_cursor(self.len(), extend_sel);
    }

    /// Jump one word left (`dir < 0`) or right (`dir > 0`), optionally extending the selection.
    pub fn move_word(&mut self, dir: i32, extend_sel: bool) {
        let chars: Vec<char> = self.text.chars().collect();
        let n = chars.len();
        let mut target = self.cursor.min(n);
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        if dir < 0 {
            while target > 0 && chars[target - 1].is_whitespace() {
                target -= 1;
            }
            if target > 0 {
                let start_word = is_word(chars[target - 1]);
                while target > 0 && !chars[target - 1].is_whitespace() && is_word(chars[target - 1]) == start_word {
                    target -= 1;
                }
            }
        } else if dir > 0 {
            while target < n && chars[target].is_whitespace() {
                target += 1;
            }
            if target < n {
                let start_word = is_word(chars[target]);
                while target < n && !chars[target].is_whitespace() && is_word(chars[target]) == start_word {
                    target += 1;
                }
            }
        }
        self.move_cursor(target, extend_sel);
    }

    pub fn left(&mut self) {
        self.move_left(false);
    }

    pub fn right(&mut self) {
        self.move_right(false);
    }

    pub fn home(&mut self) {
        self.move_home(false);
    }

    pub fn end(&mut self) {
        self.move_end(false);
    }

    pub fn select_all(&mut self) {
        let n = self.len();
        self.cursor = n;
        self.sel_anchor = (n > 0).then_some(0);
        self.all = n > 0;
    }

    /// Select the word (or whitespace/punctuation run) containing character index `idx`.
    pub fn select_word_at(&mut self, idx: usize) {
        let (lo, hi) = word_bounds_at(&self.text, idx);
        self.sel_anchor = (lo != hi).then_some(lo);
        self.cursor = hi;
        self.sync_all();
    }

    /// Begin a mouse click/drag at character index `idx`.
    pub fn start_drag(&mut self, idx: usize, extend_sel: bool) {
        let n = self.len();
        let idx = idx.min(n);
        if extend_sel {
            let cur = self.cursor.min(n);
            if self.sel_anchor.is_none() {
                self.sel_anchor = Some(cur);
            }
            self.cursor = idx;
            self.sync_all();
        } else {
            self.cursor = idx;
            self.sel_anchor = Some(idx);
            self.all = false;
        }
    }

    /// Extend an active mouse drag to character index `idx`. Returns `true` if caret moved.
    pub fn drag_to(&mut self, idx: usize) -> bool {
        let idx = idx.min(self.len());
        if idx != self.cursor {
            self.cursor = idx;
            self.sync_all();
            true
        } else {
            false
        }
    }

    /// Finish a mouse drag, collapsing a zero-width anchor.
    pub fn end_drag(&mut self) {
        if self.sel_anchor == Some(self.cursor) {
            self.sel_anchor = None;
        }
        self.sync_all();
    }

    /// Insert clipboard text (single-line: drops control characters, obeys 128-char cap).
    pub fn paste(&mut self, s: &str) {
        self.insert_str(s);
    }

    /// Delete the word before the caret (`Ctrl+Backspace`), or active selection first.
    pub fn backspace_word(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let end = self.cursor.min(self.len());
        self.move_word(-1, false);
        let start = self.cursor;
        let start_b = self.byte(start);
        let end_b = self.byte(end);
        self.text.replace_range(start_b..end_b, "");
        self.cursor = start;
        self.clear_selection();
    }

    /// Delete the word after the caret (`Ctrl+Delete`), or active selection first.
    pub fn delete_word(&mut self) {
        if self.delete_selection() {
            return;
        }
        let n = self.len();
        let start = self.cursor.min(n);
        if start >= n {
            return;
        }
        self.move_word(1, false);
        let end = self.cursor;
        let start_b = self.byte(start);
        let end_b = self.byte(end);
        self.text.replace_range(start_b..end_b, "");
        self.cursor = start;
        self.clear_selection();
    }

    /// The text before the caret (for placing it).
    pub fn before_cursor(&self) -> &str {
        &self.text[..self.byte(self.cursor)]
    }

    /// Slice `[lo..hi)` by character indices (clamped safely).
    pub fn slice_chars(&self, lo: usize, hi: usize) -> &str {
        let n = self.len();
        let lo = lo.min(n);
        let hi = hi.min(n).max(lo);
        &self.text[self.byte(lo)..self.byte(hi)]
    }
}

/// Text inputs of the wizard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    LangFilter,
    TzFilter,
    TestTyping,
    LuksPassphrase,
    LuksConfirm,
    FullName,
    Username,
    Hostname,
    Password,
    Confirm,
}

impl Field {
    /// True for password and LUKS2 passphrase fields, which must never copy or cut plaintext to
    /// the system clipboard.
    pub fn is_secret(self) -> bool {
        matches!(self, Field::Password | Field::Confirm | Field::LuksPassphrase | Field::LuksConfirm)
    }
}

/// Tab order of the Region & Keyboard fields on Step 2.
pub const REGION_FIELDS: [Field; 2] = [Field::TzFilter, Field::TestTyping];

/// Tab order of the LUKS2 fields on the Disk page.
pub const DISK_LUKS_FIELDS: [Field; 2] = [Field::LuksPassphrase, Field::LuksConfirm];

/// Tab order of the account page.
pub const ACCOUNT_FIELDS: [Field; 5] = [Field::FullName, Field::Username, Field::Hostname, Field::Password, Field::Confirm];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskMode {
    Erase,
    Shrink,
    Replace,
    Manual,
}

/// Lists that open over the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropdown {
    Language,
    KbMain,
    KbExtra,
    ShrinkPart,
    ShrinkEfi,
    ManualRoot,
    ManualEfi,
    ManualHome,
    ReplaceEfi,
}

/// The manual page's three format toggles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualSlot {
    Root,
    Efi,
    Home,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    NotStarted,
    Running,
    Failed { stage: String, error: String },
    Done,
}

/// What the installing page shows.
#[derive(Debug, Clone)]
pub struct InstallView {
    pub phase: Phase,
    pub percent: f32,
    pub stage_idx: usize,
    pub stage: String,
    pub detail: String,
    pub speed_mbs: Option<f32>,
    pub eta_secs: Option<u32>,
    pub log: Vec<String>,
    pub show_log: bool,
    pub log_scroll: usize,
    /// Shown on the installing page when the user tries to close the window mid-install.
    pub close_blocked_notice: bool,
    /// Visual feedback after clicking "Copy log" on Failed / Done log views.
    pub log_copied: bool,
}

impl Default for InstallView {
    fn default() -> Self {
        InstallView {
            phase: Phase::NotStarted,
            percent: 0.0,
            stage_idx: 0,
            stage: STAGES[0].0.into(),
            detail: String::new(),
            speed_mbs: None,
            eta_secs: None,
            log: Vec::new(),
            show_log: false,
            log_scroll: 0,
            close_blocked_notice: false,
            log_copied: false,
        }
    }
}

/// Everything the wizard knows and has been told.
#[derive(Debug, Clone)]
pub struct Wizard {
    pub probe: SystemProbe,
    pub dry_run: bool,
    pub step: usize,
    /// Furthest step reached (the rail lets the user jump back to any of them).
    pub reached: usize,
    // page 1
    pub locale: String,
    pub locale_code: String,
    pub install_lang_extras: bool,
    pub lang_filter: TextField,
    pub lang_scroll: usize,
    pub scale: f64,
    pub recommended_scale: f64,
    pub light: bool,
    pub modern: bool,
    pub apply_live_display: bool,
    pub monitors: Vec<MonitorMode>,
    // page 2
    pub timezone: String,
    pub tz_filter: TextField,
    pub tz_scroll: usize,
    pub kb_main: String,
    pub kb_extra: Option<String>,
    pub kb_switch: String,
    /// The user changed time zone / keyboard by hand: a new language no longer overrides them.
    pub region_touched: bool,
    pub test_typing: TextField,
    // page 3
    pub disk: Option<String>,
    /// First visible disk index when `disks.len() >= 4`, clamped `0..=disks.len().saturating_sub(3)`.
    pub disk_scroll: usize,
    pub mode: DiskMode,
    pub root_fs: RootFs,
    pub shrink_part: Option<String>,
    pub shrink_nfua_bytes: u64,
    pub shrink_efi: Option<String>,
    pub replace_part: Option<String>,
    /// First visible Replace candidate index when `replace_candidates().len() > 4`.
    pub replace_scroll: usize,
    pub efi_part: Option<String>,
    pub manual_root: Option<String>,
    pub manual_format_root: bool,
    pub manual_efi: Option<String>,
    pub manual_format_efi: bool,
    pub manual_home: Option<String>,
    pub manual_format_home: bool,
    pub encrypt_luks2: bool,
    pub luks_passphrase: TextField,
    pub luks_confirm: TextField,
    pub show_luks_passphrase: bool,
    /// `true` while background `probe_enrich_slow` is in flight; cleared when matching enrichment
    /// arrives or finishes.
    pub probe_enriching: bool,
    /// A short note under the disk page's title (partition editor opened, disks refreshed).
    pub disk_status: Option<String>,
    // page 4
    pub full_name: TextField,
    pub username: TextField,
    pub hostname: TextField,
    pub password: TextField,
    pub confirm: TextField,
    pub username_edited: bool,
    pub hostname_edited: bool,
    pub show_password: bool,
    pub autologin: bool,
    // page 5
    pub confirm_erase: bool,
    pub review_scroll: usize,
    // page 6
    pub install: InstallView,
    // UI
    pub focus: Option<Field>,
    pub dropdown: Option<Dropdown>,
    pub dd_scroll: usize,
    /// Two-click confirmation state for "Cancel" on Steps 2–5.
    pub confirm_cancel: bool,
    /// Two-click confirmation state for "Restart now" on the Done page.
    pub confirm_restart: bool,
    /// Live Caps Lock modifier state (updated from X11 events) for password/LUKS warnings.
    pub caps_lock: bool,
    all_zones: Vec<String>,
}

/// Full time zone list: the curated one plus the system's `zone1970.tab`, never a zone of an
/// excluded country, sorted.
pub fn load_timezones(zone_tab: Option<&str>) -> Vec<String> {
    let mut v: Vec<String> = system::TIMEZONES.iter().map(|s| s.to_string()).collect();
    if let Some(t) = zone_tab {
        for l in t.lines().filter(|l| !l.starts_with('#')) {
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() < 3 || f[0].split(',').any(|c| c == "RU") {
                continue;
            }
            if system::timezone_well_formed(f[2]) {
                v.push(f[2].to_string());
            }
        }
    }
    v.retain(|z| system::timezone_well_formed(z) && z != "Europe/Simferopol");
    v.sort();
    v.dedup();
    v
}

/// `America/Argentina/Buenos_Aires` -> (`Buenos Aires`, `America / Argentina`).
pub fn tz_parts(tz: &str) -> (String, String) {
    match tz.rsplit_once('/') {
        Some((region, city)) => (city.replace('_', " "), region.replace('/', " / ")),
        None => (tz.replace('_', " "), String::new()),
    }
}

/// The name of a keyboard layout code.
pub fn kb_name(code: &str) -> String {
    system::KEYBOARDS.iter().find(|k| k.code == code).map_or_else(|| code.to_string(), |k| k.name.to_string())
}

/// The label of a switch choice.
pub fn switch_label(v: &str) -> &'static str {
    KB_SWITCHES.iter().find(|s| s.0 == v).map_or("Custom", |s| s.1)
}

/// `1.0` -> `100 %`.
pub fn pct(s: f64) -> String {
    format!("{:.0} %", s * 100.0)
}

/// A size as people read it (`1 TB`, `512 GB`, `272 MB`), in decimal units like disk labels.
pub fn human_size(b: u64) -> String {
    let b = b as f64;
    if b >= 1e12 {
        format!("{:.1} TB", b / 1e12).replace(".0 ", " ")
    } else if b >= 1e9 {
        format!("{:.0} GB", b / 1e9)
    } else {
        format!("{:.0} MB", b / 1e6)
    }
}

/// `nvme` -> `NVMe`.
pub fn transport_label(d: &DiskInfo) -> &'static str {
    match d.transport.as_str() {
        "nvme" => "NVMe",
        "sata" | "ata" => "SATA",
        "usb" => "USB",
        "mmc" => "SD / eMMC",
        "virtio" | "" if d.path.starts_with("/dev/vd") => "Virtual",
        "scsi" => "SCSI",
        _ if d.path.contains("nvme") => "NVMe",
        _ => "Disk",
    }
}

/// What a partition holds, for badges and the bar: `efi`, `linux`, `other`.
pub fn part_kind(p: &PartInfo) -> &'static str {
    if p.is_esp {
        "efi"
    } else if matches!(p.fstype.as_str(), "ext4" | "ext3" | "ext2" | "btrfs" | "xfs" | "f2fs" | "swap") {
        "linux"
    } else {
        "other"
    }
}

const GENERIC_OS_HINTS: &[&str] = &[
    "EFI system",
    "Reserved (other system)",
    "Recovery",
    "BIOS boot",
    "NTFS data / other system",
    "exFAT data",
    "FAT data",
    "Linux file system",
    "Linux swap",
    "Encrypted (LUKS)",
    "LVM volume",
    "Live medium",
];

/// Returns a specific detected OS name on `p` (e.g. from `os-prober`), ignoring generic filesystem descriptions.
pub fn detected_os_hint(p: &PartInfo) -> Option<&str> {
    let h = p.os_hint.as_deref()?.trim();
    if h.is_empty() || h.eq_ignore_ascii_case(&p.fstype) || GENERIC_OS_HINTS.contains(&h) {
        None
    } else {
        Some(h)
    }
}

/// Short badges for what a disk holds: detected OS names first, falling back to `NTFS`, `Linux`, `EFI`, `Live`.
pub fn disk_badges(d: &DiskInfo) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        if !out.iter().any(|x| x == s) {
            out.push(s.to_string());
        }
    };
    for p in &d.partitions {
        if let Some(os) = detected_os_hint(p) {
            push(os);
            continue;
        }
        let hint = p.os_hint.as_deref().unwrap_or("");
        if p.fstype == "ntfs" || p.fstype == "ntfs3" {
            push("NTFS");
        } else if hint.to_ascii_lowercase().contains("linux") || matches!(p.fstype.as_str(), "ext4" | "btrfs" | "xfs") {
            push("Linux");
        } else if p.is_esp {
            push("EFI");
        } else if p.fstype == "iso9660" {
            push("Live");
        }
    }
    out
}

impl Wizard {
    pub fn new(probe: SystemProbe, dry_run: bool, monitors: Vec<MonitorMode>, detected_scale: f64) -> Self {
        let recommended = monitors
            .iter()
            .find(|m| m.primary)
            .or(monitors.first())
            .map(|m| crate::ui::display::recommended_scale(m.w, m.h, m.mm_w, m.mm_h))
            .or_else(|| probe.screen_res.map(|(w, h)| crate::ui::display::recommended_scale(w, h, 0, 0)))
            .unwrap_or(1.0);
        let scale = if (detected_scale - 1.0).abs() > 0.01 { nearest_pill(detected_scale) } else { nearest_pill(recommended) };
        let r = system::default_region();
        let zones = load_timezones(std::fs::read_to_string("/usr/share/zoneinfo/zone1970.tab").ok().as_deref());
        let mut w = Wizard {
            probe,
            dry_run,
            step: 0,
            reached: 0,
            locale: r.locale.clone(),
            locale_code: nfua_common_rs::i18n::DEFAULT_LOCALE.into(),
            install_lang_extras: false,
            lang_filter: TextField::default(),
            lang_scroll: 0,
            scale,
            recommended_scale: nearest_pill(recommended),
            light: false,
            modern: false,
            apply_live_display: !monitors.is_empty(),
            monitors,
            timezone: r.timezone.clone(),
            tz_filter: TextField::default(),
            tz_scroll: 0,
            kb_main: r.kb_layout.clone(),
            kb_extra: r.kb_extra.clone(),
            kb_switch: r.kb_switch.clone(),
            region_touched: false,
            test_typing: TextField::default(),
            disk: None,
            disk_scroll: 0,
            mode: DiskMode::Erase,
            root_fs: RootFs::Btrfs,
            shrink_part: None,
            shrink_nfua_bytes: crate::shrink::MIN_NFUA_BYTES,
            shrink_efi: None,
            replace_part: None,
            replace_scroll: 0,
            efi_part: None,
            manual_root: None,
            manual_format_root: true,
            manual_efi: None,
            manual_format_efi: false,
            manual_home: None,
            manual_format_home: false,
            encrypt_luks2: false,
            luks_passphrase: TextField::default(),
            luks_confirm: TextField::default(),
            show_luks_passphrase: false,
            probe_enriching: false,
            disk_status: None,
            full_name: TextField::default(),
            username: TextField::default(),
            hostname: TextField::default(),
            password: TextField::default(),
            confirm: TextField::default(),
            username_edited: false,
            hostname_edited: false,
            show_password: false,
            autologin: false,
            confirm_erase: false,
            review_scroll: 0,
            install: InstallView::default(),
            focus: None,
            dropdown: None,
            dd_scroll: 0,
            confirm_cancel: false,
            confirm_restart: false,
            caps_lock: false,
            all_zones: zones,
        };
        let first = w.selectable_disks().first().map(|d| d.path.clone());
        if let Some(d) = first {
            w.select_disk(&d);
        }
        w
    }

    // ------------------------------------------------------------------ page 1

    /// Translate a UI chrome key for the currently selected installer language.
    pub fn tr(&self, key: nfua_common_rs::i18n::MsgKey) -> &'static str {
        nfua_common_rs::i18n::t_for(&self.locale_code, key)
    }

    /// Translate an English phrase for the currently selected installer language.
    pub fn tr_s(&self, key: &'static str) -> &'static str {
        nfua_common_rs::i18n::tr_locale(&self.locale_code, key)
    }

    /// Full 111-language catalog from `nfua_common_rs::i18n` (strictly zero Russian).
    pub fn i18n_languages() -> &'static [nfua_common_rs::i18n::LocaleMeta] {
        nfua_common_rs::i18n::LOCALES
    }

    /// Metadata of the currently selected UI language.
    pub fn active_locale_meta(&self) -> &'static nfua_common_rs::i18n::LocaleMeta {
        nfua_common_rs::i18n::resolve_locale(&self.locale_code)
    }

    /// Filtered 111-language list matching `self.lang_filter` against native name, English name,
    /// BCP-47 code, POSIX locale, or `"rtl"` (for right-to-left scripts).
    pub fn languages_filtered(&self) -> Vec<&'static nfua_common_rs::i18n::LocaleMeta> {
        let q = self.lang_filter.text.trim().to_lowercase();
        Self::i18n_languages()
            .iter()
            .filter(|m| {
                q.is_empty()
                    || m.native_name.to_lowercase().contains(&q)
                    || m.english_name.to_lowercase().contains(&q)
                    || m.code.to_lowercase().contains(&q)
                    || m.posix_locale.to_lowercase().contains(&q)
                    || (m.rtl && "rtl".contains(&q))
            })
            .collect()
    }

    /// Keep the selected language inside the visible Step 1 list window.
    pub fn scroll_lang_to_selection(&mut self) {
        let list = self.languages_filtered();
        if let Some(i) = list.iter().position(|m| m.code == self.locale_code) {
            if i < self.lang_scroll {
                self.lang_scroll = i;
            } else if i >= self.lang_scroll + LANG_LIST_VISIBLE_ROWS {
                self.lang_scroll = i.saturating_sub(LANG_LIST_VISIBLE_ROWS - 1);
            }
        }
    }

    /// Select an installer language by BCP-47 tag (`"uk"`, `"de"`, `"ja"`, `"zh-Hant"`, ...) or
    /// POSIX locale (`"uk_UA.UTF-8"`). Blocked (`ru*`) and unknown tags are ignored.
    pub fn set_locale(&mut self, code: &str) {
        let Some(meta) = nfua_common_rs::i18n::try_resolve_locale(code) else {
            return;
        };
        let raw_posix = if system::is_known_locale(code) { code } else { meta.posix_locale };
        let target_posix = system::glibc_posix_locale(raw_posix);
        if !system::locale_allowed(target_posix) {
            return;
        }
        let prev_code = self.locale_code.clone();
        self.locale_code = meta.code.to_string();
        self.locale = target_posix.to_string();
        if meta.code != prev_code {
            self.install_lang_extras =
                crate::system::language_extra_pack(meta.code).is_some() && self.probe.online;
        }
        if !self.region_touched {
            if let Some(r) = system::region_for_locale(target_posix).or_else(|| system::region_for_locale(meta.code)) {
                self.timezone = r.timezone;
                self.kb_main = r.kb_layout;
                self.kb_extra = r.kb_extra;
                self.scroll_tz_to_selection();
            }
        }
        self.scroll_lang_to_selection();
    }

    /// Commit Enter in `LangFilter`: keep current selection if still in the filtered list;
    /// otherwise pick the first match. Returns `true` if the locale changed.
    pub fn commit_lang_filter(&mut self) -> bool {
        let langs = self.languages_filtered();
        if langs.iter().any(|m| m.code == self.locale_code) {
            self.scroll_lang_to_selection();
            return false;
        }
        if let Some(code) = langs.first().map(|m| m.code) {
            self.set_locale(code);
            return true;
        }
        false
    }

    /// Commit Enter in `TzFilter`: keep current selection if still in the filtered list;
    /// otherwise pick the first match. Returns `true` if the timezone changed.
    pub fn commit_tz_filter(&mut self) -> bool {
        let zones = self.zones_filtered();
        if zones.iter().any(|z| *z == self.timezone) {
            self.scroll_tz_to_selection();
            return false;
        }
        if let Some(z) = zones.first().map(|z| z.to_string()) {
            self.set_timezone(&z);
            self.scroll_tz_to_selection();
            return true;
        }
        false
    }

    /// Toggle downloading optional CJK / complex-script IME & fonts extras on Step 1.
    /// Disabled when offline (`!self.probe.online`).
    pub fn toggle_lang_extras(&mut self) {
        if self.probe.online && crate::system::language_extra_pack(&self.locale_code).is_some() {
            self.install_lang_extras = !self.install_lang_extras;
            self.confirm_erase = false;
        }
    }

    pub fn locale_label(code: &str) -> String {
        if let Some(l) = system::LOCALES.iter().find(|l| l.code == code) {
            return lang_display(l).0;
        }
        if let Some(m) = nfua_common_rs::i18n::try_resolve_locale(code) {
            return m.native_name.to_string();
        }
        code.to_string()
    }

    /// The language list: English (US), Ukrainian, then the rest alphabetically by English name.
    pub fn languages() -> Vec<&'static system::LocaleChoice> {
        let mut v: Vec<&system::LocaleChoice> = system::LOCALES.iter().collect();
        v.sort_by_key(|l| (LANG_QUICK.iter().position(|q| *q == l.code).unwrap_or(9), l.english));
        v
    }

    pub fn primary_monitor(&self) -> Option<&MonitorMode> {
        self.monitors.iter().find(|m| m.primary).or(self.monitors.first())
    }

    /// Hardware checks of the welcome page: (label, ok).
    pub fn hardware_chips(&self) -> Vec<(String, bool)> {
        let p = &self.probe;
        let mut v = vec![(if p.uefi { "UEFI".to_string() } else { "BIOS (legacy)".to_string() }, true)];
        if p.ram_gb > 0.0 {
            let ok = p.ram_gb >= REQ_RAM_GIB;
            v.push((if ok { format!("{:.0} GB RAM", p.ram_gb) } else { format!("{:.1} GB RAM — {REQ_RAM_GIB} GB needed", p.ram_gb) }, ok));
        }
        if !p.gpu_vendor.is_empty() && p.gpu_vendor != "unknown" {
            let g = match p.gpu_vendor.as_str() {
                "amd" => "AMD".to_string(),
                "nvidia" => "NVIDIA".to_string(),
                "intel" => "Intel".to_string(),
                "virtio" | "qxl" | "vmware" | "virtualbox" => "Virtual".to_string(),
                other => {
                    let mut c = other.chars();
                    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
                }
            };
            v.push((format!("{g} graphics"), true));
        }
        if let Some(m) = self.primary_monitor() {
            v.push((crate::ui::display::describe(m), true));
        } else if let Some((w, h)) = p.screen_res {
            v.push((format!("{w} × {h}"), true));
        }
        let big = self.probe.target_disks().any(|d| d.size_bytes as f64 >= REQ_DISK_GB * 1e9);
        if !big {
            v.push((format!("No disk of {REQ_DISK_GB:.0} GB or more"), false));
        }
        v
    }

    // ------------------------------------------------------------------ page 2

    pub fn zones_filtered(&self) -> Vec<&str> {
        let f = self.tz_filter.text.trim().to_lowercase().replace(' ', "_");
        self.all_zones.iter().map(String::as_str).filter(|z| f.is_empty() || z.to_lowercase().contains(&f)).collect()
    }

    pub fn set_timezone(&mut self, tz: &str) {
        self.timezone = tz.into();
        self.region_touched = true;
    }

    /// Put the chosen zone into view in the list.
    pub fn scroll_tz_to_selection(&mut self) {
        let list = self.zones_filtered();
        if let Some(i) = list.iter().position(|z| *z == self.timezone) {
            self.tz_scroll = i.saturating_sub(3);
        }
    }

    pub fn set_kb_preset(&mut self, i: usize) {
        if let Some((_, main, extra)) = KB_PRESETS.get(i) {
            self.kb_main = main.to_string();
            self.kb_extra = extra.map(String::from);
            self.region_touched = true;
        }
    }

    pub fn kb_preset_active(&self) -> Option<usize> {
        KB_PRESETS.iter().position(|(_, m, x)| *m == self.kb_main && x.map(String::from) == self.kb_extra)
    }

    pub fn set_kb_main(&mut self, code: &str) {
        self.kb_main = code.into();
        if self.kb_extra.as_deref() == Some(code) {
            self.kb_extra = None;
        }
        self.region_touched = true;
    }

    pub fn set_kb_extra(&mut self, code: Option<&str>) {
        self.kb_extra = code.filter(|c| *c != self.kb_main).map(String::from);
        self.region_touched = true;
    }

    pub fn region(&self) -> RegionConfig {
        RegionConfig {
            locale: self.locale.clone(),
            timezone: self.timezone.clone(),
            kb_layout: self.kb_main.clone(),
            kb_extra: self.kb_extra.clone(),
            kb_switch: self.kb_switch.clone(),
        }
    }

    // ------------------------------------------------------------------ page 3

    /// Disks shown (every disk; locked ones dimmed).
    pub fn disks(&self) -> Vec<&DiskInfo> {
        self.probe.disks.iter().collect()
    }

    pub fn disk_locked(&self, d: &DiskInfo) -> Option<&'static str> {
        if d.is_live_media || self.probe.live_disk.as_deref() == Some(d.path.as_str()) {
            Some("Live USB")
        } else if d.is_active_root || self.probe.active_root_disk.as_deref() == Some(d.path.as_str()) {
            Some("In use")
        } else if d.size_bytes < plan::MIN_DISK_BYTES {
            Some("Too small")
        } else {
            None
        }
    }

    pub fn selectable_disks(&self) -> Vec<&DiskInfo> {
        self.probe.disks.iter().filter(|d| self.disk_locked(d).is_none()).collect()
    }

    pub fn selected_disk(&self) -> Option<&DiskInfo> {
        self.disk.as_deref().and_then(|p| self.probe.disk(p))
    }

    /// True when any non-selected, non-live disk appears to contain another OS
    /// (either a detected `os_hint` or an NTFS / Linux partition).
    pub fn other_disk_has_os(&self) -> bool {
        let sel = self.disk.as_deref();
        self.probe.disks.iter().any(|d| {
            sel != Some(d.path.as_str())
                && !d.is_live_media
                && self.probe.live_disk.as_deref() != Some(d.path.as_str())
                && d.partitions.iter().any(|p| {
                    detected_os_hint(p).is_some()
                        || matches!(p.fstype.as_str(), "ntfs" | "ntfs3" | "ext4" | "btrfs" | "xfs")
                })
        })
    }

    /// Move the Shrink split handle left (`delta_handle_right_gib < 0`, giving NFUA OS more space)
    /// or right (`delta_handle_right_gib > 0`, giving the existing OS more space) by whole GiB steps.
    pub fn step_shrink(&mut self, delta_handle_right_gib: i64) -> bool {
        let Some(b) = self.selected_shrink_bounds() else { return false };
        let cur = b.clamp_nfua(self.shrink_nfua_bytes) as i128;
        let delta_nfua = -(delta_handle_right_gib as i128) * (crate::plan::GIB as i128);
        let next = b.clamp_nfua((cur + delta_nfua).max(0) as u64);
        if next != self.shrink_nfua_bytes {
            self.shrink_nfua_bytes = next;
            self.confirm_erase = false;
            true
        } else {
            false
        }
    }

    /// Partitions of the selected disk eligible for non-destructive dual-boot shrinking.
    pub fn shrink_candidates(&self) -> Vec<&PartInfo> {
        self.selected_disk()
            .map(|d| d.partitions.iter().filter(|p| crate::shrink::is_shrink_eligible(p)).collect())
            .unwrap_or_default()
    }

    pub fn selected_shrink_bounds(&self) -> Option<crate::shrink::ShrinkBounds> {
        let path = self.shrink_part.as_deref()?;
        let (_, p) = self.probe.partition(path)?;
        crate::shrink::shrink_bounds(p).ok()
    }

    pub fn selected_shrink_plan(&self) -> Option<crate::shrink::ShrinkPlan> {
        let path = self.shrink_part.as_deref()?;
        let (_, p) = self.probe.partition(path)?;
        crate::shrink::shrink_plan(p, self.shrink_nfua_bytes).ok()
    }

    pub fn select_shrink(&mut self, path: String) {
        self.shrink_part = Some(path);
        if let Some(b) = self.selected_shrink_bounds() {
            self.shrink_nfua_bytes = b.preset_nfua(crate::shrink::ShrinkPreset::Balanced);
        }
        self.shrink_efi = self.esp_for(self.shrink_part.as_deref());
        self.confirm_erase = false;
    }

    pub fn set_shrink_nfua_bytes(&mut self, bytes: u64) {
        if let Some(b) = self.selected_shrink_bounds() {
            self.shrink_nfua_bytes = b.clamp_nfua(bytes);
            self.confirm_erase = false;
        }
    }

    /// Position the split handle from a normalized left fraction `0.0..=1.0` (Existing OS share).
    pub fn set_shrink_ratio(&mut self, existing_fraction: f32) {
        let Some(b) = self.selected_shrink_bounds() else { return };
        let frac = f64::from(existing_fraction.clamp(0.0, 1.0));
        let desired_existing = (b.old_aligned_bytes as f64 * frac).round() as u64;
        let desired_nfua = b.old_aligned_bytes.saturating_sub(desired_existing);
        self.shrink_nfua_bytes = b.clamp_nfua(desired_nfua);
        self.confirm_erase = false;
    }

    pub fn apply_shrink_preset(&mut self, preset: crate::shrink::ShrinkPreset) {
        if let Some(b) = self.selected_shrink_bounds() {
            self.shrink_nfua_bytes = b.preset_nfua(preset);
            self.confirm_erase = false;
        }
    }

    pub fn toggle_luks2(&mut self) {
        if self.mode != DiskMode::Erase {
            self.encrypt_luks2 = false;
            if matches!(self.focus, Some(Field::LuksPassphrase | Field::LuksConfirm)) {
                self.focus = None;
            }
            return;
        }
        self.encrypt_luks2 = !self.encrypt_luks2;
        self.confirm_erase = false;
        if !self.encrypt_luks2 && matches!(self.focus, Some(Field::LuksPassphrase | Field::LuksConfirm)) {
            self.focus = None;
        }
    }

    pub fn luks_passphrase_status(&self) -> Result<(), String> {
        if self.luks_passphrase.is_empty() {
            Err(String::new())
        } else {
            plan::validate_luks_passphrase(&self.luks_passphrase.text)
        }
    }

    pub fn luks_confirm_status(&self) -> Result<(), String> {
        if self.luks_confirm.is_empty() {
            Err(String::new())
        } else if self.luks_confirm.text != self.luks_passphrase.text {
            Err("Passphrases do not match".into())
        } else {
            Ok(())
        }
    }

    pub fn luks_strength(&self) -> plan::PassphraseStrength {
        plan::passphrase_strength(&self.luks_passphrase.text)
    }

    /// Partitions of the selected disk that can take the system.
    pub fn replace_candidates(&self) -> Vec<&PartInfo> {
        self.selected_disk()
            .map(|d| d.partitions.iter().filter(|p| !p.is_esp && p.size_bytes >= MIN_ROOT_PART_BYTES && p.mountpoint.is_none() && p.parttype != crate::probe::BIOS_GRUB_PARTTYPE).collect())
            .unwrap_or_default()
    }

    /// Scroll the visible disk strip by `delta` cards when 4 or more disks are present.
    pub fn scroll_disks(&mut self, delta: isize) {
        let max = self.probe.disks.len().saturating_sub(3);
        self.disk_scroll = (self.disk_scroll as isize + delta).clamp(0, max as isize) as usize;
    }

    fn scroll_disk_to_selection(&mut self) {
        let max = self.probe.disks.len().saturating_sub(3);
        self.disk_scroll = self.disk_scroll.min(max);
        if let Some(sel) = self.disk.as_deref() {
            if let Some(i) = self.probe.disks.iter().position(|d| d.path == sel) {
                if i < self.disk_scroll {
                    self.disk_scroll = i;
                } else if i >= self.disk_scroll + 3 {
                    self.disk_scroll = i.saturating_sub(2).min(max);
                }
            }
        }
    }

    fn scroll_replace_to_selection(&mut self) {
        let (max, sel_idx) = {
            let cands = self.replace_candidates();
            let max = cands.len().saturating_sub(4);
            let idx = self
                .replace_part
                .as_deref()
                .and_then(|sel| cands.iter().position(|p| p.path == sel));
            (max, idx)
        };
        self.replace_scroll = self.replace_scroll.min(max);
        if let Some(i) = sel_idx {
            if i < self.replace_scroll {
                self.replace_scroll = i;
            } else if i >= self.replace_scroll + 4 {
                self.replace_scroll = i.saturating_sub(3).min(max);
            }
        }
    }

    /// ESPs that may be reused: unmounted, at least `MIN_ESP_BYTES`, on a usable disk (never the live USB's).
    pub fn esp_choices(&self) -> Vec<&PartInfo> {
        self.manual_parts()
            .into_iter()
            .filter(|p| p.is_esp && p.size_bytes >= plan::MIN_ESP_BYTES)
            .collect()
    }

    /// The ESP to reuse for a system on `root` (a partition path): an ESP on the same disk as
    /// `root` first, then one on the selected disk, then the first ESP on any usable disk.
    pub fn esp_for(&self, root: Option<&str>) -> Option<String> {
        let esps = self.esp_choices();
        let on = |disk: &DiskInfo| {
            esps.iter().find(|p| p.size_bytes >= plan::MIN_ESP_BYTES && disk.partitions.iter().any(|q| q.path == p.path)).map(|p| p.path.clone())
        };
        root.and_then(|r| self.probe.partition(r))
            .and_then(|(d, _)| on(d))
            .or_else(|| self.selected_disk().and_then(on))
            .or_else(|| esps.first().map(|p| p.path.clone()))
    }

    /// The ESP to reuse with the chosen replace partition.
    pub fn auto_esp(&self) -> Option<String> {
        self.esp_for(self.replace_part.as_deref())
    }

    /// Pick the partition to replace; the ESP follows it to its disk.
    pub fn select_replace(&mut self, path: String) {
        self.replace_part = Some(path);
        self.efi_part = self.auto_esp();
        self.confirm_erase = false;
        self.scroll_replace_to_selection();
    }

    /// Set the manual EFI partition. Whenever the path changes (including to `None`), reset
    /// `manual_format_efi` so a prior unformatted ESP's format toggle never sticks onto an existing
    /// shared ESP.
    pub fn set_manual_efi(&mut self, path: Option<String>) {
        if self.manual_efi != path {
            self.manual_efi = path;
            self.manual_format_efi = self
                .manual_efi
                .as_deref()
                .and_then(|e| self.probe.partition(e))
                .is_some_and(|(_, p)| p.fstype.is_empty());
            self.confirm_erase = false;
        }
    }

    /// Set the manual `/home` partition. Whenever the path changes (including to `None`), reset
    /// `manual_format_home = false` so a prior format choice never sticks onto another partition.
    pub fn set_manual_home(&mut self, path: Option<String>) {
        if self.manual_home != path {
            self.manual_home = path;
            self.manual_format_home = false;
            self.confirm_erase = false;
        }
    }

    /// Pick the manual system partition; the EFI pick follows it when its disk has an ESP.
    pub fn set_manual_root(&mut self, path: String) {
        if let Some((d, _)) = self.probe.partition(&path) {
            let same_disk = self.esp_choices().into_iter().find(|e| d.partitions.iter().any(|q| q.path == e.path)).map(|e| e.path.clone());
            if same_disk.is_some() {
                self.set_manual_efi(same_disk);
            }
        }
        if self.manual_home.as_deref() == Some(path.as_str()) {
            self.set_manual_home(None);
        }
        self.manual_root = Some(path);
        self.confirm_erase = false;
    }

    /// Partitions on usable disks, for the manual pickers.
    pub fn manual_parts(&self) -> Vec<&PartInfo> {
        self.probe
            .disks
            .iter()
            .filter(|d| {
                !d.is_live_media
                    && !d.is_active_root
                    && self.probe.live_disk.as_deref() != Some(d.path.as_str())
                    && self.probe.active_root_disk.as_deref() != Some(d.path.as_str())
            })
            .flat_map(|d| &d.partitions)
            .filter(|p| p.mountpoint.is_none() && p.parttype != crate::probe::BIOS_GRUB_PARTTYPE)
            .collect()
    }

    pub fn select_disk(&mut self, path: &str) {
        let Some(d) = self.probe.disk(path) else { return };
        if self.disk_locked(d).is_some() {
            return;
        }
        self.disk = Some(path.into());
        self.confirm_erase = false;
        self.scroll_disk_to_selection();
        // shrink defaults (largest eligible partition on this disk, Balanced split)
        let shrinks = self.shrink_candidates();
        self.shrink_part = shrinks.iter().max_by_key(|p| p.size_bytes).map(|p| p.path.clone());
        self.shrink_efi = self.esp_for(self.shrink_part.as_deref());
        if let Some(b) = self.selected_shrink_bounds() {
            self.shrink_nfua_bytes = b.preset_nfua(crate::shrink::ShrinkPreset::Balanced);
        }
        // Never silently escalate Shrink / Replace / Manual into DiskMode::Erase:
        // keep the user's chosen mode and let blocker() show a clear message when a disk
        // has no eligible candidates for the current mode.
        let replace_cands = self.replace_candidates();
        self.replace_part = if replace_cands.is_empty() { None } else { safe_default(&replace_cands) };
        self.replace_scroll = 0;
        self.scroll_replace_to_selection();
        self.efi_part = self.auto_esp();
        let parts: Vec<&PartInfo> = self.selected_disk().map(|d| d.partitions.iter().collect()).unwrap_or_default();
        let roots: Vec<&PartInfo> = parts.into_iter().filter(|p| !p.is_esp && p.size_bytes >= MIN_ROOT_PART_BYTES && p.mountpoint.is_none()).collect();
        self.manual_root = safe_default(&roots);
        let manual_efi = self.esp_for(self.manual_root.as_deref());
        self.set_manual_efi(manual_efi);
        self.set_manual_home(None);
    }

    fn selected_target_os_hints(&self) -> Vec<(String, Option<String>)> {
        let mut paths: Vec<&str> = Vec::new();
        for p in [
            self.shrink_part.as_deref(),
            self.replace_part.as_deref(),
            self.manual_root.as_deref(),
            self.manual_home.as_deref(),
            self.efi_part.as_deref(),
            self.shrink_efi.as_deref(),
            self.manual_efi.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
        if self.mode == DiskMode::Erase {
            if let Some(d) = self.selected_disk() {
                for q in &d.partitions {
                    if !paths.contains(&q.path.as_str()) {
                        paths.push(&q.path);
                    }
                }
            }
        }
        paths
            .into_iter()
            .map(|p| (p.to_string(), self.probe.partition(p).and_then(|(_, q)| q.os_hint.clone())))
            .collect()
    }

    /// Apply background slow enrichment (`os-prober` hints + unmounted `used_bytes`) in-place
    /// without resetting the user's disk or mode. Clears `confirm_erase` if any selected target
    /// partition's `os_hint` changed.
    pub fn apply_probe_enrichment(&mut self, enrichment: &crate::probe::ProbeEnrichment) {
        let hints_before = self.selected_target_os_hints();
        crate::probe::apply_enrichment(&mut self.probe, enrichment);
        let hints_after = self.selected_target_os_hints();
        if hints_before != hints_after {
            self.confirm_erase = false;
        }
        if self.shrink_part.is_none() {
            let shrinks: Vec<&PartInfo> = self.shrink_candidates();
            self.shrink_part = shrinks.iter().max_by_key(|p| p.size_bytes).map(|p| p.path.clone());
            if self.shrink_part.is_some() {
                let esps: Vec<String> = self.esp_choices().iter().map(|p| p.path.clone()).collect();
                self.shrink_efi = self
                    .shrink_efi
                    .clone()
                    .filter(|e| esps.contains(e))
                    .or_else(|| self.esp_for(self.shrink_part.as_deref()));
                if let Some(b) = self.selected_shrink_bounds() {
                    self.shrink_nfua_bytes = b.preset_nfua(crate::shrink::ShrinkPreset::Balanced);
                }
            }
        }
    }

    /// Take a fresh probe (after the partition editor changed the disks). Picks that still exist
    /// and still fit stay; picks whose partition is gone (or changed kind) fall back to the safe
    /// defaults, so new partitions, including new EFI ones, show up at once.
    ///
    /// Carries forward cached `(used_bytes, os_hint)` from the prior probe for unchanged
    /// partitions while slow enrichment runs, and NEVER silently escalates into `DiskMode::Erase`.
    pub fn refresh_probe(&mut self, mut probe: SystemProbe) {
        for d in &mut probe.disks {
            for p in &mut d.partitions {
                if let Some((_, old)) = self.probe.partition(&p.path) {
                    if old.uuid == p.uuid && old.size_bytes == p.size_bytes && old.fstype == p.fstype {
                        if p.used_bytes.is_none() {
                            p.used_bytes = old.used_bytes;
                        }
                        if old.os_hint.is_some() {
                            p.os_hint = old.os_hint.clone();
                        }
                    }
                }
            }
        }
        self.probe = probe;
        self.probe_enriching = true;
        self.confirm_erase = false;
        self.dropdown = None;
        self.dd_scroll = 0;
        let keep_disk = self.disk.clone().filter(|d| self.probe.disk(d).is_some_and(|d| self.disk_locked(d).is_none()));
        let Some(disk) = keep_disk else {
            // the disk is gone or locked now: start over on the first usable one (never auto-escalate mode)
            self.disk = None;
            match self.selectable_disks().first().map(|d| d.path.clone()) {
                Some(d) => self.select_disk(&d),
                None => {
                    self.shrink_part = None;
                    self.shrink_efi = None;
                    self.replace_part = None;
                    self.efi_part = None;
                    self.manual_root = None;
                    self.set_manual_efi(None);
                    self.set_manual_home(None);
                    self.disk_scroll = 0;
                    self.replace_scroll = 0;
                }
            }
            return;
        };
        self.disk = Some(disk);
        self.scroll_disk_to_selection();
        let esps: Vec<String> = self.esp_choices().iter().map(|p| p.path.clone()).collect();
        // shrink
        let shrinks: Vec<&PartInfo> = self.shrink_candidates();
        let shrink = self
            .shrink_part
            .clone()
            .filter(|s| shrinks.iter().any(|c| c.path == *s))
            .or_else(|| shrinks.iter().max_by_key(|p| p.size_bytes).map(|p| p.path.clone()));
        self.shrink_part = shrink;
        self.shrink_efi = self.shrink_efi.clone().filter(|e| esps.contains(e)).or_else(|| self.esp_for(self.shrink_part.as_deref()));
        if let Some(b) = self.selected_shrink_bounds() {
            self.shrink_nfua_bytes = b.clamp_nfua(self.shrink_nfua_bytes);
        }
        // replace
        let cands: Vec<&PartInfo> = self.replace_candidates();
        let replace = self.replace_part.clone().filter(|r| cands.iter().any(|c| c.path == *r)).or_else(|| safe_default(&cands));
        self.replace_part = replace;
        self.scroll_replace_to_selection();
        let efi = self.efi_part.clone().filter(|e| esps.contains(e)).or_else(|| self.auto_esp());
        self.efi_part = efi;
        // manual
        let manual: Vec<&PartInfo> = self.manual_parts();
        let root_ok = |p: &str| manual.iter().any(|q| q.path == p && !q.is_esp);
        let root = match self.manual_root.clone().filter(|r| root_ok(r)) {
            Some(r) => Some(r),
            None => {
                let roots: Vec<&PartInfo> = self
                    .selected_disk()
                    .map(|d| d.partitions.iter().filter(|p| !p.is_esp && p.size_bytes >= MIN_ROOT_PART_BYTES && p.mountpoint.is_none()).collect())
                    .unwrap_or_default();
                safe_default(&roots)
            }
        };
        let home = self.manual_home.clone().filter(|h| root_ok(h) && Some(h) != root.as_ref());
        self.manual_root = root;
        self.set_manual_home(home);
        let efi = self.manual_efi.clone().filter(|e| esps.contains(e)).or_else(|| self.esp_for(self.manual_root.as_deref()));
        self.set_manual_efi(efi);
        // an EFI partition without a file system has to be formatted
        if self.manual_efi.as_deref().and_then(|e| self.probe.partition(e)).is_some_and(|(_, q)| q.fstype.is_empty()) {
            self.manual_format_efi = true;
        }
    }

    pub fn set_mode(&mut self, m: DiskMode) {
        if m == DiskMode::Shrink && self.shrink_candidates().is_empty() {
            return;
        }
        if m == DiskMode::Replace && self.replace_candidates().is_empty() {
            return;
        }
        if m == DiskMode::Manual && self.manual_parts().is_empty() {
            return;
        }
        self.mode = m;
        if m != DiskMode::Erase {
            self.encrypt_luks2 = false;
            if matches!(self.focus, Some(Field::LuksPassphrase | Field::LuksConfirm)) {
                self.focus = None;
            }
        }
        self.confirm_erase = false;
    }

    pub fn toggle_manual_format(&mut self, s: ManualSlot) {
        match s {
            // Root (/) must always be formatted when installing.
            ManualSlot::Root => self.manual_format_root = true,
            ManualSlot::Efi => self.manual_format_efi = !self.manual_format_efi,
            ManualSlot::Home => self.manual_format_home = !self.manual_format_home,
        }
        self.confirm_erase = false;
    }

    pub fn target_mode(&self) -> Option<TargetMode> {
        let disk = self.disk.clone()?;
        Some(match self.mode {
            DiskMode::Erase => TargetMode::EraseDisk { disk },
            DiskMode::Shrink => {
                let sp = self.selected_shrink_plan()?;
                TargetMode::ShrinkAndInstallAlong {
                    source_part: sp.source_part,
                    efi_part: self.shrink_efi.clone().filter(|_| self.probe.uefi),
                    new_existing_bytes: sp.new_existing_bytes,
                    nfua_alloc_bytes: sp.nfua_alloc_bytes,
                }
            }
            DiskMode::Replace => TargetMode::ReplacePartition { root_part: self.replace_part.clone()?, efi_part: self.efi_part.clone().filter(|_| self.probe.uefi) },
            DiskMode::Manual => TargetMode::Manual {
                root_part: self.manual_root.clone()?,
                format_root: self.manual_format_root,
                efi_part: self.manual_efi.clone().filter(|_| self.probe.uefi),
                format_efi: self.manual_format_efi,
                home_part: self.manual_home.clone(),
                format_home: self.manual_format_home,
            },
        })
    }

    /// Paths that will be erased (highlighted on the bar and in the review).
    pub fn erased_paths(&self) -> Vec<String> {
        match self.target_mode() {
            Some(TargetMode::EraseDisk { disk }) => vec![disk],
            Some(TargetMode::ShrinkAndInstallAlong { .. }) => Vec::new(),
            Some(TargetMode::ReplacePartition { root_part, .. }) => vec![root_part],
            Some(TargetMode::Manual { root_part, format_root, efi_part, format_efi, home_part, format_home }) => {
                let mut v = Vec::new();
                if format_root {
                    v.push(root_part);
                }
                if let (Some(e), true) = (efi_part, format_efi) {
                    v.push(e);
                }
                if let (Some(h), true) = (home_part, format_home) {
                    v.push(h);
                }
                v
            }
            None => Vec::new(),
        }
    }

    // ------------------------------------------------------------------ page 4

    pub fn field(&self, f: Field) -> &TextField {
        match f {
            Field::LangFilter => &self.lang_filter,
            Field::TzFilter => &self.tz_filter,
            Field::TestTyping => &self.test_typing,
            Field::LuksPassphrase => &self.luks_passphrase,
            Field::LuksConfirm => &self.luks_confirm,
            Field::FullName => &self.full_name,
            Field::Username => &self.username,
            Field::Hostname => &self.hostname,
            Field::Password => &self.password,
            Field::Confirm => &self.confirm,
        }
    }

    pub fn field_mut(&mut self, f: Field) -> &mut TextField {
        match f {
            Field::LangFilter => &mut self.lang_filter,
            Field::TzFilter => &mut self.tz_filter,
            Field::TestTyping => &mut self.test_typing,
            Field::LuksPassphrase => &mut self.luks_passphrase,
            Field::LuksConfirm => &mut self.luks_confirm,
            Field::FullName => &mut self.full_name,
            Field::Username => &mut self.username,
            Field::Hostname => &mut self.hostname,
            Field::Password => &mut self.password,
            Field::Confirm => &mut self.confirm,
        }
    }

    /// Copy the active selection from `f`. Returns `None` for secret password/LUKS fields so
    /// plaintext secrets are never copied to the clipboard.
    pub fn copy_field_selection(&self, f: Field) -> Option<String> {
        if f.is_secret() {
            return None;
        }
        self.field(f).selected_text().map(str::to_string)
    }

    /// Cut the active selection from `f`. Returns `None` (without modifying the field) for secret
    /// password/LUKS fields so plaintext secrets are never copied to the clipboard.
    pub fn cut_field_selection(&mut self, f: Field) -> Option<String> {
        if f.is_secret() {
            return None;
        }
        let text = self.field(f).selected_text()?.to_string();
        self.edit(f, |t| {
            t.delete_selection();
        });
        Some(text)
    }

    /// Apply an edit to a field, with the side effects (auto-filled names, list filter).
    pub fn edit(&mut self, f: Field, op: impl FnOnce(&mut TextField)) {
        let before = self.field(f).text.clone();
        op(self.field_mut(f));
        if self.field(f).text == before {
            return;
        }
        match f {
            Field::FullName => self.autofill(),
            Field::Username => {
                self.username_edited = !self.username.is_empty();
                if !self.hostname_edited {
                    let h = system::suggest_hostname(&self.username.text);
                    self.hostname.set(&h);
                }
            }
            Field::Hostname => self.hostname_edited = !self.hostname.is_empty(),
            Field::LangFilter => self.lang_scroll = 0,
            Field::TzFilter => self.tz_scroll = 0,
            _ => {}
        }
    }

    fn autofill(&mut self) {
        if !self.username_edited {
            let u = system::suggest_username(&self.full_name.text);
            self.username.set(&u);
        }
        if !self.hostname_edited {
            let h = system::suggest_hostname(&self.username.text);
            self.hostname.set(&h);
        }
    }

    /// `Ok` = valid; `Err("")` = empty (no message yet); `Err(msg)`.
    pub fn username_status(&self) -> Result<(), String> {
        let u = &self.username.text;
        if u.is_empty() {
            return Err(String::new());
        }
        if !plan::username_valid(u) {
            return Err("Lowercase a–z, 0–9, '-' or '_' (no capitals, max 32)".into());
        }
        if plan::RESERVED_USERNAMES.contains(&u.as_str()) || u.starts_with("systemd-") {
            return Err("This name is reserved by the system".into());
        }
        Ok(())
    }

    pub fn hostname_status(&self) -> Result<(), String> {
        let h = &self.hostname.text;
        if h.is_empty() {
            return Err(String::new());
        }
        if !plan::hostname_valid(h) {
            return Err("Letters, digits and '-' only (not first or last)".into());
        }
        Ok(())
    }

    pub fn full_name_status(&self) -> Result<(), String> {
        if self.full_name.text.contains([':', ',']) {
            return Err("':' and ',' are not allowed".into());
        }
        Ok(())
    }

    pub fn password_status(&self) -> Result<(), String> {
        if self.password.is_empty() {
            Err(String::new())
        } else {
            Ok(())
        }
    }

    pub fn confirm_status(&self) -> Result<(), String> {
        if self.confirm.is_empty() {
            Err(String::new())
        } else if self.confirm.text != self.password.text {
            Err("The passwords do not match".into())
        } else {
            Ok(())
        }
    }

    pub fn account(&self) -> AccountConfig {
        AccountConfig {
            full_name: self.full_name.text.trim().to_string(),
            username: self.username.text.clone(),
            password: self.password.text.clone(),
            hostname: self.hostname.text.clone(),
            autologin: self.autologin,
        }
    }

    // ------------------------------------------------------------------ plan

    pub fn oobe(&self) -> OobeConfig {
        OobeConfig {
            scale: Some(self.scale),
            theme: if self.light { "light" } else { "dark" }.into(),
            ui_style: if self.modern { "modern" } else { "classic" }.into(),
            apply_live_display: self.apply_live_display && !self.monitors.is_empty(),
            monitors: self.monitors.clone(),
        }
    }

    pub fn build_plan(&self) -> Option<InstallPlan> {
        Some(InstallPlan {
            mode: self.target_mode()?,
            account: self.account(),
            region: self.region(),
            locale_code: self.locale_code.clone(),
            install_lang_extras: self.install_lang_extras
                && crate::system::language_extra_pack(&self.locale_code).is_some(),
            uefi: self.probe.uefi,
            squashfs_path: self.probe.squashfs_path.clone().unwrap_or_default(),
            root_fs: self.root_fs,
            continue_on_shared_esp: true,
            oobe: self.oobe(),
            encrypt_luks2: self.encrypt_luks2 && self.mode == DiskMode::Erase,
            luks_passphrase: if self.encrypt_luks2 && self.mode == DiskMode::Erase { self.luks_passphrase.text.clone() } else { String::new() },
            reboot: false,
        })
    }

    /// The validator's verdict on the current plan.
    pub fn review(&self) -> Result<Vec<PlanSummaryStep>, Vec<String>> {
        match self.build_plan() {
            Some(p) => validate_plan(&p, &self.probe),
            None => Err(vec!["No disk or partition is chosen".into()]),
        }
    }

    /// Why "Next" is off on a page (`None`: it is on).
    pub fn blocker(&self, step: usize) -> Option<String> {
        match step {
            STEP_REGION => {
                if !system::timezone_allowed(&self.timezone) && !system::TIMEZONES.contains(&self.timezone.as_str()) {
                    return Some("Choose a time zone".into());
                }
                None
            }
            STEP_DISK => {
                if self.disk.is_none() {
                    return Some("No disk can take NFUA OS".into());
                }
                match self.mode {
                    DiskMode::Erase => {}
                    DiskMode::Shrink => {
                        if self.shrink_candidates().is_empty() {
                            return Some("No resizable partition on this disk".into());
                        }
                        if self.selected_shrink_plan().is_none() {
                            return Some("Choose a valid partition split".into());
                        }
                        if self.probe.uefi && self.shrink_efi.is_none() {
                            return Some("No EFI partition to start from".into());
                        }
                    }
                    DiskMode::Replace if self.replace_candidates().is_empty() => {
                        return Some("No eligible partition on this disk".into());
                    }
                    DiskMode::Replace if self.replace_part.is_none() => return Some("Choose a partition".into()),
                    DiskMode::Replace if self.probe.uefi && self.efi_part.is_none() => return Some("No EFI partition to start from".into()),
                    DiskMode::Manual if self.manual_parts().is_empty() => {
                        return Some("No usable partitions on this disk".into());
                    }
                    DiskMode::Manual if self.manual_root.is_none() => return Some("Choose the system partition".into()),
                    DiskMode::Manual if self.probe.uefi && self.manual_efi.is_none() => return Some("Choose an EFI partition".into()),
                    _ => {}
                }
                if self.encrypt_luks2 {
                    if self.mode != DiskMode::Erase {
                        return Some("LUKS2 requires Erase disk mode".into());
                    }
                    if self.luks_passphrase.is_empty() {
                        return Some("Enter an encryption passphrase".into());
                    }
                    if let Err(msg) = plan::validate_luks_passphrase(&self.luks_passphrase.text) {
                        return Some(msg);
                    }
                    if self.luks_confirm.text != self.luks_passphrase.text {
                        return Some("Encryption passphrases do not match".into());
                    }
                }
                None
            }
            STEP_ACCOUNT => {
                if self.full_name_status().is_err() {
                    return Some("Check the full name".into());
                }
                if self.username_status().is_err() {
                    return Some("Choose a user name".into());
                }
                if self.hostname_status().is_err() {
                    return Some("Choose a computer name".into());
                }
                if self.password_status().is_err() {
                    return Some("Choose a password".into());
                }
                if self.confirm_status().is_err() {
                    return Some("Confirm the password".into());
                }
                None
            }
            STEP_REVIEW => match self.review() {
                Err(_) => Some("Fix the problems above first".into()),
                Ok(_) if !self.confirm_erase => Some("Tick the confirmation first".into()),
                Ok(_) => None,
            },
            _ => None,
        }
    }

    pub fn can_go(&self, step: usize) -> bool {
        step <= self.reached && self.install.phase != Phase::Running && !(step < STEP_INSTALL && self.install.phase == Phase::Done)
    }

    pub fn go(&mut self, step: usize) {
        if !self.can_go(step) {
            return;
        }
        if matches!(self.install.phase, Phase::Failed { .. }) && step < STEP_INSTALL {
            self.install = InstallView::default();
            self.confirm_erase = false;
            self.reached = STEP_REVIEW;
        }
        self.step = step;
        self.dropdown = None;
        self.disk_status = None;
        self.confirm_cancel = false;
        self.confirm_restart = false;
        self.focus = match step {
            STEP_ACCOUNT => Some(if self.full_name.is_empty() { Field::FullName } else { Field::Password }),
            _ => None,
        };
        if step == STEP_REVIEW {
            self.review_scroll = 0;
        }
        if step == STEP_REGION {
            self.scroll_tz_to_selection();
        }
    }

    /// "Next": moves on when the page allows it.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> bool {
        if self.step >= STEP_REVIEW || self.blocker(self.step).is_some() {
            return false;
        }
        self.reached = self.reached.max(self.step + 1);
        self.go(self.step + 1);
        true
    }

    pub fn back(&mut self) {
        if self.step > 0 && self.step < STEP_INSTALL {
            self.go(self.step - 1);
        }
    }

    // ------------------------------------------------------------------ install

    pub fn start_install(&mut self) -> Option<InstallPlan> {
        if self.step != STEP_REVIEW || self.blocker(STEP_REVIEW).is_some() {
            return None;
        }
        let plan = self.build_plan()?;
        self.install = InstallView { phase: Phase::Running, ..InstallView::default() };
        self.reached = STEP_INSTALL;
        self.step = STEP_INSTALL;
        self.focus = None;
        self.dropdown = None;
        Some(plan)
    }

    pub fn apply_event(&mut self, ev: &ProgressEvent) {
        let v = &mut self.install;
        v.percent = v.percent.max(ev.percent.clamp(0.0, 100.0));
        v.stage_idx = ev.step_idx.min(STAGES.len() - 1);
        v.stage = ev.stage.clone();
        if !ev.detail.is_empty() {
            v.detail = ev.detail.clone();
            let line = format!("[{}] {}", ev.stage, ev.detail);
            // copy progress repeats: keep one line for it
            if ev.speed_mbs.is_some() && v.log.last().is_some_and(|l| l.starts_with("[Copying system files] Copying system files")) {
                v.log.pop();
            }
            v.log.push(line);
            if v.log.len() > 2000 {
                v.log.drain(..500);
            }
        }
        v.speed_mbs = ev.speed_mbs;
        v.eta_secs = ev.eta_secs;
        if ev.done {
            match &ev.error {
                Some(e) => v.phase = Phase::Failed { stage: ev.stage.clone(), error: e.clone() },
                None => {
                    v.phase = Phase::Done;
                    v.percent = 100.0;
                }
            }
        }
    }

    /// The worker ended without its last event.
    pub fn worker_lost(&mut self) {
        if self.install.phase == Phase::Running {
            self.install.phase = Phase::Failed { stage: self.install.stage.clone(), error: "The installer stopped unexpectedly (no result was reported)".into() };
        }
    }

    pub fn back_to_review(&mut self) {
        if matches!(self.install.phase, Phase::Failed { .. }) {
            self.install = InstallView::default();
            self.confirm_erase = false;
            self.reached = STEP_REVIEW;
            self.step = STEP_REVIEW;
            self.review_scroll = 0;
        }
    }
}

/// How a language is shown: (main, detail). Scripts that need shaping or right-to-left layout
/// (which the shared text engine does not do) are shown by their English name.
pub fn lang_display(l: &system::LocaleChoice) -> (String, String) {
    let complex = matches!(l.code.split('_').next(), Some("ar" | "he" | "hi"));
    if complex {
        (l.english.to_string(), String::new())
    } else if l.native == l.english {
        (l.native.to_string(), String::new())
    } else {
        (l.native.to_string(), l.english.to_string())
    }
}

/// The partition to preselect: ONLY genuinely unformatted partitions (`fstype.is_empty()`).
/// Never auto-select any populated filesystem (ext4/btrfs/xfs/ntfs) for formatting — require a
/// deliberate user click.
pub fn safe_default(parts: &[&PartInfo]) -> Option<String> {
    parts
        .iter()
        .filter(|p| p.fstype.is_empty())
        .max_by_key(|p| p.size_bytes)
        .map(|p| p.path.clone())
}

/// Short name of a switch choice.
pub fn switch_short(v: &str) -> &'static str {
    match v {
        plan::KB_SWITCH_CTRL_SHIFT => "Ctrl+Shift",
        plan::KB_SWITCH_ALT_SHIFT => "Alt+Shift",
        "grp:win_space_toggle" => "Win+Space",
        "grp:caps_toggle" => "Caps Lock",
        "" => "no switch key",
        _ => "custom switch",
    }
}

/// `English (US) + Ukrainian · Ctrl+Shift`.
pub fn keyboard_summary(r: &RegionConfig) -> String {
    match &r.kb_extra {
        Some(x) => format!("{} + {} · {}", kb_name(&r.kb_layout), kb_name(x), switch_short(&r.kb_switch)),
        None => kb_name(&r.kb_layout),
    }
}

/// The scale pill closest to `s`.
pub fn nearest_pill(s: f64) -> f64 {
    SCALE_PILLS.iter().copied().min_by(|a, b| (a - s).abs().total_cmp(&(b - s).abs())).unwrap_or(1.0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn demo_probe() -> SystemProbe {
        serde_json::from_str(include_str!("../../tests/fixtures/probe-live-uefi.json")).unwrap()
    }

    pub fn demo() -> Wizard {
        let m = MonitorMode { output: "DP-1".into(), w: 3840, h: 2160, rate: 60.0, x: 0, y: 0, primary: true, mm_w: 600, mm_h: 340 };
        Wizard::new(demo_probe(), true, vec![m], 1.0)
    }

    /// The real Ventoy test rig: an ESP on sdd listed before the target disk sdb.
    fn arena_probe() -> SystemProbe {
        const G: u64 = 1 << 30;
        let part = |path: &str, fs: &str, size: u64, label: &str, partlabel: &str, esp: bool| PartInfo {
            path: path.into(),
            name: path.trim_start_matches("/dev/").into(),
            size_bytes: size,
            fstype: fs.into(),
            label: label.into(),
            partlabel: partlabel.into(),
            parttype: if esp { crate::probe::ESP_PARTTYPE.into() } else { crate::probe::LINUX_PARTTYPE.into() },
            is_esp: esp,
            ..Default::default()
        };
        let disk = |path: &str, parts: Vec<PartInfo>| DiskInfo { path: path.into(), size_bytes: 500 * G, pttype: "gpt".into(), partitions: parts, ..Default::default() };
        SystemProbe {
            uefi: true,
            disks: vec![
                disk("/dev/sdd", vec![part("/dev/sdd3", "vfat", G / 2, "EFI_QVO", "EFI_QVO", true), part("/dev/sdd4", "ext4", 100 * G, "", "QVO_DATA", false)]),
                disk(
                    "/dev/sdb",
                    vec![
                        part("/dev/sdb2", "vfat", G / 2, "EFI_ARENA", "EFI_ARENA", true),
                        part("/dev/sdb3", "ext4", 150 * G, "", "NFUA_ARENA", false),
                        part("/dev/sdb4", "ext4", 150 * G, "", "CACHY_ARENA", false),
                    ],
                ),
                DiskInfo { is_live_media: true, ..disk("/dev/sdc", vec![part("/dev/sdc2", "vfat", 32 << 20, "VTOYEFI", "VTOYEFI", false)]) },
            ],
            live_disk: Some("/dev/sdc".into()),
            ..Default::default()
        }
    }

    #[test]
    fn esp_follows_the_root_partitions_disk() {
        let mut w = Wizard::new(arena_probe(), true, Vec::new(), 1.0);
        w.select_disk("/dev/sdb");
        w.set_mode(DiskMode::Replace);
        assert_eq!(w.mode, DiskMode::Replace);
        assert_eq!(w.efi_part.as_deref(), Some("/dev/sdb2"), "same-disk ESP, not the first one found");
        w.select_replace("/dev/sdb3".into());
        assert_eq!(w.efi_part.as_deref(), Some("/dev/sdb2"));
        assert_eq!(w.esp_choices().len(), 2, "the Ventoy VTOYEFI is never offered");
        // 2+ ESPs: the replace EFI dropdown lets the user override
        let items = crate::ui::pages::dropdown_items(&w, Dropdown::ReplaceEfi);
        assert_eq!(items.len(), 2);
        assert!(items.iter().any(|(p, d, sel)| p == "/dev/sdb2" && d.contains("EFI_ARENA") && *sel));
        crate::ui::pages::pick_dropdown(&mut w, Dropdown::ReplaceEfi, items.iter().position(|i| i.0 == "/dev/sdd3").unwrap());
        assert_eq!(w.efi_part.as_deref(), Some("/dev/sdd3"));
        assert_eq!(w.target_mode(), Some(TargetMode::ReplacePartition { root_part: "/dev/sdb3".into(), efi_part: Some("/dev/sdd3".into()) }));
        // manual: EFI defaults to the root's disk and follows a new root pick
        assert_eq!(w.manual_efi.as_deref(), Some("/dev/sdb2"));
        let roots = crate::ui::pages::dropdown_items(&w, Dropdown::ManualRoot);
        assert!(roots.iter().any(|(p, d, _)| p == "/dev/sdb3" && d.contains("NFUA_ARENA")), "partlabel shown when the label is empty");
        crate::ui::pages::pick_dropdown(&mut w, Dropdown::ManualRoot, roots.iter().position(|i| i.0 == "/dev/sdd4").unwrap());
        assert_eq!(w.manual_efi.as_deref(), Some("/dev/sdd3"));
        // a disk without an ESP falls back to the first usable one
        let mut probe = arena_probe();
        probe.disks[1].partitions.remove(0);
        let mut w = Wizard::new(probe, true, Vec::new(), 1.0);
        w.select_disk("/dev/sdb");
        assert_eq!(w.efi_part.as_deref(), Some("/dev/sdd3"));
    }

    /// Picks that survive a refresh stay; new partitions become available at once.
    #[test]
    fn refresh_keeps_valid_picks_and_sees_new_partitions() {
        const G: u64 = 1 << 30;
        let mut w = Wizard::new(arena_probe(), true, Vec::new(), 1.0);
        w.select_disk("/dev/sdb");
        w.set_mode(DiskMode::Replace);
        w.select_replace("/dev/sdb4".into());
        w.set_manual_root("/dev/sdb3".into());
        w.manual_home = Some("/dev/sdb4".into());
        w.confirm_erase = true;
        w.dropdown = Some(Dropdown::ManualRoot);
        // the editor split off a new partition
        let mut p = arena_probe();
        let mut new = p.disks[1].partitions[2].clone();
        new.path = "/dev/sdb5".into();
        new.name = "sdb5".into();
        new.size_bytes = 50 * G;
        new.fstype = String::new();
        p.disks[1].partitions.push(new);
        w.refresh_probe(p);
        assert_eq!(w.disk.as_deref(), Some("/dev/sdb"));
        assert_eq!(w.mode, DiskMode::Replace);
        assert_eq!(w.replace_part.as_deref(), Some("/dev/sdb4"));
        assert_eq!(w.efi_part.as_deref(), Some("/dev/sdb2"));
        assert_eq!((w.manual_root.as_deref(), w.manual_home.as_deref()), (Some("/dev/sdb3"), Some("/dev/sdb4")));
        assert!(w.replace_candidates().iter().any(|q| q.path == "/dev/sdb5"), "the new partition is offered");
        assert!(crate::ui::pages::dropdown_items(&w, Dropdown::ManualRoot).iter().any(|i| i.0 == "/dev/sdb5"));
        assert!(!w.confirm_erase && w.dropdown.is_none(), "a changed disk asks for the confirmation again");
    }

    #[test]
    fn refresh_drops_deleted_partitions() {
        let mut w = Wizard::new(arena_probe(), true, Vec::new(), 1.0);
        w.select_disk("/dev/sdb");
        w.set_mode(DiskMode::Manual);
        w.select_replace("/dev/sdb4".into());
        w.set_manual_root("/dev/sdb4".into());
        w.manual_home = Some("/dev/sdb3".into());
        assert_eq!(w.manual_efi.as_deref(), Some("/dev/sdb2"));
        // sdb4 and the ESP sdb2 were deleted
        let mut p = arena_probe();
        p.disks[1].partitions.retain(|q| q.path == "/dev/sdb3");
        w.refresh_probe(p);
        assert_eq!(w.mode, DiskMode::Manual, "still possible");
        assert_eq!(w.replace_part, None, "populated ext4 partition is never auto-selected");
        assert_eq!(w.efi_part.as_deref(), Some("/dev/sdd3"), "the remaining ESP");
        assert_eq!(w.manual_root, None, "populated ext4 partition is never auto-selected");
        assert_eq!(w.manual_home.as_deref(), Some("/dev/sdb3"), "still-existing /home stays selected");
        assert_eq!(w.manual_efi.as_deref(), Some("/dev/sdd3"));
        assert_eq!(w.blocker(STEP_DISK).as_deref(), Some("Choose the system partition"));
        w.set_manual_root("/dev/sdb3".into());
        assert_eq!(w.manual_home, None, "picking sdb3 as root clears colliding /home");
        assert!(w.blocker(STEP_DISK).is_none());
        // the chosen disk itself is gone: start over on the first usable one
        let mut p = arena_probe();
        p.disks.remove(1);
        w.refresh_probe(p);
        assert_eq!(w.disk.as_deref(), Some("/dev/sdd"));
        assert_eq!(w.manual_root, None, "populated ext4 on new disk is never auto-selected");
        assert_eq!(w.manual_efi.as_deref(), Some("/dev/sdd3"));
        // nothing usable is left: NEVER silently escalate Manual into Erase
        let mut p = arena_probe();
        p.disks.retain(|d| d.is_live_media);
        w.set_mode(DiskMode::Manual);
        w.refresh_probe(p);
        assert_eq!((w.disk.as_deref(), w.mode), (None, DiskMode::Manual));
        assert_eq!(w.blocker(STEP_DISK).as_deref(), Some("No disk can take NFUA OS"));
    }

    /// A blank disk: the user creates an EFI partition and a system partition, then Refresh.
    #[test]
    fn refresh_picks_up_a_new_esp_and_root() {
        const G: u64 = 1 << 30;
        let mut blank = arena_probe();
        blank.disks.remove(0);
        blank.disks[0].partitions.clear();
        let mut w = Wizard::new(blank.clone(), true, Vec::new(), 1.0);
        assert_eq!(w.disk.as_deref(), Some("/dev/sdb"));
        w.set_mode(DiskMode::Manual);
        assert_eq!(w.mode, DiskMode::Erase, "nothing to choose yet");
        assert_eq!((w.manual_root.clone(), w.manual_efi.clone(), w.efi_part.clone()), (None, None, None));
        let mut p = blank;
        let mut esp = arena_probe().disks[1].partitions[0].clone();
        esp.path = "/dev/sdb1".into();
        esp.fstype = String::new();
        let mut root = arena_probe().disks[1].partitions[1].clone();
        root.path = "/dev/sdb2".into();
        root.fstype = String::new();
        root.size_bytes = 200 * G;
        p.disks[0].partitions = vec![esp, root];
        w.refresh_probe(p);
        assert_eq!(w.manual_root.as_deref(), Some("/dev/sdb2"));
        assert_eq!(w.manual_efi.as_deref(), Some("/dev/sdb1"));
        assert!(w.manual_format_efi, "a new EFI partition without a file system gets formatted");
        assert_eq!(w.efi_part.as_deref(), Some("/dev/sdb1"));
        assert_eq!(w.replace_part.as_deref(), Some("/dev/sdb2"));
        w.set_mode(DiskMode::Manual);
        assert_eq!(w.mode, DiskMode::Manual);
        assert!(w.blocker(STEP_DISK).is_none());
        assert!(crate::ui::pages::dropdown_items(&w, Dropdown::ManualEfi).iter().any(|i| i.0 == "/dev/sdb1" && i.2));
        // the demo probe refreshes to itself unchanged
        let mut d = demo();
        let before = (d.disk.clone(), d.replace_part.clone(), d.efi_part.clone(), d.manual_root.clone(), d.manual_efi.clone());
        d.refresh_probe(d.probe.clone());
        assert_eq!(before, (d.disk.clone(), d.replace_part.clone(), d.efi_part.clone(), d.manual_root.clone(), d.manual_efi.clone()));
    }

    #[test]
    fn text_field_editing() {
        let mut t = TextField::default();
        for c in "Анна".chars() {
            t.insert(c);
        }
        assert_eq!((t.text.as_str(), t.cursor), ("Анна", 4));
        t.left();
        t.left();
        t.insert('X');
        assert_eq!(t.text, "АнXна");
        t.backspace();
        assert_eq!((t.text.as_str(), t.cursor), ("Анна", 2));
        t.delete();
        assert_eq!(t.text, "Ана");
        t.home();
        t.delete();
        assert_eq!(t.text, "на");
        t.end();
        t.right();
        assert_eq!(t.cursor, 2);
        t.select_all();
        t.insert('z');
        assert_eq!(t.text, "z");
        t.select_all();
        t.backspace();
        assert!(t.is_empty());
        t.insert('\n');
        assert!(t.is_empty(), "control characters are not typed");
        assert_eq!(TextField::with("abc").before_cursor(), "abc");
    }

    #[test]
    fn text_field_selection_word_jump_and_drag() {
        let mut t = TextField::with("Привіт світ 2026");
        // Shift+Left selects trailing digits
        t.move_left(true);
        t.move_left(true);
        assert_eq!(t.selected_text(), Some("26"));
        // Ctrl+Shift+Left extends to start of word
        t.move_word(-1, true);
        assert_eq!(t.selected_text(), Some("2026"));
        // Typing replaces selection
        t.insert_str("2027");
        assert_eq!(t.text, "Привіт світ 2027");
        assert_eq!(t.sel_range(), None);

        // Double-click word selection (including Ukrainian word)
        t.select_word_at(8); // inside "світ"
        assert_eq!(t.selected_text(), Some("світ"));
        t.backspace();
        assert_eq!(t.text, "Привіт  2027");
        assert_eq!(t.cursor, 7);

        // Mouse drag selection + end_drag
        t.start_drag(0, false);
        assert!(t.drag_to(6));
        t.end_drag();
        assert_eq!(t.selected_text(), Some("Привіт"));
        // Collapse right puts caret at selection end
        t.move_right(false);
        assert_eq!(t.cursor, 6);
        assert_eq!(t.sel_range(), None);

        // Ctrl+Right word jump + Shift+Home select to start
        t.home();
        t.move_word(1, false);
        assert_eq!(t.cursor, 6);
        t.move_home(true);
        assert_eq!(t.selected_text(), Some("Привіт"));
        t.move_end(true);
        assert_eq!(t.selected_text(), Some("  2027"));

        // Ctrl+Delete removes next word
        t.home();
        t.delete_word();
        assert_eq!(t.text, "  2027");
    }

    #[test]
    fn secret_fields_refuse_copy_and_cut_but_allow_paste_and_editing() {
        let mut w = demo();
        for secret in [Field::Password, Field::Confirm, Field::LuksPassphrase, Field::LuksConfirm] {
            assert!(secret.is_secret(), "{secret:?} must be secret");
            w.field_mut(secret).set("TopSecret!42");
            w.field_mut(secret).select_all();
            assert_eq!(w.copy_field_selection(secret), None, "{secret:?} must refuse copy");
            assert_eq!(w.cut_field_selection(secret), None, "{secret:?} must refuse cut");
            assert_eq!(w.field(secret).text, "TopSecret!42", "cut refusal must keep text intact");
            // Paste still replaces selection in password/LUKS fields
            w.edit(secret, |t| t.paste("NewPass#2026"));
            assert_eq!(w.field(secret).text, "NewPass#2026");
        }
        // Non-secret fields allow copy and cut
        for plain in [Field::FullName, Field::Username, Field::Hostname, Field::TestTyping, Field::LangFilter, Field::TzFilter] {
            assert!(!plain.is_secret(), "{plain:?} should not be secret");
        }
        w.field_mut(Field::TestTyping).set("Привіт world");
        w.field_mut(Field::TestTyping).select_word_at(1);
        assert_eq!(w.copy_field_selection(Field::TestTyping).as_deref(), Some("Привіт"));
        assert_eq!(w.cut_field_selection(Field::TestTyping).as_deref(), Some("Привіт"));
        assert_eq!(w.field(Field::TestTyping).text, " world");
    }

    #[test]
    fn defaults_and_recommended_scale() {
        let w = demo();
        assert_eq!(w.recommended_scale, 2.0);
        assert_eq!(w.scale, 2.0, "4K, unscaled live session: the recommended scale");
        assert_eq!(w.locale, "en_US.UTF-8");
        assert_eq!(w.timezone, "America/New_York", "offline default of the contract");
        assert_eq!(w.kb_switch, "ctrl_shift_release");
        assert_eq!(w.disk.as_deref(), Some("/dev/nvme0n1"), "the live USB is never preselected");
        assert_eq!(w.efi_part.as_deref(), Some("/dev/nvme0n1p1"));
        assert_eq!(w.replace_part, None, "populated partitions are never auto-selected for formatting");
        assert_eq!(w.manual_root, None, "populated partitions are never auto-selected for formatting");
        let w2 = Wizard::new(demo_probe(), true, Vec::new(), 1.5);
        assert_eq!(w2.scale, 1.5, "a scaled session keeps its scale");
        assert!(!w2.apply_live_display);
        let chips = w.hardware_chips();
        assert_eq!(chips[0], ("UEFI".to_string(), true));
        assert!(chips.iter().any(|c| c.0 == "16 GB RAM" && c.1));
        assert!(chips.iter().any(|c| c.0 == "AMD graphics"));
        assert!(chips.iter().any(|c| c.0 == "3840 × 2160 @ 60 Hz"));
    }

    #[test]
    fn language_sets_region_until_touched() {
        let mut w = demo();
        w.set_locale("uk_UA.UTF-8");
        assert_eq!((w.timezone.as_str(), w.kb_main.as_str(), w.kb_extra.as_deref()), ("Europe/Kyiv", "us", Some("ua")));
        assert_eq!(w.kb_preset_active(), Some(1));
        w.set_timezone("Europe/Berlin");
        w.set_locale("de_DE.UTF-8");
        assert_eq!(w.timezone, "Europe/Berlin", "a hand-picked zone stays");
        assert_eq!(w.locale, "de_DE.UTF-8");
        w.set_locale("ru_RU.UTF-8");
        assert_eq!(w.locale, "de_DE.UTF-8", "unknown languages are ignored");
        let ar = system::LOCALES.iter().find(|l| l.code == "ar_EG.UTF-8").unwrap();
        assert_eq!(lang_display(ar), ("Arabic".into(), String::new()), "no unshaped right-to-left text");
        assert_eq!(lang_display(&system::LOCALES[0]), ("English (United States)".into(), String::new()));
        assert_eq!(lang_display(&system::LOCALES[1]), ("Українська".into(), "Ukrainian".into()));
        let langs = Wizard::languages();
        assert_eq!(langs[0].code, "en_US.UTF-8");
        assert_eq!(langs[1].code, "uk_UA.UTF-8");
        assert!(langs.iter().all(|l| !l.code.starts_with("ru")));
    }

    #[test]
    fn keyboard_choices() {
        let mut w = demo();
        w.set_kb_preset(1);
        assert_eq!((w.kb_main.as_str(), w.kb_extra.as_deref()), ("us", Some("ua")));
        w.set_kb_main("ua");
        assert_eq!(w.kb_extra, None, "the same layout twice is one layout");
        w.set_kb_main("us");
        w.set_kb_extra(Some("ua(winkeys)"));
        assert_eq!(w.region().kb_extra.as_deref(), Some("ua(winkeys)"));
        w.set_kb_extra(Some("us"));
        assert_eq!(w.kb_extra, None);
        assert_eq!(switch_label("grp:win_space_toggle"), "Win + Space");
        assert_eq!(keyboard_summary(&w.region()), "English (US)");
        w.set_kb_preset(1);
        assert_eq!(keyboard_summary(&w.region()), "English (US) + Ukrainian · Ctrl+Shift");
        assert_eq!(kb_name("ua"), "Ukrainian");
    }

    #[test]
    fn timezones() {
        let tab = "# comment\nUA\t+5026+03031\tEurope/Kyiv\nRU,UA\t+4457+03406\tEurope/Simferopol\nRU\t+5545+03735\tEurope/Moscow\nRU\t+5651+06036\tAsia/Yekaterinburg\nJP\t+353916+1394441\tAsia/Tokyo\nAR\t-3436-05827\tAmerica/Argentina/Buenos_Aires\n";
        let z = load_timezones(Some(tab));
        assert!(z.contains(&"Asia/Tokyo".to_string()) && z.contains(&"Etc/UTC".to_string()));
        for bad in ["Europe/Moscow", "Asia/Yekaterinburg", "Europe/Simferopol"] {
            assert!(!z.contains(&bad.to_string()), "{bad}");
        }
        let mut s = z.clone();
        s.sort();
        assert_eq!(s, z);
        assert_eq!(tz_parts("America/Argentina/Buenos_Aires"), ("Buenos Aires".into(), "America / Argentina".into()));
        let mut w = demo();
        w.edit(Field::TzFilter, |t| t.set("new york"));
        assert_eq!(w.zones_filtered(), ["America/New_York"]);
        w.edit(Field::TzFilter, |t| t.set("kyiv"));
        assert_eq!(w.zones_filtered(), ["Europe/Kyiv"]);
    }

    #[test]
    fn disks_and_modes() {
        let mut w = demo();
        let live = w.probe.disks.iter().find(|d| d.is_live_media).unwrap().clone();
        assert_eq!(w.disk_locked(&live), Some("Live USB"));
        w.select_disk(&live.path);
        assert_eq!(w.disk.as_deref(), Some("/dev/nvme0n1"), "a locked disk cannot be chosen");
        assert_eq!(w.erased_paths(), ["/dev/nvme0n1"]);
        w.set_mode(DiskMode::Replace);
        assert_eq!(w.mode, DiskMode::Replace);
        assert_eq!(w.replace_part, None);
        w.select_replace("/dev/nvme0n1p4".into());
        assert_eq!(w.erased_paths(), ["/dev/nvme0n1p4"]);
        assert_eq!(w.target_mode(), Some(TargetMode::ReplacePartition { root_part: "/dev/nvme0n1p4".into(), efi_part: Some("/dev/nvme0n1p1".into()) }));
        w.set_mode(DiskMode::Manual);
        w.manual_root = Some("/dev/nvme0n1p4".into());
        w.toggle_manual_format(ManualSlot::Efi);
        assert_eq!(w.erased_paths(), ["/dev/nvme0n1p4", "/dev/nvme0n1p1"]);
        assert!(w.blocker(STEP_DISK).is_none());
        assert_eq!(disk_badges(w.selected_disk().unwrap()), ["EFI", "NTFS", "Linux"]);
        assert_eq!(transport_label(w.selected_disk().unwrap()), "NVMe");
        assert_eq!(human_size(1_024_209_543_168), "1 TB");
        assert_eq!(human_size(536_870_912_000), "537 GB");
    }

    #[test]
    fn other_systems_partitions_are_never_preselected() {
        let mut p = demo_probe();
        // NTFS-only disk: never preselected
        p.disks[0].partitions.retain(|q| q.fstype != "ext4");
        let mut w = Wizard::new(p, true, Vec::new(), 1.0);
        assert_eq!(w.replace_candidates().len(), 1);
        assert_eq!(w.replace_part, None);
        assert_eq!(w.manual_root, None);
        w.set_mode(DiskMode::Replace);
        assert_eq!(w.blocker(STEP_DISK).as_deref(), Some("Choose a partition"));
        w.select_replace("/dev/nvme0n1p3".into());
        assert!(w.blocker(STEP_DISK).is_none(), "a deliberate pick is allowed");

        // Ubuntu / CachyOS ext4 + btrfs drives: also NEVER preselected for formatting
        let mut p2 = demo_probe();
        p2.disks[0].partitions.push(PartInfo {
            path: "/dev/nvme0n1p5".into(),
            name: "nvme0n1p5".into(),
            size_bytes: 200 * crate::plan::GIB,
            fstype: "btrfs".into(),
            os_hint: Some("CachyOS".into()),
            ..Default::default()
        });
        let w2 = Wizard::new(p2, true, Vec::new(), 1.0);
        assert_eq!(w2.replace_part, None, "Ubuntu ext4 / CachyOS btrfs must never be preselected");
        assert_eq!(w2.manual_root, None, "Ubuntu ext4 / CachyOS btrfs must never be preselected");
    }

    #[test]
    fn account_autofill_and_validation() {
        let mut w = demo();
        for c in "Anna Smith".chars() {
            w.edit(Field::FullName, |t| t.insert(c));
        }
        assert_eq!((w.username.text.as_str(), w.hostname.text.as_str()), ("anna", "anna-pc"));
        w.edit(Field::Username, |t| t.set("ann"));
        assert_eq!(w.hostname.text, "ann-pc", "the computer name follows the user name");
        w.edit(Field::FullName, |t| t.insert('!'));
        assert_eq!(w.username.text, "ann", "a typed user name stays");
        w.edit(Field::Hostname, |t| t.set("box"));
        w.edit(Field::Username, |t| t.set("anna"));
        assert_eq!(w.hostname.text, "box", "a typed computer name stays");
        assert_eq!(w.blocker(STEP_ACCOUNT).as_deref(), Some("Choose a password"));
        w.edit(Field::Password, |t| t.set("pw"));
        w.edit(Field::Confirm, |t| t.set("px"));
        assert!(w.confirm_status().unwrap_err().contains("do not match"));
        w.edit(Field::Confirm, |t| t.set("pw"));
        assert!(w.blocker(STEP_ACCOUNT).is_none());
        w.edit(Field::Username, |t| t.set("root"));
        assert!(w.username_status().unwrap_err().contains("reserved"));
        w.edit(Field::Username, |t| t.set("Anna"));
        assert!(w.username_status().is_err());
        w.edit(Field::Hostname, |t| t.set("-x"));
        assert!(w.hostname_status().is_err());
    }

    pub fn filled() -> Wizard {
        let mut w = demo();
        w.set_locale("uk_UA.UTF-8");
        w.edit(Field::FullName, |t| t.set("Anna Smith"));
        w.edit(Field::Password, |t| t.set("secret"));
        w.edit(Field::Confirm, |t| t.set("secret"));
        w
    }

    #[test]
    fn flow_review_and_install() {
        let mut w = filled();
        assert!(!w.can_go(STEP_DISK), "not reached yet");
        for _ in 0..4 {
            assert!(w.next(), "blocked at {}: {:?}", w.step, w.blocker(w.step));
        }
        assert_eq!(w.step, STEP_REVIEW);
        let steps = w.review().unwrap();
        assert!(steps.iter().any(|s| s.destructive && s.detail.contains("/dev/nvme0n1")));
        assert!(w.start_install().is_none(), "needs the confirmation");
        w.confirm_erase = true;
        let plan = w.start_install().unwrap();
        assert_eq!(plan.oobe.scale, Some(2.0));
        assert_eq!(plan.oobe.theme, "dark");
        assert!(plan.oobe.apply_live_display);
        assert_eq!(plan.region.kb_switch, "ctrl_shift_release");
        assert_eq!(w.step, STEP_INSTALL);
        assert!(!w.can_go(STEP_REVIEW), "no going back while it runs");
        // stream a real dry run
        let (tx, rx) = std::sync::mpsc::channel();
        let opts = crate::runner::RunOptions { dry_run: true, target_dir: "/tmp/nfua-setup-root-ui-test/target".into(), ..Default::default() };
        let probe = w.probe.clone();
        crate::runner::run_install_with(&plan, &probe, &opts, tx).unwrap();
        for ev in rx {
            w.apply_event(&ev);
        }
        assert_eq!(w.install.phase, Phase::Done);
        assert_eq!(w.install.percent, 100.0);
        assert!(w.install.log.iter().filter(|l| l.contains("Copying system files:")).count() <= 1, "copy lines collapse");
    }

    #[test]
    fn failure_goes_back_to_review() {
        let mut w = filled();
        for _ in 0..4 {
            w.next();
        }
        w.confirm_erase = true;
        w.start_install().unwrap();
        w.apply_event(&ProgressEvent {
            step_idx: 2, step_count: 12, stage: "Formatting".into(), detail: "mkfs.btrfs failed".into(), percent: 3.0,
            speed_mbs: None, eta_secs: None, done: true, error: Some("mkfs.btrfs failed (exit 1)".into()),
        });
        assert!(matches!(&w.install.phase, Phase::Failed { stage, .. } if stage == "Formatting"));
        w.back_to_review();
        assert_eq!(w.step, STEP_REVIEW);
        assert!(!w.confirm_erase, "the confirmation is asked again");
        let mut w2 = filled();
        w2.install.phase = Phase::Running;
        w2.worker_lost();
        assert!(matches!(w2.install.phase, Phase::Failed { .. }));
    }

    #[test]
    fn review_lists_validator_errors() {
        let mut w = filled();
        w.probe.squashfs_path = None;
        let e = w.review().unwrap_err();
        assert!(e.iter().any(|x| x.contains("squashfs")));
        assert!(w.blocker(STEP_REVIEW).is_some());
    }

    #[test]
    fn shrink_slider_presets_clamping_and_refresh() {
        use crate::plan::GIB;
        use crate::shrink::ShrinkPreset;
        let mut w = demo();
        let cands = w.shrink_candidates();
        assert_eq!(cands.len(), 2, "nvme0n1p3 (NTFS) and nvme0n1p4 (ext4) in demo fixture are eligible");
        assert_eq!(w.shrink_part.as_deref(), Some("/dev/nvme0n1p3"), "largest eligible partition preselected");

        w.set_mode(DiskMode::Shrink);
        assert_eq!(w.mode, DiskMode::Shrink);
        assert!(w.blocker(STEP_DISK).is_none());
        let b = w.selected_shrink_bounds().unwrap();
        assert_eq!(w.shrink_nfua_bytes, b.preset_nfua(ShrinkPreset::Balanced));

        // Ratio 0.0 tries Existing=0 -> clamped to min_existing, so nfua_alloc == max_nfua
        w.set_shrink_ratio(0.0);
        assert_eq!(w.shrink_nfua_bytes, b.max_nfua_bytes);
        let sp = w.selected_shrink_plan().unwrap();
        assert_eq!(sp.new_existing_bytes, b.min_existing_bytes);
        assert_eq!(sp.nfua_alloc_bytes, b.max_nfua_bytes);
        assert!(sp.resize_cmd_preview.iter().any(|c| c.contains("ntfsresize")));

        // Ratio 1.0 tries Existing=100% -> clamped to NFUA min 20 GiB
        w.set_shrink_ratio(1.0);
        assert_eq!(w.shrink_nfua_bytes, 20 * GIB);
        let sp = w.selected_shrink_plan().unwrap();
        assert_eq!(sp.nfua_alloc_bytes, 20 * GIB);

        // Presets
        w.apply_shrink_preset(ShrinkPreset::MaxNfua);
        assert_eq!(w.shrink_nfua_bytes, b.max_nfua_bytes);
        w.apply_shrink_preset(ShrinkPreset::CompactNfua);
        assert_eq!(w.shrink_nfua_bytes, b.preset_nfua(ShrinkPreset::CompactNfua));

        // Switching to the ext4 candidate updates command preview and bounds
        w.select_shrink("/dev/nvme0n1p4".into());
        let sp_ext = w.selected_shrink_plan().unwrap();
        assert!(sp_ext.resize_cmd_preview.iter().any(|c| c.contains("resize2fs")));

        // Refreshing when selected shrink partition is removed falls back cleanly
        let mut p = demo_probe();
        p.disks[0].partitions.retain(|q| q.path != "/dev/nvme0n1p4");
        w.refresh_probe(p);
        assert_eq!(w.shrink_part.as_deref(), Some("/dev/nvme0n1p3"));
        assert_eq!(w.mode, DiskMode::Shrink);

        // Refreshing with a fast probe (used_bytes = None on unchanged partitions) preserves cached used_bytes and Shrink mode
        let mut p2 = demo_probe();
        for q in &mut p2.disks[0].partitions {
            q.used_bytes = None;
        }
        w.refresh_probe(p2);
        assert!(!w.shrink_candidates().is_empty(), "cached used_bytes carried forward for unchanged partitions");
        assert_eq!(w.mode, DiskMode::Shrink, "Refresh in Shrink must never silently escalate to Erase");

        // Even when no eligible partition actually remains, mode stays Shrink (NEVER silently escalates to Erase)
        let mut p3 = demo_probe();
        p3.disks[0].partitions.retain(|q| q.is_esp);
        w.refresh_probe(p3);
        assert!(w.shrink_candidates().is_empty());
        assert_eq!(w.mode, DiskMode::Shrink, "must never silently escalate Shrink into Erase");
        assert!(w.blocker(STEP_DISK).is_some());
    }

    #[test]
    fn luks2_toggle_strength_and_disk_blocker() {
        use crate::plan::PassphraseStrength;
        let mut w = filled();
        w.set_mode(DiskMode::Erase);
        assert!(w.blocker(STEP_DISK).is_none());

        w.toggle_luks2();
        assert!(w.encrypt_luks2);
        assert_eq!(w.blocker(STEP_DISK).as_deref(), Some("Enter an encryption passphrase"));

        // Short (< 8 chars) blocked
        w.edit(Field::LuksPassphrase, |t| t.set("abc123"));
        assert_eq!(w.luks_strength(), PassphraseStrength::Weak);
        assert!(w.blocker(STEP_DISK).unwrap().contains("8"));

        // Non-ASCII passphrase blocked with ASCII hint
        w.edit(Field::LuksPassphrase, |t| t.set("Пароль#2026"));
        w.edit(Field::LuksConfirm, |t| t.set("Пароль#2026"));
        assert!(w.blocker(STEP_DISK).unwrap().contains("ASCII"));

        // Length >= 8 but mismatch blocked
        w.edit(Field::LuksPassphrase, |t| t.set("CorrectHorse#2026"));
        assert!(matches!(w.luks_strength(), PassphraseStrength::Strong | PassphraseStrength::VeryStrong));
        w.edit(Field::LuksConfirm, |t| t.set("Mismatch#2026"));
        assert_eq!(w.blocker(STEP_DISK).as_deref(), Some("Encryption passphrases do not match"));

        // Matching strong ASCII passphrase unblocks and passes review with separate /boot
        w.edit(Field::LuksConfirm, |t| t.set("CorrectHorse#2026"));
        assert!(w.blocker(STEP_DISK).is_none());
        let plan = w.build_plan().unwrap();
        assert!(plan.encrypt_luks2);
        assert_eq!(plan.luks_passphrase, "CorrectHorse#2026");
        let summary = w.review().unwrap();
        assert!(summary.iter().any(|s| s.detail.contains("LUKS2") && s.detail.contains("1024 MiB ext4 /boot")));

        // Switching to Shrink / Replace / Manual disables LUKS2 cleanly (P0-1 requires separate unencrypted /boot)
        w.focus = Some(Field::LuksPassphrase);
        w.set_mode(DiskMode::Shrink);
        assert!(!w.encrypt_luks2);
        assert_eq!(w.focus, None);
        w.toggle_luks2();
        assert!(!w.encrypt_luks2, "Shrink must not allow enabling LUKS2");
        w.set_mode(DiskMode::Replace);
        w.toggle_luks2();
        assert!(!w.encrypt_luks2, "Replace must not allow enabling LUKS2");
        w.set_mode(DiskMode::Manual);
        w.toggle_luks2();
        assert!(!w.encrypt_luks2, "Manual must not allow enabling LUKS2");

        // Back to Erase mode: disabling clears focus on passphrase fields and omits passphrase from built plan
        w.set_mode(DiskMode::Erase);
        w.toggle_luks2();
        assert!(w.encrypt_luks2);
        w.focus = Some(Field::LuksPassphrase);
        w.toggle_luks2();
        assert!(!w.encrypt_luks2);
        assert_eq!(w.focus, None);
        let plan_no_enc = w.build_plan().unwrap();
        assert!(!plan_no_enc.encrypt_luks2);
        assert!(plan_no_enc.luks_passphrase.is_empty());
    }

    #[test]
    fn all_111_languages_and_step1_live_i18n_switching() {
        use nfua_common_rs::i18n::{self, MsgKey};
        let mut w = demo();
        let all = Wizard::i18n_languages();
        assert_eq!(all.len(), 111);
        assert_eq!(w.languages_filtered().len(), 111);

        // Zero Russian anywhere in the 50-language picker
        for m in all {
            assert!(!m.code.to_ascii_lowercase().starts_with("ru"));
            assert!(!m.english_name.to_ascii_lowercase().contains("russian"));
            assert!(!m.native_name.to_ascii_lowercase().contains("рус"));
            assert!(!m.posix_locale.to_ascii_lowercase().starts_with("ru"));
        }

        // Flagship quick pills match English, Ukrainian, German, French, Spanish, Polish, Japanese
        assert_eq!(LANG_FLAGSHIP_CODES, ["en", "uk", "de", "fr", "es", "pl", "ja"]);
        for c in LANG_FLAGSHIP_CODES {
            assert!(i18n::find_locale(c).is_some(), "missing flagship {c}");
        }

        // Search filter works by native name, English name, BCP-47 code, and RTL keyword
        w.edit(Field::LangFilter, |t| t.set("rtl"));
        let rtl_codes: Vec<&str> = w.languages_filtered().iter().map(|m| m.code).collect();
        assert_eq!(rtl_codes, ["ar", "he", "ur", "fa", "ps", "ckb", "sd"]);

        w.edit(Field::LangFilter, |t| t.set("укра"));
        assert_eq!(w.languages_filtered().iter().map(|m| m.code).collect::<Vec<_>>(), ["uk"]);

        w.edit(Field::LangFilter, |t| t.set("russian"));
        assert!(w.languages_filtered().is_empty());

        w.edit(Field::LangFilter, |t| t.set(""));
        assert_eq!(w.languages_filtered().len(), 111);

        // Live Step 1 UI switching across en, uk, de, ja
        for (code, posix, kb_m, kb_e) in [
            ("en", "en_US.UTF-8", "us", None),
            ("uk", "uk_UA.UTF-8", "us", Some("ua")),
            ("de", "de_DE.UTF-8", "de", None),
            ("ja", "ja_JP.UTF-8", "us", Some("jp")),
        ] {
            w.set_locale(code);
            assert_eq!(w.locale_code, code);
            assert_eq!(w.locale, posix);
            assert_eq!(w.kb_main, kb_m);
            assert_eq!(w.kb_extra.as_deref(), kb_e);

            for key in [
                MsgKey::WelcomeToNfua,
                MsgKey::InstallNfua,
                MsgKey::TryLive,
                MsgKey::Back,
                MsgKey::Next,
                MsgKey::Cancel,
                MsgKey::Finish,
                MsgKey::Language,
                MsgKey::Keyboard,
            ] {
                assert_eq!(w.tr(key), i18n::t_for(code, key));
                assert!(!w.tr(key).is_empty());
            }
            assert_eq!(w.build_plan().unwrap().locale_code, code);
        }

        // Distinct translated chrome check
        w.set_locale("uk");
        assert_eq!(w.tr(MsgKey::WelcomeToNfua), "Ласкаво просимо до NFUA OS");
        assert_eq!(w.tr(MsgKey::TryLive), "Спробувати без установлення");
        w.set_locale("de");
        assert_eq!(w.tr(MsgKey::WelcomeToNfua), "Willkommen bei NFUA OS");
        assert_eq!(w.tr(MsgKey::Next), "Weiter");
        w.set_locale("ja");
        assert_eq!(w.tr(MsgKey::WelcomeToNfua), "NFUA OS へようこそ");
        assert_eq!(w.tr(MsgKey::Language), "言語");

        // Russian tags are strictly ignored without altering state
        w.set_locale("ru");
        assert_eq!(w.locale_code, "ja");
        w.set_locale("ru_RU.UTF-8");
        assert_eq!(w.locale_code, "ja");
    }

    #[test]
    fn step1_auto_suggests_lang_extras_for_cjk_and_complex_only_when_online() {
        // Offline: CJK leaves install_lang_extras = false and checkbox is disabled (toggle is a no-op)
        let mut off_probe = demo_probe();
        off_probe.online = false;
        let mut w_off = Wizard::new(off_probe, true, Vec::new(), 1.0);
        assert!(!w_off.install_lang_extras);
        w_off.set_locale("ja");
        assert!(!w_off.install_lang_extras, "offline should not auto-check download extras");
        w_off.toggle_lang_extras();
        assert!(!w_off.install_lang_extras, "offline toggle must stay disabled");

        // Online: CJK / Vietnamese / complex scripts auto-suggest true; Latin/Cyrillic stay false
        let mut on_probe = demo_probe();
        on_probe.online = true;
        let mut w_on = Wizard::new(on_probe, true, Vec::new(), 1.0);
        assert!(!w_on.install_lang_extras);

        for code in ["zh-Hans", "zh-Hant", "ja", "ko", "vi", "th", "hi", "ar"] {
            w_on.set_locale(code);
            assert!(w_on.install_lang_extras, "{code} online must auto-suggest install_lang_extras = true");
            assert!(w_on.build_plan().unwrap().install_lang_extras);
        }

        // Switching back to Latin/Cyrillic resets install_lang_extras = false
        for std_code in ["uk", "en", "de", "fr", "pl"] {
            w_on.set_locale(std_code);
            assert!(!w_on.install_lang_extras, "{std_code} must default install_lang_extras = false");
            w_on.toggle_lang_extras();
            assert!(!w_on.install_lang_extras, "toggle must be a no-op for {std_code}");
            assert!(!w_on.build_plan().unwrap().install_lang_extras);
        }
    }

    #[test]
    fn refresh_in_shrink_never_escalates_to_erase_and_preserves_cached_used_bytes() {
        let mut w = demo();
        w.set_mode(DiskMode::Shrink);
        assert_eq!(w.mode, DiskMode::Shrink);
        let orig_used = w.probe.partition("/dev/nvme0n1p3").unwrap().1.used_bytes;
        assert!(orig_used.is_some());
        // Simulate fast probe after Refresh (no used_bytes, generic os_hint)
        let mut fast = demo_probe();
        for q in &mut fast.disks[0].partitions {
            q.used_bytes = None;
            q.os_hint = Some("NTFS data / other system".into());
        }
        // Give prior probe an enriched os_hint to verify it carries forward too
        w.probe.disks[0].partitions.iter_mut().find(|q| q.path == "/dev/nvme0n1p3").unwrap().os_hint = Some("Windows 11".into());
        w.refresh_probe(fast);
        assert_eq!(w.mode, DiskMode::Shrink, "Refresh in Shrink must NEVER escalate to Erase");
        assert!(w.probe_enriching, "refresh_probe marks probe_enriching = true");
        let p3 = w.probe.partition("/dev/nvme0n1p3").unwrap().1;
        assert_eq!(p3.used_bytes, orig_used, "cached used_bytes preserved for matching partition");
        assert_eq!(p3.os_hint.as_deref(), Some("Windows 11"), "cached enriched os_hint preserved");
    }

    #[test]
    fn select_disk_in_replace_on_ntfs_only_disk_never_escalates_to_erase() {
        const G: u64 = crate::plan::GIB;
        let mut probe = arena_probe();
        // Add an NTFS-only second disk with a single Windows partition + ESP
        probe.disks.push(DiskInfo {
            path: "/dev/nvme1n1".into(),
            name: "nvme1n1".into(),
            size_bytes: 500 * G,
            pttype: "gpt".into(),
            partitions: vec![
                PartInfo {
                    path: "/dev/nvme1n1p1".into(),
                    name: "nvme1n1p1".into(),
                    size_bytes: 512 << 20,
                    fstype: "vfat".into(),
                    is_esp: true,
                    parttype: crate::probe::ESP_PARTTYPE.into(),
                    ..Default::default()
                },
                PartInfo {
                    path: "/dev/nvme1n1p2".into(),
                    name: "nvme1n1p2".into(),
                    size_bytes: 400 * G,
                    fstype: "ntfs".into(),
                    os_hint: Some("Windows 11".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let mut w = Wizard::new(probe, true, Vec::new(), 1.0);
        w.select_disk("/dev/sdb");
        w.set_mode(DiskMode::Replace);
        assert_eq!(w.mode, DiskMode::Replace);
        w.select_disk("/dev/nvme1n1");
        assert_eq!(w.mode, DiskMode::Replace, "select_disk on NTFS-only disk must NEVER escalate to Erase");
        assert_eq!(w.replace_part, None, "NTFS partition must not be auto-selected");
        assert_eq!(w.blocker(STEP_DISK).as_deref(), Some("Choose a partition"));
    }

    #[test]
    fn sticky_manual_format_efi_and_home_reset_on_switch_and_refresh() {
        const G: u64 = crate::plan::GIB;
        let mut p = arena_probe();
        // Add an unformatted ESP on sdb
        p.disks[1].partitions.push(PartInfo {
            path: "/dev/sdb9".into(),
            name: "sdb9".into(),
            size_bytes: 512 << 20,
            fstype: String::new(),
            is_esp: true,
            parttype: crate::probe::ESP_PARTTYPE.into(),
            ..Default::default()
        });
        let mut w = Wizard::new(p, true, Vec::new(), 1.0);
        w.select_disk("/dev/sdb");
        w.set_mode(DiskMode::Manual);
        // Switching to unformatted ESP sets manual_format_efi = true
        w.set_manual_efi(Some("/dev/sdb9".into()));
        assert!(w.manual_format_efi);
        // Switching to existing formatted ESP resets manual_format_efi = false
        w.set_manual_efi(Some("/dev/sdb2".into()));
        assert!(!w.manual_format_efi, "format flag must NOT stick onto an existing shared ESP");
        // User checks Format on /dev/sdb2, then switches root to another disk whose ESP is /dev/sdd3
        w.toggle_manual_format(ManualSlot::Efi);
        assert!(w.manual_format_efi);
        w.set_manual_root("/dev/sdd4".into());
        assert_eq!(w.manual_efi.as_deref(), Some("/dev/sdd3"));
        assert!(!w.manual_format_efi, "set_manual_root switching ESP must reset manual_format_efi");
        // Switching manual_efi to None also clears manual_format_efi
        w.toggle_manual_format(ManualSlot::Efi);
        assert!(w.manual_format_efi);
        w.set_manual_efi(None);
        assert!(!w.manual_format_efi);

        // Home format flag resets when switching home partition or clearing it
        w.set_manual_home(Some("/dev/sdb3".into()));
        assert!(!w.manual_format_home);
        w.toggle_manual_format(ManualSlot::Home);
        assert!(w.manual_format_home);
        w.set_manual_home(Some("/dev/sdb4".into()));
        assert!(!w.manual_format_home, "manual_format_home must reset on partition change");
        w.toggle_manual_format(ManualSlot::Home);
        assert!(w.manual_format_home);
        // Refreshing when home partition was deleted resets manual_format_home
        let mut p2 = arena_probe();
        p2.disks[1].partitions.retain(|q| q.path != "/dev/sdb4");
        w.refresh_probe(p2);
        assert_eq!(w.manual_home, None);
        assert!(!w.manual_format_home, "manual_format_home must reset when home becomes None on refresh");
        let _ = G;
    }

    #[test]
    fn safe_default_only_preselects_unformatted_never_populated_fs() {
        const G: u64 = crate::plan::GIB;
        let mk = |path: &str, fs: &str, size: u64| PartInfo {
            path: path.into(),
            name: path.trim_start_matches("/dev/").into(),
            size_bytes: size,
            fstype: fs.into(),
            ..Default::default()
        };
        let ext4 = mk("/dev/sda1", "ext4", 200 * G);
        let btrfs = mk("/dev/sda2", "btrfs", 300 * G);
        let xfs = mk("/dev/sda3", "xfs", 150 * G);
        let ntfs = mk("/dev/sda4", "ntfs", 500 * G);
        let empty_small = mk("/dev/sda5", "", 50 * G);
        let empty_big = mk("/dev/sda6", "", 120 * G);

        assert_eq!(safe_default(&[&ext4, &btrfs, &xfs, &ntfs]), None, "never preselect populated filesystems");
        assert_eq!(
            safe_default(&[&ext4, &btrfs, &ntfs, &empty_small, &empty_big]).as_deref(),
            Some("/dev/sda6"),
            "picks largest unformatted partition only"
        );
    }

    #[test]
    fn apply_probe_enrichment_sets_balanced_and_clears_confirm_on_os_hint_change() {
        let mut p = demo_probe();
        for q in &mut p.disks[0].partitions {
            q.used_bytes = None;
            q.os_hint = Some("NTFS data / other system".into());
        }
        let mut w = Wizard::new(p, true, Vec::new(), 1.0);
        assert_eq!(w.shrink_part, None);
        w.confirm_erase = true;

        let p3 = w.probe.partition("/dev/nvme0n1p3").unwrap().1;
        let mut part_identities = std::collections::HashMap::new();
        part_identities.insert(
            p3.path.clone(),
            crate::probe::PartIdentity {
                uuid: p3.uuid.clone(),
                size_bytes: p3.size_bytes,
                fstype: p3.fstype.clone(),
                ..Default::default()
            },
        );
        let enr = crate::probe::ProbeEnrichment {
            os_entries: vec![crate::probe::OsProberEntry {
                device: "/dev/nvme0n1p3".into(),
                long_name: "Windows 11".into(),
                short_name: "Windows".into(),
                kind: "efi".into(),
            }],
            used_bytes: vec![("/dev/nvme0n1p3".into(), 60 * crate::plan::GIB)],
            part_identities,
        };
        w.apply_probe_enrichment(&enr);
        assert_eq!(w.shrink_part.as_deref(), Some("/dev/nvme0n1p3"));
        let b = w.selected_shrink_bounds().unwrap();
        assert_eq!(
            w.shrink_nfua_bytes,
            b.preset_nfua(crate::shrink::ShrinkPreset::Balanced),
            "None -> Some shrink transition must pick Balanced preset"
        );
        assert!(!w.confirm_erase, "os_hint change on target disk/partition must clear confirm_erase");
    }

    #[test]
    fn wizard_go_leaving_failed_resets_confirm_and_install_phase() {
        let mut w = filled();
        for _ in 0..4 {
            assert!(w.next());
        }
        w.confirm_erase = true;
        w.start_install().unwrap();
        w.apply_event(&ProgressEvent {
            step_idx: 2,
            step_count: 12,
            stage: "Formatting".into(),
            detail: "boom".into(),
            percent: 5.0,
            speed_mbs: None,
            eta_secs: None,
            done: true,
            error: Some("boom".into()),
        });
        assert!(matches!(w.install.phase, Phase::Failed { .. }));
        w.confirm_erase = true;
        w.go(STEP_DISK);
        assert_eq!(w.step, STEP_DISK);
        assert_eq!(w.install.phase, Phase::NotStarted);
        assert!(!w.confirm_erase);
        assert_eq!(w.reached, STEP_REVIEW);
    }

    #[test]
    fn esp_choices_filters_small_esps_and_manual_parts_skips_active_root_disk() {
        const G: u64 = crate::plan::GIB;
        let mut p = arena_probe();
        // Tiny 32 MiB ESP must be filtered out of esp_choices()
        p.disks[1].partitions.push(PartInfo {
            path: "/dev/sdb8".into(),
            name: "sdb8".into(),
            size_bytes: 32 << 20,
            fstype: "vfat".into(),
            is_esp: true,
            parttype: crate::probe::ESP_PARTTYPE.into(),
            ..Default::default()
        });
        // Mark /dev/sdd as active_root_disk via probe.active_root_disk only
        p.active_root_disk = Some("/dev/sdd".into());
        let w = Wizard::new(p, true, Vec::new(), 1.0);
        let esps: Vec<&str> = w.esp_choices().iter().map(|q| q.path.as_str()).collect();
        assert_eq!(esps, vec!["/dev/sdb2"], "tiny ESP and active_root_disk ESP must be excluded");
        assert!(w.manual_parts().iter().all(|q| !q.path.starts_with("/dev/sdd")), "active_root_disk excluded from manual_parts");
        let _ = G;
    }

    #[test]
    fn disk_and_replace_scroll_clamping_and_auto_scroll() {
        const G: u64 = crate::plan::GIB;
        let mut p = arena_probe();
        for idx in 0..4 {
            let path = format!("/dev/sd{}", (b'e' + idx) as char);
            p.disks.push(DiskInfo {
                path: path.clone(),
                name: path.trim_start_matches("/dev/").into(),
                size_bytes: 200 * G,
                pttype: "gpt".into(),
                partitions: (1..=6)
                    .map(|n| PartInfo {
                        path: format!("{path}{n}"),
                        name: format!("sd{}{n}", (b'e' + idx) as char),
                        size_bytes: 30 * G,
                        fstype: "ext4".into(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            });
        }
        let mut w = Wizard::new(p, true, Vec::new(), 1.0);
        assert_eq!(w.disk_scroll, 0);
        w.scroll_disks(100);
        assert_eq!(w.disk_scroll, w.probe.disks.len() - 3);
        w.scroll_disks(-100);
        assert_eq!(w.disk_scroll, 0);
        // Selecting the last disk auto-scrolls disk_scroll so it's visible
        w.select_disk("/dev/sdh");
        let last_idx = w.probe.disks.iter().position(|d| d.path == "/dev/sdh").unwrap();
        assert!(last_idx >= w.disk_scroll && last_idx < w.disk_scroll + 3);
        // Selecting the 6th replace candidate auto-scrolls replace_scroll
        w.select_replace("/dev/sdh6".into());
        assert_eq!(w.replace_scroll, 2);
        w.select_replace("/dev/sdh1".into());
        assert_eq!(w.replace_scroll, 0);
    }

    #[test]
    fn textfield_paste_and_ctrl_backspace() {
        let mut tf = TextField::with("hello world  ");
        tf.backspace_word();
        assert_eq!(tf.text, "hello ");
        tf.backspace_word();
        assert_eq!(tf.text, "");
        tf.paste("alpha\nbeta\tgamma");
        assert_eq!(tf.text, "alphabetagamma");
        tf.select_all();
        tf.paste("replaced");
        assert_eq!(tf.text, "replaced");
        assert!(!tf.all);
    }

    #[test]
    fn disk_badges_show_detected_os_hint_and_other_disk_reassurance() {
        let mut p = demo_probe();
        p.disks[0].partitions[1].os_hint = Some("Ubuntu 24.04".into());
        let badges = disk_badges(&p.disks[0]);
        assert!(badges.iter().any(|b| b == "Ubuntu 24.04"), "badges={badges:?}");
        assert!(!badges.iter().any(|b| b == "NTFS"), "detected OS replaces bare NTFS: {badges:?}");

        // Second non-live disk with another OS triggers reassurance line
        p.disks.push(DiskInfo {
            path: "/dev/nvme1n1".into(),
            name: "nvme1n1".into(),
            model: "Secondary NVMe".into(),
            size_bytes: 500_000_000_000,
            transport: "nvme".into(),
            pttype: "gpt".into(),
            partitions: vec![PartInfo {
                path: "/dev/nvme1n1p1".into(),
                name: "nvme1n1p1".into(),
                size_bytes: 499_000_000_000,
                fstype: "ext4".into(),
                os_hint: Some("Fedora 41".into()),
                ..Default::default()
            }],
            ..Default::default()
        });
        let w = Wizard::new(p, true, Vec::new(), 1.0);
        assert!(w.other_disk_has_os());
    }

    #[test]
    fn filter_commit_preserves_current_selection_and_shrink_steps_5gib() {
        let mut w = demo();
        w.set_locale("uk");
        w.edit(Field::LangFilter, |t| t.set("u"));
        // "uk" (Ukrainian) is still in the filtered list for "u": Enter must NOT snap to first
        assert!(!w.commit_lang_filter());
        assert_eq!(w.locale_code, "uk");
        // Filter out Ukrainian: Enter picks the first matching locale
        w.edit(Field::LangFilter, |t| t.set("ja"));
        assert!(w.commit_lang_filter());
        assert_eq!(w.locale_code, "ja");

        w.set_timezone("Europe/Kyiv");
        w.edit(Field::TzFilter, |t| t.set("Europe"));
        assert!(!w.commit_tz_filter());
        assert_eq!(w.timezone, "Europe/Kyiv");

        w.set_mode(DiskMode::Shrink);
        let before = w.shrink_nfua_bytes;
        assert!(w.step_shrink(-5));
        assert_eq!(w.shrink_nfua_bytes, before + 5 * crate::plan::GIB);
        assert!(w.step_shrink(5));
        assert_eq!(w.shrink_nfua_bytes, before);
    }
}
