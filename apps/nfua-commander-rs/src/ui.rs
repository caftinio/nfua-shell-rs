//! 1:1 pixel-perfect Twin Commander dual-pane renderer, layout engine, and hit-tester.
//!
//! Renders completely into an offscreen MIT-SHM `ShmSurface` using `CommanderFontEngine`
//! for zero-flicker uncomposited X11 presentation at 100%-250% HiDPI scaling.

use nfua_common_rs::i18n;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::FontRole;

use crate::fonts::CommanderFontEngine;
use crate::fs_model::{FileOpProgress, PanelState, RegionFormat, Side};
use crate::icons::CommanderIcons;
use crate::settings::CommanderSettings;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self {
            x,
            y,
            w: w.max(0),
            h: h.max(0),
        }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub window: (u8, u8, u8),
    pub window_text: (u8, u8, u8),
    pub base: (u8, u8, u8),
    pub alternate_base: (u8, u8, u8),
    pub button: (u8, u8, u8),
    pub button_hover: (u8, u8, u8),
    pub header_active: (u8, u8, u8),
    pub header_active_text: (u8, u8, u8),
    pub header_inactive: (u8, u8, u8),
    pub header_inactive_text: (u8, u8, u8),
    pub cursor_bg: (u8, u8, u8),
    pub cursor_border: (u8, u8, u8),
    pub sorted_section: (u8, u8, u8),
    pub column_header: (u8, u8, u8),
    pub grid: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub hidden: (u8, u8, u8),
    pub marked: (u8, u8, u8),
    pub mid: (u8, u8, u8),
    pub light_bdr: (u8, u8, u8),
    pub dark_bdr: (u8, u8, u8),
    pub highlight: (u8, u8, u8),
    pub highlighted_text: (u8, u8, u8),
    pub input_bg: (u8, u8, u8),
    pub sb_track: (u8, u8, u8),
    pub sb_thumb: (u8, u8, u8),
}

impl Palette {
    pub fn for_mode(light: bool) -> Self {
        if light {
            Self {
                window: (0xf0, 0xf0, 0xf0),
                window_text: (0x00, 0x00, 0x00),
                base: (0xff, 0xff, 0xff),
                alternate_base: (0xeb, 0xeb, 0xeb),
                button: (0xf0, 0xf0, 0xf0),
                button_hover: (0xdf, 0xe8, 0xf2),
                header_active: (0x99, 0xbf, 0xe6),
                header_active_text: (0x00, 0x00, 0x00),
                header_inactive: (0xcd, 0xd9, 0xe6),
                header_inactive_text: (0x00, 0x00, 0x00),
                cursor_bg: (0xcc, 0xe8, 0xff),
                cursor_border: (0x7e, 0xb4, 0xea),
                sorted_section: (0xcc, 0xe4, 0xf7),
                column_header: (0xff, 0xff, 0xff),
                grid: (0xd8, 0xd8, 0xd8),
                text: (0x00, 0x00, 0x00),
                hidden: (0x73, 0x73, 0x73),
                marked: (0xe0, 0x00, 0x00),
                mid: (0xa0, 0xa0, 0xa0),
                light_bdr: (0xff, 0xff, 0xff),
                dark_bdr: (0xb8, 0xb8, 0xb8),
                highlight: (0x00, 0x63, 0xb1),
                highlighted_text: (0xff, 0xff, 0xff),
                input_bg: (0xff, 0xff, 0xff),
                sb_track: (0xe6, 0xe6, 0xe6),
                sb_thumb: (0xbc, 0xbc, 0xbc),
            }
        } else {
            Self {
                window: (0x20, 0x20, 0x20),
                window_text: (0xff, 0xff, 0xff),
                base: (0x19, 0x19, 0x19),
                alternate_base: (0x26, 0x26, 0x26),
                button: (0x2b, 0x2b, 0x2b),
                button_hover: (0x38, 0x38, 0x38),
                header_active: (0x2e, 0x5c, 0x8a),
                header_active_text: (0xff, 0xff, 0xff),
                header_inactive: (0x38, 0x38, 0x38),
                header_inactive_text: (0xe0, 0xe0, 0xe0),
                cursor_bg: (0x33, 0x50, 0x6e),
                cursor_border: (0x5e, 0xa0, 0xe0),
                sorted_section: (0x2d, 0x3a, 0x48),
                column_header: (0x19, 0x19, 0x19),
                grid: (0x3c, 0x3c, 0x3c),
                text: (0xff, 0xff, 0xff),
                hidden: (0x8f, 0x8f, 0x8f),
                marked: (0xff, 0x6b, 0x6b),
                mid: (0x53, 0x53, 0x53),
                light_bdr: (0x44, 0x44, 0x44),
                dark_bdr: (0x36, 0x36, 0x36),
                highlight: (0x00, 0x63, 0xb1),
                highlighted_text: (0xff, 0xff, 0xff),
                input_bg: (0x19, 0x19, 0x19),
                sb_track: (0x24, 0x24, 0x24),
                sb_thumb: (0x4e, 0x4e, 0x4e),
            }
        }
    }
}

pub const MENUBAR_NAMES: &[&str] = &[
    "Files",
    "Mark",
    "Commands",
    "Net",
    "Show",
    "Configuration",
    "Start",
    "Help",
];

#[derive(Debug, Clone, Copy)]
pub struct ToolbarSpec {
    pub id: &'static str,
    pub icon: &'static str,
    pub tooltip: &'static str,
    pub sep_before: bool,
}

pub const TOOLBAR_ITEMS: &[ToolbarSpec] = &[
    ToolbarSpec { id: "reload", icon: "view-refresh", tooltip: "Reread source (Ctrl+R)", sep_before: false },
    ToolbarSpec { id: "hidden", icon: "view-hidden", tooltip: "Show/hide hidden files (Ctrl+H)", sep_before: true },
    ToolbarSpec { id: "reverse_sort", icon: "view-sort", tooltip: "Reverse sort order", sep_before: false },
    ToolbarSpec { id: "filter", icon: "view-filter", tooltip: "Filter: show only matching files (Ctrl+S)", sep_before: false },
    ToolbarSpec { id: "invert", icon: "edit-select-invert", tooltip: "Invert selection (Num *)", sep_before: true },
    ToolbarSpec { id: "back", icon: "go-previous", tooltip: "Back (Alt+Left)", sep_before: true },
    ToolbarSpec { id: "forward", icon: "go-next", tooltip: "Forward (Alt+Right)", sep_before: false },
    ToolbarSpec { id: "new_tab", icon: "tab-new", tooltip: "New folder tab (Ctrl+T)", sep_before: false },
    ToolbarSpec { id: "pack", icon: "archive-insert", tooltip: "Pack files (Alt+F5)", sep_before: true },
    ToolbarSpec { id: "unpack", icon: "archive-extract", tooltip: "Unpack files (Alt+F9)", sep_before: false },
    ToolbarSpec { id: "net_connect", icon: "network-connect", tooltip: "Connect to server", sep_before: true },
    ToolbarSpec { id: "find", icon: "edit-find", tooltip: "Search (Alt+F7)", sep_before: true },
    ToolbarSpec { id: "multi_rename", icon: "edit-rename", tooltip: "Multi-rename tool (Ctrl+M)", sep_before: false },
    ToolbarSpec { id: "compare_dirs", icon: "kr_comparedirs", tooltip: "Compare directories (Shift+F2)", sep_before: false },
    ToolbarSpec { id: "swap", icon: "document-swap", tooltip: "Swap panels (Ctrl+U)", sep_before: false },
    ToolbarSpec { id: "terminal", icon: "utilities-terminal", tooltip: "Terminal (F9)", sep_before: true },
    ToolbarSpec { id: "editor", icon: "accessories-text-editor", tooltip: "Editor", sep_before: false },
];

pub const FKEY_LABELS: &[(&str, &str)] = &[
    ("view", "F3 View"),
    ("edit", "F4 Edit"),
    ("copy", "F5 Copy"),
    ("move", "F6 Move"),
    ("mkdir", "F7 NewFolder"),
    ("delete", "F8 Delete"),
    ("quit", "Alt+F4 Exit"),
];

