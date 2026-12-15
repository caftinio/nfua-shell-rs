//! `nfua-taskmgr-rs`: 1:1 Native Rust Task Manager matching C++/Qt6 `nfua-taskmgr`
//! at 200% HiDPI with zero uncomposited X11 flicker, zero dotted-zero monospace,
//! lazy NVML GPU telemetry, and `<= 5 MB` hidden anonymous footprint (plus ~22 MB for the
//! NVIDIA driver library while an NVIDIA primary display GPU keeps its history in the tray).

mod bus;
mod dialogs;
mod memtools;
pub mod proc_tree;
mod trim;
mod nvml;
mod render;
mod telemetry;
mod theme_tm;
mod tray;

use std::collections::HashSet;
use std::env;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{
    save_menu_png_themed, show_context_menu_with_expose, show_menubar_menu_with_tick,
    show_popup_with_tick, MenuItem, MenuMark, MenuOutcome, PopupHostEvent,
};
use nfua_common_rs::i18n::{self, t, MsgKey};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths;
use nfua_common_rs::protected;
use nfua_common_rs::session;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt, CreateGCAux,
    CreateWindowAux, EventMask, Gravity, InputFocus, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::render::{
    auto_fit_column, hit_search_char_index, render_frame_into, HitRect, HitTarget, MainTab,
    PerfItem, SortCol, UiState,
};
use crate::telemetry::{gpu_metric_label_for, read_process_details, Telemetry};
use crate::theme_tm::{
    normalize_span, ColumnWidths, TableKind, TaskMgrConfig, TmPalette, ALL_GPU_METRIC_IDS,
    COL_MAX_LOGICAL, COL_MIN_LOGICAL,
};
use crate::tray::{TrayEvent, TrayHandle};

const APP: &str = "nfua-taskmgr";
const WIN_W_LOGICAL: i32 = 1060;
const WIN_H_LOGICAL: i32 = 700;
const FEWER_W_LOGICAL: i32 = 420;
const FEWER_H_LOGICAL: i32 = 480;

const XK_BACKSPACE: u32 = 0xff08;
const XK_DELETE: u32 = 0xffff;
const XK_HOME: u32 = 0xff50;
const XK_END: u32 = 0xff57;
const XK_KP_HOME: u32 = 0xff95;
const XK_KP_LEFT: u32 = 0xff96;
const XK_KP_RIGHT: u32 = 0xff98;
const XK_KP_END: u32 = 0xff9c;
const XK_KP_DELETE: u32 = 0xff9f;
const XK_TAB: u32 = 0xff09;
const XK_ISO_LEFT_TAB: u32 = 0xfe20;
const XK_F5: u32 = 0xffc2;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

/// True once SIGTERM / SIGINT arrived. Nested modal loops (dialogs) check it so
/// a stop request never hangs behind an open dialog.
pub(crate) fn stop_requested() -> bool {
    STOP_REQUESTED.load(Ordering::SeqCst)
}

fn install_signals() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_signal as *const () as usize as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_signal as *const () as usize as libc::sighandler_t,
        );
        // Never die from broken IPC / D-Bus / clipboard pipes!
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

fn socket_path(standalone: bool) -> PathBuf {
    if standalone {
        return paths::runtime_dir().join(format!(
            "{APP}-standalone-{}-{}.sock",
            std::process::id(),
            ipc::display_id(None)
        ));
    }
    if let Ok(s) = env::var("NFUA_TASKMGR_SOCKET") {
        if !s.is_empty() {
            return if s.starts_with('/') {
                PathBuf::from(s)
            } else {
                paths::runtime_dir().join(format!("{s}.sock"))
            };
        }
    }
    ipc::socket_path(APP, true)
}

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert("themeMode", KeySpec::word("follow", &["follow", "dark", "light"], "Theme mode"));
    t.insert("alwaysOnTop", KeySpec::bool(false, "Keep window on top"));
    t.insert("keepRunning", KeySpec::bool(true, "Keep running in background"));
    t.insert("groupByType", KeySpec::bool(true, "Group processes by type"));
    t.insert("cpuPerCore", KeySpec::bool(false, "Show logical processors grid"));
    t.insert("kernelTimes", KeySpec::bool(false, "Show CPU kernel times"));
    t.insert("speed", KeySpec::int(1, 0, 4, "Update speed (4=Ultra High 0.1s, 0=High 0.5s, 1=Normal 1s, 2=Low 2s, 3=Paused)"));
    t.insert("span", KeySpec::int(60, 60, 1800, "Performance graph span"));
    t
}

fn parse_perf_item(s: &str, disk_count: usize, net_count: usize, gpu_count: usize) -> PerfItem {
    let low = s.to_ascii_lowercase();
    if low == "mem" || low == "memory" {
        PerfItem::Memory
    } else if low == "gpu" || low.starts_with("gpu:") || low.starts_with("gpu") {
        if gpu_count == 0 {
            return PerfItem::Cpu;
        }
        let rest = low.trim_start_matches("gpu").trim_start_matches(':');
        let idx = rest.trim().parse::<usize>().unwrap_or(0);
        PerfItem::Gpu(idx.min(gpu_count.saturating_sub(1)))
    } else if low.starts_with("net") || low.starts_with("eth") || low.starts_with("wifi") {
        if net_count == 0 {
            return PerfItem::Cpu;
        }
        let rest = low
            .trim_start_matches("net")
            .trim_start_matches("eth")
            .trim_start_matches("wifi")
            .trim_start_matches(':');
        let idx = rest.trim().parse::<usize>().unwrap_or(0);
        PerfItem::Net(idx.min(net_count.saturating_sub(1)))
    } else if let Some(rest) = low.strip_prefix("disk") {
        if disk_count == 0 {
            return PerfItem::Cpu;
        }
        let idx = rest.trim_start_matches(':').trim().parse::<usize>().unwrap_or(0);
        PerfItem::Disk(idx.min(disk_count.saturating_sub(1)))
    } else {
        PerfItem::Cpu
    }
}

fn perf_item_key(p: &PerfItem) -> String {
    match p {
        PerfItem::Cpu => "cpu".into(),
        PerfItem::Memory => "memory".into(),
        PerfItem::Disk(i) => format!("disk{i}"),
        PerfItem::Net(i) => format!("net{i}"),
        PerfItem::Gpu(0) => "gpu".into(),
        PerfItem::Gpu(i) => format!("gpu:{i}"),
    }
}

fn sort_col_key(c: SortCol) -> &'static str {
    match c {
        SortCol::Name => "name",
        SortCol::Status => "status",
        SortCol::Cpu => "cpu",
        SortCol::Memory => "memory",
        SortCol::Disk => "disk",
        SortCol::Network => "network",
        SortCol::Gpu => "gpu",
        SortCol::Pid => "pid",
        SortCol::User => "user",
    }
}

// ---------------------------------------------------------------------------
// X11 Window & EWMH Helpers (Zero Flicker on Uncomposited 160 Hz X11!)
// ---------------------------------------------------------------------------

struct XAtoms {
    wm_protocols: Atom,
    wm_delete: Atom,
    wm_state: Atom,
    wm_change_state: Atom,
    net_wm_name: Atom,
    utf8_string: Atom,
    net_wm_pid: Atom,
    net_wm_state: Atom,
    net_wm_state_above: Atom,
    net_wm_state_skip_taskbar: Atom,
    net_wm_state_max_vert: Atom,
    net_wm_state_max_horz: Atom,
    net_wm_window_type: Atom,
    net_wm_window_type_normal: Atom,
    net_wm_window_type_dialog: Atom,
    net_client_list: Atom,
    net_frame_extents: Atom,
    net_workarea: Atom,
    net_active_window: Atom,
}

impl XAtoms {
    fn intern(conn: &RustConnection) -> Option<Self> {
        let a = |name: &[u8]| -> Option<Atom> {
            conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom)
        };
        Some(Self {
            wm_protocols: a(b"WM_PROTOCOLS")?,
            wm_delete: a(b"WM_DELETE_WINDOW")?,
            wm_state: a(b"WM_STATE")?,
            wm_change_state: a(b"WM_CHANGE_STATE")?,
            net_wm_name: a(b"_NET_WM_NAME")?,
            utf8_string: a(b"UTF8_STRING")?,
            net_wm_pid: a(b"_NET_WM_PID")?,
            net_wm_state: a(b"_NET_WM_STATE")?,
            net_wm_state_above: a(b"_NET_WM_STATE_ABOVE")?,
            net_wm_state_skip_taskbar: a(b"_NET_WM_STATE_SKIP_TASKBAR")?,
            net_wm_state_max_vert: a(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            net_wm_state_max_horz: a(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            net_wm_window_type: a(b"_NET_WM_WINDOW_TYPE")?,
            net_wm_window_type_normal: a(b"_NET_WM_WINDOW_TYPE_NORMAL")?,
            net_wm_window_type_dialog: a(b"_NET_WM_WINDOW_TYPE_DIALOG")?,
            net_client_list: a(b"_NET_CLIENT_LIST")?,
            net_frame_extents: a(b"_NET_FRAME_EXTENTS")?,
            net_workarea: a(b"_NET_WORKAREA")?,
            net_active_window: a(b"_NET_ACTIVE_WINDOW")?,
        })
    }
}

fn query_work_area(conn: &RustConnection, root: Window, screen_num: usize, net_workarea: Atom) -> (i32, i32, i32, i32) {
    let screen = &conn.setup().roots[screen_num];
    let sw = screen.width_in_pixels as i32;
    let sh = screen.height_in_pixels as i32;
    if let Ok(cookie) = conn.get_property(false, root, net_workarea, AtomEnum::CARDINAL, 0, 4) {
        if let Ok(rep) = cookie.reply() {
            if let Some(mut it) = rep.value32() {
                if let (Some(x), Some(y), Some(w), Some(h)) = (it.next(), it.next(), it.next(), it.next()) {
                    if w >= 320 && h >= 240 {
                        return (x as i32, y as i32, w as i32, h as i32);
                    }
                }
            }
        }
    }
    (0, 0, sw, sh)
}

fn clamp_geometry_to_workarea(
    geom: (i32, i32, u32, u32),
    wa: (i32, i32, i32, i32),
    min_w: u32,
    min_h: u32,
) -> (i32, i32, u32, u32) {
    let rect = nfua_common_rs::x11::Rect {
        x: wa.0,
        y: wa.1,
        width: wa.2,
        height: wa.3,
    };
    nfua_common_rs::window_geom::clamp_client_rect_to_workarea(
        rect, geom.0, geom.1, geom.2, geom.3, min_w, min_h,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_wm_normal_hints(conn: &RustConnection, win: Window, x: i32, y: i32, w: u32, h: u32, min_w: u32, min_h: u32) {
    // ICCCM WM_SIZE_HINTS (18 u32s): USPosition|PPosition|USSize|PSize|PMinSize|PWinGravity
    let mut hints = [0u32; 18];
    hints[0] = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4) | (1 << 9);
    hints[1] = x as u32;
    hints[2] = y as u32;
    hints[3] = w;
    hints[4] = h;
    hints[5] = min_w.min(w);
    hints[6] = min_h.min(h);
    hints[17] = 1; // NorthWestGravity
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    );
}

struct XUi {
    conn: RustConnection,
    screen_num: usize,
    depth: u8,
    root: Window,
    win: Window,
    gc: u32,
    atoms: XAtoms,
    pkeys: PhysicalKeys,
    xkb_event: Option<u8>,
    keymap: nfua_common_rs::xkb::CoreKeymap,
    level3: u16,
    clip: Option<ClipboardManager>,
    surf: ShmSurface,
    text: TextEngine,
    icons: IconLoader,
    cursors: CursorManager,
    scale: f32,
    win_scale: WindowScale,
    width: u32,
    height: u32,
    mapped: bool,
    /// Minimized / unmapped by the window manager (cached from `WM_STATE` / map events, so
    /// the telemetry tick never needs a round trip to know it). While set, the loop only
    /// feeds the tray rings and never repaints.
    iconic: bool,
    hits: Vec<HitRect>,
}

impl XUi {
    fn create(
        fewer: bool,
        always_on_top: bool,
        // The saved geometry for the scale the window opens at (see `saved_normal_geom`).
        saved_geom: impl Fn(f32) -> Option<(i32, i32, u32, u32)>,
        font_family: &str,
    ) -> Option<Self> {
        let (conn, screen_num) = RustConnection::connect(None).ok()?;
        let fallback_scale = detect_scale_strict(Some(&conn), screen_num);
        let place_hint = saved_geom(fallback_scale)
            .map(|(gx, gy, gw, gh)| (gx + gw as i32 / 2, gy + gh as i32 / 2));
        let scale = WindowScale::guess(&conn, screen_num, place_hint);
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let depth = screen.root_depth;
        let atoms = XAtoms::intern(&conn)?;

        let wa = query_work_area(&conn, root, screen_num, atoms.net_workarea);
        let (lw, lh) = if fewer {
            (FEWER_W_LOGICAL, FEWER_H_LOGICAL)
        } else {
            (WIN_W_LOGICAL, WIN_H_LOGICAL)
        };
        let def_w = ((lw as f32) * scale).round() as u32;
        let def_h = ((lh as f32) * scale).round() as u32;
        let def_x = wa.0 + ((wa.2 - def_w as i32) / 2).max(0);
        let def_y = wa.1 + ((wa.3 - def_h as i32) / 2).max(0);
        let min_w = (160.0 * scale).round() as u32;
        let min_h = (110.0 * scale).round() as u32;
        let (wx, wy, w, h) = match saved_geom(scale) {
            Some(g) => clamp_geometry_to_workarea(g, wa, min_w, min_h),
            None => clamp_geometry_to_workarea((def_x, def_y, def_w, def_h), wa, min_w, min_h),
        };

        let win = conn.generate_id().ok()?;
        let gc = conn.generate_id().ok()?;

        // CRITICAL ZERO-FLICKER SETUP for uncomposited X11:
        // background_pixmap = x11rb::NONE (no X11 server erase before MIT-SHM put_image!)
        // bit_gravity = NORTH_WEST (keeps pixels anchored cleanly during live resize!)
        conn.create_window(
            depth,
            win,
            root,
            wx as i16,
            wy as i16,
            w as u16,
            h as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .background_pixmap(x11rb::NONE)
                .bit_gravity(Gravity::NORTH_WEST)
                .event_mask(
                    EventMask::EXPOSURE
                        | EventMask::STRUCTURE_NOTIFY
                        | EventMask::PROPERTY_CHANGE
                        | EventMask::KEY_PRESS
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::POINTER_MOTION
                        | EventMask::LEAVE_WINDOW,
                ),
        )
        .ok()?;
        conn.create_gc(gc, win, &CreateGCAux::new()).ok()?;
        let win_scale = WindowScale::attach(&conn, root, win, scale);

        let title = i18n::tr("Task Manager");
        let _ = conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        );
        let _ = conn.change_property8(
            PropMode::REPLACE,
            win,
            atoms.net_wm_name,
            atoms.utf8_string,
            title.as_bytes(),
        );
        let _ = conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"nfua-taskmgr\0nfua-taskmgr\0",
        );
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.wm_protocols,
            AtomEnum::ATOM,
            &[atoms.wm_delete],
        );
        let pid = std::process::id();
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.net_wm_pid,
            AtomEnum::CARDINAL,
            &[pid],
        );
        nfua_common_rs::window_icon::set_window_icon(&conn, win, APP);
        write_wm_normal_hints(&conn, win, wx, wy, w, h, min_w, min_h);

        let fam = if font_family.is_empty() { None } else { Some(font_family) };
        let text = TextEngine::new(fam).or_else(|| TextEngine::new(None))?;
        let pkeys = PhysicalKeys::from_connection(&conn);
        let xkb_event = nfua_common_rs::xkb::enable_xkb_text_input(&conn);
        let keymap = nfua_common_rs::xkb::CoreKeymap::from_connection(&conn);
        let level3 = nfua_common_rs::xkb::level3_mask(&conn, &keymap);
        let clip = ClipboardManager::new(&conn).ok();
        let surf = ShmSurface::new(&conn);
        let icons = IconLoader::new();
        let cursors = CursorManager::new(&conn, screen_num, scale);

        let xui = Self {
            conn,
            screen_num,
            depth,
            root,
            win,
            gc,
            atoms,
            pkeys,
            xkb_event,
            keymap,
            level3,
            clip,
            surf,
            text,
            icons,
            cursors,
            scale,
            win_scale,
            width: w,
            height: h,
            mapped: false,
            iconic: false,
            hits: Vec::new(),
        };
        if always_on_top {
            // Set _NET_WM_STATE directly BEFORE map so XFWM4 places it ABOVE from frame 1!
            let _ = xui.conn.change_property32(
                PropMode::REPLACE,
                xui.win,
                xui.atoms.net_wm_state,
                AtomEnum::ATOM,
                &[xui.atoms.net_wm_state_above],
            );
            xui.apply_always_on_top(true);
        }
        Some(xui)
    }

    fn update_title(&self) {
        let title = i18n::tr("Task Manager");
        let _ = self.conn.change_property8(
            PropMode::REPLACE,
            self.win,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        );
        let _ = self.conn.change_property8(
            PropMode::REPLACE,
            self.win,
            self.atoms.net_wm_name,
            self.atoms.utf8_string,
            title.as_bytes(),
        );
        let _ = self.conn.flush();
    }

    fn apply_font_family(&mut self, font_family: &str) {
        let fam = if font_family.is_empty() {
            None
        } else {
            Some(font_family)
        };
        if let Some(mut eng) = TextEngine::new(fam).or_else(|| TextEngine::new(None)) {
            let mode = match nfua_common_rs::theme::font_smoothing() {
                nfua_common_rs::theme::FontSmoothing::On => nfua_common_rs::text::TextMode::Smooth,
                nfua_common_rs::theme::FontSmoothing::Off => nfua_common_rs::text::TextMode::HardPixel,
            };
            eng.set_mode(mode);
            self.text = eng;
        }
    }

    fn work_area(&self) -> (i32, i32, i32, i32) {
        query_work_area(&self.conn, self.root, self.screen_num, self.atoms.net_workarea)
    }

    /// Return outer window `(x, y, client_w, client_h)` relative to root, subtracting `_NET_FRAME_EXTENTS`
    /// so XFWM4 titlebars & borders NEVER drift downward across close & reopen!
    fn query_outer_geometry(&self) -> (i32, i32, u32, u32) {
        let (cx, cy) = self.translate_to_root(0, 0);
        let mut frame_left = 0i32;
        let mut frame_top = 0i32;
        if let Ok(cookie) = self.conn.get_property(
            false,
            self.win,
            self.atoms.net_frame_extents,
            AtomEnum::CARDINAL,
            0,
            4,
        ) {
            if let Ok(rep) = cookie.reply() {
                if let Some(mut it) = rep.value32() {
                    if let (Some(l), Some(_r), Some(t), Some(_b)) = (it.next(), it.next(), it.next(), it.next()) {
                        frame_left = l as i32;
                        frame_top = t as i32;
                    }
                }
            }
        }
        (cx - frame_left, cy - frame_top, self.width, self.height)
    }

    fn set_geometry_px(&mut self, x: i32, y: i32, w: u32, h: u32) {
        let wa = self.work_area();
        let min_w = (160.0 * self.scale).round() as u32;
        let min_h = (110.0 * self.scale).round() as u32;
        let (cx, cy, cw, ch) = clamp_geometry_to_workarea((x, y, w, h), wa, min_w, min_h);
        self.width = cw;
        self.height = ch;
        write_wm_normal_hints(&self.conn, self.win, cx, cy, cw, ch, min_w, min_h);
        let _ = self.conn.configure_window(
            self.win,
            &ConfigureWindowAux::new().x(cx).y(cy).width(cw).height(ch),
        );
        let _ = self.conn.flush();
    }

    fn move_to_px(&mut self, x: i32, y: i32) {
        let wa = self.work_area();
        let min_w = (160.0 * self.scale).round() as u32;
        let min_h = (110.0 * self.scale).round() as u32;
        let (cx, cy, cw, ch) = clamp_geometry_to_workarea((x, y, self.width, self.height), wa, min_w, min_h);
        write_wm_normal_hints(&self.conn, self.win, cx, cy, cw, ch, min_w, min_h);
        let _ = self.conn.configure_window(self.win, &ConfigureWindowAux::new().x(cx).y(cy));
        let _ = self.conn.flush();
    }

    fn apply_always_on_top(&self, on: bool) {
        if !self.mapped {
            if on {
                let _ = self.conn.change_property32(
                    PropMode::REPLACE,
                    self.win,
                    self.atoms.net_wm_state,
                    AtomEnum::ATOM,
                    &[self.atoms.net_wm_state_above],
                );
            } else {
                let _ = self.conn.delete_property(self.win, self.atoms.net_wm_state);
            }
        }
        let action = if on { 1u32 } else { 0u32 };
        let ev = ClientMessageEvent::new(
            32,
            self.win,
            self.atoms.net_wm_state,
            [action, self.atoms.net_wm_state_above, 0, 2, 0],
        );
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        );
        if on {
            let _ = self
                .conn
                .configure_window(self.win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        }
        let _ = self.conn.flush();
    }

    /// Aggressively raise & activate Task Manager above any hung or fullscreen window
    /// (pager source_indication = 2 bypasses WM focus-stealing prevention!).
    fn raise_and_activate(&self, always_on_top: bool) {
        if always_on_top {
            self.apply_always_on_top(true);
        }
        let _ = self
            .conn
            .configure_window(self.win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        let act_ev = ClientMessageEvent::new(
            32,
            self.win,
            self.atoms.net_active_window,
            [2, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            act_ev,
        );
        let _ = self
            .conn
            .set_input_focus(InputFocus::PARENT, self.win, x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
    }

    fn resize_logical(&mut self, lw: i32, lh: i32) {
        let w = ((lw as f32) * self.scale).round() as u32;
        let h = ((lh as f32) * self.scale).round() as u32;
        self.width = w;
        self.height = h;
        let min_w = (160.0 * self.scale).round() as u32;
        let min_h = (110.0 * self.scale).round() as u32;
        let (ox, oy, _, _) = self.query_outer_geometry();
        write_wm_normal_hints(&self.conn, self.win, ox, oy, w, h, min_w, min_h);
        let _ = self
            .conn
            .configure_window(self.win, &ConfigureWindowAux::new().width(w).height(h));
        let _ = self.conn.flush();
    }

    /// Record the minimized state; true when the window just came back from minimized
    /// (the caller then resumes the full process scan and repaints at once).
    fn set_iconic(&mut self, iconic: bool) -> bool {
        let restored = iconic_restored(self.iconic, iconic);
        self.iconic = iconic;
        restored
    }

    fn is_iconic_state(&self) -> bool {
        if let Ok(cookie) = self.conn.get_property(
            false,
            self.win,
            self.atoms.wm_state,
            self.atoms.wm_state,
            0,
            2,
        ) {
            if let Ok(reply) = cookie.reply() {
                if let Some(state) = reply.value32().and_then(|mut it| it.next()) {
                    return state == 3; // IconicState
                }
            }
        }
        false
    }

    fn minimize_window(&self, target: Window) {
        let ev = ClientMessageEvent::new(
            32,
            target,
            self.atoms.wm_change_state,
            [3, 0, 0, 0, 0], // IconicState = 3
        );
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        );
        let _ = self.conn.flush();
    }

    fn minimize_self(&self) {
        self.minimize_window(self.win);
    }

    fn activate_window(&self, target: Window) {
        let ev = ClientMessageEvent::new(
            32,
            target,
            self.atoms.net_active_window,
            [2, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        );
        let _ = self.conn.configure_window(
            target,
            &ConfigureWindowAux::new().stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
        );
        let _ = self.conn.flush();
    }

    fn raise_window(&self, target: Window) {
        let _ = self.conn.configure_window(
            target,
            &ConfigureWindowAux::new().stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
        );
        let _ = self.conn.flush();
    }

    fn maximize_window(&self, target: Window) {
        let ev = ClientMessageEvent::new(
            32,
            target,
            self.atoms.net_wm_state,
            [
                1, // _NET_WM_STATE_ADD
                self.atoms.net_wm_state_max_vert,
                self.atoms.net_wm_state_max_horz,
                2,
                0,
            ],
        );
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        );
        let _ = self.conn.flush();
    }

    fn find_windows_for_pids(&self, pids: &[u32]) -> Vec<Window> {
        windows_for_pids(&self.conn, self.root, &self.atoms, pids).into_iter().map(|(w, _)| w).collect()
    }

    fn query_app_pids(&self) -> HashSet<u32> {
        query_app_pids_raw(&self.conn, self.root, &self.atoms, self.mapped)
    }

    fn map_and_paint(&mut self, tel: &Telemetry, cfg: &TaskMgrConfig, ui: &mut UiState) {
        if !self.mapped {
            // Paint initial frame BEFORE map when possible & ensure ABOVE hints are live!
            if cfg.always_on_top {
                let _ = self.conn.change_property32(
                    PropMode::REPLACE,
                    self.win,
                    self.atoms.net_wm_state,
                    AtomEnum::ATOM,
                    &[self.atoms.net_wm_state_above],
                );
            }
            let _ = self.conn.map_window(self.win);
            self.mapped = true;
        }
        self.iconic = false;
        self.paint(tel, cfg, ui);
        self.raise_and_activate(cfg.always_on_top);
    }

    fn apply_scale_change(&mut self, new_scale: f32, ui: &mut UiState) {
        self.scale = new_scale;
        self.icons.clear();
        self.cursors.release(&self.conn);
        self.cursors = CursorManager::new(&self.conn, self.screen_num, new_scale);
        let min_w = (160.0 * new_scale).round() as u32;
        let min_h = (110.0 * new_scale).round() as u32;
        let mut hints = [0u32; 18];
        hints[0] = 1 << 4; // PMinSize
        hints[5] = min_w;
        hints[6] = min_h;
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.win,
            AtomEnum::WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            &hints,
        );
        ui.hover_xy = (-1, -1);
        ui.last_hover_target = None;
        ui.hover_col_divider = None;
        ui.hover_perf_divider = false;
        ui.dragging_scroll = false;
        ui.dragging_hscroll = false;
        ui.dragging_perf_scroll = false;
        ui.search_dragging = false;
        ui.active_col_drag = None;
        ui.active_perf_div_drag = false;
        ui.drag_side_insert = None;
        ui.drag_gpu_slot = None;
        ui.drag_gpu_target = None;
        ui.active_top_menu = None;
    }

    fn paint(&mut self, tel: &Telemetry, cfg: &TaskMgrConfig, ui: &mut UiState) {
        let w = self.width.max(160);
        let h = self.height.max(110);
        self.surf.ensure_size(&self.conn, w, h);
        let pal = TmPalette::current(cfg.effective_light());
        self.hits.clear();
        render_frame_into(
            &mut self.surf,
            &mut self.text,
            &mut self.icons,
            tel,
            cfg,
            ui,
            &pal,
            self.scale,
            &mut self.hits,
        );
        let _ = self.surf.present(&self.conn, self.win, self.gc, self.depth);
        let _ = self.conn.flush();
    }

    fn unmap_and_release(&mut self) {
        if self.mapped {
            let _ = self.conn.unmap_window(self.win);
            self.mapped = false;
        }
        self.surf.release(&self.conn);
        let _ = self.conn.flush();
        shm_surface::trim_heap();
    }

    fn window_root_origin(&self) -> (i32, i32) {
        self.translate_to_root(0, 0)
    }

    fn shm_allocated(&self) -> bool {
        self.surf.width() > 0 && self.surf.height() > 0 && self.mapped
    }

    fn translate_to_root(&self, x: i16, y: i16) -> (i32, i32) {
        if let Ok(c) = self.conn.translate_coordinates(self.win, self.root, x, y) {
            if let Ok(r) = c.reply() {
                return (r.dst_x as i32, r.dst_y as i32);
            }
        }
        (x as i32, y as i32)
    }

    fn set_cursor(&mut self, kind: CursorKind) {
        if self.cursors.current() != kind {
            self.cursors.set(&self.conn, self.win, kind);
            let _ = self.conn.flush();
        }
    }

    fn hit_at(&self, x: i32, y: i32) -> Option<HitRect> {
        // Reverse order so top-most / more specific hit rects win (e.g., divider over header, chevron over row)
        self.hits
            .iter()
            .rev()
            .find(|r| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h)
            .cloned()
    }

    fn destroy(mut self) {
        self.cursors.release(&self.conn);
        self.unmap_and_release();
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
    }
}

// ---------------------------------------------------------------------------
// Process Actions & Menus
// ---------------------------------------------------------------------------

fn include_self_if_mapped(set: &mut HashSet<u32>, mapped: bool, my_pid: u32) {
    if mapped && my_pid > 1 {
        set.insert(my_pid);
    }
}

fn kill_pid_safe(pid: u32, force: bool) -> bool {
    if pid <= 1 || pid == std::process::id() || protected::is_protected(pid) {
        return false;
    }
    if env::var("NFUA_TASKMGR_NO_KILL").is_ok() {
        return false;
    }
    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    unsafe { libc::kill(pid as libc::pid_t, sig) == 0 }
}

fn end_task_pid(pid: u32, force: bool) {
    if pid == std::process::id() {
        if env::var("NFUA_TASKMGR_NO_KILL").is_err() {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
        }
        return;
    }
    kill_pid_safe(pid, force);
}

fn spawn_detached(cmd: &str) {
    if env::var("NFUA_TASKMGR_AUTOMATION").is_ok() {
        return;
    }
    let _ = paths::spawn_reaped(Command::new(cmd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()));
}

pub(crate) fn in_automation_session() -> Option<&'static str> {
    for var in ["NFUA_TASKMGR_AUTOMATION", "NFUA_TASKMGR_TEST"] {
        if env::var(var).map(|v| !v.is_empty()).unwrap_or(false) {
            return Some(var);
        }
    }
    // Agent-session and tool-family prefixes are hashed (see `agent_gate`).
    use nfua_common_rs::agent_gate;
    for (k, v) in env::vars_os() {
        let (k, v) = (k.as_encoded_bytes(), v.as_encoded_bytes());
        if (!v.is_empty() && (agent_gate::is_agent_env_key(k) || agent_gate::is_family_env_key(k)))
            || agent_gate::is_agent_env_pair(k, v)
        {
            return Some("automation session");
        }
    }
    None
}

fn send_signal_safe(pid: u32, sig: i32) {
    if pid <= 1 || pid == std::process::id() || protected::is_protected(pid) {
        return;
    }
    if env::var("NFUA_TASKMGR_NO_KILL").is_ok() {
        return;
    }
    unsafe {
        libc::kill(pid as i32, sig);
    }
}

fn open_file_location(exe_path: &str) {
    if exe_path.is_empty() || env::var("NFUA_TASKMGR_AUTOMATION").is_ok() {
        return;
    }
    let path_obj = std::path::Path::new(exe_path);
    let abs = fs::canonicalize(path_obj).unwrap_or_else(|_| path_obj.to_path_buf());
    let abs_str = abs.to_string_lossy();
    let uri = format!("file://{}", percent_encode_path(&abs_str));
    // Prefer standard org.freedesktop.FileManager1.ShowItems over session D-Bus
    if let Ok(conn) = crate::bus::session() {
        let uris = vec![uri.as_str()];
        if conn
            .call_method(
                Some("org.freedesktop.FileManager1"),
                "/org/freedesktop/FileManager1",
                Some("org.freedesktop.FileManager1"),
                "ShowItems",
                &(uris, ""),
            )
            .is_ok()
        {
            return;
        }
    }
    // Fallback: nfua-explorer --select <path> (or parent folder)
    if paths::spawn_reaped(Command::new("nfua-explorer")
        .args(["--select", &abs_str])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()))
        .is_ok()
    {
        return;
    }
    if let Some(par) = abs.parent() {
        let _ = paths::spawn_reaped(Command::new("nfua-explorer")
            .arg(par)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null()));
    }
}

fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn search_online(query: &str) {
    let q = query.trim();
    if q.is_empty() || env::var("NFUA_TASKMGR_AUTOMATION").is_ok() {
        return;
    }
    let url = format!("https://duckduckgo.com/?q={}", percent_encode_query(q));
    let _ = paths::spawn_reaped(Command::new("xdg-open")
        .arg(&url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()));
}

/// Detect whether a process is an NFUA shell component (Explorer, Taskbar, Desktop, etc.)
/// and return its `nfua-shell --restart <name>` key.
fn shell_restart_name(proc_name: &str, cmdline: &str) -> Option<&'static str> {
    let hay = format!("{} {}", proc_name.to_ascii_lowercase(), cmdline.to_ascii_lowercase());
    for (needle, short) in [
        ("nfua-explorer", "explorer"),
        ("nfua-taskbar", "taskbar"),
        ("nfua-desktop", "desktop"),
        ("nfua-startmenu", "startmenu"),
        ("nfua-actioncenter", "actioncenter"),
        ("nfua-osd", "osd"),
        ("nfua-tray", "tray"),
        ("nfua-alttab", "alttab"),
        ("nfua-clipboard", "clipboard"),
        ("nfua-search", "search"),
    ] {
        if hay.contains(needle) {
            return Some(short);
        }
    }
    None
}

fn restart_shell_app(short: &str) {
    if in_automation_session().is_some() {
        return;
    }
    let _ = paths::spawn_reaped(Command::new("nfua-shell")
        .args(["--restart", short])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()));
}

fn split_command_words(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    for ch in input.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escape = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn execute_run_new_task(xui: &mut XUi, cfg: &TaskMgrConfig, cmd_text: &str, as_admin: bool) {
    let trimmed = cmd_text.trim();
    if trimmed.is_empty() {
        return;
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        nfua_common_rs::paths::home_dir()
            .join(rest)
            .to_string_lossy()
            .into_owned()
    } else {
        trimmed.to_string()
    };
    let parts = split_command_words(&expanded);
    let Some((prog, rest)) = parts.split_first() else {
        return;
    };
    let is_url = trimmed.contains("://");
    let light = cfg.effective_light();
    let conn = &xui.conn;
    let win = xui.win;
    let gc = xui.gc;
    let depth = xui.depth;
    let scale = xui.scale;
    let screen_num = xui.screen_num;

    if as_admin {
        if let Some(marker) = in_automation_session() {
            let surf = &xui.surf;
            dialogs::show_notice_dialog(
                conn,
                screen_num,
                win,
                &mut xui.text,
                &xui.pkeys,
                scale,
                light,
                i18n::tr("Create new task"),
                i18n::tr("Administrative task blocked"),
                &memtools::tr_with(memtools::Str::AdminBlockedBody, &[("marker", marker)]),
                || {
                    let _ = surf.present(conn, win, gc, depth);
                },
            );
            return;
        }
        let pkexec = env::var("NFUA_TASKMGR_PKEXEC")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "pkexec".into());
        let mut cmd = Command::new(&pkexec);
        cmd.arg("env");
        if let Ok(d) = env::var("DISPLAY") {
            cmd.arg(format!("DISPLAY={d}"));
        }
        if let Ok(xa) = env::var("XAUTHORITY") {
            cmd.arg(format!("XAUTHORITY={xa}"));
        }
        cmd.arg(prog)
            .args(rest)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Err(e) = paths::spawn_reaped(&mut cmd) {
            let surf = &xui.surf;
            dialogs::show_notice_dialog(
                conn,
                screen_num,
                win,
                &mut xui.text,
                &xui.pkeys,
                scale,
                light,
                i18n::tr("Create new task"),
                i18n::tr("Could not start task with administrative privileges"),
                &memtools::tr_with(memtools::Str::PkexecFailed, &[("name", trimmed), ("error", &e.to_string())]),
                || {
                    let _ = surf.present(conn, win, gc, depth);
                },
            );
        }
        return;
    }

    if env::var("NFUA_TASKMGR_AUTOMATION").is_ok() {
        return;
    }

    let ok = if !is_url && !std::path::Path::new(&expanded).is_dir() {
        paths::spawn_reaped(Command::new(prog)
            .args(rest)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null()))
            .is_ok()
    } else {
        false
    };
    if !ok {
        let open_target = if is_url || std::path::Path::new(&expanded).exists() {
            expanded.as_str()
        } else {
            prog.as_str()
        };
        if let Err(e) = paths::spawn_reaped(Command::new("xdg-open")
            .arg(open_target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null()))
        {
            let surf = &xui.surf;
            dialogs::show_notice_dialog(
                conn,
                screen_num,
                win,
                &mut xui.text,
                &xui.pkeys,
                scale,
                light,
                i18n::tr("Create new task"),
                i18n::tr("Could not open task"),
                &memtools::tr_with(memtools::Str::CannotOpen, &[("name", trimmed), ("error", &e.to_string())]),
                || {
                    let _ = surf.present(conn, win, gc, depth);
                },
            );
        }
    }
}

fn confirm_and_end_pid(
    xui: &mut XUi,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    pid: u32,
    force: bool,
    tree: bool,
) {
    if pid <= 1 || protected::is_protected(pid) {
        return;
    }
    if cfg.confirm_end_task {
        let pname = tel
            .procs
            .iter()
            .find(|p| p.pid == pid)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| format!("PID {pid}"));
        use memtools::Str;
        let (head_key, body_key) = if tree {
            (Str::EndTreeHeading, Str::EndTreeBody)
        } else if force {
            (Str::ForceKillHeading, Str::ForceKillBody)
        } else {
            (Str::EndHeading, Str::EndBody)
        };
        let pid_s = pid.to_string();
        let heading = memtools::tr_with(head_key, &[("name", &pname)]);
        let body = memtools::tr_with(body_key, &[("name", &pname), ("pid", &pid_s)]);
        let btn = if tree {
            i18n::tr("End process tree")
        } else if force {
            i18n::tr("Force kill")
        } else {
            i18n::tr("End process")
        };
        let conn = &xui.conn;
        let win = xui.win;
        let gc = xui.gc;
        let depth = xui.depth;
        let surf = &xui.surf;
        let ok = dialogs::show_confirm_dialog(
            conn,
            xui.screen_num,
            win,
            &mut xui.text,
            &xui.pkeys,
            xui.scale,
            cfg.effective_light(),
            i18n::tr("Task Manager"),
            &heading,
            &body,
            btn,
            force || tree,
            || {
                let _ = surf.present(conn, win, gc, depth);
            },
        );
        if !ok {
            return;
        }
    }
    if tree {
        kill_process_tree_safe(tel, pid);
    } else {
        end_task_pid(pid, force);
    }
}

const TRIM_PROC_ROOT: &str = "/proc";

/// What Trim must leave alone right now: this user's app trees only, never Task Manager, and
/// never a game of Game Mode or of the scheduler.
fn trim_exclusions(procs: &[trim::ProcRec]) -> (u32, HashSet<u32>) {
    let games = trim::game_pids_now(procs, &paths::runtime_dir(), std::path::Path::new(trim::SCHED_STATE));
    // SAFETY: getuid cannot fail.
    (unsafe { libc::getuid() }, games)
}

/// Apps the `Trim Idle Apps` dialog offers: the five app trees of this user using the most
/// memory, never a protected session process, a game (or its launcher), or this app.
fn trim_candidates(xui: &XUi) -> Vec<trim::Candidate> {
    let proc_root = std::path::Path::new(TRIM_PROC_ROOT);
    let procs = trim::scan_procs(proc_root);
    let windows = xui.query_app_pids();
    let (uid, games) = trim_exclusions(&procs);
    let ex = trim::Exclude {
        uid,
        own_pid: std::process::id(),
        game_pids: &games,
        // Without a window list (no EWMH window manager), the tops of the user's trees count.
        window_pids: (!windows.is_empty()).then_some(&windows),
    };
    trim::select_candidates(&procs, &ex, |pid| trim::read_pss_kb(proc_root, pid), 5)
}

/// Ask one app tree to close the way its X button would: `_NET_CLOSE_WINDOW` for each of its
/// windows that takes `WM_DELETE_WINDOW` (so unsaved work can be saved first), or `SIGTERM`
/// through a process descriptor to its top process when it has no window.
///
/// Everything is checked again first: the process table, the protected list, the games, and that
/// every process is still the one listed (same start time). A window without `WM_DELETE_WINDOW`
/// is never asked: the window manager would disconnect its client, losing unsaved work.
fn close_app_tree(conn: &RustConnection, root: Window, atoms: &XAtoms, net_close: Option<Atom>, c: &trim::Candidate) -> dialogs::TrimClose {
    use dialogs::TrimClose;
    if in_automation_session().is_some() || env::var_os("NFUA_TASKMGR_NO_KILL").is_some() {
        return TrimClose::NotSent;
    }
    let proc_root = std::path::Path::new(TRIM_PROC_ROOT);
    let procs = trim::scan_procs(proc_root);
    let (uid, games) = trim_exclusions(&procs);
    let ex = trim::Exclude { uid, own_pid: std::process::id(), game_pids: &games, window_pids: None };
    let Some(c) = trim::revalidate(c, &procs, &ex) else {
        return TrimClose::Skipped;
    };
    if c.pids.iter().any(|p| *p <= 1 || *p == std::process::id() || protected::is_protected(*p)) {
        return TrimClose::Skipped;
    }
    let wins = windows_for_pids(conn, root, atoms, &c.pids);
    if wins.is_empty() {
        return match trim::terminate_verified(proc_root, c.root_pid, c.starts[0]) {
            Ok(()) => TrimClose::Sent,
            Err(_) => TrimClose::Skipped,
        };
    }
    let Some(net_close) = net_close else {
        return TrimClose::Skipped;
    };
    if request_window_close(conn, root, atoms, net_close, proc_root, &c, &wins) > 0 && conn.flush().is_ok() {
        TrimClose::Sent
    } else {
        TrimClose::Skipped
    }
}

/// `_NET_CLOSE_WINDOW` for each of `wins` that, right before sending, still names a process of
/// `c` (`_NET_WM_PID`), whose process is still the one listed (start time), and that takes
/// `WM_DELETE_WINDOW`. Returns how many requests were queued (the caller flushes).
fn request_window_close(
    conn: &RustConnection,
    root: Window,
    atoms: &XAtoms,
    net_close: Atom,
    proc_root: &std::path::Path,
    c: &trim::Candidate,
    wins: &[(Window, u32)],
) -> usize {
    let mut sent = 0;
    for &(w, pid) in wins {
        let same = c.start_of(pid).is_some_and(|s| trim::read_start(proc_root, pid) == Some(s));
        if !same || !window_pid_is(conn, w, atoms, pid) || !takes_delete_window(conn, w, atoms) {
            continue;
        }
        let ev = ClientMessageEvent::new(32, w, net_close, [x11rb::CURRENT_TIME, 2, 0, 0, 0]);
        if conn
            .send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, ev)
            .is_ok()
        {
            sent += 1;
        }
    }
    sent
}

/// `_NET_WM_PID` of `w` is `pid`.
fn window_pid_is(conn: &RustConnection, w: Window, atoms: &XAtoms, pid: u32) -> bool {
    conn.get_property(false, w, atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32()?.next())
        == Some(pid)
}

/// `WM_PROTOCOLS` of `w` lists `WM_DELETE_WINDOW`.
fn takes_delete_window(conn: &RustConnection, w: Window, atoms: &XAtoms) -> bool {
    conn.get_property(false, w, atoms.wm_protocols, AtomEnum::ATOM, 0, 64)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|mut it| it.any(|a| a == atoms.wm_delete)))
        .unwrap_or(false)
}

/// Performance -> Memory -> `Trim Idle Apps...`.
fn show_trim_apps(xui: &mut XUi, cfg: &TaskMgrConfig, tel: &Telemetry) {
    let cands = trim_candidates(xui);
    let proc_root = std::path::Path::new(TRIM_PROC_ROOT);
    let rows = cands
        .iter()
        .enumerate()
        .map(|(i, c)| dialogs::TrimRow::new(i, trim_app_name(tel, proc_root, c), c.mem_kb))
        .collect();
    let net_close = xui
        .conn
        .intern_atom(false, b"_NET_CLOSE_WINDOW")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom);
    let (conn, root, atoms) = (&xui.conn, xui.root, &xui.atoms);
    let (win, gc, depth, surf) = (xui.win, xui.gc, xui.depth, &xui.surf);
    dialogs::show_trim_dialog(
        conn,
        xui.screen_num,
        win,
        &mut xui.text,
        &xui.pkeys,
        xui.scale,
        cfg.effective_light(),
        rows,
        |i| cands.get(i).map_or(dialogs::TrimClose::NotSent, |c| close_app_tree(conn, root, atoms, net_close, c)),
        |i| cands.get(i).is_some_and(|c| trim_app_alive(proc_root, c)),
        || {
            let _ = surf.present(conn, win, gc, depth);
        },
    );
}

/// The name the Processes tab shows for the app (its `.desktop` Name, or the built-in NFUA app
/// name: `Paint` for `nfua-paint`), in the current language.
fn trim_app_name(tel: &Telemetry, proc_root: &std::path::Path, c: &trim::Candidate) -> String {
    let dir = proc_root.join(c.root_pid.to_string());
    let cmdline = fs::read(dir.join("cmdline"))
        .map(|raw| raw.split(|b| *b == 0).filter(|s| !s.is_empty()).map(String::from_utf8_lossy).collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let exe = fs::read_link(dir.join("exe")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let name = tel.friendly_name(&c.name, &cmdline, &exe);
    i18n::tr_dyn(&name).into_owned()
}

/// Any process of the app is still the one listed (same PID and start time).
fn trim_app_alive(proc_root: &std::path::Path, c: &trim::Candidate) -> bool {
    c.pids.iter().zip(&c.starts).any(|(p, s)| trim::read_start(proc_root, *p) == Some(*s))
}

/// Client-list windows whose `_NET_WM_PID` is one of `pids`, with that PID (property reads pipelined).
fn windows_for_pids(conn: &RustConnection, root: Window, atoms: &XAtoms, pids: &[u32]) -> Vec<(Window, u32)> {
    let wins: Vec<Window> = conn
        .get_property(false, root, atoms.net_client_list, AtomEnum::WINDOW, 0, 256)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default();
    let cookies: Vec<_> = wins
        .iter()
        .map(|&w| (w, conn.get_property(false, w, atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1).ok()))
        .collect();
    cookies
        .into_iter()
        .filter_map(|(w, c)| {
            let pid = c?.reply().ok()?.value32()?.next()?;
            pids.contains(&pid).then_some((w, pid))
        })
        .collect()
}

fn confirm_and_end_selected(xui: &mut XUi, tel: &Telemetry, cfg: &TaskMgrConfig, ui: &UiState) {
    if !ui.has_visible_selected_task() {
        return;
    }
    if let Some(pid) = ui.visible_selected_pid() {
        confirm_and_end_pid(xui, tel, cfg, pid, false, false);
    } else if let Some(key) = ui.visible_selected_proc_key().map(str::to_string) {
        if let Some(g) = tel.groups.iter().find(|g| g.key == key) {
            if cfg.confirm_end_task {
                let conn = &xui.conn;
                let win = xui.win;
                let gc = xui.gc;
                let depth = xui.depth;
                let surf = &xui.surf;
                let ok = dialogs::show_confirm_dialog(
                    conn,
                    xui.screen_num,
                    win,
                    &mut xui.text,
                    &xui.pkeys,
                    xui.scale,
                    cfg.effective_light(),
                    i18n::tr("Task Manager"),
                    &memtools::tr_with(memtools::Str::EndHeading, &[("name", &g.display_name)]),
                    &memtools::tr_with(
                        memtools::Str::EndGroupBody,
                        &[("count", &g.children.len().to_string()), ("name", &g.display_name)],
                    ),
                    i18n::tr("End task"),
                    false,
                    || {
                        let _ = surf.present(conn, win, gc, depth);
                    },
                );
                if !ok {
                    return;
                }
            }
            for c in &g.children {
                end_task_pid(c.pid, false);
            }
        }
    }
}

fn build_options_menu(cfg: &TaskMgrConfig) -> Vec<MenuItem> {
    let chk = |on: bool| if on { MenuMark::Check } else { MenuMark::None };
    let rad = |on: bool| if on { MenuMark::Radio } else { MenuMark::None };
    vec![
        MenuItem::action("always_on_top", i18n::tr("Always on top")).with_mark(chk(cfg.always_on_top)),
        MenuItem::action("minimize_on_use", i18n::tr("Minimize on use")).with_mark(chk(cfg.minimize_on_use)),
        MenuItem::action("hide_when_minimized", i18n::tr("Hide when minimized")).with_mark(chk(cfg.hide_when_minimized)),
        MenuItem::Separator,
        MenuItem::action("tray_icon", i18n::tr("Show tray icon with CPU graph")).with_mark(chk(cfg.tray_icon)),
        MenuItem::action("keep_running", i18n::tr("Keep running in the background (instant open)")).with_mark(chk(cfg.keep_running)),
        MenuItem::action("record_app_history", i18n::tr("Record app history")).with_mark(chk(cfg.record_app_history)),
        MenuItem::action("confirm_end_task", i18n::tr("Always ask before ending a task")).with_mark(chk(cfg.confirm_end_task)),
        MenuItem::Separator,
        MenuItem::submenu(
            i18n::tr("Theme"),
            vec![
                MenuItem::action("theme_follow", i18n::tr("Follow the shell (default)")).with_mark(rad(cfg.theme_mode == "follow")),
                MenuItem::action("theme_dark", i18n::tr("Dark")).with_mark(rad(cfg.theme_mode == "dark")),
                MenuItem::action("theme_light", i18n::tr("Light")).with_mark(rad(cfg.theme_mode == "light")),
            ],
        ),
        MenuItem::submenu(
            i18n::tr("Style"),
            vec![
                MenuItem::action("style_follow", i18n::tr("Follow the shell (default)")).with_mark(rad(cfg.ui_style_mode == "follow")),
                MenuItem::action("style_classic", i18n::tr("Classic (Sharp corners)")).with_mark(rad(cfg.ui_style_mode == "classic")),
                MenuItem::action("style_modern", i18n::tr("Modern (Rounded)")).with_mark(rad(cfg.ui_style_mode == "modern")),
            ],
        ),
        MenuItem::submenu(
            i18n::tr("Font"),
            vec![
                MenuItem::action("font_shell", i18n::tr("Shell font (Arial)")).with_mark(rad(cfg.font_family.is_empty())),
                MenuItem::action("font_lib", "Liberation Sans").with_mark(rad(cfg.font_family == "Liberation Sans")),
            ],
        ),
        MenuItem::submenu(
            i18n::tr("Text size"),
            vec![
                MenuItem::action("fsize_9", i18n::tr("Small (9 pt)")).with_mark(rad((cfg.font_pt - 9.0).abs() < 0.2)),
                MenuItem::action("fsize_105", i18n::tr("Medium (10.5 pt)")).with_mark(rad((cfg.font_pt - 10.5).abs() < 0.2)),
                MenuItem::action("fsize_12", i18n::tr("Large (12 pt)")).with_mark(rad((cfg.font_pt - 12.0).abs() < 0.2)),
            ],
        ),
        MenuItem::submenu(
            i18n::tr("Network units"),
            vec![
                MenuItem::action("net_0", i18n::tr("Kbps / Mbps (automatic)")).with_mark(rad(cfg.net_unit == 0)),
                MenuItem::action("net_1", i18n::tr("KB/s / MB/s (automatic)")).with_mark(rad(cfg.net_unit == 1)),
                MenuItem::action("net_2", i18n::tr("Kbps")).with_mark(rad(cfg.net_unit == 2)),
                MenuItem::action("net_3", i18n::tr("Mbps")).with_mark(rad(cfg.net_unit == 3)),
                MenuItem::action("net_4", i18n::tr("KB/s")).with_mark(rad(cfg.net_unit == 4)),
                MenuItem::action("net_5", i18n::tr("MB/s")).with_mark(rad(cfg.net_unit == 5)),
            ],
        ),
        MenuItem::Separator,
        MenuItem::submenu(
            i18n::tr("Set default tab"),
            vec![
                MenuItem::action("deftab_", i18n::tr("Last used")).with_mark(rad(cfg.default_tab.is_empty())),
                MenuItem::action("deftab_processes", i18n::tr("Processes")).with_mark(rad(cfg.default_tab == "processes")),
                MenuItem::action("deftab_performance", i18n::tr("Performance")).with_mark(rad(cfg.default_tab == "performance")),
                MenuItem::action("deftab_history", i18n::tr("App history")).with_mark(rad(cfg.default_tab == "history")),
                MenuItem::action("deftab_startup", i18n::tr("Startup")).with_mark(rad(cfg.default_tab == "startup")),
                MenuItem::action("deftab_users", i18n::tr("Users")).with_mark(rad(cfg.default_tab == "users")),
                MenuItem::action("deftab_details", i18n::tr("Details")).with_mark(rad(cfg.default_tab == "details")),
                MenuItem::action("deftab_services", i18n::tr("Services")).with_mark(rad(cfg.default_tab == "services")),
            ],
        ),
    ]
}

fn query_app_pids_raw(
    conn: &RustConnection,
    root: Window,
    atoms: &XAtoms,
    mapped: bool,
) -> HashSet<u32> {
    let mut set = HashSet::new();
    let my_pid = std::process::id();
    // Two round trips per tick regardless of the window count: the client list, then ALL
    // per-window property requests pipelined (a blocking reply per property and window used
    // to wake this thread 1 + 3 * windows times every telemetry tick).
    let wins: Vec<Window> = conn
        .get_property(false, root, atoms.net_client_list, AtomEnum::WINDOW, 0, 256)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default();
    let cookies: Vec<_> = wins
        .iter()
        .map(|&w| {
            (
                conn.get_property(false, w, atoms.net_wm_window_type, AtomEnum::ATOM, 0, 8).ok(),
                conn.get_property(false, w, atoms.net_wm_state, AtomEnum::ATOM, 0, 16).ok(),
                conn.get_property(false, w, atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1).ok(),
            )
        })
        .collect();
    for (tc, sc, pc) in cookies {
        let first_ty = tc
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()));
        let skip_taskbar = sc
            .and_then(|c| c.reply().ok())
            .map(|r| r.value32().is_some_and(|mut it| it.any(|a| a == atoms.net_wm_state_skip_taskbar)))
            .unwrap_or(false);
        let pid = pc
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()));
        if app_window_counts(
            first_ty,
            skip_taskbar,
            atoms.net_wm_window_type_normal,
            atoms.net_wm_window_type_dialog,
        ) {
            if let Some(pid) = pid.filter(|&p| p > 1) {
                set.insert(pid);
            }
        }
    }
    include_self_if_mapped(&mut set, mapped, my_pid);
    set
}

/// A client-list window counts as an app window when it is untyped or a normal / dialog
/// window, and is not flagged skip-taskbar.
fn app_window_counts(first_type: Option<u32>, skip_taskbar: bool, normal: u32, dialog: u32) -> bool {
    first_type.is_none_or(|t| t == normal || t == dialog) && !skip_taskbar
}

#[allow(clippy::too_many_arguments)]
fn tick_live_host_during_popup(
    conn: &RustConnection,
    root: Window,
    win: Window,
    gc: u32,
    depth: u8,
    scale: f32,
    width: u32,
    height: u32,
    atoms: &XAtoms,
    mapped: bool,
    surf: &mut ShmSurface,
    hits: &mut Vec<HitRect>,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &mut Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    last_tick: &mut Instant,
    tray_handle: &mut Option<TrayHandle>,
) {
    if cfg.speed == 3 {
        return;
    }
    let tick_iv = Duration::from_millis(cfg.interval_ms());
    if last_tick.elapsed() < tick_iv {
        return;
    }
    *last_tick = Instant::now();
    let ap = query_app_pids_raw(conn, root, atoms, mapped);
    tel.sample_sys(true, Some(&ap));
    let w = width.max(160);
    let h = height.max(110);
    surf.ensure_size(conn, w, h);
    let pal = TmPalette::current(cfg.effective_light());
    render_frame_into(surf, text, icons, tel, cfg, ui, &pal, scale, hits);
    let _ = surf.present(conn, win, gc, depth);
    let _ = conn.flush();
    if let Some(ref mut tr) = tray_handle {
        let samples = tel.cpu_hist.slice_last(32);
        tr.update(tel.cpu_pct, &samples, &tray_tooltip(tel));
    }
}

#[allow(clippy::too_many_arguments)]
fn show_menu_on_xui(
    xui: &mut XUi,
    items: &[MenuItem],
    root_x: i32,
    root_y: i32,
    tel: &mut Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    last_tick: &mut Instant,
    tray_handle: &mut Option<TrayHandle>,
) -> Option<String> {
    let light = cfg.effective_light();
    let conn = &xui.conn;
    let screen_num = xui.screen_num;
    let win = xui.win;
    let root = xui.root;
    let gc = xui.gc;
    let depth = xui.depth;
    let scale = xui.scale;
    let width = xui.width;
    let height = xui.height;
    let atoms = &xui.atoms;
    let mapped = xui.mapped;
    let surf = &mut xui.surf;
    let hits = &mut xui.hits;
    let mut on_host_event = |ev: PopupHostEvent, text: &mut TextEngine, icons: &mut IconLoader| {
        match ev {
            PopupHostEvent::Expose => {
                let _ = surf.present(conn, win, gc, depth);
                let _ = conn.flush();
            }
            PopupHostEvent::Tick => {
                tick_live_host_during_popup(
                    conn,
                    root,
                    win,
                    gc,
                    depth,
                    scale,
                    width,
                    height,
                    atoms,
                    mapped,
                    surf,
                    hits,
                    text,
                    icons,
                    tel,
                    cfg,
                    ui,
                    last_tick,
                    tray_handle,
                );
            }
        }
    };
    show_popup_with_tick(
        conn,
        screen_num,
        &mut xui.text,
        &mut xui.icons,
        items,
        root_x,
        root_y,
        scale,
        Some(Duration::from_secs(30)),
        Some(light),
        Some(&mut on_host_event),
    )
}

fn copy_text_to_clipboard(text: &str) {
    if text.is_empty() {
        return;
    }
    let payload = text.to_string();
    let _ = std::thread::Builder::new()
        .name("nfua-taskmgr-clip".into())
        .spawn(move || {
            if let Ok(mut child) = Command::new("xclip")
                .args(["-selection", "clipboard"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    use std::io::Write;
                    let _ = stdin.write_all(payload.as_bytes());
                }
                let _ = child.wait();
            }
        });
}

fn kill_process_tree_safe(tel: &Telemetry, root_pid: u32) {
    let my_pid = std::process::id();
    if root_pid <= 1 || root_pid == my_pid || protected::is_protected(root_pid) {
        return;
    }
    let mut stack = vec![root_pid];
    let mut to_kill = Vec::new();
    let mut seen = HashSet::new();
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) || pid == my_pid || pid <= 1 {
            continue;
        }
        to_kill.push(pid);
        for p in &tel.procs {
            if p.ppid == pid {
                stack.push(p.pid);
            }
        }
    }
    for pid in to_kill.into_iter().rev() {
        kill_pid_safe(pid, false);
    }
}

fn set_priority_safe(pid: u32, nice: i32) {
    if pid <= 1 || pid == std::process::id() || protected::is_protected(pid) {
        return;
    }
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, nice);
    }
}

/// `start` / `stop` / `restart` as the service messages put it in the active language.
fn service_verb(verb: &str) -> &'static str {
    use memtools::Str;
    memtools::tr(match verb {
        "start" => Str::VerbStart,
        "stop" => Str::VerbStop,
        _ => Str::VerbRestart,
    })
}

fn service_control_dbus(unit_short: &str, group: &str, verb: &str) -> Result<(), String> {
    let is_user = group.eq_ignore_ascii_case("user");
    let unit = if unit_short.ends_with(".service") {
        unit_short.to_string()
    } else {
        format!("{unit_short}.service")
    };
    if !is_user {
        if let Some(marker) = in_automation_session() {
            return Err(memtools::tr_with(memtools::Str::ServiceBlocked, &[("marker", marker)]));
        }
    }
    let method = match verb {
        "start" => "StartUnit",
        "stop" => "StopUnit",
        "restart" => "RestartUnit",
        _ => return Err(format!("Unknown service action: {verb}")),
    };
    let verb_ui = service_verb(verb);
    if is_user {
        let conn = crate::bus::session()
            .map_err(|e| memtools::tr_with(memtools::Str::SessionBusFailed, &[("error", &e.to_string())]))?;
        return conn
            .call_method(
                Some("org.freedesktop.systemd1"),
                "/org/freedesktop/systemd1",
                Some("org.freedesktop.systemd1.Manager"),
                method,
                &(unit.as_str(), "replace"),
            )
            .map(|_| ())
            .map_err(|e| memtools::tr_with(memtools::Str::ServiceCallFailed, &[("verb", verb_ui), ("name", &unit), ("error", &e.to_string())]));
    }
    let conn = crate::bus::system()
        .map_err(|e| memtools::tr_with(memtools::Str::SystemBusFailed, &[("error", &e.to_string())]))?;
    let proxy = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(&conn)
        .destination("org.freedesktop.systemd1")
        .map_err(|e| e.to_string())?
        .path("/org/freedesktop/systemd1")
        .map_err(|e| e.to_string())?
        .interface("org.freedesktop.systemd1.Manager")
        .map_err(|e| e.to_string())?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .map_err(|e| e.to_string())?;
    proxy
        .call_with_flags::<_, _, zbus::zvariant::OwnedObjectPath>(
            method,
            zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
            &(unit.as_str(), "replace"),
        )
        .map(|_| ())
        .map_err(|e| {
            let s = e.to_string();
            if s.contains("InteractiveAuthenticationRequired") || s.contains("AccessDenied") {
                memtools::tr_with(memtools::Str::ServiceAuthFailed, &[("verb", verb_ui), ("name", &unit)])
            } else {
                memtools::tr_with(memtools::Str::ServiceCallFailed, &[("verb", verb_ui), ("name", &unit), ("error", &s)])
            }
        })
}

#[derive(Debug, Clone)]
enum DeferredCtx {
    Proc { rx: i32, ry: i32, pid: u32, group_key: Option<String> },
    Detail { rx: i32, ry: i32, pid: u32 },
    Service { rx: i32, ry: i32, idx: usize },
    AppHist { rx: i32, ry: i32, key: String, name: String },
    Startup { rx: i32, ry: i32, idx: usize },
    User { rx: i32, ry: i32, uid: u32, group_key: Option<String>, pid: Option<u32> },
    PerfSide { rx: i32, ry: i32 },
    PerfGraph { rx: i32, ry: i32 },
    GpuGraph { rx: i32, ry: i32, slot: usize },
    ColHeader { rx: i32, ry: i32, tab: TableKind, col: Option<usize> },
}

fn sort_col_index(tab: TableKind, sc: SortCol) -> Option<usize> {
    match tab {
        TableKind::Processes => match sc {
            SortCol::Name => Some(0),
            SortCol::Status => Some(1),
            SortCol::Cpu => Some(2),
            SortCol::Memory => Some(3),
            SortCol::Disk => Some(4),
            SortCol::Network => Some(5),
            SortCol::Gpu => Some(6),
            _ => None,
        },
        TableKind::Users => match sc {
            SortCol::Name => Some(0),
            SortCol::Status => Some(1),
            SortCol::Cpu => Some(2),
            SortCol::Memory => Some(3),
            SortCol::Disk => Some(4),
            SortCol::Network => Some(5),
            _ => None,
        },
        TableKind::Details => match sc {
            SortCol::Name => Some(0),
            SortCol::Pid => Some(1),
            SortCol::Status => Some(2),
            SortCol::User => Some(3),
            SortCol::Cpu => Some(4),
            SortCol::Memory => Some(5),
            _ => None,
        },
        _ => None,
    }
}

struct ColDrag {
    tab: TableKind,
    col: usize,
    start_x_px: i32,
    start_w_log: i32,
    tw_log: i32,
    moved: bool,
}

/// Exact C++ `PerformanceTab::summaryListSize()` (`tab_perf.cpp:1885`, `mainwindow.cpp:728`):
/// tight width `250` (or `188` when graphs hidden) and tight height `n_cards * card_h + 12`,
/// clamped cleanly to `(work_area_height_logical - 80)`!
pub fn compute_summary_logical_size(n_cards: usize, show_graphs: bool, work_h_logical: i32) -> (i32, i32) {
    let w = if show_graphs { 250 } else { 188 };
    let card_h = if show_graphs { 62 } else { 44 };
    let want_h = (n_cards.max(1) as i32) * card_h + 12;
    let room = (work_h_logical - 80).max(180);
    (w, want_h.min(room))
}

fn set_summary_mode(
    xui: &mut XUi,
    ui: &mut UiState,
    tel: &Telemetry,
    saved_geom: &mut Option<(i32, i32, u32, u32)>,
    new_mode: u8,
) {
    if ui.summary_mode == new_mode {
        return;
    }
    let old_mode = ui.summary_mode;
    ui.summary_mode = new_mode;
    if new_mode == 1 {
        if old_mode == 0 {
            *saved_geom = Some(xui.query_outer_geometry());
        }
        let n_cards = ui.perf_card_ids.len().max(tel.perf_card_count());
        let (_, _, _, wa_h) = xui.work_area();
        let wa_h_log = ((wa_h as f32) / xui.scale.max(0.5)).round() as i32;
        let (sw, sh) = compute_summary_logical_size(n_cards, ui.show_side_graphs, wa_h_log);
        xui.resize_logical(sw, sh);
    } else if new_mode == 0 && old_mode == 1 {
        if let Some((gx, gy, gw, gh)) = saved_geom.take() {
            xui.set_geometry_px(gx, gy, gw, gh);
        } else {
            xui.resize_logical(WIN_W_LOGICAL, WIN_H_LOGICAL);
        }
    }
}

fn toggle_summary_view(
    xui: &mut XUi,
    ui: &mut UiState,
    tel: &Telemetry,
    saved_geom: &mut Option<(i32, i32, u32, u32)>,
) {
    let want = if ui.summary_mode == 1 { 0 } else { 1 };
    set_summary_mode(xui, ui, tel, saved_geom, want);
}

fn toggle_graph_summary_view(
    xui: &mut XUi,
    ui: &mut UiState,
    tel: &Telemetry,
    saved_geom: &mut Option<(i32, i32, u32, u32)>,
) {
    let want = if ui.summary_mode == 2 { 0 } else { 2 };
    set_summary_mode(xui, ui, tel, saved_geom, want);
}

fn open_affinity_modal(xui: &mut XUi, tel: &Telemetry, cfg: &TaskMgrConfig, pid: u32) {
    let name = tel
        .procs
        .iter()
        .find(|p| p.pid == pid)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| format!("PID {pid}"));
    let conn = &xui.conn;
    let screen_num = xui.screen_num;
    let win = xui.win;
    let gc = xui.gc;
    let depth = xui.depth;
    let scale = xui.scale;
    let surf = &xui.surf;
    let pkeys = &xui.pkeys;
    dialogs::show_affinity_dialog(
        conn,
        screen_num,
        win,
        pkeys,
        &mut xui.text,
        scale,
        cfg.effective_light(),
        pid,
        &name,
        tel.cpu_meta.logical as usize,
        || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        },
    );
}

fn open_properties_modal(xui: &mut XUi, tel: &Telemetry, cfg: &TaskMgrConfig, pid: u32) {
    let Some(info) = read_process_details(pid, &tel.procs, tel.cpu_meta.logical as usize) else {
        return;
    };
    let conn = &xui.conn;
    let screen_num = xui.screen_num;
    let win = xui.win;
    let gc = xui.gc;
    let depth = xui.depth;
    let scale = xui.scale;
    let surf = &xui.surf;
    let pkeys = &xui.pkeys;
    dialogs::show_properties_dialog(
        conn,
        screen_num,
        win,
        pkeys,
        &mut xui.text,
        scale,
        cfg.effective_light(),
        &info,
        || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        },
    );
}

fn build_span_items(cur_span: usize, prefix: &str) -> Vec<MenuItem> {
    let rad = |b: bool| if b { MenuMark::Radio } else { MenuMark::None };
    [
        (60usize, "60 seconds"),
        (120, "2 minutes"),
        (300, "5 minutes"),
        (900, "15 minutes"),
        (1800, "30 minutes"),
    ]
    .into_iter()
    .map(|(n, lbl)| MenuItem::action(format!("{prefix}{n}"), i18n::tr(lbl)).with_mark(rad(cur_span == n)))
    .collect()
}

fn build_gpu_slot_items(cfg: &TaskMgrConfig, slot_idx: usize, video_unsplit: bool) -> Vec<MenuItem> {
    let slots = cfg.normalized_gpu_slots();
    let cur = slots.get(slot_idx).map(|s| s.as_str()).unwrap_or("3d");
    ALL_GPU_METRIC_IDS
        .iter()
        .map(|&id| {
            MenuItem::action(
                format!("gmetric_{id}"),
                i18n::tr(gpu_metric_label_for(id, video_unsplit)),
            )
            .with_mark(if cur == id { MenuMark::Radio } else { MenuMark::None })
            .with_enabled(true)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn show_gpu_slot_menu(
    xui: &mut XUi,
    slot_idx: usize,
    anchor_x: i32,
    anchor_y: i32,
    tel: &mut Telemetry,
    cfg: &mut TaskMgrConfig,
    ui: &mut UiState,
    video_unsplit: bool,
    last_tick: &mut Instant,
    tray_handle: &mut Option<TrayHandle>,
) {
    let items = build_gpu_slot_items(cfg, slot_idx, video_unsplit);
    let (rx, ry) = xui.translate_to_root(anchor_x as i16, anchor_y as i16);
    if let Some(act) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
        if let Some(mid) = act.strip_prefix("gmetric_") {
            if cfg.set_gpu_slot(slot_idx, mid) {
                cfg.save();
            }
        }
    }
}

fn build_top_menu_items(menu_idx: usize, cfg: &TaskMgrConfig, ui: &UiState) -> Vec<MenuItem> {
    match menu_idx {
        0 => vec![
            MenuItem::action("run_new", i18n::tr("Run new task")),
            MenuItem::Separator,
            MenuItem::action("exit", i18n::tr("Exit")),
        ],
        1 => build_options_menu(cfg),
        _ => vec![
            MenuItem::action("refresh", i18n::tr("Refresh now")).with_shortcut("F5"),
            MenuItem::submenu(
                i18n::tr("Update speed"),
                vec![
                    MenuItem::action("speed_4", i18n::tr("Ultra High (0.1s)")).with_mark(if cfg.speed == 4 { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("speed_0", i18n::tr("High (0.5s)")).with_mark(if cfg.speed == 0 { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("speed_1", i18n::tr("Normal (1s)")).with_mark(if cfg.speed == 1 { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("speed_2", i18n::tr("Low (2s)")).with_mark(if cfg.speed == 2 { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("speed_3", i18n::tr("Paused")).with_mark(if cfg.speed == 3 { MenuMark::Radio } else { MenuMark::None }),
                ],
            ),
            MenuItem::submenu(i18n::tr("Graph time span"), build_span_items(cfg.span, "span_")),
            MenuItem::Separator,
            MenuItem::action("summary_view", i18n::tr("Summary view")).with_mark(if ui.summary_mode == 1 { MenuMark::Check } else { MenuMark::None }),
            MenuItem::action("group_by_type", i18n::tr("Group by type")).with_mark(if cfg.group_by_type { MenuMark::Check } else { MenuMark::None }),
            MenuItem::action("expand_all", i18n::tr("Expand all")),
            MenuItem::action("collapse_all", i18n::tr("Collapse all")),
        ],
    }
}

/// Seamless menubar dropdown loop: flying over `File` / `Options` / `View` immediately switches
/// menus with zero extra clicks via `show_menubar_menu_with_tick` while live graphs keep updating!
#[allow(clippy::too_many_arguments)]
fn show_top_menu(
    xui: &mut XUi,
    initial_idx: usize,
    anchor_x: i32,
    anchor_y: i32,
    cfg: &mut TaskMgrConfig,
    ui: &mut UiState,
    tel: &mut Telemetry,
    saved_geom: &mut Option<(i32, i32, u32, u32)>,
    quit_flag: &mut bool,
    last_tick: &mut Instant,
    tray_handle: &mut Option<TrayHandle>,
) -> bool {
    // Collect root-space rects of `HitTarget::Menu(0..3)` (`File`, `Options`, `View`)
    let mut menubar_rects = vec![(0i32, 0i32, 0i32, 0i32); 3];
    for h in &xui.hits {
        if let HitTarget::Menu(idx) = h.target {
            if idx < menubar_rects.len() {
                let (rx, ry) = xui.translate_to_root(h.x as i16, h.y as i16);
                menubar_rects[idx] = (rx, ry, h.w, h.h);
            }
        }
    }

    let mut cur_idx = initial_idx.min(2);
    let mut picked: Option<String> = None;
    loop {
        ui.active_top_menu = Some(cur_idx);
        xui.paint(tel, cfg, ui);
        let items = build_top_menu_items(cur_idx, cfg, ui);
        let (rx, ry) = if let Some(&(mx, my, mw, mh)) = menubar_rects.get(cur_idx) {
            if mw > 0 && mh > 0 {
                (mx, my + mh)
            } else {
                xui.translate_to_root(anchor_x as i16, anchor_y as i16)
            }
        } else {
            xui.translate_to_root(anchor_x as i16, anchor_y as i16)
        };

        let light = cfg.effective_light();
        let outcome = {
            let conn = &xui.conn;
            let screen_num = xui.screen_num;
            let win = xui.win;
            let root = xui.root;
            let gc = xui.gc;
            let depth = xui.depth;
            let scale = xui.scale;
            let width = xui.width;
            let height = xui.height;
            let atoms = &xui.atoms;
            let mapped = xui.mapped;
            let surf = &mut xui.surf;
            let hits = &mut xui.hits;
            let mut on_host_event = |ev: PopupHostEvent, text: &mut TextEngine, icons: &mut IconLoader| {
                match ev {
                    PopupHostEvent::Expose => {
                        let _ = surf.present(conn, win, gc, depth);
                        let _ = conn.flush();
                    }
                    PopupHostEvent::Tick => {
                        tick_live_host_during_popup(
                            conn,
                            root,
                            win,
                            gc,
                            depth,
                            scale,
                            width,
                            height,
                            atoms,
                            mapped,
                            surf,
                            hits,
                            text,
                            icons,
                            tel,
                            cfg,
                            ui,
                            last_tick,
                            tray_handle,
                        );
                    }
                }
            };
            show_menubar_menu_with_tick(
                conn,
                screen_num,
                &mut xui.text,
                &mut xui.icons,
                &items,
                rx,
                ry,
                scale,
                Some(Duration::from_secs(30)),
                Some(light),
                Some(&mut on_host_event),
                &menubar_rects,
                cur_idx,
            )
        };
        match outcome {
            MenuOutcome::SwitchMenu(next_idx) if next_idx < 3 && next_idx != cur_idx => {
                cur_idx = next_idx;
                continue;
            }
            MenuOutcome::Picked(id) => {
                picked = Some(id);
                break;
            }
            _ => break,
        }
    }
    ui.active_top_menu = None;
    let Some(act) = picked else { return true };
    match act.as_str() {
        "run_new" => {
            let conn = &xui.conn;
            let win = xui.win;
            let gc = xui.gc;
            let depth = xui.depth;
            let scale = xui.scale;
            let screen_num = xui.screen_num;
            let light = cfg.effective_light();
            let chosen = {
                let surf = &xui.surf;
                dialogs::show_run_task_dialog(
                    conn,
                    screen_num,
                    win,
                    &mut xui.text,
                    &xui.pkeys,
                    scale,
                    light,
                    || {
                        let _ = surf.present(conn, win, gc, depth);
                    },
                )
            };
            if let Some((cmd_text, as_admin)) = chosen {
                execute_run_new_task(xui, cfg, &cmd_text, as_admin);
            }
        }
        "exit" => *quit_flag = true,
        "always_on_top" => {
            cfg.always_on_top = !cfg.always_on_top;
            xui.apply_always_on_top(cfg.always_on_top);
            cfg.save();
        }
        "minimize_on_use" => { cfg.minimize_on_use = !cfg.minimize_on_use; cfg.save(); }
        "hide_when_minimized" => { cfg.hide_when_minimized = !cfg.hide_when_minimized; cfg.save(); }
        "tray_icon" => { cfg.tray_icon = !cfg.tray_icon; cfg.save(); }
        "keep_running" => { cfg.keep_running = !cfg.keep_running; cfg.save(); }
        "record_app_history" => {
            cfg.record_app_history = !cfg.record_app_history;
            tel.record_app_history = cfg.record_app_history;
            cfg.save();
        }
        "confirm_end_task" => { cfg.confirm_end_task = !cfg.confirm_end_task; cfg.save(); }
        "theme_follow" => { cfg.theme_mode = "follow".into(); cfg.save(); }
        "theme_dark" => { cfg.theme_mode = "dark".into(); cfg.save(); }
        "theme_light" => { cfg.theme_mode = "light".into(); cfg.save(); }
        "style_follow" => {
            cfg.ui_style_mode = "follow".into();
            theme_tm::refresh_ui_style_for(&cfg.ui_style_mode);
            cfg.save();
        }
        "style_classic" => {
            cfg.ui_style_mode = "classic".into();
            theme_tm::refresh_ui_style_for(&cfg.ui_style_mode);
            cfg.save();
        }
        "style_modern" => {
            cfg.ui_style_mode = "modern".into();
            theme_tm::refresh_ui_style_for(&cfg.ui_style_mode);
            cfg.save();
        }
        "font_shell" => {
            cfg.font_family.clear();
            xui.apply_font_family(&cfg.font_family);
            cfg.save();
        }
        "font_lib" => {
            cfg.font_family = "Liberation Sans".into();
            xui.apply_font_family(&cfg.font_family);
            cfg.save();
        }
        "fsize_9" => { cfg.font_pt = 9.0; cfg.save(); }
        "fsize_105" => { cfg.font_pt = 10.5; cfg.save(); }
        "fsize_12" => { cfg.font_pt = 12.0; cfg.save(); }
        "net_0" => { cfg.net_unit = 0; cfg.save(); }
        "net_1" => { cfg.net_unit = 1; cfg.save(); }
        "net_2" => { cfg.net_unit = 2; cfg.save(); }
        "net_3" => { cfg.net_unit = 3; cfg.save(); }
        "net_4" => { cfg.net_unit = 4; cfg.save(); }
        "net_5" => { cfg.net_unit = 5; cfg.save(); }
        s if s.starts_with("deftab_") => {
            cfg.default_tab = s.trim_start_matches("deftab_").to_string();
            cfg.save();
        }
        "refresh" => {
            let ap = xui.query_app_pids();
            tel.sample_sys(true, Some(&ap));
        }
        "speed_4" => { cfg.set_speed(4); cfg.save(); }
        "speed_0" => { cfg.set_speed(0); cfg.save(); }
        "speed_1" => { cfg.set_speed(1); cfg.save(); }
        "speed_2" => { cfg.set_speed(2); cfg.save(); }
        "speed_3" => { cfg.set_speed(3); cfg.save(); }
        s if s.starts_with("span_") => {
            if let Ok(n) = s.trim_start_matches("span_").parse::<usize>() {
                cfg.span = normalize_span(n);
                cfg.save();
            }
        }
        "summary_view" => {
            ui.tab = MainTab::Performance;
            toggle_summary_view(xui, ui, tel, saved_geom);
        }
        "group_by_type" => { cfg.group_by_type = !cfg.group_by_type; cfg.save(); }
        "expand_all" => {
            ui.apps_expanded = true;
            ui.bg_expanded = true;
            ui.sys_expanded = true;
            ui.collapsed_pids.clear();
            for g in &tel.groups {
                if g.children.len() > 1 {
                    ui.expanded_groups.insert(g.key.clone());
                }
            }
        }
        "collapse_all" => {
            ui.collapse_all_groups();
        }
        _ => {}
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn show_span_menu(
    xui: &mut XUi,
    ax: i32,
    ay: i32,
    tel: &mut Telemetry,
    cfg: &mut TaskMgrConfig,
    ui: &mut UiState,
    last_tick: &mut Instant,
    tray_handle: &mut Option<TrayHandle>,
) {
    let items = build_span_items(cfg.span, "");
    let (rx, ry) = xui.translate_to_root(ax as i16, (ay - 120).max(0) as i16);
    if let Some(v) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
        if let Ok(n) = v.parse::<usize>() {
            cfg.span = normalize_span(n);
            cfg.save();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn show_speed_menu(
    xui: &mut XUi,
    ax: i32,
    ay: i32,
    tel: &mut Telemetry,
    cfg: &mut TaskMgrConfig,
    ui: &mut UiState,
    last_tick: &mut Instant,
    tray_handle: &mut Option<TrayHandle>,
) {
    let items = vec![
        MenuItem::action("4", i18n::tr("Ultra High (10x / 0.1s)")).with_mark(if cfg.speed == 4 { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("0", i18n::tr("High (2x / 0.5s)")).with_mark(if cfg.speed == 0 { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("1", i18n::tr("Normal (1x / 1s)")).with_mark(if cfg.speed == 1 { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("2", i18n::tr("Low (2s)")).with_mark(if cfg.speed == 2 { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("3", i18n::tr("Paused")).with_mark(if cfg.speed == 3 { MenuMark::Radio } else { MenuMark::None }),
    ];
    let (rx, ry) = xui.translate_to_root(ax as i16, (ay - 125).max(0) as i16);
    if let Some(v) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
        if let Ok(n) = v.parse::<usize>() {
            cfg.set_speed(n);
            cfg.save();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn show_tab_context_menu(
    xui: &mut XUi,
    ctx: DeferredCtx,
    tel: &mut Telemetry,
    cfg: &mut TaskMgrConfig,
    ui: &mut UiState,
    saved_geom: &mut Option<(i32, i32, u32, u32)>,
    last_tick: &mut Instant,
    tray_handle: &mut Option<TrayHandle>,
) {
    let light = cfg.effective_light();
    match ctx {
        DeferredCtx::Proc { rx, ry, pid, group_key } => {
            let prot = protected::is_protected(pid);
            let proc_opt = tel.procs.iter().find(|p| p.pid == pid).cloned();
            let cur_prio = proc_opt.as_ref().map(|p| p.priority.as_str()).unwrap_or("Normal");
            let is_stopped = proc_opt.as_ref().is_some_and(|p| p.status.eq_ignore_ascii_case("Suspended"));
            let rad = |b: bool| if b { MenuMark::Radio } else { MenuMark::None };
            let grp_pids: Vec<u32> = group_key
                .as_ref()
                .and_then(|k| tel.groups.iter().find(|g| &g.key == k))
                .map(|g| g.children.iter().map(|c| c.pid).collect())
                .unwrap_or_else(|| vec![pid]);
            let win_ids = xui.find_windows_for_pids(&grp_pids);
            let has_win = !win_ids.is_empty();
            let restart_key = proc_opt
                .as_ref()
                .and_then(|p| shell_restart_name(&p.name, &p.cmdline));
            let can_expand = group_key
                .as_ref()
                .and_then(|k| tel.groups.iter().find(|g| &g.key == k))
                .is_some_and(|g| g.children.len() > 1);
            let mut items = Vec::new();
            if can_expand {
                let is_exp = group_key.as_ref().is_some_and(|k| ui.expanded_groups.contains(k));
                items.push(MenuItem::action("toggle_expand", if is_exp { i18n::tr("Collapse") } else { i18n::tr("Expand") }));
                items.push(MenuItem::Separator);
            }
            if has_win {
                items.push(MenuItem::action("switch_to", i18n::tr("Switch to")));
                items.push(MenuItem::action("bring_front", i18n::tr("Bring to front")));
                items.push(MenuItem::action("win_minimize", i18n::tr("Minimize")));
                items.push(MenuItem::action("win_maximize", i18n::tr("Maximize")));
                items.push(MenuItem::Separator);
            }
            if restart_key.is_some() {
                items.push(MenuItem::action("restart_shell", i18n::tr("Restart")));
            }
            items.push(MenuItem::action("end_task", i18n::tr("End task")).with_enabled(!prot));
            items.push(MenuItem::action("force_kill", i18n::tr("Force kill (SIGKILL)")).with_danger().with_enabled(!prot));
            items.push(MenuItem::action("suspend", if is_stopped { i18n::tr("Resume") } else { i18n::tr("Suspend") }).with_enabled(!prot));
            items.push(MenuItem::Separator);
            items.push(MenuItem::submenu(
                i18n::tr("Set priority"),
                vec![
                    MenuItem::action("prio_-20", i18n::tr("Realtime")).with_mark(rad(cur_prio == "Realtime")).with_enabled(!prot),
                    MenuItem::action("prio_-10", i18n::tr("High")).with_mark(rad(cur_prio == "High")).with_enabled(!prot),
                    MenuItem::action("prio_-5", i18n::tr("Above normal")).with_mark(rad(cur_prio == "Above normal")).with_enabled(!prot),
                    MenuItem::action("prio_0", i18n::tr("Normal")).with_mark(rad(cur_prio == "Normal")).with_enabled(!prot),
                    MenuItem::action("prio_5", i18n::tr("Below normal")).with_mark(rad(cur_prio == "Below normal")).with_enabled(!prot),
                    MenuItem::action("prio_19", i18n::tr("Low")).with_mark(rad(cur_prio == "Low")).with_enabled(!prot),
                ],
            ));
            items.push(MenuItem::Separator);
            items.push(MenuItem::action("go_details", i18n::tr("Go to details")));
            items.push(MenuItem::action("open_loc", i18n::tr("Open file location")));
            items.push(MenuItem::action("search_online", i18n::tr("Search online")));
            items.push(MenuItem::action("copy_cmd", i18n::tr("Copy path/command")));
            items.push(MenuItem::action("properties", t(MsgKey::Properties)));
            if let Some(act) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
                match act.as_str() {
                    "toggle_expand" => {
                        if let Some(k) = group_key {
                            ui.toggle_group_collapse(&k);
                        }
                    }
                    "switch_to" => {
                        if let Some(&w) = win_ids.first() {
                            xui.activate_window(w);
                            if cfg.minimize_on_use {
                                xui.minimize_self();
                            }
                        }
                    }
                    "bring_front" => {
                        for &w in &win_ids {
                            xui.raise_window(w);
                        }
                    }
                    "win_minimize" => {
                        for &w in &win_ids {
                            xui.minimize_window(w);
                        }
                    }
                    "win_maximize" => {
                        for &w in &win_ids {
                            xui.maximize_window(w);
                        }
                    }
                    "restart_shell" => {
                        if let Some(short) = restart_key {
                            restart_shell_app(short);
                        }
                    }
                    "end_task" => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            confirm_and_end_pid(xui, tel, cfg, pid, false, false);
                        }
                    }
                    "force_kill" => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            confirm_and_end_pid(xui, tel, cfg, pid, true, false);
                        }
                    }
                    "suspend" => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            send_signal_safe(pid, if is_stopped { libc::SIGCONT } else { libc::SIGSTOP });
                        }
                    }
                    s if s.starts_with("prio_") => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            if let Ok(n) = s.trim_start_matches("prio_").parse::<i32>() {
                                set_priority_safe(pid, n);
                            }
                        }
                    }
                    "go_details" => {
                        ui.tab = MainTab::Details;
                        ui.selected_pid = Some(pid);
                        ui.scroll_row = 0;
                    }
                    "open_loc" => {
                        if let Some(p) = proc_opt {
                            open_file_location(&p.exe_path);
                        }
                    }
                    "search_online" => {
                        if let Some(p) = proc_opt {
                            search_online(&p.name);
                        }
                    }
                    "copy_cmd" => {
                        if let Some(p) = proc_opt {
                            let txt = if !p.cmdline.is_empty() { &p.cmdline } else { &p.exe_path };
                            copy_text_to_clipboard(txt);
                        }
                    }
                    "properties" => {
                        open_properties_modal(xui, tel, cfg, pid);
                    }
                    _ => {}
                }
            }
        }
        DeferredCtx::Detail { rx, ry, pid } => {
            let prot = protected::is_protected(pid);
            let proc_opt = tel.procs.iter().find(|p| p.pid == pid).cloned();
            let cur_prio = proc_opt.as_ref().map(|p| p.priority.as_str()).unwrap_or("Normal");
            let is_stopped = proc_opt.as_ref().is_some_and(|p| p.status.eq_ignore_ascii_case("Suspended"));
            let svc_unit = proc_opt
                .as_ref()
                .and_then(|p| resolve_service_unit(&p.cgroup_unit));
            let rad = |b: bool| if b { MenuMark::Radio } else { MenuMark::None };
            let chk = |b: bool| if b { MenuMark::Check } else { MenuMark::None };
            let items = vec![
                MenuItem::action("end_task", i18n::tr("End task")).with_enabled(!prot),
                MenuItem::action("end_tree", i18n::tr("End process tree")).with_enabled(!prot),
                MenuItem::action("suspend", if is_stopped { i18n::tr("Resume") } else { i18n::tr("Suspend") }).with_enabled(!prot),
                MenuItem::submenu(
                    i18n::tr("Send signal"),
                    vec![
                        MenuItem::action("sig_INT", i18n::tr("SIGINT (Interrupt)")).with_enabled(!prot),
                        MenuItem::action("sig_HUP", i18n::tr("SIGHUP (Hangup / Reload)")).with_enabled(!prot),
                        MenuItem::action("sig_STOP", i18n::tr("SIGSTOP (Pause)")).with_enabled(!prot),
                        MenuItem::action("sig_CONT", i18n::tr("SIGCONT (Continue)")).with_enabled(!prot),
                    ],
                ),
                MenuItem::Separator,
                MenuItem::submenu(
                    i18n::tr("Set priority"),
                    vec![
                        MenuItem::action("prio_-20", i18n::tr("Realtime")).with_mark(rad(cur_prio == "Realtime")).with_enabled(!prot),
                        MenuItem::action("prio_-10", i18n::tr("High")).with_mark(rad(cur_prio == "High")).with_enabled(!prot),
                        MenuItem::action("prio_-5", i18n::tr("Above normal")).with_mark(rad(cur_prio == "Above normal")).with_enabled(!prot),
                        MenuItem::action("prio_0", i18n::tr("Normal")).with_mark(rad(cur_prio == "Normal")).with_enabled(!prot),
                        MenuItem::action("prio_5", i18n::tr("Below normal")).with_mark(rad(cur_prio == "Below normal")).with_enabled(!prot),
                        MenuItem::action("prio_19", i18n::tr("Low")).with_mark(rad(cur_prio == "Low")).with_enabled(!prot),
                    ],
                ),
                MenuItem::action("set_affinity", i18n::tr("Set affinity")).with_enabled(!prot),
                MenuItem::action("wait_chain", i18n::tr("Analyze wait chain")),
                MenuItem::action("go_service", i18n::tr("Go to service(s)")).with_enabled(svc_unit.is_some()),
                MenuItem::Separator,
                MenuItem::action("open_loc", i18n::tr("Open file location")),
                MenuItem::action("properties", t(MsgKey::Properties)),
                MenuItem::action("search_online", i18n::tr("Search online")),
                MenuItem::action("copy_cmd", i18n::tr("Copy command line")),
                MenuItem::Separator,
                MenuItem::action("toggle_kthreads", i18n::tr("Show kernel threads")).with_mark(chk(ui.show_kernel_threads)),
            ];
            if let Some(act) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
                match act.as_str() {
                    "end_task" => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            confirm_and_end_pid(xui, tel, cfg, pid, false, false);
                        }
                    }
                    "end_tree" => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            confirm_and_end_pid(xui, tel, cfg, pid, false, true);
                        }
                    }
                    "suspend" => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            send_signal_safe(pid, if is_stopped { libc::SIGCONT } else { libc::SIGSTOP });
                        }
                    }
                    "sig_TERM" => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            confirm_and_end_pid(xui, tel, cfg, pid, false, false);
                        }
                    }
                    "sig_INT" => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            send_signal_safe(pid, libc::SIGINT);
                        }
                    }
                    "sig_HUP" => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            send_signal_safe(pid, libc::SIGHUP);
                        }
                    }
                    "sig_STOP" => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            send_signal_safe(pid, libc::SIGSTOP);
                        }
                    }
                    "sig_CONT" => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            send_signal_safe(pid, libc::SIGCONT);
                        }
                    }
                    "sig_KILL" => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            confirm_and_end_pid(xui, tel, cfg, pid, true, false);
                        }
                    }
                    s if s.starts_with("prio_") => {
                        if ui.is_pid_visible_in_rendered_rows(pid) {
                            if let Ok(n) = s.trim_start_matches("prio_").parse::<i32>() {
                                set_priority_safe(pid, n);
                            }
                        }
                    }
                    "set_affinity" => {
                        open_affinity_modal(xui, tel, cfg, pid);
                    }
                    "wait_chain" => {
                        let conn = &xui.conn;
                        let win = xui.win;
                        let gc = xui.gc;
                        let depth = xui.depth;
                        let scale = xui.scale;
                        let screen_num = xui.screen_num;
                        let end_req = {
                            let surf = &xui.surf;
                            dialogs::show_wait_chain_dialog(
                                conn,
                                screen_num,
                                win,
                                &mut xui.text,
                                &xui.pkeys,
                                scale,
                                light,
                                pid,
                                &tel.procs,
                                || {
                                    let _ = surf.present(conn, win, gc, depth);
                                },
                            )
                        };
                        if let Some(target_pid) = end_req {
                            confirm_and_end_pid(xui, tel, cfg, target_pid, false, false);
                        }
                    }
                    "go_service" => {
                        if let Some(unit) = svc_unit {
                            tel.ensure_services_loaded();
                            ui.tab = MainTab::Services;
                            ui.selected_service = tel
                                .services
                                .iter()
                                .position(|s| s.name.eq_ignore_ascii_case(&unit));
                            ui.scroll_row = ui.selected_service.unwrap_or(0);
                        }
                    }
                    "open_loc" => {
                        if let Some(p) = proc_opt {
                            open_file_location(&p.exe_path);
                        }
                    }
                    "properties" => {
                        open_properties_modal(xui, tel, cfg, pid);
                    }
                    "search_online" => {
                        if let Some(p) = proc_opt {
                            search_online(&p.name);
                        }
                    }
                    "copy_cmd" => {
                        if let Some(p) = proc_opt {
                            copy_text_to_clipboard(&p.cmdline);
                        }
                    }
                    "toggle_kthreads" => {
                        ui.show_kernel_threads = !ui.show_kernel_threads;
                        ui.scroll_row = 0;
                    }
                    _ => {}
                }
            }
        }
        DeferredCtx::Service { rx, ry, idx } => {
            let Some(svc) = tel.services.get(idx).cloned() else { return };
            let running = svc.status == "Running" || svc.status == "Starting";
            let items = vec![
                MenuItem::action("svc_start", i18n::tr("Start")).with_enabled(!running),
                MenuItem::action("svc_stop", i18n::tr("Stop")).with_enabled(running || svc.status == "Finished"),
                MenuItem::action("svc_restart", i18n::tr("Restart")),
                MenuItem::Separator,
                MenuItem::action("open_services", i18n::tr("Open Services")),
                MenuItem::action("open_eventviewer", i18n::tr("Open log in Event Viewer")),
                MenuItem::action("go_details", i18n::tr("Go to details")).with_enabled(svc.pid.is_some_and(|p| p > 0)),
                MenuItem::action("search_online", i18n::tr("Search online")),
                MenuItem::action("copy_name", i18n::tr("Copy name")),
            ];
            if let Some(act) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
                match act.as_str() {
                    "svc_start" | "svc_stop" | "svc_restart" => {
                        let verb = match act.as_str() {
                            "svc_start" => "start",
                            "svc_stop" => "stop",
                            _ => "restart",
                        };
                        match service_control_dbus(&svc.name, &svc.group, verb) {
                            Ok(()) => {
                                tel.reload_services();
                            }
                            Err(err) => {
                                let conn = &xui.conn;
                                let win = xui.win;
                                let gc = xui.gc;
                                let depth = xui.depth;
                                let surf = &xui.surf;
                                dialogs::show_notice_dialog(
                                    conn,
                                    xui.screen_num,
                                    win,
                                    &mut xui.text,
                                    &xui.pkeys,
                                    xui.scale,
                                    light,
                                    i18n::tr("Services"),
                                    &memtools::tr_with(memtools::Str::ServiceFailed, &[("verb", service_verb(verb)), ("name", &svc.name)]),
                                    &err,
                                    || {
                                        let _ = surf.present(conn, win, gc, depth);
                                    },
                                );
                            }
                        }
                    }
                    "open_services" => spawn_detached("nfua-services"),
                    "open_eventviewer" => {
                        if env::var("NFUA_TASKMGR_AUTOMATION").is_err() {
                            let unit = if svc.name.ends_with(".service") {
                                svc.name.clone()
                            } else {
                                format!("{}.service", svc.name)
                            };
                            let _ = paths::spawn_reaped(Command::new("nfua-eventviewer")
                                .args(["--unit", &unit])
                                .stdin(std::process::Stdio::null())
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null()));
                        }
                    }
                    "go_details" => {
                        if let Some(pid) = svc.pid {
                            ui.tab = MainTab::Details;
                            ui.selected_pid = Some(pid);
                            ui.scroll_row = 0;
                        }
                    }
                    "search_online" => search_online(&format!("{} service linux", svc.name)),
                    "copy_name" => copy_text_to_clipboard(&svc.name),
                    _ => {}
                }
            }
        }
        DeferredCtx::AppHist { rx, ry, key, name } => {
            let running_pid = tel
                .groups
                .iter()
                .find(|g| g.key == key || g.display_name.eq_ignore_ascii_case(&name))
                .and_then(|g| g.children.first().map(|c| c.pid));
            let prot = running_pid.is_none_or(protected::is_protected);
            let items = vec![
                MenuItem::action("switch_to", i18n::tr("Switch to")).with_enabled(running_pid.is_some()),
                MenuItem::action("end_task", i18n::tr("End task")).with_enabled(running_pid.is_some() && !prot),
                MenuItem::Separator,
                MenuItem::action("delete_hist", i18n::tr("Delete usage history")),
                MenuItem::action("copy_name", i18n::tr("Copy")),
            ];
            if let Some(act) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
                match act.as_str() {
                    "switch_to" => {
                        if let Some(pid) = running_pid {
                            let wins = xui.find_windows_for_pids(&[pid]);
                            if let Some(&w) = wins.first() {
                                xui.activate_window(w);
                                if cfg.minimize_on_use {
                                    xui.minimize_self();
                                }
                            } else {
                                ui.tab = MainTab::Processes;
                                ui.selected_pid = Some(pid);
                                ui.scroll_row = 0;
                            }
                        }
                    }
                    "end_task" => {
                        if let Some(pid) = running_pid {
                            confirm_and_end_pid(xui, tel, cfg, pid, false, false);
                        }
                    }
                    "delete_hist" => tel.clear_app_history(),
                    "copy_name" => copy_text_to_clipboard(&name),
                    _ => {}
                }
            }
        }
        DeferredCtx::Startup { rx, ry, idx } => {
            let Some(st) = tel.startup.get(idx).cloned() else { return };
            let items = vec![
                MenuItem::action("toggle", if st.enabled { i18n::tr("Disable") } else { i18n::tr("Enable") }),
                MenuItem::Separator,
                MenuItem::action("open_loc", i18n::tr("Open file location")),
                MenuItem::action("open_nfua_startup", i18n::tr("Open NFUA Startup")),
                MenuItem::action("search_online", i18n::tr("Search online")),
                MenuItem::action("props", t(MsgKey::Properties)),
            ];
            if let Some(act) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
                match act.as_str() {
                    "toggle" => { tel.toggle_startup(idx); }
                    "open_loc" => open_file_location(&st.path.to_string_lossy()),
                    "open_nfua_startup" => spawn_detached("nfua-startup"),
                    "search_online" => search_online(&st.name),
                    "props" => {
                        let conn = &xui.conn;
                        let win = xui.win;
                        let gc = xui.gc;
                        let depth = xui.depth;
                        let surf = &xui.surf;
                        dialogs::show_startup_properties_dialog(
                            conn,
                            xui.screen_num,
                            win,
                            &mut xui.text,
                            &xui.pkeys,
                            xui.scale,
                            light,
                            &st,
                            || {
                                let _ = surf.present(conn, win, gc, depth);
                            },
                        );
                    }
                    _ => {}
                }
            }
        }
        DeferredCtx::User { rx, ry, uid, group_key, pid } => {
            let my_uid = unsafe { libc::geteuid() };
            let mut items = Vec::new();
            if let Some(ref gk) = group_key {
                let can_exp = tel
                    .users
                    .iter()
                    .find(|u| u.uid == uid)
                    .and_then(|u| u.groups.iter().find(|g| &g.key == gk))
                    .is_some_and(|g| g.children.len() > 1);
                if can_exp {
                    let is_exp = ui.expanded_user_groups.contains(gk);
                    items.push(MenuItem::action("toggle_grp", if is_exp { i18n::tr("Collapse") } else { i18n::tr("Expand") }));
                }
                let p = pid.unwrap_or(0);
                let prot = protected::is_protected(p);
                items.push(MenuItem::action("end_task", i18n::tr("End task")).with_enabled(p > 0 && !prot));
                items.push(MenuItem::action("go_details", i18n::tr("Go to details")).with_enabled(p > 0));
                items.push(MenuItem::action("open_loc", i18n::tr("Open file location")).with_enabled(p > 0));
                items.push(MenuItem::action("properties", t(MsgKey::Properties)).with_enabled(p > 0));
            } else if let Some(p) = pid {
                let prot = protected::is_protected(p);
                items.push(MenuItem::action("end_task", i18n::tr("End task")).with_enabled(!prot));
                items.push(MenuItem::action("go_details", i18n::tr("Go to details")));
                items.push(MenuItem::action("open_loc", i18n::tr("Open file location")));
                items.push(MenuItem::action("properties", t(MsgKey::Properties)));
            } else {
                let is_exp = ui.expanded_users.contains(&uid);
                items.push(MenuItem::action("toggle_user", if is_exp { i18n::tr("Collapse") } else { i18n::tr("Expand") }));
                items.push(MenuItem::Separator);
                items.push(
                    MenuItem::action("sign_out", i18n::tr("Sign out"))
                        .with_danger()
                        .with_enabled(uid == my_uid),
                );
            }
            if let Some(act) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
                match act.as_str() {
                    "toggle_user" => {
                        ui.toggle_user_collapse(uid);
                    }
                    "sign_out" => {
                        if uid == my_uid {
                            if let Some(marker) = in_automation_session() {
                                let conn = &xui.conn;
                                let win = xui.win;
                                let gc = xui.gc;
                                let depth = xui.depth;
                                let surf = &xui.surf;
                                dialogs::show_notice_dialog(
                                    conn,
                                    xui.screen_num,
                                    win,
                                    &mut xui.text,
                                    &xui.pkeys,
                                    xui.scale,
                                    light,
                                    i18n::tr("Sign out"),
                                    memtools::tr(memtools::Str::SignOutBlocked),
                                    &memtools::tr_with(memtools::Str::SignOutBlockedBody, &[("marker", marker)]),
                                    || {
                                        let _ = surf.present(conn, win, gc, depth);
                                    },
                                );
                            } else {
                                let conn = &xui.conn;
                                let win = xui.win;
                                let gc = xui.gc;
                                let depth = xui.depth;
                                let surf = &xui.surf;
                                let confirmed = dialogs::show_confirm_dialog(
                                    conn,
                                    xui.screen_num,
                                    win,
                                    &mut xui.text,
                                    &xui.pkeys,
                                    xui.scale,
                                    light,
                                    i18n::tr("Sign out"),
                                    i18n::tr("Sign out of this session?"),
                                    i18n::tr("Signing out will close all open programs in your desktop session. Any unsaved work will be lost."),
                                    i18n::tr("Sign out"),
                                    true,
                                    || {
                                        let _ = surf.present(conn, win, gc, depth);
                                    },
                                );
                                if confirmed {
                                    let _ = session::leave_session(session::Leave::Logout);
                                }
                            }
                        }
                    }
                    "toggle_grp" => {
                        if let Some(gk) = group_key {
                            ui.toggle_user_group_collapse(&gk);
                        }
                    }
                    "end_task" => {
                        if let Some(p) = pid {
                            if ui.is_pid_visible_in_rendered_rows(p) {
                                confirm_and_end_pid(xui, tel, cfg, p, false, false);
                            }
                        }
                    }
                    "go_details" => {
                        if let Some(p) = pid {
                            ui.tab = MainTab::Details;
                            ui.selected_pid = Some(p);
                            ui.scroll_row = 0;
                        }
                    }
                    "open_loc" => {
                        if let Some(p) = pid {
                            if let Some(pr) = tel.procs.iter().find(|pr| pr.pid == p) {
                                open_file_location(&pr.exe_path);
                            }
                        }
                    }
                    "properties" => {
                        if let Some(p) = pid {
                            open_properties_modal(xui, tel, cfg, p);
                        }
                    }
                    _ => {}
                }
            }
        }
        DeferredCtx::PerfSide { rx, ry } => {
            let items = vec![
                MenuItem::action("summary", i18n::tr("Summary view")).with_mark(if ui.summary_mode == 1 { MenuMark::Check } else { MenuMark::None }),
                MenuItem::action("toggle_graphs", if ui.show_side_graphs { i18n::tr("Hide graphs") } else { i18n::tr("Show graphs") }),
                MenuItem::submenu(i18n::tr("Graph time span"), build_span_items(cfg.span, "span_")),
                MenuItem::Separator,
                MenuItem::action("reset_order", i18n::tr("Reset order")).with_enabled(!cfg.perf_order.is_empty()),
            ];
            if let Some(act) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
                match act.as_str() {
                    "summary" => toggle_summary_view(xui, ui, tel, saved_geom),
                    "toggle_graphs" => {
                        ui.show_side_graphs = !ui.show_side_graphs;
                        cfg.show_side_graphs = ui.show_side_graphs;
                        cfg.save();
                    }
                    s if s.starts_with("span_") => {
                        if let Ok(n) = s.trim_start_matches("span_").parse::<usize>() {
                            cfg.span = normalize_span(n);
                            cfg.save();
                        }
                    }
                    "reset_order" => {
                        cfg.perf_order.clear();
                        cfg.save_perf_order();
                    }
                    _ => {}
                }
            }
        }
        DeferredCtx::PerfGraph { rx, ry } => {
            let rad = |b: bool| if b { MenuMark::Radio } else { MenuMark::None };
            let chk = |b: bool| if b { MenuMark::Check } else { MenuMark::None };
            let mut items = Vec::new();
            if ui.perf_sel == PerfItem::Cpu {
                items.push(MenuItem::submenu(
                    i18n::tr("Change graph to"),
                    vec![
                        MenuItem::action("cpu_overall", i18n::tr("Overall utilization")).with_mark(rad(!cfg.cpu_per_core)),
                        MenuItem::action("cpu_percore", i18n::tr("Logical processors")).with_mark(rad(cfg.cpu_per_core)),
                    ],
                ));
                items.push(MenuItem::action("kernel_times", i18n::tr("Show kernel times")).with_mark(chk(cfg.show_kernel_times)));
                items.push(MenuItem::Separator);
            }
            items.push(MenuItem::action("graph_summary", i18n::tr("Graph summary view")).with_mark(chk(ui.summary_mode == 2)));
            items.push(MenuItem::submenu(i18n::tr("Graph time span"), build_span_items(cfg.span, "span_")));

            let mut view_sub = vec![
                MenuItem::submenu(
                    i18n::tr("Update speed"),
                    vec![
                        MenuItem::action("speed_4", i18n::tr("Ultra High (0.1s)")).with_mark(rad(cfg.speed == 4)),
                        MenuItem::action("speed_0", i18n::tr("High (0.5s)")).with_mark(rad(cfg.speed == 0)),
                        MenuItem::action("speed_1", i18n::tr("Normal (1s)")).with_mark(rad(cfg.speed == 1)),
                        MenuItem::action("speed_2", i18n::tr("Low (2s)")).with_mark(rad(cfg.speed == 2)),
                        MenuItem::action("speed_3", i18n::tr("Paused")).with_mark(rad(cfg.speed == 3)),
                    ],
                ),
                MenuItem::action(
                    "toggle_graphs",
                    if ui.show_side_graphs { i18n::tr("Hide sidebar graphs") } else { i18n::tr("Show sidebar graphs") },
                ),
                MenuItem::Separator,
                MenuItem::action("sel_cpu", i18n::tr("CPU")).with_mark(rad(ui.perf_sel == PerfItem::Cpu)),
                MenuItem::action("sel_mem", i18n::tr("Memory")).with_mark(rad(ui.perf_sel == PerfItem::Memory)),
            ];
            for (gi, _) in tel.gpus.iter().enumerate() {
                view_sub.push(
                    MenuItem::action(format!("sel_gpu:{gi}"), format!("{} {gi}", i18n::tr("GPU")))
                        .with_mark(rad(ui.perf_sel == PerfItem::Gpu(gi))),
                );
            }
            for (di, d) in tel.disks.iter().enumerate() {
                view_sub.push(
                    MenuItem::action(format!("sel_disk:{di}"), d.label.clone())
                        .with_mark(rad(ui.perf_sel == PerfItem::Disk(di))),
                );
            }
            for (ni, n) in tel.nets.iter().enumerate() {
                view_sub.push(
                    MenuItem::action(format!("sel_net:{ni}"), i18n::tr_dyn(&n.label))
                        .with_mark(rad(ui.perf_sel == PerfItem::Net(ni))),
                );
            }
            items.push(MenuItem::submenu(i18n::tr("View"), view_sub));

            if let Some(act) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
                match act.as_str() {
                    "cpu_overall" => {
                        cfg.cpu_per_core = false;
                        cfg.save();
                    }
                    "cpu_percore" => {
                        cfg.cpu_per_core = true;
                        cfg.save();
                    }
                    "kernel_times" => {
                        cfg.show_kernel_times = !cfg.show_kernel_times;
                        cfg.save();
                    }
                    "graph_summary" => toggle_graph_summary_view(xui, ui, tel, saved_geom),
                    "toggle_graphs" => {
                        ui.show_side_graphs = !ui.show_side_graphs;
                        cfg.show_side_graphs = ui.show_side_graphs;
                        cfg.save();
                    }
                    "speed_4" => { cfg.set_speed(4); cfg.save(); }
                    "speed_0" => { cfg.set_speed(0); cfg.save(); }
                    "speed_1" => { cfg.set_speed(1); cfg.save(); }
                    "speed_2" => { cfg.set_speed(2); cfg.save(); }
                    "speed_3" => { cfg.set_speed(3); cfg.save(); }
                    s if s.starts_with("span_") => {
                        if let Ok(n) = s.trim_start_matches("span_").parse::<usize>() {
                            cfg.span = normalize_span(n);
                            cfg.save();
                        }
                    }
                    "sel_cpu" => ui.perf_sel = PerfItem::Cpu,
                    "sel_mem" => ui.perf_sel = PerfItem::Memory,
                    s if s.starts_with("sel_gpu:") => {
                        if let Ok(i) = s.trim_start_matches("sel_gpu:").parse::<usize>() {
                            if i < tel.gpus.len() {
                                ui.perf_sel = PerfItem::Gpu(i);
                            }
                        }
                    }
                    s if s.starts_with("sel_disk:") => {
                        if let Ok(i) = s.trim_start_matches("sel_disk:").parse::<usize>() {
                            if i < tel.disks.len() {
                                ui.perf_sel = PerfItem::Disk(i);
                            }
                        }
                    }
                    s if s.starts_with("sel_net:") => {
                        if let Ok(i) = s.trim_start_matches("sel_net:").parse::<usize>() {
                            if i < tel.nets.len() {
                                ui.perf_sel = PerfItem::Net(i);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        DeferredCtx::GpuGraph { rx, ry, slot } => {
            let video_unsplit = match ui.perf_sel {
                PerfItem::Gpu(gi) => tel.gpus.get(gi).is_some_and(|g| g.sample.video_unsplit),
                _ => false,
            };
            let items = vec![
                MenuItem::submenu(i18n::tr("Change graph to"), build_gpu_slot_items(cfg, slot, video_unsplit)),
                MenuItem::action("reset_gpu", i18n::tr("Reset GPU graphs")),
                MenuItem::Separator,
                MenuItem::action("graph_summary", i18n::tr("Graph summary view"))
                    .with_mark(if ui.summary_mode == 2 { MenuMark::Check } else { MenuMark::None }),
                MenuItem::submenu(i18n::tr("Graph time span"), build_span_items(cfg.span, "span_")),
            ];
            if let Some(act) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
                if let Some(mid) = act.strip_prefix("gmetric_") {
                    if cfg.set_gpu_slot(slot, mid) {
                        cfg.save();
                    }
                } else {
                    match act.as_str() {
                        "reset_gpu" => {
                            cfg.reset_gpu_slots();
                            cfg.save();
                        }
                        "graph_summary" => toggle_graph_summary_view(xui, ui, tel, saved_geom),
                        s if s.starts_with("span_") => {
                            if let Ok(n) = s.trim_start_matches("span_").parse::<usize>() {
                                cfg.span = normalize_span(n);
                                cfg.save();
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        DeferredCtx::ColHeader { rx, ry, tab, col } => {
            let chk = |b: bool| if b { MenuMark::Check } else { MenuMark::None };
            let mut items = Vec::new();
            if col.is_some() {
                items.push(MenuItem::action("autofit_col", i18n::tr("Auto-fit this column")));
            }
            items.push(MenuItem::action("autofit_all", i18n::tr("Auto-fit all columns")));
            if tab == TableKind::Details {
                items.push(MenuItem::Separator);
                let col_labels = [
                    (1usize, i18n::tr("PID")),
                    (2, i18n::tr("Status")),
                    (3, i18n::tr("User name")),
                    (4, i18n::tr("CPU")),
                    (5, i18n::tr("Memory (private)")),
                    (6, i18n::tr("Threads")),
                    (7, i18n::tr("Priority")),
                    (8, i18n::tr("Command line")),
                ];
                let sub: Vec<MenuItem> = col_labels
                    .iter()
                    .map(|&(ci, lbl)| {
                        MenuItem::action(format!("det_col_{ci}"), lbl)
                            .with_mark(chk(!ui.details_hidden_cols.contains(&ci)))
                    })
                    .collect();
                items.push(MenuItem::submenu(i18n::tr("Select columns"), sub));
                items.push(
                    MenuItem::action("toggle_kthreads", i18n::tr("Show kernel threads"))
                        .with_mark(chk(ui.show_kernel_threads)),
                );
            }
            items.push(MenuItem::Separator);
            items.push(MenuItem::action("reset_cols", i18n::tr("Reset column widths")));
            if let Some(act) = show_menu_on_xui(xui, &items, rx, ry, tel, cfg, ui, last_tick, tray_handle) {
                match act.as_str() {
                    "autofit_col" => {
                        if let Some(c) = col {
                            auto_fit_column(&mut xui.text, tel, cfg, ui, tab, c, xui.scale);
                            ui.hover_col_divider = None;
                            ui.col_widths.save();
                        }
                    }
                    "autofit_all" => {
                        for c in 0..tab.col_count() {
                            auto_fit_column(&mut xui.text, tel, cfg, ui, tab, c, xui.scale);
                        }
                        ui.hover_col_divider = None;
                        ui.col_widths.save();
                    }
                    s if s.starts_with("det_col_") => {
                        if let Ok(ci) = s.trim_start_matches("det_col_").parse::<usize>() {
                            if !ui.details_hidden_cols.remove(&ci) {
                                ui.details_hidden_cols.insert(ci);
                            }
                        }
                    }
                    "toggle_kthreads" => {
                        ui.show_kernel_threads = !ui.show_kernel_threads;
                        ui.scroll_row = 0;
                    }
                    "reset_cols" => {
                        ui.col_widths.reset_tab(tab);
                        if tab == TableKind::Details {
                            ui.details_hidden_cols.clear();
                        }
                        ui.h_scroll = 0;
                        ui.hover_col_divider = None;
                        ui.col_widths.save();
                    }
                    _ => {}
                }
            }
        }
    }
}

fn vscroll_thumb(ui: &UiState) -> (i32, i32) {
    crate::render::scrollbar_thumb(
        ui.scroll_track_y,
        ui.scroll_track_h,
        ui.scroll_row as i64,
        ui.last_total_rows.saturating_sub(ui.last_vis_rows) as i64,
        ui.last_vis_rows as f64,
        ui.last_total_rows as f64,
    )
}

fn hscroll_thumb(ui: &UiState) -> (i32, i32) {
    crate::render::scrollbar_thumb(
        ui.hscroll_track_x,
        ui.hscroll_track_w,
        ui.h_scroll as i64,
        (ui.last_table_total_w_log - ui.last_table_view_w_log).max(0) as i64,
        ui.last_table_view_w_log as f64,
        ui.last_table_total_w_log as f64,
    )
}

/// Press on the vertical scrollbar: grabbing the thumb keeps its offset;
/// pressing the bare track centres the thumb on the pointer, then drags.
fn begin_scroll_drag(ui: &mut UiState, py: i32) -> bool {
    let (ty, th) = ui
        .last_vscroll
        .map(|sb| (sb.thumb_y, sb.thumb_h))
        .unwrap_or_else(|| vscroll_thumb(ui));
    ui.scroll_grab_off = if py >= ty && py < ty + th { py - ty } else { th / 2 };
    update_scroll_from_y(ui, py)
}

fn begin_hscroll_drag(ui: &mut UiState, px: i32) -> bool {
    let (tx, tw) = hscroll_thumb(ui);
    ui.hscroll_grab_off = if px >= tx && px < tx + tw { px - tx } else { tw / 2 };
    update_hscroll_from_x(ui, px)
}

fn update_scroll_from_y(ui: &mut UiState, py: i32) -> bool {
    let old = ui.scroll_row;
    if let Some(sb) = ui.last_vscroll {
        let mut s = sb.drag_scroll(py, ui.scroll_grab_off);
        nfua_common_rs::scrollbar::VScrollbar::clamp_to_optional(&mut s, Some(&sb));
        ui.scroll_row = s.max(0) as usize;
        return ui.scroll_row != old;
    }
    let max_scroll = ui.last_total_rows.saturating_sub(ui.last_vis_rows);
    let (_, th) = vscroll_thumb(ui);
    ui.scroll_row = crate::render::scroll_offset_for_drag(
        py,
        ui.scroll_grab_off,
        ui.scroll_track_y,
        ui.scroll_track_h,
        th,
        max_scroll as i64,
    ) as usize;
    ui.scroll_row != old
}

fn update_hscroll_from_x(ui: &mut UiState, px: i32) -> bool {
    let old = ui.h_scroll;
    let max_h = (ui.last_table_total_w_log - ui.last_table_view_w_log).max(0);
    let (_, tw) = hscroll_thumb(ui);
    ui.h_scroll = crate::render::scroll_offset_for_drag(
        px,
        ui.hscroll_grab_off,
        ui.hscroll_track_x,
        ui.hscroll_track_w,
        tw,
        max_h as i64,
    ) as i32;
    ui.h_scroll != old
}

fn clear_process_selection(ui: &mut UiState) {
    ui.selected_pid = None;
    ui.selected_proc_key = None;
}

/// Del ends the selected task only where a process list is on screen
/// (Fewer details list, Processes, Details). On Performance, Startup,
/// Services, ... the old Processes selection is invisible and must not be
/// ended by a stray key press.
fn delete_key_ends_task(ui: &UiState) -> bool {
    ui.fewer || matches!(ui.tab, MainTab::Processes | MainTab::Details)
}

fn switch_main_tab(x: &mut XUi, ui: &mut UiState, tel: &mut Telemetry, t: MainTab) {
    if ui.tab == t {
        return;
    }
    ui.tab = t;
    ui.scroll_row = 0;
    ui.h_scroll = 0;
    ui.hover_col_divider = None;
    x.set_cursor(CursorKind::Arrow);
    if !t.has_filter() {
        ui.search_focused = false;
        ui.search_dragging = false;
        ui.search_sel_anchor = None;
    }
    if t == MainTab::Startup {
        tel.ensure_startup_loaded();
    } else if t == MainTab::Services {
        tel.ensure_services_loaded();
    } else if t == MainTab::AppHistory {
        tel.ensure_history_loaded();
    }
}

/// Ctrl+Tab / Ctrl+Shift+Tab: the next / previous main tab, wrapping around.
fn cycle_main_tab(t: MainTab, back: bool) -> MainTab {
    const ORDER: [MainTab; 7] = [
        MainTab::Processes,
        MainTab::Performance,
        MainTab::AppHistory,
        MainTab::Startup,
        MainTab::Users,
        MainTab::Details,
        MainTab::Services,
    ];
    let i = ORDER.iter().position(|&o| o == t).unwrap_or(0);
    let n = ORDER.len();
    ORDER[if back { (i + n - 1) % n } else { (i + 1) % n }]
}

/// What a key press does to the search box text, caret, selection, and clipboard.
#[derive(Debug, PartialEq, Eq)]
enum SearchEdit {
    Clear,
    SelectAll,
    Copy,
    Cut,
    Paste,
    Backspace,
    DeleteForward,
    MoveLeft { extend: bool },
    MoveRight { extend: bool },
    MoveHome { extend: bool },
    MoveEnd { extend: bool },
    Insert(char),
    Ignore,
}

#[derive(Debug, PartialEq, Eq)]
enum SearchClipAction {
    Copy(String),
    Paste,
}

#[cfg(test)]
fn search_edit_for_key(ks: u32, ctrl: bool) -> SearchEdit {
    search_edit_for_event(ks, ks, false, ctrl, keycode_to_char(ks))
}

fn search_edit_for_event(
    ks: u32,
    xkb_ks: u32,
    shift: bool,
    ctrl: bool,
    typed_char: Option<char>,
) -> SearchEdit {
    if ks == XK_BACKSPACE {
        return if ctrl { SearchEdit::Clear } else { SearchEdit::Backspace };
    }
    if ctrl {
        return match ks {
            k if k == b'a' as u32 || k == b'A' as u32 => SearchEdit::SelectAll,
            k if k == b'c' as u32 || k == b'C' as u32 => SearchEdit::Copy,
            k if k == b'x' as u32 || k == b'X' as u32 => SearchEdit::Cut,
            k if k == b'v' as u32 || k == b'V' as u32 => SearchEdit::Paste,
            k if k == b'u' as u32 || k == b'U' as u32 => SearchEdit::Clear,
            _ => SearchEdit::Ignore,
        };
    }
    if let Some(ch) = typed_char.filter(|c| !c.is_control()) {
        return SearchEdit::Insert(ch);
    }
    let nav_ks = if (0xff80..=0xffbd).contains(&xkb_ks) { xkb_ks } else { ks };
    match nav_ks {
        XK_DELETE | XK_KP_DELETE => SearchEdit::DeleteForward,
        XK_LEFT | XK_KP_LEFT => SearchEdit::MoveLeft { extend: shift },
        XK_RIGHT | XK_KP_RIGHT => SearchEdit::MoveRight { extend: shift },
        XK_HOME | XK_KP_HOME => SearchEdit::MoveHome { extend: shift },
        XK_END | XK_KP_END => SearchEdit::MoveEnd { extend: shift },
        _ => SearchEdit::Ignore,
    }
}

fn apply_search_edit(ui: &mut UiState, edit: SearchEdit) -> (bool, Option<SearchClipAction>) {
    match edit {
        SearchEdit::Clear => {
            let changed = !ui.search_text.is_empty();
            ui.search_clear();
            (changed, None)
        }
        SearchEdit::SelectAll => {
            ui.search_select_all();
            (false, None)
        }
        SearchEdit::Copy => (false, ui.search_selected_text().map(SearchClipAction::Copy)),
        SearchEdit::Cut => {
            if let Some(txt) = ui.search_cut() {
                (true, Some(SearchClipAction::Copy(txt)))
            } else {
                (false, None)
            }
        }
        SearchEdit::Paste => (false, Some(SearchClipAction::Paste)),
        SearchEdit::Backspace => (ui.search_backspace(), None),
        SearchEdit::DeleteForward => (ui.search_delete_forward(), None),
        SearchEdit::MoveLeft { extend } => {
            ui.search_move_left(extend);
            (false, None)
        }
        SearchEdit::MoveRight { extend } => {
            ui.search_move_right(extend);
            (false, None)
        }
        SearchEdit::MoveHome { extend } => {
            ui.search_move_home(extend);
            (false, None)
        }
        SearchEdit::MoveEnd { extend } => {
            ui.search_move_end(extend);
            (false, None)
        }
        SearchEdit::Insert(ch) => (ui.search_insert_char(ch), None),
        SearchEdit::Ignore => (false, None),
    }
}

/// Sleep budget of the main loop when nothing is queued: short slices only while a
/// background worker (services / sessions) is due to hand back results, otherwise
/// straight to the next telemetry tick, so an idle window wakes once per tick.
/// True on the minimized -> shown transition (full scan + repaint resume at once).
fn iconic_restored(was_iconic: bool, now_iconic: bool) -> bool {
    was_iconic && !now_iconic
}

/// Telemetry tick of the main loop: the configured refresh speed while the window can be
/// seen, a low-wake 2.5s tick while it is hidden in the tray or minimized.
fn tray_tick_interval_ms(paintable: bool, configured_ms: u64) -> u64 {
    if paintable {
        configured_ms
    } else {
        2500
    }
}

fn main_loop_wait_ms(until_tick: Duration, async_in_flight: bool) -> i32 {
    let ms = until_tick.as_millis().min(i32::MAX as u128) as i32;
    if async_in_flight {
        ms.min(50)
    } else {
        ms
    }
}

fn keycode_to_char(keysym: u32) -> Option<char> {
    if (0x20..=0x7e).contains(&keysym) {
        char::from_u32(keysym)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Daemon Main Loop
// ---------------------------------------------------------------------------

struct LaunchOpts {
    hidden: bool,
    standalone: bool,
    initial_tab: Option<MainTab>,
    initial_perf: Option<String>,
    theme_override: Option<String>,
    shot_path: Option<PathBuf>,
}

fn resolve_service_unit(cgroup_unit: &str) -> Option<String> {
    let trimmed = cgroup_unit.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.trim_end_matches(".service").to_string())
    }
}

fn tray_tooltip(tel: &Telemetry) -> String {
    let mem_pct = if tel.mem_total_kb > 0 {
        (tel.mem_used_kb as f64 * 100.0 / tel.mem_total_kb as f64).round() as i32
    } else {
        0
    };
    let cpu = tel.cpu_pct.round() as i32;
    let l_cpu = i18n::tr("CPU");
    let l_mem = i18n::tr("Memory");
    let has_awake_gpu = tel.gpus.iter().any(|g| g.sample.available && !g.sample.asleep);
    if tel.is_gpu_active() && has_awake_gpu {
        format!(
            "{l_cpu} {cpu}%   {l_mem} {mem_pct}%   {} {}%",
            i18n::tr("GPU"),
            tel.total_gpu_pct()
        )
    } else {
        format!("{l_cpu} {cpu}%   {l_mem} {mem_pct}%")
    }
}

fn sync_tray(tray: &mut Option<TrayHandle>, want: bool, tel: &Telemetry) {
    if want && tray.is_none() {
        let samples = tel.cpu_hist.slice_last(32);
        *tray = TrayHandle::start(&samples, tray_tooltip(tel));
    } else if !want && tray.is_some() {
        *tray = None;
    }
}

#[allow(clippy::too_many_arguments)]
fn show_tray_context_menu(
    xui: &mut Option<XUi>,
    visible: bool,
    tx: i32,
    ty: i32,
    tel: &mut Telemetry,
    cfg: &mut TaskMgrConfig,
    ui: &mut UiState,
    last_tick: &mut Instant,
    tray_handle: &mut Option<TrayHandle>,
) -> Option<String> {
    let items = vec![
        MenuItem::action(
            "toggle_show",
            if visible { i18n::tr("Hide Task Manager") } else { i18n::tr("Open Task Manager") },
        ),
        MenuItem::action("always_on_top", i18n::tr("Always on top"))
            .with_mark(if cfg.always_on_top { MenuMark::Check } else { MenuMark::None }),
        MenuItem::Separator,
        MenuItem::action("quit", i18n::tr("Quit")),
    ];
    let light = cfg.effective_light();
    if let Some(ref mut x) = xui {
        return show_menu_on_xui(x, &items, tx, ty, tel, cfg, ui, last_tick, tray_handle);
    }
    // Hidden daemon: open a transient X11 connection for the tray context menu, then drop & trim.
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return None;
    };
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mut text = TextEngine::new(None)?;
    let mut icons = IconLoader::new();
    let picked = show_context_menu_with_expose(
        &conn,
        screen_num,
        &mut text,
        &mut icons,
        &items,
        tx,
        ty,
        scale,
        None,
        Some(light),
        None,
    );
    shm_surface::trim_heap();
    picked
}

fn save_window_state(
    xui: Option<&XUi>,
    ui: &UiState,
    cfg: &mut TaskMgrConfig,
    saved_summary_geom: Option<(i32, i32, u32, u32)>,
) {
    if let Some(x) = xui {
        if ui.summary_mode == 1 {
            if let Some((gx, gy, gw, gh)) = saved_summary_geom {
                cfg.set_normal_geom(gx, gy, gw, gh, x.scale);
            }
        } else if ui.fewer {
            cfg.fewer_w = Some(x.width);
            cfg.fewer_h = Some(x.height);
        } else {
            let (gx, gy, gw, gh) = x.query_outer_geometry();
            cfg.set_normal_geom(gx, gy, gw, gh, x.scale);
        }
    }
    cfg.last_tab = ui.tab.key().to_string();
    cfg.last_perf_page = perf_item_key(&ui.perf_sel);
    cfg.show_side_graphs = ui.show_side_graphs;
    cfg.perf_side_w_log = ui.perf_side_w_log;
    cfg.save();
}

fn run_daemon(opts: LaunchOpts) -> i32 {
    install_signals();
    let sock = socket_path(opts.standalone);
    let _lock = if opts.standalone {
        None
    } else {
        let lp = ipc::lock_path(APP);
        match InstanceLock::acquire_at(&lp, Duration::from_millis(80)) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                // Already running — ask it to show (unless --hidden)
                if !opts.hidden {
                    let _ = ipc::ask(&sock, "SHOW", Duration::from_secs(2));
                }
                return 0;
            }
            Err(_) => None,
        }
    };

    let mut server = match LineServer::bind(&sock) {
        Ok(Some(s)) => s,
        Ok(None) => {
            if !opts.hidden && !opts.standalone {
                let _ = ipc::ask(&sock, "SHOW", Duration::from_secs(2));
            }
            return 0;
        }
        Err(e) => {
            eprintln!("nfua-taskmgr-rs: bind failed ({}): {e}", sock.display());
            return 1;
        }
    };

    i18n::reload_active_locale();

    let mut cfg = TaskMgrConfig::load();
    if let Some(ref ov) = opts.theme_override {
        cfg.theme_mode = ov.clone();
    }
    // Classic or Modern (Titanium Neon): per-app `uiStyleMode` else global `ui_style` / `app_ui_styles.taskmgr`.
    theme_tm::refresh_ui_style_for(&cfg.ui_style_mode);

    let mut ui = UiState {
        col_widths: ColumnWidths::load(),
        show_side_graphs: cfg.show_side_graphs,
        perf_side_w_log: cfg.perf_side_w_log,
        ..UiState::default()
    };
    if let Some(t) = opts.initial_tab {
        ui.tab = t;
    } else if !cfg.default_tab.is_empty() {
        ui.tab = MainTab::from_name(&cfg.default_tab);
    } else if !cfg.last_tab.is_empty() {
        ui.tab = MainTab::from_name(&cfg.last_tab);
    }

    let mut tel = Telemetry::new();
    tel.record_app_history = cfg.record_app_history;
    tel.apply_disk_names(&cfg.disk_names);
    if let Some(ref pf) = opts.initial_perf {
        ui.perf_sel = parse_perf_item(pf, tel.disks.len(), tel.nets.len(), tel.gpus.len());
    } else if !cfg.last_perf_page.is_empty() {
        ui.perf_sel = parse_perf_item(&cfg.last_perf_page, tel.disks.len(), tel.nets.len(), tel.gpus.len());
    }

    let tray_allowed = opts.shot_path.is_none()
        && env::var("NFUA_TASKMGR_NO_TRAY").as_deref() != Ok("1");
    let mut tray_handle: Option<TrayHandle> = None;

    let mut xui: Option<XUi> = None;
    let mut visible = !opts.hidden;

    if visible {
        tel.set_gpu_active(true);
        let shot = opts.shot_path.is_some();
        xui = XUi::create(ui.fewer, cfg.always_on_top, |s| if shot { None } else { cfg.saved_normal_geom(s) }, &cfg.font_family);
        if let Some(ref mut x) = xui {
            let mut ap = x.query_app_pids();
            include_self_if_mapped(&mut ap, true, std::process::id());
            // Two quick samples 80 ms apart so CPU % & processes are immediately populated
            tel.sample_sys(true, Some(&ap));
            std::thread::sleep(Duration::from_millis(80));
            tel.sample_sys(true, Some(&ap));
            if ui.tab == MainTab::Startup {
                tel.ensure_startup_loaded();
            } else if ui.tab == MainTab::Services {
                tel.ensure_services_loaded();
            } else if ui.tab == MainTab::AppHistory {
                tel.ensure_history_loaded();
            }
            x.map_and_paint(&tel, &cfg, &mut ui);
            if let Some(ref sp) = opts.shot_path {
                let _ = x.surf.save_png(sp);
                x.unmap_and_release();
                return 0;
            }
        }
    } else {
        // Initial lightweight sample (only the awake primary display GPU is polled, so sleeping
        // dGPUs stay asleep!)
        tel.sample_tray();
    }

    sync_tray(&mut tray_handle, tray_allowed && cfg.tray_icon, &tel);

    let mut last_tick = Instant::now();
    let cfg_watch_path = theme_tm::config_path();
    let theme_watch_path = nfua_common_rs::theme::theme_file();
    let locale_watch_path = i18n::locale_file();
    let mut last_cfg_mtime = fs::metadata(&cfg_watch_path).and_then(|m| m.modified()).ok();
    let mut last_theme_mtime = fs::metadata(&theme_watch_path).and_then(|m| m.modified()).ok();
    let mut last_locale_mtime = fs::metadata(&locale_watch_path).and_then(|m| m.modified()).ok();
    let mut dirty = false;
    let mut quit = false;
    let mut last_open_ms: f64 = 0.0;
    let mut pending_xevents: std::collections::VecDeque<Event> = std::collections::VecDeque::new();
    let mut drag_side: Option<(usize, i32, PerfItem)> = None;
    let mut drag_gpu: Option<(usize, i32, i32)> = None;
    let mut col_drag: Option<ColDrag> = None;
    let mut perf_div_drag: Option<(i32, i32, bool)> = None; // (start_x_px, start_w_log, moved)
    let mut pressed_action: Option<HitTarget> = None;
    // "Free RAM" waits for the root helper (and its password prompt) on its own thread.
    let mut free_ram_job: Option<memtools::BgCall<Result<memtools::Reclaimed, memtools::ReclaimError>>> = None;
    let mut saved_summary_geom: Option<(i32, i32, u32, u32)> = None;
    let mut last_click_time: Option<Instant> = None;
    let mut last_click_xy: (i32, i32) = (0, 0);
    let mut last_click_count: u8 = 0;

    while !quit && !STOP_REQUESTED.load(Ordering::SeqCst) {
        // Pull any X11 events that `conn.sync()` buffered in userspace memory during `present()`
        // so `libc::poll` NEVER sleeps when events are already queued in `x11rb`!
        if visible {
            if let Some(ref x) = xui {
                while let Ok(Some(ev)) = x.conn.poll_for_event() {
                    pending_xevents.push_back(ev);
                }
            }
        }

        // Poll async background workers (services/loginctl) without blocking UI
        if tel.poll_async_results() && visible {
            dirty = true;
        }

        // 1. Poll IPC commands + X11 fd + tray wake pipe cleanly using libc::poll (zero busy-wait!)
        // Minimized windows tick like the hidden tray (1 Hz) and never repaint.
        let paintable = visible && !xui.as_ref().is_some_and(|x| x.iconic);
        let tick_iv = Duration::from_millis(tray_tick_interval_ms(paintable, cfg.interval_ms()));
        let until_tick = tick_iv.saturating_sub(last_tick.elapsed());
        let wait_ms = if (paintable && dirty) || !pending_xevents.is_empty() {
            0
        } else {
            main_loop_wait_ms(until_tick, tel.async_in_flight())
        };

        let mut fds = Vec::with_capacity(6);
        fds.push(libc::pollfd {
            fd: server.listener_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        for cfd in server.client_fds() {
            fds.push(libc::pollfd {
                fd: cfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref x) = xui {
            fds.push(libc::pollfd {
                fd: x.conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref tr) = tray_handle {
            fds.push(libc::pollfd {
                fd: tr.wake_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref job) = free_ram_job {
            fds.push(libc::pollfd {
                fd: job.fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        unsafe {
            libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait_ms);
        }
        if let Some(result) = free_ram_job.as_ref().and_then(|j| j.take()) {
            free_ram_job = None;
            ui.free_ram.finish(result, memtools::is_uk());
            dirty = true;
        }

        // 2. Handle IPC messages + tray events
        let mut need_show = false;
        let mut need_hide = false;
        let mut need_shot: Option<PathBuf> = None;
        let mut need_opt_menu_shot: Option<PathBuf> = None;
        let mut need_aff_shot: Option<(u32, PathBuf)> = None;
        let mut need_props_shot: Option<(u32, PathBuf)> = None;

        let tray_events: Vec<TrayEvent> = tray_handle
            .as_ref()
            .map(|tr| tr.poll_events())
            .unwrap_or_default();
        for ev in tray_events {
            match ev {
                TrayEvent::Activate => {
                    if visible && cfg.keep_running {
                        need_hide = true;
                    } else {
                        need_show = true;
                    }
                }
                TrayEvent::ContextMenu(tx, ty) => {
                    if let Some(act) = show_tray_context_menu(
                        &mut xui,
                        visible,
                        tx,
                        ty,
                        &mut tel,
                        &mut cfg,
                        &mut ui,
                        &mut last_tick,
                        &mut tray_handle,
                    ) {
                        match act.as_str() {
                            "toggle_show" => {
                                if visible {
                                    need_hide = true;
                                } else {
                                    need_show = true;
                                }
                            }
                            "always_on_top" => {
                                cfg.always_on_top = !cfg.always_on_top;
                                if let Some(ref x) = xui {
                                    x.apply_always_on_top(cfg.always_on_top);
                                }
                                cfg.save();
                                dirty = true;
                            }
                            "quit" => quit = true,
                            _ => {}
                        }
                    }
                }
            }
        }

        server.poll_once(|line, _peer_pid| {
            let trimmed = line.trim();
            if trimmed == "PING" {
                return Some("PONG".into());
            }
            if trimmed == "QUIT" {
                quit = true;
                return Some("OK".into());
            }
            if trimmed == "SHOW" {
                need_show = true;
                return Some("OK".into());
            }
            if trimmed == "HIDE" {
                need_hide = true;
                return Some("OK".into());
            }
            if let Some(rest) = trimmed.strip_prefix("SET ") {
                if let Some((k, vraw)) = rest.trim().split_once(' ') {
                    let parsed = serde_json::from_str::<Value>(vraw.trim())
                        .unwrap_or_else(|_| Value::String(vraw.trim().to_string()));
                    match apply_live_config_key(&mut cfg, &mut tel, xui.as_mut(), k.trim(), &parsed) {
                        Ok(()) => {
                            cfg.save();
                            sync_tray(&mut tray_handle, tray_allowed && cfg.tray_icon, &tel);
                            dirty = true;
                            return Some("OK".into());
                        }
                        Err(e) => return Some(format!("ERR {e}")),
                    }
                }
                return Some("ERR args".into());
            }
            if let Some(rest) = trimmed.strip_prefix("TAB ") {
                ui.tab = MainTab::from_name(rest.trim());
                ui.scroll_row = 0;
                ui.h_scroll = 0;
                ui.hover_col_divider = None;
                if ui.tab == MainTab::Startup {
                    tel.ensure_startup_loaded();
                } else if ui.tab == MainTab::Services {
                    tel.ensure_services_loaded();
                } else if ui.tab == MainTab::AppHistory {
                    tel.ensure_history_loaded();
                }
                need_show = true;
                dirty = true;
                return Some("OK".into());
            }
            if let Some(rest) = trimmed.strip_prefix("PERF ") {
                ui.tab = MainTab::Performance;
                ui.perf_sel = parse_perf_item(rest.trim(), tel.disks.len(), tel.nets.len(), tel.gpus.len());
                need_show = true;
                dirty = true;
                return Some("OK".into());
            }
            if let Some(rest) = trimmed.strip_prefix("PERCORE ") {
                cfg.cpu_per_core = matches!(rest.trim(), "1" | "true" | "on");
                cfg.save();
                dirty = true;
                return Some("OK".into());
            }
            if let Some(rest) = trimmed.strip_prefix("KERNEL_TIMES ") {
                cfg.show_kernel_times = matches!(rest.trim(), "1" | "true" | "on");
                cfg.save();
                dirty = true;
                return Some("OK".into());
            }
            if let Some(rest) = trimmed.strip_prefix("THEME ") {
                cfg.theme_mode = rest.trim().to_ascii_lowercase();
                dirty = true;
                return Some("OK".into());
            }
            if let Some(rest) = trimmed.strip_prefix("SHOT ") {
                if !is_taskmgr_test_mode() {
                    return Some("ERR SHOT disabled outside test mode".into());
                }
                let p = PathBuf::from(rest.trim());
                if let Err(e) = validate_shot_dest(&p) {
                    return Some(format!("ERR {e}"));
                }
                need_shot = Some(p);
                return Some("OK".into());
            }
            if let Some(rest) = trimmed.strip_prefix("SHOT_OPTIONS_MENU ") {
                if !is_taskmgr_test_mode() {
                    return Some("ERR SHOT disabled outside test mode".into());
                }
                let p = PathBuf::from(rest.trim());
                if let Err(e) = validate_shot_dest(&p) {
                    return Some(format!("ERR {e}"));
                }
                need_opt_menu_shot = Some(p);
                return Some("OK".into());
            }
            if let Some(rest) = trimmed.strip_prefix("SHOT_AFFINITY ") {
                if !is_taskmgr_test_mode() {
                    return Some("ERR SHOT disabled outside test mode".into());
                }
                let mut parts = rest.trim().splitn(2, ' ');
                if let (Some(ps), Some(path)) = (parts.next(), parts.next()) {
                    if let Ok(pid) = ps.parse::<u32>() {
                        let p = PathBuf::from(path.trim());
                        if let Err(e) = validate_shot_dest(&p) {
                            return Some(format!("ERR {e}"));
                        }
                        need_aff_shot = Some((pid, p));
                        return Some("OK".into());
                    }
                }
                return Some("ERR args".into());
            }
            if let Some(rest) = trimmed.strip_prefix("SHOT_PROPERTIES ") {
                if !is_taskmgr_test_mode() {
                    return Some("ERR SHOT disabled outside test mode".into());
                }
                let mut parts = rest.trim().splitn(2, ' ');
                if let (Some(ps), Some(path)) = (parts.next(), parts.next()) {
                    if let Ok(pid) = ps.parse::<u32>() {
                        let p = PathBuf::from(path.trim());
                        if let Err(e) = validate_shot_dest(&p) {
                            return Some(format!("ERR {e}"));
                        }
                        need_props_shot = Some((pid, p));
                        return Some("OK".into());
                    }
                }
                return Some("ERR args".into());
            }
            if let Some(rest) = trimmed.strip_prefix("GPU_SLOT ") {
                let mut parts = rest.split_whitespace();
                if let (Some(is), Some(mid)) = (parts.next(), parts.next()) {
                    if let Ok(idx) = is.parse::<usize>() {
                        if cfg.set_gpu_slot(idx, mid) {
                            cfg.save();
                            dirty = true;
                        }
                        return Some("OK".into());
                    }
                }
                return Some("ERR args".into());
            }
            if let Some(rest) = trimmed.strip_prefix("SUMMARY ") {
                let want = if matches!(rest.trim(), "1" | "true" | "on") { 1 } else { 0 };
                if want != ui.summary_mode {
                    ui.tab = MainTab::Performance;
                    if let Some(ref mut x) = xui {
                        set_summary_mode(x, &mut ui, &tel, &mut saved_summary_geom, want);
                    } else {
                        ui.summary_mode = want;
                    }
                    dirty = true;
                }
                return Some("OK".into());
            }
            if let Some(rest) = trimmed.strip_prefix("GRAPH_SUMMARY ") {
                let want = if matches!(rest.trim(), "1" | "true" | "on") { 2 } else { 0 };
                if want != ui.summary_mode {
                    ui.tab = MainTab::Performance;
                    if let Some(ref mut x) = xui {
                        set_summary_mode(x, &mut ui, &tel, &mut saved_summary_geom, want);
                    } else {
                        ui.summary_mode = want;
                    }
                    dirty = true;
                }
                return Some("OK".into());
            }
            if let Some(rest) = trimmed.strip_prefix("RESIZE ") {
                let mut parts = rest.split_whitespace();
                if let (Some(ws), Some(hs)) = (parts.next(), parts.next()) {
                    if let (Ok(lw), Ok(lh)) = (ws.parse::<i32>(), hs.parse::<i32>()) {
                        if let Some(ref mut x) = xui {
                            x.resize_logical(lw.max(160), lh.max(110));
                            dirty = true;
                        }
                    }
                }
                return Some("OK".into());
            }
            if let Some(rest) = trimmed.strip_prefix("MOVE ") {
                let mut parts = rest.split_whitespace();
                if let (Some(xs), Some(ys)) = (parts.next(), parts.next()) {
                    if let (Ok(px), Ok(py)) = (xs.parse::<i32>(), ys.parse::<i32>()) {
                        if let Some(ref mut x) = xui {
                            x.move_to_px(px, py);
                            dirty = true;
                        }
                    }
                }
                return Some("OK".into());
            }
            if trimmed == "STATUS" {
                let mut tab_rects = serde_json::Map::new();
                let mut side_rects = serde_json::Map::new();
                let mut menu_rects = serde_json::Map::new();
                let mut col_rects = serde_json::Map::new();
                let mut col_div_rects = serde_json::Map::new();
                let mut gpu_cap_rects = serde_json::Map::new();
                let mut gpu_graph_rects = serde_json::Map::new();
                let mut fewer_rect = Value::Null;
                let mut first_row_rect = Value::Null;
                let mut end_btn_rect = Value::Null;
                let mut perf_graph_rect = Value::Null;
                let mut user_chevron_rect = Value::Null;
                let mut tab_scroll_right_rect = Value::Null;
                if let Some(ref x) = xui {
                    for h in &x.hits {
                        let r = json!([h.x, h.y, h.w, h.h]);
                        match &h.target {
                            HitTarget::Tab(t) => { tab_rects.insert(t.key().into(), r); }
                            HitTarget::PerfSidebar { item, .. } => { side_rects.insert(perf_item_key(item), r); }
                            HitTarget::Menu(i) => { menu_rects.insert(i.to_string(), r); }
                            HitTarget::SortCol(c) => { col_rects.insert(sort_col_key(*c).into(), r); }
                            HitTarget::ColDivider { col, .. } => { col_div_rects.insert(col.to_string(), r); }
                            HitTarget::GpuSlotCaption(i) => { gpu_cap_rects.insert(i.to_string(), r); }
                            HitTarget::GpuSlotGraph(i) => { gpu_graph_rects.insert(i.to_string(), r); }
                            HitTarget::ToggleFewer => { fewer_rect = r; }
                            HitTarget::FooterAction => { end_btn_rect = r; }
                            HitTarget::PerfGraphArea => { if perf_graph_rect.is_null() { perf_graph_rect = r; } }
                            HitTarget::UserChevron(_) => { if user_chevron_rect.is_null() { user_chevron_rect = r; } }
                            HitTarget::TabScrollRight => { tab_scroll_right_rect = r; }
                            HitTarget::ProcRow { .. }
                            | HitTarget::DetailRow { .. }
                            | HitTarget::ServiceRow(_)
                            | HitTarget::StartupRow(_)
                            | HitTarget::AppHistRow { .. }
                            | HitTarget::UserRow(_)
                                if first_row_rect.is_null() =>
                            {
                                first_row_rect = r;
                            }
                            _ => {}
                        }
                    }
                }
                let (win_x, win_y) = xui.as_ref().map(|x| x.window_root_origin()).unwrap_or((0, 0));
                let (outer_x, outer_y, win_w, win_h) = xui
                    .as_ref()
                    .map(|x| x.query_outer_geometry())
                    .unwrap_or((0, 0, 0, 0));
                let shm_alloc = xui.as_ref().is_some_and(|x| x.shm_allocated());
                let cur_name = xui
                    .as_ref()
                    .map(|x| match x.cursors.current() {
                        CursorKind::ResizeEW => "resize_ew",
                        _ => "arrow",
                    })
                    .unwrap_or("arrow");
                let active_col_widths = if !ui.fewer {
                    ui.tab.table_kind().map(|tk| {
                        ui.col_widths
                            .effective(tk, ui.last_table_view_w_log.max(320))
                    })
                } else {
                    None
                };
                let rects_json = json!({
                    "tabs": tab_rects,
                    "sidebar": side_rects,
                    "menus": menu_rects,
                    "cols": col_rects,
                    "col_dividers": col_div_rects,
                    "gpu_captions": gpu_cap_rects,
                    "gpu_graphs": gpu_graph_rects,
                    "fewer": fewer_rect,
                    "first_row": first_row_rect,
                    "end_btn": end_btn_rect,
                    "perf_graph": perf_graph_rect,
                    "user_chevron": user_chevron_rect,
                    "tab_scroll_right": tab_scroll_right_rect,
                });
                let gpu_name = tel
                    .primary_gpu()
                    .map(|g| g.sample.name.as_str())
                    .unwrap_or("");
                let mut obj = serde_json::Map::new();
                obj.insert("running".into(), json!(true));
                obj.insert("pid".into(), json!(std::process::id()));
                obj.insert("visible".into(), json!(visible));
                obj.insert("shm_allocated".into(), json!(shm_alloc));
                obj.insert("cursor".into(), json!(cur_name));
                obj.insert("col_widths".into(), json!(active_col_widths));
                obj.insert("h_scroll".into(), json!(ui.h_scroll));
                obj.insert("history_len".into(), json!(cfg.span));
                obj.insert("win_x".into(), json!(win_x));
                obj.insert("win_y".into(), json!(win_y));
                obj.insert("outer_x".into(), json!(outer_x));
                obj.insert("outer_y".into(), json!(outer_y));
                obj.insert("win_w".into(), json!(win_w));
                obj.insert("win_h".into(), json!(win_h));
                obj.insert("tab".into(), json!(ui.tab.key()));
                obj.insert("tab_scroll".into(), json!(ui.tab_scroll));
                obj.insert("summary_view".into(), json!(ui.summary_mode == 1));
                obj.insert("summary_mode".into(), json!(ui.summary_mode));
                obj.insert("cpu_per_core".into(), json!(cfg.cpu_per_core));
                obj.insert("show_kernel_times".into(), json!(cfg.show_kernel_times));
                obj.insert("always_on_top".into(), json!(cfg.always_on_top));
                obj.insert("tray_active".into(), json!(tray_handle.is_some()));
                obj.insert("perf_item".into(), json!(perf_item_key(&ui.perf_sel)));
                obj.insert("perf_order".into(), json!(ui.perf_card_ids));
                obj.insert("gpu_slots".into(), json!(cfg.normalized_gpu_slots()));
                obj.insert("gpu_count".into(), json!(tel.gpus.len()));
                obj.insert("fewer".into(), json!(ui.fewer));
                obj.insert("sort_col".into(), json!(sort_col_key(ui.sort_col)));
                obj.insert("sort_asc".into(), json!(ui.sort_asc));
                obj.insert("scroll_row".into(), json!(ui.scroll_row));
                obj.insert("selected_pid".into(), json!(ui.selected_pid));
                obj.insert("selected_proc_key".into(), json!(ui.selected_proc_key));
                obj.insert("search_text".into(), json!(ui.search_text));
                obj.insert("proc_count".into(), json!(tel.procs.len()));
                obj.insert("users_count".into(), json!(tel.users.len()));
                obj.insert("users_expanded".into(), json!(ui.expanded_users.len()));
                obj.insert("disk_count".into(), json!(tel.disks.len()));
                obj.insert("net_count".into(), json!(tel.nets.len()));
                obj.insert("mem_paged_kb".into(), json!(tel.mem_sreclaim_kb));
                obj.insert("mem_nonpaged_kb".into(), json!(tel.mem_sunreclaim_kb));
                obj.insert("gpu_available".into(), json!(!tel.gpus.is_empty()));
                obj.insert("gpu_name".into(), json!(gpu_name));
                obj.insert("theme_light".into(), json!(cfg.effective_light()));
                obj.insert("ui_style".into(), json!(theme_tm::ui_style().as_str()));
                obj.insert("open_ms".into(), json!(last_open_ms));
                obj.insert("rects".into(), rects_json);
                return Some(Value::Object(obj).to_string());
            }
            Some("ERR unknown".into())
        });

        if need_show {
            let cur_loc_m = fs::metadata(&locale_watch_path).and_then(|m| m.modified()).ok();
            if cur_loc_m != last_locale_mtime {
                last_locale_mtime = cur_loc_m;
                i18n::reload_active_locale();
                if let Some(ref x) = xui {
                    x.update_title();
                }
            }
            let t0 = Instant::now();
            visible = true;
            tel.set_gpu_active(true);
            if xui.is_none() {
                xui = XUi::create(ui.fewer, cfg.always_on_top, |s| cfg.saved_normal_geom(s), &cfg.font_family);
            }
            if let Some(ref mut x) = xui {
                let mut ap = x.query_app_pids();
                include_self_if_mapped(&mut ap, true, std::process::id());
                tel.sample_sys(true, Some(&ap));
                x.map_and_paint(&tel, &cfg, &mut ui);
            }
            last_open_ms = t0.elapsed().as_secs_f64() * 1000.0;
            dirty = false;
        }
        if need_hide {
            save_window_state(xui.as_ref(), &ui, &mut cfg, saved_summary_geom);
            visible = false;
            if let Some(x) = xui.take() {
                x.destroy();
            }
            tel.save_app_history_to_disk();
    tel.set_gpu_active(false);
            tel.release_hidden_caches();
            shm_surface::trim_heap();
            dirty = false;
        }
        if let Some(sp) = need_shot {
            if let Some(ref mut x) = xui {
                x.paint(&tel, &cfg, &mut ui);
                let _ = save_via_exclusive_temp(&sp, |tmp| x.surf.save_png(tmp));
            }
        }
        if let Some(mp) = need_opt_menu_shot {
            if let Some(ref mut x) = xui {
                let items = build_options_menu(&cfg);
                let _ = save_via_exclusive_temp(&mp, |tmp| {
                    save_menu_png_themed(
                        &x.conn,
                        &mut x.text,
                        &mut x.icons,
                        &items,
                        None,
                        x.scale,
                        Some(cfg.effective_light()),
                        tmp,
                    )
                });
            }
        }
        if let Some((pid, path)) = need_aff_shot {
            if let Some(ref mut x) = xui {
                let name = tel
                    .procs
                    .iter()
                    .find(|p| p.pid == pid)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| format!("PID {pid}"));
                let _ = save_via_exclusive_temp(&path, |tmp| {
                    dialogs::save_affinity_dialog_png(
                        &x.conn,
                        &mut x.text,
                        x.scale,
                        cfg.effective_light(),
                        pid,
                        &name,
                        tel.cpu_meta.logical as usize,
                        tmp,
                    );
                    Ok(())
                });
            }
        }
        if let Some((pid, path)) = need_props_shot {
            if let Some(ref mut x) = xui {
                if let Some(info) = read_process_details(pid, &tel.procs, tel.cpu_meta.logical as usize) {
                    let _ = save_via_exclusive_temp(&path, |tmp| {
                        dialogs::save_properties_dialog_png(
                            &x.conn,
                            &mut x.text,
                            x.scale,
                            cfg.effective_light(),
                            &info,
                            tmp,
                        );
                        Ok(())
                    });
                }
            }
        }

        // 3. Drain & coalesce ALL pending X11 events (zero stutter / zero flicker!)
        if visible {
            let mut close_requested = false;
            let mut hide_requested = false;
            let mut deferred_menu: Option<(usize, i32, i32)> = None;
            let mut deferred_span: Option<(i32, i32)> = None;
            let mut deferred_speed: Option<(i32, i32)> = None;
            let mut deferred_gpu_slot: Option<(usize, i32, i32)> = None;
            let mut deferred_ctx: Option<DeferredCtx> = None;
            let mut restored = false;

            if let Some(ref mut x) = xui {
                while let Ok(Some(ev)) = x.conn.poll_for_event() {
                    pending_xevents.push_back(ev);
                }
                while let Some(ev) = pending_xevents.pop_front() {
                    if let Some(ch) = x.win_scale.on_event(&x.conn, &ev) {
                        x.apply_scale_change(ch.new, &mut ui);
                        drag_side = None;
                        drag_gpu = None;
                        col_drag = None;
                        perf_div_drag = None;
                        pressed_action = None;
                        dirty = true;
                    }
                    match ev {
                        Event::Expose(_) => {
                            dirty = true;
                        }
                        Event::ConfigureNotify(e) => {
                            let nw = e.width as u32;
                            let nh = e.height as u32;
                            if nw != x.width || nh != x.height {
                                x.width = nw;
                                x.height = nh;
                                dirty = true;
                            }
                        }
                        Event::ClientMessage(e) => {
                            if e.type_ == x.atoms.wm_protocols
                                && e.data.as_data32()[0] == x.atoms.wm_delete
                            {
                                close_requested = true;
                            }
                        }
                        Event::PropertyNotify(e) => {
                            if e.atom == x.atoms.wm_state && e.window == x.win {
                                // One round trip per WM_STATE change, never per tick.
                                let now_iconic = x.is_iconic_state();
                                restored |= x.set_iconic(now_iconic);
                                if now_iconic && cfg.hide_when_minimized && tray_handle.is_some() {
                                    hide_requested = true;
                                }
                            }
                        }
                        Event::UnmapNotify(e) if e.window == x.win => {
                            x.set_iconic(true);
                        }
                        Event::MapNotify(e) if e.window == x.win => {
                            restored |= x.set_iconic(false);
                        }
                        Event::SelectionRequest(req) => {
                            if let Some(ref clip) = x.clip {
                                let _ = clip.handle_selection_request(&x.conn, &req);
                            }
                        }
                        Event::SelectionClear(ev) => {
                            if let Some(ref mut clip) = x.clip {
                                clip.handle_selection_clear(&ev);
                            }
                        }
                        Event::MappingNotify(_) => {
                            x.pkeys = PhysicalKeys::from_connection(&x.conn);
                            x.keymap = nfua_common_rs::xkb::CoreKeymap::from_connection(&x.conn);
                            x.level3 = nfua_common_rs::xkb::level3_mask(&x.conn, &x.keymap);
                        }
                        ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, x.xkb_event) => {
                            x.pkeys = PhysicalKeys::from_connection(&x.conn);
                            x.keymap = nfua_common_rs::xkb::CoreKeymap::from_connection(&x.conn);
                            x.level3 = nfua_common_rs::xkb::level3_mask(&x.conn, &x.keymap);
                        }
                        Event::LeaveNotify(_) => {
                            if col_drag.is_none() && perf_div_drag.is_none() && !ui.search_dragging && !ui.dragging_perf_scroll {
                                x.set_cursor(CursorKind::Arrow);
                                let div_changed = ui.hover_col_divider.take().is_some()
                                    || std::mem::take(&mut ui.hover_perf_divider);
                                if ui.last_hover_target.is_some() || div_changed {
                                    ui.hover_xy = (-1, -1);
                                    ui.last_hover_target = None;
                                    dirty = true;
                                } else {
                                    ui.hover_xy = (-1, -1);
                                }
                            }
                        }
                        Event::MotionNotify(e) => {
                            let mx = e.event_x as i32;
                            let my = e.event_y as i32;
                            ui.hover_xy = (mx, my);
                            if let Some((start_x_px, start_w_log, ref mut moved)) = perf_div_drag {
                                let sc = x.scale.max(0.5);
                                let dx_log = ((mx - start_x_px) as f32 / sc).round() as i32;
                                let max_log = (((x.width as f32 / sc) * 0.58).round() as i32).clamp(140, 520);
                                let new_w = (start_w_log + dx_log).clamp(140, max_log);
                                if ui.perf_side_w_log != Some(new_w) {
                                    ui.perf_side_w_log = Some(new_w);
                                    *moved = true;
                                    dirty = true;
                                }
                                x.set_cursor(CursorKind::ResizeEW);
                            } else if ui.dragging_perf_scroll {
                                let max_sc = ui.perf_total_cards.saturating_sub(ui.perf_vis_cards);
                                let next = crate::render::scroll_offset_for_drag(
                                    my,
                                    ui.perf_scroll_grab_off,
                                    ui.perf_scroll_track_y,
                                    ui.perf_scroll_track_h,
                                    ui.perf_scroll_thumb_h,
                                    max_sc as i64,
                                ) as usize;
                                if ui.perf_side_scroll != next {
                                    ui.perf_side_scroll = next;
                                    dirty = true;
                                }
                            } else if let Some(ref mut drag) = col_drag {
                                let dx_log = ((mx - drag.start_x_px) as f32 / x.scale.max(0.5)).round() as i32;
                                let new_w = (drag.start_w_log + dx_log).clamp(COL_MIN_LOGICAL, COL_MAX_LOGICAL);
                                if ui.col_widths.set_col(drag.tab, drag.col, new_w, drag.tw_log) {
                                    drag.moved = true;
                                    dirty = true;
                                }
                                x.set_cursor(CursorKind::ResizeEW);
                            } else if ui.search_dragging {
                                let pos = hit_search_char_index(&ui, &mut x.text, mx, x.scale);
                                if ui.search_cursor != pos {
                                    ui.search_cursor = pos;
                                    dirty = true;
                                }
                                x.set_cursor(CursorKind::Text);
                            } else if ui.dragging_scroll {
                                if update_scroll_from_y(&mut ui, my) {
                                    dirty = true;
                                }
                            } else if ui.dragging_hscroll {
                                if update_hscroll_from_x(&mut ui, mx) {
                                    dirty = true;
                                }
                            } else if let Some((_, start_y, _)) = drag_side {
                                let thresh = (6.0 * x.scale).round() as i32;
                                if (my - start_y).abs() >= thresh || ui.drag_side_insert.is_some() {
                                    let rel = ((my - ui.perf_side_y) as f32 / ui.perf_card_h.max(1) as f32).round() as isize;
                                    let ins = (rel + ui.perf_side_scroll as isize)
                                        .clamp(0, ui.perf_card_ids.len() as isize) as usize;
                                    if ui.drag_side_insert != Some(ins) {
                                        ui.drag_side_insert = Some(ins);
                                        dirty = true;
                                    }
                                }
                            } else if let Some((from_slot, sx, sy)) = drag_gpu {
                                let thresh = (8.0 * x.scale).round() as i32;
                                if (mx - sx).abs() >= thresh || (my - sy).abs() >= thresh || ui.drag_gpu_slot.is_some() {
                                    ui.drag_gpu_slot = Some(from_slot);
                                    let over = x.hit_at(mx, my).and_then(|h| match h.target {
                                        HitTarget::GpuSlotGraph(s) | HitTarget::GpuSlotCaption(s) => Some(s),
                                        _ => None,
                                    });
                                    if ui.drag_gpu_target != over {
                                        ui.drag_gpu_target = over;
                                        dirty = true;
                                    }
                                }
                            } else {
                                // Zero repaints when moving mouse across chart/background or inside same hit target!
                                let new_hov = x.hit_at(mx, my).map(|h| h.target);
                                let new_div = match &new_hov {
                                    Some(HitTarget::ColDivider { tab, col }) => Some((*tab, *col)),
                                    _ => None,
                                };
                                let new_perf_div = matches!(new_hov, Some(HitTarget::PerfSideDivider));
                                x.set_cursor(if new_div.is_some() || new_perf_div {
                                    CursorKind::ResizeEW
                                } else if matches!(new_hov, Some(HitTarget::SearchBox)) {
                                    CursorKind::Text
                                } else {
                                    CursorKind::Arrow
                                });
                                if new_div != ui.hover_col_divider {
                                    ui.hover_col_divider = new_div;
                                    dirty = true;
                                }
                                if new_perf_div != ui.hover_perf_divider {
                                    ui.hover_perf_divider = new_perf_div;
                                    dirty = true;
                                }
                                if new_hov != ui.last_hover_target {
                                    ui.last_hover_target = new_hov;
                                    dirty = true;
                                }
                            }
                        }
                        Event::ButtonRelease(e) => {
                            if ui.search_dragging {
                                ui.search_dragging = false;
                                if ui.search_sel_anchor == Some(ui.search_cursor) {
                                    ui.search_sel_anchor = None;
                                }
                                dirty = true;
                            }
                            if let Some((_, _, moved)) = perf_div_drag.take() {
                                ui.active_perf_div_drag = false;
                                if moved {
                                    cfg.perf_side_w_log = ui.perf_side_w_log;
                                    cfg.save();
                                }
                                dirty = true;
                            }
                            if ui.dragging_perf_scroll {
                                ui.dragging_perf_scroll = false;
                                dirty = true;
                            }
                            if let Some(drag) = col_drag.take() {
                                ui.active_col_drag = None;
                                if drag.moved {
                                    ui.col_widths.save();
                                }
                                dirty = true;
                            }
                            if ui.dragging_scroll {
                                ui.dragging_scroll = false;
                                dirty = true;
                            }
                            if ui.dragging_hscroll {
                                ui.dragging_hscroll = false;
                                dirty = true;
                            }
                            if let Some((from_idx, _, item)) = drag_side.take() {
                                if let Some(ins) = ui.drag_side_insert.take() {
                                    let mut order = ui.perf_card_ids.clone();
                                    if from_idx < order.len() {
                                        let moved = order.remove(from_idx);
                                        let target = if ins > from_idx { ins - 1 } else { ins };
                                        let pos = target.min(order.len());
                                        order.insert(pos, moved);
                                        cfg.perf_order = order;
                                        cfg.save_perf_order();
                                    }
                                    ui.perf_sel = item;
                                } else {
                                    ui.perf_sel = item;
                                }
                                dirty = true;
                            }
                            if let Some((from_slot, _, _)) = drag_gpu.take() {
                                ui.drag_gpu_slot = None;
                                if let Some(to_slot) = ui.drag_gpu_target.take() {
                                    if cfg.swap_gpu_slots(from_slot, to_slot) {
                                        cfg.save();
                                    }
                                    dirty = true;
                                }
                            }
                            if e.detail == 1 {
                                if let Some(armed) = pressed_action.take() {
                                    let mx = e.event_x as i32;
                                    let my = e.event_y as i32;
                                    let now_hit = x.hit_at(mx, my).map(|h| h.target);
                                    if now_hit.as_ref() == Some(&armed) {
                                        match armed {
                                            HitTarget::FooterAction => {
                                                if !ui.fewer && ui.tab == MainTab::Startup {
                                                    if let Some(i) = ui.selected_startup {
                                                        tel.toggle_startup(i);
                                                    }
                                                } else {
                                                    confirm_and_end_selected(x, &tel, &cfg, &ui);
                                                }
                                            }
                                            HitTarget::MemFreeRam => {
                                                if ui.free_ram.start() {
                                                    match memtools::BgCall::spawn("nfua-tm-freeram", memtools::reclaim_memory) {
                                                        Ok(job) => free_ram_job = Some(job),
                                                        Err(e) => ui.free_ram.finish(
                                                            Err(memtools::ReclaimError::Failed(e.to_string())),
                                                            memtools::is_uk(),
                                                        ),
                                                    }
                                                }
                                            }
                                            HitTarget::MemTrimApps => {
                                                show_trim_apps(x, &cfg, &tel);
                                            }
                                            HitTarget::ClearAppHistory => {
                                                let is_uk = i18n::active_locale() == "uk";
                                                let conn = &x.conn;
                                                let win = x.win;
                                                let gc = x.gc;
                                                let depth = x.depth;
                                                let surf = &x.surf;
                                                let ok = dialogs::show_confirm_dialog(
                                                    conn,
                                                    x.screen_num,
                                                    win,
                                                    &mut x.text,
                                                    &x.pkeys,
                                                    x.scale,
                                                    cfg.effective_light(),
                                                    i18n::tr("Task Manager"),
                                                    if is_uk {
                                                        "Видалити журнал використання?"
                                                    } else {
                                                        "Delete usage history?"
                                                    },
                                                    if is_uk {
                                                        "Усі збережені лічильники ЦП, мережі та ГП для програм буде очищено. Цю дію неможливо скасувати."
                                                    } else {
                                                        "This clears all recorded CPU, network, and GPU usage counters for apps. This cannot be undone."
                                                    },
                                                    i18n::tr("Delete"),
                                                    true,
                                                    || {
                                                        let _ = surf.present(conn, win, gc, depth);
                                                    },
                                                );
                                                if ok {
                                                    tel.clear_app_history();
                                                }
                                            }
                                            HitTarget::SearchClear => {
                                                ui.search_clear();
                                                ui.scroll_row = 0;
                                                ui.search_focused = true;
                                            }
                                            _ => {}
                                        }
                                    }
                                    dirty = true;
                                }
                            }
                        }
                        Event::ButtonPress(e) => {
                            let mx = e.event_x as i32;
                            let my = e.event_y as i32;
                            ui.hover_xy = (mx, my);
                            if e.detail == 6 || e.detail == 7 {
                                let max_h = (ui.last_table_total_w_log - ui.last_table_view_w_log).max(0);
                                if max_h > 0 {
                                    if e.detail == 7 {
                                        ui.h_scroll = (ui.h_scroll + 48).min(max_h);
                                    } else {
                                        ui.h_scroll = (ui.h_scroll - 48).max(0);
                                    }
                                    dirty = true;
                                }
                                continue;
                            }
                            if e.detail == 4 || e.detail == 5 {
                                // Shift+Wheel scrolls horizontally when table overflows; plain wheel scrolls vertically!
                                let shift_held = (u16::from(e.state) & 1) != 0;
                                let down = e.detail == 5;
                                let max_h = (ui.last_table_total_w_log - ui.last_table_view_w_log).max(0);
                                if shift_held && max_h > 0 && ui.tab != MainTab::Performance {
                                    if down {
                                        ui.h_scroll = (ui.h_scroll + 48).min(max_h);
                                    } else {
                                        ui.h_scroll = (ui.h_scroll - 48).max(0);
                                    }
                                    dirty = true;
                                    continue;
                                }
                                let side_w = ui.last_perf_side_w_px.max((140.0 * x.scale).round() as i32);
                                if ui.tab == MainTab::Performance && ui.summary_mode != 2 && mx < side_w {
                                    if down {
                                        ui.perf_side_scroll = ui.perf_side_scroll.saturating_add(1);
                                    } else {
                                        ui.perf_side_scroll = ui.perf_side_scroll.saturating_sub(1);
                                    }
                                } else {
                                    let max_sc = ui.last_total_rows.saturating_sub(ui.last_vis_rows);
                                    if down {
                                        ui.scroll_row = (ui.scroll_row + 3).min(max_sc);
                                    } else {
                                        ui.scroll_row = ui.scroll_row.saturating_sub(3);
                                    }
                                }
                                dirty = true;
                                continue;
                            }
                            if e.detail == 3 {
                                // Right-click context menus across ALL tabs!
                                let rx = e.root_x as i32;
                                let ry = e.root_y as i32;
                                if let Some(hit) = x.hit_at(mx, my) {
                                    match hit.target {
                                        HitTarget::SortCol(sc) => {
                                            if let Some(tab) = ui.tab.table_kind() {
                                                deferred_ctx = Some(DeferredCtx::ColHeader {
                                                    rx,
                                                    ry,
                                                    tab,
                                                    col: sort_col_index(tab, sc),
                                                });
                                            }
                                        }
                                        HitTarget::AppHistSort(col) => {
                                            deferred_ctx = Some(DeferredCtx::ColHeader {
                                                rx,
                                                ry,
                                                tab: TableKind::AppHistory,
                                                col: Some(col),
                                            });
                                        }
                                        HitTarget::ColHeader { tab, col }
                                        | HitTarget::ColDivider { tab, col } => {
                                            deferred_ctx = Some(DeferredCtx::ColHeader {
                                                rx,
                                                ry,
                                                tab,
                                                col: Some(col),
                                            });
                                        }
                                        HitTarget::ProcRow { key, pid } => {
                                            ui.selected_proc_key = Some(key.clone());
                                            ui.selected_pid = Some(pid);
                                            deferred_ctx = Some(DeferredCtx::Proc { rx, ry, pid, group_key: Some(key) });
                                        }
                                        HitTarget::DetailRow { pid } => {
                                            ui.selected_proc_key = None;
                                            ui.selected_pid = Some(pid);
                                            deferred_ctx = Some(DeferredCtx::Detail { rx, ry, pid });
                                        }
                                        HitTarget::ServiceRow(idx) => {
                                            ui.selected_service = Some(idx);
                                            deferred_ctx = Some(DeferredCtx::Service { rx, ry, idx });
                                        }
                                        HitTarget::AppHistRow { key, name } => {
                                            ui.selected_app_hist = Some(key.clone());
                                            deferred_ctx = Some(DeferredCtx::AppHist { rx, ry, key, name });
                                        }
                                        HitTarget::StartupRow(idx) => {
                                            ui.selected_startup = Some(idx);
                                            deferred_ctx = Some(DeferredCtx::Startup { rx, ry, idx });
                                        }
                                        HitTarget::UserRow(uid) => {
                                            ui.selected_user_uid = Some(uid);
                                            ui.selected_user_group = None;
                                            deferred_ctx = Some(DeferredCtx::User { rx, ry, uid, group_key: None, pid: None });
                                        }
                                        HitTarget::UserGroupRow { uid, key, pid } => {
                                            ui.selected_user_uid = Some(uid);
                                            ui.selected_user_group = Some(key.clone());
                                            ui.selected_pid = Some(pid);
                                            deferred_ctx = Some(DeferredCtx::User { rx, ry, uid, group_key: Some(key), pid: Some(pid) });
                                        }
                                        HitTarget::UserProcRow { pid } => {
                                            ui.selected_user_group = None;
                                            ui.selected_pid = Some(pid);
                                            deferred_ctx = Some(DeferredCtx::User { rx, ry, uid: 0, group_key: None, pid: Some(pid) });
                                        }
                                        HitTarget::GpuSlotGraph(slot) | HitTarget::GpuSlotCaption(slot) => {
                                            deferred_ctx = Some(DeferredCtx::GpuGraph { rx, ry, slot });
                                        }
                                        HitTarget::PerfSidebar { .. } | HitTarget::PerfSidebarBg => {
                                            deferred_ctx = Some(DeferredCtx::PerfSide { rx, ry });
                                        }
                                        HitTarget::PerfGraphArea => {
                                            deferred_ctx = Some(DeferredCtx::PerfGraph { rx, ry });
                                        }
                                        _ => {}
                                    }
                                }
                                dirty = true;
                                continue;
                            }
                            if e.detail == 1 {
                                let now_click = Instant::now();
                                let same_spot = last_click_time.is_some_and(|t| {
                                    now_click.duration_since(t) <= Duration::from_millis(400)
                                        && (mx - last_click_xy.0).abs() <= (10.0 * x.scale).round() as i32
                                        && (my - last_click_xy.1).abs() <= (10.0 * x.scale).round() as i32
                                });
                                last_click_count = if same_spot { (last_click_count % 3) + 1 } else { 1 };
                                last_click_time = Some(now_click);
                                last_click_xy = (mx, my);
                                let is_dbl_click = last_click_count == 2;
                                let click_shift = (u16::from(e.state) & 1) != 0;

                                let hit = x.hit_at(mx, my);
                                if !matches!(
                                    hit.as_ref().map(|h| &h.target),
                                    Some(HitTarget::SearchBox | HitTarget::SearchClear)
                                ) {
                                    ui.search_focused = false;
                                    ui.search_dragging = false;
                                    ui.search_sel_anchor = None;
                                }
                                if let Some(hit) = hit {
                                    match hit.target {
                                        HitTarget::Menu(idx) => {
                                            deferred_menu = Some((idx, hit.x, hit.y + hit.h));
                                        }
                                        HitTarget::Tab(t) => {
                                            switch_main_tab(x, &mut ui, &mut tel, t);
                                        }
                                        HitTarget::TabScrollLeft => {
                                            ui.tab_scroll = ui.tab_scroll.saturating_sub(1);
                                        }
                                        HitTarget::TabScrollRight => {
                                            ui.tab_scroll = (ui.tab_scroll + 1).min(6);
                                        }
                                        HitTarget::SearchBox => {
                                            ui.search_focused = true;
                                            let pos = hit_search_char_index(&ui, &mut x.text, mx, x.scale);
                                            if last_click_count == 3 {
                                                ui.search_select_all();
                                                ui.search_dragging = false;
                                            } else if last_click_count == 2 {
                                                ui.search_select_word_at(pos);
                                                ui.search_dragging = false;
                                            } else if click_shift {
                                                let len = ui.search_char_len();
                                                if ui.search_sel_anchor.is_none() {
                                                    ui.search_sel_anchor = Some(ui.search_cursor.min(len));
                                                }
                                                ui.search_cursor = pos;
                                                if ui.search_sel_anchor == Some(ui.search_cursor) {
                                                    ui.search_sel_anchor = None;
                                                }
                                                ui.search_dragging = true;
                                            } else {
                                                ui.search_cursor = pos;
                                                ui.search_sel_anchor = Some(pos);
                                                ui.search_dragging = true;
                                            }
                                        }
                                        HitTarget::SearchClear => {
                                            ui.search_focused = true;
                                            ui.search_dragging = false;
                                            pressed_action = Some(HitTarget::SearchClear);
                                        }
                                        HitTarget::ColDivider { tab, col } => {
                                            if is_dbl_click {
                                                col_drag = None;
                                                ui.active_col_drag = None;
                                                ui.hover_col_divider = None;
                                                auto_fit_column(&mut x.text, &tel, &cfg, &mut ui, tab, col, x.scale);
                                                ui.col_widths.save();
                                            } else {
                                                let tw_log = ui.last_table_view_w_log.max(320);
                                                let start_w_log = ui
                                                    .col_widths
                                                    .effective(tab, tw_log)
                                                    .get(col)
                                                    .copied()
                                                    .unwrap_or(100);
                                                col_drag = Some(ColDrag {
                                                    tab,
                                                    col,
                                                    start_x_px: mx,
                                                    start_w_log,
                                                    tw_log,
                                                    moved: false,
                                                });
                                                ui.active_col_drag = Some((tab, col));
                                                x.set_cursor(CursorKind::ResizeEW);
                                            }
                                        }
                                        HitTarget::ColHeader { .. } => {}
                                        HitTarget::SortCol(c) => {
                                            if ui.sort_col == c {
                                                ui.sort_asc = !ui.sort_asc;
                                            } else {
                                                ui.sort_col = c;
                                                ui.sort_asc = matches!(c, SortCol::Name | SortCol::User | SortCol::Status);
                                            }
                                        }
                                        HitTarget::AppHistSort(col) => {
                                            if ui.app_hist_sort == col {
                                                ui.app_hist_asc = !ui.app_hist_asc;
                                            } else {
                                                ui.app_hist_sort = col;
                                                ui.app_hist_asc = col == 0;
                                            }
                                        }
                                        HitTarget::AppHistRow { key, .. } => {
                                            ui.selected_app_hist = Some(key);
                                        }
                                        HitTarget::SectionToggle(sec) => {
                                            ui.toggle_section_collapse(sec, &tel);
                                        }
                                        HitTarget::GroupChevron(k) => {
                                            ui.toggle_group_collapse(&k);
                                        }
                                        HitTarget::ProcTreeChevron(pid) => {
                                            ui.toggle_proc_tree_collapse(pid);
                                        }
                                        HitTarget::ProcRow { key, pid } => {
                                            ui.selected_proc_key = Some(key);
                                            ui.selected_pid = Some(pid);
                                        }
                                        HitTarget::DetailRow { pid } => {
                                            ui.selected_proc_key = None;
                                            ui.selected_pid = Some(pid);
                                        }
                                        HitTarget::StartupRow(idx) => {
                                            ui.selected_startup = Some(idx);
                                        }
                                        HitTarget::ServiceRow(idx) => {
                                            ui.selected_service = Some(idx);
                                        }
                                        HitTarget::UserChevron(uid) => {
                                            ui.toggle_user_collapse(uid);
                                        }
                                        HitTarget::UserGroupChevron(gk) => {
                                            ui.toggle_user_group_collapse(&gk);
                                        }
                                        HitTarget::UserRow(uid) => {
                                            ui.selected_user_uid = Some(uid);
                                            ui.selected_user_group = None;
                                        }
                                        HitTarget::UserGroupRow { uid, key, pid } => {
                                            ui.selected_user_uid = Some(uid);
                                            ui.selected_user_group = Some(key);
                                            ui.selected_pid = Some(pid);
                                        }
                                        HitTarget::UserProcRow { pid } => {
                                            ui.selected_user_group = None;
                                            ui.selected_pid = Some(pid);
                                        }
                                        HitTarget::FewerRow(pid) => {
                                            ui.selected_pid = Some(pid);
                                            ui.selected_proc_key = None;
                                        }
                                        HitTarget::PerfSidebar { item, id: _, idx } => {
                                            if is_dbl_click {
                                                drag_side = None;
                                                ui.drag_side_insert = None;
                                                toggle_summary_view(x, &mut ui, &tel, &mut saved_summary_geom);
                                            } else {
                                                drag_side = Some((idx, my, item.clone()));
                                                ui.perf_sel = item;
                                            }
                                        }
                                        HitTarget::PerfSidebarBg => {
                                            if is_dbl_click {
                                                drag_side = None;
                                                ui.drag_side_insert = None;
                                                toggle_summary_view(x, &mut ui, &tel, &mut saved_summary_geom);
                                            }
                                        }
                                        HitTarget::PerfSidebarScroll => {
                                            ui.dragging_perf_scroll = true;
                                            let ty = ui.perf_scroll_thumb_y;
                                            let th = ui.perf_scroll_thumb_h;
                                            if my >= ty && my < ty + th {
                                                ui.perf_scroll_grab_off = my - ty;
                                            } else {
                                                ui.perf_scroll_grab_off = th / 2;
                                                let max_sc = ui.perf_total_cards.saturating_sub(ui.perf_vis_cards);
                                                ui.perf_side_scroll = crate::render::scroll_offset_for_drag(
                                                    my,
                                                    ui.perf_scroll_grab_off,
                                                    ui.perf_scroll_track_y,
                                                    ui.perf_scroll_track_h,
                                                    th,
                                                    max_sc as i64,
                                                ) as usize;
                                            }
                                        }
                                        HitTarget::PerfSideDivider => {
                                            if is_dbl_click {
                                                perf_div_drag = None;
                                                ui.active_perf_div_drag = false;
                                                ui.perf_side_w_log = None;
                                                cfg.perf_side_w_log = None;
                                                cfg.save();
                                            } else {
                                                let cur_w_log = ((ui.last_perf_side_w_px as f32) / x.scale.max(0.5))
                                                    .round()
                                                    .clamp(140.0, 520.0) as i32;
                                                perf_div_drag = Some((mx, cur_w_log, false));
                                                ui.active_perf_div_drag = true;
                                                x.set_cursor(CursorKind::ResizeEW);
                                            }
                                        }
                                        HitTarget::PerfGraphArea => {
                                            if is_dbl_click {
                                                toggle_graph_summary_view(x, &mut ui, &tel, &mut saved_summary_geom);
                                            }
                                        }
                                        HitTarget::GpuSlotCaption(slot) => {
                                            deferred_gpu_slot = Some((slot, hit.x, hit.y + hit.h));
                                        }
                                        HitTarget::GpuSlotGraph(slot) => {
                                            if is_dbl_click {
                                                drag_gpu = None;
                                                ui.drag_gpu_slot = None;
                                                ui.drag_gpu_target = None;
                                                toggle_graph_summary_view(x, &mut ui, &tel, &mut saved_summary_geom);
                                            } else {
                                                drag_gpu = Some((slot, mx, my));
                                            }
                                        }
                                        HitTarget::ToggleFewer => {
                                            if !ui.fewer {
                                                let (gx, gy, gw, gh) = x.query_outer_geometry();
                                                cfg.set_normal_geom(gx, gy, gw, gh, x.scale);
                                                ui.fewer = true;
                                                // The compact list shows apps only: a row picked
                                                // on another tab must not stay the hidden target
                                                // of End task / Del.
                                                clear_process_selection(&mut ui);
                                                x.resize_logical(FEWER_W_LOGICAL, FEWER_H_LOGICAL);
                                            } else {
                                                cfg.fewer_w = Some(x.width);
                                                cfg.fewer_h = Some(x.height);
                                                ui.fewer = false;
                                                if let Some((gx, gy, gw, gh)) = cfg.saved_normal_geom(x.scale) {
                                                    x.set_geometry_px(gx, gy, gw, gh);
                                                } else {
                                                    x.resize_logical(WIN_W_LOGICAL, WIN_H_LOGICAL);
                                                }
                                            }
                                            cfg.save();
                                        }
                                        HitTarget::FooterAction => {
                                            pressed_action = Some(HitTarget::FooterAction);
                                        }
                                        HitTarget::FooterResmon => spawn_detached("nfua-resmon"),
                                        HitTarget::FooterServices => spawn_detached("nfua-services"),
                                        HitTarget::FooterSpanPill => {
                                            deferred_span = Some((hit.x, hit.y));
                                        }
                                        HitTarget::FooterSpeedPill => {
                                            deferred_speed = Some((hit.x, hit.y));
                                        }
                                        HitTarget::ClearAppHistory => {
                                            pressed_action = Some(HitTarget::ClearAppHistory);
                                        }
                                        HitTarget::MemFreeRam => {
                                            pressed_action = Some(HitTarget::MemFreeRam);
                                        }
                                        HitTarget::MemTrimApps => {
                                            pressed_action = Some(HitTarget::MemTrimApps);
                                        }
                                        HitTarget::ScrollbarTrack => {
                                            ui.dragging_scroll = true;
                                            begin_scroll_drag(&mut ui, my);
                                        }
                                        HitTarget::HScrollbarTrack => {
                                            ui.dragging_hscroll = true;
                                            begin_hscroll_drag(&mut ui, mx);
                                        }
                                    }
                                    dirty = true;
                                }
                            }
                        }
                        Event::KeyPress(e) => {
                            let st_bits = u16::from(e.state);
                            let shift = (st_bits & 1) != 0;
                            let ctrl = (st_bits & 4) != 0;
                            let alt = (st_bits & 8) != 0;
                            let ks = x.pkeys.shifted_keysym(e.detail, shift);
                            if ctrl && (ks == b'q' as u32 || ks == b'Q' as u32) {
                                quit = true;
                            } else if ctrl && (ks == b'f' as u32 || ks == b'F' as u32) {
                                if !ui.fewer && ui.tab.has_filter() {
                                    ui.search_focused = true;
                                    ui.search_select_all();
                                    dirty = true;
                                }
                            } else if ks == XK_F5 {
                                let ap = x.query_app_pids();
                                tel.sample_sys(true, Some(&ap));
                                dirty = true;
                            } else if ks == XK_ESCAPE {
                                if let Some((_, _, moved)) = perf_div_drag.take() {
                                ui.active_perf_div_drag = false;
                                if moved {
                                    cfg.perf_side_w_log = ui.perf_side_w_log;
                                    cfg.save();
                                }
                                dirty = true;
                            }
                            if ui.dragging_perf_scroll {
                                ui.dragging_perf_scroll = false;
                                dirty = true;
                            }
                            if let Some(drag) = col_drag.take() {
                                    ui.active_col_drag = None;
                                    ui.col_widths.set_col(drag.tab, drag.col, drag.start_w_log, drag.tw_log);
                                    x.set_cursor(CursorKind::Arrow);
                                    dirty = true;
                                } else if ui.summary_mode != 0 {
                                    set_summary_mode(x, &mut ui, &tel, &mut saved_summary_geom, 0);
                                    dirty = true;
                                } else if !ui.search_text.is_empty() {
                                    ui.search_clear();
                                    ui.search_focused = false;
                                    ui.scroll_row = 0;
                                    dirty = true;
                                } else if ui.search_focused {
                                    ui.search_focused = false;
                                    ui.search_sel_anchor = None;
                                    ui.search_dragging = false;
                                    dirty = true;
                                }
                            } else if ctrl && (ks == XK_TAB || ks == XK_ISO_LEFT_TAB) {
                                if !ui.fewer && ui.summary_mode == 0 {
                                    let t = cycle_main_tab(ui.tab, shift || ks == XK_ISO_LEFT_TAB);
                                    switch_main_tab(x, &mut ui, &mut tel, t);
                                    dirty = true;
                                }
                            } else if ui.search_focused {
                                if ks == XK_RETURN || ks == 0xff8d {
                                    ui.search_focused = false;
                                    ui.search_sel_anchor = None;
                                    ui.search_dragging = false;
                                    dirty = true;
                                } else {
                                    let xkb_ks = x.keymap.lookup_with_level3(e.detail, st_bits, x.level3);
                                    let typed_ch = if !ctrl && !alt {
                                        if xkb_ks != 0 {
                                            nfua_common_rs::xkb::keysym_to_char(xkb_ks)
                                        } else {
                                            keycode_to_char(ks)
                                        }
                                    } else {
                                        None
                                    };
                                    let edit = search_edit_for_event(ks, xkb_ks, shift, ctrl, typed_ch);
                                    if edit != SearchEdit::Ignore {
                                        let (text_changed, clip_act) = apply_search_edit(&mut ui, edit);
                                        if text_changed {
                                            ui.scroll_row = 0;
                                        }
                                        if let Some(act) = clip_act {
                                            match act {
                                                SearchClipAction::Copy(txt) => {
                                                    if let Some(ref mut clip) = x.clip {
                                                        clip.set_text(&x.conn, x.win, txt);
                                                    }
                                                }
                                                SearchClipAction::Paste => {
                                                    if let Some(ref clip) = x.clip {
                                                        if let Some(pasted) = clip.read_text(
                                                            &x.conn,
                                                            x.win,
                                                            false,
                                                            Duration::from_millis(200),
                                                        ) {
                                                            if ui.search_insert_str(&pasted) {
                                                                ui.scroll_row = 0;
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        dirty = true;
                                    }
                                }
                            } else if ks == XK_DELETE {
                                if delete_key_ends_task(&ui) && ui.has_visible_selected_task() {
                                    confirm_and_end_selected(x, &tel, &cfg, &ui);
                                }
                                dirty = true;
                            } else if ks == XK_UP {
                                if !ui.step_row_selection(-1) {
                                    ui.scroll_row = ui.scroll_row.saturating_sub(1);
                                }
                                dirty = true;
                            } else if ks == XK_DOWN {
                                if !ui.step_row_selection(1) {
                                    let max_sc = ui.last_total_rows.saturating_sub(ui.last_vis_rows);
                                    ui.scroll_row = (ui.scroll_row + 1).min(max_sc);
                                }
                                dirty = true;
                            } else if ks == XK_LEFT {
                                if ui.handle_tree_key(false) {
                                    dirty = true;
                                } else {
                                    let max_h = (ui.last_table_total_w_log - ui.last_table_view_w_log).max(0);
                                    if max_h > 0 {
                                        ui.h_scroll = (ui.h_scroll - 48).max(0);
                                        dirty = true;
                                    }
                                }
                            } else if ks == XK_RIGHT {
                                if ui.handle_tree_key(true) {
                                    dirty = true;
                                } else {
                                    let max_h = (ui.last_table_total_w_log - ui.last_table_view_w_log).max(0);
                                    if max_h > 0 {
                                        ui.h_scroll = (ui.h_scroll + 48).min(max_h);
                                        dirty = true;
                                    }
                                }
                            } else if ks == XK_PAGE_UP {
                                ui.scroll_row = ui.scroll_row.saturating_sub(10);
                                dirty = true;
                            } else if ks == XK_PAGE_DOWN {
                                let max_sc = ui.last_total_rows.saturating_sub(ui.last_vis_rows);
                                ui.scroll_row = (ui.scroll_row + 10).min(max_sc);
                                dirty = true;
                            }
                        }
                        _ => {}
                    }
                }
            }

            if let Some((idx, ax, ay)) = deferred_menu {
                if let Some(ref mut x) = xui {
                    show_top_menu(
                        x,
                        idx,
                        ax,
                        ay,
                        &mut cfg,
                        &mut ui,
                        &mut tel,
                        &mut saved_summary_geom,
                        &mut quit,
                        &mut last_tick,
                        &mut tray_handle,
                    );
                    sync_tray(&mut tray_handle, tray_allowed && cfg.tray_icon, &tel);
                    dirty = true;
                }
            }
            if let Some((ax, ay)) = deferred_span {
                if let Some(ref mut x) = xui {
                    show_span_menu(x, ax, ay, &mut tel, &mut cfg, &mut ui, &mut last_tick, &mut tray_handle);
                    dirty = true;
                }
            }
            if let Some((ax, ay)) = deferred_speed {
                if let Some(ref mut x) = xui {
                    show_speed_menu(x, ax, ay, &mut tel, &mut cfg, &mut ui, &mut last_tick, &mut tray_handle);
                    dirty = true;
                }
            }
            if let Some((slot, ax, ay)) = deferred_gpu_slot {
                if let Some(ref mut x) = xui {
                    let video_unsplit = match ui.perf_sel {
                        PerfItem::Gpu(gi) => tel.gpus.get(gi).is_some_and(|g| g.sample.video_unsplit),
                        _ => false,
                    };
                    show_gpu_slot_menu(
                        x,
                        slot,
                        ax,
                        ay,
                        &mut tel,
                        &mut cfg,
                        &mut ui,
                        video_unsplit,
                        &mut last_tick,
                        &mut tray_handle,
                    );
                    dirty = true;
                }
            }
            if let Some(ctx) = deferred_ctx {
                if let Some(ref mut x) = xui {
                    show_tab_context_menu(
                        x,
                        ctx,
                        &mut tel,
                        &mut cfg,
                        &mut ui,
                        &mut saved_summary_geom,
                        &mut last_tick,
                        &mut tray_handle,
                    );
                    dirty = true;
                }
            }

            if restored && !hide_requested && !close_requested {
                // Back from minimized: resume the full process scan + repaint immediately.
                if let Some(ref x) = xui {
                    let mut ap = x.query_app_pids();
                    include_self_if_mapped(&mut ap, true, std::process::id());
                    tel.sample_sys(true, Some(&ap));
                }
                last_tick = Instant::now();
                dirty = true;
            }

            if hide_requested && !close_requested {
                save_window_state(xui.as_ref(), &ui, &mut cfg, saved_summary_geom);
                visible = false;
                if let Some(x) = xui.take() {
                    x.destroy();
                }
                tel.save_app_history_to_disk();
    tel.set_gpu_active(false);
                tel.release_hidden_caches();
                shm_surface::trim_heap();
                dirty = false;
            }
            if close_requested {
                save_window_state(xui.as_ref(), &ui, &mut cfg, saved_summary_geom);
                if cfg.keep_running && !opts.standalone {
                    visible = false;
                    if let Some(x) = xui.take() {
                        x.destroy();
                    }
                    tel.save_app_history_to_disk();
    tel.set_gpu_active(false);
                    tel.release_hidden_caches();
                    shm_surface::trim_heap();
                    dirty = false;
                } else {
                    quit = true;
                }
            }
        }

        // 4. Periodic 1 Hz (or configured speed) telemetry tick
        if last_tick.elapsed() >= tick_iv {
            last_tick = Instant::now();
            let iconic = xui.as_ref().is_some_and(|x| x.iconic);
            if visible && !iconic {
                if cfg.speed != 3 {
                    let ap = xui.as_ref().map(|x| x.query_app_pids());
                    tel.sample_sys(true, ap.as_ref());
                    dirty = true;
                }
            } else if !visible || cfg.speed != 3 {
                // Hidden / minimized: tray-only 1 Hz ring sample (zero /proc/<pid> scan, zero
                // cpufreq reads, zero repaint; GPU telemetry only from the awake primary display
                // GPU, other dGPUs untouched so they reach D3); full scan resumes on show.
                tel.sample_tray();
            }
            if let Some(ref mut tr) = tray_handle {
                let samples = tel.cpu_hist.slice_last(32);
                tr.update(tel.cpu_pct, &samples, &tray_tooltip(&tel));
            }
            // Live-reload theme/config/locale if changed externally (e.g. from Settings or Personalize)
            let cur_cfg_m = fs::metadata(&cfg_watch_path).and_then(|m| m.modified()).ok();
            let cur_theme_m = fs::metadata(&theme_watch_path).and_then(|m| m.modified()).ok();
            let cur_loc_m = fs::metadata(&locale_watch_path).and_then(|m| m.modified()).ok();
            let mut reloaded_any = false;
            if cur_cfg_m != last_cfg_mtime || cur_theme_m != last_theme_mtime {
                last_cfg_mtime = cur_cfg_m;
                last_theme_mtime = cur_theme_m;
                if opts.theme_override.is_none() {
                    let fresh = TaskMgrConfig::load();
                    cfg.theme_mode = fresh.theme_mode;
                    cfg.ui_style_mode = fresh.ui_style_mode;
                    cfg.always_on_top = fresh.always_on_top;
                    cfg.minimize_on_use = fresh.minimize_on_use;
                    cfg.hide_when_minimized = fresh.hide_when_minimized;
                    cfg.keep_running = fresh.keep_running;
                    cfg.record_app_history = fresh.record_app_history;
                    tel.record_app_history = cfg.record_app_history;
                    cfg.confirm_end_task = fresh.confirm_end_task;
                    cfg.tray_icon = fresh.tray_icon;
                    cfg.set_speed(fresh.speed);
                    cfg.span = fresh.span;
                    cfg.net_unit = fresh.net_unit;
                }
                // Classic <-> Modern switch, accent or palette change: rebuild the look live.
                theme_tm::refresh_ui_style_for(&cfg.ui_style_mode);
                reloaded_any = true;
            }
            if cur_loc_m != last_locale_mtime {
                last_locale_mtime = cur_loc_m;
                i18n::reload_active_locale();
                if let Some(ref x) = xui {
                    x.update_title();
                }
                if let Some(ref mut tr) = tray_handle {
                    let samples = tel.cpu_hist.slice_last(32);
                    tr.update(tel.cpu_pct, &samples, &tray_tooltip(&tel));
                }
                reloaded_any = true;
            }
            if reloaded_any && visible {
                dirty = true;
            }
        }

        // 5. Present single atomic frame if dirty (zero flicker!). A minimized window keeps
        // `dirty` and paints once it is restored.
        let iconic = xui.as_ref().is_some_and(|x| x.iconic);
        if visible && dirty && iconic {
            // nothing to show
        } else if visible && dirty {
            if let Some(ref mut x) = xui {
                x.paint(&tel, &cfg, &mut ui);
                if col_drag.is_none() {
                    let over_div = if ui.hover_xy.0 >= 0 && ui.hover_xy.1 >= 0 {
                        match x.hit_at(ui.hover_xy.0, ui.hover_xy.1).map(|h| h.target) {
                            Some(HitTarget::ColDivider { tab, col }) => Some((tab, col)),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    ui.hover_col_divider = over_div;
                    x.set_cursor(if over_div.is_some() {
                        CursorKind::ResizeEW
                    } else {
                        CursorKind::Arrow
                    });
                }
            }
            dirty = false;
        } else if !visible {
            dirty = false;
        }
    }

    drop(tray_handle);
    if xui.is_some() {
        save_window_state(xui.as_ref(), &ui, &mut cfg, saved_summary_geom);
    }
    if let Some(x) = xui {
        x.destroy();
    }
    tel.save_app_history_to_disk();
    tel.set_gpu_active(false);
    let _ = fs::remove_file(&sock);
    0
}

// ---------------------------------------------------------------------------
// CLI Entrypoint
// ---------------------------------------------------------------------------

fn apply_live_config_key(
    cfg: &mut TaskMgrConfig,
    tel: &mut Telemetry,
    xui: Option<&mut XUi>,
    key: &str,
    val: &Value,
) -> Result<(), String> {
    let as_bool = || {
        val.as_bool().or_else(|| {
            val.as_str().and_then(|s| match s.to_ascii_lowercase().as_str() {
                "1" | "true" | "on" | "yes" => Some(true),
                "0" | "false" | "off" | "no" => Some(false),
                _ => None,
            })
        })
    };
    let as_u64 = || {
        val.as_u64()
            .or_else(|| val.as_str().and_then(|s| s.parse::<u64>().ok()))
    };
    match key {
        "themeMode" => {
            let s = val.as_str().ok_or("themeMode needs string")?.to_ascii_lowercase();
            if !matches!(s.as_str(), "follow" | "dark" | "light") {
                return Err("themeMode must be follow|dark|light".into());
            }
            cfg.theme_mode = s;
        }
        "uiStyleMode" => {
            let s = val.as_str().ok_or("uiStyleMode needs string")?.to_ascii_lowercase();
            if !matches!(s.as_str(), "follow" | "classic" | "modern") {
                return Err("uiStyleMode must be follow|classic|modern".into());
            }
            cfg.ui_style_mode = s;
            theme_tm::refresh_ui_style_for(&cfg.ui_style_mode);
        }
        "alwaysOnTop" => {
            let b = as_bool().ok_or("alwaysOnTop needs bool")?;
            cfg.always_on_top = b;
            if let Some(x) = xui {
                x.apply_always_on_top(b);
            }
        }
        "minimizeOnUse" => {
            cfg.minimize_on_use = as_bool().ok_or("minimizeOnUse needs bool")?;
        }
        "hideWhenMinimized" => {
            cfg.hide_when_minimized = as_bool().ok_or("hideWhenMinimized needs bool")?;
        }
        "trayIcon" => {
            cfg.tray_icon = as_bool().ok_or("trayIcon needs bool")?;
        }
        "keepRunning" => {
            cfg.keep_running = as_bool().ok_or("keepRunning needs bool")?;
        }
        "recordAppHistory" => {
            let b = as_bool().ok_or("recordAppHistory needs bool")?;
            cfg.record_app_history = b;
            tel.record_app_history = b;
        }
        "confirmEndTask" => {
            cfg.confirm_end_task = as_bool().ok_or("confirmEndTask needs bool")?;
        }
        "groupByType" => {
            cfg.group_by_type = as_bool().ok_or("groupByType needs bool")?;
        }
        "cpuPerCore" => {
            cfg.cpu_per_core = as_bool().ok_or("cpuPerCore needs bool")?;
        }
        "kernelTimes" => {
            cfg.show_kernel_times = as_bool().ok_or("kernelTimes needs bool")?;
        }
        "speed" => {
            let n = as_u64().ok_or("speed needs integer 0..=4")? as usize;
            if n > 4 {
                return Err("speed must be 0..=4".into());
            }
            cfg.set_speed(n);
        }
        "span" => {
            let n = as_u64().ok_or("span needs integer")? as usize;
            cfg.span = normalize_span(n);
        }
        "netUnit" => {
            let n = as_u64().ok_or("netUnit needs integer 0..=5")? as usize;
            if n > 5 {
                return Err("netUnit must be 0..=5".into());
            }
            cfg.net_unit = n;
        }
        "fontFamily" => {
            let s = val.as_str().ok_or("fontFamily needs string")?.to_string();
            cfg.font_family = s.clone();
            if let Some(x) = xui {
                x.apply_font_family(&s);
            }
        }
        "fontPt" => {
            let f = val
                .as_f64()
                .or_else(|| val.as_str().and_then(|s| s.parse::<f64>().ok()))
                .ok_or("fontPt needs number")? as f32;
            cfg.font_pt = f.clamp(8.0, 16.0);
        }
        "defaultTab" => {
            cfg.default_tab = val.as_str().ok_or("defaultTab needs string")?.to_string();
        }
        _ => return Err(format!("unknown key: {key}")),
    }
    Ok(())
}

fn unit_plan_json() -> Value {
    let exe_argv = paths::self_exec_argv("nfua-taskmgr");
    let mut resident = vec![
        "systemd-run".to_string(),
        "--user".into(),
        "--collect".into(),
        "--unit=nfua-taskmgr".into(),
        "--description=Task Manager (kept ready)".into(),
        "--".into(),
    ];
    resident.extend(exe_argv.iter().cloned());
    resident.push("--hidden".into());

    let mut restart = vec![
        "systemd-run".to_string(),
        "--user".into(),
        "--collect".into(),
        "--unit=nfua-taskmgr".into(),
        "--description=Task Manager (kept ready)".into(),
        "--".into(),
    ];
    restart.extend(exe_argv);
    restart.push("--show".into());

    json!({
        "unit": "nfua-taskmgr.service",
        "stop": ["systemctl", "--user", "stop", "nfua-taskmgr.service"],
        "reset_failed": ["systemctl", "--user", "reset-failed", "nfua-taskmgr.service"],
        "resident": resident,
        "restart": restart,
    })
}

fn print_help() {
    println!(
        "nfua-taskmgr-rs — 1:1 Native Rust Task Manager (NFUA OS)\n\
         \n\
         Usage: nfua-taskmgr-rs [OPTIONS]\n\
         \n\
         Options:\n\
           --standalone               Open independent window alongside another Task Manager\n\
           --hidden                   Start hidden in background (<= 5 MB RSS, 1 Hz telemetry ring)\n\
           --resident                 Start kept-ready user unit nfua-taskmgr if not already running\n\
           --show [TAB] / --hide      Show (optionally at TAB) or hide running daemon\n\
           --quit                     Stop running daemon cleanly\n\
           --restart                  Restart daemon\n\
           --unit-plan [--json]       Print systemctl/systemd-run unit plan as JSON (read-only)\n\
           --status                   Print live JSON status from running daemon\n\
           --tab / --page NAME        Open tab (processes|performance|history|startup|users|details|services)\n\
           --perf ITEM                Select Performance item (cpu|memory|disk0|net0|gpu|gpu1)\n\
           --theme MODE               Override theme (dark|light|follow)\n\
           --shot FILE.png            Render 200% HiDPI window, save PNG, and exit\n\
           --gpu-list [MS] [--json]   Print detected GPU info (text or JSON)\n\
           --cpu-list [N] [--json]    Print detected CPU info (text or JSON)\n\
           --disk-list [--json]       Print detected physical disks (text or JSON)\n\
           --get KEY / --set K V      Read or write config key (pushes live to running daemon)\n\
           --keys [--json]            List config keys (text or JSON schema)\n\
           --version / --help         Show version or help"
    );
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let table = key_table();
    let want_json = args.iter().any(|a| a == "--json");

    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-taskmgr-rs {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().any(|a| a == "--unit-plan") {
        println!(
            "{}",
            serde_json::to_string_pretty(&unit_plan_json()).unwrap_or_else(|_| "{}".into())
        );
        return;
    }
    if args.iter().any(|a| a == "--keys") {
        if want_json {
            let mut obj = serde_json::Map::new();
            for name in table.names() {
                if let Some(spec) = table.get(name) {
                    obj.insert(
                        name.to_string(),
                        json!({
                            "default": spec.default_value(),
                            "takes": spec.takes(),
                        }),
                    );
                }
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&Value::Object(obj)).unwrap_or_else(|_| "{}".into())
            );
        } else {
            for name in table.names() {
                if let Some(spec) = table.get(name) {
                    println!("{} = {} ({})", name, spec.default_value(), spec.takes());
                }
            }
        }
        return;
    }

    // Handle --get / --set via shared config file (+ live IPC push when daemon is running!)
    if let Some(pos) = args.iter().position(|a| a == "--get") {
        if let Some(k) = args.get(pos + 1) {
            let cfg_p = theme_tm::config_path();
            let raw = fs::read_to_string(&cfg_p).unwrap_or_else(|_| "{}".into());
            let map = serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| json!({}));
            if let Some(v) = map.get(k) {
                println!("{v}");
            } else if let Some(spec) = table.get(k) {
                println!("{}", spec.default_value());
            } else {
                eprintln!("unknown key: {k}");
                std::process::exit(2);
            }
        }
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--set") {
        let kv: Option<(String, String)> = match (args.get(pos + 1), args.get(pos + 2)) {
            (Some(a), _) if a.contains('=') => a
                .split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string())),
            (Some(k), Some(v)) => Some((k.clone(), v.clone())),
            _ => None,
        };
        if let Some((k, v)) = kv {
            let parsed = match table.parse(&k, &Value::String(v)) {
                Ok(val) => val,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
            };
            let cfg_p = theme_tm::config_path();
            let mut patch = serde_json::Map::new();
            patch.insert(k.clone(), parsed.clone());
            let _ = nfua_common_rs::config::merge_write(&cfg_p, &patch, &[], true);
            // Push live change over IPC if daemon is running!
            let sock = socket_path(false);
            let _ = ipc::ask(
                &sock,
                &format!("SET {k} {parsed}"),
                Duration::from_millis(500),
            );
        }
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--gpu-list") {
        let sample_ms: u64 = args
            .get(pos + 1)
            .filter(|s| !s.starts_with('-'))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
            .min(5000);
        let mut tel = Telemetry::new();
        tel.set_gpu_active(true);
        tel.sample_sys(false, None);
        if sample_ms > 0 {
            std::thread::sleep(Duration::from_millis(sample_ms));
            tel.sample_sys(false, None);
        }
        if want_json {
            let cards: Vec<Value> = tel
                .gpus
                .iter()
                .enumerate()
                .map(|(idx, g)| {
                    let s = &g.sample;
                    json!({
                        "index": idx,
                        "driver": s.driver,
                        "name": s.name,
                        "is_igpu": s.is_igpu,
                        "util_3d": s.util_3d,
                        "util_copy": s.util_copy,
                        "util_enc": s.util_enc,
                        "util_dec": s.util_dec,
                        "vram_used_kb": s.vram_used_kb,
                        "vram_total_kb": s.vram_total_kb,
                        "shared_used_kb": s.shared_used_kb,
                        "shared_total_kb": s.shared_total_kb,
                        "temp_c": s.temp_c,
                        "power_w": s.power_w,
                        "fan_pct": s.fan_pct,
                        "clock_gfx_mhz": s.clock_gfx_mhz,
                        "clock_mem_mhz": s.clock_mem_mhz,
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"cards": cards})).unwrap_or_else(|_| "{}".into())
            );
        } else if tel.gpus.is_empty() {
            println!("No GPUs detected");
        } else {
            for (idx, g) in tel.gpus.iter().enumerate() {
                let s = &g.sample;
                println!(
                    "GPU {idx} ({}) | {} | igpu={} | 3D={:.0}% | VRAM={}/{} MB | Shared={}/{} MB | temp={}C",
                    s.driver,
                    s.name,
                    s.is_igpu,
                    s.util_3d,
                    s.vram_used_kb / 1024,
                    s.vram_total_kb / 1024,
                    s.shared_used_kb / 1024,
                    s.shared_total_kb / 1024,
                    s.temp_c
                );
            }
        }
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--cpu-list") {
        let reads: usize = args
            .get(pos + 1)
            .filter(|s| !s.starts_with('-'))
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, 10);
        let mut tel = Telemetry::new();
        for r in 0..reads {
            if r > 0 {
                std::thread::sleep(Duration::from_secs(1));
            }
            tel.sample_sys(false, None);
        }
        if want_json {
            let doc = json!({
                "model": tel.cpu_meta.model,
                "cores": tel.cpu_meta.cores,
                "logical": tel.cpu_meta.logical,
                "base_ghz": tel.cpu_meta.base_ghz,
                "cur_ghz": tel.cpu_ghz,
                "p_ghz": tel.cpu_p_ghz,
                "e_ghz": tel.cpu_e_ghz,
                "hybrid": tel.cpu_meta.is_hybrid,
                "p_cores": tel.cpu_meta.p_cores,
                "e_cores": tel.cpu_meta.e_cores,
                "l1_cache": tel.cpu_meta.l1_cache,
                "l2_cache": tel.cpu_meta.l2_cache,
                "l3_cache": tel.cpu_meta.l3_cache,
                "cpu_pct": tel.cpu_pct,
                "cpu_kernel_pct": tel.cpu_kernel_pct,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".into())
            );
        } else {
            let hybrid_info = if tel.cpu_meta.is_hybrid {
                format!(" [hybrid: {} P-cores, {} E-cores]", tel.cpu_meta.p_cores, tel.cpu_meta.e_cores)
            } else {
                String::new()
            };
            println!(
                "{}{} | {} cores / {} logical | {:.2} GHz | L1={} L2={} L3={}",
                tel.cpu_meta.model,
                hybrid_info,
                tel.cpu_meta.cores,
                tel.cpu_meta.logical,
                tel.cpu_meta.base_ghz,
                tel.cpu_meta.l1_cache,
                tel.cpu_meta.l2_cache,
                tel.cpu_meta.l3_cache
            );
        }
        return;
    }
    if args.iter().any(|a| a == "--disk-list") {
        let tel = Telemetry::new();
        if want_json {
            let disks: Vec<Value> = tel
                .disks
                .iter()
                .map(|d| {
                    json!({
                        "label": d.label,
                        "dev": d.dev,
                        "kind": d.kind,
                        "model": d.model,
                        "capacity_gb": d.capacity_gb,
                        "capacity_bytes": d.capacity_bytes,
                        "mounted_at": d.mounted_at,
                        "is_system": d.is_system,
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"disks": disks})).unwrap_or_else(|_| "{}".into())
            );
        } else {
            for d in &tel.disks {
                println!("{} | {} | {} | {:.0} GB | {}", d.label, d.dev, d.kind, d.capacity_gb, d.model);
            }
        }
        return;
    }

    let standalone = args.iter().any(|a| a == "--standalone");
    let hidden = args.iter().any(|a| a == "--hidden");
    let sock = socket_path(standalone);

    if args.iter().any(|a| a == "--resident") {
        if let AskResult::Reply(_) = ipc::ask(&sock, "PING", Duration::from_millis(300)) {
            return;
        }
        if in_automation_session().is_some() {
            return;
        }
        let exe_argv = paths::self_exec_argv("nfua-taskmgr");
        let mut cmd = Command::new("systemd-run");
        cmd.args([
            "--user",
            "--collect",
            "--unit=nfua-taskmgr",
            "--description=Task Manager (kept ready)",
            "--",
        ]);
        cmd.args(&exe_argv);
        cmd.arg("--hidden")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let _ = paths::spawn_reaped(&mut cmd);
        return;
    }

    if args.iter().any(|a| a == "--status") {
        match ipc::ask(&sock, "STATUS", Duration::from_secs(2)) {
            AskResult::Reply(r) => {
                println!("{r}");
                return;
            }
            _ => {
                println!("{}", json!({"running": false}));
                std::process::exit(1);
            }
        }
    }
    if args.iter().any(|a| a == "--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
        return;
    }
    if args.iter().any(|a| a == "--hide") {
        let _ = ipc::ask(&sock, "HIDE", Duration::from_secs(2));
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--show") {
        if !standalone {
            let maybe_tab = args.get(pos + 1).filter(|s| !s.starts_with('-'));
            let cmd = if let Some(t) = maybe_tab {
                format!("TAB {t}")
            } else {
                "SHOW".into()
            };
            if let AskResult::Reply(_) = ipc::ask(&sock, &cmd, Duration::from_secs(2)) {
                return;
            }
        }
    }
    if args.iter().any(|a| a == "--restart") && !standalone {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(120));
    }

    let mut initial_tab = None;
    let mut initial_perf = None;
    let mut theme_override = None;
    let mut shot_path = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--tab" | "--page" => {
                if let Some(v) = args.get(i + 1) {
                    initial_tab = Some(MainTab::from_name(v));
                    i += 1;
                }
            }
            "--show" => {
                if let Some(v) = args.get(i + 1).filter(|s| !s.starts_with('-')) {
                    initial_tab = Some(MainTab::from_name(v));
                    i += 1;
                }
            }
            "--perf" => {
                if let Some(v) = args.get(i + 1) {
                    initial_perf = Some(v.clone());
                    initial_tab = Some(MainTab::Performance);
                    i += 1;
                }
            }
            "--theme" => {
                if let Some(v) = args.get(i + 1) {
                    theme_override = Some(v.to_ascii_lowercase());
                    i += 1;
                }
            }
            "--shot" => {
                if let Some(v) = args.get(i + 1) {
                    shot_path = Some(PathBuf::from(v));
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }

    // If non-standalone & daemon already listening, forward tab/perf/show cleanly
    if !standalone && shot_path.is_none() && !hidden {
        if let AskResult::Reply(_) = ipc::ask(&sock, "PING", Duration::from_millis(300)) {
            if let Some(ref ov) = theme_override {
                let _ = ipc::ask(&sock, &format!("THEME {ov}"), Duration::from_secs(1));
            }
            if let Some(ref pf) = initial_perf {
                let _ = ipc::ask(&sock, &format!("PERF {pf}"), Duration::from_secs(1));
            } else if let Some(t) = initial_tab {
                let _ = ipc::ask(&sock, &format!("TAB {}", t.key()), Duration::from_secs(1));
            } else {
                let _ = ipc::ask(&sock, "SHOW", Duration::from_secs(1));
            }
            return;
        }
    }

    let code = run_daemon(LaunchOpts {
        hidden,
        standalone,
        initial_tab,
        initial_perf,
        theme_override,
        shot_path,
    });
    if code != 0 {
        std::process::exit(code);
    }
}

fn is_taskmgr_test_mode() -> bool {
    paths::in_test()
        || ipc::display_id(None)
            .parse::<u32>()
            .is_ok_and(|n| n >= 100)
}

fn validate_shot_dest(path: &std::path::Path) -> Result<(), String> {
    if !path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
    {
        return Err("shot path must end with .png".into());
    }
    if fs::symlink_metadata(path).is_ok() {
        return Err("shot path already exists".into());
    }
    Ok(())
}

fn create_exclusive_shot_file(path: &std::path::Path) -> Result<fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    validate_shot_dest(path)?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("create png: {e}"))
}

fn save_via_exclusive_temp<F>(dest: &std::path::Path, write_fn: F) -> Result<(), String>
where
    F: FnOnce(&std::path::Path) -> Result<(), String>,
{
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    validate_shot_dest(dest)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let tmp = parent.join(format!(
        ".nfua-tm-shot-{}-{}.png",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _reserved = create_exclusive_shot_file(&tmp)?;
    drop(_reserved);
    let res = write_fn(&tmp).and_then(|()| {
        // POSIX hard_link atomically fails with EEXIST if dest already exists or is a symlink!
        fs::hard_link(&tmp, dest).map_err(|e| format!("link shot: {e}"))
    });
    let _ = fs::remove_file(&tmp);
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{is_whole_disk, ProcSection};
    use crate::theme_tm::TmPalette;
    use std::sync::{Mutex, MutexGuard};

    static LOCALE_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct LocaleTestGuard {
        _lock: MutexGuard<'static, ()>,
        prev: String,
    }

    impl LocaleTestGuard {
        fn set(loc: &str) -> Self {
            let lock = LOCALE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let prev = i18n::active_locale();
            let _ = i18n::set_active_locale(loc);
            Self { _lock: lock, prev }
        }
    }

    impl Drop for LocaleTestGuard {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(&self.prev);
        }
    }

    #[test]
    fn test_whole_disk_filter() {
        assert!(is_whole_disk("nvme0n1"));
        assert!(!is_whole_disk("nvme0n1p1"));
        assert!(is_whole_disk("sda"));
        assert!(!is_whole_disk("sda1"));
        assert!(!is_whole_disk("loop0"));
        assert!(!is_whole_disk("zram0"));
        assert!(!is_whole_disk("dm-0"));
    }

    #[test]
    fn test_telemetry_ring_and_protected_guard() {
        let mut tel = Telemetry::new();
        tel.sample_sys(true, None);
        tel.groups.push(mk_group_with_pid(1));
        assert!(tel.mem_total_kb > 0);
        assert!(!tel.procs.is_empty());
        assert!(!kill_pid_safe(1, false));
        assert!(!kill_pid_safe(std::process::id(), false));
    }

    fn px_at(s: &ShmSurface, x: i32, y: i32) -> (u8, u8, u8) {
        let i = ((y as usize) * (s.width() as usize) + x as usize) * 4;
        let p = s.pixels();
        (p[i + 2], p[i + 1], p[i])
    }

    #[test]
    fn test_modern_palette_is_titanium_neon_and_classic_untouched() {
        use nfua_common_rs::theme::UiStyle;
        let classic = TmPalette::for_style(false, UiStyle::Classic, "#0078d7");
        assert!(!classic.modern);
        assert_eq!(classic.bg, (0x20, 0x20, 0x20));
        assert_eq!(classic.panel, (0x2b, 0x2b, 0x2b));
        assert_eq!(classic.border, (0x53, 0x53, 0x53));
        assert_eq!(classic.heat(0.0), (0x2c, 0x2a, 0x21));

        let m = TmPalette::for_style(false, UiStyle::Modern, "#0078d7");
        assert!(m.modern);
        assert_eq!(m.canvas, (0x0b, 0x10, 0x18), "window canvas");
        assert_eq!(m.bg, (0x10, 0x18, 0x26), "table / page surface");
        assert_eq!(m.nav, (0x14, 0x1f, 0x30), "header + tab bar");
        assert_eq!(m.border, (0x24, 0x35, 0x4d), "hairline dividers");
        assert_eq!(m.line, (0x24, 0x35, 0x4d));
        assert_eq!(m.hover, (0x16, 0x23, 0x38), "row hover");
        assert_eq!(m.text, (0xee, 0xf4, 0xff));
        assert_eq!(m.graph_bg, (0x0b, 0x10, 0x18));
        // Heat map starts on the neon surface (no brown-grey cells) and warms up.
        assert_eq!(m.heat(0.0), m.panel);
        assert!(m.heat(0.9).0 > m.heat(0.2).0);
        // Graph series colours stay the semantic Classic ones.
        assert_eq!(m.cpu, classic.cpu);

        let ml = TmPalette::for_style(true, UiStyle::Modern, "#0078d7");
        assert!(ml.light && ml.modern);
        assert_eq!(ml.canvas, (0xf2, 0xf6, 0xfc));
        assert_eq!(ml.bg, (0xff, 0xff, 0xff));
        assert_eq!(ml.border, (0xc5, 0xd4, 0xe8));
        assert_eq!(TmPalette::for_style(true, UiStyle::Classic, "#0078d7").bg, (0xff, 0xff, 0xff));

        // No flat warm-grey Classic remnants in any Modern surface slot.
        for c in [m.bg, m.canvas, m.nav, m.panel, m.hover, m.hover_soft, m.border, m.btn_bg, m.field_bg, m.graph_bg] {
            assert!(c.2 > c.0, "Modern slot {c:?} is neutral grey");
        }
    }

    #[test]
    fn test_frame_box_classic_is_exact_stroke_rect() {
        let classic = TmPalette::for_mode(false);
        let mut a = ShmSurface::new_offscreen(80, 50);
        let mut b = ShmSurface::new_offscreen(80, 50);
        a.clear((1, 2, 3));
        b.clear((1, 2, 3));
        a.fill_rect(10, 10, 50, 30, (9, 9, 9));
        b.fill_rect(10, 10, 50, 30, (9, 9, 9));
        classic.frame_box(&mut a, 10, 10, 50, 30, 1, classic.cpu, 2.0);
        b.stroke_rect(10, 10, 50, 30, 1, classic.cpu);
        assert_eq!(a.pixels(), b.pixels());

        let m = TmPalette::for_style(false, nfua_common_rs::theme::UiStyle::Modern, "#0078d7");
        let mut c = ShmSurface::new_offscreen(80, 50);
        c.clear((1, 2, 3));
        c.fill_rect(10, 10, 50, 30, (9, 9, 9));
        m.frame_box(&mut c, 10, 10, 50, 30, 1, m.cpu, 2.0);
        assert_eq!(px_at(&c, 10, 10), (1, 2, 3), "Modern box corner is rounded off");
        assert_eq!(px_at(&c, 35, 25), (9, 9, 9), "interior untouched");
    }

    #[test]
    fn test_render_frame_modern_vs_classic() {
        let _lg = LocaleTestGuard::set("en");
        use crate::render::render_frame_with;
        use nfua_common_rs::theme::UiStyle;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let cfg = TaskMgrConfig {
            theme_mode: "dark".into(),
            ..TaskMgrConfig::default()
        };
        let tel = Telemetry::new();
        let scale = 1.0;
        let (w, h) = (900u32, 600u32);
        let paint = |pal: &TmPalette, text: &mut TextEngine, icons: &mut IconLoader, ui: &mut UiState| {
            let mut surf = ShmSurface::new_offscreen(w, h);
            let hits = render_frame_with(&mut surf, text, icons, &tel, &cfg, ui, pal, scale);
            (surf, hits)
        };

        let classic = TmPalette::for_style(false, UiStyle::Classic, "#0078d7");
        let modern = TmPalette::for_style(false, UiStyle::Modern, "#0078d7");
        let mut ui = UiState::default();
        let (cs, chits) = paint(&classic, &mut text, &mut icons, &mut ui);
        let mut ui = UiState::default();
        let (ms, mhits) = paint(&modern, &mut text, &mut icons, &mut ui);

        // Same layout: Modern only restyles, every hit target stays put.
        let rects = |hs: &[HitRect]| hs.iter().map(|r| (r.x, r.y, r.w, r.h)).collect::<Vec<_>>();
        assert_eq!(rects(&chits), rects(&mhits));

        // Header strip (menu bar area, right side, no text there).
        assert_eq!(px_at(&cs, w as i32 - 3, 3), classic.bg);
        assert_eq!(px_at(&ms, w as i32 - 300, 3), modern.nav);
        // Footer.
        assert_eq!(px_at(&ms, w as i32 / 2, h as i32 - 2), modern.canvas);
        assert_eq!(px_at(&cs, w as i32 / 2, h as i32 - 2), classic.bg);

        // Search pill: its top-right corner pixel is the header, not a square border.
        let sb = mhits.iter().find(|r| matches!(r.target, HitTarget::SearchBox)).expect("search box");
        assert_eq!(px_at(&ms, sb.x + sb.w - 1, sb.y), modern.nav, "search pill corner");
        assert_ne!(px_at(&cs, sb.x + sb.w - 1, sb.y), classic.bg, "Classic search box stays square");
        assert_eq!(px_at(&ms, sb.x + sb.w / 2, sb.y + sb.h / 2), modern.field_bg);

        // Active tab: rounded accent-soft pill with an accent underline.
        let tab = mhits.iter().find(|r| matches!(r.target, HitTarget::Tab(MainTab::Processes))).expect("tab");
        assert_eq!(px_at(&ms, tab.x + tab.w / 2, tab.y + 3), modern.tab_sel);
        assert_eq!(px_at(&ms, tab.x + 1, tab.y), modern.nav, "tab pill corner");

        // No flat warm-grey Classic remnants anywhere in the Modern frame.
        let warm = [(0x20, 0x20, 0x20), (0x2b, 0x2b, 0x2b), (0x1e, 0x1e, 0x1e), (0x19, 0x19, 0x19), (0x53, 0x53, 0x53)];
        for y in (0..h as i32).step_by(7) {
            for x in (0..w as i32).step_by(7) {
                let p = px_at(&ms, x, y);
                assert!(!warm.contains(&p), "Classic grey {p:?} at ({x},{y}) in Modern");
            }
        }
    }

    fn mk_group_with_pid(pid: u32) -> crate::telemetry::ProcGroup {
        let mut g = mk_group("Dummy", "app:Dummy", 1.0, 1024);
        g.section = ProcSection::Apps;
        g.children.push(crate::telemetry::ProcEntry {
            pid,
            ppid: 1,
            name: "dummy".into(),
            group_key: "Dummy".into(),
            icon_key: String::new(),
            cgroup_unit: String::new(),
            cmdline: "/usr/bin/dummy".into(),
            exe_path: "/usr/bin/dummy".into(),
            uid: 1000,
            user: "user".into(),
            status: "Running".into(),
            is_app: true,
            is_kthread: false,
            cpu_pct: 1.0,
            mem_kb: 1024,
            rss_kb: 1024,
            rss_anon_kb: 1024,
            rss_shmem_kb: 0,
            vsize_kb: 2048,
            disk_bps: 0.0,
            net_bps: 0.0,
            gpu_pct: 0.0,
            gpu_engine: String::new(),
            power_score: 0.0,
            power_trend_score: 0.0,
            threads: 1,
            nice: 0,
            start_ticks: 100,
            cpu_ticks: 10,
            priority: "Normal".into(),
        });
        g
    }

    #[test]
    fn test_modern_end_task_is_accent_pill() {
        let _lg = LocaleTestGuard::set("en");
        use crate::render::render_frame_with;
        use nfua_common_rs::theme::UiStyle;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let cfg = TaskMgrConfig {
            theme_mode: "dark".into(),
            ..TaskMgrConfig::default()
        };
        let mut tel = Telemetry::new();
        tel.groups.push(mk_group_with_pid(1));
        let modern = TmPalette::for_style(false, UiStyle::Modern, "#0078d7");
        let mut ui = UiState {
            selected_proc_key: Some("app:Dummy".into()),
            selected_pid: Some(1),
            ..UiState::default()
        };
        let mut surf = ShmSurface::new_offscreen(900, 600);
        let hits = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &modern, 1.0);
        let b = hits.iter().find(|r| matches!(r.target, HitTarget::FooterAction)).expect("End task");
        assert_eq!(px_at(&surf, b.x + 3, b.y + b.h / 2 - 5), modern.tok.accent, "accent fill");
        assert_eq!(px_at(&surf, b.x, b.y), modern.canvas, "pill corner is the footer canvas");
    }

    #[test]
    fn test_cozy_warm_and_pastel_modern_colors_propagation() {
        let _lg = LocaleTestGuard::set("en");
        use nfua_common_rs::i18n::{t_for, MsgKey};
        use nfua_common_rs::theme::{contrast_ratio_rgb, UiStyle};
        use nfua_common_rs::themes_gallery::find_theme;

        for id in ["warm-cream", "latte-linen", "sakura-pastel", "sky-pastel"] {
            let preset = find_theme(id).expect(id);
            let overrides = preset.modern_colors_map();
            let pal = TmPalette::for_style_with_overrides(
                true,
                UiStyle::Modern,
                preset.accent_hex,
                &overrides,
            );
            assert!(pal.modern && pal.light, "{id}: modern light");
            assert_eq!(pal.canvas, preset.surface_bg, "{id}: canvas");
            assert_eq!(pal.bg, preset.card_bg, "{id}: card/bg");
            assert_eq!(pal.text, preset.text_fg, "{id}: text");
            assert_eq!(pal.grey, preset.muted_fg, "{id}: muted");
            assert!(
                contrast_ratio_rgb(pal.text, pal.bg) >= 4.5,
                "{id}: text contrast"
            );
            assert!(
                contrast_ratio_rgb(pal.blue, pal.bg) >= 3.5,
                "{id}: accent contrast"
            );

            // Classic Sharp stays untouched even when modern_colors is present.
            let classic = TmPalette::for_style_with_overrides(
                true,
                UiStyle::Classic,
                preset.accent_hex,
                &overrides,
            );
            assert!(!classic.modern);
            assert_eq!(classic.bg, (0xff, 0xff, 0xff));

            // Pinned Dark mode ignores light Cozy/Pastel surface overrides.
            let pinned_dark = TmPalette::for_style_with_overrides(
                false,
                UiStyle::Modern,
                preset.accent_hex,
                &overrides,
            );
            assert_ne!(pinned_dark.canvas, preset.surface_bg);
            assert!(pinned_dark.bg.0 < 60 && pinned_dark.bg.1 < 60);
        }

        // Dark presets (Amber Dusk / Nordic Slate) also propagate cleanly, and pinned Light
        // rejects dark surface overrides.
        for id in ["amber-dusk", "nordic-slate"] {
            let preset = find_theme(id).expect(id);
            let overrides = preset.modern_colors_map();
            let pal = TmPalette::for_style_with_overrides(
                false,
                UiStyle::Modern,
                preset.accent_hex,
                &overrides,
            );
            assert!(pal.modern && !pal.light);
            assert_eq!(pal.canvas, preset.surface_bg, "{id}: dark canvas");
            assert_eq!(pal.bg, preset.card_bg, "{id}: dark card");
            assert_eq!(pal.text, preset.text_fg, "{id}: dark text");

            let pinned_light = TmPalette::for_style_with_overrides(
                true,
                UiStyle::Modern,
                preset.accent_hex,
                &overrides,
            );
            assert_eq!(pinned_light.bg, (0xff, 0xff, 0xff));
        }

        // Verify i18n common button/label English defaults & Ukrainian translations.
        assert_eq!(t_for("en", MsgKey::Ok), "OK");
        assert_eq!(t_for("en", MsgKey::Cancel), "Cancel");
        assert_eq!(t_for("en", MsgKey::Close), "Close");
        assert_eq!(t_for("en", MsgKey::Refresh), "Refresh");
        assert_eq!(t_for("en", MsgKey::Properties), "Properties");
        assert_ne!(t_for("uk", MsgKey::Properties), "Properties");
    }

    #[test]
    fn test_ui_style_state_switches_live() {
        use crate::theme_tm::{set_ui_style, ui_style};
        use nfua_common_rs::theme::UiStyle;
        set_ui_style(UiStyle::Modern);
        assert_eq!(ui_style(), UiStyle::Modern);
        assert!(TmPalette::current(false).modern);
        set_ui_style(UiStyle::Classic);
        assert_eq!(ui_style(), UiStyle::Classic);
        let c = TmPalette::current(false);
        assert!(!c.modern);
        assert_eq!(c.bg, (0x20, 0x20, 0x20));
    }

    #[test]
    fn test_theme_heatmap_dark_and_light() {
        let dark = TmPalette::for_mode(false);
        let light = TmPalette::for_mode(true);
        assert_eq!(dark.bg, (0x20, 0x20, 0x20));
        assert_eq!(light.bg, (0xff, 0xff, 0xff));
        assert_eq!(dark.heat(0.0), (0x2c, 0x2a, 0x21));
        assert_eq!(dark.heat(0.9), (0xd8, 0x4a, 0x16));
        assert_eq!(light.heat(0.0), (0xff, 0xf4, 0xc4));
        assert_eq!(light.heat(0.9), (0xfc, 0x6b, 0x21));
    }

    #[test]
    fn test_options_menu_has_all_cpp_entries_and_submenus() {
        let _lg = LocaleTestGuard::set("en");
        let cfg = TaskMgrConfig::default();
        let items = build_options_menu(&cfg);
        assert_eq!(items.len(), 16, "Options menu must have 7 flags + 6 submenus + 3 separators");
        let labels: Vec<&str> = items
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => Some(label.as_str()),
                MenuItem::Separator => None,
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                "Always on top",
                "Minimize on use",
                "Hide when minimized",
                "Show tray icon with CPU graph",
                "Keep running in the background (instant open)",
                "Record app history",
                "Always ask before ending a task",
                "Theme",
                "Style",
                "Font",
                "Text size",
                "Network units",
                "Set default tab",
            ]
        );
    }

    #[test]
    fn test_three_section_processes_and_network_unit_formatting() {
        let _lg = LocaleTestGuard::set("en");
        let mut tel = Telemetry::new();
        tel.sample_sys(true, None);
        tel.groups.push(mk_group_with_pid(1));
        let has_sys = tel.groups.iter().any(|g| g.section == ProcSection::System);
        let has_bg = tel.groups.iter().any(|g| g.section == ProcSection::Background);
        assert!(has_sys, "expected System processes section");
        assert!(has_bg, "expected Background processes section");
        assert_eq!(crate::telemetry::fmt_net_rate(1024.0 * 1024.0, 5), "1.00 MB/s");
        assert_eq!(crate::telemetry::fmt_total_bytes(192_864_314_725.0), "179.6 GB");
        assert_eq!(crate::telemetry::fmt_hms(311_709.0), "86:35:09");
    }

    #[test]
    fn test_memory_composition_dmi_and_pools() {
        let _lg = LocaleTestGuard::set("en");
        let sample_dmi = "\
Memory Device
\tSize: No Module Installed
\tForm Factor: Unknown
Memory Device
\tSize: 32 GB
\tForm Factor: DIMM
\tSpeed: 3200 MT/s
\tConfigured Memory Speed: 3200 MT/s
Memory Device
\tSize: No Module Installed
Memory Device
\tSize: 32 GB
\tForm Factor: DIMM
\tConfigured Memory Speed: 3200 MT/s
";
        let (spd, slots, ff) = crate::telemetry::parse_dmi_memory(sample_dmi);
        assert_eq!(spd, "3200 MT/s");
        assert_eq!(slots, "2 of 4");
        assert_eq!(ff, "DIMM");

        let mut tel = Telemetry::new();
        tel.sample_sys(false, None);
        assert!(tel.mem_sreclaim_kb > 0, "expected SReclaimable (Paged pool) > 0");
        assert!(tel.mem_sunreclaim_kb > 0, "expected SUnreclaim (Non-paged pool) > 0");
        let (in_use, _mod_kb, _standby, free) = tel.mem_composition_kb();
        assert!(in_use > 0 && free > 0);
    }

    #[test]
    fn test_disk_transfer_rate_rings_and_mount_formatting() {
        let _lg = LocaleTestGuard::set("en");
        assert_eq!(
            crate::telemetry::compact_mounts(&["/".into(), "/boot/efi".into()], true),
            "C: (/, /boot/efi)"
        );
        assert_eq!(crate::telemetry::fmt_bytes(1_500_000_000_000.0, 0), "1.4 TB");
        assert_eq!(crate::telemetry::fmt_rate_bytes(0.0), "0.0 KB/s");
        assert_eq!(crate::telemetry::fmt_rate_bytes(4096.0), "4.0 KB/s");
        assert_eq!(crate::telemetry::fmt_rate_bytes(102400.0), "100 KB/s");
        assert_eq!(crate::telemetry::fmt_rate_bytes(190.7 * 1024.0 * 1024.0), "190.7 MB/s");
        assert!(crate::telemetry::nice_max(21504.0) >= 21504.0);

        let mut tel = Telemetry::new();
        tel.sample_sys(false, None);
        tel.sample_sys(false, None);
        if let Some(d) = tel.disks.first() {
            assert!(d.read_hist.slice_last(60).len() >= 2);
            assert!(d.write_hist.slice_last(60).len() >= 2);
        }
    }

    #[test]
    fn test_gpu_slot_switching_swap_reset_and_enabled_menu() {
        let _lg = LocaleTestGuard::set("en");
        let mut cfg = TaskMgrConfig::default();
        assert_eq!(
            cfg.normalized_gpu_slots(),
            ["3d", "copy", "enc", "dec", "vram", "power"]
        );
        // Switch slot 0 to temp (new metric not in slots)
        assert!(cfg.set_gpu_slot(0, "temp"));
        assert_eq!(cfg.normalized_gpu_slots()[0], "temp");
        // Switch slot 0 to vram (currently in slot 4 -> must swap!)
        assert!(cfg.set_gpu_slot(0, "vram"));
        let slots = cfg.normalized_gpu_slots();
        assert_eq!(slots[0], "vram");
        assert_eq!(slots[4], "temp");
        // All menu items MUST be enabled (never greyed out!)
        let items = build_gpu_slot_items(&cfg, 0, false);
        assert_eq!(items.len(), ALL_GPU_METRIC_IDS.len());
        for it in &items {
            assert!(it.is_selectable(), "GPU metric menu item must be enabled, not greyed out!");
        }
        // Unsplit Intel iGPU labels "Video Decode" -> "Video"
        let items_unsplit = build_gpu_slot_items(&cfg, 0, true);
        let has_video = items_unsplit.iter().any(|it| {
            matches!(it, MenuItem::Action { label, .. } if label == "Video")
        });
        assert!(has_video, "Intel unsplit engine must expose 'Video' label");
        cfg.reset_gpu_slots();
        assert_eq!(cfg.normalized_gpu_slots()[0], "3d");
    }

    #[test]
    fn test_summary_view_compact_size_and_affinity_details() {
        assert_eq!(compute_summary_logical_size(9, true, 1080), (250, 570));
        assert_eq!(compute_summary_logical_size(9, false, 1080), (188, 408));
        assert_eq!(compute_summary_logical_size(20, true, 700), (250, 620));

        // Affinity dialog width & bounds for 1, 16, and 128 cores
        let (w1, _h1) = dialogs::affinity_dialog_logical_size(1);
        let (w16, _h16) = dialogs::affinity_dialog_logical_size(16);
        let (w128, h128) = dialogs::affinity_dialog_logical_size(128);
        assert!(w1 >= 440, "1-core affinity width {w1} < 440");
        assert!(w16 >= 480, "16-core affinity width {w16} must be >= 480 (got {w16})");
        assert_eq!(w16, 496);
        assert_eq!(w128, 496);
        assert!(h128 <= 580);

        let my_pid = std::process::id();
        let aff = crate::telemetry::get_process_affinity(my_pid).expect("sched_getaffinity self");
        assert!(!aff.is_empty());
        assert!(crate::telemetry::set_process_affinity(my_pid, &[]).is_err());

        let mut tel = Telemetry::new();
        tel.sample_sys(true, None);
        tel.groups.push(mk_group_with_pid(1));
        let details = read_process_details(my_pid, &tel.procs, tel.cpu_meta.logical as usize)
            .expect("read_process_details self");
        assert_eq!(details.pid, my_pid);
        assert!(details.threads >= 1);
        assert!(!details.affinity.is_empty());
    }

    fn mk_tmp_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nfua-taskmgr-ut-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn test_hybrid_cpu_detection_intel_amd_and_homogeneous() {
        use crate::telemetry::{detect_cpu_kinds_at, CpuKind};

        // 1. Intel hybrid (cpu_core = 0-7, cpu_atom = 8-15)
        let d_intel = mk_tmp_dir("intel-hyb");
        let _ = fs::create_dir_all(d_intel.join("sys/devices/cpu_core"));
        let _ = fs::create_dir_all(d_intel.join("sys/devices/cpu_atom"));
        let _ = fs::write(d_intel.join("sys/devices/cpu_core/cpus"), "0-7\n");
        let _ = fs::write(d_intel.join("sys/devices/cpu_atom/cpus"), "8-15\n");
        let kinds = detect_cpu_kinds_at(&d_intel, 16);
        assert_eq!(kinds.len(), 16);
        assert_eq!(kinds.iter().filter(|&&k| k == CpuKind::Performance).count(), 8);
        assert_eq!(kinds.iter().filter(|&&k| k == CpuKind::Efficiency).count(), 8);
        assert_eq!(kinds[0], CpuKind::Performance);
        assert_eq!(kinds[7], CpuKind::Performance);
        assert_eq!(kinds[8], CpuKind::Efficiency);
        assert_eq!(kinds[15], CpuKind::Efficiency);
        let _ = fs::remove_dir_all(&d_intel);

        // 2. AMD Zen4c hybrid (cpuinfo_max_freq differs: 0-3 @ 5.1 GHz, 4-11 @ 3.3 GHz)
        let d_amd = mk_tmp_dir("amd-hyb");
        for i in 0..12 {
            let p = d_amd.join(format!("sys/devices/system/cpu/cpu{i}/cpufreq"));
            let _ = fs::create_dir_all(&p);
            let freq = if i < 4 { "5100000\n" } else { "3300000\n" };
            let _ = fs::write(p.join("cpuinfo_max_freq"), freq);
        }
        let kinds_a = detect_cpu_kinds_at(&d_amd, 12);
        assert_eq!(kinds_a.iter().filter(|&&k| k == CpuKind::Performance).count(), 4);
        assert_eq!(kinds_a.iter().filter(|&&k| k == CpuKind::Efficiency).count(), 8);
        assert_eq!(kinds_a[0], CpuKind::Performance);
        assert_eq!(kinds_a[4], CpuKind::Efficiency);
        let _ = fs::remove_dir_all(&d_amd);

        // 3. Homogeneous CPU (all 4.0 GHz -> NOT hybrid!)
        let d_hom = mk_tmp_dir("hom");
        for i in 0..16 {
            let p = d_hom.join(format!("sys/devices/system/cpu/cpu{i}/cpufreq"));
            let _ = fs::create_dir_all(&p);
            let _ = fs::write(p.join("cpuinfo_max_freq"), "4000000\n");
        }
        let kinds_h = detect_cpu_kinds_at(&d_hom, 16);
        assert!(kinds_h.iter().all(|&k| k == CpuKind::Standard));
        let _ = fs::remove_dir_all(&d_hom);
    }

    #[test]
    fn test_multi_gpu_drm_amd_intel_igpu_and_zero_gpu_vm() {
        use crate::nvml::DrmScanner;

        // 0-GPU VM sysroot -> empty Vec, zero panics!
        let d_empty = mk_tmp_dir("drm-empty");
        let mut sc_empty = DrmScanner::with_sysroot(d_empty.clone());
        let gpus_empty = sc_empty.sample_drm_cards(1.0, false, 16 * 1024 * 1024);
        assert!(gpus_empty.is_empty());
        let _ = fs::remove_dir_all(&d_empty);

        // Dual-GPU sysroot: card0 = AMD dGPU (boot_vga=0), card1 = Intel i915 iGPU (boot_vga=1)
        let d_dual = mk_tmp_dir("drm-dual");
        // card0: AMD amdgpu
        let c0 = d_dual.join("sys/class/drm/card0/device");
        let _ = fs::create_dir_all(c0.join("hwmon/hwmon0"));
        let _ = fs::create_dir_all(d_dual.join("sys/bus/pci/drivers/amdgpu"));
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(
            d_dual.join("sys/bus/pci/drivers/amdgpu"),
            c0.join("driver"),
        );
        let _ = fs::write(c0.join("vendor"), "0x1002\n");
        let _ = fs::write(c0.join("device"), "0x744c\n");
        let _ = fs::write(c0.join("boot_vga"), "0\n");
        let _ = fs::write(c0.join("product_name"), "AMD Radeon RX 7900 XTX\n");
        let _ = fs::write(c0.join("gpu_busy_percent"), "42\n");
        let _ = fs::write(c0.join("mem_info_vram_total"), format!("{}\n", 24u64 * 1024 * 1024 * 1024));
        let _ = fs::write(c0.join("mem_info_vram_used"), format!("{}\n", 4u64 * 1024 * 1024 * 1024));
        let _ = fs::write(c0.join("hwmon/hwmon0/temp1_input"), "63000\n");
        let _ = fs::write(c0.join("hwmon/hwmon0/power1_average"), "185000000\n");

        // card1: Intel i915 integrated GPU (boot_vga=1)
        let c1 = d_dual.join("sys/class/drm/card1/device");
        let _ = fs::create_dir_all(c1.join("hwmon/hwmon1"));
        let _ = fs::create_dir_all(d_dual.join("sys/bus/pci/drivers/i915"));
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(
            d_dual.join("sys/bus/pci/drivers/i915"),
            c1.join("driver"),
        );
        let _ = fs::write(c1.join("vendor"), "0x8086\n");
        let _ = fs::write(c1.join("device"), "0x9a49\n");
        let _ = fs::write(c1.join("boot_vga"), "1\n");
        let _ = fs::write(d_dual.join("sys/class/drm/card1/gt_act_freq_mhz"), "950\n");
        let _ = fs::write(d_dual.join("sys/class/drm/card1/gt_max_freq_mhz"), "1300\n");
        let _ = fs::write(c1.join("hwmon/hwmon1/temp1_input"), "48000\n");

        let mut sc_dual = DrmScanner::with_sysroot(d_dual.clone());
        let gpus = sc_dual.sample_drm_cards(1.0, false, 32 * 1024 * 1024); // 32 GB RAM
        assert_eq!(gpus.len(), 2, "must detect both Intel iGPU and AMD dGPU");
        // boot_vga=1 (Intel iGPU) sorted first -> GPU 0!
        assert!(gpus[0].is_igpu, "Intel iGPU must be classified as iGPU");
        assert!(gpus[0].video_unsplit, "Intel i915 must set video_unsplit");
        assert_eq!(gpus[0].shared_total_kb, 16 * 1024 * 1024, "iGPU shared memory = RAM / 2");
        assert_eq!(gpus[0].vram_total_kb, 0, "iGPU must have 0 dedicated VRAM");
        assert_eq!(gpus[0].clock_gfx_mhz, 950);
        // AMD dGPU -> GPU 1!
        assert!(!gpus[1].is_igpu);
        assert_eq!(gpus[1].name, "AMD Radeon RX 7900 XTX");
        assert!((gpus[1].util_3d - 42.0).abs() < 0.1);
        assert_eq!(gpus[1].temp_c, 63);
        assert!((gpus[1].power_w - 185.0).abs() < 0.5);
        let _ = fs::remove_dir_all(&d_dual);
    }

    #[test]
    fn test_kernel_times_rings_span_30m_and_menubar_items() {
        let _lg = LocaleTestGuard::set("en");
        use crate::telemetry::{calc_cpu_pcts, parse_proc_stat, StatCpu, RING_CAP};

        assert_eq!(RING_CAP, 18_000, "RING_CAP must hold 30 real minutes even at Ultra High 10x (0.1s)");
        assert_eq!(normalize_span(30), 60, "legacy 30s must migrate to 60s");
        assert_eq!(normalize_span(1800), 1800, "30m span must be accepted");
        assert_eq!(normalize_span(999), 60, "unknown span falls back to 60s");

        // Span menu must contain "30 minutes" and MUST NOT contain "30 seconds"
        let span_items = build_span_items(1800, "span_");
        let span_labels: Vec<&str> = span_items
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(span_labels, vec!["60 seconds", "2 minutes", "5 minutes", "15 minutes", "30 minutes"]);

        // View menu items check
        let cfg = TaskMgrConfig::default();
        let ui = UiState::default();
        let view_items = build_top_menu_items(2, &cfg, &ui);
        assert!(view_items.iter().any(|it| matches!(it, MenuItem::Submenu { label, .. } if label == "Graph time span")));

        // Kernel time calculation: total delta = 100 (busy=50, kernel=20)
        // -> total busy = 50%, kernel = 20%
        let prev = StatCpu { total: 1000, busy: 500, kernel: 100 };
        let cur = StatCpu { total: 1100, busy: 550, kernel: 120 };
        let (tot, kern) = calc_cpu_pcts(prev, cur);
        assert!((tot - 50.0).abs() < 0.1, "got tot={tot}");
        assert!((kern - 20.0).abs() < 0.1, "got kern={kern}");

        // Parse real /proc/stat line format
        let raw = "cpu  100 10 50 800 20 5 15 0 0 0\ncpu0 50 5 25 400 10 2 8 0 0 0\ncpu1 50 5 25 400 10 3 7 0 0 0\n";
        let (ov, cores) = parse_proc_stat(raw);
        assert_eq!(ov.total, 1000);
        assert_eq!(ov.busy, 180);
        assert_eq!(ov.kernel, 70);
        assert_eq!(cores.len(), 2);
        assert_eq!(cores[0].kernel, 35);
    }

    #[test]
    fn test_usb_flash_classification_hotplug_unplug_and_wifi_net() {
        use crate::telemetry::{discover_disks_at, discover_nets_at};

        assert!(is_whole_disk("mmcblk0"));
        assert!(!is_whole_disk("mmcblk0p1"));
        assert!(is_whole_disk("vda"));
        assert!(!is_whole_disk("vda1"));

        let d = mk_tmp_dir("usb-hotplug");
        let blk = d.join("sys/block");
        // nvme0n1 -> SSD (NVMe)
        let nv = blk.join("nvme0n1");
        let _ = fs::create_dir_all(nv.join("queue"));
        let _ = fs::create_dir_all(nv.join("device"));
        let _ = fs::write(nv.join("size"), "2000000000\n");
        let _ = fs::write(nv.join("queue/rotational"), "0\n");
        let _ = fs::write(nv.join("removable"), "0\n");
        let _ = fs::write(nv.join("device/model"), "Optane SSD\n");

        // sdb -> USB flash stick (removable=1)
        let usb = blk.join("sdb");
        let _ = fs::create_dir_all(usb.join("queue"));
        let _ = fs::create_dir_all(usb.join("device"));
        let _ = fs::write(usb.join("size"), "62500000\n");
        let _ = fs::write(usb.join("queue/rotational"), "0\n");
        let _ = fs::write(usb.join("removable"), "1\n");
        let _ = fs::write(usb.join("device/model"), "SanDisk Ultra USB\n");

        // mmcblk0 -> SD / eMMC
        let mmc = blk.join("mmcblk0");
        let _ = fs::create_dir_all(mmc.join("queue"));
        let _ = fs::write(mmc.join("size"), "125000000\n");
        let _ = fs::write(mmc.join("queue/rotational"), "0\n");

        // loop0 & zram0 -> excluded!
        let _ = fs::create_dir_all(blk.join("loop0"));
        let _ = fs::write(blk.join("loop0/size"), "10000\n");
        let _ = fs::create_dir_all(blk.join("zram0"));
        let _ = fs::write(blk.join("zram0/size"), "10000\n");

        let disks = discover_disks_at(&d);
        assert_eq!(disks.len(), 3, "expected nvme0n1, mmcblk0, sdb only");
        let by_dev = |name: &str| disks.iter().find(|x| x.dev == name).expect("disk present");
        assert_eq!(by_dev("nvme0n1").kind, "SSD (NVMe)");
        assert_eq!(by_dev("sdb").kind, "USB");
        assert_eq!(by_dev("mmcblk0").kind, "SD / eMMC");

        // Verify hot-unplug of sdb safely clamps PerfItem::Disk(2) -> no OOB!
        assert_eq!(parse_perf_item("disk99", 2, 1, 0), PerfItem::Disk(1));
        assert_eq!(parse_perf_item("gpu5", 1, 1, 0), PerfItem::Cpu);
        assert_eq!(parse_perf_item("gpu1", 1, 1, 2), PerfItem::Gpu(1));

        // Network classification: Wi-Fi + Ethernet, filtering docker0 / veth123
        let net = d.join("sys/class/net");
        let _ = fs::create_dir_all(net.join("wlan0/wireless"));
        let _ = fs::write(net.join("wlan0/operstate"), "up\n");
        let _ = fs::create_dir_all(net.join("enp5s0"));
        let _ = fs::write(net.join("enp5s0/operstate"), "up\n");
        let _ = fs::create_dir_all(net.join("docker0"));
        let _ = fs::create_dir_all(net.join("veth0a1b2c"));
        let _ = fs::create_dir_all(net.join("lo"));
        let nets = discover_nets_at(&d);
        assert_eq!(nets.len(), 2);
        assert!(nets.iter().any(|n| n.iface == "wlan0" && n.label == "Wi-Fi" && n.conn_type == "802.11" && n.is_wifi));
        assert!(nets.iter().any(|n| n.iface == "enp5s0" && n.label == "Ethernet" && n.conn_type == "Ethernet"));

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_corrupt_config_recovery_and_default_always_on_top() {
        let d = mk_tmp_dir("cfg-corrupt");
        let ini_p = d.join("config.ini");
        let json_p = d.join("config.json");
        let _ = fs::write(&json_p, "{ \"alwaysOnTop\": true, \"span\": 9999, TRUNCATED...");
        let cfg = TaskMgrConfig::load_from_paths(&ini_p, &json_p);
        assert!(!cfg.always_on_top, "default always_on_top must be false on fresh installs");
        assert_eq!(cfg.span, 60);

        // Explicit valid true is respected
        let _ = fs::write(&json_p, r#"{"alwaysOnTop": true, "span": 1800, "showKernelTimes": true}"#);
        let cfg2 = TaskMgrConfig::load_from_paths(&ini_p, &json_p);
        assert!(cfg2.always_on_top);
        assert_eq!(cfg2.span, 1800);
        assert!(cfg2.show_kernel_times);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_steam_desktop_not_overwritten_by_game_shortcut() {
        use crate::telemetry::DesktopRegistry;

        let d = mk_tmp_dir("steam-desktop");
        let user_apps = d.join("user_apps");
        let sys_apps = d.join("sys_apps");
        let _ = fs::create_dir_all(&user_apps);
        let _ = fs::create_dir_all(&sys_apps);

        // User dir is scanned FIRST — contains a Steam game shortcut with Exec=steam steam://rungameid/...
        let _ = fs::write(
            user_apps.join("Cossacks Back to War.desktop"),
            "[Desktop Entry]\nName=Cossacks: Back to War\nExec=steam steam://rungameid/4850\nIcon=steam_icon_4850\nType=Application\n",
        );
        // System dir has real Steam launcher
        let _ = fs::write(
            sys_apps.join("steam.desktop"),
            "[Desktop Entry]\nName=Steam\nExec=/usr/bin/steam %U\nIcon=steam\nType=Application\n",
        );

        let reg = DesktopRegistry::scan_dirs(&[user_apps, sys_apps]);
        let meta = reg.lookup("steam").expect("steam entry");
        assert_eq!(meta.name, "Steam", "steam MUST NEVER be labeled as a game shortcut!");
        assert_eq!(meta.icon, "steam");

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_tray_meter_pixmap_dimensions_and_colors() {
        let (w, h, px) = tray::render_tray_meter_argb32(24, &[10.0, 45.0, 92.0]);
        assert_eq!((w, h), (24, 24));
        assert_eq!(px.len(), 24 * 24 * 4);
        // Top-left border pixel must be opaque #9aa89a in ARGB32 BE
        assert_eq!(&px[0..4], &[0xff, 0x9a, 0xa8, 0x9a]);
        // Must contain red bar pixel (#e05030) for the 92% sample!
        let has_red = px.as_chunks::<4>().0.contains(&[0xff, 0xe0, 0x50, 0x30]);
        let has_green = px.as_chunks::<4>().0.contains(&[0xff, 0x5f, 0xd6, 0x4a]);
        assert!(has_red, "92% CPU bar must render warm red");
        assert!(has_green, "45% CPU bar must render crisp green");
    }

    #[test]
    fn test_column_widths_defaults_clamping_reset_and_state_json_persistence() {
        let d = mk_tmp_dir("col-widths-state");
        let sp = d.join("state.json");

        // 1. Exact 1:1 default column counts and proportions at 1043 logical px viewport
        for tab in TableKind::ALL {
            let defs = tab.default_widths(1043);
            assert_eq!(defs.len(), tab.col_count(), "col count mismatch for {}", tab.key());
            assert!(defs.iter().all(|&w| (COL_MIN_LOGICAL..=COL_MAX_LOGICAL).contains(&w)));
        }
        assert_eq!(
            TableKind::Processes.default_widths(1043),
            vec![219, 76, 64, 92, 76, 78, 56, 124, 114, 144]
        );
        assert_eq!(
            TableKind::AppHistory.default_widths(1043),
            vec![300, 130, 130, 130, 135]
        );
        assert_eq!(TableKind::Startup.default_widths(1043), vec![240, 260, 110, 433]);
        assert_eq!(
            TableKind::Users.default_widths(1043),
            vec![577, 84, 76, 106, 96, 104]
        );
        assert_eq!(
            TableKind::Details.default_widths(1043),
            vec![164, 68, 76, 98, 52, 106, 58, 86, 335]
        );
        assert_eq!(
            TableKind::Services.default_widths(1043),
            vec![230, 64, 425, 92, 76, 156]
        );

        // 2. Clamping min/max and persisting to state.json
        let mut cw = ColumnWidths::default();
        assert!(cw.set_col(TableKind::Processes, 0, 10, 1043)); // clamped to 40
        assert!(cw.set_col(TableKind::Processes, 2, 9999, 1043)); // clamped to 1200
        assert!(cw.set_col(TableKind::Details, 8, 520, 1043));
        assert!(cw.set_col(TableKind::AppHistory, 0, 220, 1043));
        assert_eq!(cw.effective(TableKind::Processes, 1043)[0], COL_MIN_LOGICAL);
        assert_eq!(cw.effective(TableKind::Processes, 1043)[2], COL_MAX_LOGICAL);
        assert!(!cw.set_col(TableKind::Processes, 99, 200, 1043)); // out of range safely ignored

        // Preserve unrelated keys in state.json
        let _ = fs::write(&sp, r#"{"unrelatedKey": 42}"#);
        cw.save_to_path(&sp);

        let raw = fs::read_to_string(&sp).expect("read state.json");
        let parsed: Value = serde_json::from_str(&raw).expect("valid state.json");
        assert_eq!(parsed["unrelatedKey"], json!(42));
        assert_eq!(parsed["columnWidths"]["processes"][0], json!(COL_MIN_LOGICAL));
        assert_eq!(parsed["columnWidths"]["processes"][2], json!(COL_MAX_LOGICAL));
        assert_eq!(parsed["columnWidths"]["details"][8], json!(520));
        assert_eq!(parsed["columnWidths"]["app_history"][0], json!(220));

        // 3. Reload restores cleanly
        let loaded = ColumnWidths::load_from_path(&sp);
        assert_eq!(loaded.effective(TableKind::Processes, 1043)[0], COL_MIN_LOGICAL);
        assert_eq!(loaded.effective(TableKind::Processes, 1043)[2], COL_MAX_LOGICAL);
        assert_eq!(loaded.effective(TableKind::Details, 1043)[8], 520);
        assert_eq!(loaded.effective(TableKind::AppHistory, 1043)[0], 220);

        // 4. Reset reverts to defaults & persists cleanly
        let mut cw2 = loaded;
        assert!(cw2.reset_tab(TableKind::Processes));
        assert_eq!(
            cw2.effective(TableKind::Processes, 1043),
            TableKind::Processes.default_widths(1043)
        );
        cw2.save_to_path(&sp);
        let reloaded = ColumnWidths::load_from_path(&sp);
        assert_eq!(
            reloaded.effective(TableKind::Processes, 1043),
            TableKind::Processes.default_widths(1043)
        );

        // 5. Corrupt / wrong-length state.json falls back gracefully to defaults
        let _ = fs::write(&sp, "{ broken json");
        let corrupt = ColumnWidths::load_from_path(&sp);
        assert!(corrupt.custom.is_empty());

        let _ = fs::write(
            &sp,
            r#"{"columnWidths":{"processes":[100,200],"details":["bad",1,2,3,4,5,6,7,8],"startup":[5,5000,100,200]}}"#,
        );
        let partial = ColumnWidths::load_from_path(&sp);
        assert!(!partial.custom.contains_key(&TableKind::Processes));
        assert!(!partial.custom.contains_key(&TableKind::Details));
        assert_eq!(
            partial.effective(TableKind::Startup, 1043),
            vec![COL_MIN_LOGICAL, COL_MAX_LOGICAL, 100, 200]
        );

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_column_autofit_measures_header_and_visible_cells() {
        let _lg = LocaleTestGuard::set("en");
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let cfg = TaskMgrConfig::default();
        let mut tel = Telemetry::new();
        tel.sample_sys(true, None);
        tel.groups.push(mk_group_with_pid(1));
        let mut ui = UiState {
            last_vis_rows: 20,
            last_table_view_w_log: 1043,
            ..UiState::default()
        };

        // Shrink Processes Name column to minimum 40 logical px, then auto-fit -> must expand cleanly
        ui.col_widths.set_col(TableKind::Processes, 0, COL_MIN_LOGICAL, 1043);
        assert_eq!(ui.col_widths.effective(TableKind::Processes, 1043)[0], COL_MIN_LOGICAL);
        assert!(auto_fit_column(&mut text, &tel, &cfg, &mut ui, TableKind::Processes, 0, 2.0));
        let fitted = ui.col_widths.effective(TableKind::Processes, 1043)[0];
        assert!(
            fitted > COL_MIN_LOGICAL && fitted <= COL_MAX_LOGICAL,
            "auto-fit width should expand above minimum: got {fitted}"
        );

        // Auto-fit on all 6 table tabs produces valid clamped widths without panicking
        for tab in TableKind::ALL {
            for col in 0..tab.col_count() {
                let _ = auto_fit_column(&mut text, &tel, &cfg, &mut ui, tab, col, 2.0);
                let w = ui.col_widths.effective(tab, 1043)[col];
                assert!(
                    (COL_MIN_LOGICAL..=COL_MAX_LOGICAL).contains(&w),
                    "out-of-bounds width {w} on {} col {col}",
                    tab.key()
                );
            }
        }
    }

    #[test]
    fn test_derive_friendly_name_standalone_rs_binaries() {
        let reg = crate::telemetry::DesktopRegistry::default();
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-dictate",
                "/usr/bin/nfua-dictate",
                "/usr/bin/nfua-dictate",
                &reg,
            ),
            ("Dictation".to_string(), "nfua-dictate".to_string())
        );
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-taskmgr-rs",
                "/usr/bin/nfua-taskmgr-rs --show",
                "/usr/bin/nfua-taskmgr-rs",
                &reg,
            ),
            ("Task Manager".to_string(), "nfua-taskmgr".to_string())
        );
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-explorer-r",
                "/usr/bin/nfua-explorer-rs /tmp",
                "/usr/bin/nfua-explorer-rs",
                &reg,
            ),
            ("File Explorer".to_string(), "nfua-explorer".to_string())
        );
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-notepad-rs",
                "/usr/bin/nfua-notepad-rs notes.txt",
                "/usr/bin/nfua-notepad-rs",
                &reg,
            ),
            ("Notepad".to_string(), "nfua-notepad".to_string())
        );
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-clock-rs",
                "/usr/bin/nfua-clock-rs",
                "/usr/bin/nfua-clock-rs",
                &reg,
            ),
            ("Clock".to_string(), "nfua-clock".to_string())
        );
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-paint-rs",
                "/usr/bin/nfua-paint-rs",
                "/usr/bin/nfua-paint-rs",
                &reg,
            ),
            ("Paint".to_string(), "nfua-paint".to_string())
        );
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-terminal-r",
                "/usr/bin/nfua-terminal-rs",
                "/usr/bin/nfua-terminal-rs",
                &reg,
            ),
            ("Terminal".to_string(), "nfua-terminal".to_string())
        );
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-usbwriter",
                "/usr/bin/nfua-usbwriter",
                "/usr/bin/nfua-usbwriter",
                &reg,
            ),
            ("USB Image Writer".to_string(), "nfua-diskmgmt".to_string())
        );
    }

    #[test]
    fn test_derive_friendly_name_multicall_shell_bin() {
        let reg = crate::telemetry::DesktopRegistry::default();
        // BusyBox symlink invocation: /usr/bin/nfua-explorer -> /usr/lib/nfua-os/nfua-shell-bin
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-explorer",
                "/usr/bin/nfua-explorer /home",
                "/usr/lib/nfua-os/nfua-shell-bin",
                &reg,
            ),
            ("File Explorer".to_string(), "nfua-explorer".to_string())
        );
        // Direct multi-call invocation: nfua-shell-bin nfua-settings --page display
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-settings",
                "nfua-shell-bin nfua-settings --page display",
                "/usr/lib/nfua-os/nfua-shell-bin",
                &reg,
            ),
            ("Settings".to_string(), "nfua-settings".to_string())
        );
        // Direct multi-call with full path + flags + -rs suffix
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-taskmgr",
                "/usr/lib/nfua-os/nfua-shell-bin --quiet nfua-taskmgr-rs --show",
                "/usr/lib/nfua-os/nfua-shell-bin",
                &reg,
            ),
            ("Task Manager".to_string(), "nfua-taskmgr".to_string())
        );
        // Truncated 15-char comm still resolves via argv[0] symlink basename
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-eventviewe",
                "/usr/bin/nfua-eventviewer",
                "/usr/lib/nfua-os/nfua-shell-bin",
                &reg,
            ),
            ("Event Viewer".to_string(), "nfua-eventviewer".to_string())
        );
        // DesktopRegistry lookup with canonical name and Exec=nfua-shell-bin <applet>
        let d = std::env::temp_dir().join(format!(
            "nfua-rust-lab-taskmgr-desktop-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("nfua-explorer.desktop"),
            "[Desktop Entry]\nName=Custom Explorer\nExec=/usr/lib/nfua-os/nfua-shell-bin nfua-explorer %U\nIcon=nfua-explorer\n",
        )
        .unwrap();
        let scanned = crate::telemetry::DesktopRegistry::scan_dirs(std::slice::from_ref(&d));
        assert!(scanned.lookup("nfua-shell-bin").is_none());
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-explorer",
                "/usr/bin/nfua-explorer /home",
                "/usr/lib/nfua-os/nfua-shell-bin",
                &scanned,
            ),
            ("Custom Explorer".to_string(), "nfua-explorer".to_string())
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_t108_truncated_comm_and_deleted_multicall_nfua_daemons() {
        let reg = crate::telemetry::DesktopRegistry::default();
        // 1. Bare 15-char truncated comm with empty exe/cmdline -> Action Center + valid icon
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon("nfua-actioncent", "", "", &reg),
            ("Action Center".to_string(), "nfua-actioncenter".to_string())
        );
        // 2. Live in-place-upgraded multicall daemon with ` (deleted)` suffix on /proc/<pid>/exe
        assert_eq!(
            crate::telemetry::derive_friendly_name_and_icon(
                "nfua-actioncent",
                "nfua-actioncenter --daemon",
                "/home/user/.local/libexec/nfua/nfua-shell-bin (deleted)",
                &reg,
            ),
            ("Action Center".to_string(), "nfua-actioncenter".to_string())
        );
        // 3. Other 15-char truncated comm prefixes + Beta 10 daemons
        let cases: &[(&str, &str, &str, &str)] = &[
            ("nfua-polkit-age", "", "Authentication Agent", "nfua-accounts"),
            ("nfua-input-guar", "", "Input Guard", "nfua-keybinder"),
            ("nfua-network-ag", "", "Network Agent", "nfua-network"),
            ("nfua-scroll-wat", "", "Scroll Watch", "nfua-settings"),
            ("nfua-hud-settin", "", "HUD Settings", "nfua-hud-settings"),
            ("nfua-window-mem", "", "Window Memory", "nfua-settings"),
            ("nfua-capture-ct", "", "Capture Control", "nfua-recorder"),
            ("nfua-latency-pr", "", "Latency Probe", "nfua-bench"),
            ("nfua-lockscreen", "", "Lock Screen", "nfua-lockscreen"),
            ("nfua-lockscreend", "", "Lock Screen Service", "nfua-lockscreen"),
            ("nfua-portal", "", "Portal", "applications-system-symbolic"),
            ("nfua-sched", "", "Esports Scheduler", "nfua-gamemode"),
            ("nfua-dm", "", "Display Manager", "nfua-greeter"),
            ("nfua-sessiond", "", "Session Manager", "nfua-settings"),
            ("nfua-helperd", "", "System Helper Service", "nfua-services"),
            ("nfua-capture-d", "", "Capture Service", "nfua-recorder"),
            ("nfua-snapshot", "", "System Snapshot", "nfua-restore"),
            ("nfua-bootctl", "", "Boot Manager", "nfua-settings"),
            ("nfua-splash", "", "Boot Splash", "nfua-settings"),
            ("nfua-wm", "", "Window Manager", "nfua-settings"),
        ];
        for &(comm, cmd, exp_name, exp_icon) in cases {
            assert_eq!(
                crate::telemetry::derive_friendly_name_and_icon(comm, cmd, "", &reg),
                (exp_name.to_string(), exp_icon.to_string()),
                "failed for comm={comm}"
            );
        }
    }

    #[test]
    fn test_t108_monochrome_icon_contrast_guard_light_and_dark() {
        use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};

        let avg_visible_luma = |ic: &IconPixmap| -> f32 {
            let mut sum = 0.0f64;
            let mut cnt = 0u64;
            for px in ic.rgba.as_chunks::<4>().0 {
                if px[3] > 40 {
                    sum += 0.299 * px[0] as f64 + 0.587 * px[1] as f64 + 0.114 * px[2] as f64;
                    cnt += 1;
                }
            }
            assert!(cnt > 0, "icon must have visible pixels");
            (sum / cnt as f64) as f32
        };

        let light_bg = (0xFF, 0xFF, 0xFF);
        let dark_bg = (0x20, 0x20, 0x20);

        // 1. Synthetic white symbolic icon (#FCFCFC, like breeze-dark system-lock-screen / portal)
        let mut white_rgba = vec![0u8; 16 * 16 * 4];
        for y in 4..12 {
            for x in 4..12 {
                let o = (y * 16 + x) * 4;
                white_rgba[o] = 0xFC;
                white_rgba[o + 1] = 0xFC;
                white_rgba[o + 2] = 0xFC;
                white_rgba[o + 3] = if x == 4 { 128 } else { 255 };
            }
        }
        let white_ic = IconPixmap { w: 16, h: 16, rgba: white_rgba };
        let light_tinted = crate::render::contrast_guard_icon(&white_ic, light_bg)
            .expect("white monochrome icon must be re-tinted on Light row");
        assert!(avg_visible_luma(&light_tinted) <= 110.0);
        // Alpha must be preserved identically (including anti-aliased edge pixel)
        assert_eq!(light_tinted.rgba[(4 * 16 + 4) * 4 + 3], 128);
        assert_eq!(light_tinted.rgba[(5 * 16 + 5) * 4 + 3], 255);
        // On Dark row, white symbolic icon already has crisp contrast -> untouched
        assert!(crate::render::contrast_guard_icon(&white_ic, dark_bg).is_none());

        // 2. Synthetic dark symbolic icon (#232629, like breeze light theme)
        let mut dark_rgba = vec![0u8; 16 * 16 * 4];
        for y in 4..12 {
            for x in 4..12 {
                let o = (y * 16 + x) * 4;
                dark_rgba[o] = 0x23;
                dark_rgba[o + 1] = 0x26;
                dark_rgba[o + 2] = 0x29;
                dark_rgba[o + 3] = 255;
            }
        }
        let dark_ic = IconPixmap { w: 16, h: 16, rgba: dark_rgba };
        let dark_tinted = crate::render::contrast_guard_icon(&dark_ic, dark_bg)
            .expect("dark monochrome icon must be re-tinted on Dark row");
        assert!(avg_visible_luma(&dark_tinted) >= 200.0);
        // On Light row, dark symbolic icon already has crisp contrast -> untouched
        assert!(crate::render::contrast_guard_icon(&dark_ic, light_bg).is_none());

        // 3. Real system icons for Lock Screen & Portal (when installed on host)
        let mut loader = IconLoader::new();
        for key in ["nfua-lockscreen", "applications-system-symbolic"] {
            if let Some(ic) = loader.load(key, 32) {
                let light_eff = crate::render::contrast_guard_icon(ic, light_bg);
                let light_pix = light_eff.as_ref().unwrap_or(ic);
                assert!(
                    avg_visible_luma(light_pix) <= 110.0,
                    "{key} on Light row must have dark contrast (got {})",
                    avg_visible_luma(light_pix)
                );
                let dark_eff = crate::render::contrast_guard_icon(ic, dark_bg);
                let dark_pix = dark_eff.as_ref().unwrap_or(ic);
                assert!(
                    avg_visible_luma(dark_pix) >= 150.0,
                    "{key} on Dark row must have light contrast (got {})",
                    avg_visible_luma(dark_pix)
                );
            }
        }

        // 4. Full-color icon (synthetic + real `nfua-power` when present) MUST NOT be altered
        let mut color_rgba = vec![0u8; 16 * 16 * 4];
        for y in 2..14 {
            for x in 2..14 {
                let o = (y * 16 + x) * 4;
                color_rgba[o] = 0xF5;
                color_rgba[o + 1] = 0xB8;
                color_rgba[o + 2] = 0x10;
                color_rgba[o + 3] = 255;
            }
        }
        let color_ic = IconPixmap { w: 16, h: 16, rgba: color_rgba };
        assert!(crate::render::contrast_guard_icon(&color_ic, light_bg).is_none());
        assert!(crate::render::contrast_guard_icon(&color_ic, dark_bg).is_none());
        if let Some(power_ic) = loader.load("nfua-power", 32) {
            assert!(
                crate::render::contrast_guard_icon(power_ic, light_bg).is_none(),
                "full-color nfua-power icon must not be modified on Light row"
            );
            assert!(
                crate::render::contrast_guard_icon(power_ic, dark_bg).is_none(),
                "full-color nfua-power icon must not be modified on Dark row"
            );
        }
    }

    #[test]
    fn test_apps_section_includes_self_when_mapped() {
        let my_pid = std::process::id();
        let mut ap = HashSet::new();
        include_self_if_mapped(&mut ap, false, my_pid);
        assert!(!ap.contains(&my_pid));

        include_self_if_mapped(&mut ap, true, my_pid);
        assert!(ap.contains(&my_pid));

        let mut tel = Telemetry::new();
        tel.sample_sys(true, Some(&ap));
        let self_group = tel
            .groups
            .iter()
            .find(|g| g.children.iter().any(|c| c.pid == my_pid))
            .expect("current process must be present in telemetry groups");
        assert_eq!(
            self_group.section,
            ProcSection::Apps,
            "Task Manager (my_pid) must appear in Apps section when mapped"
        );
    }

    #[test]
    fn test_wait_chain_options_gating_unit_plan_and_helpers() {
        // Wait chain analyzer reads /proc/<self>/task/* read-only without panicking
        let my_pid = std::process::id();
        let mut tel = Telemetry::new();
        tel.record_app_history = false;
        tel.app_history.clear();
        tel.sample_sys(true, None);
        assert!(
            tel.app_history.is_empty(),
            "record_app_history=false must prevent live app history recording"
        );

        let wc = crate::telemetry::analyze_wait_chain(my_pid, &tel.procs);
        assert_eq!(wc.root.pid, my_pid);
        assert!(!wc.root.children.is_empty(), "current process must have >=1 thread");
        assert!(!wc.summary.is_empty());

        // Live IPC config key updates wire all 4 options toggles cleanly
        let mut cfg = TaskMgrConfig::default();
        apply_live_config_key(&mut cfg, &mut tel, None, "confirmEndTask", &json!(false)).unwrap();
        assert!(!cfg.confirm_end_task);
        apply_live_config_key(&mut cfg, &mut tel, None, "minimizeOnUse", &json!(true)).unwrap();
        assert!(cfg.minimize_on_use);
        apply_live_config_key(&mut cfg, &mut tel, None, "hideWhenMinimized", &json!(true)).unwrap();
        assert!(cfg.hide_when_minimized);
        apply_live_config_key(&mut cfg, &mut tel, None, "recordAppHistory", &json!(true)).unwrap();
        assert!(cfg.record_app_history);
        assert!(tel.record_app_history);

        // Unit plan JSON structure
        let up = unit_plan_json();
        assert_eq!(up["unit"], "nfua-taskmgr.service");
        assert!(up["resident"].as_array().unwrap().iter().any(|v| v == "systemd-run"));
        assert!(up["restart"].as_array().unwrap().iter().any(|v| v == "--show"));

        // Shell restart detection & command splitting
        assert_eq!(shell_restart_name("nfua-explorer", ""), Some("explorer"));
        assert_eq!(shell_restart_name("nfua-taskbar", ""), Some("taskbar"));
        assert_eq!(shell_restart_name("firefox", "/usr/bin/firefox"), None);
        assert_eq!(
            split_command_words("xterm -title \"Hello World\" /tmp/a"),
            vec!["xterm", "-title", "Hello World", "/tmp/a"]
        );

        // Kernel thread detection
        let mut kproc = tel.procs[0].clone();
        kproc.pid = 2;
        kproc.ppid = 0;
        kproc.cmdline.clear();
        kproc.exe_path.clear();
        assert!(crate::telemetry::is_kernel_thread(&kproc));
        let mut uproc = kproc.clone();
        uproc.pid = 1234;
        uproc.ppid = 1;
        uproc.is_kthread = false;
        uproc.cmdline = "/usr/bin/app".into();
        assert!(!crate::telemetry::is_kernel_thread(&uproc));
    }

    // ---- 2026-12-03 manual GUI QA regressions -------------------------------

    fn mk_group(name: &str, key: &str, cpu: f32, mem_kb: u64) -> crate::telemetry::ProcGroup {
        crate::telemetry::ProcGroup {
            key: key.into(),
            display_name: name.into(),
            icon_key: String::new(),
            section: ProcSection::Background,
            children: Vec::new(),
            cpu_pct: cpu,
            mem_kb,
            disk_bps: 0.0,
            net_bps: 0.0,
            gpu_pct: 0.0,
            gpu_engine: String::new(),
            power_score: 0.0,
            power_trend_score: 0.0,
        }
    }

    fn sorted_names(groups: &[crate::telemetry::ProcGroup], col: SortCol, asc: bool) -> Vec<String> {
        let mut v: Vec<&crate::telemetry::ProcGroup> = groups.iter().collect();
        v.sort_by(|a, b| {
            let o = crate::render::cmp_group_metric(a, b, col);
            (if asc { o } else { o.reverse() }).then_with(|| crate::render::cmp_group_name(a, b))
        });
        v.iter().map(|g| g.display_name.clone()).collect()
    }

    #[test]
    fn test_sort_ignores_sub_display_jitter_and_breaks_ties_by_name() {
        // Tick 1 and tick 2 differ only below the shown 0.1% / 0.1 MB precision.
        let t1 = vec![mk_group("zeta", "z", 0.04, 1000), mk_group("alpha", "a", 0.01, 1010), mk_group("mid", "m", 2.0, 5000)];
        let t2 = vec![mk_group("zeta", "z", 0.01, 1010), mk_group("alpha", "a", 0.04, 1000), mk_group("mid", "m", 2.0, 5000)];
        for col in [SortCol::Cpu, SortCol::Memory] {
            for asc in [true, false] {
                assert_eq!(sorted_names(&t1, col, asc), sorted_names(&t2, col, asc), "{col:?} asc={asc}");
            }
        }
        assert_eq!(sorted_names(&t1, SortCol::Cpu, true), ["alpha", "zeta", "mid"]);
        // Descending keeps the tie-break A to Z.
        assert_eq!(sorted_names(&t1, SortCol::Cpu, false), ["mid", "alpha", "zeta"]);
        // Values that differ on screen still sort by value.
        assert_eq!(crate::render::cmp_shown(0.3, 0.2, crate::render::CPU_QUANTUM), std::cmp::Ordering::Greater);
    }

    #[test]
    fn test_scrollbar_drag_keeps_grab_offset_and_reaches_last_row() {
        // 100 rows, 20 visible, 400 px track at y=100.
        let (ty, th) = crate::render::scrollbar_thumb(100, 400, 0, 80, 20.0, 100.0);
        assert_eq!((ty, th), (100, 80));
        // Grab the thumb 40 px inside without moving: no jump.
        assert_eq!(crate::render::scroll_offset_for_drag(140, 40, 100, 400, th, 80), 0);
        // Thumb bottom reaching the track end is the last row (old code needed
        // the pointer itself at the very track end and stopped short).
        assert_eq!(crate::render::scroll_offset_for_drag(100 + 400 - th + 40, 40, 100, 400, th, 80), 80);
        assert_eq!(crate::render::scroll_offset_for_drag(10_000, 40, 100, 400, th, 80), 80);
        // Painting and dragging agree: thumb at max offset ends at the track end.
        let (ty2, th2) = crate::render::scrollbar_thumb(100, 400, 80, 80, 20.0, 100.0);
        assert_eq!(ty2 + th2, 500);

        let mut ui = UiState {
            scroll_track_y: 100,
            scroll_track_h: 400,
            last_total_rows: 100,
            last_vis_rows: 20,
            ..UiState::default()
        };
        assert!(!begin_scroll_drag(&mut ui, 140)); // grab inside thumb: stays at 0
        assert_eq!(ui.scroll_grab_off, 40);
        assert!(update_scroll_from_y(&mut ui, 460));
        assert_eq!(ui.scroll_row, 80);
    }

    #[test]
    fn test_ctrl_tab_cycles_all_tabs_both_ways() {
        let mut t = MainTab::Processes;
        for _ in 0..7 {
            t = cycle_main_tab(t, false);
        }
        assert_eq!(t, MainTab::Processes);
        assert_eq!(cycle_main_tab(MainTab::Processes, false), MainTab::Performance);
        assert_eq!(cycle_main_tab(MainTab::Processes, true), MainTab::Services);
        assert_eq!(cycle_main_tab(MainTab::Services, false), MainTab::Processes);
    }

    #[test]
    fn test_search_box_ctrl_keys_are_not_typed() {
        assert_eq!(search_edit_for_key(b'a' as u32, true), SearchEdit::SelectAll);
        assert_eq!(search_edit_for_key(b'c' as u32, true), SearchEdit::Copy);
        assert_eq!(search_edit_for_key(b'x' as u32, true), SearchEdit::Cut);
        assert_eq!(search_edit_for_key(b'v' as u32, true), SearchEdit::Paste);
        assert_eq!(search_edit_for_key(b'U' as u32, true), SearchEdit::Clear);
        assert_eq!(search_edit_for_key(XK_BACKSPACE, true), SearchEdit::Clear);
        assert_eq!(search_edit_for_key(b'z' as u32, true), SearchEdit::Ignore);
        assert_eq!(search_edit_for_key(b'a' as u32, false), SearchEdit::Insert('a'));
        assert_eq!(search_edit_for_key(XK_BACKSPACE, false), SearchEdit::Backspace);
        assert_eq!(search_edit_for_key(XK_DELETE, false), SearchEdit::DeleteForward);
        assert_eq!(search_edit_for_key(0xffc2, false), SearchEdit::Ignore);
        assert_eq!(search_edit_for_event(0, 0, false, false, Some('Ї')), SearchEdit::Insert('Ї'));
        assert_eq!(search_edit_for_event(0, 0, false, true, Some('Ї')), SearchEdit::Ignore);

        let mut ui = UiState { last_total_rows: 5, last_vis_rows: 2, ..UiState::default() };
        ui.rendered_rows = vec![
            None,
            Some(crate::render::SelectableRow::Detail { pid: 10 }),
            Some(crate::render::SelectableRow::Detail { pid: 20 }),
            None,
            Some(crate::render::SelectableRow::Detail { pid: 30 }),
        ];
        assert!(ui.step_row_selection(1));
        assert_eq!(ui.selected_pid, Some(10));
        assert_eq!(ui.scroll_row, 0);
        assert!(ui.step_row_selection(1));
        assert_eq!(ui.selected_pid, Some(20));
        assert_eq!(ui.scroll_row, 1);
        assert!(ui.step_row_selection(1));
        assert_eq!(ui.selected_pid, Some(30));
        assert_eq!(ui.scroll_row, 3);
        assert!(ui.step_row_selection(-1));
        assert_eq!(ui.selected_pid, Some(20));
        assert_eq!(ui.scroll_row, 2);
    }

    #[test]
    fn test_search_box_mouse_caret_selection_arrows_and_ukrainian_numpad() {
        use crate::render::nearest_char_boundary;
        use nfua_common_rs::xkb::{CoreKeymap, STATE_MOD2, STATE_SHIFT};

        // 1. Caret placement via nearest character boundary
        let cum = [0, 10, 22, 34, 46];
        assert_eq!(nearest_char_boundary(-5, &cum), 0);
        assert_eq!(nearest_char_boundary(0, &cum), 0);
        assert_eq!(nearest_char_boundary(4, &cum), 0);
        assert_eq!(nearest_char_boundary(5, &cum), 1);
        assert_eq!(nearest_char_boundary(15, &cum), 1);
        assert_eq!(nearest_char_boundary(16, &cum), 2);
        assert_eq!(nearest_char_boundary(40, &cum), 4);
        assert_eq!(nearest_char_boundary(999, &cum), 4);

        // 2. Typing English, Ukrainian, and NumPad digits at caret + selection replace
        let km = CoreKeymap::from_parts(
            10,
            4,
            vec![
                0x0061, 0x0041, 0x06c6, 0x06e6, // 10: a A ф Ф
                0x0073, 0x0053, 0x06a6, 0x06b6, // 11: s S і І
                0xff9c, 0xffb1, 0, 0,           // 12: KP_End / KP_1
                0xff99, 0xffb2, 0, 0,           // 13: KP_Down / KP_2
                0xff9f, 0xffae, 0, 0,           // 14: KP_Delete / KP_Decimal
            ],
        );
        let g1 = 1u16 << 13;

        let mut ui = UiState { search_focused: true, ..UiState::default() };
        // Type Ukrainian "Фі" + NumPad "12." with NumLock ON
        for (kc, st) in [
            (10, g1 | STATE_SHIFT),
            (11, g1),
            (12, g1 | STATE_MOD2),
            (13, STATE_MOD2),
            (14, STATE_MOD2),
        ] {
            let xkb_ks = km.lookup(kc, st);
            let ch = nfua_common_rs::xkb::keysym_to_char(xkb_ks);
            let edit = search_edit_for_event(0, xkb_ks, (st & STATE_SHIFT) != 0, false, ch);
            let (changed, _) = apply_search_edit(&mut ui, edit);
            assert!(changed);
        }
        assert_eq!(ui.search_text, "Фі12.");
        assert_eq!(ui.search_cursor, 5);
        assert_eq!(ui.search_sel_range(), None);

        // 3. Shift+Left extends selection, typing replaces active selection
        let (_, _) = apply_search_edit(&mut ui, search_edit_for_event(XK_LEFT, XK_LEFT, true, false, None));
        let (_, _) = apply_search_edit(&mut ui, search_edit_for_event(XK_LEFT, XK_LEFT, true, false, None));
        assert_eq!(ui.search_sel_range(), Some((3, 5)));
        assert_eq!(ui.search_selected_text().as_deref(), Some("2."));
        // Copy returns selected text
        let (changed, clip) = apply_search_edit(&mut ui, search_edit_for_event(b'c' as u32, 0, false, true, None));
        assert!(!changed);
        assert_eq!(clip, Some(SearchClipAction::Copy("2.".into())));
        // Replace selection with '9'
        let (changed, _) = apply_search_edit(&mut ui, SearchEdit::Insert('9'));
        assert!(changed);
        assert_eq!(ui.search_text, "Фі19");
        assert_eq!(ui.search_cursor, 4);
        assert_eq!(ui.search_sel_range(), None);

        // 4. Home / Shift+Right / Cut / Paste / Backspace / Delete
        apply_search_edit(&mut ui, search_edit_for_event(XK_HOME, XK_HOME, false, false, None));
        assert_eq!(ui.search_cursor, 0);
        apply_search_edit(&mut ui, search_edit_for_event(XK_RIGHT, XK_RIGHT, true, false, None));
        apply_search_edit(&mut ui, search_edit_for_event(XK_RIGHT, XK_RIGHT, true, false, None));
        assert_eq!(ui.search_selected_text().as_deref(), Some("Фі"));
        let (changed, clip) = apply_search_edit(&mut ui, search_edit_for_event(b'x' as u32, 0, false, true, None));
        assert!(changed);
        assert_eq!(clip, Some(SearchClipAction::Copy("Фі".into())));
        assert_eq!(ui.search_text, "19");
        assert_eq!(ui.search_cursor, 0);
        // Paste at caret (index 0)
        assert!(ui.search_insert_str("abc "));
        assert_eq!(ui.search_text, "abc 19");
        assert_eq!(ui.search_cursor, 4);
        // DeleteForward removes '1'
        apply_search_edit(&mut ui, search_edit_for_event(XK_DELETE, XK_DELETE, false, false, None));
        assert_eq!(ui.search_text, "abc 9");
        // Backspace removes ' '
        apply_search_edit(&mut ui, search_edit_for_event(XK_BACKSPACE, XK_BACKSPACE, false, false, None));
        assert_eq!(ui.search_text, "abc9");
        assert_eq!(ui.search_cursor, 3);

        // 5. Double-click word select and Ctrl+A select-all + Backspace
        ui.search_text = "alpha beta 42".into();
        ui.search_select_word_at(7); // inside "beta"
        assert_eq!(ui.search_selected_text().as_deref(), Some("beta"));
        assert_eq!(ui.search_sel_range(), Some((6, 10)));
        // Ctrl+A selects all
        apply_search_edit(&mut ui, search_edit_for_event(b'a' as u32, 0, false, true, None));
        assert_eq!(ui.search_sel_range(), Some((0, 13)));
        assert_eq!(ui.search_selected_text().as_deref(), Some("alpha beta 42"));
        // Shift+Home from End collapses selection to empty at 0
        apply_search_edit(&mut ui, search_edit_for_event(XK_HOME, XK_HOME, true, false, None));
        assert_eq!(ui.search_cursor, 0);
        assert_eq!(ui.search_sel_range(), None);
        // Shift+End selects all again, then Backspace clears
        apply_search_edit(&mut ui, search_edit_for_event(XK_END, XK_END, true, false, None));
        assert_eq!(ui.search_sel_range(), Some((0, 13)));
        apply_search_edit(&mut ui, search_edit_for_event(XK_BACKSPACE, XK_BACKSPACE, false, false, None));
        assert_eq!(ui.search_text, "");
        assert_eq!(ui.search_cursor, 0);

        // 6. NumLock OFF + KP_Delete deletes forward; NumLock ON + Shift + KP_End extends to End
        ui.search_text = "task".into();
        ui.search_cursor = 1;
        let del_ks = km.lookup(14, 0); // KP_Delete
        assert_eq!(del_ks, XK_KP_DELETE);
        let edit = search_edit_for_event(0, del_ks, false, false, nfua_common_rs::xkb::keysym_to_char(del_ks));
        assert_eq!(edit, SearchEdit::DeleteForward);
        apply_search_edit(&mut ui, edit);
        assert_eq!(ui.search_text, "tsk");

        let end_ks = km.lookup(12, STATE_MOD2 | STATE_SHIFT); // KP_End with Shift
        assert_eq!(end_ks, XK_KP_END);
        let edit = search_edit_for_event(0, end_ks, true, false, nfua_common_rs::xkb::keysym_to_char(end_ks));
        assert_eq!(edit, SearchEdit::MoveEnd { extend: true });
        apply_search_edit(&mut ui, edit);
        assert_eq!(ui.search_sel_range(), Some((1, 3)));
        assert_eq!(ui.search_selected_text().as_deref(), Some("sk"));
    }

    #[test]
    fn test_delete_key_only_ends_visible_selection() {
        let mut ui = UiState {
            selected_pid: Some(4242),
            ..UiState::default()
        };
        for (tab, want) in [
            (MainTab::Processes, true),
            (MainTab::Details, true),
            (MainTab::Performance, false),
            (MainTab::AppHistory, false),
            (MainTab::Startup, false),
            (MainTab::Users, false),
            (MainTab::Services, false),
        ] {
            ui.tab = tab;
            ui.fewer = false;
            assert_eq!(delete_key_ends_task(&ui), want, "{tab:?}");
        }
        ui.fewer = true;
        assert!(delete_key_ends_task(&ui));
        clear_process_selection(&mut ui);
        assert_eq!((ui.selected_pid, ui.selected_proc_key.clone()), (None, None));
    }

    #[test]
    fn test_env_secrets_are_hidden_in_properties() {
        use crate::telemetry::{redact_env_entry, ENV_HIDDEN};
        for secret in ["APP_CSRF_TOKEN=abc", "GITHUB_TOKEN=x", "DB_PASSWORD=p", "MY_API_KEY=k", "SESSION_COOKIE=c", "AWS_SECRET_ACCESS_KEY=s", "SSH_KEY=v"] {
            let out = redact_env_entry(secret);
            assert!(out.ends_with(&format!("={ENV_HIDDEN}")), "{secret} -> {out}");
            assert_eq!(out.split('=').next(), secret.split('=').next());
        }
        for plain in ["HOME=/home/u", "SSH_AUTH_SOCK=/run/x", "XAUTHORITY=/tmp/x", "PATH=/bin", "OLDPWD=/", "EMPTY_TOKEN=", "NOEQUALS"] {
            assert_eq!(redact_env_entry(plain), plain);
        }
    }

    #[test]
    fn test_details_name_restores_truncated_comm() {
        use crate::telemetry::full_process_name;
        assert_eq!(full_process_name("at-spi-bus-laun", "/usr/libexec/at-spi-bus-launcher --launch-immediately"), "at-spi-bus-launcher");
        assert_eq!(full_process_name("example-launche", "/home/u/.local/bin/example-launcher-tool"), "example-launcher-tool");
        // Short names and unrelated argv0 stay as the kernel name.
        assert_eq!(full_process_name("bash", "/bin/bash -c x"), "bash");
        assert_eq!(full_process_name("kworker/u64:2-e", ""), "kworker/u64:2-e");
        assert_eq!(full_process_name("python3.14-wrap", "/usr/bin/python3 x.py"), "python3.14-wrap");
    }

    #[test]
    fn test_compact_mounts_survives_duplicate_mount_points() {
        use crate::telemetry::compact_mounts;
        // Stacked mounts list the same target twice: used to index past the end / underflow.
        assert_eq!(compact_mounts(&["/".into(), "/".into()], true), "C: (/)");
        assert_eq!(compact_mounts(&["/home".into(), "/home".into()], false), "/home");
        assert_eq!(compact_mounts(&["/data".into(), "/data".into(), "/data".into()], true), "C: (/data)");
        assert_eq!(
            compact_mounts(&["/".into(), "/boot/efi".into(), "/".into()], true),
            "C: (/, /boot/efi)"
        );
        assert_eq!(compact_mounts(&[], true), "Not mounted");
    }

    #[test]
    fn test_main_loop_sleeps_until_tick_when_idle() {
        // Idle: one wakeup per tick, not 20 per second.
        assert_eq!(main_loop_wait_ms(Duration::from_millis(1000), false), 1000);
        assert_eq!(main_loop_wait_ms(Duration::from_millis(0), false), 0);
        // A background worker is due: short polling slices.
        assert_eq!(main_loop_wait_ms(Duration::from_millis(1000), true), 50);
        assert_eq!(main_loop_wait_ms(Duration::from_millis(20), true), 20);
        // Absurd durations never overflow the poll() timeout.
        assert_eq!(main_loop_wait_ms(Duration::from_secs(u64::MAX / 2), false), i32::MAX);
    }

    #[test]
    fn test_hidden_and_minimized_tick_at_tray_rate() {
        // Visible: the configured refresh speed (incl. 100 ms "very high" and 500 ms "high").
        assert_eq!(tray_tick_interval_ms(true, 1000), 1000);
        assert_eq!(tray_tick_interval_ms(true, 100), 100);
        assert_eq!(tray_tick_interval_ms(true, 500), 500);
        // Hidden in the tray or minimized: low-wake 2.5s tray meter tick whatever the speed.
        assert_eq!(tray_tick_interval_ms(false, 100), 2500);
        assert_eq!(tray_tick_interval_ms(false, 4000), 2500);
        // Only the minimized -> shown edge resumes the full scan + repaint.
        assert!(iconic_restored(true, false));
        assert!(!iconic_restored(false, false));
        assert!(!iconic_restored(false, true));
        assert!(!iconic_restored(true, true));
    }

    #[test]
    fn test_app_window_filter() {
        let (normal, dialog, dock) = (10, 11, 12);
        assert!(app_window_counts(None, false, normal, dialog));
        assert!(app_window_counts(Some(normal), false, normal, dialog));
        assert!(app_window_counts(Some(dialog), false, normal, dialog));
        assert!(!app_window_counts(Some(dock), false, normal, dialog));
        assert!(!app_window_counts(Some(normal), true, normal, dialog));
        assert!(!app_window_counts(None, true, normal, dialog));
    }

    #[test]
    fn test_user_writes_blocked_only_in_real_home_from_automation() {
        use crate::telemetry::user_write_blocked_for;
        let home = std::path::Path::new("/home/u");
        let real = std::path::Path::new("/home/u/.config/autostart");
        let private = std::path::Path::new("/tmp/test-home/.config/autostart");
        assert!(!user_write_blocked_for(real, false, Some(home)), "the user's own click always works");
        assert!(user_write_blocked_for(real, true, Some(home)), "automation never writes the real home");
        assert!(!user_write_blocked_for(private, true, Some(home)), "private test HOME stays writable");
        assert!(user_write_blocked_for(private, true, None), "unknown home: refuse");
        assert!(user_write_blocked_for(private, true, Some(std::path::Path::new("/"))), "root home: refuse");
    }

    #[test]
    fn test_uk_i18n_menus_tabs_tooltip_and_layout() {
        let _lg = LocaleTestGuard::set("uk");
        use crate::render::{render_frame_with, TAB_NAMES};

        // Top menus keep canonical internal action IDs while translating labels to Ukrainian.
        let cfg = TaskMgrConfig::default();
        let ui_def = UiState::default();
        let file_items = build_top_menu_items(0, &cfg, &ui_def);
        assert!(matches!(
            &file_items[0],
            MenuItem::Action { id, label, .. } if id == "run_new" && label == "Запустити нове завдання"
        ));
        assert!(matches!(
            &file_items[2],
            MenuItem::Action { id, label, .. } if id == "exit" && label != "Exit"
        ));

        let opts_items = build_options_menu(&cfg);
        assert_eq!(opts_items.len(), 16);
        assert!(matches!(
            &opts_items[0],
            MenuItem::Action { id, label, .. } if id == "always_on_top" && label == "Поверх інших вікон"
        ));

        let view_items = build_top_menu_items(2, &cfg, &ui_def);
        assert!(view_items.iter().any(|it| matches!(
            it,
            MenuItem::Submenu { label, .. } if label != "Graph time span"
        )));

        let span_items = build_span_items(60, "span_");
        let span_labels: Vec<&str> = span_items
            .iter()
            .filter_map(|it| match it {
                MenuItem::Action { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            span_labels,
            vec!["60 секунд", "2 хвилини", "5 хвилин", "15 хвилин", "30 хвилин"]
        );

        let gpu_unsplit = build_gpu_slot_items(&cfg, 0, true);
        assert!(gpu_unsplit.iter().any(|it| matches!(
            it,
            MenuItem::Action { id, label, .. } if id == "gmetric_dec" && label == "Відео"
        )));

        // All 7 tabs translate cleanly into Ukrainian.
        let uk_tabs: Vec<&str> = TAB_NAMES.iter().map(|&n| i18n::tr(n)).collect();
        assert_eq!(
            uk_tabs,
            vec![
                "Процеси",
                "Швидкодія",
                "Журнал програм",
                "Автозапуск",
                "Користувачі",
                "Деталі",
                "Служби",
            ]
        );

        let mut tel = Telemetry::new();
        tel.sample_sys(true, None);
        tel.groups.push(mk_group_with_pid(1));
        let tip = tray_tooltip(&tel);
        assert!(tip.contains("Пам'ять") || tip.contains("CPU"), "unexpected tooltip: {tip}");

        // Render every main tab + Performance views + Fewer details at 200% scale in Ukrainian
        // and verify non-overlapping menu, tab, and footer hit targets.
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let pal = TmPalette::for_mode(false);
        let scale = 2.0;
        let mut surf = ShmSurface::new_offscreen(2120, 1400);

        for tab in [
            MainTab::Processes,
            MainTab::Performance,
            MainTab::AppHistory,
            MainTab::Startup,
            MainTab::Users,
            MainTab::Details,
            MainTab::Services,
        ] {
            let mut ui = UiState {
                tab,
                selected_pid: Some(1),
                selected_startup: Some(0),
                ..UiState::default()
            };
            let hits = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, scale);

            let menu_rects: Vec<&HitRect> = hits
                .iter()
                .filter(|r| matches!(r.target, HitTarget::Menu(_)))
                .collect();
            assert_eq!(menu_rects.len(), 3);
            for w in menu_rects.windows(2) {
                assert!(w[0].x + w[0].w <= w[1].x, "menu overlap on {tab:?}");
            }

            let tab_rects: Vec<&HitRect> = hits
                .iter()
                .filter(|r| matches!(r.target, HitTarget::Tab(_)))
                .collect();
            assert_eq!(tab_rects.len(), 7, "all 7 uk tabs should fit at 1060x700@200%");
            for w in tab_rects.windows(2) {
                assert!(w[0].x + w[0].w <= w[1].x, "tab overlap on {tab:?}");
            }

            if let (Some(tog), Some(act)) = (
                hits.iter().find(|r| matches!(r.target, HitTarget::ToggleFewer)),
                hits.iter().find(|r| matches!(r.target, HitTarget::FooterAction)),
            ) {
                assert!(tog.x + tog.w <= act.x, "footer toggle/action overlap on {tab:?}");
            }
        }

        // Verify Performance subpages (Cpu, Memory, Disk, Net, Gpu) render cleanly in Ukrainian.
        for perf_sel in [
            PerfItem::Cpu,
            PerfItem::Memory,
            PerfItem::Disk(0),
            PerfItem::Net(0),
            PerfItem::Gpu(0),
        ] {
            let mut ui = UiState {
                tab: MainTab::Performance,
                perf_sel,
                ..UiState::default()
            };
            let hits = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, scale);
            let resmon = hits.iter().find(|r| matches!(r.target, HitTarget::FooterResmon)).unwrap();
            let span_pill = hits.iter().find(|r| matches!(r.target, HitTarget::FooterSpanPill)).unwrap();
            let spd_pill = hits.iter().find(|r| matches!(r.target, HitTarget::FooterSpeedPill)).unwrap();
            assert!(resmon.x + resmon.w <= span_pill.x);
            assert!(span_pill.x + span_pill.w <= spd_pill.x);
        }

        // Verify Fewer details compact mode renders cleanly in Ukrainian.
        let mut ui_fewer = UiState {
            fewer: true,
            selected_pid: Some(1),
            ..UiState::default()
        };
        let fewer_hits = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui_fewer, &pal, scale);
        assert!(fewer_hits.iter().any(|r| matches!(r.target, HitTarget::ToggleFewer)));
        assert!(fewer_hits.iter().any(|r| matches!(r.target, HitTarget::FooterAction)));
    }

    /// The Memory page "Free RAM" / "Trim Idle Apps..." buttons fit and stay hard-edged at 100-200 %
    /// in English and Ukrainian, in every button state. At the standard size they sit inline in the
    /// "Memory" header between the title and the total, so the graph starts exactly where the CPU
    /// graph does; in a narrow window they drop onto their own row under the header. Never overlap.
    #[test]
    fn test_memory_page_free_ram_row_fits_every_scale_and_language() {
        use crate::memtools::{FreeRamState, Reclaimed};
        use crate::render::{render_frame_with, MEM_ACTIONS_H, PT_TO_PX};
        use nfua_common_rs::text::FontRole;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let tel = Telemetry::new();
        let cfg = TaskMgrConfig::default();
        let pal = TmPalette::for_mode(false);
        let states = [
            FreeRamState::Idle,
            FreeRamState::Running,
            FreeRamState::Done(Reclaimed { before_kb: 1, after_kb: 655_361, freed_kb: 655_360, compact_skipped: false }),
            // The longest result line: freed, but a game kept compaction out.
            FreeRamState::Done(Reclaimed { before_kb: 1, after_kb: 25_165_825, freed_kb: 25_165_824, compact_skipped: true }),
            FreeRamState::Failed("Could not free memory: the memory service is not installed".into()),
        ];
        let tot_gb = tel.mem_total_kb as f64 / (1024.0 * 1024.0);
        for loc in ["en", "uk"] {
            let _lg = LocaleTestGuard::set(loc);
            // "62.7 GB" / "62,7 ГБ" as the page shows it.
            let total = crate::telemetry::loc_units(format!("{tot_gb:.1} GB"));
            let uk = loc == "uk";
            let mut saw_fallback = false;
            for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
                let s = |v: i32| ((v as f32) * scale).round() as i32;
                let px = scale * PT_TO_PX;
                let title_w = text.measure_width(nfua_common_rs::i18n::tr("Memory"), 18.0, px, FontRole::UiRegular);
                let total_w = text.measure_width(&total, 10.5, px, FontRole::UiRegular);
                // Standard size first, then a window too narrow for the inline buttons.
                for (wl, standard) in [(WIN_W_LOGICAL, true), (640, false)] {
                    let w = (wl as f32 * scale).round() as u32;
                    let h = (WIN_H_LOGICAL as f32 * scale).round() as u32;
                    let mut surf = ShmSurface::new_offscreen(w, h);
                    // Where every other page's graph starts: right under the header and its caption.
                    let mut cpu_ui = UiState { tab: MainTab::Performance, perf_sel: PerfItem::Cpu, ..UiState::default() };
                    let cpu_hits = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut cpu_ui, &pal, scale);
                    let cpu_top = cpu_hits
                        .iter()
                        .filter(|r| matches!(r.target, HitTarget::PerfGraphArea))
                        .map(|r| r.y)
                        .min()
                        .expect("CPU graph");
                    let head_y = cpu_top - s(16) - s(34);
                    for st in &states {
                        let mut ui = UiState {
                            tab: MainTab::Performance,
                            perf_sel: PerfItem::Memory,
                            free_ram: st.clone(),
                            ..UiState::default()
                        };
                        let hits = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, scale);
                        let tag = format!("{loc} {scale} {wl} {st:?}");
                        let graph = hits.iter().find(|r| matches!(r.target, HitTarget::PerfGraphArea)).unwrap();
                        let trim = hits.iter().find(|r| matches!(r.target, HitTarget::MemTrimApps)).expect("Trim Idle Apps button");
                        let need = text.measure_width(crate::memtools::tr_in(crate::memtools::Str::TrimApps, uk), 9.0, px, FontRole::UiRegular);
                        assert!(trim.w >= need + s(16), "trim label does not fit ({tag})");
                        assert!(trim.x + trim.w <= w as i32, "trim button off the window ({tag})");
                        // "Free RAM" sits just left of "Trim Idle Apps..." (it cannot be clicked while it runs).
                        let btn = hits.iter().find(|r| matches!(r.target, HitTarget::MemFreeRam));
                        if st.running() {
                            assert!(btn.is_none(), "a running request cannot be clicked again ({tag})");
                        } else {
                            let btn = btn.unwrap_or_else(|| panic!("no Free RAM button ({tag})"));
                            let label = ui.free_ram.button_label(uk);
                            let need = text.measure_width(label, 9.0, px, FontRole::UiRegular);
                            assert!(btn.w >= need + s(16), "label does not fit ({tag})");
                            assert!(btn.x >= 0 && btn.x + btn.w + s(8) == trim.x, "button placement ({tag})");
                            assert_eq!((trim.y, trim.h), (btn.y, btn.h), "one row ({tag})");
                        }
                        let inline = trim.y + trim.h <= cpu_top - s(16) && trim.y >= head_y;
                        if standard {
                            assert!(inline, "buttons not in the header at the standard size ({tag})");
                        }
                        if inline {
                            // Between the title and the total, centred on the header row, and the
                            // graph reclaims the whole action row: same top as the CPU graph.
                            if let Some(b) = btn {
                                assert_eq!(b.x, graph.x + title_w + s(14), "{tag}");
                            }
                            assert!(trim.x + trim.w + s(12) <= graph.x + graph.w - total_w, "buttons run into the total ({tag})");
                            assert_eq!(trim.y, head_y + (s(34) - trim.h) / 2, "not centred on the header ({tag})");
                            assert_eq!(graph.y, cpu_top, "graph not at the standard top ({tag})");
                            // An English result is read in full at the standard size (a longer
                            // Ukrainian one may end in "..." before the total).
                            if let (Some((msg, false)), false, true) = (ui.free_ram.status(uk), uk, standard) {
                                let room = graph.x + graph.w - total_w - s(12) - (trim.x + trim.w + s(12));
                                let mw = text.measure_width(&msg, 9.0, px, FontRole::UiRegular);
                                assert!(mw <= room, "result line cut ({tag}): {msg} {mw} > {room}");
                            }
                        } else {
                            // Own row under the header, aligned with the page, above the graph.
                            saw_fallback = true;
                            if let Some(b) = btn {
                                assert!(
                                    graph.x + title_w + s(14) + (trim.x + trim.w - b.x) + s(12) > graph.x + graph.w - total_w,
                                    "fell back although the buttons fit inline ({tag})"
                                );
                            }
                            assert!(trim.y >= head_y + s(34), "row overlaps the header ({tag})");
                            assert!(trim.y + trim.h <= graph.y - s(16), "row overlaps the graph caption ({tag})");
                            if let Some(b) = btn {
                                assert_eq!(b.x, graph.x, "button aligned with the page ({tag})");
                            }
                            assert_eq!(graph.y, cpu_top + s(MEM_ACTIONS_H), "{tag}");
                        }
                        // The (red) error line is drawn on the buttons' row and stops at least
                        // 12 px before the total, never touching it.
                        if matches!(st, FreeRamState::Failed(_)) {
                            let limit = if inline { graph.x + graph.w - total_w - s(12) } else { graph.x + graph.w };
                            let mut red_right = None;
                            for yy in trim.y..trim.y + trim.h {
                                for xx in trim.x + trim.w..w as i32 {
                                    let p = &surf.pixels()[((yy * w as i32 + xx) * 4) as usize..][..3];
                                    if (p[2], p[1], p[0]) == (0xd8, 0x3b, 0x3b) {
                                        red_right = Some(red_right.map_or(xx, |r: i32| r.max(xx)));
                                    }
                                }
                            }
                            // (A very narrow window may leave no room for it at all.)
                            assert!(red_right.is_some() || !standard, "no error line ({tag})");
                            if let Some(r) = red_right {
                                assert!(r < limit, "error line runs into the total ({tag}): {r} >= {limit}");
                            }
                        }
                    }
                }
            }
            assert!(saw_fallback, "the narrow window never dropped the buttons to their own row ({loc})");
        }
    }

    /// The "Trim Idle Apps" dialog fits five long-named apps at 100-200 % in English and Ukrainian:
    /// every Close button and "Done" lie inside the window, a closing row has no button, and the
    /// hover note stays above "Done".
    #[test]
    fn trim_rows_leave_when_their_app_ends_and_closing_times_out() {
        use crate::dialogs::{refresh_trim_rows, TrimRow, TRIM_CLOSING_TIMEOUT};
        let t0 = std::time::Instant::now();
        let mut rows: Vec<TrimRow> = (0..3).map(|i| TrimRow::new(i, format!("App {i}"), 100_000)).collect();
        rows[1].closing = true;
        rows[1].closing_at = Some(t0);
        // Nothing ended, nothing timed out.
        assert!(!refresh_trim_rows(&mut rows, t0, |_| true));
        // App 1 closed: its row leaves, the other ids stay with their apps.
        assert!(refresh_trim_rows(&mut rows, t0, |id| id != 1));
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), [0, 2]);
        // App 2 asked to close but still running after the timeout: the button comes back.
        rows[1].closing = true;
        rows[1].closing_at = Some(t0);
        assert!(!refresh_trim_rows(&mut rows, t0 + TRIM_CLOSING_TIMEOUT / 2, |_| true));
        assert!(rows[1].closing);
        assert!(refresh_trim_rows(&mut rows, t0 + TRIM_CLOSING_TIMEOUT, |_| true));
        assert!(!rows[1].closing && rows[1].closing_at.is_none());
    }

    #[test]
    fn trim_rows_show_the_app_name_not_the_process() {
        let tel = Telemetry::new();
        let root = std::env::temp_dir().join(format!("nfua-tm-trim-name-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("4242")).unwrap();
        fs::write(root.join("4242/cmdline"), b"nfua-paint\0/home/u/a.png\0").unwrap();
        let c = trim::Candidate { root_pid: 4242, name: "nfua-paint".into(), pids: vec![4242], starts: vec![7], mem_kb: 1 };
        let _lg = LocaleTestGuard::set("en");
        assert_eq!(trim_app_name(&tel, &root, &c), "Paint");
        // The start time is checked too: the same PID with another start is a different process.
        fs::write(root.join("4242/stat"), "4242 (nfua-paint) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 7 20").unwrap();
        assert!(trim_app_alive(&root, &c));
        fs::write(root.join("4242/stat"), "4242 (nfua-paint) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 99 20").unwrap();
        assert!(!trim_app_alive(&root, &c));
        fs::remove_dir_all(root.join("4242")).unwrap();
        assert!(!trim_app_alive(&root, &c), "ended");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_trim_dialog_fits_every_scale_and_language() {
        use crate::dialogs::{render_trim_frame, trim_dialog_size, TrimHit, TrimRow};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let pal = TmPalette::for_mode(false);
        let mut rows: Vec<TrimRow> = (0..5)
            .map(|i| {
                TrimRow::new(
                    i as usize,
                    format!("a-very-long-application-process-name-number-{i}-that-must-ellipsize"),
                    3_400_000 - i * 600_000,
                )
            })
            .collect();
        rows[2].closing = true;
        rows[3].skipped = true;
        for loc in ["en", "uk"] {
            let _lg = LocaleTestGuard::set(loc);
            for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
                for (n, list) in [(5usize, &rows[..]), (0, &rows[..0])] {
                    let (w, h) = trim_dialog_size(&mut text, n, scale);
                    let mut surf = ShmSurface::new_offscreen(w, h);
                    // Hover the first Close button to get the longest note.
                    let probe = render_trim_frame(&mut surf, &mut text, &pal, scale, w as i32, h as i32, list, (-1, -1));
                    let hover = probe
                        .iter()
                        .find(|r| r.tag == TrimHit::Close(0))
                        .map_or((-1, -1), |r| (r.x + 2, r.y + 2));
                    let hits = render_trim_frame(&mut surf, &mut text, &pal, scale, w as i32, h as i32, list, hover);
                    let closes: Vec<_> = hits.iter().filter(|r| matches!(r.tag, TrimHit::Close(_))).collect();
                    assert_eq!(closes.len(), if n == 0 { 0 } else { 3 }, "{loc} {scale} {n}");
                    assert!(!hits.iter().any(|r| r.tag == TrimHit::Close(2)), "closing row has no button");
                    assert!(!hits.iter().any(|r| r.tag == TrimHit::Close(3)), "skipped row has no button");
                    let done = hits.iter().find(|r| r.tag == TrimHit::Done).expect("Done");
                    // The heading and the hover notes fit the dialog width / their reserved lines.
                    let px = scale * crate::render::PT_TO_PX;
                    let pad = (16.0 * scale).round() as i32;
                    let heading = crate::memtools::tr(crate::memtools::Str::TrimHeading);
                    let hw = text.measure_width(heading, 10.5, px, nfua_common_rs::text::FontRole::UiBold);
                    assert!(hw <= w as i32 - pad * 2, "heading cut ({loc} {scale}): {hw}");
                    for key in [crate::memtools::Str::CloseBody, crate::memtools::Str::SkippedBody, crate::memtools::Str::TrimEmpty] {
                        let note = crate::memtools::tr(key).replace("{name}", &rows[0].name);
                        let words_fit = note.split_whitespace().all(|wd| {
                            text.measure_width(wd, 9.0, px, nfua_common_rs::text::FontRole::UiRegular) <= w as i32 - pad * 2
                        });
                        let lines = crate::dialogs::wrap_lines_for_test(&mut text, &note, w as i32 - pad * 2, 9.0, px);
                        assert!(words_fit && lines <= crate::dialogs::TRIM_NOTE_LINES, "note needs {lines} lines ({loc} {scale}): {note}");
                    }
                    for r in &hits {
                        assert!(r.x >= 0 && r.y >= 0 && r.x + r.w <= w as i32 && r.y + r.h <= h as i32, "{loc} {scale}");
                    }
                    for c in &closes {
                        assert!(c.y + c.h <= done.y, "rows above Done ({loc} {scale})");
                    }
                }
            }
        }
    }

    /// Names the telemetry builds in English read in Ukrainian; a user-given drive name stays.
    #[test]
    fn test_uk_disk_service_and_dialog_texts() {
        use crate::memtools::{tr_with, Str};
        let lg = LocaleTestGuard::set("uk");
        assert_eq!(crate::render::disk_title("Disk 1 (Torrent)"), "Диск 1 (Torrent)");
        assert_eq!(crate::render::disk_title("Disk Archive"), "Disk Archive");
        assert_eq!(tr_with(Str::ServiceHost, &[("name", "cups.service")]), "Вузол служби: cups.service");
        assert_eq!(
            tr_with(Str::ServiceFailed, &[("verb", tr_with(Str::VerbRestart, &[]).as_str()), ("name", "cups")]),
            "Не вдалося перезапустити cups"
        );
        drop(lg);
        let _lg = LocaleTestGuard::set("en");
        assert_eq!(crate::render::disk_title("Disk 1 (Torrent)"), "Disk 1 (Torrent)");
        assert_eq!(tr_with(Str::EndTreeHeading, &[("name", "game")]), "End process tree for \"game\"?");
    }

    /// Hovering "Free RAM" shows the honest explanation right away, on top of the graph.
    #[test]
    fn test_memory_page_free_ram_hint_box_on_hover() {
        use crate::render::render_frame_with;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let _lg = LocaleTestGuard::set("en");
        let mut icons = IconLoader::new();
        let tel = Telemetry::new();
        let cfg = TaskMgrConfig::default();
        let pal = TmPalette::for_mode(false);
        let scale = 2.0;
        let mut surf = ShmSurface::new_offscreen(2120, 1400);
        let mut ui = UiState { tab: MainTab::Performance, perf_sel: PerfItem::Memory, ..UiState::default() };
        let hits = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, scale);
        let btn = hits.iter().find(|r| matches!(r.target, HitTarget::MemFreeRam)).unwrap().clone();
        let probe = (btn.x + 4, btn.y + btn.h + 20);
        let before = surf.pixels()[((probe.1 * 2120 + probe.0) * 4) as usize..][..3].to_vec();
        ui.hover_xy = (btn.x + btn.w / 2, btn.y + btn.h / 2);
        render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, scale);
        let px = &surf.pixels()[((probe.1 * 2120 + probe.0) * 4) as usize..][..3];
        // The box's panel colour now covers the graph below the button.
        assert_eq!((px[2], px[1], px[0]), pal.panel, "no hint box under the button");
        assert_ne!(before.as_slice(), px);
    }

    #[test]
    fn test_taskmgr_shot_validation_enforces_png_nofollow_and_excl() {
        use std::os::unix::fs::symlink;
        let dir = env::temp_dir().join(format!("nfua-tm-shot-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(validate_shot_dest(&dir.join("bad.txt")).is_err());
        let ok = dir.join("ok.png");
        assert!(validate_shot_dest(&ok).is_ok());
        assert!(create_exclusive_shot_file(&ok).is_ok());
        // Already exists -> refused (O_EXCL)
        assert!(validate_shot_dest(&ok).is_err());
        assert!(create_exclusive_shot_file(&ok).is_err());
        // Symlink -> refused (O_NOFOLLOW)
        let sym = dir.join("sym.png");
        symlink(&ok, &sym).unwrap();
        assert!(validate_shot_dest(&sym).is_err());
        assert!(create_exclusive_shot_file(&sym).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn units_and_span_read_in_ukrainian() {
        use crate::telemetry::{fmt_bytes, fmt_net_col, fmt_rate_bytes, units_uk};
        assert_eq!(units_uk("190.7 MB/s"), "190,7 МБ/с");
        assert_eq!(units_uk("19.0/62.7 GB (30%)"), "19,0/62,7 ГБ (30%)");
        assert_eq!(units_uk("27% 3.91 GHz (76 °C)"), "27% 3,91 ГГц (76 °C)");
        assert_eq!(units_uk("1.0 Mbps"), "1,0 Мбіт/с");
        assert_eq!(units_uk("0 B"), "0 Б");
        assert_eq!(units_uk("NVMe SSD"), "NVMe SSD", "only whole unit words");
        assert_eq!(crate::render::span_pill_label(60, true), "Проміжок: 60 с");
        assert_eq!(crate::render::span_pill_label(300, true), "Проміжок: 5 хв");
        assert_eq!(crate::render::span_pill_label(60, false), "Span: 60s");
        {
            let _lg = LocaleTestGuard::set("uk");
            assert_eq!(fmt_bytes(1_610_612_736.0, 1), "1,5 ГБ");
            assert_eq!(fmt_rate_bytes(190.7 * 1024.0 * 1024.0), "190,7 МБ/с");
            assert_eq!(fmt_net_col(1024.0 * 1024.0, 5), "1,00 МБ/с");
        }
        let _lg = LocaleTestGuard::set("en");
        assert_eq!(fmt_bytes(1_610_612_736.0, 1), "1.5 GB");
    }

    #[test]
    fn test_proc_net_col_dash_when_zero_and_respects_unit_when_active() {
        let _lg = LocaleTestGuard::set("en");
        use crate::telemetry::fmt_net_col;
        for unit in 0..=5 {
            assert_eq!(fmt_net_col(0.0, unit), "—", "unit {unit} must show em-dash when 0");
            assert_eq!(fmt_net_col(-1.0, unit), "—");
        }
        // When populated, respects cfg.net_unit cleanly
        assert_eq!(fmt_net_col(125_000.0, 0), "1.0 Mbps");
        assert_eq!(fmt_net_col(1024.0 * 1024.0, 5), "1.00 MB/s");
    }

    #[test]
    fn test_perf_span_label_wall_clock_and_pause_preserves_window() {
        use crate::render::fmt_span_label;
        // X-axis label comes from cfg.span (wall-clock seconds), never sample count
        assert_eq!(fmt_span_label(60), "60 seconds");
        assert_eq!(fmt_span_label(120), "2 minutes");
        assert_eq!(fmt_span_label(300), "5 minutes");
        assert_eq!(fmt_span_label(1800), "30 minutes");

        // Pause must preserve previous active speed window instead of collapsing to 2 points
        let mut cfg = TaskMgrConfig { span: 60, ..TaskMgrConfig::default() };
        cfg.set_speed(4); // Ultra High 0.1s => 600 samples
        assert_eq!(cfg.chart_span_samples(), 600);
        cfg.set_speed(3); // Paused
        assert_eq!(cfg.interval_ms(), 60_000);
        assert_eq!(cfg.chart_interval_ms(), 100);
        assert_eq!(cfg.chart_span_samples(), 600, "Pause must freeze 600-sample window");

        // Default speed (1 = 1s) paused keeps 60 samples
        let mut cfg2 = TaskMgrConfig { span: 60, ..TaskMgrConfig::default() };
        cfg2.set_speed(3);
        assert_eq!(cfg2.chart_span_samples(), 60);
    }

    #[test]
    fn test_memory_available_cached_shmem_and_commit_limit_consistency() {
        use crate::telemetry::effective_commit_limit_kb;
        let mut tel = Telemetry::new();
        tel.mem_total_kb = 64 * 1024 * 1024;
        tel.mem_free_kb = 10 * 1024 * 1024;
        tel.mem_buffers_kb = 2 * 1024 * 1024;
        tel.mem_cached_raw_kb = 20 * 1024 * 1024;
        tel.mem_sreclaim_kb = 4 * 1024 * 1024;
        tel.mem_shmem_kb = 6 * 1024 * 1024;
        tel.mem_dirty_kb = 512 * 1024;
        tel.mem_writeback_kb = 0;

        let (in_use, modified, standby, free) = tel.mem_composition_kb();
        let avail = standby + free;
        assert_eq!(
            in_use + modified + avail,
            tel.mem_total_kb,
            "In use + Modified + Available must equal MemTotal exactly"
        );
        // Cached excludes Shmem (2 + 20 + 4 - 6 = 20 GB)
        let cached_no_shmem = tel
            .mem_buffers_kb
            .saturating_add(tel.mem_cached_raw_kb)
            .saturating_add(tel.mem_sreclaim_kb)
            .saturating_sub(tel.mem_shmem_kb);
        assert_eq!(cached_no_shmem, 20 * 1024 * 1024);

        // Commit limit: RAM+Swap for overcommit_memory 0 or 1; kernel CommitLimit for strict mode 2
        let ram = 64 * 1024 * 1024;
        let swap = 8 * 1024 * 1024;
        let kern_lim = 40 * 1024 * 1024; // 50% RAM + Swap
        assert_eq!(effective_commit_limit_kb(ram, swap, kern_lim, 0), ram + swap);
        assert_eq!(effective_commit_limit_kb(ram, swap, kern_lim, 1), ram + swap);
        assert_eq!(effective_commit_limit_kb(ram, swap, kern_lim, 2), kern_lim);
    }

    #[test]
    fn test_network_pct_unknown_speed_wifi_and_vpn_skip_and_dead_nic_ordering() {
        use crate::telemetry::{discover_nets_at, parse_iw_link_mbps};

        assert_eq!(
            parse_iw_link_mbps("Connected to aa:bb:cc\n\ttx bitrate: 866.7 MBit/s VHT-MCS 9\n"),
            Some(867)
        );
        assert_eq!(parse_iw_link_mbps("Not connected.\n"), None);

        // Dead `enp3s0` before live `enp42s0` alphabetically must NOT steal "Ethernet"
        let root = mk_tmp_dir("net-order");
        fs::create_dir_all(root.join("sys/class/net/enp3s0")).unwrap();
        fs::write(root.join("sys/class/net/enp3s0/operstate"), "down\n").unwrap();
        fs::write(root.join("sys/class/net/enp3s0/speed"), "-1\n").unwrap();
        fs::create_dir_all(root.join("sys/class/net/enp42s0")).unwrap();
        fs::write(root.join("sys/class/net/enp42s0/operstate"), "up\n").unwrap();
        fs::write(root.join("sys/class/net/enp42s0/speed"), "2500\n").unwrap();

        let nets = discover_nets_at(&root);
        assert_eq!(nets.len(), 1);
        assert_eq!(nets[0].iface, "enp42s0");
        assert_eq!(nets[0].label, "Ethernet");
        assert_eq!(nets[0].link_mbps, 2500);
        let _ = fs::remove_dir_all(&root);

        // Unknown-speed NIC (link_mbps == 0) must fall back to 1000 Mbps, NEVER 1 Mbps (100% lie!)
        let root2 = mk_tmp_dir("net-wifi-vpn");
        fs::create_dir_all(root2.join("sys/class/net/wlan0/wireless")).unwrap();
        fs::write(root2.join("sys/class/net/wlan0/operstate"), "up\n").unwrap();
        fs::write(root2.join("sys/class/net/wlan0/speed"), "-1\n").unwrap();
        fs::create_dir_all(root2.join("sys/class/net/wg0")).unwrap();
        fs::write(root2.join("sys/class/net/wg0/operstate"), "unknown\n").unwrap();

        let mut tel = Telemetry::new();
        tel.nets = discover_nets_at(&root2);
        let _ = fs::remove_dir_all(&root2);
        assert_eq!(tel.nets.len(), 2);
        for n in &mut tel.nets {
            if n.iface == "wlan0" {
                n.rx_bps = 1_250_000.0; // 10 Mbps => 1% of 1000 Mbps fallback (NOT 100%!)
            } else if n.iface == "wg0" {
                n.rx_bps = 50_000_000.0; // virtual tunnel with unknown speed skipped when real NIC exists
            }
        }
        assert_eq!(tel.total_net_pct(), 1);
    }

    #[test]
    fn test_parse_loginctl_sessions_json_short_format() {
        use crate::telemetry::parse_loginctl_sessions_json;
        let sample = br#"[
            {"session":"c1","uid":120,"user":"lightdm","seat":"seat0","tty":null,"state":"active","idle":false,"class":"greeter"},
            {"session":"2","uid":1000,"user":"alice","seat":"seat0","tty":"tty2","state":"active","idle":false,"class":"user"},
            {"session":"5","uid":1001,"user":"bob","seat":null,"tty":"pts/0","state":"active","idle":true,"class":"user"}
        ]"#;
        let users = parse_loginctl_sessions_json(sample);
        assert_eq!(
            users,
            vec![
                (1000, "alice".to_string(), "Active".to_string()),
                (1001, "bob".to_string(), "Idle".to_string()),
            ]
        );
    }

    /// Worst-case GPU details table (`Not used by the Linux driver` is the longest value,
    /// `2610 / 10501 MHz` is the widest clock tile).
    fn gpu_details_fixture() -> (Vec<(&'static str, String)>, [&'static str; 6], [String; 6]) {
        let pairs = vec![
            (i18n::tr("Driver version:"), "620.73.04".to_string()),
            (i18n::tr("Shared GPU memory:"), i18n::tr("Not used by the Linux driver").to_string()),
            (i18n::tr("PCIe link:"), "Gen 4 x16".to_string()),
            (i18n::tr("Power limit:"), "240 W".to_string()),
        ];
        let labels = [
            i18n::tr("Utilization"),
            i18n::tr("GPU Temperature"),
            i18n::tr("Fan speed"),
            i18n::tr("Dedicated GPU memory"),
            i18n::tr("Power draw"),
            i18n::tr("Clock speeds"),
        ];
        let values = [
            "98%".to_string(),
            "58 °C".to_string(),
            "0%".to_string(),
            crate::telemetry::loc_units("1.7/12.0 GB".to_string()),
            "152 W".to_string(),
            crate::telemetry::loc_units("2610 / 10501 MHz".to_string()),
        ];
        (pairs, labels, values)
    }

    fn gpu_pair_line_count(text: &mut TextEngine, scale: f32, max_w: i32, val: &str) -> i32 {
        use crate::render::{GPU_PAIR_PT, PT_TO_PX};
        use nfua_common_rs::text::FontRole;
        let px = scale * PT_TO_PX;
        let mut lines = 0;
        let mut cur = String::new();
        for word in val.split_whitespace() {
            let cand = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
            if cur.is_empty() || text.measure_width(&cand, GPU_PAIR_PT, px, FontRole::UiRegular) <= max_w {
                cur = cand;
            } else {
                lines += 1;
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            lines += 1;
        }
        lines.max(1)
    }

    #[test]
    fn test_gpu_shared_memory_value_never_ellipsized_100_to_200_en_uk() {
        use crate::render::{gpu_stats_layout, GPU_PAIR_PT, PT_BIG, PT_TO_PX};
        use nfua_common_rs::text::FontRole;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        for loc in ["en", "uk"] {
            let _lg = LocaleTestGuard::set(loc);
            let (pairs, labels, values_owned) = gpu_details_fixture();
            let values: [&str; 6] = values_owned.each_ref().map(|s| s.as_str());
            for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
                let s = |v: i32| (v as f32 * scale).round() as i32;
                let px = scale * PT_TO_PX;
                let clk_w = text.measure_width(values[5], PT_BIG, px, FontRole::UiRegular);
                // Same pane geometry as `render_performance` with the default 250 px side list.
                for pw_log in (560..=1600).step_by(7) {
                    let rx = s(250) + s(22);
                    let rw = (s(pw_log) - rx - s(14)).max(s(160));
                    let l = gpu_stats_layout(&mut text, scale, rx, rw, labels, values, &pairs);
                    let ctx = format!("{loc} {scale} pw={pw_log} {l:?}");
                    // `2610 / 10501 MHz` always keeps >= 16 lpx breathing gap before col3.
                    assert!(l.col2 + clk_w + s(16) <= l.col3, "{ctx}: clock value collides with col3");
                    // Windows from the user's saved 751 px width up always show the table.
                    if pw_log >= 700 {
                        assert!(l.show_pairs, "{ctx}: details table hidden");
                    }
                    // From 751 px up it stays in column 3 and costs the graphs nothing.
                    if pw_log >= 751 {
                        assert!(!l.stacked, "{ctx}: table below the tiles");
                        assert_eq!(l.block_h, s(148), "{ctx}");
                    }
                    if !l.show_pairs {
                        continue;
                    }
                    let vx = l.pairs_x + l.val_dx;
                    let mut lines = 0;
                    for (i, (k, v)) in pairs.iter().enumerate() {
                        let kw = text.measure_width(k, GPU_PAIR_PT, px, FontRole::UiRegular);
                        let vw = text.measure_width(v, GPU_PAIR_PT, px, FontRole::UiRegular);
                        if l.split & (1 << i) != 0 {
                            assert!(l.pairs_x + kw <= rx + rw, "{ctx}: key {k:?} clipped");
                            for word in v.split_whitespace() {
                                let ww = text.measure_width(word, GPU_PAIR_PT, px, FontRole::UiRegular);
                                assert!(l.pairs_x + ww <= rx + rw, "{ctx}: word {word:?} clipped");
                            }
                            lines += 1 + gpu_pair_line_count(&mut text, scale, rx + rw - l.pairs_x, v);
                        } else if l.right_align_pairs {
                            assert!(l.pairs_x + kw + s(6) + vw <= rx + rw, "{ctx}: right-aligned row {k:?} overlaps/clips");
                            lines += 1;
                        } else {
                            assert!(l.pairs_x + kw <= vx - s(4), "{ctx}: key {k:?} overlaps value");
                            assert!(vx + vw <= rx + rw, "{ctx}: value {v:?} clipped ({} > {})", vx + vw, rx + rw);
                            lines += 1;
                        }
                    }
                    // Only the long shared-memory sentence splits once col3 clears `"Driver version:" + value`
                    // (at ~760 px in EN and ~775 px in UK; below that it gracefully splits inside col3
                    // without ever dropping below the tiles).
                    let single_split_min_pw = if loc == "en" { 760 } else { 775 };
                    if pw_log >= single_split_min_pw {
                        assert_eq!(l.split & !0b10, 0, "{ctx}");
                    }
                    if l.stacked {
                        assert_eq!(l.pairs_x, rx, "{ctx}");
                        assert!(l.pairs_dy >= s(120), "{ctx}: table overlaps the third tile row");
                        assert!(l.block_h >= l.pairs_dy + lines * l.pair_row + s(12), "{ctx}: no bottom clearance");
                    } else {
                        assert_eq!((l.pairs_x, l.pairs_dy), (l.col3, 0), "{ctx}");
                        assert!((lines - 1) * l.pair_row + s(14) <= l.block_h, "{ctx}: taller than block_h");
                    }
                }
                // Default 1060 px window keeps the classic side-by-side layout in English.
                if loc == "en" {
                    let rx = s(272);
                    let l = gpu_stats_layout(&mut text, scale, rx, s(1060) - rx - s(14), labels, values, &pairs);
                    assert!(l.show_pairs && !l.stacked && l.split == 0 && !l.right_align_pairs, "{scale}: {l:?}");
                }
            }
        }
    }

    #[test]
    fn test_gpu_stats_layout_matrix_widths_and_bottom_clearance() {
        use crate::nvml::{GpuSample, GPU_HAS_CLOCK_GFX, GPU_HAS_CLOCK_MEM, GPU_HAS_ENGINES, GPU_HAS_FAN, GPU_HAS_PCIE, GPU_HAS_POWER, GPU_HAS_POWER_LIMIT, GPU_HAS_TEMP, GPU_HAS_VRAM};
        use crate::render::{gpu_stats_layout, render_frame_with, PT_BIG, PT_TO_PX};
        use crate::telemetry::GpuState;
        use nfua_common_rs::text::FontRole;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let cfg = TaskMgrConfig { theme_mode: "dark".into(), ..TaskMgrConfig::default() };
        let mut tel = Telemetry::new();
        tel.gpus = vec![GpuState::new(GpuSample {
            available: true,
            is_nvml: true,
            name: "NVIDIA GeForce RTX 4070 Ti".into(),
            driver: "620.73.04".into(),
            has: GPU_HAS_VRAM
                | GPU_HAS_PCIE
                | GPU_HAS_POWER_LIMIT
                | GPU_HAS_ENGINES
                | GPU_HAS_TEMP
                | GPU_HAS_POWER
                | GPU_HAS_FAN
                | GPU_HAS_CLOCK_GFX
                | GPU_HAS_CLOCK_MEM,
            util_3d: 98.0,
            temp_c: 58,
            power_w: 152.0,
            power_limit_w: 240.0,
            fan_pct: 0,
            clock_gfx_mhz: 2610,
            clock_mem_mhz: 10501,
            vram_used_kb: 1_782_579,
            vram_total_kb: 12 << 20,
            pcie_gen: 4,
            pcie_width: 16,
            ..Default::default()
        })];
        let pal = TmPalette::for_mode(false);

        for loc in ["en", "uk"] {
            let _lg = LocaleTestGuard::set(loc);
            let (pairs, labels, values_owned) = gpu_details_fixture();
            let values: [&str; 6] = values_owned.each_ref().map(|s| s.as_str());
            for scale in [1.0f32, 1.5, 2.0] {
                let s = |v: i32| (v as f32 * scale).round() as i32;
                let px = scale * PT_TO_PX;
                let clk_w = text.measure_width(values[5], PT_BIG, px, FontRole::UiRegular);
                let rx = s(250) + s(22);

                for pw_log in [680, 760, 785, 800, 900, 1200] {
                    let rw = s(pw_log) - rx - s(14);
                    let l = gpu_stats_layout(&mut text, scale, rx, rw, labels, values, &pairs);
                    let ctx = format!("{loc} {scale} pw={pw_log} {l:?}");
                    assert!(l.col2 + clk_w + s(16) <= l.col3, "{ctx}: 2610 / 10501 MHz collides with col3");
                    if pw_log >= 760 {
                        assert!(!l.stacked, "{ctx}: must not stack at normal width");
                        assert_eq!(l.block_h, s(148), "{ctx}");
                    } else {
                        // At 680 lpx with default 250 lpx sidebar, col3 has < 130 lpx so stacking is expected.
                        assert!(rx + rw - l.col3 < s(130), "{ctx}");
                        assert!(l.stacked, "{ctx}: expected stacked below 130 lpx col3");
                    }
                    let rows: i32 = pairs
                        .iter()
                        .enumerate()
                        .map(|(i, (_, v))| {
                            if l.split & (1 << i) != 0 {
                                1 + gpu_pair_line_count(&mut text, scale, rx + rw - l.pairs_x, v)
                            } else {
                                1
                            }
                        })
                        .sum();
                    let used_h = l.pairs_dy + (rows - 1).max(0) * l.pair_row + s(14);
                    assert!(l.block_h - used_h >= s(12), "{ctx}: insufficient bottom clearance");
                }

                // Full frame render at 680x785 and 785x785: verify graphs stay readable and footer divider stays clear.
                for (pw_log, ph_log) in [(680, 785), (785, 785)] {
                    let (w, h) = (s(pw_log), s(ph_log));
                    let mut ui = UiState { tab: MainTab::Performance, perf_sel: PerfItem::Gpu(0), ..UiState::default() };
                    let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                    let hits = render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, scale);
                    let graphs: Vec<_> = hits.iter().filter(|r| matches!(r.target, HitTarget::GpuSlotGraph(_))).collect();
                    assert_eq!(graphs.len(), 6, "{loc} {scale} {pw_log}");
                    for g in &graphs {
                        assert!(g.h >= s(28), "{loc} {scale} {pw_log}: graph squished ({})", g.h);
                    }
                    let bottom_graph_y = graphs.iter().map(|g| g.y + g.h).max().unwrap_or(0);
                    let footer_y = h - s(38);
                    let l = gpu_stats_layout(&mut text, scale, rx, w - rx - s(14), labels, values, &pairs);
                    let rows: i32 = pairs
                        .iter()
                        .enumerate()
                        .map(|(i, (_, v))| {
                            if l.split & (1 << i) != 0 {
                                1 + gpu_pair_line_count(&mut text, scale, w - s(14) - l.pairs_x, v)
                            } else {
                                1
                            }
                        })
                        .sum();
                    let last_pair_bottom = bottom_graph_y + s(4 + 18) + l.pairs_dy + (rows - 1).max(0) * l.pair_row + s(14);
                    assert!(footer_y - last_pair_bottom >= s(12), "{loc} {scale} {pw_log}: bottom clearance < 12 lpx ({} vs {})", last_pair_bottom, footer_y);
                }
            }
        }
    }

    #[test]
    fn test_gpu_page_renders_details_without_ellipsis_at_saved_narrow_width() {
        use crate::nvml::{GpuSample, GPU_HAS_CLOCK_GFX, GPU_HAS_CLOCK_MEM, GPU_HAS_PCIE, GPU_HAS_POWER_LIMIT, GPU_HAS_VRAM};
        use crate::render::{gpu_stats_layout, render_frame_with};
        use crate::telemetry::GpuState;
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let cfg = TaskMgrConfig { theme_mode: "dark".into(), ..TaskMgrConfig::default() };
        let mut tel = Telemetry::new();
        tel.gpus = vec![GpuState::new(GpuSample {
            available: true,
            is_nvml: true,
            name: "Test GPU".into(),
            driver: "620.73.04".into(),
            has: GPU_HAS_VRAM | GPU_HAS_PCIE | GPU_HAS_POWER_LIMIT | GPU_HAS_CLOCK_GFX | GPU_HAS_CLOCK_MEM,
            clock_gfx_mhz: 2610,
            clock_mem_mhz: 10501,
            vram_used_kb: 1 << 20,
            vram_total_kb: 12 << 20,
            pcie_gen: 4,
            pcie_width: 16,
            power_limit_w: 240.0,
            ..Default::default()
        })];
        let pal = TmPalette::for_mode(false);
        for loc in ["en", "uk"] {
            let _lg = LocaleTestGuard::set(loc);
            let (pairs, labels, values_owned) = gpu_details_fixture();
            let values: [&str; 6] = values_owned.each_ref().map(|s| s.as_str());
            for scale in [1.0f32, 1.5, 2.0] {
                let s = |v: i32| (v as f32 * scale).round() as i32;
                let (w, h) = (s(751), s(648));
                let mut ui = UiState { tab: MainTab::Performance, perf_sel: PerfItem::Gpu(0), ..UiState::default() };
                let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                render_frame_with(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, scale);
                // The frame used the default side list, so this is the layout it drew.
                assert_eq!(ui.last_perf_side_w_px, s(250), "{loc} {scale}");
                let rx = s(250) + s(22);
                let l = gpu_stats_layout(&mut text, scale, rx, w - rx - s(14), labels, values, &pairs);
                assert!(l.show_pairs && !l.stacked, "{loc} {scale}: {l:?}");
            }
        }
    }

    #[test]
    fn test_tray_tooltip_omits_gpu_when_hidden_and_uses_max_awake_gpu_when_active() {
        let _lg = LocaleTestGuard::set("en");
        use crate::nvml::GpuSample;
        use crate::telemetry::GpuState;

        let mut tel = Telemetry::new();
        tel.cpu_pct = 12.0;
        tel.mem_total_kb = 1000;
        tel.mem_used_kb = 400;
        tel.gpus = vec![
            GpuState::new(GpuSample {
                available: true,
                util_3d: 5.0,
                ..Default::default()
            }),
            GpuState::new(GpuSample {
                available: true,
                util_3d: 10.0,
                util_enc: 68.0,
                ..Default::default()
            }),
            GpuState::new(GpuSample {
                available: true,
                asleep: true,
                util_3d: 99.0, // asleep GPU must be ignored!
                ..Default::default()
            }),
        ];

        assert_eq!(tel.total_gpu_pct(), 68, "total_gpu_pct must take max across all awake GPUs");

        // Hidden (gpu_active == false): must NOT display bogus GPU 0%
        tel.set_gpu_active(false);
        let tip_hidden = tray_tooltip(&tel);
        assert!(!tip_hidden.contains("GPU"), "hidden tray tooltip must omit GPU: {tip_hidden}");

        // Visible (gpu_active == true): displays real max awake GPU util (68%)
        tel.set_gpu_active(true);
        let tip_active = tray_tooltip(&tel);
        assert!(tip_active.contains("GPU 68%"), "active tray tooltip must show GPU 68%: {tip_active}");
    }

    #[test]
    fn test_processes_status_sort_details_status_and_users_sort() {
        use crate::render::{build_details_rows, cmp_group_metric, group_status_label, sort_users};
        use crate::telemetry::{ProcEntry, UserRow};

        let mk_proc = |pid: u32, name: &str, status: &str, rss_anon: u64, kthread: bool| ProcEntry {
            pid,
            ppid: 1,
            name: name.into(),
            group_key: name.into(),
            icon_key: String::new(),
            cgroup_unit: String::new(),
            cmdline: name.into(),
            exe_path: String::new(),
            uid: 1000,
            user: "alice".into(),
            status: status.into(),
            is_app: false,
            is_kthread: kthread,
            cpu_pct: 0.0,
            mem_kb: rss_anon + 4096,
            rss_anon_kb: rss_anon,
            rss_shmem_kb: 4096,
            rss_kb: rss_anon + 4096,
            vsize_kb: 0,
            disk_bps: 0.0,
            net_bps: 0.0,
            gpu_pct: 0.0,
            gpu_engine: String::new(),
            power_score: 0.0,
            power_trend_score: 0.0,
            threads: 1,
            nice: 0,
            start_ticks: 0,
            cpu_ticks: 0,
            priority: "Normal".into(),
        };

        let mut g_run = mk_group("Alpha", "app:alpha", 1.0, 1024);
        g_run.children.push(mk_proc(10, "alpha", "Running", 1000, false));
        let mut g_sus = mk_group("Beta", "app:beta", 1.0, 1024);
        g_sus.children.push(mk_proc(11, "beta", "Suspended", 1000, false));
        assert_eq!(group_status_label(&g_run), "");
        assert_eq!(group_status_label(&g_sus), "Suspended");
        assert_eq!(
            cmp_group_metric(&g_run, &g_sus, SortCol::Status),
            std::cmp::Ordering::Less
        );

        // Details: exact rss_anon_kb sort (quantum 1, no 102.4 KB inversion) + Status sort + show_kernel_threads toggle
        let mut tel = Telemetry::new();
        tel.procs = vec![
            mk_proc(2, "kthreadd", "Running", 0, true),
            mk_proc(100, "a", "Running", 500, false),
            mk_proc(101, "b", "Suspended", 520, false),
            mk_proc(102, "c", "Zombie", 510, false),
        ];

        let mut ui = UiState {
            show_kernel_threads: false,
            sort_col: SortCol::Memory,
            sort_asc: false,
            ..UiState::default()
        };
        let rows = build_details_rows(&tel, &ui);
        let pids: Vec<u32> = rows.iter().map(|p| p.pid).collect();
        assert_eq!(pids, vec![101, 102, 100], "Details Memory must sort exact rss_anon_kb descending and hide kthreads");

        ui.show_kernel_threads = true;
        let rows_with_kt = build_details_rows(&tel, &ui);
        assert_eq!(rows_with_kt.len(), 4, "Show kernel threads ON must include kthreadd");
        assert!(rows_with_kt.iter().any(|p| p.pid == 2));

        ui.show_kernel_threads = false;
        ui.sort_col = SortCol::Status;
        ui.sort_asc = true;
        let rows_st = build_details_rows(&tel, &ui);
        let statuses: Vec<&str> = rows_st.iter().map(|p| p.status.as_str()).collect();
        assert_eq!(statuses, vec!["Running", "Suspended", "Zombie"]);

        // Users tab sorting by CPU descending
        let u1 = UserRow {
            uid: 1000,
            user: "alice".into(),
            status: "Active".into(),
            proc_count: 10,
            cpu_pct: 5.0,
            mem_kb: 1000,
            disk_bps: 0.0,
            net_bps: 0.0,
            gpu_pct: 0.0,
            groups: Vec::new(),
        };
        let u2 = UserRow {
            uid: 1001,
            user: "bob".into(),
            status: "Idle".into(),
            proc_count: 20,
            cpu_pct: 45.0,
            mem_kb: 2000,
            disk_bps: 0.0,
            net_bps: 0.0,
            gpu_pct: 0.0,
            groups: Vec::new(),
        };
        let users = [u1, u2];
        let sorted = sort_users(&users, SortCol::Cpu, false);
        assert_eq!(sorted[0].user, "bob");
        assert_eq!(sorted[1].user, "alice");
    }

    #[test]
    fn test_go_to_service_unit_resolution() {
        assert_eq!(resolve_service_unit(""), None);
        assert_eq!(resolve_service_unit("   "), None);
        assert_eq!(resolve_service_unit("NetworkManager"), Some("NetworkManager".into()));
        assert_eq!(resolve_service_unit("ssh.service"), Some("ssh".into()));
    }

    #[test]
    fn test_services_classification_and_startup_desktop_parsing() {
        use crate::telemetry::{
            classify_service_startup_type, classify_service_status, parse_autostart_desktop,
        };

        assert_eq!(classify_service_startup_type("enabled"), "Automatic");
        assert_eq!(classify_service_startup_type("static"), "Manual");
        assert_eq!(classify_service_startup_type("indirect"), "Manual");
        assert_eq!(classify_service_startup_type("enabled-runtime"), "Manual");
        assert_eq!(classify_service_startup_type("disabled"), "Disabled");
        assert_eq!(classify_service_startup_type("masked"), "Disabled");

        assert_eq!(classify_service_status("active", "running"), "Running");
        assert_eq!(classify_service_status("active", "exited"), "Finished");
        assert_eq!(classify_service_status("failed", "failed"), "Failed");
        assert_eq!(classify_service_status("activating", "start-pre"), "Starting");
        assert_eq!(classify_service_status("deactivating", "stop-sigterm"), "Stopping");
        assert_eq!(classify_service_status("inactive", "dead"), "Stopped");

        // Startup desktop parser: must ignore [Desktop Action ...] sections and respect OnlyShowIn/NotShowIn
        let desktop_xfce = "\
[Desktop Entry]
Type=Application
Name=My Tool
Exec=/usr/bin/mytool
OnlyShowIn=XFCE;NFUA;
[Desktop Action Extra]
Name=Wrong Action Name
Hidden=true
";
        let xfce = vec!["xfce".to_string()];
        let gnome = vec!["gnome".to_string()];
        let parsed = parse_autostart_desktop(desktop_xfce, true, &xfce).expect("visible on XFCE");
        assert_eq!(parsed.0, "My Tool");
        assert!(parsed.4, "Hidden=true in [Desktop Action] must NOT disable entry");
        assert!(
            parse_autostart_desktop(desktop_xfce, true, &gnome).is_none(),
            "OnlyShowIn=XFCE must hide on GNOME"
        );

        let desktop_not = "\
[Desktop Entry]
Name=KDE Only Helper
Exec=/usr/bin/kde-helper
NotShowIn=XFCE;
";
        assert!(parse_autostart_desktop(desktop_not, false, &xfce).is_none());
        assert!(parse_autostart_desktop(desktop_not, false, &gnome).is_some());
    }

    #[test]
    fn test_disk_partition_exact_match_and_lvm_luks_slaves_system_disk() {
        use crate::telemetry::{discover_disks_at, is_partition_of};

        // Prefix collision guards
        assert!(is_partition_of("nvme0n1", "nvme0n1"));
        assert!(is_partition_of("nvme0n1p1", "nvme0n1"));
        assert!(!is_partition_of("nvme0n10", "nvme0n1"));
        assert!(!is_partition_of("nvme0n10p1", "nvme0n1"));
        assert!(is_partition_of("sda1", "sda"));
        assert!(!is_partition_of("sdaa", "sda"));
        assert!(!is_partition_of("sdaa1", "sda"));

        // LVM/LUKS `/` mounted on `/dev/dm-0` -> slaves `dm-1` -> slaves `nvme0n1p2` -> marks `nvme0n1` as System disk!
        let root = mk_tmp_dir("disk-luks");
        fs::create_dir_all(root.join("proc")).unwrap();
        fs::write(root.join("proc/mounts"), "/dev/dm-0 / ext4 rw 0 0\n").unwrap();
        fs::create_dir_all(root.join("sys/block/dm-0/slaves")).unwrap();
        fs::create_dir_all(root.join("sys/block/dm-0/slaves/dm-1")).unwrap();
        fs::create_dir_all(root.join("sys/block/dm-1/slaves/nvme0n1p2")).unwrap();
        fs::create_dir_all(root.join("sys/block/nvme0n1/device")).unwrap();
        fs::write(root.join("sys/block/nvme0n1/size"), "1000000000\n").unwrap();
        fs::write(root.join("sys/block/nvme0n1/device/model"), "NVMe Root\n").unwrap();
        fs::create_dir_all(root.join("sys/block/nvme0n10/device")).unwrap();
        fs::write(root.join("sys/block/nvme0n10/size"), "1000000000\n").unwrap();
        fs::write(root.join("sys/block/nvme0n10/device/model"), "NVMe Data\n").unwrap();

        let disks = discover_disks_at(&root);
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0].dev, "nvme0n1");
        assert!(disks[0].is_system, "backing NVMe of dm-0/dm-1 must be System disk");
        assert_eq!(disks[1].dev, "nvme0n10");
        assert!(!disks[1].is_system, "nvme0n10 must NOT collide with nvme0n1");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_group_gpu_engine_picks_highest_gpu_pct_child_and_p2_cleanups() {
        use crate::telemetry::{pick_group_gpu_engine, read_cpu_meta_at, ProcEntry};

        let mk = |pid: u32, pct: f32, eng: &str| ProcEntry {
            pid,
            ppid: 1,
            name: "p".into(),
            group_key: "p".into(),
            icon_key: String::new(),
            cgroup_unit: String::new(),
            cmdline: String::new(),
            exe_path: String::new(),
            uid: 1000,
            user: "u".into(),
            status: "Running".into(),
            is_app: false,
            is_kthread: false,
            cpu_pct: 0.0,
            mem_kb: 0,
            rss_anon_kb: 0,
            rss_shmem_kb: 0,
            rss_kb: 0,
            vsize_kb: 0,
            disk_bps: 0.0,
            net_bps: 0.0,
            gpu_pct: pct,
            gpu_engine: eng.into(),
            power_score: 0.0,
            power_trend_score: 0.0,
            threads: 1,
            nice: 0,
            start_ticks: 0,
            cpu_ticks: 0,
            priority: "Normal".into(),
        };
        let eng = pick_group_gpu_engine(&[
            mk(1, 0.0, "GPU 0 - 3D"),
            mk(2, 48.0, "GPU 0 - Video Encode"),
            mk(3, 12.0, "GPU 0 - Video Decode"),
        ]);
        assert_eq!(eng, "GPU 0 - Video Encode");

        // P2 cleanup: virtualization uses word boundary (no false match on `svm_lock`),
        // missing freq/L1 returns 0.0 and "—" instead of fabricated 3.5 GHz / cores*64KB
        let root = mk_tmp_dir("cpu-p2");
        fs::create_dir_all(root.join("proc")).unwrap();
        fs::write(
            root.join("proc/cpuinfo"),
            "processor\t: 0\nmodel name\t: Test CPU\nflags\t\t: fpu svm_lock vmx_fake sse2\n",
        )
        .unwrap();
        let meta = read_cpu_meta_at(&root);
        assert_eq!(meta.virtualization, "Not capable");
        assert_eq!(meta.base_ghz, 0.0);
        assert_eq!(meta.l1_cache, "—");
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod trim_x11_tests {
    use super::*;
    use std::path::Path;
    use std::process::Stdio;
    use x11rb::protocol::xproto::ChangeWindowAttributesAux;

    /// A hidden X server of this test, ended by PID.
    struct Xvfb(std::process::Child, String);

    impl Drop for Xvfb {
        fn drop(&mut self) {
            // SIGTERM first, so the server removes its lock file.
            if let Ok(pid) = libc::pid_t::try_from(self.0.id()) {
                // SAFETY: our own child, by PID.
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
            for _ in 0..40 {
                if matches!(self.0.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn start_xvfb() -> Option<Xvfb> {
        for d in 150..160 {
            if Path::new(&format!("/tmp/.X{d}-lock")).exists() || Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                continue;
            }
            let child = Command::new("Xvfb")
                .args([&format!(":{d}"), "-nolisten", "tcp", "-screen", "0", "320x240x24"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let mut x = Xvfb(child, format!(":{d}"));
            for _ in 0..100 {
                if RustConnection::connect(Some(&x.1)).is_ok() {
                    return Some(x);
                }
                if matches!(x.0.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        None
    }

    /// Only a listed window that still names the listed process, whose process is still the one
    /// listed, and that takes `WM_DELETE_WINDOW` is asked to close.
    #[test]
    fn trim_asks_only_verified_windows_that_take_delete_window() {
        let Some(x) = start_xvfb() else {
            eprintln!("no free hidden Xvfb display in :150-:159; skipped");
            return;
        };
        let (conn, screen) = RustConnection::connect(Some(&x.1)).unwrap();
        let root = conn.setup().roots[screen].root;
        let atoms = XAtoms::intern(&conn).unwrap();
        let net_close = conn.intern_atom(false, b"_NET_CLOSE_WINDOW").unwrap().reply().unwrap().atom;
        // A stand-in window manager receives the close requests.
        let (wm, _) = RustConnection::connect(Some(&x.1)).unwrap();
        wm.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_REDIRECT))
            .unwrap()
            .check()
            .unwrap();

        let me = std::process::id();
        let proc_root = Path::new("/proc");
        let start = trim::read_start(proc_root, me).unwrap();
        let mk = |pid: u32, delete: bool| -> Window {
            let w = conn.generate_id().unwrap();
            conn.create_window(0, w, root, 0, 0, 10, 10, 0, WindowClass::INPUT_OUTPUT, 0, &CreateWindowAux::new())
                .unwrap();
            conn.change_property32(PropMode::REPLACE, w, atoms.net_wm_pid, AtomEnum::CARDINAL, &[pid]).unwrap();
            if delete {
                conn.change_property32(PropMode::REPLACE, w, atoms.wm_protocols, AtomEnum::ATOM, &[atoms.wm_delete])
                    .unwrap();
            }
            w
        };
        let polite = mk(me, true);
        let no_delete = mk(me, false);
        // Listed for this process, but its _NET_WM_PID names another one now.
        let moved = mk(me.wrapping_add(1), true);
        let wins = [(polite, me), (no_delete, me), (moved, me)];
        let c = trim::Candidate { root_pid: me, name: "t".into(), pids: vec![me], starts: vec![start], mem_kb: 1 };

        assert_eq!(request_window_close(&conn, root, &atoms, net_close, proc_root, &c, &wins), 1);
        // The process behind the PID is another one than listed: nothing is asked.
        let stale = trim::Candidate { starts: vec![start + 1], ..c.clone() };
        assert_eq!(request_window_close(&conn, root, &atoms, net_close, proc_root, &stale, &wins), 0);
        conn.flush().unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        wm.get_input_focus().unwrap().reply().unwrap();

        let mut asked = Vec::new();
        while let Ok(Some(ev)) = wm.poll_for_event() {
            if let Event::ClientMessage(m) = ev {
                if m.type_ == net_close {
                    asked.push(m.window);
                }
            }
        }
        assert_eq!(asked, [polite]);
        drop(x);
    }

    #[test]
    fn scale_change_renders_crisp_across_scales_and_preserves_tab_state() {
        use nfua_common_rs::monitor_scale::WindowScaleValue;
        let tel = Telemetry::new();
        let cfg = TaskMgrConfig::default();
        let mut ui = UiState {
            tab: MainTab::Performance,
            search_text: "nfua".into(),
            ..Default::default()
        };
        let mut text = TextEngine::new(None).expect("TextEngine");
        let mut icons = IconLoader::new();
        let pal = TmPalette::current(false);
        let mut ws = WindowScale::detached(21, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws.apply(WindowScaleValue { pct, gen: 1, monitor: 1 }).expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            icons.clear();
            let w = (980.0 * ch.new).round() as u32;
            let h = (640.0 * ch.new).round() as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            let mut hits = Vec::new();
            render_frame_into(&mut surf, &mut text, &mut icons, &tel, &cfg, &mut ui, &pal, ch.new, &mut hits);
            assert!(!hits.is_empty());
            assert_eq!(ui.tab, MainTab::Performance);
            assert_eq!(ui.search_text, "nfua");
        }
        let src = include_str!("lib.rs");
        let code = src.split("\n#[cfg(test)]\nmod tests").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, root, win, scale)"));
        assert!(code.contains("x.win_scale.on_event(&x.conn, &ev)"));
    }
}
