//! `nfua-settings-rs`: 1:1 pixel-perfect & behavior-perfect native Rust NFUA Settings Hub
//! and Classic Control Panel > System (`--classic-system` / `--system`) with NFUA Performance
//! Index ELO Card, Live Wallpapers, and zero-stall async native dpkg/apt Update & Security.

mod a11y_page;
mod accessx;
mod adv_display;
mod assets;
mod backends;
mod cpu_clocks;
mod catalog;
mod default_lock;
mod display_layout;
mod display_scales;
mod dropdown;
mod framepace;
mod gpu_clocks;
mod gpu_drivers;
mod gpu_tuning;
mod hdr_page;
mod l10n;
pub mod lang_picker;
pub mod mixed_hz;
pub mod mouseprops;
pub mod network_pages;
mod pkg_install;
mod render;
mod render_live;
mod solar_presets;
mod sys_backends;
mod sysdata;
mod usb_topology;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::BufWriter;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config::{self, FileSig};
use nfua_common_rs::dialogs;
use nfua_common_rs::glass::{GlassConfig, GlassLiveMode, GlassStrength};
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::modern_ui::ModernPaletteId;
use nfua_common_rs::monitor_scale::{self, ScaleChange, ScaleMode, WindowScale};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface, XK_ESCAPE};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeMode, UiStyle};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xkb;
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, Connection as RandrConnection};
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask, Mapping, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::adv_display::AdvancedDisplayInfo;
use crate::assets::SettingsAssets;
use crate::catalog::{ItemAction, ItemKind, PageItem, SearchHit, COMMUNITY_LINKS, PATCH_NOTES_URL};
use crate::display_layout::{Monitor, Pending};
use crate::render::{
    BannerKind, FrameLayout, OpenDropdown, RenderView, ViewMode, CLASSIC_H, CLASSIC_W, FIRST_H,
    FIRST_W,
};
use crate::sysdata::{HardwareInfo, StorageDrive, UpdateSnapshot};

const XK_BACKSPACE: u32 = 0xff08;
const XK_RETURN: u32 = 0xff0d;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_LEFT: u32 = 0xff51;
const XK_UP: u32 = 0xff52;
const XK_RIGHT: u32 = 0xff53;
const XK_DOWN: u32 = 0xff54;
const XK_HOME: u32 = 0xff50;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_END: u32 = 0xff57;
const XK_DELETE: u32 = 0xffff;
const XK_KP_HOME: u32 = 0xff95;
const XK_KP_LEFT: u32 = 0xff96;
const XK_KP_RIGHT: u32 = 0xff98;
const XK_KP_END: u32 = 0xff9c;
const XK_KP_DELETE: u32 = 0xff9f;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const STATUS_BANNER_TTL: Duration = Duration::from_secs(6);
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as usize as libc::sighandler_t);
    }
}

struct WakePipe {
    read_fd: i32,
    write_fd: i32,
}

impl WakePipe {
    fn new() -> Option<Self> {
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return None;
        }
        Some(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

/// Rare heartbeat while idle: only a guard against a SIGTERM landing between the stop check and
/// `poll(2)` (a signal otherwise interrupts the poll at once). Everything else wakes the loop
/// through a file descriptor (X11, IPC, the async wake pipe, inotify).
pub(crate) const IDLE_HEARTBEAT_MS: i32 = 5_000;

/// `poll(2)` timeout of the main loop: a fast tick only while the "Keep these display settings?"
/// countdown runs, a stat() fallback while a watched config folder does not exist yet (or the
/// wake pipe is missing), otherwise the rare heartbeat, so an idle Settings window stays at 0 % CPU.
pub(crate) fn idle_poll_timeout_ms(display_countdown: bool, wake_pipe: bool, watcher_covers_all: bool) -> i32 {
    if display_countdown || !wake_pipe {
        500
    } else if !watcher_covers_all {
        2_000
    } else {
        IDLE_HEARTBEAT_MS
    }
}

/// Printable character a key press types into a text field: the active XKB group (Ukrainian),
/// AltGr levels and Caps Lock through the shared keymap. Ctrl / Alt chords and function keys
/// type nothing.
pub(crate) fn typed_text_char(keys: &xkb::CoreKeymap, level3_mask: u16, keycode: u8, state: u16, chord: bool) -> Option<char> {
    if chord {
        return None;
    }
    xkb::keysym_to_char(keys.lookup_with_level3(keycode, state, level3_mask)).filter(|c| !c.is_control())
}

fn wake_fd(fd: i32) {
    let b = [1u8];
    unsafe {
        libc::write(fd, b.as_ptr().cast(), 1);
    }
}

#[derive(Default, Clone)]
struct AsyncData {
    updates: Option<UpdateSnapshot>,
    update_auto: Option<sys_backends::UpdateAutoState>,
    updates_started: bool,
    /// Pending update count returned when a user-triggered update recheck finishes.
    update_check_done: Option<usize>,
    apps_cache: Option<(usize, Vec<(String, String)>)>,
    apps_started: bool,
    drives: Vec<StorageDrive>,
    drives_started: bool,
    adv_display: Option<AdvancedDisplayInfo>,
    adv_display_started: bool,
    adv_display_loading: bool,
    mixed_hz_sync_status: Option<mixed_hz::ActiveSyncStatus>,
    brightness: Option<sys_backends::BrightnessState>,
    brightness_started: bool,
    gpu_power: Option<sys_backends::GpuPowerLimitState>,
    gpu_power_started: bool,
    gpu_clocks: Option<gpu_clocks::GpuClocksState>,
    gpu_clocks_started: bool,
    /// A `SetClockPolicy` call (maybe waiting on a polkit prompt) is running.
    gpu_clk_busy: bool,
    /// The last clock / PowerMizer change: (ok, message).
    gpu_clk_result: Option<(bool, String)>,
    /// System → GPU Tuning: detected cards and the form factor.
    gpu_tuning: Option<gpu_tuning::GpuTuningState>,
    gpu_tuning_started: bool,
    /// System → Graphics Drivers: PCI adapters, branches, boot tracks, and live progress.
    gpu_drivers: Option<gpu_drivers::GpuDriversState>,
    gpu_drivers_started: bool,
    gpu_drv_busy: bool,
    gpu_drv_stage: Option<pkg_install::Stage>,
    gpu_drv_result: Option<(bool, String)>,
    gpu_drv_needs_reboot: bool,
    cpu_clocks: Option<cpu_clocks::CpuClocksState>,
    /// A `SetCpuClockPolicy` call (maybe waiting on a polkit prompt) is running.
    cpu_busy: bool,
    /// The last CPU clock change: (ok, message).
    cpu_result: Option<(bool, String)>,
    mouse_state: Option<sys_backends::MouseState>,
    mouse_started: bool,
    cursor_pick: Option<mouseprops::CursorPick>,
    sound_state: Option<sys_backends::SoundState>,
    sound_started: bool,
    vfx_state: Option<sys_backends::VisualEffectsState>,
    vfx_started: bool,
    a11y_kb_state: Option<sys_backends::A11yKeyboardState>,
    a11y_kb_started: bool,
    battery_state: Option<sys_backends::BatteryState>,
    battery_started: bool,
    laptop_state: Option<sys_backends::LaptopState>,
    laptop_started: bool,
    mitigations: Option<sys_backends::MitigationsState>,
    mem_zram: Option<sys_backends::MemoryZramState>,
    perf_started: bool,
    accounts_state: Option<sys_backends::AccountsState>,
    accounts_started: bool,
    timelang_state: Option<sys_backends::TimeLangState>,
    timelang_started: bool,
    default_apps: Option<Vec<sys_backends::DefaultAppRow>>,
    default_apps_started: bool,
    network_state: Option<sys_backends::NetworkStatusState>,
    network_started: bool,
    network_full: Option<network_pages::NetworkFullState>,
    network_full_started: bool,
    steam_shader: Option<sys_backends::SteamShaderState>,
    steam_shader_started: bool,
    gaming_status: Option<sys_backends::GamingLiveStatus>,
    gaming_status_started: bool,
    framepace: Option<framepace::State>,
    framepace_started: bool,
    touchpad_state: Option<sys_backends::TouchpadState>,
    touchpad_started: bool,
    bluetooth_state: Option<sys_backends::BluetoothState>,
    bluetooth_started: bool,
    notif_senders: Option<sys_backends::NotifSendersState>,
    notif_senders_started: bool,
    usb_topology: Option<usb_topology::UsbTopology>,
    usb_started: bool,
    font_lists: Option<backends::FontLists>,
    font_lists_started: bool,
    /// An Orca install through the package helper is running (maybe on a polkit prompt).
    orca_busy: bool,
    /// Latest step of the running Orca install, taken by the main loop.
    orca_stage: Option<pkg_install::Stage>,
    /// The finished Orca install, taken by the main loop.
    orca_result: Option<Result<(), pkg_install::PkgError>>,
    /// A language pack install through the package helper is running.
    lang_pack_busy: bool,
    /// Latest step of the running language pack install, taken by the main loop.
    lang_pack_stage: Option<pkg_install::Stage>,
    /// The finished language pack install, taken by the main loop.
    lang_pack_result: Option<Result<lang_picker::ImeEnvOutcome, pkg_install::PkgError>>,
}

struct AppState {
    mode: ViewMode,
    history: Vec<ViewMode>,
    shell_light: bool,
    apps_light: bool,
    custom_colour_mode: bool,
    ui_style: UiStyle,
    corner_radius_lpx: i64,
    glass_cfg: GlassConfig,
    modern_palette: ModernPaletteId,
    accent_hex: String,
    palette_target: String,
    pending_custom_color: bool,
    icon_style: String,
    home_layout: String,
    show_details: bool,
    search_text: String,
    search_focused: bool,
    search_hits: Vec<SearchHit>,
    search_sel: usize,
    hover_id: Option<String>,
    scroll_y: i32,
    max_scroll: i32,
    sidebar_scroll_y: i32,
    sidebar_max_scroll: i32,
    ensure_sidebar_active_visible: bool,
    screen_height_px: u32,
    open_expanders: HashSet<String>,
    show_update_history: bool,
    show_font_details: bool,
    status_banner: String,
    status_banner_kind: Option<BannerKind>,
    status_banner_set_at: Option<Instant>,
    status_banner_last_seen: String,
    update_check_pending: bool,
    open_dropdown: Option<OpenDropdown>,
    dragging_slider: Option<String>,
    focused_slider: Option<String>,
    /// Button armed by a left press; it runs on release over the same hit (drag-off cancels).
    armed_hit: Option<String>,
    dragging_scrollbar: Option<i32>,
    dragging_sidebar_scrollbar: Option<i32>,
    dragging_lang_scrollbar: Option<i32>,
    focused_text_key: Option<String>,
    focused_text_buf: String,
    /// Ctrl+A in a text field: the next typed character replaces the whole value.
    focused_text_all: bool,
    /// Caret character index inside `focused_text_buf`.
    focused_text_cursor: usize,
    /// Selection anchor character index while highlighting text in `focused_text_buf`.
    focused_text_sel_anchor: Option<usize>,
    /// True while left-button drag-selecting inside `focused_text_buf`.
    focused_text_dragging: bool,
    /// Timestamp, coordinates, key, and streak count (1/2/3) for double/triple-click in inline text fields.
    focused_text_last_click_at: Option<Instant>,
    focused_text_last_click_pos: (i32, i32),
    focused_text_last_click_key: Option<String>,
    focused_text_click_count: u8,
    /// Ctrl+A in the search box: the next typed character replaces the query.
    search_all: bool,
    /// Caret character index inside `search_text`.
    search_cursor: usize,
    /// Selection anchor character index while highlighting text in `search_text`.
    search_sel_anchor: Option<usize>,
    /// True while left-button drag-selecting inside `search_text`.
    search_dragging: bool,
    /// Timestamp, coordinates, and streak count (1/2/3) for double/triple-click in search box.
    search_last_click_at: Option<Instant>,
    search_last_click_pos: (i32, i32),
    search_click_count: u8,
    hw: HardwareInfo,
    hw_loaded: bool,
    bench: sysdata::BenchElo,
    randr_displays: Vec<String>,
    adv_sel_output: Option<String>,
    adv_sel_res: Option<(u32, u32)>,
    adv_sel_rate: Option<f64>,
    adv_mode_msg: String,
    /// Scales picked per output and not applied yet.
    adv_sel_scales: HashMap<String, f64>,
    /// "Mixed scales" picked and not applied yet.
    adv_sel_mixed: Option<ScaleMode>,
    /// A display change that goes away by itself unless it is kept, and the seconds last drawn.
    display_pending: Option<Pending>,
    /// Scale mode that goes with `display_pending` (written to `display-scales.json` on keep).
    display_pending_mode: Option<ScaleMode>,
    /// "Use HDR" row: probed when the Display page opens (and once more when the display details
    /// arrive), dropped when it closes. `bool` = made with the display details.
    hdr_probe: Option<(bool, hdr_page::HdrProbe)>,
    display_secs: u64,
    gpu_pl_draft: Option<u32>,
    /// Unsaved GPU clock controls (None = show what is applied).
    gpu_clk_draft: Option<gpu_clocks::ClockDraft>,
    /// The GPU picked in the GPU Tuning switcher (None = the default card).
    gpu_sel: Option<usize>,
    /// Legacy pre-1600 GTX card override confirmation pending for an open-kernel package.
    gpu_drv_confirm_legacy: Option<String>,
    /// Selected Open-Kernel NVIDIA branch package in the collapsed Track B dropdown.
    gpu_drv_open_pkg: Option<String>,
    /// Selected Proprietary NVIDIA branch package in the collapsed Track C dropdown.
    gpu_drv_prop_pkg: Option<String>,
    /// Unsaved CPU clock controls (None = show what is applied).
    cpu_draft: Option<cpu_clocks::CpuDraft>,
    mit_draft: Option<bool>,
    page_items: Vec<PageItem>,
    async_data: Arc<Mutex<AsyncData>>,
    wake_w: i32,
    /// Search text, scroll, keyboard highlight and scrollbar drag of the open dropdown.
    dd_ui: dropdown::DropdownUi,
    /// Text engine built for the current font roles, drawing the Fonts page previews.
    font_preview: render::FontPreviewCell,
    /// Display page: "Pin GPU sync to fastest display" toggle state.
    mixed_hz_pin_enabled: bool,
    net_ui: network_pages::NetworkUiState,
    pending_copy_text: Option<String>,
    /// Language page: live search query for the 50-language picker.
    lang_query: String,
    /// Language page: selected BCP-47 locale tag awaiting Apply.
    lang_draft: Option<String>,
    /// Language page: first visible row index in the 50-language picker list.
    lang_scroll: usize,
    /// Currently active NFUA OS BCP-47 locale code.
    active_locale: String,
    /// Accessibility & Color Filters live config (`~/.config/nfua/shell/a11y.json`).
    a11y_cfg: nfua_common_rs::a11y::A11yConfig,
    /// Whether the optional `orca` screen-reader binary is installed on `PATH`.
    a11y_orca_installed: bool,
}

impl AppState {
    fn load(
        mode: ViewMode,
        conn: &RustConnection,
        root: Window,
        screen_height_px: u32,
        wake_w: i32,
    ) -> Self {
        let th = theme::current_theme();
        let shell_light = th.shell_mode == ThemeMode::Light;
        let apps_light = th.apps_mode == ThemeMode::Light;
        let ui_style = backends::read_ui_style();
        let glass_cfg = backends::read_glass_config();
        let modern_palette = backends::read_modern_palette();
        let icon_style = backends::own_read_str("icon_style", "line");
        let home_layout = backends::own_read_str("home_layout", "stacked");
        let show_details = backends::own_read_bool("show_details", false);
        let (mut hw, hw_loaded) = if mode == ViewMode::Home {
            (HardwareInfo::default(), false)
        } else {
            (sysdata::load_hardware_info(), true)
        };
        hw.screen_height_px = screen_height_px;
        let bench = if mode == ViewMode::ClassicSystem {
            sysdata::load_bench_elo()
        } else {
            sysdata::BenchElo {
                rated: false,
                elo: 0,
                points: 0,
                is_v3: true,
                tier: sysdata::TIERS[3].clone(),
                world_percentile: 50.0,
                top_pct_label: "Not yet assessed".into(),
                date: String::new(),
            }
        };
        let randr_displays = if matches!(mode, ViewMode::Page("display" | "advanced-display" | "about")) {
            probe_randr_summary(conn, root)
        } else {
            Vec::new()
        };
        let initial_sync_status = if matches!(mode, ViewMode::Page("display" | "advanced-display")) {
            Some(mixed_hz::report_x11_sync_target(
                conn,
                root,
                &mixed_hz::default_config_dir(),
            ))
        } else {
            None
        };
        let page_items = match mode {
            ViewMode::Page(pid) => catalog::build_page_items(pid, &hw),
            _ => Vec::new(),
        };

        let async_data = Arc::new(Mutex::new(AsyncData {
            mixed_hz_sync_status: initial_sync_status,
            ..Default::default()
        }));

        let st = Self {
            mode,
            history: Vec::new(),
            shell_light,
            apps_light,
            custom_colour_mode: shell_light != apps_light,
            ui_style,
            corner_radius_lpx: read_corner_radius_lpx(ui_style),
            glass_cfg,
            modern_palette,
            accent_hex: th.accent,
            palette_target: "accent".into(),
            pending_custom_color: false,
            icon_style,
            home_layout,
            show_details,
            search_text: String::new(),
            search_focused: matches!(mode, ViewMode::Home),
            search_hits: Vec::new(),
            search_sel: 0,
            hover_id: None,
            scroll_y: 0,
            max_scroll: 0,
            sidebar_scroll_y: 0,
            sidebar_max_scroll: 0,
            ensure_sidebar_active_visible: matches!(mode, ViewMode::Page(_)),
            screen_height_px,
            open_expanders: HashSet::new(),
            show_update_history: false,
            show_font_details: false,
            status_banner: String::new(),
            status_banner_kind: None,
            status_banner_set_at: None,
            status_banner_last_seen: String::new(),
            update_check_pending: false,
            open_dropdown: None,
            dragging_slider: None,
            focused_slider: None,
            armed_hit: None,
            dragging_scrollbar: None,
            dragging_sidebar_scrollbar: None,
            dragging_lang_scrollbar: None,
            focused_text_key: None,
            focused_text_buf: String::new(),
            focused_text_all: false,
            focused_text_cursor: 0,
            focused_text_sel_anchor: None,
            focused_text_dragging: false,
            focused_text_last_click_at: None,
            focused_text_last_click_pos: (0, 0),
            focused_text_last_click_key: None,
            focused_text_click_count: 0,
            search_all: false,
            search_cursor: 0,
            search_sel_anchor: None,
            search_dragging: false,
            search_last_click_at: None,
            search_last_click_pos: (0, 0),
            search_click_count: 0,
            hw,
            hw_loaded,
            bench,
            randr_displays,
            adv_sel_output: None,
            adv_sel_res: None,
            adv_sel_rate: None,
            adv_mode_msg: String::new(),
            adv_sel_scales: HashMap::new(),
            adv_sel_mixed: None,
            display_pending: None,
            display_pending_mode: None,
            hdr_probe: None,
            display_secs: 0,
            gpu_pl_draft: None,
            gpu_clk_draft: None,
            gpu_sel: None,
            gpu_drv_confirm_legacy: None,
            gpu_drv_open_pkg: None,
            gpu_drv_prop_pkg: None,
            cpu_draft: None,
            mit_draft: None,
            page_items,
            async_data,
            wake_w,
            dd_ui: dropdown::DropdownUi::default(),
            font_preview: Default::default(),
            mixed_hz_pin_enabled: mixed_hz::read_pin_fastest_enabled(&mixed_hz::default_config_dir()),
            net_ui: network_pages::NetworkUiState::default(),
            pending_copy_text: None,
            lang_query: String::new(),
            lang_draft: None,
            lang_scroll: 0,
            active_locale: lang_picker::active_locale(),
            a11y_cfg: a11y_page::load_config(),
            a11y_orca_installed: a11y_page::is_orca_installed(),
        };
        st.ensure_async_for_mode(mode);
        st
    }

    fn ensure_async_for_mode(&self, mode: ViewMode) {
        let Ok(mut g) = self.async_data.lock() else {
            return;
        };
        let ad = Arc::clone(&self.async_data);
        let wake_w = self.wake_w;
        match mode {
            ViewMode::Page("update") if !g.updates_started => {
                g.updates_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let up = sysdata::load_update_status();
                    let ua = sys_backends::load_update_auto_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.updates = Some(up);
                        guard.update_auto = Some(ua);
                    }
                    shm_surface::trim_heap();
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("appsfeatures") if !g.apps_started => {
                g.apps_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let apps = sysdata::load_apps_sample();
                    if let Ok(mut guard) = ad.lock() {
                        guard.apps_cache = Some(apps);
                    }
                    shm_surface::trim_heap();
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("storage") if !g.drives_started => {
                g.drives_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let drives = sysdata::load_storage_drives();
                    if let Ok(mut guard) = ad.lock() {
                        guard.drives = drives;
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("gpu-tuning") if !g.gpu_tuning_started => {
                g.gpu_tuning_started = true;
                g.gpu_clocks_started = true;
                g.gpu_power_started = true;
                drop(g);
                std::thread::spawn(move || {
                    load_gpu_tuning_into(&ad);
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("gpu-drivers") if !g.gpu_drivers_started => {
                g.gpu_drivers_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let gd = gpu_drivers::load_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.gpu_drivers = Some(gd);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("advanced-display" | "display" | "gaming-compat") => {
                let need_adv = !g.adv_display_started;
                let need_br = mode == ViewMode::Page("display") && !g.brightness_started;
                let need_steam = mode == ViewMode::Page("gaming-compat") && !g.steam_shader_started;
                if need_adv {
                    g.adv_display_started = true;
                    g.adv_display_loading = true;
                }
                if need_br {
                    g.brightness_started = true;
                }
                if need_steam {
                    g.steam_shader_started = true;
                }
                drop(g);
                if need_adv {
                    let ad2 = Arc::clone(&ad);
                    std::thread::spawn(move || {
                        let info = AdvancedDisplayInfo::collect();
                        let outs = mixed_hz::from_display_outputs(&info.outputs);
                        let cfg_dir = mixed_hz::default_config_dir();
                        let pin_on = mixed_hz::read_pin_fastest_enabled(&cfg_dir);
                        let _ = mixed_hz::persist_sync_dropin_at(&cfg_dir, &outs, pin_on);
                        let sync_status = mixed_hz::describe_display_sync_line(&outs, &cfg_dir);
                        if let Ok(mut guard) = ad2.lock() {
                            guard.adv_display = Some(info);
                            guard.adv_display_loading = false;
                            guard.mixed_hz_sync_status = Some(sync_status);
                        }
                        wake_fd(wake_w);
                    });
                }
                if need_br {
                    let ad2 = Arc::clone(&ad);
                    std::thread::spawn(move || {
                        let br = sys_backends::load_brightness_state();
                        if let Ok(mut guard) = ad2.lock() {
                            guard.brightness = Some(br);
                        }
                        wake_fd(wake_w);
                    });
                }
                if need_steam {
                    std::thread::spawn(move || {
                        let ss = sys_backends::load_steam_shader_state();
                        if let Ok(mut guard) = ad.lock() {
                            guard.steam_shader = Some(ss);
                        }
                        wake_fd(wake_w);
                    });
                }
            }
            ViewMode::Page("mouse") if !g.mouse_started => {
                g.mouse_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let ms = sys_backends::load_mouse_state();
                    let cp = mouseprops::CursorPick::load();
                    if let Ok(mut guard) = ad.lock() {
                        guard.mouse_state = Some(ms);
                        guard.cursor_pick = Some(cp);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("sound") if !g.sound_started => {
                g.sound_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let ss = sys_backends::load_sound_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.sound_state = Some(ss);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("visual-effects") if !g.vfx_started => {
                g.vfx_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let vs = sys_backends::load_visual_effects();
                    if let Ok(mut guard) = ad.lock() {
                        guard.vfx_state = Some(vs);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("a11y-keyboard") if !g.a11y_kb_started => {
                g.a11y_kb_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let ak = sys_backends::load_a11y_keyboard();
                    if let Ok(mut guard) = ad.lock() {
                        guard.a11y_kb_state = Some(ak);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("laptop") if !g.laptop_started => {
                g.laptop_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let ls = sys_backends::load_laptop_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.laptop_state = Some(ls);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("batterysaver") if !g.battery_started => {
                g.battery_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let bs = sys_backends::load_battery_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.battery_state = Some(bs);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("performance") if !g.perf_started => {
                g.perf_started = true;
                drop(g);
                let ad2 = Arc::clone(&ad);
                std::thread::spawn(move || {
                    let cc = cpu_clocks::load();
                    if let Ok(mut guard) = ad2.lock() {
                        guard.cpu_clocks = Some(cc);
                    }
                    wake_fd(wake_w);
                });
                std::thread::spawn(move || {
                    let mit = sys_backends::load_mitigations_state();
                    let mz = sys_backends::load_memory_zram();
                    if let Ok(mut guard) = ad.lock() {
                        guard.mitigations = Some(mit);
                        guard.mem_zram = Some(mz);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("signin" | "yourinfo" | "otherusers") if !g.accounts_started => {
                g.accounts_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let acc = sys_backends::load_accounts_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.accounts_state = Some(acc);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("dateandtime" | "region" | "region-formats" | "language" | "keyboard-layouts" | "typing")
                if !g.timelang_started =>
            {
                g.timelang_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let tl = sys_backends::load_timelang_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.timelang_state = Some(tl);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("defaultapps" | "defaultapps-filetype" | "defaultapps-protocol")
                if !g.default_apps_started =>
            {
                g.default_apps_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let da = sys_backends::load_default_apps();
                    if let Ok(mut guard) = ad.lock() {
                        guard.default_apps = Some(da);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("fonts") if !g.font_lists_started => {
                g.font_lists_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let fl = backends::load_font_lists();
                    if let Ok(mut guard) = ad.lock() {
                        guard.font_lists = Some(fl);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("network") if !g.network_started => {
                g.network_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let ns = sys_backends::load_network_status();
                    if let Ok(mut guard) = ad.lock() {
                        guard.network_state = Some(ns);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page(
                "network-ethernet"
                | "network-wifi"
                | "network-airplanemode"
                | "network-mobilehotspot"
                | "network-vpn"
                | "network-proxy",
            ) if !g.network_full_started => {
                g.network_full_started = true;
                drop(g);
                std::thread::spawn(move || {
                    use crate::network_pages::NetworkBackend;
                    let full = network_pages::RealNetworkBackend.load_full();
                    if let Ok(mut guard) = ad.lock() {
                        guard.network_full = Some(full);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("gaming-gamemode" | "gaming-presets") if !g.gaming_status_started => {
                g.gaming_status_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let gs = sys_backends::load_gaming_live_status();
                    if let Ok(mut guard) = ad.lock() {
                        guard.gaming_status = Some(gs);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("gaming-latency") if !g.framepace_started => {
                g.framepace_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let fp = framepace::load();
                    if let Ok(mut guard) = ad.lock() {
                        guard.framepace = Some(fp);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("touchpad") if !g.touchpad_started => {
                g.touchpad_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let tp = sys_backends::load_touchpad_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.touchpad_state = Some(tp);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("bluetooth") if !g.bluetooth_started => {
                g.bluetooth_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let bt = sys_backends::load_bluetooth_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.bluetooth_state = Some(bt);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("usb") if !g.usb_started => {
                g.usb_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let ut = usb_topology::load();
                    if let Ok(mut guard) = ad.lock() {
                        guard.usb_topology = Some(ut);
                    }
                    wake_fd(wake_w);
                });
            }
            ViewMode::Page("notifications") if !g.notif_senders_started => {
                g.notif_senders_started = true;
                drop(g);
                std::thread::spawn(move || {
                    let ns = sys_backends::load_notif_senders_state();
                    if let Ok(mut guard) = ad.lock() {
                        guard.notif_senders = Some(ns);
                    }
                    wake_fd(wake_w);
                });
            }
            _ => {}
        }
    }

    fn ensure_hw(&mut self) {
        if !self.hw_loaded {
            self.hw = sysdata::load_hardware_info();
            self.hw.screen_height_px = self.screen_height_px;
            self.hw_loaded = true;
        }
    }

    fn navigate_to(&mut self, next: ViewMode, remember: bool) {
        let prev_cat = match self.mode {
            ViewMode::Page(pid) => catalog::find_page(pid).map(|p| p.cat_id),
            _ => None,
        };
        let next_cat = match next {
            ViewMode::Page(pid) => catalog::find_page(pid).map(|p| p.cat_id),
            _ => None,
        };
        if remember && next != self.mode {
            self.history.push(self.mode);
            if self.history.len() > 50 {
                self.history.remove(0);
            }
        }
        self.mode = next;
        self.scroll_y = 0;
        if prev_cat != next_cat {
            self.sidebar_scroll_y = 0;
        }
        self.ensure_sidebar_active_visible = matches!(next, ViewMode::Page(_));
        self.open_dropdown = None;
        self.dd_ui = dropdown::DropdownUi::default();
        self.armed_hit = None;
        self.hover_id = None;
        self.dragging_slider = None;
        self.focused_slider = None;
        self.dragging_scrollbar = None;
        self.dragging_sidebar_scrollbar = None;
        self.dragging_lang_scrollbar = None;
        self.focused_text_key = None;
        self.search_text.clear();
        self.search_hits.clear();
        self.search_sel = 0;
        self.search_focused = false;
        self.search_all = false;
        self.search_cursor = 0;
        self.search_sel_anchor = None;
        self.search_dragging = false;
        self.focused_text_all = false;
        self.focused_text_cursor = 0;
        self.focused_text_sel_anchor = None;
        self.focused_text_dragging = false;
        self.clear_status();
        self.adv_mode_msg.clear();
        self.lang_query.clear();
        self.lang_draft = None;
        self.lang_scroll = 0;
        self.mixed_hz_pin_enabled =
            mixed_hz::read_pin_fastest_enabled(&mixed_hz::default_config_dir());
        self.active_locale = lang_picker::active_locale();
        self.a11y_cfg = a11y_page::load_config();
        self.a11y_orca_installed = a11y_page::is_orca_installed();
        if next != ViewMode::Home {
            self.ensure_hw();
        }
        if next == ViewMode::ClassicSystem && !self.bench.rated {
            self.bench = sysdata::load_bench_elo();
        }
        self.rebuild_page_items();
        self.ensure_async_for_mode(next);
    }

    fn go_back(&mut self) {
        if let Some(prev) = self.history.pop() {
            self.navigate_to(prev, false);
        } else if self.mode != ViewMode::Home {
            self.navigate_to(ViewMode::Home, false);
        }
    }

    fn rebuild_page_items(&mut self) {
        self.page_items = match self.mode {
            ViewMode::Page(pid) => catalog::build_page_items(pid, &self.hw),
            _ => Vec::new(),
        };
    }

    /// Adapt pixel-denominated scroll offsets and transient pointer/dropdown state on a live
    /// per-monitor DPI transition (`WindowScale::on_event`), preserving current page & history.
    fn on_scale_change(&mut self, ch: ScaleChange) {
        if self.scroll_y > 0 {
            self.scroll_y = monitor_scale::convert_len(self.scroll_y, ch.old, ch.new).max(0);
        }
        if self.sidebar_scroll_y > 0 {
            self.sidebar_scroll_y =
                monitor_scale::convert_len(self.sidebar_scroll_y, ch.old, ch.new).max(0);
        }
        self.open_dropdown = None;
        self.dd_ui = dropdown::DropdownUi::default();
        self.armed_hit = None;
        self.hover_id = None;
        self.dragging_slider = None;
        self.focused_slider = None;
        self.dragging_scrollbar = None;
        self.dragging_sidebar_scrollbar = None;
        self.dragging_lang_scrollbar = None;
    }

    fn refresh_live(&mut self) {
        let th = theme::current_theme();
        self.shell_light = th.shell_mode == ThemeMode::Light;
        self.apps_light = th.apps_mode == ThemeMode::Light;
        self.custom_colour_mode = self.shell_light != self.apps_light;
        self.ui_style = backends::read_ui_style();
        self.corner_radius_lpx = read_corner_radius_lpx(self.ui_style);
        self.glass_cfg = backends::read_glass_config();
        self.modern_palette = backends::read_modern_palette();
        self.accent_hex = th.accent;
        self.icon_style = backends::own_read_str("icon_style", "line");
        self.home_layout = backends::own_read_str("home_layout", "stacked");
        self.show_details = backends::own_read_bool("show_details", false);
        self.mixed_hz_pin_enabled =
            mixed_hz::read_pin_fastest_enabled(&mixed_hz::default_config_dir());
        nfua_common_rs::i18n::reload_active_locale();
        self.active_locale = lang_picker::active_locale();
        self.a11y_cfg = a11y_page::load_config();
        self.a11y_orca_installed = a11y_page::is_orca_installed();
        if self.mode == ViewMode::ClassicSystem {
            self.bench = sysdata::load_bench_elo();
        }
        if matches!(
            self.mode,
            ViewMode::Page("language" | "keyboard-layouts" | "region" | "region-formats" | "dateandtime")
        ) && self
            .async_data
            .lock()
            .ok()
            .is_some_and(|g| g.timelang_started)
        {
            self.refresh_live_async("timelang");
        }
        if !self.search_text.is_empty() {
            self.update_search();
        }
        self.rebuild_page_items();
    }

    fn set_status(&mut self, msg: impl Into<String>, kind: BannerKind) {
        self.set_status_at(msg, kind, Instant::now());
    }

    fn set_status_at(&mut self, msg: impl Into<String>, kind: BannerKind, now: Instant) {
        let s = msg.into();
        self.status_banner = s.clone();
        self.status_banner_kind = Some(kind);
        self.status_banner_set_at = Some(now);
        self.status_banner_last_seen = s;
    }

    fn clear_status(&mut self) {
        self.status_banner.clear();
        self.status_banner_kind = None;
        self.status_banner_set_at = None;
        self.status_banner_last_seen.clear();
        self.update_check_pending = false;
    }

    fn effective_banner_kind(&self) -> BannerKind {
        if let Some(k) = self.status_banner_kind {
            return k;
        }
        if render::status_is_error(&self.status_banner) {
            BannerKind::Error
        } else if self.status_banner.starts_with("Dry-run:")
            || self.status_banner.starts_with("Dry run:")
        {
            BannerKind::Info
        } else {
            BannerKind::Success
        }
    }

    fn sync_status_banner_timer(&mut self, now: Instant) {
        if self.status_banner != self.status_banner_last_seen {
            self.status_banner_last_seen = self.status_banner.clone();
            self.status_banner_kind = None;
            self.status_banner_set_at = (!self.status_banner.is_empty()).then_some(now);
        }
    }

    fn tick_status_banner(&mut self, now: Instant) -> bool {
        self.sync_status_banner_timer(now);
        if self.status_banner.is_empty() || self.update_check_pending {
            return false;
        }
        if self.effective_banner_kind() == BannerKind::Error {
            return false;
        }
        if let Some(at) = self.status_banner_set_at {
            if now.saturating_duration_since(at) >= STATUS_BANNER_TTL {
                self.clear_status();
                return true;
            }
        }
        false
    }

    fn status_banner_remaining_ms(&self, now: Instant) -> Option<i32> {
        if self.status_banner.is_empty() || self.update_check_pending {
            return None;
        }
        if self.effective_banner_kind() == BannerKind::Error {
            return None;
        }
        let at = self.status_banner_set_at?;
        let elapsed = now.saturating_duration_since(at);
        let rem = STATUS_BANNER_TTL.saturating_sub(elapsed);
        Some(rem.as_millis().min(i32::MAX as u128) as i32)
    }

    fn poll_async_completions(&mut self, now: Instant) -> bool {
        let (orca_stage, orca_result) = self
            .async_data
            .lock()
            .map(|mut g| (g.orca_stage.take(), g.orca_result.take()))
            .unwrap_or_default();
        let mut changed = false;
        if let Some(stage) = orca_stage {
            self.set_status_at(a11y_page::orca_stage_text(stage), BannerKind::Info, now);
            changed = true;
        }
        if let Some(res) = orca_result {
            self.a11y_orca_installed = a11y_page::is_orca_installed();
            match a11y_page::orca_result_text(&res) {
                Some((true, msg)) => self.set_status_at(msg, BannerKind::Success, now),
                Some((false, msg)) => self.set_status_at(msg, BannerKind::Error, now),
                // The password dialog was closed: drop the "waiting" text, say nothing else.
                None => {
                    self.status_banner.clear();
                    self.status_banner_kind = None;
                    self.status_banner_set_at = None;
                    self.status_banner_last_seen.clear();
                }
            }
            changed = true;
        }
        let (lp_stage, lp_result) = self
            .async_data
            .lock()
            .map(|mut g| (g.lang_pack_stage.take(), g.lang_pack_result.take()))
            .unwrap_or_default();
        if let Some(stage) = lp_stage {
            self.set_status_at(lang_picker::extra_pack_stage_text(stage), BannerKind::Info, now);
            changed = true;
        }
        if let Some(res) = lp_result {
            match lang_picker::extra_pack_result_text(&res) {
                Some((true, msg)) => self.set_status_at(msg, BannerKind::Success, now),
                Some((false, msg)) => self.set_status_at(msg, BannerKind::Error, now),
                // The password dialog was closed: drop the "waiting" text, say nothing else.
                None => {
                    self.status_banner.clear();
                    self.status_banner_kind = None;
                    self.status_banner_set_at = None;
                    self.status_banner_last_seen.clear();
                }
            }
            changed = true;
        }
        let done = self
            .async_data
            .lock()
            .ok()
            .and_then(|mut g| g.update_check_done.take());
        if let Some(pending) = done {
            if self.update_check_pending {
                self.update_check_pending = false;
                if pending == 0 {
                    self.set_status_at("You're up to date", BannerKind::Success, now);
                } else if pending == 1 {
                    self.set_status_at("1 update available", BannerKind::Info, now);
                } else {
                    self.set_status_at(format!("{pending} updates available"), BannerKind::Info, now);
                }
                return true;
            }
        }
        changed
    }

    fn trigger_update_recheck(&mut self) {
        if backends::is_sandboxed() {
            self.update_check_pending = false;
            self.set_status("Dry-run: would check for updates", BannerKind::Info);
        } else {
            self.update_check_pending = true;
            self.set_status("Checking for updates…", BannerKind::Info);
        }
        let ad = Arc::clone(&self.async_data);
        let wake_w = self.wake_w;
        std::thread::spawn(move || {
            let _ = sys_backends::run_update_check_now();
            let up = sysdata::load_update_status();
            let ua = sys_backends::load_update_auto_state();
            if let Ok(mut g) = ad.lock() {
                let pending = up.pending_updates;
                g.updates = Some(up);
                g.update_auto = Some(ua);
                g.update_check_done = Some(pending);
            }
            wake_fd(wake_w);
        });
    }

    fn refresh_live_async(&self, kind: &'static str) {
        let ad = Arc::clone(&self.async_data);
        let wake_w = self.wake_w;
        std::thread::spawn(move || {
            match kind {
                "mouse" => {
                    let ms = sys_backends::load_mouse_state();
                    if let Ok(mut g) = ad.lock() {
                        g.mouse_state = Some(ms);
                    }
                }
                "cursor" => {
                    let cp = mouseprops::CursorPick::load();
                    if let Ok(mut g) = ad.lock() {
                        g.cursor_pick = Some(cp);
                    }
                }
                "sound" => {
                    let ss = sys_backends::load_sound_state();
                    if let Ok(mut g) = ad.lock() {
                        g.sound_state = Some(ss);
                    }
                }
                "update_auto" => {
                    let ua = sys_backends::load_update_auto_state();
                    if let Ok(mut g) = ad.lock() {
                        g.update_auto = Some(ua);
                    }
                }
                "usb" => {
                    let ut = usb_topology::load();
                    if let Ok(mut g) = ad.lock() {
                        g.usb_topology = Some(ut);
                    }
                }
                "framepace" => {
                    let fp = framepace::load();
                    if let Ok(mut g) = ad.lock() {
                        g.framepace = Some(fp);
                    }
                }
                "vfx" => {
                    let vs = sys_backends::load_visual_effects();
                    if let Ok(mut g) = ad.lock() {
                        g.vfx_state = Some(vs);
                    }
                }
                "a11y_kb" => {
                    let ak = sys_backends::load_a11y_keyboard();
                    if let Ok(mut g) = ad.lock() {
                        g.a11y_kb_state = Some(ak);
                    }
                }
                "gpu_power" => {
                    let gp = sys_backends::load_gpu_power_limit();
                    if let Ok(mut g) = ad.lock() {
                        g.gpu_power = gp;
                    }
                }
                "gpu_clocks" => {
                    let gc = gpu_clocks::load();
                    if let Ok(mut g) = ad.lock() {
                        g.gpu_clocks = gc;
                    }
                }
                "gpu_tuning" => load_gpu_tuning_into(&ad),
                "gpu_drivers" => {
                    let gd = gpu_drivers::load_state();
                    if let Ok(mut g) = ad.lock() {
                        g.gpu_drivers = Some(gd);
                    }
                }
                "cpu_clocks" => {
                    let cc = cpu_clocks::load();
                    if let Ok(mut g) = ad.lock() {
                        g.cpu_clocks = Some(cc);
                    }
                }
                "battery" => {
                    let bs = sys_backends::load_battery_state();
                    if let Ok(mut g) = ad.lock() {
                        g.battery_state = Some(bs);
                    }
                }
                "laptop" => {
                    let ls = sys_backends::load_laptop_state();
                    if let Ok(mut g) = ad.lock() {
                        g.laptop_state = Some(ls);
                    }
                }
                "mitigations" => {
                    let mit = sys_backends::load_mitigations_state();
                    if let Ok(mut g) = ad.lock() {
                        g.mitigations = Some(mit);
                    }
                }
                "accounts" => {
                    let acc = sys_backends::load_accounts_state();
                    if let Ok(mut g) = ad.lock() {
                        g.accounts_state = Some(acc);
                    }
                }
                "timelang" => {
                    let tl = sys_backends::load_timelang_state();
                    if let Ok(mut g) = ad.lock() {
                        g.timelang_state = Some(tl);
                    }
                }
                "defaultapps" => {
                    let da = sys_backends::load_default_apps();
                    if let Ok(mut g) = ad.lock() {
                        g.default_apps = Some(da);
                    }
                }
                "touchpad" => {
                    let tp = sys_backends::load_touchpad_state();
                    if let Ok(mut g) = ad.lock() {
                        g.touchpad_state = Some(tp);
                    }
                }
                _ => {}
            }
            wake_fd(wake_w);
        });
    }

    /// Apply the picked mode of the selected output and the picked scales.
    fn apply_display_choice(&mut self) {
        // Read afresh: the way back must lead to what is on the screen now, not when the page opened.
        let info = AdvancedDisplayInfo::collect();
        let (now, current_mode) = monitors_with_scales(&info);
        let mode = self.adv_sel_mixed.unwrap_or(current_mode);
        let out = self
            .adv_sel_output
            .as_deref()
            .and_then(|n| info.outputs.iter().find(|o| o.output == n))
            .or_else(|| info.outputs.iter().find(|o| o.current.is_some()))
            .or_else(|| info.outputs.first());
        let Some(o) = out else { return };
        let Some((w, h)) = self.adv_sel_res.or_else(|| o.current.as_ref().map(|c| (c.w, c.h))) else {
            return;
        };
        let rates = o.offered_rates(w, h, info.exact_xrandr_rates());
        let as_now = o.current.as_ref().filter(|c| (c.w, c.h) == (w, h)).map(|c| c.rate);
        let close = |want: Option<f64>| want.and_then(|r| rates.iter().copied().find(|c| (c - r).abs() < 0.06));
        let Some(rate) = close(self.adv_sel_rate).or_else(|| close(as_now)).or_else(|| rates.first().copied()) else {
            return;
        };

        let mut want = now.clone();
        for m in &mut want {
            if m.output == o.output {
                (m.w, m.h, m.rate) = (w, h, rate);
            }
            m.scale = self.adv_sel_scales.get(&m.output).copied().unwrap_or(m.scale);
        }
        let mixed = display_scales::mixed_possible(&now);
        // Native mode and only scales changed: no mode switch, nothing on the screen re-syncs. The WM
        // redraws the frames and tells per-monitor apps their new scale at once.
        if mixed && mode == ScaleMode::Native && display_scales::scale_only(&want, &now) {
            self.adv_mode_msg = match keep_scales(&info.outputs, &want, mode) {
                Ok(()) => "Applied. Window frames and NFUA apps changed size right away; other apps change after you sign out.".into(),
                Err(e) => format!("Scales not saved: {e}"),
            };
            self.display_choice_done();
            return;
        }
        // Duplicated displays stay on top of each other; single-monitor mode changes also require
        // the 15-second live RandR Keep/Revert confirmation before saving or syncing Xorg.
        let arrange = !display_layout::duplicated(&now) && (now.len() > 1 || now.iter().any(Monitor::scaled));
        let result = if arrange {
            display_layout::plan_in(&want, mode).and_then(|want| {
                display_layout::apply(&info, &want, &now, &mut display_layout::live_run, Instant::now())
            })
        } else {
            for m in want.iter_mut().filter(|m| m.output == o.output) {
                m.fit_native();
            }
            display_layout::apply(&info, &want, &now, &mut display_layout::live_run, Instant::now())
        };
        match result {
            Ok(Some(p)) => {
                self.open_dropdown = None;
                self.display_secs = p.seconds_left(Instant::now());
                self.display_pending = Some(p);
                self.display_pending_mode = mixed.then_some(mode);
            }
            Ok(None) => {
                // Nothing to switch on the screen, but the mode or a scale may be new.
                if mixed && (mode != current_mode || want.iter().zip(&now).any(|(a, b)| a.scale != b.scale)) {
                    if let Err(e) = keep_scales(&info.outputs, &want, mode) {
                        self.adv_mode_msg = format!("Scales not saved: {e}");
                    }
                }
                self.display_choice_done();
            }
            Err(e) => self.adv_mode_msg = e,
        }
    }

    /// The one scale for everything was changed: keep it next to the display mode too.
    fn save_scale_with_mode(&mut self) {
        let shown = self.async_data.lock().ok().and_then(|g| g.adv_display.clone());
        let Some(info) = shown.filter(|_| display_layout::refusal().is_none()) else { return };
        let now = display_layout::active_monitors(&info.outputs, display_layout::session_scale());
        if let Err(e) = display_layout::save(&display_layout::mode_file(), &info.backend, &now) {
            self.status_banner = format!("Display settings not saved: {e}");
        }
    }

    fn display_choice_done(&mut self) {
        self.adv_sel_res = None;
        self.adv_sel_rate = None;
        self.adv_sel_scales.clear();
        self.adv_sel_mixed = None;
        self.trigger_adv_display_refresh();
    }

    /// Answer "Keep these display settings?".
    fn finish_display(&mut self, keep: bool) {
        let Some(p) = self.display_pending.take() else { return };
        let mode = self.display_pending_mode.take();
        self.adv_mode_msg = if keep {
            let what = display_layout::describe(&p.monitors);
            let outputs = self.async_data.lock().ok().and_then(|g| g.adv_display.as_ref().map(|i| i.outputs.clone()));
            let scales = || match mode {
                Some(mode) => keep_scales(&outputs.unwrap_or_default(), &p.monitors, mode),
                None => Ok(()),
            };
            match p.keep(&display_layout::mode_file()).and_then(display_layout::set_session_scale).and_then(|()| scales()) {
                // User-space display-mode.json persists across sign-ins automatically via
                // nfua-session (--apply-display-mode), so routine Hz/resolution/scale changes
                // never interrupt the user with a root Polkit/Xorg password prompt.
                // Explicit boot-time Xorg sync remains available via `--sync-display-xorg`.
                Ok(()) if mode.is_some() => {
                    format!("Applied {what}. Apps that are not per-monitor yet resize after you sign out.")
                }
                Ok(()) => format!("Applied {what}. Sign out and back in to resize apps that are open."),
                Err(e) => format!("Applied {what}, but not saved: {e}"),
            }
        } else {
            match p.revert(&mut display_layout::live_run) {
                Ok(()) => "The previous display settings are back.".into(),
                Err(e) => format!("The previous display settings could not be restored: {e}"),
            }
        };
        self.display_choice_done();
    }

    /// Count down. `true` when something has to be drawn.
    fn tick_display(&mut self, now: Instant) -> bool {
        // What the background Xorg sync found out, shown under the mode it belongs to.
        let noted = display_layout::take_xorg_note().map(|note| {
            self.adv_mode_msg = if self.adv_mode_msg.is_empty() { note } else { format!("{} {note}", self.adv_mode_msg) };
        });
        if noted.is_some() && self.display_pending.is_none() {
            return true;
        }
        let Some(left) = self.display_pending.as_ref().map(|p| p.seconds_left(now)) else {
            return false;
        };
        if left == 0 {
            self.finish_display(false);
            return true;
        }
        std::mem::replace(&mut self.display_secs, left) != left
    }

    fn trigger_adv_display_refresh(&mut self) {
        // The scale choice comes back when only one monitor is left.
        self.rebuild_page_items();
        if let Ok(mut g) = self.async_data.lock() {
            g.adv_display_started = true;
            g.adv_display_loading = true;
        }
        let ad = Arc::clone(&self.async_data);
        let wake_w = self.wake_w;
        std::thread::spawn(move || {
            let info = AdvancedDisplayInfo::collect();
            let outs = mixed_hz::from_display_outputs(&info.outputs);
            let cfg_dir = mixed_hz::default_config_dir();
            let pin_on = mixed_hz::read_pin_fastest_enabled(&cfg_dir);
            let _ = mixed_hz::persist_sync_dropin_at(&cfg_dir, &outs, pin_on);
            let sync_status = mixed_hz::describe_display_sync_line(&outs, &cfg_dir);
            if let Ok(mut g) = ad.lock() {
                g.adv_display = Some(info);
                g.adv_display_loading = false;
                g.mixed_hz_sync_status = Some(sync_status);
            }
            wake_fd(wake_w);
        });
    }

    fn update_search(&mut self) {
        self.ensure_hw();
        self.search_hits = catalog::search_catalog_in(&self.active_locale, &self.search_text, &self.hw, 10);
        self.search_sel = 0;
    }

    fn search_char_len(&self) -> usize {
        self.search_text.chars().count()
    }

    fn search_sel_range(&self) -> Option<(usize, usize)> {
        let n = self.search_char_len();
        let cur = self.search_cursor.min(n);
        if let Some(a) = self.search_sel_anchor {
            let a = a.min(n);
            if a != cur {
                return Some((a.min(cur), a.max(cur)));
            }
        }
        if self.search_all && n > 0 {
            return Some((0, n));
        }
        None
    }

    fn sync_search_all(&mut self) {
        let n = self.search_char_len();
        self.search_cursor = self.search_cursor.min(n);
        if let Some(a) = self.search_sel_anchor {
            let a = a.min(n);
            if a == self.search_cursor && !self.search_dragging {
                self.search_sel_anchor = None;
            } else {
                self.search_sel_anchor = Some(a);
            }
        }
        self.search_all = n > 0 && self.search_sel_range() == Some((0, n));
    }

    fn search_selected_text(&self) -> Option<String> {
        let (lo, hi) = self.search_sel_range()?;
        let lo_b = char_to_byte(&self.search_text, lo);
        let hi_b = char_to_byte(&self.search_text, hi);
        Some(self.search_text[lo_b..hi_b].to_string())
    }

    fn search_delete_selection(&mut self) -> bool {
        let Some((lo, hi)) = self.search_sel_range() else {
            return false;
        };
        let lo_b = char_to_byte(&self.search_text, lo);
        let hi_b = char_to_byte(&self.search_text, hi);
        self.search_text.replace_range(lo_b..hi_b, "");
        self.search_cursor = lo;
        self.search_sel_anchor = None;
        self.search_all = false;
        true
    }

    fn search_insert_str(&mut self, ins: &str) {
        self.search_delete_selection();
        let n = self.search_char_len();
        let cur = self.search_cursor.min(n);
        let b = char_to_byte(&self.search_text, cur);
        self.search_text.insert_str(b, ins);
        self.search_cursor = cur + ins.chars().count();
        self.search_sel_anchor = None;
        self.search_all = false;
        self.update_search();
    }

    fn search_backspace(&mut self) {
        if self.search_delete_selection() {
            self.update_search();
            return;
        }
        let n = self.search_char_len();
        let cur = self.search_cursor.min(n);
        if cur > 0 {
            let lo_b = char_to_byte(&self.search_text, cur - 1);
            let hi_b = char_to_byte(&self.search_text, cur);
            self.search_text.replace_range(lo_b..hi_b, "");
            self.search_cursor = cur - 1;
            self.search_sel_anchor = None;
            self.search_all = false;
            self.update_search();
        }
    }

    fn search_delete_forward(&mut self) {
        if self.search_delete_selection() {
            self.update_search();
            return;
        }
        let n = self.search_char_len();
        let cur = self.search_cursor.min(n);
        if cur < n {
            let lo_b = char_to_byte(&self.search_text, cur);
            let hi_b = char_to_byte(&self.search_text, cur + 1);
            self.search_text.replace_range(lo_b..hi_b, "");
            self.search_cursor = cur;
            self.search_sel_anchor = None;
            self.search_all = false;
            self.update_search();
        }
    }

    fn search_move_left(&mut self, shift: bool) {
        let n = self.search_char_len();
        let cur = self.search_cursor.min(n);
        if shift {
            if self.search_sel_anchor.is_none() {
                self.search_sel_anchor = Some(if self.search_all && n > 0 { 0 } else { cur });
            }
            self.search_cursor = cur.saturating_sub(1);
            self.sync_search_all();
        } else {
            if let Some((lo, _)) = self.search_sel_range() {
                self.search_cursor = lo;
            } else {
                self.search_cursor = cur.saturating_sub(1);
            }
            self.search_sel_anchor = None;
            self.search_all = false;
        }
    }

    fn search_move_right(&mut self, shift: bool) {
        let n = self.search_char_len();
        let cur = self.search_cursor.min(n);
        if shift {
            if self.search_sel_anchor.is_none() {
                self.search_sel_anchor = Some(if self.search_all && n > 0 { 0 } else { cur });
            }
            self.search_cursor = (cur + 1).min(n);
            self.sync_search_all();
        } else {
            if let Some((_, hi)) = self.search_sel_range() {
                self.search_cursor = hi;
            } else {
                self.search_cursor = (cur + 1).min(n);
            }
            self.search_sel_anchor = None;
            self.search_all = false;
        }
    }

    fn search_move_home(&mut self, shift: bool) {
        let n = self.search_char_len();
        let cur = self.search_cursor.min(n);
        if shift {
            if self.search_sel_anchor.is_none() {
                self.search_sel_anchor = Some(if self.search_all && n > 0 { n } else { cur });
            }
            self.search_cursor = 0;
            self.sync_search_all();
        } else {
            self.search_cursor = 0;
            self.search_sel_anchor = None;
            self.search_all = false;
        }
    }

    fn search_move_end(&mut self, shift: bool) {
        let n = self.search_char_len();
        let cur = self.search_cursor.min(n);
        if shift {
            if self.search_sel_anchor.is_none() {
                self.search_sel_anchor = Some(if self.search_all && n > 0 { 0 } else { cur });
            }
            self.search_cursor = n;
            self.sync_search_all();
        } else {
            self.search_cursor = n;
            self.search_sel_anchor = None;
            self.search_all = false;
        }
    }

    fn search_select_all(&mut self) {
        let n = self.search_char_len();
        self.search_cursor = n;
        self.search_sel_anchor = (n > 0).then_some(0);
        self.search_all = n > 0;
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_search_press(
        &mut self,
        layout: &FrameLayout,
        mx: i32,
        my: i32,
        shift: bool,
        now: Instant,
        text: &mut TextEngine,
        scale: f32,
    ) {
        let max_dist = ((6.0 * scale).round() as i32).max(6);
        let same_spot = (mx - self.search_last_click_pos.0).abs() <= max_dist
            && (my - self.search_last_click_pos.1).abs() <= max_dist;
        let rapid = self
            .search_last_click_at
            .is_some_and(|t| now.saturating_duration_since(t) <= MULTI_CLICK_WINDOW);
        let click_count = if rapid && same_spot {
            match self.search_click_count {
                1 => 2,
                2 => 3,
                _ => 1,
            }
        } else {
            1
        };
        self.search_last_click_at = Some(now);
        self.search_last_click_pos = (mx, my);
        self.search_click_count = click_count;

        self.search_focused = false;
        self.search_dragging = false;
        self.focused_slider = None;
        self.dragging_slider = None;
        let idx = layout
            .search_box
            .map(|g| text_char_index_at_x(text, &self.search_text, mx - g.text_x, g.font_px, scale))
            .unwrap_or_else(|| self.search_char_len());

        self.search_focused = true;
        self.focused_slider = None;
        self.dragging_slider = None;
        self.focused_text_key = None;
        self.focused_text_all = false;
        self.focused_text_cursor = 0;
        self.focused_text_sel_anchor = None;
        self.focused_text_dragging = false;
        match click_count {
            2 => {
                let (lo, hi) = word_bounds_at(&self.search_text, idx);
                self.search_sel_anchor = (lo != hi).then_some(lo);
                self.search_cursor = hi;
                self.search_dragging = false;
                self.sync_search_all();
            }
            3 => {
                self.search_dragging = false;
                self.search_select_all();
            }
            _ => {
                if shift {
                    let n = self.search_char_len();
                    let cur = self.search_cursor.min(n);
                    if self.search_sel_anchor.is_none() {
                        self.search_sel_anchor = Some(cur);
                    }
                    self.search_cursor = idx;
                    self.search_dragging = true;
                    self.sync_search_all();
                } else {
                    self.search_cursor = idx;
                    self.search_sel_anchor = Some(idx);
                    self.search_dragging = true;
                    self.search_all = false;
                }
            }
        }
    }

    fn handle_search_drag(
        &mut self,
        layout: &FrameLayout,
        mx: i32,
        text: &mut TextEngine,
        scale: f32,
    ) -> bool {
        if !self.search_dragging {
            return false;
        }
        let Some(g) = layout.search_box else {
            return false;
        };
        let idx = text_char_index_at_x(text, &self.search_text, mx - g.text_x, g.font_px, scale);
        if idx != self.search_cursor {
            self.search_cursor = idx;
            self.sync_search_all();
            return true;
        }
        false
    }

    fn search_move_word(&mut self, dir: i32, shift: bool) {
        let n = self.search_char_len();
        let cur = self.search_cursor.min(n);
        let next = if dir < 0 {
            word_prev_boundary(&self.search_text, cur)
        } else {
            word_next_boundary(&self.search_text, cur)
        };
        if shift {
            if self.search_sel_anchor.is_none() {
                self.search_sel_anchor = Some(if self.search_all && n > 0 {
                    if next == 0 { n } else { 0 }
                } else {
                    cur
                });
            }
            self.search_cursor = next;
            self.sync_search_all();
        } else {
            self.search_cursor = next;
            self.search_sel_anchor = None;
            self.search_all = false;
        }
    }

    fn search_backspace_word(&mut self) {
        if self.search_delete_selection() {
            self.update_search();
            return;
        }
        let cur = self.search_cursor.min(self.search_char_len());
        let start = word_prev_boundary(&self.search_text, cur);
        if start < cur {
            let lo_b = char_to_byte(&self.search_text, start);
            let hi_b = char_to_byte(&self.search_text, cur);
            self.search_text.replace_range(lo_b..hi_b, "");
            self.search_cursor = start;
            self.search_sel_anchor = None;
            self.search_all = false;
            self.update_search();
        }
    }

    fn search_delete_word(&mut self) {
        if self.search_delete_selection() {
            self.update_search();
            return;
        }
        let n = self.search_char_len();
        let cur = self.search_cursor.min(n);
        let end = word_next_boundary(&self.search_text, cur);
        if end > cur {
            let lo_b = char_to_byte(&self.search_text, cur);
            let hi_b = char_to_byte(&self.search_text, end);
            self.search_text.replace_range(lo_b..hi_b, "");
            self.search_cursor = cur;
            self.search_sel_anchor = None;
            self.search_all = false;
            self.update_search();
        }
    }

    fn handle_search_release(&mut self) -> bool {
        if !self.search_dragging {
            return false;
        }
        self.search_dragging = false;
        if self.search_sel_anchor == Some(self.search_cursor) {
            self.search_sel_anchor = None;
        }
        self.sync_search_all();
        true
    }

    // ---- Secondary inline text field editing (`focused_text_buf`: ItemKind::Text & lang_search) ----

    fn focused_text_char_len(&self) -> usize {
        self.focused_text_buf.chars().count()
    }

    fn focused_text_sel_range(&self) -> Option<(usize, usize)> {
        let n = self.focused_text_char_len();
        let cur = self.focused_text_cursor.min(n);
        if let Some(a) = self.focused_text_sel_anchor {
            let a = a.min(n);
            if a != cur {
                return Some((a.min(cur), a.max(cur)));
            }
        }
        if self.focused_text_all && n > 0 {
            return Some((0, n));
        }
        None
    }

    fn sync_focused_text_all(&mut self) {
        let n = self.focused_text_char_len();
        self.focused_text_cursor = self.focused_text_cursor.min(n);
        if let Some(a) = self.focused_text_sel_anchor {
            let a = a.min(n);
            if a == self.focused_text_cursor && !self.focused_text_dragging {
                self.focused_text_sel_anchor = None;
            } else {
                self.focused_text_sel_anchor = Some(a);
            }
        }
        self.focused_text_all = n > 0 && self.focused_text_sel_range() == Some((0, n));
    }

    fn sync_focused_text_side_effects(&mut self) {
        if self.focused_text_key.as_deref() == Some("lang_search") {
            self.lang_query = self.focused_text_buf.clone();
            self.lang_scroll = 0;
        } else if let Some(k) = self.focused_text_key.clone() {
            if k.starts_with("net_field:") {
                self.net_ui.set_field_value(&k, self.focused_text_buf.clone());
            }
        }
    }

    fn focused_text_selected_text(&self) -> Option<String> {
        let (lo, hi) = self.focused_text_sel_range()?;
        let lo_b = char_to_byte(&self.focused_text_buf, lo);
        let hi_b = char_to_byte(&self.focused_text_buf, hi);
        Some(self.focused_text_buf[lo_b..hi_b].to_string())
    }

    fn focused_text_delete_selection(&mut self) -> bool {
        let Some((lo, hi)) = self.focused_text_sel_range() else {
            return false;
        };
        let lo_b = char_to_byte(&self.focused_text_buf, lo);
        let hi_b = char_to_byte(&self.focused_text_buf, hi);
        self.focused_text_buf.replace_range(lo_b..hi_b, "");
        self.focused_text_cursor = lo;
        self.focused_text_sel_anchor = None;
        self.focused_text_all = false;
        true
    }

    fn focused_text_insert_str(&mut self, ins: &str) {
        self.focused_text_delete_selection();
        let n = self.focused_text_char_len();
        let cur = self.focused_text_cursor.min(n);
        let b = char_to_byte(&self.focused_text_buf, cur);
        self.focused_text_buf.insert_str(b, ins);
        self.focused_text_cursor = cur + ins.chars().count();
        self.focused_text_sel_anchor = None;
        self.focused_text_all = false;
        self.sync_focused_text_side_effects();
    }

    fn focused_text_backspace(&mut self) {
        if self.focused_text_delete_selection() {
            self.sync_focused_text_side_effects();
            return;
        }
        let n = self.focused_text_char_len();
        let cur = self.focused_text_cursor.min(n);
        if cur > 0 {
            let lo_b = char_to_byte(&self.focused_text_buf, cur - 1);
            let hi_b = char_to_byte(&self.focused_text_buf, cur);
            self.focused_text_buf.replace_range(lo_b..hi_b, "");
            self.focused_text_cursor = cur - 1;
            self.focused_text_sel_anchor = None;
            self.focused_text_all = false;
            self.sync_focused_text_side_effects();
        }
    }

    fn focused_text_backspace_word(&mut self) {
        if self.focused_text_delete_selection() {
            self.sync_focused_text_side_effects();
            return;
        }
        let cur = self.focused_text_cursor.min(self.focused_text_char_len());
        let start = word_prev_boundary(&self.focused_text_buf, cur);
        if start < cur {
            let lo_b = char_to_byte(&self.focused_text_buf, start);
            let hi_b = char_to_byte(&self.focused_text_buf, cur);
            self.focused_text_buf.replace_range(lo_b..hi_b, "");
            self.focused_text_cursor = start;
            self.focused_text_sel_anchor = None;
            self.focused_text_all = false;
            self.sync_focused_text_side_effects();
        }
    }

    fn focused_text_delete_forward(&mut self) {
        if self.focused_text_delete_selection() {
            self.sync_focused_text_side_effects();
            return;
        }
        let n = self.focused_text_char_len();
        let cur = self.focused_text_cursor.min(n);
        if cur < n {
            let lo_b = char_to_byte(&self.focused_text_buf, cur);
            let hi_b = char_to_byte(&self.focused_text_buf, cur + 1);
            self.focused_text_buf.replace_range(lo_b..hi_b, "");
            self.focused_text_cursor = cur;
            self.focused_text_sel_anchor = None;
            self.focused_text_all = false;
            self.sync_focused_text_side_effects();
        }
    }

    fn focused_text_delete_word(&mut self) {
        if self.focused_text_delete_selection() {
            self.sync_focused_text_side_effects();
            return;
        }
        let n = self.focused_text_char_len();
        let cur = self.focused_text_cursor.min(n);
        let end = word_next_boundary(&self.focused_text_buf, cur);
        if end > cur {
            let lo_b = char_to_byte(&self.focused_text_buf, cur);
            let hi_b = char_to_byte(&self.focused_text_buf, end);
            self.focused_text_buf.replace_range(lo_b..hi_b, "");
            self.focused_text_cursor = cur;
            self.focused_text_sel_anchor = None;
            self.focused_text_all = false;
            self.sync_focused_text_side_effects();
        }
    }

    fn focused_text_move_left(&mut self, shift: bool) {
        let n = self.focused_text_char_len();
        let cur = self.focused_text_cursor.min(n);
        if shift {
            if self.focused_text_sel_anchor.is_none() {
                self.focused_text_sel_anchor = Some(if self.focused_text_all && n > 0 { 0 } else { cur });
            }
            self.focused_text_cursor = cur.saturating_sub(1);
            self.sync_focused_text_all();
        } else {
            if let Some((lo, _)) = self.focused_text_sel_range() {
                self.focused_text_cursor = lo;
            } else {
                self.focused_text_cursor = cur.saturating_sub(1);
            }
            self.focused_text_sel_anchor = None;
            self.focused_text_all = false;
        }
    }

    fn focused_text_move_right(&mut self, shift: bool) {
        let n = self.focused_text_char_len();
        let cur = self.focused_text_cursor.min(n);
        if shift {
            if self.focused_text_sel_anchor.is_none() {
                self.focused_text_sel_anchor = Some(if self.focused_text_all && n > 0 { 0 } else { cur });
            }
            self.focused_text_cursor = (cur + 1).min(n);
            self.sync_focused_text_all();
        } else {
            if let Some((_, hi)) = self.focused_text_sel_range() {
                self.focused_text_cursor = hi;
            } else {
                self.focused_text_cursor = (cur + 1).min(n);
            }
            self.focused_text_sel_anchor = None;
            self.focused_text_all = false;
        }
    }

    fn focused_text_move_word(&mut self, dir: i32, shift: bool) {
        let n = self.focused_text_char_len();
        let cur = self.focused_text_cursor.min(n);
        let next = if dir < 0 {
            word_prev_boundary(&self.focused_text_buf, cur)
        } else {
            word_next_boundary(&self.focused_text_buf, cur)
        };
        if shift {
            if self.focused_text_sel_anchor.is_none() {
                self.focused_text_sel_anchor = Some(if self.focused_text_all && n > 0 {
                    if next == 0 { n } else { 0 }
                } else {
                    cur
                });
            }
            self.focused_text_cursor = next;
            self.sync_focused_text_all();
        } else {
            self.focused_text_cursor = next;
            self.focused_text_sel_anchor = None;
            self.focused_text_all = false;
        }
    }

    fn focused_text_move_home(&mut self, shift: bool) {
        let n = self.focused_text_char_len();
        let cur = self.focused_text_cursor.min(n);
        if shift {
            if self.focused_text_sel_anchor.is_none() {
                self.focused_text_sel_anchor = Some(if self.focused_text_all && n > 0 { n } else { cur });
            }
            self.focused_text_cursor = 0;
            self.sync_focused_text_all();
        } else {
            self.focused_text_cursor = 0;
            self.focused_text_sel_anchor = None;
            self.focused_text_all = false;
        }
    }

    fn focused_text_move_end(&mut self, shift: bool) {
        let n = self.focused_text_char_len();
        let cur = self.focused_text_cursor.min(n);
        if shift {
            if self.focused_text_sel_anchor.is_none() {
                self.focused_text_sel_anchor = Some(if self.focused_text_all && n > 0 { 0 } else { cur });
            }
            self.focused_text_cursor = n;
            self.sync_focused_text_all();
        } else {
            self.focused_text_cursor = n;
            self.focused_text_sel_anchor = None;
            self.focused_text_all = false;
        }
    }

    fn focused_text_select_all(&mut self) {
        let n = self.focused_text_char_len();
        self.focused_text_cursor = n;
        self.focused_text_sel_anchor = (n > 0).then_some(0);
        self.focused_text_all = n > 0;
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_focused_text_press(
        &mut self,
        layout: &FrameLayout,
        key: &str,
        mx: i32,
        my: i32,
        shift: bool,
        now: Instant,
        text: &mut TextEngine,
        scale: f32,
    ) {
        let max_dist = ((6.0 * scale).round() as i32).max(6);
        let same_spot = self.focused_text_last_click_key.as_deref() == Some(key)
            && (mx - self.focused_text_last_click_pos.0).abs() <= max_dist
            && (my - self.focused_text_last_click_pos.1).abs() <= max_dist;
        let rapid = self
            .focused_text_last_click_at
            .is_some_and(|t| now.saturating_duration_since(t) <= MULTI_CLICK_WINDOW);
        let click_count = if rapid && same_spot {
            match self.focused_text_click_count {
                1 => 2,
                2 => 3,
                _ => 1,
            }
        } else {
            1
        };
        self.focused_text_last_click_at = Some(now);
        self.focused_text_last_click_pos = (mx, my);
        self.focused_text_last_click_key = Some(key.to_string());
        self.focused_text_click_count = click_count;

        self.search_focused = false;
        self.search_dragging = false;
        self.focused_slider = None;
        self.dragging_slider = None;
        let idx = layout
            .text_box(key)
            .map(|g| text_char_index_at_x(text, &self.focused_text_buf, mx - g.text_x, g.font_px, scale))
            .unwrap_or_else(|| self.focused_text_char_len());

        match click_count {
            2 => {
                let (lo, hi) = word_bounds_at(&self.focused_text_buf, idx);
                self.focused_text_sel_anchor = (lo != hi).then_some(lo);
                self.focused_text_cursor = hi;
                self.focused_text_dragging = false;
                self.sync_focused_text_all();
            }
            3 => {
                self.focused_text_dragging = false;
                self.focused_text_select_all();
            }
            _ => {
                if shift {
                    let n = self.focused_text_char_len();
                    let cur = self.focused_text_cursor.min(n);
                    if self.focused_text_sel_anchor.is_none() {
                        self.focused_text_sel_anchor = Some(cur);
                    }
                    self.focused_text_cursor = idx;
                    self.focused_text_dragging = true;
                    self.sync_focused_text_all();
                } else {
                    self.focused_text_cursor = idx;
                    self.focused_text_sel_anchor = Some(idx);
                    self.focused_text_dragging = true;
                    self.focused_text_all = false;
                }
            }
        }
    }

    fn handle_focused_text_drag(
        &mut self,
        layout: &FrameLayout,
        mx: i32,
        text: &mut TextEngine,
        scale: f32,
    ) -> bool {
        if !self.focused_text_dragging {
            return false;
        }
        let Some(ref key) = self.focused_text_key else {
            return false;
        };
        let Some(g) = layout.text_box(key) else {
            return false;
        };
        let idx = text_char_index_at_x(text, &self.focused_text_buf, mx - g.text_x, g.font_px, scale);
        if idx != self.focused_text_cursor {
            self.focused_text_cursor = idx;
            self.sync_focused_text_all();
            return true;
        }
        false
    }

    fn handle_focused_text_release(&mut self) -> bool {
        if !self.focused_text_dragging {
            return false;
        }
        self.focused_text_dragging = false;
        if self.focused_text_sel_anchor == Some(self.focused_text_cursor) {
            self.focused_text_sel_anchor = None;
        }
        self.sync_focused_text_all();
        true
    }

    fn apply_theme_write(&mut self) {
        let sh = if self.shell_light { "light" } else { "dark" };
        let ap = if self.apps_light { "light" } else { "dark" };
        let _ = backends::write_shell_theme(sh, ap, &self.accent_hex);
    }

    fn apply_ui_style(&mut self, style: UiStyle) {
        self.ui_style = style;
        let _ = backends::write_ui_style(style);
    }

    fn apply_glass_config(&mut self, cfg: GlassConfig) {
        self.glass_cfg = cfg;
        let _ = backends::write_glass_config(cfg);
    }

    fn apply_modern_palette(&mut self, palette: ModernPaletteId) {
        self.modern_palette = palette;
        let _ = backends::write_modern_palette(palette);
    }

    fn own_settings_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("icon_style".into(), json!(self.icon_style));
        m.insert("home_layout".into(), json!(self.home_layout));
        m.insert("show_details".into(), json!(self.show_details));
        m.insert("ui_style".into(), json!(self.ui_style.as_str()));
        m.insert("modern_palette".into(), json!(self.modern_palette.as_str()));
        m.insert("glass_enabled".into(), json!(self.glass_cfg.glass_enabled));
        m.insert(
            "glass_strength".into(),
            json!(self.glass_cfg.glass_strength.as_str()),
        );
        m.insert(
            "glass_live_wallpaper".into(),
            json!(self.glass_cfg.glass_live_wallpaper.as_str()),
        );
        m
    }

    fn apply_own_key(&mut self, key: &str, val: &Value) -> Result<(), String> {
        match key {
            "icon_style" => {
                if let Some(s) = val.as_str() {
                    self.icon_style = s.to_string();
                    backends::own_write("icon_style", json!(s))?;
                }
            }
            "home_layout" => {
                if let Some(s) = val.as_str() {
                    self.home_layout = s.to_string();
                    backends::own_write("home_layout", json!(s))?;
                }
            }
            "show_details" => {
                if let Some(b) = val.as_bool() {
                    self.show_details = b;
                    backends::own_write("show_details", json!(b))?;
                }
            }
            "ui_style" => {
                if let Some(s) = val.as_str() {
                    let parsed = UiStyle::from_str_opt(s)
                        .ok_or_else(|| format!("ui_style: invalid value {s:?}"))?;
                    self.ui_style = parsed;
                    backends::write_ui_style(parsed)?;
                }
            }
            "modern_palette" => {
                if let Some(s) = val.as_str() {
                    let parsed = ModernPaletteId::from_str_opt(s)
                        .ok_or_else(|| format!("modern_palette: invalid value {s:?}"))?;
                    self.modern_palette = parsed;
                    backends::write_modern_palette(parsed)?;
                }
            }
            "glass_enabled" => {
                if let Some(b) = val.as_bool() {
                    self.glass_cfg.glass_enabled = b;
                    backends::write_glass_config(self.glass_cfg)?;
                }
            }
            "glass_strength" => {
                if let Some(s) = val.as_str() {
                    let parsed = GlassStrength::from_str_opt(s)
                        .ok_or_else(|| format!("glass_strength: invalid value {s:?}"))?;
                    self.glass_cfg.glass_strength = parsed;
                    backends::write_glass_config(self.glass_cfg)?;
                }
            }
            "glass_live_wallpaper" => {
                if let Some(s) = val.as_str() {
                    let parsed = GlassLiveMode::from_str_opt(s)
                        .ok_or_else(|| format!("glass_live_wallpaper: invalid value {s:?}"))?;
                    self.glass_cfg.glass_live_wallpaper = parsed;
                    backends::write_glass_config(self.glass_cfg)?;
                }
            }
            _ => return Err(format!("unknown key {key}")),
        }
        Ok(())
    }

    fn current_page_id_str(&self) -> &'static str {
        match self.mode {
            ViewMode::Home => "home",
            ViewMode::Page(p) => p,
            ViewMode::ClassicSystem => "system-classic",
            ViewMode::MouseProperties(_) => "mouse-properties",
        }
    }
}

fn apply_frames_colour(hex: &str) {
    let mut patch = Map::new();
    patch.insert("title_active".into(), json!(hex));
    patch.insert("title_follow_accent".into(), json!(false));
    let _ = config::merge_write(&backends::frames_cfg_path(), &patch, &[], true);
    backends::notify_frames();
}

fn apply_taskbar_colour(hex: &str) {
    let tb_path = sysdata::taskbar_cfg_path();
    let mut tb_patch = Map::new();
    tb_patch.insert("accent".into(), json!(true));
    tb_patch.insert("colors.accent".into(), json!(hex));
    let _ = config::merge_write(
        &tb_path,
        &tb_patch,
        &["colors.background", "colors.text"],
        true,
    );
    let tf = theme::theme_file();
    if tf.exists() {
        let _ = config::merge_write(&tf, &Map::new(), &["taskbar_bg"], true);
    }
    backends::run_detached("nfua-taskbar", &["--set", "accent=true"]);
    backends::run_detached("nfua-taskbar", &["--set", "colors.background=null"]);
    backends::run_detached("nfua-taskbar", &["--set", "colors.text=null"]);
    backends::run_detached_owned(
        "nfua-taskbar".into(),
        vec!["--set".into(), format!("colors.accent={hex}")],
    );
}

fn apply_live_wallpaper(wp: &str) {
    let dpath = sysdata::desktop_cfg_path();
    let mut patch = Map::new();
    patch.insert("wallpaper.live".into(), json!(wp));
    if wp == "off" {
        patch.insert("wallpaper_hue_shift".into(), json!("off"));
    }
    let _ = config::merge_write(&dpath, &patch, &[], true);
    backends::run_detached_owned(
        "nfua-desktop".into(),
        vec!["--set".into(), format!("wallpaper.live={wp}")],
    );
    if wp == "off" {
        backends::run_detached("nfua-desktop", &["--set", "wallpaper_hue_shift=off"]);
    }
}

/// Collect every config/state file path bound by a view (plus global shell theme/fonts & Settings' own config).
pub fn watched_paths_for_view(mode: ViewMode, page_items: &[PageItem]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut push = |p: PathBuf| {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    };

    // Always watch shell-wide theme, font smoothing, active locale, and Settings' own config
    push(theme::theme_file());
    push(theme::fonts_file());
    push(theme::font_roles_file());
    push(nfua_common_rs::i18n::locale_file());
    push(backends::own_cfg_path());

    // Every SettingBinding on the active page
    for item in page_items {
        match &item.kind {
            ItemKind::Toggle { binding }
            | ItemKind::Choice { binding, .. }
            | ItemKind::Slider { binding, .. }
            | ItemKind::Number { binding, .. }
            | ItemKind::Text { binding, .. } => push(binding.path()),
            _ => {}
        }
    }

    // Custom widgets that read config files directly without a SettingBinding
    match mode {
        ViewMode::Page("display") => {
            let cfg_dir = mixed_hz::default_config_dir();
            push(mixed_hz::sync_prefs_path(&cfg_dir));
            push(mixed_hz::dropin_path(&cfg_dir));
        }
        ViewMode::Page("language") => {
            push(nfua_common_rs::i18n::locale_file());
            push(sys_backends::keyboard_json_path());
            push(paths::shell_file("region.json"));
        }
        ViewMode::Page("background") => {
            push(sysdata::desktop_cfg_path());
        }
        ViewMode::Page("start") => {
            push(sysdata::startmenu_cfg_path());
        }
        ViewMode::Page("colours") => {
            push(sysdata::taskbar_cfg_path());
            push(backends::frames_cfg_path());
        }
        ViewMode::Page("a11y-vision") => {
            push(a11y_page::a11y_config_path());
        }
        ViewMode::ClassicSystem => {
            push(
                paths::xdg_base(XdgKind::Data)
                    .join("nfua")
                    .join("bench")
                    .join("history.json"),
            );
            push(backends::app_cfg_path("bench", "history.json"));
        }
        _ => {}
    }

    out
}

/// Live bidirectional config watcher combining Linux `inotify` (`FileWatcher`) with
/// `(mtime, size, inode)` signature snapshots so external edits from any NFUA app
/// refresh Settings immediately with zero idle CPU usage.
pub struct PageWatcher {
    mode: ViewMode,
    paths: Vec<PathBuf>,
    sigs: HashMap<PathBuf, Option<FileSig>>,
    watcher: Option<FileWatcher>,
}

impl PageWatcher {
    pub fn new(mode: ViewMode, page_items: &[PageItem]) -> Self {
        let paths = watched_paths_for_view(mode, page_items);
        let sigs = paths
            .iter()
            .map(|p| (p.clone(), config::signature(p)))
            .collect();
        // Only watch directories that already exist so we never create stray empty app dirs on browse!
        let existing_parent_paths: Vec<PathBuf> = paths
            .iter()
            .filter(|p| p.parent().is_some_and(Path::is_dir))
            .cloned()
            .collect();
        let watcher = if existing_parent_paths.is_empty() {
            None
        } else {
            FileWatcher::new(&existing_parent_paths).ok()
        };
        Self {
            mode,
            paths,
            sigs,
            watcher,
        }
    }

    pub fn fd(&self) -> i32 {
        self.watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1)
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Re-arm if the active view changed.
    pub fn sync_mode(&mut self, mode: ViewMode, page_items: &[PageItem]) {
        if self.mode != mode {
            *self = Self::new(mode, page_items);
        }
    }

    /// Record current on-disk signatures after Settings itself performs a write so we
    /// don't trigger a redundant extra repaint on our own write.
    pub fn snapshot_sigs(&mut self) {
        if let Some(ref mut w) = self.watcher {
            let _ = w.drain_changes();
        }
        for p in &self.paths {
            self.sigs.insert(p.clone(), config::signature(p));
        }
    }

    /// True when inotify sees every watched file (all parent folders exist and the watcher is up),
    /// so the stat() fallback in [`Self::poll_changed`] has nothing to catch between events.
    pub fn fully_covered(&self) -> bool {
        self.paths.is_empty()
            || (self.watcher.is_some() && self.paths.iter().all(|p| p.parent().is_some_and(Path::is_dir)))
    }

    /// Drain inotify events and check file signatures; returns `true` if any watched file changed on disk.
    pub fn poll_changed(&mut self) -> bool {
        let mut hit = false;
        if let Some(ref mut w) = self.watcher {
            if !w.drain_changes().is_empty() {
                hit = true;
            }
        }
        let mut sig_changed = false;
        let mut new_dir_appeared = false;
        for p in &self.paths {
            let now = config::signature(p);
            let prev = self.sigs.get(p).copied().flatten();
            if now != prev {
                self.sigs.insert(p.clone(), now);
                sig_changed = true;
                if prev.is_none() && now.is_some() {
                    new_dir_appeared = true;
                }
            }
        }
        if new_dir_appeared {
            let existing_parent_paths: Vec<PathBuf> = self
                .paths
                .iter()
                .filter(|p| p.parent().is_some_and(Path::is_dir))
                .cloned()
                .collect();
            if !existing_parent_paths.is_empty() {
                self.watcher = FileWatcher::new(&existing_parent_paths).ok();
            }
        }
        hit || sig_changed
    }
}

fn probe_randr_summary(conn: &RustConnection, root: Window) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(res) = randr::get_screen_resources_current(conn, root)
        .ok()
        .and_then(|c| c.reply().ok())
        .ok_or(())
    else {
        return vec![DISPLAYS_UNAVAILABLE.into()];
    };
    // Exact rate as xrandr shows it; modes with corrupt timings are left out, never guessed.
    let mode_hz: std::collections::HashMap<u32, f64> = res
        .modes
        .iter()
        .filter_map(|m| Some((m.id, nfua_common_rs::display_hz::mode_refresh_hz(m)?)))
        .collect();
    for &oid in &res.outputs {
        if let Ok(info) = randr::get_output_info(conn, oid, res.config_timestamp)
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        {
            if info.connection == RandrConnection::CONNECTED {
                let nm = String::from_utf8_lossy(&info.name);
                if info.crtc != 0 {
                    if let Ok(c) = randr::get_crtc_info(conn, info.crtc, res.config_timestamp)
                        .ok()
                        .and_then(|ck| ck.reply().ok())
                        .ok_or(())
                    {
                        out.push(randr_summary_line(&nm, c.width, c.height, mode_hz.get(&c.mode).copied()));
                        continue;
                    }
                }
                out.push(format!("{nm}: Connected"));
            }
        }
    }
    if out.is_empty() {
        out.push(DISPLAYS_UNAVAILABLE.into());
    }
    out
}

/// Value of a Number item after one `-`/`+` click: a fixed step, or the refresh-rate stops for
/// the custom live wallpaper cap.
fn number_step(key: &str, cur: i64, dir: i64, step: i64) -> i64 {
    if key == catalog::LIVE_FPS_CUSTOM_KEY {
        catalog::step_live_fps(cur, dir)
    } else {
        cur + dir * step
    }
}

/// Combos of the display mode widget that open a list (`choice:<key>`).
const ADV_DISPLAY_CHOICES: [&str; 5] = ["advdisp_output", "advdisp_res", "advdisp_rate", "advdisp_scale", "advdisp_mixed"];

/// The "Mixed scales" list under its combo, named in `loc`.
fn mixed_scales_dropdown(loc: &str, current: ScaleMode, h: &render::HitRect) -> OpenDropdown {
    OpenDropdown {
        key: "advdisp_mixed".into(),
        x: h.x,
        y: h.y + h.h,
        w: h.w,
        options: [ScaleMode::Native, ScaleMode::Uniform]
            .iter()
            .map(|m| (m.as_str().to_string(), l10n::tr_for(loc, render::mixed_scales_label(*m)).to_string()))
            .collect(),
        current: current.as_str().into(),
    }
}

/// Shown when RandR cannot describe any display (never a made-up mode).
const DISPLAYS_UNAVAILABLE: &str = "Not available";

/// `HDMI-0: 3840x2160 @ 144 Hz`, or just the size when the rate is unknown.
fn randr_summary_line(name: &str, w: u16, h: u16, hz: Option<f64>) -> String {
    match hz {
        Some(hz) => format!("{name}: {w}x{h} @ {hz:.0} Hz"),
        None => format!("{name}: {w}x{h}"),
    }
}

fn save_surface_png(surf: &ShmSurface, path: &Path) -> Result<(), String> {
    let w = surf.width();
    let h = surf.height();
    if w == 0 || h == 0 {
        return Err("empty surface".into());
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let src = surf.pixels();
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    for (s, d) in src.as_chunks::<4>().0.iter().zip(rgba.as_chunks_mut::<4>().0.iter_mut()) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
    }
    writer.write_image_data(&rgba).map_err(|e| e.to_string())
}

fn paint_state(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    assets: &mut SettingsAssets,
    st: &mut AppState,
    scale: f32,
) -> FrameLayout {
    let snap = st
        .async_data
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let monitors = match (st.mode, snap.adv_display.as_ref()) {
        (ViewMode::Page("display" | "advanced-display"), Some(info)) => monitors_with_scales(info),
        _ => (Vec::new(), ScaleMode::Native),
    };
    let (monitors, scale_mode) = monitors;
    let scale_mode = st.adv_sel_mixed.unwrap_or(scale_mode);
    if matches!(st.mode, ViewMode::Page("fonts")) {
        render::refresh_font_preview(&st.font_preview, text.mode());
    }
    // "Use HDR": read-only probe while the Display page is open, nothing at all otherwise.
    if matches!(st.mode, ViewMode::Page("display")) {
        let have = snap.adv_display.is_some();
        if st.hdr_probe.as_ref().is_none_or(|(had, _)| !had && have) {
            let outputs = snap.adv_display.as_ref().map(|i| i.outputs.as_slice()).unwrap_or_default();
            st.hdr_probe = Some((have, hdr_page::HdrProbe::collect(outputs)));
        }
    } else {
        st.hdr_probe = None;
    }
    let per_monitor = monitors.len() > 1 && !display_layout::duplicated(&monitors);
    if per_monitor {
        // Every monitor has its own scale then.
        st.page_items.retain(|i| i.key != "display.scale");
    }
    st.sync_status_banner_timer(Instant::now());
    let loc = l10n::view_locale(&st.active_locale);
    let banner_tr = l10n::translate_backend_message(loc, &st.status_banner);
    let banner_kind = Some(st.effective_banner_kind());
    let adv_msg_tr = l10n::translate_backend_message(loc, &st.adv_mode_msg);
    let gpu_res_tr = snap
        .gpu_clk_result
        .as_ref()
        .map(|(ok, m)| (*ok, l10n::translate_backend_message(loc, m).into_owned()));
    let cpu_res_tr = snap
        .cpu_result
        .as_ref()
        .map(|(ok, m)| (*ok, l10n::translate_backend_message(loc, m).into_owned()));
    if let Some(ref full) = snap.network_full {
        st.net_ui.sync_from_loaded(full);
    }
    let view = RenderView {
        mode: st.mode,
        shell_light: st.shell_light,
        apps_light: st.apps_light,
        custom_colour_mode: st.custom_colour_mode,
        ui_style: st.ui_style,
        corner_radius_lpx: st.corner_radius_lpx,
        focused_slider: st.focused_slider.as_deref(),
        glass_cfg: st.glass_cfg,
        modern_palette: st.modern_palette,
        accent_hex: &st.accent_hex,
        palette_target: &st.palette_target,
        icon_style: &st.icon_style,
        home_layout: &st.home_layout,
        show_details: st.show_details,
        search_text: &st.search_text,
        search_focused: st.search_focused,
        search_hits: &st.search_hits,
        search_sel: st.search_sel,
        hover_id: st.hover_id.as_deref(),
        armed_id: st.armed_hit.as_deref(),
        scroll_y: st.scroll_y,
        sidebar_scroll_y: st.sidebar_scroll_y,
        ensure_sidebar_active_visible: st.ensure_sidebar_active_visible,
        dragging_scrollbar: st.dragging_scrollbar.is_some(),
        dragging_sidebar_scrollbar: st.dragging_sidebar_scrollbar.is_some(),
        open_expanders: &st.open_expanders,
        show_update_history: st.show_update_history,
        show_font_details: st.show_font_details,
        status_banner: banner_tr.as_ref(),
        status_banner_kind: banner_kind,
        open_dropdown: st.open_dropdown.as_ref(),
        dropdown_scroll: st.dd_ui.scroll,
        dropdown_query: &st.dd_ui.query,
        dropdown_sel: st.dd_ui.sel,
        focused_text_key: st.focused_text_key.as_deref(),
        focused_text_buf: &st.focused_text_buf,
        focused_text_all: st.focused_text_all,
        focused_text_cursor: st.focused_text_cursor,
        focused_text_sel_anchor: st.focused_text_sel_anchor,
        search_all: st.search_all,
        search_cursor: st.search_cursor,
        search_sel_anchor: st.search_sel_anchor,
        hw: &st.hw,
        bench: &st.bench,
        drives: &snap.drives,
        randr_displays: &st.randr_displays,
        adv_display: snap.adv_display.as_ref(),
        adv_loading: snap.adv_display_loading,
        adv_sel_output: st.adv_sel_output.as_deref(),
        adv_sel_res: st.adv_sel_res,
        adv_sel_rate: st.adv_sel_rate,
        adv_mode_msg: adv_msg_tr.as_ref(),
        adv_sel_scales: &st.adv_sel_scales,
        monitors: if per_monitor { &monitors } else { &[] },
        scale_mode,
        hdr: st.hdr_probe.as_ref().map(|(_, p)| p),
        display_secs: st.display_pending.as_ref().map(|_| st.display_secs),
        updates: snap.updates.as_ref(),
        update_auto: snap.update_auto.as_ref(),
        apps_cache: snap.apps_cache.as_ref(),
        mouse_state: snap.mouse_state.as_ref(),
        cursor_pick: snap.cursor_pick.as_ref(),
        brightness: snap.brightness.as_ref(),
        gpu_power: snap.gpu_power.as_ref(),
        gpu_pl_draft: st.gpu_pl_draft,
        gpu_clocks: snap.gpu_clocks.as_ref(),
        gpu_clk_draft: st.gpu_clk_draft,
        gpu_clk_busy: snap.gpu_clk_busy,
        gpu_clk_result: gpu_res_tr.as_ref(),
        gpu_tuning: snap.gpu_tuning.as_ref(),
        gpu_drivers: snap.gpu_drivers.as_ref(),
        gpu_drv_busy: snap.gpu_drv_busy,
        gpu_drv_stage: snap.gpu_drv_stage,
        gpu_drv_result: snap.gpu_drv_result.as_ref(),
        gpu_drv_needs_reboot: snap.gpu_drv_needs_reboot,
        gpu_drv_confirm_legacy: st.gpu_drv_confirm_legacy.as_deref(),
        gpu_drv_open_pkg: st.gpu_drv_open_pkg.as_deref(),
        gpu_drv_prop_pkg: st.gpu_drv_prop_pkg.as_deref(),
        gpu_sel: st.gpu_sel,
        cpu_clocks: snap.cpu_clocks.as_ref(),
        cpu_draft: st.cpu_draft.as_ref(),
        cpu_busy: snap.cpu_busy,
        cpu_result: cpu_res_tr.as_ref(),
        sound_state: snap.sound_state.as_ref(),
        vfx_state: snap.vfx_state.as_ref(),
        a11y_kb_state: snap.a11y_kb_state.as_ref(),
        battery_state: snap.battery_state.as_ref(),
        laptop_state: snap.laptop_state.as_ref(),
        mitigations: snap.mitigations.as_ref(),
        mit_draft: st.mit_draft,
        mem_zram: snap.mem_zram.as_ref(),
        accounts_state: snap.accounts_state.as_ref(),
        timelang_state: snap.timelang_state.as_ref(),
        default_apps: snap.default_apps.as_deref(),
        network_state: snap.network_state.as_ref(),
        network_full: snap.network_full.as_ref(),
        net_ui: &st.net_ui,
        steam_shader: snap.steam_shader.as_ref(),
        gaming_status: snap.gaming_status.as_ref(),
        framepace: snap.framepace.as_ref(),
        touchpad_state: snap.touchpad_state.as_ref(),
        bluetooth_state: snap.bluetooth_state.as_ref(),
        notif_senders: snap.notif_senders.as_ref(),
        usb_topology: snap.usb_topology.as_ref(),
        font_lists: snap.font_lists.as_ref(),
        font_preview: Some(&st.font_preview),
        mixed_hz_pin_enabled: st.mixed_hz_pin_enabled,
        mixed_hz_sync_status: snap.mixed_hz_sync_status.as_ref(),
        lang_query: &st.lang_query,
        lang_draft: st.lang_draft.as_deref(),
        lang_scroll: st.lang_scroll,
        active_locale: &st.active_locale,
        a11y_cfg: st.a11y_cfg.clone(),
        a11y_orca_installed: st.a11y_orca_installed,
        a11y_orca_busy: snap.orca_busy,
        page_items: &st.page_items,
    };
    let layout = render::render_frame(surf, text, assets, &view, scale);
    st.max_scroll = layout.max_scroll;
    st.scroll_y = st.scroll_y.clamp(0, st.max_scroll);
    st.sidebar_max_scroll = layout.sidebar_max_scroll;
    st.sidebar_scroll_y = layout.sidebar_scroll_applied.clamp(0, st.sidebar_max_scroll);
    st.ensure_sidebar_active_visible = false;
    if let Some(g) = layout.dropdown.as_ref() {
        // Keep the stored offset equal to what is drawn so the next notch moves at once.
        st.dd_ui.scroll = g.first;
    }
    layout
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices().nth(char_idx).map(|(b, _)| b).unwrap_or(s.len())
}

/// Find the closest character boundary in `s` for a click `rel_x` pixels right of text origin.
pub fn text_char_index_at_x(
    text: &mut TextEngine,
    s: &str,
    rel_x: i32,
    font_px: f32,
    scale: f32,
) -> usize {
    if rel_x <= 0 || s.is_empty() {
        return 0;
    }
    let mut prev_w = 0;
    for (idx, (byte_idx, ch)) in s.char_indices().enumerate() {
        let next_byte = byte_idx + ch.len_utf8();
        let next_w = text.measure_width(&s[..next_byte], font_px, scale, FontRole::UiRegular);
        if rel_x < (prev_w + next_w) / 2 {
            return idx;
        }
        prev_w = next_w;
    }
    s.chars().count()
}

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

/// Previous word boundary before `char_idx` (for Ctrl+Left / Ctrl+Backspace).
pub fn word_prev_boundary(s: &str, char_idx: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut target = char_idx.min(chars.len());
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    while target > 0 && chars[target - 1].is_whitespace() {
        target -= 1;
    }
    if target > 0 {
        let start_word = is_word(chars[target - 1]);
        while target > 0 && !chars[target - 1].is_whitespace() && is_word(chars[target - 1]) == start_word {
            target -= 1;
        }
    }
    target
}

/// Next word boundary after `char_idx` (for Ctrl+Right / Ctrl+Delete).
pub fn word_next_boundary(s: &str, char_idx: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut target = char_idx.min(n);
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    while target < n && chars[target].is_whitespace() {
        target += 1;
    }
    if target < n {
        let start_word = is_word(chars[target]);
        while target < n && !chars[target].is_whitespace() && is_word(chars[target]) == start_word {
            target += 1;
        }
    }
    target
}

/// Build a calm, plain-English toast message and tone for `Verify link`.
pub(crate) fn format_verify_link_banner(link: &adv_display::LinkHealth) -> (String, BannerKind) {
    if link.verified {
        (format!("Link verified: {}", link.summary), BannerKind::Success)
    } else if link.permission_denied {
        (link.verify_detail.clone(), BannerKind::Error)
    } else if link.edid_verified {
        (
            "Display link verified from monitor EDID (live HDMI cable register telemetry isn't exposed by this GPU driver).".into(),
            BannerKind::Info,
        )
    } else if !link.verify_detail.is_empty() {
        (format!("Display link check: {}", link.verify_detail), BannerKind::Info)
    } else {
        (format!("Display link status: {}", link.summary), BannerKind::Info)
    }
}

/// Type `ins` into a one-line edit box; a Ctrl+A selection (`all`) is replaced.
pub fn text_edit_insert(buf: &mut String, all: &mut bool, ins: &str) {
    if std::mem::take(all) {
        buf.clear();
    }
    buf.push_str(ins);
}

/// Backspace in a one-line edit box: removes the Ctrl+A selection, else the last character.
pub fn text_edit_backspace(buf: &mut String, all: &mut bool) {
    if std::mem::take(all) {
        buf.clear();
    } else {
        buf.pop();
    }
}

/// Normalise a 24-hour clock value (`H:MM`, `HH:MM`, `HHMM`) to `HH:MM`; `None` when invalid.
pub fn normalize_clock_hhmm(raw: &str) -> Option<String> {
    let t = raw.trim();
    let (h, m) = match t.split_once(':') {
        Some((h, m)) => (h, m),
        None if t.len() == 4 => t.split_at(2),
        None => return None,
    };
    let ok = |p: &str, max_len: usize| !p.is_empty() && p.len() <= max_len && p.bytes().all(|b| b.is_ascii_digit());
    if !ok(h, 2) || !ok(m, 2) || m.len() != 2 {
        return None;
    }
    let (hv, mv): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (hv < 24 && mv < 60).then(|| format!("{hv:02}:{mv:02}"))
}

/// Validate a text field's value before it is stored. Fields whose placeholder is a clock
/// time (`21:00`) only accept a valid 24-hour time; everything else is stored as typed.
pub fn validate_text_value(placeholder: &str, raw: &str) -> Result<String, String> {
    let val = raw.trim();
    if normalize_clock_hhmm(placeholder).is_some() {
        return normalize_clock_hhmm(val)
            .ok_or_else(|| format!("Not saved: \"{val}\" is not a valid time. Use 24-hour HH:MM, for example {placeholder}."));
    }
    Ok(val.to_string())
}

fn commit_focused_text(st: &mut AppState) {
    let Some(key) = st.focused_text_key.take() else {
        return;
    };
    st.focused_text_all = false;
    st.focused_text_cursor = 0;
    st.focused_text_sel_anchor = None;
    st.focused_text_dragging = false;
    if key == "lang_search" {
        st.lang_query = st.focused_text_buf.clone();
        return;
    }
    if key.starts_with("net_field:") {
        st.net_ui.set_field_value(&key, st.focused_text_buf.clone());
        return;
    }
    let mut banner = None;
    let mut manual_coords = false;
    for item in &st.page_items {
        if item.key == key {
            if let ItemKind::Text { binding, placeholder } = &item.kind {
                let coord = match key.as_str() {
                    "nightlight.lat" => Some(true),
                    "nightlight.lon" => Some(false),
                    _ => None,
                };
                let checked = match coord {
                    Some(is_lat) => solar_presets::normalize_coord(&st.focused_text_buf, is_lat),
                    None => validate_text_value(placeholder, &st.focused_text_buf),
                };
                match checked {
                    Ok(val) => {
                        if val != binding.read_str() {
                            banner = Some(match binding.write(json!(val)) {
                                Ok(()) => String::new(),
                                Err(e) => format!("Could not save {}: {e}", item.label),
                            });
                            if coord.is_some() {
                                manual_coords = true;
                            }
                        }
                    }
                    Err(msg) => banner = Some(msg),
                }
            }
            break;
        }
    }
    if manual_coords {
        // Hand-typed coordinates win over the Location preset.
        if let Some(loc) = page_binding(&st.page_items, "nightlight.location") {
            if loc.read_str() != solar_presets::MANUAL {
                let _ = loc.write(json!(solar_presets::MANUAL));
            }
        }
    }
    if let Some(b) = banner {
        st.status_banner = b;
    }
}

/// The storage binding of a page item (Toggle / Choice / Slider / Number / Text).
fn page_binding<'a>(items: &'a [PageItem], key: &str) -> Option<&'a backends::SettingBinding> {
    items.iter().find(|i| i.key == key).and_then(|i| match &i.kind {
        ItemKind::Toggle { binding }
        | ItemKind::Choice { binding, .. }
        | ItemKind::Slider { binding, .. }
        | ItemKind::Number { binding, .. }
        | ItemKind::Text { binding, .. } => Some(binding),
        _ => None,
    })
}

/// Active monitors with the scales NFUA draws them at, and the scale mode in use. In native mode
/// RandR shows every monitor 1:1, so the scales come from `display-scales.json`.
fn monitors_with_scales(info: &AdvancedDisplayInfo) -> (Vec<Monitor>, ScaleMode) {
    let global = display_layout::session_scale();
    let mut mons = display_layout::active_monitors(&info.outputs, global);
    let path = display_scales::file();
    let mode = display_scales::mode_now(&path, &mons);
    if mode == ScaleMode::Native {
        display_scales::fill_native_scales(&mut mons, &info.outputs, display_scales::read(&path).as_ref(), global);
    }
    (mons, mode)
}

/// Save the per-monitor scales and the mode, and the main display's scale as the session scale (the
/// file the WM, Xft.dpi and every app that is not per-monitor follow).
fn keep_scales(outputs: &[adv_display::DisplayOutput], monitors: &[Monitor], mode: ScaleMode) -> Result<(), String> {
    if let Some(why) = display_layout::refusal() {
        return Err(why);
    }
    display_scales::write(&display_scales::file(), outputs, monitors, mode)?;
    let main = monitors.iter().find(|m| m.primary).or(monitors.first());
    main.map_or(Ok(()), |m| display_layout::set_session_scale(m.scale))
}

/// Location preset picked on the Night light page: fill both coordinate fields.
/// Returns the status banner text.
fn apply_nightlight_location(items: &[PageItem], val: &str) -> String {
    if val == solar_presets::MANUAL {
        return String::new();
    }
    let Some((lat, lon)) = solar_presets::preset_coords(val) else {
        return "Could not work out a location from the system timezone. Pick a city or enter latitude and longitude.".into();
    };
    let mut errs = Vec::new();
    for (key, v) in [("nightlight.lat", lat), ("nightlight.lon", lon)] {
        if let Some(b) = page_binding(items, key) {
            if let Err(e) = b.write(json!(solar_presets::fmt_coord(v))) {
                errs.push(e);
            }
        }
    }
    if errs.is_empty() {
        String::new()
    } else {
        format!("Could not save the location: {}", errs.join("; "))
    }
}

/// Read the current window corner radius in logical px (`0..=24`) from `frames/config.json`,
/// falling back to `frames/settings.json`, then `wm/config.json`, then `10` in Modern mode or `0`
/// in Classic mode. Uses the exact same `corner_radius_lpx > corner_radius` precedence as `nfua-wm`.
pub(crate) fn read_corner_radius_lpx(ui_style: UiStyle) -> i64 {
    let parse_radius = |map: &serde_json::Map<String, Value>| -> Option<i64> {
        for key in ["corner_radius_lpx", "corner_radius"] {
            if let Some(v) = map.get(key) {
                if let Some(n) = v.as_i64() {
                    return Some(n.clamp(0, 24));
                }
                if let Some(f) = v.as_f64().filter(|f| f.is_finite()) {
                    return Some((f.round() as i64).clamp(0, 24));
                }
                if let Some(s) = v.as_str().and_then(|s| s.trim().parse::<f64>().ok()).filter(|f| f.is_finite()) {
                    return Some((s.round() as i64).clamp(0, 24));
                }
            }
        }
        None
    };
    for path in [
        backends::frames_cfg_path(),
        backends::app_cfg_path("frames", "settings.json"),
        backends::app_cfg_path("wm", "config.json"),
    ] {
        let map = config::read(&path);
        if let Some(r) = parse_radius(&map) {
            return r;
        }
    }
    match ui_style {
        UiStyle::Modern => 10,
        UiStyle::Classic => 0,
    }
}

/// Persist the window corner radius (`0..=24` lpx) under the canonical `corner_radius_lpx` key
/// in `frames/config.json` (removing any stale legacy `corner_radius` alias) and live-reload `nfua-wm`.
pub(crate) fn write_corner_radius_lpx(val: i64) -> Result<i64, String> {
    let clamped = val.clamp(0, 24);
    let path = backends::frames_cfg_path();
    let mut changes = serde_json::Map::new();
    changes.insert("corner_radius_lpx".to_string(), json!(clamped));
    config::merge_write(&path, &changes, &["corner_radius"], true)
        .map_err(|e| e.to_string())?;
    backends::notify_frames();
    Ok(clamped)
}

fn apply_corner_radius_value(st: &mut AppState, val: i64) {
    let clamped = val.clamp(0, 24);
    let existing = config::read(&backends::frames_cfg_path());
    let needs_sync = existing.contains_key("corner_radius")
        || existing.get("corner_radius_lpx").is_none();
    if st.corner_radius_lpx != clamped || needs_sync {
        match write_corner_radius_lpx(clamped) {
            Ok(saved) => {
                st.corner_radius_lpx = saved;
            }
            Err(err) => {
                st.set_status(
                    format!("Could not save window corner roundness: {err}"),
                    BannerKind::Error,
                );
            }
        }
    }
}

/// Step a focused slider via keyboard (Left/Right/Home/End) and clamp to its track bounds.
pub(crate) fn step_slider(st: &mut AppState, layout: &FrameLayout, key: &str, delta_steps: i64) -> bool {
    if key == "live_corner_radius" {
        let step = layout
            .sliders
            .iter()
            .find(|s| s.key == key)
            .map_or(1, |s| s.step.max(1));
        let next = st.corner_radius_lpx.saturating_add(delta_steps.saturating_mul(step)).clamp(0, 24);
        let changed = next != st.corner_radius_lpx;
        apply_corner_radius_value(st, next);
        return changed;
    }
    let Some(tr) = layout.sliders.iter().find(|s| s.key == key).cloned() else {
        return false;
    };
    let step = tr.step.max(1);
    for item in &st.page_items {
        if item.key == key {
            if let ItemKind::Slider { binding, .. } = &item.kind {
                let cur = binding.read_i64().clamp(tr.min, tr.max);
                let next = cur.saturating_add(delta_steps.saturating_mul(step)).clamp(tr.min, tr.max);
                if next != cur {
                    let _ = binding.write(json!(next));
                    return true;
                }
            }
            return false;
        }
    }
    false
}

fn apply_slider_at(st: &mut AppState, layout: &FrameLayout, key: &str, px: i32) {
    let Some(tr) = layout.sliders.iter().find(|s| s.key == key) else {
        return;
    };
    let frac = ((px - tr.x) as f32 / tr.w.max(1) as f32).clamp(0.0, 1.0);
    let raw = tr.min as f32 + frac * ((tr.max - tr.min) as f32);
    let stepped = if tr.step > 1 {
        ((raw / tr.step as f32).round() as i64 * tr.step).clamp(tr.min, tr.max)
    } else {
        (raw.round() as i64).clamp(tr.min, tr.max)
    };
    match key {
        "live_corner_radius" => {
            apply_corner_radius_value(st, stepped);
            return;
        }
        "live_mouse_speed" => {
            let adaptive = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let m = g.mouse_state.as_mut()?;
                    m.notch = stepped;
                    m.speed = sys_backends::notch_to_speed(stepped);
                    Some(m.adaptive_profile)
                })
                .unwrap_or(false);
            match sys_backends::set_mouse_speed_notch(stepped, adaptive) {
                Ok(msg) | Err(msg) => st.status_banner = msg,
            }
            return;
        }
        "live_scroll_lines" => {
            if let Ok(mut g) = st.async_data.lock() {
                if let Some(m) = g.mouse_state.as_mut() {
                    m.scroll_lines = stepped;
                }
            }
            match sys_backends::set_scroll_key("lines", &stepped.to_string()) {
                Ok(msg) | Err(msg) => st.status_banner = msg,
            }
            return;
        }
        "live_gpu_pl" => {
            st.gpu_pl_draft = Some(stepped.max(0) as u32);
            return;
        }
        "live_cpuclk_floor" | "live_cpuclk_cap" => {
            if let Some((info, mut d)) = cpu_clk_current(st) {
                let v = stepped.max(0) as u32;
                if key == "live_cpuclk_floor" {
                    d.set_floor(&info, v);
                } else {
                    d.set_cap(&info, v);
                }
                st.cpu_draft = Some(d);
            }
            return;
        }
        "live_gpuclk_floor" | "live_gpuclk_cap" => {
            if let Some((_, mut d)) = gpu_clk_current(st) {
                let v = stepped.max(0) as u32;
                if key == "live_gpuclk_floor" {
                    d.mode = gpu_clocks::ClockMode::Custom;
                    d.vram_floor = v;
                } else {
                    d.cap_on = true;
                    d.core_cap = v;
                }
                st.gpu_clk_draft = Some(d);
            }
            return;
        }
        "live_disp_brightness" => {
            let br_copy = st.async_data.lock().ok().and_then(|mut g| {
                let b = g.brightness.as_mut().filter(|b| b.has_target())?;
                b.level = Some(stepped);
                Some(b.clone())
            });
            if let Some(b) = br_copy {
                match sys_backends::set_brightness(&b, stepped) {
                    Ok(msg) | Err(msg) => st.status_banner = msg,
                }
            }
            return;
        }
        "live_sound_out_vol" | "live_sound_in_vol" => {
            let is_in = key == "live_sound_in_vol";
            let dev_name = st.async_data.lock().ok().and_then(|mut g| {
                let snd = g.sound_state.as_mut()?;
                let list = if is_in { &mut snd.inputs } else { &mut snd.outputs };
                let idx = list.iter().position(|d| d.is_default).unwrap_or(0);
                let dev = list.get_mut(idx)?;
                dev.volume = stepped;
                Some(dev.name.clone())
            });
            if let Some(name) = dev_name {
                match sys_backends::set_sound_volume(is_in, &name, stepped) {
                    Ok(msg) | Err(msg) => st.status_banner = msg,
                }
            }
            return;
        }
        "live_a11y_cv_strength" => {
            let next = stepped.clamp(0, 100) as u8;
            if st.a11y_cfg.color_vision_strength != next {
                st.a11y_cfg.color_vision_strength = next;
                persist_a11y_update(st, format!("Color filter strength set to {next}%."));
            }
            return;
        }
        "live_a11y_speech_rate" => {
            let next = stepped.clamp(-100, 100) as i32;
            if st.a11y_cfg.speech_rate != next {
                st.a11y_cfg.speech_rate = next;
                let lbl = a11y_page::format_speech_rate(next);
                persist_a11y_update(st, format!("Speech rate set to {lbl}."));
            }
            return;
        }
        _ => {}
    }
    for item in &st.page_items {
        if item.key == key {
            if let ItemKind::Slider { binding, .. } = &item.kind {
                let _ = binding.write(json!(stepped));
            }
            break;
        }
    }
}

fn apply_scrollbar_drag(st: &mut AppState, layout: &FrameLayout, my: i32, grab_offset: i32) {
    let Some(sb) = layout.scrollbar else {
        return;
    };
    st.scroll_y = sb.drag_scroll(my, grab_offset).clamp(0, st.max_scroll);
}

fn apply_sidebar_scrollbar_drag(st: &mut AppState, layout: &FrameLayout, my: i32, grab_offset: i32) {
    let Some(ssb) = layout.sidebar_scrollbar else {
        return;
    };
    st.sidebar_scroll_y = ssb.drag_scroll(my, grab_offset).clamp(0, st.sidebar_max_scroll);
    st.ensure_sidebar_active_visible = false;
}

/// Navigate to a search hit and expand any parent expander (`it.under`) so the matched setting
/// is immediately visible whether triggered by click or `Enter`.
fn open_search_hit(st: &mut AppState, sh: &SearchHit) {
    if sh.page_id == "system-classic" {
        st.navigate_to(ViewMode::ClassicSystem, true);
    } else {
        st.navigate_to(ViewMode::Page(sh.page_id), true);
        if let Some(ik) = sh.item_key {
            for it in &st.page_items {
                if it.key == ik {
                    if let Some(u) = it.under {
                        st.open_expanders.insert(u.to_string());
                    }
                }
            }
        }
    }
}

/// Handle `Esc` in the main Settings window by stepping back gracefully instead of quitting:
/// close open dropdown → clear non-empty search text → blur search / text focus →
/// clear status banner → navigate back on sub-pages. Never terminates Settings.
fn handle_escape(st: &mut AppState) -> bool {
    if st.open_dropdown.is_some() {
        st.open_dropdown = None;
        st.dd_ui = dropdown::DropdownUi::default();
        return true;
    }
    if !st.search_text.is_empty() {
        st.search_text.clear();
        st.search_hits.clear();
        st.search_sel = 0;
        st.search_all = false;
        st.search_cursor = 0;
        st.search_sel_anchor = None;
        st.search_dragging = false;
        return true;
    }
    if st.search_focused || st.focused_text_key.is_some() || st.focused_slider.is_some() {
        st.search_focused = false;
        st.search_all = false;
        st.search_sel_anchor = None;
        st.search_dragging = false;
        st.focused_text_key = None;
        st.focused_text_all = false;
        st.focused_text_cursor = 0;
        st.focused_text_sel_anchor = None;
        st.focused_text_dragging = false;
        st.focused_slider = None;
        st.dragging_slider = None;
        return true;
    }
    if !st.status_banner.is_empty() {
        st.clear_status();
        return true;
    }
    if st.mode != ViewMode::Home {
        st.go_back();
        return true;
    }
    false
}

/// While a dropdown is open, either handle clicks on its own parts (scrollbar / search / body),
/// let `dd_pick:*` fall through to selection, or swallow any outside click by closing the popup
/// immediately with zero click-through to controls underneath (and clicking its trigger closes it).
fn handle_open_dropdown_press(
    st: &mut AppState,
    layout: &FrameLayout,
    hit: Option<&render::HitRect>,
    mx: i32,
    my: i32,
) -> Option<bool> {
    st.open_dropdown.as_ref()?;
    if let Some(h) = hit {
        if let Some(repaint) = dropdown_click(&h.id, layout, &mut st.dd_ui, mx, my) {
            return Some(repaint);
        }
        if !h.id.starts_with("dd_pick:") {
            st.open_dropdown = None;
            st.dd_ui = dropdown::DropdownUi::default();
            st.armed_hit = None;
            return Some(true);
        }
        None
    } else {
        st.open_dropdown = None;
        st.dd_ui = dropdown::DropdownUi::default();
        st.armed_hit = None;
        st.search_focused = false;
        Some(true)
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_click(
    st: &mut AppState,
    layout: &FrameLayout,
    mx: i32,
    my: i32,
    shift: bool,
    scale: f32,
    conn: &RustConnection,
    win: Window,
    clip: &mut ClipboardManager,
    text: &mut TextEngine,
) -> bool {
    if st.display_pending.is_some() {
        // Nothing else answers while the question is open.
        let hit = layout.hits.iter().rev().find(|h| h.contains(mx, my)).map(|h| h.id.as_str());
        match hit {
            Some(id @ ("display:keep" | "display:revert")) => {
                if st.armed_hit.as_deref() != Some(id) {
                    st.armed_hit = Some(id.to_string());
                    st.hover_id = Some(id.to_string());
                    return true;
                }
                st.finish_display(id == "display:keep");
            }
            _ => return false,
        }
        return true;
    }
    // Search hits take top priority if visible
    let hit = layout.hits.iter().rev().find(|h| h.contains(mx, my)).cloned();

    // Only commit the previously focused text field when clicking outside it, so clicking inside
    // an already-focused field places the caret / starts a drag / double-clicks without wiping edits.
    let same_focused_text = hit.as_ref().is_some_and(|h| {
        (h.id == "lang_search" && st.focused_text_key.as_deref() == Some("lang_search"))
            || (h.id.starts_with("net_field:") && st.focused_text_key.as_deref() == Some(h.id.as_str()))
            || h.id
                .strip_prefix("text:")
                .is_some_and(|k| st.focused_text_key.as_deref() == Some(k))
    });
    if !same_focused_text {
        commit_focused_text(st);
    }

    // Clicking outside an open dropdown closes it and swallows the click (no click-through).
    if let Some(repaint) = handle_open_dropdown_press(st, layout, hit.as_ref(), mx, my) {
        st.search_all = false;
        st.search_sel_anchor = None;
        st.search_dragging = false;
        return repaint;
    }
    let Some(h) = hit else {
        let had_sf = st.search_focused || st.focused_slider.is_some();
        st.search_focused = false;
        st.search_all = false;
        st.search_sel_anchor = None;
        st.search_dragging = false;
        st.focused_slider = None;
        st.dragging_slider = None;
        st.armed_hit = None;
        return had_sf;
    };

    let id = h.id.as_str();
    if id == "search" {
        st.handle_search_press(layout, mx, my, shift, Instant::now(), text, scale);
        return true;
    }
    st.search_all = false;
    st.search_sel_anchor = None;
    st.search_dragging = false;
    st.search_focused = id.starts_with("search_hit:");
    if !id.starts_with("slider:") && !id.starts_with("live:corner_radius_") {
        st.focused_slider = None;
        st.dragging_slider = None;
    }
    // MouseUp controls: the press only arms them; `ButtonRelease` runs them if still over `id`.
    if arms_on_release(id) && st.armed_hit.as_deref() != Some(id) {
        st.armed_hit = Some(id.to_string());
        st.hover_id = Some(id.to_string());
        return true;
    }
    if id == "lang_search" {
        if st.focused_text_key.as_deref() != Some("lang_search") {
            st.focused_text_key = Some("lang_search".into());
            st.focused_text_buf = st.lang_query.clone();
            st.focused_text_all = false;
            st.focused_text_sel_anchor = None;
            st.focused_text_cursor = st.focused_text_buf.chars().count();
        }
        st.handle_focused_text_press(layout, "lang_search", mx, my, shift, Instant::now(), text, scale);
        return true;
    }
    if id.starts_with("net_field:") {
        if st.focused_text_key.as_deref() != Some(id) {
            st.focused_text_key = Some(id.to_string());
            st.focused_text_buf = st.net_ui.field_value(id).unwrap_or("").to_string();
            st.focused_text_all = false;
            st.focused_text_sel_anchor = None;
            st.focused_text_cursor = st.focused_text_buf.chars().count();
        }
        st.handle_focused_text_press(layout, id, mx, my, shift, Instant::now(), text, scale);
        return true;
    }
    if id == "lang_sb" {
        if let Some(lsb) = layout.lang_scrollbar {
            if let Some((grab, jumped)) = lsb.on_press(mx, my) {
                if let Some(ns) = jumped {
                    st.lang_scroll = ns.clamp(0, lsb.max_scroll) as usize;
                }
                st.dragging_lang_scrollbar = Some(grab);
            }
        }
        return true;
    }
    if id == "toast:dismiss" {
        st.clear_status();
        return true;
    }
    if id == "scrollbar:thumb" || id == "scrollbar:track" {
        if let Some(sb) = layout.scrollbar {
            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                if let Some(ns) = jumped {
                    st.scroll_y = ns.clamp(0, st.max_scroll);
                }
                st.dragging_scrollbar = Some(grab);
            }
        }
        return true;
    }
    if id == "sidebar_scrollbar:thumb" || id == "sidebar_scrollbar:track" {
        if let Some(ssb) = layout.sidebar_scrollbar {
            if let Some((grab, jumped)) = ssb.on_press(mx, my) {
                if let Some(ns) = jumped {
                    st.sidebar_scroll_y = ns.clamp(0, st.sidebar_max_scroll);
                }
                st.ensure_sidebar_active_visible = false;
                st.dragging_sidebar_scrollbar = Some(grab);
            }
        }
        return true;
    }
    if let Some(idx_s) = id.strip_prefix("search_hit:") {
        if let Ok(idx) = idx_s.parse::<usize>() {
            if let Some(sh) = st.search_hits.get(idx).cloned() {
                open_search_hit(st, &sh);
                return true;
            }
        }
    }
    if id == "nav:back" {
        st.go_back();
        return true;
    }
    if id == "nav:home" || id == "classic:home" {
        st.navigate_to(ViewMode::Home, true);
        return true;
    }
    if let Some(cid) = id.strip_prefix("cat:") {
        if let Some(p) = catalog::first_page_of_category(cid) {
            st.navigate_to(ViewMode::Page(p.id), true);
            return true;
        }
    }
    if let Some(pid) = id.strip_prefix("page:") {
        if let Some(p) = catalog::find_page(pid) {
            st.navigate_to(ViewMode::Page(p.id), true);
            return true;
        }
    }
    if let Some(exp_key) = id.strip_prefix("exp:") {
        if st.open_expanders.contains(exp_key) {
            st.open_expanders.remove(exp_key);
        } else {
            st.open_expanders.insert(exp_key.to_string());
        }
        return true;
    }
    if let Some(rest) = id.strip_prefix("dd_pick:") {
        if let Some((key, val)) = rest.split_once(':') {
            let (key, val) = (key.to_string(), val.to_string());
            return apply_dd_pick(st, &key, &val);
        }
    }
    if let Some(key) = id.strip_prefix("choice:") {
        if key == "colour_mode" {
            let cur = if st.custom_colour_mode || st.shell_light != st.apps_light {
                "custom"
            } else if st.apps_light {
                "light"
            } else {
                "dark"
            };
            let loc = st.active_locale.as_str();
            st.open_dropdown = Some(OpenDropdown {
                key: "colour_mode".into(),
                x: h.x,
                y: h.y + h.h,
                w: h.w,
                options: vec![
                    ("light".into(), l10n::tr_for(loc, "Light").into()),
                    ("dark".into(), l10n::tr_for(loc, "Dark").into()),
                    ("custom".into(), l10n::tr_for(loc, "Custom").into()),
                ],
                current: cur.into(),
            });
            return true;
        }
        if ADV_DISPLAY_CHOICES.contains(&key) {
            let info_opt = st.async_data.lock().ok().and_then(|g| g.adv_display.clone());
            if let Some(info) = info_opt {
                let target_out = st
                    .adv_sel_output
                    .as_deref()
                    .and_then(|n| info.outputs.iter().find(|o| o.output == n))
                    .or_else(|| info.outputs.iter().find(|o| o.current.is_some()))
                    .or_else(|| info.outputs.first());
                if let Some(out) = target_out {
                    let exact = info.exact_xrandr_rates();
                    if key == "advdisp_output" {
                        let options: Vec<(String, String)> = info
                            .outputs
                            .iter()
                            .filter(|o| o.current.is_some())
                            .map(|o| {
                                let lbl = if !o.name.is_empty() {
                                    format!("{} ({})", o.name, o.output)
                                } else {
                                    o.output.clone()
                                };
                                (o.output.clone(), lbl)
                            })
                            .collect();
                        st.open_dropdown = Some(OpenDropdown {
                            key: "advdisp_output".into(),
                            x: h.x,
                            y: h.y + h.h,
                            w: h.w,
                            options,
                            current: out.output.clone(),
                        });
                        return true;
                    }
                    if key == "advdisp_mixed" {
                        let cur = st.adv_sel_mixed.unwrap_or_else(|| monitors_with_scales(&info).1);
                        st.open_dropdown = Some(mixed_scales_dropdown(&st.active_locale, cur, &h));
                        return true;
                    }
                    if key == "advdisp_scale" {
                        let (mons, _) = monitors_with_scales(&info);
                        let cur = st
                            .adv_sel_scales
                            .get(&out.output)
                            .copied()
                            .or_else(|| mons.iter().find(|m| m.output == out.output).map(|m| m.scale));
                        let of = |v: f64| format!("{}={v}", out.output);
                        st.open_dropdown = Some(OpenDropdown {
                            key: "advdisp_scale".into(),
                            x: h.x,
                            y: h.y + h.h,
                            w: h.w,
                            options: display_layout::SCALES
                                .iter()
                                .map(|&v| (of(v), format!("{:.0}%", v * 100.0)))
                                .collect(),
                            current: cur.map(of).unwrap_or_default(),
                        });
                        return true;
                    }
                    let res_list = out.offered_resolutions(exact);
                    let cur_res = st
                        .adv_sel_res
                        .filter(|r| res_list.contains(r))
                        .or_else(|| out.current.as_ref().map(|c| (c.w, c.h)))
                        .or_else(|| res_list.first().copied());
                    if key == "advdisp_res" {
                        let loc = st.active_locale.as_str();
                        let best = res_list.first().copied();
                        let options: Vec<(String, String)> = res_list
                            .iter()
                            .map(|&(rw, rh)| {
                                let k = format!("{rw}x{rh}");
                                let lbl = l10n::format_resolution_label(
                                    loc,
                                    rw,
                                    rh,
                                    Some((rw, rh)) == best,
                                );
                                (k, lbl)
                            })
                            .collect();
                        let cur_k = cur_res
                            .map(|(rw, rh)| format!("{rw}x{rh}"))
                            .unwrap_or_default();
                        st.open_dropdown = Some(OpenDropdown {
                            key: "advdisp_res".into(),
                            x: h.x,
                            y: h.y + h.h,
                            w: h.w,
                            options,
                            current: cur_k,
                        });
                        return true;
                    }
                    if key == "advdisp_rate" {
                        if let Some((rw, rh)) = cur_res {
                            let loc = st.active_locale.as_str();
                            let rates = out.offered_rates(rw, rh, exact);
                            let cur_rate = st
                                .adv_sel_rate
                                .filter(|r| rates.iter().any(|c| (c - r).abs() < 0.06))
                                .or_else(|| {
                                    out.current.as_ref().and_then(|c| {
                                        if (c.w, c.h) == (rw, rh) {
                                            rates.iter().copied().find(|r| (r - c.rate).abs() < 0.06)
                                        } else {
                                            None
                                        }
                                    })
                                })
                                .or_else(|| rates.first().copied());
                            let options: Vec<(String, String)> = rates
                                .iter()
                                .map(|&r| {
                                    let rs = adv_display::format_rate(r);
                                    let lbl = l10n::tr_rate_str(loc, &rs);
                                    (format!("{r:.2}"), lbl)
                                })
                                .collect();
                            let cur_k = cur_rate.map(|r| format!("{r:.2}")).unwrap_or_default();
                            st.open_dropdown = Some(OpenDropdown {
                                key: "advdisp_rate".into(),
                                x: h.x,
                                y: h.y + h.h,
                                w: h.w,
                                options,
                                current: cur_k,
                            });
                            return true;
                        }
                    }
                }
            }
            return true;
        }
        if handle_live_choice_open(st, key, &h) {
            return true;
        }
        for item in &st.page_items {
            if item.key == key {
                if let ItemKind::Choice { options, binding } = &item.kind {
                    let loc = st.active_locale.as_str();
                    let tr_opts: Vec<(String, String)> = options
                        .iter()
                        .map(|(v, lbl)| (v.clone(), l10n::tr_choice_label(loc, lbl).into_owned()))
                        .collect();
                    st.open_dropdown = Some(OpenDropdown {
                        key: key.to_string(),
                        x: h.x,
                        y: h.y + h.h,
                        w: h.w,
                        options: tr_opts,
                        current: binding.read_choice_str(options),
                    });
                    return true;
                }
            }
        }
    }
    if let Some(rest) = id.strip_prefix("mode:") {
        if let Some((which, mode)) = rest.split_once(':') {
            let is_light = mode == "light";
            if which == "shell" {
                st.shell_light = is_light;
            } else {
                st.apps_light = is_light;
            }
            st.apply_theme_write();
            return true;
        }
    }
    if let Some(style_s) = id.strip_prefix("ui_style:") {
        if let Some(style) = UiStyle::from_str_opt(style_s) {
            st.apply_ui_style(style);
            st.corner_radius_lpx = read_corner_radius_lpx(style);
            st.status_banner = match style {
                UiStyle::Classic => "Shell & menu style set to Classic.".into(),
                UiStyle::Modern => "Shell & menu style set to Modern (Soft).".into(),
            };
            return true;
        }
    }
    if let Some(val_s) = id.strip_prefix("live:corner_radius_") {
        if let Ok(v) = val_s.parse::<i64>() {
            st.search_focused = false;
            st.focused_text_key = None;
            st.focused_slider = Some("live_corner_radius".to_string());
            apply_corner_radius_value(st, v);
            return true;
        }
    }
    if id == "glass_enabled:toggle" {
        let mut next = st.glass_cfg;
        next.glass_enabled = !next.glass_enabled;
        st.apply_glass_config(next);
        st.status_banner = if next.glass_enabled {
            "Glass Transparency enabled.".into()
        } else {
            "Glass Transparency disabled.".into()
        };
        return true;
    }
    if let Some(s_val) = id.strip_prefix("glass_strength:") {
        if let Some(strength) = GlassStrength::from_str_opt(s_val) {
            let mut next = st.glass_cfg;
            next.glass_strength = strength;
            st.apply_glass_config(next);
            st.status_banner = match strength {
                GlassStrength::Subtle => "Glass Style set to Subtle.".into(),
                GlassStrength::Balanced => "Glass Style set to Balanced.".into(),
                GlassStrength::Frosted => "Glass Style set to Frosted.".into(),
            };
            return true;
        }
    }
    if let Some(l_val) = id.strip_prefix("glass_live:") {
        if let Some(live) = GlassLiveMode::from_str_opt(l_val) {
            let mut next = st.glass_cfg;
            next.glass_live_wallpaper = live;
            st.apply_glass_config(next);
            st.status_banner = match live {
                GlassLiveMode::Live144Hz => "Live Wallpaper Glass set to 144 Hz Live.".into(),
                GlassLiveMode::StaticSnapshot => {
                    "Live Wallpaper Glass set to Static Snapshot.".into()
                }
            };
            return true;
        }
    }
    if let Some(pal_s) = id.strip_prefix("modern_palette:") {
        if pal_s == "studio" {
            st.status_banner = backends::spawn_external("nfua-studio", &["--page", "presets"]);
            return true;
        }
        if let Some(palette) = ModernPaletteId::from_str_opt(pal_s) {
            st.apply_modern_palette(palette);
            st.status_banner = format!("Modern Color Palette set to {}.", palette.display_name());
            return true;
        }
    }
    if let Some(tid) = id.strip_prefix("ptarget:") {
        st.palette_target = tid.to_string();
        return true;
    }
    if let Some(hex) = id.strip_prefix("accent:") {
        if st.palette_target == "accent" {
            st.accent_hex = hex.to_string();
            st.apply_theme_write();
        } else if st.palette_target == "frames" {
            apply_frames_colour(hex);
            st.status_banner = format!("Window frames colour set to {hex}");
        } else if st.palette_target == "taskbar" {
            apply_taskbar_colour(hex);
            st.status_banner = format!("Taskbar tint set to {hex}");
        }
        return true;
    }
    if id == "accent_custom" {
        st.pending_custom_color = true;
        return true;
    }
    if id == "accent_reset" {
        st.accent_hex = "#0078d7".into();
        st.apply_theme_write();
        return true;
    }
    if let Some(wp) = id.strip_prefix("livewp:") {
        apply_live_wallpaper(wp);
        st.status_banner = format!("Live Wallpaper set to {wp}");
        return true;
    }
    if id == "livewp_pause_cov" {
        let p = sysdata::desktop_cfg_path();
        let cur = backends::read_dotted(&p, "wallpaper.pause_on_covered")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let _ = backends::write_dotted(&p, "wallpaper.pause_on_covered", json!(!cur));
        return true;
    }
    if id == "livewp_pause_bat" {
        let p = sysdata::desktop_cfg_path();
        let cur = backends::read_dotted(&p, "wallpaper.pause_on_battery")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let _ = backends::write_dotted(&p, "wallpaper.pause_on_battery", json!(!cur));
        return true;
    }
    if let Some(ly) = id.strip_prefix("start_layout:") {
        let _ = backends::write_dotted(&sysdata::startmenu_cfg_path(), "layout", json!(ly));
        backends::run_detached_owned(
            "nfua-startmenu".into(),
            vec!["--set".into(), format!("layout={ly}")],
        );
        return true;
    }
    if let Some(sz) = id.strip_prefix("start_size:") {
        let _ = backends::write_dotted(&sysdata::startmenu_cfg_path(), "size_preset", json!(sz));
        backends::run_detached_owned(
            "nfua-startmenu".into(),
            vec!["--set".into(), format!("size_preset={sz}")],
        );
        return true;
    }
    if id == "hdr_toggle" {
        // Writes the setting only: HDR itself happens in the separate game session. An agent
        // session never changes it (stand-in configs under the test harness included).
        if hdr_toggle_blocked() {
            st.set_status(l10n::tr("Not changed in an agent session."), BannerKind::Info);
            return true;
        }
        // Disabled (no display takes HDR10): nothing is written, the switch stays Off.
        if let Some(cfg) = st.hdr_probe.as_ref().and_then(|(_, p)| p.toggled()) {
            st.hdr_probe = None;
            if let Err(e) = cfg.save_to(&nfua_common_rs::hdr::config_file()) {
                st.set_status(format!("HDR setting not saved: {e}"), BannerKind::Error);
            }
            // Probed again with the new setting on the next frame.
        }
        return true;
    }
    if id == "font_smoothing_toggle" {
        let next = !backends::read_font_smoothing();
        let _ = backends::write_font_smoothing(next);
        text.set_mode(if next { TextMode::Smooth } else { TextMode::HardPixel });
        return true;
    }
    if id == "font_details_toggle" {
        st.show_font_details = !st.show_font_details;
        return true;
    }
    if id == "update:check" {
        st.trigger_update_recheck();
        return true;
    }
    if let Some(sub) = id.strip_prefix("advdisp:") {
        let info_opt = st.async_data.lock().ok().and_then(|g| g.adv_display.clone());
        match sub {
            "refresh" => {
                st.adv_mode_msg.clear();
                st.set_status("Refreshing display telemetry…", BannerKind::Info);
                st.trigger_adv_display_refresh();
                return true;
            }
            "verify_link" => {
                st.adv_mode_msg.clear();
                let info = AdvancedDisplayInfo::collect();
                let (banner, kind) = format_verify_link_banner(&info.link);
                let outs = mixed_hz::from_display_outputs(&info.outputs);
                let sync_status =
                    mixed_hz::describe_display_sync_line(&outs, &mixed_hz::default_config_dir());
                if let Ok(mut g) = st.async_data.lock() {
                    g.adv_display = Some(info);
                    g.adv_display_loading = false;
                    g.mixed_hz_sync_status = Some(sync_status);
                }
                st.adv_mode_msg = banner.clone();
                st.set_status(banner, kind);
                return true;
            }
            "apply_mode" => {
                st.apply_display_choice();
                return true;
            }
            "toggle_vrr" => {
                if let Some(info) = info_opt {
                    match adv_display::set_vrr(&info, !info.vrr_on) {
                        Ok(msg) => {
                            st.status_banner = msg;
                            st.trigger_adv_display_refresh();
                        }
                        Err(err) => {
                            st.status_banner = err;
                        }
                    }
                }
                return true;
            }
            "toggle_vsync" => {
                if let Some(info) = info_opt {
                    let next = !info.sync_to_vblank.unwrap_or(false);
                    match adv_display::set_nv_switch("SyncToVBlank", next) {
                        Ok(msg) => {
                            st.status_banner = msg;
                            st.trigger_adv_display_refresh();
                        }
                        Err(err) => {
                            st.status_banner = err;
                        }
                    }
                }
                return true;
            }
            "toggle_flipping" => {
                if let Some(info) = info_opt {
                    let next = !info.allow_flipping.unwrap_or(true);
                    match adv_display::set_nv_switch("AllowFlipping", next) {
                        Ok(msg) => {
                            st.status_banner = msg;
                            st.trigger_adv_display_refresh();
                        }
                        Err(err) => {
                            st.status_banner = err;
                        }
                    }
                }
                return true;
            }
            "cap_dec10" | "cap_dec" | "cap_inc" | "cap_inc10" => {
                let cur = info_opt.as_ref().map(|d| d.proton_cap).unwrap_or(0);
                let next = match sub {
                    "cap_inc" => {
                        if cur == 0 {
                            30
                        } else {
                            (cur + 1).min(adv_display::MAX_FPS_CAP)
                        }
                    }
                    "cap_inc10" => {
                        if cur == 0 {
                            60
                        } else {
                            (cur + 10).min(adv_display::MAX_FPS_CAP)
                        }
                    }
                    "cap_dec" => {
                        if cur <= 30 {
                            0
                        } else {
                            cur - 1
                        }
                    }
                    "cap_dec10" => {
                        if cur <= 39 {
                            0
                        } else {
                            cur - 10
                        }
                    }
                    _ => cur,
                };
                match adv_display::write_proton_cap(next) {
                    Ok(()) => {
                        st.status_banner = if next == 0 {
                            "Proton frame cap disabled (0 fps).".into()
                        } else {
                            format!("Proton frame cap set to {next} fps (applies at next login).")
                        };
                        st.trigger_adv_display_refresh();
                    }
                    Err(err) => {
                        st.status_banner = err;
                    }
                }
                return true;
            }
            _ => {}
        }
    }
    if id == "live:net_hotspot_source" {
        let opts: Vec<(String, String)> = st
            .async_data
            .lock()
            .ok()
            .and_then(|g| g.network_full.as_ref().map(|f| f.hotspot.available_sources.clone()))
            .unwrap_or_else(|| vec!["Automatic".into()])
            .into_iter()
            .map(|s| (s.clone(), s))
            .collect();
        st.open_dropdown = Some(OpenDropdown {
            key: "net_hotspot_source".into(),
            x: h.x,
            y: h.y + h.h,
            w: h.w,
            options: opts,
            current: st.net_ui.hotspot_source.clone(),
        });
        return true;
    }
    if id == "live:net_hotspot_band" {
        st.open_dropdown = Some(OpenDropdown {
            key: "net_hotspot_band".into(),
            x: h.x,
            y: h.y + h.h,
            w: h.w,
            options: vec![
                ("2.4 GHz".into(), "2.4 GHz".into()),
                ("5 GHz".into(), "5 GHz".into()),
            ],
            current: st.net_ui.hotspot_band.clone(),
        });
        return true;
    }
    if let Some(live_act) = id.strip_prefix("live:") {
        if handle_live_action(st, live_act) {
            if let Some(txt) = st.pending_copy_text.take() {
                clip.set_text(conn, win, txt);
            }
            return true;
        }
    }
    if id == "update:install" {
        st.status_banner = backends::spawn_external("nfua-install", &["--page", "updates"]);
        return true;
    }
    if id == "update:toggle_history" {
        st.show_update_history = !st.show_update_history;
        return true;
    }
    if id == "update:clean" {
        st.status_banner = backends::spawn_external("nfua-cleanup", &[]);
        return true;
    }
    if id == "update:open_app" {
        st.status_banner = backends::spawn_external("nfua-install", &["--page", "updates"]);
        return true;
    }
    if id == "update:patch_notes" {
        st.status_banner = backends::open_url(PATCH_NOTES_URL);
        return true;
    }
    if let Some(slug) = id.strip_prefix("community:") {
        if let Some((_, _, url, _)) = COMMUNITY_LINKS.iter().find(|(s, _, _, _)| *s == slug) {
            st.status_banner = backends::open_url(url);
            return true;
        }
    }
    if let Some(key) = id.strip_prefix("toggle:") {
        for item in &st.page_items {
            if item.key == key {
                if let ItemKind::Toggle { binding } = &item.kind {
                    let next = !binding.read_bool();
                    let _ = binding.write(json!(next));
                    if key == "settings.show_details" {
                        st.show_details = next;
                    }
                    return true;
                }
            }
        }
    }
    if let Some(key) = id.strip_prefix("slider:") {
        st.search_focused = false;
        st.search_all = false;
        st.search_sel_anchor = None;
        st.search_dragging = false;
        st.focused_text_key = None;
        st.focused_text_all = false;
        st.focused_text_cursor = 0;
        st.focused_text_sel_anchor = None;
        st.focused_text_dragging = false;
        st.focused_slider = Some(key.to_string());
        apply_slider_at(st, layout, key, mx);
        st.dragging_slider = Some(key.to_string());
        return true;
    }
    if let Some(key) = id.strip_prefix("num_dec:") {
        for item in &st.page_items {
            if item.key == key {
                if let ItemKind::Number { min, max, step, binding, .. } = &item.kind {
                    let next = number_step(key, binding.read_i64(), -1, *step).clamp(*min, *max);
                    let _ = binding.write(json!(next));
                    return true;
                }
            }
        }
    }
    if let Some(key) = id.strip_prefix("num_inc:") {
        for item in &st.page_items {
            if item.key == key {
                if let ItemKind::Number { min, max, step, binding, .. } = &item.kind {
                    let next = number_step(key, binding.read_i64(), 1, *step).clamp(*min, *max);
                    let _ = binding.write(json!(next));
                    return true;
                }
            }
        }
    }
    if let Some(key) = id.strip_prefix("text:") {
        for item in &st.page_items {
            if item.key == key {
                if let ItemKind::Text { binding, .. } = &item.kind {
                    if st.focused_text_key.as_deref() != Some(key) {
                        st.focused_text_key = Some(key.to_string());
                        st.focused_text_buf = binding.read_str();
                        st.focused_text_all = false;
                        st.focused_text_sel_anchor = None;
                        st.focused_text_cursor = st.focused_text_buf.chars().count();
                    }
                    st.handle_focused_text_press(layout, key, mx, my, shift, Instant::now(), text, scale);
                    return true;
                }
            }
        }
    }
    if let Some(key) = id.strip_prefix("action:") {
        let act = st.page_items.iter().find(|it| it.key == key).and_then(|it| match &it.kind {
            ItemKind::Button { action, .. } | ItemKind::Link { action } => Some(action.clone()),
            _ => None,
        });
        if let Some(a) = act {
            match a {
                ItemAction::OpenPage(pid) => st.navigate_to(ViewMode::Page(pid), true),
                ItemAction::OpenClassicSystem => st.navigate_to(ViewMode::ClassicSystem, true),
                ItemAction::CopySpecs => {
                    let block = st.hw.specs_block(&st.randr_displays);
                    clip.set_text(conn, win, block);
                    st.status_banner = "Copied specs to clipboard.".into();
                }
                ItemAction::Spawn(prog, args) => {
                    st.status_banner = backends::spawn_external(prog, args);
                }
                ItemAction::UnhideStart => {
                    let _ = backends::write_dotted(&sysdata::startmenu_cfg_path(), "hidden", json!([]));
                    backends::run_detached("nfua-startmenu", &["--reload"]);
                    st.status_banner = "The most-used list shows every program again.".into();
                }
            }
            return true;
        }
    }
    if let Some(ck) = id.strip_prefix("classic:") {
        match ck {
            "device" => st.status_banner = backends::spawn_external("nfua-devmgr", &[]),
            "remote" => st.status_banner = backends::spawn_external("nfua-sysprop", &["--tab", "remote"]),
            "protection" => st.status_banner = backends::spawn_external("nfua-sysprop", &["--tab", "protection"]),
            "advanced" => st.status_banner = backends::spawn_external("nfua-sysprop", &["--tab", "advanced"]),
            "change" => st.status_banner = backends::spawn_external("nfua-sysprop", &["--tab", "name"]),
            "security" => st.navigate_to(ViewMode::Page("security"), true),
            "perfinfo" | "perfcard" => st.status_banner = backends::spawn_external("nfua-bench", &[]),
            "syscheck" => st.status_banner = backends::spawn_external("nfua-syscheck", &[]),
            _ => {}
        }
        return true;
    }

    false
}

/// Route one wheel notch (`dir > 0` = up).
///
/// While a dropdown is open it owns the wheel: the notch scrolls ONLY its list (3 rows,
/// clamped to `0..=max`) and never the page or sidebar behind it, and the hover / highlight
/// is re-pointed at the row now under the pointer (`scroll_top + row_idx`). Otherwise the
/// notch scrolls the sidebar (`sidebar` = pointer over it) or the page by `step` pixels.
/// Returns true when something must be redrawn.
#[allow(clippy::too_many_arguments)]
fn route_wheel(
    open: Option<&OpenDropdown>,
    layout: &FrameLayout,
    ui: &mut dropdown::DropdownUi,
    hover: &mut Option<String>,
    page: (&mut i32, i32),
    sidebar: Option<(&mut i32, i32)>,
    step: i32,
    dir: i32,
    (mx, my): (i32, i32),
) -> bool {
    if let Some(dd) = open {
        let Some(g) = layout.dropdown.as_ref() else {
            return false;
        };
        if !ui.wheel(g.total, g.cap, dir) {
            return false;
        }
        if let Some(row) = g.row_at(mx, my, ui.scroll) {
            let filtered = dropdown::filter(&dd.options, &ui.query);
            if let Some(&oi) = filtered.get(row) {
                *hover = Some(format!("dd_pick:{}:{}", dd.key, dd.options[oi].0));
                ui.sel = Some(row);
            }
        }
        return true;
    }
    let (pos, max) = match sidebar {
        Some(sb) => sb,
        None => page,
    };
    let next = if dir > 0 { (*pos - step).max(0) } else if dir < 0 { (*pos + step).min(max) } else { *pos };
    let moved = next != *pos;
    *pos = next;
    moved
}

/// Left press on the open dropdown's own parts. `Some(repaint)` = consumed and the popup
/// stays open (scrollbar track / thumb, search box, padding, "No matches" hint); `None` =
/// a row pick or a click elsewhere, handled by the caller.
fn dropdown_click(id: &str, layout: &FrameLayout, ui: &mut dropdown::DropdownUi, mx: i32, my: i32) -> Option<bool> {
    match id {
        "dd_sb" => {
            if let Some(sb) = layout.dropdown.as_ref().and_then(|g| g.scrollbar) {
                if let Some((grab, jumped)) = sb.on_press(mx, my) {
                    if let Some(ns) = jumped {
                        ui.scroll = ns.clamp(0, sb.max_scroll) as usize;
                    }
                    ui.drag = Some(grab);
                }
            }
            Some(true)
        }
        "dd_search" | "dd_body" | "dd_empty" => Some(false),
        _ => None,
    }
}

/// Pointer motion while the dropdown's scrollbar thumb is held; true if the list moved.
fn dropdown_drag(layout: &FrameLayout, ui: &mut dropdown::DropdownUi, my: i32) -> bool {
    let (Some(grab), Some(sb)) = (ui.drag, layout.dropdown.as_ref().and_then(|g| g.scrollbar)) else {
        return false;
    };
    let ns = sb.drag_scroll(my, grab).clamp(0, sb.max_scroll) as usize;
    let moved = ns != ui.scroll;
    ui.scroll = ns;
    moved
}

/// One key while a dropdown is open; returns true when something must be redrawn.
fn dropdown_key(st: &mut AppState, layout: &FrameLayout, key: dropdown::DdKey) -> bool {
    let Some(dd) = st.open_dropdown.as_ref() else {
        return false;
    };
    let cap = layout.dropdown.as_ref().map_or(dropdown::MAX_ROWS, |g| g.cap);
    let moves = matches!(
        key,
        dropdown::DdKey::Up | dropdown::DdKey::Down | dropdown::DdKey::PageUp | dropdown::DdKey::PageDown
            | dropdown::DdKey::Home | dropdown::DdKey::End
    );
    match st.dd_ui.key(dd, cap, key) {
        dropdown::DdAction::None => false,
        dropdown::DdAction::Redraw => {
            if moves && st.hover_id.as_deref().is_some_and(|h| h.starts_with("dd_pick:")) {
                // The keyboard owns the highlight now; drop the stale pointer hover.
                st.hover_id = None;
            }
            true
        }
        dropdown::DdAction::Close => {
            st.open_dropdown = None;
            st.dd_ui = dropdown::DropdownUi::default();
            true
        }
        dropdown::DdAction::Pick(val) => {
            let key = dd.key.clone();
            apply_dd_pick(st, &key, &val)
        }
    }
}

/// Apply an option picked in an open dropdown (click or Enter); `val` is the ORIGINAL value.
fn apply_dd_pick(st: &mut AppState, key: &str, val: &str) -> bool {
    st.open_dropdown = None;
    st.dd_ui = dropdown::DropdownUi::default();
    if key == "net_hotspot_source" {
        st.net_ui.hotspot_source = val.to_string();
        return true;
    }
    if key == "net_hotspot_band" {
        st.net_ui.hotspot_band = val.to_string();
        return true;
    }
    if key == "colour_mode" {
        match val {
            "light" => {
                st.custom_colour_mode = false;
                st.shell_light = true;
                st.apps_light = true;
                st.apply_theme_write();
            }
            "dark" => {
                st.custom_colour_mode = false;
                st.shell_light = false;
                st.apps_light = false;
                st.apply_theme_write();
            }
            "custom" => {
                st.custom_colour_mode = true;
            }
            _ => {}
        }
        return true;
    }
    if key == "net_hotspot_source" {
        st.net_ui.hotspot_source = val.to_string();
        return true;
    }
    if key == "net_hotspot_band" {
        st.net_ui.hotspot_band = val.to_string();
        return true;
    }
    if key == "advdisp_output" {
        st.adv_sel_output = Some(val.to_string());
        st.adv_sel_res = None;
        st.adv_sel_rate = None;
        st.adv_mode_msg.clear();
        return true;
    }
    if key == "advdisp_res" {
        if let Some((ws, hs)) = val.split_once('x') {
            if let (Ok(rw), Ok(rh)) = (ws.parse::<u32>(), hs.parse::<u32>()) {
                st.adv_sel_res = Some((rw, rh));
                st.adv_mode_msg.clear();
                // Pick highest offered refresh rate for the newly selected resolution
                let top_rate = st.async_data.lock().ok().and_then(|g| {
                    let info = g.adv_display.as_ref()?;
                    let out = st
                        .adv_sel_output
                        .as_deref()
                        .and_then(|n| info.outputs.iter().find(|o| o.output == n))
                        .or_else(|| info.outputs.first())?;
                    out.offered_rates(rw, rh, info.exact_xrandr_rates()).into_iter().next()
                });
                st.adv_sel_rate = top_rate;
            }
        }
        return true;
    }
    if key == "advdisp_mixed" {
        if let Some(m) = ScaleMode::parse(val) {
            st.adv_sel_mixed = Some(m);
            st.adv_mode_msg.clear();
        }
        return true;
    }
    if key == "advdisp_scale" {
        if let Some((out, v)) = val.rsplit_once('=') {
            if let Ok(v) = v.parse::<f64>() {
                st.adv_sel_scales.insert(out.to_string(), v);
                st.adv_mode_msg.clear();
            }
        }
        return true;
    }
    if key == "advdisp_rate" {
        if let Ok(r) = val.parse::<f64>() {
            st.adv_sel_rate = Some(r);
            st.adv_mode_msg.clear();
        }
        return true;
    }
    if handle_live_dd_pick(st, key, val) {
        return true;
    }
    for item in &st.page_items {
        if item.key == key {
            if let ItemKind::Choice { binding, .. } = &item.kind {
                let typed_val = binding.parse_choice_value(val);
                let _ = binding.write(typed_val);
                if key == "settings.icon_style" {
                    st.icon_style = val.to_string();
                } else if key == "settings.home_layout" {
                    st.home_layout = val.to_string();
                } else if key == "nightlight.location" {
                    st.status_banner = apply_nightlight_location(&st.page_items, val);
                } else if key == "display.scale" {
                    if let Ok(sf) = val.parse::<f64>() {
                        match sys_backends::propagate_scale_env(sf) {
                            Ok(msg) | Err(msg) => st.status_banner = msg,
                        }
                        st.save_scale_with_mode();
                    }
                }
            }
            break;
        }
    }
    true
}

fn handle_live_dd_pick(st: &mut AppState, key: &str, val: &str) -> bool {
    match key {
        "font_ui" | "font_mono" => {
            let (role, what) = if key == "font_ui" {
                (backends::FontRoleKey::Ui, "System UI font")
            } else {
                (backends::FontRoleKey::Mono, "Monospace font")
            };
            let fam = Some(val).filter(|v| *v != backends::FONT_AUTO_VALUE);
            st.status_banner = match backends::write_font_role(role, fam) {
                Ok(()) => format!(
                    "{what}: {}. Running apps switch live; some apps need a restart.",
                    fam.unwrap_or(backends::FONT_AUTO_LABEL)
                ),
                Err(e) => format!("Could not save the {}: {e}", what.to_lowercase()),
            };
            true
        }
        "advdisp_colorspace" => {
            let info_opt = st.async_data.lock().ok().and_then(|g| g.adv_display.clone());
            if let Some(info) = info_opt {
                match adv_display::set_color_space(&info, val) {
                    Ok(msg) => {
                        st.status_banner = msg;
                        st.trigger_adv_display_refresh();
                    }
                    Err(e) => st.status_banner = e,
                }
            }
            true
        }
        "advdisp_colorrange" => {
            let info_opt = st.async_data.lock().ok().and_then(|g| g.adv_display.clone());
            if let Some(info) = info_opt {
                match adv_display::set_color_range(&info, val) {
                    Ok(msg) => {
                        st.status_banner = msg;
                        st.trigger_adv_display_refresh();
                    }
                    Err(e) => st.status_banner = e,
                }
            }
            true
        }
        "advdisp_bitdepth" => {
            let info_opt = st.async_data.lock().ok().and_then(|g| g.adv_display.clone());
            if let Some(info) = info_opt {
                match adv_display::set_bit_depth(&info, val) {
                    Ok(msg) => {
                        st.status_banner = msg;
                        st.trigger_adv_display_refresh();
                    }
                    Err(e) => st.status_banner = e,
                }
            }
            true
        }
        "live_mouse_primary" => {
            let lh = val == "right";
            if let Ok(mut g) = st.async_data.lock() {
                if let Some(m) = g.mouse_state.as_mut() {
                    m.left_handed = lh;
                }
            }
            match sys_backends::set_mouse_left_handed(lh) {
                Ok(msg) | Err(msg) => st.status_banner = msg,
            }
            true
        }
        "live_sound_out_dev" | "live_sound_in_dev" => {
            let is_in = key == "live_sound_in_dev";
            match sys_backends::set_sound_default(is_in, val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("sound");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_upd_schedule" | "live_upd_day" | "live_upd_time" | "live_upd_what" | "live_upd_mode" => {
            let opt_k = match key {
                "live_upd_schedule" => "schedule",
                "live_upd_day" => "day",
                "live_upd_time" => "time",
                "live_upd_what" => "what",
                _ => "mode",
            };
            if let Ok(mut g) = st.async_data.lock() {
                if let Some(ua) = g.update_auto.as_mut() {
                    match opt_k {
                        "schedule" => ua.schedule = val.to_string(),
                        "day" => ua.day = val.parse().unwrap_or(0),
                        "time" => ua.time = val.to_string(),
                        "what" => ua.what = val.to_string(),
                        "mode" => ua.mode = val.to_string(),
                        _ => {}
                    }
                }
            }
            match sys_backends::set_update_auto_option(opt_k, val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("update_auto");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_bat_charge_limit" => {
            if let Ok(pct) = val.parse::<i64>() {
                match sys_backends::set_charge_limit(pct) {
                    Ok(msg) => {
                        st.status_banner = msg;
                        st.refresh_live_async("battery");
                    }
                    Err(e) => st.status_banner = e,
                }
            }
            true
        }
        "live_dt_tz" => {
            match sys_backends::set_timezone(val) {
                Ok(msg) => {
                    if let Ok(mut g) = st.async_data.lock() {
                        if let Some(t) = g.timelang_state.as_mut() {
                            t.timezone = val.to_string();
                        }
                    }
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_cursor_theme" | "live_cursor_size" => {
            let cur = st.async_data.lock().ok().and_then(|g| g.cursor_pick.clone());
            let Some(cur) = cur else {
                return true;
            };
            let next = if key == "live_cursor_theme" {
                cur.with_theme_in(&mouseprops::icon_search_dirs(), val)
            } else {
                match val.parse::<u32>() {
                    Ok(size) => mouseprops::CursorPick { size, ..cur },
                    Err(_) => return true,
                }
            };
            match mouseprops::apply_cursor_choice(&next.theme, next.size) {
                Ok(msg) => {
                    if let Ok(mut g) = st.async_data.lock() {
                        g.cursor_pick = Some(next);
                    }
                    st.status_banner = msg;
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_dt_clock" => {
            match sys_backends::set_region_format("clock", val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_dt_week" => {
            match sys_backends::set_region_format("week_start", val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_reg_country" => {
            match sys_backends::set_region_format("country", val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_reg_locale" => {
            match sys_backends::set_region_locale(val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_reg_date_fmt" => {
            match sys_backends::set_region_format("date_format", val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_reg_units" => {
            match sys_backends::set_region_format("units", val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_lang_display" => {
            apply_locale_live(st, val);
            true
        }
        "live_xkb_layouts" => {
            match sys_backends::set_xkb_layouts(val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "live_xkb_add" => {
            apply_layout_edit(st, &sys_backends::LayoutEdit::Add(val.to_string()));
            true
        }
        "live_xkb_switch" => {
            match sys_backends::set_xkb_switch_option(val) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        other if other.starts_with("live_defapp:") => {
            let cat_id = &other["live_defapp:".len()..];
            if let Some(spec) = sys_backends::DEFAULT_APP_CATEGORIES
                .iter()
                .find(|c| c.id == cat_id)
            {
                match sys_backends::set_default_app(val, spec.mimes) {
                    Ok(msg) => {
                        st.status_banner = msg;
                        st.refresh_live_async("defaultapps");
                    }
                    Err(e) => st.status_banner = e,
                }
            }
            true
        }
        "live_gpudrv_open_branch" => {
            st.gpu_drv_open_pkg = Some(val.to_string());
            st.gpu_drv_confirm_legacy = None;
            true
        }
        "live_gpudrv_prop_branch" => {
            st.gpu_drv_prop_pkg = Some(val.to_string());
            true
        }
        _ => false,
    }
}

fn handle_live_choice_open(st: &mut AppState, key: &str, h: &render::HitRect) -> bool {
    let mk_dd = |options: Vec<(String, String)>, current: String| OpenDropdown {
        key: key.to_string(),
        x: h.x,
        y: h.y + h.h,
        w: h.w,
        options,
        current,
    };
    let snap = st.async_data.lock().map(|g| g.clone()).unwrap_or_default();
    let loc = st.active_locale.as_str();
    match key {
        "font_ui" | "font_mono" => {
            let role = if key == "font_ui" { backends::FontRoleKey::Ui } else { backends::FontRoleKey::Mono };
            let cur = backends::read_font_role(role);
            let lists = snap.font_lists.unwrap_or_default();
            st.open_dropdown = Some(mk_dd(
                l10n::tr_font_dropdown_options(
                    loc,
                    backends::font_dropdown_options(lists.list(role), cur.as_deref()),
                ),
                cur.unwrap_or_default(),
            ));
            true
        }
        "advdisp_colorspace" => {
            let cur = snap
                .adv_display
                .as_ref()
                .map(|i| i.link.color_space_code.clone())
                .unwrap_or_else(|| "0".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("0".into(), l10n::tr_for(loc, "RGB").into()),
                    ("2".into(), l10n::tr_for(loc, "YCbCr 4:4:4").into()),
                    ("1".into(), l10n::tr_for(loc, "YCbCr 4:2:2").into()),
                ],
                cur,
            ));
            true
        }
        "advdisp_colorrange" => {
            let cur = snap
                .adv_display
                .as_ref()
                .map(|i| i.link.color_range_code.clone())
                .unwrap_or_else(|| "0".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("0".into(), l10n::tr_for(loc, "Full (0–255)").into()),
                    ("1".into(), l10n::tr_for(loc, "Limited (16–235)").into()),
                ],
                cur,
            ));
            true
        }
        "advdisp_bitdepth" => {
            if let Some(ref info) = snap.adv_display {
                if info.nvidia_active && info.has_nvidia_settings {
                    st.open_dropdown = Some(mk_dd(
                        vec![
                            ("0".into(), l10n::tr_for(loc, "Auto").into()),
                            ("1".into(), l10n::tr_for(loc, "6-bit").into()),
                            ("2".into(), l10n::tr_for(loc, "8-bit").into()),
                            ("3".into(), l10n::tr_for(loc, "10-bit").into()),
                        ],
                        info.link.dither_depth_code.clone(),
                    ));
                } else {
                    st.open_dropdown = Some(mk_dd(
                        vec![
                            ("8".into(), l10n::tr_choice_label(loc, "8-bit").into_owned()),
                            ("10".into(), l10n::tr_choice_label(loc, "10-bit").into_owned()),
                            ("12".into(), l10n::tr_choice_label(loc, "12-bit").into_owned()),
                        ],
                        info.link.max_bpc_prop.unwrap_or(8).to_string(),
                    ));
                }
            }
            true
        }
        "live_mouse_primary" => {
            let cur = if snap.mouse_state.as_ref().is_some_and(|m| m.left_handed) {
                "right"
            } else {
                "left"
            };
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("left".into(), l10n::tr_for(loc, "Left").into()),
                    ("right".into(), l10n::tr_for(loc, "Right").into()),
                ],
                cur.into(),
            ));
            true
        }
        "live_sound_out_dev" => {
            if let Some(ref snd) = snap.sound_state {
                let opts: Vec<(String, String)> = snd
                    .outputs
                    .iter()
                    .map(|d| (d.name.clone(), d.title.clone()))
                    .collect();
                let cur = snd
                    .current_output()
                    .map(|d| d.name.clone())
                    .unwrap_or_default();
                if !opts.is_empty() {
                    st.open_dropdown = Some(mk_dd(opts, cur));
                }
            }
            true
        }
        "live_sound_in_dev" => {
            if let Some(ref snd) = snap.sound_state {
                let opts: Vec<(String, String)> = snd
                    .inputs
                    .iter()
                    .map(|d| (d.name.clone(), d.title.clone()))
                    .collect();
                let cur = snd
                    .current_input()
                    .map(|d| d.name.clone())
                    .unwrap_or_default();
                if !opts.is_empty() {
                    st.open_dropdown = Some(mk_dd(opts, cur));
                }
            }
            true
        }
        "live_upd_schedule" => {
            let cur = snap
                .update_auto
                .as_ref()
                .map(|u| u.schedule.clone())
                .unwrap_or_else(|| "daily".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("daily".into(), l10n::tr_for(loc, "Every day").into()),
                    ("weekly".into(), l10n::tr_for(loc, "Once a week").into()),
                ],
                cur,
            ));
            true
        }
        "live_upd_day" => {
            let cur = snap
                .update_auto
                .as_ref()
                .map(|u| u.day.to_string())
                .unwrap_or_else(|| "0".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("0".into(), l10n::tr_for(loc, "Monday").into()),
                    ("1".into(), l10n::tr_for(loc, "Tuesday").into()),
                    ("2".into(), l10n::tr_for(loc, "Wednesday").into()),
                    ("3".into(), l10n::tr_for(loc, "Thursday").into()),
                    ("4".into(), l10n::tr_for(loc, "Friday").into()),
                    ("5".into(), l10n::tr_for(loc, "Saturday").into()),
                    ("6".into(), l10n::tr_for(loc, "Sunday").into()),
                ],
                cur,
            ));
            true
        }
        "live_upd_time" => {
            let cur = snap
                .update_auto
                .as_ref()
                .map(|u| u.time.clone())
                .unwrap_or_else(|| "03:30".into());
            let mut opts: Vec<(String, String)> = ["02:00", "03:00", "03:30", "04:00", "05:00", "12:00", "22:00"]
                .iter()
                .map(|t| ((*t).to_string(), (*t).to_string()))
                .collect();
            if !opts.iter().any(|(k, _)| k == &cur) {
                opts.insert(0, (cur.clone(), cur.clone()));
            }
            st.open_dropdown = Some(mk_dd(opts, cur));
            true
        }
        "live_upd_what" => {
            let cur = snap
                .update_auto
                .as_ref()
                .map(|u| u.what.clone())
                .unwrap_or_else(|| "security".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("security".into(), l10n::tr_for(loc, "Security updates only").into()),
                    ("all".into(), l10n::tr_for(loc, "All updates").into()),
                ],
                cur,
            ));
            true
        }
        "live_upd_mode" => {
            let cur = snap
                .update_auto
                .as_ref()
                .map(|u| u.mode.clone())
                .unwrap_or_else(|| "notify".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("notify".into(), l10n::tr_for(loc, "Check and tell me").into()),
                    ("install".into(), l10n::tr_for(loc, "Check and install").into()),
                ],
                cur,
            ));
            true
        }
        "live_bat_charge_limit" => {
            if let Some(ref b) = snap.battery_state {
                let opts: Vec<(String, String)> = b
                    .charge_limit_choices
                    .iter()
                    .map(|&p| {
                        let lbl = if p == 100 {
                            l10n::tr_for(loc, "100% (no limit)").to_string()
                        } else if p == 80 {
                            l10n::tr_for(loc, "80% (recommended)").to_string()
                        } else {
                            format!("{p}%")
                        };
                        (p.to_string(), lbl)
                    })
                    .collect();
                let cur = b.charge_limit_current.unwrap_or(100).to_string();
                st.open_dropdown = Some(mk_dd(opts, cur));
            }
            true
        }
        "live_dt_tz" => {
            let cur = snap.timelang_state.as_ref().map(|t| t.timezone.clone()).unwrap_or_default();
            let opts = sys_backends::timezone_options(sys_backends::list_timezones(), &cur);
            st.open_dropdown = Some(mk_dd(opts, cur));
            true
        }
        "live_cursor_theme" => {
            if let Some(cp) = snap.cursor_pick.as_ref() {
                st.open_dropdown = Some(mk_dd(cp.themes.clone(), cp.theme.clone()));
            }
            true
        }
        "live_cursor_size" => {
            if let Some(cp) = snap.cursor_pick.as_ref() {
                let opts = cp
                    .sizes
                    .iter()
                    .map(|s| (s.to_string(), l10n::tr_cursor_size_label(loc, *s)))
                    .collect();
                st.open_dropdown = Some(mk_dd(opts, cp.size.to_string()));
            }
            true
        }
        "live_dt_clock" => {
            let cur = snap
                .timelang_state
                .as_ref()
                .map(|t| t.clock_mode.clone())
                .unwrap_or_else(|| "system".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("system".into(), l10n::tr_for(loc, "Follow regional format").into()),
                    ("24".into(), l10n::tr_for(loc, "24-hour").into()),
                    ("12".into(), l10n::tr_for(loc, "12-hour (AM / PM)").into()),
                ],
                cur,
            ));
            true
        }
        "live_dt_week" => {
            let cur = snap
                .timelang_state
                .as_ref()
                .map(|t| t.week_start.clone())
                .unwrap_or_else(|| "system".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("system".into(), l10n::tr_for(loc, "Follow regional format").into()),
                    ("monday".into(), l10n::tr_for(loc, "Monday").into()),
                    ("sunday".into(), l10n::tr_for(loc, "Sunday").into()),
                    ("saturday".into(), l10n::tr_for(loc, "Saturday").into()),
                ],
                cur,
            ));
            true
        }
        "live_reg_country" => {
            let cur = snap
                .timelang_state
                .as_ref()
                .map(|t| t.region_country.clone())
                .unwrap_or_else(|| "UA".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("UA".into(), l10n::tr_for(loc, "Ukraine").into()),
                    ("US".into(), l10n::tr_for(loc, "United States").into()),
                    ("GB".into(), l10n::tr_for(loc, "United Kingdom").into()),
                    ("DE".into(), l10n::tr_for(loc, "Germany").into()),
                    ("PL".into(), l10n::tr_for(loc, "Poland").into()),
                    ("CA".into(), l10n::tr_for(loc, "Canada").into()),
                    ("FR".into(), l10n::tr_for(loc, "France").into()),
                    ("JP".into(), l10n::tr_for(loc, "Japan").into()),
                    ("system".into(), l10n::tr_for(loc, "Match system locale").into()),
                ],
                cur,
            ));
            true
        }
        "live_reg_locale" => {
            let (cur, mut locs) = snap
                .timelang_state
                .as_ref()
                .map(|t| (t.region_dates.clone(), t.installed_locales.clone()))
                .unwrap_or_else(|| ("system".into(), Vec::new()));
            for common in ["en_US.UTF-8", "en_GB.UTF-8", "uk_UA.UTF-8", "de_DE.UTF-8", "pl_PL.UTF-8"] {
                if !locs.iter().any(|l| l == common) {
                    locs.push(common.to_string());
                }
            }
            let mut opts = vec![("system".into(), l10n::tr_for(loc, "Follow system locale").into())];
            for l in locs {
                opts.push((l.clone(), l));
            }
            st.open_dropdown = Some(mk_dd(opts, cur));
            true
        }
        "live_reg_date_fmt" => {
            let cur = snap
                .timelang_state
                .as_ref()
                .map(|t| t.region_date_fmt.clone())
                .unwrap_or_else(|| "DD.MM.YYYY".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("DD.MM.YYYY".into(), l10n::tr_region_date_option(loc, "DD.MM.YYYY", "DD.MM.YYYY (02.12.2026)").into()),
                    ("YYYY-MM-DD".into(), l10n::tr_region_date_option(loc, "YYYY-MM-DD", "YYYY-MM-DD (2026-12-02)").into()),
                    ("MM/DD/YYYY".into(), l10n::tr_region_date_option(loc, "MM/DD/YYYY", "MM/DD/YYYY (12/02/2026)").into()),
                    ("DD/MM/YYYY".into(), l10n::tr_region_date_option(loc, "DD/MM/YYYY", "DD/MM/YYYY (02/12/2026)").into()),
                ],
                cur,
            ));
            true
        }
        "live_reg_units" => {
            let cur = snap
                .timelang_state
                .as_ref()
                .map(|t| t.region_units.clone())
                .unwrap_or_else(|| "metric".into());
            st.open_dropdown = Some(mk_dd(
                vec![
                    ("metric".into(), l10n::tr_for(loc, "Metric (km, °C, kg)").into()),
                    ("imperial".into(), l10n::tr_for(loc, "Imperial (mi, °F, lb)").into()),
                ],
                cur,
            ));
            true
        }
        "live_lang_display" => {
            let cur = st
                .lang_draft
                .clone()
                .unwrap_or_else(|| st.active_locale.clone());
            st.open_dropdown = Some(mk_dd(lang_picker::dropdown_options(), cur));
            true
        }
        "live_xkb_layouts" => {
            let cur = snap
                .timelang_state
                .as_ref()
                .map(|t| t.xkb_layout.clone())
                .unwrap_or_else(|| "us,ua".into());
            let mut opts: Vec<(String, String)> = sys_backends::KEYBOARD_LAYOUT_CHOICES
                .iter()
                .map(|(k, _)| ((*k).to_string(), l10n::tr_xkb_layouts_preset_label(loc, k)))
                .collect();
            if !cur.is_empty() && !opts.iter().any(|(k, _)| k == &cur) {
                opts.insert(0, (cur.clone(), l10n::tr_xkb_layouts_preset_label(loc, &cur)));
            }
            st.open_dropdown = Some(mk_dd(opts, cur));
            true
        }
        "live_xkb_add" => {
            let active = snap
                .timelang_state
                .as_ref()
                .map(|t| sys_backends::active_layout_pairs(&t.xkb_layout, &t.xkb_variant))
                .unwrap_or_default();
            if active.len() < sys_backends::MAX_XKB_GROUPS {
                let opts = sys_backends::add_layout_options(&active)
                    .into_iter()
                    .map(|(code, _)| {
                        let desc = l10n::tr_xkb_layouts_desc(loc, &code, "");
                        (code.clone(), format!("{desc} ({code})"))
                    })
                    .collect();
                st.open_dropdown = Some(mk_dd(opts, String::new()));
            }
            true
        }
        "live_xkb_switch" => {
            let cur_sw = snap
                .timelang_state
                .as_ref()
                .map_or_else(|| sys_backends::DEFAULT_LAYOUT_SWITCH.to_string(), |t| t.xkb_switch.clone());
            let cur = if cur_sw.is_empty() { "none".to_string() } else { cur_sw };
            let mut opts: Vec<(String, String)> = sys_backends::KEYBOARD_SWITCH_CHOICES
                .iter()
                .map(|(k, l)| ((*k).to_string(), l10n::tr_xkb_switch_label(loc, l).into_owned()))
                .collect();
            if !opts.iter().any(|(k, _)| k == &cur) {
                opts.insert(0, (cur.clone(), l10n::tr_xkb_switch_label(loc, &sys_backends::switch_label(&cur)).into_owned()));
            }
            st.open_dropdown = Some(mk_dd(opts, cur));
            true
        }
        other if other.starts_with("live_defapp:") => {
            let cat_id = &other["live_defapp:".len()..];
            if let Some(ref rows) = snap.default_apps {
                if let Some(row) = rows.iter().find(|r| r.id == cat_id) {
                    if !row.options.is_empty() {
                        st.open_dropdown = Some(mk_dd(row.options.clone(), row.current_desktop.clone()));
                    }
                }
            }
            true
        }
        "live_gpudrv_open_branch" => {
            if let Some(ref gd) = snap.gpu_drivers {
                let legacy_only = gd.legacy_nvidia_only();
                let opts = gpu_drivers::branch_dropdown_options(
                    loc,
                    &gd.open_branches,
                    gd.installed_branch.as_deref(),
                    true,
                    legacy_only,
                );
                let cur = gpu_drivers::resolve_selected_branch(
                    &gd.open_branches,
                    st.gpu_drv_open_pkg.as_deref(),
                    gd.installed_branch.as_deref(),
                )
                .map(|b| b.package.clone())
                .unwrap_or_default();
                if !opts.is_empty() {
                    st.open_dropdown = Some(mk_dd(opts, cur));
                }
            }
            true
        }
        "live_gpudrv_prop_branch" => {
            if let Some(ref gd) = snap.gpu_drivers {
                let opts = gpu_drivers::branch_dropdown_options(
                    loc,
                    &gd.proprietary_branches,
                    gd.installed_branch.as_deref(),
                    false,
                    gd.legacy_nvidia_only(),
                );
                let cur = gpu_drivers::resolve_selected_branch(
                    &gd.proprietary_branches,
                    st.gpu_drv_prop_pkg.as_deref(),
                    gd.installed_branch.as_deref(),
                )
                .map(|b| b.package.clone())
                .unwrap_or_default();
                if !opts.is_empty() {
                    st.open_dropdown = Some(mk_dd(opts, cur));
                }
            }
            true
        }
        _ => false,
    }
}

/// The Laptop page's buttons and switches (`live:laptop_*`).
fn handle_laptop_action(st: &mut AppState, act: &str) -> bool {
    let cur = st.async_data.lock().ok().and_then(|g| g.laptop_state.clone());
    let Some(cur) = cur else {
        return act.starts_with("laptop_");
    };
    let result = if act == "laptop_cpu" {
        sys_backends::set_cpu_power_unlock(!cur.cpu_power.unlocked)
    } else if act == "laptop_psr" {
        sys_backends::set_intel_psr_fix(!cur.intel_psr.disabled)
    } else if let Some(mode) = act.strip_prefix("laptop_fan:") {
        if cur.fan.current == mode {
            return true;
        }
        sys_backends::set_fan_profile(mode)
    } else if let Some(pct) = act.strip_prefix("laptop_charge:") {
        let Ok(pct) = pct.parse::<i64>() else {
            return true;
        };
        if cur.charge_limit.percent.map(i64::from) == Some(pct) {
            return true;
        }
        sys_backends::set_charge_limit(pct)
    } else if let Some(key) = act.strip_prefix("laptop_extra:") {
        let on = cur.extras.iter().find(|e| e.key == key).is_some_and(|e| e.enabled);
        sys_backends::set_laptop_extra(key, !on)
    } else {
        return false;
    };
    match result {
        Ok(msg) => {
            st.status_banner = msg;
            st.refresh_live_async("laptop");
            st.refresh_live_async("battery");
        }
        Err(e) => st.status_banner = e,
    }
    true
}

/// Hits that arm on `ButtonPress` and fire strictly on matching `ButtonRelease`.
///
/// Immediate-on-press controls (sliders, scrollbars, text inputs, dropdown-open triggers,
/// dropdown popup parts, and passive viewports) return `false`; every button, toggle, link,
/// pill, stepper, expander, and nav item returns `true`.
fn arms_on_release(id: &str) -> bool {
    if id == "choice:live_xkb_add" {
        return true;
    }
    if matches!(
        id,
        "search"
            | "lang_search"
            | "lang_sb"
            | "lang_list_viewport"
            | "scrollbar:thumb"
            | "scrollbar:track"
            | "sidebar_scrollbar:thumb"
            | "sidebar_scrollbar:track"
            | "dd_sb"
            | "dd_search"
            | "dd_body"
            | "dd_empty"
    ) || id.starts_with("slider:")
        || id.starts_with("text:")
        || id.starts_with("net_field:")
        || id.starts_with("choice:")
        || id.starts_with("dd_pick:")
    {
        return false;
    }
    !id.is_empty()
}

/// The card's clock range and the controls' state (the draft, else what is applied).
fn gpu_clk_current(st: &AppState) -> Option<(gpu_clocks::ClockInfo, gpu_clocks::ClockDraft)> {
    let info = st.async_data.lock().ok()?.gpu_clocks.as_ref()?.clocks.clone()?;
    let d = st.gpu_clk_draft.unwrap_or_else(|| gpu_clocks::ClockDraft::from_info(&info));
    Some((info, d))
}

/// Run `SetClockPolicy` off the UI thread (a polkit prompt may wait for the user), then re-read.
fn start_gpu_clock_apply(st: &mut AppState, req: gpu_clocks::ClockRequest) {
    let Ok(mut g) = st.async_data.lock() else {
        return;
    };
    if g.gpu_clk_busy {
        return;
    }
    g.gpu_clk_busy = true;
    g.gpu_clk_result = None;
    drop(g);
    let ad = Arc::clone(&st.async_data);
    let wake_w = st.wake_w;
    std::thread::spawn(move || {
        let res = gpu_clocks::set_clock_policy(req);
        let fresh = gpu_clocks::load();
        if let Ok(mut g) = ad.lock() {
            g.gpu_clk_busy = false;
            g.gpu_clk_result = Some(match res {
                Ok(m) => (true, m),
                Err(e) => (false, e),
            });
            if fresh.is_some() {
                g.gpu_clocks = fresh;
            }
        }
        wake_fd(wake_w);
    });
}

/// The GPU Performance section's buttons; false = not one of them.
fn handle_gpu_clock_action(st: &mut AppState, act: &str) -> bool {
    use gpu_clocks::ClockMode;
    if let Some(n) = act.strip_prefix("pmz_mode:") {
        let Ok(mode) = n.parse::<u8>() else {
            return true;
        };
        let follow = st
            .async_data
            .lock()
            .ok()
            .and_then(|g| g.gpu_clocks.as_ref().map(|c| c.powermizer.follow_plan))
            .unwrap_or(true);
        let res = gpu_clocks::set_powermizer(mode, follow);
        if let Ok(mut g) = st.async_data.lock() {
            if let Some(c) = g.gpu_clocks.as_mut() {
                if res.is_ok() {
                    c.powermizer.mode = mode.min(2);
                    c.powermizer_live = Some(mode.min(2));
                }
            }
            g.gpu_clk_result = Some(match &res {
                Ok(m) => (true, m.clone()),
                Err(e) => (false, e.clone()),
            });
        }
        return true;
    }
    if act == "pmz_follow" {
        let cfg = st.async_data.lock().ok().and_then(|mut g| {
            let c = g.gpu_clocks.as_mut()?;
            c.powermizer.follow_plan = !c.powermizer.follow_plan;
            Some(c.powermizer)
        });
        if let Some(cfg) = cfg {
            let res = gpu_clocks::set_powermizer_follow(cfg);
            if let Ok(mut g) = st.async_data.lock() {
                g.gpu_clk_result = Some(match res {
                    Ok(m) => (true, m),
                    Err(e) => (false, e),
                });
            }
        }
        return true;
    }
    let Some(rest) = act.strip_prefix("gpuclk_") else {
        return false;
    };
    if rest == "refresh" {
        st.gpu_clk_draft = None;
        if let Ok(mut g) = st.async_data.lock() {
            g.gpu_clk_result = None;
        }
        st.refresh_live_async("gpu_clocks");
        return true;
    }
    let Some((info, mut d)) = gpu_clk_current(st) else {
        return true;
    };
    match rest {
        "apply" => {
            start_gpu_clock_apply(st, d.request(&info));
            return true;
        }
        "reset" => {
            let mut stock = d;
            stock.mode = ClockMode::Stock;
            stock.cap_on = false;
            stock.persist = false;
            st.gpu_clk_draft = None;
            start_gpu_clock_apply(st, stock.request(&info));
            return true;
        }
        "persist" => d.persist = !d.persist,
        "floor_dec" | "floor_inc" => d.nudge_floor(&info, rest == "floor_inc"),
        "cap_dec" | "cap_inc" => d.nudge_cap(&info, rest == "cap_inc"),
        "cap:on" => d.cap_on = true,
        "cap:off" => d.cap_on = false,
        _ => match rest.strip_prefix("mode:").and_then(ClockMode::parse) {
            Some(m) => d.mode = m,
            None => return true,
        },
    }
    st.gpu_clk_draft = Some(d);
    true
}

/// GPU Tuning: discover the cards (sysfs only), then ask the NVIDIA driver only when a card is awake.
fn load_gpu_tuning_into(ad: &Arc<Mutex<AsyncData>>) {
    let gt = gpu_tuning::discover();
    let nv = gpu_tuning::if_nvidia_awake(&gt, || (gpu_clocks::load(), sys_backends::load_gpu_power_limit()));
    if let Ok(mut g) = ad.lock() {
        let (gc, gp) = nv.unwrap_or((None, None));
        g.gpu_clocks = gc;
        g.gpu_power = gp;
        g.gpu_tuning = Some(gt);
    }
}

/// The GPU switcher, the AMD DPM presets and Refresh.
fn handle_gpu_tuning_action(st: &mut AppState, act: &str) {
    if let Some(i) = act.strip_prefix("sel:").and_then(|n| n.parse::<usize>().ok()) {
        st.gpu_sel = Some(i);
        return;
    }
    if act == "refresh" {
        st.gpu_clk_draft = None;
        st.gpu_pl_draft = None;
        if let Ok(mut g) = st.async_data.lock() {
            g.gpu_clk_result = None;
        }
        st.refresh_live_async("gpu_tuning");
        return;
    }
    let Some(plan) = act.strip_prefix("amd:").map(str::to_string) else {
        return;
    };
    let Ok(mut g) = st.async_data.lock() else {
        return;
    };
    if g.gpu_clk_busy {
        return;
    }
    g.gpu_clk_busy = true;
    g.gpu_clk_result = None;
    drop(g);
    let ad = Arc::clone(&st.async_data);
    let wake_w = st.wake_w;
    std::thread::spawn(move || {
        let res = gpu_tuning::apply_power_plan(&plan);
        let fresh = gpu_tuning::discover();
        if let Ok(mut g) = ad.lock() {
            g.gpu_clk_busy = false;
            g.gpu_clk_result = Some(match res {
                Ok(m) => (true, m),
                Err(e) => (false, e),
            });
            g.gpu_tuning = Some(fresh);
        }
        wake_fd(wake_w);
    });
}

/// Handle `live:gpudrv_*` actions for System → Graphics Drivers.
fn handle_gpu_drivers_action(st: &mut AppState, act: &str) {
    if act == "refresh" {
        st.gpu_drv_confirm_legacy = None;
        if let Ok(mut g) = st.async_data.lock() {
            g.gpu_drv_result = None;
        }
        st.refresh_live_async("gpu_drivers");
        return;
    }
    if act == "cancel_warn" {
        st.gpu_drv_confirm_legacy = None;
        return;
    }
    if let Some(pkg) = act.strip_prefix("warn:") {
        st.gpu_drv_confirm_legacy = Some(pkg.to_string());
        return;
    }
    if act == "reboot_later" {
        if let Ok(mut g) = st.async_data.lock() {
            g.gpu_drv_needs_reboot = false;
        }
        return;
    }
    if act == "reboot_now" {
        if let Some(dry) = gpu_drivers::dry_run_reason() {
            st.set_status(dry, BannerKind::Info);
            return;
        }
        let argv = nfua_common_rs::session::leave_argv(nfua_common_rs::session::Leave::Reboot);
        if let Some((prog, args)) = argv.split_first() {
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let msg = backends::spawn_external(prog, &arg_refs);
            if !msg.is_empty() {
                st.set_status(msg, BannerKind::Info);
            }
        }
        return;
    }

    if let Some(dry) = gpu_drivers::dry_run_reason() {
        st.gpu_drv_confirm_legacy = None;
        st.set_status(dry.clone(), BannerKind::Info);
        if let Ok(mut g) = st.async_data.lock() {
            g.gpu_drv_result = Some((false, dry));
        }
        return;
    }

    let (snapshot, busy) = match st.async_data.lock() {
        Ok(g) => (g.gpu_drivers.clone(), g.gpu_drv_busy),
        Err(_) => return,
    };
    if busy {
        return;
    }

    if let Some(track) = act.strip_prefix("boot:").map(str::to_string) {
        if let Ok(mut g) = st.async_data.lock() {
            g.gpu_drv_busy = true;
            g.gpu_drv_stage = Some(pkg_install::Stage::Authorizing);
            g.gpu_drv_result = None;
        }
        let ad = Arc::clone(&st.async_data);
        let wake_w = st.wake_w;
        std::thread::spawn(move || {
            let backend = gpu_drivers::SystemDriverBackend::default();
            let res = gpu_drivers::set_boot_track_with(&backend, &track);
            let fresh = gpu_drivers::load_state_with(&backend);
            if let Ok(mut g) = ad.lock() {
                g.gpu_drv_busy = false;
                g.gpu_drv_stage = None;
                match res {
                    Ok(out) => {
                        g.gpu_drv_result = Some((true, out.message));
                        g.gpu_drv_needs_reboot = out.needs_reboot && track != "stock";
                    }
                    Err(e) => g.gpu_drv_result = Some((false, e)),
                }
                g.gpu_drivers = Some(fresh);
            }
            wake_fd(wake_w);
        });
        return;
    }

    let Some(state) = snapshot else {
        return;
    };
    st.gpu_drv_confirm_legacy = None;

    enum DriverJob {
        Apt(String),
        Mesa,
        Undo,
    }
    let job = if let Some(pkg) = act.strip_prefix("apt:") {
        DriverJob::Apt(pkg.to_string())
    } else if act == "mesa" {
        DriverJob::Mesa
    } else if act == "undo" {
        DriverJob::Undo
    } else {
        return;
    };

    if let Ok(mut g) = st.async_data.lock() {
        g.gpu_drv_busy = true;
        g.gpu_drv_stage = Some(pkg_install::Stage::Authorizing);
        g.gpu_drv_result = None;
    }
    let ad = Arc::clone(&st.async_data);
    let wake_w = st.wake_w;
    std::thread::spawn(move || {
        let backend = gpu_drivers::SystemDriverBackend::default();
        let res = pkg_install::HelperPkg::system().and_then(|pkg| {
            let mut on_stage = |stage| {
                if let Ok(mut g) = ad.lock() {
                    g.gpu_drv_stage = Some(stage);
                }
                wake_fd(wake_w);
            };
            match job {
                DriverJob::Apt(ref target) => {
                    gpu_drivers::switch_apt_branch_with(&backend, &pkg, &state, target, &mut on_stage)
                }
                DriverJob::Mesa => {
                    gpu_drivers::switch_to_mesa_with(&backend, &pkg, &state, &mut on_stage)
                }
                DriverJob::Undo => {
                    gpu_drivers::undo_last_apt_switch_with(&backend, &pkg, &state, &mut on_stage)
                }
            }
        });
        let fresh = gpu_drivers::load_state_with(&backend);
        if let Ok(mut g) = ad.lock() {
            g.gpu_drv_busy = false;
            g.gpu_drv_stage = None;
            match res {
                Ok(out) => {
                    g.gpu_drv_result = Some((true, out.message));
                    if out.needs_reboot {
                        g.gpu_drv_needs_reboot = true;
                    }
                }
                Err(e) => g.gpu_drv_result = Some((false, e.summary())),
            }
            g.gpu_drivers = Some(fresh);
        }
        wake_fd(wake_w);
    });
}

/// The CPU's range and the controls' state (the draft, else what is applied).
fn cpu_clk_current(st: &AppState) -> Option<(cpu_clocks::CpuClockInfo, cpu_clocks::CpuDraft)> {
    let info = st.async_data.lock().ok()?.cpu_clocks.as_ref()?.info.clone();
    if !info.available {
        return None;
    }
    let d = st.cpu_draft.clone().unwrap_or_else(|| cpu_clocks::CpuDraft::from_info(&info));
    Some((info, d))
}

/// Run `SetCpuClockPolicy` off the UI thread (a polkit prompt may wait), then re-read.
fn start_cpu_clock_apply(st: &mut AppState, req: cpu_clocks::CpuRequest) {
    let Ok(mut g) = st.async_data.lock() else {
        return;
    };
    if g.cpu_busy {
        return;
    }
    g.cpu_busy = true;
    g.cpu_result = None;
    drop(g);
    let ad = Arc::clone(&st.async_data);
    let wake_w = st.wake_w;
    std::thread::spawn(move || {
        let res = cpu_clocks::set_cpu_clock_policy(&req);
        let fresh = cpu_clocks::load();
        if let Ok(mut g) = ad.lock() {
            g.cpu_busy = false;
            g.cpu_result = Some(match res {
                Ok(m) => (true, m),
                Err(e) => (false, e),
            });
            g.cpu_clocks = Some(fresh);
        }
        wake_fd(wake_w);
    });
}

/// The CPU Clocks cockpit's buttons (`act` without the `cpuclk_` prefix).
fn handle_cpu_clock_action(st: &mut AppState, act: &str) {
    use cpu_clocks::{CpuDraft, CpuMode};
    if act == "refresh" {
        st.cpu_draft = None;
        if let Ok(mut g) = st.async_data.lock() {
            g.cpu_result = None;
        }
        st.refresh_live_async("cpu_clocks");
        return;
    }
    let Some((info, mut d)) = cpu_clk_current(st) else {
        return;
    };
    match act {
        "apply" => {
            start_cpu_clock_apply(st, d.request(&info));
            return;
        }
        "reset" => {
            st.cpu_draft = None;
            start_cpu_clock_apply(st, CpuDraft::stock(&info).request(&info));
            return;
        }
        "persist" => d.persist = !d.persist,
        "turbo" => d.toggle_turbo(&info),
        "floor_dec" | "floor_inc" => d.nudge_floor(&info, act == "floor_inc"),
        "cap_dec" | "cap_inc" => d.nudge_cap(&info, act == "cap_inc"),
        _ => {
            if let Some(m) = act.strip_prefix("mode:").and_then(CpuMode::parse) {
                if m == CpuMode::Custom {
                    d.set_floor(&info, d.resolve(&info).0);
                } else {
                    d.mode = m;
                }
            } else if let Some(g) = act.strip_prefix("gov:") {
                d.set_governor(&info, g);
            } else if let Some(e) = act.strip_prefix("epp:") {
                d.set_epp(&info, e);
            } else {
                return;
            }
        }
    }
    st.cpu_draft = Some(d);
}

/// The active layouts as the Keyboard page shows them.
fn shown_layout_pairs(st: &AppState) -> Vec<sys_backends::LayoutPair> {
    st.async_data
        .lock()
        .ok()
        .and_then(|g| g.timelang_state.as_ref().map(|t| sys_backends::active_layout_pairs(&t.xkb_layout, &t.xkb_variant)))
        .unwrap_or_default()
}

/// Add / remove / reorder one layout of the shown list, save it and show the result at once.
fn apply_layout_edit(st: &mut AppState, edit: &sys_backends::LayoutEdit) {
    let next = match sys_backends::edit_layout_pairs(&shown_layout_pairs(st), edit) {
        Ok(v) => v,
        Err(e) => {
            st.status_banner = e;
            return;
        }
    };
    match sys_backends::set_xkb_layout_pairs(&next) {
        Ok(msg) => {
            if let Ok(mut g) = st.async_data.lock() {
                if let Some(t) = g.timelang_state.as_mut() {
                    t.xkb_layout = next.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>().join(",");
                    let vars: Vec<&str> = next.iter().map(|(_, v)| v.as_str()).collect();
                    t.xkb_variant = if vars.iter().all(|v| v.is_empty()) { String::new() } else { vars.join(",") };
                }
            }
            st.status_banner = msg;
            if !backends::is_sandboxed() {
                st.refresh_live_async("timelang");
            }
        }
        Err(e) => st.status_banner = e,
    }
}

/// Which armed hit a left release at `(mx, my)` should run: the same one still under the pointer.
fn released_on_armed(armed: &str, hits: &[render::HitRect], mx: i32, my: i32) -> bool {
    hits.iter().rev().find(|h| h.contains(mx, my)).is_some_and(|h| h.id == armed)
}

fn persist_a11y_update(st: &mut AppState, applied_msg: String) {
    match a11y_page::save_config(&st.a11y_cfg) {
        Ok(a11y_page::A11ySaveOutcome::Saved(_)) => st.status_banner = applied_msg,
        Ok(a11y_page::A11ySaveOutcome::DryRun(msg)) => st.status_banner = msg,
        Err(e) => st.status_banner = format!("Could not save accessibility settings: {e}"),
    }
}

fn apply_pin_fastest_sync_click(
    cfg_dir: &Path,
    loaded_outs: Option<&[mixed_hz::RandrOutput]>,
    next: bool,
) -> (String, Option<mixed_hz::ActiveSyncStatus>) {
    let pref_res = mixed_hz::write_pin_fastest_enabled(cfg_dir, next);
    let Some(outs) = loaded_outs else {
        // Guard click-before-load: only save preference without wiping an existing drop-in when
        // turning ON before `adv_display` has finished probing active RandR outputs.
        if !next {
            let dropin_res = mixed_hz::persist_sync_dropin_at(cfg_dir, &[], false);
            mixed_hz::propagate_sync_env(cfg_dir, None);
            let banner = match (pref_res, dropin_res) {
                (_, Ok(mixed_hz::SyncPersistOutcome::DryRun(msg))) => msg,
                (Ok(_), Ok(mixed_hz::SyncPersistOutcome::Removed { .. })) => {
                    format!(
                        "Disabled fastest-display GPU sync pin and removed {}.",
                        mixed_hz::DROPIN_FILENAME
                    )
                }
                (Ok(msg), Ok(_)) => msg,
                (Err(e), _) | (_, Err(e)) => e,
            };
            return (banner, None);
        }
        return (pref_res.unwrap_or_else(|e| e), None);
    };

    let dropin_res = mixed_hz::persist_sync_dropin_at(cfg_dir, outs, next);
    let hz_plan = mixed_hz::plan_mixed_hz(outs);
    let dev_to_prop = if next && hz_plan.is_mixed_hz {
        hz_plan.fastest_output.as_ref().map(|f| f.name.as_str())
    } else {
        None
    };
    mixed_hz::propagate_sync_env(cfg_dir, dev_to_prop);
    let sync_status = mixed_hz::describe_display_sync_line(outs, cfg_dir);
    let banner = match (pref_res, dropin_res) {
        (_, Ok(mixed_hz::SyncPersistOutcome::DryRun(msg))) => msg,
        (Ok(_), Ok(mixed_hz::SyncPersistOutcome::Written { device, .. })) => format!(
            "Pinned GPU sync to fastest display ({device}) in ~/.config/environment.d/{}.",
            mixed_hz::DROPIN_FILENAME
        ),
        (Ok(_), Ok(mixed_hz::SyncPersistOutcome::Removed { .. })) => {
            format!(
                "Disabled fastest-display GPU sync pin and removed {}.",
                mixed_hz::DROPIN_FILENAME
            )
        }
        (Ok(msg), Ok(_)) => msg,
        (Err(e), _) | (_, Err(e)) => e,
    };
    (banner, Some(sync_status))
}

fn handle_live_action(st: &mut AppState, act: &str) -> bool {
    if let Some(val_s) = act.strip_prefix("corner_radius_") {
        if let Ok(v) = val_s.parse::<i64>() {
            st.search_focused = false;
            st.focused_text_key = None;
            st.focused_slider = Some("live_corner_radius".to_string());
            apply_corner_radius_value(st, v);
            return true;
        }
    }
    if act.starts_with("laptop_") {
        return handle_laptop_action(st, act);
    }
    if (act.starts_with("gpuclk_") || act.starts_with("pmz_")) && handle_gpu_clock_action(st, act) {
        return true;
    }
    if let Some(rest) = act.strip_prefix("gput_") {
        handle_gpu_tuning_action(st, rest);
        return true;
    }
    if let Some(rest) = act.strip_prefix("gpudrv_") {
        handle_gpu_drivers_action(st, rest);
        return true;
    }
    if let Some(rest) = act.strip_prefix("cpuclk_") {
        handle_cpu_clock_action(st, rest);
        return true;
    }
    if let Some(edit) = act.strip_prefix("kbl_").and_then(sys_backends::parse_layout_edit) {
        apply_layout_edit(st, &edit);
        return true;
    }
    match act {
        "usb_refresh" => {
            st.refresh_live_async("usb");
            st.status_banner = "Rescanned USB ports.".into();
            true
        }
        "font_roles_reset" => {
            st.status_banner = match backends::reset_font_roles() {
                Ok(()) => "System UI font and monospace font reset to Automatic (default).".into(),
                Err(e) => format!("Could not reset the fonts: {e}"),
            };
            true
        }
        "defapps_lock" => {
            match default_lock::set_locked(!default_lock::is_locked()) {
                Ok(msg) | Err(msg) => st.status_banner = msg,
            }
            true
        }
        "mouse_middle_paste" => {
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let m = g.mouse_state.as_mut()?;
                    m.middle_paste = !m.middle_paste;
                    Some(m.middle_paste)
                })
                .unwrap_or(false);
            match sys_backends::set_mouse_middle_paste(next) {
                Ok(msg) | Err(msg) => st.status_banner = msg,
            }
            true
        }
        "scroll_enabled" => {
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let m = g.mouse_state.as_mut()?;
                    m.scroll_enabled = !m.scroll_enabled;
                    Some(m.scroll_enabled)
                })
                .unwrap_or(true);
            match sys_backends::set_scroll_enabled(next) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("mouse");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "scroll_mod_once" => {
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let m = g.mouse_state.as_mut()?;
                    m.scroll_modifier_once = !m.scroll_modifier_once;
                    Some(m.scroll_modifier_once)
                })
                .unwrap_or(true);
            match sys_backends::set_scroll_key("modifier_once", if next { "true" } else { "false" }) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("mouse");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "upd_auto_toggle" => {
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let u = g.update_auto.as_mut()?;
                    u.enabled = !u.enabled;
                    Some(u.enabled)
                })
                .unwrap_or(false);
            match sys_backends::set_update_auto_enabled(next) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("update_auto");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "sound_out_mute" | "sound_in_mute" => {
            let is_in = act == "sound_in_mute";
            let target = st.async_data.lock().ok().and_then(|mut g| {
                let snd = g.sound_state.as_mut()?;
                let list = if is_in { &mut snd.inputs } else { &mut snd.outputs };
                let idx = list.iter().position(|d| d.is_default).unwrap_or(0);
                let dev = list.get_mut(idx)?;
                dev.mute = !dev.mute;
                Some((dev.name.clone(), dev.mute))
            });
            if let Some((name, mute)) = target {
                match sys_backends::set_sound_mute(is_in, &name, mute) {
                    Ok(msg) | Err(msg) => st.status_banner = msg,
                }
            }
            true
        }
        "smooth_gaming" => {
            let on = st.async_data.lock().ok().and_then(|g| g.framepace.as_ref().map(framepace::State::on));
            if let Some(on) = on {
                match framepace::set(!on) {
                    Ok(msg) | Err(msg) => st.status_banner = msg,
                }
                st.refresh_live_async("framepace");
            }
            true
        }
        "vfx_drag" | "vfx_resize" => {
            let is_drag = act == "vfx_drag";
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let v = g.vfx_state.as_mut()?;
                    if is_drag {
                        v.show_drag = !v.show_drag;
                        Some(v.show_drag)
                    } else {
                        v.show_resize = !v.show_resize;
                        Some(v.show_resize)
                    }
                })
                .unwrap_or(true);
            let prop = if is_drag { "/general/box_move" } else { "/general/box_resize" };
            match sys_backends::set_visual_effect_box(prop, next) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("vfx");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "a11y_sticky" | "a11y_slow" | "a11y_bounce" | "a11y_mouse" => {
            let prop = match act {
                "a11y_sticky" => "/StickyKeys",
                "a11y_slow" => "/SlowKeys",
                "a11y_bounce" => "/BounceKeys",
                _ => "/MouseKeys",
            };
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let a = g.a11y_kb_state.as_mut()?;
                    let slot = match act {
                        "a11y_sticky" => &mut a.sticky_keys,
                        "a11y_slow" => &mut a.slow_keys,
                        "a11y_bounce" => &mut a.bounce_keys,
                        _ => &mut a.mouse_keys,
                    };
                    *slot = !*slot;
                    Some(*slot)
                })
                .unwrap_or(false);
            match sys_backends::set_a11y_key(prop, next) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("a11y_kb");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "autoplay_toggle" => {
            let tb_path = sysdata::taskbar_cfg_path();
            let cur = backends::read_dotted(&tb_path, "drives.autoplay")
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "ask".into());
            let next = if cur == "nothing" { "ask" } else { "nothing" };
            let _ = backends::write_dotted(&tb_path, "drives.autoplay", json!(next));
            backends::run_detached_owned(
                "nfua-taskbar".into(),
                vec!["--set".into(), format!("drives.autoplay={next}")],
            );
            st.status_banner = format!("AutoPlay set to {next}.");
            true
        }
        "gpu_pl_dec" | "gpu_pl_inc" | "gpu_pl_apply" | "gpu_pl_reset" => {
            let gpu_opt = st.async_data.lock().ok().and_then(|g| g.gpu_power.clone());
            if let Some(gpu) = gpu_opt {
                let lo = gpu.min_w.ceil() as u32;
                let hi = (gpu.max_w.floor() as u32).max(lo);
                let cur = st.gpu_pl_draft.unwrap_or(gpu.current_w.round() as u32);
                match act {
                    "gpu_pl_dec" => st.gpu_pl_draft = Some(cur.saturating_sub(10).max(lo)),
                    "gpu_pl_inc" => st.gpu_pl_draft = Some((cur + 10).min(hi)),
                    "gpu_pl_reset" => {
                        let def = gpu.default_w.round() as u32;
                        st.gpu_pl_draft = Some(def);
                        match sys_backends::set_gpu_power_limit(def) {
                            Ok(msg) => {
                                st.status_banner = msg;
                                st.refresh_live_async("gpu_power");
                            }
                            Err(e) => st.status_banner = e,
                        }
                    }
                    "gpu_pl_apply" => {
                        let w = cur.clamp(lo, hi);
                        match sys_backends::set_gpu_power_limit(w) {
                            Ok(msg) => {
                                st.status_banner = msg;
                                st.refresh_live_async("gpu_power");
                            }
                            Err(e) => st.status_banner = e,
                        }
                    }
                    _ => {}
                }
            }
            true
        }
        "bat_saver" => {
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let b = g.battery_state.as_mut()?;
                    let nv = !b.saver_on.unwrap_or(false);
                    b.saver_on = Some(nv);
                    Some(nv)
                })
                .unwrap_or(false);
            match sys_backends::set_battery_saver(next) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("battery");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "mit_pick_on" => {
            st.mit_draft = Some(true);
            true
        }
        "mit_pick_off" => {
            st.mit_draft = Some(false);
            true
        }
        "mit_apply" => {
            let want = st.mit_draft.unwrap_or_else(|| {
                st.async_data
                    .lock()
                    .ok()
                    .and_then(|g| g.mitigations.as_ref().map(|m| m.next_boot))
                    .unwrap_or(true)
            });
            match sys_backends::set_mitigations(want) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("mitigations");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "signin_autologin" => {
            let info = st.async_data.lock().ok().and_then(|g| {
                let acc = g.accounts_state.as_ref()?;
                let uname = acc
                    .me
                    .as_ref()
                    .map(|m| m.username.clone())
                    .unwrap_or_else(|| env::var("USER").unwrap_or_default());
                Some((!acc.autologin_on_for_me(), uname))
            });
            if let Some((next_on, uname)) = info {
                match sys_backends::set_autologin(next_on, &uname) {
                    Ok(msg) => {
                        st.status_banner = msg;
                        st.refresh_live_async("accounts");
                    }
                    Err(e) => st.status_banner = e,
                }
            }
            true
        }
        "typ_numlock" => {
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let t = g.timelang_state.as_mut()?;
                    t.numlock_login = !t.numlock_login;
                    t.numlock_source = sys_backends::NumlockSource::Session;
                    Some(t.numlock_login)
                });
            if let Some(on) = next {
                match sys_backends::set_numlock_at_login(on) {
                    Ok(msg) | Err(msg) => st.status_banner = msg,
                }
            }
            true
        }
        "dt_ntp" | "dt_local_rtc" => {
            let is_ntp = act == "dt_ntp";
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let t = g.timelang_state.as_mut()?;
                    if is_ntp {
                        t.ntp = !t.ntp;
                        Some(t.ntp)
                    } else {
                        t.local_rtc = !t.local_rtc;
                        Some(t.local_rtc)
                    }
                })
                .unwrap_or(false);
            let res = if is_ntp {
                sys_backends::set_ntp(next)
            } else {
                sys_backends::set_local_rtc(next)
            };
            match res {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("timelang");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        "tp_enabled" | "tp_tap" | "tp_natural" | "tp_dwt" => {
            let prop = match act {
                "tp_enabled" => sys_backends::TP_ENABLED,
                "tp_tap" => sys_backends::TP_TAP,
                "tp_natural" => sys_backends::TP_NATURAL,
                _ => sys_backends::TP_DWT,
            };
            let next = st
                .async_data
                .lock()
                .ok()
                .and_then(|mut g| {
                    let tp = g.touchpad_state.as_mut()?;
                    let slot = match act {
                        "tp_enabled" => &mut tp.enabled,
                        "tp_tap" => &mut tp.tap_to_click,
                        "tp_natural" => &mut tp.natural_scroll,
                        _ => &mut tp.disable_while_typing,
                    };
                    *slot = !*slot;
                    Some(*slot)
                })
                .unwrap_or(true);
            match sys_backends::set_touchpad_prop(prop, next) {
                Ok(msg) => {
                    st.status_banner = msg;
                    st.refresh_live_async("touchpad");
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        other if other.starts_with("notif_sender:") => {
            let rest = &other["notif_sender:".len()..];
            let Some((idx_s, mode_s)) = rest.rsplit_once(':') else {
                return false;
            };
            let Ok(idx) = idx_s.parse::<usize>() else {
                return false;
            };
            let target_mode = match mode_s {
                "on" => sys_backends::NotifSenderMode::On,
                "quiet" => sys_backends::NotifSenderMode::Quiet,
                "off" => sys_backends::NotifSenderMode::Off,
                _ => return false,
            };
            let res = st.async_data.lock().ok().and_then(|mut g| {
                let ns = g.notif_senders.as_mut()?;
                let app = ns.senders.get(idx)?.clone();
                Some(sys_backends::apply_notif_sender_mode(&app, target_mode, ns))
            });
            match res {
                Some(Ok(msg)) => st.status_banner = msg,
                Some(Err(e)) => st.status_banner = e,
                None => return false,
            }
            true
        }
        "disp_pin_fastest_sync" => {
            let next = !st.mixed_hz_pin_enabled;
            st.mixed_hz_pin_enabled = next;
            let cfg_dir = mixed_hz::default_config_dir();
            let loaded_outs = st
                .async_data
                .lock()
                .ok()
                .and_then(|g| g.adv_display.as_ref().map(|i| mixed_hz::from_display_outputs(&i.outputs)));
            let (banner, sync_status) = apply_pin_fastest_sync_click(&cfg_dir, loaded_outs.as_deref(), next);
            if let (Some(status), Ok(mut g)) = (sync_status, st.async_data.lock()) {
                g.mixed_hz_sync_status = Some(status);
            }
            st.status_banner = banner;
            true
        }
        "disp_match_scale" => {
            let info_opt = st.async_data.lock().ok().and_then(|g| g.adv_display.clone());
            let Some(info) = info_opt else {
                st.status_banner = "Display outputs are still loading…".into();
                return true;
            };
            let outs = mixed_hz::from_display_outputs(&info.outputs);
            let global = display_layout::session_scale();
            let pri_scale = mixed_hz::effective_primary_scale(&outs, global);
            let Some(dpi_plan) = mixed_hz::plan_mixed_dpi(&outs, pri_scale) else {
                st.status_banner = "Connect at least two active monitors to match secondary scale.".into();
                return true;
            };
            if !dpi_plan.mismatched_resolutions {
                st.status_banner = dpi_plan.summary;
                return true;
            }
            if let Some(why) = display_layout::refusal() {
                let msg = format!(
                    "Dry-run: would run xrandr {} ({why})",
                    dpi_plan.secondary_xrandr_args.join(" ")
                );
                st.adv_mode_msg = msg.clone();
                st.status_banner = msg;
                return true;
            }
            let now = display_layout::active_monitors(&info.outputs, global);
            match display_layout::apply(
                &info,
                &dpi_plan.monitors,
                &now,
                &mut display_layout::live_run,
                Instant::now(),
            ) {
                Ok(Some(p)) => {
                    st.open_dropdown = None;
                    st.display_secs = p.seconds_left(Instant::now());
                    st.display_pending = Some(p);
                }
                Ok(None) => {
                    st.status_banner = "Secondary monitor scale already matches visual DPI.".into();
                    st.display_choice_done();
                }
                Err(e) => {
                    st.adv_mode_msg = e.clone();
                    st.status_banner = e;
                }
            }
            true
        }
        "lang_search_clear" => {
            st.lang_query.clear();
            st.lang_scroll = 0;
            if st.focused_text_key.as_deref() == Some("lang_search") {
                st.focused_text_buf.clear();
                st.focused_text_all = false;
                st.focused_text_cursor = 0;
                st.focused_text_sel_anchor = None;
                st.focused_text_dragging = false;
            }
            true
        }
        other if other.starts_with("lang_pick:") => {
            let code = &other["lang_pick:".len()..];
            if let Some(meta) = nfua_common_rs::i18n::try_resolve_locale(code) {
                st.lang_draft = Some(meta.code.to_string());
                true
            } else {
                false
            }
        }
        "lang_apply" => {
            let target = st
                .lang_draft
                .clone()
                .unwrap_or_else(|| st.active_locale.clone());
            apply_locale_live(st, &target);
            true
        }
        other if other.starts_with("lang_download_pack:") => {
            let code = &other["lang_download_pack:".len()..];
            match lang_picker::download_language_pack(code) {
                Ok(msg) => {
                    apply_locale_live(st, code);
                    st.status_banner = msg;
                }
                Err(e) => st.status_banner = e,
            }
            true
        }
        other if other.starts_with("lang_install_extras:") => {
            let code = other["lang_install_extras:".len()..].to_string();
            start_lang_pack_install(st, &code);
            true
        }
        other if other.starts_with("a11y_cv_mode:") => {
            let raw = &other["a11y_cv_mode:".len()..];
            let Some(mode) = nfua_common_rs::a11y::ColorVisionMode::from_str_opt(raw) else {
                return false;
            };
            st.a11y_cfg.color_vision_mode = mode;
            let msg = format!(
                "Color filter set to {} ({}%).",
                a11y_page::mode_pill_label(mode),
                st.a11y_cfg.clamped_color_vision_strength()
            );
            persist_a11y_update(st, msg);
            true
        }
        other if other.starts_with("a11y_cv_preset:") => {
            let raw = &other["a11y_cv_preset:".len()..];
            let Ok(pct) = raw.parse::<u8>() else {
                return false;
            };
            let clamped = pct.min(100);
            st.a11y_cfg.color_vision_strength = clamped;
            persist_a11y_update(st, format!("Color filter strength set to {clamped}%."));
            true
        }
        other if other.starts_with("a11y_toggle:") => {
            let field = &other["a11y_toggle:".len()..];
            let (label, next) = match field {
                "screen_reader" => {
                    st.a11y_cfg.screen_reader = !st.a11y_cfg.screen_reader;
                    ("Screen Reader announcements", st.a11y_cfg.screen_reader)
                }
                "atspi_bridge" => {
                    st.a11y_cfg.atspi_bridge = !st.a11y_cfg.atspi_bridge;
                    ("AT-SPI2 Accessibility Bridge", st.a11y_cfg.atspi_bridge)
                }
                "high_contrast" => {
                    st.a11y_cfg.high_contrast = !st.a11y_cfg.high_contrast;
                    ("High Contrast Mode", st.a11y_cfg.high_contrast)
                }
                "always_show_focus_ring" => {
                    st.a11y_cfg.always_show_focus_ring = !st.a11y_cfg.always_show_focus_ring;
                    ("Always Show Keyboard Focus Rings", st.a11y_cfg.always_show_focus_ring)
                }
                "reduce_motion" => {
                    st.a11y_cfg.reduce_motion = !st.a11y_cfg.reduce_motion;
                    ("Reduce Motion", st.a11y_cfg.reduce_motion)
                }
                _ => return false,
            };
            persist_a11y_update(
                st,
                format!("{label} turned {}.", if next { "on" } else { "off" }),
            );
            true
        }
        "a11y_install_orca" => {
            start_orca_install(st);
            true
        }
        other if other.starts_with("net_") => handle_net_live_action(st, other),
        _ => false,
    }
}

fn reload_network_full(st: &AppState) {
    let ad = Arc::clone(&st.async_data);
    let wake_w = st.wake_w;
    std::thread::spawn(move || {
        use crate::network_pages::NetworkBackend;
        let full = network_pages::RealNetworkBackend.load_full();
        if let Ok(mut guard) = ad.lock() {
            guard.network_full = Some(full);
        }
        wake_fd(wake_w);
    });
}

fn finish_net_action(st: &mut AppState, res: Result<String, String>, ok_msg: &str) -> bool {
    match res {
        Ok(msg) => {
            st.status_banner = if msg.is_empty() { ok_msg.into() } else { msg };
            reload_network_full(st);
        }
        Err(e) => st.status_banner = e,
    }
    true
}

fn handle_net_live_action(st: &mut AppState, act: &str) -> bool {
    use crate::network_pages::{NetworkBackend, ProxyState, RealNetworkBackend};
    let snap_full = st
        .async_data
        .lock()
        .ok()
        .and_then(|g| g.network_full.clone());

    if let Some(iface) = act.strip_prefix("net_eth_up:") {
        return finish_net_action(st, RealNetworkBackend.eth_connect(iface, true), "Ethernet connected.");
    }
    if let Some(iface) = act.strip_prefix("net_eth_down:") {
        return finish_net_action(st, RealNetworkBackend.eth_connect(iface, false), "Ethernet disconnected.");
    }
    if let Some(iface) = act.strip_prefix("net_eth_copy:") {
        if let Some(a) = snap_full
            .as_ref()
            .and_then(|f| f.ethernet.iter().find(|e| e.iface == iface))
        {
            let txt = format!(
                "Interface: {}\nStatus: {} {}\nIPv4: {}\nIPv6: {}\nGateway: {}\nDNS: {}\nMAC: {}\nDriver: {}",
                a.iface, a.state, a.speed, a.ipv4, a.ipv6, a.gateway, a.dns, a.mac, a.driver
            );
            st.pending_copy_text = Some(txt);
            st.status_banner = format!("Copied {} properties to clipboard.", a.iface);
        }
        return true;
    }
    if let Some(iface) = act.strip_prefix("net_eth_edit:") {
        if st.net_ui.eth_edit_iface.as_deref() == Some(iface) {
            st.net_ui.eth_edit_iface = None;
        } else if let Some(a) = snap_full
            .as_ref()
            .and_then(|f| f.ethernet.iter().find(|e| e.iface == iface))
        {
            st.net_ui.eth_edit_iface = Some(iface.to_string());
            st.net_ui.eth_manual = a.ipv4_method == "manual";
            st.net_ui.eth_ip = a.ipv4.clone();
            st.net_ui.eth_gw = a.gateway.clone();
            st.net_ui.eth_dns = a.dns.clone();
        }
        return true;
    }
    if let Some(uuid) = act.strip_prefix("net_eth_metered:") {
        let cur = snap_full
            .as_ref()
            .and_then(|f| f.ethernet.iter().find(|e| e.conn_uuid == uuid))
            .is_some_and(|e| e.metered);
        return finish_net_action(
            st,
            RealNetworkBackend.eth_set_metered(uuid, !cur),
            "Metered setting updated.",
        );
    }
    if let Some(uuid) = act.strip_prefix("net_eth_profile:") {
        let cur_priv = snap_full
            .as_ref()
            .and_then(|f| f.ethernet.iter().find(|e| e.conn_uuid == uuid))
            .is_some_and(|e| e.profile == "private");
        return finish_net_action(
            st,
            RealNetworkBackend.eth_set_profile(uuid, !cur_priv),
            "Network profile updated.",
        );
    }
    if act == "net_eth_mode_toggle" {
        st.net_ui.eth_manual = !st.net_ui.eth_manual;
        return true;
    }
    if act == "net_eth_ip_cancel" {
        st.net_ui.eth_edit_iface = None;
        return true;
    }
    if act == "net_eth_ip_save" {
        let uuid = st
            .net_ui
            .eth_edit_iface
            .as_deref()
            .and_then(|iface| {
                snap_full
                    .as_ref()
                    .and_then(|f| f.ethernet.iter().find(|e| e.iface == iface))
                    .map(|e| e.conn_uuid.clone())
            })
            .unwrap_or_default();
        let res = RealNetworkBackend.eth_apply_ip(
            &uuid,
            st.net_ui.eth_manual,
            &st.net_ui.eth_ip,
            &st.net_ui.eth_gw,
            &st.net_ui.eth_dns,
        );
        if res.is_ok() {
            st.net_ui.eth_edit_iface = None;
        }
        return finish_net_action(st, res, "IP assignment updated.");
    }
    if act == "net_wifi_toggle" {
        let cur = snap_full.as_ref().is_some_and(|f| f.wifi.enabled);
        return finish_net_action(st, RealNetworkBackend.wifi_set_enabled(!cur), "Wi-Fi radio updated.");
    }
    if act == "net_wifi_scan" {
        return finish_net_action(st, RealNetworkBackend.wifi_scan(), "Wi-Fi scan completed.");
    }
    if act == "net_wifi_known_toggle" {
        st.net_ui.wifi_show_known = !st.net_ui.wifi_show_known;
        return true;
    }
    if let Some(ssid) = act.strip_prefix("net_wifi_conn:") {
        let needs_pw = snap_full
            .as_ref()
            .and_then(|f| f.wifi.networks.iter().find(|n| n.ssid == ssid))
            .is_some_and(|n| !n.saved && !n.security.is_empty() && n.security != "--");
        if needs_pw {
            st.net_ui.wifi_connect_ssid = Some(ssid.to_string());
            st.net_ui.wifi_pass.clear();
            return true;
        }
        return finish_net_action(st, RealNetworkBackend.wifi_connect(ssid, None), "Connected to Wi-Fi.");
    }
    if act == "net_wifi_pass_join" {
        if let Some(ssid) = st.net_ui.wifi_connect_ssid.clone() {
            let pw = st.net_ui.wifi_pass.clone();
            let res = RealNetworkBackend.wifi_connect(&ssid, Some(&pw));
            if res.is_ok() {
                st.net_ui.wifi_connect_ssid = None;
                st.net_ui.wifi_pass.clear();
            }
            return finish_net_action(st, res, "Connected to Wi-Fi.");
        }
        return true;
    }
    if act == "net_wifi_pass_cancel" {
        st.net_ui.wifi_connect_ssid = None;
        st.net_ui.wifi_pass.clear();
        return true;
    }
    if let Some(iface) = act.strip_prefix("net_wifi_disc:") {
        return finish_net_action(st, RealNetworkBackend.wifi_disconnect(iface), "Disconnected Wi-Fi.");
    }
    if let Some(ssid) = act.strip_prefix("net_wifi_forget:") {
        return finish_net_action(st, RealNetworkBackend.wifi_forget(ssid), "Forgot Wi-Fi network.");
    }
    if act == "net_airplane_all" {
        let cur = snap_full.as_ref().is_some_and(|f| f.airplane.airplane_on);
        return finish_net_action(st, RealNetworkBackend.airplane_set_all(!cur), "Airplane mode updated.");
    }
    if let Some(kind) = act.strip_prefix("net_radio_") {
        let cur = snap_full.as_ref().is_some_and(|f| match kind {
            "wifi" => f.airplane.wifi_on,
            "bluetooth" => f.airplane.bt_on,
            "wwan" => f.airplane.wwan_on,
            _ => false,
        });
        return finish_net_action(st, RealNetworkBackend.radio_set(kind, !cur), "Wireless radio updated.");
    }
    if act == "net_hotspot_toggle" {
        let (cur, iface) = snap_full
            .as_ref()
            .map(|f| (f.hotspot.active, f.hotspot.wifi_iface.clone()))
            .unwrap_or_default();
        return finish_net_action(
            st,
            RealNetworkBackend.hotspot_set(
                !cur,
                &iface,
                &st.net_ui.hotspot_ssid,
                &st.net_ui.hotspot_pass,
                &st.net_ui.hotspot_band,
            ),
            "Mobile hotspot updated.",
        );
    }
    if act == "net_hotspot_apply" {
        let iface = snap_full
            .as_ref()
            .map(|f| f.hotspot.wifi_iface.clone())
            .unwrap_or_default();
        return finish_net_action(
            st,
            RealNetworkBackend.hotspot_set(
                true,
                &iface,
                &st.net_ui.hotspot_ssid,
                &st.net_ui.hotspot_pass,
                &st.net_ui.hotspot_band,
            ),
            "Mobile hotspot started.",
        );
    }
    if act == "net_vpn_add_toggle" {
        st.net_ui.vpn_add_open = !st.net_ui.vpn_add_open;
        return true;
    }
    if act == "net_vpn_import" {
        let res = RealNetworkBackend.vpn_import(&st.net_ui.vpn_import_path);
        if res.is_ok() {
            st.net_ui.vpn_add_open = false;
            st.net_ui.vpn_import_path.clear();
        }
        return finish_net_action(st, res, "VPN profile imported.");
    }
    if let Some(uuid) = act.strip_prefix("net_vpn_up:") {
        return finish_net_action(st, RealNetworkBackend.vpn_toggle(uuid, true), "VPN connected.");
    }
    if let Some(uuid) = act.strip_prefix("net_vpn_down:") {
        return finish_net_action(st, RealNetworkBackend.vpn_toggle(uuid, false), "VPN disconnected.");
    }
    if let Some(uuid) = act.strip_prefix("net_vpn_rm:") {
        return finish_net_action(st, RealNetworkBackend.vpn_remove(uuid), "VPN removed.");
    }
    if act == "net_proxy_auto_detect" {
        st.net_ui.proxy_auto_detect = !st.net_ui.proxy_auto_detect;
        if st.net_ui.proxy_auto_detect {
            st.net_ui.proxy_use_script = false;
            st.net_ui.proxy_manual = false;
        }
        let ps = ProxyState {
            auto_detect: st.net_ui.proxy_auto_detect,
            use_script: st.net_ui.proxy_use_script,
            script_url: st.net_ui.proxy_script_url.clone(),
            manual_enabled: st.net_ui.proxy_manual,
            host: st.net_ui.proxy_host.clone(),
            port: st.net_ui.proxy_port.clone(),
            bypass: st.net_ui.proxy_bypass.clone(),
        };
        return finish_net_action(st, RealNetworkBackend.proxy_apply(&ps), "Proxy settings saved.");
    }
    if act == "net_proxy_use_script" {
        st.net_ui.proxy_use_script = !st.net_ui.proxy_use_script;
        if st.net_ui.proxy_use_script {
            st.net_ui.proxy_auto_detect = false;
            st.net_ui.proxy_manual = false;
        }
        return true;
    }
    if act == "net_proxy_manual" {
        st.net_ui.proxy_manual = !st.net_ui.proxy_manual;
        if st.net_ui.proxy_manual {
            st.net_ui.proxy_auto_detect = false;
            st.net_ui.proxy_use_script = false;
        }
        let ps = ProxyState {
            auto_detect: st.net_ui.proxy_auto_detect,
            use_script: st.net_ui.proxy_use_script,
            script_url: st.net_ui.proxy_script_url.clone(),
            manual_enabled: st.net_ui.proxy_manual,
            host: st.net_ui.proxy_host.clone(),
            port: st.net_ui.proxy_port.clone(),
            bypass: st.net_ui.proxy_bypass.clone(),
        };
        return finish_net_action(st, RealNetworkBackend.proxy_apply(&ps), "Proxy settings saved.");
    }
    if act == "net_proxy_save" {
        let ps = ProxyState {
            auto_detect: st.net_ui.proxy_auto_detect,
            use_script: st.net_ui.proxy_use_script,
            script_url: st.net_ui.proxy_script_url.clone(),
            manual_enabled: st.net_ui.proxy_manual,
            host: st.net_ui.proxy_host.clone(),
            port: st.net_ui.proxy_port.clone(),
            bypass: st.net_ui.proxy_bypass.clone(),
        };
        return finish_net_action(st, RealNetworkBackend.proxy_apply(&ps), "Proxy settings saved.");
    }
    false
}

/// Install the Orca pack through the root helper `io.github.nfuaos.Install1` on a worker thread
/// (polkit asks for the password there). Progress and the result reach the main loop through
/// `async_data` + the wake pipe. Tests, sandbox and automation sessions only dry-run.
fn start_orca_install(st: &mut AppState) {
    if let Some(dry) = a11y_page::orca_install_gate() {
        st.status_banner = dry;
        return;
    }
    let Ok(mut g) = st.async_data.lock() else { return };
    if g.orca_busy {
        return;
    }
    g.orca_busy = true;
    g.orca_stage = None;
    g.orca_result = None;
    drop(g);
    st.set_status(a11y_page::orca_stage_text(pkg_install::Stage::Authorizing), BannerKind::Info);
    let ad = Arc::clone(&st.async_data);
    let wake_w = st.wake_w;
    let ad_w = Arc::clone(&ad);
    let spawned = std::thread::Builder::new().name("settings-orca-install".into()).spawn(move || {
        let res = pkg_install::HelperPkg::system().and_then(|pkg| {
            a11y_page::install_orca_with(&pkg, &mut |stage| {
                if let Ok(mut g) = ad_w.lock() {
                    g.orca_stage = Some(stage);
                }
                wake_fd(wake_w);
            })
        });
        if let Ok(mut g) = ad_w.lock() {
            g.orca_busy = false;
            g.orca_stage = None;
            g.orca_result = Some(res);
        }
        wake_fd(wake_w);
    });
    if let Err(e) = spawned {
        if let Ok(mut g) = ad.lock() {
            g.orca_busy = false;
        }
        st.set_status(format!("Could not install the Orca screen reader: {e}"), BannerKind::Error);
    }
}

/// Install a language's optional input method / font pack through the root helper
/// `io.github.nfuaos.Install1` on a worker thread (polkit asks for the password there), then write
/// the Fcitx5 drop-in when the pack needs it. Progress and the result reach the main loop through
/// `async_data` + the wake pipe. Tests, sandbox and automation sessions only dry-run.
fn start_lang_pack_install(st: &mut AppState, code: &str) {
    let (meta, pack) = match lang_picker::extra_pack_for(code) {
        Ok(found) => found,
        Err(e) => {
            st.status_banner = e;
            return;
        }
    };
    if let Some(dry) = lang_picker::extra_pack_install_gate(meta, &pack) {
        st.status_banner = dry;
        return;
    }
    let Ok(mut g) = st.async_data.lock() else { return };
    if g.lang_pack_busy {
        return;
    }
    g.lang_pack_busy = true;
    g.lang_pack_stage = None;
    g.lang_pack_result = None;
    drop(g);
    st.set_status(lang_picker::extra_pack_stage_text(pkg_install::Stage::Authorizing), BannerKind::Info);
    let ad = Arc::clone(&st.async_data);
    let wake_w = st.wake_w;
    let ad_w = Arc::clone(&ad);
    let config_root = paths::xdg_base(XdgKind::Config);
    let spawned = std::thread::Builder::new().name("settings-lang-pack".into()).spawn(move || {
        let res = pkg_install::HelperPkg::system().and_then(|pkg| {
            lang_picker::install_extra_pack_with(&pkg, &pack, &config_root, &mut |stage| {
                if let Ok(mut g) = ad_w.lock() {
                    g.lang_pack_stage = Some(stage);
                }
                wake_fd(wake_w);
            })
        });
        if let Ok(mut g) = ad_w.lock() {
            g.lang_pack_busy = false;
            g.lang_pack_stage = None;
            g.lang_pack_result = Some(res);
        }
        wake_fd(wake_w);
    });
    if let Err(e) = spawned {
        if let Ok(mut g) = ad.lock() {
            g.lang_pack_busy = false;
        }
        st.set_status(format!("Could not install the language pack: {e}"), BannerKind::Error);
    }
}

fn apply_locale_live(st: &mut AppState, target: &str) {
    match lang_picker::apply_locale(target) {
        Ok(msg) => {
            st.active_locale = lang_picker::active_locale();
            st.lang_draft = None;
            st.rebuild_page_items();
            if !st.search_text.is_empty() {
                st.update_search();
            }
            st.status_banner = msg;
            st.refresh_live_async("timelang");
        }
        Err(e) => st.status_banner = e,
    }
}

trait KeyClipboard {
    fn read_text(&mut self) -> Option<String>;
    fn set_text(&mut self, text: String);
}

struct X11KeyClip<'a> {
    clip: &'a mut ClipboardManager,
    conn: &'a RustConnection,
    win: Window,
}

impl KeyClipboard for X11KeyClip<'_> {
    fn read_text(&mut self) -> Option<String> {
        self.clip
            .read_text(self.conn, self.win, false, Duration::from_millis(150))
    }

    fn set_text(&mut self, text: String) {
        self.clip.set_text(self.conn, self.win, text);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAction {
    None,
    Repaint,
    OpenAbout,
}

#[derive(Debug, Clone, Copy)]
struct KeyInput {
    ks: u32,
    raw_ks: u32,
    typed: Option<char>,
    ctrl: bool,
    alt: bool,
    shift: bool,
}

fn handle_key_press(
    state: &mut AppState,
    layout: &FrameLayout,
    ev: KeyInput,
    clip: &mut dyn KeyClipboard,
) -> KeyAction {
    let KeyInput {
        ks,
        raw_ks,
        typed,
        ctrl,
        alt,
        shift,
    } = ev;
    if state.display_pending.is_some() {
        if ks == XK_ESCAPE {
            state.finish_display(false);
            return KeyAction::Repaint;
        }
        return KeyAction::None;
    }
    if ks == XK_F1 {
        return KeyAction::OpenAbout;
    }
    if ks == XK_F5 {
        state.refresh_live();
        return KeyAction::Repaint;
    }
    if ctrl && (ks == b'f' as u32 || ks == b'F' as u32) {
        state.open_dropdown = None;
        state.dd_ui = dropdown::DropdownUi::default();
        state.focused_slider = None;
        state.dragging_slider = None;
        state.search_focused = true;
        state.search_dragging = false;
        state.search_select_all();
        state.focused_text_key = None;
        state.focused_text_all = false;
        state.focused_text_cursor = 0;
        state.focused_text_sel_anchor = None;
        state.focused_text_dragging = false;
        return KeyAction::Repaint;
    }
    if alt && ks == XK_LEFT {
        state.go_back();
        return KeyAction::Repaint;
    }
    if state.open_dropdown.is_some() {
        let key = if ks == XK_UP {
            Some(dropdown::DdKey::Up)
        } else if ks == XK_DOWN {
            Some(dropdown::DdKey::Down)
        } else if ks == XK_PAGE_UP {
            Some(dropdown::DdKey::PageUp)
        } else if ks == XK_PAGE_DOWN {
            Some(dropdown::DdKey::PageDown)
        } else if ks == XK_HOME {
            Some(dropdown::DdKey::Home)
        } else if ks == XK_END {
            Some(dropdown::DdKey::End)
        } else if ks == XK_RETURN || ks == XK_KP_ENTER {
            Some(dropdown::DdKey::Enter)
        } else if ks == XK_ESCAPE {
            Some(dropdown::DdKey::Escape)
        } else if ks == XK_DELETE
            || (ctrl && (ks == XK_BACKSPACE || ks == b'a' as u32 || ks == b'A' as u32))
        {
            Some(dropdown::DdKey::Clear)
        } else if ks == XK_BACKSPACE {
            Some(dropdown::DdKey::Backspace)
        } else if ctrl && (ks == b'v' as u32 || ks == b'V' as u32) {
            clip.read_text().map(dropdown::DdKey::Text)
        } else {
            typed.map(dropdown::DdKey::Char)
        };
        if let Some(key) = key {
            if dropdown_key(state, layout, key) {
                return KeyAction::Repaint;
            }
        }
        return KeyAction::None;
    }
    if ks == XK_ESCAPE {
        return if handle_escape(state) {
            KeyAction::Repaint
        } else {
            KeyAction::None
        };
    }
    if state.search_focused {
        if ctrl && (ks == b'a' as u32 || ks == b'A' as u32) {
            state.search_select_all();
            return KeyAction::Repaint;
        }
        if ctrl && (ks == b'c' as u32 || ks == b'C' as u32) {
            if let Some(sel) = state.search_selected_text() {
                clip.set_text(sel);
            }
            return KeyAction::None;
        }
        if ctrl && (ks == b'x' as u32 || ks == b'X' as u32) {
            if let Some(sel) = state.search_selected_text() {
                clip.set_text(sel);
                state.search_delete_selection();
                state.update_search();
                return KeyAction::Repaint;
            }
            return KeyAction::None;
        }
        if ctrl && (ks == b'v' as u32 || ks == b'V' as u32) {
            if let Some(pasted) = clip.read_text() {
                let clean: String = pasted.chars().filter(|c| *c >= ' ').take(80).collect();
                state.search_insert_str(&clean);
                return KeyAction::Repaint;
            }
            return KeyAction::None;
        }
        if ks == XK_LEFT || (typed.is_none() && raw_ks == XK_KP_LEFT) {
            if ctrl {
                state.search_move_word(-1, shift);
            } else {
                state.search_move_left(shift);
            }
            return KeyAction::Repaint;
        }
        if ks == XK_RIGHT || (typed.is_none() && raw_ks == XK_KP_RIGHT) {
            if ctrl {
                state.search_move_word(1, shift);
            } else {
                state.search_move_right(shift);
            }
            return KeyAction::Repaint;
        }
        if ks == XK_HOME || (typed.is_none() && raw_ks == XK_KP_HOME) {
            state.search_move_home(shift);
            return KeyAction::Repaint;
        }
        if ks == XK_END || (typed.is_none() && raw_ks == XK_KP_END) {
            state.search_move_end(shift);
            return KeyAction::Repaint;
        }
        if ks == XK_BACKSPACE {
            if ctrl {
                state.search_backspace_word();
            } else {
                state.search_backspace();
            }
            return KeyAction::Repaint;
        }
        if ks == XK_DELETE || (typed.is_none() && raw_ks == XK_KP_DELETE) {
            if ctrl {
                state.search_delete_word();
            } else {
                state.search_delete_forward();
            }
            return KeyAction::Repaint;
        }
        if ks == XK_DOWN && !state.search_hits.is_empty() {
            state.search_sel = (state.search_sel + 1).min(state.search_hits.len() - 1);
            return KeyAction::Repaint;
        }
        if ks == XK_UP {
            state.search_sel = state.search_sel.saturating_sub(1);
            return KeyAction::Repaint;
        }
        if ks == XK_RETURN || ks == XK_KP_ENTER {
            if let Some(sh) = state.search_hits.get(state.search_sel).cloned() {
                open_search_hit(state, &sh);
                return KeyAction::Repaint;
            }
            return KeyAction::None;
        }
        if let Some(ch) = typed {
            state.search_insert_str(ch.encode_utf8(&mut [0; 4]));
            return KeyAction::Repaint;
        }
        return KeyAction::None;
    }
    if state.focused_text_key.is_some() {
        let is_lang_search = state.focused_text_key.as_deref() == Some("lang_search");
        if ctrl && (ks == b'a' as u32 || ks == b'A' as u32) {
            state.focused_text_select_all();
            return KeyAction::Repaint;
        }
        if ctrl && (ks == b'c' as u32 || ks == b'C' as u32) {
            if let Some(sel) = state.focused_text_selected_text() {
                clip.set_text(sel);
            }
            return KeyAction::None;
        }
        if ctrl && (ks == b'x' as u32 || ks == b'X' as u32) {
            if let Some(sel) = state.focused_text_selected_text() {
                clip.set_text(sel);
                state.focused_text_delete_selection();
                state.sync_focused_text_side_effects();
                return KeyAction::Repaint;
            }
            return KeyAction::None;
        }
        if ctrl && (ks == b'v' as u32 || ks == b'V' as u32) {
            if let Some(pasted) = clip.read_text() {
                let clean: String = pasted.chars().filter(|c| *c >= ' ').take(200).collect();
                state.focused_text_insert_str(&clean);
                return KeyAction::Repaint;
            }
            return KeyAction::None;
        }
        if ks == XK_LEFT || (typed.is_none() && raw_ks == XK_KP_LEFT) {
            if ctrl {
                state.focused_text_move_word(-1, shift);
            } else {
                state.focused_text_move_left(shift);
            }
            return KeyAction::Repaint;
        }
        if ks == XK_RIGHT || (typed.is_none() && raw_ks == XK_KP_RIGHT) {
            if ctrl {
                state.focused_text_move_word(1, shift);
            } else {
                state.focused_text_move_right(shift);
            }
            return KeyAction::Repaint;
        }
        if ks == XK_HOME || (typed.is_none() && raw_ks == XK_KP_HOME) {
            state.focused_text_move_home(shift);
            return KeyAction::Repaint;
        }
        if ks == XK_END || (typed.is_none() && raw_ks == XK_KP_END) {
            state.focused_text_move_end(shift);
            return KeyAction::Repaint;
        }
        if ks == XK_BACKSPACE {
            if ctrl {
                state.focused_text_backspace_word();
            } else {
                state.focused_text_backspace();
            }
            return KeyAction::Repaint;
        }
        if ks == XK_DELETE || (typed.is_none() && raw_ks == XK_KP_DELETE) {
            if ctrl {
                state.focused_text_delete_word();
            } else {
                state.focused_text_delete_forward();
            }
            return KeyAction::Repaint;
        }
        if ks == XK_RETURN || ks == XK_KP_ENTER {
            if is_lang_search {
                if let Some(first) = lang_picker::filter_locales(&state.lang_query).first() {
                    state.lang_draft = Some(first.code.to_string());
                }
            } else {
                commit_focused_text(state);
            }
            return KeyAction::Repaint;
        }
        if let Some(ch) = typed {
            state.focused_text_insert_str(ch.encode_utf8(&mut [0; 4]));
            return KeyAction::Repaint;
        }
        return KeyAction::None;
    }
    if let Some(skey) = state.focused_slider.clone() {
        if ks == XK_LEFT || (typed.is_none() && raw_ks == XK_KP_LEFT) {
            if step_slider(state, layout, &skey, -1) {
                return KeyAction::Repaint;
            }
            return KeyAction::None;
        }
        if ks == XK_RIGHT || (typed.is_none() && raw_ks == XK_KP_RIGHT) {
            if step_slider(state, layout, &skey, 1) {
                return KeyAction::Repaint;
            }
            return KeyAction::None;
        }
        if ks == XK_HOME || (typed.is_none() && raw_ks == XK_KP_HOME) {
            if step_slider(state, layout, &skey, -1000) {
                return KeyAction::Repaint;
            }
            return KeyAction::None;
        }
        if ks == XK_END || (typed.is_none() && raw_ks == XK_KP_END) {
            if step_slider(state, layout, &skey, 1000) {
                return KeyAction::Repaint;
            }
            return KeyAction::None;
        }
        if ks == XK_BACKSPACE {
            state.go_back();
            return KeyAction::Repaint;
        }
        return KeyAction::None;
    }
    if ks == XK_BACKSPACE {
        state.go_back();
        return KeyAction::Repaint;
    }
    if state.mode == ViewMode::Home && !ctrl && !alt {
        if let Some(ch) = typed {
            state.focused_slider = None;
            state.dragging_slider = None;
            state.search_focused = true;
            state.search_insert_str(ch.encode_utf8(&mut [0; 4]));
            return KeyAction::Repaint;
        }
    }
    KeyAction::None
}

fn run_gui(
    initial_mode: ViewMode,
    standalone: bool,
    shot_path: Option<PathBuf>,
) -> i32 {
    let t_start = Instant::now();
    shm_surface::configure_glibc_allocator();
    install_signals();

    let is_classic = initial_mode == ViewMode::ClassicSystem;
    let app_id = if is_classic {
        "nfua-settings-system"
    } else {
        "nfua-settings"
    };
    let sock_path = ipc::socket_path(app_id, false);
    let keys = backends::own_key_table();

    // Single-instance lock & IPC server (skipped for --standalone / --shot)
    let _inst_lock: Option<InstanceLock>;
    let mut ipc_server: Option<LineServer>;
    if !standalone && shot_path.is_none() {
        match InstanceLock::acquire_app(app_id) {
            Ok(Some(lock)) => {
                _inst_lock = Some(lock);
                ipc_server = LineServer::bind(&sock_path).ok().flatten();
            }
            Ok(None) => {
                let req = match initial_mode {
                    ViewMode::ClassicSystem => "SHOW".to_string(),
                    ViewMode::Home => "PAGE\t".to_string(),
                    ViewMode::Page(p) => format!("PAGE\t{p}"),
                    ViewMode::MouseProperties(tab) => format!("SHOW\t{}", tab.id()),
                };
                if let AskResult::Reply(r) = ipc::ask(&sock_path, &req, Duration::from_secs(3)) {
                    return if r.starts_with("NOPAGE") { 2 } else { 0 };
                }
                _inst_lock = None;
                ipc_server = None;
            }
            Err(_) => {
                _inst_lock = None;
                ipc_server = None;
            }
        }
    } else {
        _inst_lock = None;
        ipc_server = None;
    }

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-settings-rs: X11 connection failed: {e}");
            return 1;
        }
    };
    let (def_w, def_h, min_w, min_h, geom_key) = if is_classic {
        (CLASSIC_W, CLASSIC_H, 720, 420, "classic-system")
    } else {
        (FIRST_W, FIRST_H, 500, 400, "main")
    };
    let geom_store = WindowGeomStore::for_app("settings").ok();
    let saved_centre = if shot_path.is_some() {
        None
    } else {
        geom_store
            .as_ref()
            .and_then(|gs| gs.load(geom_key, 1.0))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2))
    };
    let mut scale = WindowScale::guess(&conn, screen_num, saved_centre);
    let mut pkeys = PhysicalKeys::from_connection(&conn);
    // Layout-aware text input (Ukrainian group, AltGr, Caps Lock) for the search box and text
    // fields; shortcuts keep using the physical group-0 keys above.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut text_keys = xkb::CoreKeymap::from_connection(&conn);
    let mut level3 = xkb::level3_mask(&conn, &text_keys);

    let def_pw = ((def_w as f32) * scale).round() as u32;
    let def_ph = ((def_h as f32) * scale).round() as u32;
    let mut min_pw = ((min_w as f32) * scale).round() as u32;
    let mut min_ph = ((min_h as f32) * scale).round() as u32;

    let saved = if shot_path.is_some() {
        SavedGeom::new(80, 60, def_pw, def_ph, false, scale)
    } else {
        geom_store
            .as_ref()
            .and_then(|gs| gs.load(geom_key, scale))
            .unwrap_or_else(|| SavedGeom::new(80, 60, def_pw, def_ph, false, scale))
    };
    let (wx, wy, mut cur_w, mut cur_h) = window_geom::clamp_client_to_workarea(
        &conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_pw, min_ph,
    );

    let win_res = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        cur_w,
        cur_h,
        min_pw,
        min_ph,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::PROPERTY_CHANGE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    );
    let Ok(win_ctx) = win_res else {
        eprintln!("nfua-settings-rs: failed to create X11 window");
        return 1;
    };
    let win = win_ctx.window;
    let root = win_ctx.root;
    let gc = win_ctx.gc;
    let depth = win_ctx.depth;
    let wm_delete = win_ctx.wm_delete_window;
    let mut win_scale = WindowScale::attach(&conn, root, win, scale);

    let wake = WakePipe::new();
    let wake_r = wake.as_ref().map(|w| w.read_fd).unwrap_or(-1);
    let wake_w = wake.as_ref().map(|w| w.write_fd).unwrap_or(-1);

    let screen_height_px = conn.setup().roots[screen_num].height_in_pixels as u32;
    let mut state = AppState::load(initial_mode, &conn, root, screen_height_px, wake_w);
    let title_key = if is_classic { "System" } else { "Settings" };
    let mut title_locale = state.active_locale.clone();
    window_geom::set_window_title(&conn, win, l10n::tr_for(&title_locale, title_key));
    window_geom::set_wm_class(&conn, win, app_id, "NFUASettings");

    // For automated --shot captures of async pages, wait briefly so live data paints
    if shot_path.is_some() {
        let limit = Duration::from_millis(2000);
        let wt = Instant::now();
        while wt.elapsed() < limit {
            let ready = state.async_data.lock().ok().is_some_and(|g| match initial_mode {
                ViewMode::Page("update") => g.updates.is_some() && g.update_auto.is_some(),
                ViewMode::Page("appsfeatures") => g.apps_cache.is_some(),
                ViewMode::Page("storage") => !g.drives.is_empty(),
                ViewMode::Page("advanced-display") => g.adv_display.is_some(),
                ViewMode::Page("display") => g.adv_display.is_some() && g.brightness.is_some(),
                ViewMode::Page("mouse") => g.mouse_state.is_some(),
                ViewMode::Page("sound") => g.sound_state.is_some(),
                ViewMode::Page("visual-effects") => g.vfx_state.is_some(),
                ViewMode::Page("a11y-keyboard") => g.a11y_kb_state.is_some(),
                ViewMode::Page("batterysaver") => g.battery_state.is_some(),
                ViewMode::Page("laptop") => g.laptop_state.is_some(),
                ViewMode::Page("performance") => g.mitigations.is_some() && g.mem_zram.is_some() && g.cpu_clocks.is_some(),
                ViewMode::Page("gpu-tuning") => g.gpu_tuning.is_some(),
                ViewMode::Page("gpu-drivers") => g.gpu_drivers.is_some(),
                ViewMode::Page("signin" | "yourinfo" | "otherusers") => g.accounts_state.is_some(),
                ViewMode::Page("dateandtime" | "region" | "region-formats" | "language" | "keyboard-layouts") => {
                    g.timelang_state.is_some()
                }
                ViewMode::Page("defaultapps" | "defaultapps-filetype" | "defaultapps-protocol") => {
                    g.default_apps.is_some()
                }
                ViewMode::Page("network") => g.network_state.is_some(),
                ViewMode::Page(
                    "network-ethernet"
                    | "network-wifi"
                    | "network-airplanemode"
                    | "network-mobilehotspot"
                    | "network-vpn"
                    | "network-proxy",
                ) => g.network_full.is_some(),
                ViewMode::Page("gaming-compat") => g.adv_display.is_some() && g.steam_shader.is_some(),
                ViewMode::Page("gaming-gamemode" | "gaming-presets") => g.gaming_status.is_some(),
                ViewMode::Page("gaming-latency") => g.framepace.is_some(),
                ViewMode::Page("touchpad") => g.touchpad_state.is_some(),
                ViewMode::Page("bluetooth") => g.bluetooth_state.is_some(),
                ViewMode::Page("notifications") => g.notif_senders.is_some(),
                ViewMode::Page("usb") => g.usb_topology.is_some(),
                ViewMode::Page("fonts") => g.font_lists.is_some(),
                _ => true,
            });
            if ready {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    let font_mode = match theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    };
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("nfua-settings-rs: no usable font engine (FreeType / fontconfig missing)");
        return 1;
    };
    text.set_mode(font_mode);
    let mut assets = SettingsAssets::new();
    let mut surface = ShmSurface::new(&conn);
    surface.ensure_size(&conn, cur_w, cur_h);

    let mut layout = paint_state(&mut surface, &mut text, &mut assets, &mut state, scale);
    if shot_path.is_some() {
        if let Ok(sc_s) = env::var("NFUA_SETTINGS_SHOT_SCROLL") {
            if let Ok(sc_px) = sc_s.trim().parse::<i32>() {
                state.scroll_y = ((sc_px as f32) * scale).round() as i32;
                layout = paint_state(&mut surface, &mut text, &mut assets, &mut state, scale);
            }
        }
    }

    // Present BEFORE or right with map_window -> ZERO uncomposited flash!
    let _ = conn.map_window(win);
    let _ = surface.present(&conn, win, gc, depth);
    let _ = conn.flush();
    let first_paint_ms = (t_start.elapsed().as_secs_f64() * 100000.0).round() / 100.0;

    if let Some(ref sp) = shot_path {
        let _ = save_surface_png(&surface, sp);
        let up_ms = state
            .async_data
            .lock()
            .ok()
            .and_then(|g| g.updates.as_ref().map(|u| u.parse_ms))
            .unwrap_or(0.0);
        println!(
            "{}",
            json!({
                "page": state.current_page_id_str(),
                "first_paint_ms": first_paint_ms,
                "update_parse_ms": up_ms,
                "shot": sp.display().to_string(),
            })
        );
        surface.release(&conn);
        return 0;
    }

    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = match ClipboardManager::new(&conn) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-settings-rs: clipboard setup failed: {e}");
            return 1;
        }
    };
    let mut page_watcher = PageWatcher::new(state.mode, &state.page_items);
    let mut cur_smoothing = theme::font_smoothing();

    let xfd = conn.stream().as_raw_fd();
    let ipc_fd = ipc_server.as_ref().map(|s| s.listener_fd()).unwrap_or(-1);
    shm_surface::trim_heap();
    let mut queued_ev: Option<Event> = None;

    while !STOP.load(Ordering::SeqCst) {
        let now = Instant::now();
        let mut need_repaint = state.tick_display(now);
        if state.poll_async_completions(now) {
            need_repaint = true;
        }
        if state.tick_status_banner(now) {
            need_repaint = true;
        }

        // 1. Drain IPC requests
        if let Some(ref mut srv) = ipc_server {
            let mut should_quit = false;
            let mut raise_win = false;
            let _ = srv.poll_once(|line, _pid| {
                if line.trim() == ipc::PING {
                    return None;
                }
                let cur_settings = std::cell::RefCell::new(state.own_settings_map());
                let mut pending_apply: Vec<(String, Value)> = Vec::new();
                let cur_page = state.current_page_id_str().to_string();
                let is_light = state.apps_light;
                let cur_ui_style = state.ui_style;
                let cur_modern_palette = state.modern_palette;
                let hook_reply = cli::serve_hook(
                    line,
                    &keys,
                    || cur_settings.borrow().clone(),
                    |k, v| {
                        cur_settings.borrow_mut().insert(k.to_string(), v.clone());
                        pending_apply.push((k.to_string(), v));
                        Ok(())
                    },
                    || {
                        let mut m = Map::new();
                        m.insert("running".into(), json!(true));
                        m.insert("visible".into(), json!(true));
                        m.insert("page".into(), json!(cur_page));
                        m.insert("theme".into(), json!(if is_light { "light" } else { "dark" }));
                        m.insert("ui_style".into(), json!(cur_ui_style.as_str()));
                        m.insert("modern_palette".into(), json!(cur_modern_palette.as_str()));
                        m.insert("has_light".into(), json!(true));
                        m
                    },
                );
                if let Some(reply) = hook_reply {
                    for (k, v) in pending_apply {
                        let _ = state.apply_own_key(&k, &v);
                        need_repaint = true;
                    }
                    return Some(reply);
                }
                let trimmed = line.trim();
                let (cmd, arg) = trimmed
                    .split_once('\t')
                    .map(|(c, a)| (c.trim(), a.trim()))
                    .unwrap_or((trimmed, ""));
                let resp = match cmd {
                    "QUIT" => {
                        should_quit = true;
                        "OK".into()
                    }
                    "SHOW" => {
                        state.refresh_live();
                        raise_win = true;
                        need_repaint = true;
                        "OK".into()
                    }
                    "PAGE" => {
                        raise_win = true;
                        if arg.is_empty() || arg.eq_ignore_ascii_case("home") {
                            state.navigate_to(ViewMode::Home, true);
                            need_repaint = true;
                            "OK".into()
                        } else if catalog::is_classic_system_arg(arg) {
                            state.navigate_to(ViewMode::ClassicSystem, true);
                            need_repaint = true;
                            "OK".into()
                        } else if let Some(p) = catalog::find_page(arg) {
                            state.navigate_to(ViewMode::Page(p.id), true);
                            need_repaint = true;
                            "OK".into()
                        } else {
                            "NOPAGE".into()
                        }
                    }
                    _ => "OK".into(),
                };
                Some(resp)
            });
            if raise_win {
                window_geom::raise_and_activate(&conn, root, win);
            }
            if should_quit {
                STOP.store(true, Ordering::SeqCst);
                break;
            }
        }

        // 2. Drain X11 events (coalescing MotionNotify to eliminate hover/drag flicker!)
        let mut last_motion: Option<(i32, i32)> = None;
        while let Some(ev) = queued_ev.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            // Moved to a monitor of another scale: rebuild cursors, min-size hints, icons,
            // scroll offsets, and repaint at the new DPI; WM's ConfigureNotify brings the new size.
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                scale = ch.new;
                min_pw = ((min_w as f32) * scale).round().max(1.0) as u32;
                min_ph = ((min_h as f32) * scale).round().max(1.0) as u32;
                window_geom::apply_min_size_hints(&conn, win, min_pw, min_ph);
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                assets.clear_icons();
                state.on_scale_change(ch);
                need_repaint = true;
                if matches!(ev, Event::ConfigureNotify(_)) {
                    queued_ev = Some(ev);
                }
                break;
            }
            match ev {
                Event::MappingNotify(m) if m.request != Mapping::POINTER => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    text_keys = xkb::CoreKeymap::from_connection(&conn);
                    level3 = xkb::level3_mask(&conn, &text_keys);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    text_keys = xkb::CoreKeymap::from_connection(&conn);
                    level3 = xkb::level3_mask(&conn, &text_keys);
                }
                Event::Expose(_) => need_repaint = true,
                Event::ConfigureNotify(e) if e.window == win => {
                    let nw = (e.width as u32).max(min_pw);
                    let nh = (e.height as u32).max(min_ph);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        surface.ensure_size(&conn, cur_w, cur_h);
                        need_repaint = true;
                    }
                }
                Event::ClientMessage(cm)
                    if wm_delete != 0 && cm.data.as_data32()[0] == wm_delete =>
                {
                    STOP.store(true, Ordering::SeqCst);
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(sc_ev) => {
                    clip.handle_selection_clear(&sc_ev);
                }
                Event::LeaveNotify(_) => {
                    if state.hover_id.is_some() {
                        state.hover_id = None;
                        cursors.set(&conn, win, CursorKind::Arrow);
                        need_repaint = true;
                    }
                }
                Event::MotionNotify(mn) => {
                    last_motion = Some((mn.event_x as i32, mn.event_y as i32));
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    if state.handle_search_release() {
                        need_repaint = true;
                    }
                    if state.handle_focused_text_release() {
                        need_repaint = true;
                    }
                    if let Some(armed) = state.armed_hit.clone() {
                        let (mx, my) = (br.event_x as i32, br.event_y as i32);
                        if released_on_armed(&armed, &layout.hits, mx, my) {
                            handle_click(
                                &mut state,
                                &layout,
                                mx,
                                my,
                                br.state.contains(KeyButMask::SHIFT),
                                scale,
                                &conn,
                                win,
                                &mut clip,
                                &mut text,
                            );
                            // A picker opened on release starts like one opened on press.
                            if let Some(dd) = state.open_dropdown.as_ref() {
                                state.dd_ui = dropdown::DropdownUi::open(dd);
                            }
                        }
                        state.armed_hit = None;
                        need_repaint = true;
                    }
                    let was_sb = state.dragging_scrollbar.is_some()
                        || state.dragging_sidebar_scrollbar.is_some()
                        || state.dragging_lang_scrollbar.is_some()
                        || state.dd_ui.drag.is_some();
                    state.dd_ui.drag = None;
                    state.dragging_slider = None;
                    state.dragging_scrollbar = None;
                    state.dragging_sidebar_scrollbar = None;
                    state.dragging_lang_scrollbar = None;
                    if was_sb {
                        need_repaint = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    let wheel_dir = WheelCoalescer::dir_from_button(bp.detail);
                    if let Some(dir) = wheel_dir {
                        let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                        let over_lang_list = state.open_dropdown.is_none()
                            && layout
                                .hits
                                .iter()
                                .any(|h| h.id == "lang_list_viewport" && h.contains(mx, my));
                        if over_lang_list {
                            let total = lang_picker::filter_locales(&state.lang_query).len();
                            let max_s = total.saturating_sub(lang_picker::VISIBLE_ROWS);
                            if max_s > 0 {
                                let delta = dropdown::WHEEL_ROWS;
                                let next = if dir > 0 {
                                    state.lang_scroll.saturating_sub(delta)
                                } else {
                                    (state.lang_scroll + delta).min(max_s)
                                };
                                if next != state.lang_scroll {
                                    state.lang_scroll = next;
                                    need_repaint = true;
                                    continue;
                                }
                            }
                        }
                        // Inherit global nfua-scroll 3x bursts directly without coalescing
                        let step = ((48.0 * scale).round() as i32).max(24);
                        let over_sidebar = matches!(state.mode, ViewMode::Page(_))
                            && (bp.event_x as i32) < layout.sidebar_nav_w
                            && state.sidebar_max_scroll > 0;
                        if over_sidebar && state.open_dropdown.is_none() {
                            state.ensure_sidebar_active_visible = false;
                        }
                        let sidebar_max = state.sidebar_max_scroll;
                        if route_wheel(
                            state.open_dropdown.as_ref(),
                            &layout,
                            &mut state.dd_ui,
                            &mut state.hover_id,
                            (&mut state.scroll_y, state.max_scroll),
                            over_sidebar.then_some((&mut state.sidebar_scroll_y, sidebar_max)),
                            step,
                            dir,
                            (bp.event_x as i32, bp.event_y as i32),
                        ) {
                            need_repaint = true;
                        }
                    } else if bp.detail == 1 {
                        let dd_before = state.open_dropdown.as_ref().map(|d| d.key.clone());
                        if handle_click(
                            &mut state,
                            &layout,
                            bp.event_x as i32,
                            bp.event_y as i32,
                            bp.state.contains(KeyButMask::SHIFT),
                            scale,
                            &conn,
                            win,
                            &mut clip,
                            &mut text,
                        ) {
                            need_repaint = true;
                        }
                        match state.open_dropdown.as_ref() {
                            Some(dd) if dd_before.as_deref() != Some(dd.key.as_str()) => {
                                // A newly opened dropdown starts with its current value in view.
                                state.dd_ui = dropdown::DropdownUi::open(dd);
                            }
                            Some(_) => {}
                            None => state.dd_ui = dropdown::DropdownUi::default(),
                        }
                    } else if bp.detail == 8 {
                        // Mouse Back button
                        state.go_back();
                        need_repaint = true;
                    }
                }
                Event::KeyPress(e) => {
                    let ctrl = e.state.contains(KeyButMask::CONTROL);
                    let alt = e.state.contains(KeyButMask::MOD1);
                    let shift = e.state.contains(KeyButMask::SHIFT);
                    let ks = pkeys.group0_keysym(e.detail);
                    let raw_ks = text_keys.lookup_with_level3(e.detail, u16::from(e.state), level3);
                    let typed = typed_text_char(&text_keys, level3, e.detail, u16::from(e.state), ctrl || alt);
                    let mut xclip = X11KeyClip {
                        clip: &mut clip,
                        conn: &conn,
                        win,
                    };
                    match handle_key_press(
                        &mut state,
                        &layout,
                        KeyInput {
                            ks,
                            raw_ks,
                            typed,
                            ctrl,
                            alt,
                            shift,
                        },
                        &mut xclip,
                    ) {
                        KeyAction::None => {}
                        KeyAction::Repaint => need_repaint = true,
                        KeyAction::OpenAbout => {
                            let light_now = state.apps_light;
                            let mut repaint_cb = || {
                                let _ = surface.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            let about = l10n::about_info(&state.active_locale);
                            let about_info = about.as_about_info();
                            dialogs::show_about_dialog(
                                &conn,
                                screen_num,
                                win,
                                &mut text,
                                scale,
                                light_now,
                                &about_info,
                                &mut repaint_cb,
                            );
                            need_repaint = true;
                        }
                    }
                }
                _ => {}
            }
        }

        if STOP.load(Ordering::SeqCst) {
            break;
        }

        // Apply coalesced MotionNotify once per frame (zero hover/drag flicker!)
        if let Some((mx, my)) = last_motion {
            if state.dd_ui.drag.is_some() {
                // Dragging the open dropdown's scrollbar thumb.
                if dropdown_drag(&layout, &mut state.dd_ui, my) {
                    need_repaint = true;
                }
            } else if let Some(grab_off) = state.dragging_lang_scrollbar {
                if let Some(lsb) = layout.lang_scrollbar {
                    let next = lsb.drag_scroll(my, grab_off).clamp(0, lsb.max_scroll) as usize;
                    if next != state.lang_scroll {
                        state.lang_scroll = next;
                        need_repaint = true;
                    }
                }
            } else if let Some(grab_off) = state.dragging_sidebar_scrollbar {
                let prev = state.sidebar_scroll_y;
                apply_sidebar_scrollbar_drag(&mut state, &layout, my, grab_off);
                if state.sidebar_scroll_y != prev {
                    need_repaint = true;
                }
            } else if let Some(grab_off) = state.dragging_scrollbar {
                let prev = state.scroll_y;
                apply_scrollbar_drag(&mut state, &layout, my, grab_off);
                if state.scroll_y != prev {
                    need_repaint = true;
                }
            } else if let Some(ref skey) = state.dragging_slider.clone() {
                apply_slider_at(&mut state, &layout, skey, mx);
                need_repaint = true;
            } else if state.search_dragging {
                if state.handle_search_drag(&layout, mx, &mut text, scale) {
                    need_repaint = true;
                }
            } else if state.focused_text_dragging {
                if state.handle_focused_text_drag(&layout, mx, &mut text, scale) {
                    need_repaint = true;
                }
            } else {
                let top_hit = layout.hits.iter().rev().find(|h| h.contains(mx, my));
                let new_hover = top_hit.map(|h| h.id.clone());
                let want_cursor = top_hit.map(|h| h.cursor).unwrap_or(CursorKind::Arrow);
                cursors.set(&conn, win, want_cursor);
                if let Some(row) = layout
                    .dropdown
                    .as_ref()
                    .and_then(|g| g.row_at(mx, my, state.dd_ui.scroll))
                {
                    // The pointer drives the keyboard highlight too (one highlighted row).
                    if state.dd_ui.sel != Some(row) {
                        state.dd_ui.sel = Some(row);
                        need_repaint = true;
                    }
                }
                if new_hover != state.hover_id {
                    state.hover_id = new_hover;
                    need_repaint = true;
                }
            }
        }

        if state.pending_custom_color {
            state.pending_custom_color = false;
            let mut tok = nfua_common_rs::modern_ui::ModernTokens::for_palette(
                nfua_common_rs::modern_ui::current_palette_id(),
                state.apps_light,
                &state.accent_hex,
            );
            tok.apply_overrides(&nfua_common_rs::modern_ui::current_custom_colors());
            if theme::effective_ui_style("nfua-settings") == theme::UiStyle::Classic {
                tok.r_window = 0;
                tok.r_card = 0;
                tok.r_input = 0;
                tok.r_tile = 0;
                tok.r_pill = 0;
            }
            let init_hex = state.accent_hex.clone();
            let title = l10n::tr_for(&state.active_locale, "Custom color...");
            let mut repaint_cb = || {
                let _ = surface.present(&conn, win, gc, depth);
                let _ = conn.flush();
            };
            if let Some(hex) = nfua_common_rs::color_picker::show_color_picker_dialog(
                &conn,
                screen_num,
                win,
                &mut text,
                scale,
                title,
                &init_hex,
                &tok,
                &mut repaint_cb,
            ) {
                if state.palette_target == "accent" {
                    state.accent_hex = hex;
                    state.apply_theme_write();
                } else if state.palette_target == "frames" {
                    apply_frames_colour(&hex);
                    state.status_banner = format!("Window frames colour set to {hex}");
                } else if state.palette_target == "taskbar" {
                    apply_taskbar_colour(&hex);
                    state.status_banner = format!("Taskbar tint set to {hex}");
                }
            }
            need_repaint = true;
        }

        // Keep live PageWatcher synced with the active page's bound config files
        page_watcher.sync_mode(state.mode, &state.page_items);

        if need_repaint {
            if state.randr_displays.is_empty()
                && matches!(
                    state.mode,
                    ViewMode::Page("display" | "advanced-display" | "about")
                )
            {
                state.randr_displays = probe_randr_summary(&conn, root);
                if matches!(state.mode, ViewMode::Page("display" | "advanced-display")) {
                    let st = mixed_hz::report_x11_sync_target(
                        &conn,
                        root,
                        &mixed_hz::default_config_dir(),
                    );
                    if let Ok(mut g) = state.async_data.lock() {
                        if g.mixed_hz_sync_status.is_none() {
                            g.mixed_hz_sync_status = Some(st);
                        }
                    }
                }
            }
            if state.active_locale != title_locale {
                title_locale = state.active_locale.clone();
                window_geom::set_window_title(&conn, win, l10n::tr_for(&title_locale, title_key));
            }
            page_watcher.snapshot_sigs();
            layout = paint_state(&mut surface, &mut text, &mut assets, &mut state, scale);
            let _ = surface.present(&conn, win, gc, depth);
            let _ = conn.flush();
        }

        // Never sleep in poll(2) if x11rb already buffered an event in userspace!
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        if let Ok(Some(ev)) = conn.poll_for_event() {
            queued_ev = Some(ev);
            continue;
        }

        // 3. Poll X11 + IPC + async wake pipe + inotify PageWatcher cleanly (0% idle CPU!)
        let mut pfds = Vec::with_capacity(4);
        pfds.push(libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        });
        if ipc_fd >= 0 {
            pfds.push(libc::pollfd {
                fd: ipc_fd,
                events: libc::POLLIN,
                revents: 0,
            });
            if let Some(ref srv) = ipc_server {
                for cfd in srv.client_fds() {
                    pfds.push(libc::pollfd {
                        fd: cfd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
            }
        }
        if wake_r >= 0 {
            pfds.push(libc::pollfd {
                fd: wake_r,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let watch_fd = page_watcher.fd();
        if watch_fd >= 0 {
            pfds.push(libc::pollfd {
                fd: watch_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let mut timeout = idle_poll_timeout_ms(
            state.display_pending.is_some(),
            wake_r >= 0,
            page_watcher.fully_covered(),
        );
        if let Some(rem_ms) = state.status_banner_remaining_ms(Instant::now()) {
            timeout = timeout.min(rem_ms.max(50));
        }
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
        let mut async_or_ext_changed = false;
        if n > 0 {
            if let Some(ref wp) = wake {
                if pfds.iter().any(|p| p.fd == wp.read_fd && (p.revents & libc::POLLIN) != 0) {
                    wp.drain();
                    async_or_ext_changed = true;
                }
            }
        }
        let wake_now = Instant::now();
        if state.poll_async_completions(wake_now) || state.tick_status_banner(wake_now) {
            async_or_ext_changed = true;
        }
        // Check for any external config/theme/font changes (instant via inotify + mtime fallback)
        if page_watcher.poll_changed() {
            state.refresh_live();
            let sm = theme::font_smoothing();
            if sm != cur_smoothing {
                cur_smoothing = sm;
                text.set_mode(match sm {
                    FontSmoothing::Off => TextMode::HardPixel,
                    FontSmoothing::On => TextMode::Smooth,
                });
            }
            async_or_ext_changed = true;
        }
        if async_or_ext_changed {
            if state.active_locale != title_locale {
                title_locale = state.active_locale.clone();
                window_geom::set_window_title(&conn, win, l10n::tr_for(&title_locale, title_key));
            }
            layout = paint_state(&mut surface, &mut text, &mut assets, &mut state, scale);
            let _ = surface.present(&conn, win, gc, depth);
            let _ = conn.flush();
        }
    }

    // Closing is no "Keep changes".
    state.finish_display(false);

    // Save exact outer window geometry on close (drift-free at 200% HiDPI!)
    if let Some(ref gs) = geom_store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, root, win) {
            let maxd = window_geom::is_maximized(&conn, win);
            let _ = gs.save(geom_key, SavedGeom::new(ox, oy, ow, oh, maxd, scale));
        }
    }

    cursors.release(&conn);
    surface.release(&conn);
    0
}

fn handle_cli_hooks(args: &[String], is_classic: bool) -> Option<i32> {
    let app_id = if is_classic {
        "nfua-settings-system"
    } else {
        "nfua-settings"
    };
    let sock = ipc::socket_path(app_id, false);
    let cfg = backends::own_cfg_path();
    let keys: KeyTable = backends::own_key_table();

    if args.iter().any(|a| a == "--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return Some(0);
    }

    // Route `ui_style` and `modern_palette` reads/writes to `~/.config/nfua/shell/theme.json`
    // (preserving `apps`, `shell`, `accent`, `modern_colors`, and sibling keys) when Settings
    // is stopped, and forward via IPC when running.
    if let Some(idx) = args.iter().position(|a| cli::HOOKS.contains(&a.as_str())) {
        let op = args[idx].as_str();
        let rest = &args[idx + 1..];
        match op {
            "--status" => {
                let mut st = cli::query_status(
                    &keys,
                    Some(&sock),
                    &cfg,
                    || {
                        let th = theme::current_theme();
                        let style = backends::read_ui_style();
                        let palette = backends::read_modern_palette();
                        let gcfg = backends::read_glass_config();
                        let mut m = Map::new();
                        m.insert("running".into(), json!(false));
                        m.insert("visible".into(), json!(false));
                        m.insert("page".into(), Value::Null);
                        m.insert("resident".into(), json!(false));
                        m.insert("idle_rss_mb".into(), json!(0.0));
                        m.insert(
                            "theme".into(),
                            json!(if th.apps_mode == ThemeMode::Light {
                                "light"
                            } else {
                                "dark"
                            }),
                        );
                        m.insert("ui_style".into(), json!(style.as_str()));
                        m.insert("modern_palette".into(), json!(palette.as_str()));
                        m.insert("glass_enabled".into(), json!(gcfg.glass_enabled));
                        m.insert("glass_strength".into(), json!(gcfg.glass_strength.as_str()));
                        m.insert(
                            "glass_live_wallpaper".into(),
                            json!(gcfg.glass_live_wallpaper.as_str()),
                        );
                        m.insert("has_light".into(), json!(true));
                        m
                    },
                    || ipc::lock_pid(app_id),
                );
                if let Some(Value::Object(settings)) = st.get_mut("settings") {
                    let gcfg = backends::read_glass_config();
                    settings.insert(
                        "ui_style".into(),
                        json!(backends::read_ui_style().as_str()),
                    );
                    settings.insert(
                        "modern_palette".into(),
                        json!(backends::read_modern_palette().as_str()),
                    );
                    settings.insert("glass_enabled".into(), json!(gcfg.glass_enabled));
                    settings.insert("glass_strength".into(), json!(gcfg.glass_strength.as_str()));
                    settings.insert(
                        "glass_live_wallpaper".into(),
                        json!(gcfg.glass_live_wallpaper.as_str()),
                    );
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&Value::Object(st))
                        .unwrap_or_else(|_| "{}".into())
                );
                return Some(cli::OK);
            }
            "--get"
                if rest.len() == 1
                    && matches!(
                        rest[0].as_str(),
                        "ui_style"
                            | "modern_palette"
                            | "glass_enabled"
                            | "glass_strength"
                            | "glass_live_wallpaper"
                    ) =>
            {
                let key = rest[0].as_str();
                let fallback = || match key {
                    "ui_style" => json!(backends::read_ui_style().as_str()),
                    "modern_palette" => json!(backends::read_modern_palette().as_str()),
                    "glass_enabled" => json!(backends::read_glass_config().glass_enabled),
                    "glass_strength" => json!(backends::read_glass_config().glass_strength.as_str()),
                    _ => json!(backends::read_glass_config().glass_live_wallpaper.as_str()),
                };
                match ipc::ask(&sock, &format!("GET {key}"), Duration::from_millis(800)) {
                    AskResult::Reply(r) if r.starts_with("OK") => {
                        let tail = r[2..].trim();
                        if tail.is_empty() {
                            println!("{}", serde_json::to_string(&fallback()).unwrap_or_else(|_| "null".into()));
                        } else {
                            println!("{tail}");
                        }
                    }
                    _ => {
                        println!("{}", serde_json::to_string(&fallback()).unwrap_or_else(|_| "null".into()));
                    }
                }
                return Some(cli::OK);
            }
            "--set" => {
                let multi = rest.len() >= 2 && rest.iter().all(|a| a.contains('='));
                if multi
                    && rest.iter().any(|a| {
                        a.starts_with("ui_style=")
                            || a.starts_with("modern_palette=")
                            || a.starts_with("glass_enabled=")
                            || a.starts_with("glass_strength=")
                            || a.starts_with("glass_live_wallpaper=")
                    })
                {
                    let mut pairs = Map::new();
                    for arg in rest {
                        let (k, v) = arg.split_once('=').unwrap();
                        if pairs.contains_key(k) {
                            eprintln!("{app_id}: --set: a key is given twice");
                            return Some(cli::USAGE);
                        }
                        pairs.insert(k.to_string(), Value::String(v.to_string()));
                    }
                    let values = match keys.parse_many(&pairs) {
                        Ok(v) => v,
                        Err(e) => {
                            eprintln!("{app_id}: {e} (nothing was changed)");
                            return Some(cli::REFUSED);
                        }
                    };
                    let wire = format!(
                        "SETMANY {}",
                        serde_json::to_string(&Value::Object(pairs))
                            .unwrap_or_else(|_| "{}".into())
                    );
                    match ipc::ask(&sock, &wire, Duration::from_secs(5)) {
                        AskResult::NoServer => {
                            let mut other = Map::new();
                            for (k, v) in &values {
                                if k == "ui_style" {
                                    if let Some(s) = v.as_str().and_then(UiStyle::from_str_opt) {
                                        if let Err(e) = backends::write_ui_style(s) {
                                            eprintln!("{app_id}: cannot write ui_style: {e}");
                                            return Some(cli::REFUSED);
                                        }
                                    }
                                } else if k == "modern_palette" {
                                    if let Some(p) =
                                        v.as_str().and_then(ModernPaletteId::from_str_opt)
                                    {
                                        if let Err(e) = backends::write_modern_palette(p) {
                                            eprintln!(
                                                "{app_id}: cannot write modern_palette: {e}"
                                            );
                                            return Some(cli::REFUSED);
                                        }
                                    }
                                } else if k == "glass_enabled" {
                                    if let Some(b) = v.as_bool() {
                                        let mut g = backends::read_glass_config();
                                        g.glass_enabled = b;
                                        if let Err(e) = backends::write_glass_config(g) {
                                            eprintln!("{app_id}: cannot write glass_enabled: {e}");
                                            return Some(cli::REFUSED);
                                        }
                                    }
                                } else if k == "glass_strength" {
                                    if let Some(s) = v.as_str().and_then(GlassStrength::from_str_opt)
                                    {
                                        let mut g = backends::read_glass_config();
                                        g.glass_strength = s;
                                        if let Err(e) = backends::write_glass_config(g) {
                                            eprintln!("{app_id}: cannot write glass_strength: {e}");
                                            return Some(cli::REFUSED);
                                        }
                                    }
                                } else if k == "glass_live_wallpaper" {
                                    if let Some(m) = v.as_str().and_then(GlassLiveMode::from_str_opt)
                                    {
                                        let mut g = backends::read_glass_config();
                                        g.glass_live_wallpaper = m;
                                        if let Err(e) = backends::write_glass_config(g) {
                                            eprintln!(
                                                "{app_id}: cannot write glass_live_wallpaper: {e}"
                                            );
                                            return Some(cli::REFUSED);
                                        }
                                    }
                                } else {
                                    other.insert(k.clone(), v.clone());
                                }
                            }
                            if !other.is_empty() {
                                if let Err(e) = config::merge_write(&cfg, &other, &[], false) {
                                    eprintln!("{app_id}: cannot write the settings: {e}");
                                    return Some(cli::REFUSED);
                                }
                            }
                            println!(
                                "{}",
                                serde_json::to_string(&Value::Object(values))
                                    .unwrap_or_else(|_| "{}".into())
                            );
                            return Some(cli::OK);
                        }
                        AskResult::Reply(r) if r.starts_with("OK") => {
                            let tail = r[2..].trim();
                            if tail.is_empty() {
                                println!(
                                    "{}",
                                    serde_json::to_string(&Value::Object(values))
                                        .unwrap_or_else(|_| "{}".into())
                                );
                            } else {
                                println!("{tail}");
                            }
                            return Some(cli::OK);
                        }
                        AskResult::Reply(r) => {
                            let msg = r.trim().strip_prefix("ERR ").unwrap_or(r.trim());
                            eprintln!("{app_id}: {msg} (nothing was changed)");
                            return Some(cli::REFUSED);
                        }
                        AskResult::NoReply => {
                            eprintln!(
                                "{app_id}: the running app did not answer (nothing was changed)"
                            );
                            return Some(cli::REFUSED);
                        }
                    }
                }
                let single_theme: Option<(&str, &str)> = if rest.len() == 1 {
                    rest[0]
                        .strip_prefix("ui_style=")
                        .map(|v| ("ui_style", v))
                        .or_else(|| {
                            rest[0]
                                .strip_prefix("modern_palette=")
                                .map(|v| ("modern_palette", v))
                        })
                        .or_else(|| {
                            rest[0]
                                .strip_prefix("glass_enabled=")
                                .map(|v| ("glass_enabled", v))
                        })
                        .or_else(|| {
                            rest[0]
                                .strip_prefix("glass_strength=")
                                .map(|v| ("glass_strength", v))
                        })
                        .or_else(|| {
                            rest[0]
                                .strip_prefix("glass_live_wallpaper=")
                                .map(|v| ("glass_live_wallpaper", v))
                        })
                } else if rest.len() == 2
                    && matches!(
                        rest[0].as_str(),
                        "ui_style"
                            | "modern_palette"
                            | "glass_enabled"
                            | "glass_strength"
                            | "glass_live_wallpaper"
                    )
                {
                    Some((rest[0].as_str(), rest[1].as_str()))
                } else {
                    None
                };
                if let Some((theme_key, raw_val)) = single_theme {
                    let parsed =
                        match keys.parse(theme_key, &Value::String(raw_val.to_string())) {
                            Ok(v) => v,
                            Err(e) => {
                                eprintln!("{app_id}: {e}");
                                return Some(cli::REFUSED);
                            }
                        };
                    let wire = format!(
                        "SET {theme_key} {}",
                        serde_json::to_string(&parsed).unwrap_or_else(|_| "null".into())
                    );
                    match ipc::ask(&sock, &wire, Duration::from_secs(5)) {
                        AskResult::NoServer => {
                            let wr = match theme_key {
                                "ui_style" => {
                                    let style = parsed
                                        .as_str()
                                        .and_then(UiStyle::from_str_opt)
                                        .unwrap_or(UiStyle::Classic);
                                    backends::write_ui_style(style)
                                }
                                "modern_palette" => {
                                    let palette = parsed
                                        .as_str()
                                        .and_then(ModernPaletteId::from_str_opt)
                                        .unwrap_or(ModernPaletteId::TitaniumNeon);
                                    backends::write_modern_palette(palette)
                                }
                                "glass_enabled" => {
                                    let mut g = backends::read_glass_config();
                                    g.glass_enabled = parsed.as_bool().unwrap_or(false);
                                    backends::write_glass_config(g)
                                }
                                "glass_strength" => {
                                    let mut g = backends::read_glass_config();
                                    g.glass_strength = parsed
                                        .as_str()
                                        .and_then(GlassStrength::from_str_opt)
                                        .unwrap_or(GlassStrength::Balanced);
                                    backends::write_glass_config(g)
                                }
                                _ => {
                                    let mut g = backends::read_glass_config();
                                    g.glass_live_wallpaper = parsed
                                        .as_str()
                                        .and_then(GlassLiveMode::from_str_opt)
                                        .unwrap_or(GlassLiveMode::Live144Hz);
                                    backends::write_glass_config(g)
                                }
                            };
                            if let Err(e) = wr {
                                eprintln!("{app_id}: cannot write {theme_key}: {e}");
                                return Some(cli::REFUSED);
                            }
                            println!(
                                "{}",
                                serde_json::to_string(&parsed).unwrap_or_else(|_| "\"\"".into())
                            );
                            return Some(cli::OK);
                        }
                        AskResult::Reply(r) if r.starts_with("OK") => {
                            let tail = r[2..].trim();
                            if tail.is_empty() {
                                println!(
                                    "{}",
                                    serde_json::to_string(&parsed)
                                        .unwrap_or_else(|_| "\"\"".into())
                                );
                            } else {
                                println!("{tail}");
                            }
                            return Some(cli::OK);
                        }
                        AskResult::Reply(r) => {
                            let msg = r.trim().strip_prefix("ERR ").unwrap_or(r.trim());
                            eprintln!("{app_id}: {msg}");
                            return Some(cli::REFUSED);
                        }
                        AskResult::NoReply => {
                            eprintln!("{app_id}: the running app did not answer");
                            return Some(cli::REFUSED);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    cli::run_hooks(
        args,
        app_id,
        &keys,
        Some(&sock),
        &cfg,
        false,
        || {
            let th = theme::current_theme();
            let style = backends::read_ui_style();
            let palette = backends::read_modern_palette();
            let mut m = Map::new();
            m.insert("running".into(), json!(false));
            m.insert("visible".into(), json!(false));
            m.insert("page".into(), Value::Null);
            m.insert("resident".into(), json!(false));
            m.insert("idle_rss_mb".into(), json!(0.0));
            m.insert(
                "theme".into(),
                json!(if th.apps_mode == ThemeMode::Light {
                    "light"
                } else {
                    "dark"
                }),
            );
            m.insert("ui_style".into(), json!(style.as_str()));
            m.insert("modern_palette".into(), json!(palette.as_str()));
            m.insert("has_light".into(), json!(true));
            m
        },
        || ipc::lock_pid(app_id),
        &mut out,
        &mut err,
    )
}

/// `--mouse` and its long form `--mouse-properties` open the Mouse Properties dialog.
pub fn is_mouse_arg(a: &str) -> bool {
    a == "--mouse" || a == "--mouse-properties"
}

/// `--theme dark|light` (screenshots of the Mouse Properties dialog): `Some(true)` = light.
pub fn theme_override_arg(args: &[String]) -> Result<Option<bool>, String> {
    let mut out = None;
    let mut i = 0;
    while i < args.len() {
        let val = if args[i] == "--theme" {
            i += 1;
            Some(args.get(i).map(String::as_str).unwrap_or(""))
        } else {
            args[i].strip_prefix("--theme=")
        };
        if let Some(v) = val {
            out = match v.to_ascii_lowercase().as_str() {
                "dark" => Some(false),
                "light" => Some(true),
                "" => return Err("nfua-settings: --theme needs dark or light".into()),
                other => {
                    return Err(format!(
                        "nfua-settings: unknown theme {other:?} (expected: dark, light)"
                    ))
                }
            };
        }
        i += 1;
    }
    Ok(out)
}

/// Parse CLI launch arguments into an initial `ViewMode` (or error exit code 2).
pub fn resolve_initial_mode(args: &[String]) -> Result<ViewMode, String> {
    if args.iter().any(|a| is_mouse_arg(a)) {
        let mut tab = mouseprops::MouseTab::Buttons;
        let mut i = 0;
        while i < args.len() {
            if args[i] == "--tab" {
                let Some(val) = args.get(i + 1) else {
                    return Err(
                        "nfua-settings: --tab needs a tab name (buttons, pointers, options, wheel, hardware, esports)"
                            .into(),
                    );
                };
                tab = mouseprops::MouseTab::parse(val).ok_or_else(|| {
                    format!(
                        "nfua-settings: unknown mouse tab {val:?} (expected: buttons, pointers, options, wheel, hardware, esports)"
                    )
                })?;
                i += 2;
                continue;
            } else if let Some(val) = args[i].strip_prefix("--tab=") {
                tab = mouseprops::MouseTab::parse(val).ok_or_else(|| {
                    format!(
                        "nfua-settings: unknown mouse tab {val:?} (expected: buttons, pointers, options, wheel, hardware, esports)"
                    )
                })?;
            }
            i += 1;
        }
        return Ok(ViewMode::MouseProperties(tab));
    }

    if let Some(pos) = args.iter().position(|a| a == "--control") {
        let sub = args
            .get(pos + 1)
            .map(String::as_str)
            .filter(|s| !s.starts_with("--"));
        return match sub {
            Some("appearance") => Ok(ViewMode::Page("colours")),
            _ => Ok(ViewMode::ClassicSystem),
        };
    }

    let is_classic_flag = args
        .iter()
        .any(|a| matches!(a.as_str(), "--classic-system" | "--system" | "--control-panel"));
    if is_classic_flag {
        return Ok(ViewMode::ClassicSystem);
    }

    let mut page_arg: Option<String> = None;
    if let Some(pos) = args.iter().position(|a| a == "--page") {
        if let Some(val) = args.get(pos + 1) {
            page_arg = Some(val.clone());
        } else {
            return Err("nfua-settings: --page needs a name (see --list-pages)".into());
        }
    } else {
        // Positional [PAGE] argument (ignoring values belonging to --shot / --page / --control / --tab)
        let mut skip_next = false;
        for a in args {
            if skip_next {
                skip_next = false;
                continue;
            }
            if a == "--shot" || a == "--page" || a == "--control" || a == "--tab" || a == "--theme" {
                skip_next = true;
                continue;
            }
            if !a.starts_with("--") {
                page_arg = Some(a.clone());
                break;
            }
        }
    }

    if let Some(ref pa) = page_arg {
        if pa.eq_ignore_ascii_case("home") || pa.eq_ignore_ascii_case("ms-settings:home") {
            Ok(ViewMode::Home)
        } else if pa.eq_ignore_ascii_case("main.cpl") {
            Ok(ViewMode::MouseProperties(mouseprops::MouseTab::Buttons))
        } else if catalog::is_classic_system_arg(pa) {
            Ok(ViewMode::ClassicSystem)
        } else if let Some(p) = catalog::find_page(pa) {
            Ok(ViewMode::Page(p.id))
        } else {
            eprintln!("nfua-settings: unknown page {pa:?} (see --list-pages)");
            Ok(ViewMode::Home)
        }
    } else {
        Ok(ViewMode::Home)
    }
}

/// "Use HDR" is never written from an agent session (`agent_gate`).
fn hdr_toggle_blocked() -> bool {
    nfua_common_rs::agent_gate::current_env_is_agent() || !nfua_common_rs::agent_gate::agent_env_keys().is_empty()
}

/// `(arguments of Settings, the program's command line)`: everything after the first
/// `--hdr-session-command` belongs to the program.
fn split_hdr_session(args: &[String]) -> (&[String], Option<&[String]>) {
    match args.iter().position(|a| a == "--hdr-session-command") {
        Some(i) => (&args[..i], Some(&args[i + 1..])),
        None => (args, None),
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let _ = nfua_common_rs::i18n::reload_active_locale();
    let all: Vec<String> = env::args().skip(1).collect();
    // Everything after `--hdr-session-command` is the program's own command line: handled before
    // any flag of Settings is looked for, so a game's `-h`, `--help` or `--sync-display-xorg` is
    // never taken as one.
    let (args, hdr_inner) = split_hdr_session(&all);
    if let Some(inner) = hdr_inner {
        // Read-only: what the HDR game session runs, for its launcher. While HDR is off nothing is
        // probed (no display query, no sysfs read) and there is nothing to run.
        let cfg = nfua_common_rs::hdr::HdrConfig::load();
        let v = hdr_page::session_command_json(cfg, inner, |cfg| {
            hdr_page::HdrProbe::collect_with(&AdvancedDisplayInfo::collect().outputs, cfg)
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return;
    }
    let args = args.to_vec();

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-settings-rs 1.0.0");
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Usage: nfua-settings-rs [PAGE | --page NAME | --classic-system | --system | \
             --control [SUB] | --control-panel | --mouse[-properties] [--tab buttons|pointers|options|wheel|hardware|esports] \
             [--theme dark|light] | \
             --project | --apply-display-mode [--dry-run] | --sync-display-xorg [--dry-run] | \
             --hdr-session-command [PROGRAM ARGS...] | --list-pages [--json] | --status | --get KEY | --set KEY=VAL | --keys [--json] | \
             --quit | --standalone | --bench-update | --updates-json | --shot PATH | --version | --help]"
        );
        return;
    }
    if args.iter().any(|a| a == "--sync-display-xorg") {
        let dry_run = args.iter().any(|a| a == "--dry-run");
        match display_layout::sync_xorg_cli(dry_run) {
            Ok(msg) => println!("{msg}"),
            Err(e) => {
                eprintln!("Display initializer not synced: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--apply-display-mode") {
        let dry_run = args.iter().any(|a| a == "--dry-run");
        println!("{}", display_layout::apply_saved(dry_run));
        return;
    }
    if args.iter().any(|a| a == "--project") {
        let _ = backends::spawn_external("nfua-project", &[]);
        return;
    }
    if args.iter().any(|a| a == "--bench-update" || a == "--updates-json") {
        let up = sysdata::load_update_status();
        println!(
            "{}",
            json!({
                "installed_packages": up.installed_packages,
                "pending_updates": up.pending_updates,
                "pending_sample": up.pending_sample,
                "source": up.update_source,
                "last_checked": up.last_checked,
                "history_entries": up.history.len(),
                "parse_ms": up.parse_ms,
                "scan_ms": up.scan_ms,
            })
        );
        return;
    }
    if args.iter().any(|a| a == "--list-pages") {
        if args.iter().any(|a| a == "--json") {
            println!(
                "{}",
                serde_json::to_string_pretty(&catalog::list_pages_json()).unwrap_or_default()
            );
        } else {
            let loc = nfua_common_rs::i18n::current_locale();
            let also_lbl = l10n::tr_for(loc, "also");
            for c in &catalog::CATEGORIES {
                println!("{}", l10n::tr_for(loc, c.title));
                for p in catalog::pages_in_category(c.id) {
                    let pt = l10n::tr_for(loc, p.title);
                    if p.aliases.is_empty() {
                        println!("  {:24} {pt}", p.id);
                    } else {
                        println!("  {:24} {pt}   ({also_lbl}: {})", p.id, p.aliases.join(", "));
                    }
                }
            }
        }
        return;
    }

    let is_mouse_flag = args.iter().any(|a| is_mouse_arg(a));
    let is_classic_flag = args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--classic-system" | "--system" | "--control-panel" | "--control"
        )
    });
    let standalone = args.iter().any(|a| a == "--standalone");

    if !standalone {
        if is_mouse_flag {
            if let Some(rc) = mouseprops::handle_mouse_cli_hooks(&args) {
                std::process::exit(rc);
            }
        } else if let Some(rc) = handle_cli_hooks(&args, is_classic_flag) {
            std::process::exit(rc);
        }
    }

    let shot = args
        .iter()
        .position(|a| a == "--shot")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);

    let initial_mode = match resolve_initial_mode(&args) {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };

    let _ = paths::home_dir();
    if let ViewMode::MouseProperties(tab) = initial_mode {
        let theme = match theme_override_arg(&args) {
            Ok(t) => t,
            Err(msg) => {
                eprintln!("{msg}");
                std::process::exit(2);
            }
        };
        std::process::exit(mouseprops::run_mouseprops_gui(tab, standalone, shot, theme));
    }
    std::process::exit(run_gui(initial_mode, standalone, shot));
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    use crate::backends::{SettingHook, StorageRoot};
    use std::sync::Mutex;

    #[test]
    fn everything_after_hdr_session_command_belongs_to_the_program() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let args = v(&["--hdr-session-command", "game", "-h", "1440", "--help", "--sync-display-xorg", "-V"]);
        let (own, inner) = split_hdr_session(&args);
        assert!(own.is_empty());
        assert_eq!(inner.unwrap(), &v(&["game", "-h", "1440", "--help", "--sync-display-xorg", "-V"])[..]);
        let args = v(&["--dry-run", "--hdr-session-command"]);
        assert_eq!(split_hdr_session(&args), (&args[..1], Some(&[][..])));
        let args = v(&["--help"]);
        assert_eq!(split_hdr_session(&args), (&args[..], None));
        // Handled before any flag of Settings is looked for, and listed in --help.
        let src = include_str!("lib.rs");
        let main = src.split("fn __nfua_orig_main() {").nth(1).unwrap();
        let hdr_at = main.find("if let Some(inner) = hdr_inner").unwrap();
        for flag in ["\"--version\"", "\"--help\"", "\"--sync-display-xorg\")"] {
            assert!(main.find(flag).unwrap() > hdr_at, "{flag} is looked for before the HDR command");
        }
        assert!(main.contains("--hdr-session-command [PROGRAM ARGS...]"));
    }

    #[test]
    fn use_hdr_is_never_written_from_an_agent_session() {
        let src = include_str!("lib.rs");
        let body = src.split("if id == \"hdr_toggle\" {").nth(1).unwrap();
        let gate = body.find("hdr_toggle_blocked()").unwrap();
        assert!(gate < body.find("save_to(").unwrap(), "gate first, then the write");
        let f = src.split("fn hdr_toggle_blocked() -> bool {").nth(1).unwrap();
        assert!(f[..f.find('}').unwrap()].contains("agent_gate::"));
    }

    #[test]
    fn number_steppers_use_refresh_stops_only_for_the_live_cap() {
        assert_eq!(number_step(catalog::LIVE_FPS_CUSTOM_KEY, 144, 1, 1), 160);
        assert_eq!(number_step(catalog::LIVE_FPS_CUSTOM_KEY, 1024, -1, 1), 1000);
        assert_eq!(number_step("alttab.fps", 15, 1, 1), 16);
        assert_eq!(number_step("ac.toast_ms", 5000, -1, 500), 4500);
    }

    #[test]
    fn randr_summary_never_invents_a_rate() {
        assert_eq!(randr_summary_line("DP-0", 1920, 1080, Some(1023.98)), "DP-0: 1920x1080 @ 1024 Hz");
        assert_eq!(randr_summary_line("DP-0", 1920, 1080, Some(4000.0)), "DP-0: 1920x1080 @ 4000 Hz");
        assert_eq!(randr_summary_line("DP-0", 1920, 1080, None), "DP-0: 1920x1080");
        assert!(!DISPLAYS_UNAVAILABLE.contains("Hz"));
    }

    #[test]
    fn usb_buttons_run_on_release_and_drag_off_cancels() {
        assert!(arms_on_release(usb_topology::REFRESH_HIT));
        assert!(arms_on_release("action:mouse.usb") && arms_on_release("action:lat.usb"));
        assert!(arms_on_release("action:mouse.props") && arms_on_release("live:smooth_gaming"));
        assert!(!arms_on_release("slider:nightlight.strength") && !arms_on_release("search") && !arms_on_release("choice:colour_mode"));
        let hit = |id: &str, x: i32| render::HitRect { id: id.into(), x, y: 0, w: 50, h: 20, cursor: CursorKind::Pointer };
        let hits = vec![hit(usb_topology::REFRESH_HIT, 0), hit("action:mouse.usb", 60)];
        assert!(released_on_armed(usb_topology::REFRESH_HIT, &hits, 10, 10), "release on the same button runs it");
        assert!(!released_on_armed(usb_topology::REFRESH_HIT, &hits, 70, 10), "dragged onto another button: cancelled");
        assert!(!released_on_armed(usb_topology::REFRESH_HIT, &hits, 10, 40), "dragged off: cancelled");
    }

    #[test]
    fn gpu_clock_buttons_run_on_release() {
        for id in [
            "live:gpuclk_mode:snappy",
            "live:gpuclk_cap:on",
            "live:gpuclk_floor_inc",
            "live:gpuclk_persist",
            "live:gpuclk_apply",
            "live:gpuclk_reset",
            "live:gpuclk_refresh",
            "live:pmz_mode:1",
            "live:pmz_follow",
        ] {
            assert!(arms_on_release(id), "{id}");
        }
        assert!(!arms_on_release("slider:live_gpuclk_floor"), "sliders drag on press");
        assert!(arms_on_release("live:gpu_pl_apply"), "universal MouseUp arms power limit buttons too");
    }

    #[test]
    fn test_search_finds_gpu_tuning_and_cpu_clocks_and_links_open_them() {
        let hw = HardwareInfo::default();
        let ids = |q: &str| catalog::search_catalog(q, &hw, 20).iter().map(|h| (h.page_id, h.item_key)).collect::<Vec<_>>();
        for q in ["gpu tuning", "vram", "jelly", "anti jelly", "powermizer", "radeon", "intel", "core cap", "gpu clock"] {
            let hits = ids(q);
            assert!(hits.iter().any(|(p, _)| *p == catalog::GPU_TUNING_PAGE), "{q:?} must find gpu-tuning, got {hits:?}");
        }
        for q in ["cpu clock", "downclock", "governor", "turbo", "epp"] {
            let hits = ids(q);
            assert!(hits.iter().any(|(p, _)| *p == "performance"), "{q:?} must find performance, got {hits:?}");
        }
        for (page, key) in [
            ("powersleep", "power.gpuclk"),
            ("performance", "perf.gpuclk"),
            ("gaming-latency", "lat.gpuclk"),
            ("display", "display.gputune"),
            ("advanced-display", "advdisp.gputune"),
        ] {
            let items = catalog::build_page_items(page, &hw);
            let it = items.iter().find(|i| i.key == key).unwrap_or_else(|| panic!("{page}: {key} missing"));
            assert_eq!(it.label, catalog::GPU_TUNING_LINK_TITLE);
            assert!(matches!(it.kind, catalog::ItemKind::Link { action: catalog::ItemAction::OpenPage("gpu-tuning") }), "{page}");
        }
        for alias in ["gpu-tuning", "gpu", "gpu-clocks", "graphics-tuning", "vram-floor", "powermizer"] {
            assert!(catalog::find_page(alias).is_some_and(|p| p.id == "gpu-tuning"), "{alias}");
        }
        let page = catalog::find_page("gpu-tuning").unwrap();
        assert_eq!((page.cat_id, page.title, page.icon), ("system", "GPU Tuning", "page-gpu"));
        let cpu_page = catalog::find_page("performance").unwrap();
        assert_eq!((cpu_page.cat_id, cpu_page.title, cpu_page.icon), ("system", "CPU Tuning", "page-cpu"));
        let sys: Vec<&str> = catalog::pages_in_category("system").iter().map(|p| p.id).collect();
        let at = |id: &str| sys.iter().position(|p| *p == id).unwrap_or_else(|| panic!("{id} in {sys:?}"));
        assert_eq!(at("advanced-display"), at("display") + 1, "Advanced display right after Display");
        assert_eq!(at("gpu-tuning"), at("advanced-display") + 1, "GPU Tuning right after Advanced display");
        assert_eq!(at("gpu-drivers"), at("gpu-tuning") + 1, "Graphics Drivers right after GPU Tuning");
        assert_eq!(at("performance"), at("gpu-drivers") + 1, "CPU Tuning right after Graphics Drivers");
        assert!(catalog::find_page("power").is_some_and(|p| p.id == "powersleep"), "System → Power & sleep");

        for (page, key) in [("display", "display.gpudrv"), ("gpu-tuning", "gput.gpudrv")] {
            let items = catalog::build_page_items(page, &hw);
            let it = items.iter().find(|i| i.key == key).unwrap_or_else(|| panic!("{page}: {key} missing"));
            assert_eq!(it.label, catalog::GPU_DRIVERS_LINK_TITLE);
            assert!(matches!(it.kind, catalog::ItemKind::Link { action: catalog::ItemAction::OpenPage("gpu-drivers") }), "{page}");
        }
        for alias in ["gpu-drivers", "drivers", "nvidia-driver", "mesa", "gpu-driver"] {
            assert!(catalog::find_page(alias).is_some_and(|p| p.id == "gpu-drivers"), "{alias}");
        }
        let drv_page = catalog::find_page("gpu-drivers").unwrap();
        assert_eq!((drv_page.cat_id, drv_page.title, drv_page.icon), ("system", "Graphics Drivers", "page-gpu"));
        let gd_items = catalog::build_page_items("gpu-drivers", &hw);
        assert!(gd_items.iter().any(|i| i.key == catalog::GPU_DRIVERS_ITEM && matches!(i.kind, catalog::ItemKind::Custom { kind: catalog::CustomKind::GpuDrivers })));

        let gt = catalog::build_page_items("gpu-tuning", &hw);
        assert!(gt.iter().any(|i| i.key == catalog::GPU_TUNING_ITEM && matches!(i.kind, catalog::ItemKind::Custom { kind: catalog::CustomKind::GpuTuning })));
        let perf = catalog::build_page_items("performance", &hw);
        let pos = |k: &str| perf.iter().position(|i| i.key == k).unwrap_or_else(|| panic!("{k}"));
        assert!(pos(catalog::CPU_CLOCKS_ITEM) < pos("perf.mitigations"), "the CPU cockpit tops System → Performance");
        assert!(matches!(perf[pos(catalog::CPU_CLOCKS_ITEM)].kind, catalog::ItemKind::Custom { kind: catalog::CustomKind::PerfCpuClocks }));
        // The clocks section left Advanced display: only the link stays.
        let adv = catalog::build_page_items("advanced-display", &hw);
        assert!(!adv.iter().any(|i| matches!(i.kind, catalog::ItemKind::Custom { kind: catalog::CustomKind::GpuTuning })));
        let p = |k: &str| adv.iter().position(|i| i.key == k).unwrap_or_else(|| panic!("{k}"));
        assert!(p("advdisp.vrr_driver") < p("advdisp.gputune") && p("advdisp.gputune") < p("advdisp.games_hdr"));
    }

    /// Hit rects of the GPU / CPU cockpits: inside the page, no overlaps, buttons on MouseUp.
    fn check_cockpit_hits(lay: &render::FrameLayout, ours: &dyn Fn(&str) -> bool, pw: i32, ph: i32, tag: &str) -> Vec<String> {
        let hits: Vec<&render::HitRect> = lay.hits.iter().filter(|h| ours(&h.id)).collect();
        for (i, a) in hits.iter().enumerate() {
            assert!(a.w > 0 && a.h > 0 && a.x >= 0 && a.x + a.w <= pw && a.y + a.h <= ph, "{tag}: {} off-screen", a.id);
            // The moved Power Limit row keeps its press behaviour; sliders drag on press.
            if !a.id.starts_with("slider:")
                && !a.id.starts_with("live:gpu_pl_")
                && !a.id.starts_with("choice:")
            {
                assert!(arms_on_release(&a.id), "{tag}: {} must run on MouseUp", a.id);
            }
            for b in &hits[i + 1..] {
                let overlap = a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
                assert!(!overlap, "{tag}: {} overlaps {}", a.id, b.id);
            }
        }
        hits.iter().map(|h| h.id.clone()).collect()
    }

    fn nvidia_desktop_tuning() -> gpu_tuning::GpuTuningState {
        let mut st = gpu_tuning::sample_hybrid();
        let mut nv = st.gpus.remove(1);
        nv.card.suspended_rtd3 = false;
        nv.card.runtime_status = "active".into();
        nv.card.boot_vga = true;
        gpu_tuning::GpuTuningState { gpus: vec![nv], default_sel: 0, form_factor: gpu_tuning::FormFactor::DesktopAc }
    }

    #[test]
    fn test_gpu_tuning_page_layout_dark_and_light() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();
        let items: &'static [PageItem] = Box::leak(catalog::build_page_items("gpu-tuning", &hw).into_boxed_slice());
        let gc: &'static gpu_clocks::GpuClocksState = Box::leak(Box::new(gpu_clocks::sample_state()));
        let gp: &'static sys_backends::GpuPowerLimitState = Box::leak(Box::new(sys_backends::GpuPowerLimitState {
            current_w: 240.0,
            default_w: 285.0,
            min_w: 100.0,
            max_w: 320.0,
            boot_w: Some(240.0),
            helper_ready: true,
        }));
        let desk: &'static gpu_tuning::GpuTuningState = Box::leak(Box::new(nvidia_desktop_tuning()));
        let hybrid: &'static gpu_tuning::GpuTuningState = Box::leak(Box::new(gpu_tuning::sample_hybrid()));
        let clk = gc.clocks.clone().unwrap();
        let mut custom = gpu_clocks::ClockDraft::from_info(&clk);
        custom.mode = gpu_clocks::ClockMode::Custom;
        custom.cap_on = true;
        let mut stock = custom;
        stock.mode = gpu_clocks::ClockMode::Stock;
        stock.cap_on = false;
        let ours = |id: &str| {
            id.starts_with("live:gpuclk_")
                || id.starts_with("live:pmz_")
                || id.starts_with("live:gpu_pl_")
                || id.starts_with("live:gput_")
                || id.starts_with("slider:live_gpu")
        };
        let (pw, ph) = (1090, 5200);
        let base = |light: bool, style: theme::UiStyle| RenderView {
            shell_light: light,
            apps_light: light,
            ui_style: style,
            gpu_clocks: Some(gc),
            gpu_power: Some(gp),
            ..test_view(ViewMode::Page("gpu-tuning"), items)
        };
        for light in [false, true] {
            for style in [theme::UiStyle::Classic, theme::UiStyle::Modern] {
                // NVIDIA desktop: the full cockpit, no switcher.
                for (draft, floor_on, cap_on) in [(None, false, true), (Some(custom), true, true), (Some(stock), false, false)] {
                    let view = RenderView { gpu_tuning: Some(desk), gpu_clk_draft: draft, ..base(light, style) };
                    let mut surf = ShmSurface::new_offscreen(pw as u32, ph as u32);
                    let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
                    let tag = format!("nvidia light={light} style={style:?} draft={draft:?}");
                    let ids = check_cockpit_hits(&lay, &ours, pw, ph, &tag);
                    for want in [
                        "live:gpu_pl_dec",
                        "live:gpu_pl_inc",
                        "live:gpu_pl_apply",
                        "live:gpu_pl_reset",
                        "slider:live_gpu_pl",
                        "live:gpuclk_mode:stock",
                        "live:gpuclk_mode:snappy",
                        "live:gpuclk_mode:max",
                        "live:gpuclk_mode:custom",
                        "live:gpuclk_cap:off",
                        "live:gpuclk_cap:on",
                        "live:pmz_mode:2",
                        "live:pmz_mode:0",
                        "live:pmz_mode:1",
                        "live:pmz_follow",
                        "live:gpuclk_persist",
                        "live:gpuclk_apply",
                        "live:gpuclk_reset",
                        "live:gpuclk_refresh",
                    ] {
                        assert!(ids.iter().any(|i| i == want), "{tag}: {want} missing in {ids:?}");
                    }
                    let has = |id: &str| ids.iter().any(|i| i == id);
                    assert!(!ids.iter().any(|i| i.starts_with("live:gput_sel:")), "{tag}: one GPU, no switcher");
                    assert_eq!(has("slider:live_gpuclk_floor"), floor_on, "{tag}: floor slider only for Custom");
                    assert_eq!(has("live:gpuclk_floor_inc"), floor_on, "{tag}");
                    assert_eq!(has("slider:live_gpuclk_cap"), cap_on, "{tag}: cap slider only with Cap Max Core");
                    assert_eq!(has("live:gpuclk_cap_dec"), cap_on, "{tag}");
                    let y = |id: &str| lay.hits.iter().find(|h| h.id == id).map(|h| h.y).unwrap();
                    assert!(y("live:gpu_pl_apply") < y("live:gpuclk_mode:snappy"), "{tag}: power limit above the VRAM floor");
                    assert!(y("live:gpuclk_cap:on") < y("live:pmz_mode:2") && y("live:pmz_follow") < y("live:gpuclk_persist"), "{tag}: PowerMizer before the boot step");
                }

                // Hybrid laptop: the switcher; the Intel display GPU is picked first.
                for (sel, tag) in [(None, "intel"), (Some(1), "sleeping-nvidia"), (Some(2), "amd")] {
                    let view = RenderView { gpu_tuning: Some(hybrid), gpu_sel: sel, ..base(light, style) };
                    let mut surf = ShmSurface::new_offscreen(pw as u32, ph as u32);
                    let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
                    let tag = format!("{tag} light={light} style={style:?}");
                    let ids = check_cockpit_hits(&lay, &ours, pw, ph, &tag);
                    for want in ["live:gput_sel:0", "live:gput_sel:1", "live:gput_sel:2", "live:gput_refresh"] {
                        assert!(ids.iter().any(|i| i == want), "{tag}: {want} missing in {ids:?}");
                    }
                    assert!(
                        !ids.iter().any(|i| i.starts_with("live:gpuclk_") || i.starts_with("live:pmz_") || i.starts_with("live:gpu_pl_")),
                        "{tag}: NVIDIA controls only on an awake NVIDIA card: {ids:?}"
                    );
                    let amd = ids.iter().filter(|i| i.starts_with("live:gput_amd:")).count();
                    assert_eq!(amd, if sel == Some(2) { 4 } else { 0 }, "{tag}: DPM presets only for the AMD card");
                }
            }
        }

        // Busy: Apply / Reset / Refresh disabled (no hit); a read-only card cannot Apply either.
        let busy = RenderView { gpu_tuning: Some(desk), gpu_clocks: Some(gc), gpu_clk_busy: true, ..test_view(ViewMode::Page("gpu-tuning"), items) };
        let mut surf = ShmSurface::new_offscreen(pw as u32, ph as u32);
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &busy, 1.0);
        assert!(!lay.hits.iter().any(|h| matches!(h.id.as_str(), "live:gpuclk_apply" | "live:gpuclk_reset" | "live:gpuclk_refresh")));
        assert!(lay.hits.iter().any(|h| h.id == "live:pmz_mode:1"), "PowerMizer stays usable");
        let ro: &'static gpu_clocks::GpuClocksState = Box::leak(Box::new(gpu_clocks::GpuClocksState { helper_clocks: false, ..gpu_clocks::sample_state() }));
        let view = RenderView { gpu_tuning: Some(desk), gpu_clocks: Some(ro), ..test_view(ViewMode::Page("gpu-tuning"), items) };
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
        assert!(!lay.hits.iter().any(|h| h.id == "live:gpuclk_apply"));
        assert!(lay.hits.iter().any(|h| h.id == "live:gpuclk_refresh"));
        // Not detected yet: a loading card, no controls.
        let view = test_view(ViewMode::Page("gpu-tuning"), items);
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
        assert!(!lay.hits.iter().any(|h| ours(&h.id)));
    }

    #[test]
    fn test_gpu_drivers_page_layout_and_hits() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let hw = HardwareInfo::default();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("gpu-drivers", &hw).into_boxed_slice());
        let sample: &'static gpu_drivers::GpuDriversState =
            Box::leak(Box::new(gpu_drivers::sample_state_rtx_with_tracks()));
        let mut legacy_val = gpu_drivers::sample_state_rtx_with_tracks();
        legacy_val.has_turing_plus_nvidia = false;
        legacy_val.has_legacy_nvidia = true;
        legacy_val.adapters[0].device_id = 0x1b06;
        legacy_val.adapters[0].model = "GeForce GTX 1080 Ti".into();
        legacy_val.adapters[0].nvidia_arch = Some(gpu_drivers::NvidiaArch::Pascal);
        let legacy: &'static gpu_drivers::GpuDriversState = Box::leak(Box::new(legacy_val));

        let mut assets = SettingsAssets::new();
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let (pw, ph) = ((1130.0 * scale).round() as i32, (2200.0 * scale).round() as i32);
            for (light, style) in [(false, theme::UiStyle::Modern), (true, theme::UiStyle::Classic)] {
                for loc in ["en", "uk"] {
                    let mut surf = ShmSurface::new_offscreen(pw as u32, ph as u32);
                    let mut view = test_view(ViewMode::Page("gpu-drivers"), items);
                    view.shell_light = light;
                    view.apps_light = light;
                    view.ui_style = style;
                    view.active_locale = loc;
                    view.gpu_drivers = Some(sample);
                    view.gpu_drv_needs_reboot = true;
                    let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
                    let ids = check_cockpit_hits(
                        &lay,
                        &|id| id.starts_with("live:gpudrv_") || id.starts_with("choice:live_gpudrv_"),
                        pw,
                        ph,
                        "gpu-drivers",
                    );
                    assert_eq!(
                        ids.iter().filter(|i| i.as_str() == "choice:live_gpudrv_open_branch").count(),
                        1,
                        "expected 1 collapsed Track B dropdown at {scale}x ({loc})"
                    );
                    assert_eq!(
                        ids.iter().filter(|i| i.as_str() == "choice:live_gpudrv_prop_branch").count(),
                        1,
                        "expected 1 collapsed Track C dropdown at {scale}x ({loc})"
                    );
                    for want in [
                        "live:gpudrv_reboot_now",
                        "live:gpudrv_reboot_later",
                        "live:gpudrv_undo",
                        "live:gpudrv_boot:rust",
                        "live:gpudrv_boot:595",
                        "choice:live_gpudrv_open_branch",
                        "choice:live_gpudrv_prop_branch",
                        "live:gpudrv_apt:nvidia-driver-580",
                        "live:gpudrv_mesa",
                        "live:gpudrv_refresh",
                    ] {
                        assert!(ids.iter().any(|i| i == want), "missing {want} at {scale}x ({loc})");
                    }
                    // Collapsed Track C must NOT repeat 550 as a second card when 580 is selected.
                    assert!(!ids.iter().any(|i| i == "live:gpudrv_apt:nvidia-driver-550"));
                    // Selecting 595-open and 550 updates the action buttons to those targets.
                    let mut view_sel = test_view(ViewMode::Page("gpu-drivers"), items);
                    view_sel.shell_light = light;
                    view_sel.apps_light = light;
                    view_sel.ui_style = style;
                    view_sel.active_locale = loc;
                    view_sel.gpu_drivers = Some(sample);
                    view_sel.gpu_drv_needs_reboot = true;
                    view_sel.gpu_drv_open_pkg = Some("nvidia-driver-595-open");
                    view_sel.gpu_drv_prop_pkg = Some("nvidia-driver-550");
                    let lay_sel = render::render_frame(&mut surf, &mut text, &mut assets, &view_sel, scale);
                    let sel_ids = check_cockpit_hits(
                        &lay_sel,
                        &|id| id.starts_with("live:gpudrv_") || id.starts_with("choice:live_gpudrv_"),
                        pw,
                        ph,
                        "gpu-drivers-selected",
                    );
                    assert!(sel_ids.iter().any(|i| i == "live:gpudrv_apt:nvidia-driver-595-open"));
                    assert!(sel_ids.iter().any(|i| i == "live:gpudrv_apt:nvidia-driver-550"));
                    assert!(!sel_ids.iter().any(|i| i == "live:gpudrv_apt:nvidia-driver-580"));

                    // Legacy GTX 1080 Ti shows override button for selected non-installed open-kernel branch & busy bar.
                    let mut view_leg = view;
                    view_leg.gpu_drivers = Some(legacy);
                    view_leg.gpu_drv_open_pkg = Some("nvidia-driver-595-open");
                    view_leg.gpu_drv_busy = true;
                    view_leg.gpu_drv_stage = Some(pkg_install::Stage::Downloading(48.0));
                    let lay_leg = render::render_frame(&mut surf, &mut text, &mut assets, &view_leg, scale);
                    let leg_ids = check_cockpit_hits(&lay_leg, &|id| id.starts_with("live:gpudrv_"), pw, ph, "gpu-drivers-legacy");
                    assert!(leg_ids.contains(&"live:gpudrv_reboot_now".to_string()));
                }
            }
        }
    }

    #[test]
    fn test_gpu_drivers_collapsed_branch_dropdown_selection_and_popup() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let hw = HardwareInfo::default();
        let items = catalog::build_page_items("gpu-drivers", &hw);
        let mut st = test_app_state(ViewMode::Page("gpu-drivers"), items);
        if let Ok(mut g) = st.async_data.lock() {
            g.gpu_drivers = Some(gpu_drivers::sample_state_rtx_with_tracks());
        }
        let mut assets = SettingsAssets::new();
        let (pw, ph) = (1130 * 2, 680 * 2);
        let mut surf = ShmSurface::new_offscreen(pw as u32, ph as u32);

        // Scroll so Track C is comfortably visible within 680 logical height.
        st.scroll_y = 950;
        let lay = paint_state(&mut surf, &mut text, &mut assets, &mut st, 2.0);
        let prop_hit = lay
            .hits
            .iter()
            .find(|h| h.id == "choice:live_gpudrv_prop_branch")
            .cloned()
            .expect("Track C branch dropdown hit");
        assert!(prop_hit.y >= 0 && prop_hit.y + prop_hit.h <= ph);
        assert!(handle_live_choice_open(&mut st, "live_gpudrv_prop_branch", &prop_hit));
        let dd = st.open_dropdown.as_ref().expect("open dropdown for Track C");
        assert_eq!(dd.current, "nvidia-driver-580");
        assert_eq!(dd.options.len(), 2);
        assert!(dd.options[0].1.contains("Available"));

        // Render with the open dropdown popup and verify clamping + hit rects.
        let lay_dd = paint_state(&mut surf, &mut text, &mut assets, &mut st, 2.0);
        let dd_geom = lay_dd.dropdown.as_ref().expect("dropdown geometry");
        assert!(dd_geom.x >= 0 && dd_geom.y >= 0);
        assert!(dd_geom.x + dd_geom.w <= pw && dd_geom.y + dd_geom.h <= ph);
        assert!(lay_dd.hits.iter().any(|h| h.id == "dd_pick:live_gpudrv_prop_branch:nvidia-driver-550"));

        // Escape closes dropdown without changing selection.
        assert!(dropdown_key(&mut st, &lay_dd, dropdown::DdKey::Escape));
        assert!(st.open_dropdown.is_none());
        assert_eq!(st.gpu_drv_prop_pkg, None);

        // Re-open, then click outside -> closes without changing selection.
        assert!(handle_live_choice_open(&mut st, "live_gpudrv_prop_branch", &prop_hit));
        assert!(st.open_dropdown.is_some());
        assert_eq!(handle_open_dropdown_press(&mut st, &lay_dd, None, 5, 5), Some(true));
        assert!(st.open_dropdown.is_none());

        // Pick 550 via dd_pick -> closes dropdown & updates action target to 550.
        assert!(apply_dd_pick(&mut st, "live_gpudrv_prop_branch", "nvidia-driver-550"));
        assert!(st.open_dropdown.is_none());
        assert_eq!(st.gpu_drv_prop_pkg.as_deref(), Some("nvidia-driver-550"));

        let lay_after = paint_state(&mut surf, &mut text, &mut assets, &mut st, 2.0);
        assert!(lay_after.hits.iter().any(|h| h.id == "live:gpudrv_apt:nvidia-driver-550"));
        assert!(!lay_after.hits.iter().any(|h| h.id == "live:gpudrv_apt:nvidia-driver-580"));

        // Open Track B dropdown and pick 595-open; verify legacy warning state clears too.
        st.gpu_drv_confirm_legacy = Some("nvidia-driver-620-open".into());
        let open_hit = lay_after
            .hits
            .iter()
            .find(|h| h.id == "choice:live_gpudrv_open_branch")
            .cloned()
            .unwrap_or(prop_hit);
        assert!(handle_live_choice_open(&mut st, "live_gpudrv_open_branch", &open_hit));
        let dd_open = st.open_dropdown.as_ref().expect("open dropdown for Track B");
        assert_eq!(dd_open.current, "nvidia-driver-620-open");
        assert!(dd_open.options[0].1.contains("Active"));
        assert!(apply_dd_pick(&mut st, "live_gpudrv_open_branch", "nvidia-driver-595-open"));
        assert_eq!(st.gpu_drv_open_pkg.as_deref(), Some("nvidia-driver-595-open"));
        assert_eq!(st.gpu_drv_confirm_legacy, None);
    }

    #[test]
    fn test_performance_cpu_clocks_layout_dark_and_light() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();
        let items: &'static [PageItem] = Box::leak(catalog::build_page_items("performance", &hw).into_boxed_slice());
        let unlocked: &'static cpu_clocks::CpuClocksState = Box::leak(Box::new(cpu_clocks::sample_unlocked()));
        let locked: &'static cpu_clocks::CpuClocksState = Box::leak(Box::new(cpu_clocks::sample_locked()));
        let info = &unlocked.info;
        let mut custom = cpu_clocks::CpuDraft::from_info(info);
        custom.set_floor(info, 3000);
        let custom: &'static cpu_clocks::CpuDraft = Box::leak(Box::new(custom));
        let ours = |id: &str| id.starts_with("live:cpuclk_") || id.starts_with("slider:live_cpuclk_");
        let (pw, ph) = (1090, 4200);
        for light in [false, true] {
            for style in [theme::UiStyle::Classic, theme::UiStyle::Modern] {
                for (draft, is_custom) in [(None, false), (Some(custom), true)] {
                    let view = RenderView {
                        shell_light: light,
                        apps_light: light,
                        ui_style: style,
                        cpu_clocks: Some(unlocked),
                        cpu_draft: draft,
                        ..test_view(ViewMode::Page("performance"), items)
                    };
                    let mut surf = ShmSurface::new_offscreen(pw as u32, ph as u32);
                    let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
                    let tag = format!("cpu light={light} style={style:?} custom={is_custom}");
                    let ids = check_cockpit_hits(&lay, &ours, pw, ph, &tag);
                    for want in [
                        "live:cpuclk_mode:power-saver",
                        "live:cpuclk_mode:balanced",
                        "live:cpuclk_mode:high",
                        "live:cpuclk_mode:max",
                        "live:cpuclk_mode:custom",
                        "slider:live_cpuclk_floor",
                        "live:cpuclk_floor_dec",
                        "live:cpuclk_floor_inc",
                        "slider:live_cpuclk_cap",
                        "live:cpuclk_cap_dec",
                        "live:cpuclk_cap_inc",
                        "live:cpuclk_turbo",
                        "live:cpuclk_persist",
                        "live:cpuclk_apply",
                        "live:cpuclk_reset",
                        "live:cpuclk_refresh",
                    ] {
                        assert!(ids.iter().any(|i| i == want), "{tag}: {want} missing in {ids:?}");
                    }
                    let picks = ids.iter().filter(|i| i.starts_with("live:cpuclk_gov:") || i.starts_with("live:cpuclk_epp:")).count();
                    assert_eq!(picks > 0, is_custom, "{tag}: governor / EPP pills only in Custom");
                    if is_custom {
                        assert_eq!(picks, 2 + 5, "{tag}");
                    }
                }
                // A firmware-locked CPU: the info card and Refresh, zero sliders.
                let view = RenderView {
                    shell_light: light,
                    apps_light: light,
                    ui_style: style,
                    cpu_clocks: Some(locked),
                    ..test_view(ViewMode::Page("performance"), items)
                };
                let mut surf = ShmSurface::new_offscreen(pw as u32, ph as u32);
                let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
                let ids = check_cockpit_hits(&lay, &ours, pw, ph, "locked");
                assert_eq!(ids, vec!["live:cpuclk_refresh".to_string()], "locked: only Refresh");
            }
        }
        // Busy: Apply / Reset / Refresh disabled; not loaded: no controls.
        let view = RenderView { cpu_clocks: Some(unlocked), cpu_busy: true, ..test_view(ViewMode::Page("performance"), items) };
        let mut surf = ShmSurface::new_offscreen(pw as u32, ph as u32);
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
        assert!(!lay.hits.iter().any(|h| matches!(h.id.as_str(), "live:cpuclk_apply" | "live:cpuclk_reset" | "live:cpuclk_refresh")));
        let view = test_view(ViewMode::Page("performance"), items);
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
        assert!(!lay.hits.iter().any(|h| ours(&h.id)));
    }

    #[test]
    fn gpu_tuning_and_cpu_buttons_run_on_release() {
        for id in [
            "live:gput_sel:1",
            "live:gput_amd:balanced",
            "live:gput_refresh",
            "live:cpuclk_mode:balanced",
            "live:cpuclk_floor_inc",
            "live:cpuclk_gov:performance",
            "live:cpuclk_epp:power",
            "live:cpuclk_turbo",
            "live:cpuclk_persist",
            "live:cpuclk_apply",
            "live:cpuclk_reset",
            "live:cpuclk_refresh",
        ] {
            assert!(arms_on_release(id), "{id}");
        }
        assert!(!arms_on_release("slider:live_cpuclk_floor"), "sliders drag on press");
    }

    #[test]
    fn keyboard_layout_buttons_run_on_release() {
        for id in ["live:kbl_up:1", "live:kbl_down:0", "live:kbl_rm:2", "choice:live_xkb_add"] {
            assert!(arms_on_release(id), "{id}");
        }
        assert!(!arms_on_release("choice:live_xkb_switch"));
    }

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct TempEnv {
        root: PathBuf,
        prev_cfg: Option<String>,
        prev_rt: Option<String>,
        prev_data: Option<String>,
        prev_dry: Option<String>,
        prev_ui_style: Option<String>,
        prev_theme_file: Option<String>,
        prev_a11y_file: Option<String>,
    }

    impl TempEnv {
        fn new(tag: &str) -> Self {
            let root = env::temp_dir().join(format!(
                "nfua-rust-lab-settings-audit-{tag}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            let cfg = root.join("cfg");
            let rt = root.join("run");
            let data = root.join("data");
            fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
            fs::create_dir_all(cfg.join("nfua/settings")).unwrap();
            fs::create_dir_all(&rt).unwrap();
            fs::create_dir_all(&data).unwrap();
            let prev_cfg = env::var("XDG_CONFIG_HOME").ok();
            let prev_rt = env::var("XDG_RUNTIME_DIR").ok();
            let prev_data = env::var("XDG_DATA_HOME").ok();
            let prev_dry = env::var("NFUA_SETTINGS_DRY_RUN").ok();
            let prev_ui_style = env::var("NFUA_SHELL_UI_STYLE").ok();
            let prev_theme_file = env::var("NFUA_SHELL_THEME_FILE").ok();
            let prev_a11y_file = env::var(nfua_common_rs::a11y::A11Y_FILE_ENV).ok();
            env::set_var("XDG_CONFIG_HOME", &cfg);
            env::set_var("XDG_RUNTIME_DIR", &rt);
            env::set_var("XDG_DATA_HOME", &data);
            env::set_var("NFUA_SETTINGS_DRY_RUN", "1");
            env::remove_var("NFUA_SHELL_UI_STYLE");
            env::remove_var("NFUA_SHELL_THEME_FILE");
            env::remove_var(nfua_common_rs::a11y::A11Y_FILE_ENV);
            Self {
                root,
                prev_cfg,
                prev_rt,
                prev_data,
                prev_dry,
                prev_ui_style,
                prev_theme_file,
                prev_a11y_file,
            }
        }
    }

    impl Drop for TempEnv {
        fn drop(&mut self) {
            let restore = |k: &str, v: &Option<String>| match v {
                Some(s) => env::set_var(k, s),
                None => env::remove_var(k),
            };
            restore("XDG_CONFIG_HOME", &self.prev_cfg);
            restore("XDG_RUNTIME_DIR", &self.prev_rt);
            restore("XDG_DATA_HOME", &self.prev_data);
            restore("NFUA_SETTINGS_DRY_RUN", &self.prev_dry);
            restore("NFUA_SHELL_UI_STYLE", &self.prev_ui_style);
            restore("NFUA_SHELL_THEME_FILE", &self.prev_theme_file);
            restore(nfua_common_rs::a11y::A11Y_FILE_ENV, &self.prev_a11y_file);
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn test_cli_mouse_properties_esports_tab_and_theme() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        let esports = ViewMode::MouseProperties(mouseprops::MouseTab::Esports);
        for args in [
            &["--mouse-properties", "--tab", "esports"][..],
            &["--mouse", "--tab", "esports-mouse"][..],
            &["--mouse-properties", "--tab=polling"][..],
            &["--mouse", "--tab", "flatness", "--shot", "/tmp/x.png", "--theme", "light"][..],
        ] {
            assert_eq!(resolve_initial_mode(&s(args)).unwrap(), esports, "{args:?}");
        }
        assert_eq!(
            resolve_initial_mode(&s(&["--mouse-properties"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Buttons)
        );
        assert_eq!(theme_override_arg(&s(&["--mouse"])).unwrap(), None);
        assert_eq!(theme_override_arg(&s(&["--theme", "dark"])).unwrap(), Some(false));
        assert_eq!(theme_override_arg(&s(&["--theme", "Light"])).unwrap(), Some(true));
        assert_eq!(theme_override_arg(&s(&["--theme=light"])).unwrap(), Some(true));
        assert!(theme_override_arg(&s(&["--theme"])).is_err());
        assert!(theme_override_arg(&s(&["--theme", "neon"])).is_err());
        // A theme value is never taken for a page name.
        assert_eq!(resolve_initial_mode(&s(&["--theme", "dark"])).unwrap(), ViewMode::Home);
    }

    #[test]
    fn test_cli_control_mouse_and_cpl_aliases() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert_eq!(resolve_initial_mode(&s(&["--control"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(resolve_initial_mode(&s(&["--control", "home"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(resolve_initial_mode(&s(&["--control", "all"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(resolve_initial_mode(&s(&["--control", "hardware"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(resolve_initial_mode(&s(&["--control", "appearance"])).unwrap(), ViewMode::Page("colours"));
        assert_eq!(resolve_initial_mode(&s(&["--page", "control"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(resolve_initial_mode(&s(&["--classic-system"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(resolve_initial_mode(&s(&["--system"])).unwrap(), ViewMode::ClassicSystem);
        assert_eq!(
            resolve_initial_mode(&s(&["--mouse"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Buttons)
        );
        assert_eq!(
            resolve_initial_mode(&s(&["--mouse", "--tab", "pointers"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Pointers)
        );
        assert_eq!(
            resolve_initial_mode(&s(&["--mouse", "--tab=wheel"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Wheel)
        );
        assert_eq!(
            resolve_initial_mode(&s(&["--mouse", "--tab", "options"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Options)
        );
        assert_eq!(
            resolve_initial_mode(&s(&["--mouse", "--tab", "hardware"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Hardware)
        );
        assert_eq!(
            resolve_initial_mode(&s(&["--page", "main.cpl"])).unwrap(),
            ViewMode::MouseProperties(mouseprops::MouseTab::Buttons)
        );
        assert!(resolve_initial_mode(&s(&["--mouse", "--tab"])).is_err());
        assert!(resolve_initial_mode(&s(&["--mouse", "--tab", "bogus"])).is_err());
        assert_eq!(resolve_initial_mode(&s(&["--page", "nusrmgr.cpl"])).unwrap(), ViewMode::Page("yourinfo"));
        assert_eq!(resolve_initial_mode(&s(&["--page", "netplwiz"])).unwrap(), ViewMode::Page("otherusers"));
        assert_eq!(resolve_initial_mode(&s(&["--page", "ncpa.cpl"])).unwrap(), ViewMode::Page("network"));
        assert_eq!(resolve_initial_mode(&s(&["--page", "sdclt"])).unwrap(), ViewMode::Page("backup"));
    }

    #[test]
    fn test_all_bindings_roundtrip_with_exact_json_types_and_preserve_siblings() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("bindings");
        let hw = HardwareInfo::default();
        let mut binding_count = 0usize;

        for p in catalog::PAGES {
            for item in catalog::build_page_items(p.id, &hw) {
                match &item.kind {
                    ItemKind::Toggle { binding } => {
                        binding_count += 1;
                        let target = !binding.default_val.as_bool().unwrap_or(false);
                        let pth = binding.path();
                        backends::write_dotted(&pth, "__sibling_sentinel__", json!("keep-me")).unwrap();
                        binding.write(json!(target)).unwrap();
                        let got = backends::read_dotted(&pth, binding.key).unwrap();
                        assert!(got.is_boolean(), "toggle {} must write JSON bool, got {got:?}", item.key);
                        assert_eq!(got, json!(target), "toggle {} round-trip mismatch", item.key);
                        assert_eq!(
                            backends::read_dotted(&pth, "__sibling_sentinel__"),
                            Some(json!("keep-me")),
                            "toggle {} clobbered sibling key",
                            item.key
                        );
                    }
                    ItemKind::Choice { options, binding } => {
                        binding_count += 1;
                        assert!(!options.is_empty(), "choice {} has no options", item.key);
                        let (pick_k, _) = &options[options.len() - 1];
                        let typed = binding.parse_choice_value(pick_k);
                        if binding.default_val.is_i64() {
                            assert!(typed.is_i64(), "int choice {} must write JSON int, got {typed:?}", item.key);
                        } else if binding.default_val.is_f64() {
                            assert!(typed.is_f64(), "float choice {} must write JSON float, got {typed:?}", item.key);
                        } else {
                            assert!(typed.is_string(), "string choice {} must write JSON string, got {typed:?}", item.key);
                        }
                        binding.write(typed.clone()).unwrap();
                        assert_eq!(binding.read(), typed, "choice {} round-trip mismatch", item.key);
                        assert_eq!(binding.read_choice_str(options), *pick_k, "choice {} read_choice_str mismatch", item.key);
                    }
                    ItemKind::Slider { min, max, binding, .. }
                    | ItemKind::Number { min, max, binding, .. } => {
                        binding_count += 1;
                        let mid = (*min + *max) / 2;
                        binding.write(json!(mid)).unwrap();
                        let got = backends::read_dotted(&binding.path(), binding.key).unwrap();
                        assert!(got.is_i64(), "numeric {} must write JSON int, got {got:?}", item.key);
                        assert_eq!(binding.read_i64(), mid, "numeric {} round-trip mismatch", item.key);
                    }
                    ItemKind::Text { binding, .. } => {
                        binding_count += 1;
                        binding.write(json!("22:15")).unwrap();
                        assert_eq!(binding.read_str(), "22:15", "text {} round-trip mismatch", item.key);
                    }
                    _ => {}
                }
            }
        }
        assert!(binding_count >= 90, "expected >= 90 audited bindings, got {binding_count}");

        // Verify nested sibling preservation (e.g. wallpaper.live must not wipe wallpaper.mode)
        let desk = sysdata::desktop_cfg_path();
        backends::write_dotted(&desk, "wallpaper.mode", json!("picture")).unwrap();
        backends::write_dotted(&desk, "wallpaper.style", json!("fit")).unwrap();
        backends::write_dotted(&desk, "wallpaper.live", json!("aurora-silk")).unwrap();
        assert_eq!(backends::read_dotted(&desk, "wallpaper.mode"), Some(json!("picture")));
        assert_eq!(backends::read_dotted(&desk, "wallpaper.style"), Some(json!("fit")));
        assert_eq!(backends::read_dotted(&desk, "wallpaper.live"), Some(json!("aurora-silk")));
        assert!(render::LIVE_WALLPAPER_CHOICES.contains(&("polyhedra", "Polyhedra")));
        backends::write_dotted(&desk, "wallpaper.live", json!("polyhedra")).unwrap();
        assert_eq!(backends::read_dotted(&desk, "wallpaper.live"), Some(json!("polyhedra")));
        assert_eq!(backends::read_dotted(&desk, "wallpaper.mode"), Some(json!("picture")));
    }

    #[test]
    fn test_audited_contracts_and_spawn_flags() {
        let hw = HardwareInfo::default();
        let known_bins: HashSet<&str> = [
            "nfua-accounts", "nfua-actioncenter", "nfua-alttab", "nfua-backup", "nfua-bench",
            "nfua-cleanup", "nfua-clipboard", "nfua-copydialog", "nfua-desktop", "nfua-devices",
            "nfua-devmgr", "nfua-eventviewer", "nfua-explorer", "nfua-firewall", "nfua-fontmgr",
            "nfua-gamemode", "nfua-games", "nfua-import", "nfua-install", "nfua-latency-probe",
            "nfua-lockscreen",
            "nfua-network", "nfua-notepad", "nfua-overlay", "nfua-paint", "nfua-phonelink",
            "nfua-photoviewer", "nfua-power", "nfua-presets", "nfua-programs", "nfua-project",
            "nfua-resmon", "nfua-restore", "nfua-security", "nfua-settings", "nfua-sharing",
            "nfua-snip", "nfua-sound", "nfua-startup", "nfua-studio", "nfua-syscheck",
            "nfua-sysprop", "nfua-taskbar", "nfua-taskmgr", "nfua-tray", "nfua-welcome",
            "nvidia-settings",
        ]
        .into_iter()
        .collect();

        let mut found_checks = 0usize;
        for p in catalog::PAGES {
            for item in catalog::build_page_items(p.id, &hw) {
                match (&item.key, &item.kind) {
                    (&"desktop.icon_size", ItemKind::Choice { binding, .. }) => {
                        assert!(binding.default_val.is_i64());
                        found_checks += 1;
                    }
                    (&"tm.themeMode", ItemKind::Choice { options, .. }) => {
                        assert!(options.iter().any(|(k, _)| k == "white"));
                        assert!(!options.iter().any(|(k, _)| k == "light"));
                        found_checks += 1;
                    }
                    (&"np.theme", ItemKind::Choice { binding, .. }) => {
                        assert_eq!(binding.file, "settings.json");
                        found_checks += 1;
                    }
                    (&"ao.np_wrap", ItemKind::Toggle { binding }) => {
                        assert_eq!((binding.file, binding.key), ("settings.json", "wrap"));
                        found_checks += 1;
                    }
                    (&"ao.np_bar", ItemKind::Toggle { binding }) => {
                        assert_eq!((binding.file, binding.key), ("settings.json", "statusbar"));
                        found_checks += 1;
                    }
                    (&"ao.snip_bar", _) => {
                        panic!("bogus ao.snip_bar (post_capture_bar) must stay removed");
                    }
                    (&"sound.mixer", ItemKind::Link { action: ItemAction::Spawn(prog, args) }) => {
                        assert_eq!(*prog, "nfua-taskbar");
                        assert_eq!(*args, &["--mixer"]);
                        found_checks += 1;
                    }
                    (&"autoplay.tray_icon", ItemKind::Toggle { binding }) => {
                        assert_eq!((binding.app, binding.key), ("taskbar", "drives.enabled"));
                        found_checks += 1;
                    }
                    (&"exp.ext", ItemKind::Toggle { binding }) => {
                        assert_eq!(binding.key, "show_ext");
                        found_checks += 1;
                    }
                    (&"display.scale", ItemKind::Choice { binding, .. }) => {
                        assert!(binding.default_val.is_f64());
                        found_checks += 1;
                    }
                    (&"display.nightlight" | &"nightlight.on", ItemKind::Toggle { binding }) => {
                        assert_eq!((binding.app, binding.file, binding.key), ("osd", "nightlight-state.json", "on"));
                        assert!(matches!(binding.hook, SettingHook::OnOff { cmd: "nfua-osd", .. }));
                        found_checks += 1;
                    }
                    (&"power.display_off" | &"power.sleep_after", ItemKind::Choice { binding, .. }) => {
                        assert!(binding.default_val.is_i64());
                        found_checks += 1;
                    }
                    (&"clock.week_start", ItemKind::Choice { binding, .. }) => {
                        assert!(binding.default_val.is_i64());
                        found_checks += 1;
                    }
                    (&"gaming.gamemode", ItemKind::Toggle { binding }) => {
                        assert_eq!(binding.root, StorageRoot::Runtime);
                        assert_eq!((binding.app, binding.file, binding.key), ("gamemode", "state.json", "on"));
                        assert!(matches!(binding.hook, SettingHook::OnOff { cmd: "nfua-gamemode", .. }));
                        found_checks += 1;
                    }
                    (&"gaming.cpu_mode", ItemKind::Choice { binding, .. }) => {
                        assert_eq!((binding.app, binding.file), ("gamemode", "settings.json"));
                        found_checks += 1;
                    }
                    (&"gaming.ov.quality", ItemKind::Choice { options, .. }) => {
                        assert!(!options.iter().any(|(k, _)| k == "lossless"));
                        assert!(options.iter().any(|(k, _)| k == "low"));
                        found_checks += 1;
                    }
                    (&"gaming.pre.osd" | &"gaming.auto_fps_sync" | &"display.auto_fps_sync", ItemKind::Toggle { binding }) => {
                        assert_eq!((binding.app, binding.file), ("presets", "settings.json"));
                        found_checks += 1;
                    }
                    (&"voice.model" | &"dictate.model", ItemKind::Choice { binding, .. }) => {
                        assert_eq!(binding.file, "settings.json");
                        found_checks += 1;
                    }
                    (&"frames.corners", ItemKind::Choice { binding, .. }) => {
                        assert_eq!((binding.app, binding.file), ("frames", "config.json"));
                        assert!(binding.default_val.is_i64());
                        assert!(matches!(binding.hook, SettingHook::Reload { cmd: "nfua-wm", args: &["--reload"] }));
                        found_checks += 1;
                    }
                    (_, ItemKind::Button { action: ItemAction::Spawn(prog, args), .. })
                    | (_, ItemKind::Link { action: ItemAction::Spawn(prog, args) }) => {
                        assert!(known_bins.contains(prog), "unknown spawned binary {prog} on page {}", p.id);
                        if *prog == "nfua-accounts" {
                            assert_ne!(*args, &["--password"], "nfua-accounts requires --dialog password");
                        }
                    }
                    _ => {}
                }
            }
        }
        assert!(found_checks >= 22, "expected >= 22 explicit contract checks, got {found_checks}");
    }

    #[test]
    fn test_page_watcher_detects_external_config_theme_and_font_changes() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("watcher");
        let hw = HardwareInfo::default();

        // Seed taskbar config + shell theme + fonts
        let tb_path = sysdata::taskbar_cfg_path();
        backends::write_dotted(&tb_path, "style", json!("classic")).unwrap();
        backends::write_shell_theme("dark", "dark", "#0078d7").unwrap();
        backends::write_font_smoothing(false).unwrap();

        let items = catalog::build_page_items("taskbar", &hw);
        let mut watcher = PageWatcher::new(ViewMode::Page("taskbar"), &items);
        assert!(watcher.paths().contains(&tb_path));
        assert!(watcher.paths().contains(&theme::theme_file()));
        assert!(watcher.paths().contains(&theme::fonts_file()));
        assert!(watcher.paths().contains(&backends::own_cfg_path()));
        assert!(!watcher.poll_changed(), "no change yet");

        // External app edits taskbar/config.json atomically -> PageWatcher fires immediately
        backends::write_dotted(&tb_path, "style", json!("modern")).unwrap();
        assert!(watcher.poll_changed(), "external taskbar/config.json edit must trigger live refresh");
        assert_eq!(backends::read_dotted(&tb_path, "style"), Some(json!("modern")));
        assert!(!watcher.poll_changed(), "second poll without changes must be quiet");

        // External app edits theme.json -> PageWatcher fires immediately
        backends::write_shell_theme("light", "light", "#107c10").unwrap();
        assert!(watcher.poll_changed(), "external theme.json edit must trigger live refresh");

        // Navigate to display page -> PageWatcher re-arms for osd/nightlight-state.json & shell/scale.json
        let disp_items = catalog::build_page_items("display", &hw);
        watcher.sync_mode(ViewMode::Page("display"), &disp_items);
        let nl_path = backends::app_cfg_path("osd", "nightlight-state.json");
        assert!(watcher.paths().contains(&nl_path));
        backends::write_dotted(&nl_path, "on", json!(true)).unwrap();
        assert!(watcher.poll_changed(), "external nightlight-state.json edit must trigger live refresh");
    }

    #[test]
    fn test_ui_style_roundtrip_preserves_theme_keys_and_triggers_watcher() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("uistyle");
        let hw = HardwareInfo::default();

        let tf = theme::theme_file();
        fs::write(
            &tf,
            r##"{"shell":"light","apps":"dark","accent":"#107c10","custom_keep":42}"##,
        )
        .unwrap();

        // Missing ui_style defaults to Classic
        assert_eq!(backends::read_ui_style(), UiStyle::Classic);
        assert_eq!(theme::ui_style(), UiStyle::Classic);

        let items = catalog::build_page_items("colours", &hw);
        let mut watcher = PageWatcher::new(ViewMode::Page("colours"), &items);
        assert!(!watcher.poll_changed());

        // Switch to Modern -> atomically updates ui_style while preserving all sibling keys
        backends::write_ui_style(UiStyle::Modern).unwrap();
        assert_eq!(backends::read_ui_style(), UiStyle::Modern);
        assert_eq!(theme::ui_style(), UiStyle::Modern);
        assert!(watcher.poll_changed(), "ui_style change must trigger live theme watcher");

        let raw = config::read(&tf);
        assert_eq!(raw.get("ui_style"), Some(&json!("modern")));
        assert_eq!(raw.get("shell"), Some(&json!("light")));
        assert_eq!(raw.get("apps"), Some(&json!("dark")));
        assert_eq!(raw.get("accent"), Some(&json!("#107c10")));
        assert_eq!(raw.get("custom_keep"), Some(&json!(42)));

        // Switching dark/light/accent must preserve ui_style
        backends::write_shell_theme("dark", "light", "#e81123").unwrap();
        assert_eq!(backends::read_ui_style(), UiStyle::Modern);

        // Switch back to Classic -> preserves updated theme keys & extra keys
        backends::write_ui_style(UiStyle::Classic).unwrap();
        assert_eq!(backends::read_ui_style(), UiStyle::Classic);
        let raw2 = config::read(&tf);
        assert_eq!(raw2.get("ui_style"), Some(&json!("classic")));
        assert_eq!(raw2.get("shell"), Some(&json!("dark")));
        assert_eq!(raw2.get("apps"), Some(&json!("light")));
        assert_eq!(raw2.get("accent"), Some(&json!("#e81123")));
        assert_eq!(raw2.get("custom_keep"), Some(&json!(42)));
    }

    #[test]
    fn test_glass_settings_toggle_persistence_and_catalog_search() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("glasscfg");
        let hw = HardwareInfo::default();

        let tf = theme::theme_file();
        fs::write(
            &tf,
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7","ui_style":"classic","keep_me":7}"##,
        )
        .unwrap();

        // Upgrade over old theme.json defaults glass_enabled = false
        let def = backends::read_glass_config();
        assert!(!def.glass_enabled);
        assert_eq!(def.glass_strength, GlassStrength::Balanced);
        assert_eq!(def.glass_live_wallpaper, GlassLiveMode::Live144Hz);

        // Toggle ON + Frosted + StaticSnapshot persists atomically & preserves sibling keys
        let on_cfg = GlassConfig {
            glass_enabled: true,
            glass_strength: GlassStrength::Frosted,
            glass_live_wallpaper: GlassLiveMode::StaticSnapshot,
        };
        let items = catalog::build_page_items("colours", &hw);
        let mut watcher = PageWatcher::new(ViewMode::Page("colours"), &items);
        assert!(!watcher.poll_changed());
        backends::write_glass_config(on_cfg).unwrap();
        assert_eq!(backends::read_glass_config(), on_cfg);
        assert_eq!(nfua_common_rs::glass::current_config(), on_cfg);
        assert!(watcher.poll_changed(), "glass change must trigger live theme watcher");
        let raw = config::read(&tf);
        assert_eq!(raw.get("glass_enabled"), Some(&json!(true)));
        assert_eq!(raw.get("glass_strength"), Some(&json!("frosted")));
        assert_eq!(raw.get("glass_live_wallpaper"), Some(&json!("static_snapshot")));
        assert_eq!(raw.get("keep_me"), Some(&json!(7)));

        // Search catalog finds Glass Transparency on colours page
        let hits = catalog::search_catalog("glass transparency", &hw, 20);
        assert!(
            hits.iter().any(|h| h.page_id == "colours"),
            "search for 'glass transparency' must find Colours page"
        );

        // Render Colours page in EN and UK at 200% scale with glass ON and verify clickable hits exist
        if let Some(mut text) = TextEngine::new(None) {
            let mut assets = crate::assets::SettingsAssets::new();
            let mut surf = ShmSurface::new_offscreen(2260, 1600);
            for loc in ["en", "uk"] {
                let view = RenderView {
                    glass_cfg: on_cfg,
                    active_locale: loc,
                    ..test_view(ViewMode::Page("colours"), Box::leak(Box::new(items.clone())))
                };
                let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 2.0);
                assert!(
                    lay.hits.iter().any(|h| h.id == "glass_enabled:toggle"),
                    "missing glass_enabled:toggle hit rect in locale {loc}"
                );
                assert!(
                    lay.hits.iter().any(|h| h.id == "glass_strength:balanced"),
                    "missing glass_strength:balanced hit rect in locale {loc}"
                );
                assert!(
                    lay.hits.iter().any(|h| h.id == "glass_live:live144hz"),
                    "missing glass_live:live144hz hit rect in locale {loc}"
                );
            }
        }
    }

    #[test]
    fn test_modern_palette_roundtrip_preserves_theme_keys_and_triggers_watcher() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("modernpalette");
        let hw = HardwareInfo::default();

        let tf = theme::theme_file();
        fs::write(
            &tf,
            r##"{"shell":"dark","apps":"dark","accent":"#3898ff","ui_style":"modern","active_preset":"sakura-pastel","modern_colors":{"card":"#1a1b26"},"custom_keep":99}"##,
        )
        .unwrap();

        // Missing modern_palette defaults to TitaniumNeon
        assert_eq!(backends::read_modern_palette(), ModernPaletteId::TitaniumNeon);
        assert_eq!(
            nfua_common_rs::modern_ui::current_palette_id(),
            ModernPaletteId::TitaniumNeon
        );

        let items = catalog::build_page_items("colours", &hw);
        let mut watcher = PageWatcher::new(ViewMode::Page("colours"), &items);
        assert!(!watcher.poll_changed());

        // Switch palette -> atomically updates modern_palette, clears shadowing modern_colors &
        // active_preset, while preserving shell/apps/accent/ui_style/custom_keep
        backends::write_modern_palette(ModernPaletteId::OledObsidian).unwrap();
        assert_eq!(backends::read_modern_palette(), ModernPaletteId::OledObsidian);
        assert_eq!(
            nfua_common_rs::modern_ui::current_palette_id(),
            ModernPaletteId::OledObsidian
        );
        assert!(watcher.poll_changed(), "modern_palette change must trigger live theme watcher");

        let raw = config::read(&tf);
        assert_eq!(raw.get("modern_palette"), Some(&json!("oled_obsidian")));
        assert_eq!(raw.get("shell"), Some(&json!("dark")));
        assert_eq!(raw.get("apps"), Some(&json!("dark")));
        assert_eq!(raw.get("accent"), Some(&json!("#3898ff")));
        assert_eq!(raw.get("ui_style"), Some(&json!("modern")));
        assert!(raw.get("modern_colors").is_none(), "modern_colors must be cleared on palette switch");
        assert!(raw.get("active_preset").is_none(), "active_preset must be cleared on palette switch");
        assert_eq!(raw.get("custom_keep"), Some(&json!(99)));

        // Switching theme & ui_style must preserve modern_palette
        backends::write_shell_theme("light", "dark", "#107c10").unwrap();
        backends::write_ui_style(UiStyle::Classic).unwrap();
        assert_eq!(backends::read_modern_palette(), ModernPaletteId::OledObsidian);

        // Round-trip every built-in ModernPaletteId
        for pid in ModernPaletteId::ALL {
            backends::write_modern_palette(pid).unwrap();
            assert_eq!(backends::read_modern_palette(), pid);
            let snap = config::read(&tf);
            assert_eq!(snap.get("modern_palette"), Some(&json!(pid.as_str())));
            assert!(snap.get("modern_colors").is_none());
            assert!(snap.get("active_preset").is_none());
            assert_eq!(snap.get("custom_keep"), Some(&json!(99)));
        }
    }

    #[test]
    fn test_p4_theme_shadowing_livewp_region_snap_and_defaults() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("p4-wiring");
        let hw = HardwareInfo::default();

        // 1. write_shell_theme clears taskbar_bg + taskbar colors.background/colors.text
        let tf = theme::theme_file();
        let tb = sysdata::taskbar_cfg_path();
        fs::write(&tf, r##"{"shell":"dark","apps":"dark","accent":"#0078d7","taskbar_bg":"#112233"}"##).unwrap();
        backends::write_dotted(&tb, "colors.background", json!("#112233")).unwrap();
        backends::write_dotted(&tb, "colors.text", json!("#ffffff")).unwrap();
        backends::write_shell_theme("light", "light", "#e81123").unwrap();
        assert!(config::read(&tf).get("taskbar_bg").is_none());
        assert!(backends::read_dotted(&tb, "colors.background").is_none());
        assert!(backends::read_dotted(&tb, "colors.text").is_none());

        // 2. apply_taskbar_colour clears colors.background, colors.text, and shell taskbar_bg
        fs::write(&tf, r##"{"shell":"dark","apps":"dark","taskbar_bg":"#223344"}"##).unwrap();
        backends::write_dotted(&tb, "colors.background", json!("#223344")).unwrap();
        backends::write_dotted(&tb, "colors.text", json!("#eeeeee")).unwrap();
        apply_taskbar_colour("#10893e");
        assert_eq!(backends::read_dotted(&tb, "accent"), Some(json!(true)));
        assert_eq!(backends::read_dotted(&tb, "colors.accent"), Some(json!("#10893e")));
        assert!(backends::read_dotted(&tb, "colors.background").is_none());
        assert!(backends::read_dotted(&tb, "colors.text").is_none());
        assert!(config::read(&tf).get("taskbar_bg").is_none());

        // 3. apply_frames_colour sets both title_active and title_follow_accent=false
        let fr = backends::frames_cfg_path();
        backends::write_dotted(&fr, "title_follow_accent", json!(true)).unwrap();
        apply_frames_colour("#e81123");
        assert_eq!(backends::read_dotted(&fr, "title_active"), Some(json!("#e81123")));
        assert_eq!(backends::read_dotted(&fr, "title_follow_accent"), Some(json!(false)));

        // 4. Live wallpapers synced with all 12 scenes (no starfield, no video:loop.mp4)
        //    and turning off live wallpaper also clears wallpaper_hue_shift="off"
        assert_eq!(render::LIVE_WALLPAPER_CHOICES.len(), 13);
        assert!(!render::LIVE_WALLPAPER_CHOICES.iter().any(|(id, _)| *id == "starfield" || id.starts_with("video:")));
        for scene in [
            "off", "hue-shift", "aurora-silk", "polyhedra", "midnight-rain", "sakura-night",
            "twilight-comets", "cozy-embers", "synthwave-grid", "bioluminescent",
            "digital-rain", "constellation", "solar-system",
        ] {
            assert!(
                render::LIVE_WALLPAPER_CHOICES.iter().any(|(id, _)| *id == scene),
                "missing live wallpaper choice {scene}"
            );
        }
        let desk = sysdata::desktop_cfg_path();
        backends::write_dotted(&desk, "wallpaper_hue_shift", json!("medium")).unwrap();
        apply_live_wallpaper("cozy-embers");
        assert_eq!(backends::read_dotted(&desk, "wallpaper.live"), Some(json!("cozy-embers")));
        apply_live_wallpaper("off");
        assert_eq!(backends::read_dotted(&desk, "wallpaper.live"), Some(json!("off")));
        assert_eq!(backends::read_dotted(&desk, "wallpaper_hue_shift"), Some(json!("off")));

        // 5. Region format syncs clock.time & clock.week_start to taskbar/config.json
        sys_backends::set_region_format("clock", "12").unwrap();
        assert_eq!(backends::read_dotted(&tb, "clock.time"), Some(json!("%I:%M %p")));
        sys_backends::set_region_format("clock", "24").unwrap();
        assert_eq!(backends::read_dotted(&tb, "clock.time"), Some(json!("%H:%M")));
        sys_backends::set_region_format("week_start", "sunday").unwrap();
        assert_eq!(backends::read_dotted(&tb, "clock.week_start"), Some(json!(6)));
        sys_backends::set_region_format("week_start", "monday").unwrap();
        assert_eq!(backends::read_dotted(&tb, "clock.week_start"), Some(json!(0)));

        // 6. Snap Assist syncs to both alttab/config.json and wm/config.json
        let snap_item = catalog::build_page_items("multitasking", &hw)
            .into_iter()
            .find(|it| it.key == "alttab.snap_assist")
            .expect("alttab.snap_assist item");
        let ItemKind::Toggle { binding: snap_binding } = snap_item.kind else {
            panic!("expected toggle");
        };
        let at_path = backends::app_cfg_path("alttab", "config.json");
        let wm_path = backends::app_cfg_path("wm", "config.json");
        snap_binding.write(json!(false)).unwrap();
        assert_eq!(backends::read_dotted(&at_path, "snap_assist"), Some(json!(false)));
        assert_eq!(backends::read_dotted(&wm_path, "snap_assist"), Some(json!(false)));
        snap_binding.write(json!(true)).unwrap();
        assert_eq!(backends::read_dotted(&at_path, "snap_assist"), Some(json!(true)));
        assert_eq!(backends::read_dotted(&wm_path, "snap_assist"), Some(json!(true)));

        // 7. Verify all aligned defaults + overlay fps choices
        let check_default = |page: &str, key: &str, want: Value| {
            let items = catalog::build_page_items(page, &hw);
            let item = items.iter().find(|it| it.key == key).unwrap_or_else(|| panic!("missing {page}/{key}"));
            let got = match &item.kind {
                ItemKind::Toggle { binding }
                | ItemKind::Choice { binding, .. }
                | ItemKind::Slider { binding, .. }
                | ItemKind::Number { binding, .. }
                | ItemKind::Text { binding, .. } => binding.default_val.clone(),
                _ => panic!("no binding on {page}/{key}"),
            };
            assert_eq!(got, want, "default mismatch for {page}/{key}");
        };
        check_default("start", "start.home_max", json!(11));
        check_default("start", "start.hover_ms", json!(50));
        check_default("alttab", "alttab.delay", json!(120));
        check_default("alttab", "alttab.thumb_h", json!(180));
        check_default("clipboard", "clip.position", json!("tray"));
        check_default("clipboard", "clip.history_size", json!(25));
        check_default("clipboard", "clip.pinned_limit", json!(100));
        check_default("nightlight", "nightlight.strength", json!(50));
        check_default("nightlight", "nightlight.fade", json!(2000));
        check_default("gaming-overlay", "gaming.ov.bitrate", json!(50));
        check_default("gaming-overlay", "gaming.ov.mic", json!(true));
        check_default("gaming-overlay", "gaming.ov.fps", json!("60"));

        let ov_items = catalog::build_page_items("gaming-overlay", &hw);
        let fps_item = ov_items.iter().find(|it| it.key == "gaming.ov.fps").unwrap();
        if let ItemKind::Choice { options, .. } = &fps_item.kind {
            let keys: Vec<&str> = options.iter().map(|(k, _)| k.as_str()).collect();
            assert_eq!(keys, vec!["30", "60", "120", "160"]);
        } else {
            panic!("expected choice for gaming.ov.fps");
        }
    }

    #[test]
    fn test_dynamic_recommended_scale_and_sidebar_scroll() {
        // 4K / HiDPI (>= 2000px height) recommends 200%
        let opts_4k = catalog::scale_options_for_height(2160);
        assert!(opts_4k.iter().any(|(k, v)| k == "2.0" && v == "200% (Recommended)"));
        assert!(opts_4k.iter().any(|(k, v)| k == "1.0" && v == "100%"));

        // 1366x768 / 1080p (< 2000px height) recommends 100%
        let opts_laptop = catalog::scale_options_for_height(768);
        assert!(opts_laptop.iter().any(|(k, v)| k == "1.0" && v == "100% (Recommended)"));
        assert!(opts_laptop.iter().any(|(k, v)| k == "2.0" && v == "200%"));

        // Scrollable sidebar brings bottom page ("Performance") into view at 1366x768 (728px usable)
        let sys_pages = catalog::pages_in_category("system");
        let perf_idx = sys_pages
            .iter()
            .position(|p| p.id == "performance")
            .expect("performance page in system category");
        let row_h = 40;
        let viewport_h = 440; // ~728 - ~288 sidebar header height
        let total_h = (sys_pages.len() as i32) * row_h;
        let max_scroll = (total_h - viewport_h).max(0);
        let applied = render::scroll_offset_to_show_row(0, perf_idx, row_h, viewport_h, max_scroll);
        let perf_top = (perf_idx as i32) * row_h - applied;
        let perf_bot = perf_top + row_h;
        assert!(perf_top >= 0 && perf_bot <= viewport_h, "Performance row must fit inside sidebar viewport");
    }

    #[test]
    fn test_sidebar_scrollbar_drag_and_track_click() {
        use nfua_common_rs::scrollbar::VScrollbar;

        // Simulate 1366x768 System category sidebar (13 pages * 40px = 520px in 360px viewport)
        let nav_w = 320;
        let list_top = 180;
        let list_h = 360;
        let total_list_h = 13 * 40;
        let sb = VScrollbar::compute(
            nav_w - 8,
            list_top,
            8,
            list_h,
            list_h,
            total_list_h,
            0,
            24,
            14,
        )
        .expect("overflowing sidebar must produce VScrollbar");
        assert_eq!(sb.max_scroll, 160);
        assert!(sb.hit_w >= 14, "generous hit strip must be >= 14px");
        assert_eq!(sb.hit_x + sb.hit_w, nav_w, "hit strip extends flush to nav right edge");

        // Click on thumb (inside hit strip, to the left of the 5px visual track) starts drag without jump
        let (grab, jumped) = sb.on_press(sb.hit_x + 1, sb.thumb_y + 10).unwrap();
        assert_eq!(grab, 10);
        assert_eq!(jumped, None);
        // Drag thumb to bottom reaches max_scroll
        assert_eq!(sb.drag_scroll(list_top + list_h, grab), 160);
        // Drag above top clamps to 0
        assert_eq!(sb.drag_scroll(list_top - 40, grab), 0);

        // Click on track below thumb jumps immediately and returns a valid drag grab offset
        let (grab2, jumped2) = sb.on_press(nav_w - 2, list_top + list_h - 10).unwrap();
        assert_eq!(grab2, sb.thumb_h / 2);
        assert!(jumped2.unwrap() > 100);
    }

    #[test]
    fn test_default_apps_lock_and_scale_are_found() {
        let hw = HardwareInfo::default();
        let has = |page: &str, key: &str| catalog::build_page_items(page, &hw).iter().any(|i| i.key == key);
        assert!(has("defaultapps", "def.lock") && has("display", "display.scale"));
        assert!(catalog::search_catalog("lock default apps", &hw, 5).iter().any(|h| h.page_id.starts_with("defaultapps")));
    }

    #[test]
    fn test_about_advanced_system_settings_link_and_search() {
        let hw = HardwareInfo::default();
        let items = catalog::build_page_items("about", &hw);
        let item = items
            .iter()
            .find(|it| it.key == "about.sysprop_adv")
            .expect("about.sysprop_adv link must exist on About page");
        match &item.kind {
            catalog::ItemKind::Link {
                action: catalog::ItemAction::Spawn(bin, args),
            } => {
                assert_eq!(*bin, "nfua-sysprop");
                assert_eq!(*args, &["--tab", "advanced"]);
            }
            other => panic!("expected Spawn link for about.sysprop_adv, got {:?}", other),
        }

        let hits = catalog::search_catalog("advanced system settings", &hw, 10);
        assert!(
            hits.iter()
                .any(|h| h.page_id == "about" && h.item_key == Some("about.sysprop_adv")),
            "searching 'advanced system settings' must find about.sysprop_adv, got: {:?}",
            hits.iter().map(|h| (&h.display, h.page_id, h.item_key)).collect::<Vec<_>>()
        );
    }


    fn test_bench() -> sysdata::BenchElo {
        sysdata::BenchElo {
            rated: false,
            elo: 0,
            points: 0,
            is_v3: false,
            tier: sysdata::tier_for_elo(0),
            world_percentile: 99.0,
            top_pct_label: String::new(),
            date: String::new(),
        }
    }

    /// A dark, idle `RenderView` for `mode` with `'static` fixtures (leaked; tests only).
    fn test_view(mode: ViewMode, page_items: &'static [PageItem]) -> RenderView<'static> {
        RenderView {
            mode,
            shell_light: false,
            apps_light: false,
            custom_colour_mode: false,
            ui_style: theme::UiStyle::Classic,
            corner_radius_lpx: 10,
            focused_slider: None,
            glass_cfg: GlassConfig::default(),
            modern_palette: ModernPaletteId::from_str_opt("obsidian").unwrap(),
            accent_hex: "#0078d7",
            palette_target: "accent",
            icon_style: "line",
            home_layout: "stacked",
            show_details: false,
            search_text: "",
            search_focused: false,
            search_hits: &[],
            search_sel: 0,
            hover_id: None,
            armed_id: None,
            scroll_y: 0,
            sidebar_scroll_y: 0,
            ensure_sidebar_active_visible: false,
            dragging_scrollbar: false,
            dragging_sidebar_scrollbar: false,
            open_expanders: Box::leak(Box::new(HashSet::new())),
            show_update_history: false,
            show_font_details: false,
            status_banner: "",
            status_banner_kind: None,
            open_dropdown: None,
            dropdown_scroll: 0,
            dropdown_query: "",
            dropdown_sel: None,
            focused_text_key: None,
            focused_text_buf: "",
            focused_text_all: false,
            focused_text_cursor: 0,
            focused_text_sel_anchor: None,
            search_all: false,
            search_cursor: 0,
            search_sel_anchor: None,
            hw: Box::leak(Box::new(HardwareInfo::default())),
            bench: Box::leak(Box::new(test_bench())),
            drives: &[],
            randr_displays: &[],
            adv_display: None,
            adv_loading: false,
            adv_sel_output: None,
            adv_sel_res: None,
            adv_sel_rate: None,
            adv_mode_msg: "",
            adv_sel_scales: Box::leak(Box::new(HashMap::new())),
            monitors: &[],
            scale_mode: ScaleMode::Native,
            hdr: None,
            display_secs: None,
            updates: None,
            update_auto: None,
            apps_cache: None,
            mouse_state: None,
            cursor_pick: None,
            brightness: None,
            gpu_power: None,
            gpu_pl_draft: None,
            gpu_clocks: None,
            gpu_clk_draft: None,
            gpu_clk_busy: false,
            gpu_clk_result: None,
            gpu_tuning: None,
            gpu_drivers: None,
            gpu_drv_busy: false,
            gpu_drv_stage: None,
            gpu_drv_result: None,
            gpu_drv_needs_reboot: false,
            gpu_drv_confirm_legacy: None,
            gpu_drv_open_pkg: None,
            gpu_drv_prop_pkg: None,
            gpu_sel: None,
            cpu_clocks: None,
            cpu_draft: None,
            cpu_busy: false,
            cpu_result: None,
            sound_state: None,
            vfx_state: None,
            a11y_kb_state: None,
            battery_state: None,
            laptop_state: None,
            mitigations: None,
            mit_draft: None,
            mem_zram: None,
            accounts_state: None,
            timelang_state: None,
            default_apps: None,
            network_state: None,
            network_full: None,
            net_ui: Box::leak(Box::new(network_pages::NetworkUiState::default())),
            steam_shader: None,
            gaming_status: None,
            framepace: None,
            touchpad_state: None,
            bluetooth_state: None,
            notif_senders: None,
            usb_topology: None,
            font_lists: None,
            font_preview: None,
            mixed_hz_pin_enabled: true,
            mixed_hz_sync_status: None,
            lang_query: "",
            lang_draft: None,
            lang_scroll: 0,
            active_locale: "en",
            a11y_cfg: nfua_common_rs::a11y::A11yConfig::default(),
            a11y_orca_installed: false,
            a11y_orca_busy: false,
            page_items,
        }
    }

    #[test]
    fn test_classic_system_top_bar_hit_rects() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let hw = HardwareInfo::default();
        let bench = sysdata::BenchElo {
            rated: false,
            elo: 0,
            points: 0,
            is_v3: false,
            tier: sysdata::tier_for_elo(0),
            world_percentile: 99.0,
            top_pct_label: String::new(),
            date: String::new(),
        };
        let open_exp = HashSet::new();
        let view = RenderView {
            mode: ViewMode::ClassicSystem,
            shell_light: false,
            apps_light: false,
            custom_colour_mode: false,
            ui_style: theme::UiStyle::Classic,
            corner_radius_lpx: 10,
            focused_slider: None,
            glass_cfg: GlassConfig::default(),
            modern_palette: ModernPaletteId::from_str_opt("obsidian").unwrap(),
            accent_hex: "#0078d7",
            palette_target: "accent",
            icon_style: "line",
            home_layout: "stacked",
            show_details: false,
            search_text: "",
            search_focused: false,
            search_hits: &[],
            search_sel: 0,
            hover_id: None,
            armed_id: None,
            scroll_y: 0,
            sidebar_scroll_y: 0,
            ensure_sidebar_active_visible: false,
            dragging_scrollbar: false,
            dragging_sidebar_scrollbar: false,
            open_expanders: &open_exp,
            show_update_history: false,
            show_font_details: false,
            status_banner: "",
            status_banner_kind: None,
            open_dropdown: None,
            dropdown_scroll: 0,
            dropdown_query: "",
            dropdown_sel: None,
            focused_text_key: None,
            focused_text_buf: "",
            focused_text_all: false,
            focused_text_cursor: 0,
            focused_text_sel_anchor: None,
            search_all: false,
            search_cursor: 0,
            search_sel_anchor: None,
            hw: &hw,
            bench: &bench,
            drives: &[],
            randr_displays: &[],
            adv_display: None,
            adv_loading: false,
            adv_sel_output: None,
            adv_sel_res: None,
            adv_sel_rate: None,
            adv_mode_msg: "",
            adv_sel_scales: &HashMap::new(),
            monitors: &[],
            scale_mode: ScaleMode::Native,
            hdr: None,
            display_secs: None,
            updates: None,
            update_auto: None,
            apps_cache: None,
            mouse_state: None,
            cursor_pick: None,
            brightness: None,
            gpu_power: None,
            gpu_pl_draft: None,
            gpu_clocks: None,
            gpu_clk_draft: None,
            gpu_clk_busy: false,
            gpu_clk_result: None,
            gpu_tuning: None,
            gpu_drivers: None,
            gpu_drv_busy: false,
            gpu_drv_stage: None,
            gpu_drv_result: None,
            gpu_drv_needs_reboot: false,
            gpu_drv_confirm_legacy: None,
            gpu_drv_open_pkg: None,
            gpu_drv_prop_pkg: None,
            gpu_sel: None,
            cpu_clocks: None,
            cpu_draft: None,
            cpu_busy: false,
            cpu_result: None,
            sound_state: None,
            vfx_state: None,
            a11y_kb_state: None,
            battery_state: None,
            laptop_state: None,
            mitigations: None,
            mit_draft: None,
            mem_zram: None,
            accounts_state: None,
            timelang_state: None,
            default_apps: None,
            network_state: None,
            network_full: None,
            net_ui: Box::leak(Box::new(network_pages::NetworkUiState::default())),
            steam_shader: None,
            gaming_status: None,
            framepace: None,
            touchpad_state: None,
            bluetooth_state: None,
            notif_senders: None,
            usb_topology: None,
            font_lists: None,
            font_preview: None,
            mixed_hz_pin_enabled: true,
            mixed_hz_sync_status: None,
            lang_query: "",
            lang_draft: None,
            lang_scroll: 0,
            active_locale: "en",
            a11y_cfg: nfua_common_rs::a11y::A11yConfig::default(),
            a11y_orca_installed: false,
            a11y_orca_busy: false,
            page_items: &[],
        };
        let mut surf = ShmSurface::new_offscreen(1090, 600);
        let mut assets = SettingsAssets::new();
        let layout = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);

        let top_hits: Vec<&render::HitRect> = layout.hits.iter().filter(|h| h.y < 38).collect();
        assert!(
            top_hits.iter().any(|h| h.id == "nav:back" && h.cursor == CursorKind::Pointer),
            "Back arrow hit rect missing: {:?}",
            top_hits
        );
        // Up arrow (x < 104) + Control Panel breadcrumb (x >= 104) both target classic:home
        assert!(
            top_hits
                .iter()
                .any(|h| h.id == "classic:home" && h.x < 104 && h.cursor == CursorKind::Pointer),
            "Up arrow hit rect missing: {:?}",
            top_hits
        );
        assert!(
            top_hits
                .iter()
                .any(|h| h.id == "classic:home" && h.x >= 104 && h.cursor == CursorKind::Pointer),
            "Control Panel breadcrumb hit rect missing: {:?}",
            top_hits
        );
        assert!(
            top_hits
                .iter()
                .any(|h| h.id == "cat:system" && h.x >= 104 && h.cursor == CursorKind::Pointer),
            "System and Security breadcrumb hit rect missing: {:?}",
            top_hits
        );

        // "Keep these display settings?" covers everything, whatever the window size.
        let view = RenderView { display_secs: Some(9), ..view };
        for (w, h) in [(1090, 600), (500, 400)] {
            let mut surf = ShmSurface::new_offscreen(w, h);
            let hits = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0).hits;
            let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
            assert_eq!(ids, ["display:question", "display:keep", "display:revert"]);
            assert_eq!((hits[0].w, hits[0].h), (w as i32, h as i32));
            for b in &hits[1..] {
                assert!(b.x >= 0 && b.y >= 0 && b.x + b.w <= w as i32 && b.y + b.h <= h as i32);
            }
        }
    }

    #[test]
    fn test_clock_text_fields_validate_and_normalise() {
        // Regression: "21:0025:99" was stored as the Night light start time.
        assert_eq!(normalize_clock_hhmm("21:00").as_deref(), Some("21:00"));
        assert_eq!(normalize_clock_hhmm("6:30").as_deref(), Some("06:30"));
        assert_eq!(normalize_clock_hhmm(" 0730 ").as_deref(), Some("07:30"));
        assert_eq!(normalize_clock_hhmm("23:59").as_deref(), Some("23:59"));
        for bad in ["25:99", "21:0025:99", "24:00", "12:60", "7:5", "abc", "", "1:2:3", "-1:00", "123:00"] {
            assert!(normalize_clock_hhmm(bad).is_none(), "{bad:?} must be refused");
        }
        assert_eq!(validate_text_value("21:00", " 6:30 "), Ok("06:30".to_string()));
        let err = validate_text_value("21:00", "21:0025:99").unwrap_err();
        assert!(render::status_is_error(&err), "{err}");
        // Fields without a clock placeholder keep the trimmed text.
        assert_eq!(validate_text_value("", "  any text "), Ok("any text".to_string()));

        // Both Night light schedule fields are clock fields.
        let items = catalog::build_page_items("nightlight", &HardwareInfo::default());
        for key in ["nightlight.from", "nightlight.to"] {
            let item = items.iter().find(|i| i.key == key).expect(key);
            let ItemKind::Text { placeholder, .. } = &item.kind else {
                panic!("{key} is not a text field");
            };
            assert!(normalize_clock_hhmm(placeholder).is_some(), "{key}: {placeholder}");
        }
    }

    #[test]
    fn test_nightlight_location_preset_fills_coordinates() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("nl_location");
        let items = catalog::build_page_items("nightlight", &HardwareInfo::default());
        let loc = items.iter().find(|i| i.key == "nightlight.location").expect("location dropdown");
        let ItemKind::Choice { options, binding } = &loc.kind else {
            panic!("nightlight.location must be a dropdown");
        };
        assert_eq!(options[0].1, "Auto (from system timezone)");
        assert!(options.iter().any(|(v, l)| v == "kyiv" && l == "Kyiv"));
        assert_eq!(binding.read_choice_str(options), "auto");
        let lat = page_binding(&items, "nightlight.lat").expect("lat field");
        let lon = page_binding(&items, "nightlight.lon").expect("lon field");
        assert_eq!((lat.app, lat.key, lon.key), ("osd", "nightlight_lat", "nightlight_lon"));

        // A city fills both manual fields; Manual leaves them alone.
        assert_eq!(apply_nightlight_location(&items, "tokyo"), "");
        assert_eq!((lat.read_str(), lon.read_str()), ("35.68".to_string(), "139.69".to_string()));
        assert_eq!(apply_nightlight_location(&items, solar_presets::MANUAL), "");
        assert_eq!(lon.read_str(), "139.69");
        assert_eq!(apply_nightlight_location(&items, "los_angeles"), "");
        assert_eq!(lon.read_str(), "-118.24");
    }

    #[test]
    fn test_text_edit_select_all_replaces_and_clears() {
        // Regression: Ctrl+A did nothing, so typing appended to the old value.
        let mut buf = String::from("21:00");
        let mut all = true;
        text_edit_insert(&mut buf, &mut all, "0");
        assert_eq!((buf.as_str(), all), ("0", false));
        text_edit_insert(&mut buf, &mut all, "6:30");
        assert_eq!(buf, "06:30");
        text_edit_backspace(&mut buf, &mut all);
        assert_eq!(buf, "06:3");
        all = true;
        text_edit_backspace(&mut buf, &mut all);
        assert_eq!((buf.as_str(), all), ("", false));
        text_edit_backspace(&mut buf, &mut all);
        assert_eq!(buf, "");
    }

    #[test]
    fn test_status_message_is_a_toast_inside_the_viewport_on_long_pages() {
        // Regression: the message was drawn under the last row, off-screen on long pages.
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("about", &HardwareInfo::default()).into_boxed_slice());
        let (w, h) = (1090u32, 600u32);
        let plain = test_view(ViewMode::Page("about"), items);
        let mut surf = ShmSurface::new_offscreen(w, h);
        let base = render::render_frame(&mut surf, &mut text, &mut assets, &plain, 1.0);
        assert!(base.max_scroll > 0, "About must be taller than the window for this test");
        assert!(!base.hits.iter().any(|h| h.id == "toast:dismiss"));

        let msg = "Dry-run: would open nfua-settings --mouse";
        for scroll_y in [0, base.max_scroll] {
            let view = RenderView { status_banner: msg, scroll_y, ..test_view(ViewMode::Page("about"), items) };
            let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
            let t = lay.hits.iter().find(|h| h.id == "toast:dismiss").expect("toast hit");
            assert!(t.y >= 0 && t.y + t.h <= h as i32, "toast off-screen at scroll {scroll_y}: {t:?}");
            assert!(t.x >= lay.sidebar_nav_w && t.x + t.w <= w as i32, "toast outside the content pane: {t:?}");
            // Room is reserved so the last rows can scroll clear of the toast.
            assert!(lay.max_scroll > base.max_scroll);
        }
        assert!(!render::status_is_error(msg));
        assert!(render::status_is_error("Could not start nfua-network: No such file"));
        assert!(render::status_is_error("Display settings not saved: busy"));
    }

    #[test]
    fn test_long_status_toast_wraps_inside_the_viewport_at_200_percent() {
        // Regression: a 160-character link-probe message was cut to "... (using E..." on one line.
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("about", &HardwareInfo::default()).into_boxed_slice());
        let (w, h, scale) = (2180u32, 1200u32, 2.0);
        let mut surf = ShmSurface::new_offscreen(w, h);
        let short = RenderView { status_banner: "Saved", ..test_view(ViewMode::Page("about"), items) };
        let one = render::render_frame(&mut surf, &mut text, &mut assets, &short, scale);
        let one_t = one.hits.iter().find(|h| h.id == "toast:dismiss").expect("toast hit").clone();
        let msg = render::toast_tests::PROBE;
        let view = RenderView { status_banner: msg, ..test_view(ViewMode::Page("about"), items) };
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
        let t = lay.hits.iter().find(|h| h.id == "toast:dismiss").expect("toast hit");
        assert!(t.h > one_t.h, "the long message gets more lines: {t:?} vs {one_t:?}");
        assert!(t.y >= 0 && t.y + t.h <= h as i32, "toast off-screen: {t:?}");
        assert!(t.x >= lay.sidebar_nav_w && t.x + t.w <= w as i32, "toast outside the content pane: {t:?}");
        assert!(lay.max_scroll > one.max_scroll, "taller toast, more room reserved");
    }

    #[test]
    fn test_dropdown_grows_to_fit_its_longest_option() {
        // Regression: "Automatic (Compact on a small screen, else Full)" was cut to "...small s…".
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("search-index", &HardwareInfo::default()).into_boxed_slice());
        let view = test_view(ViewMode::Page("search-index"), items);
        let scale = 2.0;
        let mut surf = ShmSurface::new_offscreen(2260, 1600);
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
        let hit = lay.hits.iter().find(|h| h.id == "choice:search.flyout_layout").expect("combo");
        let longest = text.measure_width("Automatic (Compact on a small screen, else Full)", 14.0, scale, nfua_common_rs::text::FontRole::UiRegular);
        assert!(hit.w >= longest + (38.0 * scale) as i32, "combo {} px < label {} px + padding", hit.w, longest);
        assert!(hit.x + hit.w <= 2260);
        // Short option lists keep the standard 260 px width.
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("mouse", &HardwareInfo::default()).into_boxed_slice());
        let view = test_view(ViewMode::Page("mouse"), items);
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
        if let Some(h) = lay.hits.iter().find(|h| h.id.starts_with("choice:")) {
            assert_eq!(h.w, 520, "{}", h.id);
        }
    }

    #[test]
    fn test_fonts_page_pickers_lay_out_without_overlap() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("fonts", &HardwareInfo::default()).into_boxed_slice());
        let lists = backends::FontLists {
            ui: vec!["Test Sans".into(), "Other Sans".into()],
            mono: vec!["Test Mono".into()],
        };
        for (w, h, scale) in [(1090u32, 2000u32, 1.0f32), (2180, 4000, 2.0)] {
            let view = RenderView { font_lists: Some(&lists), ..test_view(ViewMode::Page("fonts"), items) };
            let mut surf = ShmSurface::new_offscreen(w, h);
            let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
            let order = [
                "choice:font_ui",
                "choice:font_mono",
                "live:font_roles_reset",
                "font_smoothing_toggle",
                "font_details_toggle",
            ];
            let found: Vec<&render::HitRect> = order
                .iter()
                .map(|id| lay.hits.iter().find(|hh| hh.id == *id).unwrap_or_else(|| panic!("{id} at {scale}")))
                .collect();
            for pair in found.windows(2) {
                assert!(pair[0].y + pair[0].h <= pair[1].y, "{:?} overlaps {:?} at {scale}", pair[0], pair[1]);
            }
            for hit in &found {
                assert!(hit.x + hit.w <= w as i32, "{hit:?} past the right edge");
            }
            // Related settings links still follow the font widgets.
            let last = found.last().unwrap();
            assert!(lay.hits.iter().any(|hh| hh.y > last.y + last.h && hh.id.contains("fonts")),
                "related links below the font widgets at {scale}");
        }
    }

    #[test]
    fn test_gap_controls_write_only_inside_the_sandbox() {
        let _g = ENV_LOCK.lock().unwrap();
        let env = TempEnv::new("gap-controls");
        let session = backends::app_cfg_path("session", "config.json");
        assert!(session.starts_with(&env.root), "session settings stay in the sandbox");
        backends::write_dotted(&session, "key_repeat_delay", json!(250)).unwrap();

        let msg = sys_backends::set_numlock_at_login(false).unwrap();
        assert!(msg.contains("off"), "{msg}");
        assert_eq!(backends::read_dotted(&session, "numlock"), Some(json!(false)));
        assert_eq!(backends::read_dotted(&session, "key_repeat_delay"), Some(json!(250)), "siblings kept");
        assert_eq!(sys_backends::read_numlock_at_login(), (false, sys_backends::NumlockSource::Session));
        sys_backends::set_numlock_at_login(true).unwrap();
        assert!(sys_backends::read_numlock_at_login().0);

        // System-wide changes only ever describe themselves here.
        assert_eq!(
            sys_backends::set_timezone("Europe/Kyiv").unwrap(),
            "Dry-run: would run timedatectl set-timezone Europe/Kyiv"
        );
        assert!(sys_backends::set_timezone("Europe/../../x").is_err());
        let c = mouseprops::apply_cursor_choice("SomeTheme", 48).unwrap();
        assert!(c.starts_with("Dry-run:"), "{c}");

        // Repeat sliders round-trip as numbers the session reads.
        let items = catalog::build_page_items("typing", &HardwareInfo::default());
        for it in &items {
            if let ItemKind::Slider { binding, .. } = &it.kind {
                binding.write(json!(300)).unwrap();
                assert_eq!(backends::read_dotted(&session, binding.key), Some(json!(300)));
            }
        }
        assert_eq!(backends::read_dotted(&session, "numlock"), Some(json!(true)));
    }

    #[test]
    fn test_gap_controls_render_their_live_hit_targets() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();
        let tl = sys_backends::TimeLangState::default();
        let pick = mouseprops::CursorPick {
            theme: "PlainLight".into(),
            size: 32,
            themes: vec![("PlainLight".into(), "Plain Light".into())],
            sizes: vec![24, 32, 48],
        };
        for (page, want) in [
            ("typing", &["live:typ_numlock"][..]),
            ("dateandtime", &["choice:live_dt_tz", "live:dt_ntp"][..]),
            ("mouse", &["choice:live_cursor_theme", "choice:live_cursor_size"][..]),
        ] {
            let items: &'static [PageItem] = Box::leak(catalog::build_page_items(page, &hw).into_boxed_slice());
            let view = RenderView {
                timelang_state: Some(&tl),
                cursor_pick: Some(&pick),
                ..test_view(ViewMode::Page(page), items)
            };
            let mut surf = ShmSurface::new_offscreen(1090, 3000);
            let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
            for id in want {
                assert!(lay.hits.iter().any(|h| h.id == *id), "{page}: {id} missing");
            }
            if page == "typing" {
                let n = lay.hits.iter().filter(|h| h.id.starts_with("slider:")).count();
                assert!(n >= 2, "typing has both repeat sliders: {n}");
            }
        }
        // Without data the cards show a loading line instead of stale values.
        let items: &'static [PageItem] = Box::leak(catalog::build_page_items("typing", &hw).into_boxed_slice());
        let mut surf = ShmSurface::new_offscreen(1090, 3000);
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &test_view(ViewMode::Page("typing"), items), 1.0);
        assert!(!lay.hits.iter().any(|h| h.id == "live:typ_numlock"));
    }

    #[test]
    fn test_keyboard_page_renders_free_form_layout_rows() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();
        let items: &'static [PageItem] = Box::leak(catalog::build_page_items("keyboard-layouts", &hw).into_boxed_slice());
        let ids = |layout: &str, text: &mut TextEngine, assets: &mut SettingsAssets| {
            let tl = sys_backends::TimeLangState { xkb_layout: layout.into(), ..Default::default() };
            let view = RenderView { timelang_state: Some(&tl), ..test_view(ViewMode::Page("keyboard-layouts"), items) };
            let mut surf = ShmSurface::new_offscreen(1090, 3000);
            let lay = render::render_frame(&mut surf, text, assets, &view, 1.0);
            lay.hits.iter().map(|h| h.id.clone()).collect::<Vec<_>>()
        };
        let three = ids("us,ua,de", &mut text, &mut assets);
        for want in ["live:kbl_up:1", "live:kbl_up:2", "live:kbl_down:0", "live:kbl_down:1", "live:kbl_rm:0", "live:kbl_rm:2", "choice:live_xkb_add", "choice:live_xkb_layouts", "choice:live_xkb_switch"] {
            assert!(three.iter().any(|h| h == want), "{want} missing");
        }
        assert!(!three.iter().any(|h| h == "live:kbl_up:0" || h == "live:kbl_down:2"), "the ends cannot move further");
        let one = ids("ua", &mut text, &mut assets);
        assert!(!one.iter().any(|h| h.starts_with("live:kbl_")), "a single layout cannot be removed or moved");
        let four = ids("us,ua,de,pl", &mut text, &mut assets);
        assert!(!four.iter().any(|h| h == "choice:live_xkb_add"), "four layouts: Add is disabled");
        assert!(four.iter().any(|h| h == "live:kbl_rm:3"));
    }

    #[test]
    fn test_laptop_page_renders_only_detected_controls() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();
        let items: &'static [PageItem] = Box::leak(catalog::build_page_items("laptop", &hw).into_boxed_slice());
        let full = sys_backends::LaptopState {
            is_laptop: true,
            vendor: "Vendor Inc.".into(),
            product: "Laptop 16".into(),
            cpu_power: sys_backends::CpuPowerInfo {
                supported: true,
                pl1_watts: Some(15),
                max_watts: Some(28),
                mmio_present: true,
                thermald_active: true,
                thermald_installed: true,
                ..Default::default()
            },
            fan: sys_backends::FanProfileInfo {
                supported: true,
                backend: "lg-laptop".into(),
                label: "Vendor fan controller (lg-laptop)".into(),
                current: "normal".into(),
                choices: ["normal", "silent", "performance", "no-noise"]
                    .iter()
                    .map(|c| sys_backends::FanChoice { id: (*c).into(), label: (*c).into() })
                    .collect(),
            },
            charge_limit: sys_backends::LaptopChargeInfo {
                supported: true,
                kind: "lg-laptop".into(),
                percent: Some(80),
                choices: vec![100, 80],
            },
            intel_psr: sys_backends::IntelPsrInfo { supported: true, disabled: true, active_now: false, needs_reboot: true },
            extras: ["fn_lock", "usb_charge", "reader_mode"]
                .iter()
                .map(|k| sys_backends::LaptopExtraInfo { key: (*k).into(), label: (*k).into(), description: String::new(), enabled: false })
                .collect(),
        };
        let desktop = sys_backends::LaptopState::default();
        let ids = |state: &sys_backends::LaptopState, text: &mut TextEngine, assets: &mut SettingsAssets| {
            let view = RenderView { laptop_state: Some(state), ..test_view(ViewMode::Page("laptop"), items) };
            let mut surf = ShmSurface::new_offscreen(1090, 4000);
            let lay = render::render_frame(&mut surf, text, assets, &view, 1.0);
            lay.hits.iter().map(|h| h.id.clone()).filter(|h| h.starts_with("live:laptop_")).collect::<Vec<_>>()
        };
        let got = ids(&full, &mut text, &mut assets);
        for want in [
            "live:laptop_fan:normal",
            "live:laptop_fan:no-noise",
            "live:laptop_cpu",
            "live:laptop_charge:80",
            "live:laptop_charge:100",
            "live:laptop_psr",
            "live:laptop_extra:fn_lock",
            "live:laptop_extra:usb_charge",
            "live:laptop_extra:reader_mode",
        ] {
            assert!(got.iter().any(|h| h == want), "{want} missing in {got:?}");
        }
        assert!(ids(&desktop, &mut text, &mut assets).is_empty(), "a desktop shows no laptop controls");
    }

    fn font_dd(n: usize, current: usize) -> OpenDropdown {
        let installed: Vec<String> = (0..n).map(|i| format!("Family {i:03}")).collect();
        OpenDropdown {
            key: "font_ui".into(),
            x: 400,
            y: 200,
            w: 340,
            options: backends::font_dropdown_options(&installed, Some(&format!("Family {current:03}"))),
            current: format!("Family {current:03}"),
        }
    }

    fn dd_layout(dd: &OpenDropdown, ui: &dropdown::DropdownUi, pw: i32, ph: i32, scale: f32) -> FrameLayout {
        let filtered = dropdown::filter(&dd.options, &ui.query).len();
        FrameLayout {
            hits: Vec::new(),
            sliders: Vec::new(),
            max_scroll: 900,
            scrollbar: None,
            sidebar_max_scroll: 300,
            sidebar_scroll_applied: 0,
            sidebar_nav_w: 320,
            sidebar_scrollbar: None,
            dropdown: Some(dropdown::geometry(dd, filtered, ui.scroll, pw, ph, scale)),
            lang_scrollbar: None,
            search_box: None,
            text_boxes: Vec::new(),
        }
    }

    #[test]
    fn test_long_dropdown_scrolls_instead_of_overflowing() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("fonts", &HardwareInfo::default()).into_boxed_slice());
        let dd = font_dd(200, 150);
        let ui = dropdown::DropdownUi::open(&dd);
        assert_eq!(ui.scroll, 151 - 3, "current value opens near the top");
        for (scale, light) in [(1.0_f32, false), (2.0, true)] {
            let s = |v: i32| ((v as f32) * scale).round() as i32;
            let dd = OpenDropdown { x: s(400), y: s(200), w: s(340), ..dd.clone() };
            let (pw, ph) = (s(1090), s(900));
            let view = RenderView {
                open_dropdown: Some(&dd),
                dropdown_scroll: ui.scroll,
                dropdown_sel: ui.sel,
                apps_light: light,
                shell_light: light,
                ..test_view(ViewMode::Page("fonts"), items)
            };
            let mut surf = ShmSurface::new_offscreen(pw as u32, ph as u32);
            let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
            let g = lay.dropdown.clone().expect("popup geometry");
            let rows: Vec<&render::HitRect> = lay.hits.iter().filter(|hh| hh.id.starts_with("dd_pick:font_ui:")).collect();
            assert_eq!(rows.len(), dropdown::MAX_ROWS);
            assert!(rows.iter().any(|hh| hh.id == "dd_pick:font_ui:Family 150"));
            assert!(rows.iter().all(|hh| hh.y >= g.list_y && hh.y + hh.h <= g.y + g.h && hh.y + hh.h <= ph));
            assert!(g.x >= 0 && g.x + g.w <= pw && g.y >= 0 && g.y + g.h <= ph);
            let search = lay.hits.iter().find(|hh| hh.id == "dd_search").expect("search box on a long list");
            assert!(search.y >= g.y && search.y + search.h <= g.list_y);
            let sb = lay.hits.iter().find(|hh| hh.id == "dd_sb").expect("scrollbar on a long list");
            assert!(rows.iter().all(|r| r.x + r.w <= sb.x), "rows stop before the scrollbar");
            assert!(lay.hits.iter().any(|hh| hh.id == "dd_body"));
            // The popup's hits are on top of every page hit under it.
            let top = lay.hits.iter().rev().find(|hh| hh.contains(g.x + 2, g.y + g.h - 2)).unwrap();
            assert!(top.id.starts_with("dd_"), "page item leaks through the popup: {}", top.id);
        }
    }

    #[test]
    fn test_dropdown_search_no_matches_renders_hint_row() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("fonts", &HardwareInfo::default()).into_boxed_slice());
        let dd = font_dd(60, 3);
        for (query, expect_rows) in [("family 05", 10), ("zzz", 0)] {
            let view = RenderView {
                open_dropdown: Some(&dd),
                dropdown_query: query,
                ..test_view(ViewMode::Page("fonts"), items)
            };
            let mut surf = ShmSurface::new_offscreen(1090, 900);
            let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
            let rows = lay.hits.iter().filter(|hh| hh.id.starts_with("dd_pick:")).count();
            assert_eq!(rows, expect_rows, "query {query:?}");
            assert_eq!(lay.hits.iter().any(|hh| hh.id == "dd_empty"), expect_rows == 0);
            let g = lay.dropdown.unwrap();
            assert!(g.h >= g.row_h, "never collapses to 0 height");
            assert!(g.scrollbar.is_none(), "short filtered list does not scroll");
        }
    }

    #[test]
    fn test_wheel_with_open_dropdown_scrolls_only_the_list() {
        let dd = font_dd(200, 0);
        let mut ui = dropdown::DropdownUi::open(&dd);
        let lay = dd_layout(&dd, &ui, 1090, 900, 1.0);
        let g = lay.dropdown.clone().unwrap();
        let (mut page, mut side) = (120, 40);
        let mut hover = None;
        let over_row = (g.x + 30, g.list_y + g.row_h + 5);
        // Pointer over the list, then far outside it, then over the sidebar: never the page.
        for (pt, sidebar) in [(over_row, false), ((5, 5), false), ((10, 700), true)] {
            let before = ui.scroll;
            let sb = sidebar.then_some((&mut side, 300));
            assert!(route_wheel(Some(&dd), &lay, &mut ui, &mut hover, (&mut page, 900), sb, 48, -1, pt));
            assert_eq!(ui.scroll, before + 3, "3 rows per notch");
            assert_eq!((page, side), (120, 40), "page / sidebar must not move");
        }
        // The hover follows the row now under the pointer: scroll_top + row_idx.
        assert!(route_wheel(Some(&dd), &lay, &mut ui, &mut hover, (&mut page, 900), None, 48, -1, over_row));
        assert_eq!(ui.scroll, 12);
        let want = format!("dd_pick:font_ui:{}", dd.options[12 + 1].0);
        assert_eq!(ui.sel, Some(13));
        assert_eq!(hover.as_deref(), Some(want.as_str()));
        // Clamped at both ends.
        for _ in 0..200 {
            route_wheel(Some(&dd), &lay, &mut ui, &mut hover, (&mut page, 900), None, 48, -1, over_row);
        }
        assert_eq!(ui.scroll, g.max_first());
        assert!(!route_wheel(Some(&dd), &lay, &mut ui, &mut hover, (&mut page, 900), None, 48, -1, over_row));
        for _ in 0..200 {
            route_wheel(Some(&dd), &lay, &mut ui, &mut hover, (&mut page, 900), None, 48, 1, over_row);
        }
        assert_eq!(ui.scroll, 0);
        assert_eq!(page, 120);
        // A short dropdown swallows the wheel too.
        let short = OpenDropdown { options: dd.options[..4].to_vec(), ..dd.clone() };
        let mut sui = dropdown::DropdownUi::open(&short);
        let slay = dd_layout(&short, &sui, 1090, 900, 1.0);
        assert!(!route_wheel(Some(&short), &slay, &mut sui, &mut hover, (&mut page, 900), None, 48, -1, (5, 5)));
        assert_eq!(page, 120);
        // With no dropdown open the page scrolls as before.
        assert!(route_wheel(None, &slay, &mut sui, &mut hover, (&mut page, 900), None, 48, -1, (5, 5)));
        assert_eq!(page, 168);
    }

    #[test]
    fn test_dropdown_scrollbar_click_and_drag_keep_it_open() {
        for scale in [1.0_f32, 2.0] {
            let s = |v: i32| ((v as f32) * scale).round() as i32;
            let mut dd = font_dd(200, 0);
            dd.x = s(400);
            dd.y = s(200);
            dd.w = s(340);
            let mut ui = dropdown::DropdownUi::open(&dd);
            let lay = dd_layout(&dd, &ui, s(1090), s(900), scale);
            let sb = lay.dropdown.as_ref().unwrap().scrollbar.unwrap();
            let mx = sb.hit_x + sb.hit_w / 2;
            // Track click near the bottom jumps there; the popup stays open (Some).
            assert_eq!(dropdown_click("dd_sb", &lay, &mut ui, mx, sb.track_y + sb.track_h - 2), Some(true));
            assert!(ui.scroll > 150, "scroll {}", ui.scroll);
            let grab = ui.drag.expect("drag continues after a track click");
            // Drag back to the top.
            assert!(dropdown_drag(&lay, &mut ui, sb.track_y - s(40)));
            assert_eq!(ui.scroll, 0);
            // Drag past the bottom clamps at the last page.
            dropdown_drag(&lay, &mut ui, sb.track_y + sb.track_h + s(40));
            assert_eq!(ui.scroll as i32, sb.max_scroll);
            assert_eq!(ui.drag, Some(grab));
            // Thumb press starts a drag without jumping.
            let mut ui2 = dropdown::DropdownUi::open(&dd);
            let lay2 = dd_layout(&dd, &ui2, s(1090), s(900), scale);
            let sb2 = lay2.dropdown.as_ref().unwrap().scrollbar.unwrap();
            let before = ui2.scroll;
            assert_eq!(dropdown_click("dd_sb", &lay2, &mut ui2, mx, sb2.thumb_y + 1), Some(true));
            assert_eq!(ui2.scroll, before);
            assert!(ui2.drag.is_some());
            // Search box, padding and the hint row keep it open; rows and the page do not.
            for id in ["dd_search", "dd_body", "dd_empty"] {
                assert_eq!(dropdown_click(id, &lay, &mut ui, 0, 0), Some(false), "{id}");
            }
            assert_eq!(dropdown_click("dd_pick:font_ui:Family 001", &lay, &mut ui, 0, 0), None);
            assert_eq!(dropdown_click("nav:home", &lay, &mut ui, 0, 0), None);
        }
    }

    #[test]
    fn test_nav_pane_gives_way_in_narrow_windows() {
        // Regression: at the 500 px minimum width the 320 px nav pane pushed page text past
        // the right edge.
        assert_eq!(render::responsive_nav_w(2260, 2.0), 640);
        assert_eq!(render::responsive_nav_w(628, 1.0), 320);
        for (pw, scale) in [(1000, 2.0), (500, 1.0), (560, 1.0)] {
            let nav = render::responsive_nav_w(pw, scale);
            assert!(nav < (320.0 * scale) as i32 && nav >= (180.0 * scale) as i32);
            assert!(pw - nav >= (308.0 * scale) as i32, "content gets its minimum at {pw}");
        }
        assert_eq!(render::responsive_nav_w(300, 1.0), 180, "never thinner than 180 px");

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("about", &HardwareInfo::default()).into_boxed_slice());
        let view = test_view(ViewMode::Page("about"), items);
        let mut surf = ShmSurface::new_offscreen(500, 400);
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
        assert_eq!(lay.sidebar_nav_w, 192);
    }

    #[test]
    fn idle_loop_sleeps_instead_of_polling_twice_a_second() {
        // Idle with inotify covering everything: only the rare heartbeat.
        assert_eq!(idle_poll_timeout_ms(false, true, true), IDLE_HEARTBEAT_MS);
        assert!(idle_poll_timeout_ms(false, true, true) >= 5_000);
        // The display "Keep changes?" countdown needs its tick.
        assert_eq!(idle_poll_timeout_ms(true, true, true), 500);
        // No wake pipe: async results are only seen by polling.
        assert_eq!(idle_poll_timeout_ms(false, false, true), 500);
        // A watched config folder does not exist yet: slow stat() fallback.
        assert_eq!(idle_poll_timeout_ms(false, true, false), 2_000);
    }

    #[test]
    fn text_fields_type_ukrainian_altgr_and_caps_through_the_shared_keymap() {
        const G2: u16 = 1 << 13;
        // keycode 10: a A ф Ф ; keycode 11: g G г Г with AltGr ґ Ґ in the second group.
        let keys = xkb::CoreKeymap::from_parts(
            10,
            8,
            vec![
                0x61, 0x41, 0x06c6, 0x06e6, 0, 0, 0, 0, //
                0x67, 0x47, 0x06c7, 0x06e7, 0, 0, 0x06ad, 0x06bd,
            ],
        );
        let l3 = xkb::DEFAULT_LEVEL3_MASK;
        assert_eq!(typed_text_char(&keys, l3, 10, 0, false), Some('a'));
        assert_eq!(typed_text_char(&keys, l3, 10, 1, false), Some('A'));
        assert_eq!(typed_text_char(&keys, l3, 10, G2, false), Some('ф'));
        assert_eq!(typed_text_char(&keys, l3, 10, G2 | 2, false), Some('Ф'), "Caps Lock");
        assert_eq!(typed_text_char(&keys, l3, 11, G2 | l3, false), Some('ґ'), "AltGr");
        // Ctrl / Alt chords and unknown keys type nothing.
        assert_eq!(typed_text_char(&keys, l3, 10, 0, true), None);
        assert_eq!(typed_text_char(&keys, l3, 200, 0, false), None);
        assert_eq!(typed_text_char(&xkb::CoreKeymap::default(), l3, 10, 0, false), None);
    }

    #[test]
    fn page_watcher_reports_full_inotify_coverage_only_when_folders_exist() {
        let tmp = env::temp_dir().join(format!("nfua-settings-pw-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut pw = PageWatcher {
            mode: ViewMode::Home,
            paths: Vec::new(),
            sigs: HashMap::new(),
            watcher: None,
        };
        assert!(pw.fully_covered(), "nothing to watch");
        // Like `PageWatcher::new`: only existing folders get an inotify watch.
        pw.watcher = FileWatcher::new(&[tmp.join("other.json")]).ok();
        pw.paths = vec![tmp.join("other.json"), tmp.join("missing-dir").join("config.json")];
        assert!(!pw.fully_covered(), "parent folder missing: keep the stat() fallback");
        pw.paths = vec![tmp.join("config.json")];
        pw.watcher = FileWatcher::new(&pw.paths).ok();
        assert_eq!(pw.fully_covered(), pw.watcher.is_some());
        let _ = fs::remove_dir_all(&tmp);
    }

    fn mk_disp_out(name: &str, w: u32, h: u32, rate: f64, primary: bool, x: i32, y: i32) -> adv_display::DisplayOutput {
        let mode = adv_display::DisplayModeEntry {
            w,
            h,
            rate,
            pixel_clock_mhz: 600.0,
            current: true,
            preferred: true,
        };
        adv_display::DisplayOutput {
            output: name.into(),
            primary,
            connection: "HDMI".into(),
            rotation: "normal".into(),
            x,
            y,
            fb_w: w,
            fb_h: h,
            width_mm: 700,
            height_mm: 390,
            name: format!("Monitor {name}"),
            vrr_range: None,
            edid_bytes: Vec::new(),
            props: HashMap::new(),
            modes: vec![mode.clone()],
            current: Some(mode),
        }
    }

    #[test]
    fn test_display_multimon_sync_card_layout_and_conditional_scale_button() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo {
            screen_height_px: 2160,
            ..HardwareInfo::default()
        };
        let items: &'static [PageItem] = Box::leak(catalog::build_page_items("display", &hw).into_boxed_slice());

        // Case 1: 4K 160 Hz + 1080p 60 Hz -> both toggle AND conditional "Match Secondary Monitor Scale" button appear
        let mixed_info: &'static AdvancedDisplayInfo = Box::leak(Box::new(AdvancedDisplayInfo {
            outputs: vec![
                mk_disp_out("HDMI-0", 3840, 2160, 160.0, true, 0, 0),
                mk_disp_out("DP-0", 1920, 1080, 60.0, false, 3840, 0),
            ],
            backend: "xrandr".into(),
            ..Default::default()
        }));
        let mixed_sync: &'static mixed_hz::ActiveSyncStatus = Box::leak(Box::new(mixed_hz::ActiveSyncStatus {
            active_device: Some("HDMI-0".into()),
            source: "drop-in",
            sync_to_vblank: Some(true),
            fastest_output: Some("HDMI-0".into()),
            fastest_hz: Some(160.0),
            matches_fastest: true,
            summary: "HDMI-0 (160 Hz) via 60-nfua-display-sync.conf".into(),
        }));

        for light in [false, true] {
            for style in [theme::UiStyle::Classic, theme::UiStyle::Modern] {
                let view = RenderView {
                    shell_light: light,
                    apps_light: light,
                    ui_style: style,
                    adv_display: Some(mixed_info),
                    mixed_hz_pin_enabled: true,
                    mixed_hz_sync_status: Some(mixed_sync),
                    ..test_view(ViewMode::Page("display"), items)
                };
                let mut surf = ShmSurface::new_offscreen(1090, 2600);
                let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
                assert!(
                    lay.hits.iter().any(|h| h.id == "live:disp_pin_fastest_sync"),
                    "pin toggle missing ({light}, {style:?})"
                );
                assert!(
                    lay.hits.iter().any(|h| h.id == "live:disp_match_scale"),
                    "Match Secondary Monitor Scale button must show for 4K + 1080p ({light}, {style:?})"
                );
            }
        }

        // Case 2: Dual 4K 3840x2160 (160 Hz + 60 Hz) -> toggle shown, Match Scale button NOT shown
        let dual_4k: &'static AdvancedDisplayInfo = Box::leak(Box::new(AdvancedDisplayInfo {
            outputs: vec![
                mk_disp_out("HDMI-0", 3840, 2160, 160.0, true, 0, 0),
                mk_disp_out("DP-0", 3840, 2160, 60.0, false, 3840, 0),
            ],
            backend: "xrandr".into(),
            ..Default::default()
        }));
        let view_dual = RenderView {
            adv_display: Some(dual_4k),
            ..test_view(ViewMode::Page("display"), items)
        };
        let mut surf = ShmSurface::new_offscreen(1090, 2600);
        let lay_dual = render::render_frame(&mut surf, &mut text, &mut assets, &view_dual, 1.0);
        assert!(lay_dual.hits.iter().any(|h| h.id == "live:disp_pin_fastest_sync"));
        assert!(
            !lay_dual.hits.iter().any(|h| h.id == "live:disp_match_scale"),
            "dual 4K must NOT show Match Secondary Monitor Scale button"
        );

        // Case 3: Single 4K 160 Hz -> toggle shown, Match Scale button NOT shown
        let single_4k: &'static AdvancedDisplayInfo = Box::leak(Box::new(AdvancedDisplayInfo {
            outputs: vec![mk_disp_out("HDMI-0", 3840, 2160, 160.0, true, 0, 0)],
            backend: "xrandr".into(),
            ..Default::default()
        }));
        let view_one = RenderView {
            adv_display: Some(single_4k),
            ..test_view(ViewMode::Page("display"), items)
        };
        let lay_one = render::render_frame(&mut surf, &mut text, &mut assets, &view_one, 1.0);
        assert!(lay_one.hits.iter().any(|h| h.id == "live:disp_pin_fastest_sync"));
        assert!(!lay_one.hits.iter().any(|h| h.id == "live:disp_match_scale"));
    }

    #[test]
    fn test_language_page_50_locale_picker_renders_search_scroll_rtl_and_preview() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();
        let items: &'static [PageItem] = Box::leak(catalog::build_page_items("language", &hw).into_boxed_slice());
        let tl = sys_backends::TimeLangState {
            xkb_layout: "us,ua,de".into(),
            xkb_switch: "ctrl_shift_release".into(),
            clock_mode: "system".into(),
            installed_locales: vec!["en_US.UTF-8".into(), "uk_UA.UTF-8".into()],
            ..Default::default()
        };

        for (w, h, scale) in [(1090u32, 3600u32, 1.0f32), (2180, 7200, 2.0)] {
            for style in [theme::UiStyle::Classic, theme::UiStyle::Modern] {
                let view = RenderView {
                    ui_style: style,
                    lang_draft: Some("uk"),
                    active_locale: "en",
                    timelang_state: Some(&tl),
                    ..test_view(ViewMode::Page("language"), items)
                };
                let mut surf = ShmSurface::new_offscreen(w, h);
                let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);

                // Section 1: All 50 global display languages + live preview + Apply
                assert!(lay.hits.iter().any(|h| h.id == "choice:live_lang_display"));
                assert!(lay.hits.iter().any(|h| h.id == "lang_search"));
                assert!(lay.hits.iter().any(|h| h.id == "lang_list_viewport"));
                assert!(lay.hits.iter().any(|h| h.id == "lang_sb"));
                assert!(lay.lang_scrollbar.is_some(), "50 languages must show scrollbar");
                assert!(lay.hits.iter().any(|h| h.id == "live:lang_apply"));

                let pick_hits: Vec<&render::HitRect> = lay
                    .hits
                    .iter()
                    .filter(|hr| hr.id.starts_with("live:lang_pick:"))
                    .collect();
                assert_eq!(pick_hits.len(), lang_picker::VISIBLE_ROWS);
                assert!(pick_hits.iter().any(|hr| hr.id == "live:lang_pick:en"));
                assert!(pick_hits.iter().any(|hr| hr.id == "live:lang_pick:uk"));
                for pair in pick_hits.windows(2) {
                    assert!(
                        pair[0].y + pair[0].h <= pair[1].y,
                        "language rows overlap at scale {scale} ({style:?})"
                    );
                }

                // Section 2: Inline Keyboard Layouts & Input Switching controls
                for want in [
                    "live:kbl_up:1",
                    "live:kbl_up:2",
                    "live:kbl_down:0",
                    "live:kbl_down:1",
                    "live:kbl_rm:0",
                    "live:kbl_rm:2",
                    "choice:live_xkb_add",
                    "choice:live_xkb_layouts",
                    "choice:live_xkb_switch",
                    "action:lang.kb",
                    "action:lang.region",
                    "action:lang.dt",
                ] {
                    assert!(
                        lay.hits.iter().any(|h| h.id == want),
                        "expected {want} on Language page at scale {scale} ({style:?})"
                    );
                }
            }
        }

        // Loading state before async timelang finishes still renders 50-language picker + region summary
        let loading_view = RenderView {
            lang_draft: Some("ja"),
            active_locale: "en",
            timelang_state: None,
            ..test_view(ViewMode::Page("language"), items)
        };
        let mut loading_surf = ShmSurface::new_offscreen(1090, 3600);
        let loading_lay = render::render_frame(&mut loading_surf, &mut text, &mut assets, &loading_view, 1.0);
        assert!(loading_lay.hits.iter().any(|h| h.id == "live:lang_apply"));
        assert!(loading_lay.hits.iter().any(|h| h.id == "action:lang.region"));

        // Filtering by "rtl" shows only the 4 RTL languages without scrollbar
        let rtl_view = RenderView {
            lang_query: "rtl",
            lang_draft: Some("ar"),
            ..test_view(ViewMode::Page("language"), items)
        };
        let mut surf = ShmSurface::new_offscreen(1090, 3600);
        let rtl_lay = render::render_frame(&mut surf, &mut text, &mut assets, &rtl_view, 1.0);
        let rtl_picks: Vec<String> = rtl_lay
            .hits
            .iter()
            .filter_map(|hr| hr.id.strip_prefix("live:lang_pick:").map(str::to_string))
            .collect();
        assert_eq!(rtl_picks, ["ar", "he", "ur", "fa", "ps", "ckb", "sd"]);
        assert!(rtl_lay.hits.iter().any(|hr| hr.id == "live:lang_search_clear"));
        assert!(rtl_lay.lang_scrollbar.is_none());

        // Filtering by "russian" or "ru" renders zero language rows
        for blocked in ["russian", "ru", "ru-RU"] {
            let blocked_view = RenderView {
                lang_query: blocked,
                ..test_view(ViewMode::Page("language"), items)
            };
            let b_lay = render::render_frame(&mut surf, &mut text, &mut assets, &blocked_view, 1.0);
            assert!(
                !b_lay.hits.iter().any(|hr| hr.id.starts_with("live:lang_pick:")),
                "blocked query {blocked:?} must show zero rows"
            );
        }

        // PageWatcher watches locale.json, keyboard.json, and region.json on language page
        // & display-sync.json + 60-nfua-display-sync.conf on display page
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("lang-disp-watcher");
        let pw_lang = PageWatcher::new(ViewMode::Page("language"), items);
        assert!(pw_lang.paths().contains(&nfua_common_rs::i18n::locale_file()));
        assert!(pw_lang.paths().contains(&sys_backends::keyboard_json_path()));
        assert!(pw_lang.paths().contains(&paths::shell_file("region.json")));
        let disp_items = catalog::build_page_items("display", &hw);
        let pw_disp = PageWatcher::new(ViewMode::Page("display"), &disp_items);
        let cfg_dir = mixed_hz::default_config_dir();
        assert!(pw_disp.paths().contains(&mixed_hz::sync_prefs_path(&cfg_dir)));
        assert!(pw_disp.paths().contains(&mixed_hz::dropin_path(&cfg_dir)));
    }

    #[test]
    fn test_language_page_conditional_ime_and_fonts_pack_card() {
        let hw = HardwareInfo::default();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("language", &hw).into_boxed_slice());
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let tl = sys_backends::TimeLangState::default();

        // Standard Latin/Cyrillic (en + uk) must NOT show the optional pack button
        for std_code in ["en", "uk", "de"] {
            let view = RenderView {
                lang_draft: Some(std_code),
                active_locale: "en",
                timelang_state: Some(&tl),
                ..test_view(ViewMode::Page("language"), items)
            };
            let mut surf = ShmSurface::new_offscreen(1090, 3600);
            let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
            assert!(
                !lay.hits.iter().any(|h| h.id.starts_with("live:lang_install_extras:")),
                "{std_code} should not show optional IME/fonts pack card"
            );
        }

        // CJK + Vietnamese + complex scripts show the conditional pack button with exact locale code
        for code in ["ja", "zh-Hans", "zh-Hant", "ko", "vi", "th", "hi", "ar"] {
            for (scale, style) in [(1.0, theme::UiStyle::Classic), (2.0, theme::UiStyle::Modern)] {
                let w = (1090.0 * scale) as u32;
                let h = (3600.0 * scale) as u32;
                let view = RenderView {
                    ui_style: style,
                    lang_draft: Some(code),
                    active_locale: "en",
                    timelang_state: Some(&tl),
                    ..test_view(ViewMode::Page("language"), items)
                };
                let mut surf = ShmSurface::new_offscreen(w, h);
                let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
                let expected_id = format!("live:lang_install_extras:{code}");
                assert!(
                    lay.hits.iter().any(|hr| hr.id == expected_id),
                    "expected {expected_id} button at scale {scale} ({style:?})"
                );
            }
        }

        // Active CJK locale still shows the card even when no draft is selected
        let active_ja_view = RenderView {
            lang_draft: None,
            active_locale: "ja",
            timelang_state: Some(&tl),
            ..test_view(ViewMode::Page("language"), items)
        };
        let mut surf = ShmSurface::new_offscreen(1090, 3600);
        let lay_active = render::render_frame(&mut surf, &mut text, &mut assets, &active_ja_view, 1.0);
        assert!(lay_active.hits.iter().any(|hr| hr.id == "live:lang_install_extras:ja"));
    }

    fn surface_contains_rgb(surf: &ShmSurface, target: (u8, u8, u8)) -> bool {
        surf.pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[2] == target.0 && px[1] == target.1 && px[0] == target.2)
    }

    fn test_app_state(mode: ViewMode, page_items: Vec<PageItem>) -> AppState {
        AppState {
            mode,
            history: Vec::new(),
            shell_light: false,
            apps_light: false,
            custom_colour_mode: false,
            ui_style: theme::UiStyle::Classic,
            corner_radius_lpx: 10,
            glass_cfg: GlassConfig::default(),
            modern_palette: ModernPaletteId::from_str_opt("obsidian").unwrap(),
            accent_hex: "#0078d7".into(),
            palette_target: "accent".into(),
            pending_custom_color: false,
            icon_style: "line".into(),
            home_layout: "stacked".into(),
            show_details: false,
            search_text: String::new(),
            search_focused: matches!(mode, ViewMode::Home),
            search_hits: Vec::new(),
            search_sel: 0,
            hover_id: None,
            scroll_y: 0,
            max_scroll: 0,
            sidebar_scroll_y: 0,
            sidebar_max_scroll: 0,
            ensure_sidebar_active_visible: false,
            screen_height_px: 2160,
            open_expanders: HashSet::new(),
            show_update_history: false,
            show_font_details: false,
            status_banner: String::new(),
            status_banner_kind: None,
            status_banner_set_at: None,
            status_banner_last_seen: String::new(),
            update_check_pending: false,
            open_dropdown: None,
            dragging_slider: None,
            focused_slider: None,
            armed_hit: None,
            dragging_scrollbar: None,
            dragging_sidebar_scrollbar: None,
            dragging_lang_scrollbar: None,
            focused_text_key: None,
            focused_text_buf: String::new(),
            focused_text_all: false,
            focused_text_cursor: 0,
            focused_text_sel_anchor: None,
            focused_text_dragging: false,
            focused_text_last_click_at: None,
            focused_text_last_click_pos: (0, 0),
            focused_text_last_click_key: None,
            focused_text_click_count: 0,
            search_all: false,
            search_cursor: 0,
            search_sel_anchor: None,
            search_dragging: false,
            search_last_click_at: None,
            search_last_click_pos: (0, 0),
            search_click_count: 0,
            hw: HardwareInfo::default(),
            hw_loaded: true,
            bench: test_bench(),
            randr_displays: Vec::new(),
            adv_sel_output: None,
            adv_sel_res: None,
            adv_sel_rate: None,
            adv_mode_msg: String::new(),
            adv_sel_scales: HashMap::new(),
            adv_sel_mixed: None,
            display_pending: None,
            display_pending_mode: None,
            hdr_probe: None,
            display_secs: 0,
            gpu_pl_draft: None,
            gpu_clk_draft: None,
            gpu_sel: None,
            gpu_drv_confirm_legacy: None,
            gpu_drv_open_pkg: None,
            gpu_drv_prop_pkg: None,
            cpu_draft: None,
            mit_draft: None,
            page_items,
            async_data: Arc::new(Mutex::new(AsyncData::default())),
            wake_w: -1,
            dd_ui: dropdown::DropdownUi::default(),
            font_preview: Default::default(),
            mixed_hz_pin_enabled: true,
            net_ui: network_pages::NetworkUiState::default(),
            pending_copy_text: None,
            lang_query: String::new(),
            lang_draft: None,
            lang_scroll: 0,
            active_locale: "en".into(),
            a11y_cfg: a11y_page::load_config(),
            a11y_orca_installed: false,
        }
    }

    #[test]
    fn test_a11y_page_offscreen_render_cards_preview_and_persistence() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("a11y-vision", &hw).into_boxed_slice());

        // 1. Offscreen render across 100% and 200% scale, Dark & Light, Classic & Modern
        for (w, h, scale) in [(1090u32, 2200u32, 1.0f32), (2180, 4400, 2.0)] {
            for light in [false, true] {
                for style in [theme::UiStyle::Classic, theme::UiStyle::Modern] {
                    let cfg = nfua_common_rs::a11y::A11yConfig {
                        screen_reader: true,
                        atspi_bridge: true,
                        high_contrast: true,
                        always_show_focus_ring: false,
                        reduce_motion: true,
                        speech_rate: 30,
                        speech_locale: None,
                        color_vision_mode: nfua_common_rs::a11y::ColorVisionMode::Deuteranopia,
                        color_vision_strength: 65,
                    };
                    let view = RenderView {
                        shell_light: light,
                        apps_light: light,
                        ui_style: style,
                        a11y_cfg: cfg.clone(),
                        a11y_orca_installed: false,
                        ..test_view(ViewMode::Page("a11y-vision"), items)
                    };
                    let mut surf = ShmSurface::new_offscreen(w, h);
                    let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);

                    let expected_hits = [
                        "live:a11y_cv_mode:off",
                        "live:a11y_cv_mode:protanopia",
                        "live:a11y_cv_mode:deuteranopia",
                        "live:a11y_cv_mode:tritanopia",
                        "live:a11y_cv_mode:grayscale",
                        "slider:live_a11y_cv_strength",
                        "live:a11y_cv_preset:35",
                        "live:a11y_cv_preset:65",
                        "live:a11y_cv_preset:100",
                        "live:a11y_toggle:screen_reader",
                        "live:a11y_toggle:atspi_bridge",
                        "slider:live_a11y_speech_rate",
                        "live:a11y_install_orca",
                        "live:a11y_toggle:high_contrast",
                        "live:a11y_toggle:always_show_focus_ring",
                        "live:a11y_toggle:reduce_motion",
                        "action:a11y.display",
                        "action:a11y.mouse",
                    ];
                    for want in expected_hits {
                        assert!(
                            lay.hits.iter().any(|hr| hr.id == want),
                            "missing {want} at scale {scale} (light={light}, style={style:?})"
                        );
                    }

                    // Ensure our interactive controls never overlap or leave the viewport horizontally.
                    let a11y_hits: Vec<&render::HitRect> = lay
                        .hits
                        .iter()
                        .filter(|hr| {
                            hr.id.starts_with("live:a11y_") || hr.id.starts_with("slider:live_a11y_")
                        })
                        .collect();
                    for (idx, a) in a11y_hits.iter().enumerate() {
                        assert!(
                            a.w > 0 && a.h > 0 && a.x >= 0 && a.x + a.w <= w as i32 && a.y + a.h <= h as i32,
                            "{} out of bounds at scale {scale}: {a:?}",
                            a.id
                        );
                        for b in &a11y_hits[idx + 1..] {
                            let overlap = a.x < b.x + b.w
                                && b.x < a.x + a.w
                                && a.y < b.y + b.h
                                && b.y < a.y + a.h;
                            assert!(!overlap, "{} overlaps {} at scale {scale}", a.id, b.id);
                        }
                    }

                    // Verify live Color-Strip Preview pixels: Original swatches, Corrected swatches, Status Pills
                    for (_, orig, corr) in a11y_page::preview_swatches(&cfg) {
                        assert!(
                            surface_contains_rgb(&surf, orig),
                            "missing original swatch {orig:?} at scale {scale}"
                        );
                        assert!(
                            surface_contains_rgb(&surf, corr),
                            "missing corrected swatch {corr:?} at scale {scale}"
                        );
                    }
                    let (ok_rgb, warn_rgb, err_rgb) = a11y_page::preview_status_pills(&cfg, !light);
                    for prgb in [ok_rgb, warn_rgb, err_rgb] {
                        assert!(
                            surface_contains_rgb(&surf, prgb),
                            "missing status pill {prgb:?} at scale {scale} (light={light})"
                        );
                    }
                }
            }
        }

        // Verify all 5 color-vision modes render distinct preview colors & narrow 500px fits cleanly
        for mode in nfua_common_rs::a11y::ColorVisionMode::ALL {
            let cfg = nfua_common_rs::a11y::A11yConfig {
                color_vision_mode: mode,
                color_vision_strength: 100,
                ..Default::default()
            };
            let view = RenderView {
                a11y_cfg: cfg.clone(),
                show_details: true,
                ..test_view(ViewMode::Page("a11y-vision"), items)
            };
            let mut surf = ShmSurface::new_offscreen(1090, 2200);
            let _ = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
            for (_, orig, corr) in a11y_page::preview_swatches(&cfg) {
                assert!(surface_contains_rgb(&surf, orig));
                assert!(surface_contains_rgb(&surf, corr));
            }
            let (ok_rgb, warn_rgb, err_rgb) = a11y_page::preview_status_pills(&cfg, true);
            for prgb in [ok_rgb, warn_rgb, err_rgb] {
                assert!(surface_contains_rgb(&surf, prgb));
            }
        }
        {
            let narrow_view = test_view(ViewMode::Page("a11y-vision"), items);
            let mut narrow_surf = ShmSurface::new_offscreen(500, 2400);
            let narrow_lay = render::render_frame(&mut narrow_surf, &mut text, &mut assets, &narrow_view, 1.0);
            for h in narrow_lay
                .hits
                .iter()
                .filter(|hr| hr.id.starts_with("live:a11y_") || hr.id.starts_with("slider:live_a11y_"))
            {
                assert!(h.x >= 0 && h.x + h.w <= 500, "narrow overflow on {}: {h:?}", h.id);
            }
        }

        // 2. Verify live actions, slider updates, temp-dir persistence, and PageWatcher for a11y.json
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("a11y-page");
        let a11y_path = a11y_page::a11y_config_path();

        let mut st = test_app_state(
            ViewMode::Page("a11y-vision"),
            catalog::build_page_items("a11y-vision", &hw),
        );
        let mut pw = PageWatcher::new(ViewMode::Page("a11y-vision"), &st.page_items);
        assert!(
            pw.paths().contains(&a11y_path),
            "PageWatcher must watch a11y.json on a11y-vision"
        );
        assert!(!pw.poll_changed());

        assert!(handle_live_action(&mut st, "a11y_cv_mode:tritanopia"));
        assert!(handle_live_action(&mut st, "a11y_cv_preset:35"));
        assert!(handle_live_action(&mut st, "a11y_toggle:screen_reader"));
        assert!(handle_live_action(&mut st, "a11y_toggle:atspi_bridge"));
        assert!(handle_live_action(&mut st, "a11y_toggle:high_contrast"));
        assert!(handle_live_action(&mut st, "a11y_toggle:always_show_focus_ring"));
        assert!(handle_live_action(&mut st, "a11y_toggle:reduce_motion"));

        let mut slider_surf = ShmSurface::new_offscreen(1090, 2200);
        let lay_after = paint_state(&mut slider_surf, &mut text, &mut assets, &mut st, 1.0);
        let str_track = lay_after
            .sliders
            .iter()
            .find(|tr| tr.key == "live_a11y_cv_strength")
            .expect("strength slider track");
        apply_slider_at(&mut st, &lay_after, "live_a11y_cv_strength", str_track.x + str_track.w);
        assert_eq!(st.a11y_cfg.color_vision_strength, 100);

        let rate_track = lay_after
            .sliders
            .iter()
            .find(|tr| tr.key == "live_a11y_speech_rate")
            .expect("speech rate slider track");
        apply_slider_at(&mut st, &lay_after, "live_a11y_speech_rate", rate_track.x + rate_track.w);
        assert_eq!(st.a11y_cfg.speech_rate, 100);

        let on_disk = nfua_common_rs::a11y::load_from(&a11y_path);
        assert_eq!(on_disk, st.a11y_cfg);
        assert!(on_disk.screen_reader);
        assert!(on_disk.atspi_bridge);
        assert!(on_disk.high_contrast);
        assert!(on_disk.always_show_focus_ring);
        assert!(on_disk.reduce_motion);
        assert_eq!(
            on_disk.color_vision_mode,
            nfua_common_rs::a11y::ColorVisionMode::Tritanopia
        );
        assert_eq!(on_disk.color_vision_strength, 100);
        assert_eq!(on_disk.speech_rate, 100);

        // Orca button dry-runs cleanly in test/sandbox mode
        assert!(handle_live_action(&mut st, "a11y_install_orca"));
        assert!(st.status_banner.starts_with("Dry-run:"));

        // External write to a11y.json triggers PageWatcher and reloads state
        pw.snapshot_sigs();
        assert!(!pw.poll_changed());
        let external = nfua_common_rs::a11y::A11yConfig {
            color_vision_mode: nfua_common_rs::a11y::ColorVisionMode::Grayscale,
            color_vision_strength: 65,
            speech_rate: -25,
            ..Default::default()
        };
        nfua_common_rs::a11y::save_to(&a11y_path, &external).unwrap();
        assert!(pw.poll_changed(), "external a11y.json edit triggers PageWatcher");
        st.refresh_live();
        assert_eq!(st.a11y_cfg, external);
    }

    #[test]
    fn uk_offscreen_render_all_key_pages_1x_and_2x_stay_in_bounds() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();
        let pages: Vec<(ViewMode, Vec<PageItem>)> = vec![
            (ViewMode::Home, Vec::new()),
            (ViewMode::ClassicSystem, Vec::new()),
            (ViewMode::Page("display"), catalog::build_page_items("display", &hw)),
            (ViewMode::Page("advanced-display"), catalog::build_page_items("advanced-display", &hw)),
            (ViewMode::Page("language"), catalog::build_page_items("language", &hw)),
            (ViewMode::Page("a11y-vision"), catalog::build_page_items("a11y-vision", &hw)),
            (ViewMode::Page("usb"), catalog::build_page_items("usb", &hw)),
            (ViewMode::Page("about"), catalog::build_page_items("about", &hw)),
        ];
        for (scale, w, h) in [(1.0_f32, 1090_u32, 900_u32), (1.0, 540, 600), (2.0, 2180, 1800)] {
            let mut surf = ShmSurface::new_offscreen(w, h);
            for (mode, items) in &pages {
                if *mode == ViewMode::ClassicSystem && w < 720 {
                    continue;
                }
                let leaked: &'static [PageItem] = Box::leak(items.clone().into_boxed_slice());
                let mut view = test_view(*mode, leaked);
                view.active_locale = "uk";
                view.status_banner = "Settings applied.";
                view.search_text = "дисплей";
                let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
                assert!(lay.max_scroll >= 0, "{mode:?} @ {scale}x invalid max_scroll");
                assert!(!lay.hits.is_empty(), "{mode:?} @ {scale}x emitted no hits");
                for hr in &lay.hits {
                    assert!(
                        hr.x >= 0 && hr.x + hr.w <= surf.width() as i32,
                        "hit {:?} overflows width {} on {mode:?} @ {scale}x: {hr:?}",
                        hr.id,
                        surf.width()
                    );
                }
            }
        }
        // Classic System also fits cleanly at its documented min_w = 720.
        let mut classic_min = ShmSurface::new_offscreen(720, 420);
        let mut cview = test_view(ViewMode::ClassicSystem, &[]);
        cview.active_locale = "uk";
        let clay = render::render_frame(&mut classic_min, &mut text, &mut assets, &cview, 1.0);
        for hr in &clay.hits {
            assert!(
                hr.x >= 0 && hr.x + hr.w <= 720,
                "Classic min hit {:?} overflows 720: {hr:?}",
                hr.id
            );
        }
    }

    #[test]
    fn live_language_switch_in_settings_flips_locale_and_search_hits_at_once() {
        struct Guard {
            prev_loc: String,
            prev_file: Option<String>,
        }
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = nfua_common_rs::i18n::set_active_locale(&self.prev_loc);
                unsafe {
                    match &self.prev_file {
                        Some(v) => env::set_var("NFUA_LOCALE_FILE", v),
                        None => env::remove_var("NFUA_LOCALE_FILE"),
                    }
                }
            }
        }
        let _gl = crate::lang_picker::tests::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ge = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = Guard {
            prev_loc: nfua_common_rs::i18n::active_locale(),
            prev_file: env::var("NFUA_LOCALE_FILE").ok(),
        };
        let env_guard = TempEnv::new("live-lang-flip");
        let loc_file = env_guard.root.join("cfg/nfua/locale.json");
        unsafe {
            env::set_var("NFUA_LOCALE_FILE", &loc_file);
        }
        let _ = nfua_common_rs::i18n::set_active_locale("en");

        let hw = HardwareInfo::default();
        let mut st = test_app_state(
            ViewMode::Page("language"),
            catalog::build_page_items("language", &hw),
        );
        st.active_locale = "en".into();
        st.search_text = "display".into();
        st.update_search();
        assert!(st.search_hits.iter().any(|h| h.display.starts_with("Display")));

        assert!(handle_live_action(&mut st, "lang_pick:uk"));
        assert!(handle_live_action(&mut st, "lang_apply"));
        assert_eq!(st.active_locale, "uk");
        assert!(st.lang_draft.is_none());
        assert_eq!(nfua_common_rs::i18n::active_locale(), "uk");
        assert_eq!(l10n::tr_for(&st.active_locale, "Settings"), "Параметри");
        assert!(
            st.search_hits.iter().any(|h| h.display.contains("Екран")),
            "search hits should flip live to Ukrainian: {:?}",
            st.search_hits
        );

        assert!(apply_dd_pick(&mut st, "live_lang_display", "en"));
        assert_eq!(st.active_locale, "en");
        assert_eq!(l10n::tr_for(&st.active_locale, "Settings"), "Settings");
    }

    #[test]
    fn disp_pin_fastest_sync_before_load_preserves_existing_dropin() {
        let dir = env::temp_dir().join(format!("nfua-settings-pin-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mixed = vec![
            mixed_hz::RandrOutput::new("HDMI-0", 3840, 2160, 160.0, true),
            mixed_hz::RandrOutput::new("DP-0", 1920, 1080, 60.0, false),
        ];
        mixed_hz::persist_sync_dropin_at(&dir, &mixed, true).unwrap();
        let drop_p = mixed_hz::dropin_path(&dir);
        assert!(drop_p.exists());

        // Clicking ON before adv_display finishes loading must preserve the existing drop-in!
        let _ = apply_pin_fastest_sync_click(&dir, None, true);
        assert!(drop_p.exists(), "existing drop-in must survive early ON click before outputs load");
        assert!(mixed_hz::read_pin_fastest_enabled(&dir));
        const { assert!(render::FIRST_H <= 680); }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scrolled_sidebar_never_draws_sliced_text_sliver_under_heading() {
        use nfua_common_rs::text::FontRole;
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("about", &hw).into_boxed_slice());

        for (scale, w, h) in [(1.0_f32, 1040_u32, 577_u32), (2.0_f32, 2080_u32, 1154_u32)] {
            let s = |v: i32| ((v as f32) * scale).round() as i32;
            let nav_w = s(render::NAV_W);
            let (_, _, clh) = text.line_metrics(15.0, scale, FontRole::UiBold);
            let ct_y = s(32) + s(10) + s(44) + s(6) + s(36) + s(22);
            let list_top = ct_y + clh + s(12);
            let list_bot = (h as i32 - s(4)).max(list_top);

            // Test both auto-reveal of bottom row AND an adversarial mid-row manual scroll offset
            // that would previously slice 3px of descenders right under list_top!
            for (manual_scroll, ensure_vis) in [(0, true), (s(27), false), (s(53), false)] {
                let mut surf = ShmSurface::new_offscreen(w, h);
                let mut view = test_view(ViewMode::Page("about"), items);
                view.active_locale = "uk";
                view.sidebar_scroll_y = manual_scroll;
                view.ensure_sidebar_active_visible = ensure_vis;
                let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);

                // Every emitted sidebar page hit must stay strictly within [list_top, list_bot]
                for hr in &lay.hits {
                    if hr.id.starts_with("page:") {
                        assert!(
                            hr.y >= list_top && hr.y + hr.h <= list_bot,
                            "sidebar hit {:?} crossed viewport [{list_top}, {list_bot}] @ {scale}x: {hr:?}",
                            hr.id
                        );
                    }
                }
                // Check pixel row immediately below list_top in the text column (x = s(52)..nav_w - s(24))
                // when scrolled mid-row: a skipped clipped row leaves pure pal.nav background (zero 3px slivers!)
                if manual_scroll == s(27) || manual_scroll == s(53) {
                    let pal = render::Palette::for_mode(view.apps_light, view.accent_hex);
                    let pix = surf.pixels();
                    let stride = w as usize * 4;
                    let mut stray = 0usize;
                    for py in list_top..(list_top + s(4)).min(h as i32) {
                        for px in s(52)..(nav_w - s(24)) {
                            let off = py as usize * stride + px as usize * 4;
                            let rgb = (pix[off + 2], pix[off + 1], pix[off]);
                            if rgb != pal.nav {
                                stray += 1;
                            }
                        }
                    }
                    assert_eq!(
                        stray, 0,
                        "sliced text sliver ({stray} px) detected under category heading at scroll={manual_scroll} @ {scale}x"
                    );
                }
            }
        }
    }

    #[test]
    fn uk_patch_notes_lang_preview_and_display_link_wrap_cleanly() {
        use nfua_common_rs::text::FontRole;
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();

        // P1 #8: Patch Notes card UK subtitle wraps cleanly so nfuaos.org/patches is never truncated
        let uk_sub = l10n::tr_for(
            "uk",
            "Release highlights, speedups & changelog \u{00B7} nfuaos.org/patches",
        );
        for scale in [1.0_f32, 2.0_f32] {
            let s = |v: i32| ((v as f32) * scale).round() as i32;
            let card_w = s(680);
            let cta_w = text.measure_width(l10n::tr_for("uk", "Read notes  \u{2192}"), 13.5, scale, FontRole::UiBold) + s(24);
            let text_avail = card_w - s(18) - s(32) - s(14) - cta_w - s(16) - s(12);
            let lines = render::wrap_lines(&mut text, uk_sub, text_avail, 12.5, scale, FontRole::UiRegular, 2);
            let joined = lines.join(" ");
            assert!(
                joined.contains("nfuaos.org/patches"),
                "UK Patch Notes subtitle lost URL at {scale}x: {lines:?}"
            );
        }

        // P1 #9: Live Shell Preview UK header with compact LTR badge never clips mid-word
        let uk_hdr = l10n::tr_lang_preview_header("uk", "Українська", "Ukrainian");
        for scale in [1.0_f32, 2.0_f32] {
            let s = |v: i32| ((v as f32) * scale).round() as i32;
            let card_w = s(680);
            let hdr_w = text.measure_width(&uk_hdr, 14.5, scale, FontRole::UiBold);
            assert!(
                hdr_w <= card_w - s(28),
                "UK Live Shell Preview header ({hdr_w}px) exceeds full card width ({}) at {scale}x",
                card_w - s(28)
            );
        }

        // P1 #10: DisplayInfo link summary banner wraps cleanly across 2 lines at 100%
        let long_link = l10n::format_display_link_line(
            "en",
            "HDMI 2.1 FRL",
            "40.0 Gbps stream (8 bpc RGB, 3840x2160 @ 160 Hz, HDR10 capable)",
        );
        let disp_lines = render::wrap_lines(&mut text, &long_link, 500, 13.5, 1.0, FontRole::UiRegular, 2);
        assert!(disp_lines.len() >= 2 || text.measure_width(&long_link, 13.5, 1.0, FontRole::UiRegular) <= 500);
        assert!(
            disp_lines.join(" ").contains("160 Hz"),
            "wrapped display link summary lost tail: {disp_lines:?}"
        );

        // Offscreen smoke render of update, language, and display pages in UK at 1x and 2x
        for page_id in ["update", "language", "display"] {
            let items: &'static [PageItem] =
                Box::leak(catalog::build_page_items(page_id, &hw).into_boxed_slice());
            for (scale, w, h) in [(1.0_f32, 1130_u32, 680_u32), (2.0_f32, 2260_u32, 1360_u32)] {
                let mut surf = ShmSurface::new_offscreen(w, h);
                let mut view = test_view(ViewMode::Page(page_id), items);
                view.active_locale = "uk";
                let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
                assert!(!lay.hits.is_empty(), "{page_id} @ {scale}x produced no hits");
            }
        }
    }

    #[test]
    fn test_open_dropdown_swallows_outside_and_trigger_clicks() {
        let mut st = test_app_state(ViewMode::Page("colours"), Vec::new());
        let mk_dd = || render::OpenDropdown {
            key: "colour_mode".into(),
            x: 100,
            y: 200,
            w: 240,
            options: vec![("dark".into(), "Dark".into()), ("light".into(), "Light".into())],
            current: "dark".into(),
        };
        let empty_layout = render::FrameLayout {
            hits: Vec::new(),
            sliders: Vec::new(),
            max_scroll: 0,
            scrollbar: None,
            sidebar_max_scroll: 0,
            sidebar_scroll_applied: 0,
            sidebar_nav_w: 0,
            sidebar_scrollbar: None,
            dropdown: None,
            lang_scrollbar: None,
            search_box: None,
            text_boxes: Vec::new(),
        };

        // 1. Clicking an unrelated control underneath swallows the click and closes the dropdown.
        st.open_dropdown = Some(mk_dd());
        let outside_btn = render::HitRect {
            id: "toggle:settings.show_details".into(),
            x: 10,
            y: 10,
            w: 80,
            h: 24,
            cursor: CursorKind::Pointer,
        };
        assert_eq!(
            handle_open_dropdown_press(&mut st, &empty_layout, Some(&outside_btn), 20, 20),
            Some(true)
        );
        assert!(st.open_dropdown.is_none());
        assert!(st.armed_hit.is_none());

        // 2. Clicking the dropdown's own trigger toggles it closed instead of reopening.
        st.open_dropdown = Some(mk_dd());
        let trigger = render::HitRect {
            id: "choice:colour_mode".into(),
            x: 100,
            y: 168,
            w: 240,
            h: 32,
            cursor: CursorKind::Pointer,
        };
        assert_eq!(
            handle_open_dropdown_press(&mut st, &empty_layout, Some(&trigger), 120, 180),
            Some(true)
        );
        assert!(st.open_dropdown.is_none());

        // 3. Clicking a dd_pick option falls through (returns None) so selection runs.
        st.open_dropdown = Some(mk_dd());
        let pick = render::HitRect {
            id: "dd_pick:colour_mode:light".into(),
            x: 100,
            y: 234,
            w: 240,
            h: 32,
            cursor: CursorKind::Pointer,
        };
        assert_eq!(
            handle_open_dropdown_press(&mut st, &empty_layout, Some(&pick), 120, 240),
            None
        );
        assert!(st.open_dropdown.is_some());

        // 4. Clicking empty space closes dropdown and returns Some(true).
        assert_eq!(handle_open_dropdown_press(&mut st, &empty_layout, None, 5, 5), Some(true));
        assert!(st.open_dropdown.is_none());
    }

    #[test]
    fn test_escape_steps_back_gracefully_without_quitting() {
        let mut st = test_app_state(ViewMode::Home, Vec::new());
        st.navigate_to(ViewMode::Page("display"), true);
        st.navigate_to(ViewMode::Page("mouse"), true);
        st.open_dropdown = Some(render::OpenDropdown {
            key: "k".into(),
            x: 0,
            y: 0,
            w: 100,
            options: vec![("a".into(), "A".into())],
            current: "a".into(),
        });
        st.search_text = "sensitivity".into();
        st.search_focused = true;
        st.status_banner = "Saved.".into();

        // Step 1: close open dropdown
        assert!(handle_escape(&mut st));
        assert!(st.open_dropdown.is_none());
        assert_eq!(st.search_text, "sensitivity");
        assert_eq!(st.mode, ViewMode::Page("mouse"));

        // Step 2: clear non-empty search text
        assert!(handle_escape(&mut st));
        assert!(st.search_text.is_empty());
        assert!(st.search_focused);
        assert_eq!(st.mode, ViewMode::Page("mouse"));

        // Step 3: blur search_focused (empty search box never kills Settings!)
        assert!(handle_escape(&mut st));
        assert!(!st.search_focused);
        assert_eq!(st.status_banner, "Saved.");
        assert_eq!(st.mode, ViewMode::Page("mouse"));

        // Step 4: clear status_banner
        assert!(handle_escape(&mut st));
        assert!(st.status_banner.is_empty());
        assert_eq!(st.mode, ViewMode::Page("mouse"));

        // Step 5: go_back() to previous sub-page
        assert!(handle_escape(&mut st));
        assert_eq!(st.mode, ViewMode::Page("display"));

        // Step 6: go_back() to Home
        assert!(handle_escape(&mut st));
        assert_eq!(st.mode, ViewMode::Home);

        // Step 7: on Home with everything cleared -> clean no-op
        assert!(!handle_escape(&mut st));
        assert_eq!(st.mode, ViewMode::Home);
    }

    #[test]
    fn test_search_popup_hides_when_unfocused_and_open_search_hit_expands_under() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();
        let hits = catalog::search_catalog_in("en", "mouse", &hw, 5);
        assert!(!hits.is_empty());

        let mut surf = ShmSurface::new_offscreen(1130, 680);
        let unfocused = RenderView {
            search_text: "mouse",
            search_focused: false,
            search_hits: &hits,
            ..test_view(ViewMode::Home, &[])
        };
        let lay_off = render::render_frame(&mut surf, &mut text, &mut assets, &unfocused, 1.0);
        assert!(
            !lay_off.hits.iter().any(|h| h.id.starts_with("search_hit:")),
            "floating search popup must stay hidden when !search_focused"
        );

        let focused = RenderView {
            search_text: "mouse",
            search_focused: true,
            search_hits: &hits,
            ..test_view(ViewMode::Home, &[])
        };
        let lay_on = render::render_frame(&mut surf, &mut text, &mut assets, &focused, 1.0);
        assert!(
            lay_on.hits.iter().any(|h| h.id == "search_hit:0"),
            "floating search popup must show when search_focused"
        );

        // Shared open_search_hit expands parent expander (`it.under`) for nested settings.
        let mut st = test_app_state(ViewMode::Home, Vec::new());
        let nested_hit = catalog::SearchHit {
            page_id: "alttab",
            item_key: Some("alttab.thumb_h"),
            display: "Picture height".into(),
            score: 90,
        };
        open_search_hit(&mut st, &nested_hit);
        assert_eq!(st.mode, ViewMode::Page("alttab"));
        assert!(
            st.open_expanders.contains("alttab.advanced"),
            "open_search_hit must auto-expand parent expander 'alttab.advanced'"
        );
    }

    #[test]
    fn test_smooth_gaming_disabled_without_hz_and_classic_system_renders_toast() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();
        let lat_items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("gaming-latency", &hw).into_boxed_slice());
        let mut surf = ShmSurface::new_offscreen(1130, 680);

        let fp_none = framepace::State { hz: None, config: framepace::Config::default() };
        assert!(fp_none.status_line().contains("Unavailable"));
        let view_none = RenderView {
            framepace: Some(&fp_none),
            ..test_view(ViewMode::Page("gaming-latency"), lat_items)
        };
        let lay_none = render::render_frame(&mut surf, &mut text, &mut assets, &view_none, 1.0);
        assert!(
            !lay_none.hits.iter().any(|h| h.id == "live:smooth_gaming"),
            "Smooth Gaming hit rect must be disabled when hz is None"
        );

        let fp_ok = framepace::State { hz: Some(160), config: framepace::Config::default() };
        let view_ok = RenderView {
            framepace: Some(&fp_ok),
            ..test_view(ViewMode::Page("gaming-latency"), lat_items)
        };
        let lay_ok = render::render_frame(&mut surf, &mut text, &mut assets, &view_ok, 1.0);
        assert!(
            lay_ok.hits.iter().any(|h| h.id == "live:smooth_gaming"),
            "Smooth Gaming hit rect must be active when hz is Some"
        );

        // Classic System renders status toast when status_banner is non-empty.
        let classic_view = RenderView {
            status_banner: "Opened Device Manager",
            ..test_view(ViewMode::ClassicSystem, &[])
        };
        let lay_classic = render::render_frame(&mut surf, &mut text, &mut assets, &classic_view, 1.0);
        assert!(
            lay_classic.hits.iter().any(|h| h.id == "toast:dismiss"),
            "render_classic_system must render status toast when status_banner is non-empty"
        );
    }

    #[test]
    fn test_universal_mouseup_arms_controls_and_keeps_immediate_controls() {
        for armed in [
            "nav:back",
            "nav:home",
            "cat:system",
            "page:display",
            "action:about.devmgr",
            "toggle:tb.locked",
            "exp:alttab.advanced",
            "num_dec:clip.history_size",
            "num_inc:clip.history_size",
            "live:smooth_gaming",
            "advdisp:apply_mode",
            "update:check",
            "ui_style:modern",
            "modern_palette:studio",
            "accent:#0078d7",
            "livewp:aurora-silk",
            "livewp_pause_cov",
            "search_hit:0",
            "choice:live_xkb_add",
        ] {
            assert!(arms_on_release(armed), "{armed} should arm on press and fire on release");
        }
        for immediate in [
            "search",
            "lang_search",
            "text:nightlight.lat",
            "slider:nightlight.strength",
            "scrollbar:thumb",
            "scrollbar:track",
            "sidebar_scrollbar:thumb",
            "lang_sb",
            "dd_sb",
            "dd_search",
            "dd_body",
            "choice:colour_mode",
            "choice:tb.style",
            "dd_pick:colour_mode:dark",
            "lang_list_viewport",
        ] {
            assert!(!arms_on_release(immediate), "{immediate} must stay immediate on press");
        }
    }

    #[test]
    fn test_search_box_full_keyboard_and_mouse_editing() {
        let mut st = test_app_state(ViewMode::Home, Vec::new());
        st.search_focused = true;

        // Typing & cursor tracking
        st.search_insert_str("display scale");
        assert_eq!(st.search_text, "display scale");
        assert_eq!(st.search_cursor, 13);
        assert_eq!(st.search_sel_range(), None);

        // Left/Right/Home/End + Shift selection
        st.search_move_left(false);
        assert_eq!(st.search_cursor, 12);
        st.search_move_home(false);
        assert_eq!(st.search_cursor, 0);
        st.search_move_right(true);
        st.search_move_right(true);
        st.search_move_right(true);
        assert_eq!(st.search_sel_range(), Some((0, 3)));
        assert_eq!(st.search_selected_text().as_deref(), Some("dis"));

        // Typing replaces active selection
        st.search_insert_str("DIS");
        assert_eq!(st.search_text, "DISplay scale");
        assert_eq!(st.search_cursor, 3);
        assert_eq!(st.search_sel_range(), None);

        // Shift+End selects to end, Backspace removes highlighted range
        st.search_move_end(true);
        assert_eq!(st.search_selected_text().as_deref(), Some("play scale"));
        st.search_backspace();
        assert_eq!(st.search_text, "DIS");
        assert_eq!(st.search_cursor, 3);

        // Delete forward at caret
        st.search_move_home(false);
        st.search_delete_forward();
        assert_eq!(st.search_text, "IS");
        assert_eq!(st.search_cursor, 0);

        // Ctrl+A selects all, Delete clears it
        st.search_select_all();
        assert!(st.search_all);
        assert_eq!(st.search_sel_range(), Some((0, 2)));
        st.search_delete_forward();
        assert!(st.search_text.is_empty());
        assert_eq!(st.search_cursor, 0);

        // Ukrainian multi-byte UTF-8 cursor & word bounds safety
        st.search_insert_str("масштаб екрана");
        assert_eq!(st.search_cursor, 14);
        assert_eq!(word_bounds_at(&st.search_text, 2), (0, 7));
        assert_eq!(word_bounds_at(&st.search_text, 9), (8, 14));
        st.search_move_left(true);
        st.search_move_left(true);
        assert_eq!(st.search_selected_text().as_deref(), Some("на"));
        st.search_backspace();
        assert_eq!(st.search_text, "масштаб екра");

        // Mouse click placement, drag highlight, release keeps focus, double & triple click
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let mut surf = ShmSurface::new_offscreen(1130, 680);
        st.search_text = "display scale".into();
        st.search_cursor = 13;
        st.search_sel_anchor = None;
        let view = RenderView {
            search_text: &st.search_text,
            search_focused: true,
            search_cursor: st.search_cursor,
            search_sel_anchor: st.search_sel_anchor,
            ..test_view(ViewMode::Home, &[])
        };
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
        let g = lay.search_box.expect("home search_box geometry");
        let sh = lay.hits.iter().find(|h| h.id == "search").expect("search hit");
        let w_dis = text.measure_width("dis", g.font_px, 1.0, FontRole::UiRegular);
        let w_display = text.measure_width("display", g.font_px, 1.0, FontRole::UiRegular);
        let t0 = Instant::now();

        // Single click places caret at exact char boundary and starts drag
        st.handle_search_press(&lay, g.text_x + w_dis, sh.y + sh.h / 2, false, t0, &mut text, 1.0);
        assert_eq!(st.search_cursor, 3);
        assert!(st.search_dragging);
        assert!(st.search_focused);

        // Dragging selects substring "play"
        assert!(st.handle_search_drag(&lay, g.text_x + w_display, &mut text, 1.0));
        assert_eq!(st.search_sel_range(), Some((3, 7)));
        assert_eq!(st.search_selected_text().as_deref(), Some("play"));

        // ButtonRelease ends drag without dismissing search_focused or selection
        assert!(st.handle_search_release());
        assert!(!st.search_dragging);
        assert!(st.search_focused);
        assert_eq!(st.search_sel_range(), Some((3, 7)));

        // Double click selects word "display", triple click selects all
        let t1 = t0 + Duration::from_millis(120);
        st.handle_search_press(&lay, g.text_x + w_dis, sh.y + sh.h / 2, false, t1, &mut text, 1.0);
        assert_eq!(st.search_selected_text().as_deref(), Some("display"));
        assert!(!st.search_dragging);
        let t2 = t1 + Duration::from_millis(120);
        st.handle_search_press(&lay, g.text_x + w_dis, sh.y + sh.h / 2, false, t2, &mut text, 1.0);
        assert_eq!(st.search_selected_text().as_deref(), Some("display scale"));
        assert!(st.search_all);

        // Rendering partial selection highlight paints accent pixels inside search box
        let sel_view = RenderView {
            search_text: "display scale",
            search_focused: true,
            search_cursor: 7,
            search_sel_anchor: Some(3),
            ..test_view(ViewMode::Home, &[])
        };
        let _ = render::render_frame(&mut surf, &mut text, &mut assets, &sel_view, 1.0);
        let pal = render::Palette::for_mode(false, "#0078d7");
        let sample_x = (g.text_x + (w_dis + w_display) / 2) as u32;
        let sample_y = (sh.y + 7) as u32;
        let off = ((sample_y * surf.width() + sample_x) * 4) as usize;
        let px = (surf.pixels()[off + 2], surf.pixels()[off + 1], surf.pixels()[off]);
        assert_eq!(px, pal.accent, "selected range must paint clean accent highlight");
    }

    #[test]
    fn test_verify_link_calm_plain_english_and_info_stripe() {
        // EDID verified without live SCDC -> calm Info tone, zero technical scare text
        let edid_only = adv_display::LinkHealth {
            badge: "Unverified Link".into(),
            tone: adv_display::Tone::Warn,
            summary: "HDMI-A-1 · HDMI 2.1 48G".into(),
            verified: false,
            edid_verified: true,
            permission_denied: false,
            verify_detail: "Display link verified from monitor EDID (live HDMI cable register telemetry isn't exposed by this GPU driver).".into(),
            ..Default::default()
        };
        let (msg, kind) = format_verify_link_banner(&edid_only);
        assert_eq!(kind, BannerKind::Info);
        assert!(msg.contains("Display link verified from monitor EDID"), "{msg}");
        for forbidden in ["/dev/i2c-", "SCDC register", "GPU I2C bridge", "(Unverified Link)"] {
            assert!(!msg.contains(forbidden), "forbidden jargon {forbidden:?} in {msg:?}");
        }
        assert!(!render::status_is_error(&msg));

        // Genuine permission failure -> Error tone
        let denied = adv_display::LinkHealth {
            permission_denied: true,
            verify_detail: "Permission denied on connector DDC".into(),
            ..Default::default()
        };
        let (err_msg, err_kind) = format_verify_link_banner(&denied);
        assert_eq!(err_kind, BannerKind::Error);
        assert!(render::status_is_error(&err_msg));

        // Verify Info toast renders with accent-blue left stripe (not red!)
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("about", &HardwareInfo::default()).into_boxed_slice());
        let mut surf = ShmSurface::new_offscreen(1090, 600);
        let view = RenderView {
            status_banner: &msg,
            status_banner_kind: Some(BannerKind::Info),
            ..test_view(ViewMode::Page("about"), items)
        };
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
        let toast = lay.hits.iter().find(|h| h.id == "toast:dismiss").expect("toast hit");
        let pal = render::Palette::for_mode(false, "#0078d7");
        let off = (((toast.y + toast.h / 2) as u32 * surf.width() + (toast.x + 1) as u32) * 4) as usize;
        let stripe = (surf.pixels()[off + 2], surf.pixels()[off + 1], surf.pixels()[off]);
        assert_eq!(stripe, pal.accent, "Info toast stripe must be calm accent-blue, not red");
        assert_ne!(stripe, pal.err);
    }

    #[test]
    fn orca_install_progress_and_results_reach_the_banner() {
        let mut st = test_app_state(ViewMode::Page("a11y-vision"), Vec::new());
        let t0 = Instant::now();
        // In tests the button only dry-runs: no worker, no bus.
        start_orca_install(&mut st);
        assert!(st.status_banner.starts_with("Dry-run: would ask the package helper to install orca"), "{}", st.status_banner);
        assert!(!st.async_data.lock().unwrap().orca_busy);
        assert_eq!(
            l10n::translate_backend_message("uk", &st.status_banner),
            "Пробний запуск: попросив би службу пакунків встановити orca speech-dispatcher espeak-ng at-spi2-core."
        );

        // Worker progress.
        st.async_data.lock().unwrap().orca_stage = Some(pkg_install::Stage::Downloading(42.4));
        assert!(st.poll_async_completions(t0));
        assert_eq!(st.status_banner, "Downloading the Orca screen reader: 42%");
        assert_eq!(l10n::translate_backend_message("uk", &st.status_banner), "Завантаження екранного диктора Orca: 42%");
        assert!(!st.poll_async_completions(t0), "taken once");

        // Success.
        st.async_data.lock().unwrap().orca_result = Some(Ok(()));
        assert!(st.poll_async_completions(t0));
        assert_eq!((st.status_banner.as_str(), st.effective_banner_kind()), ("Orca screen reader installed.", BannerKind::Success));

        // Closed password dialog: the waiting text goes, nothing else is said.
        st.set_status_at(a11y_page::orca_stage_text(pkg_install::Stage::Authorizing), BannerKind::Info, t0);
        let dismissed = pkg_install::error_from_reply("io.github.nfuaos.Install1.Error.Dismissed", "dismissed");
        st.async_data.lock().unwrap().orca_result = Some(Err(dismissed));
        assert!(st.poll_async_completions(t0));
        assert!(st.status_banner.is_empty());

        // A real failure stays as an error.
        let failed = pkg_install::PkgError::new("Busy", "Another installation is running.");
        st.async_data.lock().unwrap().orca_result = Some(Err(failed));
        assert!(st.poll_async_completions(t0));
        assert_eq!(st.effective_banner_kind(), BannerKind::Error);
        assert_eq!(
            l10n::translate_backend_message("uk", &st.status_banner),
            "Не вдалося встановити екранний диктор Orca: Another installation is running."
        );
    }

    #[test]
    fn test_update_recheck_banner_completes_and_autoclears() {
        let mut st = test_app_state(ViewMode::Page("update"), Vec::new());
        let t0 = Instant::now();

        // Simulate live update check start (no CLI flags in banner)
        st.update_check_pending = true;
        st.set_status_at("Checking for updates…", BannerKind::Info, t0);
        assert!(!st.status_banner.contains("nfua-install"));
        assert!(!st.status_banner.contains("--updates"));
        assert_eq!(st.effective_banner_kind(), BannerKind::Info);

        // Must NOT auto-clear while update_check_pending is still true
        assert!(!st.tick_status_banner(t0 + Duration::from_secs(10)));
        assert_eq!(st.status_banner, "Checking for updates…");

        // Background thread completes with 14 pending updates -> banner updates immediately
        if let Ok(mut g) = st.async_data.lock() {
            g.update_check_done = Some(14);
        }
        let t1 = t0 + Duration::from_secs(2);
        assert!(st.poll_async_completions(t1));
        assert!(!st.update_check_pending);
        assert_eq!(st.status_banner, "14 updates available");
        assert_eq!(st.effective_banner_kind(), BannerKind::Info);
        assert_eq!(l10n::translate_backend_message("uk", &st.status_banner), "Доступно 14 оновлень");

        // Auto-clears after 6 seconds
        assert!(!st.tick_status_banner(t1 + Duration::from_secs(5)));
        assert_eq!(st.status_banner, "14 updates available");
        assert!(st.tick_status_banner(t1 + Duration::from_secs(6)));
        assert!(st.status_banner.is_empty());

        // 0 updates -> "You're up to date" (Success)
        st.update_check_pending = true;
        st.set_status_at("Checking for updates…", BannerKind::Info, t1);
        if let Ok(mut g) = st.async_data.lock() {
            g.update_check_done = Some(0);
        }
        assert!(st.poll_async_completions(t1 + Duration::from_secs(1)));
        assert_eq!(st.status_banner, "You're up to date");
        assert_eq!(st.effective_banner_kind(), BannerKind::Success);

        // Genuine error banners NEVER auto-clear after 6 seconds
        st.set_status_at("Could not connect to update server", BannerKind::Error, t1);
        assert!(!st.tick_status_banner(t1 + Duration::from_secs(30)));
        assert!(!st.status_banner.is_empty());

        // Update page catalog subtitles contain zero raw CLI flags
        let upd_items = catalog::build_page_items("update", &HardwareInfo::default());
        for it in &upd_items {
            assert!(!it.desc.contains("nfua-install --updates"), "CLI flag in {}", it.desc);
            if let ItemKind::Header { desc } = it.kind {
                assert!(!desc.contains("nfua-install --updates"), "CLI flag in header {desc}");
            }
        }
    }

    #[test]
    fn test_inline_text_inputs_mouse_caret_drag_selection_and_numpad() {
        let items: &'static [PageItem] = Box::leak(
            catalog::build_page_items("language", &HardwareInfo::default()).into_boxed_slice(),
        );
        let mut st = test_app_state(ViewMode::Page("language"), items.to_vec());
        st.focused_text_key = Some("lang_search".into());
        st.focused_text_buf = "ukrainian kyiv 50.45".into();
        st.focused_text_cursor = st.focused_text_buf.chars().count();

        // Ctrl+Left word jump & Ctrl+Shift+Left word select
        st.focused_text_move_word(-1, false);
        assert_eq!(st.focused_text_cursor, 18); // before "45"
        st.focused_text_move_word(-1, false);
        assert_eq!(st.focused_text_cursor, 17); // before "."
        st.focused_text_move_word(-1, false);
        assert_eq!(st.focused_text_cursor, 15); // before "50"
        st.focused_text_move_word(-1, true);
        assert_eq!(st.focused_text_selected_text().as_deref(), Some("kyiv "));

        // Typing replaces highlighted word and keeps lang_query in sync
        st.focused_text_insert_str("lviv ");
        assert_eq!(st.focused_text_buf, "ukrainian lviv 50.45");
        assert_eq!(st.lang_query, "ukrainian lviv 50.45");

        // Shift+Home / Shift+End / Delete / Backspace
        st.focused_text_move_home(true);
        assert_eq!(st.focused_text_selected_text().as_deref(), Some("ukrainian lviv "));
        st.focused_text_move_end(false);
        assert_eq!(st.focused_text_sel_range(), None);
        assert_eq!(st.focused_text_cursor, 20);
        st.focused_text_backspace_word();
        assert_eq!(st.focused_text_buf, "ukrainian lviv 50.");

        // NumPad digits + operators via CoreKeymap -> typed_text_char
        let km = xkb::CoreKeymap::from_parts(
            80,
            2,
            vec![
                0xff9c, 0xffb1, // 80: KP_End / KP_1
                0xff99, 0xffb2, // 81: KP_Down / KP_2
                0xff9f, 0xffae, // 82: KP_Delete / KP_Decimal
                0xffad, 0,      // 83: KP_Subtract
            ],
        );
        for (kc, state_bits) in [
            (80, xkb::STATE_MOD2),
            (81, xkb::STATE_MOD2),
            (83, xkb::STATE_MOD2),
            (82, xkb::STATE_MOD2),
        ] {
            let ch = typed_text_char(&km, xkb::DEFAULT_LEVEL3_MASK, kc, state_bits, false)
                .expect("NumPad key must decode to char");
            st.focused_text_insert_str(ch.encode_utf8(&mut [0; 4]));
        }
        assert_eq!(st.focused_text_buf, "ukrainian lviv 50.12-.");

        // Mouse click exact caret placement, click-drag, double-click word, triple-click all on lang_search
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let mut surf = ShmSurface::new_offscreen(1130, 680);
        st.focused_text_buf = "ukrainian lviv".into();
        st.lang_query = st.focused_text_buf.clone();
        st.focused_text_cursor = st.focused_text_buf.chars().count();
        st.focused_text_sel_anchor = None;
        let view = RenderView {
            focused_text_key: Some("lang_search"),
            focused_text_buf: &st.focused_text_buf,
            focused_text_cursor: st.focused_text_cursor,
            focused_text_sel_anchor: st.focused_text_sel_anchor,
            lang_query: &st.lang_query,
            ..test_view(ViewMode::Page("language"), items)
        };
        let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
        let g = lay.text_box("lang_search").expect("lang_search TextBoxGeom recorded");
        let lh = lay.hits.iter().find(|h| h.id == "lang_search").expect("lang_search hit");
        let w_uk = text.measure_width("ukr", g.font_px, 1.0, FontRole::UiRegular);
        let w_ukrainian = text.measure_width("ukrainian", g.font_px, 1.0, FontRole::UiRegular);
        let t0 = Instant::now();

        st.handle_focused_text_press(&lay, "lang_search", g.text_x + w_uk, lh.y + lh.h / 2, false, t0, &mut text, 1.0);
        assert_eq!(st.focused_text_cursor, 3);
        assert!(st.focused_text_dragging);

        assert!(st.handle_focused_text_drag(&lay, g.text_x + w_ukrainian, &mut text, 1.0));
        assert_eq!(st.focused_text_selected_text().as_deref(), Some("ainian"));

        assert!(st.handle_focused_text_release());
        assert!(!st.focused_text_dragging);
        assert_eq!(st.focused_text_selected_text().as_deref(), Some("ainian"));

        let t1 = t0 + Duration::from_millis(120);
        st.handle_focused_text_press(&lay, "lang_search", g.text_x + w_uk, lh.y + lh.h / 2, false, t1, &mut text, 1.0);
        assert_eq!(st.focused_text_selected_text().as_deref(), Some("ukrainian"));

        let t2 = t1 + Duration::from_millis(120);
        st.handle_focused_text_press(&lay, "lang_search", g.text_x + w_uk, lh.y + lh.h / 2, false, t2, &mut text, 1.0);
        assert_eq!(st.focused_text_selected_text().as_deref(), Some("ukrainian lviv"));
        assert!(st.focused_text_all);

        // ItemKind::Text (Night light) also records TextBoxGeom and renders partial selection
        let nl_items: &'static [PageItem] = Box::leak(
            catalog::build_page_items("nightlight", &HardwareInfo::default()).into_boxed_slice(),
        );
        let mut tall_surf = ShmSurface::new_offscreen(1130, 1400);
        let nl_view = RenderView {
            focused_text_key: Some("nightlight.from"),
            focused_text_buf: "21:00",
            focused_text_cursor: 5,
            focused_text_sel_anchor: Some(3),
            ..test_view(ViewMode::Page("nightlight"), nl_items)
        };
        let nl_lay = render::render_frame(&mut tall_surf, &mut text, &mut assets, &nl_view, 1.0);
        assert!(
            nl_lay.text_box("nightlight.lat").is_some() && nl_lay.text_box("nightlight.from").is_some(),
            "ItemKind::Text must record TextBoxGeom"
        );
    }

    /// Display page with two monitors of different scale, as `loc` sees it at `scale`.
    fn render_mixed_display(
        text: &mut TextEngine,
        loc: &'static str,
        mode: ScaleMode,
        hdr: Option<&'static hdr_page::HdrProbe>,
        scale: f32,
    ) -> (render::FrameLayout, i32) {
        let hw = HardwareInfo { screen_height_px: 2160, ..HardwareInfo::default() };
        let items: &'static [PageItem] = Box::leak(catalog::build_page_items("display", &hw).into_boxed_slice());
        let info: &'static AdvancedDisplayInfo = Box::leak(Box::new(AdvancedDisplayInfo {
            outputs: vec![
                mk_disp_out("HDMI-0", 3840, 2160, 144.0, true, 0, 0),
                mk_disp_out("DP-0", 1920, 1080, 60.0, false, 3840, 0),
            ],
            backend: "xrandr".into(),
            ..Default::default()
        }));
        let mon = |output: &str, w: u32, h: u32, sc: f64, x: i32, primary: bool| Monitor {
            output: output.into(),
            w,
            h,
            rate: 60.0,
            rotation: "normal".into(),
            primary,
            scale: sc,
            rect: display_layout::Rect { x, y: 0, w: w as i32, h: h as i32 },
        };
        let monitors: &'static [Monitor] = Box::leak(Box::new([
            mon("HDMI-0", 3840, 2160, 2.0, 0, true),
            mon("DP-0", 1920, 1080, 1.0, 3840, false),
        ]));
        let view = RenderView {
            active_locale: loc,
            adv_display: Some(info),
            monitors,
            scale_mode: mode,
            hdr,
            ..test_view(ViewMode::Page("display"), items)
        };
        let pw = render::sc(1090, scale);
        let mut surf = ShmSurface::new_offscreen(pw as u32, render::sc(3400, scale) as u32);
        let mut assets = SettingsAssets::new();
        (render::render_frame(&mut surf, text, &mut assets, &view, scale), pw)
    }

    #[test]
    fn mixed_scales_combo_and_list_fit_en_and_uk_at_every_scale() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let role = nfua_common_rs::text::FontRole::UiRegular;
        for loc in ["en", "uk"] {
            for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
                let s = |v: i32| render::sc(v, scale);
                for mode in [ScaleMode::Native, ScaleMode::Uniform] {
                    let (lay, pw) = render_mixed_display(&mut text, loc, mode, None, scale);
                    let tag = format!("{loc} {scale}x {mode:?}");
                    let combo = lay.hits.iter().find(|h| h.id == "choice:advdisp_mixed").unwrap_or_else(|| panic!("combo {tag}"));
                    let above = lay.hits.iter().find(|h| h.id == "choice:advdisp_scale").unwrap_or_else(|| panic!("scale {tag}"));
                    assert!(above.y + above.h <= combo.y, "{tag}: {above:?} overlaps {combo:?}");
                    assert!(combo.x + combo.w <= pw, "{tag}: past the window edge {combo:?}");
                    assert!(combo.w >= s(320), "{tag}: never narrower than before");
                    let in_column = |h: &&render::HitRect| h.x + h.w > combo.x && h.x < combo.x + combo.w;
                    if let Some(below) = lay.hits.iter().filter(in_column).filter(|h| h.y > combo.y).min_by_key(|h| h.y) {
                        assert!(combo.y + combo.h <= below.y, "{tag}: {combo:?} overlaps {below:?}");
                    }
                    // Both choices fit the closed combo (text inset 10 px, arrow 26 px) and the list.
                    let dd = mixed_scales_dropdown(loc, mode, combo);
                    let g = dropdown::geometry(&dd, dd.options.len(), 0, pw, s(3400), scale);
                    assert_eq!(g.w, combo.w, "{tag}: the list opens as wide as the combo");
                    for m in [ScaleMode::Native, ScaleMode::Uniform] {
                        let en = render::mixed_scales_label(m);
                        let lbl = l10n::tr_for(loc, en);
                        if loc == "uk" {
                            assert_ne!(lbl, en, "{en:?} has no Ukrainian");
                            assert!(dd.options.iter().any(|(_, l)| l == lbl), "{tag}: list shows {lbl:?}");
                        }
                        let in_combo = text.measure_width(lbl, 13.5, scale, role);
                        assert!(in_combo <= combo.w - s(36), "{tag}: {lbl:?} {in_combo} px in a {} px combo", combo.w);
                        let in_list = text.measure_width(lbl, 14.0, scale, role);
                        assert!(in_list <= g.row_w - s(20), "{tag}: {lbl:?} {in_list} px in a {} px row", g.row_w);
                    }
                }
            }
        }
    }

    #[test]
    fn mixed_scales_combo_opens_its_list() {
        // Every list combo the mode widget draws is one the click handler opens.
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let (lay, _) = render_mixed_display(&mut text, "uk", ScaleMode::Native, None, 1.0);
        let combos: Vec<&str> = lay.hits.iter().filter_map(|h| h.id.strip_prefix("choice:advdisp_")).collect();
        assert!(combos.contains(&"mixed"), "{combos:?}");
        for c in combos {
            assert!(ADV_DISPLAY_CHOICES.contains(&format!("advdisp_{c}").as_str()), "choice:advdisp_{c} opens nothing");
        }
    }

    fn hdr10_display() -> hdr_page::HdrDisplay {
        let caps = nfua_common_rs::edid::HdrCaps { eotf_pq: true, metadata_type1: true, ..Default::default() };
        hdr_page::HdrDisplay { connector: "HDMI-A-1".into(), name: "MON".into(), caps: Some(caps) }
    }

    #[test]
    fn use_hdr_has_no_live_switch_without_an_hdr10_display() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        // Stored "on" from another display, the connected one is SDR only.
        let probe: &'static hdr_page::HdrProbe = Box::leak(Box::new(hdr_page::HdrProbe {
            config: nfua_common_rs::hdr::HdrConfig { enabled: true, ..Default::default() },
            displays: vec![hdr_page::HdrDisplay { connector: "DP-1".into(), name: "MON".into(), caps: None }],
            ..Default::default()
        }));
        for loc in ["en", "uk"] {
            for scale in [1.0_f32, 2.0] {
                let (lay, _) = render_mixed_display(&mut text, loc, ScaleMode::Native, Some(probe), scale);
                assert!(lay.hits.iter().all(|h| h.id != "hdr_toggle"), "{loc} {scale}x: a disabled switch takes no click");
            }
        }
        assert_eq!(probe.toggled(), None);
    }

    #[test]
    fn unreported_brightness_has_no_live_slider() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let hw = HardwareInfo { screen_height_px: 2160, ..HardwareInfo::default() };
        let items: &'static [PageItem] = Box::leak(catalog::build_page_items("display", &hw).into_boxed_slice());
        let mut assets = SettingsAssets::new();
        let cases = [
            (sys_backends::BrightnessState { label: "Monitor brightness not reported (DDC/CI or backlight)".into(), ..Default::default() }, false),
            (sys_backends::BrightnessState { ddc_bus: Some("6".into()), label: "External monitor (DDC/CI bus 6)".into(), ..Default::default() }, true),
            (sys_backends::BrightnessState { level: Some(40), ddc_bus: Some("6".into()), label: "External monitor (40%, DDC/CI bus 6)".into(), ..Default::default() }, true),
        ];
        for (br, slider) in cases {
            let br: &'static sys_backends::BrightnessState = Box::leak(Box::new(br));
            let view = RenderView { brightness: Some(br), ..test_view(ViewMode::Page("display"), items) };
            let mut surf = ShmSurface::new_offscreen(1090, 3400);
            let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
            let has = lay.sliders.iter().any(|t| t.key == "live_disp_brightness");
            assert_eq!(has, slider, "{}", br.label);
        }
    }

    #[test]
    fn link_badge_reads_in_ukrainian() {
        let l = l10n::format_display_link_line("uk", "Uncompressed", "HDMI 2.1 FRL");
        assert!(l.starts_with("Канал: Без стиснення · "), "{l}");
        assert!(l10n::format_display_link_line("en", "Uncompressed", "x").starts_with("Link: Uncompressed · "));
    }

    #[test]
    fn use_hdr_toggle_hit_covers_its_label_in_en_and_uk() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let role = nfua_common_rs::text::FontRole::UiRegular;
        for enabled in [false, true] {
            let probe: &'static hdr_page::HdrProbe = Box::leak(Box::new(hdr_page::HdrProbe {
                config: nfua_common_rs::hdr::HdrConfig { enabled, ..Default::default() },
                displays: vec![hdr10_display()],
                ..Default::default()
            }));
            for loc in ["en", "uk"] {
                for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
                    let s = |v: i32| render::sc(v, scale);
                    let (lay, pw) = render_mixed_display(&mut text, loc, ScaleMode::Native, Some(probe), scale);
                    let tag = format!("{loc} {scale}x on={enabled}");
                    let hit = lay.hits.iter().find(|h| h.id == "hdr_toggle").unwrap_or_else(|| panic!("toggle {tag}"));
                    let state = l10n::on_off(loc, enabled);
                    if loc == "uk" {
                        assert_ne!(state, if enabled { "On" } else { "Off" }, "{tag}");
                    }
                    let need = s(44) + s(12) + text.measure_width(state, 14.5, scale, role);
                    assert!(hit.w >= need, "{tag}: hit {} px < switch + {state:?} {need} px", hit.w);
                    assert!(hit.x + hit.w <= pw, "{tag}: {hit:?}");
                    let label = l10n::tr_for(loc, "Use HDR");
                    assert!(text.measure_width(label, 15.0, scale, role) <= pw - hit.x, "{tag}: {label:?}");
                }
            }
        }
    }

    #[test]
    fn live_wallpaper_fps_box_holds_2000_in_en_and_uk() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let role = nfua_common_rs::text::FontRole::UiRegular;
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("background", &HardwareInfo::default()).into_boxed_slice());
        let mut assets = SettingsAssets::new();
        for loc in ["en", "uk"] {
            for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
                let s = |v: i32| render::sc(v, scale);
                let pw = s(1090);
                let view = RenderView { active_locale: loc, ..test_view(ViewMode::Page("background"), items) };
                let mut surf = ShmSurface::new_offscreen(pw as u32, s(6000) as u32);
                let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, scale);
                let tag = format!("{loc} {scale}x");
                let id = |p: &str| format!("{p}:{}", catalog::LIVE_FPS_CUSTOM_KEY);
                let dec = lay.hits.iter().find(|h| h.id == id("num_dec")).unwrap_or_else(|| panic!("- {tag}"));
                let inc = lay.hits.iter().find(|h| h.id == id("num_inc")).unwrap_or_else(|| panic!("+ {tag}"));
                let box_w = inc.x - (dec.x + dec.w) - 2 * s(4);
                let widest = text.measure_width(&catalog::LIVE_FPS_MAX.to_string(), 14.0, scale, role);
                assert!(widest + 2 * s(4) <= box_w, "{tag}: 2000 is {widest} px in a {box_w} px box");
                let sfx = l10n::tr_dyn_for(loc, "fps");
                let sfx_x = inc.x + inc.w + s(8);
                assert!(sfx_x + text.measure_width(&sfx, 14.0, scale, role) <= pw, "{tag}: {sfx:?} past the edge");
            }
        }
    }

    #[test]
    fn test_settings_live_scale_change_2_0_to_1_0_to_1_5_to_2_0() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items: &'static [PageItem] =
            Box::leak(catalog::build_page_items("colours", &HardwareInfo::default()).into_boxed_slice());

        // Simulate AppState scroll + page preservation across 2.0 -> 1.0 -> 1.5 -> 2.0 live transitions.
        let mut ws = WindowScale::detached(42, 2.0);
        let mut scroll_y = 240i32; // 120 lpx at 2.0
        let mut sidebar_scroll_y = 120i32; // 60 lpx at 2.0
        let steps: &[(u16, u32, u32, f32)] = &[
            (100, 1, 1, 1.0),
            (150, 2, 2, 1.5),
            (200, 3, 0, 2.0),
        ];

        // Initial render at 2.0
        {
            let w = (FIRST_W as f32 * 2.0).round() as u32;
            let h = (FIRST_H as f32 * 2.0).round() as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            let mut view = test_view(ViewMode::Page("colours"), items);
            view.scroll_y = scroll_y;
            view.sidebar_scroll_y = sidebar_scroll_y;
            let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 2.0);
            assert!(!lay.hits.is_empty(), "initial 2.0x render must produce interactive hits");
            assert!(lay.max_scroll > 0, "colours page must scroll cleanly at 2.0x");
        }

        for &(pct, gen, mon, expected) in steps {
            let ch = ws
                .apply(WindowScaleValue { pct, gen, monitor: mon })
                .expect("scale step must produce ScaleChange");
            assert!((ch.new - expected).abs() < 0.001);
            scroll_y = monitor_scale::convert_len(scroll_y, ch.old, ch.new).max(0);
            sidebar_scroll_y = monitor_scale::convert_len(sidebar_scroll_y, ch.old, ch.new).max(0);
            assets.clear_icons();

            let w = (FIRST_W as f32 * ch.new).round() as u32;
            let h = (FIRST_H as f32 * ch.new).round() as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            let mut view = test_view(ViewMode::Page("colours"), items);
            view.scroll_y = scroll_y;
            view.sidebar_scroll_y = sidebar_scroll_y;
            let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, ch.new);
            assert!(!lay.hits.is_empty(), "scale {expected}x must produce hits");
            assert!(lay.max_scroll > 0, "scale {expected}x must compute scrollbar bounds");
            // Every visible interactive hit must stay within window width (zero horizontal clipping).
            for hit in &lay.hits {
                assert!(
                    hit.x >= 0 && hit.x + hit.w <= w as i32 + 1,
                    "scale {expected}x hit {:?} clipped outside {w}px width",
                    hit
                );
            }
        }
        // Round-trip 2.0 -> 1.0 -> 1.5 -> 2.0 preserves scroll offsets without drift!
        assert!((scroll_y - 240).abs() <= 2, "scroll_y drifted: {scroll_y}");
        assert!((sidebar_scroll_y - 120).abs() <= 2, "sidebar_scroll_y drifted: {sidebar_scroll_y}");

        // Also assert run_gui event loop wires WindowScale::attach + on_event + on_scale_change.
        let src = include_str!("lib.rs");
        assert!(src.contains("WindowScale::guess(&conn, screen_num, saved_centre)"));
        assert!(src.contains("WindowScale::attach(&conn, root, win, scale)"));
        assert!(src.contains("if let Some(ch) = win_scale.on_event(&conn, &ev)"));
        assert!(src.contains("state.on_scale_change(ch)"));
    }

    #[test]
    fn all_six_network_subpages_render_real_controls_and_zero_stub_text() {
        let mut text = TextEngine::new(None).unwrap();
        let mut assets = SettingsAssets::new();
        let hw = HardwareInfo::default();
        let mut net_full = network_pages::NetworkFullState {
            ethernet: vec![network_pages::EthernetAdapter {
                iface: "enp5s0".into(),
                conn_name: "Wired 1".into(),
                conn_uuid: "uuid-eth-1".into(),
                state: "Connected".into(),
                connected: true,
                speed: "2.5 Gbps".into(),
                ipv4: "192.168.1.50/24".into(),
                ipv6: String::new(),
                gateway: "192.168.1.1".into(),
                dns: "1.1.1.1".into(),
                mac: "AA:BB:CC:DD:EE:FF".into(),
                driver: "r8169".into(),
                ipv4_method: "auto".into(),
                metered: false,
                profile: "public".into(),
            }],
            wifi: network_pages::WifiState {
                has_adapter: true,
                iface: "wlan0".into(),
                enabled: true,
                networks: vec![network_pages::WifiAp {
                    ssid: "HomeNet".into(),
                    signal: 92,
                    security: "WPA2".into(),
                    in_use: true,
                    saved: true,
                    band: "5 GHz".into(),
                }],
                saved_ssids: vec!["HomeNet".into()],
            },
            airplane: network_pages::AirplaneState {
                airplane_on: false,
                wifi_present: true,
                wifi_on: true,
                wifi_hard: false,
                bt_present: true,
                bt_on: true,
                bt_hard: false,
                wwan_present: false,
                wwan_on: false,
            },
            hotspot: network_pages::HotspotState {
                has_ap_adapter: true,
                wifi_iface: "wlan0".into(),
                active: false,
                ssid: "NFUA-Hotspot".into(),
                password: String::new(),
                band: "2.4 GHz".into(),
                source_iface: "enp5s0".into(),
                available_sources: vec!["enp5s0".into()],
            },
            vpn: network_pages::VpnState {
                connections: vec![network_pages::VpnConn {
                    name: "wg0".into(),
                    uuid: "uuid-wg-1".into(),
                    vpn_type: "WireGuard".into(),
                    active: false,
                    metered: false,
                }],
            },
            proxy: network_pages::ProxyState::default(),
        };
        let mut net_ui = network_pages::NetworkUiState::default();
        net_ui.sync_from_loaded(&net_full);
        net_ui.vpn_add_open = true;
        net_ui.proxy_use_script = true;

        let expected: &[(&str, &[&str])] = &[
            (
                "network-ethernet",
                &[
                    "live:net_eth_down:enp5s0",
                    "live:net_eth_copy:enp5s0",
                    "live:net_eth_edit:enp5s0",
                    "live:net_eth_metered:uuid-eth-1",
                    "live:net_eth_profile:uuid-eth-1",
                ],
            ),
            (
                "network-wifi",
                &[
                    "live:net_wifi_toggle",
                    "live:net_wifi_scan",
                    "live:net_wifi_known_toggle",
                    "live:net_wifi_disc:wlan0",
                ],
            ),
            (
                "network-airplanemode",
                &[
                    "live:net_airplane_all",
                    "live:net_radio_wifi",
                    "live:net_radio_bluetooth",
                ],
            ),
            (
                "network-mobilehotspot",
                &[
                    "live:net_hotspot_toggle",
                    "live:net_hotspot_source",
                    "net_field:hotspot_ssid",
                    "net_field:hotspot_pass",
                    "live:net_hotspot_band",
                    "live:net_hotspot_apply",
                ],
            ),
            (
                "network-vpn",
                &[
                    "live:net_vpn_add_toggle",
                    "net_field:vpn_import",
                    "live:net_vpn_import",
                    "live:net_vpn_up:uuid-wg-1",
                    "live:net_vpn_rm:uuid-wg-1",
                ],
            ),
            (
                "network-proxy",
                &[
                    "live:net_proxy_auto_detect",
                    "live:net_proxy_use_script",
                    "net_field:proxy_script",
                    "live:net_proxy_manual",
                    "net_field:proxy_host",
                    "net_field:proxy_port",
                    "net_field:proxy_bypass",
                    "live:net_proxy_save",
                ],
            ),
        ];

        let mut surf = ShmSurface::new_offscreen(1120, 820);
        for (page, req_hits) in expected {
            let items: &'static [PageItem] =
                Box::leak(catalog::build_page_items(page, &hw).into_boxed_slice());
            for item in items {
                assert!(
                    !item.label.contains("These settings live in the Network Settings app"),
                    "stub text remained on {page}"
                );
            }
            let view = RenderView {
                network_full: Some(&net_full),
                net_ui: &net_ui,
                ..test_view(ViewMode::Page(page), items)
            };
            let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 1.0);
            for h_id in *req_hits {
                assert!(
                    lay.hits.iter().any(|h| h.id == *h_id),
                    "page {page} missing hit {h_id}"
                );
            }
        }

        // Also verify graceful no-Wi-Fi / no-AP-adapter desktop hardware rendering
        net_full.wifi.has_adapter = false;
        net_full.hotspot.has_ap_adapter = false;
        for page in ["network-wifi", "network-mobilehotspot"] {
            let items: &'static [PageItem] =
                Box::leak(catalog::build_page_items(page, &hw).into_boxed_slice());
            let view = RenderView {
                network_full: Some(&net_full),
                net_ui: &net_ui,
                ..test_view(ViewMode::Page(page), items)
            };
            let lay = render::render_frame(&mut surf, &mut text, &mut assets, &view, 2.0);
            assert!(!lay.hits.is_empty(), "empty hardware page {page} should render cleanly");
        }
    }

    #[test]
    fn test_corner_roundness_slider_hit_drag_keyboard_clamp_and_scrollbar() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("corner_slider");
        let hw = HardwareInfo::default();
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();

        // Build Appearance ("colours") page state and verify slider track + interactive scrollbar.
        let items = catalog::build_page_items("colours", &hw);
        assert!(
            items.iter().any(|i| i.key == "shell.corner_radius"),
            "colours page must expose shell.corner_radius"
        );
        let mut st = test_app_state(ViewMode::Page("colours"), items);
        st.ui_style = theme::UiStyle::Modern;
        st.corner_radius_lpx = read_corner_radius_lpx(st.ui_style);
        assert_eq!(st.corner_radius_lpx, 10, "default Modern radius is 10 lpx");

        // Tall offscreen surface ensures the CornerRoundness card renders cleanly across 100%/200%.
        for scale in [1.0f32, 2.0f32] {
            let mut surf = ShmSurface::new_offscreen(
                (1120.0 * scale).round() as u32,
                (1600.0 * scale).round() as u32,
            );
            let lay = paint_state(&mut surf, &mut text, &mut assets, &mut st, scale);
            assert!(
                lay.hits.iter().any(|h| h.id == "slider:live_corner_radius"),
                "scale={scale}: missing slider:live_corner_radius hit rect"
            );
            let tr = lay
                .sliders
                .iter()
                .find(|s| s.key == "live_corner_radius")
                .expect("slider track present")
                .clone();
            assert_eq!((tr.min, tr.max, tr.step), (0, 24, 1));
            assert!(tr.w > 0);
        }

        // Standard viewport height confirms the interactive page scrollbar is preserved.
        let mut small_surf = ShmSurface::new_offscreen(1120, 720);
        let small_lay = paint_state(&mut small_surf, &mut text, &mut assets, &mut st, 1.0);
        assert!(
            small_lay.scrollbar.is_some(),
            "colours page keeps an interactive scrollbar when content exceeds viewport"
        );

        // Render tall frame to test track-click, thumb-drag clamping, and keyboard Left/Right/Home/End.
        let mut surf = ShmSurface::new_offscreen(1120, 1800);
        let lay = paint_state(&mut surf, &mut text, &mut assets, &mut st, 1.0);
        let tr = lay
            .sliders
            .iter()
            .find(|s| s.key == "live_corner_radius")
            .expect("slider track")
            .clone();

        // Click midpoint -> 12 px and focuses slider.
        let mid_x = tr.x + tr.w / 2;
        st.focused_slider = Some("live_corner_radius".to_string());
        st.dragging_slider = Some("live_corner_radius".to_string());
        apply_slider_at(&mut st, &lay, "live_corner_radius", mid_x);
        assert_eq!(st.corner_radius_lpx, 12);
        assert_eq!(st.focused_slider.as_deref(), Some("live_corner_radius"));
        assert_eq!(st.dragging_slider.as_deref(), Some("live_corner_radius"));

        // Drag past right edge -> clamps cleanly to 24 px.
        apply_slider_at(&mut st, &lay, "live_corner_radius", tr.x + tr.w + 200);
        assert_eq!(st.corner_radius_lpx, 24);
        assert_eq!(read_corner_radius_lpx(theme::UiStyle::Modern), 24);

        // Drag past left edge -> clamps cleanly to 0 px (razor-sharp 90°).
        apply_slider_at(&mut st, &lay, "live_corner_radius", tr.x - 200);
        assert_eq!(st.corner_radius_lpx, 0);
        assert_eq!(read_corner_radius_lpx(theme::UiStyle::Modern), 0);

        // Keyboard Left at 0 clamps to 0; Right steps 0 -> 1 -> 2; End -> 24; Home -> 0.
        assert!(!step_slider(&mut st, &lay, "live_corner_radius", -1));
        assert_eq!(st.corner_radius_lpx, 0);
        assert!(step_slider(&mut st, &lay, "live_corner_radius", 1));
        assert_eq!(st.corner_radius_lpx, 1);
        assert!(step_slider(&mut st, &lay, "live_corner_radius", 1));
        assert_eq!(st.corner_radius_lpx, 2);
        assert!(step_slider(&mut st, &lay, "live_corner_radius", 1000));
        assert_eq!(st.corner_radius_lpx, 24);
        assert!(step_slider(&mut st, &lay, "live_corner_radius", -1000));
        assert_eq!(st.corner_radius_lpx, 0);

        // Quick preset chip click sets exact value and persists canonical corner_radius_lpx (cleaning legacy corner_radius).
        assert!(handle_live_action(&mut st, "corner_radius_12"));
        assert_eq!(st.corner_radius_lpx, 12);
        let saved = config::read(&backends::frames_cfg_path());
        assert_eq!(saved.get("corner_radius_lpx").and_then(Value::as_i64), Some(12));
        assert_eq!(saved.get("corner_radius"), None);
    }

    struct NullClip;
    impl KeyClipboard for NullClip {
        fn read_text(&mut self) -> Option<String> {
            None
        }
        fn set_text(&mut self, _text: String) {}
    }

    #[test]
    fn ui01_ctrl_f_and_text_focus_clear_slider_and_never_swallow_typing_or_backspace() {
        let _g = ENV_LOCK.lock().unwrap();
        let _env = TempEnv::new("ui01_focus");
        let hw = HardwareInfo::default();
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut assets = SettingsAssets::new();
        let items = catalog::build_page_items("colours", &hw);
        let mut st = test_app_state(ViewMode::Page("colours"), items);
        st.history.push(ViewMode::Home);
        let mut surf = ShmSurface::new_offscreen(1120, 1800);
        let lay = paint_state(&mut surf, &mut text, &mut assets, &mut st, 1.0);
        let mut clip = NullClip;

        // 1. Focus CornerRoundness slider, then press Ctrl+F -> slider focus clears, search focuses.
        st.focused_slider = Some("live_corner_radius".to_string());
        let key_ev = |ks: u32, typed: Option<char>, ctrl: bool| KeyInput {
            ks,
            raw_ks: ks,
            typed,
            ctrl,
            alt: false,
            shift: false,
        };
        assert_eq!(
            handle_key_press(&mut st, &lay, key_ev(b'f' as u32, None, true), &mut clip),
            KeyAction::Repaint
        );
        assert!(st.search_focused);
        assert_eq!(st.focused_slider, None);

        // 2. Typing into search works (not swallowed), and Backspace edits search (never navigates back!).
        for ch in ['c', 'o'] {
            assert_eq!(
                handle_key_press(&mut st, &lay, key_ev(ch as u32, Some(ch), false), &mut clip),
                KeyAction::Repaint
            );
        }
        assert_eq!(st.search_text, "co");
        assert_eq!(
            handle_key_press(&mut st, &lay, key_ev(XK_BACKSPACE, None, false), &mut clip),
            KeyAction::Repaint
        );
        assert_eq!(st.search_text, "c");
        assert_eq!(st.mode, ViewMode::Page("colours"), "Backspace in search must not call go_back()");

        // 3. Focusing another text input clears slider focus and handles typing + Backspace cleanly.
        st.search_focused = false;
        st.focused_slider = Some("live_corner_radius".to_string());
        st.focused_text_key = Some("lang_search".to_string());
        st.handle_focused_text_press(&lay, "lang_search", 0, 0, false, Instant::now(), &mut text, 1.0);
        assert_eq!(st.focused_slider, None);
        assert_eq!(
            handle_key_press(&mut st, &lay, key_ev(b'u' as u32, Some('u'), false), &mut clip),
            KeyAction::Repaint
        );
        assert_eq!(
            handle_key_press(&mut st, &lay, key_ev(b'k' as u32, Some('k'), false), &mut clip),
            KeyAction::Repaint
        );
        assert_eq!(st.focused_text_buf, "uk");
        assert_eq!(
            handle_key_press(&mut st, &lay, key_ev(XK_BACKSPACE, None, false), &mut clip),
            KeyAction::Repaint
        );
        assert_eq!(st.focused_text_buf, "u");
        assert_eq!(st.mode, ViewMode::Page("colours"));
    }

    #[test]
    fn ui02_corner_radius_lpx_roundtrip_cleans_legacy_and_surfaces_write_errors() {
        let _g = ENV_LOCK.lock().unwrap();
        let env = TempEnv::new("ui02_roundtrip");
        let cfg_path = backends::frames_cfg_path();

        // 1. Seed conflicting legacy corner_radius and canonical corner_radius_lpx:
        //    read_corner_radius_lpx MUST match nfua-wm precedence (corner_radius_lpx wins).
        let mut init_map = serde_json::Map::new();
        init_map.insert("corner_radius".into(), json!(4));
        init_map.insert("corner_radius_lpx".into(), json!(18));
        config::atomic_write_json(&cfg_path, &init_map).unwrap();
        assert_eq!(read_corner_radius_lpx(theme::UiStyle::Modern), 18);

        let hw = HardwareInfo::default();
        let items = catalog::build_page_items("colours", &hw);
        let mut st = test_app_state(ViewMode::Page("colours"), items);
        st.ui_style = theme::UiStyle::Modern;
        st.corner_radius_lpx = read_corner_radius_lpx(st.ui_style);
        assert_eq!(st.corner_radius_lpx, 18);

        // 2. Setting razor-sharp 0 writes canonical corner_radius_lpx=0 and removes stale corner_radius.
        apply_corner_radius_value(&mut st, 0);
        assert_eq!(st.corner_radius_lpx, 0);
        let saved = config::read(&cfg_path);
        assert_eq!(saved.get("corner_radius_lpx").and_then(Value::as_i64), Some(0));
        assert_eq!(saved.get("corner_radius"), None);
        assert_eq!(read_corner_radius_lpx(theme::UiStyle::Modern), 0);

        // 3. SettingBinding::frames("corner_radius", ...) also writes canonical corner_radius_lpx & cleans alias.
        let binding = backends::SettingBinding::frames("corner_radius", json!(0));
        binding.write(json!("8")).unwrap();
        assert_eq!(binding.read(), json!(8));
        let saved2 = config::read(&cfg_path);
        assert_eq!(saved2.get("corner_radius_lpx").and_then(Value::as_i64), Some(8));
        assert_eq!(saved2.get("corner_radius"), None);

        // 4. Write failure (e.g. symlinked .lock file refused by O_NOFOLLOW) MUST surface BannerKind::Error.
        let lock_path = std::path::PathBuf::from(format!("{}.lock", cfg_path.display()));
        let _ = std::fs::remove_file(&lock_path);
        std::os::unix::fs::symlink(env.root.join("nonexistent-lock-target"), &lock_path).unwrap();
        st.corner_radius_lpx = 8;
        apply_corner_radius_value(&mut st, 16);
        assert_eq!(st.corner_radius_lpx, 8, "failed write must not fake new radius");
        assert!(!st.status_banner.is_empty(), "write error must be surfaced to status_banner");
        assert_eq!(st.effective_banner_kind(), BannerKind::Error);
    }
}