#[derive(Debug, Clone, Default)]
pub struct PaneLayout {
    pub bounds: Rect,
    pub drive_combo: Rect,
    pub free_label: Rect,
    pub btn_root: Rect,
    pub btn_home: Rect,
    pub btn_up: Rect,
    pub tabbar: Rect,
    pub tab_rects: Vec<Rect>,
    pub path_header: Rect,
    pub btn_hist: Rect,
    pub path_label: Rect,
    pub btn_hot: Rect,
    pub btn_crumb: Rect,
    pub list_frame: Rect,
    pub col_header: Rect,
    pub col_rects: [Rect; 4],
    pub list_viewport: Rect,
    pub scrollbar: Rect,
    pub scrollbar_thumb: Rect,
    pub vscroll: Option<VScrollbar>,
    pub row_h: i32,
    pub visible_rows: usize,
    pub status_bar: Rect,
}

#[derive(Debug, Clone, Default)]
pub struct ComputedLayout {
    pub width: i32,
    pub scale: f32,
    pub menubar: Rect,
    pub menubar_items: Vec<Rect>,
    pub toolbar: Rect,
    pub toolbar_btns: Vec<Rect>,
    pub toolbar_seps: Vec<i32>,
    pub splitter: Rect,
    pub left: PaneLayout,
    pub right: PaneLayout,
    pub cmd_row: Rect,
    pub cmd_label: Rect,
    pub cmd_input: Rect,
    pub cmd_drop_btn: Rect,
    pub fkey_div_y: i32,
    pub fkey_bar: Rect,
    pub fkey_btns: Vec<Rect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    None,
    MenuBarItem(usize),
    ToolbarBtn(usize),
    Splitter,
    DriveCombo(Side),
    DriveBtnRoot(Side),
    DriveBtnHome(Side),
    DriveBtnUp(Side),
    Tab(Side, usize),
    TabBarEmpty(Side),
    HistoryBtn(Side),
    PathLabel(Side),
    HotlistBtn(Side),
    CrumbBtn(Side),
    ColDivider(Side, usize), // divider after col 0, 1, or 2
    ColHeader(Side, usize),
    ListRow(Side, usize),
    ListEmpty(Side),
    ScrollbarTrack(Side),
    ScrollbarThumb(Side),
    CmdInput,
    CmdDropBtn,
    FKeyBtn(usize),
}

#[derive(Default)]
pub struct CmdLineState {
    pub text: String,
    pub cursor: usize,
    pub focused: bool,
}

pub struct RenderState<'a> {
    pub left: &'a PanelState,
    pub right: &'a PanelState,
    pub settings: &'a CommanderSettings,
    pub cmd: &'a CmdLineState,
    pub light: bool,
    pub region: &'a RegionFormat,
    pub hover: HitTarget,
    pub active_menu: Option<usize>,
    pub active_op: Option<&'a FileOpProgress>,
}

fn sc(v: f32, scale: f32) -> i32 {
    (v * scale).round() as i32
}

pub fn default_col_widths_phys(
    text: &mut CommanderFontEngine,
    logical_px: f32,
    scale: f32,
    panel_role: FontRole,
) -> [i32; 3] {
    let space2 = text.measure_width("  ", logical_px, scale, panel_role);
    let pad = space2 + sc(16.0, scale);
    let ext_w = text
        .measure_width("<DIR>", logical_px, scale, panel_role)
        .max(text.measure_width(i18n::tr("Ext"), logical_px, scale, panel_role))
        + 2 * pad;
    let size_w = text.measure_width("4 294 967 296", logical_px, scale, panel_role) + pad;
    let date_w = text.measure_width("06.11.2026 14:00", logical_px, scale, panel_role) + pad;
    [ext_w, size_w, date_w]
}

#[allow(clippy::too_many_arguments)]
pub fn compute_layout(
    width: i32,
    height: i32,
    scale: f32,
    logical_px: f32,
    panel_bold: bool,
    split_ratio: f32,
    left: &PanelState,
    right: &PanelState,
    text: &mut CommanderFontEngine,
) -> ComputedLayout {
    let mut lay = ComputedLayout {
        width,
        scale,
        ..Default::default()
    };
    let panel_role = if panel_bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let (_uasc, _udesc, ui_line_h) = text.line_metrics(logical_px, scale, FontRole::UiRegular);
    let (_pasc, _pdesc, panel_line_h) = text.line_metrics(logical_px, scale, panel_role);
    // Exact 1:1 with RowDelegate.sizeHint(): each file row is one text line tall (27px at 200%)
    let row_h = panel_line_h.max(sc(13.5, scale));

    // 1. Menubar (50px at 200% matching Fusion QMenuBar)
    let mb_h = (ui_line_h + sc(11.5, scale)).max(sc(25.0, scale));
    lay.menubar = Rect::new(0, 0, width, mb_h);
    let pad_x = sc(9.0, scale);
    let mut mx = sc(4.0, scale);
    lay.menubar_items = Vec::with_capacity(MENUBAR_NAMES.len());
    for (i, &name) in MENUBAR_NAMES.iter().enumerate() {
        let tw = text.measure_width(i18n::tr(name), logical_px, scale, FontRole::UiRegular);
        let item_w = tw + pad_x * 2;
        if i == MENUBAR_NAMES.len() - 1 {
            // Right-aligned Help button (exact 1:1 with Qt TopRightCorner widget)
            lay.menubar_items
                .push(Rect::new((width - item_w - sc(4.0, scale)).max(mx), 0, item_w, mb_h));
        } else {
            lay.menubar_items.push(Rect::new(mx, 0, item_w, mb_h));
            mx += item_w;
        }
    }

    // 2. Toolbar (54px at 200%, 32x32 icons matching S(16))
    let tb_y = mb_h + 1;
    let tb_h = sc(27.0, scale);
    lay.toolbar = Rect::new(0, tb_y, width, tb_h);
    let btn_s = sc(23.0, scale);
    let btn_y = tb_y + (tb_h - btn_s) / 2;
    let mut bx = sc(4.0, scale);
    for spec in TOOLBAR_ITEMS {
        if spec.sep_before {
            bx += sc(3.0, scale);
            lay.toolbar_seps.push(bx);
            bx += sc(5.0, scale);
        }
        lay.toolbar_btns.push(Rect::new(bx, btn_y, btn_s, btn_s));
        bx += btn_s + sc(1.0, scale);
    }

    // 3. Bottom bars (F-key bar + divider + command line)
    let fkey_h = (ui_line_h + sc(7.5, scale)).max(sc(21.0, scale));
    let fkey_y = height - fkey_h;
    lay.fkey_bar = Rect::new(0, fkey_y, width, fkey_h);
    lay.fkey_div_y = fkey_y - 2;

    let n_fk = FKEY_LABELS.len();
    let pad_fk = sc(8.0, scale);
    let mut fk_widths: Vec<i32> = FKEY_LABELS
        .iter()
        .map(|(_, lbl)| {
            text.measure_width(i18n::tr(lbl), logical_px, scale, FontRole::UiRegular) + pad_fk
        })
        .collect();
    let min_sum: i32 = fk_widths.iter().sum();
    if width > min_sum && n_fk > 0 {
        let extra = width - min_sum;
        let per = extra / n_fk as i32;
        let mut rem = extra % n_fk as i32;
        for w in &mut fk_widths {
            *w += per + if rem > 0 { rem -= 1; 1 } else { 0 };
        }
    } else if min_sum > 0 && width > 0 {
        let mut used = 0;
        for (i, w) in fk_widths.iter_mut().enumerate() {
            if i + 1 == n_fk {
                *w = (width - used).max(0);
            } else {
                let scaled = ((*w as i64 * width as i64) / min_sum as i64) as i32;
                *w = scaled;
                used += scaled;
            }
        }
    }
    let mut fx = 0;
    for w in fk_widths {
        lay.fkey_btns.push(Rect::new(fx, fkey_y, w, fkey_h));
        fx += w;
    }

    let cmd_h = (ui_line_h + sc(3.5, scale)).max(sc(17.0, scale));
    let cmd_y = lay.fkey_div_y - cmd_h - sc(1.0, scale);
    lay.cmd_row = Rect::new(0, cmd_y, width, cmd_h);
    let active_path = if left.is_active { &left.path } else { &right.path };
    let prompt = format!("{}>", active_path.display());
    let max_lbl_w = sc(440.0, scale).min(width / 3);
    let raw_lbl_w = text.measure_width(&prompt, logical_px, scale, FontRole::UiRegular) + sc(6.0, scale);
    let lbl_w = raw_lbl_w.min(max_lbl_w).max(sc(40.0, scale));
    let pad_l = sc(4.0, scale);
    let pad_r = sc(2.0, scale);
    lay.cmd_label = Rect::new(pad_l, cmd_y, lbl_w, cmd_h);
    let drop_w = sc(16.0, scale);
    let input_x = pad_l + lbl_w + sc(3.0, scale);
    let input_w = (width - input_x - pad_r).max(sc(60.0, scale));
    lay.cmd_input = Rect::new(input_x, cmd_y + 1, input_w, cmd_h - 2);
    lay.cmd_drop_btn = Rect::new(
        lay.cmd_input.x + lay.cmd_input.w - drop_w - 1,
        lay.cmd_input.y + 1,
        drop_w,
        lay.cmd_input.h - 2,
    );

    // 4. Dual Panes + Splitter
    let panes_top = tb_y + tb_h + 1;
    let panes_h = (cmd_y - panes_top).max(sc(80.0, scale));
    let split_w = sc(3.0, scale).max(5);
    let left_w = (((width - split_w) as f32 * split_ratio).round() as i32)
        .clamp(sc(200.0, scale), (width - split_w - sc(200.0, scale)).max(sc(200.0, scale)));
    let right_x = left_w + split_w;
    let right_w = (width - right_x).max(sc(100.0, scale));

    lay.splitter = Rect::new(left_w, panes_top, split_w, panes_h);
    lay.left = compute_pane_layout(
        Rect::new(0, panes_top, left_w, panes_h),
        scale,
        logical_px,
        ui_line_h,
        row_h,
        panel_role,
        left,
        text,
    );
    lay.right = compute_pane_layout(
        Rect::new(right_x, panes_top, right_w, panes_h),
        scale,
        logical_px,
        ui_line_h,
        row_h,
        panel_role,
        right,
        text,
    );
    lay
}

