//! The viewer window: toolbar, breadcrumb, folder tree, file list and status bar, drawn with
//! hard pixels into one MIT-SHM surface.

use std::collections::HashSet;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nfua_archive_core::budget::Declared;
use nfua_archive_core::client::ListError;
use nfua_archive_core::job;
use nfua_common_rs::dialogs::{show_confirm_dialog, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_RETURN, XK_UP,
};
use nfua_common_rs::snap::snap;
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::{theme, window_geom, xkb};
use nfua_explorer_rs::archive_dialogs::{self, WARN_RED};
use nfua_explorer_rs::fs_ops::{self, FileJobHandle, JobKind};
use nfua_explorer_rs::theme_pal::{ExplorerPalette, Rgb};
use nfua_explorer_rs::archive_job::{self, Background};
use nfua_explorer_rs::dialogs_ui;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use zeroize::Zeroizing;

use crate::layout::{self, contains, Layout, R};
use crate::model::{self, tl, tl_in, Tree, ROOT};

const XK_BACKSPACE: u32 = 0xff08;
const XK_PRIOR: u32 = 0xff55;
const XK_NEXT: u32 = 0xff56;
const XK_KP_ENTER: u32 = 0xff8d;
const DOUBLE_CLICK: Duration = Duration::from_millis(450);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hover {
    None,
    Button(usize),
    Tree(usize),
    Row(usize),
}

enum Busy {
    Idle,
    /// Listing in the sandboxed worker; the window keeps drawing meanwhile.
    Loading(Background<Result<(Tree, Declared), ListError>>),
    Testing(Background<Result<u64, ListError>>),
}

/// What a toolbar button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    ExtractAll,
    ExtractTo,
    Test,
    Info,
}

const ACTIONS: [Action; 4] = [Action::ExtractAll, Action::ExtractTo, Action::Test, Action::Info];

fn action_label(a: Action) -> &'static str {
    action_label_in(a, i18n::current_locale())
}

fn action_label_in(a: Action, loc: &str) -> &'static str {
    match a {
        Action::ExtractAll => i18n::tr_locale(loc, "Extract All"),
        Action::ExtractTo => tl_in(loc, "Extract to…", "Видобути до…"),
        Action::Test => tl_in(loc, "Test", "Перевірити"),
        Action::Info => tl_in(loc, "Info", "Відомості"),
    }
}

/// Toolbar button widths in logical pixels: the label plus 10 px on each side.
fn button_widths(text: &mut TextEngine, scale: f32, loc: &str) -> [f32; 4] {
    ACTIONS.map(|a| (text.measure_width(action_label_in(a, loc), 12.0, scale, FontRole::UiRegular) as f32 / scale).ceil() + 20.0)
}

/// List headers: Name, Size, Packed, Modified (the lock column has none).
fn list_heads_in(loc: &str) -> [&'static str; 4] {
    [i18n::tr_locale(loc, "Name"), i18n::tr_locale(loc, "Size"), tl_in(loc, "Packed", "Стиснуто"), i18n::tr_locale(loc, "Modified")]
}

pub struct Viewer {
    conn: RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    wm_delete: u32,
    surf: ShmSurface,
    pkeys: PhysicalKeys,
    keymap: xkb::CoreKeymap,
    scale: f32,
    w: i32,
    h: i32,
    pal: ExplorerPalette,
    lay: Layout,
    btn_w: [f32; 4],

    archive: PathBuf,
    archive_name: String,
    password: Option<Zeroizing<Vec<u8>>>,
    tree: Tree,
    declared: Declared,
    /// Shown in the status bar instead of the totals (load errors, "Testing…").
    notice: Option<String>,

    cwd: usize,
    rows: Vec<usize>,
    sel: Option<usize>,
    scroll: usize,
    sb_drag: Option<(VScrollbar, i32)>,
    tree_scroll: usize,
    expanded: HashSet<usize>,
    search: String,
    hover: Hover,
    last_click: Option<(Instant, usize)>,
    busy: Busy,
    jobs: Vec<Arc<FileJobHandle>>,
    dirty: bool,
    running: bool,
}

/// A background result.
enum Finished {
    Loaded(Result<(Tree, Declared), ListError>),
    Tested(Result<u64, ListError>),
}

fn empty_tree(name: &str) -> Tree {
    let listing = job::Listing { format: nfua_archive_core::ArchiveFormat::Zip, entries: Vec::new(), declared: Declared::default() };
    Tree::build(&listing, name, 0)
}

