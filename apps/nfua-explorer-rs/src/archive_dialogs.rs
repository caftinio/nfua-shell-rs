//! Archive dialogs: Compress… (name, format, level, threads, password) and the zip-bomb
//! warning with its "I understand" box.
//!
//! Both are laid out in logical pixels and snapped edge by edge to the physical grid, so
//! neighbouring boxes never leave a seam at 125/150/175 % and every border is the same width.

use std::time::Duration;

use nfua_archive_core::{ArchiveFormat, Level};
use nfua_common_rs::i18n;
use nfua_common_rs::shm_surface::{PhysicalKeys, ShmSurface, XK_ESCAPE, XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE};
use nfua_common_rs::snap::{snap, snap_border, snap_rect};
use nfua_common_rs::text::{FontRole, TextEngine};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::Window;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use zeroize::{Zeroize, Zeroizing};

use crate::dialogs_ui::{draw_button, draw_checkbox, hit_rect, ModalWin, XK_BACKSPACE, XK_ISO_LEFT_TAB, XK_TAB};
use crate::theme_pal::{ExplorerPalette, Rgb};

/// The warning red (title band, inline errors on light themes).
pub const WARN_RED: Rgb = (0xc4, 0x2b, 0x1c);
const XK_KP_ENTER: u32 = 0xff8d;
/// Longest password the fields take, in bytes. The buffers never grow past it, so no copy of
/// a password is ever left behind by a reallocation.
const PW_CAP: usize = 1024;

/// Physical `(x, y, w, h)` as the dialog helpers take it.
pub(crate) type R = (i32, i32, i32, i32);

/// English or Ukrainian, following the active locale.
pub(crate) fn tl(en: &'static str, uk: &'static str) -> &'static str {
    tl_in(i18n::current_locale(), en, uk)
}

/// English or Ukrainian for `loc`.
fn tl_in(loc: &str, en: &'static str, uk: &'static str) -> &'static str {
    if loc == "uk" {
        uk
    } else {
        en
    }
}

fn sr(lx: f32, ly: f32, lw: f32, lh: f32, s: f32) -> R {
    let r = snap_rect(lx, ly, lw, lh, s);
    (r[0], r[1], r[2], r[3])
}

/// Formats the Compress dialog offers, in its cycling order.
pub const COMPRESS_FORMATS: [ArchiveFormat; 7] = [
    ArchiveFormat::Zip,
    ArchiveFormat::TarZst,
    ArchiveFormat::TarXz,
    ArchiveFormat::TarGz,
    ArchiveFormat::TarBz2,
    ArchiveFormat::SevenZ,
    ArchiveFormat::Tar,
];

const LEVELS: [Level; 6] = [Level::Store, Level::Fastest, Level::Fast, Level::Normal, Level::Maximum, Level::Ultra];

fn level_label(l: Level, loc: &str) -> &'static str {
    match l {
        Level::Store => tl_in(loc, "Store", "Без стиснення"),
        Level::Fastest => tl_in(loc, "Fastest", "Найшвидше"),
        Level::Fast => tl_in(loc, "Fast", "Швидко"),
        Level::Normal => tl_in(loc, "Normal", "Звичайне"),
        Level::Maximum => tl_in(loc, "Maximum", "Максимальне"),
        Level::Ultra => tl_in(loc, "Ultra", "Ультра"),
    }
}

/// `0` = "Auto (N)", anything else is that many threads.
fn thread_label_in(loc: &str, choice: usize, auto: usize, game_running: bool) -> String {
    let auto_word = tl_in(loc, "Auto", "Авто");
    match (choice, game_running) {
        (0, false) => format!("{auto_word} ({auto})"),
        (0, true) => format!("{auto_word} ({auto}, {})", tl_in(loc, "game running: background cores only", "запущено гру: лише фонові ядра")),
        (n, _) => n.to_string(),
    }
}

/// Step through `0..len` with wrap-around.
fn cycle_index(i: usize, len: usize, delta: i32) -> usize {
    let len = len.max(1) as i32;
    ((i as i32 + delta).rem_euclid(len)) as usize
}

/// The stem the user typed, without an extension that duplicates the chosen format.
pub(crate) fn clean_stem(stem: &str, fmt: ArchiveFormat) -> String {
    let t = stem.trim();
    let suffix = format!(".{}", fmt.extension());
    if t.len() > suffix.len() && t.to_ascii_lowercase().ends_with(&suffix) {
        t[..t.len() - suffix.len()].trim_end().to_string()
    } else {
        t.to_string()
    }
}

/// Archive file name for a stem and format (`Photos` + zip -> `Photos.zip`).
pub(crate) fn full_name(stem: &str, fmt: ArchiveFormat) -> String {
    format!("{}.{}", clean_stem(stem, fmt), fmt.extension())
}

/// Why the Compress dialog's OK is blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompressProblem {
    EmptyName,
    BadName,
    Mismatch,
}

impl CompressProblem {
    fn message(self, loc: &str) -> &'static str {
        match self {
            Self::EmptyName => tl_in(loc, "Type a name for the archive.", "Введіть назву архіву."),
            Self::BadName => tl_in(loc, "A name cannot contain / or be . or ..", "Назва не може містити / або бути . чи .."),
            Self::Mismatch => tl_in(loc, "The passwords do not match.", "Паролі не збігаються."),
        }
    }
}