#[allow(clippy::too_many_arguments)]
fn compute_pane_layout(
    bounds: Rect,
    scale: f32,
    logical_px: f32,
    ui_line_h: i32,
    row_h: i32,
    panel_role: FontRole,
    pane: &PanelState,
    text: &mut CommanderFontEngine,
) -> PaneLayout {
    let mut pl = PaneLayout {
        bounds,
        row_h,
        ..Default::default()
    };
    let mut y = bounds.y;

    // Drive row (exact 1:1 with twincmd.py: row_h = fontMetrics().height() + S(2), AdjustToContents combo)
    let drow_h = (ui_line_h + sc(2.0, scale)).max(sc(16.0, scale));
    let dy = y + sc(2.0, scale);
    let drv_txt_w = text.measure_width(&pane.drive_combo_label, logical_px, scale, FontRole::UiRegular);
    let combo_w = (drv_txt_w + sc(44.0, scale))
        .max(sc(96.0, scale))
        .min((bounds.w * 28) / 100);
    let nav_btn_w = sc(26.0, scale);
    let sp = sc(2.0, scale);
    pl.drive_combo = Rect::new(bounds.x + sc(1.0, scale), dy, combo_w, drow_h);
    let btns_total = nav_btn_w * 3 + sp * 2;
    let free_x = pl.drive_combo.x + pl.drive_combo.w + sp;
    let free_w = (bounds.x + bounds.w - btns_total - sp - free_x).max(sc(40.0, scale));
    pl.free_label = Rect::new(free_x, dy, free_w, drow_h);
    let mut nbx = pl.free_label.x + pl.free_label.w + sp;
    pl.btn_root = Rect::new(nbx, dy, nav_btn_w, drow_h);
    nbx += nav_btn_w + sp;
    pl.btn_home = Rect::new(nbx, dy, nav_btn_w, drow_h);
    nbx += nav_btn_w + sp;
    pl.btn_up = Rect::new(nbx, dy, nav_btn_w, drow_h);
    y += drow_h + sc(4.0, scale);

    // Optional folder tab bar (only when > 1 tab, exact 1:1 with twincmd.py!)
    if pane.tabs.len() > 1 {
        let th = ui_line_h + sc(3.0, scale);
        pl.tabbar = Rect::new(bounds.x, y, bounds.w, th);
        let mut tx = bounds.x + sc(2.0, scale);
        let max_tw = sc(140.0, scale);
        let min_tw = sc(56.0, scale);
        for t in &pane.tabs {
            let label = t.title();
            let w = (text.measure_width(&label, logical_px, scale, FontRole::UiRegular)
                + sc(16.0, scale))
            .clamp(min_tw, max_tw);
            pl.tab_rects.push(Rect::new(tx, y + 1, w, th - 1));
            tx += w + sc(2.0, scale);
        }
        y += th;
    }

    // Path header (35px at 200%)
    let ph_h = (ui_line_h + sc(4.0, scale)).max(sc(17.5, scale));
    pl.path_header = Rect::new(bounds.x, y, bounds.w, ph_h);
    let ibw = sc(18.0, scale);
    pl.btn_hist = Rect::new(bounds.x + sc(2.0, scale), y, ibw, ph_h);
    pl.btn_crumb = Rect::new(bounds.x + bounds.w - ibw - sc(2.0, scale), y, ibw, ph_h);
    pl.btn_hot = Rect::new(pl.btn_crumb.x - ibw - sc(1.0, scale), y, ibw, ph_h);
    let pl_x = pl.btn_hist.x + pl.btn_hist.w + sc(3.0, scale);
    pl.path_label = Rect::new(pl_x, y, (pl.btn_hot.x - pl_x - sc(2.0, scale)).max(20), ph_h);
    y += ph_h;

    // Status bar at bottom of pane (34px at 200%)
    let st_h = (ui_line_h + sc(3.5, scale)).max(sc(17.0, scale));
    pl.status_bar = Rect::new(bounds.x, bounds.y + bounds.h - st_h, bounds.w, st_h);

    // List frame
    let lf_h = (pl.status_bar.y - y).max(sc(40.0, scale));
    pl.list_frame = Rect::new(bounds.x, y, bounds.w, lf_h);
    let inner_x = pl.list_frame.x + sc(1.0, scale);
    let inner_y = pl.list_frame.y + sc(1.0, scale);
    let inner_w = (pl.list_frame.w - sc(2.0, scale)).max(20);
    let inner_h = (pl.list_frame.h - sc(2.0, scale)).max(20);

    // Column header (exact 1:1 with ColumnHeader.sizeHint(): fontMetrics().height() + S(2) -> 31px at 200%)
    let ch_h = row_h + sc(2.0, scale);
    pl.col_header = Rect::new(inner_x, inner_y, inner_w, ch_h);

    let list_y = inner_y + ch_h;
    let list_h = (inner_h - ch_h).max(row_h);
    let visible_rows = (list_h / row_h).max(1) as usize;
    pl.visible_rows = visible_rows;

    let need_sb = pane.entries.len() > visible_rows;
    let sb_w = if need_sb { sc(13.0, scale) } else { 0 };
    let vp_w = (inner_w - sb_w).max(40);
    pl.list_viewport = Rect::new(inner_x, list_y, vp_w, list_h);

    if need_sb {
        let min_thumb = VScrollbar::min_thumb_px(sb_w, list_h);
        let min_hit = sc(16.0, scale).max(16);
        pl.vscroll = VScrollbar::from_counts(
            inner_x + vp_w,
            list_y,
            sb_w,
            list_h,
            visible_rows as i32,
            pane.entries.len() as i32,
            pane.scroll_row as i32,
            min_thumb,
            min_hit,
        );
        if let Some(sb) = pl.vscroll {
            pl.scrollbar = Rect::new(sb.track_x, sb.track_y, sb.track_w, sb.track_h);
            pl.scrollbar_thumb = Rect::new(
                sb.track_x + 1,
                sb.thumb_y,
                (sb.track_w - 2).max(1),
                sb.thumb_h,
            );
        }
    }

    // Column widths (Name takes remaining space, clamped safely so columns never overflow vp_w)
    let avail = vp_w.max(0);
    let min_w = sc(36.0, scale).min(avail / 5).max(1);
    let mut others = match pane.col_widths {
        Some([e, s, d]) => [sc(e as f32, scale), sc(s as f32, scale), sc(d as f32, scale)],
        None => default_col_widths_phys(text, logical_px, scale, panel_role),
    };
    let mut name_w = avail - (others[0] + others[1] + others[2]);
    if name_w < min_w * 2 {
        let need = min_w * 2 - name_w;
        let slack: i32 = others.iter().map(|&o| (o - min_w).max(0)).sum();
        if slack > 0 {
            for o in &mut others {
                let s = (*o - min_w).max(0);
                let cut = ((need as i64 * s as i64) / slack as i64) as i32;
                *o = (*o - cut.min(s)).max(min_w);
            }
        }
        // If still over budget on very narrow panes, shrink remaining columns proportionally.
        let mut other_sum = others[0] + others[1] + others[2];
        let max_other = (avail - min_w * 2).max(0);
        if other_sum > max_other && other_sum > 0 {
            for o in &mut others {
                *o = ((*o as i64 * max_other as i64) / other_sum as i64) as i32;
            }
            other_sum = others[0] + others[1] + others[2];
        }
        name_w = (avail - other_sum).max(0);
    }
    let widths = [name_w, others[0], others[1], others[2]];
    let mut cx = inner_x;
    for i in 0..4 {
        pl.col_rects[i] = Rect::new(cx, inner_y, widths[i], ch_h);
        cx += widths[i];
    }

    pl
}