impl Viewer {
    pub fn open(archive: &Path, text: &mut TextEngine) -> Result<Self, String> {
        shm_surface::configure_glibc_allocator();
        let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("X11: {e}"))?;
        let scale = detect_scale_strict(Some(&conn), screen_num);
        let screen = &conn.setup().roots[screen_num];
        let (sw, sh) = (i32::from(screen.width_in_pixels), i32::from(screen.height_in_pixels));
        let (dw, dh) = layout::window_size(scale, layout::DEFAULT_W, layout::DEFAULT_H);
        let (w, h) = (dw.min(sw), dh.min(sh));
        let (min_w, min_h) = layout::window_size(scale, layout::MIN_W, layout::MIN_H);
        let wa = nfua_common_rs::x11::workarea(&conn, screen.root, nfua_common_rs::x11::Rect { x: 0, y: 0, width: sw, height: sh });
        let x = wa.x + (wa.width - w).max(0) / 2;
        let y = wa.y + (wa.height - h).max(0) / 2;
        let zfw = window_geom::create_zero_flicker_window(
            &conn,
            screen_num,
            x,
            y,
            w as u32,
            h as u32,
            min_w.min(sw) as u32,
            min_h.min(sh) as u32,
            None,
            EventMask::EXPOSURE
                | EventMask::KEY_PRESS
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::LEAVE_WINDOW
                | EventMask::STRUCTURE_NOTIFY
                | EventMask::FOCUS_CHANGE,
        )?;
        window_geom::set_wm_class(&conn, zfw.window, "nfua-archive", "NfuaArchive");
        window_geom::set_wm_pid(&conn, zfw.window);
        let mut surf = ShmSurface::new(&conn);
        surf.ensure_size(&conn, w as u32, h as u32);
        let pkeys = PhysicalKeys::from_connection(&conn);
        let keymap = xkb::CoreKeymap::from_connection(&conn);
        let btn_w = button_widths(text, scale, i18n::current_locale());
        let archive_name = archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| archive.display().to_string());
        let v = Self {
            lay: Layout::new(w, h, scale, btn_w),
            conn,
            screen_num,
            win: zfw.window,
            gc: zfw.gc,
            depth: zfw.depth,
            wm_delete: zfw.wm_delete_window,
            surf,
            pkeys,
            keymap,
            scale,
            w,
            h,
            pal: ExplorerPalette::live(),
            btn_w,
            archive: archive.to_path_buf(),
            tree: empty_tree(&archive_name),
            archive_name,
            password: None,
            declared: Declared::default(),
            notice: Some(tl("Reading the archive…", "Читання архіву…").to_string()),
            cwd: ROOT,
            rows: Vec::new(),
            sel: None,
            scroll: 0,
            sb_drag: None,
            tree_scroll: 0,
            expanded: HashSet::from([ROOT]),
            search: String::new(),
            hover: Hover::None,
            last_click: None,
            busy: Busy::Idle,
            jobs: Vec::new(),
            dirty: true,
            running: true,
        };
        // The breadcrumb replaces this once the archive is read.
        window_geom::set_window_title(&v.conn, v.win, tl("Archive", "Архів"));
        Ok(v)
    }

    // -----------------------------------------------------------------------
    // Loading and navigation
    // -----------------------------------------------------------------------

    /// Start listing the archive in the worker; [`Self::poll_background`] takes the result.
    fn start_load(&mut self) {
        let (archive, pw, name) = (self.archive.clone(), self.password.clone(), self.archive_name.clone());
        // Listing and building the tree both happen off this thread.
        self.busy = Busy::Loading(Background::start(move |ctl| {
            let l = archive_job::list(&archive, pw.as_deref().map(Vec::as_slice), ctl)?;
            let size = std::fs::metadata(&archive).map(|m| m.len()).unwrap_or(l.declared.packed);
            Ok((Tree::build(&l, &name, size), l.declared))
        }));
        self.notice = Some(tl("Reading the archive…", "Читання архіву…").to_string());
        self.dirty = true;
    }

    /// A finished listing: show it, or ask for the password and list again.
    fn loaded(&mut self, res: Result<(Tree, Declared), ListError>, text: &mut TextEngine) {
        match res {
            Ok((tree, declared)) => {
                self.tree = tree;
                self.declared = declared;
                self.notice = None;
                self.navigate(ROOT);
            }
            Err(ListError::WrongPassword) => {
                self.notice = Some(tl("This archive is protected with a password.", "Цей архів захищено паролем.").to_string());
                self.paint(text);
                self.present();
                let wrong = self.password.is_some();
                match self.ask_password(text, wrong) {
                    Some(p) => {
                        self.password = Some(p);
                        self.start_load();
                    }
                    None => self.running = false,
                }
            }
            Err(ListError::Other(e)) => {
                self.notice = Some(format!("{}: {}", i18n::tr("Error"), model::localize_error(&e)));
                self.navigate(ROOT);
            }
        }
        self.dirty = true;
    }

    fn ask_password(&mut self, text: &mut TextEngine, wrong: bool) -> Option<Zeroizing<Vec<u8>>> {
        let (conn, surf, win, gc, depth) = (&self.conn, &self.surf, self.win, self.gc, self.depth);
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        };
        let r = archive_dialogs::show_archive_password_prompt(conn, self.screen_num, win, text, &self.pal, self.scale, &self.archive_name, wrong, &mut repaint);
        self.after_dialog();
        r
    }

    fn navigate(&mut self, to: usize) {
        self.cwd = to;
        self.search.clear();
        for a in self.tree.ancestors(to) {
            self.expanded.insert(a);
        }
        self.refresh_rows();
        // Nothing selected yet: the first ↓ picks the first row.
        self.sel = None;
        self.scroll = 0;
        self.sb_drag = None;
        self.update_title();
        self.dirty = true;
    }

    fn refresh_rows(&mut self) {
        self.rows = self.tree.visible(self.cwd, &self.search);
        if let Some(s) = self.sel {
            self.sel = (!self.rows.is_empty()).then(|| s.min(self.rows.len() - 1));
        }
        self.scroll = self.scroll.min(self.rows.len().saturating_sub(1));
    }

    fn update_title(&self) {
        let t = format!("{} \u{2014} {}", self.tree.breadcrumb(self.cwd), tl("Archive", "Архів"));
        window_geom::set_window_title(&self.conn, self.win, &t);
        let _ = self.conn.flush();
    }

    fn go_up(&mut self) {
        if self.cwd != ROOT {
            let from = self.cwd;
            self.navigate(self.tree.nodes[from].parent);
            if let Some(i) = self.rows.iter().position(|&r| r == from) {
                self.select(i);
            }
        }
    }

    fn open_row(&mut self, i: usize) {
        if let Some(&n) = self.rows.get(i) {
            if self.tree.nodes[n].is_dir {
                self.navigate(n);
            }
        }
    }

    fn select(&mut self, i: usize) {
        if self.rows.is_empty() {
            self.sel = None;
            return;
        }
        let i = i.min(self.rows.len() - 1);
        self.sel = Some(i);
        let page = self.lay.list_rows().max(1);
        if i < self.scroll {
            self.scroll = i;
        } else if i >= self.scroll + page {
            self.scroll = i + 1 - page;
        }
        self.dirty = true;
    }

    fn move_sel(&mut self, delta: isize) {
        let cur = self.sel.map_or(-1, |s| s as isize);
        let max = self.rows.len() as isize - 1;
        self.select((cur + delta).clamp(0, max.max(0)) as usize);
    }

    fn tree_rows(&self) -> Vec<usize> {
        self.tree.tree_rows(&|i| self.expanded.contains(&i))
    }

    // -----------------------------------------------------------------------
    // Painting
    // -----------------------------------------------------------------------

    fn present(&mut self) {
        let _ = self.surf.present(&self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
    }

    fn paint(&mut self, text: &mut TextEngine) {
        self.dirty = false;
        let pal = self.pal;
        let lay = self.lay.clone();
        let s = self.scale;
        let b = lay.b;
        let trows = self.tree_rows();
        let surf = &mut self.surf;
        surf.fill_rect(0, 0, self.w, self.h, pal.bg);

        // Toolbar.
        fill(surf, lay.toolbar, pal.chrome);
        // Separators use the border colour: it stands out from every fill in light and dark.
        hline(surf, lay.toolbar, b, pal.border);
        let busy = matches!(self.busy, Busy::Testing(_));
        for (i, a) in ACTIONS.into_iter().enumerate() {
            let r = lay.buttons[i];
            let enabled = !busy || a == Action::Info;
            if self.hover == Hover::Button(i) && enabled {
                fill(surf, r, pal.hover);
                surf.stroke_rect(r.0, r.1, r.2, r.3, b, pal.border);
            }
            let col = if enabled { pal.text } else { pal.disabled };
            text_mid(surf, text, r.0 + snap(10.0, s), r, r.0 + r.2, action_label(a), 12.0, s, FontRole::UiRegular, col);
        }
        let sr_ = lay.search;
        fill(surf, sr_, pal.field);
        surf.stroke_rect(sr_.0, sr_.1, sr_.2, sr_.3, b, if self.search.is_empty() { pal.border } else { pal.field_focus });
        let inset = snap(8.0, s);
        if self.search.is_empty() {
            text_mid(surf, text, sr_.0 + inset, sr_, sr_.0 + sr_.2 - inset, i18n::tr("Search"), 12.0, s, FontRole::UiRegular, pal.disabled);
        } else {
            let shown = elide_left(text, &self.search, sr_.2 - inset * 2 - b * 2, s);
            let end = text_mid(surf, text, sr_.0 + inset, sr_, sr_.0 + sr_.2 - inset, &shown, 12.0, s, FontRole::UiRegular, pal.text);
            surf.fill_rect(end + b, sr_.1 + snap(5.0, s), b, sr_.3 - snap(10.0, s), pal.text);
        }

        // Address bar: the breadcrumb.
        fill(surf, lay.address, pal.bg);
        hline(surf, lay.address, b, pal.border);
        let cr = lay.crumb;
        let mut x = cr.0 + inset;
        let mut chain = vec![self.cwd];
        chain.extend(self.tree.ancestors(self.cwd));
        chain.reverse();
        for (k, &n) in chain.iter().enumerate() {
            if k > 0 {
                x = text_mid(surf, text, x, cr, cr.0 + cr.2, " \u{203a} ", 12.0, s, FontRole::UiRegular, pal.dim);
            }
            let col = if k + 1 == chain.len() { pal.text } else { pal.dim };
            x = text_mid(surf, text, x, cr, cr.0 + cr.2, &self.tree.nodes[n].name, 12.0, s, FontRole::UiRegular, col);
        }

        // Folder tree.
        fill(surf, lay.tree, pal.nav);
        for (vi, &n) in trows.iter().skip(self.tree_scroll).take(lay.tree_rows()).enumerate() {
            let r = lay.tree_row(vi);
            if n == self.cwd {
                fill(surf, r, pal.nav_current);
            } else if self.hover == Hover::Tree(vi) {
                fill(surf, r, pal.nav_hover);
            }
            let indent = lay.tree_indent(self.tree.depth(n));
            let cy = r.1 + r.3 / 2;
            if self.tree.has_subfolders(n) {
                let half = snap(3.0, s);
                let ex = snap(indent, s);
                if self.expanded.contains(&n) {
                    down_arrow(surf, ex, cy - half / 2, half, pal.dim);
                } else {
                    archive_dialogs::draw_arrow(surf, ex + half / 2, cy, half, true, pal.chevron_closed);
                }
            }
            let gx = snap(indent + 12.0, s);
            folder_glyph(surf, gx, r, s);
            text_mid(surf, text, gx + snap(20.0, s), r, r.0 + r.2 - inset, &self.tree.nodes[n].name, 12.0, s, FontRole::UiRegular, pal.text);
        }

        // Splitter: a thin line at its left edge.
        fill(surf, lay.splitter, pal.chrome);
        surf.fill_rect(lay.splitter.0, lay.splitter.1, b, lay.splitter.3, pal.border);

        // List header.
        let hr = lay.header;
        fill(surf, hr, pal.bg);
        hline(surf, hr, b, pal.head_line);
        let heads = list_heads_in(i18n::current_locale());
        for (i, c) in lay.cols.iter().enumerate() {
            if i > 0 && i < 4 {
                surf.fill_rect(c.0, hr.1, b, hr.3 - b, pal.head_line);
            }
            if i == 4 {
                lock_glyph(surf, (c.0, hr.1, c.2, hr.3), s, pal.head_text);
                continue;
            }
            let right = i == 1 || i == 2;
            draw_cell(surf, text, *c, heads[i], right, inset, s, pal.head_text);
        }

        // Rows.
        let visible = lay.list_rows();
        for (vi, &n) in self.rows.iter().skip(self.scroll).take(visible).enumerate() {
            let idx = self.scroll + vi;
            let r = lay.list_row(vi);
            let node = &self.tree.nodes[n];
            if self.sel == Some(idx) {
                fill(surf, r, pal.sel);
            } else if self.hover == Hover::Row(idx) {
                fill(surf, r, pal.hover);
            }
            let c0 = (lay.cols[0].0, r.1, lay.cols[0].2, r.3);
            let gx = c0.0 + inset;
            if node.is_dir {
                folder_glyph(surf, gx, c0, s);
            } else {
                file_glyph(surf, gx, c0, s, pal.dim, pal.field);
            }
            let name_r = (gx + snap(20.0, s), r.1, c0.0 + c0.2 - gx - snap(20.0, s), r.3);
            draw_cell(surf, text, name_r, &node.name, false, 0, s, pal.text);
            if !node.is_dir {
                draw_cell(surf, text, (lay.cols[1].0, r.1, lay.cols[1].2, r.3), &model::format_size(node.size), true, inset, s, pal.text);
                if node.packed > 0 {
                    draw_cell(surf, text, (lay.cols[2].0, r.1, lay.cols[2].2, r.3), &model::format_size(node.packed), true, inset, s, pal.dim);
                }
            }
            draw_cell(surf, text, (lay.cols[3].0, r.1, lay.cols[3].2, r.3), &model::format_mtime(node.mtime), false, inset, s, pal.dim);
            if node.encrypted {
                lock_glyph(surf, (lay.cols[4].0, r.1, lay.cols[4].2, r.3), s, pal.text);
            }
        }
        if self.rows.is_empty() {
            let msg = if self.search.is_empty() {
                tl("This folder is empty.", "Ця тека порожня.")
            } else {
                tl("No items match your search.", "Нічого не знайдено.")
            };
            let r = lay.list_row(0);
            let tw = text.measure_width(msg, 12.0, s, FontRole::UiRegular);
            text_mid(surf, text, r.0 + (r.2 - tw) / 2, r, r.0 + r.2, msg, 12.0, s, FontRole::UiRegular, pal.empty_text);
        }
        // Scrollbar when the rows do not fit.
        if let Some(sb) = list_scrollbar_geom(&lay, self.rows.len(), self.scroll, s) {
            surf.fill_rect(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, pal.scroll_handle);
        }

        // Status bar.
        let st = lay.status;
        fill(surf, st, pal.status);
        surf.fill_rect(st.0, st.1, st.2, b, pal.border);
        let left = self.notice.clone().unwrap_or_else(|| model::status_line(&self.tree));
        let mut right_edge = st.0 + st.2 - inset;
        let rej = model::rejected_line(self.tree.rejected);
        if !rej.is_empty() {
            let warn = if pal.light { WARN_RED } else { pal.warn };
            let tw = text.measure_width(&rej, 12.0, s, FontRole::UiRegular);
            let tx = right_edge - tw;
            text_mid(surf, text, tx, st, right_edge, &rej, 12.0, s, FontRole::UiRegular, warn);
            let half = snap(6.0, s);
            warn_glyph(surf, tx - half * 2 - snap(6.0, s), st.1 + st.3 / 2, half, warn);
            right_edge = tx - half * 2 - snap(14.0, s);
        }
        text_mid(surf, text, st.0 + inset, st, right_edge, &left, 12.0, s, FontRole::UiRegular, pal.text);
    }

    // -----------------------------------------------------------------------
    // Actions
    // -----------------------------------------------------------------------

    /// Bring the window back in line after a modal dialog swallowed its events.
    fn after_dialog(&mut self) {
        if let Ok(Ok(g)) = self.conn.get_geometry(self.win).map(|c| c.reply()) {
            self.resize(i32::from(g.width), i32::from(g.height));
        }
        self.dirty = true;
    }

    fn resize(&mut self, w: i32, h: i32) {
        if (w, h) != (self.w, self.h) && w > 0 && h > 0 {
            self.w = w;
            self.h = h;
            self.surf.ensure_size(&self.conn, w as u32, h as u32);
            self.lay = Layout::new(w, h, self.scale, self.btn_w);
            self.sb_drag = None;
            self.select(self.sel.unwrap_or(0));
            self.dirty = true;
        }
    }

    fn show_message(&mut self, text: &mut TextEngine, title: &str, heading: &str, lines: &[String]) {
        let (conn, surf, win, gc, depth) = (&self.conn, &self.surf, self.win, self.gc, self.depth);
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        };
        dialogs_ui::show_error_dialog(conn, self.screen_num, win, text, &self.pal, self.scale, title, heading, lines, &mut repaint);
        self.after_dialog();
    }

    /// A password for jobs on an archive with encrypted members (asked once, then kept).
    fn ensure_password(&mut self, text: &mut TextEngine) -> bool {
        if self.tree.encrypted && self.password.is_none() {
            match self.ask_password(text, false) {
                Some(p) => self.password = Some(p),
                None => return false,
            }
        }
        true
    }

    fn run_action(&mut self, a: Action, text: &mut TextEngine) {
        match a {
            Action::ExtractAll => {
                let dir = self.archive.parent().unwrap_or(Path::new(".")).to_path_buf();
                let dest = fs_ops::unique_dir_path(&dir, &fs_ops::archive_stem(&self.archive_name));
                self.extract(dest, text);
            }
            Action::ExtractTo => {
                let dir = self.archive.parent().unwrap_or(Path::new(".")).to_path_buf();
                let initial = fs_ops::unique_dir_path(&dir, &fs_ops::archive_stem(&self.archive_name));
                let (conn, surf, win, gc, depth) = (&self.conn, &self.surf, self.win, self.gc, self.depth);
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                    let _ = conn.flush();
                };
                let answer = dialogs_ui::show_path_prompt_dialog(
                    conn,
                    self.screen_num,
                    win,
                    text,
                    &self.pal,
                    self.scale,
                    tl("Extract to", "Видобути до"),
                    tl("Extract the files to this folder:", "Видобути файли до цієї теки:"),
                    &initial.display().to_string(),
                    i18n::tr("Extract"),
                    &mut repaint,
                );
                self.after_dialog();
                if let Some(p) = answer {
                    let p = PathBuf::from(p);
                    let dest = if p.is_absolute() { p } else { dir.join(p) };
                    self.extract(dest, text);
                }
            }
            Action::Test => {
                if !matches!(self.busy, Busy::Idle) || !self.ensure_password(text) {
                    return;
                }
                let (path, pw) = (self.archive.clone(), self.password.clone());
                self.busy = Busy::Testing(Background::start(move |ctl| archive_job::test(&path, pw.as_deref().map(Vec::as_slice), ctl)));
                self.notice = Some(tl("Testing the archive…", "Перевірка архіву…").to_string());
                self.dirty = true;
            }
            Action::Info => {
                let t = &self.tree;
                let yes_no = |b: bool| if b { tl("yes", "так") } else { tl("no", "ні") };
                let ratio = model::savings_text(t.total, t.archive_size).map(|r| format!(" ({r})")).unwrap_or_default();
                let mut lines = vec![
                    format!("{}: {}", i18n::tr("Format"), t.format.extension()),
                    format!("{}: {}", tl("Unpacked size", "Розмір без стиснення"), model::format_size(t.total)),
                    format!("{}: {}{ratio}", tl("Archive size", "Розмір архіву"), model::format_size(t.archive_size)),
                    format!("{}: {} / {}", tl("Files / folders", "Файли / теки"), t.files, t.folders),
                    format!("{}: {}", tl("Encrypted", "Зашифровано"), yes_no(t.encrypted)),
                ];
                if t.rejected > 0 {
                    lines.push(model::rejected_line(t.rejected));
                }
                let name = self.archive_name.clone();
                self.show_message(text, tl("Info", "Відомості"), &name, &lines);
            }
        }
    }

    fn extract(&mut self, dest: PathBuf, text: &mut TextEngine) {
        if !matches!(self.busy, Busy::Idle) || !self.ensure_password(text) {
            return;
        }
        // The worker checks the zip-bomb limits and asks through the progress window.
        let job = match &self.password {
            None => fs_ops::start_archive_job(JobKind::Extract, vec![self.archive.clone()], dest, None),
            Some(pw) => {
                // The shared job runner has no password slot: run the same extraction here.
                let h = Arc::new(FileJobHandle::new(JobKind::Extract, std::slice::from_ref(&self.archive), &dest));
                let (j, archive, pw) = (Arc::clone(&h), self.archive.clone(), pw.clone());
                std::thread::spawn(move || {
                    match archive_job::extract(&j, &archive, &dest, Some(pw.as_slice()), None) {
                        Ok(_) => {
                            j.done_files.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => archive_job::fail(&j, e),
                    }
                    j.done_bytes.store(j.total_bytes.load(Ordering::Relaxed), Ordering::Relaxed);
                    j.active.store(false, Ordering::SeqCst);
                });
                h
            }
        };
        // Progress in its own window and connection, so this one keeps drawing.
        let j = Arc::clone(&job);
        std::thread::spawn(move || dialogs_ui::show_standalone_copy_progress_dialog(&j));
        self.jobs.push(job);
    }

    /// Report finished listings, jobs and tests.
    fn poll_background(&mut self, text: &mut TextEngine) {
        // `Some(None)`: the thread ended without a result.
        let done: Option<Option<Finished>> = match &self.busy {
            Busy::Idle => None,
            Busy::Loading(b) => b.poll().map(|r| r.ok().map(Finished::Loaded)),
            Busy::Testing(b) => b.poll().map(|r| r.ok().map(Finished::Tested)),
        };
        if let Some(done) = done {
            self.busy = Busy::Idle;
            self.notice = None;
            self.dirty = true;
            match done {
                None => {}
                Some(Finished::Loaded(r)) => self.loaded(r, text),
                Some(Finished::Tested(r)) => {
                    let title = tl("Test", "Перевірка");
                    match r {
                        Ok(_) => {
                            let line = format!("{}: {}", tl("Files checked", "Перевірено файлів"), self.tree.files);
                            self.show_message(text, title, tl("No errors found.", "Помилок не знайдено."), &[line]);
                        }
                        Err(ListError::WrongPassword) => {
                            self.password = None;
                            self.show_message(text, title, tl("The password is wrong.", "Пароль неправильний."), &[]);
                        }
                        Err(ListError::Other(e)) => self.show_message(text, title, tl("The archive has errors.", "Архів містить помилки."), &[model::localize_error(&e)]),
                    }
                }
            }
        }
        let mut finished = Vec::new();
        self.jobs.retain(|j| {
            if j.active.load(Ordering::SeqCst) {
                true
            } else {
                finished.push(Arc::clone(j));
                false
            }
        });
        for j in finished {
            if j.cancelled.load(Ordering::SeqCst) {
                continue;
            }
            let errs: Vec<String> = j.errors.lock().map(|e| e.iter().map(|m| model::localize_error(m)).collect()).unwrap_or_default();
            if !errs.is_empty() {
                self.show_message(text, tl("Extract", "Видобути"), tl("Some files were not extracted.", "Деякі файли не видобуто."), &errs);
            } else if j.done_files.load(Ordering::Relaxed) > 0 {
                self.extracted(&j.dest, text);
            }
        }
    }

    /// A finished extraction: say so, where to, and offer to open the folder.
    fn extracted(&mut self, dest: &Path, text: &mut TextEngine) {
        let body = model::extracted_line(self.tree.files, &dest.display().to_string());
        let opts = ConfirmOpts {
            title: tl("Extract", "Видобути"),
            heading: tl("Extraction complete", "Видобування завершено"),
            body: &body,
            confirm_label: tl("Open folder", "Відкрити теку"),
            cancel_label: i18n::tr("Close"),
            danger: false,
        };
        let (conn, surf, win, gc, depth) = (&self.conn, &self.surf, self.win, self.gc, self.depth);
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        };
        let open = show_confirm_dialog(conn, self.screen_num, win, text, self.scale, self.pal.light, &opts, &mut repaint);
        self.after_dialog();
        if open && dest.is_dir() {
            let _ = nfua_common_rs::paths::spawn_reaped(std::process::Command::new("nfua-explorer").arg(dest));
        }
    }

    // -----------------------------------------------------------------------
    // Input
    // -----------------------------------------------------------------------

    fn list_scrollbar(&self) -> Option<VScrollbar> {
        list_scrollbar_geom(&self.lay, self.rows.len(), self.scroll, self.scale)
    }

    fn hover_at(&self, x: i32, y: i32) -> Hover {
        if let Some(i) = self.lay.buttons.iter().position(|&r| contains(r, x, y)) {
            return Hover::Button(i);
        }
        if let Some(i) = self.lay.tree_row_at(x, y) {
            return Hover::Tree(i);
        }
        if let Some(i) = self.lay.list_row_at(x, y) {
            if self.scroll + i < self.rows.len() {
                return Hover::Row(self.scroll + i);
            }
        }
        Hover::None
    }

    fn click(&mut self, x: i32, y: i32, text: &mut TextEngine) {
        match self.hover_at(x, y) {
            Hover::Button(i) => {
                let busy = matches!(self.busy, Busy::Testing(_));
                if !busy || ACTIONS[i] == Action::Info {
                    self.run_action(ACTIONS[i], text);
                }
            }
            Hover::Tree(vi) => {
                let rows = self.tree_rows();
                if let Some(&n) = rows.get(self.tree_scroll + vi) {
                    let ex = snap(self.lay.tree_indent(self.tree.depth(n)) + 10.0, self.scale);
                    if x < ex && self.tree.has_subfolders(n) {
                        if !self.expanded.remove(&n) {
                            self.expanded.insert(n);
                        }
                        self.dirty = true;
                    } else {
                        self.expanded.insert(n);
                        self.navigate(n);
                    }
                }
            }
            Hover::Row(i) => {
                let now = Instant::now();
                let double = matches!(self.last_click, Some((t, r)) if r == i && now.duration_since(t) < DOUBLE_CLICK);
                self.select(i);
                if double {
                    self.last_click = None;
                    self.open_row(i);
                } else {
                    self.last_click = Some((now, i));
                }
            }
            Hover::None => {}
        }
    }

    fn wheel(&mut self, x: i32, y: i32, down: bool) {
        if contains(self.lay.tree, x, y) {
            let max = self.tree_rows().len().saturating_sub(self.lay.tree_rows());
            self.tree_scroll = if down { (self.tree_scroll + 3).min(max) } else { self.tree_scroll.saturating_sub(3) };
        } else {
            let max = self.rows.len().saturating_sub(self.lay.list_rows());
            self.scroll = if down { (self.scroll + 3).min(max) } else { self.scroll.saturating_sub(3) };
        }
        self.dirty = true;
    }

    fn key(&mut self, detail: u8, state: u16) {
        let ks = self.pkeys.group0_keysym(detail);
        let (ctrl, alt) = (state & 4 != 0, state & 8 != 0);
        let page = self.lay.list_rows().max(1) as isize;
        match ks {
            XK_ESCAPE if !self.search.is_empty() => {
                self.search.clear();
                self.refresh_rows();
            }
            XK_ESCAPE => self.running = false,
            _ if ctrl && (ks == u32::from(b'q') || ks == u32::from(b'w')) => self.running = false,
            XK_UP if alt => self.go_up(),
            XK_UP => self.move_sel(-1),
            XK_DOWN => self.move_sel(1),
            XK_PRIOR => self.move_sel(-page),
            XK_NEXT => self.move_sel(page),
            XK_HOME => self.select(0),
            XK_END => self.select(self.rows.len().saturating_sub(1)),
            XK_RETURN | XK_KP_ENTER => {
                if let Some(i) = self.sel {
                    self.open_row(i);
                }
            }
            XK_BACKSPACE if !self.search.is_empty() => {
                if ctrl {
                    self.search.clear();
                } else {
                    self.search.pop();
                }
                self.refresh_rows();
                self.select(0);
            }
            XK_BACKSPACE => self.go_up(),
            _ if !ctrl && !alt => {
                if let Some(ch) = self.keymap.text_char(detail, state).filter(|c| !c.is_control()) {
                    if self.search.chars().count() < 120 {
                        self.search.push(ch);
                        self.refresh_rows();
                        self.select(0);
                    }
                }
            }
            _ => {}
        }
        self.dirty = true;
    }

    // -----------------------------------------------------------------------
    // Main loop
    // -----------------------------------------------------------------------

    pub fn run(mut self, text: &mut TextEngine) -> i32 {
        self.paint(text);
        let _ = self.conn.map_window(self.win);
        self.present();
        self.start_load();
        while self.running {
            let mut events = 0;
            loop {
                match self.conn.poll_for_event() {
                    Ok(Some(ev)) => {
                        events += 1;
                        self.handle(ev, text);
                        if !self.running {
                            break;
                        }
                    }
                    Ok(None) => break,
                    // The X server is gone: there is nothing left to draw on or to wait for
                    // (polling the dead socket would spin a core).
                    Err(_) => {
                        self.running = false;
                        break;
                    }
                }
            }
            if !self.running {
                break;
            }
            self.poll_background(text);
            if self.dirty && self.running {
                self.paint(text);
                self.present();
            }
            if events == 0 {
                let mut pfd = libc::pollfd { fd: self.conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 };
                let timeout = if matches!(self.busy, Busy::Idle) && self.jobs.is_empty() { 1000 } else { 100 };
                // SAFETY: one valid pollfd.
                unsafe { libc::poll(&mut pfd, 1, timeout) };
            }
        }
        self.password = None;
        // Closing ends every job: paused workers are continued, then stopped, and waited for,
        // so no worker is left frozen and no half-made folder stays behind.
        match std::mem::replace(&mut self.busy, Busy::Idle) {
            Busy::Loading(b) => b.cancel_and_wait(Duration::from_secs(10)),
            Busy::Testing(b) => b.cancel_and_wait(Duration::from_secs(10)),
            Busy::Idle => {}
        }
        for j in &self.jobs {
            j.cancelled.store(true, Ordering::SeqCst);
            j.paused.store(false, Ordering::SeqCst);
        }
        let t0 = Instant::now();
        while self.jobs.iter().any(|j| j.active.load(Ordering::SeqCst)) && t0.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.surf.release(&self.conn);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
        0
    }

    fn handle(&mut self, ev: Event, text: &mut TextEngine) {
        match ev {
            Event::Expose(e) if e.window == self.win && e.count == 0 => self.present(),
            Event::ConfigureNotify(c) if c.window == self.win => self.resize(i32::from(c.width), i32::from(c.height)),
            Event::ClientMessage(cm) if cm.window == self.win && cm.data.as_data32()[0] == self.wm_delete => self.running = false,
            Event::MotionNotify(m) if m.event == self.win => {
                if let Some((sb, grab)) = self.sb_drag {
                    let ns = sb.drag_scroll(i32::from(m.event_y), grab) as usize;
                    if ns != self.scroll {
                        self.scroll = ns;
                        self.dirty = true;
                    }
                    return;
                }
                let h = self.hover_at(i32::from(m.event_x), i32::from(m.event_y));
                if h != self.hover {
                    self.hover = h;
                    self.dirty = true;
                }
            }
            Event::LeaveNotify(l) if l.event == self.win && self.hover != Hover::None => {
                self.hover = Hover::None;
                self.dirty = true;
            }
            Event::ButtonRelease(br) if br.event == self.win && br.detail == 1 => {
                if self.sb_drag.take().is_some() {
                    self.dirty = true;
                }
            }
            Event::ButtonPress(bp) if bp.event == self.win => {
                let (x, y) = (i32::from(bp.event_x), i32::from(bp.event_y));
                match bp.detail {
                    1 => {
                        if let Some((sb, (grab, jumped))) =
                            self.list_scrollbar().and_then(|sb| sb.on_press(x, y).map(|res| (sb, res)))
                        {
                            self.sb_drag = Some((sb, grab));
                            if let Some(ns) = jumped {
                                self.scroll = ns as usize;
                            }
                            self.dirty = true;
                        } else {
                            self.click(x, y, text);
                        }
                    }
                    4 | 5 => self.wheel(x, y, bp.detail == 5),
                    _ => {}
                }
            }
            Event::KeyPress(kp) => self.key(kp.detail, u16::from(kp.state)),
            Event::MappingNotify(_) => {
                self.pkeys = PhysicalKeys::from_connection(&self.conn);
                self.keymap = xkb::CoreKeymap::from_connection(&self.conn);
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Drawing helpers (hard pixels, 90° corners)
// ---------------------------------------------------------------------------

fn list_scrollbar_geom(lay: &Layout, total: usize, scroll: usize, scale: f32) -> Option<VScrollbar> {
    let visible = lay.list_rows();
    if total <= visible || visible == 0 {
        return None;
    }
    let b = snap(1.0, scale).max(1);
    let top = lay.list_row(0).1;
    let track_h = lay.list.1 + lay.list.3 - top;
    let tw = snap(6.0, scale).max(4);
    let hit_w = snap(14.0, scale).max(tw);
    let min_thumb = snap(16.0, scale).max(8);
    VScrollbar::from_counts(
        lay.list.0 + lay.list.2 - tw - b,
        top,
        tw,
        track_h,
        visible as i32,
        total as i32,
        scroll as i32,
        min_thumb,
        hit_w,
    )
}

fn fill(surf: &mut ShmSurface, r: R, c: Rgb) {
    surf.fill_rect(r.0, r.1, r.2, r.3, c);
}

/// A `b`-pixel line along the bottom edge of `r`.
fn hline(surf: &mut ShmSurface, r: R, b: i32, c: Rgb) {
    surf.fill_rect(r.0, r.1 + r.3 - b, r.2, b, c);
}

/// One line of text centred vertically in `r`. Returns where it ends.
#[allow(clippy::too_many_arguments)]
fn text_mid(surf: &mut ShmSurface, text: &mut TextEngine, x: i32, r: R, max_x: i32, s: &str, px: f32, scale: f32, role: FontRole, col: Rgb) -> i32 {
    let (asc, desc, _) = text.line_metrics(px, scale, role);
    let by = r.1 + (r.3 + asc - desc) / 2;
    x + surf.draw_text(text, x, by, max_x, s, px, scale, role, col)
}

/// Text in a list cell, elided to fit, left or right aligned with `inset` padding.
#[allow(clippy::too_many_arguments)]
fn draw_cell(surf: &mut ShmSurface, text: &mut TextEngine, r: R, s: &str, right: bool, inset: i32, scale: f32, col: Rgb) {
    if s.is_empty() {
        return;
    }
    let room = r.2 - inset * 2;
    if room <= 0 {
        return;
    }
    let shown = text.elide_right(s, room, 12.0, scale, FontRole::UiRegular);
    let x = if right { r.0 + r.2 - inset - text.measure_width(&shown, 12.0, scale, FontRole::UiRegular) } else { r.0 + inset };
    text_mid(surf, text, x, r, r.0 + r.2 - inset, &shown, 12.0, scale, FontRole::UiRegular, col);
}

/// The end of `s` that fits in `max_w` (the search field shows what was typed last).
fn elide_left(text: &mut TextEngine, s: &str, max_w: i32, scale: f32) -> String {
    let chars: Vec<char> = s.chars().collect();
    for start in 0..chars.len() {
        let tail: String = chars[start..].iter().collect();
        if text.measure_width(&tail, 12.0, scale, FontRole::UiRegular) <= max_w {
            return tail;
        }
    }
    String::new()
}

fn down_arrow(surf: &mut ShmSurface, x: i32, y: i32, half: i32, col: Rgb) {
    for dy in 0..=half {
        surf.fill_rect(x + dy, y + dy, (half - dy) * 2 + 1, 1, col);
    }
}

/// Folder: a tab and a body, two flat colours.
fn folder_glyph(surf: &mut ShmSurface, x: i32, row: R, s: f32) {
    let body = (0xe8, 0xb8, 0x4a);
    let edge = (0xb0, 0x84, 0x20);
    let cy = row.1 + row.3 / 2;
    let w = snap(16.0, s);
    let h = snap(12.0, s);
    let top = cy - h / 2;
    let tab_h = snap(2.0, s);
    surf.fill_rect(x, top, snap(7.0, s), tab_h, edge);
    surf.fill_rect(x, top + tab_h, w, h - tab_h, body);
    surf.stroke_rect(x, top + tab_h, w, h - tab_h, snap(1.0, s).max(1), edge);
}

/// File: a white page with a border.
fn file_glyph(surf: &mut ShmSurface, x: i32, row: R, s: f32, edge: Rgb, paper: Rgb) {
    let cy = row.1 + row.3 / 2;
    let w = snap(12.0, s);
    let h = snap(15.0, s);
    let r = (x + snap(2.0, s), cy - h / 2, w, h);
    surf.fill_rect(r.0, r.1, r.2, r.3, paper);
    surf.stroke_rect(r.0, r.1, r.2, r.3, snap(1.0, s).max(1), edge);
}

/// Padlock: a square shackle over a solid body, centred in `cell`.
fn lock_glyph(surf: &mut ShmSurface, cell: R, s: f32, col: Rgb) {
    let b = snap(1.0, s).max(1);
    let bw = snap(10.0, s);
    let bh = snap(7.0, s);
    let sw = snap(6.0, s);
    let sh = snap(5.0, s);
    let x = cell.0 + (cell.2 - bw) / 2;
    let top = cell.1 + (cell.3 - bh - sh + b) / 2;
    let sx = x + (bw - sw) / 2;
    surf.stroke_rect(sx, top, sw, sh + b, b, col);
    surf.fill_rect(x, top + sh, bw, bh, col);
}

/// Warning triangle (pointing up) centred on `cy`.
fn warn_glyph(surf: &mut ShmSurface, x: i32, cy: i32, half: i32, col: Rgb) {
    for dy in 0..=half * 2 {
        let w = (dy + 1) | 1;
        let w = w.min(half * 2 + 1);
        surf.fill_rect(x + half - w / 2, cy - half + dy, w, 1, col);
    }
}

/// Build the text engine the way the rest of the desktop does (hard pixels when smoothing is off).
pub fn text_engine() -> Option<TextEngine> {
    let mut t = TextEngine::new(None)?;
    t.set_mode(TextMode::from(theme::font_smoothing()));
    Some(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::sr;

    fn px(s: &ShmSurface, x: i32, y: i32) -> Rgb {
        let i = ((y as u32 * s.width() + x as u32) * 4) as usize;
        let p = s.pixels();
        (p[i + 2], p[i + 1], p[i])
    }

    /// Toolbar buttons, list headers and the widest sizes and dates fit in English and
    /// Ukrainian at every scale, also in the smallest window.
    #[test]
    fn labels_fit_in_en_and_uk_at_every_scale() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        text.set_mode(TextMode::HardPixel);
        let ui = FontRole::UiRegular;
        for loc in ["en", "uk"] {
            for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
                let ctx = format!("{loc} at {s}");
                let btn_w = button_widths(&mut text, s, loc);
                let (w, h) = layout::window_size(s, layout::MIN_W, layout::MIN_H);
                let lay = Layout::new(w, h, s, btn_w);
                let pad = snap(10.0, s);
                for (i, a) in ACTIONS.into_iter().enumerate() {
                    let r = lay.buttons[i];
                    assert!(text.measure_width(action_label_in(a, loc), 12.0, s, ui) + 2 * pad <= r.2 + 1, "{:?}, {ctx}", a);
                    if i > 0 {
                        assert!(lay.buttons[i - 1].0 + lay.buttons[i - 1].2 < r.0, "buttons overlap, {ctx}");
                    }
                }
                assert!(lay.buttons[3].0 + lay.buttons[3].2 < lay.search.0, "buttons run into the search field, {ctx}");
                assert!(text.measure_width(i18n::tr_locale(loc, "Search"), 12.0, s, ui) + 2 * snap(8.0, s) <= lay.search.2, "{ctx}");
                let inset = snap(8.0, s);
                for (i, head) in list_heads_in(loc).iter().enumerate() {
                    assert!(text.measure_width(head, 12.0, s, ui) <= lay.cols[i].2 - 2 * inset, "{head}, {ctx}");
                }
                for n in [1023, 1023 * 1024 - 1, 99 * 1024 + 1000, 1023 * 1024 * 1024 * 1024] {
                    let v = model::format_size_in(loc, n);
                    assert!(text.measure_width(&v, 12.0, s, ui) <= lay.cols[1].2 - 2 * inset, "{v}, {ctx}");
                }
                let date = "2026-12-10 23:59";
                assert!(text.measure_width(date, 12.0, s, ui) <= lay.cols[3].2 - 2 * inset, "{ctx}");
            }
        }
    }

    #[test]
    fn viewer_text_is_ukrainian() {
        let russian = |t: &str| t.chars().any(|c| matches!(c, '\u{44b}' | '\u{42b}' | '\u{44d}' | '\u{42d}' | '\u{451}' | '\u{401}' | '\u{44a}' | '\u{42a}'));
        let mut pairs = 0;
        for src in [include_str!("ui.rs"), include_str!("model.rs"), include_str!("lib.rs"), include_str!("layout.rs")] {
            assert!(!russian(src));
            let code = src.split("#[cfg(test)]").next().unwrap();
            for chunk in code.split("tl(\"").skip(1).chain(code.split("tl_in(loc, \"").skip(1)) {
                let mut it = chunk.splitn(3, "\", \"");
                let (Some(_), Some(rest)) = (it.next(), it.next()) else { continue };
                let uk = rest.split('"').next().unwrap();
                assert!(uk.chars().any(|c| ('а'..='я').contains(&c) || ('А'..='Я').contains(&c) || "іїєґІЇЄҐ".contains(c)), "{uk}");
                pairs += 1;
            }
            for marker in ["i18n::tr(\"", "i18n::tr_locale(loc, \""] {
                for chunk in code.split(marker).skip(1) {
                    let en = chunk.split('"').next().unwrap();
                    assert_ne!(i18n::tr_dyn_locale("uk", en), en, "{en}");
                }
            }
        }
        assert!(pairs >= 25, "{pairs}");
    }

    #[test]
    fn glyphs_are_hard_pixel_and_symmetric() {
        for s in [1.0, 1.5, 2.0] {
            let mut surf = ShmSurface::new_offscreen(80, 80);
            surf.clear((255, 255, 255));
            lock_glyph(&mut surf, sr(0.0, 0.0, 24.0, 22.0, s), s, (0, 0, 0));
            let mut colours = HashSet::new();
            let mut ink = 0;
            for y in 0..80 {
                for x in 0..80 {
                    let c = px(&surf, x, y);
                    colours.insert(c);
                    ink += usize::from(c == (0, 0, 0));
                }
            }
            assert_eq!(colours.len(), 2, "two colours only at {s}");
            assert!(ink > 20);
            let mut surf = ShmSurface::new_offscreen(40, 40);
            surf.clear((255, 255, 255));
            warn_glyph(&mut surf, 4, 20, 6, WARN_RED);
            assert_eq!(px(&surf, 10, 14), WARN_RED, "apex");
            assert_eq!(px(&surf, 4, 26), WARN_RED, "base left");
            assert_eq!(px(&surf, 16, 26), WARN_RED, "base right");
        }
    }

    #[test]
    fn list_scrollbar_supports_thumb_drag_and_track_jump() {
        for s in [1.0, 1.5, 2.0] {
            let (w, h) = layout::window_size(s, layout::DEFAULT_W, layout::DEFAULT_H);
            let lay = Layout::new(w, h, s, [90.0, 90.0, 70.0, 70.0]);
            let vis = lay.list_rows();
            assert!(list_scrollbar_geom(&lay, vis, 0, s).is_none());
            let total = vis + 40;
            let sb = list_scrollbar_geom(&lay, total, 0, s).expect("scrollbar when overflowing");
            assert_eq!(sb.max_scroll, 40);
            // Press on thumb: no jump, smooth drag to bottom and back to top.
            let (grab, jumped) = sb.on_press(sb.track_x + 1, sb.thumb_y + 2).expect("thumb press");
            assert_eq!(jumped, None);
            assert_eq!(sb.drag_scroll(sb.track_y + sb.track_h + 40, grab), 40);
            assert_eq!(sb.drag_scroll(sb.track_y - 40, grab), 0);
            // Press on lower track: jumps directly and hands back a valid drag grab offset.
            let (grab2, jumped2) = sb.on_press(sb.hit_x + 1, sb.track_y + sb.track_h - 4).expect("track press");
            assert!(jumped2.unwrap() > 20);
            assert_eq!(sb.drag_scroll(sb.track_y + sb.track_h, grab2), 40);
        }
    }
}