/// Check the name and the two password fields (the passwords count only for formats that take one).
pub(crate) fn validate_compress(stem: &str, fmt: ArchiveFormat, pw: &str, repeat: &str) -> Result<(), CompressProblem> {
    let s = clean_stem(stem, fmt);
    if s.is_empty() {
        return Err(CompressProblem::EmptyName);
    }
    if s.contains('/') || s.contains('\0') || s == "." || s == ".." {
        return Err(CompressProblem::BadName);
    }
    if fmt.can_encrypt() && pw != repeat {
        return Err(CompressProblem::Mismatch);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Name,
    Format,
    Level,
    Threads,
    Password,
    Repeat,
    EncryptNames,
    Symlinks,
    OneFs,
}

/// Everything the Compress dialog edits.
struct CompressState {
    stem: String,
    fmt_i: usize,
    level_i: usize,
    threads: usize,
    auto_threads: usize,
    game_running: bool,
    pw: Zeroizing<String>,
    repeat: Zeroizing<String>,
    encrypt_names: bool,
    store_symlinks: bool,
    one_fs: bool,
    focus: Focus,
    /// OK was pressed once: show the error even before the repeat field has text.
    tried_ok: bool,
}

impl CompressState {
    fn new(default_stem: &str, auto_threads: usize, game_running: bool) -> Self {
        Self {
            stem: default_stem.to_string(),
            fmt_i: 0,
            level_i: 3,
            threads: 0,
            auto_threads: auto_threads.max(1),
            game_running,
            pw: Zeroizing::new(String::with_capacity(PW_CAP)),
            repeat: Zeroizing::new(String::with_capacity(PW_CAP)),
            encrypt_names: false,
            store_symlinks: true,
            one_fs: true,
            focus: Focus::Name,
            tried_ok: false,
        }
    }

    fn fmt(&self) -> ArchiveFormat {
        COMPRESS_FORMATS[self.fmt_i]
    }

    fn encrypt_names_enabled(&self) -> bool {
        self.fmt() == ArchiveFormat::SevenZ
    }

    fn focus_order(&self) -> Vec<Focus> {
        let mut v = vec![Focus::Name, Focus::Format, Focus::Level, Focus::Threads];
        if self.fmt().can_encrypt() {
            v.extend([Focus::Password, Focus::Repeat]);
        }
        if self.encrypt_names_enabled() {
            v.push(Focus::EncryptNames);
        }
        v.extend([Focus::Symlinks, Focus::OneFs]);
        v
    }

    fn step_focus(&mut self, back: bool) {
        let order = self.focus_order();
        let i = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        self.focus = order[cycle_index(i, order.len(), if back { -1 } else { 1 })];
    }

    fn set_format(&mut self, i: usize) {
        let old = self.fmt();
        self.fmt_i = i % COMPRESS_FORMATS.len();
        // Drop an extension the user typed for the old format so the shown one stays right.
        self.stem = clean_stem(&self.stem, old);
        if !self.fmt().can_encrypt() {
            self.pw.zeroize();
            self.repeat.zeroize();
        }
        if !self.encrypt_names_enabled() {
            self.encrypt_names = false;
        }
        if !self.focus_order().contains(&self.focus) {
            self.focus = Focus::Format;
        }
    }

    /// ←/→ or a click on one of the three choosers.
    fn cycle(&mut self, which: Focus, delta: i32) -> bool {
        match which {
            Focus::Format => self.set_format(cycle_index(self.fmt_i, COMPRESS_FORMATS.len(), delta)),
            Focus::Level => self.level_i = cycle_index(self.level_i, LEVELS.len(), delta),
            Focus::Threads => self.threads = cycle_index(self.threads, self.auto_threads + 1, delta),
            _ => return false,
        }
        true
    }

    fn toggle(&mut self, which: Focus) -> bool {
        match which {
            Focus::EncryptNames if self.encrypt_names_enabled() => self.encrypt_names = !self.encrypt_names,
            Focus::Symlinks => self.store_symlinks = !self.store_symlinks,
            Focus::OneFs => self.one_fs = !self.one_fs,
            _ => return false,
        }
        true
    }

    fn problem(&self) -> Option<CompressProblem> {
        validate_compress(&self.stem, self.fmt(), &self.pw, &self.repeat).err()
    }

    /// The error worth showing now (a mismatch only once the second field has text or OK was hit).
    fn shown_problem(&self) -> Option<CompressProblem> {
        match self.problem() {
            Some(CompressProblem::Mismatch) if self.repeat.is_empty() && !self.tried_ok => None,
            Some(CompressProblem::EmptyName) if !self.tried_ok => None,
            p => p,
        }
    }

    /// Type into the focused text field.
    fn type_char(&mut self, ch: char) -> bool {
        match self.focus {
            Focus::Name => {
                if !ch.is_control() && self.stem.chars().count() < 240 {
                    self.stem.push(ch);
                    return true;
                }
                false
            }
            Focus::Password | Focus::Repeat => {
                let buf = if self.focus == Focus::Password { &mut self.pw } else { &mut self.repeat };
                if !ch.is_control() && buf.len() + ch.len_utf8() <= PW_CAP {
                    buf.push(ch);
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    fn backspace(&mut self, all: bool) -> bool {
        let buf: &mut String = match self.focus {
            Focus::Name => &mut self.stem,
            Focus::Password => &mut self.pw,
            Focus::Repeat => &mut self.repeat,
            _ => return false,
        };
        if all {
            buf.zeroize();
        } else {
            buf.pop();
        }
        true
    }

    fn choice(&self) -> Option<CompressChoice> {
        if self.problem().is_some() {
            return None;
        }
        let fmt = self.fmt();
        let password = (fmt.can_encrypt() && !self.pw.is_empty()).then(|| Zeroizing::new(self.pw.as_bytes().to_vec()));
        Some(CompressChoice {
            name: full_name(&self.stem, fmt),
            format: fmt,
            level: LEVELS[self.level_i],
            threads: self.threads,
            encrypt_names: self.encrypt_names && fmt == ArchiveFormat::SevenZ && password.is_some(),
            password,
            store_symlinks: self.store_symlinks,
            one_file_system: self.one_fs,
        })
    }

    fn wipe(&mut self) {
        self.pw.zeroize();
        self.repeat.zeroize();
    }
}

/// What the Compress dialog returns.
#[derive(Debug, Clone)]
pub struct CompressChoice {
    /// File name of the new archive, extension included (no directory).
    pub name: String,
    pub format: ArchiveFormat,
    pub level: Level,
    /// 0 = automatic.
    pub threads: usize,
    pub password: Option<Zeroizing<Vec<u8>>>,
    pub encrypt_names: bool,
    pub store_symlinks: bool,
    pub one_file_system: bool,
}

// ---------------------------------------------------------------------------
// Compress… layout and painting
// ---------------------------------------------------------------------------

const C_W: f32 = 480.0;
const C_H: f32 = 384.0;
const PAD: f32 = 16.0;
const BTN_H: f32 = 28.0;

/// Physical rectangles of the Compress dialog.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CompressLayout {
    pub name_label: R,
    pub name: R,
    /// Format, Level, Threads, Password, Repeat: the label strip and the box.
    pub labels: [R; 5],
    pub boxes: [R; 5],
    pub error: R,
    /// Encrypt file names, Store symbolic links, Stay on this drive.
    pub checks: [R; 3],
    pub ok: R,
    pub cancel: R,
}

/// Lay the dialog out at scale `s`; `label_w`, `ok_w` and `cancel_w` are logical widths.
pub(crate) fn compress_layout(s: f32, label_w: f32, ok_w: f32, cancel_w: f32) -> CompressLayout {
    let box_x = PAD + label_w;
    let box_w = C_W - PAD - box_x;
    let row_ys = [74.0, 104.0, 134.0, 170.0, 202.0];
    let row_hs = [24.0, 24.0, 24.0, 26.0, 26.0];
    let mut labels = [(0, 0, 0, 0); 5];
    let mut boxes = [(0, 0, 0, 0); 5];
    for i in 0..5 {
        labels[i] = sr(PAD, row_ys[i], label_w - 8.0, row_hs[i], s);
        boxes[i] = sr(box_x, row_ys[i], box_w, row_hs[i], s);
    }
    let checks = [
        sr(PAD, 258.0, C_W - 2.0 * PAD, 22.0, s),
        sr(PAD, 282.0, C_W - 2.0 * PAD, 22.0, s),
        sr(PAD, 306.0, C_W - 2.0 * PAD, 22.0, s),
    ];
    let btn_y = C_H - PAD - BTN_H;
    let cancel_x = C_W - PAD - cancel_w;
    let ok_x = cancel_x - 8.0 - ok_w;
    CompressLayout {
        name_label: sr(PAD, 16.0, C_W - 2.0 * PAD, 18.0, s),
        name: sr(PAD, 36.0, C_W - 2.0 * PAD, 26.0, s),
        labels,
        boxes,
        error: sr(box_x, 232.0, box_w, 20.0, s),
        checks,
        ok: sr(ok_x, btn_y, ok_w, BTN_H, s),
        cancel: sr(cancel_x, btn_y, cancel_w, BTN_H, s),
    }
}

/// Logical width a button needs for its label.
fn button_w_log(text: &mut TextEngine, label: &str, min: f32, s: f32) -> f32 {
    let tw = text.measure_width(label, 12.0, s, FontRole::UiRegular) as f32 / s;
    (tw.ceil() + 24.0).max(min)
}

/// One line of text centred vertically in `r`, starting at `x`. Returns where the text ends.
#[allow(clippy::too_many_arguments)]
fn text_mid(surf: &mut ShmSurface, text: &mut TextEngine, x: i32, r: R, max_x: i32, s: &str, px: f32, scale: f32, role: FontRole, col: Rgb) -> i32 {
    let by = text.optical_baseline_y(r.1, r.3, px, scale, role);
    x + surf.draw_text(text, x, by, max_x, s, px, scale, role, col)
}

/// Hard-pixel triangle pointing left or right, `half` rows above and below `cy`.
pub fn draw_arrow(surf: &mut ShmSurface, x: i32, cy: i32, half: i32, right: bool, col: Rgb) {
    for dy in -half..=half {
        let len = half - dy.abs() + 1;
        let x0 = if right { x } else { x + half + 1 - len };
        surf.fill_rect(x0, cy + dy, len, 1, col);
    }
}

/// A flat field: background, uniform border (focus colour when focused), 90° corners.
fn draw_field(surf: &mut ShmSurface, pal: &ExplorerPalette, r: R, focused: bool, enabled: bool, scale: f32) {
    let b = snap_border(1.0, scale);
    let (bg, edge) = if !enabled {
        (pal.button, pal.border)
    } else if focused {
        (pal.field, pal.field_focus)
    } else {
        (pal.field, pal.button_border)
    };
    surf.fill_rect(r.0, r.1, r.2, r.3, bg);
    surf.stroke_rect(r.0, r.1, r.2, r.3, b, edge);
}

fn error_colour(pal: &ExplorerPalette) -> Rgb {
    if pal.light {
        WARN_RED
    } else {
        pal.warn
    }
}

/// Every text of the Compress dialog, in one language.
struct CompressLabels {
    loc: &'static str,
    name: &'static str,
    ok: &'static str,
    cancel: &'static str,
    rows: [&'static str; 5],
    no_password: &'static str,
    /// Encrypt file names, Store symbolic links, Stay on this drive.
    checks: [&'static str; 3],
}

fn compress_labels() -> CompressLabels {
    compress_labels_in(i18n::current_locale())
}

fn compress_labels_in(loc: &'static str) -> CompressLabels {
    CompressLabels {
        loc,
        name: tl_in(loc, "Archive name:", "Назва архіву:"),
        ok: i18n::tr_locale(loc, "OK"),
        cancel: i18n::tr_locale(loc, "Cancel"),
        rows: [
            i18n::tr_locale(loc, "Format"),
            tl_in(loc, "Level", "Рівень"),
            i18n::tr_locale(loc, "Threads"),
            i18n::tr_locale(loc, "Password"),
            tl_in(loc, "Repeat", "Повторіть"),
        ],
        no_password: tl_in(loc, "Only zip and 7z take a password", "Пароль лише для zip і 7z"),
        checks: [
            tl_in(loc, "Encrypt file names", "Шифрувати назви файлів"),
            tl_in(loc, "Store symbolic links as links", "Зберігати символьні посилання як посилання"),
            tl_in(loc, "Stay on this drive", "Не виходити за межі цього диска"),
        ],
    }
}

fn label_w_log(text: &mut TextEngine, labels: &CompressLabels, s: f32) -> f32 {
    let widest = labels.rows.iter().map(|l| text.measure_width(l, 12.0, s, FontRole::UiRegular)).max().unwrap_or(0) as f32 / s;
    (widest.ceil() + 16.0).max(96.0)
}

#[allow(clippy::too_many_arguments)]
fn paint_compress(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    st: &CompressState,
    lay: &CompressLayout,
    labels: &CompressLabels,
    hover: u8,
) {
    let (w, h) = (surf.width() as i32, surf.height() as i32);
    surf.fill_rect(0, 0, w, h, pal.dialog);
    let b = snap_border(1.0, scale);
    let inset = snap(8.0, scale);
    let fmt = st.fmt();

    // Name: the editable stem, then the extension of the chosen format in grey.
    text_mid(surf, text, lay.name_label.0, lay.name_label, w, labels.name, 12.0, scale, FontRole::UiRegular, pal.text);
    let nr = lay.name;
    draw_field(surf, pal, nr, st.focus == Focus::Name, true, scale);
    let ext = format!(".{}", fmt.extension());
    let ext_w = text.measure_width(&ext, 12.0, scale, FontRole::UiRegular);
    let room = nr.2 - inset * 2 - ext_w - snap(4.0, scale);
    let stem_shown = text.elide_right(&st.stem, room.max(1), 12.0, scale, FontRole::UiRegular);
    let stem_end = text_mid(surf, text, nr.0 + inset, nr, nr.0 + inset + room, &stem_shown, 12.0, scale, FontRole::UiRegular, pal.text);
    let stem_end = stem_end.max(nr.0 + inset);
    if st.focus == Focus::Name {
        surf.fill_rect(stem_end, nr.1 + snap(5.0, scale), b, nr.3 - snap(10.0, scale), pal.text);
    }
    text_mid(surf, text, stem_end + b, nr, nr.0 + nr.2 - inset, &ext, 12.0, scale, FontRole::UiRegular, pal.dim);

    // Format / Level / Threads choosers.
    let values = [
        fmt.extension().to_string(),
        level_label(LEVELS[st.level_i], labels.loc).to_string(),
        thread_label_in(labels.loc, st.threads, st.auto_threads, st.game_running),
    ];
    let foci = [Focus::Format, Focus::Level, Focus::Threads];
    for i in 0..3 {
        text_mid(surf, text, lay.labels[i].0, lay.labels[i], lay.labels[i].0 + lay.labels[i].2, labels.rows[i], 12.0, scale, FontRole::UiRegular, pal.text);
        let r = lay.boxes[i];
        draw_field(surf, pal, r, st.focus == foci[i], true, scale);
        let half = snap(4.0, scale);
        let cy = r.1 + r.3 / 2;
        draw_arrow(surf, r.0 + inset, cy, half, false, pal.dim);
        draw_arrow(surf, r.0 + r.2 - inset - half - 1, cy, half, true, pal.dim);
        let tx = r.0 + inset * 2 + half;
        let max_x = r.0 + r.2 - inset * 2 - half;
        let v = text.elide_right(&values[i], max_x - tx, 12.0, scale, FontRole::UiRegular);
        text_mid(surf, text, tx, r, max_x, &v, 12.0, scale, FontRole::UiRegular, pal.text);
    }

    // Password + Repeat (masked; only for zip and 7z).
    let enc = fmt.can_encrypt();
    for (i, (buf, f)) in [(&st.pw, Focus::Password), (&st.repeat, Focus::Repeat)].into_iter().enumerate() {
        let li = 3 + i;
        let lcol = if enc { pal.text } else { pal.disabled };
        text_mid(surf, text, lay.labels[li].0, lay.labels[li], lay.labels[li].0 + lay.labels[li].2, labels.rows[li], 12.0, scale, FontRole::UiRegular, lcol);
        let r = lay.boxes[li];
        let focused = enc && st.focus == f;
        draw_field(surf, pal, r, focused, enc, scale);
        let shown = if !enc {
            labels.no_password.to_string()
        } else {
            "\u{2022}".repeat(buf.chars().count().min(64))
        };
        let col = if enc { pal.text } else { pal.disabled };
        let end = text_mid(surf, text, r.0 + inset, r, r.0 + r.2 - inset, &shown, 12.0, scale, FontRole::UiRegular, col);
        if focused {
            let cx = if buf.is_empty() { r.0 + inset } else { end.min(r.0 + r.2 - inset) };
            surf.fill_rect(cx, r.1 + snap(5.0, scale), b, r.3 - snap(10.0, scale), pal.text);
        }
    }
    if let Some(p) = st.shown_problem() {
        let er = lay.error;
        let msg = text.elide_right(p.message(labels.loc), er.2, 11.0, scale, FontRole::UiRegular);
        text_mid(surf, text, er.0, er, er.0 + er.2, &msg, 11.0, scale, FontRole::UiRegular, error_colour(pal));
    }

    // Check boxes.
    let checks = [
        (labels.checks[0], st.encrypt_names, st.encrypt_names_enabled(), Focus::EncryptNames),
        (labels.checks[1], st.store_symlinks, true, Focus::Symlinks),
        (labels.checks[2], st.one_fs, true, Focus::OneFs),
    ];
    let box_sz = snap(13.0, scale);
    for (i, (label, on, enabled, f)) in checks.into_iter().enumerate() {
        let r = lay.checks[i];
        let by = r.1 + (r.3 - box_sz) / 2;
        if enabled {
            draw_checkbox(surf, pal, r.0, by, on, scale);
        } else {
            surf.fill_rect(r.0, by, box_sz, box_sz, pal.button);
            surf.stroke_rect(r.0, by, box_sz, box_sz, b, pal.border);
        }
        let tx = r.0 + box_sz + snap(8.0, scale);
        let col = if enabled { pal.text } else { pal.disabled };
        let end = text_mid(surf, text, tx, r, r.0 + r.2, label, 12.0, scale, FontRole::UiRegular, col);
        if st.focus == f {
            // Focus mark: a thin line under the label.
            surf.fill_rect(tx, r.1 + r.3 - b, (end - tx).max(b), b, pal.field_focus);
        }
    }

    let ok_enabled = st.problem().is_none();
    draw_button(surf, text, pal, lay.ok.0, lay.ok.1, lay.ok.2, lay.ok.3, labels.ok, hover == 1, true, ok_enabled, scale);
    draw_button(surf, text, pal, lay.cancel.0, lay.cancel.1, lay.cancel.2, lay.cancel.3, labels.cancel, hover == 2, false, true, scale);
}

/// The Compress… dialog. `default_stem` names the archive (`Photos` -> `Photos.zip`);
/// `auto_threads` and `game_running` fill the "Auto (N…)" thread label. `None` = cancelled.
#[allow(clippy::too_many_arguments)]
pub fn show_compress_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    default_stem: &str,
    auto_threads: usize,
    game_running: bool,
    repaint_parent: &mut dyn FnMut(),
) -> Option<CompressChoice> {
    let title = tl("Compress", "Стиснути");
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, title, C_W as i32, C_H as i32, scale) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let labels = compress_labels();
    let lay = compress_layout(
        scale,
        label_w_log(text, &labels, scale),
        button_w_log(text, labels.ok, 88.0, scale),
        button_w_log(text, labels.cancel, 88.0, scale),
    );
    let mut st = CompressState::new(default_stem, auto_threads, game_running);
    let mut hover = 0u8;
    let mut need_draw = true;
    let mut mapped = false;
    let foci = [Focus::Format, Focus::Level, Focus::Threads, Focus::Password, Focus::Repeat];
    let check_foci = [Focus::EncryptNames, Focus::Symlinks, Focus::OneFs];

    let result = loop {
        if need_draw {
            need_draw = false;
            paint_compress(&mut dlg.surf, text, pal, scale, &st, &lay, &labels, hover);
            if mapped {
                dlg.present();
            } else {
                dlg.show();
                mapped = true;
            }
        }
        let mut need_parent = false;
        let mut done: Option<Option<CompressChoice>> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == dlg.win {
                        dlg.present();
                    } else if e.window == parent {
                        need_parent = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    done = Some(None);
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (i32::from(m.event_x), i32::from(m.event_y));
                    let nh = if hit_rect(mx, my, lay.ok) {
                        1
                    } else if hit_rect(mx, my, lay.cancel) {
                        2
                    } else {
                        0
                    };
                    if nh != hover {
                        hover = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (i32::from(bp.event_x), i32::from(bp.event_y));
                    if hit_rect(mx, my, lay.cancel) {
                        done = Some(None);
                    } else if hit_rect(mx, my, lay.ok) {
                        st.tried_ok = true;
                        need_draw = true;
                        if let Some(c) = st.choice() {
                            done = Some(Some(c));
                        }
                    } else if hit_rect(mx, my, lay.name) {
                        st.focus = Focus::Name;
                        need_draw = true;
                    } else if let Some(i) = (0..5).find(|&i| hit_rect(mx, my, lay.boxes[i]) || hit_rect(mx, my, lay.labels[i])) {
                        let f = foci[i];
                        if st.focus_order().contains(&f) {
                            st.focus = f;
                            if i < 3 && hit_rect(mx, my, lay.boxes[i]) {
                                let r = lay.boxes[i];
                                st.cycle(f, if mx < r.0 + r.2 / 3 { -1 } else { 1 });
                            }
                            need_draw = true;
                        }
                    } else if let Some(i) = (0..3).find(|&i| hit_rect(mx, my, lay.checks[i])) {
                        if st.toggle(check_foci[i]) {
                            st.focus = check_foci[i];
                            need_draw = true;
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let mods = u16::from(kp.state);
                    let (shift, ctrl, alt) = (mods & 1 != 0, mods & 4 != 0, mods & 8 != 0);
                    need_draw = true;
                    if ks == XK_ESCAPE {
                        done = Some(None);
                    } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                        st.tried_ok = true;
                        if let Some(c) = st.choice() {
                            done = Some(Some(c));
                        }
                    } else if ks == XK_TAB || ks == XK_ISO_LEFT_TAB {
                        st.step_focus(shift || ks == XK_ISO_LEFT_TAB);
                    } else if ks == XK_LEFT || ks == XK_RIGHT {
                        st.cycle(st.focus, if ks == XK_LEFT { -1 } else { 1 });
                    } else if ks == XK_SPACE && matches!(st.focus, Focus::EncryptNames | Focus::Symlinks | Focus::OneFs) {
                        st.toggle(st.focus);
                    } else if ks == XK_BACKSPACE {
                        st.backspace(ctrl);
                    } else if ctrl && ks == u32::from(b'u') {
                        st.backspace(true);
                    } else if !ctrl && !alt {
                        if let Some(ch) = crate::typed_char(conn, kp.detail, mods) {
                            st.type_char(ch);
                        }
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
        }
        if let Some(r) = done {
            break r;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    st.wipe();
    drop(dlg);
    repaint_parent();
    result
}

// ---------------------------------------------------------------------------
// Zip-bomb warning
// ---------------------------------------------------------------------------

const B_W: f32 = 480.0;
const BAND_H: f32 = 40.0;
const LINE_H: f32 = 18.0;
const MAX_LINES: usize = 8;

/// Break `s` into lines no wider than `max_w`, as measured by `measure`. A single word wider
/// than a line is cut by characters.
pub(crate) fn wrap_words(s: &str, max_w: i32, measure: &mut dyn FnMut(&str) -> i32) -> Vec<String> {
    let mut out = Vec::new();
    for para in s.split('\n') {
        let mut line = String::new();
        for word in para.split_whitespace() {
            let cand = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
            if measure(&cand) <= max_w {
                line = cand;
                continue;
            }
            if !line.is_empty() {
                out.push(std::mem::take(&mut line));
            }
            // The word alone: cut it when even that does not fit.
            for ch in word.chars() {
                line.push(ch);
                if measure(&line) > max_w && line.chars().count() > 1 {
                    let last = line.pop().unwrap_or(ch);
                    out.push(std::mem::take(&mut line));
                    line.push(last);
                }
            }
        }
        if !line.is_empty() || out.is_empty() {
            out.push(line);
        }
    }
    out
}

/// Physical rectangles of the warning; `lines` is the number of wrapped summary lines.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BudgetLayout {
    pub w_log: f32,
    pub h_log: f32,
    pub band: R,
    pub name: R,
    pub first_line_y: f32,
    pub check: R,
    pub extract: R,
    pub cancel: R,
}

pub(crate) fn budget_layout(s: f32, lines: usize, extract_w: f32, cancel_w: f32) -> BudgetLayout {
    let lines = lines.clamp(1, MAX_LINES) as f32;
    let first = BAND_H + 38.0;
    let check_y = first + lines * LINE_H + 12.0;
    let h = check_y + 22.0 + 16.0 + BTN_H + PAD;
    let btn_y = h - PAD - BTN_H;
    let cancel_x = B_W - PAD - cancel_w;
    let extract_x = cancel_x - 8.0 - extract_w;
    BudgetLayout {
        w_log: B_W,
        h_log: h,
        band: sr(0.0, 0.0, B_W, BAND_H, s),
        name: sr(PAD, BAND_H + 12.0, B_W - 2.0 * PAD, 20.0, s),
        first_line_y: first,
        check: sr(PAD, check_y, B_W - 2.0 * PAD, 22.0, s),
        extract: sr(extract_x, btn_y, extract_w, BTN_H, s),
        cancel: sr(cancel_x, btn_y, cancel_w, BTN_H, s),
    }
}

struct BudgetText {
    title: &'static str,
    understand: &'static str,
    extract: &'static str,
    cancel: &'static str,
}

fn budget_text() -> BudgetText {
    budget_text_in(i18n::current_locale())
}

fn budget_text_in(loc: &str) -> BudgetText {
    BudgetText {
        title: tl_in(loc, "This archive may be a zip bomb", "Цей архів може бути zip-бомбою"),
        understand: tl_in(loc, "I understand", "Я розумію"),
        extract: tl_in(loc, "Extract anyway", "Усе одно видобути"),
        cancel: i18n::tr_locale(loc, "Cancel"),
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_budget(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    lay: &BudgetLayout,
    words: &BudgetText,
    archive_name: &str,
    lines: &[String],
    ticked: bool,
    hover: u8,
) {
    let (w, h) = (surf.width() as i32, surf.height() as i32);
    surf.fill_rect(0, 0, w, h, pal.dialog);
    let band = lay.band;
    surf.fill_rect(band.0, band.1, band.2, band.3, WARN_RED);
    let pad = snap(PAD, scale);
    let title = text.elide_right(words.title, band.2 - pad * 2, 13.0, scale, FontRole::UiBold);
    text_mid(surf, text, pad, band, band.2 - pad, &title, 13.0, scale, FontRole::UiBold, (0xff, 0xff, 0xff));

    let name = text.elide_right(archive_name, lay.name.2, 12.0, scale, FontRole::UiBold);
    text_mid(surf, text, lay.name.0, lay.name, lay.name.0 + lay.name.2, &name, 12.0, scale, FontRole::UiBold, pal.text);
    for (i, line) in lines.iter().take(MAX_LINES).enumerate() {
        let r = sr(PAD, lay.first_line_y + i as f32 * LINE_H, B_W - 2.0 * PAD, LINE_H, scale);
        text_mid(surf, text, r.0, r, r.0 + r.2, line, 12.0, scale, FontRole::UiRegular, pal.text);
    }

    let r = lay.check;
    let box_sz = snap(13.0, scale);
    draw_checkbox(surf, pal, r.0, r.1 + (r.3 - box_sz) / 2, ticked, scale);
    text_mid(surf, text, r.0 + box_sz + snap(8.0, scale), r, r.0 + r.2, words.understand, 12.0, scale, FontRole::UiRegular, pal.text);

    draw_button(surf, text, pal, lay.extract.0, lay.extract.1, lay.extract.2, lay.extract.3, words.extract, hover == 1 && ticked, ticked, ticked, scale);
    draw_button(surf, text, pal, lay.cancel.0, lay.cancel.1, lay.cancel.2, lay.cancel.3, words.cancel, hover == 2, !ticked, true, scale);
}

fn summary_lines(text: &mut TextEngine, summary: &str, scale: f32) -> Vec<String> {
    let max_w = snap(B_W - 2.0 * PAD, scale);
    let mut lines = wrap_words(summary, max_w, &mut |s| text.measure_width(s, 12.0, scale, FontRole::UiRegular));
    if lines.len() > MAX_LINES {
        lines.truncate(MAX_LINES);
        let last = format!("{}…", lines[MAX_LINES - 1]);
        lines[MAX_LINES - 1] = text.elide_right(&last, max_w, 12.0, scale, FontRole::UiRegular);
    }
    lines
}

/// The red zip-bomb warning: `summary` says what the archive expands to. `true` only when the
/// user ticked "I understand" and pressed "Extract anyway".
#[allow(clippy::too_many_arguments)]
pub fn show_archive_budget_warning(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    archive_name: &str,
    summary: &str,
    repaint_parent: &mut dyn FnMut(),
) -> bool {
    let words = budget_text();
    let lines = summary_lines(text, summary, scale);
    let lay = budget_layout(
        scale,
        lines.len(),
        button_w_log(text, words.extract, 96.0, scale),
        button_w_log(text, words.cancel, 88.0, scale),
    );
    let title = format!("{} — {archive_name}", tl("Warning", "Попередження"));
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, &title, lay.w_log as i32, lay.h_log.ceil() as i32, scale) else {
        return false;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut ticked = false;
    let mut hover = 0u8;
    let mut need_draw = true;
    let mut mapped = false;

    let go = loop {
        if need_draw {
            need_draw = false;
            paint_budget(&mut dlg.surf, text, pal, scale, &lay, &words, archive_name, &lines, ticked, hover);
            if mapped {
                dlg.present();
            } else {
                dlg.show();
                mapped = true;
            }
        }
        let mut need_parent = false;
        let mut done: Option<bool> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == dlg.win {
                        dlg.present();
                    } else if e.window == parent {
                        need_parent = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => done = Some(false),
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (i32::from(m.event_x), i32::from(m.event_y));
                    let nh = if hit_rect(mx, my, lay.extract) {
                        1
                    } else if hit_rect(mx, my, lay.cancel) {
                        2
                    } else {
                        0
                    };
                    if nh != hover {
                        hover = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (i32::from(bp.event_x), i32::from(bp.event_y));
                    if hit_rect(mx, my, lay.check) {
                        ticked = !ticked;
                        need_draw = true;
                    } else if hit_rect(mx, my, lay.extract) && ticked {
                        done = Some(true);
                    } else if hit_rect(mx, my, lay.cancel) {
                        done = Some(false);
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        done = Some(false);
                    } else if ks == XK_SPACE {
                        ticked = !ticked;
                        need_draw = true;
                    } else if (ks == XK_RETURN || ks == XK_KP_ENTER) && ticked {
                        done = Some(true);
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
        }
        if let Some(d) = done {
            break d;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    drop(dlg);
    repaint_parent();
    go
}

// ---------------------------------------------------------------------------
// Password prompt
// ---------------------------------------------------------------------------

const P_W: f32 = 420.0;
const P_H: f32 = 164.0;

/// The prompt line and the "wrong password" line.
fn password_texts_in(loc: &str) -> [&'static str; 2] {
    [
        tl_in(loc, "This archive is protected with a password:", "Цей архів захищено паролем:"),
        tl_in(loc, "The password is wrong. Try again.", "Пароль неправильний. Спробуйте ще раз."),
    ]
}

/// Ask for the password of `archive_name` (masked). `wrong` adds a red "wrong password" line.
/// The typed text lives only in a fixed-size buffer that is wiped on close.
#[allow(clippy::too_many_arguments)]
pub fn show_archive_password_prompt(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    archive_name: &str,
    wrong: bool,
    repaint_parent: &mut dyn FnMut(),
) -> Option<Zeroizing<Vec<u8>>> {
    let title = format!("{} — {archive_name}", i18n::tr("Password"));
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, &title, P_W as i32, P_H as i32, scale) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");
    let ok_w = button_w_log(text, ok_lbl, 88.0, scale);
    let cancel_w = button_w_log(text, cancel_lbl, 88.0, scale);
    let prompt_r = sr(PAD, PAD, P_W - 2.0 * PAD, 18.0, scale);
    let field_r = sr(PAD, 40.0, P_W - 2.0 * PAD, 26.0, scale);
    let err_r = sr(PAD, 72.0, P_W - 2.0 * PAD, 20.0, scale);
    let btn_y = P_H - PAD - BTN_H;
    let cancel_r = sr(P_W - PAD - cancel_w, btn_y, cancel_w, BTN_H, scale);
    let ok_r = sr(P_W - PAD - cancel_w - 8.0 - ok_w, btn_y, ok_w, BTN_H, scale);
    let [prompt_text, wrong_text] = password_texts_in(i18n::current_locale());
    let mut pw: Zeroizing<String> = Zeroizing::new(String::with_capacity(PW_CAP));
    let mut hover = 0u8;
    let mut need_draw = true;
    let mut mapped = false;

    let out = loop {
        if need_draw {
            need_draw = false;
            let (w, h) = (dlg.w, dlg.h);
            let surf = &mut dlg.surf;
            surf.fill_rect(0, 0, w, h, pal.dialog);
            let prompt = text.elide_right(prompt_text, prompt_r.2, 12.0, scale, FontRole::UiRegular);
            text_mid(surf, text, prompt_r.0, prompt_r, prompt_r.0 + prompt_r.2, &prompt, 12.0, scale, FontRole::UiRegular, pal.text);
            draw_field(surf, pal, field_r, true, true, scale);
            let inset = snap(8.0, scale);
            let dots = "\u{2022}".repeat(pw.chars().count().min(64));
            let end = text_mid(surf, text, field_r.0 + inset, field_r, field_r.0 + field_r.2 - inset, &dots, 12.0, scale, FontRole::UiRegular, pal.text);
            let cx = if pw.is_empty() { field_r.0 + inset } else { end.min(field_r.0 + field_r.2 - inset) };
            surf.fill_rect(cx, field_r.1 + snap(5.0, scale), snap_border(1.0, scale), field_r.3 - snap(10.0, scale), pal.text);
            if wrong {
                text_mid(surf, text, err_r.0, err_r, err_r.0 + err_r.2, wrong_text, 11.0, scale, FontRole::UiRegular, error_colour(pal));
            }
            draw_button(surf, text, pal, ok_r.0, ok_r.1, ok_r.2, ok_r.3, ok_lbl, hover == 1, true, !pw.is_empty(), scale);
            draw_button(surf, text, pal, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3, cancel_lbl, hover == 2, false, true, scale);
            if mapped {
                dlg.present();
            } else {
                dlg.show();
                mapped = true;
            }
        }
        let mut need_parent = false;
        let mut done: Option<bool> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) => {
                    if e.window == dlg.win {
                        dlg.present();
                    } else if e.window == parent {
                        need_parent = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => done = Some(false),
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (i32::from(m.event_x), i32::from(m.event_y));
                    let nh = if hit_rect(mx, my, ok_r) {
                        1
                    } else if hit_rect(mx, my, cancel_r) {
                        2
                    } else {
                        0
                    };
                    if nh != hover {
                        hover = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == dlg.win && bp.detail == 1 => {
                    let (mx, my) = (i32::from(bp.event_x), i32::from(bp.event_y));
                    if hit_rect(mx, my, ok_r) && !pw.is_empty() {
                        done = Some(true);
                    } else if hit_rect(mx, my, cancel_r) {
                        done = Some(false);
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let mods = u16::from(kp.state);
                    let (ctrl, alt) = (mods & 4 != 0, mods & 8 != 0);
                    need_draw = true;
                    if ks == XK_ESCAPE {
                        done = Some(false);
                    } else if (ks == XK_RETURN || ks == XK_KP_ENTER) && !pw.is_empty() {
                        done = Some(true);
                    } else if ks == XK_BACKSPACE {
                        if ctrl {
                            pw.zeroize();
                        } else {
                            pw.pop();
                        }
                    } else if !ctrl && !alt {
                        if let Some(ch) = crate::typed_char(conn, kp.detail, mods) {
                            if !ch.is_control() && pw.len() + ch.len_utf8() <= PW_CAP {
                                pw.push(ch);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if need_parent {
            repaint_parent();
        }
        if let Some(ok) = done {
            break ok.then(|| Zeroizing::new(pw.as_bytes().to_vec()));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    pw.zeroize();
    drop(dlg);
    repaint_parent();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::text::TextMode;
    use std::collections::HashSet;

    const SCALES: [f32; 5] = [1.0, 1.25, 1.5, 1.75, 2.0];

    fn px(surf: &ShmSurface, x: i32, y: i32) -> Rgb {
        let i = ((y as u32 * surf.width() + x as u32) * 4) as usize;
        let p = surf.pixels();
        (p[i + 2], p[i + 1], p[i])
    }

    #[test]
    fn archive_dialogs_name_follows_the_format() {
        assert_eq!(full_name("Photos", ArchiveFormat::Zip), "Photos.zip");
        assert_eq!(full_name("Photos.zip", ArchiveFormat::Zip), "Photos.zip");
        assert_eq!(full_name("Photos.ZIP", ArchiveFormat::Zip), "Photos.zip");
        assert_eq!(full_name("Звіт 2026", ArchiveFormat::TarZst), "Звіт 2026.tar.zst");
        assert_eq!(full_name(".zip", ArchiveFormat::Zip), ".zip.zip", "a lone extension is the name");
        let mut st = CompressState::new("Photos", 4, false);
        st.stem.push_str(".zip");
        st.set_format(1);
        assert_eq!(st.fmt(), ArchiveFormat::TarZst);
        assert_eq!(st.stem, "Photos", "the typed .zip goes away when the format changes");
        assert_eq!(st.choice().unwrap().name, "Photos.tar.zst");
    }

    #[test]
    fn archive_dialogs_validation() {
        assert_eq!(validate_compress("a", ArchiveFormat::Zip, "x", "x"), Ok(()));
        assert_eq!(validate_compress("  ", ArchiveFormat::Zip, "", ""), Err(CompressProblem::EmptyName));
        assert_eq!(validate_compress("a/b", ArchiveFormat::Zip, "", ""), Err(CompressProblem::BadName));
        assert_eq!(validate_compress("..", ArchiveFormat::Tar, "", ""), Err(CompressProblem::BadName));
        assert_eq!(validate_compress("a", ArchiveFormat::SevenZ, "x", "y"), Err(CompressProblem::Mismatch));
        assert_eq!(validate_compress("a", ArchiveFormat::TarGz, "x", "y"), Ok(()), "no password field for tar");
    }

    #[test]
    fn archive_dialogs_state_cycles_and_passwords() {
        let mut st = CompressState::new("a", 6, true);
        assert_eq!(thread_label_in("en", 0, 6, false), "Auto (6)");
        assert_eq!(thread_label_in("uk", 0, 6, false), "Авто (6)");
        assert!(thread_label_in("en", 0, 6, true).contains("background cores only"));
        assert!(thread_label_in("uk", 0, 6, true).contains("лише фонові ядра"));
        assert_eq!(thread_label_in("uk", 3, 6, true), "3");
        st.cycle(Focus::Threads, -1);
        assert_eq!(st.threads, 6, "left from Auto wraps to the highest count");
        st.cycle(Focus::Threads, 1);
        assert_eq!(st.threads, 0);
        st.cycle(Focus::Level, 1);
        assert_eq!(LEVELS[st.level_i], Level::Maximum);
        st.cycle(Focus::Format, -1);
        assert_eq!(st.fmt(), ArchiveFormat::Tar);
        assert!(!st.focus_order().contains(&Focus::Password), "tar takes no password");

        st.set_format(5);
        assert_eq!(st.fmt(), ArchiveFormat::SevenZ);
        st.focus = Focus::Password;
        for ch in "пароль1".chars() {
            assert!(st.type_char(ch));
        }
        st.focus = Focus::Repeat;
        st.type_char('п');
        assert_eq!(st.shown_problem(), Some(CompressProblem::Mismatch));
        assert!(st.choice().is_none(), "a mismatch blocks OK");
        st.backspace(true);
        for ch in "пароль1".chars() {
            st.type_char(ch);
        }
        assert!(st.toggle(Focus::EncryptNames));
        let c = st.choice().unwrap();
        assert_eq!(c.password.as_deref().map(|p| p.as_slice()), Some("пароль1".as_bytes()));
        assert!(c.encrypt_names && c.store_symlinks && c.one_file_system);
        assert_eq!(c.name, "a.7z");

        // Switching to a format without encryption wipes both fields.
        st.set_format(0);
        st.set_format(3);
        assert!(st.pw.is_empty() && st.repeat.is_empty());
        assert!(!st.encrypt_names);
        assert!(st.choice().unwrap().password.is_none());

        // The buffer never reallocates: it stops at its capacity.
        st.set_format(0);
        st.focus = Focus::Password;
        let cap = st.pw.capacity();
        while st.type_char('ї') {}
        assert_eq!(st.pw.capacity(), cap);
        assert!(st.pw.len() <= PW_CAP);
        st.wipe();
        assert!(st.pw.is_empty());
    }

    #[test]
    fn archive_dialogs_focus_order_wraps() {
        let mut st = CompressState::new("a", 2, false);
        st.focus = Focus::OneFs;
        st.step_focus(false);
        assert_eq!(st.focus, Focus::Name);
        st.step_focus(true);
        assert_eq!(st.focus, Focus::OneFs);
        st.focus = Focus::Threads;
        st.step_focus(false);
        assert_eq!(st.focus, Focus::Password, "zip has the password fields");
    }

    #[test]
    fn archive_dialogs_layout_is_snapped_and_seamless() {
        for s in SCALES {
            let lay = compress_layout(s, 100.0, 88.0, 88.0);
            // Label strip and box share an edge (8 px gap is logical, then the box starts at the label column end).
            assert_eq!(lay.boxes[0].0, snap(PAD + 100.0, s));
            // Every box ends at the same right edge.
            let right = snap(C_W - PAD, s);
            for b in lay.boxes {
                assert_eq!(b.0 + b.2, right, "scale {s}");
            }
            assert_eq!(lay.name.0 + lay.name.2, right);
            assert_eq!(lay.cancel.0 + lay.cancel.2, right);
            assert_eq!(lay.cancel.1 + lay.cancel.3, snap(C_H - PAD, s));
            assert!(lay.ok.0 + lay.ok.2 < lay.cancel.0);
            // Rows never overlap.
            for i in 1..5 {
                assert!(lay.boxes[i].1 >= lay.boxes[i - 1].1 + lay.boxes[i - 1].3);
            }
            assert!(lay.checks[2].1 + lay.checks[2].3 <= lay.ok.1);

            let bl = budget_layout(s, 3, 110.0, 88.0);
            assert_eq!(bl.band, (0, 0, snap(B_W, s), snap(BAND_H, s)));
            assert!(bl.check.1 + bl.check.3 <= bl.extract.1);
            assert_eq!(bl.cancel.1 + bl.cancel.3, snap(bl.h_log - PAD, s));
        }
        // More lines make a taller dialog, capped at the maximum.
        assert!(budget_layout(1.0, 5, 100.0, 88.0).h_log > budget_layout(1.0, 1, 100.0, 88.0).h_log);
        assert_eq!(budget_layout(1.0, 50, 100.0, 88.0), budget_layout(1.0, MAX_LINES, 100.0, 88.0));
    }

    /// Every label of the Compress dialog, the zip-bomb warning and the password prompt fits
    /// its box in English and Ukrainian at every scale, and nothing overlaps.
    #[test]
    fn archive_dialogs_labels_fit_in_en_and_uk() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        text.set_mode(TextMode::HardPixel);
        let ui = FontRole::UiRegular;
        for loc in ["en", "uk"] {
            for s in SCALES {
                let labels = compress_labels_in(loc);
                let ok_w = button_w_log(&mut text, labels.ok, 88.0, s);
                let cancel_w = button_w_log(&mut text, labels.cancel, 88.0, s);
                let lay = compress_layout(s, label_w_log(&mut text, &labels, s), ok_w, cancel_w);
                let ctx = format!("{loc} at {s}");
                let mut w = |t: &str, px: f32, role: FontRole| text.measure_width(t, px, s, role);
                assert!(w(labels.name, 12.0, ui) <= lay.name_label.2, "name label, {ctx}");
                for (i, l) in labels.rows.iter().enumerate() {
                    assert!(w(l, 12.0, ui) <= lay.labels[i].2, "{l}, {ctx}");
                    assert!(lay.labels[i].0 + lay.labels[i].2 <= lay.boxes[i].0, "label and box overlap, {ctx}");
                }
                // Chooser values sit between the two arrows.
                let (inset, half) = (snap(8.0, s), snap(4.0, s));
                let room = lay.boxes[0].2 - 2 * (inset * 2 + half);
                let mut values: Vec<String> = COMPRESS_FORMATS.iter().map(|f| f.extension().to_string()).collect();
                values.extend(LEVELS.iter().map(|l| level_label(*l, loc).to_string()));
                values.push(thread_label_in(loc, 0, 128, false));
                values.push(thread_label_in(loc, 0, 128, true));
                for v in &values {
                    assert!(w(v, 12.0, ui) <= room, "{v}, {ctx}");
                }
                assert!(w(labels.no_password, 12.0, ui) <= lay.boxes[3].2 - 2 * inset, "{ctx}");
                for p in [CompressProblem::EmptyName, CompressProblem::BadName, CompressProblem::Mismatch] {
                    assert!(w(p.message(loc), 11.0, ui) <= lay.error.2, "{}, {ctx}", p.message(loc));
                }
                let box_sz = snap(13.0, s);
                for (i, l) in labels.checks.iter().enumerate() {
                    let r = lay.checks[i];
                    assert!(w(l, 12.0, ui) <= r.2 - box_sz - snap(8.0, s), "{l}, {ctx}");
                }
                assert!(lay.ok.0 >= snap(PAD, s), "{ctx}");
                assert!(lay.ok.0 + lay.ok.2 < lay.cancel.0, "{ctx}");
                assert!(w(labels.ok, 12.0, ui) + snap(16.0, s) <= lay.ok.2, "{ctx}");
                assert!(w(labels.cancel, 12.0, ui) + snap(16.0, s) <= lay.cancel.2, "{ctx}");

                // Zip-bomb warning.
                let words = budget_text_in(loc);
                let ex_w = button_w_log(&mut text, words.extract, 96.0, s);
                let ca_w = button_w_log(&mut text, words.cancel, 88.0, s);
                let bl = budget_layout(s, 3, ex_w, ca_w);
                let mut w = |t: &str, px: f32, role: FontRole| text.measure_width(t, px, s, role);
                assert!(w(words.title, 13.0, FontRole::UiBold) <= bl.band.2 - 2 * snap(PAD, s), "title, {ctx}");
                assert!(w(words.understand, 12.0, ui) <= bl.check.2 - box_sz - snap(8.0, s), "{ctx}");
                assert!(bl.extract.0 >= snap(PAD, s), "{ctx}");
                assert!(bl.extract.0 + bl.extract.2 < bl.cancel.0, "{ctx}");
                assert!(w(words.extract, 12.0, ui) + snap(16.0, s) <= bl.extract.2, "{ctx}");

                // Password prompt.
                for t in password_texts_in(loc) {
                    assert!(w(t, 12.0, ui) <= snap(P_W - 2.0 * PAD, s), "{t}, {ctx}");
                }
            }
        }
    }

    #[test]
    fn archive_dialogs_text_is_ukrainian() {
        let src = include_str!("archive_dialogs.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let mut pairs = 0;
        for chunk in code.split("tl_in(loc, \"").skip(1) {
            let mut it = chunk.splitn(3, "\", \"");
            let (Some(_en), Some(rest)) = (it.next(), it.next()) else { continue };
            let uk = rest.split('"').next().unwrap();
            assert!(uk.chars().any(|c| ('а'..='я').contains(&c) || ('А'..='Я').contains(&c) || "іїєґІЇЄҐ".contains(c)), "{uk}");
            pairs += 1;
        }
        assert!(pairs >= 20, "{pairs}");
        for chunk in code.split("i18n::tr_locale(loc, \"").skip(1) {
            let en = chunk.split('"').next().unwrap();
            assert_ne!(i18n::tr_dyn_locale("uk", en), en, "{en}");
        }
        assert!(!crate::archive_text::tests::has_russian_letters(src));
    }

    #[test]
    fn archive_dialogs_wrap_words() {
        let mut m = |s: &str| s.chars().count() as i32;
        assert_eq!(wrap_words("one two three", 7, &mut m), vec!["one two", "three"]);
        assert_eq!(wrap_words("abcdefghij", 4, &mut m), vec!["abcd", "efgh", "ij"]);
        assert_eq!(wrap_words("", 10, &mut m), vec![""]);
        assert_eq!(wrap_words("a\nb", 10, &mut m), vec!["a", "b"]);
    }

    #[test]
    fn archive_dialogs_render_hard_pixels_off_screen() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        text.set_mode(TextMode::HardPixel);
        let pal = ExplorerPalette::for_mode(true, "#0078d7");
        for s in SCALES {
            // Compress dialog with a password mismatch on screen.
            let labels = compress_labels();
            let lay = compress_layout(s, label_w_log(&mut text, &labels, s), 88.0, 88.0);
            let mut st = CompressState::new("Звіт", 8, false);
            st.focus = Focus::Password;
            st.type_char('a');
            st.focus = Focus::Repeat;
            st.type_char('b');
            let mut surf = ShmSurface::new_offscreen(snap(C_W, s) as u32, snap(C_H, s) as u32);
            paint_compress(&mut surf, &mut text, &pal, s, &st, &lay, &labels, 0);
            let shots = std::env::var_os("NFUA_ARCHIVE_DIALOG_SHOTS").map(std::path::PathBuf::from);
            if let Some(d) = &shots {
                let _ = surf.save_png(&d.join(format!("compress-{}.png", (s * 100.0) as u32)));
            }
            let er = lay.error;
            let mut red = false;
            for y in er.1..er.1 + er.3 {
                for x in er.0..er.0 + er.2 {
                    red |= px(&surf, x, y) == WARN_RED;
                }
            }
            assert!(red, "inline error is red at scale {s}");
            // Hard pixels: the name field only holds field, border, text, caret and the grey extension.
            let nr = lay.name;
            let mut colours = HashSet::new();
            for y in nr.1..nr.1 + nr.3 {
                for x in nr.0..nr.0 + nr.2 {
                    colours.insert(px(&surf, x, y));
                }
            }
            assert!(colours.len() <= 4, "no antialiasing in the name field at {s}: {colours:?}");
            // Uniform field border: the same width on all four sides.
            let b = snap_border(1.0, s);
            let fr = lay.boxes[0];
            for k in 0..b {
                assert_eq!(px(&surf, fr.0 + k, fr.1 + fr.3 / 2), pal.button_border);
                assert_eq!(px(&surf, fr.0 + fr.2 - 1 - k, fr.1 + fr.3 / 2), pal.button_border);
                assert_eq!(px(&surf, fr.0 + fr.2 / 2, fr.1 + k), pal.button_border);
                assert_eq!(px(&surf, fr.0 + fr.2 / 2, fr.1 + fr.3 - 1 - k), pal.button_border);
            }
            assert_ne!(px(&surf, fr.0 + b, fr.1 + fr.3 / 2), pal.button_border);

            // Budget warning: a solid red band with square corners across the full width.
            let words = budget_text();
            let lines = summary_lines(&mut text, "This archive expands to 40 GB from 4 MB (10000:1). Over the limit of 20 GB.", s);
            let bl = budget_layout(s, lines.len(), 110.0, 88.0);
            let mut surf = ShmSurface::new_offscreen(snap(bl.w_log, s) as u32, snap(bl.h_log, s) as u32);
            paint_budget(&mut surf, &mut text, &pal, s, &bl, &words, "bomb.zip", &lines, false, 0);
            if let Some(d) = &shots {
                let _ = surf.save_png(&d.join(format!("budget-{}.png", (s * 100.0) as u32)));
            }
            let w = surf.width() as i32;
            assert_eq!(px(&surf, 0, 0), WARN_RED);
            assert_eq!(px(&surf, w - 1, 0), WARN_RED);
            assert_eq!(px(&surf, 0, bl.band.3 - 1), WARN_RED);
            assert_eq!(px(&surf, w - 1, bl.band.3 - 1), WARN_RED);
            assert_eq!(px(&surf, 0, bl.band.3), pal.dialog);
            let mut band = HashSet::new();
            for y in 0..bl.band.3 {
                for x in 0..w {
                    band.insert(px(&surf, x, y));
                }
            }
            assert!(band.len() <= 2, "band has red and white only at {s}: {band:?}");
        }
    }
}