pub fn hit_test(lay: &ComputedLayout, left: &PanelState, right: &PanelState, px: i32, py: i32) -> HitTarget {
    if lay.menubar.contains(px, py) {
        for (i, r) in lay.menubar_items.iter().enumerate() {
            if r.contains(px, py) {
                return HitTarget::MenuBarItem(i);
            }
        }
        return HitTarget::None;
    }
    if lay.toolbar.contains(px, py) {
        for (i, r) in lay.toolbar_btns.iter().enumerate() {
            if r.contains(px, py) {
                return HitTarget::ToolbarBtn(i);
            }
        }
        return HitTarget::None;
    }
    if lay.fkey_bar.contains(px, py) {
        for (i, r) in lay.fkey_btns.iter().enumerate() {
            if r.contains(px, py) {
                return HitTarget::FKeyBtn(i);
            }
        }
        return HitTarget::None;
    }
    if lay.cmd_drop_btn.contains(px, py) {
        return HitTarget::CmdDropBtn;
    }
    if lay.cmd_input.contains(px, py) {
        return HitTarget::CmdInput;
    }
    if lay.splitter.contains(px, py) {
        return HitTarget::Splitter;
    }
    if lay.left.bounds.contains(px, py) {
        return hit_test_pane(&lay.left, left, Side::Left, px, py, lay.scale);
    }
    if lay.right.bounds.contains(px, py) {
        return hit_test_pane(&lay.right, right, Side::Right, px, py, lay.scale);
    }
    HitTarget::None
}

fn hit_test_pane(
    pl: &PaneLayout,
    pane: &PanelState,
    side: Side,
    px: i32,
    py: i32,
    scale: f32,
) -> HitTarget {
    if pl.drive_combo.contains(px, py) {
        return HitTarget::DriveCombo(side);
    }
    if pl.btn_root.contains(px, py) {
        return HitTarget::DriveBtnRoot(side);
    }
    if pl.btn_home.contains(px, py) {
        return HitTarget::DriveBtnHome(side);
    }
    if pl.btn_up.contains(px, py) {
        return HitTarget::DriveBtnUp(side);
    }
    if pl.tabbar.w > 0 && pl.tabbar.contains(px, py) {
        for (i, r) in pl.tab_rects.iter().enumerate() {
            if r.contains(px, py) {
                return HitTarget::Tab(side, i);
            }
        }
        return HitTarget::TabBarEmpty(side);
    }
    if pl.btn_hist.contains(px, py) {
        return HitTarget::HistoryBtn(side);
    }
    if pl.btn_hot.contains(px, py) {
        return HitTarget::HotlistBtn(side);
    }
    if pl.btn_crumb.contains(px, py) {
        return HitTarget::CrumbBtn(side);
    }
    if pl.path_label.contains(px, py) {
        return HitTarget::PathLabel(side);
    }
    if pl.col_header.contains(px, py) {
        let grab = sc(4.0, scale).max(4);
        for (i, r) in pl.col_rects.iter().enumerate().take(3) {
            let div_x = r.x + r.w;
            if (px - div_x).abs() <= grab {
                return HitTarget::ColDivider(side, i);
            }
        }
        for (i, r) in pl.col_rects.iter().enumerate() {
            if r.contains(px, py) {
                return HitTarget::ColHeader(side, i);
            }
        }
    }
    if let Some(sb) = pl.vscroll {
        if sb.hit_track(px, py) {
            if sb.hit_thumb(px, py) {
                return HitTarget::ScrollbarThumb(side);
            }
            return HitTarget::ScrollbarTrack(side);
        }
    }
    if pl.list_viewport.contains(px, py) {
        let rel_y = py - pl.list_viewport.y;
        let row = pane.scroll_row + (rel_y / pl.row_h.max(1)) as usize;
        if row < pane.entries.len() {
            return HitTarget::ListRow(side, row);
        }
        return HitTarget::ListEmpty(side);
    }
    HitTarget::None
}

// ---------------------------------------------------------------------------
// Drawing helpers
// ---------------------------------------------------------------------------

type TextStyle = (f32, f32, FontRole, (u8, u8, u8));

fn draw_text_clipped(
    surf: &mut ShmSurface,
    text: &mut CommanderFontEngine,
    s: &str,
    x: i32,
    y_box: (i32, i32),
    max_w: i32,
    style: TextStyle,
) {
    let (box_top, box_h) = y_box;
    let (logical_px, scale, role, color) = style;
    if s.is_empty() || max_w <= 2 {
        return;
    }
    let clipped = text.elide_right(s, max_w, logical_px, scale, role);
    let baseline = text.optical_baseline_y(box_top, box_h, logical_px, scale, role);
    let w = surf.width();
    let h = surf.height();
    text.draw_line_bgra(
        surf.pixels_mut(),
        w,
        h,
        x,
        baseline,
        (x + max_w).max(x),
        &clipped,
        logical_px,
        scale,
        role,
        color,
    );
}

fn draw_text_right(
    surf: &mut ShmSurface,
    text: &mut CommanderFontEngine,
    s: &str,
    right_x: i32,
    y_box: (i32, i32),
    max_w: i32,
    style: TextStyle,
) {
    let (logical_px, scale, role, _) = style;
    if s.is_empty() || max_w <= 2 {
        return;
    }
    let tw = text.measure_width(s, logical_px, scale, role);
    let x = (right_x - tw).max(right_x - max_w);
    draw_text_clipped(surf, text, s, x, y_box, max_w, style);
}

fn draw_text_centered(
    surf: &mut ShmSurface,
    text: &mut CommanderFontEngine,
    s: &str,
    rect: Rect,
    style: TextStyle,
) {
    let (logical_px, scale, role, _) = style;
    let tw = text.measure_width(s, logical_px, scale, role);
    let x = rect.x + (rect.w - tw) / 2;
    draw_text_clipped(
        surf,
        text,
        s,
        x.max(rect.x + 2),
        (rect.y, rect.h),
        rect.w - 4,
        style,
    );
}

fn elide_middle(text: &mut CommanderFontEngine, s: &str, max_w: i32, logical_px: f32, scale: f32) -> String {
    if text.measure_width(s, logical_px, scale, FontRole::UiRegular) <= max_w {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 5 {
        return text.elide_right(s, max_w, logical_px, scale, FontRole::UiRegular);
    }
    let mut keep = chars.len() / 2;
    while keep > 2 {
        let left: String = chars[..keep].iter().collect();
        let right: String = chars[chars.len() - keep..].iter().collect();
        let cand = format!("{left}…{right}");
        if text.measure_width(&cand, logical_px, scale, FontRole::UiRegular) <= max_w {
            return cand;
        }
        keep -= 1;
    }
    text.elide_right(s, max_w, logical_px, scale, FontRole::UiRegular)
}

fn elide_left(text: &mut CommanderFontEngine, s: &str, max_w: i32, logical_px: f32, scale: f32) -> String {
    if text.measure_width(s, logical_px, scale, FontRole::UiRegular) <= max_w {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    for start in 1..chars.len() {
        let cand = format!("…{}", chars[start..].iter().collect::<String>());
        if text.measure_width(&cand, logical_px, scale, FontRole::UiRegular) <= max_w {
            return cand;
        }
    }
    "…".to_string()
}

fn draw_dotted_rect(surf: &mut ShmSurface, r: Rect, color: (u8, u8, u8)) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let stride = bw as usize;
    let mut put = |px: i32, py: i32| {
        if px >= 0 && py >= 0 && px < bw && py < bh {
            let off = (py as usize * stride + px as usize) * 4;
            buf[off] = color.2;
            buf[off + 1] = color.1;
            buf[off + 2] = color.0;
            buf[off + 3] = 255;
        }
    };
    let x1 = r.x + r.w - 1;
    let y1 = r.y + r.h - 1;
    for x in (r.x..=x1).step_by(2) {
        put(x, r.y);
        put(x, y1);
    }
    for y in (r.y..=y1).step_by(2) {
        put(r.x, y);
        put(x1, y);
    }
}

/// Blend cursor row background: Multiply in Light mode, Screen in Dark mode (exact 1:1 with PanelView.drawRow!).
fn blend_cursor_row(surf: &mut ShmSurface, r: Rect, tint: (u8, u8, u8), light: bool) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = r.x.max(0).min(bw);
    let y0 = r.y.max(0).min(bh);
    let x1 = (r.x + r.w).max(0).min(bw);
    let y1 = (r.y + r.h).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = bw as usize;
    let buf = surf.pixels_mut();
    let (tr, tg, tb) = (tint.0 as u32, tint.1 as u32, tint.2 as u32);
    for py in y0..y1 {
        let row = py as usize * stride;
        for px in x0..x1 {
            let off = (row + px as usize) * 4;
            let db = buf[off] as u32;
            let dg = buf[off + 1] as u32;
            let dr = buf[off + 2] as u32;
            if light {
                buf[off] = ((db * tb + 127) / 255) as u8;
                buf[off + 1] = ((dg * tg + 127) / 255) as u8;
                buf[off + 2] = ((dr * tr + 127) / 255) as u8;
            } else {
                buf[off] = (255 - ((255 - db) * (255 - tb) + 127) / 255) as u8;
                buf[off + 1] = (255 - ((255 - dg) * (255 - tg) + 127) / 255) as u8;
                buf[off + 2] = (255 - ((255 - dr) * (255 - tr) + 127) / 255) as u8;
            }
        }
    }
}

fn draw_sunken_box(surf: &mut ShmSurface, r: Rect, bg: (u8, u8, u8), pal: &Palette) {
    surf.fill_rect(r.x, r.y, r.w, r.h, bg);
    // Top & left dark edge, bottom & right subtle light edge
    surf.fill_rect(r.x, r.y, r.w, 1, pal.dark_bdr);
    surf.fill_rect(r.x, r.y, 1, r.h, pal.dark_bdr);
    surf.fill_rect(r.x, r.y + r.h - 1, r.w, 1, pal.light_bdr);
    surf.fill_rect(r.x + r.w - 1, r.y, 1, r.h, pal.light_bdr);
}

fn draw_down_triangle(surf: &mut ShmSurface, cx: i32, cy: i32, half_w: i32, color: (u8, u8, u8)) {
    let hw = half_w.max(2);
    let top = cy - hw / 2;
    for row in 0..=hw {
        let span = (hw - row) * 2 + 1;
        surf.fill_rect(cx - (hw - row), top + row, span, 1, color);
    }
}

pub fn render(
    surf: &mut ShmSurface,
    lay: &ComputedLayout,
    state: &RenderState<'_>,
    text: &mut CommanderFontEngine,
    icons: &mut CommanderIcons,
) {
    let pal = Palette::for_mode(state.light);
    let scale = lay.scale;
    let lpx = state.settings.logical_font_px();

    surf.clear(pal.window);

    // 1. Menubar
    surf.fill_rect(lay.menubar.x, lay.menubar.y, lay.menubar.w, lay.menubar.h, pal.window);
    for (i, (&name, &r)) in MENUBAR_NAMES.iter().zip(lay.menubar_items.iter()).enumerate() {
        let active = state.active_menu == Some(i);
        let hovered = state.hover == HitTarget::MenuBarItem(i);
        if active {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.highlight);
        } else if hovered {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.button_hover);
        }
        let fg = if active { pal.highlighted_text } else { pal.window_text };
        draw_text_centered(surf, text, i18n::tr(name), r, (lpx, scale, FontRole::UiRegular, fg));
    }
    surf.fill_rect(0, lay.menubar.h, lay.width, 1, pal.dark_bdr);

    // 2. Icon Toolbar (with subtle Fusion vertical shading in Light/Dark mode)
    let tb = lay.toolbar;
    for dy in 0..tb.h {
        let t = if tb.h > 1 { dy as f32 / (tb.h - 1) as f32 } else { 0.0 };
        let c = if state.light {
            let v = (249.0 - t * 9.0).round() as u8;
            (v, v, v)
        } else {
            let v = (36.0 - t * 4.0).round() as u8;
            (v, v, v)
        };
        surf.fill_rect(tb.x, tb.y + dy, tb.w, 1, c);
    }
    let ic_sz = sc(16.0, scale).max(16) as u32;
    for &sx in &lay.toolbar_seps {
        let pad = sc(5.0, scale);
        surf.fill_rect(sx, lay.toolbar.y + pad, 1, lay.toolbar.h - pad * 2, pal.mid);
    }
    for (i, (spec, &r)) in TOOLBAR_ITEMS.iter().zip(lay.toolbar_btns.iter()).enumerate() {
        let hovered = state.hover == HitTarget::ToolbarBtn(i);
        let toggled = (spec.id == "hidden" && state.settings.show_hidden)
            || (spec.id == "filter"
                && ((state.left.is_active && !state.left.filter.is_empty())
                    || (state.right.is_active && !state.right.filter.is_empty())));
        if hovered || toggled {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.button_hover);
            surf.stroke_rect(r.x, r.y, r.w, r.h, 1, pal.mid);
        }
        let prefer_color = matches!(spec.id, "terminal" | "editor");
        let loaded = icons
            .load_themed(spec.icon, ic_sz, state.light, prefer_color)
            .or_else(|| {
                if spec.id == "compare_dirs" {
                    icons.load_themed("view-split-left-right", ic_sz, state.light, false)
                } else {
                    None
                }
            });
        if let Some(ic) = loaded {
            let ix = r.x + (r.w - ic.w as i32) / 2;
            let iy = r.y + (r.h - ic.h as i32) / 2;
            surf.blit_icon(ix, iy, &ic);
        } else {
            // Crisp minimal fallback label if theme icon missing
            let mut buf = [0u8; 4];
            let ch = i18n::tr(spec.tooltip)
                .chars()
                .next()
                .map(|c| c.encode_utf8(&mut buf) as &str)
                .unwrap_or("?");
            draw_text_centered(surf, text, ch, r, (lpx * 0.85, scale, FontRole::UiBold, pal.window_text));
        }
    }
    surf.fill_rect(0, lay.toolbar.y + lay.toolbar.h, lay.width, 1, pal.dark_bdr);

    // 3. Left & Right Panes
    render_pane(surf, &lay.left, state.left, state, &pal, text, icons, lpx, scale);
    render_pane(surf, &lay.right, state.right, state, &pal, text, icons, lpx, scale);

    // 4. Splitter handle with subtle center grip dots
    let sp = lay.splitter;
    surf.fill_rect(
        sp.x,
        sp.y,
        sp.w,
        sp.h,
        if state.hover == HitTarget::Splitter {
            pal.button_hover
        } else {
            pal.window
        },
    );
    let gx = sp.x + sp.w / 2;
    let gmid = sp.y + sp.h / 2;
    for d in -4..=4 {
        surf.fill_rect(gx, gmid + d * 4, 2, 2, pal.mid);
    }

    // 5. Command line row
    let active_pane = if state.left.is_active { state.left } else { state.right };
    let prompt_raw = format!("{}>", active_pane.path.display());
    let prompt = elide_left(text, &prompt_raw, lay.cmd_label.w - 4, lpx, scale);
    draw_text_right(
        surf,
        text,
        &prompt,
        lay.cmd_label.x + lay.cmd_label.w - 2,
        (lay.cmd_label.y, lay.cmd_label.h),
        lay.cmd_label.w,
        (lpx, scale, FontRole::UiRegular, pal.window_text),
    );
    draw_sunken_box(surf, lay.cmd_input, pal.input_bg, &pal);
    if state.cmd.focused {
        surf.stroke_rect(
            lay.cmd_input.x,
            lay.cmd_input.y,
            lay.cmd_input.w,
            lay.cmd_input.h,
            1,
            pal.cursor_border,
        );
    }
    let cmd_text_max = lay.cmd_drop_btn.x - lay.cmd_input.x - sc(8.0, scale);
    if !state.cmd.text.is_empty() {
        draw_text_clipped(
            surf,
            text,
            &state.cmd.text,
            lay.cmd_input.x + sc(4.0, scale),
            (lay.cmd_input.y, lay.cmd_input.h),
            cmd_text_max,
            (lpx, scale, FontRole::UiRegular, pal.text),
        );
    }
    if state.cmd.focused {
        let prefix: String = state.cmd.text.chars().take(state.cmd.cursor).collect();
        let cx = lay.cmd_input.x
            + sc(4.0, scale)
            + text.measure_width(&prefix, lpx, scale, FontRole::UiRegular);
        let cx = cx.min(lay.cmd_drop_btn.x - 3);
        surf.fill_rect(cx, lay.cmd_input.y + 4, sc(1.0, scale).max(1), lay.cmd_input.h - 8, pal.text);
    }
    // Combo dropdown button on right edge of cmd input
    let db = lay.cmd_drop_btn;
    surf.fill_rect(
        db.x,
        db.y,
        db.w,
        db.h,
        if state.hover == HitTarget::CmdDropBtn {
            pal.button_hover
        } else {
            pal.button
        },
    );
    surf.fill_rect(db.x, db.y, 1, db.h, pal.grid);
    draw_down_triangle(surf, db.x + db.w / 2, db.y + db.h / 2, sc(2.5, scale), pal.window_text);

    // 6. Horizontal sunken divider above F-key bar
    surf.fill_rect(0, lay.fkey_div_y, lay.width, 1, pal.mid);
    surf.fill_rect(0, lay.fkey_div_y + 1, lay.width, 1, pal.light_bdr);

    // 7. Bottom Function Key Bar (F3..F8, Alt+F4 Exit)
    surf.fill_rect(lay.fkey_bar.x, lay.fkey_bar.y, lay.fkey_bar.w, lay.fkey_bar.h, pal.window);
    for (i, (&(_, label), &r)) in FKEY_LABELS.iter().zip(lay.fkey_btns.iter()).enumerate() {
        if state.hover == HitTarget::FKeyBtn(i) {
            surf.fill_rect(r.x + 1, r.y + 1, r.w - 2, r.h - 2, pal.button_hover);
        }
        if i > 0 {
            surf.fill_rect(r.x, r.y + 3, 1, r.h - 6, pal.mid);
            surf.fill_rect(r.x + 1, r.y + 3, 1, r.h - 6, pal.light_bdr);
        }
        draw_text_centered(surf, text, i18n::tr(label), r, (lpx, scale, FontRole::UiRegular, pal.window_text));
    }

    // 8. Optional inline progress banner if a background file operation is running
    if let Some(op) = state.active_op {
        render_progress_banner(surf, lay, op, &pal, text, lpx, scale);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_pane(
    surf: &mut ShmSurface,
    pl: &PaneLayout,
    pane: &PanelState,
    state: &RenderState<'_>,
    pal: &Palette,
    text: &mut CommanderFontEngine,
    icons: &mut CommanderIcons,
    lpx: f32,
    scale: f32,
) {
    let side = pane.side;
    let folder_set = state.settings.effective_folder_set();
    let panel_role = if state.settings.panel_bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };

    // A. Drive row
    let dc = pl.drive_combo;
    let dc_bg = if state.hover == HitTarget::DriveCombo(side) {
        pal.button_hover
    } else if state.light {
        (0xe8, 0xe8, 0xe8)
    } else {
        pal.button
    };
    surf.fill_rect(dc.x, dc.y, dc.w, dc.h, dc_bg);
    surf.stroke_rect(dc.x, dc.y, dc.w, dc.h, 1, pal.mid);
    let drv_ic_sz = sc(12.0, scale).max(12) as u32;
    let mut drv_tx = dc.x + sc(4.0, scale);
    let drv_ic = icons
        .load_themed(&pane.drive_combo_icon, drv_ic_sz, state.light, true)
        .or_else(|| icons.load_themed("drive-harddisk", drv_ic_sz, state.light, true));
    if let Some(ic) = drv_ic {
        surf.blit_icon(drv_tx, dc.y + (dc.h - ic.h as i32) / 2, &ic);
        drv_tx += ic.w as i32 + sc(4.0, scale);
    }
    let drv_label = if pane.drive_combo_label.is_empty() {
        "/"
    } else {
        &pane.drive_combo_label
    };
    draw_text_clipped(
        surf,
        text,
        drv_label,
        drv_tx,
        (dc.y, dc.h),
        dc.w - (drv_tx - dc.x) - sc(16.0, scale),
        (lpx, scale, FontRole::UiRegular, pal.window_text),
    );
    draw_down_triangle(
        surf,
        dc.x + dc.w - sc(8.0, scale),
        dc.y + dc.h / 2,
        sc(2.5, scale),
        pal.window_text,
    );

    // Free space sunken label (FitLabel picks longest wording that fits, S(4) inner margin)
    let fl = pl.free_label;
    draw_sunken_box(surf, fl, pal.window, pal);
    let free_cands = pane.free_texts(state.region);
    let free_pad = sc(4.0, scale);
    let free_room = fl.w - free_pad * 2 - 2;
    let chosen_free = free_cands
        .iter()
        .find(|t| text.measure_width(t, lpx, scale, FontRole::UiRegular) <= free_room)
        .unwrap_or(&free_cands[2]);
    draw_text_clipped(
        surf,
        text,
        chosen_free,
        fl.x + free_pad,
        (fl.y, fl.h),
        free_room,
        (lpx, scale, FontRole::UiRegular, pal.window_text),
    );

    // Quick drive nav buttons: /  ~  ..
    for (r, lbl, tgt) in [
        (pl.btn_root, "/", HitTarget::DriveBtnRoot(side)),
        (pl.btn_home, "~", HitTarget::DriveBtnHome(side)),
        (pl.btn_up, "..", HitTarget::DriveBtnUp(side)),
    ] {
        if state.hover == tgt {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.button_hover);
            surf.stroke_rect(r.x, r.y, r.w, r.h, 1, pal.mid);
        }
        draw_text_centered(surf, text, lbl, r, (lpx, scale, FontRole::UiRegular, pal.window_text));
    }

    // B. Optional folder tab bar
    if pl.tabbar.w > 0 {
        surf.fill_rect(pl.tabbar.x, pl.tabbar.y, pl.tabbar.w, pl.tabbar.h, pal.window);
        for (i, (tab, &r)) in pane.tabs.iter().zip(pl.tab_rects.iter()).enumerate() {
            let is_cur = i == pane.cur_tab;
            let bg = if is_cur {
                if pane.is_active {
                    pal.header_active
                } else {
                    pal.header_inactive
                }
            } else if state.hover == HitTarget::Tab(side, i) {
                pal.button_hover
            } else {
                pal.button
            };
            let fg = if is_cur {
                if pane.is_active {
                    pal.header_active_text
                } else {
                    pal.header_inactive_text
                }
            } else {
                pal.window_text
            };
            surf.fill_rect(r.x, r.y, r.w, r.h, bg);
            surf.stroke_rect(r.x, r.y, r.w, r.h, 1, pal.mid);
            let title = tab.title();
            draw_text_centered(surf, text, &title, r, (lpx * 0.92, scale, FontRole::UiRegular, fg));
        }
    }

    // C. Path header
    let ph_bg = if pane.is_active {
        pal.header_active
    } else {
        pal.header_inactive
    };
    let ph_fg = if pane.is_active {
        pal.header_active_text
    } else {
        pal.header_inactive_text
    };
    surf.fill_rect(pl.path_header.x, pl.path_header.y, pl.path_header.w, pl.path_header.h, ph_bg);

    // History button ▼
    if state.hover == HitTarget::HistoryBtn(side) {
        surf.blend_rect(pl.btn_hist.x, pl.btn_hist.y + 2, pl.btn_hist.w, pl.btn_hist.h - 4, (255, 255, 255), 35);
    }
    draw_down_triangle(
        surf,
        pl.btn_hist.x + pl.btn_hist.w / 2,
        pl.btn_hist.y + pl.btn_hist.h / 2,
        sc(2.5, scale),
        ph_fg,
    );

    // Path text OR inline path editor
    if let Some((ref ed_text, cursor, sel_all)) = pane.path_editing {
        let er = Rect::new(pl.path_label.x, pl.path_label.y + 2, pl.path_label.w, pl.path_label.h - 4);
        surf.fill_rect(er.x, er.y, er.w, er.h, pal.input_bg);
        surf.stroke_rect(er.x, er.y, er.w, er.h, 1, pal.cursor_border);
        if sel_all && !ed_text.is_empty() {
            let tw = text
                .measure_width(ed_text, lpx, scale, FontRole::UiRegular)
                .min(er.w - 8);
            surf.fill_rect(er.x + 4, er.y + 3, tw, er.h - 6, pal.highlight);
        }
        draw_text_clipped(
            surf,
            text,
            ed_text,
            er.x + 4,
            (er.y, er.h),
            er.w - 8,
            (lpx, scale, FontRole::UiRegular, if sel_all { pal.highlighted_text } else { pal.text }),
        );
        if !sel_all {
            let pref: String = ed_text.chars().take(cursor).collect();
            let cx = er.x + 4 + text.measure_width(&pref, lpx, scale, FontRole::UiRegular);
            surf.fill_rect(cx.min(er.x + er.w - 3), er.y + 4, sc(1.0, scale).max(1), er.h - 8, pal.text);
        }
    } else {
        let ptxt = elide_middle(text, &pane.path_header_text(), pl.path_label.w - 4, lpx, scale);
        draw_text_clipped(
            surf,
            text,
            &ptxt,
            pl.path_label.x + 2,
            (pl.path_label.y, pl.path_label.h),
            pl.path_label.w - 4,
            (lpx, scale, FontRole::UiRegular, ph_fg),
        );
    }

    // Hotlist button *
    if state.hover == HitTarget::HotlistBtn(side) {
        surf.blend_rect(pl.btn_hot.x, pl.btn_hot.y + 2, pl.btn_hot.w, pl.btn_hot.h - 4, (255, 255, 255), 35);
    }
    draw_text_centered(surf, text, "*", pl.btn_hot, (lpx, scale, FontRole::UiRegular, ph_fg));

    // Crumb button ▾
    if state.hover == HitTarget::CrumbBtn(side) {
        surf.blend_rect(pl.btn_crumb.x, pl.btn_crumb.y + 2, pl.btn_crumb.w, pl.btn_crumb.h - 4, (255, 255, 255), 35);
    }
    draw_down_triangle(
        surf,
        pl.btn_crumb.x + pl.btn_crumb.w / 2,
        pl.btn_crumb.y + pl.btn_crumb.h / 2,
        sc(2.5, scale),
        ph_fg,
    );

    // D. File List Frame
    draw_sunken_box(surf, pl.list_frame, pal.base, pal);

    // Column Headers
    let col_names = [
        i18n::tr("Name"),
        i18n::tr("Ext"),
        i18n::tr("Size"),
        i18n::tr("Date"),
    ];
    for i in 0..4 {
        let cr = pl.col_rects[i];
        let bg = if i == pane.sort_col {
            pal.sorted_section
        } else {
            pal.column_header
        };
        surf.fill_rect(cr.x, cr.y, cr.w, cr.h, bg);
        surf.fill_rect(cr.x + cr.w - 1, cr.y, 1, cr.h, pal.grid);
        surf.fill_rect(cr.x, cr.y + cr.h - 1, cr.w, 1, pal.grid);
        let lbl = if i == pane.sort_col {
            format!("{}{}", if pane.sort_desc { "↓" } else { "↑" }, col_names[i])
        } else {
            col_names[i].to_string()
        };
        draw_text_clipped(
            surf,
            text,
            &lbl,
            cr.x + sc(3.0, scale),
            (cr.y, cr.h),
            (cr.w - sc(5.0, scale)).max(0),
            (lpx, scale, panel_role, pal.text),
        );
    }
    // Fill strip above scrollbar if present
    if pl.scrollbar.w > 0 {
        surf.fill_rect(
            pl.scrollbar.x,
            pl.col_header.y,
            pl.scrollbar.w,
            pl.col_header.h,
            pal.column_header,
        );
        surf.fill_rect(
            pl.scrollbar.x,
            pl.col_header.y + pl.col_header.h - 1,
            pl.scrollbar.w,
            1,
            pal.grid,
        );
    }

    // E. File Rows
    let vp = pl.list_viewport;
    surf.fill_rect(vp.x, vp.y, vp.w, vp.h, pal.base);
    let row_ic_sz = (pl.row_h - sc(1.5, scale)).clamp(16, 48) as u32;
    // Two en spaces (1 em) between right-aligned Size and Date, matching twincmd.py GAP
    let size_gap = sc(12.0, scale);
    let end_row = (pane.scroll_row + pl.visible_rows + 1).min(pane.entries.len());

    for row in pane.scroll_row..end_row {
        let ry = vp.y + (row - pane.scroll_row) as i32 * pl.row_h;
        if ry >= vp.y + vp.h {
            break;
        }
        let rh = pl.row_h.min(vp.y + vp.h - ry);
        let row_rect = Rect::new(vp.x, ry, vp.w, rh);
        let row_bg = if row % 2 == 1 {
            pal.alternate_base
        } else {
            pal.base
        };
        surf.fill_rect(row_rect.x, row_rect.y, row_rect.w, row_rect.h, row_bg);

        let e = &pane.entries[row];
        let cells = e.display_cells(pane.dir_in_ext, state.region);
        let is_marked = !e.up && pane.marked.contains(&e.name);
        let fg = if is_marked {
            pal.marked
        } else if e.hidden && !(e.is_dir && state.settings.yellow_folders) {
            pal.hidden
        } else {
            pal.text
        };

        // Col 0: Icon + Name (PANEL_ITEM_MARGIN = 0: crisp tight icon-to-text spacing)
        let c0 = pl.col_rects[0];
        let ic = icons.icon_for_entry(
            e,
            row_ic_sz,
            state.light,
            state.settings.yellow_folders,
            &folder_set,
            state.settings.browse_archives,
        );
        let ix = c0.x + sc(1.0, scale);
        let iy = ry + (pl.row_h - ic.h as i32) / 2;
        if iy + ic.h as i32 <= vp.y + vp.h {
            surf.blit_icon(ix, iy, &ic);
        }
        let name_x = ix + row_ic_sz as i32 + sc(2.5, scale);
        let name_max = (c0.x + c0.w - name_x - sc(2.0, scale)).max(0);
        if rh >= pl.row_h / 2 {
            draw_text_clipped(
                surf,
                text,
                &cells[0],
                name_x,
                (ry, pl.row_h),
                name_max,
                (lpx, scale, panel_role, fg),
            );
            // Col 1: Ext
            let c1 = pl.col_rects[1];
            draw_text_clipped(
                surf,
                text,
                &cells[1],
                c1.x + sc(2.5, scale),
                (ry, pl.row_h),
                (c1.w - sc(4.0, scale)).max(0),
                (lpx, scale, panel_role, fg),
            );
            // Col 2: Size (right aligned with 2-en gap before Date)
            let c2 = pl.col_rects[2];
            draw_text_right(
                surf,
                text,
                &cells[2],
                c2.x + c2.w - size_gap,
                (ry, pl.row_h),
                (c2.w - size_gap - sc(2.0, scale)).max(0),
                (lpx, scale, panel_role, fg),
            );
            // Col 3: Date
            let c3 = pl.col_rects[3];
            draw_text_clipped(
                surf,
                text,
                &cells[3],
                c3.x + sc(2.5, scale),
                (ry, pl.row_h),
                (c3.w - sc(4.0, scale)).max(0),
                (lpx, scale, panel_role, fg),
            );
        }

        // XDND hover target ring
        if pane.drop_hover_row == Some(row) {
            surf.stroke_rect(
                row_rect.x + 1,
                row_rect.y + 1,
                row_rect.w - 2,
                row_rect.h - 2,
                sc(1.5, scale).max(2),
                pal.cursor_border,
            );
        }

        // Cursor bar (exact 1:1 with PanelView.drawRow!)
        if row == pane.cursor_row {
            if pane.is_active {
                blend_cursor_row(surf, row_rect, pal.cursor_bg, state.light);
                surf.stroke_rect(row_rect.x, row_rect.y, row_rect.w, row_rect.h, 1, pal.cursor_border);
            } else {
                draw_dotted_rect(surf, row_rect, pal.text);
            }
        }
    }

    // Inline Rename Editor overlay (F2 / Shift+F6)
    if let Some(ref ren) = pane.inline_rename {
        if pane.cursor_row >= pane.scroll_row && pane.cursor_row < end_row {
            let ry = vp.y + (pane.cursor_row - pane.scroll_row) as i32 * pl.row_h;
            let ex = pl.col_rects[0].x + row_ic_sz as i32 + sc(4.0, scale);
            let ew = (pl.col_rects[0].w + pl.col_rects[1].w - row_ic_sz as i32 - sc(6.0, scale))
                .max(sc(120.0, scale));
            let er = Rect::new(ex, ry, ew, pl.row_h);
            surf.fill_rect(er.x, er.y, er.w, er.h, pal.input_bg);
            surf.stroke_rect(er.x, er.y, er.w, er.h, 1, pal.cursor_border);
            let tx = er.x + 3;
            let tmax = er.w - 6;
            let sel_chars = ren.selection().map(|(_, b)| b).unwrap_or(0);
            let sel_text: String = ren.text.chars().take(sel_chars).collect();
            let rest: String = ren.text.chars().skip(sel_chars).collect();
            let sel_w = if sel_chars > 0 {
                text.measure_width(&sel_text, lpx, scale, panel_role).min(tmax)
            } else {
                0
            };
            if sel_w > 0 {
                surf.fill_rect(tx, er.y + 2, sel_w, er.h - 4, pal.highlight);
                draw_text_clipped(
                    surf,
                    text,
                    &sel_text,
                    tx,
                    (er.y, er.h),
                    tmax,
                    (lpx, scale, panel_role, pal.highlighted_text),
                );
            }
            if !rest.is_empty() && sel_w < tmax {
                draw_text_clipped(
                    surf,
                    text,
                    &rest,
                    tx + sel_w,
                    (er.y, er.h),
                    tmax - sel_w,
                    (lpx, scale, panel_role, pal.text),
                );
            }
            if !ren.sel_all {
                let pref: String = ren.text.chars().take(ren.cursor).collect();
                let cx = er.x + 3 + text.measure_width(&pref, lpx, scale, panel_role);
                surf.fill_rect(cx.min(er.x + er.w - 3), er.y + 3, sc(1.0, scale).max(1), er.h - 6, pal.text);
            }
        }
    }

    // Quick Search / Live Filter overlay box at bottom-left of pane
    if pane.quick.active {
        let qh = pl.row_h + sc(6.0, scale);
        let qw = sc(if pane.quick.filter_mode { 280.0 } else { 220.0 }, scale).min(vp.w - sc(8.0, scale));
        let qr = Rect::new(vp.x + sc(3.0, scale), vp.y + vp.h - qh - sc(3.0, scale), qw, qh);
        surf.fill_rect(qr.x, qr.y, qr.w, qr.h, pal.input_bg);
        surf.stroke_rect(qr.x, qr.y, qr.w, qr.h, sc(1.0, scale).max(1), pal.cursor_border);
        let prefix = if pane.quick.filter_mode {
            i18n::tr("Filter: ")
        } else {
            i18n::tr("Search: ")
        };
        let shown = format!("{prefix}{}", pane.quick.text);
        draw_text_clipped(
            surf,
            text,
            &shown,
            qr.x + sc(5.0, scale),
            (qr.y, qr.h),
            qr.w - sc(10.0, scale),
            (lpx, scale, FontRole::UiRegular, pal.text),
        );
        let cx = qr.x + sc(5.0, scale) + text.measure_width(&shown, lpx, scale, FontRole::UiRegular);
        surf.fill_rect(cx.min(qr.x + qr.w - 4), qr.y + 4, sc(1.0, scale).max(1), qr.h - 8, pal.text);
    }

    // Scrollbar
    if pl.scrollbar.w > 0 {
        surf.fill_rect(pl.scrollbar.x, pl.scrollbar.y, pl.scrollbar.w, pl.scrollbar.h, pal.sb_track);
        let th = pl.scrollbar_thumb;
        let tc = if state.hover == HitTarget::ScrollbarThumb(side) {
            pal.cursor_border
        } else {
            pal.sb_thumb
        };
        surf.fill_rect(th.x, th.y, th.w, th.h, tc);
    }

    // F. Per-pane status line
    surf.fill_rect(pl.status_bar.x, pl.status_bar.y, pl.status_bar.w, pl.status_bar.h, pal.window);
    let st = pane.status_text(state.region);
    draw_text_clipped(
        surf,
        text,
        &st,
        pl.status_bar.x + sc(3.0, scale),
        (pl.status_bar.y, pl.status_bar.h),
        pl.status_bar.w - sc(6.0, scale),
        (lpx, scale, FontRole::UiRegular, pal.window_text),
    );
}

fn render_progress_banner(
    surf: &mut ShmSurface,
    lay: &ComputedLayout,
    op: &FileOpProgress,
    pal: &Palette,
    text: &mut CommanderFontEngine,
    lpx: f32,
    scale: f32,
) {
    let bw = sc(380.0, scale).min(lay.width - sc(40.0, scale));
    let bh = sc(68.0, scale);
    let bx = (lay.width - bw) / 2;
    let by = lay.cmd_row.y - bh - sc(12.0, scale);
    surf.fill_rect(bx, by, bw, bh, pal.button);
    surf.stroke_rect(bx, by, bw, bh, sc(1.0, scale).max(1), pal.cursor_border);
    let cur = op.current.lock().map(|s| s.clone()).unwrap_or_default();
    let frac = op.fraction();
    let pct = (frac * 100.0).round() as u32;
    let secs = op.started.elapsed().as_secs_f64().max(0.05);
    let done_b = op.bytes_done.load(std::sync::atomic::Ordering::Relaxed);
    let speed = if done_b > 0 {
        format!(" · {}/s", crate::fs_model::fmt_bytes((done_b as f64 / secs) as u64))
    } else {
        String::new()
    };
    let title = format!("{}… ({pct}%{speed}) — {cur}", op.kind.title());
    draw_text_clipped(
        surf,
        text,
        &title,
        bx + sc(10.0, scale),
        (by + sc(6.0, scale), sc(24.0, scale)),
        bw - sc(20.0, scale),
        (lpx * 0.95, scale, FontRole::UiRegular, pal.window_text),
    );
    let bar_x = bx + sc(10.0, scale);
    let bar_y = by + sc(36.0, scale);
    let bar_w = bw - sc(20.0, scale);
    let bar_h = sc(16.0, scale);
    surf.fill_rect(bar_x, bar_y, bar_w, bar_h, pal.base);
    surf.stroke_rect(bar_x, bar_y, bar_w, bar_h, 1, pal.mid);
    let fill_w = ((bar_w - 2) as f32 * frac).round() as i32;
    if fill_w > 0 {
        surf.fill_rect(bar_x + 1, bar_y + 1, fill_w, bar_h - 2, pal.highlight);
    }
}
